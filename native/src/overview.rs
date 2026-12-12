//! Native overview: one ticker for the focused pill, and the other pills in
//! the legacy 2×2 grid. Drawing and hit testing share the same rectangles.

use crate::{
    BoxRect, CARD_COLOR, COMPACT_HEIGHT, Canvas, DIM, INK, TextStyle,
    agents::{Activity, Board, Status},
    dot, mascot,
    preferences::Preferences,
    rounded, text,
};

#[derive(Clone, Copy)]
pub(crate) struct Tile<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub color: [u8; 3],
    pub mood: Activity,
}

pub(crate) struct Overview<'a> {
    main: Tile<'a>,
    pub status: Option<Status<'a>>,
    others: Vec<Tile<'a>>,
}

impl<'a> Overview<'a> {
    pub fn new(prefs: &'a Preferences, board: Option<&'a Board>, focus: Option<&str>) -> Self {
        let configured = Tile {
            id: prefs.main_id,
            label: prefs.main_name,
            color: prefs.main_color,
            mood: Activity::Idle,
        };
        let active = board.map_or_else(Vec::new, Board::running_pills);
        let live = |id| active.iter().find(|status| status.pill_id == id);
        let tile = |status: &Status<'a>| Tile {
            id: status.pill_id,
            label: status.name,
            color: prefs.color(status.pill_id),
            mood: status.activity,
        };
        let mut all = vec![live(configured.id).map_or(configured, tile)];
        // New agents get a temporary pill before the declared services, just
        // as on the old island. Only the newest session drives a given pill.
        all.extend(
            active
                .iter()
                .filter(|s| s.pill_id != configured.id)
                .map(tile),
        );
        for pill in &prefs.declared {
            if !all.iter().any(|existing| existing.id == pill.id) {
                all.push(Tile {
                    id: pill.id,
                    label: pill.name,
                    color: pill.color,
                    mood: Activity::Idle,
                });
            }
        }
        let main = focus
            .and_then(|id| all.iter().find(|tile| tile.id == id))
            .or_else(|| {
                board?
                    .front()
                    .and_then(|front| all.iter().find(|tile| tile.id == front.pill_id))
            })
            .copied()
            .unwrap_or(configured);
        let others = all
            .into_iter()
            .filter(|tile| tile.id != main.id)
            .take(4)
            .collect();
        let status = board.and_then(|board| board.status(Some(main.id), true));
        Self {
            main,
            status,
            others,
        }
    }

    fn tiles(&self, w: f32) -> impl Iterator<Item = (BoxRect, Tile<'a>)> + '_ {
        let width = (w - 372.0) / 2.0;
        let top = if self.others.len() <= 2 { 86.0 } else { 70.0 };
        self.others.iter().enumerate().map(move |(index, tile)| {
            let x = 350.0 + (index % 2) as f32 * (width + 4.0);
            let y = top + (index / 2) as f32 * 32.0;
            (BoxRect::new(x, y, width, 28.0), *tile)
        })
    }

    pub fn hit(&self, w: f32, x: f64, y: f64) -> Option<&'a str> {
        if w < 520.0 {
            return None;
        }
        self.tiles(w)
            .find(|(rect, _)| rect.contains(x, y))
            .map(|(_, tile)| tile.id)
    }

    pub fn draw(&self, frame: &mut Canvas, x: f32, w: f32, santa: bool, older: usize) {
        let split = w >= 520.0 && !self.others.is_empty();
        let left = if split { 322.0 } else { w - 20.0 };
        rounded(
            frame,
            BoxRect::new(x + 10.0, 59.0, left, 84.0),
            20.0,
            CARD_COLOR,
        );
        mascot::draw(frame, x + 68.0, 101.0, 58.0, santa, None, self.main.mood);
        dot(frame, x + 123.0, 77.0, 3.5, self.main.color);
        let header_x = x + 132.0;
        let available = left - 136.0;
        let title = if let Some(project) = self.status.as_ref().and_then(|status| status.project) {
            format!("{} · {project}", self.main.label)
        } else {
            self.main.label.to_owned()
        };
        text::fitted(
            &mut frame.pixels,
            frame.scale,
            &title,
            (header_x, 69.0),
            TextStyle::ui(12.0, 600, INK),
            available,
        );

        let activity = mochi_i18n::t(self.main.mood.label());
        let count = self.status.as_ref().map_or(0, |status| status.steps.len());
        let current = count.saturating_sub(1).saturating_sub(older);
        let step = self.status.as_ref().and_then(|status| {
            (older == 0)
                .then_some(status.final_line)
                .flatten()
                .or_else(|| status.steps.get(current).map(String::as_str))
                .or(status.tool)
        });
        let previous = current
            .checked_sub(1)
            .and_then(|index| self.status.as_ref()?.steps.get(index));
        text::fitted(
            &mut frame.pixels,
            frame.scale,
            previous.map_or(activity.as_str(), String::as_str),
            (header_x, 89.0),
            TextStyle::ui(11.0, 400, DIM),
            available - 35.0,
        );
        if count > 1 {
            let count = format!("{}/{count}", current + 1);
            text::fitted(
                &mut frame.pixels,
                frame.scale,
                &count,
                (header_x + available - 33.0, 89.0),
                TextStyle::ui(10.0, 400, DIM),
                33.0,
            );
        }
        if let Some(step) = step {
            text::fitted(
                &mut frame.pixels,
                frame.scale,
                step,
                (header_x, 107.0),
                TextStyle::ui(13.0, 500, INK),
                available,
            );
        }
        if split {
            rounded(
                frame,
                BoxRect::new(x + 342.0, 59.0, w - 352.0, 84.0),
                20.0,
                CARD_COLOR,
            );
            for (mut rect, pill) in self.tiles(w) {
                rect.x += x;
                rounded(frame, rect, 14.0, pill.color.map(|v| v / 6 + 13));
                rounded(
                    frame,
                    BoxRect::new(rect.x + 1.0, rect.y + 1.0, rect.w - 2.0, rect.h - 2.0),
                    13.0,
                    [0x1c, 0x1d, 0x22],
                );
                mascot::draw(
                    frame,
                    rect.x + 23.0,
                    rect.y + 14.0,
                    31.0,
                    false,
                    Some(pill.color),
                    pill.mood,
                );
                text::fitted(
                    &mut frame.pixels,
                    frame.scale,
                    pill.label,
                    (rect.x + 45.0, rect.y + 7.0),
                    TextStyle::ui(10.0, 600, DIM),
                    rect.w - 50.0,
                );
                draw_badge(frame, rect.x + rect.w - 12.0, rect.y + 3.0, pill.mood);
            }
        }
    }

    pub fn compact(&self, frame: &mut Canvas, x: f32, w: u32, santa: bool) {
        if w < 205 {
            return;
        }
        let mood = self.main.mood;
        mascot::draw(
            frame,
            x + 40.0,
            COMPACT_HEIGHT as f32 / 2.0,
            20.0,
            santa,
            None,
            mood,
        );
        for (i, tile) in self.others.iter().enumerate() {
            let mx = x + w as f32 - 48.0 + (i % 2) as f32 * 16.0;
            let my = 8.0 + (i / 2) as f32 * 16.0;
            mascot::draw(
                frame,
                mx,
                my,
                13.0 * 1.46,
                false,
                Some(tile.color),
                tile.mood,
            );
            if tile.mood != Activity::Idle {
                dot(frame, mx + 5.0, my - 4.0, 2.0, mascot::mood(tile.mood).0);
            }
        }
        if mood != Activity::Idle {
            dot(frame, x + 49.0, 9.0, 3.0, mascot::mood(mood).0);
        }
    }
}

fn draw_badge(frame: &mut Canvas, x: f32, y: f32, mood: Activity) {
    if mood != Activity::Idle {
        dot(frame, x, y, 5.0, [0x0b, 0x0c, 0x0e]);
        dot(frame, x, y, 4.0, mascot::mood(mood).0);
    }
}
