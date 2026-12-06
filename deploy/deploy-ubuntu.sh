#!/usr/bin/env bash
# Deploy to Ubuntu Desktop as a systemd user service (no root needed).
#   ./deploy/deploy-ubuntu.sh <user>@<host> [path/to/binary]
set -euo pipefail
HOST="${1:?usage: $0 <user>@<host> [path/to/binary]}"
BIN="${2:-dist/bluetooth-audio-mixer}"
# Set SSH_OPTS to pass extra options, e.g. SSH_OPTS="-i $HOME/.ssh/mykey"
read -r -a EXTRA <<<"${SSH_OPTS:-}"
SSH=(ssh ${EXTRA[@]+"${EXTRA[@]}"})
SCP=(scp ${EXTRA[@]+"${EXTRA[@]}"})
cd "$(dirname "$0")/.."

"${SSH[@]}" "$HOST" 'mkdir -p ~/.local/bin ~/.config/systemd/user ~/.config/bluetooth-audio-mixer'
"${SCP[@]}" "$BIN" "$HOST:.local/bin/bluetooth-audio-mixer.new"
"${SCP[@]}" deploy/bluetooth-audio-mixer.user.service "$HOST:.config/systemd/user/bluetooth-audio-mixer.service"
"${SCP[@]}" deploy/env.example "$HOST:.config/bluetooth-audio-mixer/env.example"
"${SSH[@]}" "$HOST" 'bash -s' <<'REMOTE'
set -euo pipefail
mv -f ~/.local/bin/bluetooth-audio-mixer.new ~/.local/bin/bluetooth-audio-mixer
chmod 0755 ~/.local/bin/bluetooth-audio-mixer
ENV=~/.config/bluetooth-audio-mixer/env
if [ ! -f "$ENV" ]; then
  PASS=$(head -c 18 /dev/urandom | base64 | tr -d '/+=')
  sed -e "s/^BAM_PASS=.*/BAM_PASS=$PASS/" -e "s/^BAM_LISTEN=.*/BAM_LISTEN=0.0.0.0:8090/" ~/.config/bluetooth-audio-mixer/env.example > "$ENV"
  echo "Generated a password: see BAM_PASS in $ENV"
fi
chmod 0600 "$ENV"
systemctl --user daemon-reload
systemctl --user enable bluetooth-audio-mixer >/dev/null 2>&1
systemctl --user restart bluetooth-audio-mixer
sleep 3
systemctl --user --no-pager --lines=10 status bluetooth-audio-mixer || true
REMOTE
