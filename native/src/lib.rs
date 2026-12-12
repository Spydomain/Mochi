//! Platform-independent island state, geometry and software rendering.
#![forbid(unsafe_code)]

use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Rect, Transform};

pub mod agents;
pub mod airdrop_panel;
mod mascot;
mod overview;
pub mod preferences;
pub mod recap_panel;
#[cfg(target_os = "linux")]
pub mod settings;
#[cfg(target_os = "linux")]
pub mod settings_view;
mod text;
use agents::{Activity, Board, COMMAND_COLUMNS, CommandPreview, Decision};
use overview::Overview;
use preferences::Preferences;
use text::TextStyle;

pub const SURFACE_WIDTH: u32 = 720;
pub const SURFACE_HEIGHT: u32 = 320;
const EXPANDED_WIDTH: u32 = 640;
const EXPANDED_HEIGHT: u32 = 160;
const COMPACT_WIDTH: u32 = 240;
const COMPACT_HEIGHT: u32 = 32;
const INK: [u8; 3] = [0xf5, 0xf6, 0xf8];
const DIM: [u8; 3] = [0x93, 0x98, 0xa1];
const CARD_COLOR: [u8; 3] = [0x14, 0x15, 0x18];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Awake {
    #[default]
    Hidden,
    Off,
    Pending,
    On,
    Unavailable,
}

#[derive(Default)]
pub struct Island {
    hovered: bool,
    pinned: bool,
    approval: bool,
    panel_height: Option<u32>,
    preferences: Preferences,
    focus: Option<String>,
    older: usize,
    recap: Option<recap_panel::Card>,
    awake: Awake,
}

impl Island {
    pub fn with_preferences(preferences: Preferences) -> Self {
        Self {
            preferences,
            ..Self::default()
        }
    }

    pub fn set_hover(&mut self, hovered: bool) -> bool {
        let was_expanded = self.expanded();
        self.hovered = hovered;
        self.expanded() != was_expanded
    }

    pub fn toggle_pin(&mut self) {
        self.pinned = !self.pinned;
    }

    pub fn set_pinned(&mut self, pinned: bool) {
        self.pinned = pinned;
    }

    pub fn expanded(&self) -> bool {
        (self.hovered && self.preferences.open_on_hover)
            || self.pinned
            || self.approval
            || self.panel_height.is_some()
            || self.recap.is_some()
    }

    pub fn set_approval(&mut self, visible: bool) -> bool {
        let changed = self.approval != visible;
        self.approval = visible;
        changed
    }

    pub fn set_panel_height(&mut self, height: Option<u32>) -> bool {
        let changed = self.panel_height != height;
        self.panel_height = height;
        changed
    }

    pub fn show_recap(&mut self, card: recap_panel::Card) {
        self.recap = Some(card);
    }

    pub fn recap_open(&self) -> bool {
        self.recap.is_some()
    }

    pub fn dismiss_recap(&mut self) -> bool {
        self.recap.take().is_some()
    }

    pub fn focus(&mut self, id: String) {
        self.focus = Some(id);
        self.older = 0;
    }

    pub fn update_preferences(&mut self, preferences: Preferences) -> bool {
        if self.preferences == preferences {
            return false;
        }
        if self.preferences.main_id != preferences.main_id {
            self.focus = None;
            self.older = 0;
        }
        self.preferences = preferences;
        true
    }

    pub fn settings_at(&self, width: u32, height: u32, x: f64, y: f64) -> bool {
        if !self.expanded()
            || self.approval
            || self.panel_height.is_some()
            || self.recap.is_some()
            || height < 150
        {
            return false;
        }
        let card = self.card(width, height);
        card.w >= 390 && settings_button(card.x as f32, card.w as f32).contains(x, y)
    }

    pub fn set_awake(&mut self, awake: Awake) -> bool {
        let changed = awake != self.awake;
        self.awake = awake;
        changed
    }

    pub fn awake_at(&self, width: u32, height: u32, x: f64, y: f64) -> Option<Awake> {
        if !self.expanded()
            || self.approval
            || self.panel_height.is_some()
            || self.recap.is_some()
            || height < 150
        {
            return None;
        }
        let card = self.card(width, height);
        self.awake_button(&card)
            .filter(|button| button.contains(x, y))
            .map(|_| self.awake)
    }

