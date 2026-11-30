// WebKit's renderer is a child process: a crash or GPU hang does not fail the
// systemd service. Recover the page, not the whole app (or an AirDrop session).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use gtk::prelude::*;
use tauri::{Manager, WebviewWindow};
use webkit2gtk::{WebProcessTerminationReason, WebViewExt};

const HANG_GRACE: Duration = Duration::from_secs(30);
const RETRY_WINDOW: Duration = Duration::from_secs(10 * 60);
const MAX_RELOADS: usize = 3;
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const HEALTH_SCRIPT: &str = "(() => { if (typeof window.__mochiRenderHealthy !== 'function' || !window.__mochiRenderHealthy()) throw new Error('Mochi animation loop is not healthy'); return true; })()";

// A real round trip, not WebKit's cached process-responsiveness property.
// At most one request can be outstanding, even if JS never replies.
struct Probe {
    serial: u64,
    pending: Option<u64>,
    last_reply: Instant,
    healthy: bool,
}

impl Probe {
    fn new(now: Instant) -> Self {
        Self { serial: 0, pending: None, last_reply: now, healthy: true }
    }

    fn begin(&mut self) -> Option<u64> {
        if self.pending.is_some() { return None; }
        self.serial = self.serial.wrapping_add(1);
        self.pending = Some(self.serial);
        self.pending
    }

    fn finish(&mut self, serial: u64, healthy: bool, now: Instant) {
        if self.pending != Some(serial) { return; }
        self.pending = None;
        self.last_reply = now;
        self.healthy = healthy;
    }

    fn responsive(&self, now: Instant) -> bool {
        self.healthy && now.duration_since(self.last_reply) < PROBE_TIMEOUT
    }

    fn reset(&mut self, now: Instant) {
        self.serial = self.serial.wrapping_add(1);
        self.pending = None;
        self.last_reply = now;
        self.healthy = true;
    }
}

#[derive(Default)]
struct Recovery {
    unresponsive_since: Option<Instant>,
    terminated: bool,
    reloads: VecDeque<Instant>,
}

impl Recovery {
    fn check(&mut self, now: Instant, responsive: bool) -> Option<&'static str> {
        if responsive {
            self.unresponsive_since = None;
        } else {
            self.unresponsive_since.get_or_insert(now);
        }
        let reason = if self.terminated {
            "renderer terminated"
        } else if self.unresponsive_since.is_some_and(|at| now.duration_since(at) >= HANG_GRACE) {
            "renderer unresponsive for 30 seconds"
        } else {
            return None;
        };
        while self.reloads.front().is_some_and(|at| now.duration_since(*at) >= RETRY_WINDOW) {
            self.reloads.pop_front();
        }
        // A persistently broken driver must not cause an endless reload storm.
        // Leave the failure pending; the next retry is allowed after cooldown.
        if self.reloads.len() >= MAX_RELOADS {
            return None;
        }
        self.reloads.push_back(now);
        self.terminated = false;
        self.unresponsive_since = None;
        Some(reason)
    }
}

