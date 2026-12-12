//! Native process guard for the Linux MT7922 radio. The Rust file receiver
//! stays separate from the pinned radio launcher and root-owned helper.
#![forbid(unsafe_code)]

use std::{
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read, Write},
    net::Ipv4Addr,
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rustix::process::{geteuid, kill_process, Pid, Signal};
use tokio::{
    process::{Child, Command},
    signal::unix::{signal, SignalKind},
    time::{sleep, timeout},
};

pub const SERVICE_ARG: &str = "--internal-airdrop-guard";
const STOP_FILE: &str = "mochi-wifi-stop";
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const WAKE_HOOK: &str = r#"start_receiver_wake() {
  # Mochi wake ABI v1: the native receiver owns its BlueZ advertisement.
  if [ "${MOCHI_AIRDROP_MANAGED_WAKE:-0}" = 1 ] &&
     [ "${OPENDROP##*/}" = mochi-airdrop-receiver ]; then
    return 0
  fi
"#;
static NATIVE_EXECUTABLE: OnceLock<PathBuf> = OnceLock::new();

/// Only a frontend that dispatches the native subcommands should enable this.
/// The old Tauri client keeps its original receiver launcher.
pub fn enable_for_current_process() -> io::Result<()> {
    let executable = std::env::current_exe()?.canonicalize()?;
    let _ = NATIVE_EXECUTABLE.set(executable);
    Ok(())
}

pub(crate) fn executable() -> Option<&'static Path> {
    NATIVE_EXECUTABLE.get().map(PathBuf::as_path)
}

/// Called before the GUI starts. This also dispatches the detached service and
/// the read-only NetworkManager adapter copied into its private directory.
pub fn intercept() -> Option<ExitCode> {
    let mut args = std::env::args_os();
    let program = args.next()?;
    if Path::new(&program).file_name() == Some(OsStr::new(crate::consent::PROGRAM)) {
        return Some(crate::consent::run(args));
    }
    if Path::new(&program).file_name() == Some(OsStr::new(crate::native_receive::PROGRAM)) {
        return Some(crate::native_receive::run(args.collect()));
    }
    if Path::new(&program).file_name() == Some(OsStr::new("nmcli")) {
        let args = args.collect::<Vec<_>>();
        if allowed_nmcli(&args) {
            let err = std::process::Command::new(tool("nmcli")).args(args).exec();
            eprintln!("AirDrop could not read NetworkManager status: {err}");
        }
        return Some(ExitCode::FAILURE);
    }
    let mode = args.next()?;
    let check = mode == "--airdrop-guard-check";
    if !check && mode != SERVICE_ARG {
        return None;
    }
    let arg = args.next();
    let expected = arg
        .as_ref()
        .and_then(|arg| arg.to_str()?.parse::<u16>().ok());
    if args.next().is_some() || (check && arg.is_some()) || (!check && expected.is_none()) {
        return Some(ExitCode::FAILURE);
    }
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| err.to_string())
        .and_then(|runtime| {
            runtime.block_on(async {
                if check {
                    let plan = prepare(None)
                        .await
                        .map_err(|reason| reason.message().to_owned())?;
                    println!(
                        "Wi-Fi channel {}, AirDrop channel {}. Radio unchanged.",
                        plan.station_channel, plan.airdrop_channel
                    );
                    Ok(())
                } else {
                    run_receiver(expected.expect("validated station channel")).await
                }
            })
        });
    Some(match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    })
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum Stop {
    Wifi,
    Band,
    NoChannel,
}

