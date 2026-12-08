# Calls through the car stereo

**Status: experimental, untested on real hardware.** The relay is off unless `BAM_CALL_RELAY=1`.

The goal: when a phone connected to the mixer rings, the car shows the call and rings. Answering, hanging up and dialling work from the car's buttons. The caller is heard on the car speakers and hears the car's mic. That is what happens when the phone is paired straight to the car. The car also shows the contacts and recent calls of a phone chosen in the web UI.

The car pairs only with the mixer, and the phones pair only with the mixer. No phone is paired to the car.

## Finding

**It is feasible with the hardware the mixer already has, and without new system services.** PipeWire's own Bluetooth code can act as a car kit toward the phone and as a phone toward the car at the same time. The missing piece is the glue between those two roles, and this branch adds it as a prototype (`src/hfp.rs`, under 600 lines).

The glue is needed for these reasons:

| Role | What PipeWire offers | What it lacks for a relay |
|---|---|---|
| **Car kit toward the phone** (HFP hands-free, `hfp_hf`) | Since 1.4, a D-Bus service, `org.pipewire.Telephony`, that lists the phone's calls and has Answer, Hangup, Dial and SendTones methods. | Nothing. |
| **Phone toward the car** (HFP audio gateway, `hfp_ag`) | Answers the car's AT commands. Call state (`+CIEV`, `RING`, `+CLIP`, `+CLCC`) and the car's answer, hang-up and dial commands go to and from **ModemManager**, the service that drives cellular modems. | Without a modem it can only fake a call: it reports "call active" while audio flows and "no call" when it stops. |

The mixer's earlier call support (removed in `0e3c1de`) ran without a modem. That probably explains why the Tesla played call audio only now and then: the car never saw an incoming call or a ring. It saw a "call" start and end each time PipeWire opened or idled the audio link. **This is a likely explanation, not a confirmed one.**

So the relay presents itself to PipeWire as a ModemManager modem whose calls mirror the phone's:

```
phone ──HFP──► PipeWire (car kit) ──► org.pipewire.Telephony ──┐  session bus
                                                                │
                                         src/hfp.rs mirrors calls both ways
                                                                │
car  ◄──HFP── PipeWire (phone)    ◄── org.freedesktop.ModemManager1   system bus
```

| Car action | AT command | Relay | Phone |
|---|---|---|---|
| Incoming call shows and rings | ← `+CIEV callsetup=1`, `RING`, `+CLIP` | phone's call is added as a modem call, ringing | rings |
| Answer | `ATA` | `Call.Accept` → `Answer` | answers |
| Hang up or reject | `AT+CHUP` | `Call.Hangup` → `Hangup` | ends the call |
| Dial or redial from the car | `ATD…` | `Voice.CreateCall` → `Dial` | dials |
| Keypad tones | `AT+VTS` | `Call.SendDtmf` → `SendTones` | sends tones |
| Call list | `AT+CLCC` | from the mirrored calls | |

**Audio.** While a call exists, the relay switches the car from A2DP (music) to its hands-free profile. It then makes the car's hands-free speaker and mic the default output and input, and WirePlumber links the phone's call streams to them. When the call ends, the car goes back to A2DP and the music output comes back. Music from other phones stops during a call.

### What it depends on

- **Two adapters, as now.** The phone-side adapter holds the phone's call link, and the car-side adapter holds the car's. One adapter could in principle do both, but it would have to carry two voice links (SCO) plus music, which many controllers can't schedule. Keep two.
- **PipeWire 1.4 or later** for the Telephony service. Ubuntu 26.04 has 1.6.
- **PipeWire built with ModemManager support** (`-Dbluez5-backend-native-mm=enabled`). Debian's packaging has enabled it since 0.3.63, and Ubuntu builds from Debian's packaging. `setup-calls.sh` checks this.
- **No real ModemManager running**, because the relay takes its D-Bus name. `setup-calls.sh` stops and masks it. That also means a real USB cellular modem on the same machine would stop working.
- **Codecs per hop.** Each side picks its own call codec: the phone may use CVSD, mSBC or LC3-SWB (an iPhone used `lc3_a127` in earlier tests), and the car CVSD or mSBC. PipeWire resamples between them. Wideband (mSBC) on a **USB dongle** needs USB alternate setting 6, which PipeWire checks through libusb. Without it, that hop falls back to narrowband CVSD: it still works, but sounds like an old phone line.
- **Extra delay.** Two voice links plus PipeWire's buffer. The estimate is a few tens of milliseconds on top of a direct pairing, which is untested.
- **Echo.** The car cancels the echo of its own speakers in its mic, as it does with a phone. The relay adds no processing.

### Contacts and recent calls

The car reads contacts and call history from "the phone" over a separate profile, PBAP. It also uses the contacts to show a caller's name. In the **Phones** card, **Contacts for the car** picks the phone whose contacts the car gets, or **None**.

BlueZ's OBEX service, `obexd`, does both sides (`src/contacts.rs`):

