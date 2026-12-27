# Calls through the car stereo

**Status: experimental.** Off unless `BAM_CALL_RELAY=1`.

Tested with an iPhone and a Tesla Model S, on the hardware in the README's [Tested devices and platform](../README.md#tested-devices-and-platform): calls work both ways in wideband (mSBC, 60-byte packets) and narrowband (CVSD), as do dialling, ringing, answering and hanging up from the car. `BAM_CALL_NARROWBAND=1` forces narrowband, should wideband give trouble on other hardware.

The goal: when the phone chosen for calls rings, the car shows the call, with the caller's number, and rings. Answering, hanging up and dialling work from the car's buttons. The caller is heard on the car's speakers and hears the car's mic. That is what happens when the phone is paired straight to the car. The car pairs only with the mixer, and the phones pair only with the mixer.

## How it works

The mixer plays both hands-free (HFP) roles itself, through BlueZ profiles. PipeWire keeps to music (A2DP).

```
phone ──HFP──► phone adapter          car adapter ──HFP──► car
        mixer = hands-free unit        mixer = phone (audio gateway)
                    └──── src/calls relays between them ────┘
```

| | Phone → car | Car → phone |
|---|---|---|
| **Call control** (RFCOMM, AT commands) | ringing (`RING`), caller id (`+CLIP`), call waiting, call / call setup / held state, signal, roaming, battery (`+CIEV`), volume | answer (`ATA`), hang up or reject (`AT+CHUP`), dial and redial (`ATD`, `AT+BLDN`), keypad tones (`AT+VTS`), hold and swap (`AT+CHLD`), call list (`AT+CLCC`), voice assistant (`AT+BVRA`), volume |
| **Voice** (SCO) | copied unchanged | copied unchanged |

**Voice.** Both voice links use the same codec, so the voice is copied packet for packet, with no decoding, resampling or PipeWire in the path: wideband **mSBC** when the phone and the car both offer it, otherwise **CVSD** (narrowband). The relay offers the phone only the codecs the car takes. The queue between the links holds at most 30 ms and is trimmed when it grows, so the two links' clocks can't build up delay.

**Only one phone, and only with the car.** In **Phones**, **Primary phone** chooses one phone. That phone gets the hands-free link only while the car's hands-free link is up. With the car away, the phone sees no hands-free unit, and its calls stay on the handset. Other phones' calls stay on the handset, and they keep playing music. Their hands-free link is accepted but held, not relayed, because Android reports a refused link as "problem connecting". The mixer never takes a held phone's call voice: when a call starts, or the phone opens a voice link, the mixer lets go of the link, and turns the phone away for 90 seconds so it doesn't reconnect mid-call (`src/calls/held.rs`).

**Ringing.** The car plays its own ring tone. If the phone sends its ring tone over the voice link (in-band ringing, as iPhones do), the relay holds that link open but doesn't pass it on. The voice reaches the car once the call is answered, or while an outgoing call is ringing.

**Voice typing.** An iPhone's voice typing opens the voice link without reporting a call. The relay passes that on too, so it can use the car's mic.

**Sound that stays on the phone.** A Tesla refuses the voice link after it connects, until the driver presses **Transfer call** during a call. After that it takes every voice link, voice typing's too, until it disconnects. Until then the log says `the car ended its voice link` a few milliseconds after `voice: relaying`. Why it starts out this way isn't known.

**Contacts and recent calls** come from a copy, as before (`src/contacts.rs`). See *Contacts* below.

### What it depends on

- **Two adapters.** One holds the phone's links, the other the car's. For wideband calls both must carry wideband speech (mSBC), as the tested adapters do; otherwise set `BAM_CALL_NARROWBAND=1`.
- **PipeWire without hands-free roles.** `deploy/user-config/51-bt-mixer.conf` sets `bluez5.roles = [ a2dp_sink a2dp_source ]`. If PipeWire still offers hands-free, BlueZ refuses the mixer's profiles. The web UI then shows the error, and music keeps working.
- **No root setup.** The relay needs only what the mixer already has: BlueZ over D-Bus, and Bluetooth sockets.

### Not handled (yet)

- **Music during a call.** The car decides what to play while a call is active. Most cars pause or duck music. Music from other phones keeps streaming to the car.
- **Messages** (MAP), and **HF indicators** (`AT+BIND`): enhanced safety and battery reports from the car.
- **A car that opens the voice link itself** without codec negotiation (very old head units). The relay opens the car's voice link only when the phone opens its own.

## Setting it up

1. In the env file (`~/.config/bluetooth-audio-mixer/env`), set `BAM_CALL_RELAY=1`.
2. Deploy. This installs the music-only PipeWire config and restarts PipeWire and WirePlumber if it changed. Set `CALLS=1` to keep `obexd` running for contacts:

   ```bash
   CALLS=1 ./deploy/deploy-ubuntu.sh <user>@<host>
   ```

   It installs `bluez-obexd` if the host has passwordless sudo. `obexd` only runs while the service user has an active login on a seat. On a desktop someone logged in gives it one. On a **headless host**, where only linger keeps the user's services running, it exits as soon as it starts (`No transport driver registered` in `journalctl --user -u obex`), and the car gets no contacts. There, log the user in on the console with `sudo bash setup-host.sh <user> --autologin`. Anyone at the machine's screen and keyboard then gets that user's shell.
