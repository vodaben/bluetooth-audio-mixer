//! What each phone is playing.
//!
//! When a phone's music link comes up, BlueZ also connects AVRCP, with the mixer as the
//! controller. The phone then sends the track's title, artist and album and whether it is
//! playing, and BlueZ shows each of the phone's players as an `org.bluez.MediaPlayer1` object
//! under the device, e.g. `/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/avrcp/player0` (older BlueZ
//! leaves out `avrcp/`). Its `Device` property names the phone. This module reads them.

use super::*;
use dbus::{
    arg::{PropMap, RefArg},
    nonblock::{stdintf::org_freedesktop_dbus::ObjectManager, Proxy, SyncConnection},
};

const IF_PLAYER: &str = "org.bluez.MediaPlayer1";

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Track {
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    /// "playing", "paused", "stopped", "forward-seek", "reverse-seek" or "error".
    pub status: String,
    /// The player's name as the phone gives it, e.g. "Spotify" or "Music". Not every phone sends it.
    pub app: Option<String>,
    /// The phone's handle for the cover, while a cover art session is open with it.
    #[serde(skip)]
    pub cover: Option<String>,
    /// Where the phone serves cover art, if it does.
    #[serde(skip)]
    pub obex_port: Option<u16>,
}

static BUS: Mutex<Option<Arc<SyncConnection>>> = Mutex::const_new(None);

pub async fn system_bus() -> Result<Arc<SyncConnection>> {
    let mut bus = BUS.lock().await;
    if let Some(c) = bus.as_ref() {
        return Ok(c.clone());
    }
    let (res, conn) = dbus_tokio::connection::new_system_sync().context("connecting to the system bus")?;
    tokio::spawn(async move {
        let _ = res.await;
        *BUS.lock().await = None; // lost the bus: connect again next time
    });
    *bus = Some(conn.clone());
    Ok(conn)
}

/// What each phone on adapter `hci` is playing, by address. A phone that sends no track is left out.
pub async fn now_playing(hci: &str) -> HashMap<Address, Track> {
    match players(hci).await {
        Ok(p) => pick(p),
        Err(e) => {
            tracing::debug!("now playing: {e:#}");
            HashMap::new()
        }
    }
}

async fn players(hci: &str) -> Result<Vec<(Address, Track)>> {
    let conn = system_bus().await?;
    let root = Proxy::new("org.bluez", "/", Duration::from_secs(2), conn);
    let objects = root.get_managed_objects().await.context("listing BlueZ objects")?;
    Ok(objects
        .iter()
        .filter_map(|(_, ifaces)| {
            let props = ifaces.get(IF_PLAYER)?;
            Some((device_addr(&string(&*props.get("Device")?.0)?, hci)?, track(props)?))
        })
        .collect())
}

/// A phone's player, for passing the car's buttons on to it.
#[derive(Clone, Debug, PartialEq)]
pub struct Player {
    pub addr: Address,
    pub path: String,
    pub status: String,
}

/// Every player of the phones on adapter `hci`, with or without a track.
pub async fn players_of(hci: &str) -> Result<Vec<Player>> {
    let conn = system_bus().await?;
    let root = Proxy::new("org.bluez", "/", Duration::from_secs(2), conn);
    let objects = root.get_managed_objects().await.context("listing BlueZ objects")?;
    Ok(objects
        .iter()
        .filter_map(|(path, ifaces)| {
            let props = ifaces.get(IF_PLAYER)?;
            Some(Player {
                addr: device_addr(&string(&*props.get("Device")?.0)?, hci)?,
                path: path.to_string(),
                status: props.get("Status").and_then(|v| string(&*v.0)).unwrap_or_else(|| "stopped".into()),
            })
        })
        .collect())
}

/// The address of a device object, if it is under adapter `hci`.
fn device_addr(path: &str, hci: &str) -> Option<Address> {
    let dev = path.strip_prefix("/org/bluez/")?.strip_prefix(hci)?.strip_prefix("/dev_")?;
    dev.replace('_', ":").parse().ok()
}

/// Look through any variant wrapping.
fn inner(mut v: &dyn RefArg) -> &dyn RefArg {
    while v.signature().to_string() == "v" {
        match v.as_iter().and_then(|mut i| i.next()) {
            Some(x) => v = x,
            None => break,
        }
    }
    v
}

