// Weekly recap history — port of RecapStore.swift.
//
// Every hook event the relay forwards also passes through here. A "turn" runs
// from a prompt (or the first tool call) to Stop, and only its counts and two
// names are kept: the agent's pill ID and the project folder's last path
// component. Never a command, a file path, file contents or a prompt.
//
// The history lives in recap.json under platform::local_dir()
// (%LOCALAPPDATA%\Mochi on Windows, ~/.local/share/mochi on Linux), keeps a
// 12-week rolling window and a hard cap on its length, and is written whole to
// a temporary file then renamed over the old one, so a crash never leaves half
// a file. Nothing in it ever leaves the machine.
//
// The shared recorder and calendar-based summary are independent of the
// window system and can be used by either client.
#![forbid(unsafe_code)]

pub mod summary;

use std::collections::{HashMap, HashSet};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 12 weeks, like the Mac.
pub const WINDOW_SECS: i64 = 12 * 7 * 86_400;
/// A turn with no event for two hours is closed at its last event (agent
/// crashed, or never sent Stop) — RecapStore.pruneStale.
const STALE_SECS: i64 = 2 * 3600;
/// Hard caps, whatever the window holds: about 2 MB of JSON at most.
const MAX_TURNS: usize = 10_000;
const MAX_DECISIONS: usize = 10_000;
const MAX_DRAFTS: usize = 256;
const MAX_REQUESTS: usize = 64;
const MAX_NAME_CHARS: usize = 64;
/// A recap.json larger than this was not written by us: set it aside.
const MAX_FILE_BYTES: u64 = 16 << 20;

/// Same limits as DiffEngine.swift: beyond them, lines are counted, not diffed.
const DIFF_MAX_BYTES: usize = 200 * 1024;
const DIFF_MAX_LINES: usize = 4000;
const DIFF_MAX_CELLS: usize = 1_000_000;

/// Tool names that run a shell command, across the agents the relay serves.
const COMMAND_TOOLS: &[&str] = &[
    "Bash",
    "PowerShell",
    "Execute",
    "mcp__ide__executeCode",
    "run_shell_command",
    "shell",
    "local_shell",
    "exec_command",
    // Antigravity, and Copilot CLI's toolName, after the relay's normaliser.
    "run_command",
    "bash",
];

// ── Persisted model ───────────────────────────────────────────────────────────

/// One finished turn. Times are Unix seconds.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Turn {
    pub agent: String,
    pub project: String,
    pub start: i64,
    pub end: i64,
    pub files_changed: u32,
    pub lines_added: u32,
    pub lines_removed: u32,
    pub commands_run: u32,
    pub questions: u32,
}

/// A click on Allow or Deny in the island.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Decision {
    pub agent: String,
    pub date: i64,
    /// "allow" or "deny".
    pub decision: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Prefs {
    /// "Keep a history of my coding sessions" — on by default, like the Mac.
    pub enabled: bool,
    /// Leave the project name out of the shared image.
    pub hide_projects: bool,
    /// Monday (YYYY-MM-DD) of the week the recap was last shown on its own.
    pub last_shown_week: String,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            enabled: true,
            hide_projects: false,
            last_shown_week: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct History {
    schema_version: u32,
    turns: Vec<Turn>,
    decisions: Vec<Decision>,
    prefs: Prefs,
}

impl Default for History {
    fn default() -> Self {
        Self {
            schema_version: 1,
            turns: Vec::new(),
            decisions: Vec::new(),
            prefs: Prefs::default(),
        }
    }
}

/// What the island reads: the part of the history it asked for.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryView {
    pub turns: Vec<Turn>,
    pub decisions: Vec<Decision>,
    pub prefs: Prefs,
}

/// A turn in progress, in memory only. The paths are only there to count
/// distinct files and are never written anywhere.
#[derive(Debug)]
struct Draft {
    agent: String,
    project: String,
    start: i64,
    last_event: i64,
    paths: HashSet<String>,
    lines_added: u32,
    lines_removed: u32,
    commands_run: u32,
    questions: u32,
}

