//! The call's voice: copy packets between the phone's voice link and the car's, unchanged.
//!
//! Both links use the same codec (the relay negotiates it), so there is nothing to decode or
//! resample: CVSD links carry 16-bit PCM at 8 kHz, mSBC links carry 60-byte frames.
//! Each link sends at the pace it receives: every packet read from a link is answered with a
//! packet of the same size from the other side's queue, or with silence when it is empty. A link
//! that sends nothing is fed on a timer, so neither end waits for the other to start. The queue
//! is kept short, so the delay stays at a few packets though the two links run on independent
//! clocks.

use std::{
    collections::VecDeque,
    io,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::{Duration, Instant},
};

use super::{at, sco::Sco};

const MSBC_FRAME: usize = 60;
/// mSBC frames start with an H2 header: 0x01 then one of four sequence bytes, then the SBC sync word.
const H2_SEQ: [u8; 4] = [0x08, 0x38, 0xc8, 0xf8];
const SBC_SYNC: u8 = 0xad;
/// Queue limits: past HIGH, drop the oldest audio down to LOW.
const MSBC_HIGH_FRAMES: usize = 4; // 30 ms
const MSBC_LOW_FRAMES: usize = 2;
const PCM_HIGH: usize = 480; // 30 ms of 8 kHz 16-bit
const PCM_LOW: usize = 240;
/// One mSBC frame (or 7.5 ms of CVSD at 48 bytes) per 7.5 ms.
const PACKET_INTERVAL: Duration = Duration::from_micros(7500);
/// A link that delivered nothing for this long is fed on the timer instead.
const STALL: Duration = Duration::from_millis(15);

/// mSBC encoding of 7.5 ms of silence (the 57 bytes after the H2 header). Checked by
/// `silent_frame_is_valid` below: header CRC, and the samples a zero signal quantizes to.
const MSBC_SILENCE: [u8; 57] = [
    0xad, 0x00, 0x00, 0xc5, 0x00, 0x00, 0x00, 0x00, 0x77, 0x6d, 0xb6, 0xdd, 0xdb, 0x6d, 0xb7, 0x76, 0xdb, 0x6d, 0xdd,
    0xb6, 0xdb, 0x77, 0x6d, 0xb6, 0xdd, 0xdb, 0x6d, 0xb7, 0x76, 0xdb, 0x6d, 0xdd, 0xb6, 0xdb, 0x77, 0x6d, 0xb6, 0xdd,
    0xdb, 0x6d, 0xb7, 0x76, 0xdb, 0x6d, 0xdd, 0xb6, 0xdb, 0x77, 0x6d, 0xb6, 0xdd, 0xdb, 0x6d, 0xb7, 0x76, 0xdb, 0x6c,
];

fn silent_frame() -> [u8; MSBC_FRAME] {
    let mut f = [0u8; MSBC_FRAME];
    f[0] = 0x01;
    f[2..59].copy_from_slice(&MSBC_SILENCE);
    f
}

#[derive(Default)]
pub struct Stats {
    pub from_phone: AtomicU64,
    pub from_car: AtomicU64,
    /// Times a link was due a packet and its queue was empty.
    pub underruns: AtomicU64,
    /// Bytes of old audio dropped to keep the delay down.
    pub dropped: AtomicU64,
    /// Size of the last packet read from each link.
    pub phone_packet: AtomicU64,
    pub car_packet: AtomicU64,
    /// Packets sent on the timer because a link had sent nothing.
    pub sent_unprompted: AtomicU64,
}

/// What waits to be sent on one link: audio received on the other link.
pub struct Feed {
    codec: u8,
    /// mSBC: bytes received but not yet a whole frame.
    partial: Vec<u8>,
    /// mSBC: whole frames waiting; `cur` is the one being sent, `pos` how far.
    frames: VecDeque<[u8; MSBC_FRAME]>,
    cur: Option<([u8; MSBC_FRAME], usize)>,
    seq: usize,
    /// CVSD: PCM bytes waiting.
    pcm: VecDeque<u8>,
}

