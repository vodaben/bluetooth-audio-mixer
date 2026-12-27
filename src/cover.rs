//! Cover art for the car.
//!
//! AVRCP carries only a short image handle with each track. The picture itself is fetched over a
//! separate link, BIP (Basic Imaging Profile, over OBEX), and a handle holds only while that link
//! is up. So there are two links:
//!
//! * From the phone: `obexd` is the BIP client. The mixer keeps a session open with each phone
//!   that offers cover art, which makes the phone send handles, and downloads each new picture.
//! * To the car: the mixer is the BIP server. The car connects to `PSM` and asks for the picture
//!   by the handle `forward.rs` sent with the track.
//!
//! Both need a patched bluetoothd (deploy/patch-bluez.sh): BlueZ doesn't tell the car there is
//! cover art, and drops the handle. Without the patch the car never connects, and nothing here runs.

use std::{
    collections::VecDeque,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

use bluer::{
    l2cap::{Security, SecurityLevel, Socket, SocketAddr, Stream},
    AddressType,
};
use dbus::{
    arg::{PropMap, RefArg, Variant},
    nonblock::{stdintf::org_freedesktop_dbus::Properties, Proxy, SyncConnection},
    Path as DPath,
};

use super::*;
use contacts::{IF_CLIENT, OBEX, OBEX_PATH};
use pbap::{header_u32, unicode, Session, BAD_REQUEST, H_TYPE, NOT_FOUND, OUR_MAX};

/// Where the car connects for pictures. The same number is in deploy/bluez-cover-art.patch.
const PSM: u16 = 0x1201;
/// BIP's OBEX target for AVRCP cover art.
pub const TARGET: [u8; 16] = [0x71, 0x63, 0xdd, 0x54, 0x4a, 0x7e, 0x11, 0xe2, 0xb4, 0x7c, 0x00, 0x50, 0xc2, 0x49, 0x00, 0x48];
const IF_IMAGE: &str = "org.bluez.obex.Image1";
const IF_SESSION: &str = "org.bluez.obex.Session1";
const H_IMG_HANDLE: u8 = 0x30;
const H_LENGTH: u8 = 0xc3;
/// Pictures kept, so the car can still fetch the last few tracks'.
const KEEP: usize = 8;
const POLL: Duration = Duration::from_secs(1);
const RETRY: Duration = Duration::from_secs(60);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15);

/// A phone that offers cover art.
struct Phone {
    /// Tells this connection of the phone from an earlier one, whose task may still be ending.
    id: u64,
    /// The current track's handle, as the phone names it.
    wants: Option<String>,
    /// The last picture downloaded: the phone's handle and ours.
    have: Option<(String, String)>,
}

#[derive(Default)]
struct State {
    phones: HashMap<Address, Phone>,
    /// Our handle and the JPEG, newest last.
    images: VecDeque<(String, Vec<u8>)>,
    last_id: u64,
    last_handle: u32,
}

impl State {
    /// Keep a picture under a new handle: seven digits, as BIP wants.
    fn add(&mut self, jpeg: Vec<u8>) -> String {
        self.last_handle = self.last_handle % 9_999_999 + 1;
        let handle = format!("{:07}", self.last_handle);
        self.images.push_back((handle.clone(), jpeg));
        if self.images.len() > KEEP {
            self.images.pop_front();
        }
        handle
    }
}

static STATE: std::sync::LazyLock<std::sync::Mutex<State>> = std::sync::LazyLock::new(Default::default);
/// Cover art links the car has open.
static CAR_LINKS: AtomicUsize = AtomicUsize::new(0);

/// Note what each connected phone is playing (every tick). Returns the handle to send the car for
/// each phone whose current picture is here; none while the car has no cover art link.
pub fn update(adapter: Address, playing: &HashMap<Address, playing::Track>) -> HashMap<Address, String> {
    let mut s = STATE.lock().unwrap();
    s.phones.retain(|a, _| playing.get(a).is_some_and(|t| t.obex_port.is_some()));
    for (&addr, track) in playing {
        let Some(port) = track.obex_port else { continue };
        if let Some(p) = s.phones.get_mut(&addr) {
            p.wants = track.cover.clone();
            continue;
        }
        s.last_id += 1;
        let id = s.last_id;
        s.phones.insert(addr, Phone { id, wants: track.cover.clone(), have: None });
        tokio::spawn(follow(adapter, addr, port, id));
    }
    if CAR_LINKS.load(Ordering::Relaxed) == 0 {
        return HashMap::new();
    }
    s.phones
        .iter()
        .filter_map(|(a, p)| {
            let (theirs, ours) = p.have.as_ref()?;
            (p.wants.as_ref() == Some(theirs)).then(|| (*a, ours.clone()))
        })
        .collect()
}

// ───────────────────────────── from the phone ─────────────────────────────

/// Run `f` on the phone's entry, if this is still the same connection of it.
fn with_phone<T>(addr: Address, id: u64, f: impl FnOnce(&mut Phone) -> T) -> Option<T> {
    STATE.lock().unwrap().phones.get_mut(&addr).filter(|p| p.id == id).map(f)
}

