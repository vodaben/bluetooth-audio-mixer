#!/usr/bin/env bash
# Deploy the binary + systemd system unit to a Debian/Proxmox host (runs as the btaudio user).
#   ./deploy/deploy.sh root@<host> [path/to/binary]
set -euo pipefail
HOST="${1:?usage: $0 root@<host> [path/to/binary]}"
BIN="${2:-dist/bluetooth-audio-mixer}"
# Set SSH_OPTS to pass extra options, e.g. SSH_OPTS="-i $HOME/.ssh/mykey"
read -r -a EXTRA <<<"${SSH_OPTS:-}"
SSH=(ssh ${EXTRA[@]+"${EXTRA[@]}"})
SCP=(scp ${EXTRA[@]+"${EXTRA[@]}"})
cd "$(dirname "$0")/.."

"${SCP[@]}" "$BIN" "$HOST:/tmp/bluetooth-audio-mixer.new"
"${SCP[@]}" deploy/bluetooth-audio-mixer.service deploy/env.example "$HOST:/tmp/"
"${SSH[@]}" "$HOST" 'bash -s' <<'REMOTE'
set -euo pipefail
install -m 0755 /tmp/bluetooth-audio-mixer.new /usr/local/bin/bluetooth-audio-mixer
UID_BT=$(id -u btaudio)
HOME_BT=$(getent passwd btaudio | cut -d: -f6)
sed -e "s/@UID@/$UID_BT/" -e "s|@HOME@|$HOME_BT|" /tmp/bluetooth-audio-mixer.service > /etc/systemd/system/bluetooth-audio-mixer.service
install -d -m 0750 -o root -g btaudio /etc/bluetooth-audio-mixer
if [ ! -f /etc/bluetooth-audio-mixer/env ]; then
  PASS=$(head -c 18 /dev/urandom | base64 | tr -d '/+=')
  sed "s/^BAM_PASS=.*/BAM_PASS=$PASS/" /tmp/env.example > /etc/bluetooth-audio-mixer/env
  echo "Generated a password: see BAM_PASS in /etc/bluetooth-audio-mixer/env"
fi
chown root:btaudio /etc/bluetooth-audio-mixer/env; chmod 0640 /etc/bluetooth-audio-mixer/env
# This service replaces the standalone agent and keepalive
systemctl disable --now bt-agent bt-speaker 2>/dev/null || true
systemctl daemon-reload
systemctl enable bluetooth-audio-mixer >/dev/null 2>&1
systemctl restart bluetooth-audio-mixer
sleep 3
systemctl --no-pager --lines=12 status bluetooth-audio-mixer || true
rm -f /tmp/bluetooth-audio-mixer.new /tmp/bluetooth-audio-mixer.service /tmp/env.example
REMOTE
