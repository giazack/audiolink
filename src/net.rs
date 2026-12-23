//! Opzioni TCP, handshake e backoff di riconnessione.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::time::{Duration, Instant};

use crate::auth::{self, AuthError};
use crate::proto::{self, ProtoError};

pub const DEFAULT_PORT: u16 = 47830;
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
pub const IO_TIMEOUT: Duration = Duration::from_secs(2);
pub const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
pub const LISTEN_POLL: Duration = Duration::from_secs(1);

// Il kernel raddoppia il valore richiesto: 8 KiB -> ~16 KiB reali (~85 ms di PCM),
// sufficienti su LAN e con coda limitata in caso di backpressure.
const SOCKET_BUFFER: usize = 8 * 1024;

pub fn configure(stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let fd = stream.as_raw_fd();
    unsafe {
        let on: libc::c_int = 1;
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_KEEPALIVE,
            (&on as *const libc::c_int).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        let idle: libc::c_int = 10;
        let intvl: libc::c_int = 5;
        let cnt: libc::c_int = 3;
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_KEEPIDLE,
            (&idle as *const libc::c_int).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_KEEPINTVL,
            (&intvl as *const libc::c_int).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_KEEPCNT,
            (&cnt as *const libc::c_int).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        let bufsize: libc::c_int = SOCKET_BUFFER as libc::c_int;
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&bufsize as *const libc::c_int).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&bufsize as *const libc::c_int).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    Ok(())
}

/// Valida un indirizzo `IP:PORTA` (IPv4 o IPv6) con porta diversa da 0.
pub fn validate_addr(s: &str) -> Result<String, String> {
    let addr: SocketAddr = s
        .parse()
        .map_err(|_| format!("invalid address (expected IP:PORT): {s}"))?;
    if addr.port() == 0 {
        return Err("port cannot be 0".into());
    }
    Ok(addr.to_string())
}

struct IfAddrs(*mut libc::ifaddrs);

impl Drop for IfAddrs {
    fn drop(&mut self) {
        // SAFETY: puntatore restituito da getifaddrs, liberato una sola volta.
        unsafe { libc::freeifaddrs(self.0) }
    }
}

/// Primo indirizzo IPv4 attivo, non loopback e non non-specificato, per il setup guidato.
pub fn local_ipv4() -> io::Result<Ipv4Addr> {
    let mut ptr: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs scrive un puntatore valido in ptr; ritorna 0 in caso di successo.
    if unsafe { libc::getifaddrs(&mut ptr) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let guard = IfAddrs(ptr);
    let mut cur = guard.0;
    while !cur.is_null() {
        // SAFETY: la lista è valida fino a freeifaddrs.
        let ifa = unsafe { &*cur };
        if !ifa.ifa_addr.is_null() {
            // SAFETY: ifa_addr punta a una sockaddr valida.
            let sa = unsafe { &*ifa.ifa_addr };
            if sa.sa_family == libc::AF_INET as libc::sa_family_t
                && (ifa.ifa_flags & libc::IFF_UP as libc::c_uint) != 0
                && (ifa.ifa_flags & libc::IFF_LOOPBACK as libc::c_uint) == 0
            {
                // SAFETY: sa_family == AF_INET, quindi il puntatore è un sockaddr_in.
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if !ip.is_loopback() && !ip.is_unspecified() {
                    return Ok(ip);
                }
            }
        }
        cur = ifa.ifa_next;
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no active non-loopback IPv4 address found",
    ))
}

