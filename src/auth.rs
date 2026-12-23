//! Autenticazione mutua challenge-response basata su HMAC-SHA256.
//!
//! Il token condiviso non viaggia mai in chiaro sulla rete; nonce freschi a ogni
//! connessione impediscono replay e le label diverse per direzione impediscono
//! attacchi di riflessione.

use std::fs::File;
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::proto::{
    self, ERR_AUTH, KIND_AUTH, KIND_AUTH_OK, KIND_CHALLENGE, KIND_ERR, ProtoError, read_frame,
};

type HmacSha256 = Hmac<Sha256>;

const NONCE_LEN: usize = 32;
const MAC_LEN: usize = 32;
const CLIENT_LABEL: &[u8] = b"ALNK1\0client\0";
const SERVER_LABEL: &[u8] = b"ALNK1\0server\0";

#[derive(Debug)]
pub enum AuthError {
    Proto(ProtoError),
    BadToken,
    Timeout,
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Proto(e) => write!(f, "protocol: {e}"),
            Self::BadToken => write!(f, "invalid token"),
            Self::Timeout => write!(f, "authentication timed out"),
        }
    }
}

impl std::error::Error for AuthError {}

impl From<ProtoError> for AuthError {
    fn from(e: ProtoError) -> Self {
        Self::Proto(e)
    }
}

impl From<io::Error> for AuthError {
    fn from(e: io::Error) -> Self {
        if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) {
            Self::Timeout
        } else {
            Self::Proto(ProtoError::Io(e))
        }
    }
}

pub fn random_nonce() -> io::Result<[u8; NONCE_LEN]> {
    let mut f = File::open("/dev/urandom")?;
    let mut nonce = [0u8; NONCE_LEN];
    f.read_exact(&mut nonce)?;
    Ok(nonce)
}

fn mac(key: &[u8; 32], label: &[u8], first: &[u8; NONCE_LEN], second: &[u8; NONCE_LEN]) -> [u8; MAC_LEN] {
    let mut h = HmacSha256::new_from_slice(key).expect("HMAC accetta chiavi di qualsiasi lunghezza");
    h.update(label);
    h.update(first);
    h.update(second);
    h.finalize().into_bytes().into()
}

pub fn client_mac(key: &[u8; 32], nonce_s: &[u8; NONCE_LEN], nonce_c: &[u8; NONCE_LEN]) -> [u8; MAC_LEN] {
    mac(key, CLIENT_LABEL, nonce_s, nonce_c)
}

pub fn server_mac(key: &[u8; 32], nonce_s: &[u8; NONCE_LEN], nonce_c: &[u8; NONCE_LEN]) -> [u8; MAC_LEN] {
    mac(key, SERVER_LABEL, nonce_c, nonce_s)
}

/// Confronto a tempo costante per buffer di lunghezza uguale.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn classify_timeout(e: ProtoError) -> AuthError {
    match e {
        ProtoError::Io(io_err)
            if matches!(
                io_err.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) =>
        {
            AuthError::Timeout
        }
        other => AuthError::Proto(other),
    }
}

/// Wrapper che ricalcola il timeout residuo prima di ogni syscall: impedisce a un
/// peer lento (slowloris su read/write parziali) di superare il deadline globale.
struct DeadlineIo<'a> {
    stream: &'a mut std::net::TcpStream,
    deadline: Instant,
}

impl<'a> DeadlineIo<'a> {
    fn new(stream: &'a mut std::net::TcpStream, deadline: Instant) -> Self {
        Self { stream, deadline }
    }

    fn remaining(&self) -> io::Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(io::Error::new(io::ErrorKind::TimedOut, "handshake scaduto"))
        } else {
            Ok(left)
        }
    }
}

impl Read for DeadlineIo<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.remaining()?;
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buf)
    }
}

impl Write for DeadlineIo<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let left = self.remaining()?;
        self.stream.set_write_timeout(Some(left))?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Lato client (`send`): riceve il challenge, risponde con AUTH, verifica AUTH_OK.
pub fn handshake_client(
    stream: &mut std::net::TcpStream,
    token: &[u8; 32],
    deadline: Instant,
) -> Result<(), AuthError> {
    let mut io = DeadlineIo::new(stream, deadline);
    let (h, payload) = read_frame(&mut io).map_err(classify_timeout)?;
    if h.kind != KIND_CHALLENGE || payload.len() != NONCE_LEN {
        return Err(AuthError::Proto(ProtoError::BadKind(h.kind)));
    }
    let mut nonce_s = [0u8; NONCE_LEN];
    nonce_s.copy_from_slice(&payload);
    let nonce_c = random_nonce()?;
    let proof = client_mac(token, &nonce_s, &nonce_c);

    let mut auth = [0u8; NONCE_LEN + MAC_LEN];
    auth[..NONCE_LEN].copy_from_slice(&nonce_c);
    auth[NONCE_LEN..].copy_from_slice(&proof);

    proto::write_frame(&mut io, KIND_AUTH, &auth, 0)?;

    let (h, payload) = read_frame(&mut io).map_err(classify_timeout)?;
    if h.kind == KIND_ERR {
        return Err(AuthError::BadToken);
    }
    if h.kind != KIND_AUTH_OK || payload.len() != MAC_LEN {
        return Err(AuthError::Proto(ProtoError::BadKind(h.kind)));
    }
    let expected = server_mac(token, &nonce_s, &nonce_c);
    if !ct_eq(&payload, &expected) {
        return Err(AuthError::BadToken);
    }
    Ok(())
}

