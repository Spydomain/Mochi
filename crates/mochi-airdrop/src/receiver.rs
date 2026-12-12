//! Native AirDrop HTTP receiver, independent of radio/advertising lifecycle.
//! Its caller supplies the TLS stream and the user's local decision. Files
//! cannot be received, even with Expect: 100-continue, without a live grant.
#![forbid(unsafe_code)]

use std::{
    collections::HashMap,
    future::Future,
    io::{self, Cursor, Read},
    net::{Ipv6Addr, SocketAddrV6},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    header::{CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, TRANSFER_ENCODING},
    server::conn::http1,
    service::service_fn,
    Method, Request, Response, StatusCode,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use plist::{
    stream::{BinaryReader, Event, OwnedEvent, XmlReader},
    Dictionary, Value,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    time::timeout,
};

use crate::receive_archive::{self, Counters, Format, Integrity, Received};

const GRANT_TTL: Duration = Duration::from_secs(120);
const MAX_PEERS: usize = 64;
const CONTROL: Duration = Duration::from_secs(15);
const UPLOAD_IDLE: Duration = Duration::from_secs(300);
const CONTROL_MAX: usize = 1024 * 1024;
const FRAME_SLICE: usize = 64 * 1024;
const MAX_FILES: usize = 10_000;

pub struct ReceiverConfig {
    pub name: String,
    pub validation_record: Vec<u8>,
    pub incoming: PathBuf,
    pub destination: PathBuf,
    pub recovery: PathBuf,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Offer {
    pub sender: String,
    pub detail: String,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Status {
    pub receiving: bool,
    pub counters: Counters,
    pub finished: Option<Integrity>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Peer(Ipv6Addr, u32);

struct Grant {
    transfer_id: Option<String>,
    expires: Instant,
}

#[derive(Default)]
struct State {
    pending: bool,
    status: Status,
    grants: HashMap<Peer, Grant>,
}

pub struct Receiver {
    config: ReceiverConfig,
    discover: Bytes,
    accepted: Bytes,
    state: Mutex<State>,
}

impl Receiver {
    pub fn new(config: ReceiverConfig) -> io::Result<Arc<Self>> {
        if !crate::probe::valid_name(&config.name)
            || config.validation_record.len() > 128 * 1024
            || ![&config.incoming, &config.destination, &config.recovery]
                .iter()
                .all(|p| p.is_absolute())
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut response = Dictionary::from_iter([
            ("ReceiverComputerName", Value::String(config.name.clone())),
            ("ReceiverModelName", Value::String("OpenDrop".into())),
        ]);
        let accepted = plist_bytes(&response)?;
        response.insert(
            "ReceiverMediaCapabilities".into(),
            Value::Data(br#"{"Version":1}"#.to_vec()),
        );
        if !config.validation_record.is_empty() {
            response.insert(
                "ReceiverRecordData".into(),
                Value::Data(config.validation_record.clone()),
            );
        }
        Ok(Arc::new(Self {
            discover: plist_bytes(&response)?,
            accepted,
            config,
            state: Mutex::default(),
        }))
    }

    pub fn status(&self) -> Status {
        self.state.lock().unwrap().status
    }

    pub(crate) fn waiting_age(&self) -> Option<Duration> {
        let state = self.state.lock().unwrap();
        let now = Instant::now();
        state
            .grants
            .values()
            .map(|grant| now.saturating_duration_since(grant.expires - GRANT_TTL))
            .min()
    }

    /// Uses the same explicit local decision protocol as the preview island.
    pub async fn serve_with_local_consent<T>(
        self: Arc<Self>,
        stream: T,
        peer: SocketAddrV6,
        runtime: &Path,
    ) -> io::Result<()>
    where
        T: AsyncRead + AsyncWrite + Unpin,
    {
        let directory = self.config.destination.clone();
        self.serve(stream, peer, |offer| {
            let directory = &directory;
            async move {
                crate::consent::request(runtime, directory, &offer.sender, &offer.detail)
                    .await
                    .unwrap_or(false)
            }
        })
        .await
    }

    /// Serve exactly the supplied connection. Production callers pass the
    /// actual peer from their AWDL listener, after the TLS handshake.
    pub async fn serve<T, Confirm, Decision>(
        self: Arc<Self>,
        stream: T,
        peer: SocketAddrV6,
        confirm: Confirm,
    ) -> io::Result<()>
    where
        T: AsyncRead + AsyncWrite + Unpin,
        Confirm: Fn(Offer) -> Decision,
        Decision: Future<Output = bool>,
    {
        if !peer.ip().is_unicast_link_local() || peer.scope_id() == 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let peer = Peer(*peer.ip(), peer.scope_id());
        http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(CONTROL)
            .max_headers(64)
            .max_buf_size(32 * 1024)
            .serve_connection(
                TokioIo::new(stream),
                service_fn(|request| async {
                    Ok::<_, std::convert::Infallible>(self.route(request, peer, &confirm).await)
                }),
            )
            .await
            .map_err(io::Error::other)
    }

    async fn route<Confirm, Decision>(
        self: &Arc<Self>,
        request: Request<Incoming>,
        peer: Peer,
        confirm: &Confirm,
    ) -> Response<Full<Bytes>>
    where
        Confirm: Fn(Offer) -> Decision,
        Decision: Future<Output = bool>,
    {
        if request.method() != Method::POST || request.uri().query().is_some() {
            return reply(StatusCode::NOT_FOUND, None);
        }
        let headers = request.headers();
        if headers.get_all(CONTENT_LENGTH).iter().count() > 1
            || headers.get_all(TRANSFER_ENCODING).iter().count() > 1
            || headers.get_all("TransferID").iter().count() > 1
            || (headers.contains_key(CONTENT_LENGTH) && headers.contains_key(TRANSFER_ENCODING))
        {
            return reply(StatusCode::BAD_REQUEST, None);
        }
        match request.uri().path() {
            "/Discover" => match control_body(request.into_body()).await {
                Ok(bytes) if bounded_plist(&bytes).is_some() => {
                    reply(StatusCode::OK, Some(self.discover.clone()))
                }
                Ok(_) => reply(StatusCode::BAD_REQUEST, None),
                Err(status) => reply(status, None),
            },
            "/Ask" => {
                let mut prompt = match self.reserve_prompt(peer, Instant::now()) {
                    Some(prompt) => prompt,
                    None => return reply(StatusCode::SERVICE_UNAVAILABLE, None),
                };
                let bytes = match control_body(request.into_body()).await {
                    Ok(bytes) => bytes,
                    Err(status) => return reply(status, None),
                };
                let Some((offer, transfer_id)) = decode_offer(&bytes) else {
                    return reply(StatusCode::BAD_REQUEST, None);
                };
                if !timeout(Duration::from_secs(30), confirm(offer))
                    .await
                    .unwrap_or(false)
                {
                    return reply(StatusCode::FORBIDDEN, None);
                }
                prompt.approve(transfer_id);
                reply(StatusCode::OK, Some(self.accepted.clone()))
            }
            "/Upload" => self.upload(request, peer).await,
            _ => reply(StatusCode::NOT_FOUND, None),
        }
    }

    fn reserve_prompt(&self, peer: Peer, now: Instant) -> Option<Prompt<'_>> {
        let mut state = self.state.lock().unwrap();
        if state.pending || state.status.receiving {
            return None;
        }
        state.grants.retain(|_, grant| grant.expires > now);
        // A new Ask replaces the previous offer, including if declined.
        state.grants.remove(&peer);
        if state.grants.len() >= MAX_PEERS {
            return None;
        }
        state.pending = true;
        Some(Prompt {
            receiver: self,
            peer,
        })
    }

    fn consume(self: &Arc<Self>, peer: Peer, id: Option<&str>, now: Instant) -> Option<Upload> {
        let mut state = self.state.lock().unwrap();
        if state.pending || state.status.receiving {
            return None;
        }
        let grant = state.grants.get(&peer)?;
        if grant.expires <= now
            || grant
                .transfer_id
                .as_deref()
                .is_some_and(|expected| id != Some(expected))
        {
            return None;
        }
        state.grants.remove(&peer)?;
        state.status = Status {
            receiving: true,
            ..Default::default()
        };
        Some(Upload {
            active: Arc::new(Active {
                receiver: Arc::clone(self),
                cancel: AtomicBool::new(false),
            }),
            finished: false,
        })
    }

    async fn upload(
        self: &Arc<Self>,
        request: Request<Incoming>,
        peer: Peer,
    ) -> Response<Full<Bytes>> {
        let format = match request
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
        {
            Some(value) if value.eq_ignore_ascii_case("application/x-dvzip") => Format::DvZip,
            Some(value) if value.eq_ignore_ascii_case("application/x-cpio") => Format::Cpio,
            _ => return reply(StatusCode::UNSUPPORTED_MEDIA_TYPE, None),
        };
        let expected = request
            .headers()
            .get("TransferID")
            .and_then(|v| v.to_str().ok());
        let Some(mut upload) = self.consume(peer, expected, Instant::now()) else {
            return reply(StatusCode::FORBIDDEN, None);
        };
        if !request
            .headers()
            .get(TRANSFER_ENCODING)
            .is_some_and(|coding| coding.as_bytes().eq_ignore_ascii_case(b"chunked"))
        {
            return reply(StatusCode::BAD_REQUEST, None);
        }
        // Polling the body is what makes Hyper send 100 Continue. It must
        // not happen until the grant matches and has been consumed.
        let body = request.into_body();
        let (tx, rx) = mpsc::channel(4);
        let active = Arc::clone(&upload.active);
        let worker = tokio::task::spawn_blocking(move || {
            let state = &active.receiver;
            receive_archive::receive(
                BodyReader {
                    chunks: rx,
                    bytes: Bytes::new(),
                },
                format,
                &state.config.incoming,
                &state.config.destination,
                &state.config.recovery,
                |counts| {
                    state.state.lock().unwrap().status.counters = counts;
                    !active.cancel.load(Ordering::Acquire)
                },
            )
        });
        pump(body, tx).await;
        let result = worker.await.ok().and_then(Result::ok);
        let integrity = result
            .as_ref()
            .map_or(Integrity::Interrupted, |result: &Received| result.integrity);
        upload.finish(integrity);
        match integrity {
            Integrity::Complete => reply(StatusCode::OK, None),
            Integrity::Interrupted => reply(StatusCode::BAD_REQUEST, None),
            Integrity::Rejected => reply(StatusCode::UNPROCESSABLE_ENTITY, None),
        }
    }
}

struct Prompt<'a> {
    receiver: &'a Receiver,
    peer: Peer,
}

impl Prompt<'_> {
    fn approve(&mut self, transfer_id: Option<String>) {
        let mut state = self.receiver.state.lock().unwrap();
        state.status = Status::default();
        state.grants.insert(
            self.peer,
            Grant {
                transfer_id,
                expires: Instant::now() + GRANT_TTL,
            },
        );
    }
}
impl Drop for Prompt<'_> {
    fn drop(&mut self) {
        self.receiver.state.lock().unwrap().pending = false;
    }
}

struct Upload {
    active: Arc<Active>,
    finished: bool,
}
impl Upload {
    fn finish(&mut self, integrity: Integrity) {
        self.finished = true;
        self.active.receiver.state.lock().unwrap().status.finished = Some(integrity);
    }
}
impl Drop for Upload {
    fn drop(&mut self) {
        if !self.finished {
            self.active.cancel.store(true, Ordering::Release);
        }
    }
}

// The receive slot belongs to the upload AND its private disk worker. A
// cancelled HTTP future can't expose a new slot while the old writer exits.
struct Active {
    receiver: Arc<Receiver>,
    cancel: AtomicBool,
}
impl Drop for Active {
    fn drop(&mut self) {
        self.receiver.state.lock().unwrap().status.receiving = false;
    }
}

async fn pump(mut body: Incoming, tx: mpsc::Sender<io::Result<Bytes>>) {
    loop {
        let next = tokio::select! {
            _ = tx.closed() => return,
            next = timeout(UPLOAD_IDLE, body.frame()) => next,
        };
        let frame = match next {
            Ok(None) => break,
            Ok(Some(Ok(frame))) => frame,
            Ok(Some(Err(_))) | Err(_) => {
                let _ = tx.send(Err(io::ErrorKind::UnexpectedEof.into())).await;
                break;
            }
        };
        if let Ok(mut data) = frame.into_data() {
            while !data.is_empty() {
                let slice = data.split_to(data.len().min(FRAME_SLICE));
                if tx.send(Ok(slice)).await.is_err() {
                    return;
                }
            }
        }
    }
}

struct BodyReader {
    chunks: mpsc::Receiver<io::Result<Bytes>>,
    bytes: Bytes,
}
impl Read for BodyReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        while self.bytes.is_empty() {
            let Some(bytes) = self.chunks.blocking_recv() else {
                return Ok(0);
            };
            self.bytes = bytes?;
        }
        let n = self.bytes.len().min(output.len());
        output[..n].copy_from_slice(&self.bytes.split_to(n));
        Ok(n)
    }
}

