//! OpenDrop's local /Ask callback for the native client. Nothing but a
//! fresh, complete, exact-ID approval can return exit code zero.
#![forbid(unsafe_code)]

use std::{
    ffi::OsString,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write as _},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rustix::{
    fs::{flock, FlockOperation, OFlags},
    process::geteuid,
};
use tokio::{
    signal::unix::{signal, SignalKind},
    time::{sleep, Instant},
};

use crate::Incoming;

pub(super) const PROGRAM: &str = "mochi-airdrop-confirm";

fn timeout_seconds(raw: Option<&str>) -> u64 {
    raw.and_then(|value| value.parse().ok())
        .filter(|s| (1..=30).contains(s))
        .unwrap_or(15)
}

pub(crate) async fn request(
    root: &Path,
    destination: &Path,
    sender: &str,
    detail: &str,
) -> io::Result<bool> {
    let mut session = Session::prepare(root, sender, detail)?;
    session.publish()?;
    session
        .wait_in(Duration::from_secs(15), Some(destination))
        .await
}

pub(super) fn run(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let result = (|| {
        let root = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .ok_or("No session directory")?;
        let sender = args.next().ok_or("No sender")?;
        let detail = args.next().ok_or("No transfer details")?;
        if args.next().is_some() {
            return Err("Invalid transfer request".into());
        }
        let mut session =
            Session::prepare(&root, &sender.to_string_lossy(), &detail.to_string_lossy())?;
        let timeout = std::env::var("AIRDROP_CONFIRM_TIMEOUT").ok();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let mut term = signal(SignalKind::terminate())?;
            let mut interrupt = signal(SignalKind::interrupt())?;
            let mut hup = signal(SignalKind::hangup())?;
            session.publish()?;
            tokio::select! {
                biased;
                _ = term.recv() => Ok(false),
                _ = interrupt.recv() => Ok(false),
                _ = hup.recv() => Ok(false),
                result = session.wait(Duration::from_secs(timeout_seconds(timeout.as_deref()))) => result,
            }.map_err(Into::<Box<dyn std::error::Error>>::into)
        })
    })();
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("AirDrop consent unavailable: {err}");
            ExitCode::FAILURE
        }
    }
}

fn ensure_private(path: &Path, create: bool) -> io::Result<()> {
    if create {
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    let meta = path.symlink_metadata()?;
    if !path.is_absolute()
        || !meta.is_dir()
        || meta.uid() != geteuid().as_raw()
        || meta.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unsafe consent directory",
        ));
    }
    Ok(())
}

fn private_open(path: &Path, write: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(!write)
        .append(write)
        .create(write)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unsafe consent file",
        ));
    }
    Ok(file)
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn stale_answer(name: &str) -> bool {
    let name = name.strip_suffix(".tmp").unwrap_or(name);
    name.strip_prefix("decision-")
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn store(path: &Path, data: &impl serde::Serialize) -> io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    serde_json::to_writer(file.as_file_mut(), data)?;
    file.persist(path).map_err(|err| err.error)?;
    Ok(())
}

fn epoch() -> io::Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_secs())
        .map_err(io::Error::other)
}

struct PromptLock(File);
impl Drop for PromptLock {
    fn drop(&mut self) {
        // A concurrent child can briefly inherit the file description
        // between fork and exec. Release after prompt cleanup instead of
        // waiting for every inherited reference to close.
        while flock(&self.0, FlockOperation::Unlock) == Err(rustix::io::Errno::INTR) {}
    }
}

struct Session {
    _lock: PromptLock,
    root: PathBuf,
    runtime: PathBuf,
    active: PathBuf,
    item: Incoming,
    published: bool,
}

impl Session {
    fn prepare(root: &Path, sender: &str, detail: &str) -> io::Result<Self> {
        ensure_private(root, false)?;
        let runtime = root.join("mochi-airdrop");
        ensure_private(&runtime, true)?;
        let lock = private_open(&runtime.join("hook.lock"), true)?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let lock = PromptLock(lock);
        let active = runtime.join("active");
        ensure_private(&active, true)?;
        // Remove only known protocol files from a crashed request. An
        // unexpected path never grants another request consent.
        for path in ["request.json", "request.tmp", "decision"] {
            remove(&active.join(path))?;
        }
        for path in ["transfer.json", "transfer.tmp"] {
            remove(&runtime.join(path))?;
        }
        for entry in fs::read_dir(&active)? {
            let entry = entry?;
            if entry.file_name().to_str().is_some_and(stale_answer) {
                remove(&entry.path())?;
            }
        }
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(io::Error::other)?;
        let mut id = String::with_capacity(32);
        for byte in bytes {
            let _ = write!(id, "{byte:02x}");
        }
        let item = Incoming {
            id,
            sender: sender.chars().take(80).collect(),
            detail: detail.chars().take(140).collect(),
        };
        Ok(Self {
            _lock: lock,
            root: root.to_owned(),
            runtime,
            active,
            item,
            published: false,
        })
    }

