#!/usr/bin/env bash
# Copies contacts from a mock obexd into a temporary ~/phonebook and checks the layout the
# car-side PBAP server (obexd's dummy backend) reads. Needs dbus-daemon, dbus-python, PyGObject.
set -euo pipefail
cd "$(dirname "$0")/../.."
DIR=$(mktemp -d)
trap 'kill $(cat "$DIR/pids") 2>/dev/null || true; rm -rf "$DIR"' EXIT
export DBUS_SESSION_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address=1 --print-pid=2 2>>"$DIR/pids")
"${PYTHON:-python3}" tests/contacts/mock_obexd.py > "$DIR/obexd.log" 2>&1 &
echo $! >> "$DIR/pids"
sleep 0.5
mkdir "$DIR/home"
CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" HOME="$DIR/home" cargo test -q copies_from_mock_obexd -- --ignored --nocapture
echo "== mock obexd"; cat "$DIR/obexd.log"
echo "== ~/phonebook"; (cd "$DIR/home" && find phonebook -type f | sort)
