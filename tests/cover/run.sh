#!/usr/bin/env bash
# Downloads cover art from a mock obexd. Needs dbus-daemon, dbus-python, PyGObject.
set -euo pipefail
cd "$(dirname "$0")/../.."
DIR=$(mktemp -d)
trap 'kill $(cat "$DIR/pids") 2>/dev/null || true; rm -rf "$DIR"' EXIT
export DBUS_SESSION_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address=1 --print-pid=2 2>>"$DIR/pids")
"${PYTHON:-python3}" tests/cover/mock_obexd.py > "$DIR/obexd.log" 2>&1 &
echo $! >> "$DIR/pids"
sleep 0.5
mkdir "$DIR/home"
CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" HOME="$DIR/home" cargo test -q downloads_from_mock_obexd -- --ignored --nocapture
cat "$DIR/obexd.log"
diff <(printf '%s\n' "CreateSession 00:00:00:00:00:0A" "GetThumbnail 0000042" "GetThumbnail 0000043" "GetThumbnail bad" RemoveSession) "$DIR/obexd.log"
[ -z "$(ls -A "$DIR/home")" ] || { echo "left files behind:"; ls -A "$DIR/home"; exit 1; }
