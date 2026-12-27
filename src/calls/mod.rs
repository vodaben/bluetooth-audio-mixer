//! Calls through the car stereo.
//!
//! The mixer plays two hands-free roles itself, through BlueZ profiles (PipeWire keeps to music):
//!
//! * toward the **phone** chosen in the web UI it is a hands-free unit, like a car kit (HFP HF);
//! * toward the **car** it is a phone (HFP audio gateway).
//!
//! It relays between them: the phone's call state (ringing, caller id, active, ended, signal,
//! battery) goes to the car, and the car's commands (answer, hang up, dial, redial, keypad
//! tones, volume) go to the phone. During a call the voice is copied unchanged between the
//! phone's voice link and the car's (`audio.rs`), after both links agree on one codec: mSBC
//! (wideband) when the phone and the car both offer it, else CVSD.
//!
//! The phone gets the hands-free link only while the car is connected, so with no car its
//! calls stay on the handset as usual. Other phones' links are held without relaying, so
//! Android doesn't report a connection problem (`held.rs`).

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        Mutex as StdMutex, OnceLock,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use bluer::rfcomm::{ConnectRequest, Profile, ReqError as LinkRefused, Stream as RfStream};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, oneshot},
    task::AbortHandle,
};

use super::*;

mod at;
mod audio;
mod held;
mod sco;

use at::{CVSD, MSBC};

/// Remote profiles, as Device.ConnectProfile names them: the car is a hands-free unit,
/// the phone an audio gateway.
const HF_UUID: Uuid = Uuid::from_u128(0x0000111e_0000_1000_8000_00805f9b34fb);
const AG_UUID: Uuid = Uuid::from_u128(0x0000111f_0000_1000_8000_00805f9b34fb);
const REPLY_WAIT: Duration = Duration::from_secs(5);
const EVENTS_KEPT: usize = 30;

static RELAY: OnceLock<Arc<Relay>> = OnceLock::new();

struct Relay {
    app: Arc<App>,
    st: StdMutex<State>,
    /// One command to the phone at a time. Holds the answer still owed to a command that
    /// timed out, so its late result isn't taken for the next command's.
    phone_cmd: tokio::sync::Mutex<Late>,
    next_id: AtomicU64,
    ensuring: AtomicBool,
}

#[derive(Default)]
struct State {
    car: Option<Car>,
    phone: Option<Phone>,
    audio: Option<Audio>,
    /// Recent events for the web UI: (seconds since the epoch, text).
    events: VecDeque<(u64, String)>,
    error: Option<String>,
    car_try: Option<Instant>,
    phone_try: Option<Instant>,
    /// Links from other phones, held without relaying (`held.rs`).
    held: HashMap<Address, (u64, AbortHandle)>,
    /// Phones let go of for a call, turned away until then.
    held_away: HashMap<Address, Instant>,
}

/// Our audio-gateway link to the car.
struct Car {
    id: u64,
    addr: Address,
    tx: mpsc::UnboundedSender<String>,
    task: Option<AbortHandle>,
    /// The car's hands-free features (AT+BRSF) and codecs (AT+BAC).
    features: u32,
    codecs: Vec<u8>,
    /// Service level connection is up: the car can be told about calls.
    slc: bool,
    events: bool,
    clip: bool,
    ccwa: bool,
    cmee: bool,
    /// Indicator values the car last heard, in `at::CAR_INDICATORS` order.
    sent: [u32; 7],
    /// Waiting for the car to confirm a codec (AT+BCS).
    bcs_wait: Option<oneshot::Sender<u8>>,
}

impl Car {
    fn negotiates(&self) -> bool {
        self.features & at::HF_CODEC_NEGOTIATION != 0
    }
    fn wideband(&self) -> bool {
        self.negotiates() && self.codecs.contains(&MSBC)
    }
}

/// Our hands-free link to the phone.
struct Phone {
    id: u64,
    addr: Address,
    tx: mpsc::UnboundedSender<String>,
    task: Option<AbortHandle>,
    /// The phone's audio-gateway features (+BRSF).
    features: u32,
    /// Indicator names in the phone's order, and their values.
    names: Vec<String>,
    ind: HashMap<String, u32>,
    slc: bool,
    /// Codecs we offered (AT+BAC) and the one the phone chose (+BCS).
    offered: Vec<u8>,
    codec: u8,
    caller: Option<String>,
    pending: Option<Pending>,
}

impl Phone {
    fn ind(&self, name: &str) -> u32 {
        self.ind.get(name).copied().unwrap_or(0)
    }

    /// Whether this phone's voice link should be joined to the car's now: always, unless a call
    /// only rings in. Then the link carries the phone's ring tone, and the car rings by itself.
    /// An iPhone's voice typing opens the link without reporting any call.
    fn voice_wanted(&self) -> bool {
        self.ind("call") == 1 || self.ind("callsetup") != 1
    }
}

/// The answer still owed to a command that timed out.
type Late = Option<oneshot::Receiver<Vec<String>>>;

/// A command sent to the phone, collecting its answer.
struct Pending {
    prefix: Option<String>,
    lines: Vec<String>,
    done: oneshot::Sender<Vec<String>>,
}

struct Audio {
    id: u64,
    codec: u8,
    /// When the voice started flowing both ways; None while waiting for the call to start.
    since: Option<Instant>,
    task: Option<AbortHandle>,
    stats: Arc<audio::Stats>,
}

fn codec_name(c: u8) -> &'static str {
    if c == MSBC { "mSBC (wideband)" } else { "CVSD (narrowband)" }
}

fn voice_setting(c: u8) -> u16 {
    if c == MSBC { sco::VOICE_TRANSPARENT } else { sco::VOICE_CVSD }
}

fn event(st: &mut State, msg: String) {
    info!("calls: {msg}");
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    st.events.push_back((now, msg));
    while st.events.len() > EVENTS_KEPT {
        st.events.pop_front();
    }
}

