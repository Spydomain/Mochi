//! One /Ask and one /Upload for the exact selected AWDL service.
//! The upload deliberately uses the previously verified iPhone framing,
//! on the same TLS stream as consent. Nothing is replayed after /Ask.

use std::{
    collections::VecDeque,
    fmt::Write as _,
    io,
    net::{SocketAddr, SocketAddrV6},
    os::fd::AsRawFd,
    path::PathBuf,
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use plist::{Dictionary, Value};
use socket2::{SockRef, Socket};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpSocket, TcpStream},
    time::{sleep, timeout},
};
use tokio_rustls::{client::TlsStream, rustls::pki_types::ServerName, TlsConnector};

use crate::{
    archive::{Payload, Selected},
    mdns::{local_awdl, Endpoint},
    probe::Identity,
    Outbound,
};

const CONNECT: Duration = Duration::from_secs(30);
const ASK: Duration = Duration::from_secs(120);
const METADATA: Duration = Duration::from_secs(15);
const STALL: Duration = Duration::from_secs(30);
const TICK: Duration = Duration::from_millis(200);
const MAX_HEAD: usize = 16 * 1024;
const MAX_RESPONSE: usize = 1024 * 1024;
const SEND_SLICE: usize = 16 * 1024;
const MAX_LEDGER: usize = 4096;
const AMBIGUOUS: &str =
    "AirDrop did not confirm delivery. Check the iPhone before retrying to avoid duplicates.";
const DECLINED: &str = "The iPhone declined the request or its acceptance window expired. Retry and accept the prompt on the iPhone.";
const CONNECTION: &str = "The iPhone's receiving connection changed or closed. Keep it unlocked with Everyone enabled and its Share sheet closed, then use Find iPhone again.";

pub(crate) async fn send(
    report: &serde_json::Value,
    receiver: &str,
    sender_name: &str,
    files: &[String],
    mut notify: impl FnMut(Outbound),
) -> Result<(), String> {
    let destination = endpoint(report, receiver)
        .ok_or("The selected iPhone connection expired before sending; no files were sent.")?;
    let (index, own) = local_awdl().map_err(|_| CONNECTION)?;
    if own.contains(&destination.address) {
        return Err(CONNECTION.into());
    }
    let local = SocketAddrV6::new(*own.first().ok_or(CONNECTION)?, 0, 0, index);
    let peer = SocketAddrV6::new(destination.address, destination.port, 0, index);
    let home =
        PathBuf::from(std::env::var_os("HOME").ok_or("No local AirDrop identity is available.")?);
    let identity = Identity::open(&home)?;
    let id = crate::guard::persistent_identity()
        .ok_or("Run Mochi setup to restore the AirDrop sender identity.")?;
    let files = Selected::open(files).await.map_err(|_| {
        "The selected files could not be opened. Check their names, types and permissions."
    })?;
    let transfer = TransferId::new().map_err(|_| "AirDrop could not create a transfer ID.")?;
    let ask = transfer
        .ask(&files, sender_name, &id, identity.record)
        .map_err(|_| "AirDrop could not prepare the acceptance request.")?;
    phase(&mut notify, "connecting");
    let (stream, counter) = timeout(CONNECT, transport(identity.connector, local, peer))
        .await
        .map_err(|_| CONNECTION)?
        .map_err(|_| CONNECTION)?;
    transaction(
        stream,
        counter.as_ref(),
        peer,
        transfer,
        &ask,
        files,
        &mut notify,
    )
    .await
}

async fn transport(
    connector: TlsConnector,
    local: SocketAddrV6,
    peer: SocketAddrV6,
) -> io::Result<(TlsStream<TcpStream>, Option<Socket>)> {
    let tcp = connect(local, peer).await?;
    let counter = SockRef::from(&tcp).try_clone().ok();
    let tls = connector
        .connect(ServerName::IpAddress((*peer.ip()).into()), tcp)
        .await?;
    Ok((tls, counter))
}

