//! An AirDrop /Discover client. Knows nothing about file selection, /Ask,
//! or /Upload. A displayed name is not a cryptographic identity.
#![forbid(unsafe_code)]

use std::{
    fs::OpenOptions,
    io::{self, Cursor, Read},
    net::{Ipv6Addr, SocketAddr, SocketAddrV6},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::Arc,
    time::Duration,
};

use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Bytes, client::conn::http1, Request, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::{net::TcpSocket, task::JoinHandle, time::timeout};
use tokio_rustls::{
    rustls::{
        self,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms},
        pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName, UnixTime},
        ClientConfig, DigitallySignedStruct, SignatureScheme,
    },
    TlsConnector,
};

use crate::mdns::Endpoint;

const BUDGET: Duration = Duration::from_secs(12);
const RESPONSE_LIMIT: usize = 128 * 1024;

#[derive(Debug)]
struct LocalPeer(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for LocalPeer {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        // Everyone-mode AirDrop uses self-signed peers. Still validate proof
        // of possession in TLS below. This AWDL-only policy must never
        // reach a provider client, a DNS hostname, or an Internet connection.
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(msg, cert, sig, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(msg, cert, sig, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

#[derive(Clone)]
pub(crate) struct Probe {
    connector: TlsConnector,
    body: Bytes,
}

pub(crate) struct Identity {
    pub(crate) connector: TlsConnector,
    pub(crate) record: Vec<u8>,
}

fn read_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

impl Identity {
    pub(crate) fn open(home: &Path) -> Result<Self, String> {
        let (cert, key, record) = materials(home)?;
        Self::from_pem(&cert, &key, record).map_err(|_| identity_error())
    }

    pub(crate) fn from_pem(cert: &[u8], key: &[u8], record: Vec<u8>) -> Result<Self, ()> {
        let (certs, secret) = certificates(cert, key)?;
        let provider = rustls::crypto::ring::default_provider();
        let verifier = LocalPeer(provider.signature_verification_algorithms);
        let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|_| ())?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_client_auth_cert(certs, secret)
            .map_err(|_| ())?;
        config.enable_sni = false;
        Ok(Self {
            connector: TlsConnector::from(Arc::new(config)),
            record,
        })
    }
}

fn identity_error() -> String {
    "AirDrop's local identity could not be loaded. Rerun Mochi setup.".to_owned()
}

type Pem = (Vec<u8>, Vec<u8>, Vec<u8>);

fn materials(home: &Path) -> Result<Pem, String> {
    let keys = home.join(".opendrop/keys");
    let cert = read_bounded(&keys.join("certificate.pem"), 65536).map_err(|_| identity_error())?;
    let key = read_bounded(&keys.join("key.pem"), 65536).map_err(|_| identity_error())?;
    let record = match read_bounded(&keys.join("validation_record.cms"), 128 * 1024) {
        Ok(record) => record,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return Err(identity_error()),
    };
    Ok((cert, key, record))
}

fn certificates(
    cert: &[u8],
    key: &[u8],
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), ()> {
    let certs: Vec<_> = CertificateDer::pem_slice_iter(cert)
        .collect::<Result<_, _>>()
        .map_err(|_| ())?;
    let secret = PrivateKeyDer::from_pem_slice(key).map_err(|_| ())?;
    Ok((certs, secret))
}

pub(crate) fn receiver_identity(
    home: &Path,
) -> Result<(tokio_rustls::TlsAcceptor, Vec<u8>), String> {
    let (cert, key, record) = materials(home)?;
    let (certs, key) = certificates(&cert, &key).map_err(|_| identity_error())?;
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|_| identity_error())?
    // As with the previous Everyone receiver, file permission is an
    // explicit local consent, not possession of a client certificate.
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .map_err(|_| identity_error())?;
    Ok((tokio_rustls::TlsAcceptor::from(Arc::new(config)), record))
}

impl Probe {
    pub(crate) fn open(home: &Path) -> Result<Self, String> {
        Self::with_identity(Identity::open(home)?)
            .map_err(|_| "AirDrop's discovery request could not be prepared.".into())
    }

    #[cfg(test)]
    fn from_pem(cert: &[u8], key: &[u8], record: Vec<u8>) -> Result<Self, ()> {
        Self::with_identity(Identity::from_pem(cert, key, record)?)
    }

    fn with_identity(Identity { connector, record }: Identity) -> Result<Self, ()> {
        let mut fields = plist::Dictionary::new();
        if !record.is_empty() {
            fields.insert("SenderRecordData".into(), plist::Value::Data(record));
        }
        let mut body = Vec::new();
        plist::Value::Dictionary(fields)
            .to_writer_binary(&mut body)
            .map_err(|_| ())?;
        Ok(Self {
            connector,
            body: body.into(),
        })
    }

    pub(crate) async fn name(
        &self,
        endpoint: Endpoint,
        source: Ipv6Addr,
        index: u32,
        mut old: Option<Session>,
    ) -> (Option<String>, Option<Session>) {
        if !endpoint.address.is_unicast_link_local()
            || !source.is_unicast_link_local()
            || index == 0
            || endpoint.port == 0
        {
            return (None, None);
        }
        let remote = SocketAddrV6::new(endpoint.address, endpoint.port, 0, index);
        let local = SocketAddrV6::new(source, 0, 0, index);
        timeout(BUDGET, async {
            // A stale keep-alive can be retried once; this only ever repeats
            // a /Discover request, never an acceptance or file upload.
            if let Some(mut existing) = old.take() {
                if let Ok(name) = existing.discover(self.body.clone(), remote).await {
                    return (name, Some(existing));
                }
            }
            let Ok(mut session) = self.connect(local, remote).await else {
                return (None, None);
            };
            match session.discover(self.body.clone(), remote).await {
                Ok(Some(name)) => (Some(name), Some(session)),
                _ => (None, None),
            }
        })
        .await
        .unwrap_or_default()
    }

    async fn connect(&self, local: SocketAddrV6, remote: SocketAddrV6) -> Result<Session, ()> {
        let socket = TcpSocket::new_v6().map_err(|_| ())?;
        socket2::SockRef::from(&socket)
            .set_linger(Some(Duration::ZERO))
            .map_err(|_| ())?;
        socket.bind(SocketAddr::V6(local)).map_err(|_| ())?;
        let stream = socket
            .connect(SocketAddr::V6(remote))
            .await
            .map_err(|_| ())?;
        stream.set_nodelay(true).map_err(|_| ())?;
        let tls = self
            .connector
            .connect(ServerName::IpAddress((*remote.ip()).into()), stream)
            .await
            .map_err(|_| ())?;
        let (sender, connection) = http1::Builder::new()
            .max_headers(64)
            .handshake(TokioIo::new(tls))
            .await
            .map_err(|_| ())?;
        let driver = tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok(Session { sender, driver })
    }
}

pub(crate) struct Session {
    sender: http1::SendRequest<Full<Bytes>>,
    driver: JoinHandle<()>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // Only the probe socket is aborted. No transport setting is changed
        // globally and no stalled task can keep probing after Find stops.
        self.driver.abort();
    }
}

impl Session {
    async fn discover(&mut self, body: Bytes, remote: SocketAddrV6) -> Result<Option<String>, ()> {
        let request = Request::post("/Discover")
            .header("Host", format!("[{}]:{}", remote.ip(), remote.port()))
            .header("User-Agent", "AirDrop/1.0")
            .header("Content-Type", "application/octet-stream")
            .header("Connection", "keep-alive")
            .header("Accept", "*/*")
            .header("Accept-Language", "en-us")
            .body(Full::new(body))
            .map_err(|_| ())?;
        let response = self.sender.send_request(request).await.map_err(|_| ())?;
        let status = response.status();
        let body = Limited::new(response.into_body(), RESPONSE_LIMIT)
            .collect()
            .await
            .map_err(|_| ())?
            .to_bytes();
        if status != StatusCode::OK {
            return Ok(None);
        }
        Ok(decode_name(&body))
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.chars().count() <= 80 && !name.chars().any(char::is_control)
}

fn decode_name(bytes: &[u8]) -> Option<String> {
    if bytes.len() > RESPONSE_LIMIT {
        return None;
    }
    use plist::stream::{BinaryReader, Event, OwnedEvent, XmlReader};
    fn extract(
        mut stream: impl Iterator<Item = Result<OwnedEvent, plist::Error>>,
    ) -> Option<String> {
        if !matches!(stream.next()?.ok()?, Event::StartDictionary(_)) {
            return None;
        }
        let mut depth = 1usize;
        let mut reading_key = true;
        let mut wanted = false;
        let mut seen_name = false;
        let mut name = None;
        for _ in 0..512 {
            let item = stream.next()?.ok()?;
            if depth == 1 {
                if matches!(item, Event::EndCollection) {
                    return (reading_key && stream.next().is_none())
                        .then_some(name)
                        .flatten();
                }
                if reading_key {
                    let Event::String(key) = item else {
                        return None;
                    };
                    wanted = key == "ReceiverComputerName";
                    if wanted && std::mem::replace(&mut seen_name, true) {
                        return None;
                    }
                    reading_key = false;
                    continue;
                }
                reading_key = true;
                if wanted {
                    let Event::String(value) = item else {
                        return None;
                    };
                    name = valid_name(&value).then(|| value.trim().to_owned());
                    continue;
                }
            }
            match item {
                Event::StartDictionary(_) | Event::StartArray(_) => {
                    depth += 1;
                    if depth > 16 {
                        return None;
                    }
                }
                Event::EndCollection => depth -= 1,
                _ => {}
            }
        }
        None
    }
    let reader = Cursor::new(bytes);
    if bytes.starts_with(b"bplist00") {
        extract(BinaryReader::new(reader))
    } else {
        extract(XmlReader::new(reader))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(name: &str, binary: bool) -> Vec<u8> {
        let body = plist::Value::Dictionary(plist::Dictionary::from_iter([
            ("ReceiverComputerName", plist::Value::String(name.into())),
            (
                "Unused",
                plist::Value::Array(vec![plist::Value::Boolean(true)]),
            ),
        ]));
        let mut bytes = Vec::new();
        if binary {
            body.to_writer_binary(&mut bytes).unwrap();
        } else {
            body.to_writer_xml(&mut bytes).unwrap();
        }
        bytes
    }

    #[test]
    fn discover_requires_a_top_level_printable_name_in_a_complete_plist() {
        for binary in [false, true] {
            let bytes = response("  My iPhone 🟢  ", binary);
            assert_eq!(decode_name(&bytes).as_deref(), Some("My iPhone 🟢"));
            assert!(decode_name(&bytes[..bytes.len() / 2]).is_none());
        }
        assert!(decode_name(&response("not\na phone", true)).is_none());
        assert!(decode_name(&response(&"a".repeat(81), true)).is_none());
        let mut item = plist::Value::String("before".into());
        for _ in 0..20 {
            item = plist::Value::Array(vec![item]);
        }
        let mut bytes = Vec::new();
        plist::Value::Dictionary(plist::Dictionary::from_iter([
            ("ReceiverComputerName", plist::Value::String("Phone".into())),
            ("Nested", item),
        ]))
        .to_writer_binary(&mut bytes)
        .unwrap();
        assert!(decode_name(&bytes).is_none());
    }

    #[tokio::test]
    #[ignore = "uses a private IPv6 loopback listener and a temporary openssl fixture"]
    async fn localhost_self_signed_named_probe_handles_chunked_and_fixed_http_on_one_connection() {
        use tokio::{
            io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };
        use tokio_rustls::TlsAcceptor;
        let directory = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("openssl")
            .current_dir(directory.path())
            .args([
                "req",
                "-new",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:P-256",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=fixture",
                "-keyout",
                "key.pem",
                "-out",
                "cert.pem",
            ])
            .output()
            .unwrap();
        assert!(status.status.success());
        let cert = std::fs::read(directory.path().join("cert.pem")).unwrap();
        let key = std::fs::read(directory.path().join("key.pem")).unwrap();
        let probe = Probe::from_pem(&cert, &key, vec![]).unwrap();
        let certs = CertificateDer::pem_slice_iter(&cert)
            .collect::<Result<_, _>>()
            .unwrap();
        let secret = PrivateKeyDer::from_pem_slice(&key).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, secret)
        .unwrap();
        let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await.unwrap();
        let SocketAddr::V6(remote) = listener.local_addr().unwrap() else {
            panic!("not IPv6")
        };
        let fixture = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(
                TlsAcceptor::from(Arc::new(config))
                    .accept(stream)
                    .await
                    .unwrap(),
            );
            for chunked in [true, false] {
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert_eq!(line, "POST /Discover HTTP/1.1\r\n");
                let mut length = None;
                loop {
                    line.clear();
                    assert!(stream.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_lowercase().strip_prefix("content-length: ") {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
                let mut bytes = vec![0; length.unwrap()];
                stream.read_exact(&mut bytes).await.unwrap();
                assert!(plist::Value::from_reader(Cursor::new(bytes))
                    .unwrap()
                    .as_dictionary()
                    .unwrap()
                    .is_empty());
                let body = response("Test iPhone", true);
                if chunked {
                    stream
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                    stream.write_all(&body).await.unwrap();
                    stream.write_all(b"\r\n0\r\n\r\n").await.unwrap();
                } else {
                    stream
                        .write_all(
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
                                .as_bytes(),
                        )
                        .await
                        .unwrap();
                    stream.write_all(&body).await.unwrap();
                }
                stream.flush().await.unwrap();
            }
        });
        assert!(probe
            .name(
                Endpoint {
                    address: Ipv6Addr::LOCALHOST,
                    port: remote.port()
                },
                Ipv6Addr::LOCALHOST,
                0,
                None
            )
            .await
            .0
            .is_none());
        timeout(Duration::from_secs(4), async {
            let mut client = probe
                .connect(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0), remote)
                .await
                .unwrap();
            for _ in 0..2 {
                assert_eq!(
                    client
                        .discover(probe.body.clone(), remote)
                        .await
                        .unwrap()
                        .as_deref(),
                    Some("Test iPhone")
                );
            }
            fixture.await.unwrap();
        })
        .await
        .unwrap();
    }
}
