//! Call relay (prototype, opt-in with `BAM_CALL_RELAY=1`): calls on a phone play through the
//! car stereo, the car's mic reaches the caller, and the car's answer / hang-up / dial buttons
//! reach the phone.
//!
//! ```text
//!  phone (HFP AG) ──HFP──► PipeWire, as hands-free ──► org.pipewire.Telephony (session bus)
//!                                                          │ calls, Answer, Hangup, Dial
//!                                                     this module
//!                                                          │ mirrors them as a modem
//!  car (HFP HF) ◄──HFP── PipeWire, as audio gateway ◄─ org.freedesktop.ModemManager1 (system bus)
//! ```
//!
//! PipeWire's native HFP backend already does both roles. As hands-free (toward the phone) it
//! publishes the phone's calls on its Telephony D-Bus service. As audio gateway (toward the car)
//! it takes call state from ModemManager: +CIND/+CIEV call and callsetup, RING, +CLIP and +CLCC
//! come from ModemManager's calls, and the car's ATA, AT+CHUP, ATD and AT+VTS go back to
//! ModemManager as Call.Accept, Call.Hangup, Voice.CreateCall and Call.SendDtmf. So this module
//! owns the ModemManager bus name and presents one modem whose calls mirror the phone's.
//!
//! Audio: while a call exists, the car is switched from A2DP to its hands-free profile and its
//! hands-free sink and source become the defaults, so WirePlumber links the phone's call
//! streams (caller voice out, mic in) to the car. When the last call ends, the car goes back
//! to A2DP and the keepalive restores the music sink.
//!
//! Needs: no real ModemManager running, a D-Bus policy that lets this user own
//! `org.freedesktop.ModemManager1`, and the HFP roles in WirePlumber (see `deploy/calls/`).

use super::*;
use dbus::{
    arg::{prop_cast, PropMap, RefArg, Variant},
    channel::{MatchingReceiver, Sender},
    message::MatchRule,
    nonblock::{stdintf::org_freedesktop_dbus::ObjectManager, Proxy, SyncConnection},
    Message, Path as DPath,
};
use dbus_crossroads::{Crossroads, IfaceToken, MethodErr};
use std::{collections::BTreeMap, sync::Mutex as StdMutex};

const MM_NAME: &str = "org.freedesktop.ModemManager1";
const MM_ROOT: &str = "/org/freedesktop/ModemManager1";
const MM_MODEM: &str = "/org/freedesktop/ModemManager1/Modem/0";
const MM_CALL_PREFIX: &str = "/org/freedesktop/ModemManager1/Call/";
const IF_MODEM: &str = "org.freedesktop.ModemManager1.Modem";
const IF_3GPP: &str = "org.freedesktop.ModemManager1.Modem.Modem3gpp";
const IF_VOICE: &str = "org.freedesktop.ModemManager1.Modem.Voice";
const IF_CALL: &str = "org.freedesktop.ModemManager1.Call";
/// Matched by `bluez5.hfphsp-backend-native-modem` in the WirePlumber drop-in, so PipeWire
/// ignores any real modem.
pub const MODEM_DEVICE: &str = "bam-call-relay";

const TEL_NAME: &str = "org.pipewire.Telephony";
const TEL_ROOT: &str = "/org/pipewire/Telephony";
const TEL_AG: &str = "org.pipewire.Telephony.AudioGateway1";
const TEL_CALL: &str = "org.pipewire.Telephony.Call1";

// MMCallState / MMCallDirection / MMModemState, from ModemManager-enums.h.
const ST_DIALING: i32 = 1;
const ST_RINGING_OUT: i32 = 2;
const ST_RINGING_IN: i32 = 3;
const ST_ACTIVE: i32 = 4;
const ST_HELD: i32 = 5;
const ST_WAITING: i32 = 6;
const ST_TERMINATED: i32 = 7;
const DIR_INCOMING: i32 = 1;
const DIR_OUTGOING: i32 = 2;
const MODEM_REGISTERED: i32 = 8;
const REG_HOME: u32 = 1;

