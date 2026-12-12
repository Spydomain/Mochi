//! AirDrop browser orchestration. Announcements, display names and currently
//! verified destinations are intentionally separate.
#![forbid(unsafe_code)]

use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::{Read, Write},
    net::Ipv6Addr,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use serde::{Deserialize, Serialize};
use tokio::{
    task::{AbortHandle, JoinSet},
    time::{sleep_until, Instant as Deadline},
};

use crate::{
    mdns::{Announcement, Cache, Endpoint, Link, MAX_PACKET},
    probe::{valid_name, Probe, Session},
    Peer,
};

const TTL: Duration = Duration::from_secs(180);
const FRESH: Duration = Duration::from_secs(20);
const ANNOUNCEMENT: Duration = Duration::from_secs(30);
const MAX_ROWS: usize = 32;
const WORKERS: usize = 4;
const TICK: Duration = Duration::from_millis(250);

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Named {
    id: String,
    address: Ipv6Addr,
    port: u16,
    name: String,
    last_seen: f64,
}

#[derive(Clone, Debug)]
struct Verified {
    row: Named,
    verified: Instant,
    announced: Instant,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Snapshot {
    pub(crate) display: Vec<Peer>,
    verified: BTreeMap<String, Verified>,
}

impl Snapshot {
    pub(crate) fn exact(&self, receiver: &str, now: Instant) -> Option<serde_json::Value> {
        let peer = self.verified.get(&receiver.to_ascii_lowercase())?;
        let age = now.saturating_duration_since(peer.verified);
        let announced = now.saturating_duration_since(peer.announced);
        (age <= FRESH || (age <= TTL && announced <= ANNOUNCEMENT)).then(|| {
            serde_json::json!([{
                "id": peer.row.id, "address": peer.row.address, "port": peer.row.port,
                "name": peer.row.name, "lastSeen": peer.row.last_seen, "discoverable": true,
                "sessionVerified": true, "lastAnnounced": wall() - announced.as_secs_f64()
            }])
        })
    }

    fn qualifies(&self, receiver: Option<&str>, now: Instant) -> bool {
        match receiver {
            Some(receiver) => self.exact(receiver, now).is_some(),
            None => self.verified.keys().any(|id| self.exact(id, now).is_some()),
        }
    }
}

struct Candidate {
    endpoint: Endpoint,
    generation: u64,
    seen: Instant,
    next: Instant,
    failures: u8,
    session: Option<Session>,
    pending: Option<AbortHandle>,
    name: Option<(Named, Instant)>,
}

impl Drop for Candidate {
    fn drop(&mut self) {
        if let Some(probe) = self.pending.take() {
            probe.abort();
        }
    }
}

#[derive(Default)]
struct Directory {
    candidates: BTreeMap<String, Candidate>,
    saved: BTreeMap<String, Named>,
    serial: u64,
}

impl Directory {
    fn sync(&mut self, announcements: Vec<Announcement>, now: Instant) {
        let mut current = BTreeMap::new();
        for row in announcements {
            self.saved.retain(|id, saved| {
                let same_endpoint =
                    saved.address == row.endpoint.address && saved.port == row.endpoint.port;
                (id == &row.id) == same_endpoint
            });
            let candidate = self.candidates.remove(&row.id);
            let mut candidate = match candidate {
                Some(candidate) if candidate.endpoint == row.endpoint => candidate,
                _ => {
                    self.serial += 1;
                    Candidate {
                        endpoint: row.endpoint,
                        generation: self.serial,
                        seen: row.seen,
                        next: now,
                        failures: 0,
                        session: None,
                        pending: None,
                        name: None,
                    }
                }
            };
            candidate.seen = row.seen;
            current.insert(row.id, candidate);
        }
        self.candidates = current;
    }