    fn awake_button(&self, card: &Card) -> Option<BoxRect> {
        // A settings change must not strand an active idle inhibitor
        // without a way to turn it off.
        if card.w < 390
            || self.awake == Awake::Hidden
            || !(self.preferences.show_keep_awake
                || matches!(self.awake, Awake::On | Awake::Pending))
        {
            return None;
        }
        let x = card.x as f32 + card.w as f32 - 237.0;
        let w = if self.awake == Awake::Unavailable {
            94.0
        } else {
            64.0
        };
        Some(BoxRect::new(x + 94.0 - w, 14.0, w, 22.0))
    }

    pub fn reconcile_focus(&mut self, board: &Board) -> bool {
        let gone = self.focus.as_ref().is_some_and(|id| {
            id != self.preferences.main_id
                && !self.preferences.declared.iter().any(|pill| pill.id == id)
                && board.status(Some(id), true).is_none()
        });
        if gone {
            self.focus = None;
            self.older = 0;
        }
        gone
    }

    pub fn scroll_steps(&mut self, board: &Board, forward: bool) -> bool {
        if !self.expanded() || self.approval || self.panel_height.is_some() || self.recap.is_some()
        {
            return false;
        }
        let overview = Overview::new(&self.preferences, Some(board), self.focus.as_deref());
        let count = overview
            .status
            .as_ref()
            .map_or(0, |status| status.steps.len());
        let next = if forward {
            self.older.saturating_sub(1)
        } else {
            self.older.saturating_add(1).min(count.saturating_sub(1))
        };
        if next == self.older {
            return false;
        }
        if let Some(status) = overview.status {
            self.focus = Some(status.pill_id.to_owned());
        }
        self.older = next;
        true
    }

    pub fn focus_at(
        &self,
        width: u32,
        height: u32,
        board: &Board,
        x: f64,
        y: f64,
    ) -> Option<String> {
        if !self.expanded()
            || self.approval
            || self.panel_height.is_some()
            || self.recap.is_some()
            || height < 150
        {
            return None;
        }
        let card = self.card(width, height);
        let overview = Overview::new(&self.preferences, Some(board), self.focus.as_deref());
        overview
            .hit(card.w as f32, x - f64::from(card.x), y)
            .map(str::to_owned)
    }

    fn card(&self, width: u32, height: u32) -> Card {
        let (w, h, r) = if self.expanded() {
            (
                EXPANDED_WIDTH,
                self.panel_height.unwrap_or_else(|| {
                    if self.approval {
                        EXPANDED_HEIGHT
                    } else if self.recap.is_some() && recap_panel::fits(width, height) {
                        recap_panel::HEIGHT
                    } else {
                        EXPANDED_HEIGHT
                    }
                }),
                22,
            )
        } else {
            (COMPACT_WIDTH, COMPACT_HEIGHT, 14)
        };
        let w = width.min(w);
        let h = height.min(h);
        Card {
            x: (width - w) / 2,
            w,
            h,
            r: r.min(w / 2).min(h),
        }
    }

    /// Input follows the visible capsule. Everything outside it passes
    /// through to the application underneath, even though the surface is
    /// large enough to expand without a Wayland resize round trip.
    pub fn input_rects(&self, width: u32, height: u32) -> Vec<(i32, i32, i32, i32)> {
        let card = self.card(width, height);
        let mut result: Vec<(i32, i32, i32, i32)> = Vec::new();
        for y in 0..card.h {
            let dy = (y as f32 + 0.5 - (card.h - card.r) as f32).max(0.0);
            let r = card.r as f32;
            let inset = (r - (r * r - dy * dy).max(0.0).sqrt()).round() as u32;
            let x = (card.x + inset) as i32;
            let w = (card.w - 2 * inset) as i32;
            if let Some(last) = result.last_mut().filter(|last| last.0 == x && last.2 == w) {
                last.3 += 1;
            } else if w > 0 {
                result.push((x, y as i32, w, 1));
            }
        }
        result
    }

