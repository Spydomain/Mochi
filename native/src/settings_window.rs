//! Normal xdg-shell Settings window. No WebView, hidden browser process,
//! input injection or shortcut registration.

use std::{error::Error, fs::File, os::unix::fs::FileExt};

use mochi_native::{
    settings::Store,
    settings_view::{Control, Key, MIN_SIZE, SIZE, View},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat,
        wl_shm, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::{
    wp::{
        fractional_scale::v1::client::{wp_fractional_scale_manager_v1, wp_fractional_scale_v1},
        viewporter::client::{wp_viewport, wp_viewporter},
    },
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
};
use xkbcommon_rs::{Context, Keymap, KeymapFormat, State, xkb_state::StateComponent};
use xkeysym::Keysym;

struct Window {
    view: View,
    surface: wl_surface::WlSurface,
    shm: wl_shm::WlShm,
    xdg: xdg_surface::XdgSurface,
    top: xdg_toplevel::XdgToplevel,
    viewport: Option<wp_viewport::WpViewport>,
    seat: Option<(u32, wl_seat::WlSeat)>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    keymap: Option<State>,
    pointer_at: Option<(f64, f64)>,
    keyboard_focus: bool,
    pressed: Option<Control>,
    logical: (u32, u32),
    resize: (i32, i32),
    scale: i32,
    fractional: Option<u32>,
    title: String,
    configured: bool,
    pending_frame: bool,
    dirty: bool,
    done: bool,
    smoke: bool,
    presented: bool,
    keymap_checked: bool,
}

pub fn run(smoke: bool) -> Result<(), Box<dyn Error>> {
    let store = Store::for_user().ok_or("No native settings directory is available")?;
    let view = View::new(store);
    let title = mochi_i18n::t("Settings — Mochi");
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<Window>(&conn)?;
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 4..=6, ())?;
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ())?;
    let shell: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=6, ())?;
    let surface = compositor.create_surface(&qh, ());
    let xdg = shell.get_xdg_surface(&surface, &qh, ());
    let top = xdg.get_toplevel(&qh, ());
    top.set_app_id("mochi-native-settings".into());
    top.set_title(title.clone());
    top.set_min_size(MIN_SIZE.0 as i32, MIN_SIZE.1 as i32);
    let viewporter = globals
        .bind::<wp_viewporter::WpViewporter, _, _>(&qh, 1..=1, ())
        .ok();
    let fractional = globals
        .bind::<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, ())
        .ok();
    let (viewport, fractional_surface) = match (viewporter, fractional) {
        (Some(v), Some(f)) => (
            Some(v.get_viewport(&surface, &qh, ())),
            Some(f.get_fractional_scale(&surface, &qh, ())),
        ),
        _ => (None, None),
    };
    let mut app = Window {
        view,
        surface,
        shm,
        xdg,
        top,
        viewport,
        seat: None,
        pointer: None,
        keyboard: None,
        keymap: None,
        pointer_at: None,
        keyboard_focus: false,
        pressed: None,
        logical: SIZE,
        resize: (0, 0),
        scale: 1,
        fractional: None,
        title,
        configured: false,
        pending_frame: false,
        dirty: true,
        smoke,
        done: false,
        presented: false,
        keymap_checked: false,
    };
    globals.contents().with_list(|list| {
        if let Some(seat) = list.iter().find(|g| g.interface == "wl_seat") {
            app.bind_seat(globals.registry(), seat.name, seat.version, &qh);
        }
    });
    // xdg-shell sends a configure before we attach the first pixel buffer.
    app.surface.commit();
    while !app.done {
        if app.configured && app.dirty && !app.pending_frame {
            app.draw(&qh)?;
        }
        queue.blocking_dispatch(&mut app)?;
        if smoke && app.presented && (app.keyboard.is_none() || app.keymap_checked) {
            if app.keyboard.is_some() && app.keymap.is_none() {
                return Err("Could not read the compositor's keyboard map".into());
            }
            app.done = true;
        }
    }
    if smoke && !app.presented {
        return Err("Settings closed before presenting a frame".into());
    }
    if smoke {
        println!("Mochi rendered its native Settings window.");
        if app.keymap.is_some() {
            println!("Mochi loaded the compositor's keyboard map.");
        }
    }
    app.top.destroy();
    app.xdg.destroy();
    if let Some(viewport) = app.viewport {
        viewport.destroy();
    }
    if let Some(fractional_surface) = fractional_surface {
        fractional_surface.destroy();
    }
    app.surface.destroy();
    conn.flush()?;
    Ok(())
}

impl Window {
    fn bind_seat(
        &mut self,
        registry: &wl_registry::WlRegistry,
        id: u32,
        version: u32,
        qh: &QueueHandle<Self>,
    ) {
        if self.seat.is_none() {
            self.seat = Some((id, registry.bind(id, version.min(7), qh, ())));
        }
    }

