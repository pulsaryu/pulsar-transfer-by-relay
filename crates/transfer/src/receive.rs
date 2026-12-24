use std::{
    cell::{Cell, OnceCell, RefCell},
    fmt,
    fs::{self, File, TryLockError},
    io::Write,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::Args;
use pulsar_protocol::{HANDSHAKE_TIMEOUT, PAIR_CODE_LEN, PAIR_ID_LEN, Pairing, SessionError};
use pulsar_transfer::{
    enrollment::Enrollment,
    status::{self, LOG_FILE, Phase, Progress, RECENT_LIMIT, Receipt, SNAPSHOT_FILE, Snapshot},
};
use serde_json::{Value, json};
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep, timeout_at};

use crate::{
    Endpoint, PairingInput, RelayDeclined, connection, read_token, request_pair, run_session,
};

const UPDATE_INTERVAL: Duration = Duration::from_secs(1);
const STATUS_HEARTBEAT: Duration = Duration::from_secs(5);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Args)]
pub struct Options {
    #[command(flatten)]
    pairing: PairingInput,
    #[command(flatten)]
    endpoint: Endpoint,
    /// Register and save a pairing on first start. With --code-file, import a share code instead.
    #[arg(long, conflicts_with = "pair_id")]
    auto_pair: bool,
    /// Override the built-in relay access token with a file.
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Directory for completed downloads.
    #[arg(long, default_value = "./received")]
    receive_dir: PathBuf,
    /// State directory. On Windows, automatic pairing uses the current user's LocalAppData.
    #[arg(long)]
    state_dir: Option<PathBuf>,
}

pub async fn run(options: Options) -> Result<()> {
    let receive_dir =
        std::path::absolute(&options.receive_dir).context("resolve receiving directory")?;
    let state_dir = match &options.state_dir {
        Some(path) => path.clone(),
        None if options.auto_pair => status::enrollment_directory()?,
        None => status::default_directory(),
    };
    let monitor = Monitor::open(&state_dir, &receive_dir)?;
    let result = {
        tokio::select! {
            result = serve(options, &receive_dir, &monitor) => result,
            result = monitor.refresh_loop() => result,
            result = shutdown() => result,
        }
    };
    let finished = monitor.finish(&result);
    result
        .and(finished)
        .map_err(|error| anyhow::Error::msg(monitor.safe(&format!("{error:#}"))))
}