    pub fn render(&self, width: u32, height: u32, scale: u32) -> Option<Pixmap> {
        self.render_content(width, height, scale as f32, None, None, None)
    }

    pub fn render_content(
        &self,
        width: u32,
        height: u32,
        scale: f32,
        board: Option<&Board>,
        request: Option<&CommandPreview>,
        panel: Option<airdrop_panel::Panel<'_>>,
    ) -> Option<Pixmap> {
        if !(1.0..=4.0).contains(&scale) || width > SURFACE_WIDTH || height > SURFACE_HEIGHT {
            return None;
        }
        let mut frame = Canvas {
            pixels: Pixmap::new(
                (width as f32 * scale).round() as u32,
                (height as f32 * scale).round() as u32,
            )?,
            transform: Transform::from_scale(scale, scale),
            scale,
            logical_width: width as f32,
        };
        let card = self.card(width, height);
        card.draw(&mut frame);
        let panel = panel.filter(|panel| panel.height() <= height);
        if let Some(panel) = &panel
            && (panel.incoming || (panel.open && request.is_none()))
        {
            panel.draw(
                &mut frame,
                card.x as f32,
                card.w as f32,
                self.preferences.santa_hat,
            );
            return Some(frame.pixels);
        }
        if let Some(request) = request.filter(|_| self.approval && can_show_approval(width, height))
        {
            draw_approval(
                &mut frame,
                card.x as f32,
                request,
                self.preferences.santa_hat,
            );
            return Some(frame.pixels);
        }
        if let Some(recap) = &self.recap
            && recap_panel::fits(width, height)
        {
            recap.draw(
                &mut frame,
                card.x as f32,
                card.w as f32,
                self.preferences.santa_hat,
            );
            return Some(frame.pixels);
        }
        if card.w < 205 || card.h < COMPACT_HEIGHT {
            return Some(frame.pixels);
        }
        let x = card.x as f32;
        let overview = Overview::new(&self.preferences, board, self.focus.as_deref());
        if self.expanded() && card.w >= 390 && card.h >= 150 {
            let home = BoxRect::new(x + 14.0, 14.0, 30.0, 22.0);
            rounded(&mut frame, home, 11.0, [0x1d, 0x1f, 0x23]);
            draw_house(&mut frame, x + 29.0, 25.0);
            draw_gear(&mut frame, settings_button(x, card.w as f32));
            if let Some(button) = self.awake_button(&card) {
                draw_awake(&mut frame, button, self.awake);
            }
            overview.draw(
                &mut frame,
                x,
                card.w as f32,
                self.preferences.santa_hat,
                self.older,
            );
            if let Some(panel) = &panel {
                panel.draw(&mut frame, x, card.w as f32, self.preferences.santa_hat);
            }
        } else {
            overview.compact(&mut frame, x, card.w, self.preferences.santa_hat);
        }
        Some(frame.pixels)
    }
}

fn short(text: &str, columns: usize) -> &str {
    text.char_indices()
        .nth(columns)
        .map_or(text, |(index, _)| &text[..index])
}

struct Button {
    decision: Decision,
    label: &'static str,
    left: f32,
    width: f32,
    bg: [u8; 3],
    fg: [u8; 3],
}

const BUTTONS: [Button; 3] = [
    Button {
        decision: Decision::Deny,
        label: "Deny",
        left: 126.0,
        width: 61.0,
        bg: [41, 42, 45],
        fg: INK,
    },
    Button {
        decision: Decision::Allow,
        label: "Allow",
        left: 195.0,
        width: 68.0,
        bg: INK,
        fg: [0x0b, 0x0c, 0x0e],
    },
    Button {
        decision: Decision::Terminal,
        label: "Use terminal",
        left: 271.0,
        width: 100.0,
        bg: [41, 42, 45],
        fg: INK,
    },
];
const BUTTON_Y: f32 = 114.0;
const BUTTON_HEIGHT: f32 = 30.0;

pub fn can_show_approval(width: u32, height: u32) -> bool {
    width >= 560 && height >= 160 && text::can_show_approval_text()
}

