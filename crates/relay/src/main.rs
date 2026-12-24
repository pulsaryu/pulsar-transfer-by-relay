mod pair;
mod store;

use std::{
    fs::{self, File},
    io::{self, BufReader},
    net::SocketAddr,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use axum::{
    Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    response::{IntoResponse, Response},
    routing::get,
};
use axum_server::tls_rustls::RustlsConfig;
use clap::{Parser, Subcommand};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use pulsar_protocol::{
    Control, HANDSHAKE_TIMEOUT, HEARTBEAT, IDLE_TIMEOUT, IO_TIMEOUT, MESSAGE_LIMIT, PAIR_ID_LEN,
    PATH, Pairing, SessionError, default_token, read_token_file, valid_hex, valid_token,
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{mpsc, watch},
    time::{Instant, MissedTickBehavior, interval_at, timeout},
};
use tracing::{info, warn};

use crate::{
    pair::{Frame, Peer},
    store::{Rotation, Store, digest, private_directory},
};

const ADMIN_SOCKET: &str = "admin.sock";
const ADMIN_TIMEOUT: Duration = Duration::from_secs(5);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const QUEUE_DEPTH: usize = 64;

#[derive(Parser)]
#[command(version, about = "Pulsar WSS relay and local administration")]
struct Cli {
    #[arg(long, global = true, default_value = "/run/pulsar-relay")]
    runtime_dir: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the HTTPS and WebSocket service.
    Serve {
        #[arg(long, default_value = "0.0.0.0:443")]
        listen: SocketAddr,
        #[arg(long)]
        cert_file: PathBuf,
        #[arg(long)]
        key_file: PathBuf,
        /// Override the built-in access token with a file.
        #[arg(long)]
        token_file: Option<PathBuf>,
        #[arg(long, default_value = "/var/lib/pulsar-relay")]
        state_dir: PathBuf,
    },
    /// Replace a pair's code and end its online sessions.
    RotateCode {
        pair_id: String,
        /// Display the complete share code for current clients.
        #[arg(long)]
        share_code: bool,
    },
}

#[derive(Clone)]
struct Relay {
    token_hash: [u8; 32],
    store: Arc<Mutex<Store>>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::RotateCode {
            pair_id,
            share_code,
        } => rotate(&cli.runtime_dir, &pair_id, share_code).await,
        Command::Serve {
            listen,
            cert_file,
            key_file,
            token_file,
            state_dir,
        } => {
            tracing_subscriber::fmt()
                .with_writer(io::stderr)
                .with_ansi(false)
                .init();
            let token_hash = match token_file {
                Some(path) => digest(&read_token_file(&path).context("read access token file")?),
                None => digest(default_token().context("relay requires --token-file")?),
            };
            let tls = tls_config(&cert_file, &key_file)?;
            let relay = Relay {
                token_hash,
                store: Arc::new(Mutex::new(Store::open(state_dir)?)),
            };
            let _runtime_lock = private_directory(&cli.runtime_dir)?;
            let admin_socket = cli.runtime_dir.join(ADMIN_SOCKET);
            let admin = bind_admin(&admin_socket)?;
            let routes = Router::new()
                .route("/healthz", get(|| async { "ok\n" }))
                .route(PATH, get(upgrade))
                .with_state(relay.clone());

            info!(%listen, "relay starting");
            let result = tokio::select! {
                result = axum_server::bind_rustls(listen, tls).serve(routes.into_make_service()) => {
                    result.context("serve HTTPS")
                }
                result = serve_admin(admin, relay) => result,
                result = shutdown_signal() => result,
            };
            if let Err(error) = fs::remove_file(&admin_socket) {
                warn!(%error, "could not remove administration socket");
            }
            result
        }
    }
}

fn tls_config(cert_file: &Path, key_file: &Path) -> Result<RustlsConfig> {
    let certs = rustls_pemfile::certs(&mut BufReader::new(
        File::open(cert_file).context("open server certificate")?,
    ))
    .collect::<io::Result<Vec<_>>>()
    .context("read PEM certificate chain")?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(
        File::open(key_file).context("open server private key")?,
    ))?
    .context("server key file contains no private key")?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("configure server certificate and key")?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(RustlsConfig::from_config(Arc::new(config)))
}

