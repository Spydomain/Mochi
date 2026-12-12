//! The Wayland preview's AirDrop chooser talks to the desktop portal.
//! Only file names return to the sender, and nothing is sent by this module.
#![forbid(unsafe_code)]

use std::{collections::HashMap, fmt::Write, future::Future, time::Duration};

use futures_util::StreamExt;
use zbus::{
    proxy::CacheProperties,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
    Connection, Proxy,
};

const BUS: &str = "org.freedesktop.portal.Desktop";
const DESKTOP: &str = "/org/freedesktop/portal/desktop";
const CHOOSER: &str = "org.freedesktop.portal.FileChooser";
const REQUEST: &str = "org.freedesktop.portal.Request";
const CALL: Duration = Duration::from_secs(5);
const NO_FILES: &str = "No files selected.";
const BAD_REPLY: &str = "The file picker returned an invalid file.";
const UNAVAILABLE: &str = "The desktop file chooser is unavailable.";

async fn proxy<'a>(
    conn: &Connection,
    path: &'a str,
    interface: &'static str,
) -> zbus::Result<Proxy<'a>> {
    zbus::proxy::Builder::new(conn)
        .destination(BUS)?
        .path(path)?
        .interface(interface)?
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

fn request_path(sender: &str, token: &str) -> String {
    let sender = sender.trim_start_matches(':').replace('.', "_");
    format!("{DESKTOP}/request/{sender}/{token}")
}

fn decode(code: u32, mut values: HashMap<String, OwnedValue>) -> Result<Vec<String>, String> {
    match code {
        0 => {}
        1 => return Err(NO_FILES.into()),
        _ => return Err("The desktop could not open the file chooser.".into()),
    }
    let uris = values
        .remove("uris")
        .and_then(|value| Vec::<String>::try_from(value).ok())
        .ok_or(BAD_REPLY)?;
    if uris.is_empty() {
        return Err(NO_FILES.into());
    }
    if uris.len() > 100 {
        return Err("Select at most 100 files per transfer.".into());
    }
    uris.iter().map(|uri| local_path(uri)).collect()
}

fn local_path(uri: &str) -> Result<String, String> {
    if (!uri.starts_with("file:///") && !uri.starts_with("file://localhost/"))
        || uri.bytes().any(|b| b.is_ascii_control() || b == b'\\')
    {
        return Err(BAD_REPLY.into());
    }
    let url = url::Url::parse(uri).map_err(|_| BAD_REPLY)?;
    if url.scheme() != "file" || url.query().is_some() || url.fragment().is_some() {
        return Err(BAD_REPLY.into());
    }
    let path = url.to_file_path().map_err(|()| BAD_REPLY)?;
    let file = path
        .to_str()
        .ok_or("A selected filename is not valid UTF-8.")?;
    if !path.is_absolute() || file.as_bytes().contains(&0) {
        return Err(BAD_REPLY.into());
    }
    Ok(file.to_owned())
}

async fn close(request: &Proxy<'_>) {
    let _ = tokio::time::timeout(
        Duration::from_millis(750),
        request.call::<_, _, ()>("Close", &()),
    )
    .await;
}

pub(super) async fn pick(cancelled: impl Future<Output = String>) -> Result<Vec<String>, String> {
    // A dedicated bus connection owns the request, so a hard shutdown also
    // releases the dialog. Normal cancellation explicitly asks it to close.
    tokio::pin!(cancelled);
    let conn = tokio::select! {
        biased;
        error = &mut cancelled => return Err(error),
        result = tokio::time::timeout(CALL, Connection::session()) => {
            result.map_err(|_| UNAVAILABLE)?.map_err(|_| UNAVAILABLE)?
        }
    };
    pick_on(conn, cancelled).await
}

