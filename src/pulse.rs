//! Risoluzione dei dispositivi PipeWire/PulseAudio e gestione di `parec`/`paplay`.

use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const PACTL_TIMEOUT: Duration = Duration::from_secs(2);
const PACTL: &str = "/usr/bin/pactl";
const PAREC: &str = "/usr/bin/parec";
const PAPLAY: &str = "/usr/bin/paplay";

/// Capacità della pipe tra noi e parec/paplay: 4 KiB ≈ 21 ms di PCM a 48 kHz stereo.
/// Limita la coda massima e quindi la latenza aggiunta dal buffering della pipe.
pub const CHILD_PIPE_BYTES: usize = 4096;

pub fn set_pipe_size(fd: RawFd, bytes: usize) -> io::Result<()> {
    // SAFETY: fcntl F_SETPIPE_SZ su un fd valido; terzo argomento intero.
    let ret = unsafe { libc::fcntl(fd, libc::F_SETPIPE_SZ, bytes as libc::c_int) };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[derive(Debug)]
pub enum PulseError {
    Io(io::Error),
    CommandFailed(String),
    BadName(String),
}

impl std::fmt::Display for PulseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "PulseAudio error: {e}"),
            Self::CommandFailed(s) => write!(f, "pactl: {s}"),
            Self::BadName(s) => write!(f, "invalid device name: {s}"),
        }
    }
}

impl std::error::Error for PulseError {}

impl From<io::Error> for PulseError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Nomi di sink/source di PulseAudio: ASCII stampabile, senza spazi né separatori.
pub fn validate_name(name: &str) -> Result<(), PulseError> {
    if name.is_empty()
        || name.len() > 256
        || name.starts_with('-')
        || !name
            .bytes()
            .all(|b| {
                (0x21..=0x7e).contains(&b)
                    && !matches!(
                        b,
                        b':' | b'=' | b'"' | b'\\' | b';' | b'$' | b'`' | b'|' | b'&'
                    )
            })
    {
        return Err(PulseError::BadName(name.to_string()));
    }
    Ok(())
}

/// Ambiente minimo e deterministico per i figli (niente LD_PRELOAD o PATH avvelenato).
fn clean_env(cmd: &mut Command) -> &mut Command {
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C");
    if let Some(v) = std::env::var_os("XDG_RUNTIME_DIR") {
        cmd.env("XDG_RUNTIME_DIR", v);
    }
    if let Some(v) = std::env::var_os("PULSE_SERVER") {
        cmd.env("PULSE_SERVER", v);
    }
    cmd
}

fn wait_child_timeout(child: &mut Child, timeout: Duration) -> io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        thread::sleep(left.min(Duration::from_millis(10)));
    }
}

fn run_pactl(args: &[&str]) -> Result<String, PulseError> {
    let mut cmd = Command::new(PACTL);
    let mut child = clean_env(&mut cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    match wait_child_timeout(&mut child, PACTL_TIMEOUT) {
        Ok(Some(status)) => {
            let mut out = String::new();
            use std::io::Read;
            child.stdout.take().unwrap().read_to_string(&mut out)?;
            let out = out.trim().to_string();
            if status.success() {
                Ok(out)
            } else {
                let mut err = String::new();
                child.stderr.take().unwrap().read_to_string(&mut err)?;
                Err(PulseError::CommandFailed(err.trim().to_string()))
            }
        }
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(PulseError::CommandFailed("timeout".into()))
        }
        Err(e) => Err(PulseError::Io(e)),
    }
}

pub fn default_sink() -> Result<String, PulseError> {
    let sink = match run_pactl(&["get-default-sink"]) {
        Ok(s) if !s.is_empty() => s,
        _ => {
            // Fallback su versioni più vecchie di PulseAudio.
            let info = run_pactl(&["info"])?;
            info.lines()
                .find_map(|l| l.strip_prefix("Default Sink:").map(str::trim))
                .ok_or_else(|| PulseError::CommandFailed("default sink non trovata".into()))?
                .to_string()
        }
    };
    validate_name(&sink)?;
    Ok(sink)
}

pub fn monitor_source(sink: &str) -> String {
    format!("{sink}.monitor")
}

/// Dispositivo audio presentato all'utente nel setup guidato.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub name: String,
    pub description: String,
}

