//! Call audio. Phones use the mixer as a hands-free kit (HFP). While a call is up, the
//! caller hears whatever mic is the default source, so this picks it:
//!
//! * `auto` (default): the output speaker's own mic when it has one (the speaker is switched
//!   to its headset profile for the call, then back to A2DP), else the PC's internal mic.
//! * `pc`: always the PC's mic.
//! * a PipeWire node name: that mic.
//!
//! PipeWire creates a phone's call nodes only while the call audio (SCO) is up, so a node
//! with a phone's address and a headset profile means "call in progress". Seen on an iPhone:
//! `bluez_input.<mac>.0` (Stream/Output/Audio, the caller) and `bluez_output.<mac>.1`
//! (Stream/Input/Audio, the mic), profile `headset-audio-gateway`, codec `lc3_a127`,
//! media.role `Communication`. Music is profile `a2dp-source`.

use super::*;

/// Call codecs, as a fallback signal. iPhones use `lc3_a127` for calls.
const SCO_CODECS: &[&str] = &["cvsd", "msbc", "lc3_swb", "lc3-swb", "lc3_a127"];
const HFP_HF: Uuid = Uuid::from_u128(0x0000111e_0000_1000_8000_00805f9b34fb);
const HSP_HS: Uuid = Uuid::from_u128(0x00001108_0000_1000_8000_00805f9b34fb);

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mic {
    Speaker,
    Pc,
    Chosen,
    None,
}

#[derive(Clone)]
pub struct Call {
    pub phone: Address,
    pub mic: Mic,
    /// node.name of the mic in use.
    pub mic_node: Option<String>,
    /// The output speaker was switched to its headset profile for this call.
    pub switched: Option<Address>,
}

pub struct Snapshot(Vec<Value>);

impl Snapshot {
    pub async fn take() -> Result<Self> {
        let v: Value = serde_json::from_slice(&run("pw-dump", &[]).await?).context("parsing pw-dump")?;
        Ok(Self(v.as_array().cloned().unwrap_or_default()))
    }

    fn of_type<'a>(&'a self, t: &'a str) -> impl Iterator<Item = &'a Value> + 'a {
        self.0.iter().filter(move |o| o["type"] == format!("PipeWire:Interface:{t}"))
    }

    pub fn default(&self, key: &str) -> Option<String> {
        self.of_type("Metadata").filter(|o| o["props"]["metadata.name"] == "default").find_map(|o| {
            o["metadata"].as_array()?.iter().find(|m| m["key"] == key).and_then(|m| {
                let v = &m["value"];
                let parsed: Value = match v.as_str() {
                    Some(s) => serde_json::from_str(s).ok()?,
                    None => v.clone(),
                };
                parsed["name"].as_str().map(str::to_owned)
            })
        })
    }

    /// Microphones: (id, node.name, description, is_bluetooth), best first.
    pub fn sources(&self) -> Vec<(u64, String, String, bool)> {
        let mut v: Vec<(i64, u64, String, String, bool)> = self
            .of_type("Node")
            .filter_map(|o| {
                let p = &o["info"]["props"];
                if p["media.class"] != "Audio/Source" {
                    return None;
                }
                let name = p["node.name"].as_str()?.to_owned();
                let desc = p["node.description"].as_str().unwrap_or(&name).to_owned();
                let prio = p["priority.session"].as_i64().unwrap_or(0);
                Some((prio, o["id"].as_u64()?, name.clone(), desc, name.starts_with("bluez_")))
            })
            .collect();
        v.sort_by_key(|s| -s.0);
        v.into_iter().map(|(_, id, n, d, bt)| (id, n, d, bt)).collect()
    }

    fn source_id(&self, name: &str) -> Option<u64> {
        self.sources().into_iter().find(|s| s.1 == name).map(|s| s.0)
    }

    /// The PC's own mic: the best source that isn't Bluetooth.
    pub fn pc_mic(&self) -> Option<(u64, String)> {
        self.sources().into_iter().find(|s| !s.3).map(|s| (s.0, s.1))
    }

    fn speaker_mic(&self, spk: Address) -> Option<(u64, String)> {
        self.sources().into_iter().find(|s| s.3 && s.1.contains(&mac_key(spk))).map(|s| (s.0, s.1))
    }

    /// A paired phone with call audio up: a Bluetooth node of one of `phones` that looks like a call.
    fn call_phone(&self, phones: &[Address]) -> Option<(Address, Vec<String>)> {
        let mut found: Option<Address> = None;
        let mut desc = Vec::new();
        for o in self.of_type("Node") {
            let p = &o["info"]["props"];
            let Some(addr) = node_addr(p) else { continue };
            if !phones.contains(&addr) {
                continue;
            }
            let profile = p["api.bluez5.profile"].as_str().unwrap_or_default();
            let codec = p["api.bluez5.codec"].as_str().unwrap_or_default();
            let is_call = !profile.starts_with("a2dp")
                && (profile.contains("headset")
                    || profile.contains("gateway")
                    || profile.starts_with("hfp")
                    || profile.starts_with("hsp")
                    || p["media.role"] == "Communication"
                    || SCO_CODECS.contains(&codec));
            if is_call {
                found.get_or_insert(addr);
                desc.push(format!(
                    "{} class={} profile={profile} codec={codec} autoconnect={}",
                    p["node.name"].as_str().unwrap_or("?"),
                    p["media.class"].as_str().unwrap_or("?"),
                    p["node.autoconnect"]
                ));
            }
        }
        found.map(|a| (a, desc))
    }

    /// (device id, profile index) of the speaker's profile whose name starts with `prefix`.
    fn speaker_profile(&self, spk: Address, prefix: &str) -> Option<(u64, u64)> {
        let dev = self.of_type("Device").find(|o| {
            o["info"]["props"]["api.bluez5.address"].as_str().and_then(|a| a.parse::<Address>().ok()) == Some(spk)
        })?;
        let profiles = dev["info"]["params"]["EnumProfile"].as_array()?;
        let usable = |p: &&Value| p["available"].as_str() != Some("no");
        let pick = profiles
            .iter()
            .filter(usable)
            .find(|p| p["name"].as_str() == Some(prefix))
            .or_else(|| profiles.iter().filter(usable).find(|p| p["name"].as_str().is_some_and(|n| n.starts_with(prefix))))?;
        Some((dev["id"].as_u64()?, pick["index"].as_u64()?))
    }
}

