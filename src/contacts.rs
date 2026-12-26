//! Contacts for the car: the car reads contacts and recent calls from the mixer (PBAP), and
//! the mixer serves a copy of the phone chosen in the web UI.
//!
//! * Toward the phone, BlueZ's OBEX service (`obexd`, session bus) is a PBAP client: this module
//!   pulls the phonebook and call history from the chosen phone through the phone adapter.
//! * Toward the car, the same `obexd` is a PBAP server. Its default "dummy" backend serves vCard
//!   files from `~/phonebook/telecom/{pb,ich,och,mch,cch}/<n>.vcf`, so the copy is written there.
//!
//! The copy is refreshed when the chosen phone connects, every 30 minutes while it stays
//! connected, and from the UI. Choosing another phone, or none, deletes it. The agent lets only devices on
//! the output adapter (the car) read it: other phones can't read one phone's contacts.

use super::*;
use dbus::{
    arg::{PropMap, RefArg, Variant},
    nonblock::{stdintf::org_freedesktop_dbus::Properties, Proxy, SyncConnection},
    Path as DPath,
};

pub const OBEX: &str = "org.bluez.obex";
pub const OBEX_PATH: &str = "/org/bluez/obex";
pub const IF_CLIENT: &str = "org.bluez.obex.Client1";
const IF_PBAP: &str = "org.bluez.obex.PhonebookAccess1";
const IF_TRANSFER: &str = "org.bluez.obex.Transfer1";
/// PBAP server (PSE) service class.
pub const PBAP_PSE: Uuid = Uuid::from_u128(0x0000112f_0000_1000_8000_00805f9b34fb);
/// Phonebook and call history folders: all, incoming, outgoing, missed, combined calls.
pub const FOLDERS: &[&str] = &["pb", "ich", "och", "mch", "cch"];
const REFRESH: Duration = Duration::from_secs(30 * 60);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Default, Clone, Serialize)]
pub struct Status {
    pub syncing: bool,
    /// Seconds since the Unix epoch of the last good copy.
    pub synced_at: Option<u64>,
    pub contacts: usize,
    pub calls: usize,
    pub error: Option<String>,
    #[serde(skip)]
    last_try: Option<Instant>,
    /// The phone the copy came from, and whether it was connected at the last check.
    #[serde(skip)]
    source: Option<Address>,
    #[serde(skip)]
    was_connected: bool,
}

static STATUS: std::sync::Mutex<Option<Status>> = std::sync::Mutex::new(None);

pub fn status() -> Status {
    STATUS.lock().unwrap().clone().unwrap_or_default()
}

fn with_status<T>(f: impl FnOnce(&mut Status) -> T) -> T {
    f(STATUS.lock().unwrap().get_or_insert_with(Status::default))
}

pub fn root() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join("phonebook")
}

/// Delete the copy (another phone, or none, is chosen). Change `contacts_phone` first: a copy
/// still running checks it before installing.
pub async fn clear() {
    with_status(|s| *s = Status::default());
    match tokio::fs::remove_dir_all(root()).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => warn!("contacts: could not remove the copy: {e}"),
        _ => info!("contacts: copy removed"),
    }
}

/// Called every few seconds: start a copy when the chosen phone has just connected, when the
/// copy is older than 30 minutes, or when `now` is set (from the UI).
pub async fn tick(app: &Arc<App>, now: bool) {
    let Some(phone) = app.persisted.lock().await.contacts_phone.as_deref().and_then(|s| s.parse::<Address>().ok()) else {
        return;
    };
    let connected = match app.phone.device(phone) {
        Ok(d) => d.is_connected().await.unwrap_or(false),
        Err(_) => false,
    };
    let due = with_status(|s| {
        let just_connected = connected && !s.was_connected;
        s.was_connected = connected;
        if s.source != Some(phone) {
            *s = Status { was_connected: connected, ..Default::default() };
            s.source = Some(phone);
        }
        let stale = s.last_try.is_none_or(|t| t.elapsed() > REFRESH);
        let go = !s.syncing && connected && (now || just_connected || stale);
        if go {
            s.syncing = true;
            s.last_try = Some(Instant::now());
        }
        go
    });
    if now && !connected {
        with_status(|s| s.error = Some("the phone isn't connected".into()));
    }
    if !due {
        return;
    }
    let adapter = app.phone.address().await.ok();
    let app = app.clone();
    tokio::spawn(async move {
        let r = copy_from(phone, adapter, &app.persisted).await;
        with_status(|s| {
            if s.source != Some(phone) {
                return; // another phone was chosen meanwhile: this isn't its status
            }
            s.syncing = false;
            match r {
                Ok((contacts, calls)) => {
                    s.contacts = contacts;
                    s.calls = calls;
                    s.error = None;
                    s.synced_at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs());
                    info!("contacts: copied {contacts} contacts and {calls} calls from {phone}");
                }
                Err(e) => {
                    warn!("contacts: copying from {phone}: {e:#}");
                    s.error = Some(format!("{e:#}"));
                }
            }
        });
    });
}