fn string(v: &dyn RefArg) -> Option<String> {
    inner(v).as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// A track field. Some phones send the words "Not Provided" for one they have no value for.
fn field(v: &dyn RefArg) -> Option<String> {
    string(v).filter(|s| !s.eq_ignore_ascii_case("not provided"))
}

fn track(props: &PropMap) -> Option<Track> {
    let (mut title, mut artist, mut album, mut cover) = (None, None, None, None);
    let mut it = inner(&*props.get("Track")?.0).as_iter()?;
    while let (Some(k), Some(v)) = (it.next(), it.next()) {
        match k.as_str() {
            Some("Title") => title = field(v),
            Some("Artist") => artist = field(v),
            Some("Album") => album = field(v),
            Some("ImgHandle") => cover = string(v),
            _ => {}
        }
    }
    Some(Track {
        title: title.unwrap_or_default(),
        artist,
        album,
        status: props.get("Status").and_then(|v| string(&*v.0)).unwrap_or_else(|| "stopped".into()),
        app: props.get("Name").and_then(|v| string(&*v.0)),
        cover,
        obex_port: props.get("ObexPort").and_then(|v| inner(&*v.0).as_u64()?.try_into().ok()),
    })
}

/// One track per phone. A phone can have several players (one per app); the one playing wins, and
/// if that one has no title, the title stays empty rather than being another app's old track.
fn pick(players: Vec<(Address, Track)>) -> HashMap<Address, Track> {
    let mut out: HashMap<Address, Track> = HashMap::new();
    for (addr, t) in players {
        match out.get(&addr) {
            Some(have) if have.status == "playing" || (t.status != "playing" && !have.title.is_empty()) => {}
            _ => {
                out.insert(addr, t);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(title: &str, status: &str) -> Track {
        Track { title: title.into(), artist: None, album: None, status: status.into(), app: None, cover: None, obex_port: None }
    }

    #[test]
    fn device_paths() {
        let a: Address = "AA:BB:CC:DD:EE:FF".parse().unwrap();
        assert_eq!(device_addr("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF", "hci0"), Some(a));
        assert_eq!(device_addr("/org/bluez/hci1/dev_AA_BB_CC_DD_EE_FF", "hci0"), None);
        assert_eq!(device_addr("/org/bluez/hci10/dev_AA_BB_CC_DD_EE_FF", "hci1"), None);
        assert_eq!(device_addr("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/avrcp/player0", "hci0"), None);
    }

    /// Properties as BlueZ sends them, decoded from a real D-Bus message the way
    /// `get_managed_objects` decodes them.
    #[test]
    fn reads_track_from_message() {
        use dbus::arg::Variant;
        let v = |x: Box<dyn RefArg>| Variant(x);
        let mut meta = PropMap::new();
        meta.insert("Title".into(), v(Box::new("Song".to_string())));
        meta.insert("Artist".into(), v(Box::new("Band".to_string())));
        meta.insert("Album".into(), v(Box::new(" ".to_string())));
        meta.insert("Duration".into(), v(Box::new(215_000u32)));
        meta.insert("ImgHandle".into(), v(Box::new("0000042".to_string())));
        let mut props = PropMap::new();
        props.insert("Track".into(), v(Box::new(meta)));
        props.insert("Status".into(), v(Box::new("playing".to_string())));
        props.insert("Name".into(), v(Box::new("Music".to_string())));
        props.insert("ObexPort".into(), v(Box::new(0x1021u16)));
        props.insert("Device".into(), v(Box::new(dbus::Path::from("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF"))));
        let msg = dbus::Message::new_method_call("a.b", "/", "a.b", "c").unwrap().append1(props);
        let got: PropMap = msg.read1().unwrap();
        assert_eq!(string(&*got["Device"].0).and_then(|d| device_addr(&d, "hci0")), "AA:BB:CC:DD:EE:FF".parse().ok());
        assert_eq!(
            track(&got),
            Some(Track {
                title: "Song".into(),
                artist: Some("Band".into()),
                album: None,
                status: "playing".into(),
                app: Some("Music".into()),
                cover: Some("0000042".into()),
                obex_port: Some(0x1021),
            })
        );

        let mut untitled = PropMap::new();
        untitled.insert("Track".into(), v(Box::new(PropMap::new())));
        assert_eq!(track(&untitled).unwrap().title, "");

        for (title, artist, want) in [("Not Provided", "Band", ("", Some("Band"))), ("Song", "Not Provided", ("Song", None))] {
            let mut meta = PropMap::new();
            meta.insert("Title".into(), v(Box::new(title.to_string())));
            meta.insert("Artist".into(), v(Box::new(artist.to_string())));
            let mut props = PropMap::new();
            props.insert("Track".into(), v(Box::new(meta)));
            let msg = dbus::Message::new_method_call("a.b", "/", "a.b", "c").unwrap().append1(props);
            let got = track(&msg.read1().unwrap()).unwrap();
            assert_eq!((got.title.as_str(), got.artist.as_deref()), want);
        }
    }

    #[test]
    fn playing_player_wins() {
        let a: Address = "AA:BB:CC:DD:EE:FF".parse().unwrap();
        let b: Address = "11:22:33:44:55:66".parse().unwrap();
        let got = pick(vec![(a, t("old", "paused")), (a, t("now", "playing")), (a, t("other", "stopped")), (b, t("b", "paused"))]);
        assert_eq!(got[&a].title, "now");
        assert_eq!(got[&b].title, "b");
        // An untitled playing player wins, in either order; an untitled idle one doesn't.
        assert_eq!(pick(vec![(a, t("old", "paused")), (a, t("", "playing"))])[&a], t("", "playing"));
        assert_eq!(pick(vec![(a, t("", "playing")), (a, t("old", "paused"))])[&a], t("", "playing"));
        assert_eq!(pick(vec![(a, t("", "stopped")), (a, t("old", "paused"))])[&a].title, "old");
    }
}
