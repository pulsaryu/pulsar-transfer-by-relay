use std::sync::Arc;

use bytes::Bytes;
use pulsar_protocol::{
    CHUNK_WINDOW, Control, FileFailure, SessionError, TEXT_LIMIT, decode_chunk, next_chunk_size,
    valid_file_name, valid_hex,
};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

pub enum Frame {
    Control(Control),
    Chunk(Bytes),
}

pub struct Peer {
    pub frames: mpsc::Sender<Frame>,
    pub disconnect: watch::Sender<Option<SessionError>>,
}

pub struct Pair {
    pub code_hash: [u8; 32],
    peers: [Option<Arc<Peer>>; 2],
    transfers: [Option<Transfer>; 2],
}

#[derive(PartialEq, Eq)]
enum Phase {
    Offered,
    Streaming,
    Finished,
}

struct Transfer {
    id: u64,
    size: u64,
    sent: u64,
    received: u64,
    phase: Phase,
}

impl Pair {
    pub fn new(code_hash: [u8; 32]) -> Self {
        Self {
            code_hash,
            peers: [None, None],
            transfers: [None, None],
        }
    }

    pub fn enter(
        &mut self,
        pair_id: &str,
        code: Option<String>,
        peer: Arc<Peer>,
    ) -> Result<usize, SessionError> {
        let slot = self
            .peers
            .iter()
            .position(Option::is_none)
            .ok_or(SessionError::Full)?;
        let other = 1 - slot;
        let peer_online = self.peers[other].is_some();
        let paired = Control::Paired {
            pair_id: pair_id.to_owned(),
            code,
            peer_online,
        };
        peer.frames
            .try_send(Frame::Control(paired))
            .map_err(|_| SessionError::Slow)?;
        self.peers[slot] = Some(peer);
        if peer_online {
            self.send_control(pair_id, other, Control::Presence { online: true });
        }
        Ok(slot)
    }

