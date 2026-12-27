//! Forward what the phones are playing to the output.
//!
//! The mixer registers one media player with BlueZ on the output adapter (`Media1.RegisterPlayer`),
//! so a car stereo or speaker that shows track info over AVRCP shows the phones' tracks. The
//! player is an MPRIS object on the mixer's system bus connection: BlueZ takes its properties at
//! registration and follows its `PropertiesChanged` signals after that.
//!
//! With several phones, the title, artist and album each list every phone's value, separated by
//! " | ": playing phones first, then by phone name, then by address. A phone that sends no artist
//! shows its name there, and one that sends no album shows its app's name, so the parts line up.
//! The cover is the first listed phone's.
//!
//! The car's play, pause, stop and skip buttons always go to the primary phone (the one chosen
//! for calls), even when another phone is playing. The status shown is that phone's too, so a car
//! with one play/pause button sends the right one.

use super::*;
use dbus::{
    arg::{PropMap, RefArg, Variant},
    channel::{MatchingReceiver, Sender},
    message::{MatchRule, SignalArgs},
    nonblock::{stdintf::org_freedesktop_dbus::PropertiesPropertiesChanged, Proxy, SyncConnection},
    Path as DPath,
};
use dbus_crossroads::{Crossroads, IfaceBuilder};

const IF_MPRIS: &str = "org.mpris.MediaPlayer2.Player";
const PLAYER_PATH: &str = "/org/bluetooth_audio_mixer/player";
const SEP: &str = " | ";
const TICK: Duration = Duration::from_secs(2);

/// What the output is shown.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Forwarded {
    /// As MPRIS names it: "Playing", "Paused" or "Stopped".
    pub status: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// The handle of the cover (`cover.rs`), if the car can fetch it.
    #[serde(skip)]
    pub cover: Option<String>,
}

impl Default for Forwarded {
    fn default() -> Self {
        Self { status: "Stopped".into(), title: String::new(), artist: String::new(), album: String::new(), cover: None }
    }
}

#[derive(Serialize, Clone, Default)]
pub struct Status {
    /// BlueZ has the mixer's player on the output adapter.
    pub registered: bool,
    pub error: Option<String>,
    pub now: Forwarded,
}

static STATUS: std::sync::Mutex<Option<Status>> = std::sync::Mutex::new(None);

pub fn status() -> Status {
    STATUS.lock().unwrap().clone().unwrap_or_default()
}

/// One phone's track.
pub struct Input {
    pub name: String,
    pub addr: Address,
    pub track: playing::Track,
    /// Our handle for the track's cover.
    pub cover: Option<String>,
}

fn rank(status: &str) -> u8 {
    match status {
        "playing" | "forward-seek" | "reverse-seek" => 0,
        "paused" => 1,
        _ => 2,
    }
}

/// The status is the primary phone's. If none is chosen, or it sends no track, it is "Playing" when
/// any phone is, so the car doesn't take the music for stopped.
pub fn compose(mut inputs: Vec<Input>, primary: Option<Address>) -> Forwarded {
    inputs.sort_by(|a, b| {
        rank(&a.track.status)
            .cmp(&rank(&b.track.status))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.addr.to_string().cmp(&b.addr.to_string()))
    });
    // Sorted by status, so the first is the most active phone.
    let shown = inputs.iter().find(|i| Some(i.addr) == primary).or(inputs.first());
    let status = match shown.map(|i| rank(&i.track.status)) {
        Some(0) => "Playing",
        Some(1) => "Paused",
        _ => "Stopped",
    };
    // A phone without a title isn't listed, but its status still counts: the car's play button depends on it.
    inputs.retain(|i| !i.track.title.is_empty());
    let join = |f: &dyn Fn(&Input) -> String| inputs.iter().map(f).collect::<Vec<_>>().join(SEP);
    Forwarded {
        status: status.into(),
        title: join(&|i| i.track.title.clone()),
        artist: join(&|i| i.track.artist.clone().unwrap_or_else(|| i.name.clone())),
        album: join(&|i| i.track.album.clone().or_else(|| i.track.app.clone()).unwrap_or_else(|| i.name.clone())),
        // Only the first title's cover: another phone's wouldn't match it.
        cover: inputs.first().and_then(|i| i.cover.clone()),
    }
}

/// The phone chosen as the primary phone, if any.
async fn primary(app: &App) -> Option<Address> {
    app.persisted.lock().await.calls_phone.as_deref().and_then(|s| s.parse().ok())
}

