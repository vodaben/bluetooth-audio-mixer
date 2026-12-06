# Bluetooth Audio Mixer

Lets several phones play into one Bluetooth speaker at the same time.

Most Bluetooth speakers accept audio from only one source at a time. Bluetooth Audio Mixer runs on a small Linux box that has two Bluetooth adapters. Phones pair with the first adapter as if it were a speaker. PipeWire mixes their streams, and the second adapter sends the mix to your real speaker. A small web UI handles pairing, picking the speaker, and the mixer.

```
Phone A ─┐  adapter 1 (phone side, shows up as a speaker)
Phone B ─┼─► PipeWire mix ─► adapter 2 (speaker side) ─► Bluetooth speaker
Phone C ─┘
```

It is a single Rust binary with the web page built in. It talks to BlueZ over D-Bus and to PipeWire through `wpctl`/`pw-dump`.

## Features

| Panel | What it does |
|---|---|
| **Output speaker** | Shows the current speaker, its codec and connection state. Connect, disconnect, or unset it. Reconnects automatically with backoff if the speaker drops. |
| **Phones** | **Pair a new phone** opens a 2-minute pairing window (the adapter is discoverable only during that window). Phones that pair are trusted automatically. Disconnect or remove phones. |
| **Find a speaker** | Runs a BR/EDR scan on the speaker adapter. Pair, connect, **Use as output**, or unpair. |
| **Mixer** | Master volume plus a volume slider and mute for each phone stream. Shows the codec in use. |

It has its own BlueZ pairing agent, which only accepts phone pairing while the window is open, so no separate `bt-agent` or keepalive script is needed.

## Requirements

**Hardware**

- A Linux machine that stays on (a mini PC, an old laptop, a home server).
- Two Bluetooth adapters: one for phones, one for the speaker. A built-in Intel card plus a USB dongle works well.

**Software on that machine**

- BlueZ, with the `hostname` plugin disabled (`--noplugin=hostname`) so the phone-side adapter keeps the *Loudspeaker* device class.
- PipeWire with WirePlumber 0.5, Bluetooth roles `a2dp_sink a2dp_source`, and `seat-monitoring` disabled so audio keeps working with nobody logged in.
- `wpctl` and `pw-dump` (they ship with PipeWire and WirePlumber).

Tested on Proxmox VE 9 (Debian 13) and Ubuntu 26.04 Desktop.

**To build**

- Linux on x86_64 (or build on the target itself). It does not cross-compile from macOS because of the D-Bus dependency.
- Rust (edition 2024), `pkg-config`, and `libdbus-1-dev`.

## Build

```bash
./deploy/build.sh
```

This writes a stripped binary to `dist/bluetooth-audio-mixer` and prints the newest glibc version it needs. Build on a system whose glibc is no newer than the target's.

You can also run `cargo build --release` directly.

## Install

There are two ways to install it. Both deploy scripts copy over SSH, generate a random web password on first install, and start the service. Set `SSH_OPTS` to pass extra SSH options, such as `SSH_OPTS="-i $HOME/.ssh/mykey"`.

### Option A: Ubuntu Desktop, as a user service (no root at runtime)

1. Copy `deploy/setup-host.sh` to the machine and run it once as root. It sets the BlueZ device class, disables the `hostname` plugin, ignores lid close, disables suspend (the login screen otherwise suspends the machine after ~20 minutes with nobody logged in), adds your user to the `audio` group and stops the login screen from starting its own WirePlumber (with nobody logged in, the login screen owns the sound card, so audio would go to *Dummy Output*), and enables linger so your user services start at boot.

   ```bash
   sudo bash setup-host.sh <username>
   ```

2. Copy the PipeWire and WirePlumber drop-ins into that user's config, then restart them:

   ```bash
   mkdir -p ~/.config/pipewire/pipewire.conf.d ~/.config/wireplumber/wireplumber.conf.d
   cp 10-lowlatency.conf ~/.config/pipewire/pipewire.conf.d/
   cp 51-bt-mixer.conf ~/.config/wireplumber/wireplumber.conf.d/
   systemctl --user restart pipewire wireplumber
   ```

   (The files are in `deploy/user-config/`.)