async fn serve(options: Options, receive_dir: &Path, monitor: &Monitor) -> Result<()> {
    monitor.log("receiver_started", json!({"pid": std::process::id()}))?;
    let token = read_token(options.token_file.as_deref(), false)?;
    let relay = connection::Relay::new(
        options.endpoint.relay()?,
        options.endpoint.ca_file.as_deref(),
    )?;
    let (mut enrollment, mut admission) = prepare_pairing(
        options.auto_pair,
        options.pairing,
        relay.address(),
        &monitor.state_dir,
    )?;
    let _ = monitor.secrets.set([
        enrollment.pairing.share_code(),
        enrollment.pairing.code().to_owned(),
        token.clone(),
    ]);
    let _lock = monitor.prepare_staging()?;

    let mut backoff = INITIAL_BACKOFF;
    loop {
        let result = async {
            let mut socket = relay.connect(&token, None).await?;
            let request = match admission {
                Admission::Register => enrollment.pairing.register_request(),
                Admission::Join | Admission::Import => enrollment.pairing.join_request(),
            };
            let paired = timeout_at(
                Instant::now() + HANDSHAKE_TIMEOUT,
                request_pair(&mut socket, &request),
            )
            .await
            .context("pairing response timed out")?
            .with_context(|| match admission {
                Admission::Register => "register the saved pairing with the relay",
                Admission::Join | Admission::Import => "join the relay pair",
            })?;
            if paired.pair_id != enrollment.pairing.pair_id() {
                bail!("relay joined a different pair");
            }
            if !matches!(admission, Admission::Join) {
                enrollment.registered = true;
                enrollment
                    .save(&monitor.state_dir)
                    .map_err(PairingSaveFailed)?;
                admission = Admission::Join;
            }
            monitor.connection(Phase::Waiting, paired.peer_online, None);
            monitor.log(
                "relay_connected",
                json!({"peer_online": paired.peer_online}),
            )?;
            let connected_at = Instant::now();
            let result =
                run_session(socket, paired.peer_online, receive_dir, None, Some(monitor)).await;
            if connected_at.elapsed() >= MAX_BACKOFF {
                backoff = INITIAL_BACKOFF;
            }
            result
        }
        .await;

        let error = match result {
            Ok(()) => anyhow::anyhow!("relay session ended"),
            Err(error) if permanent(&error) => return Err(error),
            Err(error)
                if matches!(admission, Admission::Register)
                    && error
                        .downcast_ref::<RelayDeclined>()
                        .is_some_and(|declined| matches!(declined.0, SessionError::Protocol)) =>
            {
                return Err(error)
                    .context("automatic pairing requires a relay that supports registration");
            }
            Err(error) => error,
        };
        let detail = monitor.safe(&format!("{error:#}"));
        let tls = error.is::<connection::VerifyTls>();
        monitor.connection(
            if tls {
                Phase::Fault
            } else {
                Phase::Reconnecting
            },
            false,
            Some(format!("{detail}. Retrying in {} s.", backoff.as_secs())),
        );
        monitor.log(
            if tls {
                "relay_tls_failed"
            } else {
                "relay_reconnecting"
            },
            json!({"error": detail, "retry_seconds": backoff.as_secs()}),
        )?;
        sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

enum Admission {
    Join,
    Register,
    Import,
}

fn prepare_pairing(
    auto_pair: bool,
    input: PairingInput,
    relay: SocketAddr,
    state_dir: &Path,
) -> Result<(Enrollment, Admission)> {
    if !auto_pair {
        let pairing = input.read(false)?;
        return Ok((
            Enrollment {
                relay,
                pairing,
                registered: true,
            },
            Admission::Join,
        ));
    }
    let saved = Enrollment::read(state_dir).context("read saved pairing")?;
    if saved.as_ref().is_some_and(|pair| pair.relay != relay) {
        bail!("saved pairing belongs to a different relay; use a separate state directory");
    }
    if input.code_file.is_some() {
        let pairing = input.read(false)?;
        if let Some(saved) = saved {
            if saved.pairing.pair_id() != pairing.pair_id() {
                bail!("share code belongs to a different pair; use a separate state directory");
            }
            if saved.registered && saved.pairing.code() == pairing.code() {
                return Ok((saved, Admission::Join));
            }
        }
        return Ok((
            Enrollment {
                relay,
                pairing,
                registered: false,
            },
            Admission::Import,
        ));
    }
    if let Some(saved) = saved {
        let admission = if saved.registered {
            Admission::Join
        } else {
            Admission::Register
        };
        return Ok((saved, admission));
    }

    let mut random = [0; (PAIR_ID_LEN + PAIR_CODE_LEN) / 2];
    getrandom::fill(&mut random)
        .map_err(|error| anyhow::anyhow!("OS random generator: {error}"))?;
    let (id, code) = random.split_at(PAIR_ID_LEN / 2);
    let pairing = Pairing::new(hex::encode(id), hex::encode(code))
        .expect("hex encoding produces valid pairing credentials");
    let pending = Enrollment {
        relay,
        pairing,
        registered: false,
    };
    pending.save(state_dir).context("save pending pairing")?;
    Ok((pending, Admission::Register))
}

fn permanent(error: &anyhow::Error) -> bool {
    error.is::<LogWriteFailed>()
        || error.is::<PairingSaveFailed>()
        || error.downcast_ref::<RelayDeclined>().is_some_and(|denied| {
            matches!(denied.0, SessionError::InvalidPair | SessionError::Rotated)
        })
        || error
            .downcast_ref::<connection::UpgradeRejected>()
            .is_some_and(|denied| {
                denied.0.is_client_error() && !matches!(denied.0.as_u16(), 408 | 429)
            })
}

async fn shutdown() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut term = signal(SignalKind::terminate()).context("listen for SIGTERM")?;
        tokio::select! {
            _ = term.recv() => Ok(()),
            result = tokio::signal::ctrl_c() => result.context("listen for interrupt"),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c()
        .await
        .context("listen for interrupt")
}

#[derive(Debug)]
struct LogWriteFailed;

impl fmt::Display for LogWriteFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("write receiver event log")
    }
}

impl std::error::Error for LogWriteFailed {}

#[derive(Debug)]
struct PairingSaveFailed(std::io::Error);

impl fmt::Display for PairingSaveFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("save registered pairing")
    }
}