const TICK: Duration = Duration::from_millis(300);
const DBUS_TIMEOUT: Duration = Duration::from_secs(5);

/// Telephony call state (oFono strings) to ModemManager call state.
fn mm_state(tel: &str) -> Option<i32> {
    Some(match tel {
        "dialing" => ST_DIALING,
        "alerting" => ST_RINGING_OUT,
        "incoming" => ST_RINGING_IN,
        "active" => ST_ACTIVE,
        "held" => ST_HELD,
        "waiting" => ST_WAITING,
        _ => return None, // "disconnected" or unknown
    })
}

/// One call on the fake modem.
#[derive(Clone, Debug, Serialize)]
pub struct RelayCall {
    pub idx: u32,
    /// The phone's call object on the Telephony service; None while a call the car dialled
    /// hasn't shown up on the phone yet.
    pub tel: Option<String>,
    pub state: i32,
    pub direction: i32,
    pub number: String,
}

#[derive(Default)]
struct Calls {
    by_idx: BTreeMap<u32, RelayCall>,
    next: u32,
}

impl Calls {
    fn by_tel(&self, tel: &str) -> Option<u32> {
        self.by_idx.values().find(|c| c.tel.as_deref() == Some(tel)).map(|c| c.idx)
    }
}

/// What the web API shows.
#[derive(Default, Clone, Serialize)]
pub struct Status {
    pub running: bool,
    pub error: Option<String>,
    pub calls: Vec<RelayCall>,
    /// The car is on its hands-free profile for a call.
    pub car_on_hfp: bool,
}

pub struct Relay {
    calls: StdMutex<Calls>,
    /// The D-Bus objects. Set once at start; locked while a method call is handled.
    cr: std::sync::OnceLock<(Arc<StdMutex<Crossroads>>, IfaceToken<u32>)>,
    status: StdMutex<Status>,
    system: Arc<SyncConnection>,
    session: Arc<SyncConnection>,
}

fn call_path(idx: u32) -> DPath<'static> {
    DPath::from(format!("{MM_CALL_PREFIX}{idx}"))
}

impl Relay {
    pub fn status(&self) -> Status {
        let mut s = self.status.lock().unwrap().clone();
        s.calls = self.calls.lock().unwrap().by_idx.values().cloned().collect();
        s
    }

    fn signal(&self, path: &DPath<'static>, iface: &str, member: &str, f: impl FnOnce(Message) -> Message) {
        match Message::new_signal(path.to_string(), iface, member) {
            Ok(m) => {
                let _ = self.system.send(f(m));
            }
            Err(e) => warn!("call relay: building {member} signal: {e}"),
        }
    }

