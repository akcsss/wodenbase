//! mTLS transport for wodenbase-native replication.

use std::io::{BufReader as StdBufReader, Error, ErrorKind, Result as IoResult};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::rustls::crypto::ring::default_provider;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio_rustls::rustls::server::WebPkiClientVerifier;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::repl::config::{ReplConfig, ReplTlsMode};

enum ReplStreamInner {
    Plain(TcpStream),
    ServerTls(tokio_rustls::server::TlsStream<TcpStream>),
    ClientTls(tokio_rustls::client::TlsStream<TcpStream>),
}

pub struct ReplStream {
    inner: ReplStreamInner,
    _reservation: crate::engine::executor::mem_budget::ControlledMemoryCharge,
}

impl ReplStream {
    pub fn transport_label(&self) -> String {
        match &self.inner {
            ReplStreamInner::Plain(_) => "plaintext-loopback".to_string(),
            ReplStreamInner::ServerTls(stream) => tls_label(stream.get_ref().1),
            ReplStreamInner::ClientTls(stream) => tls_label(stream.get_ref().1),
        }
    }
}

fn tls_label(
    connection: &tokio_rustls::rustls::ConnectionCommon<impl tokio_rustls::rustls::SideData>,
) -> String {
    let version = connection
        .protocol_version()
        .map(|version| format!("{version:?}"))
        .unwrap_or_else(|| "TLS".to_string());
    let suite = connection
        .negotiated_cipher_suite()
        .map(|suite| format!("{:?}", suite.suite()))
        .unwrap_or_else(|| "unknown-cipher".to_string());
    format!("{version}/{suite}")
}

fn reserve_connection() -> IoResult<crate::engine::executor::mem_budget::ControlledMemoryCharge> {
    crate::engine::executor::mem_budget::ControlledMemoryCharge::try_new(
        crate::engine::executor::mem_budget::ControlledMemoryCategory::NativeReplicationTransient,
        256 * 1024,
    )
    .map_err(|err| Error::new(ErrorKind::OutOfMemory, err.message().to_string()))
}

