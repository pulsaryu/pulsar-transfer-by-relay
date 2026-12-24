use std::{
    collections::HashMap,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use pulsar_protocol::{Control, PAIR_CODE_LEN, PAIR_ID_LEN, SessionError, valid_hex};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tracing::{info, warn};

use crate::pair::{Pair, Peer};

pub struct Store {
    pairs: HashMap<String, Pair>,
    dir: PathBuf,
    _lock: File,
}

#[derive(Serialize, Deserialize)]
struct Record {
    code_hash: [u8; 32],
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum Rotation {
    Success { code: String, durable: bool },
    Failure { error: String },
}

pub fn digest(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

fn random_hex<const N: usize>() -> Result<String> {
    let mut random = [0; N];
    getrandom::fill(&mut random)
        .map_err(|error| anyhow::anyhow!("OS random generator: {error}"))?;
    Ok(hex::encode(random))
}

pub fn private_directory(path: &Path) -> Result<File> {
    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).with_context(|| format!("create {}", path.display())),
    }
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        bail!("{} must be a private directory (mode 0700)", path.display());
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path.join(".lock"))?;
    lock.try_lock()
        .with_context(|| format!("lock {}", path.display()))?;
    Ok(lock)
}

impl Store {
    pub fn open(dir: PathBuf) -> Result<Self> {
        let lock = private_directory(&dir)?;
        let mut pairs = HashMap::new();
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "pair") {
                continue;
            }
            let id = path.file_stem().and_then(|id| id.to_str()).unwrap_or("");
            let meta = path.symlink_metadata()?;
            if !valid_hex(id, PAIR_ID_LEN)
                || !meta.is_file()
                || meta.permissions().mode() & 0o077 != 0
            {
                bail!("invalid pair record {}", path.display());
            }
            let record: Record = serde_json::from_reader(File::open(&path)?)
                .with_context(|| format!("read pair record {}", path.display()))?;
            pairs.insert(id.to_owned(), Pair::new(record.code_hash));
        }
        Ok(Self {
            pairs,
            dir,
            _lock: lock,
        })
    }

    fn persist(&self, id: &str, code_hash: [u8; 32]) -> Result<bool> {
        let destination = self.dir.join(format!("{id}.pair"));
        let mut temp = tempfile::NamedTempFile::new_in(&self.dir)?;
        serde_json::to_writer(&mut temp, &Record { code_hash })?;
        temp.write_all(b"\n")?;
        temp.as_file().sync_all()?;
        temp.persist(&destination).map_err(|error| error.error)?;

        // The rename committed. Apply it in memory even if the directory sync fails.
        match File::open(&self.dir).and_then(|dir| dir.sync_all()) {
            Ok(()) => Ok(true),
            Err(error) => {
                warn!(pair_id = id, %error, "pair saved but directory sync failed");
                Ok(false)
            }
        }
    }

    fn create(&mut self, peer: Arc<Peer>) -> Result<(String, usize)> {
        let pair_id = loop {
            let candidate = random_hex::<16>()?;
            if !self.pairs.contains_key(&candidate) {
                break candidate;
            }
        };
        let code = random_hex::<32>()?;
        let hash = digest(&code);
        self.persist(&pair_id, hash)?;
        let mut pair = Pair::new(hash);
        let slot = pair
            .enter(&pair_id, Some(code), peer)
            .map_err(|err| anyhow::anyhow!("{err}"))?;
        self.pairs.insert(pair_id.clone(), pair);
        Ok((pair_id, slot))
    }

    pub fn admit(
        &mut self,
        request: Control,
        peer: Arc<Peer>,
    ) -> Result<(String, usize), SessionError> {
        match request {
            Control::Create => self.create(peer).map_err(|error| {
                warn!(%error, "could not create pair");
                SessionError::Storage
            }),
            Control::Join { pair_id, code } => self.join(pair_id, &code, peer, false),
            Control::Register { pair_id, code } => self.join(pair_id, &code, peer, true),
            _ => Err(SessionError::Protocol),
        }
    }

    fn join(
        &mut self,
        pair_id: String,
        code: &str,
        peer: Arc<Peer>,
        register: bool,
    ) -> Result<(String, usize), SessionError> {
        if !valid_hex(&pair_id, PAIR_ID_LEN) || !valid_hex(code, PAIR_CODE_LEN) {
            return Err(SessionError::InvalidPair);
        }
        let hash = digest(code);
        // A receiver saves its generated credentials before requesting registration.
        // Retrying after a lost response can join only with the currently valid code.
        if register && !self.pairs.contains_key(&pair_id) {
            self.persist(&pair_id, hash).map_err(|error| {
                warn!(%error, "could not register pair");
                SessionError::Storage
            })?;
            self.pairs.insert(pair_id.clone(), Pair::new(hash));
        }
        let pair = self
            .pairs
            .get_mut(&pair_id)
            .ok_or(SessionError::InvalidPair)?;
        if !bool::from(pair.code_hash.ct_eq(&hash)) {
            return Err(SessionError::InvalidPair);
        }
        let slot = pair.enter(&pair_id, None, peer)?;
        Ok((pair_id, slot))
    }

    pub fn rotate(&mut self, pair_id: &str) -> Result<Rotation> {
        let Some(pair) = self.pairs.get(pair_id) else {
            return Ok(Rotation::Failure {
                error: "unknown pair ID".into(),
            });
        };
        let (code, new_hash) = loop {
            let code = random_hex::<32>()?;
            let hash = digest(&code);
            if hash != pair.code_hash {
                break (code, hash);
            }
        };
        let durable = self.persist(pair_id, new_hash)?;
        self.pairs
            .get_mut(pair_id)
            .unwrap()
            .rotate(pair_id, new_hash);
        info!(pair_id, "pairing code rotated");
        Ok(Rotation::Success { code, durable })
    }

    pub fn pair(&mut self, pair_id: &str) -> &mut Pair {
        self.pairs
            .get_mut(pair_id)
            .expect("admitted pairing exists")
    }
}
