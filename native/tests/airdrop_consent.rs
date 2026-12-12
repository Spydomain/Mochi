//! Exercise the exact callback that the installed OpenDrop receiver runs,
//! but with a private runtime, no radio, and a synthetic consent request.
#![cfg(target_os = "linux")]

use std::{
    fs::{self, OpenOptions, Permissions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink},
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn installed_protocol_can_accept_or_decline_the_native_callback() {
    let dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let callback = dir.path().join("mochi-airdrop-confirm");
    symlink(env!("CARGO_BIN_EXE_mochi-native"), &callback).unwrap();
    let active = dir.path().join("mochi-airdrop/active");
    let request = active.join("request.json");
    let marker = dir.path().join("mochi-airdrop/transfer.json");
    for accept in [true, false] {
        let mut app = Process(
            Command::new(&callback)
                .args(["Synthetic iPhone", "test.png"])
                .env("XDG_RUNTIME_DIR", dir.path())
                .env("AIRDROP_CONFIRM_TIMEOUT", "3")
                .current_dir(dir.path())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        let bytes = loop {
            if let Ok(bytes) = fs::read(&request) {
                break bytes;
            }
            assert!(
                app.0.try_wait().unwrap().is_none(),
                "callback exited before posting an ask"
            );
            assert!(Instant::now() < deadline, "callback never posted an ask");
            thread::sleep(Duration::from_millis(10));
        };
        let ask: mochi_airdrop::Incoming = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(ask.sender, "Synthetic iPhone");
        assert_eq!(ask.detail, "test.png");
        assert!(!marker.exists());
        let decision = active.join(format!("decision-{}", ask.id));
        let tmp = decision.with_extension("tmp");
        let mut file = OpenOptions::new()
            .write(true)
            .mode(0o600)
            .create_new(true)
            .open(&tmp)
            .unwrap();
        write!(
            file,
            "{} {}",
            ask.id,
            if accept { "accept" } else { "decline" }
        )
        .unwrap();
        fs::hard_link(&tmp, decision).unwrap();
        assert_eq!(app.0.wait().unwrap().success(), accept);
        assert!(!request.exists());
        assert_eq!(marker.exists(), accept);
        if accept {
            let marker: serde_json::Value =
                serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
            assert_eq!(marker["directory"], dir.path().to_str().unwrap());
        }
    }
}