    fn is_current(&self, slot: usize, peer: &Arc<Peer>) -> bool {
        self.peers[slot]
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, peer))
    }

    pub fn leave(&mut self, pair_id: &str, slot: usize, peer: &Arc<Peer>) {
        if self.is_current(slot, peer) {
            self.remove(pair_id, slot, None);
        }
    }

    pub fn rotate(&mut self, pair_id: &str, new_hash: [u8; 32]) {
        self.code_hash = new_hash;
        for peer in self.peers.iter_mut().filter_map(Option::take) {
            peer.disconnect.send_replace(Some(SessionError::Rotated));
        }
        self.stop_transfers(pair_id, "pairing code rotated");
    }

    fn stop_transfers(&mut self, pair_id: &str, reason: &str) {
        for transfer in self.transfers.iter_mut().filter_map(Option::take) {
            warn!(
                pair_id,
                bytes = transfer.sent,
                reason,
                "file transfer stopped"
            );
        }
    }

    fn remove(&mut self, pair_id: &str, slot: usize, reason: Option<SessionError>) {
        if let Some(peer) = self.peers[slot].take() {
            if let Some(reason) = reason {
                peer.disconnect.send_replace(Some(reason));
            }
            self.stop_transfers(pair_id, "peer disconnected");
            let other = 1 - slot;
            if let Some(peer) = &self.peers[other]
                && peer
                    .frames
                    .try_send(Frame::Control(Control::Presence { online: false }))
                    .is_err()
                && let Some(peer) = self.peers[other].take()
            {
                peer.disconnect.send_replace(Some(SessionError::Slow));
            }
        }
    }

    fn send(&mut self, pair_id: &str, slot: usize, frame: Frame) {
        if let Some(peer) = &self.peers[slot]
            && peer.frames.try_send(frame).is_err()
        {
            self.remove(pair_id, slot, Some(SessionError::Slow));
        }
    }

    fn send_control(&mut self, pair_id: &str, slot: usize, control: Control) {
        self.send(pair_id, slot, Frame::Control(control));
    }

    pub fn route(
        &mut self,
        pair_id: &str,
        slot: usize,
        peer: &Arc<Peer>,
        frame: Frame,
    ) -> Result<(), SessionError> {
        if !self.is_current(slot, peer) {
            return Ok(());
        }
        let other = 1 - slot;
        let control = match frame {
            Frame::Chunk(chunk) => return self.chunk(pair_id, slot, chunk),
            Frame::Control(control) => control,
        };
        match control {
            Control::Text { ref text } if text.len() <= TEXT_LIMIT => {
                if self.peers[other].is_some() {
                    self.send_control(pair_id, other, control);
                } else {
                    self.send_control(
                        pair_id,
                        slot,
                        Control::Error {
                            reason: SessionError::Offline,
                        },
                    );
                }
            }
            Control::Offer { id, ref name, size } => {
                let failure = if self.peers[other].is_none() {
                    Some(FileFailure::Offline)
                } else if self.transfers[slot].is_some() {
                    Some(FileFailure::Busy)
                } else if !valid_file_name(name) {
                    Some(FileFailure::InvalidFile)
                } else {
                    None
                };
                if let Some(reason) = failure {
                    warn!(pair_id, bytes = 0, %reason, "file offer rejected");
                    self.send_control(pair_id, slot, Control::Reject { id, reason });
                } else {
                    self.transfers[slot] = Some(Transfer {
                        id,
                        size,
                        sent: 0,
                        received: 0,
                        phase: Phase::Offered,
                    });
                    info!(pair_id, bytes = size, "file offered");
                    self.send_control(pair_id, other, control);
                }
            }
            Control::Ready { id } => {
                if let Some(file) = self.transfer(other, id) {
                    if file.phase != Phase::Offered {
                        return Err(SessionError::Protocol);
                    }
                    file.phase = Phase::Streaming;
                    self.send_control(pair_id, other, control);
                }
            }
            Control::Progress { id, bytes } => {
                if let Some(file) = self.transfer(other, id) {
                    let expected =
                        file.received + next_chunk_size(file.size - file.received) as u64;
                    if file.phase == Phase::Offered
                        || bytes <= file.received
                        || bytes != expected
                        || bytes > file.sent
                    {
                        return Err(SessionError::Protocol);
                    }
                    file.received = bytes;
                    self.send_control(pair_id, other, control);
                }
            }
            Control::Finish { id, ref sha256 } => {
                if let Some(file) = self.transfer(slot, id) {
                    if file.phase != Phase::Streaming
                        || file.sent != file.size
                        || !valid_hex(sha256, 64)
                    {
                        return Err(SessionError::Protocol);
                    }
                    file.phase = Phase::Finished;
                    self.send_control(pair_id, other, control);
                }
            }
            Control::Receipt { id } => {
                if let Some(file) = self.transfer(other, id) {
                    if file.phase != Phase::Finished || file.received != file.size {
                        return Err(SessionError::Protocol);
                    }
                    info!(pair_id, bytes = file.size, "file receipt confirmed");
                    self.transfers[other] = None;
                    self.send_control(pair_id, other, control);
                }
            }
            Control::Reject { id, reason } => {
                if self.stop_transfer(pair_id, other, id, reason) {
                    self.send_control(pair_id, other, control);
                }
            }
            Control::Cancel { id, reason } => {
                if self.stop_transfer(pair_id, slot, id, reason) {
                    self.send_control(pair_id, other, control);
                }
            }
            _ => return Err(SessionError::Protocol),
        }
        Ok(())
    }

    fn transfer(&mut self, slot: usize, id: u64) -> Option<&mut Transfer> {
        self.transfers[slot].as_mut().filter(|file| file.id == id)
    }

    fn chunk(&mut self, pair_id: &str, slot: usize, chunk: Bytes) -> Result<(), SessionError> {
        let (id, data) = decode_chunk(&chunk).ok_or(SessionError::Protocol)?;
        if let Some(file) = self.transfer(slot, id) {
            if file.phase != Phase::Streaming
                || data.len() != next_chunk_size(file.size - file.sent)
                || file.sent - file.received + data.len() as u64 > CHUNK_WINDOW
            {
                return Err(SessionError::Protocol);
            }
            file.sent += data.len() as u64;
            self.send(pair_id, 1 - slot, Frame::Chunk(chunk));
        }
        Ok(())
    }

    fn stop_transfer(
        &mut self,
        pair_id: &str,
        sender: usize,
        id: u64,
        reason: FileFailure,
    ) -> bool {
        if let Some(file) = self.transfer(sender, id) {
            warn!(pair_id, bytes = file.sent, %reason, "file transfer failed");
            self.transfers[sender] = None;
            return true;
        }
        false
    }
}
