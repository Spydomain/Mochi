//! Local-calendar weekly summaries. Files contain Unix seconds; the local
//! time zone is applied only when grouping and displaying the history.

use std::collections::BTreeMap;

use chrono::{
    DateTime, Datelike, Days, Duration, Local, LocalResult, NaiveDate, TimeZone, Timelike,
};

use crate::{HistoryView, Turn};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Week {
    pub start: NaiveDate,
    pub end: NaiveDate, // Sunday
    from: i64,
    until: i64,
}

impl Week {
    pub fn start_seconds(self) -> i64 {
        self.from
    }

    pub fn label(self, date: impl Fn(u32, u32) -> String) -> String {
        format!(
            "{} – {}",
            date(self.start.month(), self.start.day()),
            date(self.end.month(), self.end.day())
        )
    }

    fn contains(self, when: i64) -> bool {
        (self.from..self.until).contains(&when)
    }
}

fn midnight<Tz: TimeZone>(zone: &Tz, day: NaiveDate) -> Option<DateTime<Tz>> {
    let midnight = day.and_hms_opt(0, 0, 0)?;
    // Some zones skip or repeat midnight. Like a date constructed from
    // local calendar parts, choose the earlier or first valid instant.
    for minute in 0..=1440 {
        let at = midnight.checked_add_signed(Duration::minutes(minute))?;
        match zone.from_local_datetime(&at) {
            LocalResult::Single(value) => return Some(value),
            LocalResult::Ambiguous(a, b) => return Some(a.min(b)),
            LocalResult::None => {}
        }
    }
    None
}

pub fn previous_week<Tz: TimeZone>(now: &DateTime<Tz>) -> Option<Week> {
    let from_monday = Days::new(u64::from(now.weekday().num_days_from_monday()));
    let monday = now.date_naive().checked_sub_days(from_monday)?;
    let start = monday.checked_sub_days(Days::new(7))?;
    let end = monday.pred_opt()?;
    let tz = now.timezone();
    Some(Week {
        start,
        end,
        from: midnight(&tz, start)?.timestamp(),
        until: midnight(&tz, monday)?.timestamp(),
    })
}

pub fn previous_local_week() -> Option<Week> {
    previous_week(&Local::now())
}

pub fn auto_show_week<Tz: TimeZone>(now: &DateTime<Tz>, last_shown_week: &str) -> Option<String> {
    if now.weekday() != chrono::Weekday::Mon || now.hour() < 8 {
        return None;
    }
    let id = now.date_naive().to_string();
    (id != last_shown_week).then_some(id)
}

pub fn auto_show_local_week(last_shown_week: &str) -> Option<String> {
    auto_show_week(&Local::now(), last_shown_week)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    pub week: Week,
    pub total_minutes: u64,
    pub sessions: usize,
    pub files: u64,
    pub lines_added: u64,
    pub lines_removed: u64,
    pub commands: u64,
    pub questions: u64,
    pub allowed: usize,
    pub denied: usize,
    pub top_agent: Option<String>,
    pub top_project: Option<String>,
    pub busiest_day: Option<&'static str>,
    pub longest_minutes: u64,
}

fn top<T: Ord + Copy>(map: BTreeMap<T, usize>) -> Option<T> {
    // For ties, keep the first key in natural (or Monday-first) order.
    map.into_iter()
        .max_by_key(|(key, n)| (*n, std::cmp::Reverse(*key)))
        .map(|(key, _)| key)
}

fn seconds(start: i64, end: i64) -> u64 {
    end.saturating_sub(start).max(0) as u64
}

fn merged_seconds(turns: &[&Turn]) -> u64 {
    let mut ranges = turns
        .iter()
        .filter(|t| t.end > t.start)
        .map(|t| (t.start, t.end))
        .collect::<Vec<_>>();
    ranges.sort_unstable();
    let Some((&(mut from, mut until), rest)) = ranges.split_first() else {
        return 0;
    };
    let mut total = 0u64;
    for &(start, end) in rest {
        if start <= until {
            until = until.max(end);
        } else {
            total = total.saturating_add(seconds(from, until));
            (from, until) = (start, end);
        }
    }
    total.saturating_add(seconds(from, until))
}

pub fn summarize<Tz: TimeZone>(history: &HistoryView, week: Week, zone: &Tz) -> Option<Summary> {
    let turns = history
        .turns
        .iter()
        .filter(|turn| week.contains(turn.start))
        .collect::<Vec<_>>();
    if turns.is_empty() {
        return None;
    }
    let mut agent = BTreeMap::new();
    let mut project = BTreeMap::new();
    let mut day = BTreeMap::new();
    let mut sums = [0u64; 5];
    for turn in &turns {
        *agent.entry(turn.agent.as_str()).or_insert(0) += 1;
        if !turn.project.is_empty() {
            *project.entry(turn.project.as_str()).or_insert(0) += 1;
        }
        if let Some(d) = zone.timestamp_opt(turn.start, 0).single() {
            *day.entry(d.weekday().num_days_from_monday() as usize)
                .or_insert(0) += 1;
        }
        for (sum, n) in sums.iter_mut().zip([
            turn.files_changed,
            turn.lines_added,
            turn.lines_removed,
            turn.commands_run,
            turn.questions,
        ]) {
            *sum += u64::from(n);
        }
    }
    let [files, lines_added, lines_removed, commands, questions] = sums;
    let mut allowed = 0;
    let mut denied = 0;
    for decision in history.decisions.iter().filter(|d| week.contains(d.date)) {
        match decision.decision.as_str() {
            "allow" | "always" => allowed += 1,
            "deny" => denied += 1,
            _ => {}
        }
    }
    const DAYS: [&str; 7] = [
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ];
    Some(Summary {
        week,
        total_minutes: merged_seconds(&turns) / 60,
        sessions: turns.len(),
        files,
        lines_added,
        lines_removed,
        commands,
        questions,
        allowed,
        denied,
        top_agent: top(agent).map(agent_name),
        top_project: top(project).map(str::to_owned),
        busiest_day: top(day).map(|i| DAYS[i]),
        longest_minutes: turns
            .iter()
            .map(|t| seconds(t.start, t.end) / 60)
            .max()
            .unwrap_or(0),
    })
}