impl Feed {
    pub fn new(codec: u8) -> Self {
        Self { codec, partial: Vec::new(), frames: VecDeque::new(), cur: None, seq: 0, pcm: VecDeque::new() }
    }

    /// Audio received on the other link. Returns how many bytes of old audio were dropped.
    pub fn push(&mut self, data: &[u8]) -> usize {
        if self.codec != at::MSBC {
            self.pcm.extend(data);
            if self.pcm.len() > PCM_HIGH {
                let drop = (self.pcm.len() - PCM_LOW) & !1; // whole samples
                self.pcm.drain(..drop);
                return drop;
            }
            return 0;
        }
        self.partial.extend_from_slice(data);
        loop {
            let start = (0..self.partial.len().saturating_sub(2)).find(|&i| {
                self.partial[i] == 0x01 && H2_SEQ.contains(&self.partial[i + 1]) && self.partial[i + 2] == SBC_SYNC
            });
            match start {
                Some(i) if self.partial.len() >= i + MSBC_FRAME => {
                    let mut f = [0u8; MSBC_FRAME];
                    f.copy_from_slice(&self.partial[i..i + MSBC_FRAME]);
                    self.partial.drain(..i + MSBC_FRAME);
                    self.frames.push_back(f);
                }
                Some(i) => {
                    self.partial.drain(..i); // wait for the rest of this frame
                    break;
                }
                None => {
                    let keep = self.partial.len().min(2); // a header may straddle packets
                    self.partial.drain(..self.partial.len() - keep);
                    break;
                }
            }
        }
        if self.frames.len() > MSBC_HIGH_FRAMES {
            let n = self.frames.len() - MSBC_LOW_FRAMES;
            self.frames.drain(..n);
            return n * MSBC_FRAME;
        }
        0
    }

    /// `n` bytes to send now, and whether the queue ran dry and silence filled in.
    pub fn take(&mut self, n: usize) -> (Vec<u8>, bool) {
        if self.codec != at::MSBC {
            let have = self.pcm.len().min(n) & !1;
            let mut out: Vec<u8> = self.pcm.drain(..have).collect();
            let short = out.len() < n;
            out.resize(n, 0);
            return (out, short);
        }
        let mut out = Vec::with_capacity(n);
        let mut short = false;
        while out.len() < n {
            if self.cur.is_none() {
                let mut f = self.frames.pop_front().unwrap_or_else(|| {
                    short = true;
                    silent_frame()
                });
                f[1] = H2_SEQ[self.seq % 4]; // our own sequence numbers on this link
                self.seq += 1;
                self.cur = Some((f, 0));
            }
            let (f, pos) = self.cur.as_mut().expect("set above");
            let k = (n - out.len()).min(MSBC_FRAME - *pos);
            out.extend_from_slice(&f[*pos..*pos + k]);
            *pos += k;
            if *pos == MSBC_FRAME {
                self.cur = None;
            }
        }
        (out, short)
    }

    /// Default packet size when a link hasn't sent one yet.
    fn packet(&self) -> usize {
        if self.codec == at::MSBC { MSBC_FRAME } else { 48 }
    }
}

/// Keep a link fed with silence until it fails or closes: each packet it sends is answered,
/// and it gets one every 7.5 ms while it sends none. Used while the other link isn't up yet.
pub async fn idle(link: &Sco, codec: u8, stats: &Stats) -> Result<(), String> {
    let mut side = Side::new("phone", link, codec);
    let mut buf = [0u8; 512];
    let mut tick = tokio::time::interval(PACKET_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            r = link.recv(&mut buf) => {
                let n = r.map_err(|e| link_error("phone", e))?;
                if n == 0 {
                    return Err("the phone closed its voice link".into());
                }
                stats.from_phone.fetch_add(n as u64, Relaxed);
                stats.phone_packet.store(n as u64, Relaxed);
                side.last_rx = Some(Instant::now());
                side.last_size = n;
                side.send(n, stats)?;
            }
            _ = tick.tick() => {
                if side.last_rx.is_none_or(|t| t.elapsed() > STALL) {
                    let n = if side.last_size > 0 { side.last_size } else { side.feed.packet() };
                    side.send(n, stats)?;
                    stats.sent_unprompted.fetch_add(1, Relaxed);
                }
            }
        }
    }
}