impl Stop {
    fn marker(self) -> &'static str {
        match self {
            Self::Wifi => "wifi",
            Self::Band => "unsupported-band",
            Self::NoChannel => "no-channel",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Wifi => "AirDrop stopped to protect Wi-Fi.",
            Self::Band => "AirDrop needs a 5 GHz Wi-Fi connection.",
            Self::NoChannel => "No supported AirDrop channel is available on this Wi-Fi card.",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Link {
    peer: [u8; 6],
    frequency: u16,
}

struct Plan {
    station: String,
    station_channel: u16,
    airdrop_channel: u16,
    link: Link,
    gateway: Ipv4Addr,
    since: String,
}

fn freq(raw: &str) -> Option<u16> {
    let (whole, fraction) = raw.split_once('.').unwrap_or((raw, ""));
    if fraction.bytes().any(|ch| ch != b'0') {
        return None;
    }
    whole.parse().ok()
}

fn parse_link(text: &str) -> Option<Link> {
    let peer = text.lines().find_map(|line| {
        line.strip_prefix("Connected to ")?
            .split_whitespace()
            .next()
    })?;
    let peer = peer
        .split(':')
        .map(|part| {
            (part.len() == 2)
                .then(|| u8::from_str_radix(part, 16).ok())
                .flatten()
        })
        .collect::<Option<Vec<_>>>()?
        .try_into()
        .ok()?;
    let frequency = text.lines().find_map(|line| {
        line.trim()
            .strip_prefix("freq:")
            .and_then(|value| freq(value.trim()))
    })?;
    Some(Link { peer, frequency })
}

fn channel(line: &str) -> Option<u16> {
    let mut parts = line.split_whitespace();
    (parts.next()? == "channel").then_some(())?;
    parts.next()?.parse().ok()
}

fn validate_band(station_channel: u16, frequency: u16) -> Result<(), Stop> {
    if (5000..5925).contains(&frequency)
        && u32::from(frequency) == 5000 + 5 * u32::from(station_channel)
    {
        Ok(())
    } else {
        Err(Stop::Band)
    }
}

fn choose_channel(station: u16, phy_info: &str) -> Option<u16> {
    phy_info
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            if fields.next()? != "*" {
                return None;
            }
            let frequency = freq(fields.next()?)?;
            if fields.next()? != "MHz" {
                return None;
            }
            let channel = fields
                .next()?
                .strip_prefix('[')?
                .strip_suffix(']')?
                .parse::<u16>()
                .ok()?;
            if !matches!(channel, 36 | 44 | 149) || frequency != 5000 + 5 * channel {
                return None;
            }
            let flags = line.to_ascii_lowercase();
            if [
                "disabled",
                "no ir",
                "no-ir",
                "radar detection",
                "no 20mhz",
                "no-20mhz",
            ]
            .into_iter()
            .any(|flag| flags.contains(flag))
            {
                return None;
            }
            Some((frequency.abs_diff(station), channel == 36, channel))
        })
        .min()
        .map(|(_, _, channel)| channel)
}

fn gateway(text: &str) -> Option<Ipv4Addr> {
    let routes = serde_json::from_str::<Vec<serde_json::Value>>(text).ok()?;
    routes
        .iter()
        .find_map(|route| route.get("gateway")?.as_str()?.parse().ok())
}

fn conn_lost(journal: &str, station: &str) -> bool {
    journal.lines().any(|line| {
        line.strip_prefix(station)
            .and_then(|line| line.strip_prefix(':'))
            .is_some_and(|line| {
                line.contains("CTRL-EVENT-BEACON-LOSS") || line.contains("CTRL-EVENT-DISCONNECTED")
            })
    })
}

fn tool(name: &str) -> PathBuf {
    ["/usr/bin", "/usr/sbin", "/bin", "/sbin"]
        .into_iter()
        .map(|dir| Path::new(dir).join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| Path::new("/usr/bin").join(name))
}

async fn probe(program: &str, args: &[&str], duration: Duration) -> Result<String, Stop> {
    let mut cmd = Command::new(tool(program));
    cmd.args(args).env("LC_ALL", "C").kill_on_drop(true);
    let result = timeout(duration, cmd.output())
        .await
        .map_err(|_| Stop::Wifi)?
        .map_err(|_| Stop::Wifi)?;
    if !result.status.success() {
        return Err(Stop::Wifi);
    }
    String::from_utf8(result.stdout).map_err(|_| Stop::Wifi)
}

