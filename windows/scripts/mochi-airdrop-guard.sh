#!/usr/bin/env bash
# Runs as the Mochi user in the receiver service, including after UI restart.
set -euo pipefail
daemon=$1
expected_channel=$2
marker=$3
child=

stop_receiver() {
  if [[ -n "$child" ]]; then
    kill -TERM "$child" 2>/dev/null || true
    wait "$child" 2>/dev/null || true
  fi
}
trap stop_receiver EXIT
trap 'exit 0' TERM INT

stop_with_reason() {
  local temporary reason=${1:-wifi}
  temporary=$(mktemp "${marker}.XXXXXXXX")
  printf '%s\n' "$reason" > "$temporary"
  mv -fT -- "$temporary" "$marker"
  exit 1
}

# Give AirDrop a legal 20 MHz channel without changing the station's channel.
# Stay on the station's primary if the backend knows it. Otherwise use the
# nearest usable channel, preferring the AirDrop social channel on a tie.
select_airdrop_channel() {
  local frequency=$1
  LC_ALL=C awk -v station="$frequency" '
    $1 == "*" && $3 == "MHz" && $4 ~ /^\[(36|44|149)\]$/ {
      channel = substr($4, 2, length($4) - 2) + 0
      mhz = $2 + 0
      if (mhz != 5000 + 5 * channel ||
          tolower($0) ~ /disabled|no ir|no-ir|radar detection|no 20mhz|no-20mhz/) next
      distance = mhz > station ? mhz - station : station - mhz
      if (!best || distance < nearest || (distance == nearest && best == 36)) {
        best = channel
        nearest = distance
      }
    }
    END { if (!best) exit 1; print best }
  '
}

# The upstream script can ask NetworkManager to change bands. Its subprocess
# may inspect the station during this session, but cannot switch connections.
nmcli() {
  case " $* " in
    *" connection modify "*|*" connection up "*|*" device connect "*) return 1 ;;
  esac
  command nmcli "$@"
}
export -f nmcli

station=
for path in /sys/class/net/*; do
  [[ -r "$path/device/vendor" && -r "$path/device/device" ]] || continue
  [[ $(< "$path/device/vendor") == 0x14c3 && $(< "$path/device/device") == 0x0616 ]] || continue
  interface=${path##*/}
  iw dev "$interface" info | grep -q 'type managed' || continue
  [[ -z "$station" ]] || stop_with_reason
  station=$interface
done
[[ -n "$station" ]] || stop_with_reason

link_identity() {
  LC_ALL=C iw dev "$station" link | awk '/^Connected to / { peer=$3 } /freq:/ && peer { print peer, $2 }'
}
association=$(link_identity) || stop_with_reason
live_channel=$(iw dev "$station" info | awk '$1 == "channel" {print $2; exit}')
[[ -n "$association" && $expected_channel =~ ^[1-9][0-9]{0,2}$ && "$live_channel" == "$expected_channel" ]] ||
  stop_with_reason
frequency=${association##* }
frequency=${frequency%.0}
[[ $frequency =~ ^[1-9][0-9]{3}$ ]] || stop_with_reason
(( frequency >= 5000 && frequency < 5925 && frequency == 5000 + 5 * expected_channel )) ||
  stop_with_reason unsupported-band
phy=$(readlink -f "/sys/class/net/$station/phy80211") || stop_with_reason
[[ ${phy##*/} =~ ^phy[0-9]+$ ]] || stop_with_reason
available=$(LC_ALL=C iw phy "${phy##*/}" info) || stop_with_reason no-channel
AIRDROP_GO_CHAN=$(select_airdrop_channel "$frequency" <<< "$available") || stop_with_reason no-channel
export AIRDROP_GO_CHAN
gateway=$(ip -4 route show default dev "$station" | awk '$1 == "default" && $2 == "via" && !found++ {print $3}')
[[ -n "$gateway" ]] || stop_with_reason
ping -q -I "$station" -c 2 -W 1 "$gateway" >/dev/null || stop_with_reason
since=$(date +%s)
journalctl -b -u wpa_supplicant --since "@$since" --no-pager -o cat >/dev/null || stop_with_reason

# Confirm we are still on the same association before starting the radio.
[[ $(link_identity) == "$association" ]] || stop_with_reason
printf 'AirDrop radio: Wi-Fi channel %s, AirDrop channel %s\n' "$expected_channel" "$AIRDROP_GO_CHAN"
"$daemon" run &
child=$!
misses=0
while kill -0 "$child" 2>/dev/null; do
  [[ $(< "/sys/class/net/$station/carrier") == 1 && $(link_identity) == "$association" ]] || stop_with_reason
  wifi_log=$(journalctl -b -u wpa_supplicant --since "@$since" --no-pager -o cat) || stop_with_reason
  if grep -F "$station:" <<< "$wifi_log" | grep -Eq 'CTRL-EVENT-(BEACON-LOSS|DISCONNECTED)'; then
    stop_with_reason
  fi
  if ping -q -I "$station" -c 1 -W 1 "$gateway" >/dev/null; then
    misses=0
  else
    misses=$((misses + 1))
    (( misses < 2 )) || stop_with_reason
  fi
  sleep 0.6
done
wait "$child"
