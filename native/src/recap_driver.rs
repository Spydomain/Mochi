//! Keeps history I/O and diff aggregation off the Wayland event loop.

use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
};

use mochi_recap::{
    HistoryView, Prefs, Recap, now, read_view,
    summary::{self, Summary},
};
use rustix::{
    fs::{FlockOperation, OFlags, flock},
    process::geteuid,
};
use serde_json::Value;

pub enum ResultView {
    Manual(Option<Summary>),
    Candidate(String, Summary),
}

enum Input {
    Event(Value),
    Decision(String, &'static str),
    Check,
    Open,
    Shown(String),
    Discard,
}

struct Paths {
    installed: PathBuf,
    own: PathBuf,
}

impl Paths {
    fn under(base: &Path) -> Self {
        Self {
            installed: base.join("mochi/recap.json"),
            own: base.join("mochi-native/recap.json"),
        }
    }

    fn for_user() -> Option<Self> {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME").map(|dir| PathBuf::from(dir).join(".local/share"))
            })?;
        Some(Self::under(&base))
    }

    fn recorder(&self) -> io::Result<Recorder> {
        let dir = self.own.parent().expect("recap directory");
        ensure_directory(dir)?;
        let lock = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
            .open(dir.join("recap.lock"))?;
        let meta = lock.metadata()?;
        if !meta.is_file() || !private(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe recap lock",
            ));
        }
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let inherited = read_view(&self.installed, i64::MAX)
            .map(|view| view.prefs)
            .unwrap_or_default();
        Ok(Recorder {
            _lock: lock,
            store: Recap::open(self.own.clone(), now(), ensure_directory, inherited),
        })
    }

    fn combined(&self, start: i64, store: Option<&Recap>) -> HistoryView {
        let old = read_view(&self.installed, start).unwrap_or_else(|_| empty());
        let own = store
            .map(|recap| recap.view(start))
            .or_else(|| read_view(&self.own, start).ok());
        let Some(mut own) = own else {
            return old;
        };
        // Don't count an imported copy twice. Distinct sessions in either
        // history are not collapsed into one.
        let new_turns = own.turns.iter().cloned().collect::<HashSet<_>>();
        let new_decisions = own.decisions.iter().cloned().collect::<HashSet<_>>();
        own.turns.extend(
            old.turns
                .into_iter()
                .filter(|turn| !new_turns.contains(turn)),
        );
        own.decisions.extend(
            old.decisions
                .into_iter()
                .filter(|d| !new_decisions.contains(d)),
        );
        own
    }
}

fn empty() -> HistoryView {
    HistoryView {
        turns: Vec::new(),
        decisions: Vec::new(),
        prefs: Prefs::default(),
    }
}

fn private(meta: &fs::Metadata) -> bool {
    meta.uid() == geteuid().as_raw() && meta.mode() & 0o077 == 0
}

fn ensure_directory(dir: &Path) -> io::Result<()> {
    if !dir.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    fs::create_dir_all(dir.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let m = dir.symlink_metadata()?;
    if m.is_dir() && private(&m) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe native recap directory",
        ))
    }
}

struct Recorder {
    _lock: File,
    store: Recap,
}

pub struct Driver {
    input: Option<mpsc::SyncSender<Input>>,
    output: mpsc::Receiver<ResultView>,
    worker: Option<thread::JoinHandle<()>>,
    record: bool,
}

impl Driver {
    pub fn start(record: bool) -> io::Result<Self> {
        Self::at(Paths::for_user().ok_or(io::ErrorKind::NotFound)?, record)
    }

    fn at(paths: Paths, record: bool) -> io::Result<Self> {
        let recorder = if record {
            Some(paths.recorder()?)
        } else {
            None
        };
        let (input, requests) = mpsc::sync_channel(32);
        let (replies, output) = mpsc::sync_channel(4);
        let worker = thread::Builder::new()
            .name("mochi-native-recap".into())
            .spawn(move || run(paths, recorder, requests, replies))?;
        Ok(Self {
            input: Some(input),
            output,
            worker: Some(worker),
            record,
        })
    }

    fn send(&self, message: Input) {
        if let Some(input) = &self.input {
            let _ = input.try_send(message);
        }
    }

