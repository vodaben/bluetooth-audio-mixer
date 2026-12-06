# Bluetooth Audio Mixer

Web control for a DIY Bluetooth mixer: two phones stream into a Proxmox host (a GPD Win Max), PipeWire mixes them, and the result plays on one Bluetooth speaker that only accepts a single source.

```
Phone A ─┐  AX210 (phone side, "Bluetooth Audio Mixer")
         ├─► PipeWire mix ─► UB500 (speaker side) ─► Bluetooth speaker
Phone B ─┘
```

## What the web UI does

| Panel | Actions |
|---|---|
| **Output speaker** | Shows the current output, its codec and connection state; connect/disconnect/unset. Reconnects automatically every 10 s. |
| **Phones** | **Pair a new phone** opens a 2-minute pairing window (discoverable, then off again). Phones that pair are trusted automatically. Disconnect / remove. |
| **Find a speaker** | BR/EDR scan on the speaker adapter; pair, connect, **Use as output**, unpair. |
| **Mixer** | Master volume (default sink) plus a slider and mute per phone stream; shows the codec in use. |

The service replaces two earlier pieces: `bt-agent` (pairing agent) and `bt-speaker` (keepalive script). Its own BlueZ agent only accepts phone pairing while the window is open.

## Host setup it expects

- Proxmox VE 9 (Debian 13), BlueZ with the `hostname` plugin disabled (`--noplugin=hostname`), so the adapter class stays *Loudspeaker*.
- A `btaudio` user with linger, running PipeWire + WirePlumber 0.5 (roles `a2dp_sink a2dp_source`, `seat-monitoring = disabled`).
- Two adapters: one for phones, one for the speaker, identified by MAC in the env file.

## Build and deploy

```bash
./deploy/build.sh                 # on Linux x86_64 with Rust + libdbus-1-dev + pkg-config
./deploy/deploy.sh root@<host>
```

`deploy.sh` installs `/usr/local/bin/bluetooth-audio-mixer`, the systemd unit (runs as `btaudio`), and `/etc/bluetooth-audio-mixer/env` (generated once, with a random password). It also disables `bt-agent` and `bt-speaker`.

Open `http://<host>:8090` and log in as `admin` with the password from:

```bash
ssh root@<host> grep BAM_PASS /etc/bluetooth-audio-mixer/env
```

## Configuration (`/etc/bluetooth-audio-mixer/env`)

| Variable | Default | Meaning |
|---|---|---|
| `BAM_LISTEN` | `0.0.0.0:8090` | Bind address. Keep it on the LAN IP. |
| `BAM_USER` / `BAM_PASS` | `admin` / required | HTTP Basic auth credentials |
| `BAM_PHONE_ADAPTER` | required | MAC of the phone-side adapter |
| `BAM_SPEAKER_ADAPTER` | required | MAC of the speaker-side adapter |
| `BAM_PAIR_WINDOW_SECS` | `120` | Length of the phone pairing window |
| `BAM_SCAN_SECS` | `30` | Length of a speaker scan |
| `BAM_STATE_FILE` | `/var/lib/bluetooth-audio-mixer/state.json` | Remembers the chosen output speaker |

## Security notes

- HTTP Basic auth over plain HTTP: LAN only. Put it behind BunkerWeb/TLS (or Keycloak) before exposing it anywhere else.
- POST requests require an `X-Requested-With` header, which blocks cross-site form posts.
- Bluetooth device names are untrusted input; the UI escapes everything it renders.
- Runs as `btaudio`, not root, with `ProtectSystem=strict`.

## Troubleshooting

```bash
journalctl -u bluetooth-audio-mixer -f          # service log
runuser -u btaudio -- env XDG_RUNTIME_DIR=/run/user/$(id -u btaudio) wpctl status
```

| Symptom | Likely cause |
|---|---|
| Service exits with `registering pairing agent` | `btaudio` lacks D-Bus access to BlueZ; add a policy in `/etc/dbus-1/system.d/` |
| Phone connected but "idle" | The phone's media output isn't set to *Bluetooth Audio Mixer* |
| `br-connection-key-missing` | The speaker forgot the pairing: unpair it, then **Use as output** again |
| `Host is down` | Speaker asleep, out of range, or held by another device |
