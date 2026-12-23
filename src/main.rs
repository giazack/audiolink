//! AudioLink — invia l'audio di sistema di un PC a un altro PC sulla LAN.
//!
//! Uso tipico:
//!   Speaker PC:  audiolink setup
//!   Source PC:   audiolink setup --join <SPEAKER_IP>:47830

use audiolink::{config, net, recv, send, setup};

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

const VERSION: &str = env!("CARGO_PKG_VERSION");

enum Command {
    Setup(setup::SetupArgs),
    Status { config: Option<PathBuf> },
    Send(send::SendArgs),
    Recv(recv::RecvArgs),
    TokenGenerate { path: PathBuf, force: bool },
    Help,
    Version,
}

fn usage() -> &'static str {
    "\
AudioLink — stream system audio over a LAN (s16le 48 kHz stereo)

Quick start on both PCs: audiolink setup

Commands:
  setup            Guided configuration (role, network, audio device, token, autostart)
  status           Show service and connection status
  send             Capture local system audio and send it to the receiver
  recv             Receive audio and play it on the speakers
  token generate   Generate the shared token (~/.config/audiolink/token)

Options for setup:
  --role recv|send  Role of this PC (omit for an interactive menu)
  --join ADDR       Join a speaker PC at IP:PORT (the pairing code is prompted)
  --config PATH     Configuration file (default ~/.config/audiolink/config.toml)
  --force           Regenerate an existing pairing token and configuration

Options for send:
  --connect ADDR        Receiver address (default 127.0.0.1:47830)
  --token-file PATH     Token file (default ~/.config/audiolink/token)
  --config PATH         Configuration file
  --monitor NAME        Monitor source to capture (default <default sink>.monitor)
  --chunk-bytes N       Bytes per audio frame, multiple of 4 (default 1920 = 10 ms)

Options for recv:
  --listen ADDR         Listen address (default 127.0.0.1:47830)
  --token-file PATH     Token file
  --config PATH         Configuration file
  --sink NAME           Playback sink (default default sink)

Options for status:
  --config PATH         Configuration file

Options for token generate:
  --token-file PATH     Token file
  --force               Regenerate an existing token

General options: --help, --version
"
}

enum Arg {
    Word(String),
    Flag(String, Option<String>),
}

struct Parser {
    args: std::vec::IntoIter<String>,
}

impl Parser {
    fn new(args: impl Iterator<Item = String>) -> Self {
        Self {
            args: args.collect::<Vec<_>>().into_iter(),
        }
    }

    fn next(&mut self) -> Result<Option<Arg>, String> {
        let Some(arg) = self.args.next() else {
            return Ok(None);
        };
        if let Some(rest) = arg.strip_prefix("--") {
            if let Some((name, value)) = rest.split_once('=') {
                return Ok(Some(Arg::Flag(format!("--{name}"), Some(value.to_string()))));
            }
            return Ok(Some(Arg::Flag(arg, None)));
        }
        if arg.starts_with('-') {
            return Err(format!("unknown option: {arg}"));
        }
        Ok(Some(Arg::Word(arg)))
    }

    fn value(&mut self, flag: &str, inline: Option<String>, seen: &mut bool) -> Result<String, String> {
        if *seen {
            return Err(format!("duplicate option: {flag}"));
        }
        *seen = true;
        match inline {
            Some(v) => Ok(v),
            None => match self.args.next() {
                Some(v) if !v.starts_with('-') => Ok(v),
                _ => Err(format!("{flag} requires a value")),
            },
        }
    }
}

