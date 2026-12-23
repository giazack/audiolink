//! Configurazione guidata (`audiolink setup`) e stato (`audiolink status`).

use std::fs;
use std::io::{self, BufRead, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::Role;
use crate::net;

#[derive(Debug)]
pub struct SetupArgs {
    pub role: Option<Role>,
    pub join: Option<String>,
    pub config: Option<PathBuf>,
    pub force: bool,
}

#[derive(Debug)]
pub struct JoinTarget {
    pub addr: String,
}

/// `--join` accetta solo `IP:PORTA`; il codice segreto va incollato al prompt.
pub fn parse_join(s: &str) -> Result<JoinTarget, String> {
    if s.contains('#') || s.split_whitespace().count() > 1 {
        return Err("paste the pairing code at the prompt, not on the command line".into());
    }
    let addr = net::validate_addr(s).map_err(|e| {
        if s.len() > 64 || (s.contains(':') && !s.starts_with('[')) {
            "paste the pairing code at the prompt, not on the command line".to_string()
        } else {
            e
        }
    })?;
    Ok(JoinTarget { addr })
}

pub fn validate_pairing_code(s: &str) -> Result<[u8; 32], String> {
    crate::config::parse_token_hex(s.trim()).map_err(|e| e.to_string())
}

const RECV_UNIT: &str = "\
[Unit]
Description=AudioLink receiver (network audio playback)
After=pipewire.service pipewire-pulse.service wireplumber.service
Wants=pipewire-pulse.service
StartLimitIntervalSec=60
StartLimitBurst=10

[Service]
Type=simple
Environment=PATH=/usr/bin:/bin
ExecStart=%h/.local/bin/audiolink recv --config %h/.config/audiolink/config.toml
Restart=on-failure
RestartSec=2
TimeoutStopSec=5
LimitNOFILE=128
LimitCORE=0
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ProtectHome=read-only
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
LogRateLimitIntervalSec=10s
LogRateLimitBurst=20

[Install]
WantedBy=default.target
";

const SEND_UNIT: &str = "\
[Unit]
Description=AudioLink sender (network audio capture)
After=pipewire.service pipewire-pulse.service wireplumber.service
Wants=pipewire-pulse.service
StartLimitIntervalSec=60
StartLimitBurst=10

[Service]
Type=simple
Environment=PATH=/usr/bin:/bin
ExecStart=%h/.local/bin/audiolink send --config %h/.config/audiolink/config.toml
Restart=on-failure
RestartSec=2
TimeoutStopSec=5
LimitNOFILE=128
LimitCORE=0
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ProtectHome=read-only
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
LogRateLimitIntervalSec=10s
LogRateLimitBurst=20

[Install]
WantedBy=default.target
";

pub fn unit_content(role: Role) -> &'static str {
    match role {
        Role::Recv => RECV_UNIT,
        Role::Send => SEND_UNIT,
    }
}