async fn station() -> Result<(String, u16), Stop> {
    let mut found = None;
    for entry in fs::read_dir("/sys/class/net")
        .map_err(|_| Stop::Wifi)?
        .flatten()
    {
        let device = entry.path().join("device");
        if !fs::read_to_string(device.join("vendor")).is_ok_and(|value| value.trim() == "0x14c3")
            || !fs::read_to_string(device.join("device"))
                .is_ok_and(|value| value.trim() == "0x0616")
            || !device
                .join("driver")
                .canonicalize()
                .is_ok_and(|path| path.ends_with("mt7921e"))
        {
            continue;
        }
        let interface = entry.file_name().into_string().map_err(|_| Stop::Wifi)?;
        if interface.starts_with('-') {
            return Err(Stop::Wifi);
        }
        let info = probe("iw", &["dev", &interface, "info"], PROBE_TIMEOUT).await?;
        if !info.lines().any(|line| line.trim() == "type managed") {
            continue;
        }
        let channel = info.lines().find_map(channel).ok_or(Stop::Wifi)?;
        if found.replace((interface, channel)).is_some() {
            return Err(Stop::Wifi);
        }
    }
    found.ok_or(Stop::Wifi)
}

async fn association(station: &str) -> Result<Link, Stop> {
    let output = probe("iw", &["dev", station, "link"], PROBE_TIMEOUT).await?;
    parse_link(&output).ok_or(Stop::Wifi)
}

async fn ping(station: &str, host: Ipv4Addr, count: &str) -> bool {
    probe(
        "ping",
        &[
            "-q",
            "-I",
            station,
            "-c",
            count,
            "-W",
            "1",
            &host.to_string(),
        ],
        Duration::from_secs(4),
    )
    .await
    .is_ok()
}

async fn wifi_log(since: &str) -> Result<String, Stop> {
    probe(
        "journalctl",
        &[
            "-b",
            "-u",
            "wpa_supplicant",
            "--since",
            since,
            "--no-pager",
            "-o",
            "cat",
        ],
        PROBE_TIMEOUT,
    )
    .await
}

async fn prepare(expected: Option<u16>) -> Result<Plan, Stop> {
    let (station, station_channel) = station().await?;
    if expected.is_some_and(|expected| expected != station_channel) {
        return Err(Stop::Wifi);
    }
    let link = association(&station).await?;
    validate_band(station_channel, link.frequency)?;
    let phy = Path::new("/sys/class/net")
        .join(&station)
        .join("phy80211")
        .canonicalize()
        .map_err(|_| Stop::Wifi)?;
    let phy = phy.file_name().and_then(OsStr::to_str).ok_or(Stop::Wifi)?;
    if !phy
        .strip_prefix("phy")
        .is_some_and(|n| n.parse::<u32>().is_ok())
    {
        return Err(Stop::Wifi);
    }
    let info = probe("iw", &["phy", phy, "info"], PROBE_TIMEOUT)
        .await
        .map_err(|_| Stop::NoChannel)?;
    let airdrop_channel = choose_channel(link.frequency, &info).ok_or(Stop::NoChannel)?;
    let routes = probe(
        "ip",
        &["-j", "-4", "route", "show", "default", "dev", &station],
        PROBE_TIMEOUT,
    )
    .await?;
    let gateway = gateway(&routes).ok_or(Stop::Wifi)?;
    if !ping(&station, gateway, "2").await {
        return Err(Stop::Wifi);
    }
    let since = format!(
        "@{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Stop::Wifi)?
            .as_secs()
    );
    wifi_log(&since).await?;
    if association(&station).await? != link {
        return Err(Stop::Wifi);
    }
    Ok(Plan {
        station,
        station_channel,
        airdrop_channel,
        link,
        gateway,
        since,
    })
}

#[derive(Default)]
struct Misses(u8);

impl Misses {
    fn check(&mut self, ping_ok: bool) -> Result<(), Stop> {
        self.0 = if ping_ok { 0 } else { self.0.saturating_add(1) };
        if self.0 >= 2 {
            Err(Stop::Wifi)
        } else {
            Ok(())
        }
    }
}

async fn monitor(plan: &Plan) -> Result<(), Stop> {
    let carrier = Path::new("/sys/class/net")
        .join(&plan.station)
        .join("carrier");
    let mut misses = Misses::default();
    loop {
        if !fs::read_to_string(&carrier).is_ok_and(|carrier| carrier.trim() == "1")
            || association(&plan.station).await? != plan.link
            || conn_lost(&wifi_log(&plan.since).await?, &plan.station)
        {
            return Err(Stop::Wifi);
        }
        misses.check(ping(&plan.station, plan.gateway, "1").await)?;
        sleep(Duration::from_millis(600)).await;
    }
}

