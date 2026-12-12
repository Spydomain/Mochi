//! A Wayland layer surface using the Rust protocol backend and shm buffers.

use std::{
    error::Error,
    fs::File,
    io::{self, Write},
    os::fd::AsFd,
    path::Path,
    process::{Child, Command},
    time::{Duration, Instant},
};

use mochi_native::{
    Awake, Island, SURFACE_HEIGHT, SURFACE_WIDTH,
    agents::{Board, Decision},
    airdrop_panel::{
        Action as AirAction, Command as AirCommand, Panel as AirPanel, Snapshot as AirSnapshot,
    },
    approval_button, can_show_approval,
    preferences::Preferences,
    recap_panel,
    settings::{Revision, Store},
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{MemfdFlags, memfd_create};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::WaylandError,
    delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::wp::{
    fractional_scale::v1::client::{wp_fractional_scale_manager_v1, wp_fractional_scale_v1},
    viewporter::client::{wp_viewport, wp_viewporter},
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::{airdrop_driver::Driver, awake, recap_driver, relay::Relay, tray};

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const CONSENT_CLICK_GUARD: Duration = Duration::from_millis(600);

#[derive(Debug, Eq, PartialEq)]
enum Click {
    Agent(u64, Decision),
    AirDrop(AirAction),
    Focus(String),
    Awake(Awake),
    Settings,
    DismissRecap,
}

struct Frame {
    agent: Option<u64>,
    consent: Option<String>,
    recap_week: Option<String>,
}

struct AirDrop {
    driver: Driver,
    state: AirSnapshot,
    open: bool,
    page: usize,
    shown: Option<(String, Instant)>,
}

struct Settings {
    store: Store,
    seen: Revision,
    poll_at: Instant,
    child: Option<Child>,
}

struct App {
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    surface: wl_surface::WlSurface,
    layer: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    seat: Option<(u32, wl_seat::WlSeat)>,
    pointer: Option<wl_pointer::WlPointer>,
    pointer_inside: bool,
    pointer_xy: (f64, f64),
    clicked: Option<Click>,
    island: Island,
    board: Board,
    relay: Option<Relay>,
    airdrop: Option<AirDrop>,
    awake: Option<awake::Driver>,
    settings: Option<Settings>,
    tray: Option<tray::Driver>,
    recap: Option<recap_driver::Driver>,
    auto_recap: Option<(Instant, String, mochi_recap::summary::Summary)>,
    mark_recap: Option<String>,
    paused: bool,
    side_by_side: bool,
    width: u32,
    height: u32,
    scale: i32,
    fractional_scale: Option<u32>,
    viewport: Option<wp_viewport::WpViewport>,
    configured: bool,
    dirty: bool,
    awaiting_frame: bool,
    presented: bool,
    smoke: bool,
    done: bool,
}

pub fn run(
    smoke: bool,
    relay_dir: Option<&Path>,
    side_by_side: bool,
    air_ui: Option<bool>,
    show_tray: bool,
    record_history: bool,
) -> Result<(), Box<dyn Error>> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<App>(&conn)?;
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 4..=6, ())?;
    let shm = globals.bind(&qh, 1..=1, ())?;
    let shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 = globals
        .bind(&qh, 1..=4, ())
        .map_err(|_| "the Wayland compositor does not expose layer-shell")?;
    let surface = compositor.create_surface(&qh, ());
    let viewporter = globals
        .bind::<wp_viewporter::WpViewporter, _, _>(&qh, 1..=1, ())
        .ok();
    let fractional = globals
        .bind::<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, ())
        .ok();
    let (viewport, fractional_surface) = match (viewporter, fractional) {
        (Some(viewporter), Some(manager)) => (
            Some(viewporter.get_viewport(&surface, &qh, ())),
            Some(manager.get_fractional_scale(&surface, &qh, ())),
        ),
        _ => (None, None),
    };
    let store = Store::for_user();
    let settings = store.filter(|_| !smoke).map(|store| Settings {
        seen: store.revision(),
        store,
        poll_at: Instant::now(),
        child: None,
    });
    let preferences = settings
        .as_ref()
        .map_or_else(Preferences::load, |s| s.store.load());
    mochi_i18n::set_picked(&preferences.language);
    let tray = if show_tray && !smoke {
        tray::Driver::start()
            .map_err(|error| eprintln!("Mochi: tray unavailable: {error}"))
            .ok()
    } else {
        None
    };
    let recap = if (show_tray || record_history) && !smoke {
        match recap_driver::Driver::start(record_history) {
            Ok(driver) => Some(driver),
            Err(error) => {
                eprintln!("Mochi: could not start recap history: {error}");
                recap_driver::Driver::start(false).ok()
            }
        }
    } else {
        None
    };
    if let Some(recap) = &recap {
        recap.check();
    }
    let airdrop = air_ui
        .map(|control| {
            Driver::start(
                control && !smoke,
                preferences.airdrop_name.clone(),
                preferences.airdrop_directory.clone(),
            )
            .map(|driver| AirDrop {
                driver,
                state: AirSnapshot::default(),
                open: true,
                page: 0,
                shown: None,
            })
        })
        .transpose()?;
    let layer = shell.get_layer_surface(
        &surface,
        None,
        zwlr_layer_shell_v1::Layer::Overlay,
        "mochi-native-preview".into(),
        &qh,
        (),
    );
    place(&layer, &preferences, side_by_side);
    layer.set_size(SURFACE_WIDTH, SURFACE_HEIGHT);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
    surface.commit(); // Configure must arrive before attaching the first buffer.
    let mut app = App {
        compositor,
        shm,
        surface,
        layer,
        seat: None,
        pointer: None,
        pointer_inside: false,
        pointer_xy: (0.0, 0.0),
        clicked: None,
        island: Island::with_preferences(preferences),
        board: Board::default(),
        relay: relay_dir.map(Relay::bind).transpose()?,
        airdrop,
        awake: None,
        settings,
        tray,
        recap,
        auto_recap: None,
        mark_recap: None,
        paused: false,
        side_by_side,
        width: SURFACE_WIDTH,
        height: SURFACE_HEIGHT,
        scale: 1,
        fractional_scale: None,
        viewport,
        configured: false,
        dirty: true,
        awaiting_frame: false,
        presented: false,
        smoke,
        done: false,
    };
    if !smoke {
        app.island.set_awake(Awake::Off);
        globals.contents().with_list(|list| {
            if let Some(seat) = list.iter().find(|entry| entry.interface == "wl_seat") {
                app.bind_seat(globals.registry(), seat.name, seat.version, &qh);
            }
        });
    }
    while !app.done {
        let has_work = app.relay.is_some()
            || app.airdrop.is_some()
            || app.awake.is_some()
            || app.tray.is_some()
            || app.recap.is_some();
        if has_work || app.settings.is_some() {
            app.poll_tray();
            if app.done {
                break;
            }
            app.poll_relay();
            app.poll_airdrop();
            app.poll_awake();
            app.poll_recap();
            app.poll_settings();
            queue.dispatch_pending(&mut app)?;
        } else {
            queue.blocking_dispatch(&mut app)?;
        }
        if !app.done && app.configured && app.dirty && !app.awaiting_frame {
            app.draw(&qh)?;
        }
        if !app.done && (has_work || app.settings.is_some()) {
            wait_tick(&queue, if has_work { 50_000_000 } else { 500_000_000 })?;
        }
    }
    if smoke && app.presented {
        println!("Mochi rendered a native Wayland frame.");
    } else if smoke {
        return Err("the compositor closed the preview before presenting a frame".into());
    }
    app.layer.destroy();
    if let Some(viewport) = app.viewport.take() {
        viewport.destroy();
    }
    if let Some(fractional_surface) = fractional_surface {
        fractional_surface.destroy();
    }
    app.surface.destroy();
    conn.flush()?;
    Ok(())
}

