//! Opt-in live test using Niri (or another layer-shell compositor) and the
//! normal installed hook. No hook files are rewritten and no tool executes.
#![cfg(target_os = "linux")]

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Runtime(PathBuf);

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("mochi.sock"));
        let _ = fs::remove_dir(&self.0);
    }
}

fn wait_for(message: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while !done() {
        assert!(Instant::now() < deadline, "{message}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "requires a live Wayland layer-shell session and the existing Mochi hook"]
fn installed_hook_reaches_native_activity_and_permission_card() {
    let hook = std::env::var_os("MOCHI_TEST_HOOK")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").expect("HOME"))
                .join(".local/share/mochi/bin/mochi-hook")
        });
    assert!(hook.is_file(), "set MOCHI_TEST_HOOK to the installed hook");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("mochi-live-{}-{stamp}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let runtime = Runtime(dir);
    let mut app = Process(
        Command::new(env!("CARGO_BIN_EXE_mochi-native"))
            .args(["--side-by-side", "--relay-dir"])
            .arg(&runtime.0)
            .env("WAYLAND_DEBUG", "client")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let frames = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&frames);
    let stderr = app.0.stderr.take().unwrap();
    let trace = thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.contains(".damage_buffer(") {
                count.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
    let frame = || frames.load(Ordering::Relaxed);
    let socket = runtime.0.join("mochi.sock");
    wait_for("native island and relay never started", || {
        socket.is_socket() && frame() > 0
    });
    let invoke = |event: &str, permission: bool| {
        let mut input = serde_json::json!({
            "hook_event_name":event, "session_id":"mochi-native-integration", "turn_id":"test", "cwd":"/tmp"
        });
        if permission {
            input["tool_name"] = serde_json::json!("Bash");
            input["tool_input"] =
                serde_json::json!({"command":"pwd", "description":"Simulated request"});
        }
        let mut child = Process(
            Command::new(&hook)
                .args(["--agent", "codex"])
                .env("XDG_RUNTIME_DIR", &runtime.0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        write!(child.0.stdin.take().unwrap(), "{input}").unwrap();
        child
    };
    let initial = frame();
    let mut prompt_event = invoke("UserPromptSubmit", false);
    wait_for("startup hook did not exit", || {
        prompt_event.0.try_wait().unwrap().is_some()
    });
    wait_for("agent activity did not draw", || frame() > initial);
    let after_activity = frame();
    let mut permission = invoke("PermissionRequest", true);
    wait_for("permission card did not draw", || frame() > after_activity);
    thread::sleep(Duration::from_millis(950));
    assert!(
        permission.0.try_wait().unwrap().is_none(),
        "no rendered approval was acknowledged"
    );
    let after_permission = frame();
    let mut end_event = invoke("SessionEnd", false);
    wait_for("end hook did not exit", || {
        end_event.0.try_wait().unwrap().is_some()
    });
    wait_for("session end did not release the waiting permission", || {
        permission.0.try_wait().unwrap().is_some()
    });
    let mut response = String::new();
    std::io::Read::read_to_string(&mut permission.0.stdout.take().unwrap(), &mut response).unwrap();
    assert!(
        response.is_empty(),
        "a test request must be handed back without a decision"
    );
    wait_for("session end did not draw", || frame() > after_permission);
    drop(app);
    trace.join().unwrap();
}

trait SocketPath {
    fn is_socket(&self) -> bool;
}

impl SocketPath for std::path::Path {
    fn is_socket(&self) -> bool {
        use std::os::unix::fs::FileTypeExt;
        fs::symlink_metadata(self).is_ok_and(|m| m.file_type().is_socket())
    }
}
