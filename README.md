# Bluetooth Audio Mixer

Lets several phones play into one Bluetooth speaker or car stereo at the same time, and shows what they are playing on the car's display. Calls stay on the phones, unless you turn on calls through the car (experimental).

Most Bluetooth speakers accept audio from only one source at a time. Bluetooth Audio Mixer runs on a small Linux machine with two Bluetooth adapters. Phones pair with the first adapter as if it were a speaker. PipeWire mixes their streams, and the second adapter sends the mix to your real speaker or car stereo. A web UI handles pairing, choosing the speaker, volume and settings.

![Phones stream music to adapter 1, PipeWire mixes it, and adapter 2 sends the mix to a speaker or car stereo. Track info goes to the car, the car's media buttons come back to a phone, and calls can go through the car for the primary phone.](docs/overview.svg)

It is a single Rust binary with the web page built in. It talks to BlueZ over D-Bus and to PipeWire through `wpctl` and `pw-dump`.

## Features

- **Mixing.** Any number of phones stream at once. Each gets its own volume slider; the output's volume is the master. A phone's volume is set to 100% within about 10 seconds of its first playing after it connects; change it after that and it stays until the phone reconnects or the mixer restarts.
- **Music first.** PipeWire offers only A2DP, so by default phones keep calls on the handset.
- **Calls through the car (experimental, off by default).** With `BAM_CALL_RELAY=1`, the **Primary phone** rings in the car, its calls use the car's speakers and mic, and the car can answer, hang up and dial. The mixer relays the hands-free profile itself and copies the call's voice unchanged (wideband when both ends allow). See [docs/calls.md](docs/calls.md).
- **Track info on the car's display.** The mixer passes what the phones are playing (title, artist, album, from AVRCP) on to the output. With several phones, each field lists every phone's value separated by ` | `: playing phones first, then by phone name, then by address. A phone that sends no title is left out. The car's play, pause, stop and skip buttons always go to the **Primary phone**, even when another phone is playing, and the car is told that phone's status (playing, paused or stopped). With no primary phone chosen, or while it sends no track info, the car is told music is playing when any phone is.
- **Speakers or car stereos.** The mixer connects out to a speaker. A car stereo can also find it and pair with it the way it pairs with a phone.
- **Pairing on demand.** The phone adapter is discoverable only during a 2-minute pairing window you open from the UI, and it shows the pairing code to compare with the phone.
- **Keeps everything connected.** It keeps trying every paired output (speaker or car stereo) until one connects; the first one that connects becomes the output and the default. It also reaches out to every paired phone that isn't connected, each with its own backoff (30 s up to 10 min) so phones out of range aren't paged constantly. A device you disconnect from the UI is left alone until it connects again, or you connect it or choose it as the output.
- **No separate agent.** It runs its own BlueZ pairing agent, so no `bt-agent` or keepalive script is needed.
- **Runs headless.** Works with nobody logged in, after the one-time host setup.

### The web UI

Each section is a card you can collapse; the header of each shows a one-line status.

| Card | What it does |
|---|---|
| **Output** | The current speaker or car stereo, its codec and connection state. Connect, disconnect or unset it (unsetting also disconnects it). **Codec** picks the codec for the output link from the ones the speaker offers (SBC has the least delay, AAC usually sounds a little better), or Auto. **Let a car find the mixer** opens a pairing window on the output adapter. Rename the output adapter (the name the speaker or car sees). **Track info on the output** previews the track info the mixer sends the output, with buttons that press the car's media buttons, to test where they go. **Add an output** scans on the output adapter and lists what it finds by name: pair, connect, **Use as output**, or unpair. |
| **Phones** | **Pair a new phone** opens the pairing window and shows the pairing code. Set the discoverable name. **Codec** offers phones AAC or SBC, or SBC only for less delay; changing it restarts WirePlumber, and SBC only applies to the output link too. aptX HD is never offered, on either link: Android phones pick it and then play no sound. Phones are listed in a call first, then playing, streaming, connected and the rest, by name within each. Trust, disconnect or remove phones. **Contacts for the car** picks the phone whose contacts and recent calls the car gets. **Primary phone** picks the phone whose calls go through the car and that gets the car's media buttons, and shows the call status. |
| **Mixer** | Master volume, plus volume and mute for each phone stream, with the codec in use and what the phone is playing (title, artist, album and app, as the phone sends them over AVRCP). |
| **Advanced** | Choose which adapter faces the phones and which faces the speaker, or swap them. Saving restarts the mixer. |
| **System** | Shows when a newer release is out, and installs it with **Update now** (see [Updating](#updating)). Each adapter's hardware, state and audio profiles; BlueZ, PipeWire and WirePlumber versions; host OS, kernel and uptime. |

## Requirements

**Hardware**

- A Linux machine that stays on: a mini PC, an old laptop or a home server.
- Two Bluetooth adapters, one for phones and one for the speaker. See [Tested devices and platform](#tested-devices-and-platform).

**Software on that machine**

- BlueZ, with the `hostname` plugin disabled (`--noplugin=hostname`) so the phone adapter keeps the *Loudspeaker* device class.
- PipeWire with WirePlumber 0.5, configured by the drop-ins in `deploy/user-config/`:
  - Bluetooth roles `a2dp_sink a2dp_source` only. PipeWire handles music; the mixer handles calls itself when they are on.
  - `seat-monitoring` off, so Bluetooth audio keeps working with nobody logged in.
- `wpctl` and `pw-dump`, which ship with PipeWire and WirePlumber.

## Tested devices and platform

| Hardware | Operating system | Bluetooth adapters | Release archive | Known issues |
|---|---|---|---|---|
| An x86 PC (64-bit) | Ubuntu 26.04 Desktop | 2× TP-Link TX10UB (USB) | `linux-amd64` | – |
| Radxa ZERO 3W (Rockchip RK3566, 64-bit ARM) | Armbian with Ubuntu 26.04, minimal image | 2× TP-Link TX10UB (USB) | `linux-arm64` | A Verbatim VAPAH170 USB hub plugged in at boot is not detected ([#5](https://github.com/vodaben/bluetooth-audio-mixer/issues/5)); an ORICO W5PH4 hub works |

Calls through the car, with wideband (mSBC) and narrowband (CVSD) voice, were tested with an iPhone and a Tesla.

- **Hardware.** Mixing phones or relaying a call is light work, so a small board does as well as a PC. Each needs room for two USB adapters. On the Radxa ZERO 3W, the board's own Bluetooth stays unused; the mixer runs on the two USB adapters. The adapters share the board's USB 3 host port through a hub. Not every hub starts up when it gets power together with the board, and a stuck hub can only be reset by unplugging it: tested, an ORICO W5PH4 (bus-powered, VIA Labs chip, `2109:2817`) works and a Verbatim VAPAH170 does not.
- **Operating system.** Ubuntu 26.04 ships the versions the mixer is built against: PipeWire 1.6, WirePlumber 0.5.13 and BlueZ 5.85, with the drivers and firmware for the adapters. As an LTS release it stays supported for years, which suits a machine that is set up once and left running. Armbian's minimal image is the same release without a desktop.
- **Bluetooth.** Two identical adapters, so either one can face the phones or the speaker, and swapping them in **Advanced** changes nothing else. They carry call voice both ways in wideband as well as narrowband, which calls through the car need. Being USB, they can sit where reception is best.

Other hardware may work, but hasn't been tested. Call voice depends most on the adapters: if wideband calls give trouble, `BAM_CALL_NARROWBAND=1` forces narrowband.

## Download

Each [GitHub release](https://github.com/vodaben/bluetooth-audio-mixer/releases) has prebuilt archives for 64-bit x86 (`linux-amd64`) and 64-bit ARM such as a Raspberry Pi 4 or 5 (`linux-arm64`). They need glibc 2.30 or newer (Debian 11+, Ubuntu 20.04+, Raspberry Pi OS bullseye+) and `libdbus-1-3`. Each archive holds the binary at `dist/bluetooth-audio-mixer` with the `deploy/` scripts beside it, so the install steps below work from the unpacked folder without building.

To make a release, push a tag such as `v0.2.0`. The `Release` workflow builds both archives with `deploy/package-release.sh` and publishes them.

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
   | Keeps every adapter the central on its links (`bluetooth-audio-mixer-links.service`: link mode `accept,central`, no role switches) | An iPhone makes itself central, so the phone adapter would follow two clocks at once. With two phones streaming, the adapter then loses packets: music stutters and the link drops. The kernel resets the policy whenever an adapter powers on, so the service applies it again each time. |
   | Enables linger for the user | PipeWire and the mixer start at boot, before anyone logs in |
   | With `--autologin`: logs the user in on the console (tty1) | For a headless host with calls on: `obexd` only runs while the user has an active login on a seat, so the car gets contacts. See [docs/calls.md](docs/calls.md). |
   | With `--port80`: lets ordinary users open ports from 80 up (`net.ipv4.ip_unprivileged_port_start=80`) | The mixer doesn't run as root, so it can only serve the web UI on port 80 with this. Then set `BAM_LISTEN=0.0.0.0:80`. |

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

This installs `/usr/local/bin/bluetooth-audio-mixer`, a systemd unit that runs as `btaudio` with `ProtectSystem=strict` (it can write only its state folder and the `btaudio` home folder), and `/etc/bluetooth-audio-mixer/env`. It also disables `bt-agent` and `bt-speaker` units if they exist.

`deploy.sh` doesn't copy the drop-ins. **When you upgrade from 1.0.1 or older,** copy `51-bt-mixer.conf` again and restart WirePlumber, or phones can still pick aptX HD and play no sound:

```bash
ssh root@<host> 'install -o btaudio -g btaudio -m 0644 /dev/stdin ~btaudio/.config/wireplumber/wireplumber.conf.d/51-bt-mixer.conf &&
  systemctl --user -M btaudio@ restart wireplumber' < deploy/user-config/51-bt-mixer.conf
```

### After the first install

The env file starts as a copy of `deploy/env.example`, which has placeholder adapter addresses, so the service won't start until you set them.

1. Find your adapters' MAC addresses with `bluetoothctl list`.
2. In the env file, set `BAM_PHONE_ADAPTER` and `BAM_SPEAKER_ADAPTER`, and set `BAM_LISTEN` to the machine's LAN IP.
3. Restart the service: `systemctl --user restart bluetooth-audio-mixer`, or `systemctl restart bluetooth-audio-mixer` for the system install.
4. Open `http://<host>:8090` and log in as `admin` with the generated password, which is `BAM_PASS` in the env file.

You can switch adapters later in **Advanced** without editing the env file.

### Updating

The mixer asks GitHub once a day for the newest release, and the **System** card shows when there is one. **Check now** asks right away. Both need `curl` on the host.

- **User install (option A).** **Update now** downloads the release, checks its checksum and that it runs on this machine, replaces `~/.local/bin/bluetooth-audio-mixer` and restarts. Music may stop for a few seconds; it won't start during a call through the car. If anything fails before the replacement, the installed version keeps running.
- **System install (option B).** The service can't change its own program, so it only tells you. Unpack the release and run `deploy/deploy.sh` again.

**Update now** replaces only the program. If the service file or the PipeWire and WirePlumber drop-ins differ from the new version's, the card says so: unpack the release and run `deploy/deploy-ubuntu.sh`.

The previous program is kept. To go back to it:

```bash
mv ~/.local/bin/bluetooth-audio-mixer.old ~/.local/bin/bluetooth-audio-mixer
systemctl --user restart bluetooth-audio-mixer
```

## Using it

### Music

1. In **Output**, under **Add an output**, put your speaker in pairing mode, scan, then press **Use as output**.
2. In **Phones**, press **Pair a new phone**, then pair from the phone's Bluetooth settings within two minutes. Check the code on the phone matches the one in the UI.
3. On each phone, choose the mixer as the audio output and press play. Each phone gets its own slider in **Mixer**.

### Car stereo

A car stereo receives audio the way a speaker does, but it usually expects to find a phone, not to be found. There are two ways to pair:

- **The car searches.** In **Output**, press **Let a car find the mixer**. For two minutes, the output adapter is discoverable under its adapter name. On the car, add a new phone or device and choose that name. If the car shows a code, check it matches the one in the UI. Older cars ask for a PIN, which is the one next to the button (default `0000`, or `BAM_CAR_PIN`); change it before opening the window if your car insists on its own. Once the car pairs, it becomes the output, and the mixer reconnects to it like a speaker.
- **The mixer searches.** If the car can be made visible ("discoverable" or "pairing mode" in its Bluetooth menu), scan for it under **Add an output** and press **Use as output**.

The output adapter announces itself with the device class from `/etc/bluetooth/main.conf`, which `setup-host.sh` sets to *Loudspeaker*. Some head units list only phones when they search. If yours doesn't show the mixer, try presenting the output adapter as a smartphone until bluetoothd next restarts, and open the window again:

```bash
sudo btmgmt --index <N> class 2 12   # N from hciN of the output adapter; major 2 = Phone, minor 12 = smartphone (3 << 2)
```

If that makes the car see it, please open an issue: the mixer could set this itself.

### Track info and the car's buttons

Once the car is the output, its display shows what the phones are playing, and its play, pause and skip buttons control a phone:

1. In **Phones**, choose the **Primary phone**. The car's buttons always go to this phone, even when another one is playing, and the car shows this phone's status: it can say paused while another phone plays.
2. Play something on a phone. **Track info on the output**, in **Output**, shows exactly what the car is sent.
3. Press the buttons under it to test where the car's buttons go: a message names the phone that got the command.

Some cars only refresh track info when the track changes, so skip a track once if the display stays blank.

### Cover art (optional, experimental)

The mixer can also pass on the cover of the first track listed on the car's display. Tested with an iPhone and a Tesla Model S, not yet with an Android phone. It needs:

- **A car that fetches cover art over Bluetooth** (AVRCP 1.6). Many don't, or look covers up online instead. With the car connected, check on the host: `sudo sdptool -i <hciN of the output adapter> search --bdaddr <car's address> --tree 0x110e` must show a *RemoteControl* profile with *Version (Integer) : 0x106* or later.
- **A phone that offers it.** Android phones may need AVRCP 1.6 chosen in the developer options.
- **`obexd` running,** as for contacts: see [docs/calls.md](docs/calls.md).
- **A patched BlueZ.** BlueZ can't offer cover art to a car. This builds your distribution's own BlueZ with [a small patch](deploy/bluez-cover-art.patch) and runs that `bluetoothd` instead. Copy `patch-bluez.sh` and `bluez-cover-art.patch` from `deploy/` to the host, then:

  ```bash
  sudo bash patch-bluez.sh            # needs an Ubuntu or Debian host with BlueZ 5.85; installs build tools
  sudo bash patch-bluez.sh --remove   # back to the packaged bluetoothd
  ```

  **Run it again after every BlueZ update.** Until then the old build keeps running, without the update's security fixes.

Then disconnect the car and connect it again. The log says `cover art: the car … connected` once the car is ready to ask for covers. If it doesn't, unpair the car and phones and pair them again: they may remember what the mixer offered before. If covers stop after the mixer restarts, reconnect the car. Covers are 200×200 pixels, and appear a few seconds after the track changes.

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
| `BAM_CALL_RELAY` | off | `1` turns on calls through the car (experimental). See [docs/calls.md](docs/calls.md). |
| `BAM_CALL_NARROWBAND` | off | `1` keeps calls to narrowband CVSD, even when the phone and the car both offer wideband (mSBC). For troubleshooting. |
| `BAM_DEBUG` | off | `1` logs more, including every AT command of the call relay (with phone numbers). |
| `BAM_STATE_FILE` | `/var/lib/bluetooth-audio-mixer/state.json` | Where settings from the web UI are saved. The user unit sets it to `~/.config/bluetooth-audio-mixer/state.json`. |

### Settings saved from the web UI

These live in the state file and are reapplied when the service starts.

| Key | Set in | Meaning |
|---|---|---|
| `output` | Output | MAC of the speaker to keep connected |
| `name` | Phones | Phone adapter's discoverable name. Empty means the host's name. |
| `output_name` | Output | Output adapter's name |
| `contacts_phone` | Phones | MAC of the phone whose contacts the car gets |
| `calls_phone` | Phones | MAC of the **Primary phone**: its calls go through the car, and it gets the car's media buttons |
| `phone_adapter`, `speaker_adapter` | Advanced | Adapter choice. Overrides the env file; if a saved adapter is missing, the env file is used. |

## HTTP API

The web UI uses a small JSON API, which you can script against. Every request needs Basic auth, and every POST needs an `X-Requested-With` header.

| Method and path | What it does |
|---|---|
| `GET /api/state` | Everything the UI shows: adapters, phones, speakers, mixer, pairing code |
| `GET /api/system` | Adapter hardware and profiles, software versions, host details |
| `GET /api/calls` | The phone chosen for calls, and the relay's status: car and phone links, call state, voice, recent events |
| `POST /api/calls` | `{"phone": MAC \| null}` chooses the phone whose calls go through the car |
| `POST /api/update/check` | Ask GitHub for the newest release now; `GET /api/state` has the result under `update` |
| `POST /api/update` | Install the newest release found and restart |
| `GET /api/adapters` | All adapters and which ones are in use |
| `POST /api/adapters` | `{"phone": MAC, "speaker": MAC}` saves the choice and restarts; both `null` goes back to the env file |
| `POST /api/pair-window`, `/api/pair-window/close` | Open or close the pairing window |
| `POST /api/car-window`, `/api/car-window/close` | Open or close the car pairing window. Optional body `{"pin": "1234"}` |
| `POST /api/scan`, `/api/scan/stop` | Start or stop a speaker scan. Starting one closes the car pairing window. |
| `POST /api/speaker/{mac}/{action}` | `pair`, `connect`, `disconnect`, `output` or `remove` |
| `POST /api/phone/{mac}/{action}` | `trust`, `disconnect` or `remove` |
| `POST /api/contacts` | `{"phone": MAC \| null}` chooses the phone whose contacts the car gets; `null` deletes the copy |
| `POST /api/contacts/sync` | Copy the chosen phone's contacts now |
| `POST /api/output/clear` | Disconnect and unset the output speaker |
| `POST /api/name` | `{"name": "…", "adapter": "phone" \| "output"}`; an empty name resets to the host's name |
| `POST /api/node/{id}/volume` | `{"volume": 0.0–1.0}` for a sink or stream |
| `POST /api/node/{id}/mute`, `/api/node/{id}/default` | Toggle mute, or make the node the default |

## Security notes

- The web UI uses HTTP Basic auth over plain HTTP. Keep it on your LAN, or put it behind a TLS reverse proxy before exposing it anywhere else.
- POST requests need an `X-Requested-With` header, which blocks cross-site form posts.
- New phones can pair only while the pairing window is open. The output adapter accepts pairing only while you pair a speaker from the UI or while the car pairing window is open. During the window, pairing is accepted automatically, so compare the code shown in the UI with the one on the phone.
- Bluetooth device names are untrusted input, and the UI escapes everything it shows.
- **Update now** trusts this repository's GitHub releases. The checksum comes from the same release, so it catches damaged downloads, not a compromised GitHub account.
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
| `br-connection-key-missing` | The speaker forgot the pairing. Unpair it, then **Use as output** again. |
| `Host is down` | The speaker is asleep, out of range or connected to another device. For a car, the ignition is off. |
| The car doesn't list the mixer when it searches | Check the car pairing window is open. Some cars list only phones: see the `btmgmt class` test in *Car stereo*. |
| The car says pairing failed | If it asked for a PIN, set the PIN next to **Let a car find the mixer** to the one the car expects, and try again. |
| No Bluetooth option on the phone during a call | Calls go through the car only while the car is connected and only for the **Primary phone**: the mixer has no speaker or mic of its own. Check the status under **Primary phone** says *Ready*. |
| The car shows no track info | Check **Track info on the output** shows the track. If it does, skip a track once: some cars only refresh on a new track. If it shows an error, check the log. |
| The car shows no cover art | See *Cover art*. In the log, `cover art: the car … connected` means the car asks for covers, and `cover art: connected to …` that the phone offers them. The first cover may need a track change. |
| The car's buttons do nothing | They always go to the **Primary phone**: choose one, and check it is connected. Use the test buttons in **Output** to see where they go. |

## Project layout

```
src/main.rs          service: config, BlueZ agent, keepalive, PipeWire, HTTP API
src/playing.rs       what each phone is playing (AVRCP, from BlueZ)
src/forward.rs       track info and media buttons between the phones and the car
src/calls/           calls through the car: hands-free relay, voice links (SCO)
src/contacts.rs      contacts and recent calls from a chosen phone, for the car
src/pbap.rs          serves the car that copy (phonebook server)
src/cover.rs         cover art, from the phones to the car
src/update.rs        checks GitHub for releases and installs them
static/index.html    the web UI, built into the binary
deploy/              build and deploy scripts, systemd units, host setup, env example
deploy/user-config/  PipeWire and WirePlumber drop-ins
tests/contacts/      contacts copy test against a mock obexd
tests/cover/         cover art download test against a mock obexd
docs/calls.md        calls through the car: design, setup, testing
```

## License

[MIT](LICENSE)