fn reply(status: StatusCode, body: Option<Bytes>) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(body.unwrap_or_default()));
    *response.status_mut() = status;
    if status != StatusCode::OK {
        response
            .headers_mut()
            .insert(CONNECTION, "close".parse().unwrap());
    } else {
        response
            .headers_mut()
            .insert(CONTENT_TYPE, "application/octet-stream".parse().unwrap());
    }
    response
}

async fn control_body(body: Incoming) -> Result<Bytes, StatusCode> {
    timeout(CONTROL, Limited::new(body, CONTROL_MAX).collect())
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map(|data| data.to_bytes())
        .map_err(|error| {
            if error.is::<http_body_util::LengthLimitError>() {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            }
        })
}

fn plist_bytes(body: &Dictionary) -> io::Result<Bytes> {
    let mut data = Vec::new();
    Value::Dictionary(body.clone())
        .to_writer_binary(&mut data)
        .map_err(io::Error::other)?;
    Ok(Bytes::from(data))
}

fn bounded_plist(body: &[u8]) -> Option<Dictionary> {
    // Check depth and expanded value sizes before constructing recursive
    // Values, including repeated references in a binary plist.
    fn budget(events: impl Iterator<Item = Result<OwnedEvent, plist::Error>>) -> Option<()> {
        let mut depth = 0;
        let mut expanded = CONTROL_MAX;
        let mut count = 0;
        for event in events {
            count += 1;
            if count > 32_768 {
                return None;
            }
            match event.ok()? {
                Event::StartDictionary(_) | Event::StartArray(_) => {
                    depth += 1;
                    if depth > 24 {
                        return None;
                    }
                }
                Event::EndCollection if depth == 0 => return None,
                Event::EndCollection => depth -= 1,
                Event::Data(data) => expanded = expanded.checked_sub(data.len())?,
                Event::String(value) => expanded = expanded.checked_sub(value.len())?,
                _ => (),
            }
        }
        (depth == 0).then_some(())
    }
    if body.starts_with(b"bplist00") {
        budget(BinaryReader::new(Cursor::new(body)))?;
    } else {
        budget(XmlReader::new(Cursor::new(body)))?;
    }
    Value::from_reader(Cursor::new(body))
        .ok()?
        .into_dictionary()
}