impl Draft {
    fn into_turn(self, end: i64) -> Turn {
        Turn {
            agent: self.agent,
            project: self.project,
            start: self.start,
            end: end.max(self.start),
            files_changed: self.paths.len().min(u32::MAX as usize) as u32,
            lines_added: self.lines_added,
            lines_removed: self.lines_removed,
            commands_run: self.commands_run,
            questions: self.questions,
        }
    }
}

// ── Store ─────────────────────────────────────────────────────────────────────

pub struct Recap {
    path: PathBuf,
    ensure_dir: fn(&Path) -> io::Result<()>,
    history: History,
    drafts: HashMap<String, Draft>,
    /// Permission request ID → agent, until the island answers it.
    requests: HashMap<String, String>,
}

impl Recap {
    /// Reads `path`. A file that cannot be used is renamed aside, never lost.
    #[cfg(test)]
    fn load(path: PathBuf, now: i64) -> Self {
        Self::open(
            path,
            now,
            |dir| std::fs::create_dir_all(dir),
            Prefs::default(),
        )
    }

    pub fn open(
        path: PathBuf,
        now: i64,
        ensure_dir: fn(&Path) -> io::Result<()>,
        initial: Prefs,
    ) -> Self {
        let history = if path
            .symlink_metadata()
            .is_err_and(|e| e.kind() == ErrorKind::NotFound)
        {
            History {
                prefs: initial,
                ..History::default()
            }
        } else {
            read_history(&path)
        };
        let mut recap = Self {
            path,
            ensure_dir,
            history,
            drafts: HashMap::new(),
            requests: HashMap::new(),
        };
        recap.prune(now);
        recap
    }

    /// One hook event, as the relay delivered it.
    pub fn observe(&mut self, payload: &Value, now: i64) {
        if !self.history.prefs.enabled {
            return;
        }
        self.close_stale(now);
        let event = text(payload, "hook_event_name");
        let agent = agent_id(payload);
        let key = session_key(payload, &agent);

        match event {
            "UserPromptSubmit" => {
                self.draft(&key, &agent, payload, now);
            }
            "PreToolUse" => {
                let tool = text(payload, "tool_name");
                let draft = self.draft(&key, &agent, payload, now);
                if COMMAND_TOOLS.contains(&tool) {
                    draft.commands_run = draft.commands_run.saturating_add(1);
                }
                if tool == "AskUserQuestion" {
                    draft.questions = draft.questions.saturating_add(1);
                }
            }
            "PostToolUse" => {
                let tool = text(payload, "tool_name");
                let input = payload.get("tool_input").unwrap_or(&Value::Null);
                let change = file_change(tool, input);
                let draft = self.draft(&key, &agent, payload, now);
                if let Some((path, added, removed)) = change {
                    draft.paths.insert(path);
                    draft.lines_added = draft.lines_added.saturating_add(added);
                    draft.lines_removed = draft.lines_removed.saturating_add(removed);
                }
            }
            // Unlike the Mac, SessionEnd closes the turn instead of dropping it:
            // a session quit mid-turn still worked.
            "Stop" | "StopFailure" | "Interrupt" | "SessionEnd" => {
                if let Some(draft) = self.drafts.remove(&key) {
                    self.history.turns.push(draft.into_turn(now));
                    self.prune(now);
                    self.save();
                }
            }
            _ => {}
        }
    }

    /// The draft for `key`, created on the first event of a turn.
    fn draft(&mut self, key: &str, agent: &str, payload: &Value, now: i64) -> &mut Draft {
        if !self.drafts.contains_key(key) && self.drafts.len() >= MAX_DRAFTS {
            self.close_oldest_draft();
        }
        let draft = self.drafts.entry(key.to_string()).or_insert_with(|| Draft {
            agent: agent.to_string(),
            project: project_name(text(payload, "cwd")),
            start: now,
            last_event: now,
            paths: HashSet::new(),
            lines_added: 0,
            lines_removed: 0,
            commands_run: 0,
            questions: 0,
        });
        draft.last_event = now;
        draft
    }