/// Estrae `(name, description)` dai blocchi di `pactl list sinks|sources`.
pub fn parse_devices(text: &str, monitors_only: bool) -> Vec<AudioDevice> {
    let mut out = Vec::new();
    for block in text.split("\n\n") {
        let mut name: Option<&str> = None;
        let mut description = "";
        for line in block.lines() {
            let line = line.trim();
            if let Some(v) = line.strip_prefix("Name:") {
                name = Some(v.trim());
            } else if let Some(v) = line.strip_prefix("Description:") {
                description = v.trim();
            }
        }
        if let Some(name) = name {
            if !monitors_only || name.ends_with(".monitor") {
                out.push(AudioDevice {
                    name: name.to_string(),
                    description: description.to_string(),
                });
            }
        }
    }
    out
}

pub fn list_sinks() -> Result<Vec<AudioDevice>, PulseError> {
    Ok(parse_devices(&run_pactl(&["list", "sinks"])?, false))
}

pub fn list_sources() -> Result<Vec<AudioDevice>, PulseError> {
    Ok(parse_devices(&run_pactl(&["list", "sources"])?, true))
}

fn pdeathsig(child: &mut Command) -> &mut Command {
    let ppid = unsafe { libc::getpid() };
    unsafe {
        child.pre_exec(move || {
            // SAFETY: pre_exec gira tra fork ed exec; solo syscall async-signal-safe.
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0);
            // Ripristina i segnali ignorati dal padre (es. SIGPIPE) prima di exec.
            for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGPIPE, libc::SIGCHLD] {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = libc::SIG_DFL;
                libc::sigemptyset(&mut sa.sa_mask);
                libc::sigaction(sig, &sa, std::ptr::null_mut());
            }
            // Se il padre è morto prima del prctl, non lasciare il figlio orfano.
            if libc::getppid() != ppid {
                libc::_exit(1);
            }
            Ok(())
        });
    }
    child
}

