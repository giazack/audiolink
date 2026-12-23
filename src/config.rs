//! Gestione sicura del token condiviso (file 0600 in directory 0700).

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::auth::random_nonce;

const TOKEN_HEX_LEN: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Recv,
    Send,
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Recv => f.write_str("recv"),
            Self::Send => f.write_str("send"),
        }
    }
}

impl std::str::FromStr for Role {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "recv" => Ok(Self::Recv),
            "send" => Ok(Self::Send),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub role: Role,
    pub listen: Option<String>,
    pub connect: Option<String>,
    pub sink: Option<String>,
    pub monitor: Option<String>,
    pub chunk_bytes: Option<usize>,
}

pub fn default_config_path() -> Result<PathBuf, TokenError> {
    let mut path = default_token_path()?;
    path.set_file_name("config.toml");
    Ok(path)
}

/// Carica `config.toml` (riga `chiave=valore`, `#` per commenti).
/// Errori indicano numero di riga e chiave, per essere comprensibili nel setup.
pub fn load_config(path: &Path) -> Result<AppConfig, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("cannot read configuration {}: {e}", path.display()))?;
    let mut role: Option<Role> = None;
    let mut listen = None;
    let mut connect = None;
    let mut sink = None;
    let mut monitor = None;
    let mut chunk_bytes = None;
    let mut seen = [false; 6];

    for (idx, raw) in text.lines().enumerate() {
        let n = idx + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("line {n}: expected key=value"));
        };
        let (key, value) = (key.trim(), value.trim());
        let slot = match key {
            "role" => 0,
            "listen" => 1,
            "connect" => 2,
            "sink" => 3,
            "monitor" => 4,
            "chunk_bytes" => 5,
            _ => return Err(format!("line {n}: unknown key '{key}'")),
        };
        if seen[slot] {
            return Err(format!("line {n}: duplicate key '{key}'"));
        }
        seen[slot] = true;
        match key {
            "role" => {
                role = Some(
                    value
                        .parse()
                        .map_err(|_| format!("line {n}: invalid role '{value}' (expected recv or send)"))?,
                );
            }
            "listen" => {
                listen = Some(crate::net::validate_addr(value).map_err(|e| format!("line {n}: {e}"))?);
            }
            "connect" => {
                connect = Some(crate::net::validate_addr(value).map_err(|e| format!("line {n}: {e}"))?);
            }
            "sink" => {
                crate::pulse::validate_name(value).map_err(|e| format!("line {n}: {e}"))?;
                sink = Some(value.to_string());
            }
            "monitor" => {
                crate::pulse::validate_name(value).map_err(|e| format!("line {n}: {e}"))?;
                monitor = Some(value.to_string());
            }
            "chunk_bytes" => {
                let nbytes: usize = value
                    .parse()
                    .map_err(|_| format!("line {n}: chunk_bytes must be a number"))?;
                if nbytes < 4 || nbytes > crate::proto::MAX_PAYLOAD || nbytes % crate::proto::FRAME_ALIGN != 0 {
                    return Err(format!("line {n}: chunk_bytes must be a multiple of 4 in 4..=8192"));
                }
                chunk_bytes = Some(nbytes);
            }
            _ => unreachable!(),
        }
    }
    let role = role.ok_or_else(|| format!("missing 'role' in {}", path.display()))?;
    Ok(AppConfig {
        role,
        listen,
        connect,
        sink,
        monitor,
        chunk_bytes,
    })
}

