use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail};
use clap::{ArgGroup, Args};
use futures_util::{SinkExt, StreamExt};
use pulsar_protocol::{Control, FileFailure, TEXT_LIMIT};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_tungstenite::tungstenite::Message;

use crate::{
    Endpoint, PairingInput, connection, connection::Socket, control_message, files::Outgoing,
};

const CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Args)]
#[command(group(ArgGroup::new("content").args(["text", "file"]).required(true)))]
pub struct Options {
    #[command(flatten)]
    pairing: PairingInput,
    #[command(flatten)]
    endpoint: Endpoint,
    /// Override the built-in relay access token with a file.
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Send the given UTF-8 text.
    #[arg(long, value_name = "BODY")]
    text: Option<String>,
    /// Send the contents of this file.
    #[arg(long, value_name = "PATH")]
    file: Option<PathBuf>,
    /// Total time allowed to connect, verify TLS, upgrade, and join.
    #[arg(long, value_name = "SECONDS", default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..))]
    connect_timeout: u32,
    /// Time to wait for a peer to join the pair.
    #[arg(long, value_name = "SECONDS", default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..))]
    peer_timeout: u32,
    /// Maximum time without send or receive progress.
    #[arg(long, value_name = "SECONDS", default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..))]
    idle_timeout: u32,
}

enum Payload {
    Text(Message),
    File(Box<Outgoing>),
}

pub async fn run(options: Options) -> Result<()> {
    let token = crate::read_token(options.token_file.as_deref(), false)?;
    let prompt_for_share = options.pairing.pair_id.is_none();
    let request = options.pairing.read(prompt_for_share)?.join_request();
    let idle_timeout = Duration::from_secs(options.idle_timeout.into());
    let payload = if let Some(text) = options.text {
        if text.len() > TEXT_LIMIT {
            bail!("text exceeds {TEXT_LIMIT} UTF-8 bytes");
        }
        Payload::Text(control_message(&Control::Text { text })?)
    } else {
        let path = options.file.expect("clap requires text or file");
        let file = timeout(idle_timeout, Outgoing::open(&path))
            .await
            .context("opening source file timed out")?
            .with_context(|| format!("open source file {}", path.display()))?;
        Payload::File(Box::new(file))
    };

    let connect_deadline = Instant::now() + Duration::from_secs(options.connect_timeout.into());
    let endpoint = options.endpoint;
    let mut socket = connection::connect(
        endpoint.relay()?,
        endpoint.ca_file.as_deref(),
        &token,
        Some(connect_deadline),
    )
    .await?;
    let result = async {
        let peer_online = timeout_at(connect_deadline, crate::pair(&mut socket, request, None))
            .await
            .context("pairing response timed out")??;
        if !peer_online {
            let peer_timeout = Duration::from_secs(options.peer_timeout.into());
            timeout(peer_timeout, wait_for_peer(&mut socket))
                .await
                .context("peer is offline: timed out waiting for peer to join")??;
        }

        match payload {
            Payload::Text(message) => {
                write_frame(&mut socket, message, Instant::now() + idle_timeout).await?;
                Ok(None)
            }
            Payload::File(mut file) => {
                send_file(&mut socket, &mut file, idle_timeout)
                    .await
                    .context("file send failed before receipt")?;
                Ok(Some((file.name, file.size)))
            }
        }
    }
    .await;

    let cleanup_timeout = CLEANUP_TIMEOUT.min(idle_timeout);
    let file = match result {
        Ok(file) => file,
        Err(error) => {
            let _ = timeout(cleanup_timeout, close(&mut socket, false)).await;
            return Err(error);
        }
    };
    match file {
        None => {
            timeout(idle_timeout, close(&mut socket, true))
                .await
                .context("WebSocket close handshake timed out after sending text")??;
            println!("Text sent through the relay.");
        }
        Some((name, size)) => {
            match timeout(cleanup_timeout, close(&mut socket, false)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => eprintln!("WebSocket close after file receipt: {error:#}"),
                Err(_) => eprintln!("WebSocket close handshake timed out after file receipt."),
            }
            println!("Send complete ({size} bytes): {name}");
        }
    }
    Ok(())
}

