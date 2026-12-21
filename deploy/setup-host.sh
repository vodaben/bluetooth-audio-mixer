#!/usr/bin/env bash
# One-time root setup for Ubuntu 26.04 Desktop.
#   sudo bash setup-host.sh [username] [--autologin] [--port80]
# --autologin logs the user in on the console (tty1), for a headless host with calls on: obexd
# (contacts) only runs while the user has an active login on a seat. See docs/calls.md.
# --port80 lets the mixer, which doesn't run as root, serve the web UI on port 80.
# Safe to run more than once.
set -euo pipefail
USER_NAME= AUTOLOGIN= PORT80=
for arg in "$@"; do
  case "$arg" in
    --autologin) AUTOLOGIN=1 ;;
    --port80) PORT80=1 ;;
    -*) echo "unknown option: $arg"; exit 1 ;;
    *) USER_NAME="$arg" ;;
  esac
done
USER_NAME="${USER_NAME:-${SUDO_USER:-}}"
[ "$(id -u)" = 0 ] || { echo "run with sudo"; exit 1; }
[ -n "$USER_NAME" ] || { echo "usage: sudo bash $0 <username> [--autologin] [--port80]"; exit 1; }

CONF=/etc/bluetooth/main.conf
[ -f "$CONF.orig" ] || cp "$CONF" "$CONF.orig"

# set_key <section> <key> <value>: replace an existing (possibly commented) key in that section, or add it
set_key() {
  python3 - "$CONF" "$1" "$2" "$3" <<'PY'
import re, sys
path, sec, key, val = sys.argv[1:]
out, cur, done = [], None, False
for line in open(path).read().splitlines():
    m = re.match(r'^\s*\[(.+?)\]\s*$', line)
    if m:
        if cur == sec and not done:
            out.append(f"{key} = {val}"); done = True
        cur = m.group(1)
    elif cur == sec and re.match(rf'^\s*#?\s*{re.escape(key)}\s*=', line):
        if not done:
            out.append(f"{key} = {val}"); done = True
        continue
    out.append(line)
if not done:
    if cur == sec: out.append(f"{key} = {val}")
    else: out += ["", f"[{sec}]", f"{key} = {val}"]
open(path, "w").write("\n".join(out) + "\n")
PY
}
set_key General Class 0x200414            # Audio/Video: Loudspeaker
set_key General DiscoverableTimeout 0
set_key General FastConnectable true
set_key Policy AutoEnable true
echo "✓ $CONF updated (original kept as $CONF.orig)"

# The hostname plugin overrides the class with "Computer"; turn it off.
BIN=$(systemctl cat bluetooth | awk -F= '/^ExecStart=/{print $2; exit}' | awk '{print $1}')
mkdir -p /etc/systemd/system/bluetooth.service.d
cat > /etc/systemd/system/bluetooth.service.d/override.conf <<UNIT
[Service]
ExecStart=
ExecStart=$BIN --noplugin=hostname
UNIT
echo "✓ bluetoothd will start with --noplugin=hostname"

# Keep running with the lid closed.
mkdir -p /etc/systemd/logind.conf.d
cat > /etc/systemd/logind.conf.d/50-bluetooth-audio-mixer.conf <<'LOGIND'
[Login]
HandleLidSwitch=ignore
HandleLidSwitchExternalPower=ignore
HandleLidSwitchDocked=ignore
LOGIND
echo "✓ lid close ignored (takes effect after reboot)"

# Never sleep. The login screen suspends the machine after ~20 min idle when nobody is
# logged in, which stops the mixer (and networking) until someone wakes it.
systemctl mask --quiet sleep.target suspend.target hibernate.target hybrid-sleep.target suspend-then-hibernate.target
echo "✓ suspend and hibernate disabled"

# With nobody logged in, the login screen owns the seat, so only its user gets the sound card
# and the mixer's PipeWire falls back to "Dummy Output". The audio group gives access anyway.
usermod -aG audio "$USER_NAME"
echo "✓ $USER_NAME added to the audio group (takes effect after a reboot)"

