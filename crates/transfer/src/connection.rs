use std::{
    fmt,
    fs::File,
    io::{BufRead, BufReader},
    net::{IpAddr, SocketAddr},
    path::Path,
};

use anyhow::{Context, Result, bail};
use pulsar_protocol::{HANDSHAKE_TIMEOUT, MESSAGE_LIMIT, PATH};
use rustls_pemfile::certs;
use tokio::{
    net::TcpStream,
    time::{Instant, timeout_at},
};
use tokio_tungstenite::{
    WebSocketStream, client_async_with_config,
    tungstenite::{
        Error,
        client::IntoClientRequest,
        http::{HeaderValue, StatusCode, Uri, header::AUTHORIZATION},
        protocol::WebSocketConfig,
    },
};

#[cfg(windows)]
mod win_socket;

const EMBEDDED_RELAY_CA: &[u8] = include_bytes!("../certs/relay-ca.pem");

#[cfg(windows)]
type TlsStream = tokio_native_tls::TlsStream<win_socket::Transport>;
#[cfg(not(windows))]
type TlsStream = tokio_rustls::client::TlsStream<TcpStream>;

#[cfg(windows)]
type TlsConnector = tokio_native_tls::TlsConnector;
#[cfg(not(windows))]
type TlsConnector = tokio_rustls::TlsConnector;

pub type Socket = WebSocketStream<TlsStream>;

#[derive(Debug)]
pub struct UpgradeRejected(pub StatusCode);

impl fmt::Display for UpgradeRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "relay rejected WebSocket upgrade (HTTP {})", self.0)
    }
}

impl std::error::Error for UpgradeRejected {}

#[derive(Debug)]
pub struct VerifyTls;

impl fmt::Display for VerifyTls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("verify relay TLS")
    }
}

impl std::error::Error for VerifyTls {}

pub async fn connect(
    relay: &str,
    ca_file: Option<&Path>,
    token: &str,
    deadline: Option<Instant>,
) -> Result<Socket> {
    Relay::new(relay, ca_file)?.connect(token, deadline).await
}

pub struct Relay {
    uri: Uri,
    address: SocketAddr,
    tls: TlsConnector,
}

impl Relay {
    pub fn new(relay: &str, ca_file: Option<&Path>) -> Result<Self> {
        let (uri, address) = parse_address(relay)?;
        let tls = tls_connector(ca_file)?;
        Ok(Self { uri, address, tls })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub async fn connect(&self, token: &str, deadline: Option<Instant>) -> Result<Socket> {
        let phase_deadline = || deadline.unwrap_or_else(|| Instant::now() + HANDSHAKE_TIMEOUT);
        let tcp = timeout_at(phase_deadline(), TcpStream::connect(self.address))
            .await
            .context("TCP connect timed out")?
            .with_context(|| format!("connect to {}", self.address))?;
        tcp.set_nodelay(true)?;
        let tls = timeout_at(
            phase_deadline(),
            connect_tls(&self.tls, tcp, self.address.ip()),
        )
        .await
        .context("TLS handshake timed out")??;

        let mut request = self.uri.clone().into_client_request()?;
        let mut authorization =
            HeaderValue::from_str(&format!("Bearer {token}")).context("invalid access token")?;
        authorization.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, authorization);
        let config = WebSocketConfig::default()
            .read_buffer_size(16 * 1024)
            .write_buffer_size(0)
            .max_write_buffer_size(2 * MESSAGE_LIMIT)
            .max_message_size(Some(MESSAGE_LIMIT))
            .max_frame_size(Some(MESSAGE_LIMIT));
        let (socket, _) = timeout_at(
            phase_deadline(),
            client_async_with_config(request, tls, Some(config)),
        )
        .await
        .context("WebSocket upgrade timed out")?
        .map_err(|error| match error {
            Error::Http(response) => UpgradeRejected(response.status()).into(),
            _ => anyhow::anyhow!("WebSocket upgrade failed: {error}"),
        })?;
        Ok(socket)
    }
}