/// The connected phones' tracks.
async fn inputs(app: &App) -> Vec<Input> {
    let mut playing = playing::now_playing(app.phone.name()).await;
    let mut covers = match app.phone.address().await {
        Ok(adapter) => cover::update(adapter, &playing),
        Err(_) => HashMap::new(),
    };
    let mut v = Vec::new();
    for d in list_devices(&app.phone, None).await {
        let Ok(addr) = d.addr.parse() else { continue };
        if !d.connected {
            continue;
        }
        if let Some(track) = playing.remove(&addr) {
            let name = if d.alias.is_empty() { d.name.unwrap_or(d.addr) } else { d.alias };
            v.push(Input { name, addr, track, cover: covers.remove(&addr) });
        }
    }
    v
}

fn var<T: RefArg + 'static>(v: T) -> Variant<Box<dyn RefArg>> {
    Variant(Box::new(v))
}

/// MPRIS metadata. Empty when nothing is playing.
fn metadata(f: &Forwarded) -> PropMap {
    let mut m = PropMap::new();
    if !f.title.is_empty() {
        m.insert("xesam:title".into(), var(f.title.clone()));
        m.insert("xesam:artist".into(), var(vec![f.artist.clone()]));
        m.insert("xesam:album".into(), var(f.album.clone()));
        if let Some(handle) = &f.cover {
            // Known only to a patched BlueZ (deploy/patch-bluez.sh); others ignore it.
            m.insert("bluez:imgHandle".into(), var(handle.clone()));
        }
    }
    m
}

type Shared = Arc<std::sync::Mutex<Forwarded>>;

/// The player object's data.
struct Obj {
    now: Shared,
    app: Arc<App>,
}

/// What BlueZ may call for the car's buttons, and whether it may.
const CAN: &[&str] = &["CanControl", "CanPlay", "CanPause", "CanGoNext", "CanGoPrevious"];
const COMMANDS: &[&str] = &["Play", "Pause", "PlayPause", "Stop", "Next", "Previous"];

/// Answer BlueZ's calls to the player object on `conn`.
fn serve(conn: &SyncConnection, now: Shared, app: Arc<App>) {
    let mut cr = Crossroads::new();
    let iface = cr.register(IF_MPRIS, |b: &mut IfaceBuilder<Obj>| {
        b.property("PlaybackStatus").get(|_, o| Ok(o.now.lock().unwrap().status.clone()));
        b.property("Metadata").get(|_, o| Ok(metadata(&o.now.lock().unwrap())));
        b.property("Position").get(|_, _| Ok(0i64));
        for can in CAN {
            b.property(*can).get(|_, _| Ok(true));
        }
        for cmd in COMMANDS {
            b.method(*cmd, (), (), move |_, o: &mut Obj, _: ()| {
                tokio::spawn(control(o.app.clone(), cmd));
                Ok(())
            });
        }
    });
    cr.insert(PLAYER_PATH, &[iface], Obj { now, app });
    conn.start_receive(
        MatchRule::new_method_call(),
        Box::new(move |msg, conn| {
            let _ = cr.handle_message(msg, conn);
            true
        }),
    );
}

async fn register(conn: &Arc<SyncConnection>, hci: &str, f: &Forwarded) -> Result<()> {
    let mut props = PropMap::new();
    props.insert("PlaybackStatus".into(), var(f.status.clone()));
    props.insert("Metadata".into(), var(metadata(f)));
    for can in CAN {
        props.insert((*can).into(), var(true));
    }
    let media = Proxy::new("org.bluez", format!("/org/bluez/{hci}"), Duration::from_secs(5), conn.clone());
    let reply: Result<(), _> = media.method_call("org.bluez.Media1", "RegisterPlayer", (DPath::from(PLAYER_PATH), props)).await;
    reply.context("registering the player with BlueZ")
}

/// Tell BlueZ what changed. A new title, artist, album or cover counts as a new track for the output.
fn announce(conn: &SyncConnection, old: &Forwarded, new: &Forwarded) {
    let mut changed = PropMap::new();
    if old.status != new.status {
        changed.insert("PlaybackStatus".into(), var(new.status.clone()));
    }
    if (&old.title, &old.artist, &old.album, &old.cover) != (&new.title, &new.artist, &new.album, &new.cover) {
        changed.insert("Metadata".into(), var(metadata(new)));
    }
    if changed.is_empty() {
        return;
    }
    let sig = PropertiesPropertiesChanged {
        interface_name: IF_MPRIS.into(),
        changed_properties: changed,
        invalidated_properties: vec![],
    };
    let _ = conn.send(sig.to_emit_message(&DPath::from(PLAYER_PATH)));
}

/// bluetoothd's bus name: a new one means it restarted. An error while it isn't running.
pub async fn bluez_owner(conn: &Arc<SyncConnection>) -> Result<String> {
    let dbus = Proxy::new("org.freedesktop.DBus", "/org/freedesktop/DBus", Duration::from_secs(2), conn.clone());
    let (owner,): (String,) =
        dbus.method_call("org.freedesktop.DBus", "GetNameOwner", ("org.bluez",)).await.context("bluetoothd is not running")?;
    Ok(owner)
}