fn endpoint(report: &serde_json::Value, receiver: &str) -> Option<Endpoint> {
    let [peer] = report.as_array()?.as_slice() else {
        return None;
    };
    let id = peer["id"].as_str()?;
    let address = peer["address"]
        .as_str()?
        .parse::<std::net::Ipv6Addr>()
        .ok()?;
    let port = u16::try_from(peer["port"].as_u64()?).ok()?;
    (id.len() == 12
        && id.bytes().all(|c| c.is_ascii_hexdigit())
        && id.eq_ignore_ascii_case(receiver)
        && peer["discoverable"].as_bool() == Some(true)
        && peer["sessionVerified"].as_bool() == Some(true)
        && peer["name"].as_str().is_some_and(crate::probe::valid_name)
        && port != 0
        && address.is_unicast_link_local())
    .then_some(Endpoint { address, port })
}

async fn connect(local: SocketAddrV6, peer: SocketAddrV6) -> io::Result<TcpStream> {
    let mut backoff = [250, 500].into_iter();
    loop {
        let socket = TcpSocket::new_v6()?;
        SockRef::from(&socket).set_linger(Some(Duration::ZERO))?;
        socket.bind(SocketAddr::V6(local))?;
        match socket.connect(SocketAddr::V6(peer)).await {
            Ok(tcp) => {
                tcp.set_nodelay(true)?;
                return Ok(tcp);
            }
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                let Some(delay) = backoff.next() else {
                    return Err(error);
                };
                sleep(Duration::from_millis(delay)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

struct TransferId {
    uuid: String,
    pseudonym: String,
    token: String,
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(text, "{byte:02X}").expect("writing into a String");
    }
    text
}

impl TransferId {
    fn new() -> Result<Self, getrandom::Error> {
        let mut uuid = [0; 16];
        let mut pseudonym = [0; 16];
        let mut token = [0; 32];
        getrandom::fill(&mut uuid)?;
        getrandom::fill(&mut pseudonym)?;
        getrandom::fill(&mut token)?;
        uuid[6] = 0x40 | (uuid[6] & 0xf);
        uuid[8] = 0x80 | (uuid[8] & 0x3f);
        Ok(Self {
            uuid: format!(
                "{}-{}-{}-{}-{}",
                hex(&uuid[..4]),
                hex(&uuid[4..6]),
                hex(&uuid[6..8]),
                hex(&uuid[8..10]),
                hex(&uuid[10..])
            ),
            pseudonym: format!("pseud:{}", URL_SAFE_NO_PAD.encode(pseudonym)),
            token: hex(&token),
        })
    }

    fn ask(
        &self,
        selected: &[Selected],
        computer: &str,
        sender: &str,
        record: Vec<u8>,
    ) -> Result<Vec<u8>, plist::Error> {
        let mut ask = Dictionary::from_iter([
            ("SenderComputerName", Value::String(computer.into())),
            ("BundleID", Value::String("com.apple.finder".into())),
            ("SenderModelName", Value::String("OpenDrop".into())),
            ("SenderID", Value::String(sender.into())),
            ("ConvertMediaFormats", Value::Boolean(false)),
            (
                "TransferID",
                Value::Dictionary(Dictionary::from_iter([(
                    "id",
                    Value::String(self.uuid.clone()),
                )])),
            ),
            (
                "TransferType",
                Value::Dictionary(Dictionary::from_iter([(
                    "files",
                    Value::Dictionary(Dictionary::new()),
                )])),
            ),
            (
                "Files",
                Value::Array(
                    selected
                        .iter()
                        .map(|item| {
                            Value::Dictionary(Dictionary::from_iter([
                                ("FileName", Value::String(item.name.clone())),
                                ("FileType", Value::String(item.uti.into())),
                                ("FileBomPath", Value::String(item.archive_path.clone())),
                                ("FileIsDirectory", Value::Boolean(false)),
                                ("ConvertMediaFormats", Value::Integer(0.into())),
                            ]))
                        })
                        .collect(),
                ),
            ),
        ]);
        if !record.is_empty() {
            ask.insert("SenderRecordData".into(), Value::Data(record));
        }
        let mut output = Vec::new();
        Value::Dictionary(ask).to_writer_binary(&mut output)?;
        Ok(output)
    }

    fn upload_head(&self, len: u64) -> String {
        // Header spelling and order match the existing sender. In
        // particular there is no Host, Expect, or Accept-Encoding here.
        format!(
            concat!(
                "POST /Upload HTTP/1.1\r\n",
                "User-Agent: AirDrop/1.0\r\n",
                "TotalBytes: {}\r\n",
                "Content-Type: application/x-dvzip\r\n",
                "SenderPseudonym: {}\r\n",
                "SenderPushToken: {}\r\n",
                "TransferID: {}\r\n",
                "Connection: keep-alive\r\n",
                "Transfer-Encoding: chunked\r\n\r\n",
            ),
            len, self.pseudonym, self.token, self.uuid
        )
    }
}

fn phase(notify: &mut impl FnMut(Outbound), name: &str) {
    notify(Outbound {
        phase: name.into(),
        ..Default::default()
    });
}

async fn transaction<T: AsyncRead + AsyncWrite + Unpin>(
    stream: T,
    counter: Option<&Socket>,
    peer: SocketAddrV6,
    transfer: TransferId,
    ask: &[u8],
    files: Vec<Selected>,
    notify: &mut impl FnMut(Outbound),
) -> Result<(), String> {
    let mut stream = BufReader::new(stream);
    phase(notify, "asking");
    let reply = timeout(ASK, async {
        let header = format!(
            concat!(
            "POST /Ask HTTP/1.1\r\nHost: [{}]:{}\r\nContent-Length: {}\r\n",
            "Content-Type: application/octet-stream\r\nConnection: keep-alive\r\nAccept: */*\r\n",
            "User-Agent: AirDrop/1.0\r\nAccept-Language: en-us\r\n",
            "Accept-Encoding: br, gzip, deflate\r\n\r\n",
        ),
            peer.ip(),
            peer.port(),
            ask.len()
        );
        stream.write_all(header.as_bytes()).await?;
        stream.write_all(ask).await?;
        stream.flush().await?;
        response_head(&mut stream).await
    })
    .await
    .map_err(|_| DECLINED)?
    .map_err(|_| CONNECTION)?;
    match reply.status {
        200 => {}
        400..=499 => return Err(DECLINED.into()),
        _ => return Err(CONNECTION.into()),
    }
    phase(notify, "accepted");
    if reply.close || matches!(reply.body, Framing::Eof) {
        return Err(CONNECTION.into());
    }
    timeout(METADATA, response_body(&mut stream, reply.body))
        .await
        .map_err(|_| CONNECTION)?
        .map_err(|_| CONNECTION)?;

    phase(notify, "preparing");
    let mut payload = Payload::build(files).await.map_err(|error| {
        if error.kind() == io::ErrorKind::StorageFull {
            "AirDrop ran out of space for its temporary archive. No files were uploaded."
        } else {
            "AirDrop could not prepare the selected files. No files were uploaded."
        }
    })?;
    timeout(STALL, async {
        stream
            .write_all(transfer.upload_head(payload.len).as_bytes())
            .await?;
        stream
            .write_all(format!("{:x}\r\n", payload.len).as_bytes())
            .await?;
        stream.flush().await
    })
    .await
    .map_err(|_| AMBIGUOUS)?
    .map_err(|_| AMBIGUOUS)?;

    let mut progress = Progress::new(payload.len, counter);
    progress.report(notify);
    let mut bytes = [0; SEND_SLICE];
    while progress.written < progress.total {
        let count = (progress.total - progress.written).min(SEND_SLICE as u64) as usize;
        payload
            .file
            .read_exact(&mut bytes[..count])
            .await
            .map_err(|_| AMBIGUOUS)?;
        let mut write = std::pin::pin!(timeout(STALL, async {
            stream.write_all(&bytes[..count]).await?;
            stream.flush().await
        }));
        loop {
            tokio::select! {
                result = &mut write => {
                    result.map_err(|_| AMBIGUOUS)?.map_err(|_| AMBIGUOUS)?;
                    progress.pushed(count as u64, counter);
                    break;
                }
                _ = sleep(TICK) => progress.poll(notify, counter),
            }
        }
        progress.poll(notify, counter);
    }
    timeout(STALL, async {
        stream.write_all(b"\r\n0\r\n\r\n").await?;
        stream.flush().await
    })
    .await
    .map_err(|_| AMBIGUOUS)?
    .map_err(|_| AMBIGUOUS)?;

    {
        let mut response = std::pin::pin!(async {
            let reply = response_head(&mut stream).await?;
            if reply.status != 200 {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
            timeout(METADATA, response_body(&mut stream, reply.body)).await?
        });
        loop {
            tokio::select! {
                reply = &mut response => {
                    reply.map_err(|_| AMBIGUOUS)?;
                    break;
                }
                _ = sleep(TICK) => progress.poll(notify, counter),
            }
        }
    }
    // A successful HTTP response, not TCP progress, is the only delivery
    // confirmation. Flush a normal TLS shutdown after success if possible.
    progress.done = progress.total;
    progress.report(notify);
    if let Some(counter) = counter {
        let _ = counter.set_linger(None);
    }
    let _ = timeout(Duration::from_millis(250), stream.shutdown()).await;
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum Framing {
    Length(usize),
    Chunked,
    Eof,
}

struct Response {
    status: u16,
    body: Framing,
    close: bool,
}

async fn crlf(
    read: &mut (impl tokio::io::AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
    limit: usize,
) -> io::Result<()> {
    line.clear();
    read.take((limit + 1) as u64)
        .read_until(b'\n', line)
        .await?;
    if line.len() <= limit && line.ends_with(b"\r\n") {
        Ok(())
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

async fn response_head(read: &mut (impl tokio::io::AsyncBufRead + Unpin)) -> io::Result<Response> {
    let mut line = Vec::new();
    for _ in 0..8 {
        let mut wire = Vec::new();
        loop {
            crlf(read, &mut line, MAX_HEAD - wire.len()).await?;
            wire.extend_from_slice(&line);
            if line == b"\r\n" {
                break;
            }
        }
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut parsed = httparse::Response::new(&mut headers);
        if !matches!(parsed.parse(&wire), Ok(httparse::Status::Complete(end)) if end == wire.len())
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let status = parsed.code.ok_or(io::ErrorKind::InvalidData)?;
        let mut length = None;
        let mut chunked = false;
        let mut close = parsed.version != Some(1);
        for header in parsed.headers {
            if header.name.eq_ignore_ascii_case("Content-Length") {
                let value = std::str::from_utf8(header.value)
                    .map_err(|_| io::ErrorKind::InvalidData)?
                    .trim();
                if value.is_empty()
                    || !value.bytes().all(|b| b.is_ascii_digit())
                    || length.is_some()
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                length = Some(
                    value
                        .parse::<usize>()
                        .map_err(|_| io::ErrorKind::InvalidData)?,
                );
            } else if header.name.eq_ignore_ascii_case("Transfer-Encoding") {
                if chunked || !header.value.eq_ignore_ascii_case(b"chunked") {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                chunked = true;
            } else if header.name.eq_ignore_ascii_case("Connection") {
                close |= header
                    .value
                    .split(|b| *b == b',')
                    .any(|val| val.trim_ascii().eq_ignore_ascii_case(b"close"));
            }
        }
        if chunked && length.is_some() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        match status {
            101 => return Err(io::ErrorKind::InvalidData.into()),
            100..=199 => continue,
            204 | 304 => {
                return Ok(Response {
                    status,
                    body: Framing::Length(0),
                    close,
                })
            }
            _ => {}
        }
        let body = if chunked {
            Framing::Chunked
        } else {
            length.map_or(Framing::Eof, Framing::Length)
        };
        return Ok(Response {
            status,
            body,
            close,
        });
    }
    Err(io::ErrorKind::InvalidData.into())
}

async fn discard_exact(read: &mut (impl AsyncRead + Unpin), len: usize) -> io::Result<()> {
    let got = tokio::io::copy(&mut read.take(len as u64), &mut tokio::io::sink()).await?;
    if got == len as u64 {
        Ok(())
    } else {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

async fn response_body(
    read: &mut (impl tokio::io::AsyncBufRead + Unpin),
    body: Framing,
) -> io::Result<()> {
    match body {
        Framing::Length(len) if len <= MAX_RESPONSE => discard_exact(read, len).await,
        Framing::Length(_) => Err(io::ErrorKind::InvalidData.into()),
        Framing::Eof => {
            let got = tokio::io::copy(
                &mut read.take((MAX_RESPONSE + 1) as u64),
                &mut tokio::io::sink(),
            )
            .await?;
            if got > MAX_RESPONSE as u64 {
                Err(io::ErrorKind::InvalidData.into())
            } else {
                Ok(())
            }
        }
        Framing::Chunked => {
            let mut line = Vec::new();
            let mut budget = MAX_RESPONSE;
            for _ in 0..4096 {
                crlf(read, &mut line, 1024).await?;
                let size = line[..line.len() - 2].split(|b| *b == b';').next().unwrap();
                if size.is_empty() || !size.iter().all(u8::is_ascii_hexdigit) {
                    break;
                }
                let len = usize::from_str_radix(
                    std::str::from_utf8(size).map_err(|_| io::ErrorKind::InvalidData)?,
                    16,
                )
                .map_err(|_| io::ErrorKind::InvalidData)?;
                if len > budget {
                    break;
                }
                budget -= len;
                if len == 0 {
                    let mut trailers = MAX_HEAD;
                    loop {
                        crlf(read, &mut line, trailers).await?;
                        if line == b"\r\n" {
                            return Ok(());
                        }
                        trailers -= line.len();
                    }
                }
                discard_exact(read, len).await?;
                let mut ending = [0; 2];
                read.read_exact(&mut ending).await?;
                if ending != *b"\r\n" {
                    break;
                }
            }
            Err(io::ErrorKind::InvalidData.into())
        }
    }
}

// Linux's TCP_INFO exposes the cumulative kernel ACK counter at offset 120.
// Read it together with SIOCOUTQ, retrying if the ACK changes between calls;
// this is the TCP sequence watermark of already-queued TLS ciphertext.
fn acked(socket: &Socket) -> Option<u64> {
    let mut info = [0u8; 256];
    let mut count = info.len() as libc::socklen_t;
    // SAFETY: a borrowed TCP socket, a writable 256-byte buffer, and its
    // independently writable length. We check the returned length below.
    let rc = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            info.as_mut_ptr().cast(),
            &mut count,
        )
    };
    (rc == 0 && count >= 128).then(|| u64::from_ne_bytes(info[120..128].try_into().unwrap()))
}

fn position(socket: &Socket) -> Option<u64> {
    for _ in 0..3 {
        let first = acked(socket)?;
        let mut queued: libc::c_int = 0;
        // SAFETY: TIOCOUTQ writes one c_int to an allocated, aligned value.
        if unsafe { libc::ioctl(socket.as_raw_fd(), libc::TIOCOUTQ, &mut queued) } != 0 {
            return None;
        }
        if first == acked(socket)? {
            return first.checked_add(u64::try_from(queued).ok()?);
        }
    }
    None
}

struct Progress {
    total: u64,
    written: u64,
    done: u64,
    ledgers: Option<(u64, VecDeque<(u64, u64)>)>,
    since: Instant,
    published: Instant,
    advanced: Instant,
}

impl Progress {
    fn new(total: u64, counter: Option<&Socket>) -> Self {
        let now = Instant::now();
        Self {
            total,
            written: 0,
            done: 0,
            ledgers: counter.and_then(position).map(|pos| (pos, VecDeque::new())),
            since: now,
            published: now,
            advanced: now,
        }
    }

    fn pushed(&mut self, bytes: u64, socket: Option<&Socket>) {
        self.written += bytes;
        if let Some((before, ledger)) = &mut self.ledgers {
            match socket.and_then(position) {
                Some(pos) if pos > *before && ledger.len() < MAX_LEDGER => {
                    ledger.push_back((pos, self.written));
                    *before = pos;
                }
                // If the queue snapshot raced ACKs, keep the previous
                // watermark. A later successful mark covers all prior slices.
                None if self.written < self.total && ledger.len() < MAX_LEDGER => {}
                _ => self.ledgers = None,
            }
        }
        if self.ledgers.is_none() {
            self.done = self.written;
            self.advanced = Instant::now();
        }
    }

    fn poll(&mut self, notify: &mut impl FnMut(Outbound), socket: Option<&Socket>) {
        if let Some((_, ledger)) = &mut self.ledgers {
            if let Some(acked) = socket.and_then(acked) {
                while ledger.front().is_some_and(|mark| mark.0 <= acked) {
                    self.done = ledger.pop_front().unwrap().1;
                    self.advanced = Instant::now();
                }
            } else {
                self.ledgers = None;
                self.done = self.written;
                self.advanced = Instant::now();
            }
        }
        if self.published.elapsed() >= TICK {
            self.report(notify);
        }
    }

    fn report(&mut self, notify: &mut impl FnMut(Outbound)) {
        let stalled = self.done < self.total && self.advanced.elapsed() >= Duration::from_secs(5);
        let name = if self.done == self.total {
            "confirming"
        } else if stalled {
            "stalled"
        } else {
            "sending"
        };
        let elapsed = self.since.elapsed().as_secs_f64();
        notify(Outbound {
            phase: name.into(),
            sent_bytes: Some(self.done),
            total_bytes: Some(self.total),
            measurement: Some(
                if self.ledgers.is_some() {
                    "tcpAck"
                } else {
                    "tlsWritten"
                }
                .into(),
            ),
            bytes_per_second: Some(if stalled || elapsed == 0.0 {
                0.0
            } else {
                self.done as f64 / elapsed
            }),
            ..Default::default()
        });
        self.published = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, AsyncBufRead};

    const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
    const CHUNKED: &[u8] =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n";

    #[test]
    fn sender_accepts_only_the_exact_session_verified_link_local_peer() {
        let id = "001122334455";
        let valid = serde_json::json!([{
            "id": id, "address": "fe80::1", "port": 8771, "name": "iPhone",
            "sessionVerified": true, "discoverable": true,
        }]);
        assert!(endpoint(&valid, id).is_some());
        assert!(endpoint(&valid, "112233445566").is_none());
        for (property, value) in [
            ("address", serde_json::json!("::1")),
            ("port", serde_json::json!(0)),
            ("sessionVerified", serde_json::json!(false)),
            ("name", serde_json::json!("")),
        ] {
            let mut altered = valid.clone();
            altered[0][property] = value;
            assert!(endpoint(&altered, id).is_none());
        }
    }

    async fn fixture_files(dir: &std::path::Path) -> Vec<Selected> {
        let file1 = dir.join("short note.txt");
        let file2 = dir.join("sheet.pdf");
        std::fs::write(&file1, b"hello").unwrap();
        std::fs::write(&file2, b"%PDF-1.0\n").unwrap();
        Selected::open(&[
            file1.to_str().unwrap().into(),
            file2.to_str().unwrap().into(),
        ])
        .await
        .unwrap()
    }

    async fn read_head(reader: &mut (impl AsyncBufRead + Unpin)) -> Vec<String> {
        let mut lines = Vec::new();
        loop {
            let mut line = Vec::new();
            crlf(reader, &mut line, 16384).await.unwrap();
            if line == b"\r\n" {
                return lines;
            }
            lines.push(String::from_utf8(line[..line.len() - 2].to_vec()).unwrap());
        }
    }

    async fn check_ask(server: &mut (impl AsyncBufRead + Unpin)) -> String {
        let head = read_head(server).await;
        assert_eq!(head[0], "POST /Ask HTTP/1.1");
        let length = head
            .iter()
            .find_map(|line| line.strip_prefix("Content-Length: "))
            .unwrap()
            .parse()
            .unwrap();
        let mut bytes = vec![0; length];
        server.read_exact(&mut bytes).await.unwrap();
        let value = Value::from_reader(std::io::Cursor::new(bytes)).unwrap();
        let fields = value.as_dictionary().unwrap();
        let files = fields["Files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        let first = files[0].as_dictionary().unwrap();
        assert_eq!(first["FileName"].as_string(), Some("short note.txt"));
        assert_eq!(first["FileType"].as_string(), Some("public.plain-text"));
        assert_eq!(
            files[1].as_dictionary().unwrap()["FileType"].as_string(),
            Some("com.adobe.pdf")
        );
        fields["TransferID"].as_dictionary().unwrap()["id"]
            .as_string()
            .unwrap()
            .to_owned()
    }

    async fn check_upload(server: &mut (impl AsyncBufRead + Unpin), uuid: &str) {
        let head = read_head(server).await;
        assert_eq!(head[0], "POST /Upload HTTP/1.1");
        assert_eq!(head[1], "User-Agent: AirDrop/1.0");
        assert_eq!(head[3], "Content-Type: application/x-dvzip");
        assert_eq!(
            head[4]
                .strip_prefix("SenderPseudonym: pseud:")
                .unwrap()
                .len(),
            22
        );
        assert_eq!(head[5].strip_prefix("SenderPushToken: ").unwrap().len(), 64);
        assert_eq!(head[6], format!("TransferID: {uuid}"));
        assert_eq!(head[7], "Connection: keep-alive");
        assert_eq!(head[8], "Transfer-Encoding: chunked");
        assert_eq!(head.len(), 9);
        let total = head[2]
            .strip_prefix("TotalBytes: ")
            .unwrap()
            .parse::<usize>()
            .unwrap();
        let mut chunk = Vec::new();
        crlf(server, &mut chunk, 32).await.unwrap();
        assert_eq!(chunk, format!("{total:x}\r\n").as_bytes());
        let mut body = vec![0; total];
        server.read_exact(&mut body).await.unwrap();
        let cpio = crate::archive::unpack_for_test(&body);
        assert!(cpio.windows(16).any(|bytes| bytes == b"./short note.txt"));
        assert!(cpio.windows(5).any(|bytes| bytes == b"hello"));
        assert!(cpio.windows(9).any(|bytes| bytes == b"%PDF-1.0\n"));
        let mut ending = [0; 7];
        server.read_exact(&mut ending).await.unwrap();
        assert_eq!(&ending, b"\r\n0\r\n\r\n");
    }

    #[tokio::test]
    async fn decline_incomplete_acceptance_and_ambiguous_upload_never_replay() {
        for (approval, upload_reply, expected) in [
            (
                &b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n"[..],
                None,
                Err(DECLINED.into()),
            ),
            (
                &b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\no"[..],
                None,
                Err(CONNECTION.into()),
            ),
            (OK, Some(&b""[..]), Err(AMBIGUOUS.into())),
            (CHUNKED, Some(OK), Ok(())),
            (
                OK,
                Some(&b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\no"[..]),
                Err(AMBIGUOUS.into()),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let files = fixture_files(dir.path()).await;
            let transfer = TransferId::new().unwrap();
            let ask = transfer
                .ask(&files, "Mochi", "112233445566", vec![])
                .unwrap();
            let mut phases = Vec::new();
            let (client, server) = duplex(8192);
            let peer = "[::1]:8771".parse().unwrap();
            let fixture = async {
                let mut server = BufReader::new(server);
                let id = check_ask(&mut server).await;
                server.write_all(approval).await.unwrap();
                if let Some(reply) = upload_reply {
                    check_upload(&mut server, &id).await;
                    server.write_all(reply).await.unwrap();
                }
                server.shutdown().await.unwrap();
                // No retry on the socket after any answer, even one that
                // arrived incomplete or accepted and then closed.
                let mut unexpected = Vec::new();
                server.read_to_end(&mut unexpected).await.unwrap();
                assert!(unexpected.is_empty());
            };
            let (result, ()) = timeout(Duration::from_secs(2), async {
                let mut notify = |event| phases.push(event);
                tokio::join!(
                    transaction(client, None, peer, transfer, &ask, files, &mut notify),
                    fixture
                )
            })
            .await
            .unwrap();
            assert_eq!(result, expected);
            assert_eq!(phases[0].phase, "asking");
            assert_eq!(
                phases
                    .iter()
                    .filter(|update| update.phase == "preparing")
                    .count(),
                usize::from(upload_reply.is_some())
            );
            assert!(phases.iter().all(|update| update.phase != "complete"));
            if result.is_ok() {
                let measured = phases.last().unwrap();
                assert_eq!(measured.measurement.as_deref(), Some("tlsWritten"));
                assert_eq!(measured.phase, "confirming");
                assert_eq!(measured.sent_bytes, measured.total_bytes);
            }
        }
    }

    #[tokio::test]
    async fn cancelling_before_the_decision_closes_ask_and_sends_no_file_data() {
        let dir = tempfile::tempdir().unwrap();
        let files = fixture_files(dir.path()).await;
        let transfer = TransferId::new().unwrap();
        let ask = transfer
            .ask(&files, "Mochi", "112233445566", vec![])
            .unwrap();
        let (client, server) = duplex(8192);
        let mut server = BufReader::new(server);
        {
            let mut notify = |_| {};
            let send = transaction(
                client,
                None,
                "[::1]:8771".parse().unwrap(),
                transfer,
                &ask,
                files,
                &mut notify,
            );
            tokio::pin!(send);
            timeout(Duration::from_secs(2), async {
                tokio::select! {
                    _ = &mut send => panic!("request should still be waiting for its decision"),
                    _ = check_ask(&mut server) => (),
                }
            })
            .await
            .unwrap();
        } // cancellation drops the stream
        let mut after = Vec::new();
        server.read_to_end(&mut after).await.unwrap();
        assert!(after.is_empty());
    }

    #[tokio::test]
    #[ignore = "uses a TCP loopback pair to validate Linux ACK/queue telemetry"]
    async fn acknowledgement_progress_uses_the_kernel_watermark() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let counter = SockRef::from(&client).try_clone().unwrap();
        let mut progress = Progress::new(6, Some(&counter));
        assert!(progress.ledgers.is_some());
        client.write_all(b"abc").await.unwrap();
        progress.pushed(3, Some(&counter));
        let mut bytes = [0; 3];
        server.read_exact(&mut bytes).await.unwrap();
        timeout(Duration::from_secs(2), async {
            while progress.done != 3 {
                progress.poll(&mut |_| {}, Some(&counter));
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(progress.ledgers.is_some());
        assert_eq!(&bytes, b"abc");
        assert_eq!(progress.done, 3);
        assert_eq!(progress.total, 6);
    }

    #[tokio::test]
    #[ignore = "uses an IPv6 loopback TLS fixture and a temporary certificate"]
    async fn native_sender_and_receiver_complete_one_transfer_over_tls() {
        use crate::{
            receive_archive::{tests::Sandbox, Integrity},
            receiver::{Receiver, ReceiverConfig},
        };
        use std::net::Ipv6Addr;
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let keys = dir.path().join(".opendrop/keys");
        std::fs::create_dir_all(&keys).unwrap();
        let args = [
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
            "certificate.pem",
        ];
        assert!(std::process::Command::new("openssl")
            .current_dir(&keys)
            .args(args)
            .output()
            .unwrap()
            .status
            .success());
        let identity = Identity::open(dir.path()).unwrap();
        let (server, validation_record) = crate::probe::receiver_identity(dir.path()).unwrap();
        let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await.unwrap();
        let SocketAddr::V6(peer) = listener.local_addr().unwrap() else {
            panic!("expected IPv6")
        };
        let local = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0);
        let files = fixture_files(dir.path()).await;
        let received = Sandbox::new();
        let receiver = Receiver::new(ReceiverConfig {
            name: "Receiving Mochi".into(),
            validation_record,
            incoming: received.work.clone(),
            destination: received.output.clone(),
            recovery: received.recovery.clone(),
        })
        .unwrap();
        let transfer = TransferId::new().unwrap();
        let ask = transfer
            .ask(&files, "Mochi", "001122334455", vec![])
            .unwrap();
        let mut update = |_| {};
        timeout(Duration::from_secs(4), async {
            let (sent, ()) = tokio::join!(
                async {
                    let (tls, counter) = transport(identity.connector, local, peer).await.unwrap();
                    assert!(counter.is_some());
                    transaction(
                        tls,
                        counter.as_ref(),
                        peer,
                        transfer,
                        &ask,
                        files,
                        &mut update,
                    )
                    .await
                },
                async {
                    let (tcp, _) = listener.accept().await.unwrap();
                    let tls = server.accept(tcp).await.unwrap();
                    let link_local = "[fe80::10%3]:12002".parse().unwrap();
                    receiver
                        .clone()
                        .serve(tls, link_local, |offer| async move {
                            assert_eq!(offer.sender, "Mochi");
                            assert_eq!(offer.detail, "short note.txt, sheet.pdf");
                            true
                        })
                        .await
                        .unwrap();
                }
            );
            assert_eq!(sent, Ok(()));
        })
        .await
        .unwrap();
        assert_eq!(receiver.status().finished, Some(Integrity::Complete));
        assert_eq!(
            std::fs::read(received.output.join("short note.txt")).unwrap(),
            b"hello"
        );
        assert_eq!(
            std::fs::read(received.output.join("sheet.pdf")).unwrap(),
            b"%PDF-1.0\n"
        );
    }
}