async fn shutdown_signal() -> Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        _ = terminate.recv() => {}
    }
    info!("relay stopping");
    Ok(())
}

async fn upgrade(State(relay): State<Relay>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    let authorized = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|token| {
            valid_token(token) && bool::from(relay.token_hash.ct_eq(&digest(token)))
        });
    if !authorized {
        warn!("WebSocket access denied");
        return StatusCode::UNAUTHORIZED.into_response();
    }

    ws.read_buffer_size(16 * 1024)
        .write_buffer_size(0)
        .max_write_buffer_size(2 * MESSAGE_LIMIT)
        .max_frame_size(MESSAGE_LIMIT)
        .max_message_size(MESSAGE_LIMIT)
        .on_upgrade(move |socket| session(socket, relay))
}

async fn first_request(socket: &mut WebSocket) -> Result<Control, SessionError> {
    loop {
        match socket.recv().await {
            Some(Ok(Message::Text(json))) => {
                return serde_json::from_str(json.as_str()).map_err(|_| SessionError::Protocol);
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            _ => return Err(SessionError::Protocol),
        }
    }
}

async fn session(mut socket: WebSocket, relay: Relay) {
    let (frames, mut pending) = mpsc::channel(QUEUE_DEPTH);
    let (disconnect, mut close) = watch::channel(None);
    let peer = Arc::new(Peer { frames, disconnect });
    let admitted = match timeout(HANDSHAKE_TIMEOUT, first_request(&mut socket)).await {
        Ok(Ok(request)) => {
            let store = relay.store.clone();
            let peer = peer.clone();
            tokio::task::spawn_blocking(move || store.lock().unwrap().admit(request, peer))
                .await
                .unwrap_or(Err(SessionError::Storage))
        }
        Ok(Err(reason)) => Err(reason),
        Err(_) => Err(SessionError::Protocol),
    };
    let (pair_id, slot) = match admitted {
        Ok(joined) => joined,
        Err(reason) => {
            warn!(%reason, "pairing rejected");
            end_websocket(&mut socket, Some(reason)).await;
            return;
        }
    };
    info!(pair_id, slot, "client connected");

    let (mut writer, mut reader) = socket.split();
    let result = tokio::select! {
        biased;
        _ = close.changed() => Ok(*close.borrow_and_update()),
        result = read_frames(&mut reader, &relay, &pair_id, slot, &peer) => result,
        result = write_frames(&mut writer, &mut pending) => result.map(|()| None),
    };
    relay
        .store
        .lock()
        .unwrap()
        .pair(&pair_id)
        .leave(&pair_id, slot, &peer);
    let reason = match result {
        Ok(reason) => {
            if let Some(reason) = reason {
                info!(pair_id, slot, %reason, "ending session");
            }
            reason
        }
        Err(error) => {
            warn!(pair_id, slot, %error, "session transport failed");
            None
        }
    };
    end_websocket(&mut writer, reason).await;
    // Let in-flight uploads drain so closing the TCP stream preserves the final
    // error and close frames sent during a rotation.
    let _ = timeout(CLOSE_TIMEOUT, async {
        while let Some(Ok(message)) = reader.next().await {
            if matches!(message, Message::Close(_)) {
                break;
            }
        }
    })
    .await;
    info!(pair_id, slot, "client disconnected");
}

async fn read_frames(
    reader: &mut (impl Stream<Item = Result<Message, axum::Error>> + Unpin),
    relay: &Relay,
    pair_id: &str,
    slot: usize,
    peer: &Arc<Peer>,
) -> Result<Option<SessionError>> {
    while let Some(message) = timeout(IDLE_TIMEOUT, reader.next())
        .await
        .context("peer heartbeat timed out")?
    {
        let frame = match message.context("read WebSocket")? {
            Message::Text(json) => match serde_json::from_str(json.as_str()) {
                Ok(control) => Frame::Control(control),
                Err(_) => return Ok(Some(SessionError::Protocol)),
            },
            Message::Binary(chunk) => Frame::Chunk(chunk),
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) => continue,
        };
        if let Err(reason) = relay
            .store
            .lock()
            .unwrap()
            .pair(pair_id)
            .route(pair_id, slot, peer, frame)
        {
            return Ok(Some(reason));
        }
    }
    Ok(None)
}

