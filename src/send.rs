//! Sender (`audiolink send`): cattura l'audio di sistema e lo invia al ricevitore.

use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Child, ChildStdout};
use std::time::{Duration, Instant};

use crate::config;
use crate::net;
use crate::proto::CHUNK_BYTES;
use crate::pulse;
use crate::signal::{self, SignalPipe};

#[derive(Debug, Clone)]
pub struct SendArgs {
    pub connect: Option<String>,
    pub token_file: PathBuf,
    pub monitor: Option<String>,
    pub chunk_bytes: Option<usize>,
    pub config: Option<PathBuf>,
}

impl Default for SendArgs {
    fn default() -> Self {
        Self {
            connect: None,
            token_file: config::default_token_path().unwrap_or_else(|_| PathBuf::from("token")),
            monitor: None,
            chunk_bytes: None,
            config: None,
        }
    }
}

const FILL_TIMEOUT: Duration = Duration::from_millis(250);
const POLL_SLICE_MS: i64 = 20;
const CAPTURE_STALL_RESTART: Duration = Duration::from_secs(2);

fn tv_ms(ms: i64) -> libc::timeval {
    libc::timeval {
        tv_sec: (ms / 1000) as libc::time_t,
        tv_usec: (ms % 1000) * 1000,
    }
}

fn sleep_interruptible(signals: &SignalPipe, dur: Duration) {
    let deadline = Instant::now() + dur;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        let ms = left.as_millis().min(i64::MAX as u128) as i64;
        match signal::fd_ready(signals.fd(), tv_ms(ms)) {
            Ok(true) | Err(_) => return,
            Ok(false) => {}
        }
    }
}

/// Riempie `buf` leggendo da `parec` entro FILL_TIMEOUT; i byte mancanti diventano
/// silenzio per tenere viva la sessione anche quando il sink sorgente è sospeso.
fn fill_chunk(stdout: &mut ChildStdout, buf: &mut [u8], signals: &SignalPipe) -> io::Result<bool> {
    let deadline = Instant::now() + FILL_TIMEOUT;
    let mut got = 0usize;
    while got < buf.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let slice_ms = ((left.as_millis() as i64).min(POLL_SLICE_MS)).max(1);
        match signal::fd_ready(signals.fd(), tv_ms(0)) {
            Ok(true) => return Ok(false),
            Ok(false) => {}
            Err(_) => return Ok(false),
        }
        match signal::fd_ready(stdout.as_raw_fd(), tv_ms(slice_ms)) {
            Ok(false) => continue,
            Ok(true) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
        match stdout.read(&mut buf[got..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "parec ha chiuso l'uscita",
                ));
            }
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    if got < buf.len() {
        buf[got..].fill(0);
    }
    Ok(got > 0)
}

struct Capture {
    child: Child,
    stdout: ChildStdout,
    monitor: String,
    no_data_since: Instant,
}

impl Capture {
    fn start(monitor: &str) -> io::Result<Self> {
        let mut child = pulse::spawn_parec(monitor)?;
        let stdout = match child.stdout.take() {
            Some(s) => s,
            None => {
                pulse::stop_child(&mut child, Duration::from_millis(500));
                return Err(io::Error::new(io::ErrorKind::Other, "parec has no stdout"));
            }
        };
        if let Err(e) = pulse::set_pipe_size(stdout.as_raw_fd(), pulse::CHILD_PIPE_BYTES) {
            pulse::stop_child(&mut child, Duration::from_millis(500));
            return Err(e);
        }
        Ok(Self {
            child,
            stdout,
            monitor: monitor.to_string(),
            no_data_since: Instant::now(),
        })
    }

    fn stop(&mut self) {
        pulse::stop_child(&mut self.child, Duration::from_millis(500));
    }
}

