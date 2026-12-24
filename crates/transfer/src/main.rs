mod connection;
mod files;
mod receive;
mod send;

use std::{
    fmt, fs,
    io::{self, BufRead},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use pulsar_protocol::{
    Control, FileFailure, HANDSHAKE_TIMEOUT, IDLE_TIMEOUT, IO_TIMEOUT, PAIR_ID_LEN, Pairing,
    SessionError, TEXT_LIMIT, decode_chunk, default_token, read_token_file, valid_file_name,
    valid_hex, valid_token,
};
use pulsar_transfer::enrollment::write_private;
use tokio::{
    sync::mpsc,
    time::{Instant, sleep_until, timeout},
};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use connection::Socket;
use files::{Incoming, Outgoing};
use receive::Monitor;

#[derive(Parser)]
#[command(version, about = "Send text and files through a Pulsar relay")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a reusable pair and wait for a peer.
    Create {
        /// Save the new share code to a private file without displaying it.
        #[arg(long)]
        code_file: Option<PathBuf>,
        #[command(flatten)]
        connection: Connection,
    },
    /// Join or rejoin an existing pair.
    Join {
        #[command(flatten)]
        pairing: PairingInput,
        #[command(flatten)]
        connection: Connection,
    },
    /// Join an existing pair, send one text or file, and exit.
    Send(send::Options),
    /// Keep receiving texts and files for an existing pair without terminal input.
    Receive(receive::Options),
}

#[derive(Args)]
struct Endpoint {
    /// Relay endpoint override, such as wss://192.0.2.10/v1/ws.
    #[arg(long)]
    relay: Option<String>,
    /// Replace the built-in relay CA with the roots in this PEM file.
    #[arg(long, value_name = "PEM_FILE")]
    ca_file: Option<PathBuf>,
}

impl Endpoint {
    fn relay(&self) -> Result<&str> {
        self.relay
            .as_deref()
            .or_else(|| option_env!("PULSAR_DEFAULT_RELAY").filter(|url| !url.is_empty()))
            .context("relay address is required; use --relay")
    }
}

#[derive(Args)]
struct PairingInput {
    /// Legacy pair ID. Omit it when using a share code.
    pair_id: Option<String>,
    /// Read a share code from a file, or a legacy code when given a pair ID.
    #[arg(long)]
    code_file: Option<PathBuf>,
}

impl PairingInput {
    fn read(self, interactive: bool) -> Result<Pairing> {
        if self
            .pair_id
            .as_deref()
            .is_some_and(|id| !valid_hex(id, PAIR_ID_LEN))
        {
            bail!("invalid pair ID; enter a share code at the prompt or use --code-file");
        }
        let code = match self.code_file {
            Some(path) => fs::read_to_string(path)
                .context("read pairing code file")?
                .trim()
                .to_owned(),
            None if interactive => prompt_secret("Pairing code")?,
            None => bail!("pairing code file is required; use --code-file"),
        };
        if let Some(pairing) = Pairing::from_share_code(&code) {
            if self.pair_id.is_some_and(|id| id != pairing.pair_id()) {
                bail!("pair ID does not match the share code");
            }
            return Ok(pairing);
        }
        match self.pair_id {
            Some(pair_id) => Pairing::new(pair_id, code).context("invalid pairing code format"),
            None => bail!("invalid share code format"),
        }
    }
}

#[derive(Args)]
struct Connection {
    #[command(flatten)]
    endpoint: Endpoint,
    /// Override the built-in relay access token with a file.
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Directory for completed downloads.
    #[arg(long, default_value = "./received")]
    receive_dir: PathBuf,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let (connection, request, output_file) = match Cli::parse().command {
        Command::Create {
            code_file,
            connection,
        } => (connection, Control::Create, code_file),
        Command::Join {
            pairing,
            connection,
        } => (connection, pairing.read(true)?.join_request(), None),
        Command::Send(options) => return send::run(options).await,
        Command::Receive(options) => return receive::run(options).await,
    };
    let token = read_token(connection.token_file.as_deref(), true)?;
    let endpoint = connection.endpoint;
    let mut socket =
        connection::connect(endpoint.relay()?, endpoint.ca_file.as_deref(), &token, None).await?;
    let peer_online = timeout(
        HANDSHAKE_TIMEOUT,
        pair(&mut socket, request, output_file.as_deref()),
    )
    .await
    .context("pairing response timed out")??;
    println!("Enter a line of text, /send <file path>, or /quit.");
    let result = run_session(
        socket,
        peer_online,
        &connection.receive_dir,
        Some(read_commands()?),
        None,
    )
    .await;
    if result.is_err() {
        eprintln!(
            "Relay disconnected. Use join with the current share code, then resend manually."
        );
    }
    result
}