pub async fn session_bus() -> Result<Arc<SyncConnection>> {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        return Err(anyhow!("no session bus (DBUS_SESSION_BUS_ADDRESS); obexd runs there"));
    }
    let (res, conn) = dbus_tokio::connection::new_session_sync().context("connecting to the session bus")?;
    tokio::spawn(async move {
        let _ = res.await;
    });
    Ok(conn)
}

/// Pull every folder from the phone and swap the new copy in, if the phone is still the one
/// chosen. Returns (contacts, calls).
async fn copy_from(phone: Address, adapter: Option<Address>, persisted: &Mutex<Persisted>) -> Result<(usize, usize)> {
    // One copy at a time: they share the temporary folder.
    static COPYING: Mutex<()> = Mutex::const_new(());
    let _one = COPYING.lock().await;
    let conn = session_bus().await?;
    let client = Proxy::new(OBEX, OBEX_PATH, Duration::from_secs(30), conn.clone());
    let mut args = PropMap::new();
    args.insert("Target".into(), Variant(Box::new("pbap".to_string()) as Box<dyn RefArg>));
    if let Some(a) = adapter {
        args.insert("Source".into(), Variant(Box::new(a.to_string()) as Box<dyn RefArg>));
    }
    let (session,): (DPath<'static>,) = client
        .method_call(IF_CLIENT, "CreateSession", (phone.to_string(), args))
        .await
        .context("opening a phonebook session (is obexd installed? on an iPhone, turn on Sync Contacts for the mixer; on Android, allow contact sharing)")?;

    let tmp = root().with_extension("new");
    let _ = tokio::fs::remove_dir_all(&tmp).await;
    let result = async {
        let pb = Proxy::new(OBEX, session.clone(), Duration::from_secs(30), conn.clone());
        // Recent calls: the combined list if the phone has one, else the sum of the others.
        let (mut contacts, mut combined, mut separate) = (0, None, 0);
        for folder in FOLDERS {
            let dir = tmp.join("telecom").join(folder);
            tokio::fs::create_dir_all(&dir).await?;
            match pull(&pb, &conn, folder, &tmp).await {
                Ok(cards) => {
                    // The phonebook's card 0 is the owner's card; call history entries start at 1.
                    let first = if *folder == "pb" { 0 } else { 1 };
                    for (i, card) in cards.iter().enumerate() {
                        tokio::fs::write(dir.join(format!("{}.vcf", i + first)), card).await?;
                    }
                    if *folder == "pb" {
                        contacts = cards.len().saturating_sub(1);
                    } else if *folder == "cch" {
                        combined = Some(cards.len());
                    } else {
                        separate += cards.len();
                    }
                }
                // Contacts are required; some phones don't share call history.
                Err(e) if *folder == "pb" => return Err(e.context("reading contacts")),
                Err(e) => info!("contacts: no {folder} from {phone}: {e:#}"),
            }
        }
        Ok::<_, anyhow::Error>((contacts, combined.unwrap_or(separate)))
    }
    .await;
    let _: Result<(), _> = client.method_call(IF_CLIENT, "RemoveSession", (session,)).await;
    let counts = match result {
        Ok(c) => c,
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&tmp).await;
            return Err(e);
        }
    };

    // Swap the new copy in. The settings stay locked meanwhile, so the choice can't change between
    // the check and the swap; whoever changes it deletes the copy afterwards.
    let settings = persisted.lock().await;
    if settings.contacts_phone != Some(phone.to_string()) {
        drop(settings);
        let _ = tokio::fs::remove_dir_all(&tmp).await;
        return Err(anyhow!("no longer the phone chosen for contacts; copy discarded"));
    }
    let live = root();
    let old = live.with_extension("old");
    let _ = tokio::fs::remove_dir_all(&old).await;
    let _ = tokio::fs::rename(&live, &old).await;
    tokio::fs::rename(&tmp, &live).await.context("installing the new copy")?;
    drop(settings);
    let _ = tokio::fs::remove_dir_all(&old).await;
    Ok(counts)
}