/// A node's Bluetooth address: `api.bluez5.address`, or the MAC in a `bluez_input.XX_XX_…` name.
fn node_addr(p: &Value) -> Option<Address> {
    if let Some(a) = p["api.bluez5.address"].as_str().and_then(|a| a.parse().ok()) {
        return Some(a);
    }
    let name = p["node.name"].as_str()?;
    let rest = name.strip_prefix("bluez_input.").or_else(|| name.strip_prefix("bluez_output."))?;
    rest.get(..17)?.replace('_', ":").parse().ok()
}

async fn set_default_source(id: u64) -> Result<()> {
    run("wpctl", &["set-default", &id.to_string()]).await.map(drop)
}

async fn set_speaker_profile(spk: Address, prefix: &str) -> Result<()> {
    let snap = Snapshot::take().await?;
    let (dev, idx) = snap.speaker_profile(spk, prefix).ok_or_else(|| anyhow!("speaker has no {prefix} profile"))?;
    run("wpctl", &["set-profile", &dev.to_string(), &idx.to_string()]).await?;
    info!("output {spk} -> {prefix}");
    Ok(())
}

/// Car stereos, by Bluetooth class: Audio/Video major class with the hands-free or car-audio
/// minor class (a Tesla reports 0x240408, hands-free).
fn is_car(class: u32) -> bool {
    (class >> 8) & 0x1f == 0x04 && matches!((class >> 2) & 0x3f, 0x02 | 0x08)
}

/// The output speaker, if it is connected and offers a headset (mic) profile we can use.
///
/// Car stereos are left out: switched to their headset profile they want a real phone's call
/// state, and play only a moment of the call before going silent. On A2DP they play the
/// whole call, so the PC's mic is used instead.
pub async fn speaker_with_mic(app: &App) -> Option<Address> {
    let spk = app.output().await?;
    let d = app.speaker.device(spk).ok()?;
    if !d.is_connected().await.unwrap_or(false) {
        return None;
    }
    if d.class().await.ok().flatten().is_some_and(is_car) {
        return None;
    }
    let uuids = d.uuids().await.ok().flatten()?;
    (uuids.contains(&HFP_HF) || uuids.contains(&HSP_HS)).then_some(spk)
}

/// Switch the speaker to its headset profile and return its mic once it shows up.
async fn use_speaker_mic(spk: Address) -> Result<(u64, String)> {
    set_speaker_profile(spk, "headset-head-unit").await?;
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Some(m) = Snapshot::take().await?.speaker_mic(spk) {
            ensure_default_sink(spk).await.ok(); // the sink node is replaced by the profile switch
            return Ok(m);
        }
    }
    Err(anyhow!("the speaker's mic did not appear"))
}