    fn tel_proxy(&self, path: String) -> Proxy<'static, Arc<SyncConnection>> {
        Proxy::new(TEL_NAME, path, DBUS_TIMEOUT, self.session.clone())
    }

    /// Runs a Telephony method in the background; ModemManager callers get their reply at once.
    fn tel_call(self: &Arc<Self>, path: String, iface: &'static str, method: &'static str, arg: Option<String>) {
        let me = self.clone();
        tokio::spawn(async move {
            let p = me.tel_proxy(path.clone());
            let r: Result<(), dbus::Error> = match arg {
                Some(a) => p.method_call(iface, method, (a,)).await,
                None => p.method_call(iface, method, ()).await,
            };
            match r {
                Ok(()) => info!("call relay: {method} on {path}"),
                Err(e) => warn!("call relay: {method} on {path}: {e}"),
            }
        });
    }

    /// The phone's audio gateway object to dial on: the one with a call, else the first.
    async fn tel_ag(&self) -> Option<String> {
        let objs = self.tel_proxy(TEL_ROOT.into()).get_managed_objects().await.ok()?;
        let mut ags: Vec<String> =
            objs.iter().filter(|(_, ifs)| ifs.contains_key(TEL_AG)).map(|(p, _)| p.to_string()).collect();
        ags.sort();
        let busy = self.calls.lock().unwrap().by_idx.values().find_map(|c| c.tel.clone());
        busy.and_then(|t| ags.iter().find(|a| t.starts_with(&format!("{a}/"))).cloned()).or_else(|| ags.into_iter().next())
    }

    // ── ModemManager side ──

    /// Announce a new call. `cr` is the object tree when the caller already holds its lock
    /// (inside a method call); otherwise it is locked here.
    fn add_call(&self, call: RelayCall, cr: Option<&mut Crossroads>) {
        let path = call_path(call.idx);
        let idx = call.idx;
        info!("call relay: call {} {} ({}) state {}", call.idx, call.number, if call.direction == DIR_INCOMING { "in" } else { "out" }, call.state);
        self.calls.lock().unwrap().by_idx.insert(call.idx, call);
        // The object exists before CallAdded, because PipeWire asks for its properties at once.
        if let Some((tree, token)) = self.cr.get() {
            match cr {
                Some(cr) => cr.insert(path.clone(), &[*token], idx),
                None => tree.lock().unwrap().insert(path.clone(), &[*token], idx),
            }
        }
        self.signal(&DPath::from(MM_MODEM), IF_VOICE, "CallAdded", |m| m.append1(path));
    }

    fn set_state(&self, idx: u32, new: i32) {
        let old = {
            let mut calls = self.calls.lock().unwrap();
            let Some(c) = calls.by_idx.get_mut(&idx) else { return };
            if c.state == new {
                return;
            }
            std::mem::replace(&mut c.state, new)
        };
        info!("call relay: call {idx} state {old} -> {new}");
        let path = call_path(idx);
        self.signal(&path, IF_CALL, "StateChanged", |m| m.append3(old, new, 0u32));
        let mut changed = PropMap::new();
        changed.insert("State".into(), Variant(Box::new(new) as Box<dyn RefArg>));
        self.signal(&path, "org.freedesktop.DBus.Properties", "PropertiesChanged", |m| {
            m.append3(IF_CALL, changed, Vec::<String>::new())
        });
    }

    /// End a call. Its object is dropped by the sync loop, since this may run inside a method call.
    fn end_call(&self, idx: u32) {
        self.set_state(idx, ST_TERMINATED);
        self.calls.lock().unwrap().by_idx.remove(&idx);
        self.signal(&DPath::from(MM_MODEM), IF_VOICE, "CallDeleted", |m| m.append1(call_path(idx)));
    }

    // ── Telephony side ──

    /// Mirror the phone's calls onto the modem. Returns whether any call is up.
    async fn sync_calls(&self) -> Result<bool> {
        let objs = self.tel_proxy(TEL_ROOT.into()).get_managed_objects().await.context("reading the phone's calls (is PipeWire's Telephony service on?)")?;
        let mut seen: Vec<(String, i32, String)> = Vec::new();
        for (path, ifs) in &objs {
            let Some(props) = ifs.get(TEL_CALL) else { continue };
            let Some(state) = prop_cast::<String>(props, "State").and_then(|s| mm_state(s)) else { continue };
            // "withheld" is oFono's word for a hidden number; the car shows no number for "".
            let number = prop_cast::<String>(props, "LineIdentification").filter(|n| *n != "withheld").cloned().unwrap_or_default();
            seen.push((path.to_string(), state, number));
        }

        // New and changed calls.
        for (tel, state, number) in &seen {
            let known = self.calls.lock().unwrap().by_tel(tel);
            match known {
                Some(idx) => self.set_state(idx, *state),
                None => {
                    // A call the car dialled: adopt it rather than announce a second one.
                    let pending = {
                        let mut calls = self.calls.lock().unwrap();
                        let p = calls.by_idx.values_mut().find(|c| c.tel.is_none() && c.direction == DIR_OUTGOING);
                        p.map(|c| {
                            c.tel = Some(tel.clone());
                            if c.number.is_empty() {
                                c.number = number.clone();
                            }
                            c.idx
                        })
                    };
                    if let Some(idx) = pending {
                        self.set_state(idx, *state);
                        continue;
                    }
                    let idx = {
                        let mut calls = self.calls.lock().unwrap();
                        calls.next += 1;
                        calls.next
                    };
                    let direction = if matches!(*state, ST_RINGING_IN | ST_WAITING) { DIR_INCOMING } else { DIR_OUTGOING };
                    self.add_call(RelayCall { idx, tel: Some(tel.clone()), state: *state, direction, number: number.clone() }, None);
                }
            }
        }

        // Calls that ended on the phone.
        let gone: Vec<u32> = self
            .calls
            .lock()
            .unwrap()
            .by_idx
            .values()
            .filter(|c| c.tel.as_ref().is_some_and(|t| !seen.iter().any(|s| &s.0 == t)))
            .map(|c| c.idx)
            .collect();
        for idx in gone {
            self.end_call(idx);
        }
        Ok(!self.calls.lock().unwrap().by_idx.is_empty())
    }
}