fn place(layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, p: &Preferences, side_by_side: bool) {
    let mut anchor = zwlr_layer_surface_v1::Anchor::Top;
    if p.x.is_some() {
        anchor |= zwlr_layer_surface_v1::Anchor::Left;
    }
    layer.set_anchor(anchor);
    layer.set_margin(
        p.y.unwrap_or(0) + if side_by_side { 44 } else { 0 },
        0,
        0,
        p.x.unwrap_or(0),
    );
}

fn wait_tick(queue: &EventQueue<App>, nanos: i64) -> Result<(), Box<dyn Error>> {
    queue.flush()?;
    // Agent activity needs a fast tick; settings revisions have a slower one.
    if let Some(read) = queue.prepare_read() {
        let fd = read.connection_fd();
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: nanos,
        };
        match poll(&mut [PollFd::new(&fd, PollFlags::IN)], Some(&timeout)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => {}
            Ok(_) => match read.read() {
                Ok(_) => {}
                Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => return Err(err.into()),
            },
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

impl App {
    fn poll_awake(&mut self) {
        if let Some(next) = self.awake.as_mut().and_then(awake::Driver::updated) {
            self.dirty |= self.island.set_awake(next);
            if matches!(next, Awake::Off | Awake::Unavailable) {
                self.awake = None;
            }
        }
    }

    fn toggle_awake(&mut self, state: Awake) {
        if matches!(state, Awake::Hidden | Awake::Pending) {
            return;
        }
        if self.awake.is_none() {
            self.awake = awake::Driver::start()
                .map_err(|error| eprintln!("Mochi: Awake is unavailable: {error}"))
                .ok();
        }
        let requested = self
            .awake
            .as_ref()
            .is_some_and(|awake| awake.request(state != Awake::On));
        if !requested {
            self.awake = None;
        }
        self.dirty |= self.island.set_awake(if requested {
            Awake::Pending
        } else {
            Awake::Unavailable
        });
    }

    fn poll_tray(&mut self) {
        for _ in 0..16 {
            let Some(next) = self.tray.as_ref().and_then(tray::Driver::next) else {
                break;
            };
            match next {
                tray::Action::Open => {
                    self.set_paused(false);
                    self.dismiss_recap();
                    if let Some(airdrop) = &mut self.airdrop {
                        airdrop.open = false;
                    }
                    self.island.set_pinned(true);
                    self.update_approval();
                    self.dirty = true;
                }
                tray::Action::Recap => {
                    self.set_paused(false);
                    if let Some(recap) = &self.recap {
                        recap.open();
                    }
                }
                tray::Action::Settings => {
                    self.set_paused(false);
                    self.open_settings();
                }
                tray::Action::TogglePause => {
                    if self.paused || self.tray.as_ref().is_some_and(tray::Driver::online) {
                        self.set_paused(!self.paused);
                    }
                }
                tray::Action::Quit => {
                    self.done = true;
                    break;
                }
            }
        }
        if self.paused && !self.tray.as_ref().is_some_and(tray::Driver::online) {
            // If the notification area disappears, don't strand an invisible
            // island with no controls that can unpause it.
            self.set_paused(false);
        }
    }

    fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        self.pointer_inside = false;
        self.clicked = None;
        self.island.set_hover(false);
        self.island.set_pinned(false);
        if paused {
            self.dismiss_recap();
            if let Some(relay) = self.relay.as_mut() {
                relay.discard();
            }
            self.board = Board::default();
            self.island.reconcile_focus(&self.board);
        }
        if let Some(recap) = &self.recap {
            if paused {
                recap.discard();
            } else {
                recap.check();
            }
        }
        mochi_airdrop::set_paused(paused);
        if let Some(airdrop) = &mut self.airdrop {
            airdrop.shown = None;
            airdrop.driver.set_paused(paused);
        }
        if let Some(tray) = &self.tray {
            tray.update(paused);
        }
        self.update_approval();
        self.dirty = true;
    }

    fn poll_settings(&mut self) {
        let Some(settings) = self.settings.as_mut() else {
            return;
        };
        let now = Instant::now();
        if now < settings.poll_at {
            return;
        }
        settings.poll_at = now + Duration::from_millis(500);
        if settings
            .child
            .as_mut()
            .is_some_and(|child| child.try_wait().is_ok_and(|s| s.is_some()))
        {
            settings.child = None;
        }
        let next = settings.store.revision();
        if next == settings.seen {
            return;
        }
        settings.seen = next;
        let preferences = settings.store.load();
        mochi_i18n::set_picked(&preferences.language);
        if let Some(tray) = &self.tray {
            tray.update(self.paused);
        }
        place(&self.layer, &preferences, self.side_by_side);
        if let Some(airdrop) = &self.airdrop {
            airdrop.driver.update_preferences(
                preferences.airdrop_name.clone(),
                preferences.airdrop_directory.clone(),
            );
        }
        self.dirty |= self.island.update_preferences(preferences);
    }

    fn open_settings(&mut self) {
        let Some(settings) = self.settings.as_mut() else {
            return;
        };
        if settings
            .child
            .as_mut()
            .is_some_and(|child| child.try_wait().is_ok_and(|s| s.is_none()))
        {
            return;
        }
        match std::env::current_exe().and_then(|exe| Command::new(exe).arg("--settings").spawn()) {
            Ok(child) => settings.child = Some(child),
            Err(error) => eprintln!("Mochi: could not open settings: {error}"),
        }
    }

    fn poll_relay(&mut self) {
        if let Some(relay) = self.relay.as_mut() {
            if self.paused {
                relay.discard();
                return;
            }
            self.dirty |=
                relay.tick_with_recap(&mut self.board, Instant::now(), self.recap.as_ref());
            self.dirty |= self.island.reconcile_focus(&self.board);
        }
        self.update_approval();
    }

    fn dismiss_recap(&mut self) {
        self.mark_recap = None;
        self.auto_recap = None;
        self.dirty |= self.island.dismiss_recap();
    }

    fn recap_quiet(&self) -> bool {
        self.configured
            && !self.paused
            && !self.island.recap_open()
            && recap_panel::fits(self.width, self.height)
            && self.relay.as_ref().and_then(Relay::pending).is_none()
            && self
                .airdrop_panel()
                .is_none_or(|panel| !panel.incoming && !panel.open)
    }

    fn poll_recap(&mut self) {
        if self.island.recap_open() && !recap_panel::fits(self.width, self.height) {
            self.dismiss_recap();
        }
        for _ in 0..4 {
            let Some(next) = self.recap.as_ref().and_then(recap_driver::Driver::next) else {
                break;
            };
            match next {
                recap_driver::ResultView::Manual(data)
                    if !self.paused && recap_panel::fits(self.width, self.height) =>
                {
                    self.auto_recap = None;
                    self.mark_recap = None;
                    if let Some(airdrop) = &mut self.airdrop {
                        airdrop.open = false;
                    }
                    self.island.show_recap(recap_panel::Card(data));
                    self.update_approval();
                    self.dirty = true;
                }
                recap_driver::ResultView::Candidate(week, data)
                    if self.recap_quiet() && self.auto_recap.is_none() =>
                {
                    self.auto_recap =
                        Some((Instant::now() + Duration::from_millis(1500), week, data));
                }
                _ => {}
            }
        }
        if !self.recap_quiet() {
            self.auto_recap = None;
        } else if self
            .auto_recap
            .as_ref()
            .is_some_and(|(at, _, _)| Instant::now() >= *at)
            && let Some((_, week, data)) = self.auto_recap.take()
        {
            self.mark_recap = Some(week);
            self.island.show_recap(recap_panel::Card(Some(data)));
            self.dirty = true;
        }
    }

    fn update_approval(&mut self) {
        let incoming = self.airdrop_panel().is_some_and(|panel| panel.incoming);
        let visible = self.relay.as_ref().and_then(Relay::pending).is_some()
            && !incoming
            && can_show_approval(self.width, self.height);
        self.dirty |= self.island.set_approval(visible);
        let panel_height = self
            .airdrop_panel()
            .filter(|panel| panel.incoming || (panel.open && !visible))
            .map(|panel| panel.height());
        self.dirty |= self.island.set_panel_height(panel_height);
    }

    fn poll_airdrop(&mut self) {
        if let Some(airdrop) = &mut self.airdrop
            && let Some(state) = airdrop.driver.updated()
        {
            if state.incoming.as_ref().map(|r| &r.id)
                != airdrop.state.incoming.as_ref().map(|r| &r.id)
            {
                airdrop.shown = None;
            }
            airdrop.state = state;
            self.dirty = true;
        }
        self.update_approval();
    }

    fn airdrop_panel(&self) -> Option<AirPanel<'_>> {
        if self.paused {
            return None;
        }
        let airdrop = self.airdrop.as_ref()?;
        Some(AirPanel {
            snapshot: &airdrop.state,
            open: airdrop.open && self.height >= 236 && self.width >= 480,
            incoming: airdrop.state.incoming.is_some()
                && self.height >= 182
                && self.width >= 480
                && can_show_approval(self.width, self.height),
            page: airdrop.page,
        })
    }

    fn choice_at_pointer(&self) -> Option<Click> {
        if self.paused {
            return None;
        }
        let panel = self.airdrop_panel();
        if panel.as_ref().is_some_and(|p| p.incoming) {
            let action = panel?.hit_scaled(
                self.width,
                self.pointer_xy.0,
                self.pointer_xy.1,
                self.pixel_scale(),
            )?;
            if let AirAction::Perform(AirCommand::Consent { id, .. }) = &action
                && self
                    .airdrop
                    .as_ref()?
                    .shown
                    .as_ref()
                    .is_some_and(|(key, since)| key == id && since.elapsed() >= CONSENT_CLICK_GUARD)
            {
                return Some(Click::AirDrop(action));
            }
            return None;
        }
        if self.relay.as_ref().and_then(Relay::pending).is_none() {
            if !self.island.expanded() {
                return None;
            }
            if self.island.recap_open() && panel.as_ref().is_none_or(|p| !p.open) {
                return recap_panel::dismiss_at(self.width, self.pointer_xy.0, self.pointer_xy.1)
                    .then_some(Click::DismissRecap);
            }
            return panel
                .and_then(|panel| panel.hit(self.width, self.pointer_xy.0, self.pointer_xy.1))
                .map(Click::AirDrop)
                .or_else(|| {
                    self.island
                        .awake_at(
                            self.width,
                            self.height,
                            self.pointer_xy.0,
                            self.pointer_xy.1,
                        )
                        .map(Click::Awake)
                })
                .or_else(|| {
                    self.island
                        .settings_at(
                            self.width,
                            self.height,
                            self.pointer_xy.0,
                            self.pointer_xy.1,
                        )
                        .then_some(Click::Settings)
                })
                .or_else(|| {
                    self.island
                        .focus_at(
                            self.width,
                            self.height,
                            &self.board,
                            self.pointer_xy.0,
                            self.pointer_xy.1,
                        )
                        .map(Click::Focus)
                });
        }
        let pending = self.relay.as_ref()?.pending()?;
        if !pending.click_ready(Instant::now()) || !can_show_approval(self.width, self.height) {
            return None;
        }
        approval_button(self.width, self.pointer_xy.0, self.pointer_xy.1)
            .map(|choice| Click::Agent(pending.token, choice))
    }

    fn pixel_scale(&self) -> f32 {
        self.fractional_scale
            .map_or(self.scale as f32, |scale| scale as f32 / 120.0)
    }

    fn apply_click(&mut self, clicked: Click) {
        match clicked {
            Click::DismissRecap => self.dismiss_recap(),
            Click::Awake(state) => self.toggle_awake(state),
            Click::AirDrop(AirAction::Settings) | Click::Settings => self.open_settings(),
            Click::Focus(id) => {
                self.island.focus(id);
                self.dirty = true;
            }
            Click::Agent(token, choice) => {
                if let Some(relay) = self.relay.as_mut() {
                    self.dirty |=
                        relay.decide_with_recap(token, choice, Instant::now(), self.recap.as_ref());
                }
            }
            Click::AirDrop(action) => {
                if let Some(airdrop) = self.airdrop.as_mut() {
                    match action {
                        AirAction::Open => airdrop.open = true,
                        AirAction::Done => airdrop.open = false,
                        AirAction::Settings => unreachable!("settings action handled above"),
                        AirAction::Perform(command) => {
                            let _ = airdrop.driver.request(command);
                        }
                    }
                    self.dirty = true;
                }
            }
        }
        self.update_approval();
    }

    fn bind_seat(
        &mut self,
        registry: &wl_registry::WlRegistry,
        name: u32,
        version: u32,
        qh: &QueueHandle<Self>,
    ) {
        if !self.smoke && self.seat.is_none() {
            let seat = registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(7), qh, ());
            self.seat = Some((name, seat));
        }
    }

    fn drop_pointer(&mut self) {
        if let Some(pointer) = self.pointer.take().filter(|pointer| pointer.version() >= 3) {
            pointer.release();
        }
        self.pointer_inside = false;
        self.clicked = None;
        self.dirty |= self.island.set_hover(false);
    }

    fn draw(&mut self, qh: &QueueHandle<Self>) -> Result<(), Box<dyn Error>> {
        let scale = self.pixel_scale();
        let panel = self.airdrop_panel();
        let incoming = panel.as_ref().is_some_and(|panel| panel.incoming);
        let request = self
            .relay
            .as_ref()
            .and_then(Relay::pending)
            .filter(|_| !incoming && can_show_approval(self.width, self.height));
        let consent = panel
            .as_ref()
            .filter(|panel| panel.incoming)
            .and_then(|panel| panel.snapshot.incoming.as_ref())
            .map(|item| item.id.clone());
        let recap_week = (self.island.recap_open()
            && request.is_none()
            && panel.as_ref().is_none_or(|p| !p.open && !p.incoming))
        .then(|| self.mark_recap.clone())
        .flatten();
        let frame = if self.paused {
            tiny_skia::Pixmap::new(
                (self.width as f32 * scale).round() as u32,
                (self.height as f32 * scale).round() as u32,
            )
        } else {
            self.island.render_content(
                self.width,
                self.height,
                scale,
                Some(&self.board),
                request.map(|p| &p.preview),
                panel,
            )
        }
        .ok_or("could not allocate the island")?;
        let (width, height) = (frame.width(), frame.height());
        let buffer = upload(&self.shm, qh, &frame)?;
        let region = self.compositor.create_region(qh, ());
        if !self.smoke && !self.paused {
            for (x, y, w, h) in self.island.input_rects(self.width, self.height) {
                region.add(x, y, w, h);
            }
        }
        self.surface.set_input_region(Some(&region));
        region.destroy();
        if let Some(viewport) = &self.viewport {
            self.surface.set_buffer_scale(1);
            viewport.set_destination(self.width as i32, self.height as i32);
        } else {
            self.surface.set_buffer_scale(self.scale);
        }
        self.surface.attach(Some(&buffer), 0, 0);
        self.surface
            .damage_buffer(0, 0, width as i32, height as i32);
        if !self.paused {
            self.surface.frame(
                qh,
                Frame {
                    agent: request.map(|p| p.token),
                    consent,
                    recap_week,
                },
            );
        }
        self.surface.commit();
        self.dirty = false;
        self.awaiting_frame = !self.paused;
        Ok(())
    }
}

