// Recover activity after an island reload, without starting/stopping Codex or
// trusting hooks on the user's behalf. Only live writer locks plus explicit
// rollout lifecycle events count; a recent file or an idle CLI does not.

use serde::Serialize;

#[derive(Serialize)]
pub struct Activity {
    id: String,
    cwd: String,
    event: &'static str,
}

#[tauri::command]
pub async fn codex_activity() -> Option<Vec<Activity>> {
    if crate::integrations::PAUSED.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    tauri::async_runtime::spawn_blocking(read).await.ok().flatten()
}

#[cfg(not(target_os = "linux"))]
fn read() -> Option<Vec<Activity>> { None }

#[cfg(target_os = "linux")]
fn read() -> Option<Vec<Activity>> {
    use std::collections::HashSet;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    let home = std::env::var_os("CODEX_HOME").map(PathBuf::from)
        .filter(|p| p.is_absolute()).unwrap_or_else(|| crate::platform::home_dir().join(".codex"));
    let lock_dir = match home.join("thread-writer-locks").canonicalize() {
        Ok(dir) => dir,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let locks = std::fs::read_to_string("/proc/locks").ok()?;
    let mut writers = HashSet::new();
    for line in locks.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() < 6 || fields[1] != "FLOCK" || fields[3] != "WRITE" { continue; }
        let Ok(pid) = fields[4].parse::<u32>() else { continue };
        let proc = PathBuf::from(format!("/proc/{pid}"));
        if !std::fs::metadata(&proc).is_ok_and(|m| m.uid() == unsafe { libc::getuid() }) { continue; }
        if !std::fs::read_link(proc.join("exe")).is_ok_and(|p| p.file_name().is_some_and(|n| n == "codex")) { continue; }
        writers.insert(pid);
    }
    let mut ids = HashSet::new();
    // On Btrfs the device number in /proc/locks differs from stat.st_dev.
    // Match the actual open descriptor, its path/inode and its held flock.
    for pid in writers {
        let proc = PathBuf::from(format!("/proc/{pid}"));
        let Ok(entries) = std::fs::read_dir(proc.join("fd")) else { continue };
        for entry in entries.flatten() {
            let Ok(path) = std::fs::read_link(entry.path()) else { continue };
            if path.parent() != Some(lock_dir.as_path()) { continue; }
            let Some(id) = path.file_name().and_then(|s| s.to_str()).and_then(|s| s.strip_suffix(".lock")) else { continue };
            if !valid_id(id) { continue; }
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            if !meta.is_file() || meta.uid() != unsafe { libc::getuid() } { continue; }
            let Ok(info) = std::fs::read_to_string(proc.join("fdinfo").join(entry.file_name())) else { continue };
            if writer_lock(&info, pid, meta.ino()) { ids.insert(id.to_owned()); }
        }
    }
    if ids.is_empty() { return Some(Vec::new()); }
    let mut out = Vec::new();
    let mut budget = 20_000;
    find_rollouts(&home.join("sessions"), 0, &mut budget, &ids, &mut out);
    // A locked session whose rollout is unreadable/being created is unknown,
    // not stopped. Do not turn an incomplete scan into an authoritative empty list.
    if out.len() == ids.len() { Some(out) } else { None }
}

#[cfg(target_os = "linux")]
fn lock_key(s: &str) -> Option<(u32, u32, u64)> {
    let mut parts = s.split(':');
    Some((u32::from_str_radix(parts.next()?, 16).ok()?,
        u32::from_str_radix(parts.next()?, 16).ok()?, parts.next()?.parse().ok()?))
}

#[cfg(target_os = "linux")]
fn writer_lock(info: &str, pid: u32, inode: u64) -> bool {
    info.lines().any(|line| {
        let f: Vec<_> = line.split_whitespace().collect();
        f.len() >= 7 && f[0] == "lock:" && f[2] == "FLOCK" && f[4] == "WRITE"
            && f[5].parse::<u32>().ok() == Some(pid)
            && lock_key(f[6]).is_some_and(|(_, _, ino)| ino == inode)
    })
}

#[cfg(target_os = "linux")]
fn valid_id(id: &str) -> bool {
    id.len() == 36 && id.bytes().enumerate().all(|(i, c)| {
        if [8, 13, 18, 23].contains(&i) { c == b'-' } else { c.is_ascii_hexdigit() }
    })
}

#[cfg(target_os = "linux")]
fn find_rollouts(dir: &std::path::Path, depth: u8, budget: &mut usize,
    ids: &std::collections::HashSet<String>, out: &mut Vec<Activity>) {
    if depth > 4 || *budget == 0 { return; }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if *budget == 0 { break; }
        *budget -= 1;
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            find_rollouts(&entry.path(), depth + 1, budget, ids, out);
        } else if kind.is_file() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(id) = ids.iter().find(|id| name.ends_with(&format!("-{id}.jsonl"))) else { continue };
            if let Some(activity) = read_rollout(&entry.path(), id) { out.push(activity); }
        }
    }
}

