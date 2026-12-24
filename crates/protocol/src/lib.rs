use std::{fmt, time::Duration};

use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};

mod auth;
mod pairing;

pub use auth::{default_token, read_token_file};
pub use pairing::Pairing;

pub const PATH: &str = "/v1/ws";
pub const CHUNK_SIZE: usize = 64 * 1024;
pub const CHUNK_HEADER: usize = size_of::<u64>();
pub const MESSAGE_LIMIT: usize = CHUNK_HEADER + CHUNK_SIZE;
pub const TEXT_LIMIT: usize = 8 * 1024;
pub const FILE_NAME_LIMIT: usize = 255;
pub const PAIR_ID_LEN: usize = 32;
pub const PAIR_CODE_LEN: usize = 64;
pub const CHUNK_WINDOW: u64 = 16 * CHUNK_SIZE as u64;
pub const IO_TIMEOUT: Duration = Duration::from_secs(30);
pub const HEARTBEAT: Duration = Duration::from_secs(15);
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(50);
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Control {
    Create,
    Register {
        pair_id: String,
        code: String,
    },
    Join {
        pair_id: String,
        code: String,
    },
    Paired {
        pair_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        peer_online: bool,
    },
    Presence {
        online: bool,
    },
    Text {
        text: String,
    },
    Offer {
        id: u64,
        name: String,
        size: u64,
    },
    Ready {
        id: u64,
    },
    Progress {
        id: u64,
        bytes: u64,
    },
    Finish {
        id: u64,
        sha256: String,
    },
    Receipt {
        id: u64,
    },
    Reject {
        id: u64,
        reason: FileFailure,
    },
    Cancel {
        id: u64,
        reason: FileFailure,
    },
    Error {
        reason: SessionError,
    },
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileFailure {
    Offline,
    Busy,
    InvalidFile,
    SourceRead,
    ReceiveWrite,
    Integrity,
}

impl fmt::Display for FileFailure {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(match self {
            Self::Offline => "peer is offline",
            Self::Busy => "a file transfer is already active in this direction",
            Self::InvalidFile => "filename is unsupported",
            Self::SourceRead => "sender could not read the source file",
            Self::ReceiveWrite => "receiver could not write or publish the file",
            Self::Integrity => "receiver detected a size or SHA-256 mismatch",
        })
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionError {
    InvalidPair,
    Full,
    Offline,
    Rotated,
    Slow,
    Protocol,
    Storage,
}

impl fmt::Display for SessionError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(match self {
            Self::InvalidPair => "invalid pair ID or pairing code",
            Self::Full => "pair already has two online clients",
            Self::Offline => "peer is offline",
            Self::Rotated => "pairing code rotated",
            Self::Slow => "client could not keep up with the relay",
            Self::Protocol => "invalid protocol message",
            Self::Storage => "relay could not save pairing state",
        })
    }
}

pub fn chunk_buffer(size: usize) -> BytesMut {
    let mut chunk = BytesMut::with_capacity(CHUNK_HEADER + size);
    chunk.resize(CHUNK_HEADER + size, 0);
    chunk
}

pub fn encode_chunk(id: u64, mut chunk: BytesMut) -> Bytes {
    (&mut chunk[..CHUNK_HEADER]).put_u64(id);
    chunk.freeze()
}

pub fn decode_chunk(chunk: &Bytes) -> Option<(u64, &[u8])> {
    let id = u64::from_be_bytes(chunk.get(..CHUNK_HEADER)?.try_into().ok()?);
    let data = &chunk[CHUNK_HEADER..];
    (1..=CHUNK_SIZE).contains(&data.len()).then_some((id, data))
}

pub fn next_chunk_size(remaining: u64) -> usize {
    remaining.min(CHUNK_SIZE as u64) as usize
}

pub fn valid_file_name(name: &str) -> bool {
    if name.is_empty()
        || name.len() > FILE_NAME_LIMIT
        || name.ends_with([' ', '.'])
        || name
            .chars()
            .any(|c| c.is_control() || "/\\:*?\"<>|".contains(c))
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return false;
    }
    !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

pub fn valid_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

pub fn valid_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 4096
        && token
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._~+/=".contains(&c))
}
