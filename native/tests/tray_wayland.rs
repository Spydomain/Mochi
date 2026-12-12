//! Real StatusNotifierItem/DBusMenu messages on a private session bus. No
//! watcher on the user's session bus, no AirDrop radio, no real agent tools.
#![cfg(target_os = "linux")]

use std::{collections::HashMap, fs, os::unix::fs::PermissionsExt, process::Stdio, time::Duration};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    process::Command,
    sync::mpsc,
    time::{Instant, sleep, timeout},
};
use zbus::{
    Proxy,
    zvariant::{OwnedValue, Structure, Value},
};

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WAIT: Duration = Duration::from_secs(5);

struct Panel(mpsc::UnboundedSender<String>);

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl Panel {
    fn register_status_notifier_item(&self, item: String) {
        let _ = self.0.send(item);
    }
}

type Properties = HashMap<String, OwnedValue>;
type Layout = (i32, Properties, Vec<OwnedValue>);

async fn menu_id(menu: &Proxy<'_>, label: &str) -> Option<i32> {
    let (_, (_, _, children)): (u32, Layout) = menu
        .call("GetLayout", &(0i32, 1i32, vec!["label"]))
        .await
        .ok()?;
    children.into_iter().find_map(|item| {
        let fields = Structure::try_from(Value::from(item)).ok()?.into_fields();
        let mut fields = fields.into_iter();
        let id = i32::try_from(fields.next()?).ok()?;
        let props = Properties::try_from(fields.next()?).ok()?;
        (<&str>::try_from(props.get("label")?).ok()? == label).then_some(id)
    })
}

