//! Bluetooth Audio Mixer — web control for a two-adapter Bluetooth mixer.
//!
//! * Phone adapter: phones pair here and stream A2DP in.
//! * Speaker adapter: connects out to one Bluetooth speaker, or is found by a
//!   car stereo, which pairs with it the way it would with a phone.
//! * PipeWire mixes every phone stream into the speaker.
//!
//! This service replaces `bt-agent` (pairing agent) and `bt-speaker` (keepalive).

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{anyhow, Context, Result};
use axum::{
    extract::{Path, Request, State},
    http::{header, Method, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use bluer::{
    agent::{
        Agent, AgentHandle, AuthorizeService, ReqError, ReqResult, RequestAuthorization, RequestConfirmation, RequestPinCode,
    },
    Adapter, Address, DiscoveryFilter, DiscoveryTransport, Session, Uuid,
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::{process::Command, sync::Mutex, task::JoinHandle};
use tracing::{error, info, warn};

mod calls;
mod contacts;
mod cover;
mod forward;
mod pbap;
mod playing;
mod update;

const INDEX_HTML: &str = include_str!("../static/index.html");
const A2DP_SINK: Uuid = Uuid::from_u128(0x0000110b_0000_1000_8000_00805f9b34fb);
const A2DP_SOURCE: Uuid = Uuid::from_u128(0x0000110a_0000_1000_8000_00805f9b34fb);
const CSRF_HEADER: &str = "x-requested-with";

// ───────────────────────────── config ─────────────────────────────

struct Config {
    listen: SocketAddr,
    user: String,
    pass: String,
    /// Defaults from the env file; a choice saved from the web UI overrides them.
    phone_addr: Option<Address>,
    speaker_addr: Option<Address>,
    state_file: PathBuf,
    window_secs: u64,
    scan_secs: u64,
    /// PIN offered to car stereos that use legacy (pre-2.1) PIN pairing.
    car_pin: String,
}

impl Config {
    fn from_env() -> Result<Self> {
        fn var(k: &str) -> Option<String> {
            std::env::var(k).ok().filter(|v| !v.trim().is_empty())
        }
        fn addr(k: &str) -> Result<Option<Address>> {
            var(k).map(|v| v.parse().with_context(|| format!("{k} is not a MAC address"))).transpose()
        }
        Ok(Self {
            listen: var("BAM_LISTEN").unwrap_or_else(|| "0.0.0.0:8090".into()).parse().context("BAM_LISTEN")?,
            user: var("BAM_USER").unwrap_or_else(|| "admin".into()),
            pass: var("BAM_PASS").ok_or_else(|| anyhow!("BAM_PASS is required"))?,
            phone_addr: addr("BAM_PHONE_ADAPTER")?,
            speaker_addr: addr("BAM_SPEAKER_ADAPTER")?,
            state_file: var("BAM_STATE_FILE")
                .unwrap_or_else(|| "/var/lib/bluetooth-audio-mixer/state.json".into())
                .into(),
            window_secs: var("BAM_PAIR_WINDOW_SECS").and_then(|v| v.parse().ok()).unwrap_or(120),
            scan_secs: var("BAM_SCAN_SECS").and_then(|v| v.parse().ok()).unwrap_or(30),
            car_pin: valid_pin(&var("BAM_CAR_PIN").unwrap_or_else(|| "0000".into())).context("BAM_CAR_PIN")?,
        })
    }
}

/// A legacy pairing PIN: 1 to 16 letters or digits, as BlueZ accepts.
fn valid_pin(pin: &str) -> Result<String> {
    let pin = pin.trim();
    if pin.is_empty() || pin.len() > 16 || !pin.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(anyhow!("a PIN is 1 to 16 letters or digits"));
    }
    Ok(pin.to_string())
}

// ───────────────────────────── state ─────────────────────────────

#[derive(Default, Serialize, Deserialize, Clone)]
struct Persisted {
    /// MAC of the speaker the mixer should keep connected to.
    output: Option<String>,
    /// Discoverable name of the phone adapter. None leaves whatever bluetoothd has.
    #[serde(default)]
    name: Option<String>,
    /// Name of the output (speaker-side) adapter, as the speaker sees it.
    #[serde(default)]
    output_name: Option<String>,
    /// Adapters chosen in the web UI (MACs); override BAM_PHONE_ADAPTER / BAM_SPEAKER_ADAPTER.
    #[serde(default)]
    phone_adapter: Option<String>,
    #[serde(default)]
    speaker_adapter: Option<String>,
    /// MAC of the phone whose contacts and call history the car gets. None: the car gets none.
    #[serde(default)]
    contacts_phone: Option<String>,
    /// MAC of the phone whose calls go through the car. None: calls stay on the phones.
    #[serde(default)]
    calls_phone: Option<String>,
    /// Codec to use on the output link ("sbc", "aac", ...), chosen in the web UI. None lets
    /// PipeWire pick (usually the best quality the speaker offers).
    #[serde(default)]
    output_codec: Option<String>,
}

#[derive(Default)]
struct Runtime {
    window_until: Option<Instant>,
    window_task: Option<JoinHandle<()>>,
    scan_until: Option<Instant>,
    scan_task: Option<JoinHandle<()>>,
    /// Car pairing window: the output adapter is discoverable so a car stereo can find and pair with it.
    car_until: Option<Instant>,
    car_task: Option<JoinHandle<()>>,
    car_pin: String,
    /// Devices already paired on the output adapter when the car window opened.
    car_before: Vec<Address>,
    /// The device that asked to pair or connect during the car window.
    car_candidate: Option<Address>,
    /// Set while a manual speaker operation runs, so the keepalive stays out of the way.
    busy: bool,
    /// Set while we pair out to a speaker from the UI: the only time the output adapter
    /// accepts pairing outside the car window.
    pairing_out: bool,
    last_error: Option<String>,
    /// Keepalive backoff: consecutive reconnect failures and when to try next.
    reconnect_failures: u32,
    next_reconnect: Option<Instant>,
    /// Numeric-comparison code of the pairing in progress, so the UI can show it.
    passkey: Option<PairCode>,
    /// Devices disconnected from the UI: not reconnected until they connect again on their own
    /// or are connected (or chosen as output) from the UI.
    held: HashSet<Address>,
    /// Per-phone reconnect backoff: consecutive failures and when to try next.
    phone_backoff: HashMap<Address, (u32, Instant)>,
    /// A reconnect sweep is running (BlueZ pages one device at a time per adapter).
    sweeping_outputs: bool,
    sweeping_phones: bool,
    /// Last codec switch attempted on the output (device, codec, when), so a speaker that
    /// refuses a codec isn't asked again every few seconds.
    codec_tried: Option<(Address, String, Instant)>,
    /// Devices connected without their music link: since when, and when we last asked for it.
    no_music: HashMap<Address, (Instant, Option<Instant>)>,
    /// Connected phones whose stream was already set to full volume; later changes are the user's.
    full_volume: HashSet<Address>,
}

/// Write the settings so a power cut mid-save leaves either the old file or the new one, never
/// a truncated file: write a temporary file, flush it to disk, then rename it over the old one.
fn write_atomic(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    // Flush the rename too, so the new name is on disk.
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
    if let Ok(d) = std::fs::File::open(dir) {
        d.sync_all().ok();
    }
    Ok(())
}

/// The saved settings, or the defaults when there are none. A damaged or unreadable file is logged
/// and kept aside as state.json.bad, rather than silently replaced by defaults on the next save.
fn load_state(path: &std::path::Path) -> Persisted {
    let problem = match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(p) => return p,
            Err(e) => format!("are damaged ({e})"),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Persisted::default(),
        Err(e) => format!("could not be read ({e})"),
    };
    // state.json.bad, or .bad.1, .bad.2 ... so an earlier copy isn't replaced.
    let bad = (0..)
        .map(|n| {
            let mut b = path.as_os_str().to_owned();
            b.push(if n == 0 { ".bad".to_string() } else { format!(".bad.{n}") });
            PathBuf::from(b)
        })
        .find(|b| !b.exists())
        .expect("an unused name");
    match std::fs::rename(path, &bad) {
        Ok(()) => warn!("the saved settings {path:?} {problem}; starting with the defaults, the old file is kept as {bad:?}"),
        Err(re) => warn!("the saved settings {path:?} {problem}; starting with the defaults (could not keep a copy: {re})"),
    }
    Persisted::default()
}

fn is_open(until: Option<Instant>) -> bool {
    matches!(until, Some(t) if t > Instant::now())
}

struct PairCode {
    adapter: String,
    device: Address,
    code: u32,
    until: Instant,
}

struct App {
    cfg: Config,
    session: Session,
    phone: Adapter,
    speaker: Adapter,
    persisted: Mutex<Persisted>,
    rt: Mutex<Runtime>,
    started: Instant,
}

impl App {
    async fn save(&self) {
        // One save at a time, in order: they share the temporary file.
        static SAVING: Mutex<()> = Mutex::const_new(());
        let _one = SAVING.lock().await;
        let data = serde_json::to_vec_pretty(&*self.persisted.lock().await).unwrap();
        let path = self.cfg.state_file.clone();
        let r = match tokio::task::spawn_blocking(move || write_atomic(&path, &data)).await {
            Ok(r) => r,
            Err(e) => Err(std::io::Error::other(e)),
        };
        if let Err(e) = r {
            warn!("could not save state to {:?}: {e}", self.cfg.state_file);
        }
    }

    async fn output(&self) -> Option<Address> {
        self.persisted.lock().await.output.as_deref().and_then(|s| s.parse().ok())
    }

    async fn window_open(&self) -> bool {
        is_open(self.rt.lock().await.window_until)
    }

    async fn car_window_open(&self) -> bool {
        is_open(self.rt.lock().await.car_until)
    }

    // ── pairing window (phone side) ──

    async fn open_window(self: &Arc<Self>) -> Result<()> {
        self.phone.set_pairable(true).await?;
        self.phone.set_discoverable(true).await?;
        let until = Instant::now() + Duration::from_secs(self.cfg.window_secs);
        let mut rt = self.rt.lock().await;
        rt.window_until = Some(until);
        if let Some(t) = rt.window_task.take() {
            t.abort();
        }
        let app = self.clone();
        rt.window_task = Some(tokio::spawn(async move {
            tokio::time::sleep_until(until.into()).await;
            if let Err(e) = app.finish_window().await {
                warn!("closing pairing window: {e}");
            }
        }));
        info!("pairing window open for {}s", self.cfg.window_secs);
        Ok(())
    }

    async fn finish_window(&self) -> Result<()> {
        self.rt.lock().await.window_until = None;
        self.phone.set_discoverable(false).await?;
        info!("pairing window closed");
        Ok(())
    }

    async fn close_window(&self) -> Result<()> {
        let task = self.rt.lock().await.window_task.take();
        if let Some(t) = task {
            t.abort();
        }
        self.finish_window().await
    }

    // ── car window (output side): a car stereo searches for us, like it would for a phone ──

    async fn open_car_window(self: &Arc<Self>, pin: Option<String>) -> Result<()> {
        let pin = match pin {
            Some(p) => valid_pin(&p)?,
            None => self.cfg.car_pin.clone(),
        };
        self.stop_scan().await; // inquiry makes us harder to find
        let before = self.paired_on_speaker().await;
        self.speaker.set_pairable(true).await?;
        self.speaker.set_discoverable(true).await?;
        let until = Instant::now() + Duration::from_secs(self.cfg.window_secs);
        let mut rt = self.rt.lock().await;
        rt.car_until = Some(until);
        rt.car_pin = pin;
        rt.car_before = before;
        rt.car_candidate = None;
        if let Some(t) = rt.car_task.take() {
            t.abort();
        }
        let app = self.clone();
        rt.car_task = Some(tokio::spawn(async move {
            tokio::time::sleep_until(until.into()).await;
            if let Err(e) = app.finish_car_window().await {
                warn!("closing car pairing window: {e}");
            }
        }));
        info!("car pairing window open for {}s", self.cfg.window_secs);
        Ok(())
    }

    async fn finish_car_window(&self) -> Result<()> {
        {
            let mut rt = self.rt.lock().await;
            rt.car_until = None;
            rt.car_candidate = None;
        }
        self.speaker.set_discoverable(false).await?;
        info!("car pairing window closed");
        Ok(())
    }

    async fn close_car_window(&self) -> Result<()> {
        let task = self.rt.lock().await.car_task.take();
        if let Some(t) = task {
            t.abort();
        }
        self.finish_car_window().await
    }

    async fn paired_on_speaker(&self) -> Vec<Address> {
        let mut v = Vec::new();
        for a in self.speaker.device_addresses().await.unwrap_or_default() {
            if let Ok(d) = self.speaker.device(a) {
                if d.is_paired().await.unwrap_or(false) {
                    v.push(a);
                }
            }
        }
        v
    }

    /// The car that paired during the car window, if any: the device that asked to pair,
    /// or else any device that wasn't paired when the window opened.
    async fn car_paired(&self) -> Option<Address> {
        let (candidate, before) = {
            let rt = self.rt.lock().await;
            (rt.car_candidate, rt.car_before.clone())
        };
        let paired = self.paired_on_speaker().await;
        candidate.filter(|c| paired.contains(c)).or_else(|| paired.into_iter().find(|a| !before.contains(a)))
    }

    /// Make the car that just paired the output, as "Use as output" does for a speaker.
    async fn adopt_car(&self, addr: Address) -> Result<()> {
        let dev = self.speaker.device(addr)?;
        dev.set_trusted(true).await?;
        self.persisted.lock().await.output = Some(addr.to_string());
        self.save().await;
        self.reset_backoff().await;
        self.free_speaker_adapter(addr).await;
        self.close_car_window().await?;
        info!("car stereo {addr} paired; it is now the output");
        Ok(())
    }

    /// Disconnect everything on the speaker adapter except `keep`: only one output should hold it.
    async fn free_speaker_adapter(&self, keep: Address) {
        for other in self.speaker.device_addresses().await.unwrap_or_default() {
            if other == keep {
                continue;
            }
            if let Ok(o) = self.speaker.device(other) {
                if o.is_connected().await.unwrap_or(false) {
                    info!("disconnecting {other} to make room for new output {keep}");
                    let _ = o.disconnect().await;
                }
            }
        }
    }

    // ── speaker discovery ──

    async fn start_scan(self: &Arc<Self>) -> Result<()> {
        self.stop_scan().await;
        self.speaker
            .set_discovery_filter(DiscoveryFilter { transport: DiscoveryTransport::BrEdr, ..Default::default() })
            .await?;
        let stream = self.speaker.discover_devices().await?;
        let until = Instant::now() + Duration::from_secs(self.cfg.scan_secs);
        let app = self.clone();
        let task = tokio::spawn(async move {
            let mut stream = Box::pin(stream);
            let _ = tokio::time::timeout_at(until.into(), async { while stream.next().await.is_some() {} }).await;
            drop(stream); // dropping the stream ends discovery
            app.rt.lock().await.scan_until = None;
        });
        let mut rt = self.rt.lock().await;
        rt.scan_until = Some(until);
        rt.scan_task = Some(task);
        info!("speaker scan started for {}s", self.cfg.scan_secs);
        Ok(())
    }

    async fn stop_scan(&self) {
        let mut rt = self.rt.lock().await;
        if let Some(t) = rt.scan_task.take() {
            t.abort();
        }
        rt.scan_until = None;
    }

    // ── agent decisions ──

    fn adapter_by_name(&self, name: &str) -> Option<&Adapter> {
        [&self.phone, &self.speaker].into_iter().find(|a| a.name() == name)
    }

    async fn allow_pairing(&self, adapter: &str, device: Address, code: Option<u32>) -> ReqResult<()> {
        let ok = if adapter == self.speaker.name() {
            // Outgoing pairing we started from the UI, or a car pairing during the car window.
            let mut rt = self.rt.lock().await;
            let car = is_open(rt.car_until);
            if car {
                rt.car_candidate = Some(device);
            }
            rt.pairing_out || car
        } else if adapter == self.phone.name() {
            self.window_open().await
        } else {
            false
        };
        if ok {
            info!("pairing accepted: {device} on {adapter}");
            if let Some(code) = code {
                // Shown in the web UI for a minute so it can be compared with the one on the phone
                let until = Instant::now() + Duration::from_secs(60);
                self.rt.lock().await.passkey = Some(PairCode { adapter: adapter.to_string(), device, code, until });
            }
            Ok(())
        } else {
            warn!("pairing rejected (window closed): {device} on {adapter}");
            Err(ReqError::Rejected)
        }
    }

    /// Legacy PIN pairing, used by older car stereos: answer only during the car window.
    async fn pin_for(&self, adapter: &str, device: Address) -> ReqResult<String> {
        let mut rt = self.rt.lock().await;
        if adapter == self.speaker.name() && is_open(rt.car_until) {
            info!("PIN pairing with {device} on {adapter}");
            rt.car_candidate = Some(device);
            Ok(rt.car_pin.clone())
        } else {
            warn!("PIN pairing rejected: {device} on {adapter}");
            Err(ReqError::Rejected)
        }
    }

    async fn allow_service(&self, adapter: &str, device: Address, service: Uuid) -> ReqResult<()> {
        // The contacts copy is for the car only: phones must not read another phone's contacts.
        if service == contacts::PBAP_PSE && adapter != self.speaker.name() {
            warn!("contacts request rejected: {device} on {adapter} is not on the output adapter");
            return Err(ReqError::Rejected);
        }
        let trusted = match self.adapter_by_name(adapter).and_then(|a| a.device(device).ok()) {
            Some(d) => d.is_trusted().await.unwrap_or(false),
            None => false,
        };
        if trusted || (adapter == self.phone.name() && self.window_open().await) {
            Ok(())
        } else if adapter == self.speaker.name() && self.car_window_open().await {
            self.rt.lock().await.car_candidate = Some(device);
            Ok(())
        } else {
            warn!("service authorization rejected: {device} on {adapter}");
            Err(ReqError::Rejected)
        }
    }

    // ── speaker operations ──

    async fn speaker_op(&self, addr: Address, action: &str) -> Result<()> {
        // One at a time: they share the flags below, and the first to end would clear the other's.
        static OPERATING: Mutex<()> = Mutex::const_new(());
        let _one = OPERATING.lock().await;
        {
            let mut rt = self.rt.lock().await;
            rt.busy = true;
            rt.pairing_out = matches!(action, "pair" | "output");
        }
        let r = self.speaker_op_inner(addr, action).await;
        let mut rt = self.rt.lock().await;
        rt.busy = false;
        rt.pairing_out = false;
        rt.last_error = r.as_ref().err().map(|e| format!("{action} {addr}: {e:#}"));
        r
    }

    async fn speaker_op_inner(&self, addr: Address, action: &str) -> Result<()> {
        let dev = self.speaker.device(addr)?;
        let t = |s| Duration::from_secs(s);
        match action {
            "pair" => {
                self.stop_scan().await; // inquiry and paging fight each other
                tokio::time::timeout(t(40), dev.pair()).await.context("pairing timed out")??;
                dev.set_trusted(true).await?;
            }
            "connect" => {
                self.reset_backoff().await;
                self.rt.lock().await.held.remove(&addr);
                tokio::time::timeout(t(25), dev.connect()).await.context("connect timed out")??;
            }
            "disconnect" => {
                self.rt.lock().await.held.insert(addr);
                dev.disconnect().await?
            }
            "remove" => {
                if self.output().await == Some(addr) {
                    self.persisted.lock().await.output = None;
                    self.save().await;
                }
                self.speaker.remove_device(addr).await?;
            }
            "output" => {
                self.stop_scan().await;
                self.reset_backoff().await;
                self.rt.lock().await.held.remove(&addr);
                self.free_speaker_adapter(addr).await;
                if !dev.is_paired().await.unwrap_or(false) {
                    tokio::time::timeout(t(40), dev.pair()).await.context("pairing timed out")??;
                }
                dev.set_trusted(true).await?;
                self.persisted.lock().await.output = Some(addr.to_string());
                self.save().await;
                if !dev.is_connected().await.unwrap_or(false) {
                    tokio::time::timeout(t(25), dev.connect()).await.context("connect timed out")??;
                }
                tokio::time::sleep(t(2)).await;
                let _ = ensure_default_sink(addr).await;
            }
            other => return Err(anyhow!("unknown action {other}")),
        }
        Ok(())
    }

    /// Switch the output link to the codec chosen in the web UI, if the speaker offers it.
    /// `now` skips the retry guard (used right after the choice changes).
    /// A device can be connected with no music link: when the car's hands-free link comes up
    /// before WirePlumber has registered its A2DP endpoints (right after boot), or when
    /// WirePlumber restarts, BlueZ's A2DP link fails or drops and nobody asks again, so the device
    /// stays connected and silent. Ask for it, after a grace period and not too often.
    async fn ensure_music_link(&self, adapter: &Adapter, addr: Address, profile: Uuid, what: &str) {
        if calls::audio_active() {
            return; // don't disturb the links during a call
        }
        let now = Instant::now();
        {
            let mut rt = self.rt.lock().await;
            let (since, tried) = rt.no_music.entry(addr).or_insert((now, None));
            if !music_link_due(*since, *tried, now) {
                return;
            }
            *tried = Some(now);
        }
        let Ok(d) = adapter.device(addr) else { return };
        info!("{what} {addr} is connected without its music link; connecting it");
        match tokio::time::timeout(Duration::from_secs(15), d.connect_profile(&profile)).await {
            Ok(Ok(())) => info!("{what} {addr}: music link up"),
            Ok(Err(e)) => warn!("{what} {addr}: music link: {e}"),
            Err(_) => warn!("{what} {addr}: music link: timed out"),
        }
    }

    /// Connected phones that offer music but have no PipeWire device: their music link is down.
    async fn ensure_phone_music(&self) {
        let all = self.phone.device_addresses().await.unwrap_or_default();
        let mut phones = Vec::new();
        for &a in &all {
            let Ok(d) = self.phone.device(a) else { continue };
            if d.is_paired().await.unwrap_or(false)
                && d.is_connected().await.unwrap_or(false)
                && d.uuids().await.ok().flatten().is_some_and(|u| u.contains(&A2DP_SOURCE))
            {
                phones.push(a);
            }
        }
        let mixer = match pw_mixer().await {
            Ok(m) => m,
            Err(e) => return warn!("phone music links: {e:#}"),
        };
        let missing = missing_music(&phones, &mixer.bt_devices);
        // Start the grace period afresh next time for phones that have their link or left.
        self.rt.lock().await.no_music.retain(|a, _| missing.contains(a) || !all.contains(a));
        for a in missing {
            self.ensure_music_link(&self.phone, a, A2DP_SOURCE, "phone").await;
        }
        let due = {
            let mut rt = self.rt.lock().await;
            rt.full_volume.retain(|a| phones.contains(a));
            full_volume_due(&phones, &mixer.streams, &rt.full_volume)
        };
        for (a, id) in due {
            match run("wpctl", &["set-volume", &id.to_string(), "1.0"]).await {
                Ok(_) => {
                    info!("phone {a}: volume -> 100%");
                    self.rt.lock().await.full_volume.insert(a);
                }
                Err(e) => warn!("phone {a}: volume: {e:#}"),
            }
        }
    }

    async fn ensure_output_codec(&self, addr: Address, now: bool) -> Result<()> {
        let Some(want) = self.persisted.lock().await.output_codec.clone() else { return Ok(()) };
        if calls::audio_active() {
            return Ok(()); // don't disturb the car's link during a call; applied afterwards
        }
        let mixer = pw_mixer().await?;
        let Some(card) = mixer.cards.iter().find(|c| c.addr.as_deref() == Some(addr.to_string().as_str())) else {
            return Ok(());
        };
        if card.codec.as_deref() == Some(want.as_str()) {
            return Ok(());
        }
        let Some(opt) = card.codecs.iter().find(|c| c.codec == want) else {
            return Ok(()); // the speaker doesn't offer it; the UI says so
        };
        {
            let mut rt = self.rt.lock().await;
            if let Some((a, c, at)) = &rt.codec_tried
                && !now
                && *a == addr
                && *c == want
                && at.elapsed() < Duration::from_secs(60)
            {
                return Ok(());
            }
            rt.codec_tried = Some((addr, want.clone(), Instant::now()));
        }
        info!("output codec {} -> {} ({addr})", card.codec.as_deref().unwrap_or("?"), opt.label);
        run("wpctl", &["set-profile", &card.id.to_string(), &opt.index.to_string()]).await?;
        Ok(())
    }

    async fn reset_backoff(&self) {
        let mut rt = self.rt.lock().await;
        rt.reconnect_failures = 0;
        rt.next_reconnect = None;
    }

    async fn phone_op(&self, addr: Address, action: &str) -> Result<()> {
        let dev = self.phone.device(addr)?;
        match action {
            "disconnect" => {
                self.rt.lock().await.held.insert(addr);
                dev.disconnect().await?
            }
            "trust" => dev.set_trusted(true).await?,
            "remove" => {
                self.phone.remove_device(addr).await?;
                let mut p = self.persisted.lock().await;
                let me = Some(addr.to_string());
                let (contacts, calls) = (p.contacts_phone == me, p.calls_phone == me);
                if contacts {
                    p.contacts_phone = None;
                }
                if calls {
                    p.calls_phone = None;
                }
                drop(p);
                if contacts || calls {
                    self.save().await;
                }
                if contacts {
                    contacts::clear().await;
                }
                if calls {
                    calls::phone_changed(None);
                }
            }
            other => return Err(anyhow!("unknown action {other}")),
        }
        Ok(())
    }
}

// ───────────────────────────── background ─────────────────────────────

async fn background(app: Arc<App>, bluez: String) {
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    let mut n: u64 = 0;
    loop {
        tick.tick().await;
        n += 1;

        // bluetoothd forgot our pairing agent and our calls and phonebook profiles: register them again.
        if let Ok(conn) = playing::system_bus().await
            && forward::bluez_owner(&conn).await.is_ok_and(|now| now != bluez)
        {
            error!("bluetoothd restarted; exiting so systemd restarts us");
            std::process::exit(1);
        }
        // An adapter that vanished (unplugged, renumbered) leaves stale handles: restart cleanly.
        if app.phone.address().await.is_err() || app.speaker.address().await.is_err() {
            error!("a Bluetooth adapter disappeared; exiting so systemd restarts us");
            std::process::exit(1);
        }

        // Trust phones that paired during the window, so they reconnect on their own later.
        if app.window_open().await {
            if let Ok(addrs) = app.phone.device_addresses().await {
                for a in addrs {
                    if let Ok(d) = app.phone.device(a) {
                        if d.is_paired().await.unwrap_or(false) && !d.is_trusted().await.unwrap_or(true) {
                            info!("trusting newly paired phone {a}");
                            let _ = d.set_trusted(true).await;
                        }
                    }
                }
            }
        }

        contacts::tick(&app, false).await;
        calls::tick();

        // A car stereo that paired during the car window becomes the output.
        if app.car_window_open().await {
            if let Some(car) = app.car_paired().await {
                if let Err(e) = app.adopt_car(car).await {
                    warn!("adopting car stereo {car}: {e:#}");
                    app.rt.lock().await.last_error = Some(format!("car stereo {car}: {e:#}"));
                }
            }
        }

        // Phones, every 30 s: reach out to paired phones that aren't connected.
        if n.is_multiple_of(6) {
            let mut rt = app.rt.lock().await;
            if !rt.sweeping_phones {
                rt.sweeping_phones = true;
                tokio::spawn(sweep_phones(app.clone()));
            }
        }

        // Phones, every 10 s: a connected phone should have its music link.
        if n.is_multiple_of(2) && !app.window_open().await {
            app.ensure_phone_music().await;
        }

        // Outputs, every 10 s: keep one paired output connected; the first one that connects wins.
        if n.is_multiple_of(2) {
            let (busy, scanning, car_window, sweeping, wait) = {
                let rt = app.rt.lock().await;
                (rt.busy, rt.scan_until.is_some(), is_open(rt.car_until), rt.sweeping_outputs, is_open(rt.next_reconnect))
            };
            // While a car is pairing, paging outputs would make us harder to find.
            if busy || scanning || car_window || sweeping {
                continue;
            }
            match connected_output(&app).await {
                Some(addr) => {
                    if app.output().await != Some(addr) {
                        info!("output is now {addr}, the first paired output that connected");
                        app.persisted.lock().await.output = Some(addr.to_string());
                        app.save().await;
                        app.free_speaker_adapter(addr).await;
                    }
                    app.reset_backoff().await;
                    match ensure_default_sink(addr).await {
                        Ok(true) => _ = app.rt.lock().await.no_music.remove(&addr),
                        Ok(false) => app.ensure_music_link(&app.speaker, addr, A2DP_SINK, "output").await,
                        Err(e) => warn!("default sink: {e:#}"),
                    }
                    if let Err(e) = app.ensure_output_codec(addr, false).await {
                        warn!("output codec: {e:#}");
                    }
                }
                None if !wait => {
                    app.rt.lock().await.sweeping_outputs = true;
                    tokio::spawn(sweep_outputs(app.clone()));
                }
                None => {}
            }
        }
    }
}

/// Whether a device offers an A2DP sink (can play our mix). Unknown service lists count as yes.
async fn is_audio_sink(d: &bluer::Device) -> bool {
    d.uuids().await.ok().flatten().is_none_or(|u| u.contains(&A2DP_SINK))
}

/// The connected output: the chosen one if it is connected, else any connected paired output.
/// A held device that connected on its own is released.
async fn connected_output(app: &App) -> Option<Address> {
    let chosen = app.output().await;
    let mut found = None;
    for a in app.paired_on_speaker().await {
        let Ok(d) = app.speaker.device(a) else { continue };
        if !d.is_connected().await.unwrap_or(false) || !is_audio_sink(&d).await {
            continue;
        }
        app.rt.lock().await.held.remove(&a);
        if Some(a) == chosen {
            return Some(a);
        }
        found.get_or_insert(a);
    }
    found
}

/// Try each paired output in turn (the chosen one first) until one connects.
async fn sweep_outputs(app: Arc<App>) {
    let chosen = app.output().await;
    let held = app.rt.lock().await.held.clone();
    let mut tries = Vec::new();
    for a in app.paired_on_speaker().await {
        if held.contains(&a) {
            continue;
        }
        if let Ok(d) = app.speaker.device(a) {
            if is_audio_sink(&d).await {
                tries.push((Some(a) != chosen, a, d));
            }
        }
    }
    tries.sort_by_key(|t| (t.0, t.1));
    let mut errors = Vec::new();
    let mut connected = None;
    for (_, a, d) in tries {
        // A manual operation or scan started meanwhile: leave the adapter to it.
        if app.rt.lock().await.busy {
            break;
        }
        match tokio::time::timeout(Duration::from_secs(15), d.connect()).await {
            // Disconnected or unset in the UI while this was connecting.
            Ok(Ok(())) if app.rt.lock().await.held.contains(&a) => {
                info!("output {a} was unset or disconnected meanwhile; disconnecting it");
                let _ = d.disconnect().await;
            }
            Ok(Ok(())) => {
                connected = Some(a);
                break;
            }
            Ok(Err(e)) => errors.push(format!("{a}: {e}")),
            Err(_) => errors.push(format!("{a}: timed out")),
        }
    }
    let mut rt = app.rt.lock().await;
    rt.sweeping_outputs = false;
    match connected {
        Some(a) => {
            info!("connected output {a}");
            rt.reconnect_failures = 0;
            rt.next_reconnect = None;
        }
        None if !errors.is_empty() => {
            rt.reconnect_failures += 1;
            let secs = (10u64 << rt.reconnect_failures.min(4)).min(120);
            rt.next_reconnect = Some(Instant::now() + Duration::from_secs(secs));
            warn!("no paired output connected ({}); attempt {} — next try in {secs}s", errors.join("; "), rt.reconnect_failures);
        }
        None => {}
    }
}

/// Connect paired phones that aren't connected, one at a time, each with its own backoff
/// (30 s doubling to 10 min) so phones out of range aren't paged constantly.
async fn sweep_phones(app: Arc<App>) {
    for a in app.phone.device_addresses().await.unwrap_or_default() {
        let Ok(d) = app.phone.device(a) else { continue };
        if !d.is_paired().await.unwrap_or(false) {
            continue;
        }
        if d.is_connected().await.unwrap_or(false) {
            let mut rt = app.rt.lock().await;
            rt.held.remove(&a);
            rt.phone_backoff.remove(&a);
            continue;
        }
        {
            let rt = app.rt.lock().await;
            if rt.held.contains(&a) || rt.phone_backoff.get(&a).is_some_and(|b| Instant::now() < b.1) {
                continue;
            }
        }
        let ok = matches!(tokio::time::timeout(Duration::from_secs(10), d.connect()).await, Ok(Ok(())));
        let mut rt = app.rt.lock().await;
        if ok {
            info!("connected phone {a}");
            rt.phone_backoff.remove(&a);
        } else {
            let failures = rt.phone_backoff.get(&a).map_or(0, |b| b.0) + 1;
            let secs = (30u64 << failures.min(5)).min(600);
            rt.phone_backoff.insert(a, (failures, Instant::now() + Duration::from_secs(secs)));
            if failures == 1 {
                info!("phone {a} not reachable; will keep trying");
            }
        }
    }
    app.rt.lock().await.sweeping_phones = false;
}

async fn register_agent(session: &Session, app: &Arc<App>) -> Result<AgentHandle> {
    let (a1, a2, a3, a4) = (app.clone(), app.clone(), app.clone(), app.clone());
    let agent = Agent {
        request_default: true,
        request_confirmation: Some(Box::new(move |req: RequestConfirmation| {
            let app = a1.clone();
            Box::pin(async move { app.allow_pairing(&req.adapter, req.device, Some(req.passkey)).await })
        })),
        request_authorization: Some(Box::new(move |req: RequestAuthorization| {
            let app = a2.clone();
            Box::pin(async move { app.allow_pairing(&req.adapter, req.device, None).await })
        })),
        authorize_service: Some(Box::new(move |req: AuthorizeService| {
            let app = a3.clone();
            Box::pin(async move { app.allow_service(&req.adapter, req.device, req.service).await })
        })),
        request_pin_code: Some(Box::new(move |req: RequestPinCode| {
            let app = a4.clone();
            Box::pin(async move { app.pin_for(&req.adapter, req.device).await })
        })),
        ..Default::default()
    };
    Ok(session.register_agent(agent).await?)
}

// ───────────────────────────── PipeWire ─────────────────────────────

#[derive(Serialize, Clone)]
struct Node {
    id: u64,
    name: String,
    desc: String,
    class: String,
    codec: Option<String>,
    volume: Option<f64>,
    muted: bool,
    is_default: bool,
}

#[derive(Serialize, Default)]
struct Mixer {
    sinks: Vec<Node>,
    streams: Vec<Node>,
    /// Bluetooth devices that play our mix, with the codecs they offer.
    cards: Vec<Card>,
    /// Addresses (upper case) of every Bluetooth device PipeWire has, phones included. A device
    /// is there only while its music link is up.
    bt_devices: Vec<String>,
}

/// The phones that PipeWire has no device for.
fn missing_music(phones: &[Address], pw_devices: &[String]) -> Vec<Address> {
    phones.iter().copied().filter(|a| !pw_devices.contains(&a.to_string())).collect()
}

/// The phone streams to set to full volume: the first of each connection. Going by phone, not by
/// stream, because PipeWire makes a new stream each time a phone resumes playing.
fn full_volume_due(phones: &[Address], streams: &[Node], done: &HashSet<Address>) -> Vec<(Address, u64)> {
    phones
        .iter()
        .filter(|a| !done.contains(a))
        .filter_map(|&a| {
            let prefix = format!("bluez_input.{}", mac_key(a));
            Some((a, streams.iter().find(|n| n.name.starts_with(&prefix))?.id))
        })
        .collect()
}

/// A Bluetooth output as PipeWire sees it (a "card"), and the A2DP codecs it can switch between.
#[derive(Serialize, Clone)]
struct Card {
    id: u64,
    name: String,
    addr: Option<String>,
    /// Codec of the active profile, e.g. "sbc" or "aac".
    codec: Option<String>,
    codecs: Vec<CodecOpt>,
}

#[derive(Serialize, Clone)]
struct CodecOpt {
    /// PipeWire's codec name: "sbc", "sbc_xq", "aac", ...
    codec: String,
    /// As PipeWire shows it: "SBC", "SBC-XQ", "AAC", ...
    label: String,
    /// Profile index, for `wpctl set-profile`.
    index: u64,
    /// PipeWire's default pick: the profile named plain "a2dp-sink".
    best: bool,
}

/// The codec of an A2DP profile, from its description, e.g.
/// "High Fidelity Playback (A2DP Sink, codec AAC)" -> ("aac", "AAC").
/// PipeWire names the best codec's profile plain "a2dp-sink", so the name alone can't tell.
fn profile_codec(p: &Value) -> Option<(String, String)> {
    if !p["name"].as_str()?.starts_with("a2dp-sink") {
        return None;
    }
    let desc = p["description"].as_str()?;
    let label = desc.rsplit_once("codec ")?.1.trim_end_matches(')').trim();
    (!label.is_empty()).then(|| (label.to_lowercase().replace('-', "_"), label.to_owned()))
}

/// How long a command may take. A hung PipeWire must not stop the background loop.
const RUN_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });

