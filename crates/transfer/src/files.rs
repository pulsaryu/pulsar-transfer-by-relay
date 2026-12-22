use std::{
    io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use pulsar_protocol::{
    CHUNK_HEADER, CHUNK_WINDOW, Control, FILE_NAME_LIMIT, chunk_buffer, encode_chunk,
    next_chunk_size, valid_file_name,
};
use sha2::{Digest, Sha256};
use tempfile::TempPath;
use tokio::{
    fs::{self, File},
    io::{AsyncReadExt, AsyncWriteExt},
};
use tokio_tungstenite::tungstenite::Message;

use crate::control_message;

pub struct Outgoing {
    pub id: u64,
    pub name: String,
    pub size: u64,
    pub sent: u64,
    pub confirmed: u64,
    pub ready: bool,
    pub finished: bool,
    file: File,
    hash: Sha256,
}

impl Outgoing {
    pub async fn open(path: &Path) -> Result<Self> {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .context("filename must be UTF-8")?;
        if !valid_file_name(name) {
            bail!("filename is unsupported");
        }
        if !fs::metadata(path).await?.is_file() {
            bail!("source must be a regular file");
        }
        let file = File::open(path).await?;
        let meta = file.metadata().await?;
        if !meta.is_file() {
            bail!("source must be a regular file");
        }
        let mut random = [0; size_of::<u64>()];
        getrandom::fill(&mut random)
            .map_err(|error| anyhow::anyhow!("OS random generator: {error}"))?;
        Ok(Self {
            id: u64::from_ne_bytes(random),
            name: name.to_owned(),
            size: meta.len(),
            sent: 0,
            confirmed: 0,
            ready: false,
            finished: false,
            file,
            hash: Sha256::new(),
        })
    }

    pub fn offer(&self) -> Control {
        Control::Offer {
            id: self.id,
            name: self.name.clone(),
            size: self.size,
        }
    }

    pub fn can_send(&self) -> bool {
        let next = next_chunk_size(self.size - self.sent) as u64;
        self.ready && !self.finished && self.sent - self.confirmed + next <= CHUNK_WINDOW
    }

    pub fn confirm_progress(&mut self, bytes: u64) -> Result<()> {
        let expected = self.confirmed + next_chunk_size(self.size - self.confirmed) as u64;
        if bytes != expected || bytes <= self.confirmed || bytes > self.sent {
            bail!("invalid transfer progress from relay");
        }
        self.confirmed = bytes;
        Ok(())
    }

    pub fn verify_receipt(&self) -> Result<()> {
        if !self.finished || self.confirmed != self.size {
            bail!("relay confirmed a file before transfer finished");
        }
        Ok(())
    }

    pub async fn next_message(&mut self) -> Result<Message> {
        let len = next_chunk_size(self.size - self.sent);
        if len == 0 {
            if self.file.read(&mut [0]).await? != 0 {
                bail!("source grew during transfer");
            }
            let sha256 = hex::encode(self.hash.clone().finalize());
            self.finished = true;
            return control_message(&Control::Finish {
                id: self.id,
                sha256,
            });
        }
        let mut chunk = chunk_buffer(len);
        let data = &mut chunk[CHUNK_HEADER..];
        self.file.read_exact(data).await?;
        self.hash.update(data);
        self.sent += len as u64;
        Ok(Message::Binary(encode_chunk(self.id, chunk)))
    }
}

pub struct Incoming {
    pub id: u64,
    pub size: u64,
    pub received: u64,
    name: String,
    file: File,
    path: TempPath,
    hash: Sha256,
}

impl Incoming {
    pub async fn open(dir: &Path, id: u64, name: String, size: u64) -> Result<Self> {
        fs::create_dir_all(dir)
            .await
            .context("create receiving directory")?;
        let temp = tempfile::Builder::new()
            .prefix(".pulsar-")
            .suffix(".part")
            .tempfile_in(dir)
            .context("create receiving temporary file")?;
        let (file, path) = temp.into_parts();
        Ok(Self {
            id,
            size,
            received: 0,
            name,
            file: File::from_std(file),
            path,
            hash: Sha256::new(),
        })
    }

    pub fn remaining_chunk_size(&self) -> usize {
        next_chunk_size(self.size - self.received)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub async fn append(&mut self, data: &[u8]) -> Result<()> {
        self.file
            .write_all(data)
            .await
            .context("write receiving temporary file")?;
        self.hash.update(data);
        self.received += data.len() as u64;
        Ok(())
    }

    pub fn verified(&self, sha256: &str) -> bool {
        self.received == self.size && hex::encode(self.hash.clone().finalize()) == sha256
    }

    pub async fn publish(mut self, dir: &Path) -> Result<PathBuf> {
        self.file
            .flush()
            .await
            .context("flush receiving temporary file")?;
        self.file
            .sync_all()
            .await
            .context("sync receiving temporary file")?;
        drop(self.file);

        let mut temp = self.path;
        for index in 0u64.. {
            let path = dir.join(if index == 0 {
                self.name.clone()
            } else {
                numbered(&self.name, index)
            });
            match temp.persist_noclobber(&path) {
                Ok(()) => return Ok(path),
                Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                    temp = error.path
                }
                Err(error) => return Err(error.error).context("publish receiving file"),
            }
        }
        unreachable!("filename numbering exhausted")
    }
}

fn numbered(name: &str, index: u64) -> String {
    let suffix = format!(" ({index})");
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    };
    let available = FILE_NAME_LIMIT - suffix.len();
    let extension = &extension[..extension.floor_char_boundary(available - 4)];
    let stem = &stem[..stem.floor_char_boundary(available - extension.len())];
    format!("{stem}{suffix}{extension}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn verification_checks_both_file_length_and_digest() {
        let directory = tempfile::tempdir().unwrap();
        let mut file = Incoming::open(directory.path(), 1, "data.bin".into(), 2)
            .await
            .unwrap();
        file.append(b"a").await.unwrap();
        let partial_hash = hex::encode(Sha256::digest(b"a"));
        assert!(!file.verified(&partial_hash));

        file.append(b"b").await.unwrap();
        assert!(!file.verified(&partial_hash));
        assert!(file.verified(&hex::encode(Sha256::digest(b"ab"))));
    }
}