    pub fn observes(&self) -> bool {
        self.record
    }
    pub fn observe(&self, event: Value) {
        if self.record {
            self.send(Input::Event(event));
        }
    }
    pub fn decide(&self, pill: String, decision: &'static str) {
        if self.record {
            self.send(Input::Decision(pill, decision));
        }
    }
    pub fn open(&self) {
        self.send(Input::Open);
    }
    pub fn check(&self) {
        if self.record {
            self.send(Input::Check);
        }
    }
    pub fn shown(&self, key: String) {
        self.send(Input::Shown(key));
    }
    pub fn discard(&self) {
        if self.record {
            self.send(Input::Discard);
        }
    }
    pub fn next(&self) -> Option<ResultView> {
        self.output.try_recv().ok()
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.input.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run(
    paths: Paths,
    mut recorder: Option<Recorder>,
    input: mpsc::Receiver<Input>,
    output: mpsc::SyncSender<ResultView>,
) {
    while let Ok(request) = input.recv() {
        let mut store = recorder.as_mut().map(|r| &mut r.store);
        let (open, check) = match request {
            Input::Open => (true, false),
            Input::Check => (false, true),
            Input::Shown(week) => {
                if let Some(store) = store {
                    store.mark_shown(&week);
                }
                continue;
            }
            Input::Discard => {
                if let Some(store) = store {
                    store.discard_drafts();
                }
                continue;
            }
            Input::Event(event) => {
                let Some(ref mut store) = store else { continue };
                store.observe(&event, now());
                (
                    false,
                    matches!(
                        event["hook_event_name"].as_str(),
                        Some("SessionStart" | "UserPromptSubmit")
                    ),
                )
            }
            Input::Decision(pill, word) => {
                if let Some(store) = store {
                    store.record_agent_decision(&pill, word, now());
                }
                continue;
            }
        };
        let auto = if check {
            store
                .as_ref()
                .filter(|r| r.prefs().enabled)
                .and_then(|r| summary::auto_show_local_week(&r.prefs().last_shown_week))
        } else {
            None
        };
        if open || auto.is_some() {
            let view = summary::previous_local_week().and_then(|week| {
                let history = paths.combined(week.start_seconds(), store.as_deref());
                summary::summarize_local(&history, week)
            });
            if open {
                let _ = output.try_send(ResultView::Manual(view));
            } else if let (Some(key), Some(view)) = (auto, view) {
                let _ = output.try_send(ResultView::Candidate(key, view));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn history_is_opt_in_and_records_only_redacted_counts() {
        let root = tempfile::tempdir().unwrap();
        let paths = || Paths::under(root.path());
        let legacy = paths().installed;
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        let legacy_contents = br#"{"schemaVersion":1,"prefs":{"enabled":true}}"#;
        fs::write(&legacy, legacy_contents).unwrap();
        let events = |recap: &Driver| {
            for event in [
                json!({"hook_event_name":"UserPromptSubmit","session_id":"a","cwd":"/private/project","prompt":"private query"}),
                json!({"hook_event_name":"PreToolUse","session_id":"a","tool_name":"Bash","tool_input":{"command":"private argument"}}),
                json!({"hook_event_name":"Stop","session_id":"a"}),
            ] {
                recap.observe(event);
            }
        };
        let reader = Driver::at(paths(), false).unwrap();
        events(&reader);
        drop(reader);
        assert!(!paths().own.exists());

        let writer = Driver::at(paths(), true).unwrap();
        assert!(Driver::at(paths(), true).is_err());
        events(&writer);
        writer.decide("integration_claude".into(), "deny");
        drop(writer);
        assert_eq!(fs::read(&legacy).unwrap(), legacy_contents);
        let own = fs::read_to_string(paths().own).unwrap();
        for secret in [
            "private query",
            "private argument",
            "/private/",
            "session_id",
        ] {
            assert!(!own.contains(secret));
        }
        let recorded = read_view(&paths().own, 0).unwrap();
        assert_eq!(recorded.turns.len(), 1);
        assert_eq!(recorded.turns[0].commands_run, 1);
        assert_eq!(recorded.turns[0].project, "project");
        assert_eq!(recorded.decisions[0].decision, "deny");
    }
}