pub fn approval_button(width: u32, x: f64, y: f64) -> Option<Decision> {
    if !(f64::from(BUTTON_Y)..f64::from(BUTTON_Y + BUTTON_HEIGHT)).contains(&y) {
        return None;
    }
    let origin = (width - width.min(EXPANDED_WIDTH)) / 2;
    BUTTONS.iter().find_map(|button| {
        (f64::from(button.left)..f64::from(button.left + button.width))
            .contains(&(x - f64::from(origin)))
            .then_some(button.decision)
    })
}

fn draw_approval(frame: &mut Canvas, x: f32, request: &CommandPreview, santa: bool) {
    rounded(
        frame,
        BoxRect::new(
            x + 10.0,
            42.0,
            frame.logical_width().min(640.0) - 20.0,
            108.0,
        ),
        20.0,
        CARD_COLOR,
    );
    mascot::draw(frame, x + 62.0, 101.0, 56.0, santa, None, Activity::Waiting);
    dot(frame, x + 130.0, 55.0, 3.0, [0xf5, 0xa5, 0x24]);
    label(
        frame,
        &format!("Codex {}", mochi_i18n::t("needs permission")),
        x + 140.0,
        47.0,
        TextStyle::ui(12.0, 600, INK),
    );
    label(
        frame,
        &format!("Directory: {}", request.cwd),
        x + 126.0,
        63.0,
        TextStyle::code(10.5, DIM),
    );
    for (index, row) in request
        .command
        .as_bytes()
        .chunks(COMMAND_COLUMNS)
        .enumerate()
    {
        if let Ok(row) = std::str::from_utf8(row) {
            label(
                frame,
                row,
                x + 126.0,
                77.0 + index as f32 * 12.0,
                TextStyle::code(11.0, INK),
            );
        }
    }
    for button in &BUTTONS {
        rounded(
            frame,
            BoxRect::new(x + button.left, BUTTON_Y, button.width, BUTTON_HEIGHT),
            15.0,
            button.bg,
        );
        text::fitted(
            &mut frame.pixels,
            frame.scale,
            &mochi_i18n::t(button.label),
            (x + button.left + 13.0, BUTTON_Y + 5.0),
            TextStyle::ui(12.5, 500, button.fg),
            button.width - 20.0,
        );
    }
}

struct Canvas {
    pixels: Pixmap,
    transform: Transform,
    scale: f32,
    logical_width: f32,
}

impl Canvas {
    fn logical_width(&self) -> f32 {
        self.logical_width
    }
}

struct Card {
    x: u32,
    w: u32,
    h: u32,
    r: u32,
}

impl Card {
    fn draw(&self, frame: &mut Canvas) {
        let l = self.x as f32;
        let r = (self.x + self.w) as f32;
        let h = self.h as f32;
        let radius = self.r as f32;
        let k = radius * 0.552_284_8;
        let mut p = PathBuilder::new();
        p.move_to(l, 0.0);
        p.line_to(r, 0.0);
        p.line_to(r, h - radius);
        p.cubic_to(r, h - radius + k, r - radius + k, h, r - radius, h);
        p.line_to(l + radius, h);
        p.cubic_to(l + radius - k, h, l, h - radius + k, l, h - radius);
        p.close();
        if let Some(path) = p.finish() {
            frame.pixels.fill_path(
                &path,
                &paint([0, 0, 0]),
                FillRule::Winding,
                frame.transform,
                None,
            );
        }
    }
}

fn paint([r, g, b]: [u8; 3]) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color_rgba8(r, g, b, 255);
    paint
}

fn dot(frame: &mut Canvas, x: f32, y: f32, r: f32, color: [u8; 3]) {
    if let Some(shape) = PathBuilder::from_circle(x, y, r) {
        frame.pixels.fill_path(
            &shape,
            &paint(color),
            FillRule::Winding,
            frame.transform,
            None,
        );
    }
}

#[derive(Clone, Copy)]
struct BoxRect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl BoxRect {
    fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    fn contains(self, x: f64, y: f64) -> bool {
        (f64::from(self.x)..f64::from(self.x + self.w)).contains(&x)
            && (f64::from(self.y)..f64::from(self.y + self.h)).contains(&y)
    }
}