/// Salva `config.toml` in modo atomico con permessi 0600.
pub fn save_config(path: &Path, cfg: &AppConfig) -> Result<(), TokenError> {
    if let Some(parent) = path.parent() {
        let mut db = DirBuilder::new();
        db.recursive(true).mode(0o700);
        db.create(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    let mut text = format!("role={}\n", cfg.role);
    for (key, val) in [
        ("listen", cfg.listen.as_deref()),
        ("connect", cfg.connect.as_deref()),
        ("sink", cfg.sink.as_deref()),
        ("monitor", cfg.monitor.as_deref()),
    ] {
        if let Some(v) = val {
            text.push_str(&format!("{key}={v}\n"));
        }
    }
    if let Some(n) = cfg.chunk_bytes {
        text.push_str(&format!("chunk_bytes={n}\n"));
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".config.toml.tmp.{}", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(TokenError::Io(e));
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(TokenError::Io(e));
    }
    Ok(())
}

/// Valida una stringa esadecimale di 32 byte (codice di abbinamento).
pub fn parse_token_hex(s: &str) -> Result<[u8; 32], TokenError> {
    decode_hex(s).ok_or_else(|| TokenError::BadFormat("expected 64 hex digits".into()))
}

/// Scrive un token già noto con permessi 0600 e rename atomico.
pub fn store_token(path: &Path, token: &[u8; 32]) -> Result<(), TokenError> {
    if let Some(parent) = path.parent() {
        let mut db = DirBuilder::new();
        db.recursive(true).mode(0o700);
        db.create(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut text = encode_hex(token);
    text.push('\n');
    let tmp = parent.join(format!(".token.tmp.{}", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(TokenError::Io(e));
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(TokenError::Io(e));
    }
    Ok(())
}

/// Applica la configurazione dove i flag CLI espliciti non sono presenti.
pub fn apply_config_recv(mut cli: crate::recv::RecvArgs, cfg: &AppConfig) -> crate::recv::RecvArgs {
    if cli.listen.is_none() {
        cli.listen = cfg
            .listen
            .clone()
            .or_else(|| Some(format!("127.0.0.1:{}", crate::net::DEFAULT_PORT)));
    }
    if cli.sink.is_none() {
        cli.sink = cfg.sink.clone();
    }
    cli
}

/// Applica la configurazione dove i flag CLI espliciti non sono presenti.
pub fn apply_config_send(mut cli: crate::send::SendArgs, cfg: &AppConfig) -> crate::send::SendArgs {
    if cli.connect.is_none() {
        cli.connect = cfg
            .connect
            .clone()
            .or_else(|| Some(format!("127.0.0.1:{}", crate::net::DEFAULT_PORT)));
    }
    if cli.monitor.is_none() {
        cli.monitor = cfg.monitor.clone();
    }
    if cli.chunk_bytes.is_none() {
        cli.chunk_bytes = cfg.chunk_bytes;
    }
    cli
}

#[derive(Debug)]
pub enum TokenError {
    NoHome,
    Io(io::Error),
    BadPermissions(String),
    BadFormat(String),
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoHome => write!(f, "cannot determine the home directory"),
            Self::Io(e) => write!(f, "token file error: {e}"),
            Self::BadPermissions(s) => write!(f, "insecure token permissions: {s}"),
            Self::BadFormat(s) => write!(f, "invalid token format: {s}"),
        }
    }
}

impl std::error::Error for TokenError {}

impl From<io::Error> for TokenError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

pub fn default_token_path() -> Result<PathBuf, TokenError> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .ok_or(TokenError::NoHome)?;
    Ok(base.join("audiolink").join("token"))
}

fn decode_hex(s: &str) -> Option<[u8; 32]> {
    let bytes = s.as_bytes();
    if bytes.len() != TOKEN_HEX_LEN {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in bytes.chunks_exact(2).enumerate() {
        let hi = hex_val(chunk[0])?;
        let lo = hex_val(chunk[1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn encode_hex(bytes: &[u8; 32]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(TOKEN_HEX_LEN);
    for &b in bytes {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    s
}

/// Carica il token con apertura `O_NOFOLLOW|O_NONBLOCK` e `fstat` sul fd aperto
/// (nessun TOCTOU tra validazione e lettura): file regolare, proprietario = uid
/// effettivo, non accessibile ad altri utenti, link singolo, esattamente 64 cifre hex.
pub fn load_token(path: &Path) -> Result<[u8; 32], TokenError> {
    let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| TokenError::BadFormat("path contains a NUL byte".into()))?;
    // SAFETY: percorso C valido; flag impediscono di seguire symlink o bloccarsi su FIFO.
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(TokenError::Io(io::Error::last_os_error()));
    }
    // SAFETY: fd valido restituito da open.
    let mut file = unsafe { File::from_raw_fd(fd) };
    // SAFETY: fstat su un fd valido.
    let st = unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 {
            return Err(TokenError::Io(io::Error::last_os_error()));
        }
        st
    };
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(TokenError::BadPermissions("not a regular file".into()));
    }
    if st.st_uid != unsafe { libc::geteuid() } {
        return Err(TokenError::BadPermissions("owner is not the current user".into()));
    }
    if st.st_mode & 0o077 != 0 {
        return Err(TokenError::BadPermissions("readable or writable by others".into()));
    }
    if st.st_nlink != 1 {
        return Err(TokenError::BadPermissions("file has more than one link".into()));
    }
    if st.st_size > (TOKEN_HEX_LEN + 2) as i64 {
        return Err(TokenError::BadFormat("file too large".into()));
    }
    let mut buf = [0u8; TOKEN_HEX_LEN + 2];
    let n = file.read(&mut buf)?;
    let s = std::str::from_utf8(&buf[..n])
        .map_err(|_| TokenError::BadFormat("non-ASCII characters".into()))?;
    let trimmed = s.strip_suffix('\n').unwrap_or(s);
    let token = decode_hex(trimmed)
        .ok_or_else(|| TokenError::BadFormat("expected 64 hex digits".into()))?;
    // Verifica che non ci siano byte extra oltre l'eventuale newline finale.
    if trimmed.len() != TOKEN_HEX_LEN {
        return Err(TokenError::BadFormat("expected 64 hex digits".into()));
    }
    Ok(token)
}

/// Genera un nuovo token con permessi restrittivi. Non sovrascrive senza `force`.
pub fn generate_token(path: &Path, force: bool) -> Result<(), TokenError> {
    if let Ok(md) = fs::symlink_metadata(path) {
        if !force {
            return Err(TokenError::Io(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} already exists (use --force to regenerate)", path.display()),
            )));
        }
        if !md.file_type().is_file() || md.uid() != unsafe { libc::geteuid() } {
            return Err(TokenError::BadPermissions(
                "destination cannot be replaced safely".into(),
            ));
        }
    }
    if let Some(parent) = path.parent() {
        let mut db = DirBuilder::new();
        db.recursive(true).mode(0o700);
        db.create(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    let bytes = random_nonce()?;
    let hex = encode_hex(&bytes);
    if force {
        // File temporaneo nella stessa directory + rename atomico: nessuna finestra
        // TOCTOU tra rimozione e creazione del token.
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let mut last: Option<io::Error> = None;
        for _ in 0..16 {
            let nonce = random_nonce()?;
            let suffix = u64::from_be_bytes(nonce[..8].try_into().unwrap());
            let tmp = parent.join(format!(".token.tmp.{suffix:016x}"));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
            {
                Ok(mut f) => {
                    let write_res = (|| -> io::Result<()> {
                        f.write_all(hex.as_bytes())?;
                        f.write_all(b"\n")?;
                        f.sync_all()?;
                        Ok(())
                    })();
                    if let Err(e) = write_res {
                        let _ = fs::remove_file(&tmp);
                        return Err(TokenError::Io(e));
                    }
                    drop(f);
                    if let Err(e) = fs::rename(&tmp, path) {
                        let _ = fs::remove_file(&tmp);
                        return Err(TokenError::Io(e));
                    }
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    last = Some(e);
                }
                Err(e) => return Err(TokenError::Io(e)),
            }
        }
        return Err(TokenError::Io(last.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "cannot create a temporary file for the token",
            )
        })));
    }
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(hex.as_bytes())?;
    f.write_all(b"\n")?;
    f.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        let b = [0xabu8; 32];
        let s = encode_hex(&b);
        assert_eq!(s.len(), 64);
        assert_eq!(decode_hex(&s), Some(b));
        assert_eq!(decode_hex("gg"), None);
        assert_eq!(decode_hex(&s[..63]), None);
    }

    #[test]
    fn generate_load_e_permessi() {
        let dir = std::env::temp_dir().join(format!("audiolink_tok_{}", std::process::id()));
        let path = dir.join("token");
        let _ = fs::remove_dir_all(&dir);
        generate_token(&path, false).unwrap();
        let t = load_token(&path).unwrap();
        assert_eq!(load_token(&path).unwrap(), t);
        assert!(generate_token(&path, false).is_err());
        generate_token(&path, true).unwrap();
        assert_ne!(load_token(&path).unwrap(), t);
        let mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(load_token(&path), Err(TokenError::BadPermissions(_))));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_roundtrip() {
        let dir = std::env::temp_dir().join(format!("audiolink_cfg_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("config.toml");
        let cfg = AppConfig {
            role: Role::Recv,
            listen: Some("192.168.1.11:47830".into()),
            connect: None,
            sink: Some("auto_null".into()),
            monitor: None,
            chunk_bytes: None,
        };
        save_config(&path, &cfg).unwrap();
        let loaded = load_config(&path).unwrap();
        assert_eq!(loaded.role, Role::Recv);
        assert_eq!(loaded.listen, cfg.listen);
        assert_eq!(loaded.sink, cfg.sink);
        let mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_rifiuta_chiavi_sconosciute_duplicati_e_indirizzi() {
        let dir = std::env::temp_dir().join(format!("audiolink_cfgbad_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        for (content, needle) in [
            ("role=recv\nfoo=1\n", "line 2"),
            ("role=recv\nrole=send\n", "line 2"),
            ("role=recv\nlisten=192.168.1.11:0\n", "line 2"),
        ] {
            fs::write(&path, content).unwrap();
            let err = load_config(&path).unwrap_err();
            assert!(err.contains(needle), "atteso {needle:?} in {err:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_hex_e_store_atomico() {
        let bytes = [0xABu8; 32];
        assert_eq!(parse_token_hex(&"ab".repeat(32)).unwrap(), bytes);
        assert!(parse_token_hex("zz").is_err());
        let dir = std::env::temp_dir().join(format!("audiolink_tok2_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("token");
        store_token(&path, &bytes).unwrap();
        assert_eq!(load_token(&path).unwrap(), bytes);
        let mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_config_cli_prevale() {
        let cfg = AppConfig {
            role: Role::Recv,
            listen: Some("10.0.0.2:47830".into()),
            connect: None,
            sink: Some("usb_sink".into()),
            monitor: None,
            chunk_bytes: None,
        };
        let out = apply_config_recv(
            crate::recv::RecvArgs {
                listen: Some("127.0.0.1:47831".into()),
                ..Default::default()
            },
            &cfg,
        );
        assert_eq!(out.listen.as_deref(), Some("127.0.0.1:47831"));
        assert_eq!(out.sink.as_deref(), Some("usb_sink"));

        let out2 = apply_config_recv(crate::recv::RecvArgs::default(), &cfg);
        assert_eq!(out2.listen.as_deref(), Some("10.0.0.2:47830"));

        let cfg_send = AppConfig {
            role: Role::Send,
            listen: None,
            connect: Some("10.0.0.2:47830".into()),
            sink: None,
            monitor: Some("auto_null.monitor".into()),
            chunk_bytes: Some(1920),
        };
        let out3 = apply_config_send(
            crate::send::SendArgs {
                connect: Some("127.0.0.1:47831".into()),
                ..Default::default()
            },
            &cfg_send,
        );
        assert_eq!(out3.connect.as_deref(), Some("127.0.0.1:47831"));
        assert_eq!(out3.monitor.as_deref(), Some("auto_null.monitor"));
        assert_eq!(out3.chunk_bytes, Some(1920));

        let out4 = apply_config_send(crate::send::SendArgs::default(), &cfg_send);
        assert_eq!(out4.connect.as_deref(), Some("10.0.0.2:47830"));
    }
}
