#!/usr/bin/env bash
# No sudo or radio changes: exercise hardware gates and recreate the pinned
# third-party patch trees in isolated checkouts.
set -euo pipefail
repo="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
tmp_parent="${TMPDIR:-/tmp}"
[[ ! -d /tmp/opencode ]] || tmp_parent=/tmp/opencode
tmp="$(mktemp -d -p "$tmp_parent" mochi-stack-test.XXXXXXXX)"
trap 'rm -rf -- "$tmp"' EXIT
script="$repo/windows/scripts/install-airdrop-mt7922.sh"
patches="$repo/windows/airdrop/patches"

# Exercise the same parser the guard uses, with real iw-style output. Channel
# 40 is the station channel; the radio can use 44 without moving the station.
(
  source <(sed -n '/^select_airdrop_channel() {$/,/^}$/p' "$repo/windows/scripts/mochi-airdrop-guard.sh")
  channels=$'* 5180.0 MHz [36] (22.0 dBm)\n* 5220.0 MHz [44] (22.0 dBm)\n* 5745.0 MHz [149] (22.0 dBm)'
  [[ $(select_airdrop_channel 5180 <<< "$channels") == 36 ]]
  [[ $(select_airdrop_channel 5200 <<< "$channels") == 44 ]]
  [[ $(select_airdrop_channel 5240 <<< "$channels") == 44 ]]
  [[ $(select_airdrop_channel 5280 <<< "$channels") == 44 ]]
  [[ $(select_airdrop_channel 5500 <<< "$channels") == 149 ]]
  [[ $(select_airdrop_channel 5785 <<< "$channels") == 149 ]]
  restricted=$'* 5180.0 MHz [36] (disabled)\n* 5220.0 MHz [44] (22.0 dBm) (no IR)\n* 5745.0 MHz [149] (22.0 dBm)\n* 6695.0 MHz [149] (22.0 dBm)'
  [[ $(select_airdrop_channel 5200 <<< "$restricted") == 149 ]]
  if select_airdrop_channel 5200 <<< $'* 5220.0 MHz [44] (no IR)\n* 6695.0 MHz [149] (22.0 dBm)'; then
    printf 'An unavailable AirDrop channel was selected.\n' >&2
    exit 1
  fi
)

MOCHI_AIRDROP_SYSFS="$tmp/empty" bash "$script" --check > "$tmp/unsupported.log"
grep -q 'skipped' "$tmp/unsupported.log"
mkdir -p "$tmp/net/wlan0/device" "$tmp/drivers/mt7921e"
printf '0x14c3\n' > "$tmp/net/wlan0/device/vendor"
printf '0x0616\n' > "$tmp/net/wlan0/device/device"
ln -s "$tmp/drivers/mt7921e" "$tmp/net/wlan0/device/driver"
MOCHI_AIRDROP_SYSFS="$tmp/net" bash "$script" --check > "$tmp/supported.log"
grep -q 'Supported MT7922' "$tmp/supported.log"
if MOCHI_AIRDROP_SYSFS="$tmp/net" XDG_DATA_HOME="$tmp/isolated" bash "$script" --verify > "$tmp/verify.log" 2>&1; then
  printf 'Incomplete backend passed verification.\n' >&2
  exit 1
fi

# Clone only committed revisions; local working-tree edits must come solely
# from the tested patch bundle, not from the machine running this test.
for item in 'airdrop-mt7921:airdrop-mt7921-local' 'owl:owl-local'; do
  name="${item%%:*}"
  delta="${item#*:}"
  upstream="${XDG_DATA_HOME:-$HOME/.local/share}/mochi/$name"
  if [[ ! -d "$upstream/.git" ]]; then
    printf 'No local %s checkout; patch recreation test skipped (hardware-gate tests passed).\n' "$name"
    exit 0
  fi
  git clone --quiet --no-hardlinks "$upstream" "$tmp/$name"
  git -C "$tmp/$name" apply --check "$patches/$delta.patch"
  git -C "$tmp/$name" apply "$patches/$delta.patch"
  git -C "$tmp/$name" diff --binary | cmp - "$patches/$delta.patch"
  git -C "$tmp/$name" apply --reverse --check "$patches/$delta.patch"