    fn decision(&self) -> PathBuf {
        self.active.join(format!("decision-{}", self.item.id))
    }

    fn note(&self, message: &str) {
        if let (Ok(mut log), Ok(now)) =
            (private_open(&self.runtime.join("hook.log"), true), epoch())
        {
            let _ = writeln!(log, "{now} {message}");
        }
    }

    fn publish(&mut self) -> io::Result<()> {
        store(&self.active.join("request.json"), &self.item)?;
        self.published = true;
        self.note("prompt raised; waiting for an explicit decision");
        Ok(())
    }

    async fn wait(&self, duration: Duration) -> io::Result<bool> {
        self.wait_in(duration, None).await
    }

    async fn wait_in(&self, duration: Duration, destination: Option<&Path>) -> io::Result<bool> {
        let deadline = Instant::now() + duration;
        let decision = self.decision();
        let accept = format!("{} accept", self.item.id);
        let decline = format!("{} decline", self.item.id);
        while Instant::now() < deadline {
            if let Ok(file) = private_open(&decision, false) {
                let mut data = Vec::new();
                if file.take(128).read_to_end(&mut data).is_ok() {
                    // The UI writes exactly this payload, with no trailing
                    // shell tokens. Unknown answers leave the prompt open.
                    if data == accept.as_bytes() {
                        let directory = destination
                            .map(Path::to_owned)
                            .map(Ok)
                            .unwrap_or_else(std::env::current_dir)?;
                        let offset = fs::metadata(self.root.join("airdropd/airdropd.log"))
                            .map_or(0, |m| m.len());
                        store(
                            &self.runtime.join("transfer.json"),
                            &serde_json::json!({
                                "start": epoch()?, "offset": offset, "directory": directory,
                            }),
                        )?;
                        self.note("accepted by the user");
                        return Ok(true);
                    }
                    if data == decline.as_bytes() {
                        self.note("declined by the user");
                        return Ok(false);
                    }
                }
            }
            sleep(
                Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
            )
            .await;
        }
        self.note("declined: nobody answered before timeout");
        Ok(false)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.published {
            let _ = remove(&self.active.join("request.json"));
            let _ = remove(&self.decision());
            let _ = remove(&self.decision().with_extension("tmp"));
            let _ = fs::remove_dir(&self.active);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_an_explicit_exact_id_creates_the_transfer_marker() {
        let root = tempfile::Builder::new()
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .tempdir()
            .unwrap();
        let marker = root.path().join("mochi-airdrop/transfer.json");
        let mut session = Session::prepare(root.path(), "iPhone", "test file").unwrap();
        session.publish().unwrap();
        let inherited = session._lock.0.try_clone().unwrap();
        assert!(Session::prepare(root.path(), "other", "another file").is_err());
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(session.decision())
            .unwrap();
        write!(file, "different-id accept").unwrap();
        assert!(!session.wait(Duration::from_millis(5)).await.unwrap());
        assert!(!marker.exists());
        drop(file);
        remove(&session.decision()).unwrap();
        std::os::unix::fs::symlink(&marker, session.decision()).unwrap();
        assert!(!session.wait(Duration::from_millis(5)).await.unwrap());
        assert!(!marker.exists());
        remove(&session.decision()).unwrap();
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(session.decision())
            .unwrap();
        write!(file, "{} accept", session.item.id).unwrap();
        assert!(session.wait(Duration::from_secs(1)).await.unwrap());
        assert!(marker.is_file());
        let active = session.active.clone();
        drop(session);
        assert!(!active.join("request.json").exists());
        let _next = Session::prepare(root.path(), "next iPhone", "").unwrap();
        assert!(!marker.exists());
        assert!(inherited.metadata().is_ok());
    }

    #[test]
    fn timeout_is_bounded_and_stale_answer_names_are_specific() {
        for bad in [None, Some("0"), Some("31"), Some("-1"), Some("a")] {
            assert_eq!(timeout_seconds(bad), 15);
        }
        assert_eq!(timeout_seconds(Some("20")), 20);
        assert!(stale_answer(
            "decision-0123456789abcdef0123456789abcdef.tmp"
        ));
        assert!(!stale_answer("decision-yes.tmp"));
    }
}