3. In **Phones**, choose the phone under **Primary phone**.
4. **Pair the car and the phone again** if they were paired while PipeWire offered hands-free, or before calls were turned on. Each keeps the list of profiles it saw when it paired.
5. On the phone, allow calls on the mixer: **Phone calls** on Android, and on iPhone **Settings › Bluetooth › (mixer) › Device Type: Car Stereo**.

**Undoing the earlier ModemManager prototype.** The prototype's `setup-calls.sh` stopped ModemManager and added a D-Bus policy. The relay needs neither. To undo them:

```bash
sudo rm -f /etc/dbus-1/system.d/bam-call-relay.conf
sudo systemctl unmask ModemManager.service && sudo systemctl enable --now ModemManager.service
```

Its generated `~/.config/wireplumber/wireplumber.conf.d/52-bt-mixer-hw.conf` only affected PipeWire's hands-free code and can be deleted.

## Testing a call: dial your own voicemail

Voicemail tests both directions with one person: the greeting tests the phone → car voice, and a recorded message tests car mic → phone.

1. **Phones** shows *Ready: calls on … go through the car (wideband)*. If it doesn't, the line says what it is waiting for.
2. From the car, dial your voicemail number, or ring your own number from the car's keypad.
   - The status shows *Calling…*, then *In a call, voice mSBC (wideband)*.
   - **Phone → car:** you hear the greeting on the car's speakers.
3. After the tone, speak a short message in the car, then hang up from the car's button.
   - **Car → phone:** play the message back from voicemail. You should hear yourself clearly, without echo.
4. Call the phone from another phone. The car should ring with the number. Answer and hang up from the car.

What the log shows (`journalctl --user -u bluetooth-audio-mixer -f`):

```
calls: car …: ready for calls (wideband)
calls: phone …: ready; its calls go through the car (wideband)
calls: the car dialled 123
calls: dialling
calls: voice: relaying mSBC (wideband) (packet sizes phone Some(..), car Some(..))
calls: call active
calls: the car hung up
calls: call ended
calls: voice totals: … bytes from the phone, … from the car, … underruns, … bytes dropped
```

The **Recent call events** list under **Phones** shows the same events. If one side is silent, the voice totals in the log say which link delivered nothing. For a full AT command trace, add `BAM_DEBUG=1` to the env file and restart the mixer. The trace includes phone numbers.

## Contacts and recent calls

The car reads contacts and call history from "the phone" over a separate profile, PBAP. It also uses the contacts to show a caller's name. In **Phones**, **Contacts for the car** picks the phone whose contacts the car gets, or **None**.

Two parts do this:

- **From the phone** (`src/contacts.rs`). BlueZ's OBEX service, `obexd`, is a PBAP client: the mixer has it pull the chosen phone's contacts and its incoming, outgoing, missed and combined call lists through the phone adapter, and keeps them as vCard files in `~/phonebook/telecom/{pb,ich,och,mch,cch}/`.
- **To the car** (`src/pbap.rs`). The mixer is the car's PBAP server and serves that copy, both ways cars read it: whole lists (`telecom/pb.vcf`, `telecom/ich.vcf`, …) and browsing with search. `obexd` has a PBAP server too, but which address book it serves is fixed when it is built, and Ubuntu's serves the Evolution desktop address book, with no recent calls. So `obexd` runs with `-P mas,pbap`: no phonebook server, no messages. `CALLS=1 ./deploy/deploy-ubuntu.sh` installs that as `~/.config/systemd/user/obex.service.d/bluetooth-audio-mixer.conf`.

So the car reads a **copy**, not the phone live. The copy is refreshed when the chosen phone connects, every 30 minutes while it stays connected, and with **Copy now**. Choosing another phone or **None**, or removing the phone, deletes the copy.

**Privacy.** The copy sits on the mixer's disk, in the service user's home. Only devices on the output adapter (the car) may read it. The pairing agent refuses contacts requests from devices on the phone adapter, so one phone can't read another phone's contacts.

## Code

| File | What it does |
|---|---|
| `src/calls/mod.rs` | The relay: profiles, both service-level connections, call state, codec agreement, voice setup |
| `src/calls/at.rs` | AT line framing, feature bits, parsers |
| `src/calls/audio.rs` | Copies voice between the links: mSBC frame alignment, queue limits |
| `src/calls/held.rs` | Holds other phones' hands-free links without relaying their calls |
| `src/calls/sco.rs` | Bluetooth SCO sockets (voice links) over libc |
| `src/contacts.rs` | Copies the chosen phone's contacts and recent calls |
| `src/pbap.rs` | Serves the car that copy (PBAP server, OBEX) |

`cargo test` covers the AT parsers, the voice queue and the phonebook server. The links themselves need the real phone and car.