/// Registers the fake modem's interfaces. Calls are objects with data `u32` (their index).
fn build_crossroads(relay: &Arc<Relay>, cr: &mut Crossroads) -> (IfaceToken<()>, IfaceToken<()>, IfaceToken<()>, IfaceToken<u32>) {
    let r = relay.clone();
    let call = cr.register(IF_CALL, move |b: &mut dbus_crossroads::IfaceBuilder<u32>| {
        fn get<T>(r: &Relay, idx: u32, f: impl FnOnce(&RelayCall) -> T) -> Result<T, MethodErr> {
            r.calls.lock().unwrap().by_idx.get(&idx).map(f).ok_or_else(|| MethodErr::failed("no such call"))
        }
        let r1 = r.clone();
        b.property("State").get(move |_, idx| get(&r1, *idx, |c| c.state));
        b.property("StateReason").get(|_, _| Ok(0i32));
        let r2 = r.clone();
        b.property("Direction").get(move |_, idx| get(&r2, *idx, |c| c.direction));
        let r3 = r.clone();
        b.property("Number").get(move |_, idx| get(&r3, *idx, |c| c.number.clone()));
        b.property("Multiparty").get(|_, _| Ok(false));
        b.method("Start", (), (), |_, _, ()| Ok(()));
        let r4 = r.clone();
        b.method("Accept", (), (), move |_, idx, ()| {
            let tel = get(&r4, *idx, |c| c.tel.clone())?.ok_or_else(|| MethodErr::failed("call not on the phone yet"))?;
            r4.tel_call(tel, TEL_CALL, "Answer", None);
            Ok(())
        });
        let r5 = r.clone();
        b.method("Hangup", (), (), move |_, idx, ()| {
            match get(&r5, *idx, |c| c.tel.clone())? {
                Some(tel) => r5.tel_call(tel, TEL_CALL, "Hangup", None),
                None => r5.end_call(*idx),
            }
            Ok(())
        });
        let r6 = r.clone();
        b.method("SendDtmf", ("dtmf",), (), move |_, idx, (dtmf,): (String,)| {
            let tel = get(&r6, *idx, |c| c.tel.clone())?.ok_or_else(|| MethodErr::failed("call not on the phone yet"))?;
            let ag = tel.rsplit_once('/').map(|(a, _)| a.to_owned()).unwrap_or_default();
            r6.tel_call(ag, TEL_AG, "SendTones", Some(dtmf));
            Ok(())
        });
        b.signal::<(i32, i32, u32), _>("StateChanged", ("old", "new", "reason"));
    });
    let modem = cr.register(IF_MODEM, |b: &mut dbus_crossroads::IfaceBuilder<()>| {
        b.property("State").get(|_, _| Ok(MODEM_REGISTERED));
        b.property("SignalQuality").get(|_, _| Ok((80u32, true)));
        b.property("OwnNumbers").get(|_, _| Ok(Vec::<String>::new()));
        b.property("Manufacturer").get(|_, _| Ok("Bluetooth Audio Mixer".to_string()));
        b.property("Model").get(|_, _| Ok("Call relay".to_string()));
        b.property("Revision").get(|_, _| Ok(env!("CARGO_PKG_VERSION").to_string()));
        b.property("EquipmentIdentifier").get(|_, _| Ok(MODEM_DEVICE.to_string()));
        b.property("Device").get(|_, _| Ok(MODEM_DEVICE.to_string()));
    });
    let gpp = cr.register(IF_3GPP, |b: &mut dbus_crossroads::IfaceBuilder<()>| {
        b.property("OperatorName").get(|_, _| Ok("Phone".to_string()));
        b.property("RegistrationState").get(|_, _| Ok(REG_HOME));
    });

    let r = relay.clone();
    let voice = cr.register(IF_VOICE, move |b: &mut dbus_crossroads::IfaceBuilder<()>| {
        let r1 = r.clone();
        b.property("Calls").get(move |_, _| Ok(r1.calls.lock().unwrap().by_idx.keys().map(|i| call_path(*i)).collect::<Vec<_>>()));
        let r2 = r.clone();
        b.method("ListCalls", (), ("result",), move |_, _, ()| {
            Ok((r2.calls.lock().unwrap().by_idx.keys().map(|i| call_path(*i)).collect::<Vec<_>>(),))
        });
        // The car dialled (ATD): PipeWire creates a call and expects it to dial at once.
        let r3 = r.clone();
        b.method_with_cr("CreateCall", ("properties",), ("path",), move |_, cr, (props,): (PropMap,)| {
            let number = prop_cast::<String>(&props, "number").cloned().unwrap_or_default();
            if number.is_empty() {
                return Err(MethodErr::invalid_arg("number"));
            }
            let idx = {
                let mut calls = r3.calls.lock().unwrap();
                calls.next += 1;
                calls.next
            };
            let path = call_path(idx);
            r3.add_call(RelayCall { idx, tel: None, state: ST_DIALING, direction: DIR_OUTGOING, number: number.clone() }, Some(cr));
            let r = r3.clone();
            tokio::spawn(async move {
                match r.tel_ag().await {
                    Some(ag) => r.tel_call(ag, TEL_AG, "Dial", Some(number)),
                    None => {
                        warn!("call relay: the car dialled but no phone is connected for calls");
                        r.end_call(idx);
                    }
                }
            });
            Ok((path,))
        });
        b.method("DeleteCall", ("path",), (), |_, _, (_p,): (DPath<'static>,)| Ok(()));
        b.signal::<(DPath<'static>,), _>("CallAdded", ("path",));
        b.signal::<(DPath<'static>,), _>("CallDeleted", ("path",));
    });

    (modem, gpp, voice, call)
}


/// Starts the relay: owns the ModemManager name and mirrors the phone's calls every 300 ms.
/// Without `app` (`--call-relay-only`, for testing the D-Bus side) no audio is routed.
pub async fn start(app: Option<Arc<App>>) -> Result<Arc<Relay>> {
    // A user service has DBUS_SESSION_BUS_ADDRESS; a system unit running as the audio user may not.
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{}", my_uid()));
        // SAFETY: called once at startup, before other threads read the environment.
        unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={dir}/bus")) };
    }
    let (res, system) = dbus_tokio::connection::new_system_sync().context("connecting to the system bus")?;
    tokio::spawn(async move { error!("call relay: system bus lost: {}", res.await) });
    let (res, session) = dbus_tokio::connection::new_session_sync().context("connecting to the session bus (PipeWire's Telephony service lives there)")?;
    tokio::spawn(async move { error!("call relay: session bus lost: {}", res.await) });

    let relay = Arc::new(Relay { calls: StdMutex::default(), cr: Default::default(), status: StdMutex::default(), system: system.clone(), session });

    let mut cr = Crossroads::new();
    cr.set_object_manager_support(Some(system.clone()));
    let (modem, gpp, voice, call) = build_crossroads(&relay, &mut cr);
    let om = cr.object_manager::<()>();
    cr.insert(MM_ROOT, &[om], ());
    cr.insert(MM_MODEM, &[modem, gpp, voice], ());
    let cr = Arc::new(StdMutex::new(cr));
    relay.cr.set((cr.clone(), call)).ok();

    {
        let cr2 = cr.clone();
        system.start_receive(
            MatchRule::new_method_call(),
            Box::new(move |msg, conn| {
                let _ = cr2.lock().unwrap().handle_message(msg, conn);
                true
            }),
        );
    }

    system
        .request_name(MM_NAME, false, true, true)
        .await
        .context("owning org.freedesktop.ModemManager1: stop ModemManager and install deploy/calls/bam-call-relay.conf")?;
    info!("call relay: presenting the phone's calls to the car as modem {MODEM_DEVICE}");
    relay.status.lock().unwrap().running = true;
    RELAY.set(relay.clone()).ok();

    let r = relay.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(TICK);
        let mut on_hfp: Option<Address> = None;
        let mut last_err = String::new();
        loop {
            tick.tick().await;
            let busy = match r.sync_calls().await {
                Ok(b) => {
                    r.status.lock().unwrap().error = None;
                    last_err.clear();
                    b
                }
                Err(e) => {
                    let s = format!("{e:#}");
                    if s != last_err {
                        warn!("call relay: {s}");
                        last_err = s.clone();
                    }
                    r.status.lock().unwrap().error = Some(s);
                    false
                }
            };
            // Drop objects of calls that ended.
            {
                let (live, next) = {
                    let c = r.calls.lock().unwrap();
                    (c.by_idx.keys().copied().collect::<Vec<u32>>(), c.next)
                };
                let mut cr = cr.lock().unwrap();
                for i in next.saturating_sub(16).max(1)..=next {
                    let p = call_path(i);
                    if !live.contains(&i) && cr.has_interface(&p, call) {
                        cr.remove::<u32>(&p);
                    }
                }
            }
            // Audio: the car on hands-free while any call exists, back to A2DP after.
            let car = match &app {
                Some(app) => app.output().await,
                None => None,
            };
            match (busy, on_hfp, car) {
                (true, None, Some(car)) => {
                    if let Err(e) = car_profile(car, true).await {
                        warn!("call relay: car {car} to hands-free: {e:#}");
                    } else {
                        on_hfp = Some(car);
                    }
                }
                (true, Some(car), _) => {
                    if let Err(e) = route_to_car(car).await {
                        warn!("call relay: routing call audio to {car}: {e:#}");
                    }
                }
                (false, Some(car), _) => {
                    if let Err(e) = car_profile(car, false).await {
                        warn!("call relay: car {car} back to A2DP: {e:#}");
                    }
                    on_hfp = None;
                }
                _ => {}
            }
            r.status.lock().unwrap().car_on_hfp = on_hfp.is_some();
        }
    });
    Ok(relay)
}

static RELAY: std::sync::OnceLock<Arc<Relay>> = std::sync::OnceLock::new();

/// The relay's status for the web API; None when the relay is off.
pub fn status() -> Option<Status> {
    RELAY.get().map(|r| r.status())
}

fn my_uid() -> u32 {
    std::fs::metadata("/proc/self").map(|m| std::os::unix::fs::MetadataExt::uid(&m)).unwrap_or(1000)
}

// ── PipeWire side: the car's profile and the default sink/source ──

/// Switch the car's PipeWire device to its hands-free profile (`hfp`) or to A2DP.
async fn car_profile(car: Address, hfp: bool) -> Result<()> {
    let dump: Value = serde_json::from_slice(&run("pw-dump", &[]).await?).context("parsing pw-dump")?;
    let dev_name = format!("bluez_card.{}", mac_key(car));
    let dev = dump
        .as_array()
        .into_iter()
        .flatten()
        .find(|o| o["type"] == "PipeWire:Interface:Device" && o["info"]["props"]["device.name"] == dev_name.as_str())
        .ok_or_else(|| anyhow!("no PipeWire device {dev_name}"))?;
    let profiles = dev["info"]["params"]["EnumProfile"].as_array().cloned().unwrap_or_default();
    let want = |n: &str| if hfp { n.starts_with("headset-head-unit") } else { n.starts_with("a2dp-sink") };
    // Prefer the plain name ("headset-head-unit", "a2dp-sink"), else the best variant.
    let exact = if hfp { "headset-head-unit" } else { "a2dp-sink" };
    let p = profiles
        .iter()
        .find(|p| p["name"] == exact)
        .or_else(|| profiles.iter().find(|p| p["name"].as_str().is_some_and(want))).ok_or_else(|| anyhow!("{dev_name} has no {} profile; is the car connected for calls?", if hfp { "hands-free" } else { "A2DP" }))?;
    let (id, index) = (dev["id"].as_u64().unwrap_or_default(), p["index"].as_u64().unwrap_or_default());
    run("wpctl", &["set-profile", &id.to_string(), &index.to_string()]).await?;
    info!("call relay: car {car} -> profile {}", p["name"].as_str().unwrap_or("?"));
    Ok(())
}

/// Make the car's hands-free sink and source the defaults, so WirePlumber links the phone's
/// call streams to them. Idempotent; runs every tick during a call.
async fn route_to_car(car: Address) -> Result<()> {
    let dump: Value = serde_json::from_slice(&run("pw-dump", &[]).await?).context("parsing pw-dump")?;
    let key = mac_key(car);
    let nodes: Vec<&Value> = dump.as_array().into_iter().flatten().filter(|o| o["type"] == "PipeWire:Interface:Node").collect();
    let find = |prefix: &str, class: &str| {
        nodes.iter().find(|o| {
            let p = &o["info"]["props"];
            p["node.name"].as_str().is_some_and(|n| n.starts_with(&format!("{prefix}.{key}")))
                && p["media.class"] == class
                && !p["api.bluez5.profile"].as_str().unwrap_or_default().starts_with("a2dp")
        })
    };
    let defaults = dump
        .as_array()
        .into_iter()
        .flatten()
        .find(|o| o["type"] == "PipeWire:Interface:Metadata" && o["props"]["metadata.name"] == "default")
        .and_then(|o| o["metadata"].as_array().cloned())
        .unwrap_or_default();
    // Metadata values are JSON, sometimes as a string: {"name": "..."}.
    let is_default = |k: &str, name: &str| {
        defaults.iter().filter(|m| m["key"] == k).any(|m| {
            let v = &m["value"];
            let parsed: Value = v.as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_else(|| v.clone());
            parsed["name"] == name
        })
    };
    for (prefix, class, key) in [("bluez_output", "Audio/Sink", "default.audio.sink"), ("bluez_input", "Audio/Source", "default.audio.source")] {
        let Some(n) = find(prefix, class) else { continue }; // appears once the profile switch lands
        let name = n["info"]["props"]["node.name"].as_str().unwrap_or_default();
        if !is_default(key, name) {
            run("wpctl", &["set-default", &n["id"].as_u64().unwrap_or_default().to_string()]).await?;
            info!("call relay: {key} -> {name}");
        }
    }
    Ok(())
}
