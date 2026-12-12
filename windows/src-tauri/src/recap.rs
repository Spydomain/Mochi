//! Tauri adapter for the shared Rust recap store.

use std::sync::{Mutex, MutexGuard, PoisonError};

use mochi_recap::{now, HistoryView, Prefs, Recap};
use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::{island::WINDOW_LABEL, platform};

pub struct Store(Mutex<Recap>);

impl Store {
    fn lock(&self) -> MutexGuard<'_, Recap> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub fn load() -> Store {
    mochi_recap::set_logger(|message| crate::log::line(message));
    Store(Mutex::new(Recap::open(
        platform::local_dir().join("recap.json"),
        now(),
        platform::ensure_private_dir,
        Prefs::default(),
    )))
}

pub fn observe(app: &AppHandle, payload: &Value) {
    if let Some(store) = app.try_state::<Store>() {
        store.lock().observe(payload, now());
    }
    if matches!(
        payload["hook_event_name"].as_str(),
        Some("SessionStart" | "UserPromptSubmit")
    ) {
        let _ = app.emit_to(WINDOW_LABEL, "recap-check", ());
    }
}

pub fn note_request(app: &AppHandle, request_id: &str, payload: &Value) {
    if let Some(store) = app.try_state::<Store>() {
        store.lock().note_request(request_id, payload);
    }
}

pub fn forget_request(app: &AppHandle, request_id: &str) {
    if let Some(store) = app.try_state::<Store>() {
        store.lock().forget_request(request_id);
    }
}

pub fn record_decision(app: &AppHandle, request_id: &str, decision: &str) {
    if let Some(store) = app.try_state::<Store>() {
        store.lock().record_decision(request_id, decision, now());
    }
}

#[tauri::command]
pub fn recap_history(store: State<Store>, since: i64) -> HistoryView {
    store.lock().view(since)
}

#[tauri::command]
pub fn recap_prefs(store: State<Store>) -> Prefs {
    store.lock().prefs().clone()
}

#[tauri::command]
pub fn recap_set_enabled(store: State<Store>, enabled: bool) {
    store.lock().set_enabled(enabled);
}

#[tauri::command]
pub fn recap_set_hide_projects(store: State<Store>, hide: bool) {
    store.lock().set_hide_projects(hide);
}

#[tauri::command]
pub fn recap_mark_shown(store: State<Store>, week: String) {
    store.lock().mark_shown(&week);
}

#[tauri::command]
pub fn recap_clear(store: State<Store>) {
    store.lock().clear();
}