/// Keep a cover art session with a phone and download its pictures, until the phone goes away.
async fn follow(adapter: Address, addr: Address, port: u16, id: u64) {
    let mut last_error = String::new();
    while with_phone(addr, id, |p| p.have = None).is_some() {
        if let Err(e) = session(adapter, addr, port, id).await {
            let e = format!("{e:#}");
            if e != last_error {
                info!("cover art: {addr}: {e}");
                last_error = e;
            }
        }
        tokio::time::sleep(RETRY).await;
    }
}

/// One session bus connection for all sessions: obexd ends a session when its owner's goes.
async fn session_bus() -> Result<Arc<SyncConnection>> {
    static BUS: tokio::sync::OnceCell<Arc<SyncConnection>> = tokio::sync::OnceCell::const_new();
    BUS.get_or_try_init(contacts::session_bus).await.cloned()
}

async fn session(adapter: Address, addr: Address, port: u16, id: u64) -> Result<()> {
    let conn = session_bus().await?;
    let client = Proxy::new(OBEX, OBEX_PATH, Duration::from_secs(30), conn.clone());
    let mut args = PropMap::new();
    args.insert("Target".into(), Variant(Box::new("bip-avrcp".to_string()) as Box<dyn RefArg>));
    args.insert("Source".into(), Variant(Box::new(adapter.to_string()) as Box<dyn RefArg>));
    args.insert("PSM".into(), Variant(Box::new(port) as Box<dyn RefArg>));
    let (path,): (DPath<'static>,) = client
        .method_call(IF_CLIENT, "CreateSession", (addr.to_string(), args))
        .await
        .context("opening a cover art session (is obexd running?)")?;
    info!("cover art: connected to {addr}");
    let result = download_new(&conn, &path, addr, id).await;
    let _: Result<(), _> = client.method_call(IF_CLIENT, "RemoveSession", (path,)).await;
    result
}

/// Download each new picture. Ends when the phone goes away (Ok) or the session does (Err).
async fn download_new(conn: &Arc<SyncConnection>, path: &DPath<'static>, addr: Address, id: u64) -> Result<()> {
    let session = Proxy::new(OBEX, path.clone(), Duration::from_secs(10), conn.clone());
    let file = contacts::root().with_extension(format!("cover-{}", addr.to_string().replace(':', "")));
    let mut failed = None;
    while let Some((wants, have)) = with_phone(addr, id, |p| (p.wants.clone(), p.have.as_ref().map(|h| h.0.clone()))) {
        let new = wants.filter(|w| Some(w) != have.as_ref() && Some(w) != failed.as_ref());
        match new {
            // Nobody to show it to while the car has no cover art link.
            Some(handle) if CAR_LINKS.load(Ordering::Relaxed) > 0 => match download(conn, &session, &handle, &file).await {
                Ok(jpeg) => {
                    let mut s = STATE.lock().unwrap();
                    let ours = s.add(jpeg);
                    if let Some(p) = s.phones.get_mut(&addr).filter(|p| p.id == id) {
                        p.have = Some((handle, ours));
                    }
                }
                Err(e) => {
                    info!("cover art: no picture from {addr}: {e:#}");
                    failed = Some(handle);
                }
            },
            _ => {
                let _: String = session.get(IF_SESSION, "Destination").await.context("the phone closed the session")?;
            }
        }
        tokio::time::sleep(POLL).await;
    }
    Ok(())
}

// shortcut: always the 200x200 JPEG thumbnail every phone must offer, add the full picture (and
// scaling it for the thumbnail request) if it looks too coarse on the car's screen.
async fn download(conn: &Arc<SyncConnection>, session: &Proxy<'_, Arc<SyncConnection>>, handle: &str, file: &Path) -> Result<Vec<u8>> {
    let _ = tokio::fs::remove_file(file).await;
    let (transfer, _): (DPath<'static>, PropMap) =
        session.method_call(IF_IMAGE, "GetThumbnail", (file.to_string_lossy().to_string(), handle)).await.context("GetThumbnail")?;
    let done = contacts::finish(conn, transfer, DOWNLOAD_TIMEOUT).await;
    let jpeg = tokio::fs::read(file).await;
    let _ = tokio::fs::remove_file(file).await;
    done?;
    let jpeg = jpeg.context("reading the picture")?;
    if !jpeg.starts_with(&[0xff, 0xd8]) {
        return Err(anyhow!("not a JPEG ({} bytes)", jpeg.len()));
    }
    Ok(jpeg)
}

// ───────────────────────────── to the car ─────────────────────────────

/// Serve pictures to the car. A failure leaves everything else working.
pub fn start(app: Arc<App>) -> Result<()> {
    let socket = Socket::<Stream>::new_stream()?;
    // On any adapter: only the output is let in below.
    socket.bind(SocketAddr::new(Address::any(), AddressType::BrEdr, PSM)).context("cover art socket")?;
    socket.set_security(Security { level: SecurityLevel::Medium, key_size: 0 })?;
    socket.set_recv_mtu(OUR_MAX)?;
    let listener = socket.listen(2)?;
    tokio::spawn(async move {
        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(c) => c,
                Err(e) => {
                    warn!("cover art: accepting the car's request: {e}");
                    tokio::time::sleep(RETRY).await;
                    continue;
                }
            };
            if app.output().await != Some(peer.addr) {
                info!("cover art: refusing {}: it isn't the car", peer.addr);
                continue;
            }
            tokio::spawn(async move {
                // One OBEX packet per write, and the kernel refuses a write above the link's MTU.
                let mtu = stream.as_ref().send_mtu().unwrap_or(672);
                let (rd, mut wr) = stream.into_split();
                info!("cover art: the car {} connected", peer.addr);
                CAR_LINKS.fetch_add(1, Ordering::Relaxed);
                let result = Session::for_covers(mtu).run(rd, &mut wr).await;
                CAR_LINKS.fetch_sub(1, Ordering::Relaxed);
                match result {
                    Ok(()) => info!("cover art: the car {} disconnected", peer.addr),
                    Err(e) => info!("cover art: the car {} disconnected: {e:#}", peer.addr),
                }
            });
        }
    });
    Ok(())
}