fn read_token(path: Option<&Path>, interactive: bool) -> Result<String> {
    if let Some(path) = path {
        return read_token_file(path).context("read Relay access token file");
    }
    if let Some(token) = default_token() {
        return Ok(token.to_owned());
    }
    if !interactive {
        bail!("relay access token is required; use --token-file");
    }
    let token = prompt_secret("Relay access token")?;
    if !valid_token(&token) {
        bail!("invalid access token format");
    }
    Ok(token)
}

fn prompt_secret(label: &str) -> Result<String> {
    let value = rpassword::prompt_password(format!("{label}: "))
        .with_context(|| format!("read {label}"))?;
    Ok(value.trim().to_owned())
}

fn control_message(control: &Control) -> Result<Message> {
    Ok(Message::Text(serde_json::to_string(control)?.into()))
}

async fn pair(socket: &mut Socket, request: Control, output_file: Option<&Path>) -> Result<bool> {
    let paired = request_pair(socket, &request).await?;
    let credentials = if matches!(request, Control::Create) {
        let code = paired
            .code
            .context("relay did not include a pairing code")?;
        let pairing = Pairing::new(paired.pair_id.clone(), code)
            .context("relay returned invalid pairing credentials")?;
        let share = pairing.share_code();
        if let Some(path) = output_file {
            write_private(path, share.as_bytes(), false).context("save share code file")?;
            None
        } else {
            println!("Share code: {share}");
            Some(pairing)
        }
    } else {
        None
    };
    println!("Pair ID: {}", paired.pair_id);
    if let Some(pairing) = credentials {
        println!("Pair code: {}", pairing.code());
    }
    print_presence(paired.peer_online);
    Ok(paired.peer_online)
}

struct Paired {
    pair_id: String,
    code: Option<String>,
    peer_online: bool,
}

#[derive(Debug)]
struct RelayDeclined(SessionError);

