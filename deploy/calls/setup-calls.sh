#!/usr/bin/env bash
# One-time root setup for the call relay (experimental). Run after setup-host.sh.
#   sudo bash setup-calls.sh <username>
# Undo: sudo bash setup-calls.sh --undo
set -euo pipefail
[ "$(id -u)" = 0 ] || { echo "run with sudo"; exit 1; }
POLICY=/etc/dbus-1/system.d/bam-call-relay.conf

if [ "${1:-}" = "--undo" ]; then
  rm -f "$POLICY"
  systemctl unmask ModemManager.service 2>/dev/null || true
  systemctl enable --now ModemManager.service 2>/dev/null || true
  systemctl reload dbus 2>/dev/null || true
  echo "✓ call relay setup removed"
  exit 0
fi

USER_NAME="${1:-${SUDO_USER:-}}"
[ -n "$USER_NAME" ] || { echo "usage: sudo bash $0 <username>"; exit 1; }
id "$USER_NAME" >/dev/null

# PipeWire must be built with ModemManager support in its HFP backend (Debian and Ubuntu are).
LIB=$(find /usr/lib* -path '*spa-0.2/bluez5/libspa-bluez5.so' 2>/dev/null | head -1)
if [ -z "$LIB" ] || ! grep -qa 'org.freedesktop.ModemManager1' "$LIB"; then
  echo "✗ ${LIB:-libspa-bluez5.so} has no ModemManager support: the car would get no call state." >&2
  exit 1
fi
echo "✓ PipeWire's Bluetooth plugin has ModemManager support"

# The relay takes ModemManager's bus name, so the real one must not run.
# This also stops any real USB modem from being managed.
systemctl disable --now ModemManager.service 2>/dev/null || true
systemctl mask ModemManager.service >/dev/null 2>&1 || true
echo "✓ ModemManager stopped and masked"

cat > "$POLICY" <<POL
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<!-- Bluetooth Audio Mixer call relay: lets $USER_NAME present phone calls to the car
     as a ModemManager modem. Installed by setup-calls.sh. -->
<busconfig>
  <policy user="$USER_NAME">
    <allow own="org.freedesktop.ModemManager1"/>
  </policy>
  <policy context="default">
    <allow send_destination="org.freedesktop.ModemManager1"/>
  </policy>
</busconfig>
POL
systemctl reload dbus 2>/dev/null || systemctl reload dbus-broker 2>/dev/null || true
echo "✓ $POLICY installed"
echo
echo "Next: add BAM_CALL_RELAY=1 to the env file, then deploy with CALLS=1 ./deploy/deploy-ubuntu.sh"
