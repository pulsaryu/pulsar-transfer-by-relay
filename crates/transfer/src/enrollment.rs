use std::{
    fs::File,
    io::{self, Read, Write},
    net::SocketAddr,
    path::Path,
};

use pulsar_protocol::Pairing;
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "pairing.json";
const RECORD_LIMIT: u64 = 4096;

pub struct Enrollment {
    pub relay: SocketAddr,
    pub pairing: Pairing,
    pub registered: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    relay: SocketAddr,
    code: String,
    registered: bool,
}

impl Enrollment {
    pub fn read(state_dir: &Path) -> io::Result<Option<Self>> {
        let file = match File::open(state_dir.join(FILE_NAME)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > RECORD_LIMIT {
            return Err(invalid_record());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "saved pairing must be owner-only",
                ));
            }
        }
        let record: Record =
            serde_json::from_reader(file.take(RECORD_LIMIT)).map_err(|_| invalid_record())?;
        let pairing = Pairing::from_share_code(&record.code).ok_or_else(invalid_record)?;
        Ok(Some(Self {
            relay: record.relay,
            pairing,
            registered: record.registered,
        }))
    }

    pub fn save(&self, state_dir: &Path) -> io::Result<()> {
        let record = Record {
            relay: self.relay,
            code: self.pairing.share_code(),
            registered: self.registered,
        };
        write_private(
            &state_dir.join(FILE_NAME),
            &serde_json::to_vec(&record)?,
            true,
        )
    }
}

fn invalid_record() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid saved pairing record")
}

pub fn write_private(path: &Path, content: &[u8], replace: bool) -> io::Result<()> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(content)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    if replace {
        file.persist(path)
    } else {
        file.persist_noclobber(path)
    }
    .map_err(|error| error.error)?;
    #[cfg(unix)]
    File::open(directory)?.sync_all()?;
    Ok(())
}
