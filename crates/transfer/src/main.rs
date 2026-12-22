mod connection;
mod files;
mod send;

use std::{
    fs,
    io::{self, BufRead},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use pulsar_protocol::{
    Control, FileFailure, HANDSHAKE_TIMEOUT, IDLE_TIMEOUT, IO_TIMEOUT, PAIR_CODE_LEN, PAIR_ID_LEN,
    SessionError, TEXT_LIMIT, decode_chunk, valid_file_name, valid_hex, valid_token,
};
use tokio::{
    sync::mpsc,
    time::{Instant, sleep_until, timeout},
};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use connection::Socket;
use files::{Incoming, Outgoing};

#[derive(Parser)]
#[command(version, about = "Send text and files through a Pulsar relay")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a reusable pair and wait for a peer.
    Create(Connection),
    /// Join or rejoin an existing pair.
    Join {
        pair_id: String,
        /// Read the pairing code from a file instead of prompting.
        #[arg(long)]
        code_file: Option<PathBuf>,
        #[command(flatten)]
        connection: Connection,
    },
    /// Join an existing pair, send one text or file, and exit.
    Send(send::Options),
}

#[derive(Args)]
struct Endpoint {
    /// Relay endpoint, such as wss://192.0.2.10/v1/ws.
    #[arg(long)]
    relay: String,
    /// PEM file containing the private CA root certificate.
    #[arg(long)]
    ca_file: PathBuf,
}

#[derive(Args)]
struct Connection {
    #[command(flatten)]
    endpoint: Endpoint,
    /// Read the relay access token from a file instead of prompting.
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Directory for completed downloads.
    #[arg(long, default_value = "./received")]
    receive_dir: PathBuf,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let (connection, request) = match Cli::parse().command {
        Command::Create(connection) => (connection, Control::Create),
        Command::Join {
            pair_id,
            code_file,
            connection,
        } => (connection, join_request(pair_id, code_file.as_deref())?),
        Command::Send(options) => return send::run(options).await,
    };
    let token = read_token(connection.token_file.as_deref())?;
    let Endpoint { relay, ca_file } = connection.endpoint;
    let mut socket = connection::connect(&relay, &ca_file, &token, None).await?;
    let peer_online = timeout(HANDSHAKE_TIMEOUT, pair(&mut socket, request))
        .await
        .context("pairing response timed out")??;
    println!("Enter a line of text, /send <file path>, or /quit.");
    run(socket, peer_online, connection.receive_dir).await
}

fn join_request(pair_id: String, code_file: Option<&Path>) -> Result<Control> {
    if !valid_hex(&pair_id, PAIR_ID_LEN) {
        bail!("invalid pair ID");
    }
    let code = read_secret(code_file, "Pairing code")?;
    if !valid_hex(&code, PAIR_CODE_LEN) {
        bail!("invalid pairing code format");
    }
    Ok(Control::Join { pair_id, code })
}

fn read_token(path: Option<&Path>) -> Result<String> {
    let token = read_secret(path, "Relay access token")?;
    if !valid_token(&token) {
        bail!("invalid access token format");
    }
    Ok(token)
}

fn read_secret(path: Option<&Path>, label: &str) -> Result<String> {
    let value = match path {
        Some(path) => fs::read_to_string(path)
            .with_context(|| format!("read {label} file {}", path.display()))?,
        None => rpassword::prompt_password(format!("{label}: "))
            .with_context(|| format!("read {label}"))?,
    };
    Ok(value.trim().to_owned())
}

fn control_message(control: &Control) -> Result<Message> {
    Ok(Message::Text(serde_json::to_string(control)?.into()))
}

async fn pair(socket: &mut Socket, request: Control) -> Result<bool> {
    socket.send(control_message(&request)?).await?;
    while let Some(message) = socket.next().await {
        match message? {
            Message::Text(json) => match serde_json::from_str(json.as_str())? {
                Control::Paired {
                    pair_id,
                    code,
                    peer_online,
                } => {
                    println!("Pair ID: {pair_id}");
                    if let Some(code) = code {
                        println!("Pair code: {code}");
                    }
                    print_presence(peer_online);
                    return Ok(peer_online);
                }
                Control::Error { reason } => bail!("pairing declined: {reason}"),
                _ => bail!("unexpected pairing response"),
            },
            Message::Ping(data) => socket.send(Message::Pong(data)).await?,
            Message::Pong(_) => {}
            _ => break,
        }
    }
    bail!("relay closed the connection during pairing")
}

async fn run(socket: Socket, peer_online: bool, receive_dir: PathBuf) -> Result<()> {
    let (mut writer, mut reader) = socket.split();
    let (outbound, mut pending) = mpsc::channel(8);
    let mut commands = read_commands()?;
    let mut session = Session {
        peer_online,
        receive_dir,
        outbound,
        incoming: None,
        outgoing: None,
    };

    let result = tokio::select! {
        result = session.run(&mut reader, &mut commands) => result,
        result = write_frames(&mut writer, &mut pending) => result,
        result = tokio::signal::ctrl_c() => result.context("listen for interrupt"),
    };
    session.stop_transfers(if result.is_ok() {
        "session ended"
    } else {
        "relay disconnected"
    });
    let _ = timeout(Duration::from_secs(2), writer.send(Message::Close(None))).await;
    if result.is_err() {
        eprintln!(
            "Relay disconnected. Use join with the pair ID and current code, then resend manually."
        );
    }
    result
}

