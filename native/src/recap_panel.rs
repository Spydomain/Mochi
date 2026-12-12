//! Weekly recap in the island, with the original indigo card and stat chips.

use mochi_i18n::{t, tf};
use mochi_recap::summary::Summary;

use crate::{BoxRect, Canvas, DIM, INK, TextStyle, agents::Activity, mascot, rounded, text};

pub const HEIGHT: u32 = 184;
const INDIGO: [u8; 3] = [0x81, 0x8c, 0xf8];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card(pub Option<Summary>);

pub fn fits(width: u32, height: u32) -> bool {
    width >= 470 && height >= HEIGHT
}

fn button(w: f32) -> BoxRect {
    BoxRect::new(w - 76.0, 145.0, 54.0, 25.0)
}

pub fn dismiss_at(width: u32, x: f64, y: f64) -> bool {
    let w = width.min(super::EXPANDED_WIDTH);
    button(w as f32).contains(x - f64::from((width - w) / 2), y)
}

fn count(n: u64) -> String {
    match n {
        100_000.. => format!("{:.0}k", n as f64 / 1000.0),
        10_000..=99_999 => format!("{:.1}k", n as f64 / 1000.0),
        1_000..=9_999 => format!("{},{:03}", n / 1000, n % 1000),
        _ => n.to_string(),
    }
}

fn duration(n: u64) -> String {
    if n < 60 {
        return tf("{n}m", &[("n", &n.to_string())]);
    }
    let (h, m) = ((n / 60).to_string(), n % 60);
    if m == 0 {
        tf("{n}h", &[("n", &h)])
    } else {
        tf("{h}h {m}m", &[("h", &h), ("m", &m.to_string())])
    }
}

fn meta(frame: &mut Canvas, parts: &[(String, String)], left: f32, y: f32, width: f32) {
    if parts.is_empty() {
        return;
    }
    let scale = frame.scale;
    // Use measured text where it fits. Long project names leave room for
    // the other values instead of extending beyond the recap card.
    let group = (width - 7.0 * (parts.len() - 1) as f32) / parts.len() as f32;
    for (n, (label, value)) in parts.iter().enumerate() {
        let x = left + n as f32 * (group + 7.0);
        let style = TextStyle::ui(11.0, 400, DIM);
        let label_width = text::width(label, style, scale).min(group * 0.48);
        text::fitted(
            &mut frame.pixels,
            scale,
            label,
            (x, y),
            style,
            label_width + 0.5,
        );
        text::fitted(
            &mut frame.pixels,
            scale,
            value,
            (x + label_width + 5.0, y),
            TextStyle::ui(11.0, 600, INK),
            group - label_width - 5.0,
        );
    }
}

impl Card {
    pub(crate) fn draw(&self, frame: &mut Canvas, origin: f32, w: f32, santa: bool) {
        rounded(
            frame,
            BoxRect::new(origin + 10.0, 31.0, w - 20.0, 143.0),
            19.0,
            [0x18, 0x1a, 0x2a],
        );
        mascot::draw(
            frame,
            origin + 62.0,
            104.0,
            58.0,
            santa,
            None,
            Activity::Idle,
        );
        let (x, room, scale) = (origin + 126.0, w - 153.0, frame.scale);
        let write = |frame: &mut Canvas, value: &str, x: f32, y: f32, size, weight, color, room| {
            text::fitted(
                &mut frame.pixels,
                scale,
                value,
                (x, y),
                TextStyle::ui(size, weight, color),
                room,
            );
        };
        if let Some(s) = &self.0 {
            let range = s
                .week
                .label(|m, d| mochi_i18n::dates::day_month(mochi_i18n::current(), m, d));
            write(
                frame,
                &t("Weekly recap"),
                x,
                38.0,
                11.0,
                600,
                INDIGO,
                room - 103.0,
            );
            write(frame, &range, x + room - 103.0, 39.0, 10.0, 400, DIM, 103.0);
            let mut chips = vec![
                (duration(s.total_minutes), t("coding")),
                (
                    count(s.sessions as u64),
                    t(if s.sessions == 1 {
                        "session"
                    } else {
                        "sessions"
                    }),
                ),
                (
                    count(s.files),
                    t(if s.files == 1 { "file" } else { "files" }),
                ),
            ];
            if s.lines_added + s.lines_removed > 0 {
                chips.push((
                    format!("+{} / −{}", count(s.lines_added), count(s.lines_removed)),
                    t("lines"),
                ));
            }
            if s.commands > 0 {
                chips.push((count(s.commands), t("commands")));
            }
            let gap = 14.0;
            let row = (room - gap * (chips.len() - 1) as f32) / chips.len() as f32;
            for (i, (value, label)) in chips.iter().enumerate() {
                let left = x + i as f32 * (row + gap);
                write(frame, value, left, 57.0, 17.0, 700, INK, row);
                write(frame, label, left, 82.0, 9.0, 400, DIM, row);
            }
            let mut first = Vec::new();
            if let Some(agent) = &s.top_agent {
                first.push((t("Top agent"), agent.clone()));
            }
            if let Some(project) = &s.top_project {
                first.push((t("Top project"), project.clone()));
            }
            if let Some(day) = s.busiest_day {
                first.push((t("Busiest day"), t(day)));
            }
            meta(frame, &first, x, 102.0, room);
            let mut second = Vec::new();
            if s.longest_minutes > 1 {
                second.push((t("Longest session"), duration(s.longest_minutes)));
            }
            if s.allowed + s.denied > 0 {
                second.push((
                    t("Permissions"),
                    tf(
                        "{allowed} allowed, {denied} denied",
                        &[
                            ("allowed", &count(s.allowed as u64)),
                            ("denied", &count(s.denied as u64)),
                        ],
                    ),
                ));
            }
            if s.questions > 0 {
                second.push((t("Questions"), count(s.questions)));
            }
            meta(frame, &second, x, 120.0, room);
        } else {
            write(
                frame,
                &t("No activity last week"),
                x,
                65.0,
                15.0,
                600,
                INK,
                room,
            );
            write(
                frame,
                &t("Mochi counts your agent sessions as they happen — check back next Monday."),
                x,
                92.0,
                12.0,
                400,
                DIM,
                room,
            );
        }
        let mut rect = button(w);
        rect.x += origin;
        rounded(frame, rect, 12.5, [0x2a, 0x2c, 0x3f]);
        write(
            frame,
            &t("OK"),
            rect.x + 15.0,
            rect.y + 4.0,
            12.0,
            500,
            INK,
            rect.w - 19.0,
        );
    }
}