async fn await_menu(menu: &Proxy<'_>, label: &str) -> i32 {
    timeout(WAIT, async {
        loop {
            if let Some(id) = menu_id(menu, label).await {
                return id;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("tray did not show {label:?}"))
}

async fn click(menu: &Proxy<'_>, label: &str) {
    let id = await_menu(menu, label).await;
    menu.call::<_, _, ()>("Event", &(id, "clicked", Value::from(0i32), 0u32))
        .await
        .unwrap();
}

async fn no_decision(mut hook: UnixStream) {
    let mut bytes = Vec::new();
    let result = timeout(WAIT, hook.read_to_end(&mut bytes)).await.unwrap();
    assert!(
        result.is_ok() || result.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset)
    );
    assert!(bytes.is_empty(), "paused approval returned a decision");
}

#[tokio::test]
#[ignore = "requires a live Wayland session and dbus-daemon"]
async fn room_for_native_tray_pause_and_quit_without_touching_the_installed_app() {
    let temp = tempfile::tempdir().unwrap();
    let installed = temp.path().join("mochi/recap.json");
    fs::create_dir(installed.parent().unwrap()).unwrap();
    let monday = mochi_recap::summary::previous_local_week()
        .unwrap()
        .start_seconds();
    let prior = serde_json::to_vec(&serde_json::json!({
        "schemaVersion":1,
        "turns":[{
            "agent":"agent_codex", "project":"sample project", "start":monday, "end":monday+600,
            "filesChanged":2, "linesAdded":4, "linesRemoved":1, "commandsRun":3, "questions":0
        }]
    }))
    .unwrap();
    fs::write(&installed, &prior).unwrap();
    let relay_dir = temp.path().join("relay");
    fs::create_dir(&relay_dir).unwrap();
    fs::set_permissions(&relay_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let mut daemon = Command::new("/usr/bin/dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .arg(format!(
            "--address=unix:path={}",
            temp.path().join("tray-bus").display()
        ))
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut address = String::new();
    let mut stdout = BufReader::new(daemon.stdout.take().unwrap());
    assert!(
        timeout(WAIT, stdout.read_line(&mut address))
            .await
            .unwrap()
            .unwrap()
            > 0
    );
    let address = address.trim();
    let (tx, mut registration) = mpsc::unbounded_channel();
    let watcher = zbus::connection::Builder::address(address)
        .unwrap()
        .name(WATCHER)
        .unwrap()
        .serve_at("/StatusNotifierWatcher", Panel(tx))
        .unwrap()
        .build()
        .await
        .unwrap();
    let caller = zbus::connection::Builder::address(address)
        .unwrap()
        .build()
        .await
        .unwrap();
    let mut app = Command::new(env!("CARGO_BIN_EXE_mochi-native"))
        .args([
            "--tray",
            "--side-by-side",
            "--record-history",
            "--relay-dir",
        ])
        .arg(&relay_dir)
        .env("DBUS_SESSION_BUS_ADDRESS", address)
        .env("XDG_CONFIG_HOME", temp.path())
        .env("XDG_DATA_HOME", temp.path())
        .env("LANGUAGE", "en")
        .env("LC_ALL", "C")
        .env("LC_MESSAGES", "C")
        .env("LANG", "C")
        .env("WAYLAND_DEBUG", "client")
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(app.stderr.take().unwrap()).lines();
    let (tx, mut frames) = mpsc::unbounded_channel();
    let (region_tx, mut regions) = mpsc::unbounded_channel();
    let trace = tokio::spawn(async move {
        while let Ok(Some(msg)) = stderr.next_line().await {
            if msg.contains(".damage_buffer(") {
                let _ = tx.send(());
            } else if msg.contains(".add(") {
                let _ = region_tx.send(msg);
            }
        }
    });
    let name = timeout(WAIT, registration.recv()).await.unwrap().unwrap();
    let icon = Proxy::new(
        &caller,
        name.as_str(),
        "/StatusNotifierItem",
        "org.kde.StatusNotifierItem",
    )
    .await
    .unwrap();
    assert_eq!(
        icon.get_property::<String>("Id").await.unwrap(),
        "mochi-native-preview"
    );
    let menu = Proxy::new(&caller, name.as_str(), "/MenuBar", "com.canonical.dbusmenu")
        .await
        .unwrap();
    assert!(menu_id(&menu, "Settings…").await.is_some());
    timeout(WAIT, frames.recv()).await.unwrap().unwrap();
    click(&menu, "Weekly recap").await;
    let mut expected = mochi_native::Island::default();
    expected.show_recap(mochi_native::recap_panel::Card(None));
    let (x, y, w, h) = *expected.input_rects(720, 320).last().unwrap();
    let recap_corner = format!(".add({x}, {y}, {w}, {h})");
    timeout(WAIT, async {
        while let Some(line) = regions.recv().await {
            if line.contains(&recap_corner) {
                return;
            }
        }
        panic!("island closed before presenting recap");
    })
    .await
    .expect("weekly recap did not expand");
    timeout(WAIT, frames.recv()).await.unwrap().unwrap();

    for data in [
        serde_json::json!({"hook_event_name":"UserPromptSubmit","mochi_agent":"codex","session_id":"recap-demo","cwd":"/demo/project","prompt":"keep this out of history"}),
        serde_json::json!({"hook_event_name":"PreToolUse","mochi_agent":"codex","session_id":"recap-demo","tool_name":"Bash","tool_input":{"command":"sample command"}}),
        serde_json::json!({"hook_event_name":"Stop","mochi_agent":"codex","session_id":"recap-demo","turn_id":"t1"}),
    ] {
        let mut hook = UnixStream::connect(relay_dir.join("mochi.sock"))
            .await
            .unwrap();
        hook.write_all(format!("{data}\n").as_bytes())
            .await
            .unwrap();
        no_decision(hook).await;
    }
    let owned = temp.path().join("mochi-native/recap.json");
    timeout(WAIT, async {
        loop {
            if let Ok(view) = mochi_recap::read_view(&owned, 0) {
                assert_eq!(view.turns.len(), 1);
                assert_eq!(view.turns[0].commands_run, 1);
                assert_eq!(view.turns[0].project, "project");
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("native relay events did not reach recap");
    assert!(
        !fs::read_to_string(owned)
            .unwrap()
            .contains("sample command")
    );
    assert_eq!(fs::read(&installed).unwrap(), prior);

    let connect = |session: &'static str| {
        let path = relay_dir.join("mochi.sock");
        async move {
            let mut hook = UnixStream::connect(path).await.unwrap();
            let data = serde_json::json!({
                "mochi_agent":"codex", "session_id":session, "hook_event_name":"PermissionRequest",
                "cwd":"/repo", "tool_name":"Bash", "tool_input":{"command":"pwd"}
            });
            let _ = hook.write_all(format!("{data}\n").as_bytes()).await;
            hook
        }
    };
    let hook = connect("tray-test-shown").await;
    timeout(WAIT, frames.recv()).await.unwrap().unwrap();
    click(&menu, "Pause").await;
    await_menu(&menu, "Resume").await;
    no_decision(hook).await;
    no_decision(connect("tray-test-paused").await).await;
    // Activation works even while the island is invisible.
    icon.call::<_, _, ()>("Activate", &(0i32, 0i32))
        .await
        .unwrap();
    await_menu(&menu, "Pause").await;
    click(&menu, "Pause").await;
    await_menu(&menu, "Resume").await;
    watcher.release_name(WATCHER).await.unwrap();
    await_menu(&menu, "Pause").await;
    let start = Instant::now();
    click(&menu, "Quit").await;
    assert!(
        timeout(WAIT.saturating_sub(start.elapsed()), app.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    trace.await.unwrap();
    daemon.kill().await.unwrap();
}