fn parse(args: impl Iterator<Item = String>) -> Result<Command, String> {
    let mut it = Parser::new(args);
    let cmd = match it.next()? {
        None => return Ok(Command::Help),
        Some(Arg::Word(w)) => match w.as_str() {
            "help" => return Ok(Command::Help),
            "setup" | "status" | "send" | "recv" | "token" => w,
            other => return Err(format!("unknown subcommand: {other}")),
        },
        Some(Arg::Flag(f, _)) if f == "--help" || f == "-h" => return Ok(Command::Help),
        Some(Arg::Flag(f, _)) if f == "--version" || f == "-V" => return Ok(Command::Version),
        Some(Arg::Flag(f, _)) => return Err(format!("invalid option: {f}")),
    };

    if cmd == "token" {
        match it.next()? {
            Some(Arg::Word(w)) if w == "generate" => {}
            _ => return Err("usage: audiolink token generate [--token-file PATH] [--force]".into()),
        }
    }

    let mut connect: Option<String> = None;
    let mut listen: Option<String> = None;
    let mut token_file: Option<PathBuf> = None;
    let mut config_file: Option<PathBuf> = None;
    let mut monitor: Option<String> = None;
    let mut sink: Option<String> = None;
    let mut chunk_bytes: Option<usize> = None;
    let mut role: Option<config::Role> = None;
    let mut join: Option<String> = None;
    let mut force = false;
    let mut seen_connect = false;
    let mut seen_listen = false;
    let mut seen_token = false;
    let mut seen_config = false;
    let mut seen_monitor = false;
    let mut seen_sink = false;
    let mut seen_chunk = false;
    let mut seen_role = false;
    let mut seen_join = false;
    let mut seen_force = false;

    while let Some(arg) = it.next()? {
        if matches!(&arg, Arg::Flag(f, _) if f == "--help" || f == "-h") {
            return Ok(Command::Help);
        }
        let (flag, inline) = match arg {
            Arg::Flag(f, v) => (f, v),
            Arg::Word(w) => return Err(format!("unexpected argument: {w}")),
        };
        match flag.as_str() {
            "--role" if cmd == "setup" => {
                let v = it.value(&flag, inline, &mut seen_role)?;
                role = Some(v.parse().map_err(|_| "invalid role (expected recv or send)".to_string())?);
            }
            "--join" if cmd == "setup" => {
                join = Some(it.value(&flag, inline, &mut seen_join)?);
            }
            "--config" => {
                config_file = Some(PathBuf::from(it.value(&flag, inline, &mut seen_config)?));
            }
            "--connect" if cmd == "send" => {
                let v = it.value(&flag, inline, &mut seen_connect)?;
                connect = Some(net::validate_addr(&v)?);
            }
            "--listen" if cmd == "recv" => {
                let v = it.value(&flag, inline, &mut seen_listen)?;
                listen = Some(net::validate_addr(&v)?);
            }
            "--monitor" if cmd == "send" => {
                monitor = Some(it.value(&flag, inline, &mut seen_monitor)?);
            }
            "--sink" if cmd == "recv" => {
                sink = Some(it.value(&flag, inline, &mut seen_sink)?);
            }
            "--chunk-bytes" if cmd == "send" => {
                let v = it.value(&flag, inline, &mut seen_chunk)?;
                chunk_bytes = Some(v.parse().map_err(|_| "--chunk-bytes must be a number".to_string())?);
            }
            "--token-file" if cmd != "status" => {
                token_file = Some(PathBuf::from(it.value(&flag, inline, &mut seen_token)?));
            }
            "--force" if cmd == "token" || cmd == "setup" => {
                if seen_force {
                    return Err("duplicate option: --force".into());
                }
                seen_force = true;
                if inline.is_some() {
                    return Err("--force does not take a value".into());
                }
                force = true;
            }
            other => return Err(format!("invalid option for '{cmd}': {other}")),
        }
    }

    let default_token = || {
        config::default_token_path()
            .unwrap_or_else(|_| PathBuf::from("token"))
    };

    match cmd.as_str() {
        "setup" => Ok(Command::Setup(setup::SetupArgs {
            role,
            join,
            config: config_file,
            force,
        })),
        "status" => Ok(Command::Status { config: config_file }),
        "send" => Ok(Command::Send(send::SendArgs {
            connect,
            token_file: token_file.unwrap_or_else(default_token),
            monitor,
            chunk_bytes,
            config: config_file,
        })),
        "recv" => Ok(Command::Recv(recv::RecvArgs {
            listen,
            token_file: token_file.unwrap_or_else(default_token),
            sink,
            config: config_file,
        })),
        "token" => Ok(Command::TokenGenerate {
            path: token_file.unwrap_or_else(default_token),
            force,
        }),
        _ => unreachable!(),
    }
}

fn resolve_send(mut args: send::SendArgs) -> Result<send::SendArgs, String> {
    if let Some(path) = args
        .config
        .clone()
        .or_else(|| config::default_config_path().ok().filter(|p| p.exists()))
    {
        let cfg = config::load_config(&path)?;
        if cfg.role != config::Role::Send {
            return Err(format!(
                "configuration in {} has role '{}', expected 'send'",
                path.display(),
                cfg.role
            ));
        }
        args = config::apply_config_send(args, &cfg);
    }
    Ok(args)
}

fn resolve_recv(mut args: recv::RecvArgs) -> Result<recv::RecvArgs, String> {
    if let Some(path) = args
        .config
        .clone()
        .or_else(|| config::default_config_path().ok().filter(|p| p.exists()))
    {
        let cfg = config::load_config(&path)?;
        if cfg.role != config::Role::Recv {
            return Err(format!(
                "configuration in {} has role '{}', expected 'recv'",
                path.display(),
                cfg.role
            ));
        }
        args = config::apply_config_recv(args, &cfg);
    }
    Ok(args)
}

fn main() -> ExitCode {
    // Prima di caricare il token: impedisce il dump della memoria in caso di crash.
    // SAFETY: prctl con argomenti interi, nessun puntatore.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };

    let cmd = match parse(env::args().skip(1)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("audiolink: {e}\n");
            eprint!("{}", usage());
            return ExitCode::from(2);
        }
    };

    let result: Result<(), Box<dyn std::error::Error>> = match cmd {
        Command::Help => {
            print!("{}", usage());
            return ExitCode::SUCCESS;
        }
        Command::Version => {
            println!("audiolink {VERSION}");
            return ExitCode::SUCCESS;
        }
        Command::TokenGenerate { path, force } => config::generate_token(&path, force)
            .map_err(|e| -> Box<dyn std::error::Error> { e.to_string().into() }),
        Command::Setup(args) => setup::run(&args),
        Command::Status { config: cfg_opt } => {
            let path = cfg_opt.or_else(|| config::default_config_path().ok());
            match path {
                Some(p) => setup::status(&p).map_err(|e| e.into()),
                None => Err("cannot determine the home directory".into()),
            }
        }
        Command::Send(args) => resolve_send(args)
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })
            .and_then(|a| send::run(&a).map_err(|e| e.to_string().into())),
        Command::Recv(args) => resolve_recv(args)
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })
            .and_then(|a| recv::run(&a).map_err(|e| e.to_string().into())),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("audiolink: {e}");
            ExitCode::FAILURE
        }
    }
}