async fn run(cmd: &str, args: &[&str]) -> Result<Vec<u8>> {
    run_for(RUN_LIMIT, cmd, args).await
}

async fn run_for(limit: Duration, cmd: &str, args: &[&str]) -> Result<Vec<u8>> {
    let out = tokio::time::timeout(limit, Command::new(cmd).args(args).kill_on_drop(true).output())
        .await
        .map_err(|_| anyhow!("{cmd} didn't finish within {} s", limit.as_secs()))?
        .with_context(|| format!("running {cmd}"))?;
    if !out.status.success() {
        return Err(anyhow!("{cmd} failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(out.stdout)
}

fn mac_key(addr: Address) -> String {
    addr.to_string().replace(':', "_")
}

async fn pw_mixer() -> Result<Mixer> {
    let dump: Value = serde_json::from_slice(&run("pw-dump", &[]).await?).context("parsing pw-dump")?;
    let objs = dump.as_array().cloned().unwrap_or_default();

    let mut default_sink = None;
    for o in &objs {
        if o["type"] == "PipeWire:Interface:Metadata" && o["props"]["metadata.name"] == "default" {
            for m in o["metadata"].as_array().into_iter().flatten() {
                if m["key"] == "default.audio.sink" {
                    let v = &m["value"];
                    let parsed: Value = match v.as_str() {
                        Some(s) => serde_json::from_str(s).unwrap_or(Value::Null),
                        None => v.clone(),
                    };
                    default_sink = parsed["name"].as_str().map(str::to_owned);
                }
            }
        }
    }

    let mut mixer = Mixer::default();
    for o in &objs {
        if o["type"] == "PipeWire:Interface:Device" {
            let props = &o["info"]["props"];
            if props["device.api"] != "bluez5" {
                continue;
            }
            if let Some(a) = props["api.bluez5.address"].as_str() {
                mixer.bt_devices.push(a.to_uppercase());
            }
            let params = &o["info"]["params"];
            let codecs: Vec<CodecOpt> = params["EnumProfile"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| {
                    let (codec, label) = profile_codec(p)?;
                    Some(CodecOpt { codec, label, index: p["index"].as_u64()?, best: p["name"] == "a2dp-sink" })
                })
                .collect();
            if codecs.is_empty() {
                continue; // a phone: it picks the codec itself
            }
            mixer.cards.push(Card {
                id: o["id"].as_u64().unwrap_or_default(),
                name: props["device.name"].as_str().unwrap_or_default().to_owned(),
                addr: props["api.bluez5.address"].as_str().map(str::to_uppercase),
                codec: params["Profile"].get(0).and_then(profile_codec).map(|(c, _)| c),
                codecs,
            });
            continue;
        }
        if o["type"] != "PipeWire:Interface:Node" {
            continue;
        }
        let props = &o["info"]["props"];
        let class = props["media.class"].as_str().unwrap_or_default().to_owned();
        let is_sink = class == "Audio/Sink";
        let is_stream = class.starts_with("Stream/Output/Audio");
        if !is_sink && !is_stream {
            continue;
        }
        let name = props["node.name"].as_str().unwrap_or_default().to_owned();
        let p = &o["info"]["params"]["Props"][0];
        let volume = p["channelVolumes"].as_array().filter(|v| !v.is_empty()).map(|v| {
            let avg = v.iter().filter_map(Value::as_f64).sum::<f64>() / v.len() as f64;
            (avg.cbrt() * 100.0).round() / 100.0 // PipeWire stores cubic volume; show it like wpctl
        });
        let node = Node {
            id: o["id"].as_u64().unwrap_or_default(),
            desc: props["node.description"]
                .as_str()
                .or(props["media.name"].as_str())
                .or(props["application.name"].as_str())
                .unwrap_or(&name)
                .to_owned(),
            is_default: default_sink.as_deref() == Some(name.as_str()),
            codec: props["api.bluez5.codec"].as_str().map(str::to_owned),
            muted: p["mute"].as_bool().unwrap_or(false),
            volume,
            class,
            name,
        };
        if is_sink { mixer.sinks.push(node) } else { mixer.streams.push(node) }
    }
    Ok(mixer)
}

/// Make the output's sink the default. Returns false if PipeWire has no sink for it.
async fn ensure_default_sink(addr: Address) -> Result<bool> {
    let prefix = format!("bluez_output.{}", mac_key(addr));
    let mixer = pw_mixer().await?;
    let Some(n) = mixer.sinks.iter().find(|n| n.name.starts_with(&prefix)) else { return Ok(false) };
    if !n.is_default {
        run("wpctl", &["set-default", &n.id.to_string()]).await?;
        info!("default sink -> {} ({})", n.desc, n.id);
    }
    Ok(true)
}

/// How long a connected output may go without a sink before we ask for its music link, and how
/// long to wait between asks. A sink normally appears within a second or two of connecting.
const MUSIC_GRACE: Duration = Duration::from_secs(8);
const MUSIC_RETRY: Duration = Duration::from_secs(30);

fn music_link_due(missing_since: Instant, last_try: Option<Instant>, now: Instant) -> bool {
    now.duration_since(missing_since) >= MUSIC_GRACE
        && last_try.is_none_or(|t| now.duration_since(t) >= MUSIC_RETRY)
}

// ───────────────────────────── phone codecs ─────────────────────────────

/// Phones choose the codec themselves, from the ones we offer, so the only lever is which codecs
/// WirePlumber registers with BlueZ. This drop-in limits them to SBC; without it the list in
/// 51-bt-mixer.conf applies (every codec but aptX HD).
/// It applies to the output link too: WirePlumber has one codec list for both sides.
fn phone_codecs_file() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?).join(".config"),
    };
    Ok(base.join("wireplumber/wireplumber.conf.d/52-bt-mixer-codecs.conf"))
}