    fn resolved(&mut self, result: Resolved, now: Instant, wall: f64) -> bool {
        let Some(candidate) = self.candidates.get_mut(&result.id) else {
            return false;
        };
        if candidate.generation != result.generation {
            return false;
        }
        candidate.pending.take();
        candidate.session = result.session;
        if let Some(name) = result.name.filter(|name| valid_name(name)) {
            let named = Named {
                id: result.id.clone(),
                address: candidate.endpoint.address,
                port: candidate.endpoint.port,
                name,
                last_seen: wall,
            };
            candidate.name = Some((named.clone(), now));
            candidate.failures = 0;
            candidate.next = now + Duration::from_secs(4);
            if self.saved.len() >= MAX_ROWS && !self.saved.contains_key(&result.id) {
                if let Some(old) = self
                    .saved
                    .values()
                    .min_by(|a, b| a.last_seen.total_cmp(&b.last_seen))
                {
                    self.saved.remove(&old.id.clone());
                }
            }
            self.saved.insert(result.id, named);
            true
        } else {
            candidate.failures = candidate.failures.saturating_add(1);
            candidate.next = now + Duration::from_secs(1 << (candidate.failures - 1).min(3));
            false
        }
    }

    fn schedule(
        &mut self,
        workers: &mut JoinSet<Resolved>,
        probe: &Probe,
        link: &Link,
        focused: Option<&str>,
    ) {
        let now = Instant::now();
        let mut ready: Vec<_> = self
            .candidates
            .iter_mut()
            .filter(|(_, candidate)| {
                candidate.pending.is_none()
                    && candidate.next <= now
                    && (now.saturating_duration_since(candidate.seen) <= ANNOUNCEMENT
                        || candidate.name.is_some())
            })
            .collect();
        ready.sort_by_key(|(id, candidate)| {
            (
                focused != Some(id.as_str()),
                candidate.next,
                std::cmp::Reverse(candidate.seen),
            )
        });
        for (id, candidate) in ready
            .into_iter()
            .take(WORKERS.saturating_sub(workers.len()))
        {
            let old = candidate.session.take();
            let target = candidate.endpoint;
            let id = id.clone();
            let generation = candidate.generation;
            let probe = probe.clone();
            let index = link.index;
            let source = *link
                .own
                .first()
                .expect("an open AWDL socket always has a source");
            candidate.pending = Some(workers.spawn(async move {
                let (name, session) = probe.name(target, source, index, old).await;
                Resolved {
                    id,
                    generation,
                    name,
                    session,
                }
            }));
        }
    }

    fn snapshot(&mut self, now: Instant, wall: f64) -> Snapshot {
        self.saved
            .retain(|_, row| (0.0..=TTL.as_secs_f64()).contains(&(wall - row.last_seen)));
        let mut verified = BTreeMap::new();
        let mut display: Vec<_> = self
            .saved
            .values()
            .map(|row| Peer {
                mac: row.id.clone(),
                name: Some(row.name.clone()),
                rssi: None,
                last_seen: Some((row.last_seen * 1000.0) as u64),
                fresh: wall - row.last_seen <= FRESH.as_secs_f64(),
                connection: None,
            })
            .collect();
        for (id, candidate) in &self.candidates {
            if let Some((name, at)) = &candidate.name {
                if now.saturating_duration_since(*at) <= TTL {
                    verified.insert(
                        id.clone(),
                        Verified {
                            row: name.clone(),
                            verified: *at,
                            announced: candidate.seen,
                        },
                    );
                }
            }
            if !self.saved.contains_key(id)
                && now.saturating_duration_since(candidate.seen) <= ANNOUNCEMENT
            {
                display.push(Peer {
                    mac: id.clone(),
                    name: None,
                    rssi: None,
                    fresh: false,
                    last_seen: Some(
                        ((wall - now.saturating_duration_since(candidate.seen).as_secs_f64())
                            * 1000.0) as u64,
                    ),
                    connection: Some(
                        if candidate.failures == 0 {
                            "connecting"
                        } else {
                            "retrying"
                        }
                        .into(),
                    ),
                });
            }
        }
        display.truncate(MAX_ROWS);
        Snapshot { display, verified }
    }
}

struct Resolved {
    id: String,
    generation: u64,
    name: Option<String>,
    session: Option<Session>,
}

fn wall() -> f64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn private_dir(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| {
        meta.is_dir()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o077 == 0
    })
}

fn cache_path() -> Option<PathBuf> {
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    let parent = runtime.join("mochi-airdrop");
    (runtime.is_absolute() && private_dir(&runtime) && private_dir(&parent))
        .then(|| parent.join("native-devices.json"))
}

