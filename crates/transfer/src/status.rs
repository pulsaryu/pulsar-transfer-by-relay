use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

pub const SNAPSHOT_FILE: &str = "status.json";
pub const LOG_FILE: &str = "receive.log";
pub const RECENT_LIMIT: usize = 8;
pub const VERSION: u32 = 1;
const STALE_AFTER: u64 = 20;
const SNAPSHOT_LIMIT: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Connecting,
    Waiting,
    Receiving,
    Reconnecting,
    Stopped,
    Fault,
}

#[derive(Serialize, Deserialize)]
pub struct Progress {
    pub name: String,
    pub bytes: u64,
    pub size: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Receipt {
    pub at: u64,
    pub name: Option<String>,
    pub bytes: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Snapshot {
    pub version: u32,
    pub heartbeat: u64,
    pub phase: Phase,
    pub peer_online: bool,
    pub receive_dir: String,
    pub detail: Option<String>,
    pub file: Option<Progress>,
    pub recent: Vec<Receipt>,
}

impl Snapshot {
    pub fn read(directory: &Path) -> io::Result<Self> {
        let mut data = Vec::new();
        File::open(directory.join(SNAPSHOT_FILE))?
            .take(SNAPSHOT_LIMIT + 1)
            .read_to_end(&mut data)?;
        if data.len() as u64 > SNAPSHOT_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot too large",
            ));
        }
        let snapshot: Self = serde_json::from_slice(&data)?;
        if snapshot.version != VERSION || snapshot.recent.len() > RECENT_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported snapshot",
            ));
        }
        Ok(snapshot)
    }

    pub fn is_stale(&self) -> bool {
        self.heartbeat.abs_diff(now()) > STALE_AFTER
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn default_directory() -> PathBuf {
    #[cfg(windows)]
    if let Some(program_data) = std::env::var_os("ProgramData") {
        return PathBuf::from(program_data).join("Pulsar").join("state");
    }
    PathBuf::from("./pulsar-state")
}

pub fn enrollment_directory() -> io::Result<PathBuf> {
    #[cfg(windows)]
    {
        let profile = std::env::var_os("LOCALAPPDATA")
            .filter(|path| !path.is_empty())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA is unavailable")
            })?;
        Ok(PathBuf::from(profile).join("Pulsar").join("state"))
    }
    #[cfg(not(windows))]
    Ok(default_directory())
}
