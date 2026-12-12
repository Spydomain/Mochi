//! The legacy system font and code-font stacks, shaped and rasterized in Rust.

use std::cell::RefCell;

use cosmic_text::{
    Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache, Weight, Wrap,
    fontdb::Query,
};
use tiny_skia::Pixmap;

struct Fonts {
    system: FontSystem,
    raster: SwashCache,
}

thread_local! {
    static FONTS: RefCell<Fonts> = RefCell::new(Fonts::new());
}

impl Fonts {
    fn new() -> Self {
        let mut system = FontSystem::new();
        // Noto Sans is the current Linux island's system-ui match on Niri.
        // Keep the published Windows stack first on that platform, too.
        let sans = if cfg!(target_os = "windows") {
            &["Segoe UI Variable Text", "Segoe UI", "Noto Sans"][..]
        } else if cfg!(target_os = "macos") {
            &[
                ".AppleSystemUIFont",
                "SF Pro Text",
                "Helvetica Neue",
                "Noto Sans",
            ][..]
        } else {
            &[
                "Noto Sans",
                "Adwaita Sans",
                "DejaVu Sans",
                "Liberation Sans",
            ][..]
        };
        let mono = [
            "Cascadia Mono",
            "Consolas",
            "Noto Sans Mono",
            "DejaVu Sans Mono",
            "Liberation Mono",
        ];
        if let Some(name) = first_family(&system, sans) {
            system.db_mut().set_sans_serif_family(name);
        }
        if let Some(name) = first_family(&system, &mono) {
            system.db_mut().set_monospace_family(name);
        }
        Self {
            system,
            raster: SwashCache::new(),
        }
    }
}