fn load_display(
    path: &Path,
    own: &std::collections::BTreeSet<Ipv6Addr>,
    now: f64,
) -> BTreeMap<String, Named> {
    let read = || -> Option<Vec<Named>> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file()
            || meta.uid() != rustix::process::geteuid().as_raw()
            || meta.mode() & 0o077 != 0
        {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(32769).read_to_end(&mut bytes).ok()?;
        if bytes.len() > 32768 {
            return None;
        }
        serde_json::from_slice(&bytes).ok()
    };
    read()
        .unwrap_or_default()
        .into_iter()
        .take(MAX_ROWS)
        .filter(|row| {
            row.id.len() == 12
                && row
                    .id
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                && row.address.is_unicast_link_local()
                && !own.contains(&row.address)
                && row.port != 0
                && valid_name(&row.name)
                && (0.0..=TTL.as_secs_f64()).contains(&(now - row.last_seen))
        })
        .map(|row| (row.id.clone(), row))
        .collect()
}

fn save_display(path: &Path, rows: &BTreeMap<String, Named>) -> Option<()> {
    let mut temp = tempfile::NamedTempFile::new_in(path.parent()?).ok()?;
    serde_json::to_writer(&mut temp, &rows.values().collect::<Vec<_>>()).ok()?;
    temp.flush().ok()?;
    temp.persist(path).ok()?;
    Some(())
}

fn jitter(burst: bool) -> Duration {
    let mut byte = [128];
    let _ = getrandom::fill(&mut byte);
    let base = if burst { 350 } else { 1000 };
    Duration::from_millis(base * (800 + u64::from(byte[0]) * 400 / 255) / 1000)
}