pub fn connect(target: &str) -> io::Result<TcpStream> {
    let addrs: Vec<SocketAddr> = target.to_socket_addrs()?.collect();
    let mut last = io::Error::new(io::ErrorKind::AddrNotAvailable, "nessun indirizzo risolto");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, HANDSHAKE_TIMEOUT) {
            Ok(s) => {
                configure(&s)?;
                return Ok(s);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn sockaddr_of(addr: SocketAddr) -> (libc::sockaddr_storage, libc::socklen_t) {
    // SAFETY: sockaddr_storage è un buffer allineato e azzerato.
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    match addr {
        SocketAddr::V4(v4) => {
            // SAFETY: storage è abbastanza grande e allineato per sockaddr_in.
            let sin = unsafe { &mut *(&mut storage as *mut _ as *mut libc::sockaddr_in) };
            sin.sin_family = libc::AF_INET as libc::sa_family_t;
            sin.sin_port = v4.port().to_be();
            sin.sin_addr = libc::in_addr {
                s_addr: u32::from_ne_bytes(v4.ip().octets()),
            };
            (
                storage,
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        }
        SocketAddr::V6(v6) => {
            // SAFETY: storage è abbastanza grande e allineato per sockaddr_in6.
            let sin6 = unsafe { &mut *(&mut storage as *mut _ as *mut libc::sockaddr_in6) };
            sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sin6.sin6_port = v6.port().to_be();
            sin6.sin6_flowinfo = v6.flowinfo();
            sin6.sin6_addr = libc::in6_addr {
                s6_addr: v6.ip().octets(),
            };
            sin6.sin6_scope_id = v6.scope_id();
            (
                storage,
                std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
            )
        }
    }
}

fn bind_one(addr: SocketAddr) -> io::Result<TcpListener> {
    let family = match addr {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };
    // SAFETY: syscall socket con flag validi e nessun puntatore.
    let fd = unsafe { libc::socket(family, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd appena creato e valido, ora posseduto da OwnedFd.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let on: libc::c_int = 1;
    // SAFETY: fd valido; puntatore e lunghezza corretti per SO_REUSEADDR.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            (&on as *const libc::c_int).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let (storage, len) = sockaddr_of(addr);
    // SAFETY: fd valido; sockaddr_of restituisce buffer e lunghezza corretti.
    let rc = unsafe {
        libc::bind(
            fd,
            (&storage as *const libc::sockaddr_storage).cast::<libc::sockaddr>(),
            len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd è un socket TCP valido; trasferisce la proprietà a TcpListener.
    Ok(unsafe { TcpListener::from_raw_fd(owned.into_raw_fd()) })
}

pub fn bind(listen: &str) -> io::Result<TcpListener> {
    let addrs: Vec<SocketAddr> = listen.to_socket_addrs()?.collect();
    let mut last = io::Error::new(io::ErrorKind::AddrNotAvailable, "nessun indirizzo risolto");
    for addr in addrs {
        match bind_one(addr) {
            Ok(l) => return Ok(l),
            Err(e) => last = e,
        }
    }
    Err(last)
}

pub fn client_handshake(stream: &mut TcpStream, token: &[u8; 32]) -> Result<(), AuthError> {
    auth::handshake_client(stream, token, Instant::now() + HANDSHAKE_TIMEOUT)
}

pub fn server_handshake(stream: &mut TcpStream, token: &[u8; 32]) -> Result<(), AuthError> {
    auth::handshake_server(stream, token, Instant::now() + HANDSHAKE_TIMEOUT)
}

/// Fase 1 server: verifica le credenziali e restituisce il proof per AUTH_OK.
pub fn server_verify(stream: &mut TcpStream, token: &[u8; 32]) -> Result<[u8; 32], AuthError> {
    auth::handshake_server_verify(stream, token, Instant::now() + HANDSHAKE_TIMEOUT)
}

/// Fase 2 server: conferma l'autenticazione dopo aver preparato la riproduzione.
pub fn send_auth_ok(stream: &mut TcpStream, proof: &[u8; 32]) -> Result<(), AuthError> {
    auth::handshake_server_send_ok(stream, proof, Instant::now() + Duration::from_secs(1))
}

/// Imposta i timeout dopo l'autenticazione e rimuove eventuali leftover di handshake.
pub fn session_timeouts(stream: &TcpStream) -> io::Result<()> {
    stream.set_read_timeout(Some(SESSION_IDLE_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    Ok(())
}

pub fn write_audio(stream: &mut TcpStream, payload: &[u8], seq: u32) -> Result<(), ProtoError> {
    proto::write_frame(stream, proto::KIND_AUDIO, payload, seq)
}

/// Legge il prossimo frame di una sessione autenticata; rifiuta qualunque tipo diverso da AUDIO.
pub fn read_audio(stream: &mut TcpStream) -> Result<(Vec<u8>, u32), ProtoError> {
    let (h, payload) = proto::read_frame(stream)?;
    if h.kind != proto::KIND_AUDIO {
        return Err(ProtoError::BadKind(h.kind));
    }
    Ok((payload, h.seq))
}

pub fn send_error(stream: &mut TcpStream, code: u16) {
    let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));
    let _ = proto::write_frame(stream, proto::KIND_ERR, &code.to_be_bytes(), 0);
}

pub fn next_backoff(attempt: u32) -> Duration {
    let base = match attempt {
        0 => Duration::from_secs(1),
        1 => Duration::from_secs(2),
        _ => Duration::from_secs(5),
    };
    let jitter = match auth::random_nonce() {
        Ok(n) => Duration::from_millis(u32::from_be_bytes(n[..4].try_into().unwrap()) as u64 % 400),
        Err(_) => Duration::ZERO,
    };
    base + jitter
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_imposta_reuseaddr() {
        let l = bind("127.0.0.1:0").unwrap();
        let mut on: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: fd valido del listener; buffer e lunghezza corretti.
        let r = unsafe {
            libc::getsockopt(
                l.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                (&mut on as *mut libc::c_int).cast::<libc::c_void>(),
                &mut len,
            )
        };
        assert_eq!(r, 0);
        assert_eq!(on, 1);
    }

    #[test]
    fn configure_riduce_i_buffer_e_attiva_nodelay() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        configure(&server).unwrap();

        let mut rcvbuf: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: fd valido; buffer e lunghezza corretti.
        let rc = unsafe {
            libc::getsockopt(
                server.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&mut rcvbuf as *mut libc::c_int).cast::<libc::c_void>(),
                &mut len,
            )
        };
        assert_eq!(rc, 0);
        assert!(rcvbuf <= (SOCKET_BUFFER * 2) as libc::c_int, "SO_RCVBUF={rcvbuf}");

        let mut nodelay: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: fd valido; buffer e lunghezza corretti.
        let rc = unsafe {
            libc::getsockopt(
                server.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_NODELAY,
                (&mut nodelay as *mut libc::c_int).cast::<libc::c_void>(),
                &mut len,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(nodelay, 1);
    }

    #[test]
    fn validate_addr_accetta_e_rifiuta() {
        assert_eq!(
            validate_addr("192.168.1.11:47830").unwrap(),
            "192.168.1.11:47830"
        );
        assert_eq!(validate_addr("[::1]:47830").unwrap(), "[::1]:47830");
        assert!(validate_addr("192.168.1.11:0").is_err());
        assert!(validate_addr("hostname:47830").is_err());
    }

    #[test]
    fn local_ipv4_non_e_loopback() {
        let ip = local_ipv4().unwrap();
        assert!(!ip.is_loopback() && !ip.is_unspecified());
    }
}