#[cfg(target_os = "linux")]
fn read_rollout(path: &std::path::Path, expected_id: &str) -> Option<Activity> {
    use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let mut first = Vec::new();
    BufReader::new((&mut file).take(64 * 1024)).read_until(b'\n', &mut first).ok()?;
    let meta: serde_json::Value = serde_json::from_slice(&first).ok()?;
    if meta["type"] != "session_meta" || meta["payload"]["id"].as_str()? != expected_id { return None; }
    let cwd = meta["payload"]["cwd"].as_str()?.to_owned();
    let offset = file.metadata().ok()?.len().saturating_sub(8 * 1024 * 1024);
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut tail = Vec::new();
    file.take(8 * 1024 * 1024).read_to_end(&mut tail).ok()?;
    let tail = if offset > 0 { &tail[tail.iter().position(|c| *c == b'\n')? + 1..] } else { &tail[..] };
    Some(Activity { id: expected_id.into(), cwd, event: lifecycle(tail)? })
}

#[cfg(target_os = "linux")]
fn lifecycle(data: &[u8]) -> Option<&'static str> {
    for line in data.rsplit(|c| *c == b'\n') {
        if line.len() > 256 * 1024 { continue; }
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(line) else { continue };
        if v["type"] != "event_msg" { continue; }
        match v["payload"]["type"].as_str() {
            Some("task_started" | "turn_started") => return Some("UserPromptSubmit"),
            Some("task_complete" | "turn_completed") => return Some("Stop"),
            Some("turn_aborted" | "task_aborted") => return Some("Interrupt"),
            _ => {}
        }
    }
    None
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_not_file_age_decides_activity() {
        let start = br#"{"type":"event_msg","payload":{"type":"task_started"}}"#;
        assert_eq!(lifecycle(start), Some("UserPromptSubmit"));
        let mut stream = start.to_vec();
        stream.extend_from_slice(b"\n{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}}\n");
        stream.extend_from_slice(b"{\"type\":\"event_msg\",\"payload\":{\"type\":\"item_completed\"}}\n{partial");
        assert_eq!(lifecycle(&stream), Some("Stop"), "late tool output cannot revive a completed turn");
        stream.extend_from_slice(b"\n{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}");
        assert_eq!(lifecycle(&stream), Some("UserPromptSubmit"));
    }

    #[test]
    fn aborted_and_unknown_turns_are_not_running() {
        assert_eq!(lifecycle(br#"{"type":"event_msg","payload":{"type":"turn_aborted"}}"#), Some("Interrupt"));
        assert_eq!(lifecycle(br#"{"type":"event_msg","payload":{"type":"token_count"}}"#), None);
    }

    #[test]
    fn lock_ids_and_kernel_device_numbers_are_checked() {
        assert!(valid_id("01a164a4-2012-7ba3-820b-5a4f235e5f20"));
        assert!(!valid_id("../../outside"));
        assert_eq!(lock_key("103:04:123456"), Some((0x103, 4, 123456)));
        assert_eq!(lock_key("invalid"), None);
        assert!(writer_lock("lock: 1: FLOCK ADVISORY WRITE 42 00:21:123456 0 EOF", 42, 123456));
        assert!(!writer_lock("lock: 1: FLOCK ADVISORY WRITE 42 00:21:123456 0 EOF", 99, 123456));
        assert!(!writer_lock("pos: 0\nino: 123456", 42, 123456));
    }

    #[test]
    fn rollout_metadata_is_verified_and_only_activity_reaches_the_ui() {
        let id = "01a164a4-2012-7ba3-820b-5a4f235e5f20";
        let path = std::env::temp_dir().join(format!("mochi-codex-activity-{}.jsonl", std::process::id()));
        let contents = format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"/project\"}}}}\n{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"task_started\",\"prompt\":\"private\"}}}}\n");
        std::fs::write(&path, contents).unwrap();
        let activity = read_rollout(&path, id).unwrap();
        assert_eq!(activity.event, "UserPromptSubmit");
        assert_eq!(activity.cwd, "/project");
        assert!(read_rollout(&path, "different-thread").is_none());
        assert_eq!(serde_json::to_value(activity).unwrap(), serde_json::json!({"id": id, "cwd": "/project", "event": "UserPromptSubmit"}));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    #[ignore = "reads live Codex writer locks and lifecycle metadata; run explicitly for diagnosis"]
    fn live_activity_probe() {
        println!("{}", serde_json::to_string(&read()).unwrap());
    }
}