const SBC_ONLY_CONF: &str = "\
# Written by bluetooth-audio-mixer (Phones > Codec: SBC only). Delete it to offer the codecs in 51-bt-mixer.conf.
# WirePlumber has one codec list, so this applies to the output link as well.
monitor.bluez.properties = {
  # Without \"override.\" WirePlumber would add these to the list in 51-bt-mixer.conf.
  override.bluez5.codecs = [ sbc sbc_xq ]
}
";

/// "sbc" when the SBC-only drop-in is in place, else "all".
async fn phone_codecs() -> &'static str {
    match phone_codecs_file() {
        Ok(f) if tokio::fs::try_exists(&f).await.unwrap_or(false) => "sbc",
        _ => "all",
    }
}

async fn set_phone_codecs(mode: &str) -> Result<()> {
    let file = phone_codecs_file()?;
    match mode {
        "sbc" => {
            if let Some(dir) = file.parent() {
                tokio::fs::create_dir_all(dir).await.with_context(|| format!("creating {dir:?}"))?;
            }
            tokio::fs::write(&file, SBC_ONLY_CONF).await.with_context(|| format!("writing {file:?}"))?;
        }
        "all" => match tokio::fs::remove_file(&file).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(anyhow!("removing {file:?}: {e}")),
        },
        other => return Err(anyhow!("unknown codec choice {other}")),
    }
    info!("phone codecs -> {mode}; restarting WirePlumber");
    // Drops Bluetooth audio for a few seconds; phones and the output reconnect on their own.
    run("systemctl", &["--user", "restart", "wireplumber"]).await?;
    Ok(())
}