fn read_commands() -> io::Result<mpsc::Receiver<String>> {
    let (commands, receiver) = mpsc::channel(8);
    thread::Builder::new()
        .name("terminal-input".into())
        .spawn(move || {
            let mut input = io::stdin().lock();
            loop {
                let mut line = String::new();
                match input.read_line(&mut line) {
                    Ok(0) => return,
                    Ok(_) => {
                        if line.ends_with('\n') {
                            line.pop();
                            if line.ends_with('\r') {
                                line.pop();
                            }
                        }
                        if commands.blocking_send(line).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        eprintln!("Could not read terminal input: {error}");
                        return;
                    }
                }
            }
        })?;
    Ok(receiver)
}

async fn write_frames(
    writer: &mut (impl Sink<Message, Error = WsError> + Unpin),
    pending: &mut mpsc::Receiver<Message>,
) -> Result<()> {
    while let Some(message) = pending.recv().await {
        timeout(IO_TIMEOUT, writer.send(message))
            .await
            .context("relay write timed out")??;
    }
    Ok(())
}

struct Session {
    peer_online: bool,
    receive_dir: PathBuf,
    outbound: mpsc::Sender<Message>,
    incoming: Option<Incoming>,
    outgoing: Option<Outgoing>,
}

impl Session {
    async fn run(
        &mut self,
        reader: &mut (impl Stream<Item = Result<Message, WsError>> + Unpin),
        commands: &mut mpsc::Receiver<String>,
    ) -> Result<()> {
        let outbound = self.outbound.clone();
        let mut last_seen = Instant::now();
        loop {
            tokio::select! {
                message = reader.next() => {
                    let message = message.context("relay closed the connection")??;
                    self.handle_message(message).await?;
                    last_seen = Instant::now();
                }
                line = commands.recv() => match line {
                    Some(line) if line != "/quit" => self.input(line).await?,
                    _ => return Ok(()),
                },
                permit = outbound.reserve(), if self.outgoing.as_ref().is_some_and(Outgoing::can_send) => {
                    self.send_chunk(permit.context("relay writer closed")?).await?;
                }
                _ = sleep_until(last_seen + IDLE_TIMEOUT) => bail!("relay heartbeat timed out"),
            }
        }
    }

    fn stop_transfers(&mut self, reason: &str) {
        if let Some(file) = self.outgoing.take() {
            eprintln!(
                "Send stopped after {} bytes: {reason}. Resend manually.",
                file.sent
            );
        }
        if let Some(file) = self.incoming.take() {
            eprintln!("Receive stopped after {} bytes: {reason}.", file.received);
        }
    }

    async fn send(&self, control: Control) -> Result<()> {
        self.outbound
            .send(control_message(&control)?)
            .await
            .context("relay writer closed")
    }

    async fn input(&mut self, line: String) -> Result<()> {
        if line == "/send" || line == "/send " {
            eprintln!("Use /send <file path>.");
        } else if !self.peer_online {
            eprintln!("Peer offline. Resend when the peer returns.");
        } else if let Some(path) = line.strip_prefix("/send ") {
            if self.outgoing.is_some() {
                eprintln!("A file send is already active.");
                return Ok(());
            }
            let path = path
                .strip_prefix('"')
                .and_then(|p| p.strip_suffix('"'))
                .unwrap_or(path);
            match Outgoing::open(Path::new(path)).await {
                Ok(file) => {
                    println!("Offering {} ({} bytes).", file.name, file.size);
                    self.send(file.offer()).await?;
                    self.outgoing = Some(file);
                }
                Err(error) => eprintln!("Send failed: {error:#}"),
            }
        } else if line.len() <= TEXT_LIMIT {
            self.send(Control::Text { text: line }).await?;
        } else {
            eprintln!("Text exceeds {TEXT_LIMIT} UTF-8 bytes.");
        }
        Ok(())
    }

    async fn send_chunk(&mut self, permit: mpsc::Permit<'_, Message>) -> Result<()> {
        let file = self.outgoing.as_mut().expect("send ready");
        let message = match file.next_message().await {
            Ok(message) => message,
            Err(error) => {
                eprintln!("Send failed after {} bytes: {error:#}", file.sent);
                let id = file.id;
                self.outgoing = None;
                control_message(&Control::Cancel {
                    id,
                    reason: FileFailure::SourceRead,
                })?
            }
        };
        permit.send(message);
        Ok(())
    }