/// The values the car should see: the phone's, or "no service" without one.
fn car_values(st: &State) -> [u32; 7] {
    match st.phone.as_ref().filter(|p| p.slc) {
        Some(p) => at::CAR_INDICATORS.map(|n| p.ind(n)),
        None => [0; 7],
    }
}

/// Tell the car about indicators that changed since it last heard.
fn sync_car(st: &mut State) {
    let vals = car_values(st);
    let Some(c) = st.car.as_mut() else { return };
    if !c.slc || !c.events {
        return;
    }
    for i in 0..vals.len() {
        if vals[i] != c.sent[i] {
            let _ = c.tx.send(format!("+CIEV: {},{}", i + 1, vals[i]));
            c.sent[i] = vals[i];
        }
    }
}

fn stop_audio(st: &mut State) {
    if let Some(a) = st.audio.take()
        && let Some(t) = a.task
    {
        t.abort();
    }
}

/// Start collecting the answer to `cmd`.
fn ask(pending: &mut Option<Pending>, cmd: &str) -> oneshot::Receiver<Vec<String>> {
    let (tx, rx) = oneshot::channel();
    *pending = Some(Pending { prefix: at::response_prefix(cmd), lines: Vec::new(), done: tx });
    rx
}

/// A line from the phone: part of the answer to the pending command, or else unsolicited
/// (returned).
fn answer(pending: &mut Option<Pending>, line: String) -> Option<String> {
    if let Some(pend) = pending.as_mut() {
        if at::is_final(&line) {
            let mut pend = pending.take().expect("checked above");
            pend.lines.push(line);
            let _ = pend.done.send(pend.lines);
            return None;
        }
        if pend.prefix.as_deref().is_some_and(|pre| line.to_ascii_uppercase().starts_with(pre)) {
            pend.lines.push(line);
            return None;
        }
    }
    Some(line)
}

/// Send one command (`send` sets it pending and writes it) and wait for its answer.
///
/// The phone answers commands in turn, so a command that timed out still gets its result
/// later. It stays pending, and the next command waits for that late result (up to
/// REPLY_WAIT) before it is sent; otherwise the late OK or ERROR would be taken as the
/// next command's answer.
async fn request(
    slot: &tokio::sync::Mutex<Late>,
    send: impl FnOnce() -> Result<oneshot::Receiver<Vec<String>>>,
    cmd: &str,
    wait: Duration,
) -> Result<Vec<String>> {
    let mut late = slot.lock().await;
    if let Some(rx) = late.take()
        && tokio::time::timeout(REPLY_WAIT, rx).await.is_err()
    {
        warn!("the phone still hasn't answered an earlier command; sending {cmd} anyway");
    }
    let mut rx = send()?;
    match tokio::time::timeout(wait, &mut rx).await {
        Ok(Ok(lines)) => Ok(lines),
        Ok(Err(_)) => Err(anyhow!("the phone's link closed")),
        Err(_) => {
            *late = Some(rx);
            Err(anyhow!("the phone didn't answer {cmd}"))
        }
    }
}

fn describe(name: &str, old: u32, new: u32) -> Option<String> {
    Some(match (name, new) {
        ("call", 1) if old == 0 => "call active".into(),
        ("call", 0) if old == 1 => "call ended".into(),
        ("callsetup", 1) => "incoming call ringing".into(),
        ("callsetup", 2) => "dialling".into(),
        ("callsetup", 3) => "the other end is ringing".into(),
        ("callheld", 1 | 2) if old == 0 => "a call is on hold".into(),
        _ => return None,
    })
}

// ───────────────────────────── public ─────────────────────────────

/// Register the hands-free profiles and listen for voice links. A failure leaves music
/// working and shows in the web UI.
pub async fn start(app: Arc<App>) -> Result<()> {
    let relay = Arc::new(Relay {
        app: app.clone(),
        st: StdMutex::new(State::default()),
        phone_cmd: tokio::sync::Mutex::new(None),
        next_id: AtomicU64::new(1),
        ensuring: AtomicBool::new(false),
    });
    if RELAY.set(relay.clone()).is_err() {
        return Err(anyhow!("the call relay is already running"));
    }
    let r = relay.clone().start_inner().await;
    if let Err(e) = &r {
        relay.st.lock().unwrap().error = Some(format!("{e:#}"));
    }
    r
}

/// Called every few seconds from the background loop.
pub fn tick() {
    if let Some(r) = RELAY.get() {
        r.clone().ensure_links();
    }
}

/// The phone chosen for calls changed: let go of a link to any other phone.
pub fn phone_changed(phone: Option<Address>) {
    let Some(r) = RELAY.get() else { return };
    let mut st = r.st.lock().unwrap();
    st.phone_try = None;
    if st.phone.as_ref().is_some_and(|p| Some(p.addr) != phone)
        && let Some(p) = st.phone.take()
    {
        stop_audio(&mut st);
        event(&mut st, format!("phone {}: hands-free link released (no longer the phone for calls)", p.addr));
        sync_car(&mut st);
        if let Some(t) = p.task {
            t.abort();
        }
    }
    drop(st);
    if let Some(p) = phone {
        r.release_held(p, "now the phone for calls");
    }
    r.clone().ensure_links();
}

/// A call's voice is being relayed.
pub fn audio_active() -> bool {
    RELAY.get().is_some_and(|r| r.st.lock().unwrap().audio.is_some())
}