async fn start(app: &App, snap: &Snapshot, phone: Address, nodes: Vec<String>) {
    info!("call audio up on {phone}: {}", nodes.join("; "));
    let pref = app.persisted.lock().await.call_mic.clone().unwrap_or_else(|| "auto".into());
    let mut call = Call { phone, mic: Mic::None, mic_node: None, switched: None };

    if pref == "auto" {
        if let Some(spk) = speaker_with_mic(app).await {
            app.rt.lock().await.busy = true;
            match use_speaker_mic(spk).await {
                Ok((id, name)) => match set_default_source(id).await {
                    Ok(()) => (call.mic, call.mic_node, call.switched) = (Mic::Speaker, Some(name), Some(spk)),
                    Err(e) => warn!("could not select the speaker's mic: {e:#}"),
                },
                Err(e) => {
                    warn!("speaker mic unavailable ({e:#}); using the PC's mic");
                    set_speaker_profile(spk, "a2dp-sink").await.ok();
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    ensure_default_sink(spk).await.ok();
                }
            }
            app.rt.lock().await.busy = false;
        }
    } else if pref != "pc" {
        match snap.source_id(&pref) {
            Some(id) if set_default_source(id).await.is_ok() => (call.mic, call.mic_node) = (Mic::Chosen, Some(pref.clone())),
            _ => warn!("chosen mic {pref} is not available; using the PC's mic"),
        }
    }

    if call.mic == Mic::None {
        match snap.pc_mic() {
            Some((id, name)) => match set_default_source(id).await {
                Ok(()) => (call.mic, call.mic_node) = (Mic::Pc, Some(name)),
                Err(e) => warn!("could not select the PC's mic: {e:#}"),
            },
            None => {
                warn!("no microphone available: the caller won't hear anyone");
                app.rt.lock().await.last_error = Some("In a call, but no microphone is available".into());
            }
        }
    }
    if let Some(m) = &call.mic_node {
        info!("call mic: {m}");
    }
    app.rt.lock().await.call = Some(call);
}

async fn end(app: &App, call: Call) {
    info!("call audio down on {}", call.phone);
    if let Some(spk) = call.switched {
        app.rt.lock().await.busy = true;
        if let Err(e) = set_speaker_profile(spk, "a2dp-sink").await {
            warn!("could not switch the output back to A2DP: {e:#}");
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        ensure_default_sink(spk).await.ok();
        app.rt.lock().await.busy = false;
    }
    if let Ok(snap) = Snapshot::take().await {
        if let Some((id, _)) = snap.pc_mic() {
            set_default_source(id).await.ok();
        }
    }
    app.rt.lock().await.call = None;
}

/// Mid-call: keep the chosen mic as the default; if the speaker's mic went away, fall back.
async fn keep(app: &App, snap: &Snapshot, call: &Call) {
    let Some(want) = &call.mic_node else { return };
    match snap.source_id(want) {
        Some(id) => {
            if snap.default("default.audio.source").as_deref() != Some(want.as_str()) {
                set_default_source(id).await.ok();
            }
        }
        None => {
            warn!("call mic {want} disappeared; switching to the PC's mic");
            let mut next = call.clone();
            next.mic = Mic::None;
            next.mic_node = None;
            if let Some((id, name)) = snap.pc_mic() {
                if set_default_source(id).await.is_ok() {
                    next.mic = Mic::Pc;
                    next.mic_node = Some(name);
                }
            }
            app.rt.lock().await.call = Some(next);
        }
    }
}

pub async fn watch(app: Arc<App>) {
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    loop {
        tick.tick().await;
        let Ok(snap) = Snapshot::take().await else { continue };
        let mut phones = Vec::new();
        for a in app.phone.device_addresses().await.unwrap_or_default() {
            if let Ok(d) = app.phone.device(a) {
                if d.is_paired().await.unwrap_or(false) {
                    phones.push(a);
                }
            }
        }
        let current = app.rt.lock().await.call.clone();
        match (current, snap.call_phone(&phones)) {
            (None, Some((phone, nodes))) => start(&app, &snap, phone, nodes).await,
            (Some(c), None) => end(&app, c).await,
            (Some(c), Some(_)) => keep(&app, &snap, &c).await,
            (None, None) => {}
        }
    }
}
