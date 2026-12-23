//! Receiver (`audiolink recv`): accetta una sessione autenticata e riproduce l'audio
//! sul sink di destinazione tramite `paplay`.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crate::config;
use crate::net;
use crate::proto::{self, HEADER_LEN};
use crate::pulse;
use crate::signal::SignalPipe;

const MAX_HANDSHAKES: usize = 4;
const MAX_BUF: usize = 16 * 1024;
/// Coda massima di PCM verso paplay: ~21 ms a 48 kHz stereo (due chunk da 10 ms).
/// Se la riproduzione resta indietro si scarta il PCM vecchio e si tiene il più
/// recente, invece di applicare backpressure TCP che accumulerebbe ritardo fisso.
const MAX_PENDING_PCM: usize = 4 * 1024;
const TICK: Duration = Duration::from_millis(100);
const REPLACE_MIN_GAP: Duration = Duration::from_secs(1);

/// Sposta frame AUDIO completi da `in_buf` a `out_buf`. Se l'audio in coda
/// supererebbe il budget, scarta il PCM già accodato e mantiene il frame nuovo:
/// per un flusso live la priorità è restare in tempo reale, non conservare audio vecchio.
/// Restituisce `true` se è stato scartato del PCM vecchio.
fn parse_frames(
    in_buf: &mut Vec<u8>,
    out_buf: &mut Vec<u8>,
    expected_seq: &mut u32,
    last_rx: &mut Instant,
) -> Result<bool, String> {
    let mut dropped = false;
    loop {
        if in_buf.len() < HEADER_LEN {
            return Ok(dropped);
        }
        let mut h = [0u8; HEADER_LEN];
        h.copy_from_slice(&in_buf[..HEADER_LEN]);
        let header = proto::decode_header(&h).map_err(|e| format!("invalid header: {e}"))?;
        if header.kind != proto::KIND_AUDIO {
            return Err(format!("unexpected message type in session: {}", header.kind));
        }
        let total = HEADER_LEN + header.len as usize;
        if in_buf.len() < total {
            return Ok(dropped); // frame incompleto: attende altri dati
        }
        if header.seq != *expected_seq {
            return Err(format!(
                "sequence number not consecutive: expected {}, got {}",
                *expected_seq, header.seq
            ));
        }
        let payload = &in_buf[HEADER_LEN..total];
        if !out_buf.is_empty() && out_buf.len() + payload.len() > MAX_PENDING_PCM {
            out_buf.clear();
            dropped = true;
        }
        out_buf.extend_from_slice(payload);
        in_buf.drain(..total);
        *expected_seq = (*expected_seq).wrapping_add(1);
        *last_rx = Instant::now();
    }
}

#[derive(Debug, Clone)]
pub struct RecvArgs {
    pub listen: Option<String>,
    pub token_file: PathBuf,
    pub sink: Option<String>,
    pub config: Option<PathBuf>,
}

impl Default for RecvArgs {
    fn default() -> Self {
        Self {
            listen: None,
            token_file: config::default_token_path().unwrap_or_else(|_| PathBuf::from("token")),
            sink: None,
            config: None,
        }
    }
}

struct Session {
    stream: TcpStream,
    child: Child,
    stdin: File,
    drain: Option<File>,
    in_buf: Vec<u8>,
    out_buf: Vec<u8>,
    expected_seq: u32,
    last_rx: Instant,
    drop_log: Instant,
    stall_since: Option<Instant>,
    last_drop: Option<Instant>,
    flush_pipe: bool,
}

impl Session {
    fn new(stream: TcpStream, sink: &str) -> io::Result<Self> {
        let pa = pulse::spawn_paplay(sink)?;
        Ok(Self {
            stream,
            child: pa.child,
            stdin: pa.stdin,
            drain: pa.drain,
            in_buf: Vec::with_capacity(MAX_BUF),
            out_buf: Vec::with_capacity(MAX_PENDING_PCM),
            expected_seq: 0,
            last_rx: Instant::now(),
            drop_log: Instant::now() - Duration::from_secs(10),
            stall_since: None,
            last_drop: None,
            flush_pipe: false,
        })
    }