3. From your build machine, deploy:

   ```bash
   ./deploy/deploy-ubuntu.sh <user>@<host>
   ```

   This installs `~/.local/bin/bluetooth-audio-mixer`, the user unit, and `~/.config/bluetooth-audio-mixer/env`.

### Option B: Debian or Proxmox, as a system service

This expects a dedicated `btaudio` user with linger enabled that runs PipeWire and WirePlumber (configured as above), and BlueZ set up as in `setup-host.sh`. The `btaudio` user needs D-Bus access to BlueZ.

```bash
./deploy/deploy.sh root@<host>
```

This installs `/usr/local/bin/bluetooth-audio-mixer`, a systemd unit that runs as `btaudio` with `ProtectSystem=strict`, and `/etc/bluetooth-audio-mixer/env`. It also disables `bt-agent` and `bt-speaker` units if they exist.

### After the first install

The env file starts as a copy of `deploy/env.example`, which has placeholder adapter addresses, so the service will not start until you set them.

1. Find your adapters' MAC addresses with `bluetoothctl list`.
2. Edit the env file: set `BAM_PHONE_ADAPTER` and `BAM_SPEAKER_ADAPTER`, and set `BAM_LISTEN` to the machine's LAN IP.
3. Restart the service (`systemctl --user restart bluetooth-audio-mixer`, or `systemctl restart bluetooth-audio-mixer` for the system install).
4. Optionally, set the name phones see. Run `bluetoothctl`, then `select <phone-adapter-mac>`, then `system-alias "Bluetooth Audio Mixer"`.

Then open `http://<host>:8090` and log in as `admin` with the generated password, which is `BAM_PASS` in the env file.

## Using it

1. In **Find a speaker**, scan, then press **Use as output** on your speaker.
2. In **Phones**, press **Pair a new phone** and pair from the phone's Bluetooth settings within two minutes.
3. On each phone, choose the mixer as the audio output and press play. Each phone gets its own slider in **Mixer**.

## Configuration

All settings are environment variables, read from the env file.

| Variable | Default | Meaning |
|---|---|---|
| `BAM_LISTEN` | `0.0.0.0:8090` | Address and port for the web UI. Prefer the LAN IP. |
| `BAM_USER` | `admin` | HTTP Basic auth user |
| `BAM_PASS` | required | HTTP Basic auth password |
| `BAM_PHONE_ADAPTER` | required | MAC of the phone-side adapter |
| `BAM_SPEAKER_ADAPTER` | required | MAC of the speaker-side adapter |
| `BAM_PAIR_WINDOW_SECS` | `120` | Length of the phone pairing window, in seconds |
| `BAM_SCAN_SECS` | `30` | Length of a speaker scan, in seconds |
| `BAM_STATE_FILE` | `/var/lib/bluetooth-audio-mixer/state.json` | Where it remembers the chosen speaker. The user unit sets this to `~/.config/bluetooth-audio-mixer/state.json`. |

## Security notes

- The web UI uses HTTP Basic auth over plain HTTP. Keep it on your LAN, or put it behind a TLS reverse proxy before exposing it anywhere else.
- POST requests need an `X-Requested-With` header, which blocks cross-site form posts.
- Bluetooth device names are untrusted input, and the UI escapes everything it shows.
- New phones can pair only while the pairing window is open.
- The env file holds the password, so the deploy scripts make it readable only by the service user.

## Troubleshooting

```bash
journalctl -u bluetooth-audio-mixer -f          # system install
journalctl --user -u bluetooth-audio-mixer -f   # user install
wpctl status                                    # PipeWire graph, run as the audio user
```

| Symptom | Likely cause |
|---|---|
| Service exits with `no Bluetooth adapter with address …` | `BAM_PHONE_ADAPTER` or `BAM_SPEAKER_ADAPTER` is wrong or still the placeholder |
| Service exits with `registering pairing agent` | The service user lacks D-Bus access to BlueZ. Add a policy in `/etc/dbus-1/system.d/`. |
| Phone connected but "idle" | The phone's media output isn't set to the mixer |
| `br-connection-key-missing` | The speaker forgot the pairing. Unpair it, then **Use as output** again. |
| `Host is down` | The speaker is asleep, out of range, or connected to another device |

## License

[MIT](LICENSE)
