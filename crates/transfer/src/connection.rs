use std::{
    fs::File,
    io::BufReader,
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
        http::{HeaderValue, Uri, header::AUTHORIZATION},
        protocol::WebSocketConfig,
    },
};

#[cfg(windows)]
type TlsStream = tokio_native_tls::TlsStream<TcpStream>;
#[cfg(not(windows))]
type TlsStream = tokio_rustls::client::TlsStream<TcpStream>;

pub type Socket = WebSocketStream<TlsStream>;

pub async fn connect(
    relay: &str,
    ca_file: &Path,
    token: &str,
    deadline: Option<Instant>,
) -> Result<Socket> {
    let phase_deadline = || deadline.unwrap_or_else(|| Instant::now() + HANDSHAKE_TIMEOUT);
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
    let address = SocketAddr::new(ip, port);
    let tcp = timeout_at(phase_deadline(), TcpStream::connect(address))
        .await
        .context("TCP connect timed out")?
        .with_context(|| format!("connect to {address}"))?;
    tcp.set_nodelay(true)?;
    let tls = timeout_at(phase_deadline(), connect_tls(tcp, ip, ca_file))
        .await
        .context("TLS handshake timed out")?
        .context("verify relay TLS")?;

    let mut request = uri.into_client_request()?;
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
        Error::Http(response) => anyhow::anyhow!(
            "relay rejected WebSocket upgrade (HTTP {})",
            response.status()
        ),
        _ => anyhow::anyhow!("WebSocket upgrade failed: {error}"),
    })?;
    Ok(socket)
}

fn ca_file_reader(path: &Path) -> Result<BufReader<File>> {
    Ok(BufReader::new(File::open(path).context("open CA file")?))
}

#[cfg(not(windows))]
async fn connect_tls(stream: TcpStream, ip: IpAddr, ca_file: &Path) -> Result<TlsStream> {
    use std::sync::Arc;

    let mut input = ca_file_reader(ca_file)?;
    let mut roots = rustls::RootCertStore::empty();
    for cert in certs(&mut input) {
        roots.add(cert?)?;
    }
    if roots.is_empty() {
        bail!("CA file contains no PEM certificates");
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    Ok(connector.connect(ip.into(), stream).await?)
}

#[cfg(windows)]
async fn connect_tls(stream: TcpStream, ip: IpAddr, ca_file: &Path) -> Result<TlsStream> {
    let mut input = ca_file_reader(ca_file)?;
    let roots = certs(&mut input).collect::<std::io::Result<Vec<_>>>()?;
    if roots.is_empty() {
        bail!("CA file contains no PEM certificates");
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
    let connector = tokio_native_tls::TlsConnector::from(builder.build()?);
    let tls = connector.connect(&ip.to_string(), stream).await?;
    let der = tls
        .get_ref()
        .peer_certificate()?
        .context("relay sent no certificate")?
        .to_der()?
        .into();
    webpki::EndEntityCert::try_from(&der)?
        .verify_is_valid_for_subject_name(&ip.into())
        .context("relay certificate does not have a matching IP SAN")?;
    Ok(tls)
}