    fn close_oldest_draft(&mut self) {
        let Some(key) = self
            .drafts
            .iter()
            .min_by_key(|(_, d)| d.last_event)
            .map(|(k, _)| k.clone())
        else {
            return;
        };
        if let Some(draft) = self.drafts.remove(&key) {
            let end = draft.last_event;
            self.history.turns.push(draft.into_turn(end));
        }
    }

    /// RecapStore.pruneStale: turns silent for two hours count up to their
    /// last event instead of being lost.
    fn close_stale(&mut self, now: i64) {
        let stale: Vec<String> = self
            .drafts
            .iter()
            .filter(|(_, d)| d.last_event < now - STALE_SECS)
            .map(|(k, _)| k.clone())
            .collect();
        if stale.is_empty() {
            return;
        }
        for key in stale {
            if let Some(draft) = self.drafts.remove(&key) {
                let end = draft.last_event;
                self.history.turns.push(draft.into_turn(end));
            }
        }
        self.prune(now);
        self.save();
    }

    /// A permission request reached the island: remember whose it is.
    pub fn note_request(&mut self, request_id: &str, payload: &Value) {
        if self.requests.len() >= MAX_REQUESTS {
            self.requests.clear();
        }
        self.requests
            .insert(request_id.to_string(), agent_id(payload));
    }

    /// The request was handed back to the terminal: nothing to record.
    pub fn forget_request(&mut self, request_id: &str) {
        self.requests.remove(request_id);
    }

    /// A click on Allow or Deny.
    pub fn record_decision(&mut self, request_id: &str, decision: &str, now: i64) {
        let agent = self
            .requests
            .remove(request_id)
            .unwrap_or_else(|| "integration_claude".to_string());
        self.record_agent_decision(&agent, decision, now);
    }

    pub fn record_agent_decision(&mut self, agent: &str, decision: &str, now: i64) {
        if !self.history.prefs.enabled {
            return;
        }
        let word = match decision {
            "allow" | "always" => "allow",
            "deny" => "deny",
            _ => return,
        };
        self.history.decisions.push(Decision {
            agent: clean_name(agent),
            date: now,
            decision: word.to_string(),
        });
        self.prune(now);
        self.save();
    }

    /// Everything from `since` on (Unix seconds).
    pub fn view(&self, since: i64) -> HistoryView {
        HistoryView {
            turns: self
                .history
                .turns
                .iter()
                .filter(|t| t.start >= since)
                .cloned()
                .collect(),
            decisions: self
                .history
                .decisions
                .iter()
                .filter(|d| d.date >= since)
                .cloned()
                .collect(),
            prefs: self.history.prefs.clone(),
        }
    }

    pub fn prefs(&self) -> &Prefs {
        &self.history.prefs
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.history.prefs.enabled = enabled;
        if !enabled {
            self.drafts.clear();
            self.requests.clear();
        }
        self.save();
    }

    pub fn set_hide_projects(&mut self, hide: bool) {
        self.history.prefs.hide_projects = hide;
        self.save();
    }

    /// `week` is the Monday the recap was shown for, as YYYY-MM-DD.
    pub fn mark_shown(&mut self, week: &str) {
        if !is_week_key(week) {
            return;
        }
        self.history.prefs.last_shown_week = week.to_string();
        self.save();
    }

    /// Settings → General → Clear history. The preferences stay.
    pub fn clear(&mut self) {
        self.history.turns.clear();
        self.history.decisions.clear();
        self.drafts.clear();
        self.save();
    }

    /// Pause drops in-progress tracking without inventing a completion.
    pub fn discard_drafts(&mut self) {
        self.drafts.clear();
        self.requests.clear();
    }