/// Rewrite an SBC-only drop-in from an older version, which no longer limits the codecs.
async fn refresh_phone_codecs() -> Result<()> {
    let file = phone_codecs_file()?;
    match tokio::fs::read_to_string(&file).await {
        Ok(old) if old != SBC_ONLY_CONF => {
            let r = set_phone_codecs("sbc").await;
            if r.is_err() {
                // Not applied: put the old text back, so the next start tries again.
                let _ = tokio::fs::write(&file, old).await;
            }
            r
        }
        _ => Ok(()),
    }
}

// ───────────────────────────── system info ─────────────────────────────

/// Audio-related Bluetooth profiles, by 16-bit UUID.
fn profile_name(uuid: &str) -> Option<&'static str> {
    let short = uuid.strip_suffix("-0000-1000-8000-00805f9b34fb")?.strip_prefix("0000")?;
    Some(match short {
        "110a" => "A2DP source",
        "110b" => "A2DP sink",
        "110c" => "AVRCP target",
        "110e" => "AVRCP controller",
        "184e" => "LE Audio (ASCS)",
        "1850" => "LE Audio (PACS)",
        _ => return None,
    })
}

async fn read_trim(path: String) -> Option<String> {
    tokio::fs::read_to_string(path).await.ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Version from a `--version` line such as "Linked with libpipewire 1.6.2" or "bluetoothctl: 5.85".
async fn version_of(cmd: &str) -> Option<String> {
    let out = run(cmd, &["--version"]).await.ok()?;
    let text = String::from_utf8_lossy(&out);
    text.lines().rev().find(|l| !l.trim().is_empty())?.split_whitespace().last().map(str::to_owned)
}

/// Adapter hardware from sysfs: driver, USB id and product name.
async fn adapter_hardware(hci: &str) -> Value {
    let base = format!("/sys/class/bluetooth/{hci}/device");
    let driver = tokio::fs::read_link(format!("{base}/driver"))
        .await
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
    let vid = read_trim(format!("{base}/../idVendor")).await;
    let pid = read_trim(format!("{base}/../idProduct")).await;
    // Some adapters (notably Intel) have no USB product string; name the common ones.
    let known = match (vid.as_deref(), pid.as_deref()) {
        (Some("8087"), Some("0029")) => Some("Intel AX200"),
        (Some("8087"), Some("0026")) => Some("Intel AX201"),
        (Some("8087"), Some("0032")) => Some("Intel AX210/AX211"),
        (Some("8087"), Some("0033")) => Some("Intel AX211"),
        (Some("8087"), Some("0036")) => Some("Intel BE200"),
        _ => None,
    };
    let product = read_trim(format!("{base}/../product")).await.or(known.map(str::to_owned));
    json!({
        "product": product,
        "manufacturer": read_trim(format!("{base}/../manufacturer")).await,
        "usb_id": vid.zip(pid).map(|(v, p)| format!("{v}:{p}")),
        "driver": driver,
    })
}

async fn adapter_info(a: &Adapter, role: &str) -> Value {
    let mut profiles: Vec<&str> = a
        .uuids()
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
        .iter()
        .filter_map(|u| profile_name(&u.to_string()))
        .collect();
    profiles.sort_unstable();
    let (mut paired, mut connected) = (0, 0);
    for addr in a.device_addresses().await.unwrap_or_default() {
        if let Ok(d) = a.device(addr) {
            paired += d.is_paired().await.unwrap_or(false) as u32;
            connected += d.is_connected().await.unwrap_or(false) as u32;
        }
    }
    json!({
        "role": role,
        "hci": a.name(),
        "address": a.address().await.map(|x| x.to_string()).unwrap_or_default(),
        "alias": a.alias().await.unwrap_or_default(),
        "class": a.class().await.ok().map(|c| format!("0x{c:06x}")),
        "powered": a.is_powered().await.unwrap_or(false),
        "discoverable": a.is_discoverable().await.unwrap_or(false),
        "pairable": a.is_pairable().await.unwrap_or(false),
        "discovering": a.is_discovering().await.unwrap_or(false),
        "profiles": profiles,
        "paired": paired,
        "connected": connected,
        "hardware": adapter_hardware(a.name()).await,
    })
}

/// Every adapter bluetoothd knows, and which ones the mixer uses.
async fn api_adapters(State(app): State<Arc<App>>) -> ApiResult {
    let (phone, speaker) = (app.phone.name().to_string(), app.speaker.name().to_string());
    let mut list = Vec::new();
    for name in app.session.adapter_names().await? {
        if let Ok(a) = app.session.adapter(&name) {
            let role = if name == phone { "Phones" } else if name == speaker { "Output" } else { "Unused" };
            list.push(adapter_info(&a, role).await);
        }
    }
    let p = app.persisted.lock().await;
    Ok(Json(json!({
        "adapters": list,
        "phone": app.phone.address().await.map(|a| a.to_string()).unwrap_or_default(),
        "speaker": app.speaker.address().await.map(|a| a.to_string()).unwrap_or_default(),
        "saved": p.phone_adapter.is_some() || p.speaker_adapter.is_some(),
        "env": {
            "phone": app.cfg.phone_addr.map(|a| a.to_string()),
            "speaker": app.cfg.speaker_addr.map(|a| a.to_string()),
        },
    })))
}

#[derive(Deserialize)]
struct AdaptersBody {
    /// MACs; both null clears the saved choice and goes back to the env file.
    phone: Option<String>,
    speaker: Option<String>,
}
/// Save the adapter choice and restart: systemd brings the service back on the new adapters.
async fn api_adapters_set(State(app): State<Arc<App>>, Json(b): Json<AdaptersBody>) -> ApiResult {
    let (phone, speaker) = match (b.phone, b.speaker) {
        (None, None) => {
            if app.cfg.phone_addr.is_none() || app.cfg.speaker_addr.is_none() {
                return Err(anyhow!("the env file doesn't name both adapters, so there is nothing to go back to").into());
            }
            (None, None)
        }
        (Some(p), Some(s)) => {
            let (pa, sa) = (parse_addr(&p)?, parse_addr(&s)?);
            if pa == sa {
                return Err(anyhow!("choose two different adapters").into());
            }
            find_adapter(&app.session, pa).await.context("phone adapter")?;
            find_adapter(&app.session, sa).await.context("speaker adapter")?;
            (Some(pa.to_string()), Some(sa.to_string()))
        }
        _ => return Err(anyhow!("choose both adapters").into()),
    };
    {
        let mut p = app.persisted.lock().await;
        p.phone_adapter = phone;
        p.speaker_adapter = speaker;
    }
    app.save().await;
    info!("adapter choice changed; restarting");
    restart()
}

fn restart() -> ApiResult {
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(500)).await; // let the response go out first
        std::process::exit(0); // Restart=always brings us back
    });
    Ok(Json(json!({ "ok": true, "restarting": true })))
}