fn decode_offer(body: &[u8]) -> Option<(Offer, Option<String>)> {
    let data = bounded_plist(body)?;
    let files = data.get("Files")?.as_array()?;
    if files.is_empty() || files.len() > MAX_FILES {
        return None;
    }
    let mut names = Vec::new();
    for file in files {
        let name = file.as_dictionary()?.get("FileName")?.as_string()?;
        if name.is_empty() || name.len() > 255 || name.chars().any(char::is_control) {
            return None;
        }
        if names.len() < 3 {
            names.push(name);
        }
    }
    let sender = ["SenderComputerName", "SenderPseudonym"]
        .into_iter()
        .filter_map(|key| data.get(key).and_then(Value::as_string))
        .find(|value| crate::probe::valid_name(value))
        .unwrap_or("Unknown sender")
        .to_owned();
    let id = data.get("TransferID").map(|field| {
        let token = field
            .as_string()
            .or_else(|| field.as_dictionary()?.get("id")?.as_string())?;
        (!token.is_empty()
            && token.len() <= 128
            && token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
        .then(|| token.to_owned())
    });
    let id = match id {
        None => None,
        Some(value) => Some(value?),
    };
    let mut detail = names.join(", ");
    if files.len() > names.len() {
        detail.push_str(&format!(" (+{} more)", files.len() - names.len()));
    }
    let detail = detail.chars().take(140).collect();
    Some((Offer { sender, detail }, id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::Write,
        os::unix::fs::{OpenOptionsExt, PermissionsExt},
    };
    use tokio::{
        io::{duplex, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream},
        task::JoinHandle,
        time::sleep,
    };

    use crate::receive_archive::tests::{record, trailer, Sandbox};

    fn peer(ip: &str, port: u16, scope: u32) -> SocketAddrV6 {
        SocketAddrV6::new(ip.parse().unwrap(), port, 0, scope)
    }

    fn receiver(stage: &Sandbox) -> Arc<Receiver> {
        Receiver::new(ReceiverConfig {
            name: "Mochi".into(),
            validation_record: vec![],
            incoming: stage.work.clone(),
            destination: stage.output.clone(),
            recovery: stage.recovery.clone(),
        })
        .unwrap()
    }

    type Client = BufReader<DuplexStream>;

    fn connect(
        receiver: &Arc<Receiver>,
        peer: SocketAddrV6,
        approve: bool,
    ) -> (Client, JoinHandle<io::Result<()>>) {
        let (client, server) = duplex(65536);
        let receiver = receiver.clone();
        let task = tokio::spawn(receiver.serve(server, peer, move |offer| async move {
            assert_eq!(
                offer,
                Offer {
                    sender: "iPhone".into(),
                    detail: "message.txt".into()
                }
            );
            approve
        }));
        (BufReader::new(client), task)
    }

    async fn response(client: &mut Client) -> (u16, Vec<u8>) {
        timeout(Duration::from_secs(2), async {
            let mut line = String::new();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
            let status = line
                .split_ascii_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            let mut len = 0;
            loop {
                line.clear();
                assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                    len = value.trim().parse().unwrap();
                }
            }
            let mut bytes = vec![0; len];
            client.read_exact(&mut bytes).await.unwrap();
            (status, bytes)
        })
        .await
        .unwrap()
    }

    fn offer(id: &str) -> Bytes {
        plist_bytes(&Dictionary::from_iter([
            ("SenderComputerName", Value::String("iPhone".into())),
            (
                "TransferID",
                Value::Dictionary(Dictionary::from_iter([("id", Value::String(id.into()))])),
            ),
            (
                "Files",
                Value::Array(vec![Value::Dictionary(Dictionary::from_iter([(
                    "FileName",
                    Value::String("message.txt".into()),
                )]))]),
            ),
        ]))
        .unwrap()
    }

    async fn ask(client: &mut Client, id: &str) {
        let data = offer(id);
        client
            .write_all(b"POST /Ask HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n")
            .await
            .unwrap();
        chunk(client, &data).await;
    }

    async fn upload_head(client: &mut Client, id: &str) {
        client
            .write_all(
                format!(
                    concat!(
            "POST /Upload HTTP/1.1\r\nContent-Type: application/x-dvzip\r\n",
            "TransferID: {id}\r\nTransfer-Encoding: chunked\r\nExpect: 100-continue\r\n\r\n",
        ),
                    id = id
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    }

    async fn chunk(client: &mut Client, bytes: &[u8]) {
        client
            .write_all(format!("{:x}\r\n", bytes.len()).as_bytes())
            .await
            .unwrap();
        client.write_all(bytes).await.unwrap();
        client.write_all(b"\r\n0\r\n\r\n").await.unwrap();
        client.flush().await.unwrap();
    }

    #[tokio::test]
    async fn only_exact_local_consent_opens_the_body_and_publishes_the_upload() {
        let stage = Sandbox::new();
        let runtime = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let server_runtime = runtime.path().to_owned();
        let receiver = receiver(&stage);
        let (client, server) = duplex(65536);
        let selected = peer("fe80::10", 45000, 3);
        let running = receiver.clone();
        let task = tokio::spawn(async move {
            running
                .serve_with_local_consent(server, selected, &server_runtime)
                .await
        });
        let mut client = BufReader::new(client);
        ask(&mut client, "chosen-id").await;
        let active = runtime.path().join("mochi-airdrop/active");
        let request: crate::Incoming = timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(bytes) = fs::read(active.join("request.json")) {
                    break serde_json::from_slice(&bytes).unwrap();
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(request.sender, "iPhone");
        assert_eq!(request.detail, "message.txt");
        assert!(!stage.work.exists());
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(active.join(format!("decision-{}", request.id)))
            .unwrap()
            .write_all(format!("{} accept", request.id).as_bytes())
            .unwrap();
        assert_eq!(response(&mut client).await.0, 200);

        let (mut stranger, _) = connect(&receiver, peer("fe80::10", 50001, 8), true);
        upload_head(&mut stranger, "chosen-id").await;
        assert_eq!(response(&mut stranger).await.0, 403);
        let (mut wrong_offer, _) = connect(&receiver, peer("fe80::10", 50002, 3), true);
        upload_head(&mut wrong_offer, "other-id").await;
        assert_eq!(response(&mut wrong_offer).await.0, 403);
        assert!(!stage.work.exists());

        // Phones can open a different TCP source port between Ask and Upload.
        let (mut selected, selected_task) = connect(&receiver, peer("fe80::10", 50003, 3), true);
        upload_head(&mut selected, "chosen-id").await;
        assert_eq!(response(&mut selected).await.0, 100);
        let data = [record("message.txt", 0o100644, 5, b"hello"), trailer()].concat();
        let mut payload = (0x80000000 | data.len() as u32).to_be_bytes().to_vec();
        payload.extend(data);
        chunk(&mut selected, &payload).await;
        assert_eq!(response(&mut selected).await.0, 200);
        assert_eq!(receiver.status().finished, Some(Integrity::Complete));
        assert_eq!(
            fs::read(stage.output.join("message.txt")).unwrap(),
            b"hello"
        );
        assert_eq!(receiver.status().counters.wire_bytes, payload.len() as u64);
        drop(selected);
        selected_task.await.unwrap().unwrap();
        drop(client);
        task.await.unwrap().unwrap();

        let (mut replay, _) = connect(&receiver, peer("fe80::10", 50004, 3), true);
        upload_head(&mut replay, "chosen-id").await;
        assert_eq!(response(&mut replay).await.0, 403);
    }

    #[tokio::test]
    async fn decline_and_unauthorized_expect_never_open_any_archive_workspace() {
        let stage = Sandbox::new();
        let receiver = receiver(&stage);
        let phone = peer("fe80::11", 4000, 2);
        let (mut client, _) = connect(&receiver, phone, false);
        upload_head(&mut client, "not-granted").await;
        assert_eq!(response(&mut client).await.0, 403); // Never 100 Continue
        let (mut client, _) = connect(&receiver, phone, false);
        ask(&mut client, "decline-this").await;
        assert_eq!(response(&mut client).await.0, 403);
        let (mut client, _) = connect(&receiver, phone, true);
        upload_head(&mut client, "decline-this").await;
        assert_eq!(response(&mut client).await.0, 403);
        assert!(!stage.work.exists());
        assert_eq!(fs::read_dir(stage.output).unwrap().count(), 0);
    }

    #[test]
    fn expiry_busy_prompt_and_cancelled_worker_keep_the_same_consent_boundary() {
        let stage = Sandbox::new();
        let receiver = receiver(&stage);
        let peer = Peer("fe80::50".parse().unwrap(), 2);
        let now = Instant::now();
        let mut first = receiver.reserve_prompt(peer, now).unwrap();
        assert!(receiver.reserve_prompt(peer, now).is_none());
        assert!(receiver.consume(peer, None, now).is_none());
        first.approve(None);
        drop(first);
        assert!(receiver
            .consume(peer, None, now + GRANT_TTL + Duration::from_secs(1))
            .is_none());
        let active = receiver.consume(peer, None, now).unwrap();
        let worker = active.active.clone();
        drop(active);
        assert!(worker.cancel.load(Ordering::Acquire));
        assert!(receiver.reserve_prompt(peer, now).is_none());
        drop(worker);
        assert!(receiver.reserve_prompt(peer, now).is_some());
        assert!(receiver.consume(peer, None, now).is_none());
    }
}