impl fmt::Display for RelayDeclined {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for RelayDeclined {}

async fn request_pair(socket: &mut Socket, request: &Control) -> Result<Paired> {
    socket.send(control_message(request)?).await?;
    while let Some(message) = socket.next().await {
        match message? {
            Message::Text(json) => match parse_control(json.as_str())? {
                Control::Paired {
                    pair_id,
                    code,
                    peer_online,
                } => {
                    return Ok(Paired {
                        pair_id,
                        code,
                        peer_online,
                    });
                }
                Control::Error { reason } => {
                    return Err(RelayDeclined(reason)).context("pairing declined");
                }
                _ => bail!("unexpected pairing response"),
            },
            Message::Ping(data) => socket.send(Message::Pong(data)).await?,
            Message::Pong(_) => {}
            _ => break,
        }
    }
    bail!("relay closed the connection during pairing")
}

fn parse_control(json: &str) -> Result<Control> {
    serde_json::from_str(json).map_err(|_| anyhow::anyhow!("invalid relay control message"))
}

async fn run_session(
    socket: Socket,
    peer_online: bool,
    receive_dir: &Path,
    mut commands: Option<mpsc::Receiver<String>>,
    monitor: Option<&Monitor>,
) -> Result<()> {
    let (mut writer, mut reader) = socket.split();
    let (outbound, mut pending) = mpsc::channel(8);
    let mut session = Session {
        peer_online,
        receive_dir,
        monitor,
        outbound,
        incoming: None,
        outgoing: None,
    };

    let interactive = commands.is_some();
    let result = tokio::select! {
        result = session.run(&mut reader, commands.as_mut()) => result,
        result = write_frames(&mut writer, &mut pending) => result,
        result = tokio::signal::ctrl_c(), if interactive => result.context("listen for interrupt"),
    };
    let cleanup = session.stop_transfers(if result.is_ok() {
        "session ended"
    } else {
        "relay disconnected"
    });
    let _ = timeout(Duration::from_secs(2), writer.send(Message::Close(None))).await;
    result.and(cleanup)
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

struct Session<'a> {
    peer_online: bool,
    receive_dir: &'a Path,
    monitor: Option<&'a Monitor>,
    outbound: mpsc::Sender<Message>,
    incoming: Option<Incoming>,
    outgoing: Option<Outgoing>,
}

impl Session<'_> {
    async fn run(
        &mut self,
        reader: &mut (impl Stream<Item = Result<Message, WsError>> + Unpin),
        mut commands: Option<&mut mpsc::Receiver<String>>,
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
                line = async { commands.as_mut().expect("interactive session").recv().await }, if commands.is_some() => match line {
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

    fn stop_transfers(&mut self, reason: &str) -> Result<()> {
        if let Some(file) = self.outgoing.take() {
            eprintln!(
                "Send stopped after {} bytes: {reason}. Resend manually.",
                file.sent
            );
        }
        if let Some(file) = self.incoming.take() {
            let received = file.received;
            drop(file);
            self.receive_error(
                &format!("Receive stopped after {received} bytes: {reason}."),
                true,
            )?;
        }
        Ok(())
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
            Message::Text(json) => parse_control(json.as_str())?,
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
                    self.stop_transfers("peer disconnected")?;
                }
                if let Some(monitor) = self.monitor {
                    monitor.presence(online)?;
                } else {
                    print_presence(online);
                }
            }
            Control::Text { text } => {
                if let Some(monitor) = self.monitor {
                    monitor.text(&text)?;
                } else {
                    println!("Peer: {}", display_text(&text));
                }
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
                    let received = file.received;
                    drop(file);
                    self.receive_error(
                        &format!("Receive failed after {received} bytes: {reason}."),
                        true,
                    )?;
                }
            }
            Control::Error {
                reason: SessionError::Offline,
            } => self.receive_error("Peer offline. Resend when the peer returns.", false)?,
            Control::Error { reason } => return Err(RelayDeclined(reason).into()),
            _ => bail!("unexpected relay control message"),
        }
        Ok(())
    }

    fn receive_error(&self, message: &str, ended: bool) -> Result<()> {
        if let Some(monitor) = self.monitor {
            monitor.receive_error(message, ended)
        } else {
            eprintln!("{message}");
            Ok(())
        }
    }

    async fn receive_offer(&mut self, id: u64, name: String, size: u64) -> Result<()> {
        let reason = if self.incoming.is_some() {
            FileFailure::Busy
        } else if !valid_file_name(&name) {
            FileFailure::InvalidFile
        } else {
            let staging = self.monitor.map_or(self.receive_dir, Monitor::staging_dir);
            match Incoming::open(staging, id, name, size).await {
                Ok(file) => {
                    if let Some(monitor) = self.monitor {
                        monitor.file_started(file.name(), size)?;
                    }
                    self.incoming = Some(file);
                    return self.send(Control::Ready { id }).await;
                }
                Err(error) => {
                    self.receive_error(&format!("Receive failed: {error:#}"), false)?;
                    return self
                        .send(Control::Reject {
                            id,
                            reason: FileFailure::ReceiveWrite,
                        })
                        .await;
                }
            }
        };
        self.receive_error(&format!("Receive failed: {reason}."), false)?;
        self.send(Control::Reject { id, reason }).await
    }

    async fn receive_chunk(&mut self, chunk: &bytes::Bytes) -> Result<()> {
        let (id, data) = decode_chunk(chunk).context("invalid relay file chunk")?;
        let Some(file) = self.incoming.as_mut().filter(|file| file.id == id) else {
            return Ok(());
        };
        if data.len() != file.remaining_chunk_size() {
            self.incoming = None;
            self.receive_error("Receive failed: file size mismatch.", true)?;
            return self
                .send(Control::Reject {
                    id,
                    reason: FileFailure::Integrity,
                })
                .await;
        }
        if let Err(error) = file.append(data).await {
            let received = file.received;
            self.incoming = None;
            self.receive_error(
                &format!("Receive failed after {received} bytes: {error:#}"),
                true,
            )?;
            return self
                .send(Control::Reject {
                    id,
                    reason: FileFailure::ReceiveWrite,
                })
                .await;
        }
        let bytes = file.received;
        if let Some(monitor) = self.monitor {
            monitor.file_progress(bytes);
        }
        self.send(Control::Progress { id, bytes }).await
    }

    async fn receive_finish(&mut self, id: u64, sha256: &str) -> Result<()> {
        if self.incoming.as_ref().is_none_or(|file| file.id != id) {
            return Ok(());
        }
        let file = self.incoming.take().unwrap();
        if !file.verified(sha256) {
            let received = file.received;
            drop(file);
            self.receive_error(
                &format!("Receive failed after {received} bytes: size or SHA-256 mismatch."),
                true,
            )?;
            return self
                .send(Control::Reject {
                    id,
                    reason: FileFailure::Integrity,
                })
                .await;
        }
        let size = file.size;
        match file.publish(self.receive_dir).await {
            Ok(path) => {
                if let Some(monitor) = self.monitor {
                    monitor.file_completed(&path, size)?;
                } else {
                    println!("Receive complete ({size} bytes): {}", path.display());
                }
                self.send(Control::Receipt { id }).await
            }
            Err(error) => {
                self.receive_error(
                    &format!("Receive failed after {size} bytes: {error:#}"),
                    true,
                )?;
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
