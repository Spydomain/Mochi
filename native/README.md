# Mochi native Rust preview

This is the first part of the native port. Cargo builds the island directly
from Rust. It does not build or link Tauri, a WebView, or GTK. The renderer
and island state have no window-system dependency; the current window backend
uses Wayland layer-shell, so it runs on Niri and other compatible compositors.

From the repository root with Rust 1.89 or later:

```sh
cargo test --locked --manifest-path native/Cargo.toml
cargo run --locked --manifest-path native/Cargo.toml -- --side-by-side
```

The native island uses the original 720 × 320 transparent surface, compact
and expanded dimensions, top-edge placement, and card colors. It renders
installed system and monospace fonts in Rust. It reads the existing position,
hover preference, pill colors, and Santa hat without writing to settings.
Other outfits, animations, and views still need porting.

By default it uses the original island position. Use `--side-by-side` to
move the preview below an installed compact island for comparison. Use the
existing hover preference or left-click to open, and right-click to quit the
preview. Pass `-- --smoke-test` to check that the compositor acknowledges a
rendered frame.

Pass `--tray` to publish a separate “Mochi · Rust preview” status-notifier
item on desktops with a compatible panel. The menu opens the island, Weekly
Recap, or Settings, pauses or resumes the preview, and quits it. Pause hides the
island and returns any waiting approval to the terminal without a decision;
it doesn't turn off the AirDrop receiver or interrupt a file already sending.
If the tray host disappears, the preview leaves Pause so it remains usable.
The preview doesn't register any tray item by default.

By default the preview does not bind a relay socket, edit Mochi's settings, or
start AirDrop. To test live agent activity without touching the installed app,
pass `--relay-dir` an absolute directory owned by you and accessible only to
you. Point test invocations of the existing `mochi-hook` at that directory
with `XDG_RUNTIME_DIR`. Do not point the preview at your desktop's active
relay directory.

Weekly Recap reads the installed history without changing it. To also record
sessions in the native history, pass `--record-history` with your isolated
`--relay-dir`. New history goes to
`${XDG_DATA_HOME:-~/.local/share}/mochi-native/recap.json` and respects the old
history preference when first initialized. Only the project basename, agent,
timestamps, and counts are stored. The recorder uses a 12-week window and only
counts explicit approval decisions. With recording enabled the Monday recap
can also open after 8 am; approvals and AirDrop consent take priority.

Open the native Settings window with the island's gear, AirDrop's “Save folder
& name” button, or `mochi-native --settings`. It supports hover, the main
workspace pill, interface language, returning the island to its default
position, and the AirDrop name and destination. The window uses the
compositor's keyboard layout. It saves only native overrides to
`${XDG_CONFIG_HOME:-~/.config}/mochi-native/settings.json`; the installed
app's settings remain the read-only defaults. The preview applies changes
in place. An already running AirDrop receiver keeps its current preferences
until it is turned off and back on.

The Linux overview's Awake button follows the installed visibility setting.
It starts off for every process and asks the desktop to keep the screen awake
only after a click. Turn it off or quit the preview to restore idle handling.
The Settings toggle only controls visibility; if Awake is on, the button
remains visible until you turn it off. Its automated test uses a private D-Bus
daemon so it does not change the laptop's idle policy.

The overview uses the original left activity card and right-hand pill grid.
Click a pill to focus it, and scroll over the overview to look through that
agent's recent prompts and tools. Multiple sessions from the same agent
share a pill; finishing one cannot replace another session's current work.
The preview reads the installed language choice and uses Mochi's existing
translation catalogs where keys are available.

The first native approval card handles short Codex Bash requests. It shows
the exact command and working directory, and answers only after a complete
click on a displayed button after the existing 600 ms click guard. Other
requests, expired requests, and commands
that cannot fit go back to the terminal. No tool runs inside the preview.

AirDrop's existing Rust backend is shared with the current app. To open the
native panel beside your installed Mochi without changing the radio:

```sh
cargo run --locked --manifest-path native/Cargo.toml -- --side-by-side --airdrop-panel
```

The panel has power, discovery, exact-recipient send, measured progress, and
incoming consent controls. Control is opt-in via `--airdrop-control` and is
disabled while the installed Mochi relay is active. The native preview reads
the installed AirDrop name and save folder. It still uses the existing
radio launcher and privileged radio helpers. On MT7922, the native build replaces the shell Wi-Fi guard and the
incoming consent hook with Rust. It uses the desktop file chooser portal
directly, without the legacy Python picker; this requires a working
FileChooser portal on the desktop. Find and Send use the same native
BlueZ wake broadcast without scanning, pairing, or reconfiguring the
Bluetooth adapter. Native MT7922 discovery no longer launches Python:
it browses on a scoped `awdl0` socket and resolves names with a bounded
TLS `/Discover` request. Cached names are display-only. The native sender
uses the selected service for one `/Ask` and one DVZip `/Upload` on the same
TLS connection. It keeps temporary data private and anonymous, reports
acknowledged bytes when available, and waits for a successful HTTP
response before reporting completion. The native sender does not
yet include the optional JPEG 2000 preview in the phone's consent card.
The Rust receive engine now serves discovery, asks the island for a
decision, and checks the scoped peer and transfer ID before reading an
upload. It validates DVZip and ODC files before publishing. Interrupted
transfers can recover whole files without publishing partial ones or
overwriting downloads. When you explicitly enable AirDrop in the native
preview, the radio guard selects the Rust receiver and checks that it
announced itself on `awdl0`. Only a verified receiver process can supply
progress to the island. The installed app still uses OpenDrop. With the v6
radio launcher, the Rust receiver owns the Bluetooth advertisement and
Find and Send reuse it. Older launchers keep their receiver-side wake
helper until upgraded. The privileged radio components remain external.
Physical iPhone testing is still required before cutover. The guard selects an AirDrop channel without
switching the Wi-Fi connection and stops the receiver if it detects a
loss of connectivity.

It does not start the radio automatically. `mochi-native --airdrop-status`
checks the receiver. `mochi-native --airdrop-guard-check` queries the
current MT7922 Wi-Fi link and pings the local gateway without launching the
receiver or reconfiguring Wi-Fi. Tests:

```sh
cargo test --locked --manifest-path native/Cargo.toml -p mochi-airdrop -- --include-ignored
```

The opt-in chooser and Bluetooth tests use private D-Bus daemons.
The discovery and transfer TLS tests use IPv6 loopback and temporary
certificates. One test sends files all the way from the Rust sender to the
Rust receiver; IPC and archive tests cover consent, declines, replay,
partial recovery, and file collisions. The archive check also reads the
decoded CPIO with `bsdtar`. These tests don't use the real radio or send
anything to a phone.

To check whether a Wayland idle inhibitor is active without changing
the screen, lock, or suspend settings:

```sh
cargo run --locked --manifest-path native/Cargo.toml --example idle-observer
```

Leave the keyboard and pointer alone for the short test. If input is
idle while desktop idle is not, the compositor is suppressing idle.

With the existing hook installed on a layer-shell Wayland desktop, run the
isolated live relay test with:

```sh
cargo test --locked --manifest-path native/Cargo.toml --test wayland_relay -- --ignored
cargo test --locked --manifest-path native/Cargo.toml --test settings_wayland -- --ignored
cargo test --locked --manifest-path native/Cargo.toml --test tray_wayland -- --ignored
```

The current desktop builds and installer still use Tauri. The remaining Settings
sections, wardrobe tray action, accessibility, broader approval support, and non-Wayland platform
backends are not yet ported. Keep the current app until the native build
passes its key integration tests, including AirDrop consent and real
send/receive. The installer, Apple targets, and remaining non-Rust helpers
are separate migration work. See [the cutover criteria](PARITY.md).