impl AsyncRead for ReplStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<IoResult<()>> {
        match &mut self.get_mut().inner {
            ReplStreamInner::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            ReplStreamInner::ServerTls(stream) => Pin::new(stream).poll_read(cx, buf),
            ReplStreamInner::ClientTls(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ReplStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<IoResult<usize>> {
        match &mut self.get_mut().inner {
            ReplStreamInner::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            ReplStreamInner::ServerTls(stream) => Pin::new(stream).poll_write(cx, buf),
            ReplStreamInner::ClientTls(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
        match &mut self.get_mut().inner {
            ReplStreamInner::Plain(stream) => Pin::new(stream).poll_flush(cx),
            ReplStreamInner::ServerTls(stream) => Pin::new(stream).poll_flush(cx),
            ReplStreamInner::ClientTls(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
        match &mut self.get_mut().inner {
            ReplStreamInner::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            ReplStreamInner::ServerTls(stream) => Pin::new(stream).poll_shutdown(cx),
            ReplStreamInner::ClientTls(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
        || host == Ipv4Addr::LOCALHOST.to_string()
        || host == Ipv6Addr::LOCALHOST.to_string()
}

fn should_use_tls(config: &ReplConfig, host: &str) -> IoResult<bool> {
    let complete = config.tls_ca.is_some() && config.tls_cert.is_some() && config.tls_key.is_some();
    let any = config.tls_ca.is_some() || config.tls_cert.is_some() || config.tls_key.is_some();
    if any && !complete {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "WB_REPL_TLS_CA, CERT and KEY must be configured together",
        ));
    }
    match config.tls_mode {
        ReplTlsMode::Disabled if !is_loopback_host(host) => Err(Error::new(
            ErrorKind::PermissionDenied,
            "plaintext native replication is allowed only on loopback",
        )),
        ReplTlsMode::Disabled => Ok(false),
        ReplTlsMode::VerifyIdentity if !complete => Err(Error::new(
            ErrorKind::InvalidInput,
            "verify_identity requires replication CA, certificate and key",
        )),
        ReplTlsMode::VerifyIdentity => Ok(true),
        ReplTlsMode::Auto if !is_loopback_host(host) && !complete => Err(Error::new(
            ErrorKind::PermissionDenied,
            "non-loopback native replication requires mTLS",
        )),
        ReplTlsMode::Auto => Ok(complete),
    }
}

struct Bundle {
    config: ReplConfig,
    server: Option<Arc<ServerConfig>>,
    client: Option<Arc<ClientConfig>>,
}
static ACTIVE: arc_swap::ArcSwapOption<Bundle> = arc_swap::ArcSwapOption::const_empty();
struct Identity {
    roots: RootCertStore,
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
}
fn identity(config: &ReplConfig) -> IoResult<Identity> {
    Ok(Identity {
        roots: load_roots(config.tls_ca.as_deref().expect("validated"))?,
        chain: load_certs(config.tls_cert.as_deref().expect("validated"))?,
        key: load_key(config.tls_key.as_deref().expect("validated"))?,
    })
}
fn server(id: &Identity) -> IoResult<Arc<ServerConfig>> {
    let roots = id.roots.clone();
    // Both AWS-LC (SQL server TLS) and ring are compiled into wodenbase. Native
    // replication retains its existing provider without a process-wide default.
    let provider = Arc::new(default_provider());
    let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .map_err(|err| Error::new(ErrorKind::InvalidInput, format!("client CA: {err}")))?;
    let server = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(Error::other)?
        .with_client_cert_verifier(verifier)
        .with_single_cert(id.chain.clone(), id.key.clone_key())
        .map_err(|err| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("server certificate: {err}"),
            )
        })?;
    Ok(Arc::new(server))
}
fn client(id: Identity) -> IoResult<Arc<ClientConfig>> {
    let roots = id.roots;
    let client = ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(Error::other)?
        .with_root_certificates(roots)
        .with_client_auth_cert(id.chain, id.key)
        .map_err(|err| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("client certificate: {err}"),
            )
        })?;
    Ok(Arc::new(client))
}

// A restart and a managed rotation use the same CA, identity and transport
// checks. Never publish the incoming and outgoing halves separately.
pub(crate) fn switch(values: &crate::reload::Settings) -> IoResult<()> {
    let mut config = ReplConfig::from_env();
    config.tls_mode = values
        .get("WB_REPL_TLS_MODE")
        .map_or(Ok(ReplTlsMode::Auto), |s| {
            ReplTlsMode::parse(s).ok_or_else(|| Error::other("invalid TLS mode"))
        })?;
    config.tls_ca = values.get("WB_REPL_TLS_CA").map(Into::into);
    config.tls_cert = values.get("WB_REPL_TLS_CERT").map(Into::into);
    config.tls_key = values.get("WB_REPL_TLS_KEY").map(Into::into);
    config.tls_server_name = values.get("WB_REPL_TLS_SERVER_NAME").cloned();
    install(config)
}
/// Pin startup credentials before the first connection so that an invalid
/// in-place rotation cannot destroy the last working generation.
pub fn initialize() -> IoResult<()> {
    let config = ReplConfig::from_env();
    if config.tls_ca.is_some() || config.tls_cert.is_some() || config.tls_key.is_some() {
        install(config)?;
    }
    Ok(())
}
fn install(config: ReplConfig) -> IoResult<()> {
    if let Some(name) = config.tls_server_name.as_ref() {
        ServerName::try_from(name.as_str())
            .map_err(|_| Error::other("invalid replication TLS name"))?;
    }
    should_use_tls(&config, &config.bind_host)?;
    if let Some(host) = config.master_host.as_ref() {
        should_use_tls(&config, host)?;
    }
    let id = config
        .tls_ca
        .as_ref()
        .map(|_| identity(&config))
        .transpose()?;
    let server = id.as_ref().map(server).transpose()?;
    let client = id.map(client).transpose()?;
    ACTIVE.store(Some(Arc::new(Bundle {
        server,
        client,
        config,
    })));
    Ok(())
}

pub fn validate_endpoint(config: &ReplConfig, host: &str) -> IoResult<()> {
    let bundle = ACTIVE.load();
    should_use_tls(bundle.as_ref().map_or(config, |b| &b.config), host).map(|_| ())
}

pub async fn accept(
    stream: TcpStream,
    config: &ReplConfig,
    bind_host: &str,
) -> IoResult<ReplStream> {
    let bundle = ACTIVE.load_full();
    let config = bundle.as_ref().map_or(config, |b| &b.config);
    let reservation = reserve_connection()?;
    if !should_use_tls(config, bind_host)? {
        return Ok(ReplStream {
            inner: ReplStreamInner::Plain(stream),
            _reservation: reservation,
        });
    }
    let tls = tokio::time::timeout(
        Duration::from_secs(10),
        TlsAcceptor::from(match bundle.as_ref().and_then(|b| b.server.clone()) {
            Some(v) => v,
            None => server(&identity(config)?)?,
        })
        .accept(stream),
    )
    .await
    .map_err(|_| Error::new(ErrorKind::TimedOut, "replication TLS handshake timed out"))??;
    Ok(ReplStream {
        inner: ReplStreamInner::ServerTls(tls),
        _reservation: reservation,
    })
}

pub async fn connect(stream: TcpStream, config: &ReplConfig, host: &str) -> IoResult<ReplStream> {
    let bundle = ACTIVE.load_full();
    let config = bundle.as_ref().map_or(config, |b| &b.config);
    let reservation = reserve_connection()?;
    if !should_use_tls(config, host)? {
        return Ok(ReplStream {
            inner: ReplStreamInner::Plain(stream),
            _reservation: reservation,
        });
    }
    let name = config
        .tls_server_name
        .as_deref()
        .unwrap_or(host)
        .to_string();
    let server_name = ServerName::try_from(name).map_err(|_| {
        Error::new(
            ErrorKind::InvalidInput,
            "invalid replication TLS server name",
        )
    })?;
    let tls = tokio::time::timeout(
        Duration::from_secs(10),
        TlsConnector::from(match bundle.as_ref().and_then(|b| b.client.clone()) {
            Some(v) => v,
            None => client(identity(config)?)?,
        })
        .connect(server_name, stream),
    )
    .await
    .map_err(|_| Error::new(ErrorKind::TimedOut, "replication TLS handshake timed out"))??;
    Ok(ReplStream {
        inner: ReplStreamInner::ClientTls(tls),
        _reservation: reservation,
    })
}

fn load_certs(path: &Path) -> IoResult<Vec<CertificateDer<'static>>> {
    let mut reader = StdBufReader::new(std::fs::File::open(path)?);
    let certs = CertificateDer::pem_reader_iter(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| Error::new(ErrorKind::InvalidData, err))?;
    if certs.is_empty() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "certificate file is empty",
        ));
    }
    Ok(certs)
}