pub(crate) fn upload<T>(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<T>,
    frame: &tiny_skia::Pixmap,
) -> Result<wl_buffer::WlBuffer, Box<dyn Error>>
where
    T: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ()> + 'static,
{
    let (width, height) = (frame.width(), frame.height());
    let map = argb_bytes(frame.data());
    let mut file = File::from(memfd_create(c"mochi-frame", MemfdFlags::CLOEXEC)?);
    file.set_len(map.len() as u64)?;
    file.write_all(&map)?;
    let pool = shm.create_pool(file.as_fd(), map.len() as i32, qh, ());
    let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        (width * 4) as i32,
        wl_shm::Format::Argb8888,
        qh,
        (),
    );
    pool.destroy();
    Ok(buffer)
}

fn argb_bytes(rgba: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(rgba.len());
    let (pixels, remainder) = rgba.as_chunks::<4>();
    debug_assert!(remainder.is_empty());
    for p in pixels {
        // tiny-skia stores premultiplied RGBA; wl_shm expects a native-endian
        // word with alpha in its most significant byte.
        result.extend_from_slice(&u32::from_be_bytes([p[3], p[0], p[1], p[2]]).to_ne_bytes());
    }
    result
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for App {
    fn event(
        state: &mut Self,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_layer_surface_v1::Event;
        match event {
            Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                state.width = if width == 0 {
                    SURFACE_WIDTH
                } else {
                    width.min(SURFACE_WIDTH)
                };
                state.height = if height == 0 {
                    SURFACE_HEIGHT
                } else {
                    height.min(SURFACE_HEIGHT)
                };
                state.configured = true;
                state.dirty = true;
                state.update_approval();
            }
            Event::Closed => state.done = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for App {
    fn event(
        state: &mut Self,
        _: &wl_surface::WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_surface::Event::PreferredBufferScale { factor } = event {
            let scale = factor.clamp(1, 4);
            state.dirty |= state.scale != scale;
            state.scale = scale;
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            let scale = scale.clamp(120, 480);
            state.dirty |= state.fractional_scale != Some(scale);
            state.fractional_scale = Some(scale);
        }
    }
}

impl Dispatch<wl_callback::WlCallback, Frame> for App {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        frame: &Frame,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.awaiting_frame = false;
            state.presented = true;
            state.done |= state.smoke;
            if let (Some(token), Some(relay)) = (frame.agent, state.relay.as_mut()) {
                relay.presented(token, Instant::now());
            }
            if frame.recap_week.is_some()
                && frame.recap_week == state.mark_recap
                && let (Some(week), Some(recap)) = (state.mark_recap.take(), state.recap.as_ref())
            {
                recap.shown(week);
            }
            if let (Some(id), Some(airdrop)) = (&frame.consent, state.airdrop.as_mut())
                && airdrop.shown.as_ref().is_none_or(|(shown, _)| shown != id)
                && airdrop
                    .state
                    .incoming
                    .as_ref()
                    .is_some_and(|request| &request.id == id)
            {
                airdrop.shown = Some((id.clone(), Instant::now()));
            }
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for App {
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

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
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
            } if interface == "wl_seat" => {
                state.bind_seat(registry, name, version, qh);
            }
            wl_registry::Event::GlobalRemove { name }
                if state.seat.as_ref().is_some_and(|(id, _)| *id == name) =>
            {
                state.drop_pointer();
                if let Some((_, seat)) = state.seat.take().filter(|(_, seat)| seat.version() >= 5) {
                    seat.release();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for App {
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

impl Dispatch<wl_pointer::WlPointer, ()> for App {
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
                state.pointer_inside = true;
                state.pointer_xy = (surface_x, surface_y);
                let opened = state.island.set_hover(true);
                if opened && let Some(recap) = &state.recap {
                    recap.check();
                }
                state.dirty |= opened;
            }
            Event::Motion {
                surface_x,
                surface_y,
                ..
            } if state.pointer_inside => {
                state.pointer_xy = (surface_x, surface_y);
            }
            Event::Leave { surface, .. } if surface == state.surface => {
                state.pointer_inside = false;
                state.clicked = None;
                state.dirty |= state.island.set_hover(false);
            }
            Event::Button {
                button,
                state: WEnum::Value(ButtonState::Pressed),
                ..
            } if state.pointer_inside => match button {
                BTN_LEFT => {
                    state.clicked = state.choice_at_pointer();
                    if state.clicked.is_none()
                        && !state.island.recap_open()
                        && state.relay.as_ref().and_then(Relay::pending).is_none()
                        && state.airdrop_panel().is_none_or(|p| !p.open && !p.incoming)
                    {
                        state.island.toggle_pin();
                        if state.island.expanded()
                            && let Some(recap) = &state.recap
                        {
                            recap.check();
                        }
                        state.dirty = true;
                    }
                }
                BTN_RIGHT => state.done = true,
                _ => {}
            },
            Event::Button {
                button: BTN_LEFT,
                state: WEnum::Value(ButtonState::Released),
                ..
            } => {
                if let Some(clicked) = state.clicked.take()
                    && state.choice_at_pointer().as_ref() == Some(&clicked)
                {
                    state.apply_click(clicked);
                }
            }
            Event::Axis {
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value,
                ..
            } if state.pointer_inside
                && state
                    .airdrop_panel()
                    .is_some_and(|panel| panel.open && !panel.incoming) =>
            {
                if let Some(airdrop) = state.airdrop.as_mut() {
                    let last = airdrop.state.peers.len().saturating_sub(1) / 2;
                    let page = if value > 0.0 {
                        airdrop.page.saturating_add(1).min(last)
                    } else {
                        airdrop.page.saturating_sub(1)
                    };
                    state.dirty |= page != airdrop.page;
                    airdrop.page = page;
                }
            }
            Event::Axis {
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value,
                ..
            } if state.pointer_inside && value != 0.0 => {
                state.dirty |= state.island.scroll_steps(&state.board, value > 0.0);
            }
            _ => {}
        }
    }
}

delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wl_region::WlRegion);
delegate_noop!(App: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(App: ignore wp_viewporter::WpViewporter);
delegate_noop!(App: ignore wp_viewport::WpViewport);
delegate_noop!(App: ignore wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_pixels_remain_premultiplied() {
        let rgba = [0x30, 0x20, 0x10, 0x80, 0, 0, 0, 0];
        let bytes = argb_bytes(&rgba);
        assert_eq!(bytes[..4], 0x8030_2010u32.to_ne_bytes());
        assert_eq!(bytes[4..], [0; 4]);
    }
}