fn first_family<'a>(system: &FontSystem, names: &'a [&'a str]) -> Option<&'a str> {
    names.iter().copied().find(|name| {
        system
            .db()
            .query(&Query {
                families: &[Family::Name(name)],
                ..Query::default()
            })
            .is_some()
    })
}

pub(crate) fn can_show_approval_text() -> bool {
    FONTS.with_borrow(|fonts| {
        [Family::SansSerif, Family::Monospace].iter().all(|family| {
            fonts
                .system
                .db()
                .query(&Query {
                    families: &[*family],
                    ..Query::default()
                })
                .is_some()
        })
    })
}

#[derive(Clone, Copy)]
pub(crate) struct TextStyle {
    pub size: f32,
    pub weight: u16,
    pub monospace: bool,
    pub rgb: [u8; 3],
}

impl TextStyle {
    pub const fn ui(size: f32, weight: u16, rgb: [u8; 3]) -> Self {
        Self {
            size,
            weight,
            monospace: false,
            rgb,
        }
    }

    pub const fn code(size: f32, rgb: [u8; 3]) -> Self {
        Self {
            size,
            weight: 400,
            monospace: true,
            rgb,
        }
    }
}

pub(crate) fn label(
    pixels: &mut Pixmap,
    scale: f32,
    text: &str,
    position: (f32, f32),
    style: TextStyle,
) {
    draw_label(pixels, scale, text, position, style, None);
}

pub(crate) fn fitted(
    pixels: &mut Pixmap,
    scale: f32,
    text: &str,
    position: (f32, f32),
    style: TextStyle,
    width: f32,
) {
    if width > 0.0 {
        draw_label(pixels, scale, text, position, style, Some(width));
    }
}

pub(crate) fn fits(text: &str, style: TextStyle, width: f32, scale: f32) -> bool {
    FONTS.with_borrow_mut(|fonts| {
        let size = style.size * scale;
        let mut buffer = Buffer::new(&mut fonts.system, Metrics::new(size, size * 1.35));
        let mut buffer = buffer.borrow_with(&mut fonts.system);
        buffer.set_wrap(Wrap::None);
        let family = if style.monospace {
            Family::Monospace
        } else {
            Family::SansSerif
        };
        let attrs = Attrs::new().family(family).weight(Weight(style.weight));
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        let mut lines = buffer.layout_runs();
        lines.next().is_some_and(|line| {
            line.line_w + 2.0 * scale <= width * scale
                && !line.glyphs.is_empty()
                && line.glyphs.iter().all(|glyph| glyph.glyph_id != 0)
        }) && lines.next().is_none()
    })
}

pub(crate) fn width(text: &str, style: TextStyle, scale: f32) -> f32 {
    FONTS.with_borrow_mut(|fonts| {
        let size = style.size * scale;
        let mut buffer = Buffer::new(&mut fonts.system, Metrics::new(size, size * 1.35));
        let mut buffer = buffer.borrow_with(&mut fonts.system);
        buffer.set_wrap(Wrap::None);
        let attrs = Attrs::new()
            .family(Family::SansSerif)
            .weight(Weight(style.weight));
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        buffer
            .layout_runs()
            .map(|line| line.line_w)
            .fold(0.0, f32::max)
            / scale
    })
}

fn draw_label(
    pixels: &mut Pixmap,
    scale: f32,
    text: &str,
    position: (f32, f32),
    style: TextStyle,
    logical_width: Option<f32>,
) {
    FONTS.with_borrow_mut(|fonts| {
        let size = style.size * scale;
        let mut buffer = Buffer::new(&mut fonts.system, Metrics::new(size, size * 1.35));
        let mut buffer = buffer.borrow_with(&mut fonts.system);
        buffer.set_wrap(Wrap::None);
        let family = if style.monospace {
            Family::Monospace
        } else {
            Family::SansSerif
        };
        let attrs = Attrs::new().family(family).weight(Weight(style.weight));
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        if let Some(max) = logical_width.map(|width| width * scale) {
            let too_wide = |buffer: &Buffer| buffer.layout_runs().any(|line| line.line_w > max);
            if too_wide(&buffer) {
                let mut breaks = text.char_indices().map(|(pos, _)| pos).collect::<Vec<_>>();
                breaks.push(text.len());
                let mut low = 0;
                let mut high = breaks.len() - 1;
                while low < high {
                    let mid = (low + high).div_ceil(2);
                    let clipped = format!("{}…", &text[..breaks[mid]]);
                    buffer.set_text(&clipped, &attrs, Shaping::Advanced, None);
                    if too_wide(&buffer) {
                        high = mid - 1;
                    } else {
                        low = mid;
                    }
                }
                let clipped = format!("{}…", &text[..breaks[low]]);
                buffer.set_text(&clipped, &attrs, Shaping::Advanced, None);
                if too_wide(&buffer) {
                    return;
                }
            }
        }
        let [r, g, b] = style.rgb;
        let (x, y) = (
            (position.0 * scale).round() as i32,
            (position.1 * scale).round() as i32,
        );
        let (width, height) = (pixels.width() as i32, pixels.height() as i32);
        let clip = logical_width.map_or(width, |max| {
            width.min(x.saturating_add((max * scale).floor() as i32))
        });
        let target = pixels.data_mut();
        buffer.draw(
            &mut fonts.raster,
            Color::rgb(r, g, b),
            |px, py, w, h, color| {
                let (left, top) = (x.saturating_add(px), y.saturating_add(py));
                let (right, bottom) = (
                    left.saturating_add(w as i32).min(clip),
                    top.saturating_add(h as i32).min(height),
                );
                for iy in top.max(0)..bottom {
                    for ix in left.max(0).max(if logical_width.is_some() { x } else { 0 })..right {
                        let index = ((iy * width + ix) * 4) as usize;
                        blend(&mut target[index..index + 4], color);
                    }
                }
            },
        );
    });
}

fn blend(dst: &mut [u8], color: Color) {
    let a = u32::from(color.a());
    let inv = 255 - a;
    for (dst, src) in dst[..3].iter_mut().zip([color.r(), color.g(), color.b()]) {
        *dst = ((u32::from(src) * a + u32::from(*dst) * inv + 127) / 255) as u8;
    }
    dst[3] = (a + (u32::from(dst[3]) * inv + 127) / 255) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glyph_alpha_is_composited_into_a_premultiplied_buffer() {
        let mut dst = [0; 4];
        blend(&mut dst, Color::rgba(255, 200, 50, 128));
        assert_eq!(dst, [128, 100, 25, 128]);
        blend(&mut dst, Color::rgb(15, 20, 25));
        assert_eq!(dst, [15, 20, 25, 255]);
    }
}