fn private_runtime() -> io::Result<PathBuf> {
    let parent = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "AirDrop needs a private runtime directory",
            )
        })?;
    let dir = parent.join("airdropd");
    for path in [&parent, &dir] {
        let metadata = path.symlink_metadata()?;
        if !metadata.is_dir()
            || metadata.uid() != geteuid().as_raw()
            || metadata.mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "AirDrop runtime directory is not private",
            ));
        }
    }
    Ok(dir)
}

fn supports_managed_wake(daemon: &Path) -> bool {
    let Ok(file) = File::open(daemon) else {
        return false;
    };
    let mut body = String::new();
    file.take(256 * 1024).read_to_string(&mut body).is_ok() && body.contains(WAKE_HOOK)
}

fn record_stop(dir: &Path, reason: Stop) -> io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    writeln!(file, "{}", reason.marker())?;
    file.persist(dir.join(STOP_FILE))
        .map(|_| ())
        .map_err(|e| e.error)
}

fn allowed_nmcli(args: &[OsString]) -> bool {
    // Do not pass user-supplied switches, abbreviated verbs, mutating
    // commands, or auto-rescans through the compatibility adapter.
    let Some(args) = args
        .iter()
        .map(|arg| arg.to_str())
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let argument =
        |s: &str| !s.is_empty() && !s.starts_with('-') && !s.chars().any(char::is_control);
    match args.as_slice() {
        ["-t", "-f", "GENERAL.CONNECTION" | "GENERAL.STATE", "device", "show", name] => {
            argument(name)
        }
        ["-t", "-f", "SSID,FREQ", "device", "wifi", "list", "--rescan", "no"]
        | ["-t", "-f", "DEVICE,TYPE", "device"] => true,
        ["-t", "-f", "802-11-wireless.ssid" | "802-11-wireless.band", "connection", "show", name] => {
            argument(name)
        }
        _ => false,
    }
}

fn identity(config: &str) -> Option<&str> {
    let value = config.lines().rev().find_map(|line| {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        line.strip_prefix("MOCHI_AIRDROP_SERVICE_ID=")
            .map(str::trim)
    })?;
    let value = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
        .unwrap_or(value);
    (value.len() == 12
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(value)
}

pub(crate) fn persistent_identity() -> Option<String> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|dir| PathBuf::from(dir).join(".config")))?;
    let file = File::open(config.join("airdrop/config")).ok()?;
    let mut text = String::new();
    file.take(65_537).read_to_string(&mut text).ok()?;
    if text.len() > 65_536 {
        return None;
    }
    identity(&text).map(str::to_owned)
}

async fn graceful_stop(child: &mut Child) -> io::Result<()> {
    if let Some(pid) = child.id().and_then(|pid| Pid::from_raw(pid as i32)) {
        let _ = kill_process(pid, Signal::TERM);
    }
    match timeout(Duration::from_secs(20), child.wait()).await {
        Ok(result) => result.map(|_| ()),
        Err(_) => child.kill().await,
    }
}

