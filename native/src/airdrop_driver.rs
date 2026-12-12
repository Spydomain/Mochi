//! Keep subprocesses and radio checks off the Wayland event thread. The
//! normal preview has no write access to AirDrop operations, even if the
//! installed app is not running.

use std::{io, path::PathBuf, thread, time::Duration};

use mochi_airdrop::{Discovery, Peer, Status};
use mochi_native::airdrop_panel::{Command, Snapshot};
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with};
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
    time::{Instant, MissedTickBehavior},
};

pub struct Driver {
    tx: Option<mpsc::Sender<Command>>,
    rx: watch::Receiver<Snapshot>,
    preferences: watch::Sender<(String, String)>,
    pause: watch::Sender<bool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Driver {
    pub fn start(control_requested: bool, name: String, directory: String) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (tx, incoming) = mpsc::channel(8);
        let (outgoing, rx) = watch::channel(Snapshot::default());
        let (preferences, settings) = watch::channel((name, directory));
        let (pause, paused) = watch::channel(false);
        let worker = thread::Builder::new()
            .name("mochi-airdrop".to_owned())
            .spawn(move || {
                runtime.block_on(run(incoming, outgoing, control_requested, settings, paused));
            })?;
        Ok(Self {
            tx: Some(tx),
            rx,
            preferences,
            pause,
            worker: Some(worker),
        })
    }

    pub fn updated(&mut self) -> Option<Snapshot> {
        if !self.rx.has_changed().unwrap_or(false) {
            return None;
        }
        Some(self.rx.borrow_and_update().clone())
    }

    pub fn request(&self, command: Command) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|tx| tx.try_send(command).is_ok())
    }

    pub fn update_preferences(&self, name: String, directory: String) {
        self.preferences.send_replace((name, directory));
    }

    pub fn set_paused(&self, paused: bool) {
        self.pause.send_replace(paused);
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn legacy_running() -> bool {
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    else {
        return true; // No safe basis for assuming exclusive control.
    };
    legacy_running_in(&dir)
}

fn legacy_running_in(dir: &std::path::Path) -> bool {
    let Ok(addr) = SocketAddrUnix::new(dir.join("mochi.sock")) else {
        return true;
    };
    let Ok(fd) = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    ) else {
        return true;
    };
    !matches!(
        connect(&fd, &addr),
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::CONNREFUSED)
    )
}

enum Changed {
    Power(Status),
    Finding(Discovery, Option<Vec<Peer>>),
    Sent,
    Answered(String),
}

enum Completed {
    Probe(u64, Result<Status, String>),
    User(u64, Result<Changed, String>),
    Paused,
}

