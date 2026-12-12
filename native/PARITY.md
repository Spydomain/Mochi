# Native migration cutover criteria

The native executable in this directory is a preview. The release build and
tests for the preview are not a sign that it's safe to replace Mochi. This
checklist tracks what's needed before switching user services or installers.

- **Desktop and rendering:** Compare placement, compact and expanded sizes,
  fonts, text direction, colors, animation, wardrobe, and keyboard/accessibility
  with the installed app. Verify both fractional scaling and multi-monitor
  movement. The current renderer and Wayland surfaces are native; Win32,
  macOS, and the Linux desktop behavior still need parity.
- **Settings/desktop controls:** Verify round-trips for the installed settings,
  shortcuts, tray, notifications, autostart, pause, and window controls. The
  current native settings file stores only overrides and does not write to the
  installed app's configuration. Tray Open/Weekly Recap/Settings/Pause/Quit
  work on Wayland; wardrobe isn't linked to the native tray yet. Native
  history preference controls still need porting. The Linux Awake button
  is ported, defaults off, and releases its session-only idle request on
  toggle-off or exit. Check live behavior on additional Linux desktops.
- **Agents:** Match the original hooks, concurrent sessions, startup recovery,
  navigation, tool and edit details, usage, permission and question cards.
  Keep approval decisions bound to exactly what is rendered and explicitly
  clicked. The native relay remains isolated, and unsupported approvals must
  go back to the terminal.
- **Other views:** Port chat and its provider, file and key-store paths; media,
  clock/weather, system monitor, integration cards, sounds, and wellbeing.
  Weekly Recap now uses the shared Rust recorder and native weekly summary.
  Validate each view against the installed behavior.
- **AirDrop:** Retire the non-Rust radio and file-transfer helpers still used
  on Linux. Native MT7922 Find and Send now use Rust for Bluetooth wake,
  mDNS, name verification, outbound consent, and upload. A Rust receive
  engine passes local TLS, consent, and archive recovery tests. The opt-in
  native preview starts it with AWDL-only discovery and reports its verified
  status to the UI. The v6 launcher lets all three workflows share the Rust
  receiver's Bluetooth advertisement. The radio launcher and privileged
  radio components still need porting. Outgoing JPEG 2000
  thumbnails and link shares need parity.
  Verify a physical iPhone
  discovers Mochi and can send/receive
  files, shows consent, returns a decline, cancels promptly, and cleans up
  after restarts. Validate that the station stays associated throughout.
  Test supported 5 GHz configurations and Intel/MediaTek adapters separately;
  report an unsupported 2.4 GHz configuration without changing bands or
  disconnecting the user. Tests with fake peers can't waive these checks.
- **Release and cutover:** Build and test the native app on each supported
  desktop, including packaging, service startup, upgrade, and rollback.
  Record the checks and preserve working user settings. Only replace the
  installed app after passing these gates.

Current verification commands (from the repo root):

```sh
cargo test --locked --manifest-path native/Cargo.toml
cargo test --locked --manifest-path native/Cargo.toml -p mochi-airdrop -- --include-ignored
cargo test --locked --manifest-path native/Cargo.toml -p mochi-recap
cargo test --locked --release --manifest-path native/Cargo.toml \
  --test wayland_relay --test settings_wayland --test tray_wayland -- --ignored
cargo build --locked --release --manifest-path native/Cargo.toml
```