async fn api_update_check() -> ApiResult {
    update::check().await?;
    ok()
}

/// Install the newest release found and restart into it.
async fn api_update() -> ApiResult {
    update::install().await?;
    restart()
}

async fn api_system(State(app): State<Arc<App>>) -> ApiResult {
    let os = read_trim("/etc/os-release".into()).await.and_then(|t| {
        t.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=")).map(|v| v.trim_matches('"').to_string())
    });
    let uptime = read_trim("/proc/uptime".into())
        .await
        .and_then(|t| t.split_whitespace().next()?.parse::<f64>().ok())
        .map(|s| s as u64);
    let (bluez, pipewire, wireplumber) = tokio::join!(version_of("bluetoothctl"), version_of("pipewire"), version_of("wireplumber"));
    Ok(Json(json!({
        "app": { "version": env!("CARGO_PKG_VERSION"), "uptime": app.started.elapsed().as_secs() },
        "host": {
            "hostname": read_trim("/proc/sys/kernel/hostname".into()).await,
            "os": os,
            "kernel": read_trim("/proc/sys/kernel/osrelease".into()).await,
            "uptime": uptime,
        },
        "software": { "bluez": bluez, "pipewire": pipewire, "wireplumber": wireplumber },
        "adapters": [adapter_info(&app.phone, "Phones").await, adapter_info(&app.speaker, "Output").await],
    })))
}