    fn drop_keyboard(&mut self) {
        if let Some(k) = self.keyboard.take().filter(|k| k.version() >= 3) {
            k.release();
        }
        self.keymap = None;
        self.keyboard_focus = false;
    }

    fn drop_pointer(&mut self) {
        if let Some(p) = self.pointer.take().filter(|p| p.version() >= 3) {
            p.release();
        }
        self.pointer_at = None;
        self.pressed = None;
    }

    fn draw(&mut self, qh: &QueueHandle<Self>) -> Result<(), Box<dyn Error>> {
        let (width, height) = self.logical;
        let scale = self
            .fractional
            .map_or(self.scale as f32, |s| s as f32 / 120.0);
        let frame = self
            .view
            .render(width, height, scale)
            .ok_or("Could not allocate a Settings frame")?;
        let buffer = crate::wayland::upload(&self.shm, qh, &frame)?;
        if let Some(viewport) = &self.viewport {
            viewport.set_destination(width as i32, height as i32);
        } else {
            self.surface.set_buffer_scale(self.scale);
        }
        self.xdg
            .set_window_geometry(0, 0, width as i32, height as i32);
        let title = mochi_i18n::t("Settings — Mochi");
        if self.title != title {
            self.top.set_title(title.clone());
            self.title = title;
        }
        self.surface.attach(Some(&buffer), 0, 0);
        self.surface
            .damage_buffer(0, 0, frame.width() as i32, frame.height() as i32);
        self.surface.frame(qh, ());
        self.surface.commit();
        self.pending_frame = true;
        self.dirty = false;
        Ok(())
    }