done
install -m 644 "$repo/windows/airdrop/tests/test_awdl_rx.cpp" "$tmp/owl/tests/test_awdl_rx.cpp"
git -C "$tmp/owl" apply --reverse "$patches/owl-discovery-upgrade-v1.patch"
[[ "$(git -C "$tmp/owl" diff --binary | sha256sum | cut -d' ' -f1)" == 7dd07e0cb289b732aedd744e4ef61d54ac4643a12bc4390862e13fb5bae3166a ]]
git -C "$tmp/owl" apply --check "$patches/owl-discovery-upgrade-v1.patch"
git -C "$tmp/owl" apply "$patches/owl-discovery-upgrade-v1.patch"
git -C "$tmp/owl" diff --binary | cmp - "$patches/owl-local.patch"
# Installed trees upgrade only through reviewed, exact patch deltas.
git -C "$tmp/airdrop-mt7921" apply --reverse "$patches/airdrop-mt7921-upgrade-v5.patch"
[[ "$(git -C "$tmp/airdrop-mt7921" diff --binary | sha256sum | cut -d' ' -f1)" == 31ba47184cd76505cd2bd2853cbc22ff4493cd0d32d423cbb260ee63e8cb1665 ]]
git -C "$tmp/airdrop-mt7921" apply --reverse "$patches/airdrop-mt7921-upgrade-v4-local.patch"
[[ "$(git -C "$tmp/airdrop-mt7921" diff --binary | sha256sum | cut -d' ' -f1)" == 06d9fab8f3626923164030a6f011e3c939432241921ff9cf8f4818463354782d ]]
git -C "$tmp/airdrop-mt7921" apply "$patches/airdrop-mt7921-upgrade-v4-local.patch"
git -C "$tmp/airdrop-mt7921" apply "$patches/airdrop-mt7921-upgrade-v5.patch"
git -C "$tmp/airdrop-mt7921" diff --binary | cmp - "$patches/airdrop-mt7921-local.patch"
git -C "$tmp/airdrop-mt7921" apply --reverse "$patches/airdrop-mt7921-upgrade-v5.patch"
git -C "$tmp/airdrop-mt7921" apply --reverse "$patches/airdrop-mt7921-upgrade-v4.patch"
[[ "$(git -C "$tmp/airdrop-mt7921" diff --binary | sha256sum | cut -d' ' -f1)" == 634aa6736b81b4f92f25811972d64bc3420469e5cfa91e58b8d638afc1e033e8 ]]
git -C "$tmp/airdrop-mt7921" apply --reverse "$patches/airdrop-mt7921-upgrade-v3.patch"
[[ "$(git -C "$tmp/airdrop-mt7921" diff --binary | sha256sum | cut -d' ' -f1)" == 2231458af413e217047833006f7fac449dc67e26f9fbe0cfedc8f92bf7005c03 ]]
git -C "$tmp/airdrop-mt7921" apply --reverse "$patches/airdrop-mt7921-upgrade-v2.patch"
[[ "$(git -C "$tmp/airdrop-mt7921" diff --binary | sha256sum | cut -d' ' -f1)" == 16ab16d8f3459c9edc9b93525e98d7fa614894e43ccc5063447f42f51d45717b ]]
git -C "$tmp/airdrop-mt7921" apply --reverse "$patches/airdrop-mt7921-upgrade-v1.patch"
[[ "$(git -C "$tmp/airdrop-mt7921" diff --binary | sha256sum | cut -d' ' -f1)" == bb5c8a5f308361d765ae32d1ee30624830372340ecc36794422e13f12cb0446a ]]
git -C "$tmp/airdrop-mt7921" apply --check "$patches/airdrop-mt7921-upgrade-v1.patch"
git -C "$tmp/airdrop-mt7921" apply "$patches/airdrop-mt7921-upgrade-v1.patch"
git -C "$tmp/airdrop-mt7921" apply --check "$patches/airdrop-mt7921-upgrade-v2.patch"
git -C "$tmp/airdrop-mt7921" apply "$patches/airdrop-mt7921-upgrade-v2.patch"
git -C "$tmp/airdrop-mt7921" apply --check "$patches/airdrop-mt7921-upgrade-v3.patch"
git -C "$tmp/airdrop-mt7921" apply "$patches/airdrop-mt7921-upgrade-v3.patch"
git -C "$tmp/airdrop-mt7921" apply --check "$patches/airdrop-mt7921-upgrade-v4.patch"
git -C "$tmp/airdrop-mt7921" apply "$patches/airdrop-mt7921-upgrade-v4.patch"
git -C "$tmp/airdrop-mt7921" apply "$patches/airdrop-mt7921-upgrade-v5.patch"
git -C "$tmp/airdrop-mt7921" diff --binary | cmp - "$patches/airdrop-mt7921-local.patch"
# Exercise shared bring-up without changing any real interfaces.
(
  set +x
  source <(sed -n '/^stack_up() {$/,/^}$/p' "$tmp/airdrop-mt7921/daemon/airdropd")
  XDG_CONFIG_HOME="$tmp"
  HELPER=mock-helper DUALCHAN=0 EXCL=0 SHARED_CH6=0 channel=36
  log() { :; }
  head() { printf 'intersect\n'; }
  sudo() {
    [[ "$1 $2" == '-n mock-helper' ]] || return 1
    case "$3" in
      up) printf '{"active":%s,"chan":%s}\n' "$active" "$channel" ;;
      owl-start) [[ "$4" == "$channel" && "$5" == "$expected" ]] ;;
      *) return 1 ;;
    esac
  }
  ip() {
    case "$*" in
      '-o link show dev mon1 up') if [[ "$monitor_up" == yes ]]; then printf 'mon1 is up\n'; fi ;;
      '-6 addr show dev awdl0 scope link') printf 'inet6 fe80::1\n' ;;
      *) return 1 ;;
    esac
  }
  active=true monitor_up=yes expected=mon1
  stack_up
  [[ "$BUILT_ACKVIF" == "$expected" ]]
  active=true monitor_up=no expected=mon0
  stack_up
  [[ "$BUILT_ACKVIF" == "$expected" ]]
  active=false monitor_up=no expected=mon0
  stack_up
  [[ "$BUILT_ACKVIF" == "$expected" ]]
  SHARED_CH6=1 channel=6 active=true monitor_up=yes expected=mon1
  stack_up
  [[ "$BUILT_CHAN" == 6 && "$BUILT_ACKVIF" == mon1 ]]
  set_state() { [[ "$1" == error ]]; }
  monitor_up=no
  failure=0
  stack_up || failure=$?
  [[ "$failure" == 2 ]]
)
printf 'Shared radio uses the active ACK monitor when available.\n'
# Exercise owl-start without hardware or root. Only awdl0 may get a short queue;
# a queue configuration failure must not be reported as a successful radio.
python3 "$repo/tests/airdrop-tap-queue-test.py" "$tmp/airdrop-mt7921/daemon/airdrop-helper"
python3 "$repo/tests/airdrop-ack-filter-test.py" "$tmp/airdrop-mt7921/daemon/airdrop-helper"
bash "$repo/tests/airdrop-wake-lifecycle-test.sh" "$tmp/airdrop-mt7921/daemon/airdropd"
python3 "$repo/tests/airdrop-advertisement-test.py" "$tmp/airdrop-mt7921/tools/blewake-dbus.py"
installed_opendrop="${XDG_DATA_HOME:-$HOME/.local/share}/mochi/owl/.venv-opendrop"
opendrop_source="$(find "$installed_opendrop" -path '*/site-packages/opendrop/server.py' -print -quit 2>/dev/null || true)"
if [[ -n "$opendrop_source" ]]; then
  mkdir -p "$tmp/opendrop/opendrop"
  cp "$opendrop_source" "$tmp/opendrop/opendrop/server.py"
  security_patch="$patches/opendrop-receive-security.patch"
  progress_patch="$patches/opendrop-receive-progress.patch"
  tls_patch="$patches/opendrop-concurrent-tls.patch"
  finish_patch="$patches/opendrop-receive-finish.patch"
  retry_patch="$patches/opendrop-consent-retry.patch"
  close_patch="$patches/opendrop-consent-close.patch"
  if patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --dry-run --reverse < "$close_patch" >/dev/null 2>&1; then
    patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --reverse < "$close_patch" >/dev/null
  fi
  if patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --dry-run --reverse < "$retry_patch" >/dev/null 2>&1; then
    patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --reverse < "$retry_patch" >/dev/null
  fi
  if patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --dry-run --reverse < "$finish_patch" >/dev/null 2>&1; then
    patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --reverse < "$finish_patch" >/dev/null
  fi
  if patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --dry-run --reverse < "$tls_patch" >/dev/null 2>&1; then
    patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --reverse < "$tls_patch" >/dev/null
  fi
  if patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --dry-run --reverse < "$progress_patch" >/dev/null 2>&1; then
    patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --reverse < "$progress_patch" >/dev/null
  fi
  # Security overlaps workspace hunks, so unwind newest-first on this copy.
  if patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --dry-run --reverse \
      < "$security_patch" >/dev/null 2>&1; then
    patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --reverse \
      < "$security_patch" >/dev/null
  fi
  # Restore the pre-workspace baseline to prove both overlay directions.
  if patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --dry-run --reverse \
      < "$patches/opendrop-receive-workspace.patch" >/dev/null 2>&1; then
    patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --reverse \
      < "$patches/opendrop-receive-workspace.patch" >/dev/null
  fi
  # An already-installed receiver carries this patch. Applying it twice would
  # reverse it, so accept whichever state the copy is actually in.
  if ! patch --batch --forward --fuzz=0 -d "$tmp/opendrop" -p1 --dry-run --reverse \
      < "$patches/opendrop-verified-archive.patch" >/dev/null 2>&1; then
    patch --batch --forward --fuzz=0 -d "$tmp/opendrop" -p1 < "$patches/opendrop-verified-archive.patch" >/dev/null
  fi
  python3 "$repo/tests/opendrop-archive-test.py" "$tmp/opendrop/opendrop/server.py"
  patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" < "$patches/opendrop-receive-workspace.patch" >/dev/null
  patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --dry-run --reverse \
      < "$patches/opendrop-receive-workspace.patch" >/dev/null
  python3 "$repo/tests/opendrop-archive-test.py" "$tmp/opendrop/opendrop/server.py"
  patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" < "$security_patch" >/dev/null
  patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --dry-run --reverse < "$security_patch" >/dev/null
  patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" < "$progress_patch" >/dev/null
  patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --dry-run --reverse < "$progress_patch" >/dev/null
  patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" < "$tls_patch" >/dev/null
  patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --dry-run --reverse < "$tls_patch" >/dev/null
  patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" < "$finish_patch" >/dev/null
  patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --dry-run --reverse < "$finish_patch" >/dev/null
  patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" < "$retry_patch" >/dev/null
  patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --dry-run --reverse < "$retry_patch" >/dev/null
  patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" < "$close_patch" >/dev/null
  patch --batch --forward --fuzz=0 "$tmp/opendrop/opendrop/server.py" --dry-run --reverse < "$close_patch" >/dev/null
  "$installed_opendrop/bin/python" "$repo/tests/airdrop-tls-test.py" "$tmp/opendrop/opendrop/server.py"
  "$installed_opendrop/bin/python" "$repo/tests/airdrop-receive-test.py" "$tmp/opendrop/opendrop/server.py" --no-network
  cp "$(dirname "$opendrop_source")/config.py" "$tmp/opendrop/opendrop/config.py"
  identity_patch="$patches/opendrop-stable-service-id.patch"
  if patch --batch --forward -d "$tmp/opendrop/opendrop" -p1 --fuzz=0 --dry-run --reverse \
      < "$identity_patch" >/dev/null 2>&1; then
    patch --batch --forward -d "$tmp/opendrop/opendrop" -p1 --fuzz=0 --reverse < "$identity_patch" >/dev/null
  fi
  patch --batch --forward -d "$tmp/opendrop/opendrop" -p1 --fuzz=0 < "$identity_patch" >/dev/null
  patch --batch --forward -d "$tmp/opendrop/opendrop" -p1 --fuzz=0 --dry-run --reverse < "$identity_patch" >/dev/null
  "$installed_opendrop/bin/python" "$repo/tests/airdrop-identity-test.py" "$tmp/opendrop/opendrop/config.py"
  for name in client cli util; do
    cp "$(dirname "$opendrop_source")/$name.py" "$tmp/opendrop/opendrop/$name.py"
  done
  formats_patch="$patches/opendrop-file-formats.patch"
  if patch --batch --forward --fuzz=0 -d "$tmp/opendrop/opendrop" -p1 --dry-run --reverse \
      < "$formats_patch" >/dev/null 2>&1; then
    patch --batch --forward --fuzz=0 -d "$tmp/opendrop/opendrop" -p1 --reverse < "$formats_patch" >/dev/null
  fi
  patch --batch --forward --fuzz=0 -d "$tmp/opendrop/opendrop" -p1 < "$formats_patch" >/dev/null
  patch --batch --forward --fuzz=0 -d "$tmp/opendrop/opendrop" -p1 --dry-run --reverse < "$formats_patch" >/dev/null
  "$installed_opendrop/bin/python" "$repo/tests/airdrop-file-formats-test.py" \
    "$tmp/opendrop/opendrop/client.py" "$tmp/opendrop/opendrop/util.py"
  discovery_patch="$patches/opendrop-send-discovery.patch"
  if patch --batch --forward --fuzz=0 -d "$tmp/opendrop/opendrop" -p1 --dry-run --reverse \
      < "$discovery_patch" >/dev/null 2>&1; then
    patch --batch --forward --fuzz=0 -d "$tmp/opendrop/opendrop" -p1 --reverse < "$discovery_patch" >/dev/null
  fi
  patch --batch --forward --fuzz=0 -d "$tmp/opendrop/opendrop" -p1 < "$discovery_patch" >/dev/null
  patch --batch --forward --fuzz=0 -d "$tmp/opendrop/opendrop" -p1 --dry-run --reverse < "$discovery_patch" >/dev/null
  "$installed_opendrop/bin/python" "$repo/tests/airdrop-discovery-test.py" \
    "$tmp/opendrop/opendrop/client.py" "$tmp/opendrop/opendrop/cli.py"
  cp "$tmp/opendrop/opendrop/server.py" "$tmp/workspace-server.py"
  patch --batch --forward --fuzz=0 --reverse "$tmp/workspace-server.py" < "$close_patch" >/dev/null
  patch --batch --forward --fuzz=0 --reverse "$tmp/workspace-server.py" < "$retry_patch" >/dev/null
  patch --batch --forward --fuzz=0 --reverse "$tmp/workspace-server.py" < "$finish_patch" >/dev/null
  patch --batch --forward --fuzz=0 --reverse "$tmp/workspace-server.py" < "$tls_patch" >/dev/null
  patch --batch --forward --fuzz=0 --reverse "$tmp/workspace-server.py" < "$progress_patch" >/dev/null
  patch --batch --forward --fuzz=0 --reverse "$tmp/workspace-server.py" < "$security_patch" >/dev/null
  bash "$repo/tests/setup-airdrop-receiver-test.sh" "$tmp/workspace-server.py" \
    "$tmp/opendrop/opendrop/config.py" "$tmp/opendrop/opendrop/client.py" "$tmp/opendrop/opendrop/cli.py" "$tmp/opendrop/opendrop/util.py"
fi
if [[ -n "${MOCHI_TEST_HOSTAPD_TARBALL:-}" ]]; then
  printf '%s  %s\n' '2b3facb632fd4f65e32f4bf82a76b4b72c501f995a4f62e330219fe7aed1747a' \
    "$MOCHI_TEST_HOSTAPD_TARBALL" | sha256sum -c --status
  tar -xzf "$MOCHI_TEST_HOSTAPD_TARBALL" -C "$tmp"
  patch --batch --forward --fuzz=0 -d "$tmp/hostapd-2.11" -p1 < "$patches/hostapd-p2p-go-iftype.patch"
  patch --batch --forward --fuzz=0 -d "$tmp/hostapd-2.11" -p1 --dry-run --reverse \
    < "$patches/hostapd-p2p-go-iftype.patch" >/dev/null
fi
printf 'MT7922 hardware gates and clean-source patch reproduction passed.\n'