- **From the phone.** `obexd` is a PBAP client. The mixer pulls the chosen phone's contacts and its incoming, outgoing, missed and combined call lists through the phone adapter.
- **To the car.** `obexd` is also a PBAP server. Its default backend serves vCard files from `~/phonebook/telecom/…`, so the mixer writes the copy there and swaps it in whole.

So the car reads a **copy**, not the phone live. The copy is refreshed when the chosen phone connects, every 30 minutes while it stays connected, and with **Copy now**. Choosing **None** or removing the phone deletes the copy.

**Privacy.** The copy sits on the mixer's disk, in the service user's home. Only devices on the output adapter (the car) may read it. The pairing agent refuses contacts requests from devices on the phone adapter, so one phone can't read another phone's contacts.

**On the phone.** An iPhone asks once, or needs **Sync Contacts** turned on for the mixer in its Bluetooth settings. Android asks to allow contact sharing (shown as "Contacts and call history" in the device's settings).

Tested only against a mock `obexd` (`tests/contacts/run.sh`). The PBAP server layout comes from BlueZ's `obexd/plugins/phonebook-dummy.c`. Ubuntu's `obexd` is assumed to be built with that default backend, which is unconfirmed.

### Not handled (yet)

- **Messages** (MAP).
- **Siri or Google Assistant from the car's voice button** (`AT+BVRA`), **call waiting and hold** (`AT+CHLD`), and **real signal, battery and network name**. The car sees fixed values: full service, good signal, network "Phone".
- **Calls with no car connected.** A phone that sees the mixer as a car kit sends call audio to it even when the car is away. The fix is to set PipeWire's `RejectSCO` on the phone's Telephony transport while no car is connected. That is still to do.
- **Several phones in a call at once.** The car dials out on the phone that has a call, otherwise on the first one.
- **Web UI for calls.** The status is at `GET /api/calls`, but no card shows it yet. Contacts have their dropdown in **Phones**.

### Why not the alternatives

- **oFono** can do both roles. It would replace PipeWire's HFP handling and still need the same relay glue plus its own audio routing, so there is no gain here.
- **hsphfpd** is unmaintained. PipeWire's newer **BlueZ Telephony1** backend is an off-by-default build option that needs a newer BlueZ.

## Trying it

On the mixer host, after the normal setup:

```bash
sudo bash deploy/calls/setup-calls.sh <username>          # checks PipeWire, stops ModemManager, adds a D-Bus policy
echo BAM_CALL_RELAY=1 >> ~/.config/bluetooth-audio-mixer/env
```

From the build machine:

```bash
CALLS=1 ./deploy/deploy-ubuntu.sh <user>@<host>            # hands-free roles + modem config; keeps obexd running
```

Then **unpair and re-pair the phone and the car**, so that each one sees the new hands-free profiles. On the phone, make sure calls are allowed on the mixer ("Phone calls" on Android, or the iPhone's call audio routing).

What to check, in order:

1. `GET /api/calls` shows `"running": true` and no `error`.
2. `journalctl --user -u wireplumber | grep -i modem` shows that PipeWire found the modem (with `bluez5` debug logging: `Found Modem interface`).
3. Call the phone. The car should show an incoming call with the number and ring. The mixer log shows `call relay: call 1 … (in) state 3`.
4. Answer on the car. The phone answers, and the log shows `car … -> profile headset-head-unit`, then `default.audio.sink -> bluez_output.…`.
5. Talk both ways, then hang up on the car.
6. Dial from the car's recent calls or keypad.
7. In **Phones**, choose a phone under **Contacts for the car**, and accept the contact-sharing prompt on it. The status line shows how many contacts were copied. The car shows them, perhaps after it reconnects, and shows the caller's name on the next call.

To go back to music only: `sudo bash deploy/calls/setup-calls.sh --undo`, remove `BAM_CALL_RELAY`, and deploy without `CALLS=1`.

### Testing without Bluetooth

`bluetooth-audio-mixer --call-relay-only` runs only the D-Bus side, and `tests/call-relay/run.sh` drives it. On this branch, it was run against a mock Telephony service and a mock of PipeWire's ModemManager client, on private buses. These worked: incoming call, answer, keypad tone, hang up from the car, dial from the car (the phone's new call is adopted, not duplicated), the far end answering and hanging up, and a caller giving up while it rang.

What has **not** been tested is real PipeWire, BlueZ, a phone and a car.

## References

- PipeWire `spa/plugins/bluez5/`: `README-Telephony.md` (the Telephony API), `backend-native.c` (`rfcomm_hfp_ag`, `set_call_setup`, dummy call), `modemmanager.c` (what the audio gateway reads from ModemManager).
- Debian bug [#1027131](https://lists.alioth.debian.org/pipermail/pkg-utopia-maintainers/2022-December/032574.html): ModemManager support enabled in Debian's PipeWire.
- Tesla Motors Club: [one phone for calls, another for music](https://teslamotorsclub.com/tmc/threads/bluetooth-connections-one-phone-for-calls-another-phone-for-music.288713/).
