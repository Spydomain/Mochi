//! MT7922 receiver process. It is selected only by the native radio guard
//! and does not configure the radio, create interfaces, or use sudo.
#![forbid(unsafe_code)]

use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Read},
    net::{Ipv6Addr, SocketAddr, SocketAddrV6},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{
    net::TcpListener,
    signal::unix::{signal, SignalKind},
    task::JoinSet,
    time::{interval, interval_at, sleep, timeout, Instant, MissedTickBehavior},
};

use crate::{
    mdns::{local_awdl, Publisher, Service, MAX_PACKET},
    probe::receiver_identity,
    receive_archive::Integrity,
    receiver::{Receiver, ReceiverConfig},
    Transfer,
};

pub(crate) const PROGRAM: &str = "mochi-airdrop-receiver";
pub(crate) const MANAGED_WAKE: &str = "MOCHI_AIRDROP_MANAGED_WAKE";
const PORT: u16 = 8771;
const STATE_FILE: &str = "mochi-native-receive.json";
const CLIENTS: usize = 24;
const CLOCK_SLACK: u64 = 10;

#[derive(Debug, PartialEq, Eq)]
struct Args {
    name: String,
}

fn cli(args: Vec<OsString>) -> Option<Args> {
    let mut args = args.iter().map(OsString::as_os_str);
    let mut name = None;
    let mut interface = false;
    let mut debug = false;
    while let Some(arg) = args.next() {
        if arg == "receive" && interface && args.next().is_none() {
            return Some(Args {
                name: name.unwrap_or_else(|| "Mochi".to_owned()),
            });
        } else if arg == "-n" && name.is_none() {
            let value = args.next()?.to_str()?;
            if !crate::probe::valid_name(value) {
                return None;
            }
            name = Some(value.to_owned());
        } else if arg == "-d" && !debug {
            debug = true; // accepted for the pinned launcher's invocation
        } else if arg == "-i" && !interface && args.next()? == "awdl0" {
            interface = true;
        } else {
            return None;
        }
    }
    None
}

pub(crate) fn run(args: Vec<OsString>) -> ExitCode {
    let Some(args) = cli(args) else {
        eprintln!("This AirDrop receiver only supports receiving on awdl0.");
        return ExitCode::FAILURE;
    };
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Could not initialize AirDrop's receiver runtime.".to_owned())
        .and_then(|runtime| runtime.block_on(run_awdl(args)));
    if let Err(err) = result {
        eprintln!("{err}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn private_directory(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| {
        meta.is_dir()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o077 == 0
    })
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
}

fn data_dir(kind: &str, default: &str, home: &Path) -> PathBuf {
    std::env::var_os(kind)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(default))
        .join("mochi/airdrop")
}

fn listener(local: SocketAddrV6) -> io::Result<TcpListener> {
    if !local.ip().is_unicast_link_local() || local.scope_id() == 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_only_v6(true)?;
    socket.bind_device(Some(b"awdl0"))?;
    socket.set_reuse_address(true)?;
    let _ = socket.set_recv_buffer_size(4 * 1024 * 1024);
    socket.set_nonblocking(true)?;
    socket.bind(&local.into())?;
    socket.listen(CLIENTS as i32)?;
    TcpListener::from_std(socket.into())
}

fn link_peer(peer: SocketAddr, index: u32, local: Ipv6Addr) -> Option<SocketAddrV6> {
    let SocketAddr::V6(peer) = peer else {
        return None;
    };
    (peer.scope_id() == index && peer.ip().is_unicast_link_local() && *peer.ip() != local)
        .then_some(peer)
}

