#!/usr/bin/env bash
# Optional root setup for cover art on the car's display: build the distribution's own BlueZ
# with bluez-cover-art.patch, and run that bluetoothd in place of the packaged one.
#   sudo bash patch-bluez.sh            # build and install
#   sudo bash patch-bluez.sh --remove   # back to the packaged bluetoothd
# The packaged bluetoothd isn't touched. Run this again after a BlueZ update: until then the
# build made here keeps running, without the update's fixes.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
BIN=/usr/local/libexec/bluetooth-audio-mixer/bluetoothd
# Sorts after setup-host.sh's override.conf, so this one wins.
DROPIN=/etc/systemd/system/bluetooth.service.d/zz-cover-art.conf
[ "$(id -u)" = 0 ] || { echo "run with sudo"; exit 1; }

restart() {
  systemctl daemon-reload
  systemctl restart bluetooth
  sleep 2
  echo "✓ bluetooth restarted: $(systemctl is-active bluetooth), running: $(ps -o args= -C bluetoothd)"
}

if [ "${1:-}" = --remove ]; then
  rm -f "$DROPIN" "$BIN"
  restart
  exit 0
fi

# Source packages, listed only while this runs.
SRC=/etc/apt/sources.list.d/bluetooth-audio-mixer-src.sources
WORK=$(mktemp -d)
trap 'rm -rf "$WORK" "$SRC"' EXIT
for f in /etc/apt/sources.list.d/{ubuntu,debian}.sources; do
  [ -f "$f" ] && { sed 's/^Types:.*/Types: deb-src/' "$f"; echo; }
done > "$WORK/src.sources" || true
[ -s "$WORK/src.sources" ] || { echo "no ubuntu.sources or debian.sources in /etc/apt/sources.list.d"; exit 1; }
install -m 0644 "$WORK/src.sources" "$SRC"
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq dpkg-dev >/dev/null
apt-get build-dep -y -qq bluez >/dev/null

VERSION=$(dpkg-query -W -f='${source:Version}' bluez)
echo "Building BlueZ $VERSION (a few minutes on a PC, longer on a small board)"
cd "$WORK"
chmod 0755 "$WORK"
apt-get source -qq "bluez=$VERSION" >/dev/null
cd bluez-*/
patch -p1 < "$HERE/bluez-cover-art.patch"
DEB_BUILD_OPTIONS="nocheck parallel=$(nproc)" debian/rules build > "$WORK/build.log" 2>&1 ||
  { tail -40 "$WORK/build.log"; echo "the build failed; nothing was changed"; exit 1; }
"$(find . -name bluetoothd -type f -path '*src/bluetoothd' | head -1)" --version

install -d "$(dirname "$BIN")"
install -m 0755 "$(find . -name bluetoothd -type f -path '*src/bluetoothd' | head -1)" "$BIN.new"
mv -f "$BIN.new" "$BIN"
mkdir -p "$(dirname "$DROPIN")"
cat > "$DROPIN" <<UNIT
# Installed by bluetooth-audio-mixer (patch-bluez.sh): BlueZ $VERSION with cover art for the car.
[Service]
ExecStart=
ExecStart=$BIN --noplugin=hostname
UNIT
echo "✓ installed $BIN"
restart