pub fn watch(win: &WebviewWindow) {
    let island = win.clone();
    if let Err(err) = win.with_webview(move |platform_view| {
        let view = platform_view.inner();
        let recovery = Rc::new(RefCell::new(Recovery::default()));
        let probe = Rc::new(RefCell::new(Probe::new(Instant::now())));
        let on_exit = recovery.clone();
        view.connect_web_process_terminated(move |_, reason| {
            crate::log::line(format!("island WebKit process terminated: {reason:?}"));
            // Our hang recovery deliberately terminates before reloading.
            // Its notification must not schedule a second reload.
            if reason != WebProcessTerminationReason::TerminatedByApi {
                on_exit.borrow_mut().terminated = true;
            }
        });

        // Native timer: JS timers cannot recover a dead or hung JS process.
        // A healthy, deliberately hidden island is not a renderer failure.
        let weak = view.downgrade();
        gtk::glib::timeout_add_local(Duration::from_secs(5), move || {
            let Some(view) = weak.upgrade() else { return gtk::glib::ControlFlow::Break };
            let now = Instant::now();
            let responsive = view.is_web_process_responsive() && probe.borrow().responsive(now);
            let reason = recovery.borrow_mut().check(now, responsive);
            if let Some(reason) = reason {
                crate::log::line(format!("{reason} — reloading island (at most 3 retries per 10 minutes)"));
                // The new page starts expanded. Drop stale native hidden/input
                // state too, or it would draw with only a wake strip clickable.
                let app = island.app_handle();
                let shared = app.state::<crate::Shared>();
                shared.gate.collapsed.store(false, Ordering::Relaxed);
                shared.gate.set_rect(crate::island::IslandRect::default());
                shared.gate.set_active(true);
                crate::platform::set_pointer_watch(true);
                crate::island::refresh_click_through(app, &shared.gate);
                let pref = shared.settings.lock().unwrap().screen.clone();
                crate::island::apply_geometry(app, &pref, false);
                if reason != "renderer terminated" {
                    // Reload alone queues work in the same stuck process.
                    view.terminate_web_process();
                }
                probe.borrow_mut().reset(now);
                view.reload();
            } else {
                let serial = probe.borrow_mut().begin();
                if let Some(serial) = serial {
                    let probe = probe.clone();
                    view.evaluate_javascript(
                        HEALTH_SCRIPT, None, None, None::<&webkit2gtk::gio::Cancellable>,
                        move |result| probe.borrow_mut().finish(serial, result.is_ok(), Instant::now()),
                    );
                }
            }
            gtk::glib::ControlFlow::Continue
        });
        crate::log::line("island WebKit crash/hang recovery enabled");
    }) {
        crate::log::line(format!("could not watch island renderer: {err}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_javascript_reply_is_not_a_healthy_process() {
        let now = Instant::now();
        let mut p = Probe::new(now);
        assert!(p.begin().is_some());
        assert!(p.begin().is_none(), "never queue more probes behind a hung JS thread");
        assert!(p.responsive(now + Duration::from_secs(10)));
        assert!(!p.responsive(now + PROBE_TIMEOUT));
    }

    #[test]
    fn a_stalled_frame_is_unhealthy_even_when_javascript_replies() {
        let now = Instant::now();
        let mut p = Probe::new(now);
        let serial = p.begin().unwrap();
        p.finish(serial, false, now);
        assert!(!p.responsive(now));
        let serial = p.begin().unwrap();
        p.finish(serial, true, now);
        assert!(p.responsive(now));
    }

    #[test]
    fn replies_from_before_reload_cannot_change_the_new_pages_health() {
        let now = Instant::now();
        let mut p = Probe::new(now);
        let old = p.begin().unwrap();
        p.reset(now);
        let current = p.begin().unwrap();
        p.finish(old, false, now);
        assert!(p.responsive(now));
        assert_eq!(p.pending, Some(current));
    }

    #[test]
    fn a_healthy_hidden_page_never_reloads() {
        let now = Instant::now();
        let mut r = Recovery::default();
        for seconds in [0, 30, 600, 3600] {
            assert!(r.check(now + Duration::from_secs(seconds), true).is_none());
        }
    }

    #[test]
    fn a_terminated_process_reloads_even_if_responsiveness_is_stale() {
        let mut r = Recovery { terminated: true, ..Recovery::default() };
        let now = Instant::now();
        assert_eq!(r.check(now, true), Some("renderer terminated"));
        assert!(r.check(now + Duration::from_secs(5), true).is_none());
    }

    #[test]
    fn only_a_sustained_hang_triggers_recovery() {
        let now = Instant::now();
        let mut r = Recovery::default();
        assert!(r.check(now, false).is_none());
        assert!(r.check(now + Duration::from_secs(25), false).is_none());
        assert!(r.check(now + Duration::from_secs(26), true).is_none());
        assert!(r.check(now + Duration::from_secs(30), false).is_none());
        assert!(r.check(now + Duration::from_secs(59), false).is_none());
        assert_eq!(r.check(now + Duration::from_secs(60), false), Some("renderer unresponsive for 30 seconds"));
        assert!(r.check(now + Duration::from_secs(65), false).is_none());
    }

    #[test]
    fn repeated_crashes_back_off_then_retry_after_cooldown() {
        let now = Instant::now();
        let mut r = Recovery::default();
        for seconds in [0, 5, 10] {
            r.terminated = true;
            assert!(r.check(now + Duration::from_secs(seconds), false).is_some());
        }
        r.terminated = true;
        assert!(r.check(now + Duration::from_secs(15), false).is_none());
        assert!(r.check(now + Duration::from_secs(599), true).is_none());
        assert_eq!(r.check(now + RETRY_WINDOW, true), Some("renderer terminated"));
    }
}