pub fn status() -> Value {
    let Some(r) = RELAY.get() else { return json!({ "enabled": false }) };
    let st = r.st.lock().unwrap();
    json!({
        "enabled": true,
        "error": st.error,
        "car": st.car.as_ref().map(|c| json!({
            "address": c.addr.to_string(),
            "ready": c.slc,
            "wideband": c.wideband(),
        })),
        "phone": st.phone.as_ref().map(|p| json!({
            "address": p.addr.to_string(),
            "ready": p.slc,
            "wideband": p.offered.contains(&MSBC),
            "service": p.ind("service"),
            "call": p.ind("call"),
            "callsetup": p.ind("callsetup"),
            "callheld": p.ind("callheld"),
            "signal": p.ind("signal"),
            "battery": p.ind("battchg"),
            "caller": p.caller,
        })),
        "audio": st.audio.as_ref().map(|a| json!({
            "codec": codec_name(a.codec),
            "flowing": a.since.is_some(),
            "seconds": a.since.map(|t| t.elapsed().as_secs()),
            "from_phone": a.stats.from_phone.load(Relaxed),
            "from_car": a.stats.from_car.load(Relaxed),
            "underruns": a.stats.underruns.load(Relaxed),
            "dropped": a.stats.dropped.load(Relaxed),
        })),
        "held": st.held.keys().map(|a| a.to_string()).collect::<Vec<_>>(),
        "events": st.events.iter().map(|(t, text)| json!({ "at": t, "text": text })).collect::<Vec<_>>(),
    })
}

// ───────────────────────────── links ─────────────────────────────

/// Cleans up when a link's task ends or is aborted.
struct LinkGuard {
    relay: Arc<Relay>,
    id: u64,
    car: bool,
}

impl Drop for LinkGuard {
    fn drop(&mut self) {
        self.relay.link_closed(self.car, self.id);
    }
}

struct AudioGuard {
    relay: Arc<Relay>,
    id: u64,
}

impl Drop for AudioGuard {
    fn drop(&mut self) {
        let mut st = self.relay.st.lock().unwrap();
        if st.audio.as_ref().is_some_and(|a| a.id == self.id) {
            st.audio = None;
            event(&mut st, "voice: stopped".into());
        }
    }
}