# The login screen also runs its own WirePlumber (as gdm-greeter on Ubuntu 26.04, gdm before).
# It would hold the sound card and register with BlueZ alongside ours, so don't start it there.
mkdir -p /etc/systemd/user/wireplumber.service.d
cat > /etc/systemd/user/wireplumber.service.d/50-bluetooth-audio-mixer.conf <<'WP'
# Installed by bluetooth-audio-mixer: no session manager for the login screen's own PipeWire.
[Unit]
ConditionUser=!gdm
ConditionUser=!gdm-greeter
WP
echo "✓ login screen won't start WirePlumber (it has no sound; takes effect after a reboot)"

# Keep each adapter the central on its links. An iPhone makes itself central, so the phone
# adapter ends up central on one link and peripheral on another. Under two incoming streams
# the RTL8851BU then loses fragments: music stutters and BlueZ drops the link. So adapters ask
# to be central when a device connects (link mode) and refuse role switches (link policy).
# The kernel resets the link policy on every power-on, so a service applies it again each time.
cat > /usr/local/sbin/bluetooth-audio-mixer-links <<'LINKS'
#!/bin/sh
# Installed by bluetooth-audio-mixer: adapters stay central (see setup-host.sh).
apply() {
  for h in /sys/class/bluetooth/hci*; do
    [ -e "$h" ] || continue
    n=${h##*/}
    case $n in *:*) continue ;; esac
    hciconfig "$n" lm accept,central 2>/dev/null
    hciconfig "$n" lp hold,sniff 2>/dev/null
  done
}
apply
dbus-monitor --system "type='signal',sender='org.bluez',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.bluez.Adapter1'" |
  while read -r line; do
    case $line in *'"Powered"'*) sleep 1; apply ;; esac
  done
LINKS
chmod 0755 /usr/local/sbin/bluetooth-audio-mixer-links
cat > /etc/systemd/system/bluetooth-audio-mixer-links.service <<'UNIT'
# Installed by bluetooth-audio-mixer: keep Bluetooth adapters central on their links.
[Unit]
Description=Bluetooth Audio Mixer: keep adapters central on their links
After=bluetooth.service
Wants=bluetooth.service

[Service]
ExecStart=/usr/local/sbin/bluetooth-audio-mixer-links
Restart=always
RestartSec=5

[Install]
WantedBy=bluetooth.target
UNIT
systemctl daemon-reload
systemctl enable --now bluetooth-audio-mixer-links.service >/dev/null 2>&1
systemctl restart bluetooth-audio-mixer-links.service
echo "✓ adapters stay central on their links (bluetooth-audio-mixer-links.service)"

# Start the user's services (PipeWire + the mixer) at boot, even before anyone logs in.
loginctl enable-linger "$USER_NAME"
echo "✓ linger enabled for $USER_NAME"

# obexd turns its Bluetooth transport on only while the user has an active session on a seat, so
# with linger alone (nobody logged in) it exits at once and the car gets no contacts. A console
# login on tty1 gives it one. Anyone at the machine's screen and keyboard gets that user's shell.
if [ -n "$AUTOLOGIN" ]; then
  AGETTY=$(command -v agetty)
  mkdir -p /etc/systemd/system/getty@tty1.service.d
  cat > /etc/systemd/system/getty@tty1.service.d/50-bluetooth-audio-mixer.conf <<UNIT
# Installed by bluetooth-audio-mixer: log $USER_NAME in on the console, so obexd runs.
[Service]
ExecStart=
ExecStart=-$AGETTY --autologin $USER_NAME --noreset --noclear - \${TERM}
UNIT
  systemctl daemon-reload
  systemctl restart getty@tty1
  echo "✓ $USER_NAME logged in on the console (tty1)"
fi

# Ports below 1024 need root. Let any user open ports from 80 up, so the mixer can serve on 80.
if [ -n "$PORT80" ]; then
  echo "net.ipv4.ip_unprivileged_port_start=80" > /etc/sysctl.d/50-bluetooth-audio-mixer.conf
  sysctl -q -p /etc/sysctl.d/50-bluetooth-audio-mixer.conf
  echo "✓ port 80 open to the mixer: set BAM_LISTEN=0.0.0.0:80 in its env file and restart it"
fi

systemctl daemon-reload
systemctl restart bluetooth
sleep 2
echo "✓ bluetooth restarted: $(systemctl is-active bluetooth), running: $(ps -o args= -C bluetoothd)"