// ───────────────────────────── HTTP ─────────────────────────────

struct ApiError(anyhow::Error);
impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (StatusCode::BAD_REQUEST, Json(json!({ "error": format!("{:#}", self.0) }))).into_response()
    }
}
type ApiResult<T = Json<Value>> = std::result::Result<T, ApiError>;

fn ok() -> ApiResult {
    Ok(Json(json!({ "ok": true })))
}

fn parse_addr(s: &str) -> Result<Address> {
    s.parse().map_err(|_| anyhow!("bad address {s}"))
}

#[derive(Serialize)]
struct Dev {
    addr: String,
    name: Option<String>,
    alias: String,
    paired: bool,
    trusted: bool,
    connected: bool,
    rssi: Option<i16>,
    audio: bool,
    is_output: bool,
    /// What the phone is playing, from AVRCP. Phones only.
    #[serde(skip_serializing_if = "Option::is_none")]
    playing: Option<playing::Track>,
}

async fn list_devices(adapter: &Adapter, output: Option<Address>) -> Vec<Dev> {
    let mut v = Vec::new();
    for a in adapter.device_addresses().await.unwrap_or_default() {
        let Ok(d) = adapter.device(a) else { continue };
        let class = d.class().await.ok().flatten().unwrap_or(0);
        let has_sink = d.uuids().await.ok().flatten().map(|u| u.contains(&A2DP_SINK)).unwrap_or(false);
        v.push(Dev {
            addr: a.to_string(),
            name: d.name().await.ok().flatten(),
            alias: d.alias().await.unwrap_or_default(),
            paired: d.is_paired().await.unwrap_or(false),
            trusted: d.is_trusted().await.unwrap_or(false),
            connected: d.is_connected().await.unwrap_or(false),
            rssi: d.rssi().await.ok().flatten(),
            audio: (class >> 8) & 0x1f == 0x04 || has_sink,
            is_output: output == Some(a),
            playing: None,
        });
    }
    v
}

async fn adapter_json(a: &Adapter) -> Value {
    json!({
        "hci": a.name(),
        "address": a.address().await.map(|x| x.to_string()).unwrap_or_default(),
        "alias": a.alias().await.unwrap_or_default(),
        "powered": a.is_powered().await.unwrap_or(false),
        "discoverable": a.is_discoverable().await.unwrap_or(false),
    })
}

fn remaining(t: Option<Instant>) -> u64 {
    t.map(|t| t.saturating_duration_since(Instant::now()).as_secs()).unwrap_or(0)
}

async fn api_state(State(app): State<Arc<App>>) -> ApiResult {
    let output = app.output().await;
    let (window, car, car_pin, scan, busy, last_error, failures, retry_in, code) = {
        let mut rt = app.rt.lock().await;
        if matches!(&rt.passkey, Some(c) if c.until <= Instant::now()) {
            rt.passkey = None;
        }
        let code = rt.passkey.as_ref().map(|c| (c.adapter.clone(), c.device, c.code, remaining(Some(c.until))));
        let car = remaining(rt.car_until);
        (
            remaining(rt.window_until),
            car,
            (car > 0).then(|| rt.car_pin.clone()),
            remaining(rt.scan_until),
            rt.busy,
            rt.last_error.clone(),
            rt.reconnect_failures,
            remaining(rt.next_reconnect),
            code,
        )
    };
    let pairing = match code {
        Some((adapter, device, code, left)) => {
            let name = match app.adapter_by_name(&adapter).and_then(|a| a.device(device).ok()) {
                Some(d) => d.alias().await.ok(),
                None => None,
            };
            let side = if adapter == app.speaker.name() { "output" } else { "phone" };
            Some(json!({ "device": device.to_string(), "name": name, "side": side, "code": format!("{code:06}"), "remaining": left }))
        }
        None => None,
    };

    let mut playing = playing::now_playing(app.phone.name()).await;
    let phones: Vec<Dev> = list_devices(&app.phone, None)
        .await
        .into_iter()
        .filter(|d| d.paired)
        .map(|mut d| {
            d.playing = d.addr.parse().ok().and_then(|a| playing.remove(&a)).filter(|t| !t.title.is_empty());
            d
        })
        .collect();
    let mut speakers: Vec<Dev> = list_devices(&app.speaker, output)
        .await
        .into_iter()
        .filter(|d| d.paired || d.is_output || (scan > 0 && d.name.is_some()) || (d.audio && d.name.is_some()))
        .collect();
    speakers.sort_by_key(|d| (!d.is_output, !d.paired, !d.audio, -(d.rssi.unwrap_or(-127) as i32)));

    let (mixer, mixer_error) = match pw_mixer().await {
        Ok(m) => (m, None),
        Err(e) => (Mixer::default(), Some(format!("{e:#}"))),
    };

    Ok(Json(json!({
        "phone_adapter": adapter_json(&app.phone).await,
        "speaker_adapter": adapter_json(&app.speaker).await,
        "pair_window_remaining": window,
        "car_window_remaining": car,
        "car_pin": car_pin,
        "car_pin_default": app.cfg.car_pin,
        "scan_remaining": scan,
        "busy": busy,
        "last_error": last_error,
        "output": output.map(|a| a.to_string()),
        "reconnect_failures": failures,
        "reconnect_in": retry_in,
        "pairing": pairing,
        "phones": phones,
        "contacts": json!({ "phone": app.persisted.lock().await.contacts_phone, "status": contacts::status() }),
        "calls": json!({ "phone": app.persisted.lock().await.calls_phone, "relay": calls::status() }),
        "speakers": speakers,
        "forwarded": forward::status(),
        "mixer": mixer,
        "mixer_error": mixer_error,
        "update": update::status(),
        "output_codec": app.persisted.lock().await.output_codec,
        "phone_codecs": phone_codecs().await,
    })))
}