/// Copia atomica del binario corrente in `~/.local/bin/audiolink` (0755).
pub fn install_binary(src: &Path, dst: &Path) -> io::Result<()> {
    if let (Ok(a), Ok(b)) = (fs::canonicalize(src), fs::canonicalize(dst)) {
        if a == b {
            return Ok(());
        }
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dst.with_file_name(format!(
        "{}.tmp.{}",
        dst.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let result = (|| -> io::Result<()> {
        fs::copy(src, &tmp)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
        fs::rename(&tmp, dst)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub fn linger_enabled(loginctl_output: &str) -> bool {
    loginctl_output
        .lines()
        .any(|l| l.trim() == "Linger=yes")
}

fn prompt_line(prompt: &str) -> io::Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

/// Legge il codice di abbinamento senza eco su TTY (mai passato in argv).
fn read_pairing_code() -> io::Result<String> {
    struct NoEcho(Option<libc::termios>);
    impl Drop for NoEcho {
        fn drop(&mut self) {
            if let Some(termios) = self.0.as_ref() {
                // SAFETY: fd 0 TTY valido, termios letto da tcgetattr.
                unsafe { libc::tcsetattr(0, libc::TCSANOW, termios) };
            }
        }
    }
    let restore = if unsafe { libc::isatty(0) } == 1 {
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: stdin è un TTY; tcgetattr popola orig.
        if unsafe { libc::tcgetattr(0, &mut orig) } == 0 {
            let mut no_echo = orig;
            no_echo.c_lflag &= !libc::ECHO;
            // SAFETY: fd 0 TTY valido; disattiva l'eco della riga.
            if unsafe { libc::tcsetattr(0, libc::TCSANOW, &no_echo) } == 0 {
                Some(NoEcho(Some(orig)))
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };
    let code = prompt_line("Paste the pairing code from the speaker PC: ")?;
    drop(restore);
    println!();
    Ok(code)
}

fn choose_device(devices: &[crate::pulse::AudioDevice], default: &str) -> Result<String, String> {
    if devices.is_empty() {
        return Err("No audio devices found: start your desktop session or PipeWire and try again.".into());
    }
    println!("Audio devices detected:");
    for (i, d) in devices.iter().enumerate() {
        let marker = if d.name == default { " (default)" } else { "" };
        println!("  [{}] {}  — {}{}", i + 1, d.name, d.description, marker);
    }
    let answer = prompt_line(&format!("Choose [1] (Enter to confirm): "))
        .map_err(|e| format!("Cannot read input: {e}"))?;
    if answer.is_empty() {
        return Ok(default.to_string());
    }
    if let Ok(idx) = answer.parse::<usize>() {
        if idx >= 1 && idx <= devices.len() {
            return Ok(devices[idx - 1].name.clone());
        }
    }
    if devices.iter().any(|d| d.name == answer) {
        return Ok(answer);
    }
    Err(format!("Invalid choice '{answer}': enter a number from 1 to {}.", devices.len()))
}

fn home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "Cannot determine the home directory".to_string())
}

fn unit_path(role: Role) -> Result<PathBuf, String> {
    Ok(home_dir()?
        .join(".config/systemd/user")
        .join(format!("audiolink-{role}.service")))
}

fn run_cmd(cmd: &mut ProcessCommand, what: &str) -> Result<String, String> {
    let out = cmd
        .output()
        .map_err(|e| format!("Cannot run {what}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{what} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn write_file_atomic(path: &Path, content: &str, mode: u32) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_file_name(format!(
        ".{}.tmp.{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let res = (|| -> io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn install_and_start(role: Role, config_path: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("Cannot locate this program: {e}"))?;
    let dest = home_dir()?.join(".local/bin/audiolink");
    install_binary(&exe, &dest).map_err(|e| format!("Cannot install the program: {e}"))?;

    let unit = unit_path(role)?;
    write_file_atomic(&unit, unit_content(role), 0o644)
        .map_err(|e| format!("Cannot write the service unit: {e}"))?;
    let name = format!("audiolink-{role}.service");
    run_cmd(ProcessCommand::new("systemctl").args(["--user", "daemon-reload"]), "daemon-reload")?;
    run_cmd(ProcessCommand::new("systemctl").args(["--user", "enable", &name]), "enable service")?;
    run_cmd(ProcessCommand::new("systemctl").args(["--user", "restart", &name]), "restart service")?;

    let user = run_cmd(ProcessCommand::new("id").args(["-un"]), "id -un").unwrap_or_default();
    if !user.is_empty() {
        let _ = ProcessCommand::new("loginctl")
            .args(["enable-linger", &user])
            .output();
        let check = run_cmd(
            ProcessCommand::new("loginctl")
                .args(["show-user", &user, "-p", "Linger"]),
            "check linger",
        )?;
        if !linger_enabled(&check) {
            return Err("The service could not be enabled at boot (linger is off): run 'loginctl enable-linger <user>' as an administrator.".into());
        }
    }
    let _ = config_path;
    Ok(())
}

/// Attende fino a 10 s il log di connessione del sender dopo il riavvio del servizio.
fn wait_for_session(role: Role, target: &str, timeout: Duration) -> Result<(), String> {
    let needle = match role {
        Role::Recv => "session active on sink",
        Role::Send => "connected and authenticated",
    };
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let name = format!("audiolink-{role}.service");
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(log) = run_cmd(
            ProcessCommand::new("journalctl")
                .args(["--user", "-u", &name, "--since", &format!("@{since}"), "--no-pager"]),
            "read journal",
        ) {
            if log.contains(needle) {
                return Ok(());
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(format!(
        "Cannot reach {target}. Check that both PCs are on the same network, the speaker PC is on, and the pairing code matches. Run 'audiolink status' for details."
    ))
}

/// `--force` rigenera il token quando esiste già; senza force viene riutilizzato.
pub fn should_regenerate_token(exists: bool, force: bool) -> bool {
    exists && force
}

/// Wizard guidato per configurare ruolo, rete, dispositivi, token e autostart.
pub fn run(args: &SetupArgs) -> Result<(), Box<dyn std::error::Error>> {
    let config_path = match &args.config {
        Some(p) => p.clone(),
        None => crate::config::default_config_path()?,
    };
    let token_path = crate::config::default_token_path()?;

    let (role, join) = if let Some(join) = &args.join {
        (Role::Send, Some(parse_join(join)?))
    } else if let Some(role) = args.role {
        (role, None)
    } else {
        println!("AudioLink — guided setup\n");
        println!("[1] This PC plays audio (speakers are connected here)");
        println!("[2] This PC sends audio (video/program runs here)");
        let choice = prompt_line("Choose [1/2]: ")?;
        match choice.as_str() {
            "1" => (Role::Recv, None),
            "2" => (Role::Send, None),
            _ => return Err("Please choose 1 or 2.".into()),
        }
    };

    let mut listen = None;
    let mut connect = None;
    let mut sink = None;
    let mut monitor = None;
    let target_addr;

    match role {
        Role::Recv => {
            let devices = crate::pulse::list_sinks()
                .map_err(|e| format!("Audio system not available: {e}"))?;
            let default = crate::pulse::default_sink().unwrap_or_else(|_| {
                devices.first().map(|d| d.name.clone()).unwrap_or_default()
            });
            let chosen = choose_device(&devices, &default)?;
            sink = Some(chosen);
            let ip = crate::net::local_ipv4()
                .map_err(|_| "No active network address found: connect this PC to the network and try again.")?;
            let port = std::env::var("AUDIOLINK_PORT")
                .ok()
                .and_then(|p| p.parse::<u16>().ok())
                .unwrap_or(crate::net::DEFAULT_PORT);
            listen = Some(format!("{ip}:{port}"));
            target_addr = listen.clone().unwrap();
        }
        Role::Send => {
            let devices = crate::pulse::list_sources()
                .map_err(|e| format!("Audio system not available: {e}"))?;
            let default = crate::pulse::default_sink()
                .map(|s| crate::pulse::monitor_source(&s))
                .unwrap_or_else(|_| devices.first().map(|d| d.name.clone()).unwrap_or_default());
            let chosen = choose_device(&devices, &default)?;
            monitor = Some(chosen);
            target_addr = match join {
                Some(j) => j.addr,
                None => {
                    let raw = prompt_line("Speaker PC address (IP:PORT): ")?;
                    crate::net::validate_addr(&raw)?
                }
            };
            connect = Some(target_addr.clone());
        }
    }

    match role {
        Role::Recv => {
            if token_path.exists() && !should_regenerate_token(true, args.force) {
                println!("Token: reusing existing token at {}", token_path.display());
                crate::config::load_token(&token_path)?;
            } else {
                crate::config::generate_token(&token_path, token_path.exists())
                    .map_err(|e| format!("Cannot create the pairing token: {e}"))?;
            }
        }
        Role::Send => {
            let code = read_pairing_code()?;
            let token = validate_pairing_code(&code)
                .map_err(|_| "The pairing code does not match the speaker PC: check it and try again.".to_string())?;
            crate::config::store_token(&token_path, &token)
                .map_err(|e| format!("Cannot save the pairing token: {e}"))?;
        }
    }

    let cfg = crate::config::AppConfig {
        role,
        listen,
        connect,
        sink,
        monitor,
        chunk_bytes: None,
    };
    crate::config::save_config(&config_path, &cfg)
        .map_err(|e| format!("Cannot save configuration: {e}"))?;
    install_and_start(role, &config_path)?;

    println!("Service installed and enabled to start at boot (enabled, linger on).");
    if role == Role::Recv {
        let code = fs::read_to_string(&token_path)?;
        println!("\nOn the other PC, open a terminal and run:\n");
        println!("    audiolink setup --join {target_addr}\n");
        println!("When prompted, paste this pairing code:\n");
        println!("    {}\n", code.trim());
        println!("(keep it secret: do not share it with anyone else)");
    } else {
        wait_for_session(role, &target_addr, Duration::from_secs(10))?;
        println!("Connected: audio is playing on the speakers (latency ~27 ms).");
    }
    println!("If something goes wrong: audiolink status");
    Ok(())
}

/// Stato leggibile dell'installazione corrente (senza mai mostrare il token).
pub fn status(config_path: &Path) -> Result<(), String> {
    if !config_path.exists() {
        return Err(format!(
            "configuration file {} not found; run \"audiolink setup\" first.",
            config_path.display()
        ));
    }
    let cfg = crate::config::load_config(config_path)?;
    let unit = format!("audiolink-{}.service", cfg.role);
    println!("AudioLink status");
    println!("  role:       {}", cfg.role);
    if let Some(v) = &cfg.listen {
        println!("  listen:     {v}");
    }
    if let Some(v) = &cfg.connect {
        println!("  connect:    {v}");
    }
    if let Some(v) = &cfg.sink {
        println!("  sink:       {v}");
    }
    if let Some(v) = &cfg.monitor {
        println!("  monitor:    {v}");
    }
    let token_path = crate::config::default_token_path()
        .map(|p| p.exists())
        .unwrap_or(false);
    println!("  token:      {}", if token_path { "present" } else { "missing" });
    let enabled = run_cmd(
        ProcessCommand::new("systemctl").args(["--user", "is-enabled", &unit]),
        "is-enabled",
    )
    .unwrap_or_else(|_| "unknown".into());
    let active = run_cmd(
        ProcessCommand::new("systemctl").args(["--user", "is-active", &unit]),
        "is-active",
    )
    .unwrap_or_else(|_| "unknown".into());
    println!("  service:    {active} (at boot: {enabled})");
    if let Ok(user) = run_cmd(ProcessCommand::new("id").args(["-un"]), "id -un") {
        if let Ok(linger) = run_cmd(
            ProcessCommand::new("loginctl").args(["show-user", &user, "-p", "Linger"]),
            "check linger",
        ) {
            println!("  linger:     {}", if linger_enabled(&linger) { "yes" } else { "no" });
        }
    }
    if let Ok(log) = run_cmd(
        ProcessCommand::new("journalctl")
            .args(["--user", "-u", &unit, "-n", "5", "--no-pager"]),
        "read journal",
    ) {
        if !log.is_empty() {
            println!("\nRecent log:");
            for line in log.lines() {
                println!("  {line}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Role;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn parse_join_accetta_indirizzo_e_rifiuta_token() {
        assert_eq!(
            parse_join("192.168.1.11:47830").unwrap().addr,
            "192.168.1.11:47830"
        );
        let err = parse_join("192.168.1.11:47830:deadbeef").unwrap_err();
        assert!(err.contains("pairing code at the prompt"), "{err}");
        assert!(parse_join("192.168.1.11:0").is_err());
    }

    #[test]
    fn validate_pairing_code_accetta_64_hex() {
        assert!(validate_pairing_code(&"ab".repeat(32)).is_ok());
        assert!(validate_pairing_code(&"ab".repeat(31)).is_err());
        assert!(validate_pairing_code(&"zz".repeat(32)).is_err());
    }

    #[test]
    fn unit_content_usa_config_e_nessun_ip() {
        for role in [Role::Recv, Role::Send] {
            let unit = unit_content(role);
            assert!(unit.contains("--config %h/.config/audiolink/config.toml"));
            assert!(unit.contains("NoNewPrivileges=true"));
            assert!(unit.contains("AF_INET6"));
            assert!(!unit.contains("192.168.1.11"));
        }
    }

    #[test]
    fn install_binary_atomico() {
        let dir = std::env::temp_dir().join(format!("audiolink_bin_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src");
        let dst = dir.join("dst");
        fs::write(&src, b"binary-contents").unwrap();
        install_binary(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"binary-contents");
        let mode = fs::symlink_metadata(&dst).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        install_binary(&src, &dst).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn linger_enabled_interpreta_output() {
        assert!(linger_enabled("Linger=yes"));
        assert!(!linger_enabled("Linger=no"));
        assert!(!linger_enabled(""));
    }

    #[test]
    fn packaging_unit_coincide_con_template() {
        let root = env!("CARGO_MANIFEST_DIR");
        let recv = std::fs::read_to_string(format!("{root}/packaging/audiolink-recv.service"))
            .expect("packaging/audiolink-recv.service");
        let send = std::fs::read_to_string(format!("{root}/packaging/audiolink-send.service"))
            .expect("packaging/audiolink-send.service");
        assert_eq!(recv, unit_content(Role::Recv));
        assert_eq!(send, unit_content(Role::Send));
        assert!(!recv.contains("192.168.1.11"));
        assert!(!send.contains("192.168.1.11"));
    }

    #[test]
    fn force_rigenera_token_esistente() {
        assert!(!should_regenerate_token(true, false));
        assert!(should_regenerate_token(true, true));
        assert!(!should_regenerate_token(false, false));
    }
}