fn rounded(frame: &mut Canvas, rect: BoxRect, radius: f32, color: [u8; 3]) {
    let BoxRect { x, y, w, h } = rect;
    let (r, b) = (x + w, y + h);
    let k = radius * 0.552_284_8;
    let mut p = PathBuilder::new();
    p.move_to(x + radius, y);
    p.line_to(r - radius, y);
    p.cubic_to(r - radius + k, y, r, y + radius - k, r, y + radius);
    p.line_to(r, b - radius);
    p.cubic_to(r, b - radius + k, r - radius + k, b, r - radius, b);
    p.line_to(x + radius, b);
    p.cubic_to(x + radius - k, b, x, b - radius + k, x, b - radius);
    p.line_to(x, y + radius);
    p.cubic_to(x, y + radius - k, x + radius - k, y, x + radius, y);
    p.close();
    if let Some(path) = p.finish() {
        frame.pixels.fill_path(
            &path,
            &paint(color),
            FillRule::Winding,
            frame.transform,
            None,
        );
    }
}

fn draw_house(frame: &mut Canvas, x: f32, y: f32) {
    let mut roof = PathBuilder::new();
    roof.move_to(x - 7.0, y);
    roof.line_to(x, y - 6.0);
    roof.line_to(x + 7.0, y);
    if let Some(path) = roof.finish() {
        let stroke = tiny_skia::Stroke {
            width: 1.2,
            ..Default::default()
        };
        frame
            .pixels
            .stroke_path(&path, &paint(INK), &stroke, frame.transform, None);
    }
    frame.pixels.fill_rect(
        Rect::from_xywh(x - 4.0, y - 0.4, 8.0, 5.4).unwrap(),
        &paint(INK),
        frame.transform,
        None,
    );
}

fn settings_button(x: f32, width: f32) -> BoxRect {
    BoxRect::new(x + width - 139.0, 14.0, 30.0, 22.0)
}

fn draw_gear(frame: &mut Canvas, button: BoxRect) {
    let bg = [0x1d, 0x1f, 0x23];
    rounded(frame, button, 11.0, bg);
    let (cx, cy) = (button.x + 15.0, button.y + 11.0);
    for i in 0..8 {
        let a = std::f32::consts::TAU * i as f32 / 8.0;
        let (s, c) = a.sin_cos();
        dot(frame, cx + c * 6.0, cy + s * 6.0, 1.3, INK);
    }
    dot(frame, cx, cy, 5.75, INK);
    dot(frame, cx, cy, 2.8, bg);
}

fn draw_awake(frame: &mut Canvas, button: BoxRect, state: Awake) {
    let (border, bg, fg, caption) = match state {
        Awake::On => (
            [0x1a, 0x7f, 0x8a],
            [0x12, 0x26, 0x2c],
            [0x67, 0xe8, 0xf9],
            "Awake",
        ),
        Awake::Pending => (
            [0x17, 0x34, 0x39],
            [0x0e, 0x0f, 0x11],
            [0x64, 0x69, 0x71],
            "Awake",
        ),
        Awake::Unavailable => (
            [0x88, 0x2e, 0x36],
            [0x0e, 0x0f, 0x11],
            [0xf4, 0x50, 0x5e],
            "Unavailable",
        ),
        _ => ([0x15, 0x36, 0x3d], [0x0e, 0x0f, 0x11], DIM, "Awake"),
    };
    rounded(frame, button, 11.0, border);
    rounded(
        frame,
        BoxRect::new(
            button.x + 1.0,
            button.y + 1.0,
            button.w - 2.0,
            button.h - 2.0,
        ),
        10.0,
        bg,
    );
    let (cx, cy) = (button.x + 13.0, button.y + 11.0);
    dot(frame, cx, cy, 3.0, fg);
    dot(frame, cx, cy, 2.0, bg);
    for i in 0..8 {
        let (s, c) = (std::f32::consts::TAU * i as f32 / 8.0).sin_cos();
        dot(frame, cx + c * 5.2, cy + s * 5.2, 0.85, fg);
    }
    text::fitted(
        &mut frame.pixels,
        frame.scale,
        caption,
        (button.x + 23.0, button.y + 4.0),
        TextStyle::ui(10.0, 600, fg),
        button.w - 29.0,
    );
}