async fn api_window_open(State(app): State<Arc<App>>) -> ApiResult {
    app.open_window().await?;
    ok()
}
async fn api_window_close(State(app): State<Arc<App>>) -> ApiResult {
    app.close_window().await?;
    ok()
}
#[derive(Deserialize, Default)]
struct CarWindowBody {
    /// PIN for cars that use legacy PIN pairing; defaults to BAM_CAR_PIN.
    #[serde(default)]
    pin: Option<String>,
}
/// Open the car pairing window. The JSON body is optional.
async fn api_car_window_open(State(app): State<Arc<App>>, body: axum::body::Bytes) -> ApiResult {
    let b: CarWindowBody = if body.iter().all(u8::is_ascii_whitespace) {
        CarWindowBody::default()
    } else {
        serde_json::from_slice(&body).context("bad JSON body")?
    };
    app.open_car_window(b.pin.filter(|p| !p.trim().is_empty())).await?;
    ok()
}
async fn api_car_window_close(State(app): State<Arc<App>>) -> ApiResult {
    app.close_car_window().await?;
    ok()
}
async fn api_scan(State(app): State<Arc<App>>) -> ApiResult {
    if app.car_window_open().await {
        app.close_car_window().await?; // can't look for speakers and be found by a car at once
    }
    app.start_scan().await?;
    ok()
}
async fn api_scan_stop(State(app): State<Arc<App>>) -> ApiResult {
    app.stop_scan().await;
    ok()
}
#[derive(Deserialize)]
struct NameBody {
    name: String,
    /// "phone" (default) or "output".
    #[serde(default)]
    adapter: Option<String>,
}
/// Set an adapter's Bluetooth name: the phone side's is what phones see when they scan,
/// the output side's is what the speaker sees. An empty name resets it to the host's name.
async fn api_name(State(app): State<Arc<App>>, Json(b): Json<NameBody>) -> ApiResult {
    let output = match b.adapter.as_deref() {
        None | Some("phone") => false,
        Some("output") => true,
        Some(other) => return Err(anyhow!("unknown adapter {other}").into()),
    };
    let name = b.name.trim().to_string();
    if name.len() > 248 {
        return Err(anyhow!("name is too long (max 248 bytes)").into());
    }
    if name.chars().any(|c| c.is_control()) {
        return Err(anyhow!("name contains control characters").into());
    }
    let adapter = if output { &app.speaker } else { &app.phone };
    adapter.set_alias(name.clone()).await?;
    let saved = (!name.is_empty()).then_some(name);
    let mut p = app.persisted.lock().await;
    if output { p.output_name = saved } else { p.name = saved }
    drop(p);
    app.save().await;
    ok()
}
/// Unset the output. It is disconnected and held too, or the keepalive would choose it again.
async fn api_output_clear(State(app): State<Arc<App>>) -> ApiResult {
    let mut result = Ok(());
    if let Some(addr) = app.output().await {
        // Before the check: a reconnect that ends after it sees this and disconnects.
        app.rt.lock().await.held.insert(addr);
        if let Ok(d) = app.speaker.device(addr)
            && d.is_connected().await.unwrap_or(false)
        {
            result = app.speaker_op(addr, "disconnect").await;
        }
        // Again: a keepalive tick that saw it still connected may have released it.
        app.rt.lock().await.held.insert(addr);
    }
    // Even if that failed. Not before it: the keepalive would choose the connected speaker again.
    app.persisted.lock().await.output = None;
    app.save().await;
    result?;
    ok()
}
#[derive(Deserialize)]
struct OutputCodecBody {
    /// "sbc", "aac", ... or null to let PipeWire pick.
    codec: Option<String>,
}
async fn api_output_codec(State(app): State<Arc<App>>, Json(b): Json<OutputCodecBody>) -> ApiResult {
    let codec = b.codec.map(|c| c.trim().to_lowercase()).filter(|c| !c.is_empty());
    if let Some(c) = &codec
        && (c.len() > 32 || !c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_'))
    {
        return Err(anyhow!("bad codec name").into());
    }
    let auto = codec.is_none();
    app.persisted.lock().await.output_codec = codec;
    app.save().await;
    if let Some(addr) = app.output().await {
        if calls::audio_active() {
            // Applied by the keepalive once the call ends.
        } else if !auto {
            app.ensure_output_codec(addr, true).await?;
        } else {
            // Auto: go back to PipeWire's pick now, rather than keep the last forced codec.
            let mixer = pw_mixer().await?;
            if let Some(card) = mixer.cards.iter().find(|c| c.addr.as_deref() == Some(addr.to_string().as_str()))
                && let Some(best) = card.codecs.iter().find(|c| c.best)
                && card.codec.as_deref() != Some(best.codec.as_str())
            {
                info!("output codec -> auto ({}) ({addr})", best.label);
                run("wpctl", &["set-profile", &card.id.to_string(), &best.index.to_string()]).await?;
            }
        }
    }
    ok()
}
#[derive(Deserialize)]
struct PhoneCodecsBody {
    /// "all" or "sbc".
    mode: String,
}
async fn api_phone_codecs(Json(b): Json<PhoneCodecsBody>) -> ApiResult {
    set_phone_codecs(&b.mode).await?;
    ok()
}
async fn api_speaker(State(app): State<Arc<App>>, Path((addr, action)): Path<(String, String)>) -> ApiResult {
    app.speaker_op(parse_addr(&addr)?, &action).await?;
    ok()
}
#[derive(Deserialize)]
struct ContactsBody {
    /// A paired phone's MAC, or null for none.
    phone: Option<String>,
}

/// A phone chosen in the UI, which must be paired; None or "" for no phone.
async fn paired_phone(app: &App, phone: Option<&str>) -> Result<Option<Address>> {
    let Some(s) = phone.filter(|s| !s.is_empty()) else { return Ok(None) };
    let a = parse_addr(s)?;
    let paired = match app.phone.device(a) {
        Ok(d) => d.is_paired().await.unwrap_or(false),
        Err(_) => false,
    };
    if !paired {
        return Err(anyhow!("{a} is not a paired phone"));
    }
    Ok(Some(a))
}

/// Choose the phone whose contacts and call history the car gets.
async fn api_contacts(State(app): State<Arc<App>>, Json(b): Json<ContactsBody>) -> ApiResult {
    let phone = paired_phone(&app, b.phone.as_deref()).await?;
    let chosen = phone.map(|a| a.to_string());
    let before = std::mem::replace(&mut app.persisted.lock().await.contacts_phone, chosen.clone());
    app.save().await;
    // The car must not keep getting the previous phone's contacts until the new one is copied.
    if chosen.is_none() || chosen != before {
        contacts::clear().await;
    }
    contacts::tick(&app, true).await;
    ok()
}

async fn api_calls(State(app): State<Arc<App>>) -> ApiResult {
    Ok(Json(json!({ "phone": app.persisted.lock().await.calls_phone, "relay": calls::status() })))
}

#[derive(Deserialize)]
struct CallsBody {
    /// A paired phone's MAC, or null for none.
    phone: Option<String>,
}

/// Choose the phone whose calls go through the car.
async fn api_calls_set(State(app): State<Arc<App>>, Json(b): Json<CallsBody>) -> ApiResult {
    let phone = paired_phone(&app, b.phone.as_deref()).await?;
    app.persisted.lock().await.calls_phone = phone.map(|a| a.to_string());
    app.save().await;
    calls::phone_changed(phone);
    ok()
}

async fn api_media(State(app): State<Arc<App>>, Path(cmd): Path<String>) -> ApiResult {
    let sent = forward::press(&app, &cmd).await?;
    info!("web UI pressed {cmd}: {sent}");
    Ok(Json(json!({ "ok": true, "sent": sent })))
}

async fn api_contacts_sync(State(app): State<Arc<App>>) -> ApiResult {
    contacts::tick(&app, true).await;
    ok()
}

async fn api_phone(State(app): State<Arc<App>>, Path((addr, action)): Path<(String, String)>) -> ApiResult {
    app.phone_op(parse_addr(&addr)?, &action).await?;
    ok()
}

#[derive(Deserialize)]
struct VolumeBody {
    volume: f64,
}
async fn api_volume(Path(id): Path<u64>, Json(b): Json<VolumeBody>) -> ApiResult {
    let v = b.volume.clamp(0.0, 1.0);
    run("wpctl", &["set-volume", &id.to_string(), &format!("{v:.2}")]).await?;
    ok()
}
async fn api_mute(Path(id): Path<u64>) -> ApiResult {
    run("wpctl", &["set-mute", &id.to_string(), "toggle"]).await?;
    ok()
}
async fn api_default(Path(id): Path<u64>) -> ApiResult {
    run("wpctl", &["set-default", &id.to_string()]).await?;
    ok()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn auth(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let expected = format!("{}:{}", app.cfg.user, app.cfg.pass);
    let authed = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .and_then(|b| B64.decode(b.trim()).ok())
        .map(|b| ct_eq(&b, expected.as_bytes()))
        .unwrap_or(false);
    if !authed {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Basic realm=\"Bluetooth Audio Mixer\", charset=\"UTF-8\"")],
            "authentication required",
        )
            .into_response();
    }
    // Block cross-site form posts: browsers can't add a custom header without a CORS preflight.
    if req.method() != Method::GET && req.headers().get(CSRF_HEADER).is_none() {
        return (StatusCode::FORBIDDEN, "missing X-Requested-With").into_response();
    }
    next.run(req).await
}

