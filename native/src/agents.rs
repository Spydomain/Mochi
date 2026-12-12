//! The desktop-independent part of the existing mochi-hook protocol.

use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

use serde_json::Value;

pub const COMMAND_COLUMNS: usize = 32;
pub const COMMAND_LINES: usize = 3;
const MAX_SESSIONS: usize = 64;
const BADGE_TIME: Duration = Duration::from_millis(5200);
const MAX_STEPS: usize = 32;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Session {
    agent: String,
    id: String,
    cursor: bool,
}

impl Session {
    pub fn label(&self) -> &str {
        if self.cursor {
            return "Cursor";
        }
        match self.agent.as_str() {
            "claude" => "Claude Code",
            "codex" => "Codex",
            "opencode" => "OpenCode",
            "cursor" => "Cursor",
            "copilot" => "Copilot CLI",
            "muse" => "Muse Code",
            "gemini" => "Gemini CLI",
            "claude-desktop" => "Claude Desktop",
            "amp" => "Amp",
            "hermes" => "Hermes",
            "antigravity" => "Antigravity",
            id => id,
        }
    }

    pub fn pill_id(&self) -> String {
        match (self.agent.as_str(), self.cursor) {
            ("claude", false) => "integration_claude".into(),
            ("claude", true) => "agent_cursor".into(),
            (agent, _) => format!("agent_{agent}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    Start,
    Prompt,
    Tool,
    ToolFinished,
    ToolFailed,
    Subagent,
    Permission,
    Question,
    RateLimit,
    Stop,
    Failed,
    Interrupt,
    End,
}

#[derive(Clone, Debug)]
pub struct Hook {
    pub session: Session,
    pub event: Event,
    turn: Option<String>,
    tool: Option<String>,
    project: Option<String>,
    step: Option<String>,
    pub command: Option<CommandPreview>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandPreview {
    pub cwd: String,
    pub command: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    Allow,
    Deny,
    Terminal,
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
}

fn printable(value: &str, limit: usize) -> bool {
    !value.is_empty()
        && value.len() <= limit
        && value.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
}

impl Hook {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let value: Value = serde_json::from_slice(bytes).ok()?;
        Self::from_value(&value)
    }

    pub fn from_value(value: &Value) -> Option<Self> {
        let id = field(value, "session_id").filter(|id| printable(id, 128))?;
        let agent = field(value, "mochi_agent")
            .filter(|tag| {
                !tag.is_empty()
                    && tag.len() <= 24
                    && tag
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            })
            .unwrap_or("claude");
        let cursor = agent == "claude" && field(value, "term_editor") == Some("cursor");
        let event = match field(value, "hook_event_name")? {
            "SessionStart" => Event::Start,
            "UserPromptSubmit" => Event::Prompt,
            "PreToolUse" => Event::Tool,
            "PostToolUse" => Event::ToolFinished,
            "PostToolUseFailure" => Event::ToolFailed,
            "SubagentStart" | "SubagentStop" => Event::Subagent,
            "PermissionRequest" => Event::Permission,
            "Notification" => {
                let message = field(value, "message")?;
                let lower = message.to_lowercase();
                if lower.contains("rate limit") || lower.contains("limite d") {
                    Event::RateLimit
                } else if message.ends_with('?') {
                    Event::Question
                } else {
                    return None;
                }
            }
            "Stop" => Event::Stop,
            "StopFailure" => Event::Failed,
            "Interrupt" => Event::Interrupt,
            "SessionEnd" => Event::End,
            _ => return None,
        };
        // The first native card only handles Bash requests from Codex. If any
        // part of the action cannot be shown losslessly, the hook gets no
        // answer and Codex presents its own prompt.
        let tool = field(value, "tool_name").filter(|tool| printable(tool, 48));
        let command = if event == Event::Permission && agent == "codex" && tool == Some("Bash") {
            command_preview(value)
        } else {
            None
        };
        let step = match event {
            Event::Prompt => field(value, "prompt")
                .or_else(|| field(value, "message"))
                .and_then(|s| line(s, 60)),
            Event::Tool => Some(tool_step(
                tool.unwrap_or("Tool"),
                value.get("tool_input").unwrap_or(&Value::Null),
            )),
            Event::ToolFailed => Some("⚠ failed".into()),
            Event::Subagent => Some(mochi_i18n::t(
                if field(value, "hook_event_name") == Some("SubagentStart") {
                    "+ subagent"
                } else {
                    "• subagent done"
                },
            )),
            Event::Stop => field(value, "last_assistant_message")
                .and_then(final_line)
                .or_else(|| field(value, "message").and_then(final_line)),
            Event::Failed | Event::Question | Event::RateLimit => {
                field(value, "message").and_then(|s| line(s, 200))
            }
            Event::Start if agent == "hermes" => field(value, "platform")
                .filter(|p| *p != "cli")
                .and_then(|s| line(s, 40)),
            _ => None,
        };
        Some(Self {
            session: Session {
                agent: agent.to_owned(),
                id: id.to_owned(),
                cursor,
            },
            event,
            turn: field(value, "turn_id")
                .filter(|turn| printable(turn, 128))
                .map(str::to_owned),
            tool: tool.map(str::to_owned),
            project: field(value, "cwd").and_then(basename).and_then(|s| {
                match s.to_ascii_lowercase().as_str() {
                    "notch-buddy" | "notchbuddy" | "notch_buddy" => Some("Notch Buddy".into()),
                    _ => line(s, 60),
                }
            }),
            step,
            command,
        })
    }
}

fn basename(path: &str) -> Option<&str> {
    path.rsplit(['/', '\\']).find(|part| !part.is_empty())
}

// These are visual summaries; no display string is used to grant permission.
fn line(s: &str, max: usize) -> Option<String> {
    let mut out = String::new();
    let mut space = false;
    let mut len = 0;
    for ch in s.chars() {
        if ch.is_whitespace() {
            space = !out.is_empty();
        } else if !ch.is_control()
            && !matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            if space && len < max {
                out.push(' ');
                len += 1;
                space = false;
            }
            if len >= max {
                break;
            }
            out.push(ch);
            len += 1;
        }
    }
    (!out.trim_end().is_empty()).then(|| out.trim_end().to_owned())
}

fn final_line(s: &str) -> Option<String> {
    let mut paragraph = String::new();
    for row in s.lines() {
        let row = row.trim();
        if row.is_empty()
            || row.starts_with('|')
            || (row.len() >= 3 && (*b"-*_").into_iter().any(|c| row.bytes().all(|b| b == c)))
        {
            if line(&paragraph, 1).is_some() {
                break;
            }
            continue;
        }
        let row = row.trim_start_matches('#').trim_start();
        let row = row
            .strip_prefix("- ")
            .or_else(|| row.strip_prefix("* "))
            .unwrap_or(row);
        paragraph.push_str(&row.replace("**", "").replace("__", "").replace('\x60', ""));
        paragraph.push(' ');
        if paragraph.len() > 8192 {
            break;
        }
    }
    line(&paragraph, 200)
}

fn tool_step(tool: &str, input: &Value) -> String {
    let label = match tool {
        "Bash" | "PowerShell" | "run_command" | "exec_command" => "Runs",
        "Read" | "view_file" => "Reads",
        "Write" | "write_to_file" => "Writes",
        "Edit" | "MultiEdit" | "replace_file_content" | "apply_patch" => "Edits",
        "Glob" | "Grep" => "Searches",
        "WebSearch" | "search_web" => "Searches the web",
        "WebFetch" | "read_url_content" => "Fetches",
        "TodoWrite" => "Tasks",
        "Task" => "Agent",
        "LS" => "Lists",
        "NotebookEdit" => "Notebook",
        name => name,
    };
    let what = field(input, "command")
        .and_then(|s| line(s, 40))
        .or_else(|| {
            field(input, "path")
                .or_else(|| field(input, "file_path"))
                .and_then(basename)
                .and_then(|s| line(s, 40))
        })
        .or_else(|| field(input, "query").and_then(|s| line(s, 40)));
    let label = mochi_i18n::t(label);
    match what {
        Some(what) => format!("{label} · {what}"),
        None => label,
    }
}

fn command_preview(event: &Value) -> Option<CommandPreview> {
    let cwd = field(event, "cwd").filter(|s| s.starts_with('/') && printable(s, 52))?;
    let input = event.get("tool_input")?;
    if input
        .as_object()?
        .keys()
        .any(|key| !matches!(key.as_str(), "command" | "description"))
    {
        return None;
    }
    let command =
        field(input, "command").filter(|s| printable(s, COMMAND_COLUMNS * COMMAND_LINES))?;
    Some(CommandPreview {
        cwd: cwd.to_owned(),
        command: command.to_owned(),
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Activity {
    Thinking,
    Working,
    Waiting,
    Question,
    RateLimit,
    Finished,
    Failed,
    Idle,
}

impl Activity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Thinking => "Thinking",
            Self::Working => "Working",
            Self::Waiting => "Waiting",
            Self::Question => "Question",
            Self::RateLimit => "Rate limit",
            Self::Finished => "Done",
            Self::Failed => "Failed",
            Self::Idle => "Idle",
        }
    }
}

struct Running {
    pill: String,
    activity: Activity,
    updated: Instant,
    turn: Option<String>,
    tool: Option<String>,
    project: Option<String>,
    steps: VecDeque<String>,
    final_line: Option<String>,
    visible: bool,
    stopped: bool,
}

impl Running {
    fn append(&mut self, step: &str) {
        if self.steps.back().is_some_and(|previous| previous == step) {
            return;
        }
        if self.steps.len() == MAX_STEPS {
            self.steps.pop_front();
        }
        self.steps.push_back(step.to_owned());
    }
}

#[derive(Default)]
pub struct Board {
    sessions: HashMap<Session, Running>,
}

pub struct Status<'a> {
    pub pill_id: &'a str,
    pub name: &'a str,
    pub activity: Activity,
    pub tool: Option<&'a str>,
    pub project: Option<&'a str>,
    pub steps: &'a VecDeque<String>,
    pub final_line: Option<&'a str>,
    pub active_count: usize,
}

impl Board {
    /// Returns false for a stale tool/stop/approval packet. In particular a
    /// late event cannot revive a stopped turn or replace a newer turn.
    pub fn apply(&mut self, hook: &Hook, now: Instant) -> bool {
        if hook.event == Event::Subagent {
            // These events add a line to an existing pill; they neither start
            // a new turn nor prolong an existing completion badge.
            if let Some(entry) = self.sessions.get_mut(&hook.session)
                && entry.visible
                && !matches!((&entry.turn, &hook.turn), (Some(a), Some(b)) if a != b)
                && let Some(step) = &hook.step
            {
                entry.append(step);
                return true;
            }
            return false;
        }
        let previous = self.sessions.get(&hook.session);
        let restart = matches!(hook.event, Event::Start | Event::Prompt);
        if !restart
            && previous.is_some_and(|previous| {
                matches!((&previous.turn, &hook.turn), (Some(a), Some(b)) if a != b)
                    || (previous.stopped
                        && matches!(
                            hook.event,
                            Event::Tool
                                | Event::ToolFinished
                                | Event::ToolFailed
                                | Event::Permission
                        ))
            })
        {
            return false;
        }
        let turn = if restart {
            hook.turn.clone()
        } else {
            hook.turn
                .clone()
                .or_else(|| previous.and_then(|old| old.turn.clone()))
        };
        if previous.is_none() && self.sessions.len() == MAX_SESSIONS {
            let Some(oldest) = self
                .sessions
                .iter()
                .filter(|(_, entry)| entry.stopped || entry.activity == Activity::Idle)
                .min_by_key(|(_, v)| v.updated)
                .map(|(k, _)| k.clone())
            else {
                return false;
            };
            self.sessions.remove(&oldest);
        }
        let (activity, stopped) = match hook.event {
            Event::Start => (Activity::Idle, false),
            Event::Prompt => (Activity::Thinking, false),
            Event::Tool | Event::ToolFinished | Event::ToolFailed => (Activity::Working, false),
            Event::Permission => (Activity::Waiting, false),
            Event::Question => (Activity::Question, false),
            Event::RateLimit => (Activity::RateLimit, false),
            Event::Stop => (Activity::Finished, true),
            Event::Failed => (Activity::Failed, true),
            Event::Interrupt | Event::End => (Activity::Idle, true),
            Event::Subagent => unreachable!("subagents do not change activity"),
        };
        let entry = self
            .sessions
            .entry(hook.session.clone())
            .or_insert_with(|| Running {
                pill: hook.session.pill_id(),
                activity: Activity::Idle,
                updated: now,
                turn: None,
                tool: None,
                project: None,
                steps: VecDeque::new(),
                final_line: None,
                visible: false,
                stopped: false,
            });
        if hook.event == Event::Start || !entry.visible || hook.event == Event::End {
            entry.steps.clear();
        }
        entry.final_line = match hook.event {
            Event::Stop => hook.step.clone(),
            _ => None,
        };
        if let Some(step) = &hook.step {
            entry.append(step);
        }
        if let Some(project) = &hook.project {
            entry.project = Some(project.clone());
        }
        entry.visible = !matches!(hook.event, Event::Interrupt | Event::End);
        entry.activity = activity;
        entry.updated = now;
        entry.turn = turn;
        entry.tool.clone_from(&hook.tool);
        entry.stopped = stopped;
        true
    }