    fn stop(&mut self) {
        pulse::stop_child(&mut self.child, Duration::from_millis(500));
    }

    /// Drena il socket senza bloccare: eventuale PCM vecchio viene scartato in
    /// `parse_frames`, così il flusso resta allineato al tempo reale e il sender
    /// non accumula arretrato nei buffer TCP o di cattura.
    fn drain_socket(&mut self) -> Result<(), String> {
        if parse_frames(
            &mut self.in_buf,
            &mut self.out_buf,
            &mut self.expected_seq,
            &mut self.last_rx,
        )? {
            self.flush_pipe = true;
        }
        let mut tmp = [0u8; 8192];
        loop {
            let space = MAX_BUF.saturating_sub(self.in_buf.len());
            if space == 0 {
                return Err("receive buffer full".into());
            }
            let limit = space.min(tmp.len());
            match self.stream.read(&mut tmp[..limit]) {
                Ok(0) => return Err("client closed the connection".into()),
                Ok(n) => {
                    self.in_buf.extend_from_slice(&tmp[..n]);
                    if parse_frames(
                        &mut self.in_buf,
                        &mut self.out_buf,
                        &mut self.expected_seq,
                        &mut self.last_rx,
                    )? {
                        self.flush_pipe = true;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(format!("socket read: {e}")),
            }
        }
    }

    /// Scarta il PCM rimasto nella pipe verso paplay (solo byte allineati a 4 B,
    /// perché le scritture sono intere e il buffer letto è multiplo di 4).
    fn drain_pipe(&mut self) {
        let Some(drain) = self.drain.as_mut() else {
            return;
        };
        let mut buf = [0u8; 4096];
        loop {
            match drain.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }

    fn drain_to_paplay(&mut self) -> Result<(), String> {
        if self.flush_pipe {
            let now = Instant::now();
            if now.duration_since(self.drop_log) >= Duration::from_secs(10) {
                eprintln!("audiolink recv: audio backlog dropped to stay in real time");
                self.drop_log = now;
            }
            self.last_drop = Some(now);
            self.stall_since.get_or_insert(now);
            self.flush_pipe = false;
            self.drain_pipe();
        }
        while !self.out_buf.is_empty() {
            match self.stdin.write(&self.out_buf) {
                Ok(0) => return Err("paplay no longer accepts data".into()),
                Ok(n) => {
                    self.out_buf.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(format!("write to paplay: {e}")),
            }
        }
        Ok(())
    }
}

struct HandshakeGuard(Arc<AtomicUsize>);

impl Drop for HandshakeGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn poll_fds(fds: &mut [libc::pollfd], timeout: Duration) -> io::Result<i32> {
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    loop {
        // SAFETY: `fds` è un slice valido di lunghezza `fds.len()`.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        return Ok(r);
    }
}

pub fn run(args: &RecvArgs) -> Result<(), Box<dyn std::error::Error>> {
    let default_listen = format!("127.0.0.1:{}", net::DEFAULT_PORT);
    let listen = args.listen.as_deref().unwrap_or(&default_listen);
    let token = config::load_token(&args.token_file)?;
    let mut signals = SignalPipe::install()?;
    // Evita che un crash lasci il token nei core dump.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };

    let listener = net::bind(listen)?;
    listener.set_nonblocking(true)?;
    // Backlog modesto: limita la coda di connessioni pre-auth.
    unsafe { libc::listen(listener.as_raw_fd(), 8) };
    eprintln!("audiolink recv: listening on {listen}");

    let (tx, rx): (
        Sender<Result<(TcpStream, [u8; 32]), ()>>,
        Receiver<Result<(TcpStream, [u8; 32]), ()>>,
    ) = mpsc::channel();
    let handshakes = Arc::new(AtomicUsize::new(0));
    let mut session: Option<Session> = None;
    let mut last_promotion = Instant::now() - REPLACE_MIN_GAP;
    let mut auth_fail_log = Instant::now() - Duration::from_secs(10);

    loop {
        if signals.stop_requested() {
            break;
        }

        // Raccoglie gli esiti degli handshake terminati.
        while let Ok(res) = rx.try_recv() {
            match res {
                Ok((mut stream, proof)) => {
                    if last_promotion.elapsed() < REPLACE_MIN_GAP {
                        net::send_error(&mut stream, proto::ERR_SUPERSEDED);
                        continue;
                    }
                    let sink = match &args.sink {
                        Some(s) => match pulse::validate_name(s) {
                            Ok(()) => s.clone(),
                            Err(e) => {
                                eprintln!("audiolink recv: {e}");
                                net::send_error(&mut stream, proto::ERR_SINK);
                                continue;
                            }
                        },
                        None => match pulse::default_sink() {
                            Ok(s) => s,
                            Err(e) => {
                                eprintln!("audiolink recv: {e}");
                                net::send_error(&mut stream, proto::ERR_SINK);
                                continue;
                            }
                        },
                    };
                    // Prima termina la sessione precedente, poi avvia il nuovo paplay.
                    if let Some(mut old) = session.take() {
                        old.stop();
                    }
                    match Session::new(stream, &sink) {
                        Ok(mut s) => {
                            // Solo ora il sender riceve AUTH_OK e inizia a catturare:
                            // paplay è già pronto e non si forma arretrato audio.
                            if let Err(e) = net::send_auth_ok(&mut s.stream, &proof) {
                                eprintln!("audiolink recv: sending AUTH_OK failed ({e})");
                                s.stop();
                                continue;
                            }
                            if let Err(e) = s.stream.set_nonblocking(true) {
                                eprintln!("audiolink recv: non-blocking socket: {e}");
                                s.stop();
                                continue;
                            }
                            eprintln!("audiolink recv: session active on sink {sink}");
                            session = Some(s);
                            last_promotion = Instant::now();
                        }
                        Err(e) => eprintln!("audiolink recv: cannot start paplay: {e}"),
                    }
                }
                Err(()) => {
                    if auth_fail_log.elapsed() >= Duration::from_secs(10) {
                        eprintln!("audiolink recv: connection refused (auth or protocol)");
                        auth_fail_log = Instant::now();
                    }
                }
            }
        }

        // Accept non bloccante, con limite di handshake concorrenti.
        match listener.accept() {
            Ok((mut stream, _peer)) => {
                if handshakes.fetch_add(1, Ordering::SeqCst) >= MAX_HANDSHAKES {
                    handshakes.fetch_sub(1, Ordering::SeqCst);
                } else if let Err(e) = net::configure(&stream) {
                    handshakes.fetch_sub(1, Ordering::SeqCst);
                    eprintln!("audiolink recv: socket configuration failed: {e}");
                } else {
                    let tx = tx.clone();
                    let guard = HandshakeGuard(Arc::clone(&handshakes));
                    let token = token;
                    thread::spawn(move || {
                        let _guard = guard;
                        let res = net::server_verify(&mut stream, &token)
                            .map(|proof| (stream, proof))
                            .map_err(|_| ());
                        let _ = tx.send(res);
                    });
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) if matches!(e.raw_os_error(), Some(libc::EMFILE) | Some(libc::ENFILE)) => {
                eprintln!("audiolink recv: too many file descriptors, waiting");
                thread::sleep(Duration::from_millis(300));
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => eprintln!("audiolink recv: accept: {e}"),
        }

        // Elabora la sessione attiva (I/O non bloccante + watchdog) prima di poll.
        let mut drop_session: Option<String> = None;
        if let Some(s) = session.as_mut() {
            if s.child.try_wait().ok().flatten().is_some() {
                drop_session = Some("paplay exited".into());
            } else {
                if let Err(e) = s.drain_socket() {
                    drop_session = Some(e);
                }
                if drop_session.is_none() {
                    if let Err(e) = s.drain_to_paplay() {
                        drop_session = Some(e);
                    }
                }
                if drop_session.is_none() && s.last_rx.elapsed() > net::SESSION_IDLE_TIMEOUT {
                    drop_session = Some("no audio frames received".into());
                }
                // Se gli scarti si susseguono per IO_TIMEOUT, paplay non sta
                // drenando: chiudi la sessione così il sender riparte pulito.
                if let Some(t) = s.last_drop {
                    if t.elapsed() > Duration::from_millis(500) {
                        s.last_drop = None;
                        s.stall_since = None;
                    }
                }
                if drop_session.is_none()
                    && s.stall_since
                        .is_some_and(|t| t.elapsed() > net::IO_TIMEOUT)
                {
                    drop_session = Some("paplay is not draining data".into());
                }
            }
        }
        if let Some(reason) = drop_session {
            eprintln!("audiolink recv: session closed ({reason})");
            if let Some(mut s) = session.take() {
                s.stop();
            }
        }

        // Attende eventi su signal, listener e sessione attiva.
        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(4);
        fds.push(libc::pollfd {
            fd: signals.fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        fds.push(libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        if let Some(s) = &session {
            fds.push(libc::pollfd {
                fd: s.stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            if !s.out_buf.is_empty() {
                fds.push(libc::pollfd {
                    fd: s.stdin.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                });
            }
        }
        if let Err(e) = poll_fds(&mut fds, TICK) {
            eprintln!("audiolink recv: poll: {e}");
            break;
        }
    }

    if let Some(mut s) = session.take() {
        s.stop();
    }
    eprintln!("audiolink recv: exiting");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_frames_scarta_pcm_vecchio_e_tiene_il_recente() {
        let mut in_buf = Vec::new();
        for seq in 0..10u32 {
            let payload = vec![seq as u8; 1920];
            proto::write_frame(&mut in_buf, proto::KIND_AUDIO, &payload, seq).unwrap();
        }
        let mut out_buf = Vec::new();
        let mut expected_seq = 0u32;
        let mut last_rx = Instant::now() - Duration::from_secs(1);

        let dropped =
            parse_frames(&mut in_buf, &mut out_buf, &mut expected_seq, &mut last_rx).unwrap();
        assert!(dropped, "deve segnalare lo scarto del PCM vecchio");
        assert!(in_buf.is_empty());
        assert_eq!(expected_seq, 10);
        assert!(out_buf.len() <= MAX_PENDING_PCM, "coda {MAX_PENDING_PCM} superata");
        assert_eq!(out_buf.len(), 2 * 1920);
        assert_eq!(&out_buf[..1920], &vec![8u8; 1920][..]);
        assert_eq!(&out_buf[1920..], &vec![9u8; 1920][..]);
        assert!(last_rx.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn parse_frames_conserva_frame_parziale() {
        let mut full = Vec::new();
        proto::write_frame(&mut full, proto::KIND_AUDIO, &[0xABu8; 1920], 0).unwrap();
        let cut = HEADER_LEN + 100;
        let mut in_buf = full[..cut].to_vec();
        let mut out_buf = Vec::new();
        let mut expected_seq = 0u32;
        let mut last_rx = Instant::now();

        assert!(
            !parse_frames(&mut in_buf, &mut out_buf, &mut expected_seq, &mut last_rx).unwrap()
        );
        assert!(out_buf.is_empty());
        assert_eq!(in_buf.len(), cut);

        in_buf.extend_from_slice(&full[cut..]);
        assert!(
            !parse_frames(&mut in_buf, &mut out_buf, &mut expected_seq, &mut last_rx).unwrap()
        );
        assert!(in_buf.is_empty());
        assert_eq!(expected_seq, 1);
        assert_eq!(out_buf, vec![0xABu8; 1920]);
    }

    #[test]
    fn parse_frames_rifiuta_sequence_non_consecutiva() {
        let mut in_buf = Vec::new();
        proto::write_frame(&mut in_buf, proto::KIND_AUDIO, &[0u8; 1920], 0).unwrap();
        proto::write_frame(&mut in_buf, proto::KIND_AUDIO, &[0u8; 1920], 2).unwrap();
        let mut out_buf = Vec::new();
        let mut expected_seq = 0u32;
        let mut last_rx = Instant::now();
        let err = parse_frames(&mut in_buf, &mut out_buf, &mut expected_seq, &mut last_rx)
            .unwrap_err();
        assert!(err.contains("sequence number"), "{err}");
    }
}