    /// 12-week window, then the hard caps (oldest first out).
    fn prune(&mut self, now: i64) {
        let cutoff = now - WINDOW_SECS;
        self.history.turns.retain(|t| t.start >= cutoff);
        self.history.decisions.retain(|d| d.date >= cutoff);
        if self.history.turns.len() > MAX_TURNS {
            self.history.turns.sort_by_key(|t| t.start);
            let excess = self.history.turns.len() - MAX_TURNS;
            self.history.turns.drain(..excess);
        }
        if self.history.decisions.len() > MAX_DECISIONS {
            self.history.decisions.sort_by_key(|d| d.date);
            let excess = self.history.decisions.len() - MAX_DECISIONS;
            self.history.decisions.drain(..excess);
        }
    }

    fn save(&self) {
        if let Err(err) = write_history(&self.path, &self.history, self.ensure_dir) {
            note(format!("could not save the weekly recap history: {err}"));
        }
    }
}

// ── Reading and writing recap.json ────────────────────────────────────────────

fn bounded_history(path: &Path) -> io::Result<History> {
    let meta = path.symlink_metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "history must be a regular file",
        ));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "history is too large",
        ));
    }
    serde_json::from_slice(&bytes).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))
}

/// Reads an installed client's history without renaming or writing to it.
pub fn read_view(path: &Path, since: i64) -> io::Result<HistoryView> {
    let mut history = bounded_history(path)?;
    history.turns.retain(|row| row.start >= since);
    history.decisions.retain(|row| row.date >= since);
    Ok(HistoryView {
        turns: history.turns,
        decisions: history.decisions,
        prefs: history.prefs,
    })
}

fn read_history(path: &Path) -> History {
    match bounded_history(path) {
        Ok(history) => return history,
        Err(err) if err.kind() == ErrorKind::NotFound => return History::default(),
        Err(err) if err.kind() != ErrorKind::InvalidData => {
            note(format!("can't read {}: {err}", path.display()));
            return History::default();
        }
        Err(_) => {}
    }
    // Keep the file as recap.json.corrupt-YYYYMMDD-HHMMSS, like the Mac.
    let t = chrono::Local::now();
    let aside = path.with_extension(format!(
        "json.corrupt-{}-{}",
        t.format("%Y%m%d-%H%M%S%.6f"),
        std::process::id()
    ));
    match std::fs::rename(path, &aside) {
        Ok(()) => note(format!(
            "{} was not usable — kept as {}",
            path.display(),
            aside.display()
        )),
        Err(err) => note(format!(
            "{} was not usable and could not be set aside: {err}",
            path.display()
        )),
    }
    History::default()
}

/// Whole file to a temporary sibling, flushed, then renamed over the old one.
fn write_history(
    path: &Path,
    history: &History,
    ensure_dir: fn(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    ensure_dir(dir)?;
    if path.symlink_metadata().is_ok_and(|m| !m.is_file()) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "history must be a regular file",
        ));
    }
    let bytes =
        serde_json::to_vec(history).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

static LOGGER: OnceLock<fn(String)> = OnceLock::new();

pub fn set_logger(logger: fn(String)) {
    let _ = LOGGER.set(logger);
}

fn note(message: String) {
    if let Some(logger) = LOGGER.get() {
        logger(message);
    } else {
        eprintln!("{message}");
    }
}

// ── Reading a hook payload ────────────────────────────────────────────────────

fn text<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Same routing as hooks.ts, so a turn counts for the pill it showed on: a
/// valid `mochi_agent` → `agent_<name>` (every agent the relay normalises,
/// Claude Desktop included); otherwise Claude Code's own pill — Cursor's when
/// it runs in Cursor's terminal, VS Code's else. "claude" is reserved.
fn agent_id(payload: &Value) -> String {
    let raw = text(payload, "mochi_agent");
    let valid = !raw.is_empty()
        && raw.len() <= 24
        && raw != "claude"
        && raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if valid {
        format!("agent_{raw}")
    } else if text(payload, "term_editor") == "cursor" {
        "agent_cursor".to_string()
    } else {
        "integration_claude".to_string()
    }
}