/// Pull one folder into a file and split it into vCards.
async fn pull(pb: &Proxy<'_, Arc<SyncConnection>>, conn: &Arc<SyncConnection>, folder: &str, tmp: &std::path::Path) -> Result<Vec<String>> {
    let () = pb.method_call(IF_PBAP, "Select", ("int", folder)).await.context("Select")?;
    let file = tmp.join(format!("{folder}.download.vcf"));
    let (transfer, _): (DPath<'static>, PropMap) =
        pb.method_call(IF_PBAP, "PullAll", (file.to_string_lossy().to_string(), PropMap::new())).await.context("PullAll")?;
    finish(conn, transfer, TRANSFER_TIMEOUT).await?;
    let text = tokio::fs::read_to_string(&file).await.context("reading the downloaded vCards")?;
    let _ = tokio::fs::remove_file(&file).await;
    Ok(split_vcards(&text))
}

/// Wait for an obexd transfer to end.
pub async fn finish(conn: &Arc<SyncConnection>, transfer: DPath<'static>, timeout: Duration) -> Result<()> {
    let t = Proxy::new(OBEX, transfer, Duration::from_secs(10), conn.clone());
    let start = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(300)).await;
        // The transfer object goes away once it completes.
        match t.get::<String>(IF_TRANSFER, "Status").await {
            Ok(s) if s == "complete" => return Ok(()),
            Ok(s) if s == "error" => return Err(anyhow!("transfer failed")),
            Ok(_) => {}
            Err(_) => return Ok(()),
        }
        if start.elapsed() > timeout {
            return Err(anyhow!("transfer timed out"));
        }
    }
}

/// Split a vCard stream into cards, each ending with END:VCARD and CRLF line endings.
fn split_vcards(text: &str) -> Vec<String> {
    let mut cards = Vec::new();
    let mut cur = String::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if cur.is_empty() && !line.eq_ignore_ascii_case("BEGIN:VCARD") {
            continue;
        }
        cur.push_str(line);
        cur.push_str("\r\n");
        if line.eq_ignore_ascii_case("END:VCARD") {
            cards.push(std::mem::take(&mut cur));
        }
    }
    cards
}

#[cfg(test)]
mod tests {
    /// Run by tests/contacts/run.sh, against a mock obexd.
    #[tokio::test]
    #[ignore]
    async fn copies_from_mock_obexd() {
        let phone: super::Address = "00:00:00:00:00:0A".parse().unwrap();
        let chosen = |p: Option<super::Address>| {
            super::Mutex::new(super::Persisted { contacts_phone: p.map(|a| a.to_string()), ..Default::default() })
        };
        let settings = chosen(Some(phone));
        let (contacts, calls) = super::copy_from(phone, None, &settings).await.unwrap();
        assert_eq!((contacts, calls), (2, 1));
        let pb = super::root().join("telecom");
        assert!(pb.join("pb/0.vcf").exists() && pb.join("pb/2.vcf").exists() && !pb.join("pb/3.vcf").exists());
        assert!(pb.join("mch/1.vcf").exists() && pb.join("ich").is_dir());
        // A second copy replaces the first.
        super::copy_from(phone, None, &settings).await.unwrap();
        assert!(!super::root().with_extension("new").exists() && !super::root().with_extension("old").exists());
        // A copy that ends after another phone, or none, was chosen isn't installed.
        std::fs::rename(super::root(), super::root().with_extension("kept")).unwrap();
        for other in [None, Some("00:00:00:00:00:0B".parse().unwrap())] {
            assert!(super::copy_from(phone, None, &chosen(other)).await.is_err());
            assert!(!super::root().exists() && !super::root().with_extension("new").exists());
        }
        std::fs::rename(super::root().with_extension("kept"), super::root()).unwrap();
    }

    #[test]
    fn splits_vcards() {
        let t = "junk\r\nBEGIN:VCARD\r\nVERSION:2.1\r\nN:;Owner\r\nEND:VCARD\nBEGIN:VCARD\nVERSION:2.1\nFN:A\nTEL:123\nEND:VCARD\n";
        let c = super::split_vcards(t);
        assert_eq!(c.len(), 2);
        assert_eq!(c[1], "BEGIN:VCARD\r\nVERSION:2.1\r\nFN:A\r\nTEL:123\r\nEND:VCARD\r\n");
    }
}