/// Lato server (`recv`), fase 1: invia il challenge e verifica AUTH, restituendo il
/// proof per `AUTH_OK` senza inviarlo ancora. Il chiamante lo invia solo dopo aver
/// preparato la riproduzione, così il sender non accumula audio in coda all'avvio.
pub fn handshake_server_verify(
    stream: &mut std::net::TcpStream,
    token: &[u8; 32],
    deadline: Instant,
) -> Result<[u8; MAC_LEN], AuthError> {
    let nonce_s = random_nonce()?;
    let mut io = DeadlineIo::new(stream, deadline);
    proto::write_frame(&mut io, KIND_CHALLENGE, &nonce_s, 0)?;

    let (h, payload) = match read_frame(&mut io) {
        Ok(v) => v,
        Err(e) => return Err(classify_timeout(e)),
    };
    // Un solo errore generico per qualunque fallimento pre-auth (nessun oracolo).
    let verified = if h.kind == KIND_AUTH && payload.len() == NONCE_LEN + MAC_LEN {
        let mut nonce_c = [0u8; NONCE_LEN];
        nonce_c.copy_from_slice(&payload[..NONCE_LEN]);
        let expected = client_mac(token, &nonce_s, &nonce_c);
        ct_eq(&payload[NONCE_LEN..], &expected)
    } else {
        false
    };
    if !verified {
        let _ = io.stream.set_write_timeout(Some(Duration::from_millis(500)));
        let _ = proto::write_frame(&mut io, KIND_ERR, &ERR_AUTH.to_be_bytes(), 0);
        return Err(AuthError::BadToken);
    }
    let mut nonce_c = [0u8; NONCE_LEN];
    nonce_c.copy_from_slice(&payload[..NONCE_LEN]);
    Ok(server_mac(token, &nonce_s, &nonce_c))
}

/// Lato server (`recv`), fase 2: invia `AUTH_OK` con il proof calcolato in fase 1.
pub fn handshake_server_send_ok(
    stream: &mut std::net::TcpStream,
    proof: &[u8; MAC_LEN],
    deadline: Instant,
) -> Result<(), AuthError> {
    let mut io = DeadlineIo::new(stream, deadline);
    proto::write_frame(&mut io, KIND_AUTH_OK, proof, 0)?;
    Ok(())
}

/// Lato server (`recv`): handshake completo (verify + AUTH_OK).
pub fn handshake_server(
    stream: &mut std::net::TcpStream,
    token: &[u8; 32],
    deadline: Instant,
) -> Result<(), AuthError> {
    let proof = handshake_server_verify(stream, token, deadline)?;
    handshake_server_send_ok(stream, &proof, deadline)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_dipende_da_token_nonce_e_direzione() {
        let k1 = [1u8; 32];
        let k2 = [2u8; 32];
        let ns = [3u8; NONCE_LEN];
        let nc = [4u8; NONCE_LEN];
        assert_eq!(client_mac(&k1, &ns, &nc), client_mac(&k1, &ns, &nc));
        assert_ne!(client_mac(&k1, &ns, &nc), client_mac(&k2, &ns, &nc));
        assert_ne!(client_mac(&k1, &ns, &nc), server_mac(&k1, &ns, &nc));
        let mut ns2 = ns;
        ns2[0] ^= 1;
        assert_ne!(client_mac(&k1, &ns, &nc), client_mac(&k1, &ns2, &nc));
        let mut nc2 = nc;
        nc2[31] ^= 1;
        assert_ne!(client_mac(&k1, &ns, &nc), client_mac(&k1, &ns, &nc2));
    }

    #[test]
    fn ct_eq_confronta_byte_per_byte() {
        let a = [7u8; 32];
        let mut b = a;
        assert!(ct_eq(&a, &b));
        b[17] = 8;
        assert!(!ct_eq(&a, &b));
        assert!(!ct_eq(&a, &b[..31]));
    }

    #[test]
    fn nonce_sono_casuali() {
        let a = random_nonce().unwrap();
        let b = random_nonce().unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn handshake_server_rispetta_deadline_con_peer_lento() {
        use std::io::Write;
        use std::net::{TcpListener, TcpStream};
        use std::thread;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        let (mut server_stream, _) = listener.accept().unwrap();
        // Peer lento: invia pochi byte a intervalli, senza completare il frame AUTH.
        thread::spawn(move || {
            for _ in 0..20u8 {
                if client.write_all(b"A").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }
        });
        let token = [0x55u8; 32];
        let start = Instant::now();
        let res = handshake_server(
            &mut server_stream,
            &token,
            start + Duration::from_millis(180),
        );
        let elapsed = start.elapsed();
        assert!(
            matches!(res, Err(AuthError::Timeout)),
            "atteso Timeout, ottenuto {res:?}"
        );
        assert!(
            elapsed < Duration::from_millis(600),
            "deadline non rispettata: {elapsed:?}"
        );
    }
}