impl Relay {
    async fn start_inner(self: Arc<Self>) -> Result<()> {
        let hint = "PipeWire must not offer hands-free: its bluez5.roles should be [ a2dp_sink a2dp_source ] (docs/calls.md)";
        let hf = self
            .app
            .session
            .register_profile(Profile {
                uuid: HF_UUID,
                name: Some("Hands-Free".into()),
                version: Some(0x0108),
                features: Some(at::HF_SDP_FEATURES),
                require_authentication: Some(true),
                // Connected on purpose, and only while a car is there.
                auto_connect: Some(false),
                ..Default::default()
            })
            .await
            .with_context(|| format!("registering the hands-free unit profile; {hint}"))?;
        let ag = self
            .app
            .session
            .register_profile(Profile {
                uuid: AG_UUID,
                name: Some("Voice Gateway".into()),
                version: Some(0x0108),
                features: Some(at::AG_SDP_FEATURES),
                require_authentication: Some(true),
                auto_connect: Some(true),
                ..Default::default()
            })
            .await
            .with_context(|| format!("registering the audio gateway profile; {hint}"))?;
        for (handle, phone_side) in [(hf, true), (ag, false)] {
            let r = self.clone();
            tokio::spawn(async move {
                let mut handle = Box::pin(handle); // dropping it unregisters the profile
                while let Some(req) = handle.next().await {
                    r.clone().incoming(req, phone_side).await;
                }
            });
        }

        let phone_addr = self.app.phone.address().await?;
        let car_addr = self.app.speaker.address().await?;
        for (local, phone_side) in [(phone_addr, true), (car_addr, false)] {
            let listener = sco::Listener::bind(local).with_context(|| format!("listening for voice links on {local}; {hint}"))?;
            let r = self.clone();
            tokio::spawn(async move {
                loop {
                    match listener.accept().await {
                        Ok((sock, peer)) => r.clone().voice_incoming(sock, peer, phone_side),
                        Err(e) => {
                            warn!("calls: accepting a voice link: {e}");
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    }
                }
            });
        }
        info!("calls: ready; hands-free toward phones on {phone_addr}, phone toward the car on {car_addr}");
        Ok(())
    }

    /// BlueZ hands us a new hands-free link: keep it if it is the car, or the chosen phone while
    /// a car is connected.
    async fn incoming(self: Arc<Self>, req: ConnectRequest, phone_side: bool) {
        let dev = req.device();
        // Another phone's link is held, not refused: Android reports a refusal as a fault.
        let mut hold = None;
        let why_not = if phone_side {
            let chosen = self.app.persisted.lock().await.calls_phone.as_deref().and_then(|s| s.parse::<Address>().ok());
            let car_ready = self.st.lock().unwrap().car.as_ref().is_some_and(|c| c.slc);
            if chosen != Some(dev) {
                match self.may_hold(dev) {
                    Ok(()) => {
                        hold = Some("it isn't the phone chosen for calls");
                        None
                    }
                    Err(why) => {
                        info!("calls: refusing a hands-free link from {dev}: {why}");
                        req.reject(LinkRefused::Rejected);
                        return;
                    }
                }
            } else if !car_ready {
                Some("no car is connected, so calls stay on the phone")
            } else {
                None
            }
        } else if self.app.output().await != Some(dev) {
            Some("it isn't the output (car)")
        } else {
            None
        };
        if let Some(why) = why_not {
            info!("calls: refusing a hands-free link from {dev}: {why}");
            req.reject(LinkRefused::Rejected);
            return;
        }
        let stream = match req.accept() {
            Ok(s) => s,
            Err(e) => {
                warn!("calls: accepting the hands-free link from {dev}: {e}");
                return;
            }
        };
        // Profiles are registered for every adapter: check the link is on the right one.
        let want = if phone_side { self.app.phone.address().await } else { self.app.speaker.address().await }.ok();
        let local = stream.as_ref().local_addr().ok().map(|a| a.addr);
        if want.is_none() || local != want {
            info!("calls: dropping a hands-free link from {dev}: it came in on the wrong adapter");
            return;
        }
        match (phone_side, hold) {
            (true, Some(why)) => self.hold(stream, dev, why),
            (true, None) => self.run_phone(stream, dev),
            (false, _) => self.run_car(stream, dev),
        }
    }

    fn link_closed(&self, car: bool, id: u64) {
        let mut st = self.st.lock().unwrap();
        if car {
            if !st.car.as_ref().is_some_and(|c| c.id == id) {
                return;
            }
            let c = st.car.take().expect("checked above");
            event(&mut st, format!("car {}: hands-free link closed", c.addr));
            stop_audio(&mut st);
            // Without a car, calls go back to the handset: let go of the phone.
            if let Some(p) = st.phone.take() {
                event(&mut st, format!("phone {}: hands-free link released (no car)", p.addr));
                if let Some(t) = p.task {
                    t.abort();
                }
            }
        } else if st.phone.as_ref().is_some_and(|p| p.id == id) {
            let p = st.phone.take().expect("checked above");
            event(&mut st, format!("phone {}: hands-free link closed", p.addr));
            stop_audio(&mut st);
            sync_car(&mut st);
        }
    }

    /// Connect the links that should be up: the car's whenever it is connected, the phone's
    /// whenever the car is ready. Runs in the background, one at a time.
    fn ensure_links(self: Arc<Self>) {
        if self.ensuring.swap(true, Relaxed) {
            return;
        }
        tokio::spawn(async move {
            self.ensure_links_inner().await;
            self.ensuring.store(false, Relaxed);
        });
    }

    async fn ensure_links_inner(&self) {
        let now = Instant::now();
        let due = |t: Option<Instant>| t.is_none_or(|t| now >= t);
        let (has_car, car_ready, has_phone, car_due, phone_due) = {
            let st = self.st.lock().unwrap();
            (st.car.is_some(), st.car.as_ref().is_some_and(|c| c.slc), st.phone.is_some(), due(st.car_try), due(st.phone_try))
        };
        if !has_car
            && car_due
            && let Some(out) = self.app.output().await
            && let Ok(d) = self.app.speaker.device(out)
            && d.is_connected().await.unwrap_or(false)
        {
            self.st.lock().unwrap().car_try = Some(now + Duration::from_secs(30));
            info!("calls: connecting the car's hands-free link ({out})");
            match tokio::time::timeout(Duration::from_secs(15), d.connect_profile(&HF_UUID)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => info!("calls: car {out}: {e}"),
                Err(_) => info!("calls: car {out}: hands-free connect timed out"),
            }
        }
        let chosen = self.app.persisted.lock().await.calls_phone.as_deref().and_then(|s| s.parse::<Address>().ok());
        if car_ready
            && !has_phone
            && phone_due
            && let Some(ph) = chosen
            && let Ok(d) = self.app.phone.device(ph)
            && d.is_connected().await.unwrap_or(false)
        {
            self.st.lock().unwrap().phone_try = Some(now + Duration::from_secs(20));
            info!("calls: connecting the phone's hands-free link ({ph})");
            match tokio::time::timeout(Duration::from_secs(15), d.connect_profile(&AG_UUID)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => info!("calls: phone {ph}: {e}"),
                Err(_) => info!("calls: phone {ph}: hands-free connect timed out"),
            }
        }
    }

    // ───────────── the car (we are its audio gateway) ─────────────

    fn run_car(self: Arc<Self>, stream: RfStream, addr: Address) {
        let id = self.next_id.fetch_add(1, Relaxed);
        let (mut rd, mut wr) = stream.into_split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                tracing::debug!("car < {line}");
                if wr.write_all(format!("\r\n{line}\r\n").as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        {
            let mut st = self.st.lock().unwrap();
            if let Some(old) = st.car.take()
                && let Some(t) = old.task
            {
                t.abort();
            }
            st.car = Some(Car {
                id,
                addr,
                tx,
                task: None,
                features: 0,
                codecs: Vec::new(),
                slc: false,
                events: false,
                clip: false,
                ccwa: false,
                cmee: false,
                sent: [0; 7],
                bcs_wait: None,
            });
            st.error = None;
            event(&mut st, format!("car {addr}: hands-free link up"));
        }
        let me = self.clone();
        let task = tokio::spawn(async move {
            let _guard = LinkGuard { relay: me.clone(), id, car: true };
            let mut lines = at::LineReader::default();
            let mut buf = [0u8; 512];
            loop {
                let n = match rd.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                for line in lines.push(&buf[..n]) {
                    tracing::debug!("car > {line}");
                    let reply = me.car_command(id, &line).await;
                    let st = me.st.lock().unwrap();
                    if let Some(c) = st.car.as_ref().filter(|c| c.id == id) {
                        for l in reply {
                            let _ = c.tx.send(l);
                        }
                    }
                }
            }
        });
        if let Some(c) = self.st.lock().unwrap().car.as_mut().filter(|c| c.id == id) {
            c.task = Some(task.abort_handle());
        }
    }

    /// Answer one command from the car, locally or through the phone.
    async fn car_command(self: &Arc<Self>, id: u64, line: &str) -> Vec<String> {
        let up = line.to_ascii_uppercase();
        let ok = || vec!["OK".to_string()];
        let error = || vec!["ERROR".to_string()];

        // Answered from our own state.
        let (cmee, phone_ready, phone_features) = {
            let mut st = self.st.lock().unwrap();
            let vals = car_values(&st);
            let phone_ready = st.phone.as_ref().is_some_and(|p| p.slc);
            let phone_features = st.phone.as_ref().map_or(0, |p| p.features);
            let Some(c) = st.car.as_mut().filter(|c| c.id == id) else { return vec![] };
            if let Some(v) = up.strip_prefix("AT+BRSF=") {
                c.features = v.trim().parse().unwrap_or(0);
                return vec![format!("+BRSF: {}", at::AG_FEATURES), "OK".into()];
            }
            if let Some(v) = up.strip_prefix("AT+BAC=") {
                c.codecs = at::numbers(v).into_iter().map(|n| n as u8).collect();
                return ok();
            }
            match up.as_str() {
                "AT+CIND=?" => return vec![at::CAR_CIND.into(), "OK".into()],
                "AT+CIND?" => {
                    c.sent = vals;
                    return vec![format!("+CIND: {}", vals.map(|v| v.to_string()).join(",")), "OK".into()];
                }
                "AT+CHLD=?" => return vec!["+CHLD: (0,1,2,3)".into(), "OK".into()],
                _ => {}
            }
            if let Some(v) = up.strip_prefix("AT+CMER=") {
                c.events = at::cmer_enables_events(v);
                let first = !c.slc;
                c.slc = true;
                let (addr, wide) = (c.addr, c.wideband());
                if first {
                    st.phone_try = None;
                    let kind = if wide { "wideband" } else { "narrowband only" };
                    event(&mut st, format!("car {addr}: ready for calls ({kind})"));
                    self.clone().ensure_links();
                }
                return ok();
            }
            let flag = |v: &str| v.trim() == "1";
            if let Some(v) = up.strip_prefix("AT+CLIP=") {
                c.clip = flag(v);
                return ok();
            }
            if let Some(v) = up.strip_prefix("AT+CCWA=") {
                c.ccwa = flag(v);
                return ok();
            }
            if let Some(v) = up.strip_prefix("AT+CMEE=") {
                c.cmee = flag(v);
                return ok();
            }
            if let Some(v) = up.strip_prefix("AT+BCS=") {
                if let (Some(w), Ok(codec)) = (c.bcs_wait.take(), v.trim().parse::<u8>()) {
                    let _ = w.send(codec);
                }
                return ok();
            }
            if up.starts_with("AT+BIA=") || up.starts_with("AT+COPS=") {
                return ok();
            }
            (c.cmee, phone_ready, phone_features)
        };
        let unavailable = || if cmee { vec!["+CME ERROR: 30".to_string()] } else { error() };

        // Passed on to the phone.
        if up.starts_with("AT+VGS=") || up.starts_with("AT+VGM=") || up == "AT+BCC" || up.starts_with("AT+NREC=") {
            // The car only informs or asks: say OK now and pass it on in the background.
            let pass = phone_ready
                && (!up.starts_with("AT+NREC=") || phone_features & at::AG_EC_NR != 0)
                && (up != "AT+BCC" || phone_features & at::AG_CODEC_NEGOTIATION != 0);
            if pass {
                let me = self.clone();
                let cmd = line.to_string();
                tokio::spawn(async move {
                    let _ = me.phone_request(&cmd, REPLY_WAIT).await;
                });
            }
            return ok();
        }
        if up == "AT+CLCC" || up == "AT+CNUM" {
            return if phone_ready { self.forward(line, cmee).await } else { ok() };
        }
        if up == "AT+COPS?" {
            return if phone_ready { self.forward(line, cmee).await } else { vec!["+COPS: 0".into(), "OK".into()] };
        }
        let action = match up.as_str() {
            "ATA" => Some("the car answered".to_string()),
            "AT+CHUP" => Some("the car hung up".to_string()),
            "AT+BLDN" => Some("the car redialled".to_string()),
            u if u.starts_with("ATD") => Some(format!("the car dialled {}", line[3..].trim_end_matches(';'))),
            u if u.starts_with("AT+VTS=") || u.starts_with("AT+CHLD=") || u.starts_with("AT+BVRA=") || u.starts_with("AT+BTRH") => {
                None
            }
            _ => {
                tracing::debug!("calls: car sent {line}, which we don't support");
                return error();
            }
        };
        if !phone_ready {
            return unavailable();
        }
        if let Some(a) = action {
            event(&mut self.st.lock().unwrap(), a);
        }
        self.forward(line, cmee).await
    }

    /// Send a car command to the phone and return the phone's answer for the car.
    async fn forward(&self, cmd: &str, cmee: bool) -> Vec<String> {
        let up = cmd.to_ascii_uppercase();
        let slow = up.starts_with("ATD") || up.starts_with("AT+BLDN") || up.starts_with("AT+BVRA");
        let wait = if slow { Duration::from_secs(20) } else { REPLY_WAIT };
        match self.phone_request(cmd, wait).await {
            Ok(lines) => lines
                .into_iter()
                .map(|l| if !cmee && l.starts_with("+CME ERROR") { "ERROR".to_string() } else { l })
                .collect(),
            Err(e) => {
                warn!("calls: passing {cmd} to the phone: {e:#}");
                vec!["ERROR".into()]
            }
        }
    }

    // ───────────── the phone (we are its hands-free unit) ─────────────

    fn run_phone(self: Arc<Self>, stream: RfStream, addr: Address) {
        let id = self.next_id.fetch_add(1, Relaxed);
        let (mut rd, mut wr) = stream.into_split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                tracing::debug!("phone < {cmd}");
                if wr.write_all(format!("{cmd}\r").as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        {
            let mut st = self.st.lock().unwrap();
            if let Some(old) = st.phone.take()
                && let Some(t) = old.task
            {
                t.abort();
            }
            st.phone = Some(Phone {
                id,
                addr,
                tx,
                task: None,
                features: 0,
                names: Vec::new(),
                ind: HashMap::new(),
                slc: false,
                offered: Vec::new(),
                codec: CVSD,
                caller: None,
                pending: None,
            });
            event(&mut st, format!("phone {addr}: hands-free link up"));
        }
        let me = self.clone();
        let task = tokio::spawn(async move {
            let _guard = LinkGuard { relay: me.clone(), id, car: false };
            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<String>();
            let reader = {
                let me = me.clone();
                async move {
                    let mut lines = at::LineReader::default();
                    let mut buf = [0u8; 512];
                    loop {
                        let n = match rd.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        for line in lines.push(&buf[..n]) {
                            tracing::debug!("phone > {line}");
                            if let Some(unsolicited) = me.phone_line(id, line) {
                                let _ = ev_tx.send(unsolicited);
                            }
                        }
                    }
                }
            };
            let work = {
                let me = me.clone();
                async move {
                    if let Err(e) = me.phone_slc(id).await {
                        let msg = format!("phone {addr}: setting up the hands-free link failed: {e:#}");
                        let mut st = me.st.lock().unwrap();
                        st.error = Some(msg.clone());
                        event(&mut st, msg);
                        return;
                    }
                    while let Some(line) = ev_rx.recv().await {
                        me.phone_event(id, line).await;
                    }
                }
            };
            tokio::select! {
                _ = reader => {}
                _ = work => {}
            }
        });
        if let Some(p) = self.st.lock().unwrap().phone.as_mut().filter(|p| p.id == id) {
            p.task = Some(task.abort_handle());
        }
    }

    /// A line from the phone: the answer to the pending command, or else unsolicited (returned).
    fn phone_line(&self, id: u64, line: String) -> Option<String> {
        let mut st = self.st.lock().unwrap();
        let p = st.phone.as_mut().filter(|p| p.id == id)?;
        answer(&mut p.pending, line)
    }

    /// Send a command to the phone and wait for its answer (information lines, then the result).
    async fn phone_request(&self, cmd: &str, wait: Duration) -> Result<Vec<String>> {
        let send = || {
            let mut st = self.st.lock().unwrap();
            let p = st.phone.as_mut().ok_or_else(|| anyhow!("no phone"))?;
            let rx = ask(&mut p.pending, cmd);
            p.tx.send(cmd.to_string()).map_err(|_| anyhow!("the phone's link closed"))?;
            Ok(rx)
        };
        request(&self.phone_cmd, send, cmd, wait).await
    }

    /// The service level connection with the phone, as HFP 1.8 lays it out.
    async fn phone_slc(self: &Arc<Self>, id: u64) -> Result<()> {
        fn ok(lines: &[String], what: &str) -> Result<()> {
            match lines.last().map(String::as_str) {
                Some("OK") => Ok(()),
                _ => Err(anyhow!("{what}: {}", lines.join(" | "))),
            }
        }
        let l = self.phone_request(&format!("AT+BRSF={}", at::HF_FEATURES), REPLY_WAIT).await?;
        ok(&l, "AT+BRSF")?;
        let features: u32 = l.iter().find_map(|x| at::value(x, "+BRSF")).and_then(|v| v.parse().ok()).unwrap_or(0);

        // Offer mSBC only if the car takes it too: the voice is copied, not converted.
        // BAM_CALL_NARROWBAND=1 keeps to CVSD, to rule wideband out when a call has no sound.
        let narrow = std::env::var("BAM_CALL_NARROWBAND").is_ok_and(|v| v == "1");
        let car_wide = !narrow && self.st.lock().unwrap().car.as_ref().is_some_and(|c| c.slc && c.wideband());
        let offered = match (features & at::AG_CODEC_NEGOTIATION != 0, car_wide) {
            (false, _) => vec![],
            (true, true) => vec![CVSD, MSBC],
            (true, false) => vec![CVSD],
        };
        if !offered.is_empty() {
            let list = offered.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
            let l = self.phone_request(&format!("AT+BAC={list}"), REPLY_WAIT).await?;
            ok(&l, "AT+BAC")?;
        }
        let l = self.phone_request("AT+CIND=?", REPLY_WAIT).await?;
        ok(&l, "AT+CIND=?")?;
        let names = l.iter().find(|x| x.starts_with("+CIND:")).map(|x| at::indicator_names(x)).unwrap_or_default();
        let l = self.phone_request("AT+CIND?", REPLY_WAIT).await?;
        ok(&l, "AT+CIND?")?;
        let values = l.iter().find_map(|x| at::value(x, "+CIND")).map(at::numbers).unwrap_or_default();
        {
            let mut st = self.st.lock().unwrap();
            let p = st.phone.as_mut().filter(|p| p.id == id).ok_or_else(|| anyhow!("link closed"))?;
            p.features = features;
            p.offered = offered.clone();
            p.ind = names.iter().cloned().zip(values).collect();
            p.names = names;
        }
        let l = self.phone_request("AT+CMER=3,0,0,1", REPLY_WAIT).await?;
        ok(&l, "AT+CMER")?;
        if features & at::AG_3WAY != 0 {
            let _ = self.phone_request("AT+CHLD=?", REPLY_WAIT).await;
        }
        {
            let mut st = self.st.lock().unwrap();
            let p = st.phone.as_mut().filter(|p| p.id == id).ok_or_else(|| anyhow!("link closed"))?;
            p.slc = true;
            let addr = p.addr;
            let kind = if offered.contains(&MSBC) { "wideband" } else { "narrowband" };
            event(&mut st, format!("phone {addr}: ready; its calls go through the car ({kind})"));
            sync_car(&mut st);
        }
        // Caller id, call waiting, numeric errors, operator names. A phone that refuses one still works.
        for cmd in ["AT+CLIP=1", "AT+CCWA=1", "AT+CMEE=1", "AT+COPS=3,0"] {
            let _ = self.phone_request(cmd, REPLY_WAIT).await;
        }
        Ok(())
    }

    /// Something the phone reported on its own.
    async fn phone_event(self: &Arc<Self>, id: u64, line: String) {
        let to_car = |only_if: fn(&Car) -> bool| {
            let st = self.st.lock().unwrap();
            if let Some(c) = st.car.as_ref().filter(|c| c.slc && only_if(c)) {
                let _ = c.tx.send(line.clone());
            }
        };
        if let Some(v) = at::value(&line, "+CIEV") {
            let mut st = self.st.lock().unwrap();
            let Some(p) = st.phone.as_mut().filter(|p| p.id == id) else { return };
            let &[idx, val] = at::numbers(v).as_slice() else { return };
            let Some(name) = idx.checked_sub(1).and_then(|i| p.names.get(i as usize)).cloned() else { return };
            let old = p.ind.insert(name.clone(), val).unwrap_or(0);
            if name == "callsetup" && val == 0 {
                p.caller = None;
            }
            if let Some(msg) = describe(&name, old, val) {
                event(&mut st, msg);
            }
            sync_car(&mut st);
            return;
        }
        if line == "RING" {
            return to_car(|_| true);
        }
        if let Some(v) = at::value(&line, "+CLIP") {
            let number = v.split(',').next().unwrap_or("").trim_matches('"').to_string();
            {
                let mut st = self.st.lock().unwrap();
                if let Some(p) = st.phone.as_mut().filter(|p| p.id == id && p.caller.is_none()) {
                    p.caller = Some(number.clone());
                    let who = if number.is_empty() { "a withheld number".to_string() } else { number };
                    event(&mut st, format!("incoming call from {who}"));
                }
            }
            return to_car(|c| c.clip);
        }
        if line.starts_with("+CCWA") {
            return to_car(|c| c.ccwa);
        }
        if let Some(v) = at::value(&line, "+BCS") {
            return self.phone_codec(id, v.parse().unwrap_or(0)).await;
        }
        if ["+VGS", "+VGM", "+BVRA", "+BTRH"].iter().any(|p| line.starts_with(p)) {
            return to_car(|_| true);
        }
        tracing::debug!("calls: phone sent {line}, not passed on");
    }

    /// The phone picked a codec for the next voice link (+BCS): confirm it if the car takes it
    /// too, else offer again what both take.
    async fn phone_codec(&self, id: u64, codec: u8) {
        let offered = {
            let mut st = self.st.lock().unwrap();
            let Some(p) = st.phone.as_mut().filter(|p| p.id == id) else { return };
            if p.offered.contains(&codec) {
                p.codec = codec; // before confirming: the phone opens the voice link right after
            }
            p.offered.clone()
        };
        let cmd = if offered.contains(&codec) {
            format!("AT+BCS={codec}")
        } else {
            format!("AT+BAC={}", offered.iter().map(u8::to_string).collect::<Vec<_>>().join(","))
        };
        if let Err(e) = self.phone_request(&cmd, REPLY_WAIT).await {
            warn!("calls: {cmd}: {e:#}");
        }
    }

    // ───────────── voice ─────────────

    /// A voice link is coming in. Only the phone's are taken: the car's voice link is opened
    /// by us once the phone's is up.
    fn voice_incoming(self: Arc<Self>, sock: sco::Sco, peer: Address, phone_side: bool) {
        let id = self.next_id.fetch_add(1, Relaxed);
        let decision = {
            let mut st = self.st.lock().unwrap();
            let ready = st.car.as_ref().is_some_and(|c| c.slc);
            let codec = st.phone.as_ref().filter(|p| p.addr == peer && p.slc).map(|p| p.codec);
            match (phone_side, ready, codec) {
                (false, _, _) => Err("the car opened it; we open the car's voice link ourselves"),
                (true, _, None) => Err("not from the phone in use for calls"),
                (true, false, _) => Err("no car is ready"),
                (true, true, Some(_)) if st.audio.is_some() => Err("a call's voice is already relayed"),
                (true, true, Some(codec)) => {
                    let stats = Arc::new(audio::Stats::default());
                    st.audio = Some(Audio { id, codec, since: None, task: None, stats });
                    Ok(codec)
                }
            }
        };
        let codec = match decision {
            Ok(c) => c,
            Err(why) => {
                info!("calls: refusing a voice link from {peer}: {why}");
                if phone_side && self.release_held(peer, "it opened a voice link; the voice stays on the handset") {
                    self.st.lock().unwrap().held_away.insert(peer, Instant::now() + Duration::from_secs(90));
                }
                return; // dropping the socket refuses it
            }
        };
        if let Err(e) = sock.set_voice(voice_setting(codec)).and_then(|()| sock.authorize()) {
            warn!("calls: accepting the phone's voice link: {e}");
            let mut st = self.st.lock().unwrap();
            if st.audio.as_ref().is_some_and(|a| a.id == id) {
                st.audio = None;
            }
            return;
        }
        info!("calls: accepted the phone's voice link ({})", codec_name(codec));
        let me = self.clone();
        let task = tokio::spawn(async move { me.bridge(id, sock, codec).await });
        if let Some(a) = self.st.lock().unwrap().audio.as_mut().filter(|a| a.id == id) {
            a.task = Some(task.abort_handle());
        }
    }

    fn voice_wanted(&self) -> bool {
        self.st.lock().unwrap().phone.as_ref().is_some_and(Phone::voice_wanted)
    }

    async fn bridge(self: Arc<Self>, id: u64, phone: sco::Sco, codec: u8) {
        let _guard = AudioGuard { relay: self.clone(), id };
        if let Err(e) = phone.connected().await {
            event(&mut self.st.lock().unwrap(), format!("voice: the phone's link didn't come up: {e}"));
            return;
        }
        info!("calls: the phone's voice link is up (packet size limit {:?})", phone.mtu());
        // The phone's link is answered packet for packet from the start (silence for now): a
        // link left unanswered gets dropped. While a call only rings in, wait for the answer
        // (the link carries the phone's ring tone), then open the car's link.
        let wait_for_call = async {
            while !self.voice_wanted() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            self.open_car_voice(id, codec).await
        };
        let early = self.st.lock().unwrap().audio.as_ref().map(|a| a.stats.clone());
        let Some(early) = early else { return };
        let car = tokio::select! {
            car = wait_for_call => car,
            r = audio::idle(&phone, codec, &early) => {
                let why = r.err().unwrap_or_default();
                let msg = format!(
                    "voice: the phone's link ended before the car's was up ({why}); {} bytes from the phone (packets {} bytes), {} sent unprompted",
                    early.from_phone.load(Relaxed),
                    early.phone_packet.load(Relaxed),
                    early.sent_unprompted.load(Relaxed),
                );
                event(&mut self.st.lock().unwrap(), msg);
                return;
            }
        };
        let Some((car, stats)) = car else { return };
        {
            let mut st = self.st.lock().unwrap();
            if let Some(a) = st.audio.as_mut().filter(|a| a.id == id) {
                a.since = Some(Instant::now());
            }
            event(&mut st, format!("voice: relaying {}", codec_name(codec)));
        }
        let end = match audio::pump(&phone, &car, codec, &stats).await {
            Ok(()) => "ended".to_string(),
            Err(e) => e,
        };
        let s = &stats;
        event(
            &mut self.st.lock().unwrap(),
            format!(
                "voice: {end}; {} bytes from the phone, {} from the car (packets {} / {} bytes), {} underruns, {} bytes dropped, {} sent unprompted",
                s.from_phone.load(Relaxed),
                s.from_car.load(Relaxed),
                s.phone_packet.load(Relaxed),
                s.car_packet.load(Relaxed),
                s.underruns.load(Relaxed),
                s.dropped.load(Relaxed),
                s.sent_unprompted.load(Relaxed)
            ),
        );
    }

    /// Agree the codec with the car, then open its voice link.
    async fn open_car_voice(&self, id: u64, codec: u8) -> Option<(sco::Sco, Arc<audio::Stats>)> {
        let (car_addr, negotiates, stats) = {
            let st = self.st.lock().unwrap();
            let (Some(c), Some(a)) = (st.car.as_ref(), st.audio.as_ref().filter(|a| a.id == id)) else { return None };
            (c.addr, c.negotiates(), a.stats.clone())
        };
        if negotiates {
            let (tx, rx) = oneshot::channel();
            {
                let mut st = self.st.lock().unwrap();
                let c = st.car.as_mut()?;
                c.bcs_wait = Some(tx);
                let _ = c.tx.send(format!("+BCS: {codec}"));
            }
            match tokio::time::timeout(Duration::from_secs(3), rx).await {
                Ok(Ok(c)) if c == codec => info!("calls: the car confirmed codec {codec}"),
                Ok(Ok(c)) => warn!("calls: the car answered codec {c} instead of {codec}; trying anyway"),
                _ => warn!("calls: the car didn't confirm codec {codec}; trying anyway"),
            }
        }
        let local = match self.app.speaker.address().await {
            Ok(a) => a,
            Err(e) => {
                warn!("calls: output adapter: {e}");
                return None;
            }
        };
        let started = Instant::now();
        match sco::Sco::connect(local, car_addr, voice_setting(codec)).await {
            Ok(s) => {
                info!("calls: car voice link open in {} ms (packet size limit {:?})", started.elapsed().as_millis(), s.mtu());
                Some((s, stats))
            }
            Err(e) => {
                event(&mut self.st.lock().unwrap(), format!("voice: couldn't open the car's voice link: {e}"));
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A phone that answers each command in turn, after a delay.
    fn phone(answers: Vec<(u64, &'static str)>) -> (Arc<StdMutex<Option<Pending>>>, mpsc::UnboundedSender<String>) {
        let pending = Arc::new(StdMutex::new(None::<Pending>));
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let p = pending.clone();
        tokio::spawn(async move {
            for (ms, reply) in answers {
                if rx.recv().await.is_none() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(ms)).await;
                answer(&mut p.lock().unwrap(), reply.to_string());
            }
        });
        (pending, tx)
    }

    async fn send(slot: &tokio::sync::Mutex<Late>, pending: &StdMutex<Option<Pending>>, tx: &mpsc::UnboundedSender<String>, cmd: &str) -> Result<Vec<String>> {
        let go = || {
            let rx = ask(&mut pending.lock().unwrap(), cmd);
            tx.send(cmd.into()).unwrap();
            Ok(rx)
        };
        request(slot, go, cmd, Duration::from_millis(100)).await
    }

    #[tokio::test]
    async fn a_late_answer_is_not_taken_for_the_next_command() {
        // The phone answers the first command after the wait (ERROR), the second at once (OK).
        let (pending, tx) = phone(vec![(300, "ERROR"), (10, "OK")]);
        let slot = tokio::sync::Mutex::new(None);
        assert!(send(&slot, &pending, &tx, "AT+CHUP").await.is_err());
        assert_eq!(send(&slot, &pending, &tx, "AT+VGS=9").await.unwrap(), vec!["OK".to_string()]);
    }

    #[test]
    fn voice_waits_only_while_a_call_rings_in() {
        let wanted = |call, callsetup| {
            let ind = HashMap::from([("call".to_string(), call), ("callsetup".to_string(), callsetup)]);
            let (tx, _) = mpsc::unbounded_channel();
            Phone {
                id: 1,
                addr: Address::any(),
                tx,
                task: None,
                features: 0,
                names: Vec::new(),
                ind,
                slc: true,
                offered: Vec::new(),
                codec: MSBC,
                caller: None,
                pending: None,
            }
            .voice_wanted()
        };
        assert!(wanted(0, 0)); // voice typing: a voice link without a call
        assert!(!wanted(0, 1)); // ringing in
        assert!(wanted(0, 2) && wanted(0, 3)); // dialling, the other end ringing
        assert!(wanted(1, 0) && wanted(1, 1)); // in a call, and with a second one waiting
    }

    #[test]
    fn information_lines_and_unsolicited_lines() {
        let mut pending = None;
        let mut rx = ask(&mut pending, "AT+CLCC");
        assert_eq!(answer(&mut pending, "+CIEV: 2,1".into()), Some("+CIEV: 2,1".into()));
        assert_eq!(answer(&mut pending, "+CLCC: 1,0,0,0,0".into()), None);
        assert_eq!(answer(&mut pending, "OK".into()), None);
        assert_eq!(rx.try_recv().unwrap(), vec!["+CLCC: 1,0,0,0,0".to_string(), "OK".into()]);
        assert_eq!(answer(&mut pending, "RING".into()), Some("RING".into()));
    }
}