    fn key(&mut self, key: u32) {
        let Some(map) = &self.keymap else { return };
        let code = key.saturating_add(8); // Wayland sends evdev codes.
        let mods = |name| {
            map.mod_name_is_active(name, StateComponent::MODS_EFFECTIVE)
                .unwrap_or(false)
        };
        let cmd = match map.key_get_one_sym(code) {
            Some(Keysym::Escape) => Some(Key::Escape),
            Some(Keysym::Tab | Keysym::ISO_Left_Tab) => Some(Key::Tab {
                reverse: mods("Shift"),
            }),
            Some(Keysym::Return | Keysym::KP_Enter) => Some(Key::Enter),
            Some(Keysym::Left | Keysym::Up) => Some(Key::Left),
            Some(Keysym::Right | Keysym::Down) => Some(Key::Right),
            Some(Keysym::Home) => Some(Key::Home),
            Some(Keysym::End) => Some(Key::End),
            Some(Keysym::BackSpace) => Some(Key::Backspace),
            Some(Keysym::Delete) => Some(Key::Delete),
            Some(Keysym::a | Keysym::A) if mods("Control") => Some(Key::SelectAll),
            _ => None,
        };
        if let Some(cmd) = cmd {
            self.done |= self.view.key(cmd, self.logical.1);
        } else if !mods("Control")
            && !mods("Mod4")
            && let Some(bytes) = map.key_get_utf8(code)
            && let Ok(text) = std::str::from_utf8(&bytes)
        {
            if text.trim_end_matches('\0') == " " {
                self.done |= self.view.space(self.logical.1);
            } else {
                self.view.input(text.trim_end_matches('\0'));
            }
        }
        self.dirty = true;
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Window {
    fn event(
        _: &mut Self,
        shell: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            shell.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Window {
    fn event(
        state: &mut Self,
        xdg: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg.ack_configure(serial);
            let (w, h) = state.resize;
            let size = |offered: i32, default| {
                if offered > 0 {
                    (offered as u32).min(3072)
                } else {
                    default
                }
            };
            state.logical = (size(w, state.logical.0), size(h, state.logical.1));
            state.view.scroll(0.0, state.logical.1);
            state.configured = true;
            state.dirty = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Window {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => state.resize = (width, height),
            xdg_toplevel::Event::Close => state.done = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for Window {
    fn event(
        state: &mut Self,
        _: &wl_surface::WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_surface::Event::PreferredBufferScale { factor } = event {
            state.scale = factor.clamp(1, 4);
            state.dirty = true;
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for Window {
    fn event(
        state: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            state.fractional = Some(scale.clamp(120, 480));
            state.dirty = true;
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Window {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.pending_frame = false;
            state.presented = true;
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for Window {
    fn event(
        _: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            buffer.destroy();
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Window {
    fn event(
        state: &mut Self,
        r: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_seat" => state.bind_seat(r, name, version, qh),
            wl_registry::Event::GlobalRemove { name }
                if state.seat.as_ref().is_some_and(|s| s.0 == name) =>
            {
                state.drop_keyboard();
                state.drop_pointer();
                if let Some((_, seat)) = state.seat.take().filter(|s| s.1.version() >= 5) {
                    seat.release();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Window {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Keyboard) {
                if state.keyboard.is_none() {
                    state.keyboard = Some(seat.get_keyboard(qh, ()));
                }
            } else {
                state.drop_keyboard();
            }
            if caps.contains(wl_seat::Capability::Pointer) {
                if state.pointer.is_none() {
                    state.pointer = Some(seat.get_pointer(qh, ()));
                }
            } else {
                state.drop_pointer();
            }
        }
    }
}

fn parse_keymap(fd: std::os::fd::OwnedFd, size: u32) -> Option<State> {
    if size == 0 || size > 4 * 1024 * 1024 {
        return None;
    }
    let mut bytes = vec![0; size as usize];
    // The compositor may send the same open file description to several
    // clients. Use a positional read, like the protocol's offset-zero mmap,
    // so a previous client can't leave us at EOF and we don't move its cursor.
    File::from(fd).read_exact_at(&mut bytes, 0).ok()?;
    if bytes.pop() != Some(0) {
        return None;
    }
    let text = std::str::from_utf8(&bytes).ok()?;
    // The compositor sends a compiled keymap. Disable filesystem includes.
    let context = Context::new(1u32).ok()?;
    Keymap::new_from_string(context, text, KeymapFormat::TextV1, 0u32)
        .ok()
        .map(State::new)
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Window {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_keyboard::Event;
        match event {
            Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                state.keymap = parse_keymap(fd, size);
                state.keymap_checked = true;
            }
            Event::Keymap { .. } => {
                state.keymap = None;
                state.keymap_checked = true;
            }
            Event::Enter { surface, .. } if surface == state.surface => state.keyboard_focus = true,
            Event::Leave { surface, .. } if surface == state.surface => {
                state.keyboard_focus = false
            }
            Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                if let Some(map) = &mut state.keymap {
                    map.update_mask(
                        mods_depressed,
                        mods_latched,
                        mods_locked,
                        0,
                        0,
                        group as usize,
                    );
                }
            }
            Event::Key {
                key,
                state: WEnum::Value(wl_keyboard::KeyState::Pressed),
                ..
            } if state.keyboard_focus && !state.smoke => state.key(key),
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Window {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_pointer::{ButtonState, Event};
        match event {
            Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } if surface == state.surface => {
                state.pointer_at = Some((surface_x, surface_y));
            }
            Event::Motion {
                surface_x,
                surface_y,
                ..
            } if state.pointer_at.is_some() => {
                state.pointer_at = Some((surface_x, surface_y));
            }
            Event::Leave { surface, .. } if surface == state.surface => {
                state.pointer_at = None;
                state.pressed = None;
            }
            Event::Button {
                button: 0x110,
                state: WEnum::Value(ButtonState::Pressed),
                ..
            } if !state.smoke => {
                state.pressed = state
                    .pointer_at
                    .and_then(|(x, y)| state.view.hit(state.logical.0, x, y));
            }
            Event::Button {
                button: 0x110,
                state: WEnum::Value(ButtonState::Released),
                ..
            } if !state.smoke => {
                if let Some(item) = state.pressed.take()
                    && state
                        .pointer_at
                        .and_then(|(x, y)| state.view.hit(state.logical.0, x, y))
                        == Some(item)
                {
                    state.done |= item == Control::Close;
                    if !state.done {
                        state.view.click(item);
                    }
                    state.dirty = true;
                }
            }
            Event::Axis {
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value,
                ..
            } if state.pointer_at.is_some() => {
                state.view.scroll(value as f32, state.logical.1);
                state.dirty = true;
            }
            _ => {}
        }
    }
}

delegate_noop!(Window: ignore wl_compositor::WlCompositor);
delegate_noop!(Window: ignore wl_shm::WlShm);
delegate_noop!(Window: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Window: ignore wp_viewporter::WpViewporter);
delegate_noop!(Window: ignore wp_viewport::WpViewport);
delegate_noop!(Window: ignore wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn wayland_keymap_reads_shifted_symbols_and_refuses_an_invalid_length() {
        let sample = br#"xkb_keymap {
xkb_keycodes "sample" { minimum = 8; maximum = 255; <AC01> = 38; };
xkb_types "sample" {
    type "TWO_LEVEL" { modifiers = Shift; map[Shift] = Level2; };
};
xkb_compatibility "sample" {};
xkb_symbols "sample" {
    key <AC01> { type = "TWO_LEVEL", [ a, A ] };
};
};"#;
        let fd = || {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(sample).unwrap();
            file.write_all(&[0]).unwrap();
            // Deliberately leave the file offset at EOF, as another Wayland
            // client might. Positional reads must still get the full map.
            file.into()
        };
        assert!(parse_keymap(fd(), sample.len() as u32).is_none());
        let mut mapped = parse_keymap(fd(), sample.len() as u32 + 1).unwrap();
        assert_eq!(mapped.key_get_one_sym(38u32), Some(Keysym::a));
        mapped.update_mask(1, 0, 0, 0, 0, 0);
        assert_eq!(mapped.key_get_one_sym(38u32), Some(Keysym::A));
    }
}