/// A GET from the car: the body and the headers to send before it.
pub fn get(headers: &[(u8, Vec<u8>)]) -> std::result::Result<(Vec<u8>, Vec<u8>), u8> {
    let find = |h: u8| headers.iter().find(|(k, _)| *k == h).map(|(_, v)| v.as_slice());
    let kind = find(H_TYPE).map(|v| String::from_utf8_lossy(v).trim_end_matches('\0').to_string()).ok_or(BAD_REQUEST)?;
    let handle = find(H_IMG_HANDLE).map(unicode).ok_or(BAD_REQUEST)?;
    let s = STATE.lock().unwrap();
    let (_, jpeg) = s.images.iter().find(|(h, _)| *h == handle).ok_or(NOT_FOUND)?;
    match kind.as_str() {
        "x-bt/img-properties" => {
            let xml = format!(
                "<image-properties version=\"1.0\" handle=\"{handle}\">\r\n<native encoding=\"JPEG\" pixel=\"200*200\" size=\"{}\"/>\r\n</image-properties>\r\n",
                jpeg.len()
            );
            Ok((xml.into_bytes(), Vec::new()))
        }
        // There is one version of each picture, so the car gets it whichever it asks for.
        "x-bt/img-img" | "x-bt/img-thm" => Ok((jpeg.clone(), header_u32(H_LENGTH, jpeg.len() as u32))),
        _ => Err(BAD_REQUEST),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Keep a picture, as a download would. Returns its handle.
    pub fn add(jpeg: Vec<u8>) -> String {
        STATE.lock().unwrap().add(jpeg)
    }

    #[test]
    fn handles_are_seven_digits_and_old_pictures_go() {
        let mut s = State { last_handle: 9_999_998, ..Default::default() };
        assert_eq!((s.add(vec![1]), s.add(vec![2])), ("9999999".into(), "0000001".into()));
        for _ in 0..KEEP {
            s.add(vec![3]);
        }
        assert_eq!(s.images.len(), KEEP);
        assert!(s.images.iter().all(|(_, j)| j == &[3]));
    }

    /// Run by tests/cover/run.sh, against a mock obexd.
    #[tokio::test]
    #[ignore]
    async fn downloads_from_mock_obexd() {
        let phone: Address = "00:00:00:00:00:0A".parse().unwrap();
        let track = |cover: Option<&str>, port| playing::Track {
            title: "Song".into(),
            artist: None,
            album: None,
            status: "playing".into(),
            app: None,
            cover: cover.map(Into::into),
            obex_port: port,
        };
        let tick = |cover, port| update(Address::any(), &HashMap::from([(phone, track(cover, port))]));
        let settle = || tokio::time::sleep(Duration::from_millis(2500));

        // No download, and no handle, until the car has its link.
        assert!(tick(Some("0000042"), Some(0x1021)).is_empty());
        settle().await;
        assert!(STATE.lock().unwrap().images.is_empty());
        CAR_LINKS.store(1, Ordering::Relaxed);
        settle().await;
        let first = tick(Some("0000042"), Some(0x1021))[&phone].clone();
        assert_eq!(STATE.lock().unwrap().images.back().unwrap().1, b"\xff\xd8 0000042");

        // A new track has no handle until its own picture is here; a failed one never gets any.
        assert!(tick(Some("0000043"), Some(0x1021)).is_empty());
        settle().await;
        assert_ne!(tick(Some("0000043"), Some(0x1021))[&phone], first);
        assert!(tick(Some("bad"), Some(0x1021)).is_empty());
        settle().await;
        assert!(tick(Some("bad"), Some(0x1021)).is_empty());

        // The phone goes: the session is closed.
        assert!(tick(None, None).is_empty());
        settle().await;
    }
}