impl std::error::Error for PairingSaveFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

pub struct Monitor {
    state_dir: PathBuf,
    staging_dir: PathBuf,
    snapshot: RefCell<Snapshot>,
    dirty: Cell<bool>,
    snapshot_failed: Cell<bool>,
    log: File,
    secrets: OnceCell<[String; 3]>,
    _lock: File,
}

impl Monitor {
    fn open(state_dir: &Path, receive_dir: &Path) -> Result<Self> {
        private_directory(state_dir).context("create receiver state directory")?;
        let lock = lock_directory(state_dir).context("lock receiver state directory")?;
        let mut snapshot = Snapshot {
            version: status::VERSION,
            heartbeat: status::now(),
            phase: Phase::Connecting,
            peer_online: false,
            receive_dir: receive_dir.to_string_lossy().into_owned(),
            detail: None,
            file: None,
            recent: Snapshot::read(state_dir)
                .map(|old| old.recent)
                .unwrap_or_default(),
        };

        let mut log = File::options();
        log.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            log.mode(0o600);
        }
        let log = match log
            .open(state_dir.join(LOG_FILE))
            .context("open receiver event log")
        {
            Ok(log) => log,
            Err(error) => {
                snapshot.phase = Phase::Fault;
                snapshot.detail = Some(format!("{error:#}"));
                let _ = write_snapshot(state_dir, &snapshot);
                return Err(error);
            }
        };
        let monitor = Self {
            state_dir: state_dir.to_owned(),
            staging_dir: receive_dir.join(".pulsar-incoming"),
            snapshot: RefCell::new(snapshot),
            dirty: Cell::new(true),
            snapshot_failed: Cell::new(false),
            log,
            secrets: OnceCell::new(),
            _lock: lock,
        };
        monitor.refresh()?;
        Ok(monitor)
    }

    pub fn staging_dir(&self) -> &Path {
        &self.staging_dir
    }

    fn prepare_staging(&self) -> Result<File> {
        private_directory(&self.staging_dir).context("create receiving staging directory")?;
        let lock = lock_directory(&self.staging_dir).context("lock receiving staging directory")?;
        let mut removed = 0;
        for entry in fs::read_dir(&self.staging_dir).context("read receiving staging directory")? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(".pulsar-")
                && name.ends_with(".part")
                && entry.file_type()?.is_file()
            {
                fs::remove_file(entry.path()).context("remove interrupted receive file")?;
                removed += 1;
            }
        }
        if removed > 0 {
            self.log("abandoned_files_removed", json!({"count": removed}))?;
        }
        Ok(lock)
    }

    fn connection(&self, phase: Phase, peer_online: bool, detail: Option<String>) {
        let mut snapshot = self.snapshot.borrow_mut();
        snapshot.phase = phase;
        snapshot.peer_online = peer_online;
        snapshot.detail = detail;
        snapshot.file = None;
        self.dirty.set(true);
    }

    pub fn presence(&self, online: bool) -> Result<()> {
        self.snapshot.borrow_mut().peer_online = online;
        self.dirty.set(true);
        self.log("peer_presence", json!({"online": online}))
    }

    pub fn text(&self, text: &str) -> Result<()> {
        let bytes = text.len() as u64;
        self.log(
            "text_received",
            json!({"text": self.safe(text), "bytes": bytes}),
        )?;
        self.add_receipt(None, bytes);
        Ok(())
    }

    pub fn file_started(&self, name: &str, size: u64) -> Result<()> {
        let name = self.safe(name);
        self.log("file_started", json!({"name": name, "bytes": size}))?;
        let mut snapshot = self.snapshot.borrow_mut();
        snapshot.phase = Phase::Receiving;
        snapshot.file = Some(Progress {
            name,
            bytes: 0,
            size,
        });
        snapshot.detail = None;
        self.dirty.set(true);
        Ok(())
    }

    pub fn file_progress(&self, bytes: u64) {
        if let Some(progress) = &mut self.snapshot.borrow_mut().file {
            progress.bytes = bytes;
            self.dirty.set(true);
        }
    }

    pub fn file_completed(&self, path: &Path, bytes: u64) -> Result<()> {
        let name = self.safe(&path.file_name().unwrap_or_default().to_string_lossy());
        self.log("file_received", json!({"name": name, "bytes": bytes}))?;
        self.end_file();
        self.add_receipt(Some(name), bytes);
        Ok(())
    }

    pub fn receive_error(&self, error: &str, ended: bool) -> Result<()> {
        let error = self.safe(error);
        if ended {
            self.end_file();
        }
        self.snapshot.borrow_mut().detail = Some(error.clone());
        self.dirty.set(true);
        self.log("receive_failed", json!({"error": error}))
    }

    fn end_file(&self) {
        let mut snapshot = self.snapshot.borrow_mut();
        snapshot.phase = Phase::Waiting;
        snapshot.file = None;
        self.dirty.set(true);
    }

    fn add_receipt(&self, name: Option<String>, bytes: u64) {
        let mut snapshot = self.snapshot.borrow_mut();
        snapshot.recent.insert(
            0,
            Receipt {
                at: status::now(),
                name,
                bytes,
            },
        );
        snapshot.recent.truncate(RECENT_LIMIT);
        self.dirty.set(true);
    }

    fn log(&self, event: &str, mut fields: Value) -> Result<()> {
        fields["at"] = status::now().into();
        fields["event"] = event.into();
        let mut line = serde_json::to_vec(&fields)?;
        line.extend_from_slice(if cfg!(windows) { b"\r\n" } else { b"\n" });
        (&self.log).write_all(&line).context(LogWriteFailed)
    }

    fn safe(&self, value: &str) -> String {
        match self.secrets.get() {
            Some([share, code, token]) => value
                .replace(share, "[redacted]")
                .replace(code, "[redacted]")
                .replace(token, "[redacted]"),
            None => value.to_owned(),
        }
    }

    async fn refresh_loop(&self) -> Result<()> {
        let mut ticks = interval_at(Instant::now() + UPDATE_INTERVAL, UPDATE_INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut last = Instant::now();
        loop {
            ticks.tick().await;
            if self.dirty.get() || last.elapsed() >= STATUS_HEARTBEAT {
                self.refresh()?;
                last = Instant::now();
            }
        }
    }

    fn refresh(&self) -> Result<()> {
        let mut snapshot = self.snapshot.borrow_mut();
        snapshot.heartbeat = status::now();
        match write_snapshot(&self.state_dir, &snapshot) {
            Ok(()) => {
                self.dirty.set(false);
                self.snapshot_failed.set(false);
            }
            Err(error) => {
                self.dirty.set(true);
                if !self.snapshot_failed.replace(true) {
                    self.log(
                        "snapshot_write_failed",
                        json!({"error": self.safe(&format!("{error:#}"))}),
                    )?;
                }
            }
        }
        Ok(())
    }

    fn finish(&self, result: &Result<()>) -> Result<()> {
        let active = self.snapshot.borrow().file.as_ref().map(|file| file.bytes);
        let cleanup = match active {
            Some(bytes) => self.receive_error(
                &format!("Receive stopped after {bytes} bytes: receiver ended."),
                true,
            ),
            None => Ok(()),
        };
        let logged = match result {
            Ok(()) => {
                self.connection(Phase::Stopped, false, None);
                self.log("receiver_stopped", json!({}))
            }
            Err(error) => {
                let error = self.safe(&format!("{error:#}"));
                self.connection(Phase::Fault, false, Some(error.clone()));
                self.log("receiver_fault", json!({"error": error}))
            }
        };
        let mut snapshot = self.snapshot.borrow_mut();
        snapshot.heartbeat = status::now();
        let update = write_snapshot(&self.state_dir, &snapshot);
        cleanup.and(logged).and(update)
    }
}

fn write_snapshot(state_dir: &Path, snapshot: &Snapshot) -> Result<()> {
    let mut file = tempfile::Builder::new()
        .prefix(".pulsar-status-")
        .tempfile_in(state_dir)?;
    serde_json::to_writer(&mut file, snapshot)?;
    file.write_all(b"\n")?;
    file.persist(state_dir.join(SNAPSHOT_FILE))
        .map_err(|error| error.error)
        .context("replace receiver status snapshot")?;
    Ok(())
}

fn private_directory(path: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn lock_directory(path: &Path) -> Result<File> {
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.join("receiver.lock"))?;
    match lock.try_lock() {
        Err(TryLockError::WouldBlock) => bail!("another receiver is using {}", path.display()),
        Err(TryLockError::Error(error)) => return Err(error.into()),
        Ok(()) => {}
    }
    Ok(lock)
}