pub fn summarize_local(history: &HistoryView, week: Week) -> Option<Summary> {
    summarize(history, week, &Local)
}

fn agent_name(id: &str) -> String {
    match id {
        "integration_claude" => "Claude Code",
        "agent_cursor" => "Cursor",
        "agent_antigravity" => "Antigravity",
        "agent_codex" => "Codex",
        "agent_gemini" => "Gemini CLI",
        "agent_copilot" => "Copilot CLI",
        "agent_muse" => "Muse Code",
        "agent_opencode" => "OpenCode",
        "agent_amp" => "Amp",
        "agent_hermes" => "Hermes",
        "agent_claude-desktop" => "Claude Desktop",
        id => {
            let raw = id.strip_prefix("agent_").unwrap_or(id);
            let mut chars = raw.chars();
            return chars.next().map_or_else(
                || id.to_string(),
                |first| first.to_uppercase().chain(chars).collect(),
            );
        }
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Decision, Prefs};
    use chrono::{FixedOffset, Utc};

    #[cfg(target_os = "linux")]
    #[test]
    fn dst_week_uses_local_day_boundaries_rather_than_168_hours() {
        const CHILD: &str = "MOCHI_TEST_RECAP_DST";
        if std::env::var_os(CHILD).is_none() {
            if !std::path::Path::new("/usr/share/zoneinfo/America/New_York").is_file() {
                return;
            }
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "summary::tests::dst_week_uses_local_day_boundaries_rather_than_168_hours",
                ])
                .env(CHILD, "1")
                .env("TZ", "America/New_York")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stdout)
            );
            return;
        }
        let now = Local.with_ymd_and_hms(2026, 3, 9, 9, 0, 0).unwrap();
        let week = previous_week(&now).unwrap();
        assert_eq!(week.start.to_string(), "2026-03-02");
        assert_eq!(week.end.to_string(), "2026-03-08");
        assert_eq!(week.until - week.from, 167 * 3600);
        assert!(week.contains(week.until - 1));
        assert!(!week.contains(week.until));
    }

    #[test]
    fn local_calendar_does_not_use_utc_midnight() {
        let zone = FixedOffset::east_opt(5 * 3600 + 45 * 60).unwrap();
        let now = zone.with_ymd_and_hms(2026, 12, 7, 8, 0, 0).unwrap();
        let week = previous_week(&now).unwrap();
        assert_eq!(week.start.to_string(), "2026-11-30");
        assert_eq!(week.end.to_string(), "2026-12-06");
        assert_eq!(
            DateTime::from_timestamp(week.from, 0).unwrap().to_rfc3339(),
            "2026-11-29T18:15:00+00:00"
        );
        assert_eq!(auto_show_week(&now, "").as_deref(), Some("2026-12-07"));
        assert_eq!(auto_show_week(&now, "2026-12-07"), None);
        assert_eq!(auto_show_week(&(now - Duration::minutes(1)), ""), None);
        assert_eq!(auto_show_week(&(now + Duration::days(1)), ""), None);
    }

    #[test]
    fn bounded_week_sums_preserve_totals_and_count_parallel_time_once() {
        let now = Utc.with_ymd_and_hms(2026, 12, 7, 9, 0, 0).unwrap();
        let week = previous_week(&now).unwrap();
        let row = |start, end, agent: &str, project: &str| Turn {
            agent: agent.into(),
            project: project.into(),
            start,
            end,
            files_changed: 2,
            lines_added: 10,
            lines_removed: 1,
            commands_run: 4,
            questions: 1,
        };
        let decision = |date, decision: &str| Decision {
            agent: "agent_codex".into(),
            date,
            decision: decision.into(),
        };
        let from = week.from;
        let mut history = HistoryView {
            turns: vec![
                row(from, from + 600, "agent_codex", "alpha"),
                row(from + 300, from + 900, "agent_opencode", "beta"),
                row(from + 86400, from + 86580, "agent_codex", "beta"),
                row(week.until, week.until + 1000, "agent_gemini", "other"),
                row(from - 60, from + 60, "agent_gemini", "elsewhere"),
            ],
            decisions: vec![
                decision(from, "allow"),
                decision(from + 1, "always"),
                decision(from + 2, "deny"),
                decision(week.until, "deny"),
                decision(from - 1, "deny"),
            ],
            prefs: Prefs::default(),
        };
        let s = summarize(&history, week, &Utc).unwrap();
        assert_eq!(
            (s.sessions, s.total_minutes, s.files, s.longest_minutes),
            (3, 18, 6, 10)
        );
        assert_eq!(
            (s.lines_added, s.lines_removed, s.commands, s.questions),
            (30, 3, 12, 3)
        );
        assert_eq!((s.allowed, s.denied), (2, 1));
        assert_eq!(s.top_agent.as_deref(), Some("Codex"));
        assert_eq!(s.top_project.as_deref(), Some("beta"));
        assert_eq!(s.busiest_day, Some("Monday"));
        history.turns.clear();
        assert!(summarize(&history, week, &Utc).is_none());
    }
}