#[derive(Default)]
struct Link {
    /// The connection the player object is served on.
    conn: Option<Arc<SyncConnection>>,
    /// bluetoothd's bus name when the player was registered. A new one means bluetoothd restarted.
    bluez: Option<String>,
}

pub fn start(app: Arc<App>) {
    tokio::spawn(async move {
        let now: Shared = Arc::default();
        let mut link = Link::default();
        // None until the first try, so the first outcome is logged either way.
        let mut last_error: Option<Option<String>> = None;
        loop {
            let f = compose(inputs(&app).await, primary(&app).await);
            let result = tick(&app, &now, &mut link, &f).await;
            let error = result.err().map(|e| format!("{e:#}"));
            if last_error.as_ref() != Some(&error) {
                match &error {
                    Some(e) => warn!("track info for the output: {e}"),
                    None => info!("track info for the output: registered on {}", app.speaker.name()),
                }
                last_error = Some(error.clone());
            }
            *STATUS.lock().unwrap() = Some(Status { registered: link.bluez.is_some(), error, now: f });
            tokio::time::sleep(TICK).await;
        }
    });
}

async fn tick(app: &Arc<App>, now: &Shared, link: &mut Link, f: &Forwarded) -> Result<()> {
    let conn = playing::system_bus().await?;
    if !link.conn.as_ref().is_some_and(|c| Arc::ptr_eq(c, &conn)) {
        serve(&conn, now.clone(), app.clone());
        *link = Link { conn: Some(conn.clone()), bluez: None };
    }
    let old = std::mem::replace(&mut *now.lock().unwrap(), f.clone());
    let bluez = bluez_owner(&conn).await.inspect_err(|_| link.bluez = None)?;
    if link.bluez.as_deref() != Some(bluez.as_str()) {
        link.bluez = None;
        register(&conn, app.speaker.name(), f).await?;
        link.bluez = Some(bluez);
    } else {
        announce(&conn, &old, f);
    }
    Ok(())
}

/// Which phone player gets the car's buttons: always the primary phone's (playing, then paused,
/// then any), whatever the other phones are doing.
fn target(players: &[playing::Player], primary: Option<Address>) -> Option<&playing::Player> {
    players.iter().filter(|p| Some(p.addr) == primary).min_by_key(|p| rank(&p.status))
}

/// The BlueZ `MediaPlayer1` method for a car button, given the target's status.
fn phone_command(cmd: &str, status: &str) -> &'static str {
    match cmd {
        "Play" => "Play",
        "Pause" => "Pause",
        "PlayPause" if rank(status) == 0 => "Pause",
        "PlayPause" => "Play",
        "Stop" => "Stop",
        "Next" => "Next",
        _ => "Previous",
    }
}

/// Pass a car button on to a phone.
async fn control(app: Arc<App>, cmd: &'static str) {
    match press(&app, cmd).await {
        Ok(sent) => info!("car pressed {cmd}: {sent}"),
        Err(e) => warn!("car pressed {cmd}: {e:#}"),
    }
}