    async fn handle_message(&mut self, message: Message) -> Result<()> {
        let control = match message {
            Message::Text(json) => {
                serde_json::from_str(json.as_str()).context("invalid relay control message")?
            }
            Message::Binary(chunk) => return self.receive_chunk(&chunk).await,
            Message::Close(_) => bail!("relay closed the connection"),
            Message::Ping(data) => {
                self.outbound
                    .send(Message::Pong(data))
                    .await
                    .context("relay writer closed")?;
                return Ok(());
            }
            Message::Pong(_) => return Ok(()),
            Message::Frame(_) => bail!("unexpected WebSocket frame"),
        };
        match control {
            Control::Presence { online } => {
                self.peer_online = online;
                if !online {
                    self.stop_transfers("peer disconnected");
                }
                print_presence(online);
            }
            Control::Text { text } => {
                println!("Peer: {}", display_text(&text));
            }
            Control::Offer { id, name, size } => self.receive_offer(id, name, size).await?,
            Control::Ready { id } => {
                if let Some(file) = self.outgoing.as_mut().filter(|file| file.id == id) {
                    file.ready = true;
                }
            }
            Control::Progress { id, bytes } => {
                if let Some(file) = self.outgoing.as_mut().filter(|file| file.id == id) {
                    file.confirm_progress(bytes)?;
                }
            }
            Control::Finish { id, sha256 } => self.receive_finish(id, &sha256).await?,
            Control::Receipt { id } => {
                if self.outgoing.as_ref().is_some_and(|file| file.id == id) {
                    let file = self.outgoing.take().unwrap();
                    file.verify_receipt()?;
                    println!("Send complete ({} bytes): {}", file.size, file.name);
                }
            }
            Control::Reject { id, reason } => {
                if self.outgoing.as_ref().is_some_and(|file| file.id == id) {
                    let file = self.outgoing.take().unwrap();
                    eprintln!("Send failed after {} bytes: {reason}.", file.sent);
                }
            }
            Control::Cancel { id, reason } => {
                if self.incoming.as_ref().is_some_and(|file| file.id == id) {
                    let file = self.incoming.take().unwrap();
                    eprintln!("Receive failed after {} bytes: {reason}.", file.received);
                }
            }
            Control::Error {
                reason: SessionError::Offline,
            } => eprintln!("Peer offline. Resend when the peer returns."),
            Control::Error { reason } => bail!("{reason}"),
            _ => bail!("unexpected relay control message"),
        }
        Ok(())
    }

    async fn receive_offer(&mut self, id: u64, name: String, size: u64) -> Result<()> {
        let reason = if self.incoming.is_some() {
            FileFailure::Busy
        } else if !valid_file_name(&name) {
            FileFailure::InvalidFile
        } else {
            match Incoming::open(&self.receive_dir, id, name, size).await {
                Ok(file) => {
                    self.incoming = Some(file);
                    return self.send(Control::Ready { id }).await;
                }
                Err(error) => {
                    eprintln!("Receive failed: {error:#}");
                    return self
                        .send(Control::Reject {
                            id,
                            reason: FileFailure::ReceiveWrite,
                        })
                        .await;
                }
            }
        };
        eprintln!("Receive failed: {reason}.");
        self.send(Control::Reject { id, reason }).await
    }

    async fn receive_chunk(&mut self, chunk: &bytes::Bytes) -> Result<()> {
        let (id, data) = decode_chunk(chunk).context("invalid relay file chunk")?;
        let Some(file) = self.incoming.as_mut().filter(|file| file.id == id) else {
            return Ok(());
        };
        if data.len() != file.remaining_chunk_size() {
            self.incoming = None;
            eprintln!("Receive failed: file size mismatch.");
            return self
                .send(Control::Reject {
                    id,
                    reason: FileFailure::Integrity,
                })
                .await;
        }
        if let Err(error) = file.append(data).await {
            eprintln!("Receive failed after {} bytes: {error:#}", file.received);
            self.incoming = None;
            return self
                .send(Control::Reject {
                    id,
                    reason: FileFailure::ReceiveWrite,
                })
                .await;
        }
        let bytes = file.received;
        self.send(Control::Progress { id, bytes }).await
    }

    async fn receive_finish(&mut self, id: u64, sha256: &str) -> Result<()> {
        if self.incoming.as_ref().is_none_or(|file| file.id != id) {
            return Ok(());
        }
        let file = self.incoming.take().unwrap();
        if !file.verified(sha256) {
            eprintln!(
                "Receive failed after {} bytes: size or SHA-256 mismatch.",
                file.received
            );
            drop(file);
            return self
                .send(Control::Reject {
                    id,
                    reason: FileFailure::Integrity,
                })
                .await;
        }
        let size = file.size;
        match file.publish(&self.receive_dir).await {
            Ok(path) => {
                println!("Receive complete ({size} bytes): {}", path.display());
                self.send(Control::Receipt { id }).await
            }
            Err(error) => {
                eprintln!("Receive failed after {size} bytes: {error:#}");
                self.send(Control::Reject {
                    id,
                    reason: FileFailure::ReceiveWrite,
                })
                .await
            }
        }
    }
}

fn print_presence(online: bool) {
    if online {
        println!("Peer online.");
    } else {
        println!("Peer offline. The peer can rejoin this pair.");
    }
}

fn display_text(text: &str) -> String {
    let mut safe = String::with_capacity(text.len());
    for character in text.chars() {
        if character.is_control() {
            safe.extend(character.escape_default());
        } else {
            safe.push(character);
        }
    }
    safe
}