fn load_key(path: &Path) -> IoResult<PrivateKeyDer<'static>> {
    let mut reader = StdBufReader::new(std::fs::File::open(path)?);
    PrivateKeyDer::pem_reader_iter(&mut reader)
        .next()
        .transpose()
        .map_err(|err| Error::new(ErrorKind::InvalidData, err))?
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "private key file is empty"))
}

fn load_roots(path: &Path) -> IoResult<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for cert in load_certs(path)? {
        roots
            .add(cert)
            .map_err(|err| Error::new(ErrorKind::InvalidInput, format!("CA certificate: {err}")))?;
    }
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_mtls_connects_with_both_crypto_backends_compiled() {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_key = KeyPair::generate().unwrap();
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::new(ca_params, ca_key);
        let key = KeyPair::generate().unwrap();
        let cert = CertificateParams::new(vec!["localhost".into()])
            .unwrap()
            .signed_by(&key, &issuer)
            .unwrap();
        let mut config = ReplConfig::test_defaults();
        config.tls_mode = ReplTlsMode::VerifyIdentity;
        config.tls_ca = Some(dir.path().join("ca.pem"));
        config.tls_cert = Some(dir.path().join("cert.pem"));
        config.tls_key = Some(dir.path().join("key.pem"));
        config.tls_server_name = Some("localhost".into());
        std::fs::write(config.tls_ca.as_ref().unwrap(), ca.pem()).unwrap();
        std::fs::write(config.tls_cert.as_ref().unwrap(), cert.pem()).unwrap();
        std::fs::write(config.tls_key.as_ref().unwrap(), key.serialize_pem()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = accept(socket, &config, "127.0.0.1").await.unwrap();
            assert!(stream.transport_label().contains("TLSv1_3"));
            let mut request = [0; 4];
            stream.read_exact(&mut request).await.unwrap();
            assert_eq!(&request, b"ping");
            stream.write_all(b"pong").await.unwrap();
            stream.flush().await.unwrap();
        };
        let client = async {
            let socket = TcpStream::connect(address).await.unwrap();
            let mut stream = connect(socket, &config, "127.0.0.1").await.unwrap();
            assert!(stream.transport_label().contains("TLSv1_3"));
            stream.write_all(b"ping").await.unwrap();
            stream.flush().await.unwrap();
            let mut response = [0; 4];
            stream.read_exact(&mut response).await.unwrap();
            assert_eq!(&response, b"pong");
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(server, client)
        })
        .await
        .expect("native mTLS handshake timed out");
    }

    #[test]
    fn loopback_detection_is_strict() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("[::1]"));
        assert!(is_loopback_host("localhost"));
        assert!(!is_loopback_host("0.0.0.0"));
        assert!(!is_loopback_host("10.0.0.1"));
    }

    #[test]
    fn plaintext_is_rejected_off_loopback() {
        let mut config = ReplConfig::test_defaults();
        assert_eq!(
            should_use_tls(&config, "10.0.0.1").unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        config.tls_mode = ReplTlsMode::Disabled;
        assert_eq!(
            should_use_tls(&config, "0.0.0.0").unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        assert!(!should_use_tls(&config, "127.0.0.1").unwrap());
    }
}
