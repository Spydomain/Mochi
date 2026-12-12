//! Exercise the receiver dispatch before touching the radio or desktop.
#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

use std::{
    os::unix::fs::{PermissionsExt, symlink},
    process::Command,
};

#[test]
fn guard_alias_dispatches_receiver_and_refuses_wrong_interface_or_missing_session() {
    let sandbox = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let alias = sandbox.path().join("mochi-airdrop-receiver");
    symlink(env!("CARGO_BIN_EXE_mochi-native"), &alias).unwrap();
    for (interface, reason) in [
        ("lo", "only supports receiving on awdl0"),
        ("awdl0", "needs a private radio session"),
    ] {
        let output = Command::new(&alias)
            .args(["-n", "Test Mochi", "-d", "-i", interface, "receive"])
            .env("XDG_RUNTIME_DIR", sandbox.path())
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(reason));
    }
}