async fn run_receiver(expected: u16) -> Result<(), String> {
    let dir = private_runtime().map_err(|e| e.to_string())?;
    let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
    let plan = tokio::select! {
        plan = prepare(Some(expected)) => match plan {
            Ok(plan) => plan,
            Err(reason) => {
                record_stop(&dir, reason).map_err(|e| e.to_string())?;
                return Err(reason.message().into());
            }
        },
        _ = term.recv() => return Ok(()),
        _ = interrupt.recv() => return Ok(()),
    };
    let identity =
        persistent_identity().ok_or("Run Mochi setup to restore the AirDrop receiver identity.")?;
    let env_dir = tempfile::Builder::new()
        .prefix("mochi-radio-")
        .tempdir_in(&dir)
        .map_err(|e| e.to_string())?;
    let shim = env_dir.path().join("nmcli");
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    fs::copy(executable, &shim).map_err(|e| e.to_string())?;
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o500)).map_err(|e| e.to_string())?;
    let path = std::env::join_paths([
        env_dir.path(),
        Path::new("/usr/bin"),
        Path::new("/usr/sbin"),
        Path::new("/bin"),
        Path::new("/sbin"),
    ])
    .map_err(|e| e.to_string())?;
    let data = crate::platform::local_dir();
    let confirm = env_dir.path().join(crate::consent::PROGRAM);
    fs::hard_link(&shim, &confirm).map_err(|e| e.to_string())?;
    let receiver = env_dir.path().join(crate::native_receive::PROGRAM);
    fs::hard_link(&shim, &receiver).map_err(|e| e.to_string())?;
    let daemon = data.join("airdrop-mt7921/daemon/airdropd");
    let managed_wake = supports_managed_wake(&daemon);
    let mut command = Command::new(daemon);
    command
        .arg("run")
        .env("PATH", path)
        // Read only the installed identity as data, never source configuration
        // that could reset PATH, select exclusive mode, or replace the consent hook.
        .env("AIRDROP_CONF", "/dev/null")
        .env("MOCHI_AIRDROP_SERVICE_ID", identity)
        .env("AIRDROP_CONFIRM", confirm)
        // Only the native service selects this receiver; installed
        // Mochi still follows the default OpenDrop launcher.
        .env("OPENDROP", receiver)
        .env("AIRDROP_TIDY_ON", "0")
        // Older checked-out launchers don't know the handoff flag. They
        // keep their wake helper until the reviewed v6 upgrade is applied.
        .env(
            crate::native_receive::MANAGED_WAKE,
            if managed_wake { "1" } else { "0" },
        )
        .env_remove("RX_WAKE_PID")
        .env("AIRDROP_MODE", "shared")
        .env("AIRDROP_ALWAYS", "1")
        .env("AIRDROP_DUALCHAN", "1")
        .env("AIRDROP_GO_FOLLOW", "0")
        .env("AIRDROP_SHARED_CH6", "0")
        .env("AIRDROP_GO_CHAN", plan.airdrop_channel.to_string())
        .env_remove("BASH_ENV")
        .env_remove("ENV")
        .kill_on_drop(true)
        .stdin(Stdio::null());
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("BASH_FUNC_") {
            command.env_remove(key);
        }
    }
    let ready = tokio::select! {
        biased;
        _ = term.recv() => return Ok(()),
        _ = interrupt.recv() => return Ok(()),
        ready = async {
            association(&plan.station).await.ok().as_ref() == Some(&plan.link)
                && wifi_log(&plan.since).await.is_ok_and(|log| !conn_lost(&log, &plan.station))
        } => ready,
    };
    if !ready {
        record_stop(&dir, Stop::Wifi).map_err(|e| e.to_string())?;
        return Err(Stop::Wifi.message().into());
    }
    println!(
        "AirDrop radio: Wi-Fi channel {}, AirDrop channel {}",
        plan.station_channel, plan.airdrop_channel
    );
    let mut child = command
        .spawn()
        .map_err(|err| format!("Could not launch the AirDrop receiver: {err}"))?;
    tokio::select! {
        result = child.wait() => {
            let result = result.map_err(|e| e.to_string())?;
            if result.success() { Ok(()) } else { Err(format!("AirDrop receiver exited: {result}")) }
        }
        result = monitor(&plan) => {
            let marker = result.map_err(|reason| (record_stop(&dir, reason), reason));
            graceful_stop(&mut child).await.map_err(|e| e.to_string())?;
            match marker {
                Err((Ok(()), reason)) => Err(reason.message().into()),
                Err((Err(err), _)) => Err(err.to_string()),
                Ok(()) => Ok(()),
            }
        }
        _ = term.recv() => graceful_stop(&mut child).await.map_err(|e| e.to_string()),
        _ = interrupt.recv() => graceful_stop(&mut child).await.map_err(|e| e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_managed_wake_abi_matches_the_shipped_launcher_patch() {
        let delta =
            include_str!("../../../windows/airdrop/patches/airdrop-mt7921-upgrade-v6.patch");
        let additions = delta
            .lines()
            .filter_map(|line| {
                line.strip_prefix('+')
                    .filter(|line| !line.starts_with("++"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let launcher = format!("start_receiver_wake() {{\n{additions}\n  :\n}}\n");
        let fixture = tempfile::NamedTempFile::new().unwrap();
        fs::write(fixture.path(), "start_receiver_wake() {\n  :\n}\n").unwrap();
        assert!(!supports_managed_wake(fixture.path()));
        fs::write(fixture.path(), &launcher).unwrap();
        assert!(supports_managed_wake(fixture.path()));
        fs::write(fixture.path(), launcher.replace("ABI v1", "ABI v2")).unwrap();
        assert!(!supports_managed_wake(fixture.path()));
    }

    #[test]
    fn chooses_the_same_legal_channel_without_changing_the_station() {
        let info = "* 5180.0 MHz [36]\n* 5220.0 MHz [44]\n* 5745.0 MHz [149]";
        for (freq, channel) in [
            (5180, 36),
            (5200, 44),
            (5240, 44),
            (5280, 44),
            (5500, 149),
            (5785, 149),
        ] {
            assert_eq!(choose_channel(freq, info), Some(channel));
        }
        let restricted = "* 5180.0 MHz [36] (disabled)\n* 5220.0 MHz [44] (no IR)\n* 5745.0 MHz [149]\n* 6695.0 MHz [149]";
        assert_eq!(choose_channel(5200, restricted), Some(149));
        assert_eq!(
            choose_channel(5200, "* 5220 MHz [44] (no IR)\n* 6695 MHz [149]"),
            None
        );
    }

    #[test]
    fn detects_roams_and_rejects_out_of_band_station_frequencies() {
        let start =
            parse_link("Connected to 11:22:33:44:55:66 (on wlan0)\n\tfreq: 5200.0").unwrap();
        let after = parse_link("Connected to 11:22:33:44:55:67 (on wlan0)\n\tfreq: 5200").unwrap();
        assert_ne!(start, after);
        assert_eq!(parse_link("Not connected."), None);
        assert_eq!(validate_band(40, start.frequency), Ok(()));
        assert_eq!(validate_band(5, 2432), Err(Stop::Band));
        assert_eq!(validate_band(149, 6695), Err(Stop::Band));
        assert!(conn_lost("wlan0: CTRL-EVENT-BEACON-LOSS", "wlan0"));
        assert!(!conn_lost("wlan02: CTRL-EVENT-DISCONNECTED", "wlan0"));
        assert_eq!(
            gateway(r#"[{"gateway":"192.0.2.1","dev":"wlan0"}]"#)
                .unwrap()
                .to_string(),
            "192.0.2.1"
        );
        let mut misses = Misses::default();
        assert!(misses.check(false).is_ok());
        assert!(misses.check(true).is_ok());
        assert!(misses.check(false).is_ok());
        assert_eq!(misses.check(false), Err(Stop::Wifi));
    }

    #[test]
    fn network_manager_adapter_refuses_modifications_and_only_reads_identity_as_data() {
        let allow = |line: &str| {
            allowed_nmcli(
                &line
                    .split_whitespace()
                    .map(OsString::from)
                    .collect::<Vec<_>>(),
            )
        };
        assert!(allow("-t -f GENERAL.CONNECTION device show wlan0"));
        assert!(allow("-t -f SSID,FREQ device wifi list --rescan no"));
        assert!(!allow("connection modify test 802-11-wireless.band a"));
        assert!(!allow("device connect wlan0"));
        assert!(!allow("-t -f SSID,FREQ device wifi list"));
        assert!(!allow("-t -f GENERAL.CONNECTION device show --help"));
        assert_eq!(
            identity("AIRDROP_MODE=exclusive\nexport MOCHI_AIRDROP_SERVICE_ID=\"012345abcdef\""),
            Some("012345abcdef")
        );
        assert_eq!(identity("MOCHI_AIRDROP_SERVICE_ID='$(danger)'"), None);
    }

    #[tokio::test]
    async fn stopping_the_guard_reaps_its_owned_receiver() {
        let mut child = Command::new("/usr/bin/sleep")
            .arg("10")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        timeout(Duration::from_secs(2), graceful_stop(&mut child))
            .await
            .unwrap()
            .unwrap();
        assert!(child.try_wait().unwrap().is_some());
    }
}