pub fn run(args: &SendArgs) -> Result<(), Box<dyn std::error::Error>> {
    let default_connect = format!("127.0.0.1:{}", net::DEFAULT_PORT);
    let connect = args.connect.as_deref().unwrap_or(&default_connect);
    let chunk_bytes = args.chunk_bytes.unwrap_or(CHUNK_BYTES);
    if chunk_bytes == 0
        || chunk_bytes % 4 != 0
        || chunk_bytes > crate::proto::MAX_PAYLOAD
    {
        return Err("chunk-bytes must be a multiple of 4 in 4..=8192".into());
    }
    let token = config::load_token(&args.token_file)?;
    let mut signals = SignalPipe::install()?;
    let mut buf = vec![0u8; chunk_bytes];
    let mut capture: Option<Capture> = None;
    let mut stream: Option<std::net::TcpStream> = None;
    let mut seq = 0u32;
    let mut backoff = 0u32;
    let mut last_state = "init";

    eprintln!("audiolink send: sending to {connect} (PCM s16le 48kHz stereo)");

    loop {
        if signals.stop_requested() {
            break;
        }

        // Connette e autentica PRIMA di avviare qualsiasi cattura audio.
        if stream.is_none() {
            let connect_result: Result<std::net::TcpStream, Box<dyn std::error::Error>> = (|| {
                let mut s = net::connect(connect)?;
                net::client_handshake(&mut s, &token)?;
                net::session_timeouts(&s)?;
                Ok(s)
            })();
            match connect_result {
                Ok(s) => {
                    eprintln!("audiolink send: connected and authenticated");
                    stream = Some(s);
                    seq = 0;
                    backoff = 0;
                    last_state = "connected";
                }
                Err(e) => {
                    if last_state != "disconnected" {
                        eprintln!("audiolink send: {e}; retrying connection");
                        last_state = "disconnected";
                    }
                    sleep_interruptible(&signals, net::next_backoff(backoff));
                    backoff = backoff.saturating_add(1);
                    continue;
                }
            }
        }

        // Avvia (o riavvia) parec solo dopo che il ricevitore ha confermato il token.
        if capture.is_none() {
            let monitor = match &args.monitor {
                Some(m) => {
                    if let Err(e) = pulse::validate_name(m) {
                        eprintln!("audiolink send: {e}");
                        drop(stream.take());
                        sleep_interruptible(&signals, Duration::from_secs(2));
                        continue;
                    }
                    m.clone()
                }
                None => match pulse::default_sink() {
                    Ok(sink) => pulse::monitor_source(&sink),
                    Err(e) => {
                        eprintln!("audiolink send: {e}; retrying in 2s");
                        drop(stream.take());
                        sleep_interruptible(&signals, Duration::from_secs(2));
                        continue;
                    }
                },
            };
            match Capture::start(&monitor) {
                Ok(c) => {
                    eprintln!("audiolink send: capturing from {}", c.monitor);
                    capture = Some(c);
                }
                Err(e) => {
                    eprintln!("audiolink send: cannot start parec: {e}; retrying in 2s");
                    drop(stream.take());
                    sleep_interruptible(&signals, Duration::from_secs(2));
                    continue;
                }
            }
        }

        let cap = capture.as_mut().unwrap();
        match fill_chunk(&mut cap.stdout, &mut buf, &signals) {
            Ok(true) => cap.no_data_since = Instant::now(),
            Ok(false) => {
                if signals.stop_requested() {
                    break;
                }
            }
            Err(e) => {
                eprintln!("audiolink send: capture interrupted ({e}); restarting parec");
                cap.stop();
                capture = None;
                drop(stream.take());
                sleep_interruptible(&signals, Duration::from_millis(500));
                continue;
            }
        }

        if cap.no_data_since.elapsed() > CAPTURE_STALL_RESTART {
            eprintln!("audiolink send: no data from parec for {CAPTURE_STALL_RESTART:?}; restarting capture");
            cap.stop();
            capture = None;
            drop(stream.take());
            continue;
        }

        let s = stream.as_mut().unwrap();
        match net::write_audio(s, &buf, seq) {
            Ok(()) => {
                seq = seq.wrapping_add(1);
            }
            Err(e) => {
                eprintln!("audiolink send: connection lost ({e}); reconnecting");
                cap.stop();
                capture = None;
                drop(stream.take());
                sleep_interruptible(&signals, net::next_backoff(backoff));
                backoff = backoff.saturating_add(1);
                last_state = "disconnected";
            }
        }
    }

    if let Some(mut cap) = capture {
        cap.stop();
    }
    eprintln!("audiolink send: exiting");
    Ok(())
}
