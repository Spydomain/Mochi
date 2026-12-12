//! Live desktop verification with an isolated settings directory.
#![cfg(target_os = "linux")]

use std::{
    fs,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use mochi_native::settings::{Edit, Store};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "requires a live Wayland session with xdg-shell and layer-shell"]
fn settings_window_renders_and_saved_position_reaches_the_live_island() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_config(temp.path().to_path_buf()).unwrap();
    fs::create_dir(temp.path().join("mochi")).unwrap();
    let legacy = temp.path().join("mochi/settings.json");
    let saved = br#"{"islandX":12,"islandY":20,"openOnHover":true}"#;
    fs::write(&legacy, saved).unwrap();

    for _ in 0..2 {
        let output = Command::new("timeout")
            .args([
                "8s",
                env!("CARGO_BIN_EXE_mochi-native"),
                "--settings-smoke-test",
            ])
            .env("XDG_CONFIG_HOME", temp.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("rendered its native Settings window")
        );
    }
    // The render/smoke path must be read-only.
    assert!(!temp.path().join("mochi-native/settings.json").exists());

    let mut island = Process(
        Command::new(env!("CARGO_BIN_EXE_mochi-native"))
            .arg("--side-by-side")
            .env("XDG_CONFIG_HOME", temp.path())
            .env("WAYLAND_DEBUG", "client")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stderr = island.0.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let trace = thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if (line.contains(".set_margin(") || line.contains(".damage_buffer("))
                && tx.send(line).is_err()
            {
                break;
            }
        }
    });
    let until = |needle: &str| {
        let deadline = std::time::Instant::now() + Duration::from_secs(6);
        loop {
            let line = rx
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap_or_else(|e| panic!("Wayland did not send {needle}: {e}"));
            if line.contains(needle) {
                break;
            }
        }
    };
    until(".set_margin(64,");
    until(".damage_buffer(");
    store.edit(Edit::ResetPosition).unwrap();
    until(".set_margin(44,");
    until(".damage_buffer(");
    assert_eq!(fs::read(legacy).unwrap(), saved);
    drop(island);
    trace.join().unwrap();
}
