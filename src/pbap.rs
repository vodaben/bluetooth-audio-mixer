//! The car reads contacts and recent calls from the mixer (PBAP server), served from the copy
//! `contacts.rs` keeps of the chosen phone.
//!
//! BlueZ's `obexd` has a PBAP server, but its phonebook backend is chosen when it is built, and
//! Ubuntu's serves the Evolution address book: the copy would never reach the car, and recent
//! calls not at all. So obexd runs with `-P pbap` (it still pulls from the phone, as a client),
//! and this module answers the car itself: a small OBEX server over the connection BlueZ hands
//! it, RFCOMM or L2CAP.
//!
//! Supported: downloading a whole list (`x-bt/phonebook`, e.g. `telecom/pb.vcf`), and browsing
//! (`SetPhonebook`, `x-bt/vcard-listing` with search, `x-bt/vcard`), for the contacts (`pb`) and
//! the incoming, outgoing, missed and combined call lists (`ich`, `och`, `mch`, `cch`).

use std::collections::BTreeMap;

use bluer::rfcomm::{Profile, ReqError as LinkRefused};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::*;
use contacts::FOLDERS;

/// PBAP's OBEX target.
const TARGET: [u8; 16] = [0x79, 0x61, 0x35, 0xf0, 0xf0, 0xc5, 0x11, 0xd8, 0x09, 0x66, 0x08, 0x00, 0x20, 0x0c, 0x9a, 0x66];
/// Largest OBEX packet we take.
pub const OUR_MAX: u16 = 0x2000;
const CONNECTION_ID: u32 = 1;

// OBEX opcodes (final bit set) and response codes.
const CONNECT: u8 = 0x80;
const DISCONNECT: u8 = 0x81;
const SETPATH: u8 = 0x85;
const GET: u8 = 0x03;
const ABORT: u8 = 0xff;
const FINAL: u8 = 0x80;
const CONTINUE: u8 = 0x90;
const OK: u8 = 0xa0;
pub const BAD_REQUEST: u8 = 0xc0;
pub const NOT_FOUND: u8 = 0xc4;
const NOT_ACCEPTABLE: u8 = 0xc6;
const NOT_IMPLEMENTED: u8 = 0xd1;

// OBEX headers.
const H_NAME: u8 = 0x01;
pub const H_TYPE: u8 = 0x42;
const H_TARGET: u8 = 0x46;
const H_BODY: u8 = 0x48;
const H_END_OF_BODY: u8 = 0x49;
const H_WHO: u8 = 0x4a;
const H_APP_PARAMS: u8 = 0x4c;
const H_CONNECTION_ID: u8 = 0xcb;

// PBAP application parameters.
const AP_SEARCH_VALUE: u8 = 0x02;
const AP_SEARCH_PROPERTY: u8 = 0x03;
const AP_MAX_LIST_COUNT: u8 = 0x04;
const AP_LIST_START_OFFSET: u8 = 0x05;
const AP_PHONEBOOK_SIZE: u8 = 0x08;
const AP_NEW_MISSED_CALLS: u8 = 0x09;

/// Register the phonebook server. A failure leaves everything else working.
pub async fn start(app: Arc<App>) -> Result<()> {
    let handle = app
        .session
        .register_profile(Profile {
            uuid: contacts::PBAP_PSE,
            name: Some("Phone Book Access".into()),
            require_authentication: Some(true),
            ..Default::default()
        })
        .await
        .context("registering the phonebook server; obexd must run with -P pbap (docs/calls.md)")?;
    tokio::spawn(async move {
        let mut handle = Box::pin(handle); // dropping it unregisters the profile
        while let Some(req) = handle.next().await {
            let dev = req.device();
            // Only the car (the output) reads the copy: one phone mustn't read another's contacts.
            if app.output().await != Some(dev) {
                info!("contacts: refusing a phonebook request from {dev}: it isn't the car");
                req.reject(LinkRefused::Rejected);
                continue;
            }
            match req.accept() {
                Ok(stream) => {
                    tokio::spawn(async move {
                        let (rd, mut wr) = stream.into_split();
                        let mut session = Session::new(contacts::root());
                        match session.run(rd, &mut wr).await {
                            Ok(()) => info!("contacts: the car {dev} finished reading"),
                            Err(e) => info!("contacts: the car {dev} stopped reading: {e:#}"),
                        }
                    });
                }
                Err(e) => warn!("contacts: accepting the car's phonebook request: {e}"),
            }
        }
    });
    info!("contacts: serving the car's phonebook requests");
    Ok(())
}