async fn run_awdl(args: Args) -> Result<(), String> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && private_directory(path))
        .ok_or("AirDrop needs a private runtime directory.")?;
    let session = runtime.join("airdropd");
    if !private_directory(&session) {
        return Err("AirDrop needs a private radio session.".into());
    }
    let id =
        std::env::var("MOCHI_AIRDROP_SERVICE_ID").map_err(|_| "Mochi's AirDrop ID is missing.")?;
    let home = home().ok_or("No local AirDrop identity is available.")?;
    let (tls, record) = receiver_identity(&home)?;
    let destination = std::env::current_dir()
        .and_then(|dir| dir.canonicalize())
        .map_err(|_| "Could not open the AirDrop save folder.")?;
    let receiver = Receiver::new(ReceiverConfig {
        name: args.name,
        validation_record: record,
        incoming: data_dir("XDG_CACHE_HOME", ".cache", &home).join("incoming"),
        recovery: data_dir("XDG_STATE_HOME", ".local/state", &home).join("recovery"),
        destination,
    })
    .map_err(|_| "Could not prepare the AirDrop receiver.")?;
    let (index, own) = local_awdl().map_err(|_| "AirDrop's AWDL interface is not ready.")?;
    let local = *own.first().ok_or("AirDrop's AWDL address is missing.")?;
    let service = Service::new(&id, local, PORT).map_err(|_| "Mochi's AirDrop ID is invalid.")?;
    let mut publisher = Publisher::open(service, index)
        .map_err(|_| "Could not open the scoped AirDrop mDNS socket.")?;
    let mut term =
        signal(SignalKind::terminate()).map_err(|_| "Could not watch AirDrop shutdown.")?;
    let mut interrupt =
        signal(SignalKind::interrupt()).map_err(|_| "Could not watch AirDrop shutdown.")?;
    let listener = listener(SocketAddrV6::new(local, PORT, 0, index))
        .map_err(|_| "Could not bind the AirDrop receiver on awdl0.")?;
    let wake = if std::env::var_os(MANAGED_WAKE).as_deref() == Some(OsStr::new("1")) {
        Some(crate::ble::retain().await?)
    } else {
        None
    };
    timeout(Duration::from_millis(600), publisher.announce(false))
        .await
        .map_err(|_| "The initial AirDrop announcement timed out.")?
        .map_err(|_| "Could not advertise AirDrop on awdl0.")?;
    let mut reporter = Reporter {
        path: session.join(STATE_FILE),
        last: None,
    };
    reporter
        .write(&receiver, wake.as_ref().map(crate::ble::Wake::active))
        .map_err(|_| "Could not report AirDrop's receive state.")?;
    let repeat = std::env::var("OPENDROP_ANNOUNCE_INTERVAL")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|s| (1..=15).contains(s))
        .unwrap_or(2);
    let repeat = Duration::from_secs(repeat);
    let mut announcements = interval_at(Instant::now() + repeat, repeat);
    announcements.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut telemetry = interval(Duration::from_millis(250));
    telemetry.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut clients = JoinSet::new();
    let mut bytes = [0; MAX_PACKET + 1];
    let mut result = Ok(());
    loop {
        tokio::select! {
            biased;
            _ = term.recv() => break,
            _ = interrupt.recv() => break,
            _ = telemetry.tick() => {
                if reporter.write(&receiver, wake.as_ref().map(crate::ble::Wake::active)).is_err() {
                    result = Err("Could not update AirDrop's receive state.".into());
                    break;
                }
            }
            _ = announcements.tick() => {
                // Missed radio windows are expected. Stop if the scoped
                // interface/address is no longer the one we bound.
                if !local_awdl().is_ok_and(|(live, addrs)| live == index && addrs.contains(&local)) {
                    result = Err("The AirDrop AWDL interface ended.".into());
                    break;
                }
                let _ = timeout(Duration::from_millis(200), publisher.announce(false)).await;
            }
            _ = clients.join_next(), if !clients.is_empty() => {}
            incoming = listener.accept() => {
                let Ok((stream, peer)) = incoming else {
                    result = Err("The AirDrop listener closed.".into());
                    break;
                };
                let Some(peer) = link_peer(peer, index, local) else { continue };
                if clients.len() >= CLIENTS { continue; }
                let (receiver, tls, runtime) = (Arc::clone(&receiver), tls.clone(), runtime.clone());
                clients.spawn(async move {
                    if let Ok(Ok(stream)) = timeout(Duration::from_secs(10), tls.accept(stream)).await {
                        let _ = receiver.serve_with_local_consent(stream, peer, &runtime).await;
                    }
                });
            }
            _ = publisher.respond(&mut bytes) => {}
        }
    }
    drop(listener);
    let _ = timeout(Duration::from_millis(250), publisher.announce(true)).await;
    clients.shutdown().await;
    if let Some(wake) = wake {
        wake.stop().await;
    }
    result
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct Receipt {
    pid: u32,
    at: u64,
    phase: String,
    age: Option<u64>,
    wire: u64,
    // Missing on existing receivers. False means the native receiver
    // owns wake but is waiting for BlueZ/power; it never means “use another slot”.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wake: Option<bool>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

struct Reporter {
    path: PathBuf,
    last: Option<Receipt>,
}
impl Reporter {
    fn write(&mut self, receiver: &Receiver, wake: Option<bool>) -> io::Result<()> {
        let status = receiver.status();
        let waiting = receiver.waiting_age();
        let phase = if status.receiving {
            if status.counters.verifying {
                "verifying"
            } else {
                "receiving"
            }
        } else if let Some(result) = status.finished {
            if result == Integrity::Complete {
                "complete"
            } else {
                "failed"
            }
        } else if waiting.is_some() {
            "waiting"
        } else {
            "idle"
        };
        let receipt = Receipt {
            pid: std::process::id(),
            at: now(),
            phase: phase.into(),
            age: waiting.map(|age| age.as_secs()),
            wire: status.counters.wire_bytes,
            wake,
        };
        if self.last.as_ref() == Some(&receipt) {
            return Ok(());
        }
        let mut staged =
            tempfile::NamedTempFile::new_in(self.path.parent().expect("private state parent"))?;
        serde_json::to_writer(&mut staged, &receipt)?;
        staged.persist(&self.path).map_err(|err| err.error)?;
        self.last = Some(receipt);
        Ok(())
    }
}
impl Drop for Reporter {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// An unrelated port-8771 listener or a process with the same basename
/// isn't Mochi. The guard creates this executable in a private runtime
/// directory; the kernel's executable inode must still match it.
pub(crate) fn is_worker(process: &Path, runtime: &Path, args: &[&[u8]]) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Some(program) = args.first().map(|p| Path::new(OsStr::from_bytes(p))) else {
        return false;
    };
    if program.file_name() != Some(OsStr::new(PROGRAM)) {
        return false;
    }
    let Some(parent) = program.parent() else {
        return false;
    };
    if parent.parent() != Some(runtime)
        || !parent
            .file_name()
            .is_some_and(|p| p.as_encoded_bytes().starts_with(b"mochi-radio-"))
        || !private_directory(runtime)
        || !private_directory(parent)
    {
        return false;
    }
    let argv = args
        .iter()
        .skip(1)
        .filter(|arg| !arg.is_empty())
        .map(|arg| OsStr::from_bytes(arg).to_owned())
        .collect();
    if cli(argv).is_none() {
        return false;
    }
    let (Ok(alias), Ok(executable)) = (program.symlink_metadata(), process.join("exe").metadata())
    else {
        return false;
    };
    alias.is_file()
        && alias.uid() == rustix::process::geteuid().as_raw()
        && alias.mode() & 0o777 == 0o500
        && (alias.ino(), alias.dev()) == (executable.ino(), executable.dev())
}

fn receipt(runtime: &Path, proc_root: &Path) -> Option<Receipt> {
    if !private_directory(runtime) {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(runtime.join(STATE_FILE))
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.mode() & 0o077 != 0
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(2049).read_to_end(&mut bytes).ok()?;
    if bytes.len() > 2048 {
        return None;
    }
    let item: Receipt = serde_json::from_slice(&bytes).ok()?;
    if now().abs_diff(item.at) > CLOCK_SLACK || item.wire > 1_000_000_000_000 {
        return None;
    }
    let process = proc_root.join(item.pid.to_string());
    if process.metadata().ok()?.uid() != rustix::process::geteuid().as_raw() {
        return None;
    }
    let mut command = Vec::new();
    File::open(process.join("cmdline"))
        .ok()?
        .take(4097)
        .read_to_end(&mut command)
        .ok()?;
    if command.len() > 4096
        || !is_worker(
            &process,
            runtime,
            &command.split(|b| *b == 0).collect::<Vec<_>>(),
        )
    {
        return None;
    }
    Some(item)
}

pub(crate) enum Progress {
    Idle,
    Waiting(u64),
    Transfer(Transfer),
}

pub(crate) fn ready(runtime: &Path, pid: u32) -> bool {
    receipt(runtime, Path::new("/proc")).is_some_and(|item| item.pid == pid)
}

async fn wait_for_receiver_wake(
    mut read: impl FnMut() -> Option<(u32, bool)>,
    limit: Duration,
) -> Result<bool, String> {
    let Some((pid, active)) = read() else {
        return Ok(false);
    };
    if active {
        return Ok(true);
    }
    timeout(limit, async {
        loop {
            sleep(Duration::from_millis(100)).await;
            match read() {
                Some((same, true)) if same == pid => return Ok(true),
                Some((same, false)) if same == pid => {}
                // Once the receiver took responsibility for the slot, a
                // stale/replaced receipt must not start another advertiser.
                _ => return Err("The AirDrop receiver stopped while waking Bluetooth.".into()),
            }
        }
    })
    .await
    .unwrap_or_else(|_| Err(crate::ble::UNAVAILABLE.into()))
}

pub(crate) async fn shared_wake(runtime: &Path) -> Result<bool, String> {
    wait_for_receiver_wake(
        || {
            receipt(runtime, Path::new("/proc"))
                .and_then(|item| item.wake.map(|active| (item.pid, active)))
        },
        crate::ble::START_LIMIT,
    )
    .await
}

pub(crate) fn progress(runtime: &Path) -> Option<Progress> {
    let item = receipt(runtime, Path::new("/proc"))?;
    match item.phase.as_str() {
        "idle" => Some(Progress::Idle),
        "waiting" => Some(Progress::Waiting(item.age?)),
        "receiving" | "verifying" | "complete" | "failed" => Some(Progress::Transfer(Transfer {
            state: item.phase,
            received_bytes: Some(item.wire),
            total_bytes: None,
            wire_bytes: Some(item.wire),
            bytes_per_second: None,
            message: None,
        })),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    fn args(input: &[&str]) -> Vec<OsString> {
        input.iter().map(OsString::from).collect()
    }

    #[test]
    fn only_the_pinned_receive_command_can_use_the_native_entry_point() {
        assert_eq!(
            cli(args(&["-n", "My Mochi", "-d", "-i", "awdl0", "receive"])),
            Some(Args {
                name: "My Mochi".into()
            }),
        );
        assert_eq!(
            cli(args(&["-i", "awdl0", "receive"])),
            Some(Args {
                name: "Mochi".into()
            })
        );
        for rejected in [
            &["-i", "lo", "receive"][..],
            &["-i", "awdl0", "find"][..],
            &["-i", "awdl0", "receive", "more"][..],
            &["-n", "bad\nname", "-i", "awdl0", "receive"][..],
            &["-d", "-d", "-i", "awdl0", "receive"][..],
        ] {
            assert!(cli(args(rejected)).is_none());
        }
    }

    #[test]
    fn a_non_awdl_peer_cannot_reach_the_receiver() {
        let own = "fe80::abcd".parse().unwrap();
        assert!(link_peer("[fe80::3%10]:49888".parse().unwrap(), 10, own).is_some());
        for off_link in [
            "[fe80::3%9]:49888",
            "[fe80::abcd%10]:49888",
            "[::1]:49888",
            "127.0.0.1:49888",
            "[fd00::abcd%10]:49888",
            "[fe80::3]:49888",
        ] {
            assert!(link_peer(off_link.parse().unwrap(), 10, own).is_none());
        }
    }

    #[tokio::test]
    async fn operations_borrow_only_the_same_live_receiver_wake_owner() {
        use std::collections::VecDeque;

        let verify = |steps: &[Option<(u32, bool)>], limit| {
            let mut pending = VecDeque::from(steps.to_vec());
            wait_for_receiver_wake(move || pending.pop_front().flatten(), limit)
        };
        let limit = Duration::from_secs(1);
        assert_eq!(verify(&[None], limit).await, Ok(false)); // legacy receiver
        assert_eq!(verify(&[Some((42, true))], limit).await, Ok(true));
        assert_eq!(
            verify(&[Some((42, false)), Some((42, true))], limit).await,
            Ok(true),
        );
        for lost in [None, Some((77, true))] {
            assert!(verify(&[Some((42, false)), lost], limit).await.is_err());
        }
        assert_eq!(
            verify(&[Some((42, false))], Duration::from_millis(5)).await,
            Err(crate::ble::UNAVAILABLE.into())
        );
    }

    #[test]
    fn ui_only_accepts_fresh_private_status_from_the_guard_owned_receiver() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = temp.path().join("airdropd");
        let shim_dir = runtime.join("mochi-radio-test");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&shim_dir)
            .unwrap();
        let proc_root = temp.path().join("proc");
        let process = proc_root.join("42");
        fs::create_dir_all(&process).unwrap();
        let alias = shim_dir.join(PROGRAM);
        fs::write(&alias, b"mock executable").unwrap();
        fs::set_permissions(&alias, fs::Permissions::from_mode(0o500)).unwrap();
        fs::hard_link(&alias, process.join("exe")).unwrap();
        let mut argv = alias.as_os_str().as_encoded_bytes().to_vec();
        argv.extend_from_slice(b"\0-n\0Mochi\0-d\0-i\0awdl0\0receive\0");
        fs::write(process.join("cmdline"), argv).unwrap();
        let mut item = Receipt {
            pid: 42,
            at: now(),
            phase: "receiving".into(),
            age: None,
            wire: 125,
            wake: Some(true),
        };
        let save = |item: &Receipt| {
            let mut tmp = tempfile::NamedTempFile::new_in(&runtime).unwrap();
            serde_json::to_writer(&mut tmp, item).unwrap();
            tmp.persist(runtime.join(STATE_FILE)).unwrap();
        };
        save(&item);
        let current = receipt(&runtime, &proc_root).unwrap();
        assert_eq!(current.wire, 125);
        assert_eq!(current.wake, Some(true));
        item.wake = None;
        save(&item);
        assert_eq!(receipt(&runtime, &proc_root).unwrap().wake, None);
        item.at -= CLOCK_SLACK + 1;
        save(&item);
        assert!(receipt(&runtime, &proc_root).is_none());
        item.at = now();
        save(&item);
        fs::set_permissions(runtime.join(STATE_FILE), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(receipt(&runtime, &proc_root).is_none());
        save(&item);
        fs::remove_file(process.join("exe")).unwrap();
        fs::write(process.join("exe"), b"unrelated binary, same argv").unwrap();
        assert!(receipt(&runtime, &proc_root).is_none());
    }
}
