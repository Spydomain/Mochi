//! Tauri window adapter for the shared AirDrop implementation.

pub use mochi_airdrop::*;

pub fn watch_app_incoming(app: tauri::AppHandle) {
    use tauri::{Emitter, Manager};

    tauri::async_runtime::spawn(watch_incoming(move |has_request| {
        if has_request {
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                if let Some(win) = handle.get_webview_window(crate::island::WINDOW_LABEL) {
                    let _ = win.unminimize();
                    let _ = win.show();
                    let _ = win.set_always_on_top(true);
                    let _ = win.set_focus();
                }
            });
        }
        let _ = app.emit_to(crate::island::WINDOW_LABEL, "airdrop-incoming", ());
    }));
}
