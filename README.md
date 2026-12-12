# Mochi

Mochi is a Linux-first, Dynamic Island-style desktop companion built with Tauri, Rust, and TypeScript. Its compact top-edge capsule brings OpenCode and coding-agent activity, MPRIS media controls, battery status, time, and weather together without taking over your desktop. On Linux, an optional AirDrop backend exchanges files with nearby iPhones on supported hardware. The repository also contains Windows and Apple-platform source.

[Watch the inline demo](#screenshots-and-video) · [Open the MP4](docs/media/mochi-demo.mp4)

## Documentation

| Guide | Purpose |
| --- | --- |
| [Linux installation](#install-on-linux) | Automated setup, autostart, updates, and everyday use. |
| [Desktop development and Windows](windows/README.md) | Shared client architecture, source builds, testing, and packaging. |
| [Linux AirDrop](windows/airdrop/README.md) | Hardware requirements, consent, recovery, diagnostics, and pinned source bundles. |
| [Optional iPhone relay](relay/README.md) | Self-hosted Apple Live Activity integration; unrelated to AirDrop. |

## What Mochi does

- **Agent activity and chat:** follow supported coding-agent sessions, respond to prompts, and chat through your existing OpenCode installation. Setup installs the OpenCode hook and starts its local service; it does not install Llama.
- **Media:** play, pause, skip, and select players exposed through Linux MPRIS. A browser or page must publish a controllable media session for these buttons to work.
- **System and power:** view process and network snapshots, see battery charge and charging state, and use the optional Awake control to inhibit screen-idle blanking on supported Linux desktops.
- **AirDrop (Linux, experimental):** control an optional AWDL receiver and select a specific nearby recipient for file sharing. Hardware support varies; a real iPhone transfer is required to verify it on your machine. On the MT7922 development machine, both receiving an iPhone photo and sending a small test JPEG to an iPhone have been verified. See [AirDrop setup](#airdrop-style-sharing-on-linux).
- **Clock and weather:** show local 12-hour time and, if you opt in, live conditions and subtle weather animation behind the Clock card.
- **A little personality:** Mochi reacts to music, charging changes, low battery, and the time of day. Reminders and animations stay inside the expanded capsule.

The four small companion pills are configurable in Settings. The capsule retracts after inactivity and reopens from the top-edge hover area.

### Screenshots and video

[![Animated Linux demo: Mochi opens its Clock and weather card, prompts for an iPhone AirDrop, and shows transfer completion](docs/media/mochi-demo.gif)](docs/media/mochi-demo.mp4)

*Recorded from the running Linux app on October 18, 2026. This 27-second edit shows Clock and weather, a real iPhone consent prompt, measured transfer progress, and completion. Excerpts play at their recorded speed; waits are omitted and compact indicators are enlarged for readability. No audio or transferred-file contents are included. Click the GIF for the [MP4 version](docs/media/mochi-demo.mp4).*

| Clock and weather | Incoming AirDrop |
| --- | --- |
| ![Mochi's Clock card with Kathmandu weather, four companion pills, battery status, AirDrop, and Awake](docs/media/mochi-overview.png) | ![An actual incoming iPhone video request with explicit Decline and Accept buttons](docs/media/mochi-airdrop-request.png) |

*Actual desktop captures, cropped to Mochi. Weather stays behind the Clock card. Other platforms and desktop themes may look different.*

| Receiving | Completed |
| --- | --- |
| ![Mochi's compact AirDrop indicator displaying measured progress](docs/media/mochi-airdrop-progress.png) | ![Mochi's compact AirDrop indicator showing successful receipt](docs/media/mochi-airdrop-received.png) |

[Open the Linux demo as MP4](docs/media/mochi-demo.mp4) · [View the overview](docs/media/mochi-overview.png) · [View the consent prompt](docs/media/mochi-airdrop-request.png).

The recorded iPhone → Mochi test received a 76.44 MB video. The receiver verified its archive, saved the video, and returned HTTP 200; its reported average was about 1.01 MB/s. It also logged an incomplete HTTP-ending warning after the verified archive arrived. These observations describe this development-machine transfer, not universal compatibility or maximum speed. A separate Mochi → iPhone test delivered a 19 KB generated JPEG after the phone accepted it; the user confirmed the image arrived. Requests need an explicit **Accept**; unanswered Mochi prompts expire after 15 seconds. See the [capture notes](docs/media/README.md) for provenance and editing details.

## Install on Linux

The setup script supports Arch-family, Debian/Ubuntu-family, Fedora-family, and openSUSE-family desktops with the required WebKitGTK 4.1 packages. It targets x86_64 and aarch64. Immutable/OSTree hosts and distributions without the required packages need a manual setup. Run it as your desktop user. It asks for `sudo` when system packages need installing. For AirDrop, follow the [Owly and Omdrop setup](#other-linux-wi-fi-adapters-omdrop) separately.

```bash
git clone https://github.com/Spydomain/Mochi.git
cd Mochi
./mochi-full-setup.sh --check   # inspect dependencies without changing anything
./mochi-full-setup.sh           # install, build, configure, and launch
```

Setup installs the required distro packages, Node.js 24 LTS locally if the existing Node is unsuitable, Rust, OpenCode v2 if needed, the app, and its hook. It runs the frontend tests before installing the release build. The first run downloads dependencies and can take several minutes. Review the script and its upstream installers before running it.

| Setup option | Effect |
| --- | --- |
| `--check` | Inspect the environment without installing or launching. A nonzero exit can indicate missing prerequisites. |
| `--no-launch` | Install and configure autostart without immediately launching Mochi. |
| `--no-airdrop` | Skip legacy MT7922 radio provisioning. This is the default. |

On Niri, setup enables a user `systemd` service for graphical login. On other desktops it writes an XDG autostart entry. It also configures a daily timer—or a login-time fallback without user `systemd`—to remove **Mochi chat sessions** older than 30 days without deleting other OpenCode work. Setup keeps your local Git checkout and existing preferences, while setting autostart, hover opening, English, and OpenCode as its defaults. It does not reset or pull the repository. Use `./mochi-full-setup.sh --no-launch` if you want to install without starting the app immediately.

### Update

```bash
./update-mochi.sh
```

The updater checks this repository's default branch. It leaves an up-to-date, complete installation unchanged, fast-forwards a clean checkout when a new commit exists, and rebuilds through the same setup script. If a previous installation stopped partway through or its app helpers are missing or outdated, it retries setup. Finish any outgoing AirDrop send or file selection before updating so setup can safely restart the app. Updates skip legacy radio provisioning. The updater refuses to overwrite local edits or merge divergent histories.

### Uninstall

Run as your desktop user, **not** with `sudo`:

```bash
./uninstall-mochi.sh --dry-run   # preview without changing anything
./uninstall-mochi.sh             # remove app, launchers, user services and managed hooks
# Also delete Mochi settings/logs/history/cache and incomplete-transfer recovery:
./uninstall-mochi.sh --purge --remove-airdrop-system
```

Setup also installs `~/.local/share/mochi/bin/uninstall-mochi`, so the checkout
is not needed. Paths honor `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`
and `XDG_STATE_HOME`. Removal asks for confirmation; `--yes` skips only that
question, not safety checks. Finish sends/file selection and **turn AirDrop off**
first; uninstall refuses an active receiver instead of disrupting transfers or
Wi-Fi.

The uninstaller detects the same Arch, Debian/Ubuntu, Fedora/RHEL, and openSUSE
families as setup. It removes the installed user services or XDG autostart
entries that actually exist, rather than assuming a desktop from the distro
name. Unknown and immutable distributions can still use safe XDG cleanup.
`--check` is an alias for the non-destructive `--dry-run`. Shared system
packages are never removed with `apt`, `pacman`, `dnf`, or `zypper`.

By default, preferences, history, logs and private recovery data remain for a
reinstall. `--purge` deletes them, including staged incomplete files. Received
files and the chosen save folder are never deleted; overlapping managed/save
directories require manual review. Autostart backups and backups of edited
agent configurations are retained. Hooks are removed selectively, preserving
other commands and restoring Claude's previous status line when available.

`--remove-airdrop-system` additionally requests `sudo` to remove privileged
AirDrop helpers whose bytes match the installed backend sources/builds, plus
the exact current-user sudoers rules. These upstream-named helpers may be shared
with a separate AirDrop installation; omit this option if you still use one.
Run it **with the initial uninstall**, while those comparison sources exist.
Unknown/modified helpers are kept for manual review; unexpected sudoers rules
abort cleanup. Preexisting/shared OpenDrop identity (`~/.opendrop`), third-party
AirDrop configuration, distro packages, Rust, OpenCode, its sessions, other
agents and your source checkout are never removed. No network reset or global
radio/TCP changes are performed.

### Check the running app

```bash
systemctl --user status mochi-app.service
journalctl --user -u mochi-app.service -n 100 --no-pager
opencode service status
```

On non-Niri desktops, check `~/.config/autostart/mochi.desktop` instead of the Mochi service. Settings live at `~/.config/mochi/settings.json`, local logs at `~/.local/share/mochi/mochi.log`, and installed binaries under `~/.local/share/mochi/bin/`.

### App is running but the island is invisible

On Linux, WebKit's renderer can fail independently of the app, so an active
service does not prove that the island is drawing. Mochi logs renderer exits and
reloads a crashed page or a renderer unresponsive for 30 seconds, with at most
three reloads per ten minutes. Normal idle retraction does not trigger recovery.
Reloading resets the page's transient UI state, but preserves preferences and
does not restart an independent AirDrop receiver.

If this follows a GPU reset (`journalctl -b -k`), use software rendering for
Mochi. For the Niri service, run `systemctl --user edit mochi-app.service` and add:

```ini
[Service]
Environment=LIBGL_ALWAYS_SOFTWARE=1
```

Then run `systemctl --user daemon-reload` and
`systemctl --user restart mochi-app.service`. For other desktops, launch with
`LIBGL_ALWAYS_SOFTWARE=1 ~/.local/share/mochi/bin/mochi` after closing
the existing instance. This uses CPU-backed WebKit compositing without changing
the desktop compositor's GPU use; persistent driver faults or exhausted system memory still need
attention. Finish any outgoing file selection or transfer before restarting.

On hybrid NVIDIA/Mesa systems, `LIBGL_ALWAYS_SOFTWARE` only affects Mesa.
If WebKit still selects NVIDIA, also set `__GLX_VENDOR_LIBRARY_NAME=mesa` and
`__EGL_VENDOR_LIBRARY_FILENAMES` to your distro's Mesa EGL vendor JSON (commonly
`/usr/share/glvnd/egl_vendor.d/50_mesa.json`; verify that it exists first).
Leave WebKit compositing and its default renderer enabled: forcing
`WEBKIT_DISABLE_COMPOSITING_MODE=1` or `WEBKIT_DISABLE_DMABUF_RENDERER=1` can
leave transparent holes in the capsule during closing animations.

## Weather and location

Weather is optional. **Find city** saves the city you choose. **Locate me** requests a fresh device fix on every app start and daily while Mochi runs; if location services are late after login, it retries after 2 minutes and then 10 minutes later. Mochi accepts only fixes reported within 5 km. A coarse GeoClue/IP-level result is not presented as your exact city: your last saved city remains in use until a better fix arrives. If your device cannot provide one, use Find city.

With live weather enabled, Mochi sends the selected coordinates to Open-Meteo for a forecast at most every 15 minutes. An accepted device fix is sent to OpenStreetMap Nominatim to obtain a city name; if naming fails, its coordinates can still provide weather. Older IP-only preferences remain separate and use ipwho.is. Offline night-sky animation uses local time without a weather request.

## AirDrop-style sharing on Linux

Mochi’s **AirDrop** switch can use the built-in MT7922 receiver in guarded shared mode. Set it up with `./mochi-full-setup.sh --legacy-airdrop`. On 5 GHz, Mochi automatically picks an available AirDrop channel (36, 44, or 149) without changing your Wi-Fi channel. The switch is unavailable on 2.4 GHz. Mochi stops AirDrop if the association changes, the driver reports beacon loss, or the Wi-Fi gateway stops answering. [MT7922 receiver and file recovery](windows/airdrop/README.md).

### Other Linux Wi-Fi adapters (Omdrop)

On Arch/CachyOS, review and install the [omdrop-owl AUR package](https://aur.archlinux.org/packages/omdrop-owl) (which pulls in Owly) and set up Omdrop:

```bash
yay -S omdrop-owl
sudo pacman -S --needed python-libarchive-c keyutils python-gobject
mkdir -p "$HOME/.local/share/mochi"
git clone https://github.com/netmojo-systems/omdrop-plugin.git "$HOME/.local/share/mochi/omdrop-plugin"
"$HOME/.local/share/mochi/omdrop-plugin/bin/omdrop" setup
owly doctor
~/.local/bin/omdrop doctor
```

On other distributions see the [Owly install instructions](https://github.com/t4t5/owly#install) and [Omdrop’s non-Omarchy instructions](https://github.com/netmojo-systems/omdrop-plugin#on-other-linux-systems).

On Intel, `owly doctor` identifies your card’s mode. The AX211 with PCI ID `8086:51f0` supports concurrent mode with the laptop connected on either band. Most other supported Intel cards use exclusive mode, which Mochi permits only on an unassociated radio. For those systems, use Ethernet or a separate compatible AirDrop adapter while your main Wi-Fi remains on 2.4 GHz or 5 GHz. Set `station` in `/etc/owly/radio.toml` to the intended interface, then verify it with `owly doctor`. [Owly’s hardware matrix](https://github.com/t4t5/owly#supported-hardware).

To send to your iPhone, enable **Everyone for 10 Minutes**, keep it unlocked, and close its Share → AirDrop sheet. In Mochi, turn on AirDrop, select **Find iPhone**, and choose the named recipient before selecting your files. To receive from the iPhone, use its **Share → AirDrop** sheet with the Mochi receiver on. Omdrop handles incoming consent and visibility. Its Everyone mode can accept files from nearby senders, so configure Contacts Only in Omdrop if needed. An active firewall must allow TCP 8771 on `awdl0` for receiving.

## Media and troubleshooting

Linux media controls use the player's MPRIS interface. Mochi sends previous/next commands even when a player reports stale capability flags, but the player or page may still ignore them. To see what your desktop exposes:

```bash
playerctl -l
playerctl metadata
```

| Symptom | First check |
| --- | --- |
| The capsule does not reopen | Move the pointer to the top-center edge; then inspect the app service or local log. |
| Media controls do nothing | Start eligible media and confirm the browser or app appears in `playerctl -l`. |
| Locate me names no new city | Check desktop location permission and GeoClue accuracy; use Find city if the only fix is coarse. |
| Chat reports a local connection error | Check `opencode service status`, then try `opencode service start`. |
| Codex activity or approval cards are missing | In Mochi, open **Settings → Agents** and install the Codex hooks. In Codex CLI, use `/hooks` to review and trust Mochi’s entries. If you migrated from Coucou, check that the command is `mochi-hook`, not `coucou-hook`. |
| OpenCode still appears busy after stopping | The managed V2 plugin handles execution completion/interruption and reconciles missed stop events against OpenCode's activity API. Reinstall the managed plugin from Mochi settings/setup if an old copy is loaded; do not restart active sessions just to clear a card. A different running OpenCode session can legitimately keep the shared pill active. |
| An AirDrop request is declined automatically | Answer the island's consent prompt within 15 seconds. If no prompt appears, check the app and receiver logs; never enable blanket acceptance as a workaround. |
| An AirDrop upload is incomplete | Leave the originals on the iPhone, retry a small file, and inspect the [recovery and diagnostics guide](windows/airdrop/README.md#storage-and-recovery). |
| Awake is off but the laptop has not suspended | Awake off releases Mochi's idle inhibitor; your desktop's screen-off and suspend timeouts still apply. Check those timeouts and other apps' inhibitors before reporting a regression. |

## Report a bug

Report reproducible bugs through [GitHub Issues](https://github.com/Spydomain/Mochi/issues) or email [contactme@bikashkumarsarraf.com.np](mailto:contactme@bikashkumarsarraf.com.np). Include your OS/desktop, Mochi version or commit, what you expected, what happened, and steps to reproduce. A screenshot or short video helps when the issue is visual. For AirDrop, include the adapter model, whether the receiver was on, and whether Wi-Fi stayed connected; note that iPhone → Mochi partial uploads and Mochi → iPhone discovery are not yet guaranteed to work on every device. **Redact** sender names, filenames, tokens, chat text, and other private details before attaching logs or captures.

## Privacy and scope

Mochi's Linux agent hook uses a private same-user Unix socket, not a public Internet listener. Its settings and logs are local, but they may contain session names or other sensitive context. OpenCode uses your configured agent, model provider, plugins, and permissions; a prompt asking it not to use tools is not a security boundary. Optional integrations and live weather contact their respective services only when enabled. Review those services before using Mochi with sensitive work.

The Linux installer is the supported path documented here. The shared Tauri client has a separate [Windows/development guide](windows/README.md); the repository also contains macOS/iOS source and an [optional Apple Live Activity relay](relay/README.md). This README does not claim that prebuilt packages are published for every platform.

## Development

```bash
cd windows
npm ci
npm test
npm run build
cargo test --manifest-path src-tauri/Cargo.toml --lib
```

For prerequisites, development servers, checkout-move recovery, and platform packaging, use the [desktop development guide](windows/README.md). Documentation and screenshots describe the checked source and observed Linux behavior, not a certification that every distribution, browser, or adapter has been tested.

## License

Mochi is distributed under the [MIT License](LICENSE). It builds on [Coucou](https://github.com/Louis-CFM/coucou) (also MIT-licensed); the original project and author are credited below. The optional AirDrop stack downloads separate third-party software, and the bundled [AirDrop source patches](windows/airdrop/README.md) have their own upstream licensing terms. Mochi's MIT license does not relicense those components.

**Mochi is a modified version of [Coucou](https://github.com/Louis-CFM/coucou). Special thanks to [Louis-CFM](https://github.com/Louis-CFM) and the Coucou project for the original foundation.**

Questions and bug reports: [contactme@bikashkumarsarraf.com.np](mailto:contactme@bikashkumarsarraf.com.np).
