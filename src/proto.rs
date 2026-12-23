//! Protocollo di rete di AudioLink: header fisso a 16 byte e framing dei chunk audio.

use std::io::{self, Read, Write};

pub const MAGIC: [u8; 4] = *b"ALNK";
pub const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 16;
pub const MAX_PAYLOAD: usize = 8192;

/// Dimensione di un chunk audio: 480 frame stereo s16le = 10 ms @ 48 kHz.
pub const CHUNK_BYTES: usize = 1920;
/// Allineamento richiesto per i frame PCM s16le stereo (4 byte/frame).
pub const FRAME_ALIGN: usize = 4;

pub const KIND_CHALLENGE: u8 = 1;
pub const KIND_AUTH: u8 = 2;
pub const KIND_AUTH_OK: u8 = 3;
pub const KIND_AUDIO: u8 = 4;
pub const KIND_ERR: u8 = 5;

pub const ERR_AUTH: u16 = 1;
pub const ERR_PROTOCOL: u16 = 2;
pub const ERR_SUPERSEDED: u16 = 3;
pub const ERR_VERSION: u16 = 4;
pub const ERR_SINK: u16 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub version: u8,
    pub kind: u8,
    pub len: u32,
    pub seq: u32,
}

#[derive(Debug)]
pub enum ProtoError {
    Io(io::Error),
    Truncated,
    BadMagic,
    BadVersion,
    BadKind(u8),
    BadFlags,
    BadPayloadLen(u32),
    PayloadTooLarge(u32),
    InvalidAudioLen(u32),
}

impl std::fmt::Display for ProtoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "network error: {e}"),
            Self::Truncated => write!(f, "truncated frame"),
            Self::BadMagic => write!(f, "invalid header"),
            Self::BadVersion => write!(f, "unsupported protocol version"),
            Self::BadKind(k) => write!(f, "unexpected message type: {k}"),
            Self::BadFlags => write!(f, "invalid flags"),
            Self::BadPayloadLen(n) => write!(f, "invalid payload length for message type: {n}"),
            Self::PayloadTooLarge(n) => write!(f, "payload too large: {n}"),
            Self::InvalidAudioLen(n) => write!(f, "invalid audio length: {n}"),
        }
    }
}

impl std::error::Error for ProtoError {}

impl From<io::Error> for ProtoError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

pub fn encode_header(kind: u8, len: u32, seq: u32) -> [u8; HEADER_LEN] {
    let mut h = [0u8; HEADER_LEN];
    h[0..4].copy_from_slice(&MAGIC);
    h[4] = VERSION;
    h[5] = kind;
    // h[6..8] riservati e sempre zero
    h[8..12].copy_from_slice(&len.to_be_bytes());
    h[12..16].copy_from_slice(&seq.to_be_bytes());
    h
}

pub fn decode_header(buf: &[u8; HEADER_LEN]) -> Result<Header, ProtoError> {
    if buf[0..4] != MAGIC {
        return Err(ProtoError::BadMagic);
    }
    let version = buf[4];
    if version != VERSION {
        return Err(ProtoError::BadVersion);
    }
    let kind = buf[5];
    if !matches!(
        kind,
        KIND_CHALLENGE | KIND_AUTH | KIND_AUTH_OK | KIND_AUDIO | KIND_ERR
    ) {
        return Err(ProtoError::BadKind(kind));
    }
    if u16::from_be_bytes(buf[6..8].try_into().unwrap()) != 0 {
        return Err(ProtoError::BadFlags);
    }
    let len = u32::from_be_bytes(buf[8..12].try_into().unwrap());
    let seq = u32::from_be_bytes(buf[12..16].try_into().unwrap());
    if len as usize > MAX_PAYLOAD {
        return Err(ProtoError::PayloadTooLarge(len));
    }
    validate_kind_len(kind, len)?;
    Ok(Header {
        version,
        kind,
        len,
        seq,
    })
}

/// Tabella normativa delle lunghezze ammesse per tipo di messaggio.
pub fn validate_kind_len(kind: u8, len: u32) -> Result<(), ProtoError> {
    let ok = match kind {
        KIND_CHALLENGE | KIND_AUTH_OK => len == 32,
        KIND_AUTH => len == 64,
        KIND_ERR => len == 2,
        KIND_AUDIO => {
            len > 0 && len as usize <= MAX_PAYLOAD && len as usize % FRAME_ALIGN == 0
        }
        _ => false,
    };
    if ok {
        Ok(())
    } else if kind == KIND_AUDIO {
        Err(ProtoError::InvalidAudioLen(len))
    } else {
        Err(ProtoError::BadPayloadLen(len))
    }
}

