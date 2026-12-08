#!/usr/bin/env bash
# Runs the call relay's D-Bus side against mocks of PipeWire's Telephony service and of
# PipeWire's ModemManager client, on two private buses. No Bluetooth or PipeWire needed.
# Needs dbus-daemon and Python 3 with dbus-python and PyGObject. Usage: tests/call-relay/run.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
cargo build -q
DIR=$(mktemp -d)
trap 'kill $(cat "$DIR/pids") 2>/dev/null || true; rm -rf "$DIR"' EXIT
export DBUS_SESSION_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address=1 --print-pid=2 2>>"$DIR/pids")
export DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address=1 --print-pid=2 2>>"$DIR/pids")
"${PYTHON:-python3}" tests/call-relay/scenario.py > "$DIR/scenario.log" 2>&1 &
SP=$!
sleep 0.3
target/debug/bluetooth-audio-mixer --call-relay-only > "$DIR/relay.log" 2>&1 &
echo $! >> "$DIR/pids"
wait $SP || true
echo "== events (MM: what the car side sees, TEL: what the phone is told)"; cat "$DIR/scenario.log"
echo "== relay log"; cat "$DIR/relay.log"
grep -q "remaining MM calls: {}" "$DIR/scenario.log" && ! grep -q Traceback "$DIR/scenario.log"