async fn pick_on(
    conn: Connection,
    cancelled: impl Future<Output = String>,
) -> Result<Vec<String>, String> {
    let unavailable = || UNAVAILABLE.to_owned();
    let sender = conn.unique_name().ok_or_else(unavailable)?;
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(|_| unavailable())?;
    let mut token = String::from("mochi_");
    for byte in random {
        let _ = write!(token, "{byte:02x}");
    }
    let path = request_path(sender.as_str(), &token);
    let mut active = None;
    let work = async {
        let request = proxy(&conn, &path, REQUEST)
            .await
            .map_err(|_| unavailable())?;
        let mut response = tokio::time::timeout(CALL, request.receive_signal("Response"))
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| unavailable())?;
        let chooser = proxy(&conn, DESKTOP, CHOOSER)
            .await
            .map_err(|_| unavailable())?;
        let options = HashMap::from([
            ("handle_token", Value::from(token.as_str())),
            ("accept_label", Value::from("Send")),
            ("multiple", Value::from(true)),
        ]);
        active = Some(request.clone());
        let handle: OwnedObjectPath = tokio::time::timeout(
            CALL,
            chooser.call("OpenFile", &("", "Send via AirDrop", options)),
        )
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())?;
        if handle.as_str() != path {
            if let Ok(other) = proxy(&conn, handle.as_str(), REQUEST).await {
                close(&other).await;
            }
            return Err(unavailable());
        }
        let reply = response.next().await.ok_or_else(unavailable)?;
        active = None;
        let (code, values) = reply.body().deserialize().map_err(|_| unavailable())?;
        decode(code, values)
    };
    let result = tokio::select! {
        biased;
        error = cancelled => Err(error),
        result = work => result,
    };
    if let Some(request) = active {
        close(&request).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames_are_decoded_once_and_remote_uris_are_not_files() {
        assert_eq!(
            request_path(":1.23", "mochi_42"),
            format!("{DESKTOP}/request/1_23/mochi_42")
        );
        assert_eq!(
            local_path("file:///tmp/Caf%C3%A9%20%23%25.txt"),
            Ok("/tmp/Café #%.txt".into())
        );
        assert_eq!(
            local_path("file://localhost/tmp/a%2520b"),
            Ok("/tmp/a%20b".into())
        );
        for uri in [
            "https://example.com/file",
            "file://host/tmp/a",
            "file:relative",
            "file:///tmp/file#fragment",
            "file:///tmp/%00.txt",
            "file:///tmp/%ff.txt",
        ] {
            assert!(local_path(uri).is_err(), "{uri}");
        }
    }

    #[test]
    fn cancel_and_incomplete_or_oversize_responses_do_not_select_files() {
        assert_eq!(decode(1, HashMap::new()), Err(NO_FILES.into()));
        assert_ne!(decode(2, HashMap::new()), Err(NO_FILES.into()));
        assert!(decode(0, HashMap::new()).is_err());
        let paths = |uris: Vec<&str>| {
            HashMap::from([(
                "uris".into(),
                OwnedValue::try_from(Value::from(uris)).unwrap(),
            )])
        };
        assert_eq!(
            decode(0, paths(vec!["file:///tmp/a", "file:///tmp/b"])),
            Ok(vec!["/tmp/a".into(), "/tmp/b".into()])
        );
        assert!(decode(0, paths(vec!["file:///tmp/a"; 101])).is_err());
    }

    struct Request(std::sync::Arc<tokio::sync::Notify>);

    #[zbus::interface(name = "org.freedesktop.portal.Request")]
    impl Request {
        fn close(&self) {
            self.0.notify_one();
        }
    }

    struct Chooser {
        immediate: bool,
        opened: std::sync::Arc<tokio::sync::Notify>,
        closed: std::sync::Arc<tokio::sync::Notify>,
    }

    #[zbus::interface(name = "org.freedesktop.portal.FileChooser")]
    impl Chooser {
        async fn open_file(
            &self,
            parent: &str,
            title: &str,
            options: HashMap<String, OwnedValue>,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &Connection,
        ) -> OwnedObjectPath {
            assert!(parent.is_empty());
            assert_eq!(title, "Send via AirDrop");
            assert_eq!(<&str>::try_from(&options["accept_label"]).unwrap(), "Send");
            assert!(bool::try_from(&options["multiple"]).unwrap());
            let token = <&str>::try_from(&options["handle_token"]).unwrap();
            let sender = header.sender().unwrap();
            let path: OwnedObjectPath = request_path(sender.as_str(), token).try_into().unwrap();
            conn.object_server()
                .at(&path, Request(self.closed.clone()))
                .await
                .unwrap();
            if self.immediate {
                let selected =
                    HashMap::from([("uris", Value::from(vec!["file:///tmp/selected%20file"]))]);
                conn.emit_signal(
                    Some(sender.as_str()),
                    &path,
                    REQUEST,
                    "Response",
                    &(0u32, selected),
                )
                .await
                .unwrap();
            }
            self.opened.notify_one();
            path
        }
    }

    #[tokio::test]
    #[ignore = "starts a private D-Bus daemon; needs local Unix socket access"]
    async fn private_portal_catches_immediate_results_and_closes_abandoned_dialogs() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let runtime = tempfile::tempdir().unwrap();
        let mut daemon = tokio::process::Command::new("/usr/bin/dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .arg(format!(
                "--address=unix:path={}",
                runtime.path().join("bus").display()
            ))
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(daemon.stdout.take().unwrap());
        let mut addr = String::new();
        assert!(
            tokio::time::timeout(CALL, stdout.read_line(&mut addr))
                .await
                .unwrap()
                .unwrap()
                > 0
        );
        for immediate in [true, false] {
            let opened = std::sync::Arc::new(tokio::sync::Notify::new());
            let closed = std::sync::Arc::new(tokio::sync::Notify::new());
            let server = zbus::connection::Builder::address(addr.trim())
                .unwrap()
                .name(BUS)
                .unwrap()
                .serve_at(
                    DESKTOP,
                    Chooser {
                        immediate,
                        opened: opened.clone(),
                        closed: closed.clone(),
                    },
                )
                .unwrap()
                .build()
                .await
                .unwrap();
            let conn = zbus::connection::Builder::address(addr.trim())
                .unwrap()
                .build()
                .await
                .unwrap();
            let cancellation = async {
                if immediate {
                    std::future::pending::<()>().await;
                } else {
                    opened.notified().await;
                }
                "AirDrop cancelled".into()
            };
            let result = tokio::time::timeout(CALL, pick_on(conn, cancellation))
                .await
                .unwrap();
            if immediate {
                assert_eq!(result, Ok(vec!["/tmp/selected file".into()]));
            } else {
                assert_eq!(result, Err("AirDrop cancelled".into()));
                tokio::time::timeout(CALL, closed.notified()).await.unwrap();
            }
            server.release_name(BUS).await.unwrap();
        }
        daemon.kill().await.unwrap();
    }
}