fn label(frame: &mut Canvas, value: &str, x: f32, y: f32, style: TextStyle) {
    text::label(&mut frame.pixels, frame.scale, value, (x, y), style);
}
#[cfg(test)]
mod tests {
    use super::*;
    use agents::Hook;
    use std::time::Instant;

    #[test]
    fn awake_has_an_overview_only_hit_target_and_an_active_lease_can_always_be_released() {
        let mut island = Island::default();
        let at = |island: &Island| island.awake_at(720, 320, 480.0, 25.0);
        assert_eq!(at(&island), None);
        island.set_pinned(true);
        assert_eq!(at(&island), None); // non-Linux renderer and smoke tests
        island.set_awake(Awake::Off);
        assert_eq!(at(&island), Some(Awake::Off));
        assert!(!island.settings_at(720, 320, 480.0, 25.0));
        island.set_panel_height(Some(250));
        assert_eq!(at(&island), None);
        island.set_panel_height(None);
        island.set_approval(true);
        assert_eq!(at(&island), None);
        island.set_approval(false);
        island.show_recap(recap_panel::Card(None));
        assert_eq!(at(&island), None);
        island.dismiss_recap();
        island.update_preferences(Preferences::from_value(
            &serde_json::json!({"showKeepAwakeInNotch":false}),
        ));
        assert_eq!(at(&island), None);
        island.set_awake(Awake::On);
        assert_eq!(at(&island), Some(Awake::On));
        island.set_awake(Awake::Pending);
        assert_eq!(at(&island), Some(Awake::Pending));
        island.set_awake(Awake::Off);
        assert_eq!(at(&island), None);
    }

    #[test]
    fn a_waiting_approval_takes_priority_over_the_recap() {
        let mut island = Island::default();
        island.show_recap(crate::recap_panel::Card(None));
        assert_eq!(island.card(720, 320).h, crate::recap_panel::HEIGHT);
        assert!(crate::recap_panel::dismiss_at(720, 630.0, 155.0));
        island.set_approval(true);
        assert_eq!(island.card(720, 320).h, EXPANDED_HEIGHT);
        island.set_approval(false);
        assert_eq!(island.card(720, 320).h, crate::recap_panel::HEIGHT);
        assert!(island.dismiss_recap());
        assert!(!island.expanded());
    }

    #[test]
    fn overview_pill_hits_use_the_drawn_grid_and_never_cover_consent() {
        let mut island = Island::default();
        let mut board = Board::default();
        let time = Instant::now();
        let apply = |board: &mut Board, payload: &str| {
            assert!(board.apply(&Hook::parse(payload.as_bytes()).unwrap(), time));
        };
        apply(
            &mut board,
            r#"{"session_id":"a","mochi_agent":"codex","hook_event_name":"UserPromptSubmit","prompt":"Do the work"}"#,
        );
        apply(
            &mut board,
            r#"{"session_id":"a","mochi_agent":"codex","hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"pwd"}}"#,
        );
        assert_eq!(island.focus_at(720, 320, &board, 410.0, 92.0), None);
        island.toggle_pin();
        assert_eq!(
            island.focus_at(720, 320, &board, 410.0, 92.0).as_deref(),
            Some("integration_claude")
        );
        assert!(island.scroll_steps(&board, false));
        assert!(!island.scroll_steps(&board, false));
        assert_eq!(island.focus.as_deref(), Some("agent_codex"));
        let latest = island
            .render_content(720, 320, 1.0, Some(&board), None, None)
            .unwrap();
        assert!(island.scroll_steps(&board, true));
        let previous = island
            .render_content(720, 320, 1.0, Some(&board), None, None)
            .unwrap();
        assert_ne!(latest.data(), previous.data());
        island.set_approval(true);
        assert_eq!(island.focus_at(720, 320, &board, 410.0, 92.0), None);
        assert!(!island.scroll_steps(&board, false));
        island.set_approval(false);
        island.set_panel_height(Some(280));
        assert_eq!(island.focus_at(720, 320, &board, 410.0, 92.0), None);
        apply(
            &mut board,
            r#"{"session_id":"a","mochi_agent":"codex","hook_event_name":"SessionEnd"}"#,
        );
        assert!(island.reconcile_focus(&board));
        assert_eq!(island.focus, None);
    }

