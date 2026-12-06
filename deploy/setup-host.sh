#!/usr/bin/env bash
# One-time root setup for Ubuntu 26.04 Desktop.
#   sudo bash setup-host.sh [username]
# Safe to run more than once.
set -euo pipefail
USER_NAME="${1:-${SUDO_USER:-}}"
[ "$(id -u)" = 0 ] || { echo "run with sudo"; exit 1; }
[ -n "$USER_NAME" ] || { echo "usage: sudo bash $0 <username>"; exit 1; }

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

# Start the user's services (PipeWire + the mixer) at boot, even before anyone logs in.
loginctl enable-linger "$USER_NAME"
echo "✓ linger enabled for $USER_NAME"

systemctl daemon-reload
systemctl restart bluetooth
sleep 2
echo "✓ bluetooth restarted: $(systemctl is-active bluetooth), running: $(ps -o args= -C bluetoothd)"