async fn wait_for_peer(socket: &mut Socket) -> Result<()> {
    loop {
        match read_control(socket)
            .await?
            .context("relay closed the connection while waiting for peer")?
        {
            Control::Presence { online: true } => return Ok(()),
            Control::Presence { online: false } => {}
            Control::Error { reason } => bail!("{reason}"),
            _ => bail!("unexpected relay control message while waiting for peer"),
        }
    }
}

async fn send_file(socket: &mut Socket, file: &mut Outgoing, idle_timeout: Duration) -> Result<()> {
    println!("Offering {} ({} bytes).", file.name, file.size);
    let mut deadline = Instant::now() + idle_timeout;
    write_frame(socket, control_message(&file.offer())?, deadline).await?;

    loop {
        if file.can_send() {
            let frame = timeout_at(deadline, file.next_message())
                .await
                .context("source file read timed out")
                .and_then(|result| result);
            let frame = match frame {
                Ok(frame) => frame,
                Err(error) => {
                    let cancel = control_message(&Control::Cancel {
                        id: file.id,
                        reason: FileFailure::SourceRead,
                    })?;
                    let _ = timeout(CLEANUP_TIMEOUT.min(idle_timeout), socket.send(cancel)).await;
                    return Err(error)
                        .with_context(|| format!("read source file after {} bytes", file.sent));
                }
            };
            write_frame(socket, frame, deadline).await?;
        } else {
            let control = timeout_at(deadline, read_control(socket))
                .await
                .with_context(|| {
                    if !file.ready {
                        "timed out waiting for the receiver to accept the file"
                    } else if file.finished {
                        "timed out waiting for the file receipt"
                    } else {
                        "timed out waiting for receiver file progress"
                    }
                })??
                .context("relay closed the connection")?;
            match control {
                Control::Ready { id } if id == file.id && !file.ready => file.ready = true,
                Control::Progress { id, bytes } if id == file.id => file.confirm_progress(bytes)?,
                Control::Receipt { id } if id == file.id => return file.verify_receipt(),
                Control::Reject { id, reason } if id == file.id => bail!("{reason}"),
                Control::Error { reason } => bail!("{reason}"),
                Control::Presence { online: false } => bail!("peer disconnected"),
                Control::Presence { online: true }
                | Control::Text { .. }
                | Control::Cancel { .. } => continue,
                Control::Offer { id, .. } => {
                    let reject = control_message(&Control::Reject {
                        id,
                        reason: FileFailure::Busy,
                    })?;
                    write_frame(socket, reject, deadline).await?;
                    continue;
                }
                _ => bail!("unexpected relay control message during file send"),
            }
        }
        deadline = Instant::now() + idle_timeout;
    }
}

async fn write_frame(socket: &mut Socket, frame: Message, deadline: Instant) -> Result<()> {
    timeout_at(deadline, socket.send(frame))
        .await
        .context("relay write timed out")?
        .context("write WebSocket frame to relay")
}

async fn read_control(socket: &mut Socket) -> Result<Option<Control>> {
    loop {
        match socket
            .next()
            .await
            .context("relay ended the WebSocket connection")??
        {
            Message::Text(json) => {
                return Ok(Some(
                    serde_json::from_str(json.as_str()).context("invalid relay control message")?,
                ));
            }
            Message::Ping(_) => socket.flush().await.context("reply to relay heartbeat")?,
            Message::Pong(_) => {}
            Message::Close(_) => {
                socket
                    .flush()
                    .await
                    .context("flush WebSocket close response")?;
                return Ok(None);
            }
            _ => bail!("unexpected WebSocket frame from relay"),
        }
    }
}

async fn close(socket: &mut Socket, check_text_errors: bool) -> Result<()> {
    socket
        .close(None)
        .await
        .context("send WebSocket close frame")?;
    while let Some(control) = read_control(socket).await? {
        if check_text_errors {
            match control {
                Control::Error { reason } => bail!("{reason}"),
                Control::Presence { online: false } => bail!("peer disconnected during text send"),
                _ => {}
            }
        }
    }
    Ok(())
}