    #[test]
    fn hover_opens_and_mouse_leave_folds_unless_pinned() {
        let mut island = Island::with_preferences(Preferences {
            open_on_hover: true,
            ..Preferences::default()
        });
        assert!(island.set_hover(true));
        island.toggle_pin();
        assert!(!island.set_hover(false));
        assert!(island.expanded());
        island.toggle_pin();
        assert!(!island.expanded());
        assert!(island.set_hover(true));
        assert!(island.set_hover(false));
    }

    #[test]
    fn pixels_and_input_leave_the_area_around_the_capsule_clear() {
        let island = Island::default();
        let frame = island.render(SURFACE_WIDTH, SURFACE_HEIGHT, 1).unwrap();
        assert_eq!(frame.pixel(0, 0).unwrap().alpha(), 0);
        assert_eq!(frame.pixel(320, 34).unwrap().alpha(), 0);
        assert_eq!(frame.pixel(320, 6).unwrap().alpha(), 255);
        let region = island.input_rects(SURFACE_WIDTH, SURFACE_HEIGHT);
        assert_eq!(region[0].0, 240);
        assert_eq!(region[0].2, 240);
        assert_eq!(region.iter().map(|r| r.3).sum::<i32>(), 32);
        assert!(region.last().unwrap().2 < region[0].2);
    }

    #[test]
    fn high_dpi_scales_pixels_without_changing_the_logical_input_region() {
        let island = Island::default();
        let frame = island.render(SURFACE_WIDTH, SURFACE_HEIGHT, 2).unwrap();
        assert_eq!(frame.width(), 2 * SURFACE_WIDTH);
        assert_eq!(frame.pixel(485, 34).unwrap().alpha(), 255);
        assert_eq!(frame.pixel(479, 34).unwrap().alpha(), 0);
        assert_eq!(frame.pixel(640, 65).unwrap().alpha(), 0);
        assert_eq!(island.input_rects(SURFACE_WIDTH, SURFACE_HEIGHT)[0].2, 240);
    }

    #[test]
    fn fractional_scaling_draws_at_the_native_pixel_size() {
        let island = Island::default();
        let frame = island
            .render_content(SURFACE_WIDTH, SURFACE_HEIGHT, 1.2, None, None, None)
            .unwrap();
        assert_eq!((frame.width(), frame.height()), (864, 384));
        assert_eq!(frame.pixel(430, 6).unwrap().alpha(), 255);
        assert_eq!(frame.pixel(430, 41).unwrap().alpha(), 0);
        assert_eq!(island.input_rects(SURFACE_WIDTH, SURFACE_HEIGHT)[0].2, 240);
    }

    #[test]
    fn narrow_output_clips_the_capsule_safely() {
        let mut island = Island::default();
        island.set_hover(true);
        assert_eq!(island.render(140, 20, 1).unwrap().width(), 140);
        assert!(
            island
                .input_rects(140, 20)
                .into_iter()
                .all(|(x, y, w, h)| { x >= 0 && y >= 0 && x + w <= 140 && y + h <= 20 })
        );
    }

    #[test]
    fn saved_click_to_open_and_centered_approval_hit_boxes() {
        let mut island = Island::default();
        assert!(!island.set_hover(true));
        assert!(!island.expanded());
        island.toggle_pin();
        assert!(island.expanded());
        assert_eq!(approval_button(720, 172.0, 130.0), Some(Decision::Deny));
        assert_eq!(approval_button(720, 240.0, 130.0), Some(Decision::Allow));
        assert_eq!(approval_button(720, 190.0, 130.0), Some(Decision::Deny));
        assert_eq!(approval_button(720, 232.0, 130.0), None);
    }
}
