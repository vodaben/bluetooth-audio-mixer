//! Hands-free links from phones whose calls aren't relayed.
//!
//! Refusing a phone's hands-free link is fine for an iPhone, but Android shows "problem
//! connecting" for the whole device, even though music plays. So a phone other than the one
//! chosen for calls gets its link accepted and *held*: the mixer sets the link up and listens,
//! never takes a call's voice, and lets go as soon as a call starts (or the phone opens a voice
//! link), so the call stays on the handset. Android usually connects again later; a phone let go
//! for a call is turned away for a while, so it doesn't come back mid-call.

use super::*;

/// How long a phone let go for a call is turned away.
const AWAY_AFTER_CALL: Duration = Duration::from_secs(90);

impl Relay {
    /// Whether a phone's link may be held now, or why not.
    pub(super) fn may_hold(&self, addr: Address) -> std::result::Result<(), String> {
        let st = self.st.lock().unwrap();
        match st.held_away.get(&addr) {
            Some(until) if Instant::now() < *until => Err("it was let go for a call a moment ago".into()),
            _ => Ok(()),
        }
    }

    /// Hold a phone's hands-free link without relaying its calls.
    pub(super) fn hold(self: Arc<Self>, stream: RfStream, addr: Address, why: &str) {
        let id = self.next_id.fetch_add(1, Relaxed);
        let mut st = self.st.lock().unwrap();
        let me = self.clone();
        let task = tokio::spawn(async move {
            let _guard = HeldGuard { relay: me.clone(), id, addr };
            let end = match listen(stream).await {
                Ok(Ended::Call) => {
                    me.st.lock().unwrap().held_away.insert(addr, Instant::now() + AWAY_AFTER_CALL);
                    "let go: a call started, so it stays on the handset".to_string()
                }
                Ok(Ended::Closed) => "the phone closed it".to_string(),
                Err(e) => format!("closed: {e:#}"),
            };
            let mut st = me.st.lock().unwrap();
            if st.held.get(&addr).is_some_and(|(i, _)| *i == id) {
                event(&mut st, format!("phone {addr}: held hands-free link {end}"));
            }
        });
        if let Some((_, old)) = st.held.insert(addr, (id, task.abort_handle())) {
            old.abort();
        }
        event(&mut st, format!("phone {addr}: hands-free link held, not relayed ({why})"));
    }

    /// Let go of a held link, e.g. because the phone is now chosen for calls.
    pub(super) fn release_held(&self, addr: Address, why: &str) -> bool {
        let mut st = self.st.lock().unwrap();
        let Some((_, task)) = st.held.remove(&addr) else { return false };
        task.abort();
        event(&mut st, format!("phone {addr}: held hands-free link let go ({why})"));
        true
    }
}

struct HeldGuard {
    relay: Arc<Relay>,
    id: u64,
    addr: Address,
}

impl Drop for HeldGuard {
    fn drop(&mut self) {
        let mut st = self.relay.st.lock().unwrap();
        if st.held.get(&self.addr).is_some_and(|(i, _)| *i == self.id) {
            st.held.remove(&self.addr);
        }
    }
}

enum Ended {
    Call,
    Closed,
}

/// Set the link up as a plain hands-free unit, then wait for a call or the end.
async fn listen(mut s: RfStream) -> Result<Ended> {
    let mut lines = at::LineReader::default();
    let mut queue = VecDeque::new();

    // No features: no codec negotiation, nothing to answer.
    request(&mut s, &mut lines, &mut queue, "AT+BRSF=0").await?;
    let test = request(&mut s, &mut lines, &mut queue, "AT+CIND=?").await?;
    let names = test.iter().find(|l| l.starts_with("+CIND:")).map(|l| at::indicator_names(l)).unwrap_or_default();
    let now = request(&mut s, &mut lines, &mut queue, "AT+CIND?").await?;
    let values = now.iter().find_map(|l| at::value(l, "+CIND")).map(at::numbers).unwrap_or_default();
    let in_call = |name: &str, v: u32| matches!(name, "call" | "callsetup") && v > 0;
    if names.iter().zip(&values).any(|(n, v)| in_call(n, *v)) {
        return Ok(Ended::Call);
    }
    request(&mut s, &mut lines, &mut queue, "AT+CMER=3,0,0,1").await?;

    loop {
        let line = next_line(&mut s, &mut lines, &mut queue, None).await?;
        let Some(line) = line else { return Ok(Ended::Closed) };
        if let Some(v) = at::value(&line, "+CIEV")
            && let [i, v, ..] = at::numbers(v)[..]
            && let Some(name) = names.get((i as usize).wrapping_sub(1))
            && in_call(name, v)
        {
            return Ok(Ended::Call);
        }
    }
}

/// Send a command and collect its answer, up to OK.
async fn request(s: &mut RfStream, lines: &mut at::LineReader, queue: &mut VecDeque<String>, cmd: &str) -> Result<Vec<String>> {
    s.write_all(format!("{cmd}\r").as_bytes()).await?;
    let mut out = Vec::new();
    loop {
        let line = next_line(s, lines, queue, Some(REPLY_WAIT)).await?.ok_or_else(|| anyhow!("the phone closed it"))?;
        if at::is_final(&line) {
            if line == "OK" {
                return Ok(out);
            }
            return Err(anyhow!("{cmd}: {line}"));
        }
        out.push(line);
    }
}

/// The next line from the phone; None when the link closes.
async fn next_line(s: &mut RfStream, lines: &mut at::LineReader, queue: &mut VecDeque<String>, wait: Option<Duration>) -> Result<Option<String>> {
    let mut buf = [0u8; 512];
    loop {
        if let Some(l) = queue.pop_front() {
            return Ok(Some(l));
        }
        let read = s.read(&mut buf);
        let n = match wait {
            Some(w) => tokio::time::timeout(w, read).await.map_err(|_| anyhow!("no answer from the phone"))?,
            None => read.await,
        };
        match n {
            Ok(0) | Err(_) => return Ok(None),
            Ok(n) => queue.extend(lines.push(&buf[..n])),
        }
    }
}