/// Finish every request even if the browser goes away. axum drops the handler then, which would
/// skip its cleanup: `busy` and `pairing_out` stay set, or a contacts copy isn't deleted.
async fn run_to_end(req: Request, next: Next) -> Response {
    match tokio::spawn(next.run(req)).await {
        Ok(r) => r,
        Err(e) => {
            error!("request failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn find_adapter(session: &Session, addr: Address) -> Result<Adapter> {
    for name in session.adapter_names().await? {
        let a = session.adapter(&name)?;
        if a.address().await? == addr {
            return Ok(a);
        }
    }
    Err(anyhow!("no Bluetooth adapter with address {addr}"))
}

/// The adapter saved from the web UI if it is present, else the one from the env file.
async fn pick_adapter(session: &Session, role: &str, saved: Option<&str>, env: Option<Address>, env_key: &str) -> Result<Adapter> {
    if let Some(addr) = saved.and_then(|s| s.parse::<Address>().ok()) {
        match find_adapter(session, addr).await {
            Ok(a) => return Ok(a),
            Err(e) => warn!("saved {role} adapter: {e:#}; falling back to {env_key}"),
        }
    }
    let addr = env.ok_or_else(|| anyhow!("no {role} adapter: set {env_key} or choose one in the web UI"))?;
    find_adapter(session, addr).await.with_context(|| format!("{role} adapter ({env_key})"))
}

#[tokio::main]
async fn main() -> Result<()> {
    // The updater asks a downloaded program this before installing it.
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // journald adds timestamps. BAM_DEBUG=1 also logs every AT command of the call relay.
    let debug = std::env::var("BAM_DEBUG").is_ok_and(|v| v == "1");
    let level = if debug { tracing::Level::DEBUG } else { tracing::Level::INFO };
    tracing_subscriber::fmt().with_target(false).with_ansi(false).without_time().with_max_level(level).init();
    // obexd (contacts) is on the session bus. A user service has its address; a system unit
    // running as the audio user may not.
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        let uid = std::fs::metadata("/proc/self").map(|m| std::os::unix::fs::MetadataExt::uid(&m)).unwrap_or(1000);
        let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{uid}"));
        // SAFETY: at startup; nothing else reads the environment concurrently.
        unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={dir}/bus")) };
    }
    let cfg = Config::from_env()?;
    if let Err(e) = refresh_phone_codecs().await {
        warn!("updating the SBC-only codec setting: {e:#}");
    }

    let session = Session::new().await.context("connecting to bluetoothd")?;
    // Before anything is registered with it.
    let bluez = forward::bluez_owner(&playing::system_bus().await?).await?;
    let persisted = load_state(&cfg.state_file);

    let phone = pick_adapter(&session, "phone", persisted.phone_adapter.as_deref(), cfg.phone_addr, "BAM_PHONE_ADAPTER").await?;
    let speaker =
        pick_adapter(&session, "speaker", persisted.speaker_adapter.as_deref(), cfg.speaker_addr, "BAM_SPEAKER_ADAPTER").await?;
    if phone.name() == speaker.name() {
        return Err(anyhow!("the phone and speaker adapters must be different (both are {})", phone.name()));
    }
    info!("phone adapter {}, speaker adapter {}", phone.name(), speaker.name());

    for a in [&phone, &speaker] {
        a.set_powered(true).await.ok();
        a.set_discoverable(false).await.ok(); // the pairing window turns it on when asked
    }
    phone.set_pairable(true).await.ok();
    if let Some(name) = &persisted.name {
        phone.set_alias(name.clone()).await.ok();
    }
    if let Some(name) = &persisted.output_name {
        speaker.set_alias(name.clone()).await.ok();
    }

    let listen = cfg.listen;
    let app = Arc::new(App { cfg, session: session.clone(), phone, speaker, persisted: Mutex::new(persisted), rt: Mutex::new(Runtime::default()), started: Instant::now() });
    let _agent = register_agent(&session, &app).await.context("registering pairing agent")?;
    tokio::spawn(background(app.clone(), bluez));
    // Show the car or speaker what the phones are playing.
    forward::start(app.clone());
    update::start();
    // The car reads the contacts copy from us. A failure leaves everything else working.
    if let Err(e) = pbap::start(app.clone()).await {
        error!("contacts for the car not served: {e:#}");
    }
    if let Err(e) = cover::start(app.clone()) {
        warn!("cover art for the car not served: {e:#}");
    }
    if std::env::var("BAM_CALL_RELAY").is_ok_and(|v| v == "1" || v == "true") {
        // A failure here leaves music working and shows in the web UI.
        if let Err(e) = calls::start(app.clone()).await {
            error!("call relay not started: {e:#}");
        }
    }

    let api = Router::new()
        .route("/", get(|| async { Html(INDEX_HTML) }))
        .route("/api/state", get(api_state))
        .route("/api/pair-window", post(api_window_open))
        .route("/api/pair-window/close", post(api_window_close))
        .route("/api/car-window", post(api_car_window_open))
        .route("/api/car-window/close", post(api_car_window_close))
        .route("/api/scan", post(api_scan))
        .route("/api/scan/stop", post(api_scan_stop))
        .route("/api/name", post(api_name))
        .route("/api/system", get(api_system))
        .route("/api/update", post(api_update))
        .route("/api/update/check", post(api_update_check))
        .route("/api/calls", get(api_calls).post(api_calls_set))
        .route("/api/adapters", get(api_adapters).post(api_adapters_set))
        .route("/api/output/clear", post(api_output_clear))
        .route("/api/output/codec", post(api_output_codec))
        .route("/api/phone-codecs", post(api_phone_codecs))
        .route("/api/speaker/{addr}/{action}", post(api_speaker))
        .route("/api/phone/{addr}/{action}", post(api_phone))
        .route("/api/contacts", post(api_contacts))
        .route("/api/contacts/sync", post(api_contacts_sync))
        .route("/api/media/{cmd}", post(api_media))
        .route("/api/node/{id}/volume", post(api_volume))
        .route("/api/node/{id}/mute", post(api_mute))
        .route("/api/node/{id}/default", post(api_default))
        .layer(middleware::from_fn(run_to_end))
        .layer(middleware::from_fn_with_state(app.clone(), auth))
        .with_state(app);

    let listener = tokio::net::TcpListener::bind(listen).await.with_context(|| format!("binding {listen}"))?;
    info!("listening on http://{listen}");
    axum::serve(listener, api).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bam-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("state.json")
    }

    #[test]
    fn save_replaces_the_file_whole() {
        let path = scratch("save");
        std::fs::write(&path, b"{\"output\":\"old\"}").unwrap();
        // A reader of the old file (or the disk after a power cut) must never see it half
        // written: the new settings go in a new file that is renamed over the old one.
        let mut old = std::fs::File::open(&path).unwrap();
        write_atomic(&path, b"{\"output\":\"new\"}").unwrap();
        let mut seen = String::new();
        std::io::Read::read_to_string(&mut old, &mut seen).unwrap();
        assert_eq!(seen, "{\"output\":\"old\"}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"output\":\"new\"}");
        assert!(!path.with_extension("json.tmp").exists());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn requests_finish_when_the_client_leaves() {
        use tokio::{io::AsyncWriteExt, sync::mpsc};
        let (tx, mut rx) = mpsc::unbounded_channel();
        let handler = move || async move {
            tx.send("started").unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
            tx.send("finished").unwrap();
        };
        let api = Router::new().route("/", post(handler)).layer(middleware::from_fn(run_to_end));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, api).await });
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client.write_all(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n").await.unwrap();
        assert_eq!(rx.recv().await, Some("started"));
        drop(client);
        let end = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap();
        assert_eq!(end, Some("finished"));
    }

    #[tokio::test]
    async fn hung_commands_are_given_up() {
        let start = Instant::now();
        let e = run("sleep", &["30"]).await.unwrap_err();
        assert!(e.to_string().contains("didn't finish"), "{e}");
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(run("echo", &["hi"]).await.unwrap(), b"hi\n");
    }

    #[test]
    fn damaged_settings_are_kept_aside() {
        let path = scratch("damaged");
        std::fs::write(&path, b"{\"output\":\"AA:BB").unwrap();
        assert!(load_state(&path).output.is_none());
        assert!(!path.exists(), "the damaged file must not be left for the next save to overwrite");
        assert_eq!(std::fs::read(path.with_extension("json.bad")).unwrap(), b"{\"output\":\"AA:BB");

        std::fs::write(&path, b"{\"output\":\"AA:BB:CC:DD:EE:FF\"}").unwrap();
        assert_eq!(load_state(&path).output.as_deref(), Some("AA:BB:CC:DD:EE:FF"));
        assert!(load_state(&path.with_file_name("missing.json")).output.is_none());

        // A second damaged file is kept beside the first, not over it.
        std::fs::write(&path, b"not json").unwrap();
        assert!(load_state(&path).output.is_none());
        assert_eq!(std::fs::read(path.with_extension("json.bad")).unwrap(), b"{\"output\":\"AA:BB");
        assert_eq!(std::fs::read(path.with_extension("json.bad.1")).unwrap(), b"not json");

        // So is one that can't be read (a folder in its place fails to read, even for root).
        std::fs::create_dir(&path).unwrap();
        assert!(load_state(&path).output.is_none());
        assert!(!path.exists() && path.with_extension("json.bad.2").is_dir());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn phones_without_music() {
        let a: Address = "B0:5A:44:DA:6F:F0".parse().unwrap();
        let b: Address = "80:B9:89:64:DE:2A".parse().unwrap();
        // PipeWire has a device only for phones whose music link is up.
        let pw = vec!["80:B9:89:64:DE:2A".to_string(), "4C:FC:AA:98:9D:F4".to_string()];
        assert_eq!(missing_music(&[a, b], &pw), vec![a]);
        assert_eq!(missing_music(&[b], &pw), Vec::<Address>::new());
    }

    #[test]
    fn full_volume_once_per_connection() {
        let a: Address = "B0:5A:44:DA:6F:F0".parse().unwrap();
        let b: Address = "80:B9:89:64:DE:2A".parse().unwrap();
        let node = |id, name: &str| Node {
            id,
            name: name.into(),
            desc: String::new(),
            class: "Stream/Output/Audio".into(),
            codec: None,
            volume: Some(0.4),
            muted: false,
            is_default: false,
        };
        let streams = [node(7, "some-player"), node(8, "bluez_input.B0_5A_44_DA_6F_F0.2")];
        // b isn't streaming yet, so it stays due for later.
        assert_eq!(full_volume_due(&[a, b], &streams, &HashSet::new()), vec![(a, 8)]);
        // A new stream on the same connection keeps the volume the user chose.
        let streams = [node(9, "bluez_input.B0_5A_44_DA_6F_F0.2")];
        assert_eq!(full_volume_due(&[a, b], &streams, &HashSet::from([a])), vec![]);
    }

    #[test]
    fn music_link_retry_timing() {
        let t0 = Instant::now();
        let s = Duration::from_secs;
        // A sink that is just slow to appear gets a grace period.
        assert!(!music_link_due(t0, None, t0));
        assert!(!music_link_due(t0, None, t0 + s(7)));
        assert!(music_link_due(t0, None, t0 + s(8)));
        // After a try, wait before asking again.
        assert!(!music_link_due(t0, Some(t0 + s(8)), t0 + s(20)));
        assert!(music_link_due(t0, Some(t0 + s(8)), t0 + s(38)));
    }

    #[test]
    fn codec_from_profile() {
        let p = json!({ "index": 1, "name": "a2dp-sink", "description": "High Fidelity Playback (A2DP Sink, codec AAC)" });
        assert_eq!(profile_codec(&p), Some(("aac".into(), "AAC".into())));
        let p = json!({ "index": 2, "name": "a2dp-sink-sbc_xq", "description": "High Fidelity Playback (A2DP Sink, codec SBC-XQ)" });
        assert_eq!(profile_codec(&p), Some(("sbc_xq".into(), "SBC-XQ".into())));
        let p = json!({ "index": 0, "name": "off", "description": "Off" });
        assert_eq!(profile_codec(&p), None);
        let p = json!({ "index": 3, "name": "audio-gateway", "description": "Audio Gateway (A2DP Source & HSP/HFP AG)" });
        assert_eq!(profile_codec(&p), None);
    }
}
