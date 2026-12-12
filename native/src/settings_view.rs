//! Window-independent settings controls and rendering, with the original
//! settings palette, font, row spacing and normal-window dimensions.

use tiny_skia::{Pixmap, Transform};

use crate::{
    BoxRect, CARD_COLOR, Canvas, DIM, INK, TextStyle, dot, label,
    preferences::Preferences,
    rounded,
    settings::{Edit, MAIN_CHOICES, Store},
    text,
};
use mochi_i18n::t;

pub const SIZE: (u32, u32) = (560, 680);
pub const MIN_SIZE: (u32, u32) = (460, 480);
const CONTENT_HEIGHT: f32 = 601.0;
const BG: [u8; 3] = [0x0b, 0x0c, 0x0e];
const BUTTON: [u8; 3] = [0x28, 0x2a, 0x2f];
const GREEN: [u8; 3] = [0x22, 0xc5, 0x5e];
const LANGUAGES: [(&str, &str); 11] = [
    ("", "System"),
    ("en", "English"),
    ("zh-Hans", "简体中文"),
    ("hi", "हिन्दी"),
    ("es", "Español"),
    ("ar", "العربية"),
    ("fr", "Français"),
    ("bn", "বাংলা"),
    ("pt-BR", "Português (Brasil)"),
    ("ru", "Русский"),
    ("id", "Bahasa Indonesia"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Hover,
    ShowKeepAwake,
    Main,
    Language,
    Name,
    Folder,
    SaveAirDrop,
    ResetPosition,
    SelectMain(usize),
    SelectLanguage(usize),
    Dismiss,
    Close,
}

#[derive(Clone, Copy)]
enum Menu {
    Main,
    Language,
}

#[derive(Clone, Copy)]
pub enum Key {
    Tab { reverse: bool },
    Enter,
    Escape,
    Space,
    SelectAll,
    Left,
    Right,
    Home,
    End,
    Backspace,
    Delete,
}

#[derive(Default)]
struct Field {
    value: String,
    caret: usize,
    all: bool,
}

impl Field {
    fn new(value: String) -> Self {
        let caret = value.len();
        Self {
            value,
            caret,
            all: false,
        }
    }

    fn before(&self) -> usize {
        self.value[..self.caret]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn after(&self) -> usize {
        self.caret
            + self.value[self.caret..]
                .chars()
                .next()
                .map_or(0, char::len_utf8)
    }

    fn key(&mut self, key: Key) {
        let previous = self.before();
        let next = self.after();
        match key {
            Key::SelectAll => {
                self.all = true;
                return;
            }
            Key::Home => self.caret = 0,
            Key::End => self.caret = self.value.len(),
            Key::Left => self.caret = if self.all { 0 } else { previous },
            Key::Right => self.caret = if self.all { self.value.len() } else { next },
            Key::Backspace | Key::Delete if self.all => {
                self.value.clear();
                self.caret = 0;
            }
            Key::Backspace => {
                self.value.replace_range(previous..self.caret, "");
                self.caret = previous;
            }
            Key::Delete => self.value.replace_range(self.caret..next, ""),
            _ => return,
        }
        self.all = false;
    }

    fn insert(&mut self, value: &str, limit: usize) {
        if value.is_empty() || value.chars().any(char::is_control) {
            return;
        }
        let count = if self.all {
            0
        } else {
            self.value.chars().count()
        };
        if count + value.chars().count() > limit {
            return;
        }
        if self.all {
            self.value.clear();
            self.caret = 0;
        }
        self.value.insert_str(self.caret, value);
        self.caret += value.len();
        self.all = false;
    }
}

pub struct View {
    store: Store,
    saved: Preferences,
    name: Field,
    folder: Field,
    focus: Option<Control>,
    menu: Option<Menu>,
    menu_index: usize,
    scroll: f32,
    feedback: String,
    failed: bool,
}

impl View {
    pub fn new(store: Store) -> Self {
        let saved = store.load();
        mochi_i18n::set_picked(&saved.language);
        Self {
            store,
            name: Field::new(saved.airdrop_name.clone()),
            folder: Field::new(saved.airdrop_directory.clone()),
            saved,
            focus: None,
            menu: None,
            menu_index: 0,
            scroll: 0.0,
            feedback: String::new(),
            failed: false,
        }
    }

    fn edit(&mut self, change: Edit) {
        let air = matches!(&change, Edit::AirDrop { .. });
        match self.store.edit(change) {
            Ok(saved) => {
                mochi_i18n::set_picked(&saved.language);
                if air {
                    self.name = Field::new(saved.airdrop_name.clone());
                    self.folder = Field::new(saved.airdrop_directory.clone());
                }
                self.saved = saved;
                self.feedback = t(if air {
                    "Saved. These settings apply the next time AirDrop is turned on."
                } else {
                    "Saved."
                });
                self.failed = false;
            }
            Err(error) => {
                self.feedback = error;
                self.failed = true;
            }
        }
    }

    fn layout(&self, width: u32) -> Layout {
        let body = width.min(720);
        Layout {
            x: (width - body) as f32 / 2.0 + 24.0,
            w: (body as f32 - 48.0).max(1.0),
        }
    }

    fn menu_options(&self, menu: Menu, width: u32) -> Vec<(Control, BoxRect, &'static str)> {
        let l = self.layout(width);
        let choices: &[(&str, &str)] = match menu {
            Menu::Main => &MAIN_CHOICES,
            Menu::Language => &LANGUAGES,
        };
        let y = match menu {
            Menu::Main => 222.0,
            Menu::Language => 180.0,
        };
        choices
            .iter()
            .enumerate()
            .map(|(i, &(_, text))| {
                let item = match menu {
                    Menu::Main => Control::SelectMain(i),
                    Menu::Language => Control::SelectLanguage(i),
                };
                (
                    item,
                    BoxRect::new(l.x + 147.0, y + i as f32 * 26.0, l.w - 166.0, 25.0),
                    text,
                )
            })
            .collect()
    }

    pub fn hit(&self, width: u32, x: f64, y: f64) -> Option<Control> {
        let y = y + f64::from(self.scroll);
        if let Some(menu) = self.menu {
            return Some(
                self.menu_options(menu, width)
                    .into_iter()
                    .find_map(|(control, rect, _)| rect.contains(x, y).then_some(control))
                    .unwrap_or(Control::Dismiss),
            );
        }
        self.layout(width)
            .controls()
            .into_iter()
            .find_map(|(item, rect)| rect.contains(x, y).then_some(item))
    }

    pub fn click(&mut self, item: Control) {
        self.menu = None;
        self.focus = Some(item);
        match item {
            Control::Hover => self.edit(Edit::Hover(!self.saved.open_on_hover)),
            Control::ShowKeepAwake => self.edit(Edit::ShowKeepAwake(!self.saved.show_keep_awake)),
            Control::Main => {
                self.menu_index = MAIN_CHOICES
                    .iter()
                    .position(|(id, _)| *id == self.saved.main_id)
                    .unwrap_or(0);
                self.menu = Some(Menu::Main);
            }
            Control::Language => {
                self.menu_index = LANGUAGES
                    .iter()
                    .position(|(id, _)| *id == self.saved.language)
                    .unwrap_or(0);
                self.menu = Some(Menu::Language);
            }
            Control::SelectMain(i) => {
                self.focus = Some(Control::Main);
                if let Some(&(id, _)) = MAIN_CHOICES.get(i) {
                    self.edit(Edit::Main(id.into()));
                }
            }
            Control::SelectLanguage(i) => {
                self.focus = Some(Control::Language);
                if let Some(&(lang, _)) = LANGUAGES.get(i) {
                    self.edit(Edit::Language(lang.into()));
                }
            }
            Control::Name | Control::Folder => {
                if let Some(field) = self.field() {
                    field.key(Key::End);
                }
            }
            Control::SaveAirDrop => self.edit(Edit::AirDrop {
                name: self.name.value.clone(),
                directory: self.folder.value.clone(),
            }),
            Control::ResetPosition => self.edit(Edit::ResetPosition),
            Control::Dismiss | Control::Close => self.focus = None,
        }
    }

    fn field(&mut self) -> Option<&mut Field> {
        match self.focus {
            Some(Control::Name) => Some(&mut self.name),
            Some(Control::Folder) => Some(&mut self.folder),
            _ => None,
        }
    }

    pub fn input(&mut self, value: &str) {
        let limit = if self.focus == Some(Control::Name) {
            48
        } else {
            4096
        };
        if self.menu.is_none()
            && let Some(field) = self.field()
        {
            field.insert(value, limit);
        }
    }

    pub fn space(&mut self, height: u32) -> bool {
        if self.menu.is_none() && self.field().is_some() {
            self.input(" ");
            false
        } else {
            self.key(Key::Space, height)
        }
    }

    /// Returns true when the window should close.
    pub fn key(&mut self, key: Key, height: u32) -> bool {
        if let Some(menu) = self.menu {
            let size = match menu {
                Menu::Main => MAIN_CHOICES.len(),
                Menu::Language => LANGUAGES.len(),
            };
            match key {
                Key::Escape => self.menu = None,
                Key::Left | Key::Tab { reverse: true } => {
                    self.menu_index = (self.menu_index + size - 1) % size
                }
                Key::Right | Key::Tab { reverse: false } => {
                    self.menu_index = (self.menu_index + 1) % size
                }
                Key::Space | Key::Enter => self.click(match menu {
                    Menu::Main => Control::SelectMain(self.menu_index),
                    Menu::Language => Control::SelectLanguage(self.menu_index),
                }),
                _ => {}
            }
            if let Some(menu) = self.menu {
                let items = self.menu_options(menu, SIZE.0);
                self.reveal(items[self.menu_index].1, height);
            }
            return false;
        }
        match key {
            Key::Escape => {
                if self.field().is_some() {
                    self.focus = None;
                } else {
                    return true;
                }
            }
            Key::Tab { reverse } => {
                let controls = self.layout(SIZE.0).controls();
                let i = controls
                    .iter()
                    .position(|(item, _)| Some(*item) == self.focus);
                let n = controls.len();
                let (next, rect) = controls[match (i, reverse) {
                    (Some(i), false) => (i + 1) % n,
                    (Some(i), true) => (i + n - 1) % n,
                    (None, false) => 0,
                    (None, true) => n - 1,
                }];
                self.focus = Some(next);
                self.reveal(rect, height);
            }
            Key::Enter => match self.focus {
                Some(Control::Close) => return true,
                Some(Control::Name | Control::Folder) => self.click(Control::SaveAirDrop),
                Some(focused) => self.click(focused),
                _ => {}
            },
            Key::Space if self.field().is_none() => {
                if let Some(focused) = self.focus {
                    if focused == Control::Close {
                        return true;
                    }
                    self.click(focused);
                }
            }
            key => {
                if let Some(field) = self.field() {
                    field.key(key);
                }
            }
        }
        false
    }

    fn reveal(&mut self, rect: BoxRect, height: u32) {
        let h = height as f32;
        if rect.y - 12.0 < self.scroll {
            self.scroll(rect.y - 12.0 - self.scroll, height);
        }
        if rect.y + rect.h + 12.0 > self.scroll + h {
            self.scroll(rect.y + rect.h + 12.0 - h - self.scroll, height);
        }
    }

    pub fn scroll(&mut self, amount: f32, height: u32) {
        if amount.is_finite() {
            self.scroll =
                (self.scroll + amount).clamp(0.0, (CONTENT_HEIGHT - height as f32).max(0.0));
        }
    }

    pub fn render(&self, width: u32, height: u32, scale: f32) -> Option<Pixmap> {
        let (pixels_w, pixels_h) = (
            (width as f32 * scale).round() as u32,
            (height as f32 * scale).round() as u32,
        );
        if width < 300 || pixels_h == 0 || u64::from(pixels_w) * u64::from(pixels_h) > 20_000_000 {
            return None;
        }
        let mut frame = Canvas {
            pixels: Pixmap::new(pixels_w, pixels_h)?,
            transform: Transform::from_scale(scale, scale),
            scale,
            logical_width: width as f32,
        };
        frame
            .pixels
            .fill(tiny_skia::Color::from_rgba8(BG[0], BG[1], BG[2], 255));
        let l = self.layout(width);
        let pos = |x: f32, y: f32| (x + l.x, y - self.scroll);
        let txt = |frame: &mut Canvas, value: &str, x, y, style: TextStyle| {
            let (x, y) = pos(x, y);
            label(frame, value, x, y, style);
        };
        txt(
            &mut frame,
            "Mochi",
            0.0,
            22.0,
            TextStyle::ui(17.0, 600, INK),
        );
        txt(
            &mut frame,
            env!("CARGO_PKG_VERSION"),
            61.0,
            27.0,
            TextStyle::ui(12.0, 400, DIM),
        );
        for (y, h) in [(62.0, 244.0), (324.0, 248.0)] {
            rounded(
                &mut frame,
                BoxRect::new(l.x, y - self.scroll, l.w, h),
                14.0,
                CARD_COLOR,
            );
        }
        txt(
            &mut frame,
            &t("General"),
            18.0,
            77.0,
            TextStyle::ui(13.0, 600, INK),
        );
        txt(
            &mut frame,
            &t("AirDrop (Linux)"),
            18.0,
            339.0,
            TextStyle::ui(13.0, 600, INK),
        );
        for (title, y) in [
            ("Open on hover", 111.0),
            ("Language", 153.0),
            ("Main pill", 195.0),
            ("Keep Awake", 221.0),
            ("Device name", 399.0),
            ("Save received files to", 447.0),
        ] {
            let p = pos(18.0, y);
            text::fitted(
                &mut frame.pixels,
                scale,
                &t(title),
                p,
                TextStyle::ui(12.5, 400, DIM),
                125.0,
            );
        }
        txt(
            &mut frame,
            &t("Your device name and incoming file folder."),
            18.0,
            365.0,
            TextStyle::ui(12.0, 400, DIM),
        );
        text::fitted(
            &mut frame.pixels,
            scale,
            &t("Show in notch"),
            pos(18.0, 237.0),
            TextStyle::ui(9.0, 400, DIM),
            125.0,
        );
        let frame_rect = |r: BoxRect| BoxRect {
            y: r.y - self.scroll,
            ..r
        };
        for (control, rect) in l.controls() {
            let rect = frame_rect(rect);
            let focused = self.focus == Some(control);
            match control {
                Control::Hover | Control::ShowKeepAwake => {
                    let enabled = if control == Control::Hover {
                        self.saved.open_on_hover
                    } else {
                        self.saved.show_keep_awake
                    };
                    rounded(&mut frame, rect, 10.0, if enabled { GREEN } else { BUTTON });
                    dot(
                        &mut frame,
                        rect.x + if enabled { 26.0 } else { 10.0 },
                        rect.y + 10.0,
                        8.0,
                        INK,
                    );
                }
                Control::Name | Control::Folder => {
                    let field = if control == Control::Name {
                        &self.name
                    } else {
                        &self.folder
                    };
                    let alternate = if control == Control::Name {
                        "Mochi"
                    } else {
                        "Default: ~/Downloads"
                    };
                    self.draw_field(&mut frame, rect, field, focused, alternate);
                }
                item => {
                    let primary = item == Control::SaveAirDrop;
                    let value = match item {
                        Control::Main => self.saved.main_name.to_owned() + "  ▾",
                        Control::Language => {
                            let lang = LANGUAGES
                                .iter()
                                .find(|(key, _)| *key == self.saved.language)
                                .unwrap_or(&LANGUAGES[0]);
                            t(lang.1) + "  ▾"
                        }
                        Control::SaveAirDrop => t("Save AirDrop preferences"),
                        Control::ResetPosition => t("Reset island position"),
                        Control::Close => "×".to_owned(),
                        _ => unreachable!(),
                    };
                    rounded(
                        &mut frame,
                        rect,
                        15.0,
                        if primary {
                            INK
                        } else if focused {
                            [0x35, 0x39, 0x41]
                        } else {
                            BUTTON
                        },
                    );
                    text::fitted(
                        &mut frame.pixels,
                        scale,
                        &value,
                        (rect.x + 12.0, rect.y + 5.0),
                        TextStyle::ui(12.5, 500, if primary { BG } else { INK }),
                        rect.w - 22.0,
                    );
                }
            }
        }
        text::fitted(
            &mut frame.pixels,
            scale,
            &self.feedback,
            pos(18.0, 539.0),
            TextStyle::ui(
                11.5,
                400,
                if self.failed { [0xff, 0x95, 0x9e] } else { DIM },
            ),
            l.w - 36.0,
        );
        if let Some(menu) = self.menu {
            let opts = self.menu_options(menu, width);
            if let (Some((_, first, _)), Some((_, last, _))) = (opts.first(), opts.last()) {
                rounded(
                    &mut frame,
                    frame_rect(BoxRect::new(
                        first.x - 3.0,
                        first.y - 3.0,
                        first.w + 6.0,
                        last.y - first.y + last.h + 6.0,
                    )),
                    10.0,
                    [0x3b, 0x3d, 0x45],
                );
            }
            for (i, (_, rect, value)) in opts.into_iter().enumerate() {
                let rect = frame_rect(rect);
                rounded(
                    &mut frame,
                    rect,
                    5.0,
                    if i == self.menu_index {
                        [0x44, 0x4b, 0x56]
                    } else {
                        BUTTON
                    },
                );
                text::fitted(
                    &mut frame.pixels,
                    scale,
                    &t(value),
                    (rect.x + 10.0, rect.y + 3.0),
                    TextStyle::ui(12.0, 500, INK),
                    rect.w - 18.0,
                );
            }
        }
        Some(frame.pixels)
    }

    fn draw_field(
        &self,
        frame: &mut Canvas,
        r: BoxRect,
        field: &Field,
        focused: bool,
        placeholder: &str,
    ) {
        rounded(
            frame,
            r,
            7.0,
            if focused { [0x5b, 0x69, 0x7a] } else { BUTTON },
        );
        let inner = BoxRect::new(r.x + 1.0, r.y + 1.0, r.w - 2.0, r.h - 2.0);
        rounded(
            frame,
            inner,
            6.0,
            if focused && field.all {
                [0x42, 0x59, 0x81]
            } else {
                BG
            },
        );
        let max = r.w - 20.0;
        let style = TextStyle::ui(12.5, 400, if field.value.is_empty() { DIM } else { INK });
        let mut start = 0;
        // Keep the edit point visible in a long folder path.
        if focused && !field.all && field.caret != 0 {
            let prefix = &field.value[..field.caret];
            let chars = prefix
                .char_indices()
                .map(|(pos, _)| pos)
                .collect::<Vec<_>>();
            let mut lo = 0;
            let mut hi = chars.len() - 1;
            while lo < hi {
                let mid = (lo + hi) / 2;
                if text::fits(&prefix[chars[mid]..], style, max, frame.scale) {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }
            start = chars[lo];
        }
        let text = if field.value.is_empty() {
            placeholder
        } else {
            &field.value[start..]
        };
        text::fitted(
            &mut frame.pixels,
            frame.scale,
            text,
            (r.x + 10.0, r.y + 6.0),
            style,
            max,
        );
        if focused && !field.all {
            let x = text::width(&field.value[start..field.caret], style, frame.scale).min(max);
            rounded(
                frame,
                BoxRect::new(r.x + 10.0 + x, r.y + 6.0, 1.0, 17.0),
                0.0,
                INK,
            );
        }
    }
}

struct Layout {
    x: f32,
    w: f32,
}

impl Layout {
    fn controls(&self) -> [(Control, BoxRect); 9] {
        let row = |left: f32, y, w, h| BoxRect::new(self.x + left, y, w, h);
        [
            (Control::Hover, row(147.0, 109.0, 36.0, 20.0)),
            (Control::Language, row(147.0, 149.0, self.w - 166.0, 30.0)),
            (Control::Main, row(147.0, 191.0, self.w - 166.0, 30.0)),
            (Control::ShowKeepAwake, row(147.0, 225.0, 36.0, 20.0)),
            (Control::ResetPosition, row(18.0, 253.0, 176.0, 30.0)),
            (Control::Name, row(147.0, 391.0, self.w - 166.0, 31.0)),
            (Control::Folder, row(147.0, 439.0, self.w - 166.0, 31.0)),
            (Control::SaveAirDrop, row(18.0, 493.0, 195.0, 30.0)),
            (Control::Close, row(self.w - 33.0, 16.0, 33.0, 30.0)),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_edit_at_utf8_boundaries_and_reject_controls() {
        let mut field = Field::new("北京テスト".into());
        field.key(Key::Left);
        field.key(Key::Backspace);
        field.insert("丸", 48);
        assert_eq!(field.value, "北京テ丸ト");
        field.key(Key::SelectAll);
        field.insert("Hi\n", 48);
        assert_eq!(field.value, "北京テ丸ト");
        field.insert("Mochi", 48);
        assert_eq!(field.value, "Mochi");
    }

    #[test]
    fn menu_persists_settings_and_resize_keeps_controls_interactive() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().to_path_buf();
        let mut view = View::new(Store::in_config(config.clone()).unwrap());
        assert_eq!(view.hit(560, 176.0, 116.0), Some(Control::Hover));
        view.click(Control::Hover);
        assert_eq!(view.hit(560, 176.0, 235.0), Some(Control::ShowKeepAwake));
        view.click(Control::ShowKeepAwake);
        view.click(Control::Main);
        view.click(Control::SelectMain(3));
        view.click(Control::Name);
        view.key(Key::SelectAll, 680);
        view.input("Rust Mochi");
        view.key(Key::Enter, 680);
        let loaded = Store::in_config(config).unwrap().load();
        assert!(loaded.open_on_hover);
        assert!(!loaded.show_keep_awake);
        assert_eq!(loaded.main_id, "agent_codex");
        assert_eq!(loaded.airdrop_name, "Rust Mochi");
        assert!(view.render(460, 480, 1.25).is_some());
        view.scroll(200.0, 480);
        assert_eq!(view.hit(460, 60.0, 379.0), Some(Control::SaveAirDrop));
    }
}