/// Concurrent sessions are tracked apart; one without an ID is keyed by its
/// agent and folder, as HookServer.swift does.
fn session_key(payload: &Value, agent: &str) -> String {
    let id = text(payload, "session_id");
    if id.is_empty() || id == "unknown" {
        format!("{agent}+{}", text(payload, "cwd"))
    } else {
        format!("{agent}+{id}")
    }
}

/// The working folder's last component — the only part of a path ever kept.
fn project_name(cwd: &str) -> String {
    let trimmed = cwd.trim_end_matches(['/', '\\']);
    let last = trimmed.rsplit(['/', '\\']).next().unwrap_or_default();
    clean_name(last)
}

fn clean_name(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME_CHARS)
        .collect()
}

/// The file an Edit, MultiEdit or Write touched, with lines added and removed.
fn file_change(tool: &str, input: &Value) -> Option<(String, u32, u32)> {
    let path = input.get("file_path").and_then(Value::as_str)?;
    let (added, removed) = match tool {
        "Edit" => {
            let old = input.get("old_string").and_then(Value::as_str)?;
            let new = input.get("new_string").and_then(Value::as_str)?;
            line_diff(old, new)
        }
        "MultiEdit" => {
            let edits = input.get("edits").and_then(Value::as_array)?;
            edits.iter().fold((0u32, 0u32), |(a, r), edit| {
                let old = edit
                    .get("old_string")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let new = edit
                    .get("new_string")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let (da, dr) = line_diff(old, new);
                (a.saturating_add(da), r.saturating_add(dr))
            })
        }
        "Write" => {
            let content = input.get("content").and_then(Value::as_str)?;
            (count(split_lines(content).len()), 0)
        }
        _ => return None,
    };
    (added > 0 || removed > 0).then(|| (path.to_string(), added, removed))
}

fn count(n: usize) -> u32 {
    n.min(u32::MAX as usize) as u32
}

/// DiffEngine.splitLines: CRLF → LF, no trailing empty line.
fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

/// Lines added and removed between `old` and `new`, from their longest common
/// subsequence — the counts DiffEngine.fromEdit gives. Past its size limits
/// every old line counts as removed and every new one as added.
pub fn line_diff(old: &str, new: &str) -> (u32, u32) {
    let a = split_lines(old);
    let b = split_lines(new);
    let fallback = (count(b.len()), count(a.len()));
    if old.len() + new.len() > DIFF_MAX_BYTES
        || a.len() + b.len() > DIFF_MAX_LINES
        || a.len().saturating_mul(b.len()) > DIFF_MAX_CELLS
    {
        return fallback;
    }
    let mut prev = vec![0usize; b.len() + 1];
    let mut row = vec![0usize; b.len() + 1];
    for x in &a {
        for (j, y) in b.iter().enumerate() {
            row[j + 1] = if x == y {
                prev[j] + 1
            } else {
                prev[j + 1].max(row[j])
            };
        }
        std::mem::swap(&mut prev, &mut row);
    }
    let lcs = prev[b.len()];
    (count(b.len() - lcs), count(a.len() - lcs))
}