fn parse_address(relay: &str) -> Result<(Uri, SocketAddr)> {
    let uri: Uri = relay.parse().context("invalid relay address")?;
    if uri.scheme_str() != Some("wss")
        || uri.path_and_query().map(|path| path.as_str()) != Some(PATH)
        || uri
            .authority()
            .is_some_and(|value| value.as_str().contains('@'))
    {
        bail!("relay address must be wss://IP[:port]/v1/ws");
    }
    let host = uri.host().context("relay address is missing its IP")?;
    let port = if uri
        .authority()
        .is_some_and(|authority| authority.as_str() == host)
    {
        443
    } else {
        uri.port_u16().context("invalid relay port")?
    };
    let host = host
        .strip_prefix('[')
        .and_then(|ip| ip.strip_suffix(']'))
        .unwrap_or(host);
    let ip: IpAddr = host
        .parse()
        .context("relay address must use an IP literal")?;
    Ok((uri, SocketAddr::new(ip, port)))
}

fn tls_connector(ca_file: Option<&Path>) -> Result<TlsConnector> {
    if let Some(path) = ca_file {
        let file =
            File::open(path).with_context(|| format!("open relay CA file {}", path.display()))?;
        return tls_connector_from_pem(&mut BufReader::new(file))
            .with_context(|| format!("load relay CA file {}", path.display()));
    }
    let mut pem = EMBEDDED_RELAY_CA;
    tls_connector_from_pem(&mut pem).context("load embedded relay CA")
}

#[cfg(not(windows))]
fn tls_connector_from_pem(input: &mut dyn BufRead) -> Result<TlsConnector> {
    use std::sync::Arc;

    let mut roots = rustls::RootCertStore::empty();
    for cert in certs(input) {
        roots.add(cert?)?;
    }
    if roots.is_empty() {
        bail!("no PEM certificates found");
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

#[cfg(windows)]
fn tls_connector_from_pem(input: &mut dyn BufRead) -> Result<TlsConnector> {
    let roots = certs(input).collect::<std::io::Result<Vec<_>>>()?;
    if roots.is_empty() {
        bail!("no PEM certificates found");
    }
    let mut builder = native_tls::TlsConnector::builder();
    builder
        .min_protocol_version(Some(native_tls::Protocol::Tlsv12))
        .disable_built_in_roots(true)
        .use_sni(false)
        // Schannel validates the chain and its dates. WebPKI below checks the IP
        // against the iPAddress SAN before the caller sends the upgrade request.
        .danger_accept_invalid_hostnames(true);
    for root in roots {
        builder.add_root_certificate(native_tls::Certificate::from_der(root.as_ref())?);
    }
    Ok(TlsConnector::from(builder.build()?))
}

#[cfg(not(windows))]
async fn connect_tls(connector: &TlsConnector, stream: TcpStream, ip: IpAddr) -> Result<TlsStream> {
    use std::io::ErrorKind;

    match connector.connect(ip.into(), stream).await {
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::ConnectionAborted
                    | ErrorKind::ConnectionReset
                    | ErrorKind::BrokenPipe
                    | ErrorKind::UnexpectedEof
            ) =>
        {
            Err(error).context("relay transport interrupted during TLS handshake")
        }
        result => result.context(VerifyTls),
    }
}

#[cfg(windows)]
async fn connect_tls(connector: &TlsConnector, stream: TcpStream, ip: IpAddr) -> Result<TlsStream> {
    let (stream, interrupted) = win_socket::Transport::observe(stream);
    let tls = match connector.connect(&ip.to_string(), stream).await {
        Err(error) if interrupted.load(std::sync::atomic::Ordering::Relaxed) => {
            return Err(error).context("relay transport interrupted during TLS handshake");
        }
        result => result.context(VerifyTls)?,
    };
    verify_ip(&tls, ip).context(VerifyTls)?;
    Ok(tls)
}

#[cfg(windows)]
fn verify_ip(tls: &TlsStream, ip: IpAddr) -> Result<()> {
    let der = tls
        .get_ref()
        .peer_certificate()?
        .context("relay sent no certificate")?
        .to_der()?
        .into();
    webpki::EndEntityCert::try_from(&der)?
        .verify_is_valid_for_subject_name(&ip.into())
        .context("relay certificate does not have a matching IP SAN")?;
    Ok(())
}