/// A receive error as the log should put it: a reset is the far end hanging up its link.
fn link_error(name: &str, e: io::Error) -> String {
    if e.raw_os_error() == Some(libc::ECONNRESET) {
        format!("the {name} ended its voice link")
    } else {
        format!("the {name} link: {e}")
    }
}

/// One side of the bridge.
struct Side<'a> {
    name: &'static str,
    link: &'a Sco,
    mtu: usize,
    /// Audio for this link, from the other one.
    feed: Feed,
    last_rx: Option<Instant>,
    last_size: usize,
}

impl<'a> Side<'a> {
    fn new(name: &'static str, link: &'a Sco, codec: u8) -> Self {
        Self { name, link, mtu: link.mtu().unwrap_or(MSBC_FRAME), feed: Feed::new(codec), last_rx: None, last_size: 0 }
    }

    fn send(&mut self, n: usize, stats: &Stats) -> Result<(), String> {
        let (out, short) = self.feed.take(n.min(self.mtu));
        if short {
            stats.underruns.fetch_add(1, Relaxed);
        }
        self.link.send(&out).map_err(|e| format!("sending to the {}: {e}", self.name))
    }
}

/// Copy audio both ways until either link closes or fails. The error names the link.
pub async fn pump(phone: &Sco, car: &Sco, codec: u8, stats: &Stats) -> Result<(), String> {
    let (mut p, mut c) = (Side::new("phone", phone, codec), Side::new("car", car, codec));
    let (mut pb, mut cb) = ([0u8; 512], [0u8; 512]);
    let mut tick = tokio::time::interval(PACKET_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        enum Ev {
            Phone(io::Result<usize>),
            Car(io::Result<usize>),
            Tick,
        }
        let ev = tokio::select! {
            r = phone.recv(&mut pb) => Ev::Phone(r),
            r = car.recv(&mut cb) => Ev::Car(r),
            _ = tick.tick() => Ev::Tick,
        };
        let (from_phone, r) = match ev {
            Ev::Phone(r) => (true, r),
            Ev::Car(r) => (false, r),
            Ev::Tick => {
                // Feed a link that has gone quiet, so it never waits on us.
                let now = Instant::now();
                for side in [&mut p, &mut c] {
                    if side.last_rx.is_none_or(|t| now - t > STALL) {
                        let n = if side.last_size > 0 { side.last_size } else { side.feed.packet() };
                        side.send(n, stats)?;
                        stats.sent_unprompted.fetch_add(1, Relaxed);
                    }
                }
                continue;
            }
        };
        {
                let (src, dst, buf) = if from_phone { (&mut p, &mut c, &pb) } else { (&mut c, &mut p, &cb) };
                let n = r.map_err(|e| link_error(src.name, e))?;
                if n == 0 {
                    return Err(format!("the {} closed its voice link", src.name));
                }
                let (count, size) =
                    if from_phone { (&stats.from_phone, &stats.phone_packet) } else { (&stats.from_car, &stats.car_packet) };
                count.fetch_add(n as u64, Relaxed);
                size.store(n as u64, Relaxed);
                src.last_rx = Some(Instant::now());
                src.last_size = n;
                let dropped = dst.feed.push(&buf[..n]);
                if dropped > 0 {
                    stats.dropped.fetch_add(dropped as u64, Relaxed);
                }
                // Answer the packet just read with one of the same size.
                src.send(n, stats)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(seq: u8, fill: u8) -> Vec<u8> {
        let mut f = vec![fill; MSBC_FRAME];
        f[0] = 0x01;
        f[1] = seq;
        f[2] = SBC_SYNC;
        f
    }

    #[test]
    fn msbc_frames_survive_any_packet_size() {
        let mut feed = Feed::new(at::MSBC);
        let mut stream = vec![0x55, 0x00]; // junk before the first frame
        stream.extend(frame(0x08, 7));
        stream.extend(frame(0x38, 9));
        for chunk in stream.chunks(24) {
            feed.push(chunk);
        }
        let (a, short) = feed.take(24);
        assert!(!short);
        let (b, _) = feed.take(24);
        let (c, _) = feed.take(24);
        let sent: Vec<u8> = [a, b, c].concat();
        assert_eq!(&sent[..MSBC_FRAME], &frame(0x08, 7)[..]);
        assert_eq!(&sent[MSBC_FRAME..62], &[0x01, 0x38]); // next frame starts, renumbered
        let (rest, short) = feed.take(120);
        assert!(short);
        assert_eq!(rest.len(), 120);
        assert_eq!(&rest[48..51], &[0x01, 0xc8, 0xad]); // then silence, still numbered
        assert_eq!(&rest[50..107], &MSBC_SILENCE[..]);
    }

    #[test]
    fn silent_frame_is_valid() {
        // SBC CRC-8 (x^8+x^4+x^3+x^2+1, init 0x0f) over header bytes 1-2 and the scale factors.
        let mut crc = 0x0fu8;
        for byte in [MSBC_SILENCE[1], MSBC_SILENCE[2], MSBC_SILENCE[4], MSBC_SILENCE[5], MSBC_SILENCE[6], MSBC_SILENCE[7]] {
            for i in (0..8).rev() {
                let top = crc >> 7;
                crc <<= 1;
                if top ^ ((byte >> i) & 1) == 1 {
                    crc ^= 0x1d;
                }
            }
        }
        assert_eq!(crc, MSBC_SILENCE[3]);
        // Zero scale factors give bit allocation [4,4,3,3,3,3,3,3] (bitpool 26); a zero sample
        // quantizes to (2^bits - 1) / 2. 15 blocks of that, padded to a byte.
        let mut bits = String::new();
        for _ in 0..15 {
            for b in [4u32, 4, 3, 3, 3, 3, 3, 3] {
                bits += &format!("{:0w$b}", ((1u32 << b) - 1) / 2, w = b as usize);
            }
        }
        while bits.len() % 8 != 0 {
            bits.push('0');
        }
        let samples: Vec<u8> = (0..bits.len()).step_by(8).map(|i| u8::from_str_radix(&bits[i..i + 8], 2).unwrap()).collect();
        assert_eq!(samples, MSBC_SILENCE[8..]);
    }

    #[test]
    fn msbc_queue_stays_short() {
        let mut feed = Feed::new(at::MSBC);
        let mut dropped = 0;
        for i in 0..10 {
            dropped += feed.push(&frame(H2_SEQ[i % 4], i as u8));
        }
        // Trimmed to 2 at the 5th and 8th frame: 3 + 3 dropped, frames 6..=9 left.
        assert_eq!(feed.frames.len(), MSBC_HIGH_FRAMES);
        assert_eq!(dropped, 6 * MSBC_FRAME);
        let (out, _) = feed.take(MSBC_FRAME);
        assert_eq!(out[3], 6); // the oldest frames went first
    }

    #[test]
    fn pcm_pads_with_silence_and_caps_delay() {
        let mut feed = Feed::new(at::CVSD);
        feed.push(&[1, 2, 3, 4]);
        let (out, short) = feed.take(8);
        assert_eq!(out, vec![1, 2, 3, 4, 0, 0, 0, 0]);
        assert_eq!(feed.packet(), 48);
        assert!(short);
        let dropped = feed.push(&vec![9u8; 1000]);
        assert_eq!(dropped, 1000 - PCM_LOW);
        assert_eq!(feed.pcm.len(), PCM_LOW);
    }
}
