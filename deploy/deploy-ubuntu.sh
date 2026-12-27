#!/usr/bin/env bash
# Deploy to Ubuntu Desktop as a systemd user service (no root needed).
#   ./deploy/deploy-ubuntu.sh <user>@<host> [path/to/binary]
set -euo pipefail
HOST="${1:?usage: $0 <user>@<host> [path/to/binary]}"
BIN="${2:-dist/bluetooth-audio-mixer}"
# Set SSH_OPTS to pass extra options, e.g. SSH_OPTS="-i $HOME/.ssh/mykey"
# Set CALLS=1 to keep obexd running, so the car gets contacts (see docs/calls.md).
read -r -a EXTRA <<<"${SSH_OPTS:-}"
SSH=(ssh ${EXTRA[@]+"${EXTRA[@]}"})
SCP=(scp ${EXTRA[@]+"${EXTRA[@]}"})
cd "$(dirname "$0")/.."

"${SSH[@]}" "$HOST" 'mkdir -p ~/.local/bin ~/.config/systemd/user ~/.config/bluetooth-audio-mixer ~/.config/pipewire/pipewire.conf.d ~/.config/wireplumber/wireplumber.conf.d'
"${SCP[@]}" deploy/user-config/10-lowlatency.conf "$HOST:.config/pipewire/pipewire.conf.d/10-lowlatency.conf.new"
# Music only: the mixer itself handles calls (hands-free), so PipeWire must not.
"${SCP[@]}" deploy/user-config/51-bt-mixer.conf "$HOST:.config/wireplumber/wireplumber.conf.d/51-bt-mixer.conf.new"
"${SCP[@]}" "$BIN" "$HOST:.local/bin/bluetooth-audio-mixer.new"
"${SCP[@]}" deploy/bluetooth-audio-mixer.user.service "$HOST:.config/systemd/user/bluetooth-audio-mixer.service"
"${SCP[@]}" deploy/env.example "$HOST:.config/bluetooth-audio-mixer/env.example"
[ "${CALLS:-}" = 1 ] && "${SCP[@]}" deploy/user-config/obex-bluetooth-audio-mixer.conf "$HOST:.config/systemd/user/obex-bluetooth-audio-mixer.conf"
"${SSH[@]}" "$HOST" "bash -s -- '${CALLS:-}'" <<'REMOTE'
set -euo pipefail
CALLS="${1:-}"
# Packages: PipeWire with Bluetooth, rtkit (real-time audio threads), curl (updates), and obexd for contacts.
# Installed with passwordless sudo; otherwise the deploy stops and says what to install.
PKGS="pipewire pipewire-bin wireplumber libspa-0.2-bluetooth rtkit curl"
[ "$CALLS" = 1 ] && PKGS="$PKGS bluez-obexd"
MISSING=
for p in $PKGS; do
  dpkg-query -W -f='${db:Status-Status}' "$p" 2>/dev/null | grep -qx installed || MISSING="$MISSING $p"
done
INSTALLED=
if [ -n "$MISSING" ]; then
  if sudo -n true 2>/dev/null; then
    echo "Installing:$MISSING"
    sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq $MISSING >/dev/null
    INSTALLED=1
  else
    echo "Missing packages:$MISSING"
    echo "Install them on the host, then deploy again: sudo apt-get install$MISSING"
    exit 1
  fi
fi
mv -f ~/.local/bin/bluetooth-audio-mixer.new ~/.local/bin/bluetooth-audio-mixer
chmod 0755 ~/.local/bin/bluetooth-audio-mixer
ENV=~/.config/bluetooth-audio-mixer/env
if [ ! -f "$ENV" ]; then
  PASS=$(head -c 18 /dev/urandom | base64 | tr -d '/+=')
  sed -e "s/^BAM_PASS=.*/BAM_PASS=$PASS/" -e "s/^BAM_LISTEN=.*/BAM_LISTEN=0.0.0.0:8090/" ~/.config/bluetooth-audio-mixer/env.example > "$ENV"
  echo "Generated a password: see BAM_PASS in $ENV"
fi
chmod 0600 "$ENV"
# Audio config: restart PipeWire/WirePlumber only if it changed (it briefly drops Bluetooth audio).
AUDIO_CHANGED=$INSTALLED
for f in ~/.config/pipewire/pipewire.conf.d/10-lowlatency.conf ~/.config/wireplumber/wireplumber.conf.d/51-bt-mixer.conf; do
  if cmp -s "$f.new" "$f"; then rm -f "$f.new"; else mv -f "$f.new" "$f"; AUDIO_CHANGED=1; fi
done
if [ -n "$AUDIO_CHANGED" ]; then
  echo "Audio config changed: restarting PipeWire and WirePlumber"
  systemctl --user restart pipewire wireplumber
fi
systemctl --user daemon-reload
if [ "$CALLS" = 1 ]; then
  # Contacts for the car: obexd pulls them from the phone and must run all the time. The mixer
  # serves the car itself, so obexd runs without its own phonebook server.
  if systemctl --user cat obex.service >/dev/null 2>&1; then
    mkdir -p ~/.config/systemd/user/obex.service.d
    mv -f ~/.config/systemd/user/obex-bluetooth-audio-mixer.conf ~/.config/systemd/user/obex.service.d/bluetooth-audio-mixer.conf
    systemctl --user daemon-reload
    systemctl --user add-wants default.target obex.service >/dev/null 2>&1 || true
    systemctl --user restart obex.service || true
    sleep 1
    systemctl --user is-active --quiet obex.service ||
      echo "obexd didn't start, so the car won't get contacts: see journalctl --user -u obex"
  else
    echo "obexd (package bluez-obexd) is not installed: the car won't get contacts"
  fi
fi
systemctl --user enable bluetooth-audio-mixer >/dev/null 2>&1
systemctl --user restart bluetooth-audio-mixer
sleep 3
systemctl --user --no-pager --lines=10 status bluetooth-audio-mixer || true
REMOTE