/// Valida la lunghezza di un frame AUDIO prima di leggerne il payload.
pub fn validate_audio_len(len: u32) -> Result<(), ProtoError> {
    validate_kind_len(KIND_AUDIO, len)
}

pub fn write_frame<W: Write>(
    w: &mut W,
    kind: u8,
    payload: &[u8],
    seq: u32,
) -> Result<(), ProtoError> {
    if payload.len() > MAX_PAYLOAD {
        return Err(ProtoError::PayloadTooLarge(payload.len() as u32));
    }
    let total = HEADER_LEN + payload.len();
    let mut frame = [0u8; HEADER_LEN + MAX_PAYLOAD];
    frame[..HEADER_LEN].copy_from_slice(&encode_header(kind, payload.len() as u32, seq));
    frame[HEADER_LEN..total].copy_from_slice(payload);
    // Un'unica scrittura: evita due segmenti TCP per ogni chunk audio.
    w.write_all(&frame[..total])?;
    Ok(())
}

pub fn read_frame<R: Read>(r: &mut R) -> Result<(Header, Vec<u8>), ProtoError> {
    let mut h = [0u8; HEADER_LEN];
    read_exact_or_truncated(r, &mut h)?;
    let header = decode_header(&h)?;
    validate_kind_len(header.kind, header.len)?;
    let mut payload = vec![0u8; header.len as usize];
    if !payload.is_empty() {
        read_exact_or_truncated(r, &mut payload)?;
    }
    Ok((header, payload))
}

fn read_exact_or_truncated<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<(), ProtoError> {
    match r.read_exact(buf) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Err(ProtoError::Truncated),
        Err(e) => Err(ProtoError::Io(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip() {
        let h = encode_header(KIND_AUDIO, CHUNK_BYTES as u32, 42);
        assert_eq!(&h[0..4], &MAGIC);
        let d = decode_header(&h).unwrap();
        assert_eq!(d.kind, KIND_AUDIO);
        assert_eq!(d.len, CHUNK_BYTES as u32);
        assert_eq!(d.seq, 42);
    }

    #[test]
    fn rejects_bad_magic_version_kind_and_len() {
        let mut h = encode_header(KIND_AUDIO, 4, 0);
        h[0] = b'X';
        assert!(matches!(decode_header(&h), Err(ProtoError::BadMagic)));
        let mut h = encode_header(KIND_AUDIO, 4, 0);
        h[4] = 9;
        assert!(matches!(decode_header(&h), Err(ProtoError::BadVersion)));
        let mut h = encode_header(KIND_AUDIO, 4, 0);
        h[5] = 99;
        assert!(matches!(decode_header(&h), Err(ProtoError::BadKind(99))));
        let h = encode_header(KIND_AUDIO, MAX_PAYLOAD as u32 + 1, 0);
        assert!(matches!(
            decode_header(&h),
            Err(ProtoError::PayloadTooLarge(_))
        ));
    }

    #[test]
    fn audio_len_validation() {
        assert!(validate_audio_len(4).is_ok());
        assert!(validate_audio_len(CHUNK_BYTES as u32).is_ok());
        assert!(validate_audio_len(0).is_err());
        assert!(validate_audio_len(3).is_err());
        assert!(validate_audio_len(MAX_PAYLOAD as u32 + 4).is_err());
    }

    #[test]
    fn frame_roundtrip_and_truncation() {
        let payload = [1u8; CHUNK_BYTES];
        let mut buf = Vec::new();
        write_frame(&mut buf, KIND_AUDIO, &payload, 7).unwrap();
        let (h, p) = read_frame(&mut buf.as_slice()).unwrap();
        assert_eq!(h.seq, 7);
        assert_eq!(p, payload);

        let short = &buf[..HEADER_LEN + 10];
        assert!(matches!(read_frame(&mut &short[..]), Err(ProtoError::Truncated)));
    }

    #[test]
    fn write_frame_in_una_sola_scrittura() {
        struct CountingWriter {
            calls: usize,
            bytes: Vec<u8>,
        }
        impl Write for CountingWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.calls += 1;
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut w = CountingWriter {
            calls: 0,
            bytes: Vec::new(),
        };
        let payload = [7u8; 1024];
        write_frame(&mut w, KIND_AUDIO, &payload, 5).unwrap();
        assert_eq!(w.calls, 1, "header e payload devono partire in un'unica scrittura");
        assert_eq!(w.bytes.len(), HEADER_LEN + payload.len());
        let (h, p) = read_frame(&mut w.bytes.as_slice()).unwrap();
        assert_eq!(h.seq, 5);
        assert_eq!(p, payload);
    }
}