/// Cattura PCM grezzo dal monitor del sink sorgente (tutto l'audio di sistema).
pub fn spawn_parec(monitor: &str) -> io::Result<Child> {
    validate_name(monitor).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let mut cmd = Command::new(PAREC);
    let mut child = pdeathsig(clean_env(&mut cmd))
        .args([
            "--raw",
            "--record",
            &format!("--device={monitor}"),
            "--format=s16le",
            "--rate=48000",
            "--channels=2",
            "--latency-msec=10",
            "--client-name=audiolink-send",
            "--stream-name=audiolink-capture",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let pipe_fd = child.stdout.as_ref().map(|o| o.as_raw_fd());
    if let Some(fd) = pipe_fd {
        if let Err(e) = set_pipe_size(fd, CHILD_PIPE_BYTES) {
            stop_child(&mut child, Duration::from_millis(500));
            return Err(e);
        }
    }
    Ok(child)
}

/// Processo `paplay` con pipe dedicata: il padre tiene il lato scrittura e,
/// quando disponibile, una vista non bloccante del lato lettura per scartare
/// audio vecchio in caso di stall senza accumulare ritardo permanente.
pub struct Paplay {
    pub child: Child,
    pub stdin: File,
    pub drain: Option<File>,
}

/// Apre una nuova file description non bloccante sul lato lettura della pipe,
/// senza alterare i flag di blocco usati da `paplay`.
fn open_pipe_drain(read_fd: RawFd) -> Option<File> {
    let path = CString::new(format!("/proc/self/fd/{read_fd}")).ok()?;
    // SAFETY: path è una C string valida; open crea un fd CLOEXEC indipendente.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        None
    } else {
        // SAFETY: fd appena aperto e valido, trasferito a File.
        Some(unsafe { File::from_raw_fd(fd) })
    }
}

/// Riproduce PCM grezzo sul sink di destinazione.
pub fn spawn_paplay(sink: &str) -> io::Result<Paplay> {
    validate_name(sink).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: fds è un array di due interi validi per pipe2.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: i due fd sono appena stati creati e sono unici.
    let read_owned = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_owned = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    set_pipe_size(write_owned.as_raw_fd(), CHILD_PIPE_BYTES)?;

    let drain = open_pipe_drain(read_owned.as_raw_fd());
    let read_file = File::from(read_owned);
    let write_file = File::from(write_owned);
    // SAFETY: fd valido della pipe; O_NONBLOCK sul solo lato scrittura.
    let flags = unsafe { libc::fcntl(write_file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe {
            libc::fcntl(
                write_file.as_raw_fd(),
                libc::F_SETFL,
                flags | libc::O_NONBLOCK,
            )
        } != 0
    {
        return Err(io::Error::last_os_error());
    }

    let mut cmd = Command::new(PAPLAY);
    let child = pdeathsig(clean_env(&mut cmd))
        .args([
            "--raw",
            "--playback",
            &format!("--device={sink}"),
            "--format=s16le",
            "--rate=48000",
            "--channels=2",
            "--latency-msec=25",
            "--client-name=audiolink-recv",
            "--stream-name=audiolink-playback",
        ])
        .stdin(Stdio::from(read_file))
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()?;
    Ok(Paplay {
        child,
        stdin: write_file,
        drain,
    })
}

/// Termina un figlio con SIGTERM, poi SIGKILL, raccogliendone lo stato.
pub fn terminate_child(child: &mut Child, grace: Duration) {
    match child.try_wait() {
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(_) => return,
    }
    let _ = child.kill(); // std::process::Child::kill invia SIGKILL
    let _ = wait_child_timeout(child, grace);
}

/// Versione gentile: SIGTERM prima del SIGKILL.
pub fn stop_child(child: &mut Child, grace: Duration) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    if let Ok(Some(_)) = wait_child_timeout(child, grace) {
        return;
    }
    terminate_child(child, Duration::from_millis(500));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validazione_nomi() {
        assert!(validate_name("auto_null").is_ok());
        assert!(validate_name("alsa_output.usb-C-Media_Electronics_Inc._USB_Audio_Device-00.analog-stereo").is_ok());
        assert!(validate_name("").is_err());
        assert!(validate_name("a b").is_err());
        assert!(validate_name("a;b").is_err());
        assert!(validate_name("a:b").is_err());
        assert!(validate_name("a\nb").is_err());
    }

    #[test]
    fn monitor_source_aggiunge_suffisso() {
        assert_eq!(monitor_source("auto_null"), "auto_null.monitor");
    }

    #[test]
    fn set_pipe_size_riduce_la_pipe() {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: fds è un array di 2 interi validi per pipe2.
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        assert_eq!(rc, 0);
        set_pipe_size(fds[0], CHILD_PIPE_BYTES).unwrap();
        // SAFETY: fd valido aperto da pipe2; F_GETPIPE_SZ non richiede argomenti.
        let got = unsafe { libc::fcntl(fds[0], libc::F_GETPIPE_SZ) };
        assert_eq!(got as usize, CHILD_PIPE_BYTES);
        // SAFETY: chiusura dei due fd creati sopra.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn drain_pipe_non_cambia_le_flag_del_lato_figlio() {
        use std::io::{Read, Write};

        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: fds è un array di 2 interi validi per pipe2.
        assert_eq!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) },
            0
        );
        // SAFETY: fd appena creati e validi.
        let read_owned = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_owned = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        set_pipe_size(write_owned.as_raw_fd(), CHILD_PIPE_BYTES).unwrap();
        let mut drain = open_pipe_drain(read_owned.as_raw_fd()).unwrap();
        let mut writer = File::from(write_owned);

        // Il lato letto dal figlio resta bloccante, il drain del padre no.
        // SAFETY: fd valido; F_GETFL senza argomenti.
        let flags = unsafe { libc::fcntl(read_owned.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(flags & libc::O_NONBLOCK, 0);

        writer.write_all(&[1u8; 1920]).unwrap();
        let mut buf = [0u8; 4096];
        assert_eq!(drain.read(&mut buf).unwrap(), 1920);
        let err = drain.read(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);

        writer.write_all(&[2u8; 4]).unwrap();
        let mut reader = File::from(read_owned);
        let mut last = [0u8; 4];
        reader.read_exact(&mut last).unwrap();
        assert_eq!(last, [2u8; 4]);
    }

    #[test]
    fn parse_devices_estrae_nome_e_descrizione() {
        let text = "Sink #51\n\tState: RUNNING\n\tName: alsa_output.usb-C-Media_...analog-stereo\n\tDescription: C-Media USB Audio Device Analog Stereo\n\nSink #75\n\tName: auto_null\n\tDescription: Dummy Output\n";
        let devices = parse_devices(text, false);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].name, "alsa_output.usb-C-Media_...analog-stereo");
        assert_eq!(devices[0].description, "C-Media USB Audio Device Analog Stereo");
        assert_eq!(devices[1].name, "auto_null");
        assert_eq!(devices[1].description, "Dummy Output");
    }

    #[test]
    fn parse_devices_filtra_monitor() {
        let text = "Source #49\n\tName: auto_null\n\tDescription: Monitor of Dummy Output\n\nSource #50\n\tName: auto_null.monitor\n\tDescription: Monitor of Dummy Output\n";
        let devices = parse_devices(text, true);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, "auto_null.monitor");
    }
}
