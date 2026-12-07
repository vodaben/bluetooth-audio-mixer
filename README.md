# Bluetooth Audio Mixer

Lets several phones play into one Bluetooth speaker or car stereo at the same time, and take calls through it.

Most Bluetooth speakers accept audio from only one source at a time. Bluetooth Audio Mixer runs on a small Linux machine with two Bluetooth adapters. Phones pair with the first adapter as if it were a speaker. PipeWire mixes their streams, and the second adapter sends the mix to your real speaker or car stereo. A web UI handles pairing, choosing the speaker, volume and settings.

```
Phone A ─┐  adapter 1 (phone side,               adapter 2 (speaker side)
Phone B ─┼─► shows up as a speaker) ─► PipeWire mix ─────────────────► Bluetooth speaker
Phone C ─┘                                  ▲
                                            └── mic for calls: the speaker's own mic, or the PC's
```

It is a single Rust binary with the web page built in. It talks to BlueZ over D-Bus and to PipeWire through `wpctl` and `pw-dump`.

## Features

- **Mixing.** Any number of phones stream at once. Each gets its own volume slider; the output's volume is the master.
- **Calls.** Phones also see the mixer as a hands-free kit (HFP), so calls play through the speaker. The caller hears the output speaker's own mic if it has one, otherwise the PC's mic (always the PC's mic with a car stereo).
- **Speakers or car stereos.** The mixer connects out to a speaker. A car stereo can also find it and pair with it the way it pairs with a phone.
- **Pairing on demand.** The phone adapter is discoverable only during a 2-minute pairing window you open from the UI, and it shows the pairing code to compare with the phone.
- **Self-healing output.** It keeps the chosen speaker connected, reconnecting with backoff when it drops, and keeps it the default output.
- **No separate agent.** It runs its own BlueZ pairing agent, so no `bt-agent` or keepalive script is needed.
- **Runs headless.** Works with nobody logged in, after the one-time host setup.

### The web UI

Each section is a card you can collapse; the header of each shows a one-line status.

| Card | What it does |
|---|---|
| **Output** | The current speaker or car stereo, its codec and connection state. Connect, disconnect or unset it. **Let a car find the mixer** opens a pairing window on the output adapter. Rename the output adapter (the name the speaker or car sees). |
| **Phones** | **Pair a new phone** opens the pairing window and shows the pairing code. Set the discoverable name. Trust, disconnect or remove phones. |
| **Find a speaker** | Scans on the speaker adapter. Pair, connect, **Use as output**, or unpair. |
| **Mixer** | Master volume, plus volume and mute for each phone stream, with the codec in use. |
| **Microphone** | Shows a call in progress and which mic the caller hears. Choose the mic for calls: **Auto**, the PC's mic, or a specific mic. Volume and mute for each mic. |
| **Advanced** | Choose which adapter faces the phones and which faces the speaker, or swap them. Saving restarts the mixer. |
| **System** | Each adapter's hardware, state and audio profiles; BlueZ, PipeWire and WirePlumber versions; host OS, kernel and uptime. |

## Requirements

**Hardware**

- A Linux machine that stays on: a mini PC, an old laptop or a home server.
- Two Bluetooth adapters, one for phones and one for the speaker. A built-in Intel card plus a USB dongle works well.
- For the PC-mic fallback during calls, a built-in or USB microphone.

**Software on that machine**

- BlueZ, with the `hostname` plugin disabled (`--noplugin=hostname`) so the phone adapter keeps the *Loudspeaker* device class.
- PipeWire with WirePlumber 0.5, configured by the drop-ins in `deploy/user-config/`:
  - Bluetooth roles `a2dp_sink a2dp_source hfp_hf hfp_ag hsp_ag` (A2DP for music, HFP/HSP for calls).
  - WirePlumber's headset autoswitch off, since the mixer switches the speaker's profile itself.
  - `seat-monitoring` off, so Bluetooth audio keeps working with nobody logged in.
- `wpctl` and `pw-dump`, which ship with PipeWire and WirePlumber.

Tested on Ubuntu 26.04 Desktop (PipeWire 1.6, WirePlumber 0.5.13, BlueZ 5.85) and Proxmox VE 9 (Debian 13).

## Build

The binary links against `libdbus`, so build it on Linux x86_64. You need Rust (edition 2024), `pkg-config` and `libdbus-1-dev`.

```bash
./deploy/build.sh
```

This writes a stripped binary to `dist/bluetooth-audio-mixer` and prints the newest glibc version it needs. Build on a system whose glibc is no newer than the target's. You can also run `cargo build --release` directly.

**From macOS or another OS,** build in a container that matches the target. For Ubuntu 26.04:

```bash
docker run --rm --platform linux/amd64 -v "$PWD":/src -w /src ubuntu:26.04 bash -c '
  apt-get update -qq && apt-get install -y -qq cargo pkg-config libdbus-1-dev gcc >/dev/null &&
  cargo build --release && install -D -m 0755 target/release/bluetooth-audio-mixer dist/bluetooth-audio-mixer'
```

## Install

There are two ways to install it. Both deploy scripts copy over SSH, generate a random web password on first install, and start the service. Set `SSH_OPTS` to pass extra SSH options, such as `SSH_OPTS="-i $HOME/.ssh/mykey"`.

### Option A: Ubuntu Desktop, as a user service

The mixer runs as your own user, with no root at runtime.

1. Copy `deploy/setup-host.sh` to the machine and run it once as root. It's safe to run again.

   ```bash
   sudo bash setup-host.sh <username>
   ```

   It does the following:

   | Change | Why |
   |---|---|
   | Sets the BlueZ device class to *Loudspeaker* and disables the `hostname` plugin | Phones list the mixer as a speaker |
   | Ignores lid close and disables suspend and hibernate | The login screen otherwise suspends the machine after about 20 minutes with nobody logged in |
   | Adds the user to the `audio` group | With nobody logged in, the login screen owns the sound card, so the mixer's audio would go to *Dummy Output* |
   | Stops the login screen from starting its own WirePlumber | It would hold the sound card and compete for Bluetooth. The login screen has no sound as a result. |
   | Enables linger for the user | PipeWire and the mixer start at boot, before anyone logs in |

   **Reboot afterwards.** The group change and the login-screen change only apply after a reboot.

2. From your build machine, deploy:

   ```bash
   ./deploy/deploy-ubuntu.sh <user>@<host>
   ```

   This installs `~/.local/bin/bluetooth-audio-mixer`, the user unit, the env file at `~/.config/bluetooth-audio-mixer/env`, and the PipeWire and WirePlumber drop-ins. It restarts PipeWire and WirePlumber only when a drop-in changed, which briefly drops Bluetooth audio.

### Option B: Debian or Proxmox, as a system service

This expects a dedicated `btaudio` user with linger enabled that runs PipeWire and WirePlumber, with the drop-ins from `deploy/user-config/` copied into its `~/.config/pipewire/pipewire.conf.d/` and `~/.config/wireplumber/wireplumber.conf.d/`. BlueZ should be set up as in `setup-host.sh`, and the `btaudio` user needs D-Bus access to BlueZ.

```bash
./deploy/deploy.sh root@<host>
```

This installs `/usr/local/bin/bluetooth-audio-mixer`, a systemd unit that runs as `btaudio` with `ProtectSystem=strict`, and `/etc/bluetooth-audio-mixer/env`. It also disables `bt-agent` and `bt-speaker` units if they exist.

### After the first install

The env file starts as a copy of `deploy/env.example`, which has placeholder adapter addresses, so the service won't start until you set them.

1. Find your adapters' MAC addresses with `bluetoothctl list`.
2. In the env file, set `BAM_PHONE_ADAPTER` and `BAM_SPEAKER_ADAPTER`, and set `BAM_LISTEN` to the machine's LAN IP.
3. Restart the service: `systemctl --user restart bluetooth-audio-mixer`, or `systemctl restart bluetooth-audio-mixer` for the system install.
4. Open `http://<host>:8090` and log in as `admin` with the generated password, which is `BAM_PASS` in the env file.

You can switch adapters later in **Advanced** without editing the env file.

## Using it

### Music

1. In **Find a speaker**, put your speaker in pairing mode, scan, then press **Use as output**.
2. In **Phones**, press **Pair a new phone**, then pair from the phone's Bluetooth settings within two minutes. Check the code on the phone matches the one in the UI.
3. On each phone, choose the mixer as the audio output and press play. Each phone gets its own slider in **Mixer**.

### Car stereo

A car stereo receives audio the way a speaker does, but it usually expects to find a phone, not to be found. There are two ways to pair:

- **The car searches.** In **Output**, press **Let a car find the mixer**. For two minutes, the output adapter is discoverable under its adapter name. On the car, add a new phone or device and choose that name. If the car shows a code, check it matches the one in the UI. Older cars ask for a PIN, which is the one next to the button (default `0000`, or `BAM_CAR_PIN`); change it before opening the window if your car insists on its own. Once the car pairs, it becomes the output, and the mixer reconnects to it like a speaker.
- **The mixer searches.** If the car can be made visible ("discoverable" or "pairing mode" in its Bluetooth menu), scan for it in **Find a speaker** and press **Use as output**.

Some cars also connect as a hands-free kit. With **Auto** in **Microphone**, calls then use the car's own mic. If calls don't come through the car, choose **The PC's mic**.

The output adapter announces itself with the device class from `/etc/bluetooth/main.conf`, which `setup-host.sh` sets to *Loudspeaker*. Some head units list only phones when they search. If yours doesn't show the mixer, try presenting the output adapter as a smartphone until bluetoothd next restarts, and open the window again:

```bash
sudo btmgmt --index <N> class 2 12   # N from hciN of the output adapter; major 2 = Phone, minor 12 = smartphone (3 << 2)
```

If that makes the car see it, please open an issue: the mixer could set this itself.

### Calls

Calls on a paired phone come through the mixer automatically: you hear the caller on the speaker, and the caller hears the mic set in **Microphone → Mic for calls**.

| Setting | Mic the caller hears |
|---|---|
| **Auto** (default) | The output speaker's own mic, if it is connected and has one. Otherwise the PC's mic. Car stereos always use the PC's mic: switched to their call profile they play only a moment of the call, so they stay on A2DP. |
| **The PC's mic** | Always the PC's mic |
| A specific mic | That mic, or the PC's mic if it isn't available |

With **Auto** and a speaker that has a mic, the mixer switches the speaker to its headset profile when the call starts and back to A2DP when it ends. While the call lasts, everything on the speaker, including other phones' music, plays at call quality.

A phone paired before call support was turned on has to be forgotten on the phone and paired again before it offers calls.

## Configuration

### Environment variables

Read from the env file.

| Variable | Default | Meaning |
|---|---|---|
| `BAM_LISTEN` | `0.0.0.0:8090` | Address and port for the web UI. Prefer the LAN IP. |
| `BAM_USER` | `admin` | HTTP Basic auth user |
| `BAM_PASS` | required | HTTP Basic auth password |
| `BAM_PHONE_ADAPTER` | — | MAC of the phone-side adapter. Required unless chosen in **Advanced**. |
| `BAM_SPEAKER_ADAPTER` | — | MAC of the speaker-side adapter. Required unless chosen in **Advanced**. |
| `BAM_PAIR_WINDOW_SECS` | `120` | Length of the phone pairing window, in seconds |
| `BAM_SCAN_SECS` | `30` | Length of a speaker scan, in seconds |
| `BAM_CAR_PIN` | `0000` | PIN offered to car stereos that use legacy PIN pairing, 1 to 16 letters or digits. The UI can override it for one pairing window. |
| `BAM_STATE_FILE` | `/var/lib/bluetooth-audio-mixer/state.json` | Where settings from the web UI are saved. The user unit sets it to `~/.config/bluetooth-audio-mixer/state.json`. |

### Settings saved from the web UI

These live in the state file and are reapplied when the service starts.

| Key | Set in | Meaning |
|---|---|---|
| `output` | Find a speaker | MAC of the speaker to keep connected |
| `name` | Phones | Phone adapter's discoverable name. Empty means the host's name. |
| `output_name` | Output | Output adapter's name |
| `phone_adapter`, `speaker_adapter` | Advanced | Adapter choice. Overrides the env file; if a saved adapter is missing, the env file is used. |
| `call_mic` | Microphone | `pc` or a PipeWire source name. Absent means **Auto**. |

## HTTP API

The web UI uses a small JSON API, which you can script against. Every request needs Basic auth, and every POST needs an `X-Requested-With` header.

| Method and path | What it does |
|---|---|
| `GET /api/state` | Everything the UI shows: adapters, phones, speakers, mixer, call, pairing code |
| `GET /api/system` | Adapter hardware and profiles, software versions, host details |
| `GET /api/adapters` | All adapters and which ones are in use |
| `POST /api/adapters` | `{"phone": MAC, "speaker": MAC}` saves the choice and restarts; both `null` goes back to the env file |
| `POST /api/pair-window`, `/api/pair-window/close` | Open or close the pairing window |
| `POST /api/car-window`, `/api/car-window/close` | Open or close the car pairing window. Optional body `{"pin": "1234"}` |
| `POST /api/scan`, `/api/scan/stop` | Start or stop a speaker scan. Starting one closes the car pairing window. |
| `POST /api/speaker/{mac}/{action}` | `pair`, `connect`, `disconnect`, `output` or `remove` |
| `POST /api/phone/{mac}/{action}` | `trust`, `disconnect` or `remove` |
| `POST /api/output/clear` | Unset the output speaker |
| `POST /api/name` | `{"name": "…", "adapter": "phone" \| "output"}`; an empty name resets to the host's name |
| `POST /api/call-mic` | `{"mic": "auto" \| "pc" \| source name}` |
| `POST /api/node/{id}/volume` | `{"volume": 0.0–1.0}` for a sink, stream or mic |
| `POST /api/node/{id}/mute`, `/api/node/{id}/default` | Toggle mute, or make the node the default |

## Security notes

- The web UI uses HTTP Basic auth over plain HTTP. Keep it on your LAN, or put it behind a TLS reverse proxy before exposing it anywhere else.
- POST requests need an `X-Requested-With` header, which blocks cross-site form posts.
- New phones can pair only while the pairing window is open. The output adapter accepts pairing only while you pair a speaker from the UI or while the car pairing window is open. During the window, pairing is accepted automatically, so compare the code shown in the UI with the one on the phone.
- Bluetooth device names are untrusted input, and the UI escapes everything it shows.
- The env file holds the password, so the deploy scripts make it readable only by the service user.

## Troubleshooting

```bash
journalctl --user -u bluetooth-audio-mixer -f   # user install
journalctl -u bluetooth-audio-mixer -f          # system install
wpctl status                                    # PipeWire graph, run as the audio user
```

| Symptom | Likely cause and fix |
|---|---|
| Service exits with `no Bluetooth adapter with address …` | `BAM_PHONE_ADAPTER` or `BAM_SPEAKER_ADAPTER` is wrong or still the placeholder. |
| Service exits with `registering pairing agent` | The service user lacks D-Bus access to BlueZ. Add a policy in `/etc/dbus-1/system.d/`. |
| Audio goes to *Dummy Output* until someone logs in | Run `setup-host.sh` and reboot: the user needs the `audio` group, and the login screen must not run WirePlumber. |
| Everything stops after a while with nobody logged in | The machine suspended. `setup-host.sh` disables suspend. |
| Phone connected but "idle" | The phone's media output isn't set to the mixer. |
| Calls stay on the phone | Forget the mixer on the phone and pair again, so it picks up the hands-free profile. Check **System** lists *HFP hands-free* for the phone adapter. |
| Caller can't hear you | **Microphone** shows which mic is in use. If it says no mic is available, the PC has none that PipeWire can open (see *Dummy Output* above). |
| Caller hears an echo | There's no echo cancellation. Use the speaker's own mic, or keep the PC's mic away from the speaker. |
| `br-connection-key-missing` | The speaker forgot the pairing. Unpair it, then **Use as output** again. |
| `Host is down` | The speaker is asleep, out of range or connected to another device. For a car, the ignition is off. |
| The car doesn't list the mixer when it searches | Check the car pairing window is open. Some cars list only phones: see the `btmgmt class` test in *Car stereo*. |
| The car says pairing failed | If it asked for a PIN, set the PIN next to **Let a car find the mixer** to the one the car expects, and try again. |

## Project layout

```
src/main.rs          service: config, BlueZ agent, keepalive, PipeWire, HTTP API
src/call.rs          call detection and mic selection
static/index.html    the web UI, built into the binary
deploy/              build and deploy scripts, systemd units, host setup, env example
deploy/user-config/  PipeWire and WirePlumber drop-ins
```

## License

[MIT](LICENSE)