/// Press one of the car's buttons, as the car would: "Play", "Pause", "PlayPause", "Stop", "Next"
/// or "Previous". Says what was sent to which phone.
pub async fn press(app: &App, cmd: &str) -> Result<String> {
    if !COMMANDS.contains(&cmd) {
        return Err(anyhow!("unknown button {cmd}"));
    }
    let players = playing::players_of(app.phone.name()).await?;
    let names: HashMap<Address, String> = list_devices(&app.phone, None)
        .await
        .into_iter()
        .filter_map(|d| Some((d.addr.parse().ok()?, if d.alias.is_empty() { d.name.unwrap_or(d.addr) } else { d.alias })))
        .collect();
    let primary = primary(app).await;
    let Some(p) = target(&players, primary) else {
        return Err(anyhow!(if primary.is_some() {
            "the primary phone isn't connected, or has no media player"
        } else {
            "no primary phone is chosen"
        }));
    };
    let method = phone_command(cmd, &p.status);
    let conn = playing::system_bus().await?;
    let player = Proxy::new("org.bluez", p.path.clone(), Duration::from_secs(5), conn);
    let reply: Result<(), _> = player.method_call("org.bluez.MediaPlayer1", method, ()).await;
    let name = names.get(&p.addr).cloned().unwrap_or_else(|| p.addr.to_string());
    reply.with_context(|| format!("sending {method} to {name}"))?;
    Ok(format!("sent {method} to {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(name: &str, addr: &str, title: &str, artist: Option<&str>, status: &str) -> Input {
        Input {
            name: name.into(),
            addr: addr.parse().unwrap(),
            track: playing::Track {
                title: title.into(),
                artist: artist.map(Into::into),
                album: None,
                status: status.into(),
                app: Some("Music".into()),
                cover: None,
                obex_port: None,
            },
            cover: None,
        }
    }

    fn player(addr: &str, n: u8, status: &str) -> playing::Player {
        playing::Player { addr: addr.parse().unwrap(), path: format!("/p{n}"), status: status.into() }
    }

    #[test]
    fn buttons_always_go_to_the_primary_phone() {
        let (a, c) = ("11:11:11:11:11:11", "33:33:33:33:33:33");
        let primary = Some(c.parse().unwrap());
        // Another phone playing doesn't matter. The primary's paused player goes before its stopped one.
        let ps = [player(a, 1, "playing"), player(c, 3, "stopped"), player(c, 4, "paused")];
        assert_eq!(target(&ps, primary).unwrap().path, "/p4");
        // No primary, or it isn't connected: nobody, even with another phone playing.
        assert_eq!(target(&ps, None), None);
        assert_eq!(target(&ps[..1], primary), None);
    }

    #[test]
    fn play_pause_toggles() {
        assert_eq!(phone_command("PlayPause", "playing"), "Pause");
        assert_eq!(phone_command("PlayPause", "paused"), "Play");
        assert_eq!(phone_command("Next", "playing"), "Next");
    }

    #[test]
    fn nothing_playing() {
        assert_eq!(compose(vec![], None), Forwarded::default());
        assert!(metadata(&Forwarded::default()).is_empty());
    }

    #[test]
    fn untitled_phone_counts_as_playing_but_is_not_listed() {
        let untitled = || input("Ann", "11:11:11:11:11:11", "", Some("Band"), "playing");
        assert_eq!(compose(vec![untitled()], None), Forwarded { status: "Playing".into(), ..Default::default() });
        let f = compose(vec![untitled(), input("Bob", "22:22:22:22:22:22", "Song", None, "paused")], None);
        assert_eq!((f.status.as_str(), f.title.as_str(), f.artist.as_str()), ("Playing", "Song", "Bob"));
    }

    #[test]
    fn status_is_the_primary_phones() {
        let (a, b, c) = ("11:11:11:11:11:11", "22:22:22:22:22:22", "33:33:33:33:33:33");
        let status = |primary: Option<&str>| {
            let inputs = vec![input("Ann", a, "A", None, "playing"), input("Bob", b, "B", None, "paused")];
            let f = compose(inputs, primary.map(|p| p.parse().unwrap()));
            assert_eq!(f.title, "A | B");
            f.status
        };
        assert_eq!(status(Some(b)), "Paused");
        assert_eq!(status(Some(a)), "Playing");
        // Not connected, or none chosen: any phone playing counts.
        assert_eq!(status(Some(c)), "Playing");
        assert_eq!(status(None), "Playing");
    }

    #[test]
    fn one_phone() {
        let f = compose(vec![input("Ann", "11:11:11:11:11:11", "Song", Some("Band"), "paused")], None);
        assert_eq!(f, Forwarded { status: "Paused".into(), title: "Song".into(), artist: "Band".into(), album: "Music".into(), cover: None });
    }

    #[test]
    fn cover_is_the_first_listed_phones() {
        let with = |name: &str, addr: &str, status: &str, cover: Option<&str>| Input {
            cover: cover.map(Into::into),
            ..input(name, addr, "Song", None, status)
        };
        let (a, b) = ("11:11:11:11:11:11", "22:22:22:22:22:22");
        let f = compose(vec![with("Ann", a, "paused", Some("0000001")), with("Bob", b, "playing", Some("0000002"))], None);
        assert_eq!(f.cover.as_deref(), Some("0000002"));
        assert!(metadata(&f).contains_key("bluez:imgHandle"));
        let f = compose(vec![with("Ann", a, "paused", Some("0000001")), with("Bob", b, "playing", None)], None);
        assert_eq!(f.cover, None);
        assert!(!metadata(&f).contains_key("bluez:imgHandle"));
    }

    #[test]
    fn orders_by_status_then_name_then_address() {
        let f = compose(vec![
            input("bob", "33:33:33:33:33:33", "B-paused", Some("b"), "paused"),
            input("Cat", "44:44:44:44:44:44", "C-playing", None, "playing"),
            input("ann", "22:22:22:22:22:22", "A2-playing", Some("a2"), "playing"),
            input("ann", "11:11:11:11:11:11", "A1-seeking", Some("a1"), "forward-seek"),
            input("Dan", "55:55:55:55:55:55", "D-stopped", Some("d"), "stopped"),
        ], None);
        assert_eq!(f.status, "Playing");
        assert_eq!(f.title, "A1-seeking | A2-playing | C-playing | B-paused | D-stopped");
        assert_eq!(f.artist, "a1 | a2 | Cat | b | d");
    }
}