/// One OBEX connection from the car: the phonebook, or cover art (`cover.rs` answers its GETs).
pub struct Session {
    target: &'static [u8; 16],
    root: PathBuf,
    /// Current folder, from the root: e.g. ["telecom", "pb"].
    cwd: Vec<String>,
    /// Largest packet the car takes, and the most the link carries.
    max_out: usize,
    link_max: usize,
    /// GET headers that came in non-final packets.
    get_headers: Vec<(u8, Vec<u8>)>,
    /// The rest of a GET response still to be sent, with the headers to send first.
    pending: Option<(Vec<u8>, Vec<u8>)>,
}

/// A request handled: the response to send, and whether the session ends.
struct Reply {
    packet: Vec<u8>,
    done: bool,
}

impl Session {
    fn new(root: PathBuf) -> Self {
        Self { target: &TARGET, root, cwd: Vec::new(), max_out: 255, link_max: 0xffff, get_headers: Vec::new(), pending: None }
    }

    pub fn for_covers(link_max: u16) -> Self {
        Self { target: &cover::TARGET, link_max: link_max.into(), ..Self::new(PathBuf::new()) }
    }

    pub async fn run<R: AsyncRead + Unpin>(&mut self, mut rd: R, wr: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            // One OBEX packet: opcode, 16-bit length, then the rest.
            while buf.len() < 3 || buf.len() < u16::from_be_bytes([buf[1], buf[2]]) as usize {
                let n = rd.read(&mut chunk).await?;
                if n == 0 {
                    return Ok(());
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let len = u16::from_be_bytes([buf[1], buf[2]]) as usize;
            if len < 3 {
                return Err(anyhow!("bad OBEX packet length {len}"));
            }
            let packet: Vec<u8> = buf.drain(..len).collect();
            let reply = self.handle(&packet).await;
            wr.write_all(&reply.packet).await?;
            if reply.done {
                return Ok(());
            }
        }
    }

    async fn handle(&mut self, p: &[u8]) -> Reply {
        let op = p[0];
        let reply = |packet| Reply { packet, done: false };
        match op {
            CONNECT => {
                if p.len() < 7 {
                    return reply(response(BAD_REQUEST, &[]));
                }
                let theirs = u16::from_be_bytes([p[5], p[6]]) as usize;
                self.max_out = theirs.min(self.link_max).max(255);
                let headers = parse_headers(&p[7..]).unwrap_or_default();
                if !headers.iter().any(|(h, v)| *h == H_TARGET && v[..] == self.target[..]) {
                    return reply(response(NOT_ACCEPTABLE, &[]));
                }
                let mut body = vec![0x10, 0x00];
                body.extend_from_slice(&OUR_MAX.to_be_bytes());
                body.extend(header_u32(H_CONNECTION_ID, CONNECTION_ID));
                body.extend(header_bytes(H_WHO, self.target));
                reply(response(OK, &body))
            }
            DISCONNECT => Reply { packet: response(OK, &[]), done: true },
            ABORT => {
                self.pending = None;
                self.get_headers.clear();
                reply(response(OK, &[]))
            }
            SETPATH => {
                if p.len() < 5 {
                    return reply(response(BAD_REQUEST, &[]));
                }
                let flags = p[3];
                let name = parse_headers(&p[5..]).unwrap_or_default().into_iter().find(|(h, _)| *h == H_NAME).map(|(_, v)| unicode(&v));
                reply(response(self.set_path(flags, name.as_deref()), &[]))
            }
            o if o & !FINAL == GET => {
                // The rest of a response being sent: any GET asks for the next part.
                if self.pending.is_some() {
                    return reply(self.next_part());
                }
                self.get_headers.extend(parse_headers(&p[3..]).unwrap_or_default());
                if o & FINAL == 0 {
                    return reply(response(CONTINUE, &[])); // more request headers to come
                }
                let headers = std::mem::take(&mut self.get_headers);
                let got = if self.target == &cover::TARGET {
                    cover::get(&headers)
                } else {
                    let app_params = |p: Vec<u8>| if p.is_empty() { p } else { header_bytes(H_APP_PARAMS, &p) };
                    self.get(&headers).await.map(|(body, params)| (body, app_params(params)))
                };
                match got {
                    Ok(response) => {
                        self.pending = Some(response);
                        reply(self.next_part())
                    }
                    Err(code) => reply(response(code, &[])),
                }
            }
            _ => reply(response(NOT_IMPLEMENTED, &[])),
        }
    }

    /// SetPhonebook: to the root (no name), up one (backup flag), or down into a folder.
    fn set_path(&mut self, flags: u8, name: Option<&str>) -> u8 {
        if flags & 0x01 != 0 {
            self.cwd.pop();
            return OK;
        }
        match name.filter(|n| !n.is_empty()) {
            None => {
                self.cwd.clear();
                OK
            }
            Some(n) => {
                let ok = match self.cwd.len() {
                    0 => n == "telecom",
                    1 => FOLDERS.contains(&n),
                    _ => false,
                };
                if ok {
                    self.cwd.push(n.to_string());
                    OK
                } else {
                    NOT_FOUND
                }
            }
        }
    }

    /// The next packet of the response being sent: its other headers first, then body.
    fn next_part(&mut self) -> Vec<u8> {
        let Some((body, first)) = self.pending.as_mut() else { return response(OK, &[]) };
        let mut headers = std::mem::take(first);
        let room = self.max_out.saturating_sub(3 + headers.len() + 3).max(1);
        if body.len() > room {
            let part: Vec<u8> = body.drain(..room).collect();
            headers.extend(header_bytes(H_BODY, &part));
            return response(CONTINUE, &headers);
        }
        let part = std::mem::take(body);
        self.pending = None;
        headers.extend(header_bytes(H_END_OF_BODY, &part));
        response(OK, &headers)
    }

    /// A GET: the body and the application parameters of the response.
    async fn get(&self, headers: &[(u8, Vec<u8>)]) -> std::result::Result<(Vec<u8>, Vec<u8>), u8> {
        let find = |h: u8| headers.iter().find(|(k, _)| *k == h).map(|(_, v)| v.as_slice());
        let kind = find(H_TYPE).map(|v| String::from_utf8_lossy(v).trim_end_matches('\0').to_string()).ok_or(BAD_REQUEST)?;
        let name = find(H_NAME).map(unicode).unwrap_or_default();
        let params = find(H_APP_PARAMS).map(parse_params).unwrap_or_default();
        let u16_param = |t: u8, default: u16| {
            params.get(&t).and_then(|v| v.get(..2)).map_or(default, |v| u16::from_be_bytes([v[0], v[1]]))
        };
        let (max, offset) = (u16_param(AP_MAX_LIST_COUNT, 0xffff) as usize, u16_param(AP_LIST_START_OFFSET, 0) as usize);

        match kind.as_str() {
            "x-bt/phonebook" => {
                // An absolute path: telecom/pb.vcf
                let path = name.trim_start_matches('/');
                let folder = path.strip_prefix("telecom/").and_then(|f| f.strip_suffix(".vcf")).ok_or(NOT_FOUND)?;
                if !FOLDERS.contains(&folder) {
                    return Err(NOT_FOUND);
                }
                let cards = self.cards(folder).await;
                let mut out_params = Vec::new();
                if folder == "mch" || folder == "cch" {
                    out_params.extend(param(AP_NEW_MISSED_CALLS, &[0]));
                }
                if max == 0 {
                    out_params.extend(param(AP_PHONEBOOK_SIZE, &(cards.len() as u16).to_be_bytes()));
                    return Ok((Vec::new(), out_params));
                }
                info!("contacts: the car downloads {folder} ({} cards)", cards.len().saturating_sub(offset).min(max));
                let body = cards.iter().skip(offset).take(max).flat_map(|(_, c)| c.bytes()).collect();
                Ok((body, out_params))
            }
            "x-bt/vcard-listing" => {
                let folder = self.resolve(&name).ok_or(NOT_FOUND)?;
                let cards = self.cards(&folder).await;
                let search = params.get(&AP_SEARCH_VALUE).map(|v| String::from_utf8_lossy(v).trim_end_matches('\0').to_lowercase());
                let by_number = params.get(&AP_SEARCH_PROPERTY).and_then(|v| v.first()) == Some(&1);
                let matching: Vec<_> = cards
                    .iter()
                    .filter(|(_, c)| match &search {
                        Some(s) if !s.is_empty() => {
                            let field = if by_number { property(c, "TEL").join(" ") } else { listing_name(c) };
                            field.to_lowercase().contains(s.as_str())
                        }
                        _ => true,
                    })
                    .collect();
                let mut out_params = Vec::new();
                if folder == "mch" || folder == "cch" {
                    out_params.extend(param(AP_NEW_MISSED_CALLS, &[0]));
                }
                if max == 0 {
                    out_params.extend(param(AP_PHONEBOOK_SIZE, &(matching.len() as u16).to_be_bytes()));
                    return Ok((Vec::new(), out_params));
                }
                let mut xml = String::from(
                    "<?xml version=\"1.0\"?>\r\n<!DOCTYPE vcard-listing SYSTEM \"vcard-listing.dtd\">\r\n<vCard-listing version=\"1.0\">\r\n",
                );
                for (handle, card) in matching.iter().skip(offset).take(max) {
                    xml += &format!("<card handle=\"{handle}.vcf\" name=\"{}\"/>\r\n", xml_escape(&listing_name(card)));
                }
                xml += "</vCard-listing>\r\n";
                Ok((xml.into_bytes(), out_params))
            }
            "x-bt/vcard" => {
                // A card in the current folder: "12.vcf"
                let folder = self.resolve("").ok_or(NOT_FOUND)?;
                let handle: u32 = name.trim_end_matches(".vcf").parse().map_err(|_| NOT_FOUND)?;
                let card = tokio::fs::read(self.root.join("telecom").join(&folder).join(format!("{handle}.vcf")))
                    .await
                    .map_err(|_| NOT_FOUND)?;
                Ok((card, Vec::new()))
            }
            _ => Err(BAD_REQUEST),
        }
    }

    /// The list folder a browse request names: the current folder, or one below it.
    fn resolve(&self, name: &str) -> Option<String> {
        let mut path = self.cwd.clone();
        path.extend(name.split('/').filter(|s| !s.is_empty()).map(str::to_string));
        match path.as_slice() {
            [t, f] if t == "telecom" && FOLDERS.contains(&f.as_str()) => Some(f.clone()),
            _ => None,
        }
    }

    /// A list's cards from the copy, by handle. A list that wasn't copied is empty.
    async fn cards(&self, folder: &str) -> Vec<(u32, String)> {
        let dir = self.root.join("telecom").join(folder);
        let mut cards = Vec::new();
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else { return cards };
        while let Ok(Some(e)) = entries.next_entry().await {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(handle) = name.strip_suffix(".vcf").and_then(|h| h.parse::<u32>().ok()) else { continue };
            if let Ok(card) = tokio::fs::read_to_string(e.path()).await {
                cards.push((handle, card));
            }
        }
        cards.sort_by_key(|(h, _)| *h);
        cards
    }
}

// ───────────────────────────── vCards ─────────────────────────────

/// The values of a vCard property: "N;CHARSET=UTF-8:Doe;John" -> "Doe;John".
fn property(card: &str, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut lines = card.lines();
    while let Some(l) = lines.next() {
        let Some((key, value)) = l.split_once(':') else { continue };
        let mut value = value.trim().to_string();
        let encoded = key.to_ascii_uppercase().contains("QUOTED-PRINTABLE");
        // An encoded value that ends with "=" goes on in the next line.
        while encoded && value.ends_with('=') {
            value.pop();
            value += lines.next().unwrap_or("").trim_end();
        }
        if key.split(';').next().is_some_and(|k| k.eq_ignore_ascii_case(name)) {
            out.push(if encoded { quoted_printable(&value) } else { value });
        }
    }
    out
}

/// vCard 2.1 writes non-English text this way: "=E9=99=B3" -> "陳". Assumes UTF-8, as phones send.
fn quoted_printable(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |i: usize| b.get(i).and_then(|c| (*c as char).to_digit(16));
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if let (b'=', Some(high), Some(low)) = (b[i], hex(i + 1), hex(i + 2)) {
            out.push((high * 16 + low) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).trim().to_string()
}

/// The name a listing shows: N, else FN, else the first number.
fn listing_name(card: &str) -> String {
    ["N", "FN", "TEL"]
        .iter()
        .filter_map(|p| property(card, p).into_iter().next())
        .find(|v| !v.trim_matches(';').is_empty())
        .unwrap_or_default()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

// ───────────────────────────── OBEX encoding ─────────────────────────────

fn response(code: u8, rest: &[u8]) -> Vec<u8> {
    let len = (3 + rest.len()) as u16;
    let mut p = vec![code];
    p.extend_from_slice(&len.to_be_bytes());
    p.extend_from_slice(rest);
    p
}

fn header_bytes(id: u8, value: &[u8]) -> Vec<u8> {
    let mut h = vec![id];
    h.extend_from_slice(&((3 + value.len()) as u16).to_be_bytes());
    h.extend_from_slice(value);
    h
}

pub fn header_u32(id: u8, value: u32) -> Vec<u8> {
    let mut h = vec![id];
    h.extend_from_slice(&value.to_be_bytes());
    h
}

fn param(tag: u8, value: &[u8]) -> Vec<u8> {
    let mut p = vec![tag, value.len() as u8];
    p.extend_from_slice(value);
    p
}

/// OBEX headers: the top two bits of the id give the encoding.
fn parse_headers(mut d: &[u8]) -> Option<Vec<(u8, Vec<u8>)>> {
    let mut out = Vec::new();
    while !d.is_empty() {
        let id = d[0];
        let (value, used) = match id >> 6 {
            0 | 1 => {
                let len = u16::from_be_bytes([*d.get(1)?, *d.get(2)?]) as usize;
                (d.get(3..len)?.to_vec(), len.max(3))
            }
            2 => (d.get(1..2)?.to_vec(), 2),
            _ => (d.get(1..5)?.to_vec(), 5),
        };
        out.push((id, value));
        d = &d[used..];
    }
    Some(out)
}

/// A Name header: UTF-16 big-endian, null-terminated.
pub fn unicode(v: &[u8]) -> String {
    let units: Vec<u16> = v.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).take_while(|&u| u != 0).collect();
    String::from_utf16_lossy(&units)
}

/// Application parameters: tag, length, value.
fn parse_params(mut d: &[u8]) -> BTreeMap<u8, Vec<u8>> {
    let mut out = BTreeMap::new();
    while d.len() >= 2 {
        let (tag, len) = (d[0], d[1] as usize);
        let Some(value) = d.get(2..2 + len) else { break };
        out.insert(tag, value.to_vec());
        d = &d[2 + len..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name_header(s: &str) -> Vec<u8> {
        let mut v: Vec<u8> = s.encode_utf16().flat_map(u16::to_be_bytes).collect();
        v.extend_from_slice(&[0, 0]);
        let mut h = vec![H_NAME];
        h.extend_from_slice(&((3 + v.len()) as u16).to_be_bytes());
        h.extend(v);
        h
    }

    fn type_header(s: &str) -> Vec<u8> {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        header_bytes(H_TYPE, &v)
    }

    fn packet(op: u8, rest: &[u8]) -> Vec<u8> {
        response(op, rest)
    }

    fn copy() -> PathBuf {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("bam-pbap-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let pb = root.join("telecom/pb");
        std::fs::create_dir_all(&pb).unwrap();
        std::fs::create_dir_all(root.join("telecom/mch")).unwrap();
        std::fs::write(pb.join("0.vcf"), "BEGIN:VCARD\r\nVERSION:2.1\r\nN:;Owner\r\nEND:VCARD\r\n").unwrap();
        std::fs::write(pb.join("1.vcf"), "BEGIN:VCARD\r\nVERSION:2.1\r\nN;CHARSET=UTF-8:Doe;Jane\r\nTEL:+852 1234\r\nEND:VCARD\r\n").unwrap();
        std::fs::write(pb.join("2.vcf"), "BEGIN:VCARD\r\nVERSION:2.1\r\nN:Roe;Rick & Co\r\nTEL:999\r\nEND:VCARD\r\n").unwrap();
        root
    }

    async fn connect(s: &mut Session) {
        let mut rest = vec![0x10, 0x00, 0x01, 0x00]; // version, flags, max packet 256
        rest.extend(header_bytes(H_TARGET, &TARGET));
        let r = s.handle(&packet(CONNECT, &rest)).await;
        assert_eq!(r.packet[0], OK);
    }

    /// Run a GET to the end, as a client would, and return the body and app params.
    async fn get(s: &mut Session, headers: &[u8]) -> (u8, Vec<u8>, Vec<u8>) {
        let mut r = s.handle(&packet(GET | FINAL, headers)).await.packet;
        let (mut body, mut params) = (Vec::new(), Vec::new());
        loop {
            for (h, v) in parse_headers(&r[3..]).unwrap() {
                match h {
                    H_BODY | H_END_OF_BODY => body.extend(v),
                    H_APP_PARAMS => params.extend(v),
                    _ => {}
                }
            }
            if r[0] != CONTINUE {
                return (r[0], body, params);
            }
            r = s.handle(&packet(GET | FINAL, &[])).await.packet;
        }
    }

    #[tokio::test]
    async fn downloads_a_whole_list_in_parts() {
        let mut s = Session::new(copy());
        connect(&mut s).await;
        let mut h = name_header("telecom/pb.vcf");
        h.extend(type_header("x-bt/phonebook"));
        let (code, body, _) = get(&mut s, &h).await;
        assert_eq!(code, OK);
        let text = String::from_utf8(body).unwrap();
        assert_eq!(text.matches("BEGIN:VCARD").count(), 3);
        assert!(text.find("Owner").unwrap() < text.find("Jane").unwrap());

        // Size only.
        let mut h = name_header("telecom/pb.vcf");
        h.extend(type_header("x-bt/phonebook"));
        h.extend(header_bytes(H_APP_PARAMS, &param(AP_MAX_LIST_COUNT, &[0, 0])));
        let (_, body, params) = get(&mut s, &h).await;
        assert!(body.is_empty());
        assert_eq!(parse_params(&params)[&AP_PHONEBOOK_SIZE], vec![0, 3]);

        // A list that wasn't copied is empty, not missing; an unknown one is not found.
        let mut h = name_header("telecom/ich.vcf");
        h.extend(type_header("x-bt/phonebook"));
        assert_eq!(get(&mut s, &h).await.0, OK);
        let mut h = name_header("SIM1/telecom/pb.vcf");
        h.extend(type_header("x-bt/phonebook"));
        assert_eq!(get(&mut s, &h).await.0, NOT_FOUND);
    }

    #[tokio::test]
    async fn browses_lists_and_cards() {
        let mut s = Session::new(copy());
        connect(&mut s).await;
        let setpath = |name: Option<&str>, flags: u8| {
            let mut rest = vec![flags, 0];
            if let Some(n) = name {
                rest.extend(name_header(n));
            }
            packet(SETPATH, &rest)
        };
        assert_eq!(s.handle(&setpath(Some("telecom"), 0x02)).await.packet[0], OK);
        assert_eq!(s.handle(&setpath(Some("nope"), 0x02)).await.packet[0], NOT_FOUND);

        let mut h = name_header("pb");
        h.extend(type_header("x-bt/vcard-listing"));
        let mut ap = param(AP_SEARCH_VALUE, b"rick");
        ap.extend(param(AP_SEARCH_PROPERTY, &[0]));
        h.extend(header_bytes(H_APP_PARAMS, &ap));
        let (code, body, _) = get(&mut s, &h).await;
        assert_eq!(code, OK);
        let xml = String::from_utf8(body).unwrap();
        assert!(xml.contains("<card handle=\"2.vcf\" name=\"Roe;Rick &amp; Co\"/>"), "{xml}");
        assert!(!xml.contains("Jane"));

        assert_eq!(s.handle(&setpath(Some("pb"), 0x02)).await.packet[0], OK);
        let mut h = name_header("1.vcf");
        h.extend(type_header("x-bt/vcard"));
        let (code, body, _) = get(&mut s, &h).await;
        assert_eq!(code, OK);
        assert!(String::from_utf8(body).unwrap().contains("Doe;Jane"));

        assert_eq!(s.handle(&setpath(None, 0x03)).await.packet[0], OK); // up
        assert_eq!(s.cwd, ["telecom"]);
        assert_eq!(s.handle(&setpath(None, 0x02)).await.packet[0], OK); // root
        assert!(s.cwd.is_empty());
        assert!(s.handle(&packet(DISCONNECT, &[])).await.done);
    }

    #[test]
    fn names_are_decoded() {
        let card = |n: &str| format!("BEGIN:VCARD\r\nVERSION:2.1\r\n{n}\r\nTEL:123\r\nEND:VCARD\r\n");
        let encoded = "N;CHARSET=UTF-8;ENCODING=QUOTED-PRINTABLE:";
        assert_eq!(listing_name(&card(&format!("{encoded}=E9=99=B3;=E5=A4=A7=E6=96=87"))), "陳;大文");
        // Split over lines, also in the middle of a letter.
        assert_eq!(listing_name(&card(&format!("{encoded}=E9=99=\r\n=B3;=E5=A4=A7=\r\n=E6=96=87"))), "陳;大文");
        // Only encoded values are decoded, and a stray "=" is kept.
        assert_eq!(listing_name(&card("N:a=41;b")), "a=41;b");
        assert_eq!(listing_name(&card(&format!("{encoded}a=zz;b"))), "a=zz;b");
        // No name: FN, else the number. A value cut off at the end doesn't loop.
        assert_eq!(listing_name(&card("N:;;\r\nFN:Ann")), "Ann");
        assert_eq!(listing_name(&card("N:;;")), "123");
        assert_eq!(listing_name(&format!("{encoded}=41=")), "A");
    }

    #[tokio::test]
    async fn serves_cover_art() {
        let jpeg: Vec<u8> = (0..2000u32).map(|i| i as u8).collect();
        let handle = cover::tests::add(jpeg.clone());
        let mut s = Session::for_covers(300);
        let mut rest = vec![0x10, 0x00, 0xff, 0xff];
        rest.extend(header_bytes(H_TARGET, &TARGET));
        assert_eq!(s.handle(&packet(CONNECT, &rest)).await.packet[0], NOT_ACCEPTABLE);
        rest.truncate(4);
        rest.extend(header_bytes(H_TARGET, &cover::TARGET));
        assert_eq!(s.handle(&packet(CONNECT, &rest)).await.packet[0], OK);

        let request = |kind: &str, handle: &str| {
            let mut h = type_header(kind);
            let mut img = name_header(handle);
            img[0] = 0x30; // Img-Handle: written like a name
            h.extend(img);
            h
        };
        for kind in ["x-bt/img-thm", "x-bt/img-img"] {
            assert_eq!(get(&mut s, &request(kind, &handle)).await, (OK, jpeg.clone(), vec![]));
        }
        // No packet is larger than the link carries, and the first gives the length.
        let first = s.handle(&packet(GET | FINAL, &request("x-bt/img-thm", &handle))).await.packet;
        assert_eq!((first[0], first.len()), (CONTINUE, 300));
        assert_eq!(first[3..8], [0xc3, 0, 0, 0x07, 0xd0]);
        s.handle(&packet(ABORT, &[])).await;

        let (code, xml, _) = get(&mut s, &request("x-bt/img-properties", &handle)).await;
        assert_eq!(code, OK);
        assert!(String::from_utf8(xml).unwrap().contains("size=\"2000\""));
        assert_eq!(get(&mut s, &request("x-bt/img-thm", "nope")).await.0, NOT_FOUND);
        assert_eq!(get(&mut s, &request("x-bt/phonebook", &handle)).await.0, BAD_REQUEST);
    }

    #[tokio::test]
    async fn refuses_other_targets() {
        let mut s = Session::new(copy());
        let mut rest = vec![0x10, 0x00, 0x01, 0x00];
        rest.extend(header_bytes(H_TARGET, &[0u8; 16]));
        assert_eq!(s.handle(&packet(CONNECT, &rest)).await.packet[0], NOT_ACCEPTABLE);
    }
}