async fn write_frames(
    writer: &mut (impl Sink<Message, Error = axum::Error> + Unpin),
    pending: &mut mpsc::Receiver<Frame>,
) -> Result<()> {
    let mut heartbeat = interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let message = tokio::select! {
            _ = heartbeat.tick() => Message::Ping(bytes::Bytes::new()),
            frame = pending.recv() => match frame {
                Some(Frame::Control(control)) => control_message(&control)?,
                Some(Frame::Chunk(chunk)) => Message::Binary(chunk),
                None => return Ok(()),
            }
        };
        timeout(IO_TIMEOUT, writer.send(message))
            .await
            .context("WebSocket write timed out")??;
    }
}

fn control_message(control: &Control) -> Result<Message> {
    Ok(Message::Text(serde_json::to_string(control)?.into()))
}

async fn end_websocket(
    writer: &mut (impl Sink<Message, Error = axum::Error> + Unpin),
    reason: Option<SessionError>,
) {
    let _ = timeout(CLOSE_TIMEOUT, async {
        if let Some(reason) = reason
            && let Ok(message) = control_message(&Control::Error { reason })
        {
            let _ = writer.send(message).await;
        }
        let _ = writer.send(Message::Close(None)).await;
    })
    .await;
}

fn bind_admin(path: &Path) -> Result<UnixListener> {
    match path.symlink_metadata() {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(path)?,
        Ok(_) => bail!("administration socket path {} is occupied", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let socket = UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(socket)
}

async fn serve_admin(listener: UnixListener, relay: Relay) -> Result<()> {
    loop {
        let (stream, _) = listener
            .accept()
            .await
            .context("accept administration connection")?;
        let relay = relay.clone();
        tokio::spawn(async move {
            match timeout(ADMIN_TIMEOUT, admin_request(stream, relay)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => warn!(%error, "administration request failed"),
                Err(_) => warn!("administration request timed out"),
            }
        });
    }
}

async fn admin_request(mut stream: UnixStream, relay: Relay) -> Result<()> {
    let mut request = String::new();
    (&mut stream)
        .take((PAIR_ID_LEN + 1) as u64)
        .read_to_string(&mut request)
        .await?;
    let response = if valid_hex(&request, PAIR_ID_LEN) {
        let outcome =
            tokio::task::spawn_blocking(move || relay.store.lock().unwrap().rotate(&request))
                .await?;
        outcome.unwrap_or_else(|error| {
            warn!(%error, "could not rotate pair code");
            Rotation::Failure {
                error: "could not save new pairing code".into(),
            }
        })
    } else {
        Rotation::Failure {
            error: "invalid pair ID".into(),
        }
    };
    stream.write_all(&serde_json::to_vec(&response)?).await?;
    stream.shutdown().await?;
    Ok(())
}

async fn rotate(dir: &Path, pair_id: &str, share_code: bool) -> Result<()> {
    if !valid_hex(pair_id, PAIR_ID_LEN) {
        bail!("invalid pair ID");
    }
    let result = timeout(ADMIN_TIMEOUT, async {
        let mut stream = UnixStream::connect(dir.join(ADMIN_SOCKET))
            .await
            .context("connect to local relay administration socket")?;
        stream.write_all(pair_id.as_bytes()).await?;
        stream.shutdown().await?;
        let mut response = Vec::new();
        stream.take(1024).read_to_end(&mut response).await?;
        serde_json::from_slice(&response).context("read rotation response")
    })
    .await
    .context("rotation request timed out")??;

    match result {
        Rotation::Success { code, durable } => {
            let pairing = Pairing::new(pair_id.to_owned(), code)
                .context("invalid pairing credentials in rotation response")?;
            println!("Pair ID: {pair_id}");
            if share_code {
                println!("Share code: {}", pairing.share_code());
            } else {
                println!("Pair code: {}", pairing.code());
            }
            if !durable {
                eprintln!("The code changed. The relay could not sync the state directory.");
            }
            Ok(())
        }
        Rotation::Failure { error } => bail!("{error}"),
    }
}