fn is_week_key(week: &str) -> bool {
    week.len() == 10
        && week.bytes().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HOUR: i64 = 3600;
    /// Monday 5 October 2026, 00:00 UTC — the exact zone does not matter here.
    const T0: i64 = 1_791_158_400;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mochi-recap-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn event(name: &str, session: &str, extra: Value) -> Value {
        let mut v =
            json!({ "hook_event_name": name, "session_id": session, "cwd": "/home/me/code/mochi" });
        if let (Some(obj), Value::Object(more)) = (v.as_object_mut(), extra) {
            obj.extend(more);
        }
        v
    }

    fn on_disk(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn a_turn_is_counted_from_prompt_to_stop() {
        let dir = scratch("turn");
        let file = dir.join("recap.json");
        let mut r = Recap::load(file.clone(), T0);
        r.observe(
            &event("UserPromptSubmit", "s1", json!({ "prompt": "secret plan" })),
            T0,
        );
        r.observe(
            &event(
                "PreToolUse",
                "s1",
                json!({ "tool_name": "Bash", "tool_input": { "command": "rm -rf /tmp/x" } }),
            ),
            T0 + 10,
        );
        r.observe(
            &event("PreToolUse", "s1", json!({ "tool_name": "Read" })),
            T0 + 20,
        );
        r.observe(
            &event(
                "PreToolUse",
                "s1",
                json!({ "tool_name": "AskUserQuestion" }),
            ),
            T0 + 25,
        );
        r.observe(&event("PostToolUse", "s1", json!({ "tool_name": "Edit", "tool_input": {
            "file_path": "/home/me/code/mochi/a.rs", "old_string": "a\nb\nc", "new_string": "a\nB\nc\nd" } })), T0 + 30);
        r.observe(
            &event(
                "PostToolUse",
                "s1",
                json!({ "tool_name": "Write", "tool_input": {
            "file_path": "/home/me/code/mochi/b.rs", "content": "one\ntwo\nthree\n" } }),
            ),
            T0 + 40,
        );
        r.observe(
            &event(
                "PostToolUse",
                "s1",
                json!({ "tool_name": "Edit", "tool_input": {
            "file_path": "/home/me/code/mochi/a.rs", "old_string": "x", "new_string": "y" } }),
            ),
            T0 + 50,
        );
        r.observe(&event("Stop", "s1", json!({})), T0 + HOUR);

        let view = r.view(0);
        assert_eq!(
            view.turns,
            vec![Turn {
                agent: "integration_claude".into(),
                project: "mochi".into(),
                start: T0,
                end: T0 + HOUR,
                files_changed: 2,
                lines_added: 2 + 3 + 1,
                lines_removed: 1 + 1,
                commands_run: 1,
                questions: 1,
            }]
        );

        // Only counts and names reach the disk.
        let written = std::fs::read_to_string(&file).unwrap();
        for secret in ["secret plan", "rm -rf", "a.rs", "/home/me", "one\\ntwo"] {
            assert!(!written.contains(secret), "{secret} must not be stored");
        }
        assert_eq!(on_disk(&file)["turns"][0]["project"], "mochi");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_sessions_and_agents_are_kept_apart() {
        let dir = scratch("sessions");
        let mut r = Recap::load(dir.join("recap.json"), T0);
        r.observe(&event("UserPromptSubmit", "a", json!({})), T0);
        r.observe(
            &event(
                "UserPromptSubmit",
                "b",
                json!({ "mochi_agent": "gemini", "cwd": "C:\\Users\\me\\side-project\\" }),
            ),
            T0 + 60,
        );
        r.observe(
            &event(
                "PreToolUse",
                "b",
                json!({ "mochi_agent": "gemini", "tool_name": "run_shell_command" }),
            ),
            T0 + 70,
        );
        r.observe(&event("Stop", "a", json!({})), T0 + 120);
        r.observe(
            &event("Stop", "b", json!({ "mochi_agent": "gemini" })),
            T0 + 180,
        );
        let turns = r.view(0).turns;
        assert_eq!(turns.len(), 2);
        assert_eq!(
            (turns[0].agent.as_str(), turns[0].commands_run),
            ("integration_claude", 0)
        );
        assert_eq!(turns[1].agent, "agent_gemini");
        assert_eq!(turns[1].project, "side-project");
        assert_eq!(turns[1].commands_run, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_or_reserved_agent_tags_fall_back_to_claude_code() {
        for tag in [
            "claude",
            "Gemini",
            "has space",
            "a-very-long-agent-name-over-24",
        ] {
            assert_eq!(
                agent_id(&json!({ "mochi_agent": tag })),
                "integration_claude",
                "{tag}"
            );
        }
        assert_eq!(agent_id(&json!({ "mochi_agent": "codex" })), "agent_codex");
    }

    #[test]
    fn a_turn_counts_for_the_pill_it_showed_on() {
        // Claude Code in Cursor's terminal is the Cursor pill, as in hooks.ts.
        assert_eq!(
            agent_id(&json!({ "term_editor": "cursor" })),
            "agent_cursor"
        );
        // An explicit agent wins over the terminal it runs in.
        assert_eq!(
            agent_id(&json!({ "mochi_agent": "claude-desktop", "term_editor": "cursor" })),
            "agent_claude-desktop"
        );
        assert_eq!(
            agent_id(&json!({ "mochi_agent": "copilot" })),
            "agent_copilot"
        );
        assert_eq!(agent_id(&json!({})), "integration_claude");
    }

    #[test]
    fn a_turn_silent_for_two_hours_ends_at_its_last_event() {
        let dir = scratch("stale");
        let mut r = Recap::load(dir.join("recap.json"), T0);
        r.observe(&event("UserPromptSubmit", "s1", json!({})), T0);
        r.observe(
            &event("PreToolUse", "s1", json!({ "tool_name": "Bash" })),
            T0 + 600,
        );
        // Next event, from another session, three hours later.
        r.observe(&event("UserPromptSubmit", "s2", json!({})), T0 + 3 * HOUR);
        let turns = r.view(0).turns;
        assert_eq!(turns.len(), 1);
        assert_eq!((turns[0].start, turns[0].end), (T0, T0 + 600));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decisions_are_recorded_with_the_agent_that_asked() {
        let dir = scratch("decisions");
        let mut r = Recap::load(dir.join("recap.json"), T0);
        r.note_request("r1", &json!({ "mochi_agent": "codex" }));
        r.record_decision("r1", "always", T0);
        r.record_decision("unknown", "deny", T0 + 1);
        r.record_decision("r3", "maybe", T0 + 2);
        r.note_request("r4", &json!({}));
        r.forget_request("r4");
        let d = r.view(0).decisions;
        assert_eq!(d.len(), 2);
        assert_eq!(
            (d[0].agent.as_str(), d[0].decision.as_str()),
            ("agent_codex", "allow")
        );
        assert_eq!(
            (d[1].agent.as_str(), d[1].decision.as_str()),
            ("integration_claude", "deny")
        );
        assert!(r.requests.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn twelve_weeks_are_kept_and_older_entries_pruned() {
        let dir = scratch("prune");
        let file = dir.join("recap.json");
        let mut r = Recap::load(file.clone(), T0);
        let old = T0 - WINDOW_SECS - 1;
        let edge = T0 - WINDOW_SECS;
        for start in [old, edge, T0 - HOUR] {
            r.history.turns.push(Turn {
                agent: "integration_claude".into(),
                project: "p".into(),
                start,
                end: start + 60,
                files_changed: 0,
                lines_added: 0,
                lines_removed: 0,
                commands_run: 0,
                questions: 0,
            });
        }
        r.history.decisions.push(Decision {
            agent: "integration_claude".into(),
            date: old,
            decision: "allow".into(),
        });
        r.prune(T0);
        r.save();
        assert_eq!(
            r.view(0).turns.iter().map(|t| t.start).collect::<Vec<_>>(),
            [edge, T0 - HOUR]
        );
        assert!(r.view(0).decisions.is_empty());
        // Loading later prunes again.
        let later = Recap::load(file, T0 + 2 * HOUR);
        assert_eq!(later.view(0).turns.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_history_never_grows_past_its_cap() {
        let dir = scratch("cap");
        let mut r = Recap::load(dir.join("recap.json"), T0);
        for i in 0..(MAX_TURNS as i64 + 5) {
            r.history.turns.push(Turn {
                agent: "a".into(),
                project: "p".into(),
                start: T0 - i,
                end: T0,
                files_changed: 0,
                lines_added: 0,
                lines_removed: 0,
                commands_run: 0,
                questions: 0,
            });
        }
        r.prune(T0);
        assert_eq!(r.history.turns.len(), MAX_TURNS);
        // The oldest went.
        assert_eq!(
            r.history.turns.first().unwrap().start,
            T0 - MAX_TURNS as i64 + 1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_are_cut_short_and_cleaned() {
        let long = "x".repeat(200);
        assert_eq!(
            project_name(&format!("/a/{long}")).chars().count(),
            MAX_NAME_CHARS
        );
        assert_eq!(project_name("/a/b\u{7}c/"), "bc");
        assert_eq!(project_name(""), "");
        assert_eq!(project_name("C:\\work\\korus"), "korus");
    }

    #[test]
    fn line_counts_match_the_diff_engine() {
        assert_eq!(line_diff("a\nb\nc", "a\nb\nc"), (0, 0));
        assert_eq!(line_diff("a\nb\nc", "a\nx\nc"), (1, 1));
        assert_eq!(line_diff("", "a\nb\n"), (2, 0));
        assert_eq!(line_diff("a\r\nb\r\n", "a\nb\nc\n"), (1, 0));
        // Too big to diff: everything counts.
        let big_old = "l\n".repeat(3000);
        let big_new = "l\n".repeat(1500);
        assert_eq!(line_diff(&big_old, &big_new), (1500, 3000));
        assert_eq!(file_change("Read", &json!({ "file_path": "/x" })), None);
        assert_eq!(
            file_change(
                "Edit",
                &json!({ "file_path": "/x", "old_string": "a", "new_string": "a" })
            ),
            None
        );
        let multi = json!({ "file_path": "/x", "edits": [
            { "old_string": "a", "new_string": "b" }, { "old_string": "", "new_string": "c\nd" } ] });
        assert_eq!(file_change("MultiEdit", &multi), Some(("/x".into(), 3, 1)));
    }

    #[test]
    fn a_disabled_history_records_nothing_and_clear_keeps_the_prefs() {
        let dir = scratch("disabled");
        let file = dir.join("recap.json");
        let mut r = Recap::load(file.clone(), T0);
        r.observe(&event("UserPromptSubmit", "s", json!({})), T0);
        r.observe(&event("Stop", "s", json!({})), T0 + 60);
        r.set_hide_projects(true);
        r.mark_shown("2026-10-05");
        r.mark_shown("not a week");
        r.clear();
        assert!(r.view(0).turns.is_empty());
        let reloaded = Recap::load(file.clone(), T0);
        assert_eq!(
            reloaded.prefs(),
            &Prefs {
                enabled: true,
                hide_projects: true,
                last_shown_week: "2026-10-05".into()
            }
        );

        r.set_enabled(false);
        r.observe(&event("UserPromptSubmit", "s", json!({})), T0);
        r.observe(&event("Stop", "s", json!({})), T0 + 60);
        r.note_request("r", &json!({}));
        r.record_decision("r", "allow", T0);
        assert!(r.view(0).turns.is_empty() && r.view(0).decisions.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_file_is_set_aside_and_writes_leave_nothing_behind() {
        let dir = scratch("corrupt");
        let file = dir.join("recap.json");
        std::fs::write(&file, b"{ not json").unwrap();
        let mut r = Recap::load(file.clone(), T0);
        assert!(r.view(0).turns.is_empty());
        let names = |d: &Path| -> Vec<String> {
            let mut n: Vec<String> = std::fs::read_dir(d)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                .collect();
            n.sort();
            n
        };
        let aside = names(&dir);
        assert_eq!(aside.len(), 1);
        assert!(aside[0].starts_with("recap.json.corrupt-"), "{aside:?}");
        assert_eq!(std::fs::read(dir.join(&aside[0])).unwrap(), b"{ not json");

        r.observe(&event("UserPromptSubmit", "s", json!({})), T0);
        r.observe(&event("Stop", "s", json!({})), T0 + 60);
        let mut expected = vec!["recap.json".to_string(), aside[0].clone()];
        expected.sort();
        assert_eq!(names(&dir), expected);
        assert_eq!(on_disk(&file)["schemaVersion"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