    pub fn settle_badges(&mut self, now: Instant) -> bool {
        let mut changed = false;
        for entry in self.sessions.values_mut() {
            if matches!(entry.activity, Activity::Finished | Activity::Failed)
                && now.saturating_duration_since(entry.updated) >= BADGE_TIME
            {
                entry.activity = Activity::Idle;
                entry.visible = false;
                entry.steps.clear();
                entry.final_line = None;
                changed = true;
            }
        }
        changed
    }

    pub fn front(&self) -> Option<Status<'_>> {
        self.status(None, false)
    }

    pub fn status(&self, pill: Option<&str>, include_idle: bool) -> Option<Status<'_>> {
        let (session, entry) = self
            .sessions
            .iter()
            .filter(|(_, s)| {
                s.visible
                    && (include_idle || s.activity != Activity::Idle)
                    && pill.is_none_or(|pill| s.pill == pill)
            })
            .max_by_key(|(session, v)| {
                (
                    !v.stopped,
                    v.activity != Activity::Idle,
                    v.updated,
                    &session.id,
                    &v.pill,
                )
            })?;
        Some(self.view(session, entry))
    }

    pub fn running_pills(&self) -> Vec<Status<'_>> {
        let mut newest = HashMap::<&str, (&Session, &Running)>::new();
        let key = |v: &Running| (!v.stopped, v.activity != Activity::Idle, v.updated);
        for (session, entry) in self.sessions.iter().filter(|(_, s)| s.visible) {
            let chosen = newest.entry(&entry.pill).or_insert((session, entry));
            if (key(entry), &session.id) > (key(chosen.1), &chosen.0.id) {
                *chosen = (session, entry);
            }
        }
        let mut newest = newest.into_values().collect::<Vec<_>>();
        newest.sort_unstable_by(|(_, a), (_, b)| (key(b), &a.pill).cmp(&(key(a), &b.pill)));
        newest
            .into_iter()
            .map(|(session, entry)| self.view(session, entry))
            .collect()
    }

    fn view<'a>(&'a self, session: &'a Session, entry: &'a Running) -> Status<'a> {
        Status {
            pill_id: &entry.pill,
            name: session.label(),
            activity: entry.activity,
            tool: entry.tool.as_deref(),
            project: entry.project.as_deref(),
            steps: &entry.steps,
            final_line: entry.final_line.as_deref(),
            active_count: self
                .sessions
                .values()
                .filter(|v| v.visible && !v.stopped && v.activity != Activity::Idle)
                .count(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(id: &str, name: &str, turn: &str) -> Hook {
        Hook::parse(
            json!({"mochi_agent":"codex","session_id":id,"turn_id":turn,"hook_event_name":name})
                .to_string()
                .as_bytes(),
        )
        .unwrap()
    }

    #[test]
    fn concurrent_turns_and_late_events_remain_separate() {
        let now = Instant::now();
        let mut board = Board::default();
        board.apply(&event("a", "UserPromptSubmit", "t1"), now);
        board.apply(&event("b", "PreToolUse", "t2"), now);
        assert_eq!(board.front().unwrap().active_count, 2);
        board.apply(&event("a", "Stop", "t1"), now);
        assert!(!board.apply(&event("a", "PostToolUse", "t1"), now));
        assert!(board.settle_badges(now + BADGE_TIME));
        assert_eq!(board.front().unwrap().active_count, 1);
        board.apply(&event("a", "UserPromptSubmit", "t3"), now + BADGE_TIME);
        assert!(!board.apply(&event("a", "Stop", "t1"), now + BADGE_TIME));
        assert_eq!(board.front().unwrap().active_count, 2);
    }

    #[test]
    fn approvals_only_cover_exact_displayable_codex_commands() {
        let mut packet = json!({"hook_event_name":"PermissionRequest","session_id":"s","mochi_agent":"codex",
            "tool_name":"Bash","cwd":"/repo","tool_input":{"command":"pwd","description":"Check directory"}});
        let view = |packet: &Value| Hook::parse(packet.to_string().as_bytes()).unwrap().command;
        assert_eq!(view(&packet).unwrap().command, "pwd");
        packet["tool_input"]["command"] = json!("pwd\ntrue");
        assert!(view(&packet).is_none());
        packet["tool_input"]["command"] = json!("⟶");
        assert!(view(&packet).is_none());
        packet["tool_input"] = json!({"command":"pwd","other":true});
        assert!(view(&packet).is_none());
        packet["tool_input"] = json!({"command":"pwd"});
        packet["mochi_agent"] = json!("opencode");
        assert!(view(&packet).is_none());
    }

    #[test]
    fn timeline_records_actual_steps_and_keeps_concurrent_projects_separate() {
        let now = Instant::now();
        let mut board = Board::default();
        let mut send = |value: Value| {
            let hook = Hook::parse(value.to_string().as_bytes()).unwrap();
            board.apply(&hook, now)
        };
        assert!(send(
            json!({"mochi_agent":"codex","session_id":"a","hook_event_name":"UserPromptSubmit","cwd":"/tmp/alpha","prompt":"Check the build"})
        ));
        assert!(send(
            json!({"mochi_agent":"codex","session_id":"a","hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"cargo check"}})
        ));
        assert!(send(
            json!({"mochi_agent":"codex","session_id":"a","hook_event_name":"PostToolUse","tool_name":"Bash"})
        ));
        assert!(send(
            json!({"mochi_agent":"codex","session_id":"b","hook_event_name":"UserPromptSubmit","cwd":"/tmp/beta","prompt":"Other task"})
        ));
        assert!(send(
            json!({"mochi_agent":"codex","session_id":"b","hook_event_name":"Stop","last_assistant_message":"# **Done**\nBuilt the binary.\n\nMore details."})
        ));
        assert!(!send(
            json!({"mochi_agent":"codex","session_id":"b","hook_event_name":"PostToolUseFailure","tool_name":"Bash"})
        ));
        assert!(send(
            json!({"mochi_agent":"codex","session_id":"a","hook_event_name":"SubagentStart"})
        ));
        let status = board.front().unwrap();
        assert_eq!(status.project, Some("alpha"));
        assert_eq!(
            status.steps.iter().map(String::as_str).collect::<Vec<_>>(),
            ["Check the build", "Runs · cargo check", "+ subagent"]
        );
        assert_eq!(board.running_pills().len(), 1);
        assert_eq!(
            final_line("# **Done**\nBuilt the binary.\n\nMore details.").as_deref(),
            Some("Done Built the binary.")
        );
        assert_eq!(
            line("hello\u{2066}  世界\u{2069}", 20).as_deref(),
            Some("hello 世界")
        );
    }

    #[test]
    fn tools_route_to_cursor_notifications_have_distinct_states_and_unknowns_do_nothing() {
        let now = Instant::now();
        let mut board = Board::default();
        let packet = |event: &str, message: &str| {
            Hook::parse(json!({
            "session_id":"s","mochi_agent":"Invalid tag","hook_event_name":event,
            "term_editor":"cursor","tool_name":"Edit","tool_input":{"file_path":"C:\\repo\\main.rs"},
            "message":message
        }).to_string().as_bytes())
        };
        assert!(board.apply(&packet("PreToolUse", "").unwrap(), now));
        assert_eq!(board.front().unwrap().pill_id, "agent_cursor");
        assert_eq!(
            board.front().unwrap().steps.back().unwrap(),
            "Edits · main.rs"
        );
        assert!(packet("Notification", "Nothing pending").is_none());
        assert!(board.apply(&packet("Notification", "Rate limit reached").unwrap(), now));
        assert_eq!(board.front().unwrap().activity, Activity::RateLimit);
        assert!(board.apply(&packet("Notification", "Ready to proceed?").unwrap(), now));
        assert_eq!(board.front().unwrap().activity, Activity::Question);
        assert!(board.apply(&packet("Stop", "Complete.").unwrap(), now));
        assert_eq!(board.front().unwrap().final_line, Some("Complete."));
        assert!(board.settle_badges(now + BADGE_TIME));
        assert!(board.running_pills().is_empty());
        assert!(!board.apply(&packet("PreToolUse", "").unwrap(), now + BADGE_TIME));
    }
}
