//! Same-user, opt-in Unix relay. This never takes over a running Mochi socket.

use std::{
    fs,
    io::{self, Read, Write},
    os::unix::{
        fs::MetadataExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use mochi_native::agents::{Board, CommandPreview, Decision, Event, Hook, Session};
use rustix::{net::sockopt::socket_peercred, process::getuid};
use serde_json::Value;

use crate::recap_driver;

const MAX_CLIENTS: usize = 16;
const MAX_FRAME: usize = 1 << 20;
const READ_TIME: Duration = Duration::from_millis(500);
const PRESENT_TIME: Duration = Duration::from_millis(750);
const ANSWER_TIME: Duration = Duration::from_secs(90);
const CLICK_GUARD: Duration = Duration::from_millis(600);

struct Client {
    stream: UnixStream,
    data: Vec<u8>,
    deadline: Instant,
}

impl Client {
    fn read_frame(&mut self) -> io::Result<Option<(Hook, Value)>> {
        let mut chunk = [0; 8192];
        for _ in 0..8 {
            let size = self.stream.read(&mut chunk)?;
            if size == 0 || self.data.len() + size > MAX_FRAME {
                return Ok(None);
            }
            if let Some(delimiter) = chunk[..size].iter().position(|b| *b == b'\n') {
                self.data.extend_from_slice(&chunk[..delimiter]);
                return Ok(serde_json::from_slice(&self.data)
                    .ok()
                    .and_then(|value| Hook::from_value(&value).map(|hook| (hook, value))));
            }
            self.data.extend_from_slice(&chunk[..size]);
        }
        Err(io::ErrorKind::WouldBlock.into())
    }
}

pub struct Pending {
    pub token: u64,
    pub preview: CommandPreview,
    presented_at: Option<Instant>,
    session: Session,
    stream: UnixStream,
    deadline: Instant,
}

impl Pending {
    pub fn click_ready(&self, now: Instant) -> bool {
        self.presented_at
            .is_some_and(|shown| now.saturating_duration_since(shown) >= CLICK_GUARD)
            && now < self.deadline
    }
}

pub struct Relay {
    socket: PathBuf,
    identity: (u64, u64),
    listener: UnixListener,
    clients: Vec<Client>,
    pending: Option<Pending>,
    next_token: u64,
}

impl Relay {
    pub fn bind(dir: &Path) -> io::Result<Self> {
        let metadata = fs::symlink_metadata(dir)?;
        if !dir.is_absolute()
            || !metadata.is_dir()
            || metadata.uid() != getuid().as_raw()
            || metadata.mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "relay needs an absolute, private, user-owned directory",
            ));
        }
        let socket = dir.join("mochi.sock");
        let listener = UnixListener::bind(&socket)?;
        let metadata = fs::symlink_metadata(&socket)?;
        let relay = Self {
            socket,
            identity: (metadata.dev(), metadata.ino()),
            listener,
            clients: Vec::new(),
            pending: None,
            next_token: 1,
        };
        relay.listener.set_nonblocking(true)?;
        Ok(relay)
    }

    pub fn pending(&self) -> Option<&Pending> {
        self.pending.as_ref()
    }

    /// Release any held hook and drain queued requests without emitting a
    /// decision. Keeping our socket bound avoids another relay taking over.
    pub fn discard(&mut self) {
        self.pending.take();
        self.clients.clear();
        for _ in 0..MAX_CLIENTS {
            if self.listener.accept().is_err() {
                break;
            }
        }
    }

    pub fn presented(&mut self, token: u64, now: Instant) {
        if let Some(pending) = self
            .pending
            .as_mut()
            .filter(|p| p.token == token && now < p.deadline && p.presented_at.is_none())
        {
            pending.presented_at = Some(now);
            pending.deadline = now + ANSWER_TIME;
        }
    }

    #[cfg(test)]
    pub fn decide(&mut self, token: u64, choice: Decision, now: Instant) -> bool {
        self.decide_with_recap(token, choice, now, None)
    }

    pub fn decide_with_recap(
        &mut self,
        token: u64,
        choice: Decision,
        now: Instant,
        recap: Option<&recap_driver::Driver>,
    ) -> bool {
        if !self
            .pending
            .as_ref()
            .is_some_and(|p| p.token == token && p.click_ready(now))
        {
            return false;
        }
        let mut pending = self.pending.take().expect("matched active decision");
        let response = match choice {
            Decision::Allow => Some(b"allow\n".as_slice()),
            Decision::Deny => Some(b"deny\n".as_slice()),
            Decision::Terminal => None,
        };
        if let Some(response) = response {
            // The relay never executes commands; return a decision to the
            // connected hook. A dead client cannot inherit a later decision.
            if pending.stream.write_all(response).is_ok()
                && let Some(recap) = recap
            {
                recap.decide(
                    pending.session.pill_id(),
                    if choice == Decision::Allow {
                        "allow"
                    } else {
                        "deny"
                    },
                );
            }
        }
        true
    }

    #[cfg(test)]
    pub fn tick(&mut self, board: &mut Board, now: Instant) -> bool {
        self.tick_with_recap(board, now, None)
    }

    pub fn tick_with_recap(
        &mut self,
        board: &mut Board,
        now: Instant,
        recap: Option<&recap_driver::Driver>,
    ) -> bool {
        let mut redraw = board.settle_badges(now);
        if self.pending.as_mut().is_some_and(|p| {
            now >= p.deadline || !matches!(p.stream.read(&mut [0; 1]), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
        }) {
            self.pending.take();
            redraw = true;
        }
        for _ in 0..MAX_CLIENTS {
            let Ok((stream, _)) = self.listener.accept() else {
                break;
            };
            if self.clients.len() < MAX_CLIENTS
                && stream.set_nonblocking(true).is_ok()
                && socket_peercred(&stream).is_ok_and(|cred| cred.uid == getuid())
            {
                self.clients.push(Client {
                    stream,
                    data: Vec::new(),
                    deadline: now + READ_TIME,
                });
            }
        }
        let mut i = 0;
        while i < self.clients.len() {
            if now >= self.clients[i].deadline {
                self.clients.swap_remove(i);
                continue;
            }
            match self.clients[i].read_frame() {
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => i += 1,
                Ok(Some((hook, payload))) => {
                    let client = self.clients.swap_remove(i);
                    if !board.apply(&hook, now) {
                        continue;
                    }
                    if let Some(recap) = recap.filter(|r| r.observes()) {
                        recap.observe(payload);
                    }
                    redraw = true;
                    if matches!(
                        hook.event,
                        Event::Start
                            | Event::Prompt
                            | Event::Stop
                            | Event::Failed
                            | Event::Interrupt
                            | Event::End
                    ) && self
                        .pending
                        .as_ref()
                        .is_some_and(|p| p.session == hook.session)
                    {
                        self.pending.take();
                    }
                    if self.pending.is_none()
                        && let Some(preview) = hook.command
                    {
                        self.pending = Some(Pending {
                            token: self.next_token,
                            preview,
                            presented_at: None,
                            session: hook.session,
                            stream: client.stream,
                            deadline: now + PRESENT_TIME,
                        });
                        self.next_token += 1;
                    }
                }
                _ => {
                    self.clients.swap_remove(i);
                }
            }
        }
        redraw
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.socket).is_ok_and(|m| (m.dev(), m.ino()) == self.identity) {
            let _ = fs::remove_file(&self.socket);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "mochi-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }

        fn request(&self, id: &str) -> UnixStream {
            let mut stream = UnixStream::connect(self.0.join("mochi.sock")).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(250)))
                .unwrap();
            writeln!(
                stream,
                "{}",
                serde_json::json!({
                    "mochi_agent":"codex", "session_id":id, "hook_event_name":"PermissionRequest",
                    "cwd":"/repo", "tool_name":"Bash", "tool_input":{"command":"pwd"}
                })
            )
            .unwrap();
            stream
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir(&self.0);
        }
    }

    #[test]
    fn reply_requires_current_rendered_card_and_an_explicit_decision() {
        let fixture = Fixture::new();
        let mut relay = Relay::bind(&fixture.0).unwrap();
        let mut first = fixture.request("first");
        let mut second = fixture.request("second");
        let now = Instant::now();
        assert!(relay.tick(&mut Board::default(), now));
        let token = relay.pending().unwrap().token;
        assert!(!relay.decide(token, Decision::Allow, now));
        relay.presented(token + 1, now);
        assert!(!relay.decide(token, Decision::Allow, now));
        assert_eq!(second.read(&mut [0; 16]).unwrap(), 0);
        relay.presented(token, now);
        assert!(!relay.decide(token + 1, Decision::Allow, now));
        assert!(!relay.decide(token, Decision::Allow, now));
        assert!(relay.decide(token, Decision::Allow, now + CLICK_GUARD));
        let mut reply = String::new();
        first.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, "allow\n");
    }

    #[test]
    fn discarding_paused_hooks_keeps_the_socket_and_never_answers() {
        let fixture = Fixture::new();
        let mut relay = Relay::bind(&fixture.0).unwrap();
        let mut presented = fixture.request("shown");
        let mut board = Board::default();
        let now = Instant::now();
        assert!(relay.tick(&mut board, now));
        let token = relay.pending().unwrap().token;
        relay.presented(token, now);
        relay.discard();
        assert_eq!(presented.read(&mut [0; 16]).unwrap(), 0);
        assert!(!relay.decide(token, Decision::Allow, now + CLICK_GUARD));
        let mut paused = fixture.request("paused");
        relay.discard();
        assert!(match paused.read(&mut [0; 16]) {
            Ok(0) => true,
            Err(error) => error.kind() == io::ErrorKind::ConnectionReset,
            _ => false,
        });
        assert!(relay.pending().is_none());
        let _new = fixture.request("resumed");
        assert!(relay.tick(&mut board, now));
        assert!(relay.pending().is_some());
    }

    #[test]
    fn an_unshown_card_expires_without_a_decision_and_socket_is_not_stolen() {
        let fixture = Fixture::new();
        let mut relay = Relay::bind(&fixture.0).unwrap();
        assert!(Relay::bind(&fixture.0).is_err());
        let mut stream = fixture.request("first");
        let now = Instant::now();
        let mut board = Board::default();
        relay.tick(&mut board, now);
        let token = relay.pending().unwrap().token;
        let late = now + PRESENT_TIME;
        relay.presented(token, late);
        relay.tick(&mut board, late);
        assert!(relay.pending().is_none());
        assert_eq!(stream.read(&mut [0; 16]).unwrap(), 0);
    }
}
