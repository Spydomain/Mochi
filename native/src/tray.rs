//! A freedesktop status notifier for the native preview. The D-Bus callbacks
//! only queue UI actions: the Wayland thread owns the island and permissions.

use std::{
    io,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use ksni::{Icon, MenuItem, OfflineReason, TextDirection, Tray, TrayMethods, menu::StandardItem};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Open,
    Recap,
    Settings,
    TogglePause,
    Quit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MenuState {
    paused: bool,
    locale: &'static str,
}

pub struct Driver {
    state: Option<watch::Sender<MenuState>>,
    input: mpsc::Receiver<Action>,
    online: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Driver {
    pub fn start() -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (actions, input) = mpsc::sync_channel(16);
        let (state, view) = watch::channel(MenuState {
            paused: false,
            locale: mochi_i18n::current(),
        });
        let online = Arc::new(AtomicBool::new(false));
        let status = Arc::clone(&online);
        let worker = thread::Builder::new()
            .name("mochi-native-tray".into())
            .spawn(move || {
                runtime.block_on(serve(actions, view, status.clone()));
                status.store(false, Ordering::Release);
            })?;
        Ok(Self {
            state: Some(state),
            input,
            online,
            worker: Some(worker),
        })
    }

    pub fn next(&self) -> Option<Action> {
        self.input.try_recv().ok()
    }

    pub fn online(&self) -> bool {
        self.online.load(Ordering::Acquire)
    }

    pub fn update(&self, paused: bool) {
        if let Some(state) = &self.state {
            let next = MenuState {
                paused,
                locale: mochi_i18n::current(),
            };
            state.send_if_modified(|old| {
                if *old == next {
                    return false;
                }
                *old = next;
                true
            });
        }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.state.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Item {
    actions: mpsc::SyncSender<Action>,
    state: MenuState,
    online: Arc<AtomicBool>,
}

impl Item {
    fn item(&self, label: &str, action: Action) -> MenuItem<Self> {
        StandardItem {
            label: mochi_i18n::translate(self.state.locale, label, &[]),
            activate: Box::new(move |item: &mut Item| {
                let _ = item.actions.try_send(action);
            }),
            ..Default::default()
        }
        .into()
    }
}

impl Tray for Item {
    // Distinct from the installed app while they can run side by side.
    fn id(&self) -> String {
        "mochi-native-preview".into()
    }
    fn title(&self) -> String {
        "Mochi · Rust preview".into()
    }
    fn activate(&mut self, _: i32, _: i32) {
        let _ = self.actions.try_send(Action::Open);
    }
    fn icon_pixmap(&self) -> Vec<Icon> {
        icon().iter().cloned().collect()
    }
    fn text_direction(&self) -> TextDirection {
        if self.state.locale == "ar" {
            TextDirection::RightToLeft
        } else {
            TextDirection::LeftToRight
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            self.item("Open Mochi", Action::Open),
            self.item("Weekly recap", Action::Recap),
            MenuItem::Separator,
            self.item("Settings…", Action::Settings),
            self.item(
                if self.state.paused { "Resume" } else { "Pause" },
                Action::TogglePause,
            ),
            MenuItem::Separator,
            self.item("Quit", Action::Quit),
        ]
    }

    fn watcher_online(&self) {
        self.online.store(true, Ordering::Release);
    }
    fn watcher_offline(&self, _: OfflineReason) -> bool {
        self.online.store(false, Ordering::Release);
        true // A restarted panel can register this same item again.
    }
}

fn icon() -> &'static Option<Icon> {
    static ICON: OnceLock<Option<Icon>> = OnceLock::new();
    ICON.get_or_init(|| {
        let image = tiny_skia::Pixmap::decode_png(include_bytes!(
            "../../windows/src-tauri/icons/32x32.png"
        ))
        .ok()?;
        let mut argb = Vec::with_capacity(image.data().len());
        for pixel in image.pixels() {
            let pixel = pixel.demultiply();
            argb.extend_from_slice(&[pixel.alpha(), pixel.red(), pixel.green(), pixel.blue()]);
        }
        Some(Icon {
            width: image.width() as i32,
            height: image.height() as i32,
            data: argb,
        })
    })
}

async fn serve(
    actions: mpsc::SyncSender<Action>,
    mut state: watch::Receiver<MenuState>,
    online: Arc<AtomicBool>,
) {
    let initial = *state.borrow_and_update();
    let item = Item {
        actions,
        state: initial,
        online: online.clone(),
    };
    // Start as available; ksni calls watcher_offline even at startup if there
    // is no notification-area watcher. The island never depends on the tray.
    online.store(true, Ordering::Release);
    let connect = item
        .disable_dbus_name(true)
        .assume_sni_available(true)
        .spawn();
    let handle = match tokio::time::timeout(Duration::from_secs(3), connect).await {
        Ok(Ok(handle)) => handle,
        Ok(Err(error)) => {
            eprintln!("Mochi: tray unavailable: {error}");
            return;
        }
        Err(_) => {
            eprintln!("Mochi: tray registration timed out");
            return;
        }
    };
    loop {
        tokio::select! {
            updated = state.changed() => {
                if updated.is_err() { break; }
                let next = *state.borrow_and_update();
                if !matches!(tokio::time::timeout(Duration::from_millis(750), handle.update(|item| item.state = next)).await, Ok(Some(()))) {
                    break;
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(1)) => {
                if handle.is_closed() { break; }
            }
        }
    }
    let _ = tokio::time::timeout(Duration::from_millis(750), handle.shutdown()).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_actions_only_enqueue_and_follow_the_current_language() {
        let (actions, rx) = mpsc::sync_channel(4);
        let mut item = Item {
            actions,
            state: MenuState {
                paused: false,
                locale: "fr",
            },
            online: Arc::new(AtomicBool::new(true)),
        };
        let menu = item.menu();
        let labels = |item: &MenuItem<Item>| match item {
            MenuItem::Standard(item) => item.label.clone(),
            _ => String::new(),
        };
        assert_eq!(labels(&menu[0]), "Ouvrir Mochi");
        assert_eq!(
            labels(&menu[1]),
            mochi_i18n::translate("fr", "Weekly recap", &[])
        );
        assert_eq!(labels(&menu[4]), mochi_i18n::translate("fr", "Pause", &[]));
        let MenuItem::Standard(settings) = &menu[3] else {
            panic!("settings item")
        };
        (settings.activate)(&mut item);
        assert_eq!(rx.try_recv().unwrap(), Action::Settings);
        item.activate(0, 0);
        assert_eq!(rx.try_recv().unwrap(), Action::Open);
        item.state.paused = true;
        assert_eq!(
            labels(&item.menu()[4]),
            mochi_i18n::translate("fr", "Resume", &[])
        );
        let icon = icon().as_ref().unwrap();
        assert_eq!((icon.width, icon.height, icon.data.len()), (32, 32, 4096));
        assert!(icon.data.as_chunks::<4>().0.iter().any(|p| p[0] != 0));
    }
}