pub(crate) async fn run(
    continuous: bool,
    deadline: Deadline,
    receiver: Option<&str>,
    mut pausing: impl FnMut() -> bool,
    mut focus: impl FnMut() -> Option<String>,
    mut publish: impl FnMut(&Snapshot),
) -> Result<Snapshot, String> {
    let home =
        PathBuf::from(std::env::var_os("HOME").ok_or("No local AirDrop identity is available.")?);
    let probe = Probe::open(&home)?;
    let link = Link::open().map_err(|_| "AirDrop could not open its AWDL discovery socket.")?;
    let display_path = if continuous { cache_path() } else { None };
    let mut directory = Directory {
        saved: display_path
            .as_ref()
            .map(|path| load_display(path, &link.own, wall()))
            .unwrap_or_default(),
        ..Default::default()
    };
    let mut workers = JoinSet::new();
    let mut cache = Cache::default();
    let mut bytes = [0; MAX_PACKET + 1];
    let mut paused = pausing();
    let mut burst = Deadline::now() + Duration::from_secs(3);
    let mut query = Deadline::now();
    let mut next = Deadline::now();
    let mut focused = None;
    let mut focus_until = Deadline::now();
    let mut latest = directory.snapshot(Instant::now(), wall());
    publish(&latest);
    loop {
        tokio::select! {
            biased;
            _ = sleep_until(deadline) => return Ok(latest),
            _ = sleep_until(next) => {
                let now = Instant::now();
                next = Deadline::now() + TICK;
                let receiving = pausing();
                if receiving != paused {
                    paused = receiving;
                    cache = Cache::default();
                    directory.candidates.clear();
                    workers.abort_all();
                    if !paused {
                        query = Deadline::now();
                        burst = query + Duration::from_secs(3);
                    }
                }
                if let Some(id) = focus() {
                    if let Some(candidate) = directory.candidates.get_mut(&id) {
                        candidate.next = now;
                    }
                    focused = Some(id);
                    query = Deadline::now();
                    burst = query + Duration::from_secs(3);
                    focus_until = query + Duration::from_secs(15);
                }
                if !paused {
                    cache.expire(now);
                    directory.sync(cache.announcements(&link.own), now);
                    directory.schedule(&mut workers, &probe, &link,
                        focused.as_deref().filter(|_| Deadline::now() < focus_until));
                }
                latest = directory.snapshot(now, wall());
                if !continuous && latest.qualifies(receiver, now) { return Ok(latest); }
                publish(&latest);
            }
            _ = sleep_until(query), if !paused => {
                // Transient missed windows are expected on a shared radio.
                // This is the ephemeral browser only, never a radio change.
                let _ = tokio::time::timeout(Duration::from_millis(100), link.send(&cache.query())).await;
                query = Deadline::now() + jitter(Deadline::now() < burst);
            }
            result = workers.join_next(), if !workers.is_empty() => {
                if let Some(Ok(result)) = result {
                    if directory.resolved(result, Instant::now(), wall()) {
                        if let Some(path) = &display_path { save_display(path, &directory.saved); }
                    }
                }
            }
            result = link.receive(&mut bytes), if !paused => {
                match result {
                    Ok(Some(len)) => {
                        let now = Instant::now();
                        cache.ingest(&bytes[..len], now);
                        // Invalidate retired endpoints before accepting an
                        // in-flight probe or handing a snapshot to Send.
                        directory.sync(cache.announcements(&link.own), now);
                        latest = directory.snapshot(now, wall());
                        publish(&latest);
                    }
                    Ok(None) => {},
                    Err(_) => return Err("The AirDrop discovery socket stopped. Use Find iPhone to restart it.".into()),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "001122334455";
    const ROTATED: &str = "aabbccddeeff";

    fn announce(id: &str, now: Instant) -> Announcement {
        Announcement {
            id: id.into(),
            seen: now,
            endpoint: Endpoint {
                address: "fe80::1".parse().unwrap(),
                port: 8771,
            },
        }
    }

    fn named(id: &str, generation: u64) -> Resolved {
        Resolved {
            id: id.into(),
            generation,
            name: Some("Same iPhone".into()),
            session: None,
        }
    }

    #[test]
    fn only_the_exact_verified_session_can_send_and_old_probe_results_are_discarded() {
        let mut directory = Directory::default();
        let now = Instant::now();
        directory.sync(vec![announce(FIRST, now)], now);
        let snapshot = directory.snapshot(now, 1000.0);
        assert_eq!(
            snapshot.display[0].connection.as_deref(),
            Some("connecting")
        );
        assert!(snapshot.exact(FIRST, now).is_none());
        let first = directory.candidates[FIRST].generation;
        assert!(directory.resolved(named(FIRST, first), now, 1000.0));
        let snapshot = directory.snapshot(now, 1000.0);
        assert_eq!(snapshot.exact(FIRST, now).unwrap()[0]["address"], "fe80::1");
        assert!(snapshot.exact(ROTATED, now).is_none());
        assert!(snapshot
            .exact(FIRST, now + Duration::from_secs(31))
            .is_none());
        let later = now + Duration::from_secs(21);
        directory.sync(vec![announce(FIRST, later)], later);
        assert!(directory
            .snapshot(later, 1021.0)
            .exact(FIRST, later)
            .is_some());
        directory.sync(vec![announce(ROTATED, later)], later);
        assert!(!directory.resolved(named(FIRST, first), later, 1021.0));
        let snapshot = directory.snapshot(later, 1021.0);
        assert_eq!(snapshot.display.len(), 1);
        assert_eq!(snapshot.display[0].mac, ROTATED);
        assert!(snapshot.exact(FIRST, later).is_none());
        assert!(snapshot.exact(ROTATED, later).is_none());
    }

    #[test]
    fn a_pause_or_reopen_keeps_the_name_for_display_but_never_the_route() {
        let now = Instant::now();
        let mut directory = Directory::default();
        directory.sync(vec![announce(FIRST, now)], now);
        let generation = directory.candidates[FIRST].generation;
        directory.resolved(named(FIRST, generation), now, 1000.0);
        directory.candidates.clear();
        let before = directory.snapshot(now, 1000.0);
        assert_eq!(before.display[0].name.as_deref(), Some("Same iPhone"));
        assert!(before.exact(FIRST, now).is_none());
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("cache.json");
        save_display(&path, &directory.saved).unwrap();
        let mut next = Directory {
            saved: load_display(&path, &Default::default(), 1005.0),
            ..Default::default()
        };
        next.sync(vec![announce(FIRST, now)], now);
        let after = next.snapshot(now, 1005.0);
        assert!(after.display[0].name.is_some());
        assert!(after.exact(FIRST, now).is_none());
        assert!(next.snapshot(now, 1181.0).display[0].name.is_none());
    }
}