async fn run(
    mut input: mpsc::Receiver<Command>,
    output: watch::Sender<Snapshot>,
    control_requested: bool,
    preferences: watch::Receiver<(String, String)>,
    mut pause: watch::Receiver<bool>,
) {
    let mut state = Snapshot::default();
    let mut tasks: JoinSet<Completed> = JoinSet::new();
    let mut revision = 0u64;
    let mut owns_consent = false;
    let mut paused = *pause.borrow_and_update();
    let mut answered = None::<String>;
    let mut named_once = Vec::new();
    let mut probe_busy = false;
    let mut probe_at = Instant::now();
    let mut control_at = probe_at;
    let mut tick = tokio::time::interval(Duration::from_millis(150));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            update = pause.changed() => {
                if update.is_err() { break; }
                paused = *pause.borrow_and_update();
                if paused {
                    state.incoming = None;
                    // Only a receiver this preview started is eligible. Do
                    // not stop the receiver or an in-progress file upload.
                    if owns_consent && state.control && !legacy_running() {
                        tasks.spawn(async {
                            let _ = mochi_airdrop::discovery_set(false).await;
                            Completed::Paused
                        });
                    }
                } else {
                    probe_at = Instant::now();
                }
            }
            item = input.recv() => {
                let Some(command) = item else { break };
                if paused || *pause.borrow() { continue; }
                if !control_requested || legacy_running() {
                    state.control = false;
                    continue;
                }
                if !state.allows(&command) { continue; }
                revision = revision.wrapping_add(1);
                state.error = None;
                state.command = Some(command.clone());
                let (name, directory) = preferences.borrow().clone();
                let turn = revision;
                tasks.spawn(async move { Completed::User(turn, dispatch(command, name, directory).await) });
            }
            _ = tick.tick() => {
                let now = Instant::now();
                if control_requested && now >= control_at {
                    state.control = !legacy_running();
                    control_at = now + Duration::from_secs(1);
                }
                if !paused && now >= probe_at && !probe_busy && !matches!(state.command, Some(Command::Power(_))) {
                    probe_at = now + Duration::from_secs(3);
                    probe_busy = true;
                    let turn = revision;
                    tasks.spawn(async move { Completed::Probe(turn, mochi_airdrop::status().await) });
                }
                state.discovery = mochi_airdrop::discovery();
                state.peers = if !state.visible() { Vec::new() } else if state.discovery.supported {
                    state.discovery.peers.clone()
                } else {
                    named_once.clone()
                };
                state.incoming = if !paused && state.control && owns_consent && state.visible() {
                    mochi_airdrop::incoming().ok().flatten().filter(|req| answered.as_deref() != Some(&req.id))
                } else { None };
                state.transfer = if state.receiving() { mochi_airdrop::transfer() } else { None };
                state.outbound = if state.receiving() { mochi_airdrop::outbound() } else { None };
            }
            Some(finished) = tasks.join_next(), if !tasks.is_empty() => {
                match finished {
                    Ok(Completed::Probe(turn, result)) => {
                        probe_busy = false;
                        if turn == revision {
                            match result {
                                Ok(status) => {
                                    if !status.receiving { owns_consent = false; named_once.clear(); }
                                    state.status = Some(status);
                                }
                                Err(error) if state.status.is_none() => state.error = Some(error),
                                Err(_) => {}
                            }
                        }
                    }
                    Ok(Completed::User(turn, result)) if turn == revision => {
                        let previous = state.command.take();
                        match result {
                            Ok(Changed::Power(status)) => {
                                owns_consent = status.visible && previous == Some(Command::Power(true));
                                answered = None;
                                named_once.clear();
                                if !status.receiving {
                                    state.peers.clear();
                                    state.incoming = None;
                                    state.transfer = None;
                                    state.outbound = None;
                                }
                                state.status = Some(status);
                            }
                            Ok(Changed::Finding(discovery, rows)) => {
                                state.discovery = discovery;
                                named_once = rows.unwrap_or_default();
                            }
                            Ok(Changed::Answered(id)) => {
                                answered = Some(id);
                                state.incoming = None;
                            }
                            Ok(Changed::Sent) => {}
                            Err(error) => {
                                state.error = Some(error);
                                probe_at = Instant::now();
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        output.send_if_modified(|current| {
            if *current == state {
                return false;
            }
            *current = state.clone();
            true
        });
    }
    tasks.abort_all();
    if state.control && !legacy_running() {
        mochi_airdrop::stop_if_owned().await;
    }
}

async fn dispatch(command: Command, name: String, directory: String) -> Result<Changed, String> {
    match command {
        Command::Power(on) => mochi_airdrop::set(on, &name, &directory)
            .await
            .map(Changed::Power),
        Command::Find(on) => {
            let discovery = mochi_airdrop::discovery_set(on).await?;
            let fallback = if on && !discovery.supported {
                Some(mochi_airdrop::peers(true).await?)
            } else {
                None
            };
            Ok(Changed::Finding(discovery, fallback))
        }
        Command::Send(id) => mochi_airdrop::send(id, &name).await.map(|_| Changed::Sent),
        Command::Consent { id, accept } => {
            mochi_airdrop::decide(id.clone(), accept)?;
            Ok(Changed::Answered(id))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::{fs::DirBuilderExt, net::UnixListener},
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn detects_existing_client_but_not_a_stale_socket() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("mochi-legacy-test-{}-{stamp}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let path = dir.join("mochi.sock");
        let listener = UnixListener::bind(&path).unwrap();
        assert!(legacy_running_in(&dir));
        drop(listener);
        assert!(!legacy_running_in(&dir));
        assert!(
            path.exists(),
            "the preview must not take over the existing socket"
        );
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
