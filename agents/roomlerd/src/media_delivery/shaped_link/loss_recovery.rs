// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5424 — a direct path that loses packets, as a viewer on a busy Wi-Fi
//! network met it on 2026-12-28: a 14 ms round trip, 5 to 8 % of the agent's
//! packets lost, one to five at a time, in seconds that lose much between
//! seconds that lose little, and a packet out of order by at most two places.
//!
//! The load is screen content at 0.2 to 0.7 Mbit/s: small frames at 25 to 30 a
//! second, a large one now and then, a key frame every 20 s, and a still
//! screen's pauses. It is offered by the clock and never held back, so a
//! frame's age is the time from its capture to its last byte at the viewer.
//!
//! The clock is tokio's, paused ([`link_now`]): a run of minutes takes
//! seconds, and a seed gives the same losses on every host.
//!
//! What it does not prove: the far end is this crate's SCTP, not a browser's,
//! and neither end's timers are as late as a busy host makes them.

use super::*;
use webrtc::sctp::stream::Stream;

mod closed_loop;
mod limited;

/// The path: wide beside the load, as the Wi-Fi link was.
const BPS: u64 = 20_000_000;
/// With up to [`JITTER`] each way, a round trip of 12 to 16 ms.
const ONE_WAY: Duration = Duration::from_millis(6);
const JITTER: Duration = Duration::from_millis(2);
const DEEP: Duration = Duration::from_secs(60);
/// What a browser's viewer offers (dcSCTP's receive buffer, 5 MiB).
const VIEWER_WINDOW: u32 = 5 * 1024 * 1024;
/// What every association of the agent's sets (#5043).
const PACKET: u32 = 1_188;
const PIECE: usize = 16 * 1024;
/// Each message's head: its frame's number and length, 8 B each.
const HEAD: usize = 16;
/// The load's key frame, and the least of one.
const KEY: usize = 50_000;
/// The gaps' lengths in the captures: 210 of one packet, 54 of two, ...
const GAPS: [u64; 5] = [210, 54, 18, 8, 2];
/// The longest a gap lasts: five packets at 25 a second. A gap counted in
/// packets alone would swallow a timer's lone retransmissions, seconds apart.
const GAP_WITHIN: Duration = Duration::from_millis(200);
/// A frame older than this is a freeze that a person sees.
const FROZEN: Duration = Duration::from_millis(300);

/// A draw in 0..1.
fn unit(state: &mut u64) -> f64 {
    (draw(state) >> 11) as f64 / (1_u64 << 53) as f64
}

/// One direction's losses and reordering.
#[derive(Debug, Clone, Copy)]
struct Weather {
    /// The share of packets lost in a clean stretch and in a bad one.
    clean: f64,
    bad: f64,
    /// The mean length of each; a zero `bad_for` has none.
    clean_for: Duration,
    bad_for: Duration,
    /// The share of packets that one or two later ones overtake.
    reorder: f64,
}

impl Weather {
    /// Captures 1 and 2: 6.3 % over all, in clusters.
    const CLUSTERED: Self = Self {
        clean: 0.01,
        bad: 0.15,
        clean_for: Duration::from_secs(5),
        bad_for: Duration::from_secs(3),
        reorder: 0.03,
    };
    /// Captures 3 and 4: 7 %, spread out.
    const SPREAD: Self = Self {
        clean: 0.07,
        bad: 0.07,
        clean_for: Duration::from_secs(5),
        bad_for: Duration::ZERO,
        reorder: 0.03,
    };
}

struct Sky {
    weather: Weather,
    /// Two sequences: the stretches, which follow the clock alone, and the
    /// packets' own draws.
    stretches: u64,
    packets: u64,
    bad: bool,
    until: Instant,
    /// Packets of the gap under way still to lose, and when it ends whatever
    /// is left of it ([`GAP_WITHIN`]).
    gap: u64,
    gap_ends: Instant,
}

impl Sky {
    fn new(weather: Weather, seed: u64) -> Self {
        Self {
            weather,
            stretches: seed ^ 0x51ab_3c11,
            packets: seed ^ 0x77d0_19e5_0000,
            bad: true,
            until: link_now(),
            gap: 0,
            gap_ends: link_now(),
        }
    }

    fn loses(&mut self, now: Instant) -> bool {
        while now >= self.until {
            self.bad = !self.bad && !self.weather.bad_for.is_zero();
            let mean = if self.bad {
                self.weather.bad_for
            } else {
                self.weather.clean_for
            };
            // Half to one and a half times the mean.
            self.until += mean.mul_f64(0.5 + unit(&mut self.stretches));
        }
        if self.gap > 0 && now < self.gap_ends {
            self.gap -= 1;
            return true;
        }
        let share = if self.bad {
            self.weather.bad
        } else {
            self.weather.clean
        };
        let total: u64 = GAPS.iter().sum();
        let mean = (1..).zip(GAPS).map(|(n, w)| n * w).sum::<u64>() as f64 / total as f64;
        if unit(&mut self.packets) >= share / (mean * (1.0 - share)) {
            return false;
        }
        let mut at = draw(&mut self.packets) % total;
        for (more, weight) in (0..).zip(GAPS) {
            if at < weight {
                self.gap = more;
                self.gap_ends = now + GAP_WITHIN;
                break;
            }
            at -= weight;
        }
        true
    }
}

/// One packet an end sent.
#[derive(Debug, Clone)]
struct Flown {
    lost: bool,
    data: Vec<DataChunk>,
    sack: bool,
}

/// A packet that later ones overtake: its number, how many still, and it.
type Overtaken = (u64, u8, Vec<u8>);

/// An end of the link whose packets meet a [`Weather`] ahead of it.
struct Air {
    link: Arc<ShapedConn>,
    still: Option<Standstill>,
    sky: Option<StdMutex<Sky>>,
    held: Arc<StdMutex<Option<Overtaken>>>,
    log: Arc<StdMutex<Vec<Flown>>>,
}

/// #5466 — a link that stands still in its `outages` keeps the first `holds` bytes of
/// what comes in each, as the buffer ahead of it does, and drops the rest.
struct Standstill {
    outages: Outages,
    holds: u64,
    /// The outage counted last, and what it kept.
    kept: StdMutex<(Option<Instant>, u64)>,
}

impl Standstill {
    fn drops(&self, now: Instant, len: usize) -> bool {
        let Some(outage) = self.outages.during(now) else {
            return false;
        };
        let mut kept = self.kept.lock().unwrap();
        if kept.0 != Some(outage) {
            *kept = (Some(outage), 0);
        }
        let fits = kept.1 + len as u64 <= self.holds;
        kept.1 += if fits { len as u64 } else { 0 };
        !fits
    }
}

/// The longest a packet waits to be overtaken, as the 238 late packets of the
/// four captures lagged the first that overtook them: half not measurably, a
/// quarter up to 5 ms, the rest up to 13.
fn overtaken_within(state: &mut u64) -> Duration {
    let u = unit(state);
    Duration::from_secs_f64(
        match u {
            u if u < 0.5 => 1.0,
            u if u < 0.75 => 1.0 + 16.0 * (u - 0.5),
            u => 5.0 + 32.0 * (u - 0.75),
        } / 1e3,
    )
}

impl Air {
    fn new(link: ShapedConn, weather: Option<Weather>, seed: u64) -> Self {
        Self {
            link: Arc::new(link),
            still: None,
            sky: weather.map(|w| StdMutex::new(Sky::new(w, seed))),
            held: Arc::default(),
            log: Arc::default(),
        }
    }
}

#[async_trait]
impl Conn for Air {
    async fn connect(&self, _: SocketAddr) -> UResult<()> {
        Ok(())
    }
    async fn recv(&self, buf: &mut [u8]) -> UResult<usize> {
        self.link.recv(buf).await
    }
    async fn recv_from(&self, buf: &mut [u8]) -> UResult<(usize, SocketAddr)> {
        self.link.recv_from(buf).await
    }
    async fn send(&self, b: &[u8]) -> UResult<usize> {
        let now = link_now();
        let (data, sack) = chunks_of(b);
        // The handshake always passes.
        let (lost, overtaken) = match &self.sky {
            Some(sky) if !data.is_empty() || sack.is_some() => {
                let mut sky = sky.lock().unwrap();
                let lost = sky.loses(now);
                let reorder = sky.weather.reorder;
                let overtaken = !lost && unit(&mut sky.packets) < reorder;
                (
                    lost,
                    overtaken.then(|| {
                        let places = 1 + draw(&mut sky.packets) % 2;
                        (places, overtaken_within(&mut sky.packets))
                    }),
                )
            }
            _ => (false, None),
        };
        let still = self.still.as_ref();
        let lost = lost || still.is_some_and(|s| s.drops(now, b.len()));
        let n = {
            let mut log = self.log.lock().unwrap();
            log.push(Flown {
                lost,
                data,
                sack: sack.is_some(),
            });
            log.len() as u64
        };
        if lost {
            return Ok(b.len());
        }
        if let Some((places, within)) = overtaken
            && self.held.lock().unwrap().is_none()
        {
            let places = u8::try_from(places).unwrap();
            *self.held.lock().unwrap() = Some((n, places, b.to_vec()));
            let (held, link) = (Arc::clone(&self.held), Arc::clone(&self.link));
            tokio::spawn(async move {
                tokio::time::sleep(within).await;
                let mine = held.lock().unwrap().take_if(|h| h.0 == n);
                if let Some((_, _, p)) = mine {
                    let _ = link.send(&p).await;
                }
            });
            return Ok(b.len());
        }
        let policed = self.link.policed();
        self.link.send(b).await?;
        if self.link.policed() > policed {
            self.log.lock().unwrap()[n as usize - 1].lost = true;
        }
        let due = {
            let mut held = self.held.lock().unwrap();
            if let Some(h) = held.as_mut() {
                h.1 -= 1;
            }
            held.take_if(|h| h.1 == 0)
        };
        if let Some((_, _, p)) = due {
            self.link.send(&p).await?;
        }
        Ok(b.len())
    }
    async fn send_to(&self, b: &[u8], _: SocketAddr) -> UResult<usize> {
        self.send(b).await
    }
    fn local_addr(&self) -> UResult<SocketAddr> {
        Ok(self.link.local)
    }
    fn remote_addr(&self) -> Option<SocketAddr> {
        Some(self.link.remote)
    }
    async fn close(&self) -> UResult<()> {
        Ok(())
    }
    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

/// One frame of the load: when it was captured, from the start, and its bytes.
#[derive(Debug, Clone, Copy)]
struct Frame {
    at: Duration,
    len: usize,
}

/// `secs` seconds of a screen: stretches of 4 to 12 s, a third of them nearly
/// still (25 small frames a second, with pauses), half ordinary, the rest
/// busy, and a key frame every 20 s.
fn screen(seed: u64, secs: u64) -> Vec<Frame> {
    let mut s = seed ^ 0x0bad_5eed;
    let end = Duration::from_secs(secs);
    let (mut at, mut until, mut kind) = (Duration::ZERO, Duration::ZERO, 0.0);
    let mut key = Duration::ZERO;
    let mut frames = Vec::new();
    let between = |s: &mut u64, a: usize, b: usize| {
        a + usize::try_from(draw(s) % (b - a) as u64).unwrap_or(0)
    };
    while at < end {
        if at >= until {
            until = at + Duration::from_millis(4_000 + draw(&mut s) % 8_000);
            kind = unit(&mut s);
        }
        let u = unit(&mut s);
        let len = if at >= key {
            key += Duration::from_secs(20);
            KEY
        } else if kind < 0.3 {
            between(&mut s, 60, 300)
        } else {
            let (small, medium) = if kind < 0.75 {
                (0.80, 0.97)
            } else {
                (0.55, 0.94)
            };
            match u {
                u if u < small => between(&mut s, 150, 900),
                u if u < medium => between(&mut s, 1_500, 6_000),
                _ => between(&mut s, 8_000, 24_000),
            }
        };
        frames.push(Frame { at, len });
        let mut gap = if kind < 0.3 { 40_000 } else { 33_333 };
        if kind < 0.3 && unit(&mut s) < 0.04 {
            gap += 100_000 + draw(&mut s) % 700_000;
        }
        at += Duration::from_micros(gap - 3_000 + draw(&mut s) % 6_000);
    }
    frames
}

/// What one run showed.
#[derive(Debug, Default, Clone)]
struct Run {
    /// Each frame's age at the viewer, ms, in the order written, and the key
    /// frames'.
    ages: Vec<f64>,
    keys: Vec<f64>,
    /// Frames that never came.
    missing: usize,
    /// The spans in which the oldest frame owed was over [`FROZEN`], ms.
    frozen: Vec<f64>,
    minutes: f64,
    bytes: u64,
    fast: u64,
    t3: u64,
    /// The agent's DATA packets, and those the path lost.
    packets: u64,
    lost: u64,
    /// Chunks sent again after every earlier copy was lost, and after one that
    /// was not.
    needed: u64,
    unneeded: u64,
    sacks: u64,
    /// The congestion window, read every 20 ms.
    cwnd: Vec<u32>,
    /// Chunks found lost by time, those of them sent before, probes, and the
    /// chunks the viewer reported twice.
    by_time: u64,
    by_time_again: u64,
    probes: u64,
    twice: u64,
    /// Cuts of the window taken back.
    taken_back: u64,
}

/// What a cell writes.
enum Load {
    /// Frames by the clock; with a bound, one is skipped while more than that
    /// is buffered, as the pump skips.
    Frames(Vec<Frame>, Option<usize>),
    /// The same, with every frame under so many bytes on a deadline stream, as
    /// `video_deadline=on` sends all but its key frames: unordered, never sent
    /// again (FR-148 D55).
    Deadline(Vec<Frame>, usize),
    /// Messages of [`PIECE`] as fast as they leave, for this long.
    Bulk(Duration),
}

/// Both ends of a cell's path, and what to read of them after a run.
struct Path {
    agent: Arc<dyn Conn + Send + Sync>,
    viewer: Arc<dyn Conn + Send + Sync>,
    sent: Box<dyn Fn() -> Vec<Flown> + Send>,
    sacks: Box<dyn Fn() -> u64 + Send>,
}

impl Path {
    fn air(a: Air, b: Air) -> Self {
        let (up, down) = (Arc::clone(&a.log), Arc::clone(&b.log));
        Self {
            agent: Arc::new(a),
            viewer: Arc::new(b),
            sent: Box::new(move || up.lock().unwrap().clone()),
            sacks: Box::new(move || down.lock().unwrap().iter().filter(|p| p.sack).count() as u64),
        }
    }
}

/// Of `log`'s chunks sent again: those whose every earlier copy was lost, and
/// the rest.
fn again(log: &[Flown]) -> (u64, u64) {
    let mut arrived: std::collections::HashMap<u32, bool> = Default::default();
    let (mut needed, mut unneeded) = (0, 0);
    for p in log {
        for c in &p.data {
            match arrived.get_mut(&c.tsn) {
                None => {
                    arrived.insert(c.tsn, !p.lost);
                }
                Some(came) => {
                    if *came {
                        unneeded += 1;
                    } else {
                        needed += 1;
                    }
                    *came |= !p.lost;
                }
            }
        }
    }
    (needed, unneeded)
}

/// The agent's end and the viewer's over `a` and `b`, as the product sets
/// them; `came` holds when each frame's last byte was read.
async fn associate(
    a: Arc<dyn Conn + Send + Sync>,
    b: Arc<dyn Conn + Send + Sync>,
    came: Arc<StdMutex<Vec<Option<Instant>>>>,
    on: bool,
) -> (Association, Arc<Association>) {
    // The viewer's end reports a chunk that came twice, as a browser's does.
    let whole: Arc<StdMutex<std::collections::HashMap<usize, usize>>> = Arc::default();
    let config = |net_conn, window, loss_recovery, name: &str| Config {
        net_conn,
        max_receive_buffer_size: window,
        max_message_size: 0,
        max_packet_size: PACKET,
        loss_recovery,
        name: name.to_owned(),
    };
    let agent = tokio::spawn(Association::client(config(a, 0, on, "agent")));
    let viewer = Association::server(config(b, VIEWER_WINDOW, true, "viewer")).await;
    let (agent, viewer) = (agent.await.unwrap().unwrap(), Arc::new(viewer.unwrap()));
    let reader = Arc::clone(&viewer);
    tokio::spawn(async move {
        while let Some(stream) = reader.accept_stream().await {
            let (came, whole) = (Arc::clone(&came), Arc::clone(&whole));
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65_536];
                while let Ok(n @ HEAD..) = stream.read(&mut buf).await {
                    let i = u64::from_le_bytes(buf[..8].try_into().unwrap()) as usize;
                    let len = u64::from_le_bytes(buf[8..HEAD].try_into().unwrap()) as usize;
                    let got = {
                        let mut whole = whole.lock().unwrap();
                        let got = whole.entry(i).or_default();
                        *got += n;
                        *got
                    };
                    if got == len {
                        came.lock().unwrap()[i] = Some(link_now());
                    }
                }
            });
        }
    });
    (agent, viewer)
}

/// Writes the frame `i` of `len` bytes, in messages of [`PIECE`] at most and
/// none shorter than its head. False when the stream is gone.
async fn write_frame(stream: &Stream, i: usize, len: usize) -> bool {
    let len = len.max(HEAD);
    let mut left = len;
    while left > 0 {
        let n = left.min(PIECE);
        let n = if left - n < HEAD { left } else { n };
        left -= n;
        let mut piece = vec![0x6b_u8; n];
        piece[..8].copy_from_slice(&(i as u64).to_le_bytes());
        piece[8..HEAD].copy_from_slice(&(len as u64).to_le_bytes());
        if stream.write(&Bytes::from(piece)).await.is_err() {
            return false;
        }
    }
    true
}

/// `load` over `path`, the association recovering by time where `on`.
async fn drive(path: Path, load: Load, on: bool) -> Run {
    let deadline = matches!(load, Load::Deadline(..));
    let mut key = KEY;
    let (frames, skip, bulk) = match load {
        Load::Frames(frames, skip) => (frames, skip, None),
        Load::Deadline(frames, least) => {
            key = least;
            (frames, None, None)
        }
        // Room for 100 Mbit/s.
        Load::Bulk(d) => {
            let f = Frame { at: d, len: PIECE };
            (vec![f; d.as_secs() as usize * 763], None, Some(d))
        }
    };
    let came = Arc::new(StdMutex::new(vec![None; frames.len()]));
    let (agent, viewer) = associate(path.agent, path.viewer, Arc::clone(&came), on).await;
    let stream = agent
        .open_stream(1, PayloadProtocolIdentifier::Binary)
        .await
        .unwrap();
    let video = if deadline {
        let video = agent
            .open_stream(2, PayloadProtocolIdentifier::Binary)
            .await
            .unwrap();
        video.set_reliability_params(true, ReliabilityType::Rexmit, 0);
        assert!(agent.mark_deadline_stream(2).await);
        video
    } else {
        Arc::clone(&stream)
    };
    let gauges = agent.gauges();
    let start = link_now();
    let written = Arc::new(StdMutex::new(vec![false; frames.len()]));
    let writer = {
        let (frames, written) = (frames.clone(), Arc::clone(&written));
        tokio::spawn(async move {
            for (i, f) in frames.into_iter().enumerate() {
                if let Some(d) = bulk {
                    while stream.buffered_amount() > 1024 * 1024 {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    if link_now() >= start + d {
                        return;
                    }
                } else {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(start + f.at)).await;
                }
                if skip.is_some_and(|s| stream.buffered_amount() > s) {
                    continue;
                }
                written.lock().unwrap()[i] = true;
                let on = if f.len < key { &video } else { &stream };
                if !write_frame(on, i, f.len).await {
                    return;
                }
            }
        })
    };
    let mut cwnd = Vec::new();
    let end = start + frames.last().map_or(Duration::ZERO, |f| f.at);
    // What a deadline stream lost never comes.
    let give_up = end + Duration::from_secs(if deadline { 10 } else { 60 });
    let owed = || {
        let (came, written) = (came.lock().unwrap(), written.lock().unwrap());
        came.iter()
            .zip(written.iter())
            .any(|(c, w)| *w && c.is_none())
    };
    while link_now() < end || (bulk.is_none() && link_now() < give_up && owed()) {
        cwnd.push(gauges.peek().cwnd);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let g = gauges.peek();
    writer.abort();
    let _ = agent.close().await;
    let _ = viewer.close().await;
    let came = came.lock().unwrap().clone();
    let written = written.lock().unwrap().clone();
    let up = (path.sent)();
    let (needed, unneeded) = again(&up);
    let mut run = Run {
        minutes: (end - start).as_secs_f64() / 60.0,
        fast: g.fast_retransmits,
        t3: g.t3_expiries,
        packets: up.iter().filter(|p| !p.data.is_empty()).count() as u64,
        lost: up.iter().filter(|p| p.lost && !p.data.is_empty()).count() as u64,
        needed,
        unneeded,
        sacks: (path.sacks)(),
        cwnd,
        by_time: g.lost_by_time,
        by_time_again: g.lost_again,
        probes: g.probes,
        twice: g.reported_twice,
        taken_back: g.cuts_taken_back,
        ..Run::default()
    };
    let mut open: Option<(Instant, Instant)> = None;
    for ((f, at), written) in frames.iter().zip(&came).zip(&written) {
        let Some(at) = *at else {
            run.missing += usize::from(*written && bulk.is_none());
            continue;
        };
        run.bytes += f.len as u64;
        if bulk.is_some() {
            continue;
        }
        let age = at.saturating_duration_since(start + f.at);
        run.ages.push(age.as_secs_f64() * 1e3);
        if f.len >= key {
            run.keys.push(age.as_secs_f64() * 1e3);
        }
        if age > FROZEN {
            let from = start + f.at + FROZEN;
            match open.as_mut() {
                Some((_, to)) if from <= *to => *to = (*to).max(at),
                _ => {
                    if let Some((a, b)) = open.replace((from, at)) {
                        run.frozen.push((b - a).as_secs_f64() * 1e3);
                    }
                }
            }
        }
    }
    if let Some((a, b)) = open {
        run.frozen.push((b - a).as_secs_f64() * 1e3);
    }
    run
}

/// The `q`-th percentile of `v`; 0 for none.
fn pct(v: &[f64], q: f64) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    let i = ((v.len() as f64 * q / 100.0) as usize).min(v.len().saturating_sub(1));
    v.get(i).copied().unwrap_or(0.0)
}

/// Runs of one cell, pooled, with the spread over the runs in brackets.
fn report(name: &str, runs: &[Run]) -> String {
    let pool: Vec<f64> = runs.iter().flat_map(|r| r.ages.iter().copied()).collect();
    let cwnd: Vec<f64> = runs
        .iter()
        .flat_map(|r| r.cwnd.iter().map(|&c| f64::from(c)))
        .collect();
    let minutes: f64 = runs.iter().map(|r| r.minutes).sum();
    let sum = |f: fn(&Run) -> u64| runs.iter().map(f).sum::<u64>();
    let spread = |f: &dyn Fn(&Run) -> f64| {
        let v: Vec<f64> = runs.iter().map(f).collect();
        (pct(&v, 0.0), pct(&v, 100.0))
    };
    let per_min = |f: fn(&Run) -> u64| sum(f) as f64 / minutes;
    let (a, b) = spread(&|r| pct(&r.ages, 90.0));
    let (c, d) = spread(&|r| pct(&r.ages, 99.0));
    let (t, u) = spread(&|r| r.t3 as f64 / r.minutes);
    let frozen: f64 = runs.iter().flat_map(|r| &r.frozen).sum::<f64>() / 1e3;
    format!(
        "{name} | runs {} x {:.1} min | age p50 {:.0} p90 {:.0} ({a:.0}-{b:.0}) p99 {:.0} ({c:.0}-{d:.0}) max {:.0} ms | \
         freezes/min {:.1}, {:.1} s/min | T3/min {:.1} ({t:.1}-{u:.1}) | sent again needed {} unneeded {} \
         (fast {}, by time {} again {}, probes {}, twice {}) | cuts {}, taken back {} | lost {:.1} % of {} | {:.0} kbit/s | cwnd p5 {:.0} p50 {:.0} | SACKs/s {:.0} | missing {} | over 200 ms {}",
        runs.len(),
        runs[0].minutes,
        pct(&pool, 50.0),
        pct(&pool, 90.0),
        pct(&pool, 99.0),
        pct(&pool, 100.0),
        runs.iter().map(|r| r.frozen.len()).sum::<usize>() as f64 / minutes,
        frozen / minutes,
        per_min(|r| r.t3),
        sum(|r| r.needed),
        sum(|r| r.unneeded),
        sum(|r| r.fast),
        sum(|r| r.by_time),
        sum(|r| r.by_time_again),
        sum(|r| r.probes),
        sum(|r| r.twice),
        sum(|r| r.cwnd.windows(2).filter(|w| w[1] < w[0]).count() as u64),
        sum(|r| r.taken_back),
        sum(|r| r.lost) as f64 * 100.0 / sum(|r| r.packets).max(1) as f64,
        sum(|r| r.packets),
        sum(|r| r.bytes) as f64 * 8.0 / 60_000.0 / minutes,
        pct(&cwnd, 5.0),
        pct(&cwnd, 50.0),
        sum(|r| r.sacks) as f64 / 60.0 / minutes,
        runs.iter().map(|r| r.missing).sum::<usize>(),
        pool.iter().filter(|&&a| a > 200.0).count(),
    )
}

/// One run on the lossy direct path: the agent's packets under `weather`, the
/// viewer's SACKs under `back`.
async fn lossy_direct(
    weather: Weather,
    back: Option<Weather>,
    seed: u64,
    secs: u64,
    on: bool,
) -> Run {
    let path = lossy_path(Some(weather), back, seed);
    drive(path, Load::Frames(screen(seed, secs), None), on).await
}

fn lossy_path(weather: Option<Weather>, back: Option<Weather>, seed: u64) -> Path {
    noisy_path(BPS, ONE_WAY, weather, back, seed)
}

/// A link of `bps` and `one_way` with [`JITTER`], under `weather` and `back`.
fn noisy_path(
    bps: u64,
    one_way: Duration,
    weather: Option<Weather>,
    back: Option<Weather>,
    seed: u64,
) -> Path {
    noisy_path_holding(bps, one_way, DEEP, weather, back, seed)
}

/// [`noisy_path`] whose bottleneck holds what it sends in `holds`, and drops the rest.
fn noisy_path_holding(
    bps: u64,
    one_way: Duration,
    holds: Duration,
    weather: Option<Weather>,
    back: Option<Weather>,
    seed: u64,
) -> Path {
    let noise = Noise {
        seed,
        jitter: JITTER,
        stall: Duration::ZERO,
        stall_every: Duration::ZERO,
    };
    let (a, b) = shaped_noisy(bps, one_way, holds, noise);
    let a = Air::new(a, weather, seed);
    let b = Air::new(b, back, seed ^ 0xbacc);
    Path::air(a, b)
}

/// #5424 — on a direct path of 14 ms that loses 5 to 8 % of its packets, a
/// loss is repaired within a few round trips, never after the T3-rtx timer's
/// second, whether or not the acknowledgements are lost too.
#[tokio::test(start_paused = true)]
async fn a_loss_on_a_short_path_is_repaired_within_a_few_round_trips() {
    repaired_in_time(true).await;
}

async fn repaired_in_time(on: bool) {
    let mut late = Vec::new();
    for (name, weather, back) in [
        ("clustered", Weather::CLUSTERED, None),
        ("spread", Weather::SPREAD, None),
        (
            "clustered, SACKs too",
            Weather::CLUSTERED,
            Some(Weather::CLUSTERED),
        ),
    ] {
        let mut runs = Vec::new();
        for seed in 1..=5 {
            runs.push(lossy_direct(weather, back, seed, 60, on).await);
        }
        let line = report(name, &runs);
        println!("#5424 {line}");
        let ages: Vec<f64> = runs.iter().flat_map(|r| r.ages.iter().copied()).collect();
        let t3 = runs.iter().map(|r| r.t3).sum::<u64>();
        let missing = runs.iter().map(|r| r.missing).sum::<usize>();
        if missing > 0 || pct(&ages, 90.0) > 150.0 || pct(&ages, 99.0) > 400.0 || t3 > 5 {
            late.push(line);
        }
    }
    assert!(
        late.is_empty(),
        "a loss waited for the timer:\n{}",
        late.join("\n")
    );
}

/// The mesh relay's writer in front of its socket and a 2 Mbit/s link, as the
/// `relay_writer` cells build it.
fn relay_path(bound: Option<Duration>, fragments: bool) -> Path {
    const RELAY_BPS: u64 = 2_000_000;
    let (a, b) = shaped(RELAY_BPS, Duration::from_millis(30), DEEP);
    let hop = 212_992 + RELAY_BPS / 8 * QUEUE_MS / 1000;
    let writer = Arc::new(RelayWriter::new(a.with_hop(hop), bound, fragments));
    let (packets, sacks) = (Arc::clone(&writer), Arc::clone(&writer));
    Path {
        agent: writer,
        viewer: Arc::new(RelayReader::new(b)),
        sent: Box::new(move || {
            let packets = packets.counts().packets.lock().unwrap();
            packets
                .iter()
                .map(|p| Flown {
                    lost: p.lost(),
                    data: p
                        .data
                        .iter()
                        .map(|&(tsn, _)| DataChunk {
                            tsn,
                            stream: 0,
                            ssn: 0,
                            first: false,
                            last: false,
                            len: 0,
                        })
                        .collect(),
                    sack: false,
                })
                .collect()
        }),
        sacks: Box::new(move || sacks.counts().sacks.load(Ordering::Relaxed)),
    }
}

/// A path that holds every packet for `len` every `every` and loses none: a
/// relay over TCP that waits out a retransmission of its own.
fn holding_path(one_way: Duration, every: Duration, len: Duration) -> Path {
    held_and_lossy(one_way, every, len, None, 0)
}

/// As [`holding_path`], and the agent's packets meet `weather` too.
fn held_and_lossy(
    one_way: Duration,
    every: Duration,
    len: Duration,
    weather: Option<Weather>,
    seed: u64,
) -> Path {
    let outages = Outages {
        t0: link_now(),
        every,
        len,
    };
    let (a, b) = shaped_outaged(BPS, one_way, DEEP, outages);
    Path::air(Air::new(a, weather, seed), Air::new(b, None, 0))
}

/// #5466 — a relay of `bps` that loses nothing on its way and stands still for `len`
/// every `every`, both ways, and keeps `holds` bytes of what the agent sends then.
fn standing_path(
    bps: u64,
    one_way: Duration,
    (every, len): (Duration, Duration),
    holds: u64,
) -> Path {
    let outages = Outages {
        t0: link_now(),
        every,
        len,
    };
    let (a, b) = shaped_outaged(bps, one_way, DEEP, outages);
    let mut a = Air::new(a, None, 0);
    a.still = Some(Standstill {
        outages,
        holds,
        kept: StdMutex::default(),
    });
    Path::air(a, Air::new(b, None, 0))
}

/// `cells`' runs of `secs` with the recovery off and on, pooled, printed.
async fn off_and_on(
    name: &str,
    seeds: u64,
    secs: u64,
    cell: impl Fn(u64, u64) -> (Path, Load),
) -> [Pool; 2] {
    let mut pools = Vec::new();
    for on in [false, true] {
        let mut runs = Vec::new();
        for seed in 1..=seeds {
            let (path, load) = cell(seed, secs);
            runs.push(drive(path, load, on).await);
        }
        println!("#5424 {}", report(&format!("{name}, on {on}"), &runs));
        pools.push(Pool::of(&runs));
    }
    pools.try_into().unwrap_or_else(|_| panic!("two"))
}

/// Runs of one cell, added up.
#[derive(Debug, Default)]
struct Pool {
    ages: Vec<f64>,
    keys: Vec<f64>,
    missing: usize,
    t3: u64,
    needed: u64,
    unneeded: u64,
    by_time: u64,
    probes: u64,
    /// Falls of the congestion window.
    cuts: usize,
    bytes: u64,
}

impl Pool {
    fn of(runs: &[Run]) -> Self {
        let mut p = Self::default();
        for r in runs {
            p.ages.extend(&r.ages);
            p.keys.extend(&r.keys);
            p.missing += r.missing;
            p.t3 += r.t3;
            p.needed += r.needed;
            p.unneeded += r.unneeded;
            p.by_time += r.by_time;
            p.probes += r.probes;
            p.cuts += r.cwnd.windows(2).filter(|w| w[1] < w[0]).count();
            p.bytes += r.bytes;
        }
        p
    }

    fn age(&self, q: f64) -> f64 {
        pct(&self.ages, q)
    }
}

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn on_screen(path: Path, seed: u64, secs: u64) -> (Path, Load) {
    (path, Load::Frames(screen(seed, secs), None))
}

fn in_bulk(path: Path, secs: u64) -> (Path, Load) {
    (path, Load::Bulk(Duration::from_secs(secs)))
}

/// A share of the packets lost, one at a time for the most part, and none
/// reordered.
fn losing(share: f64) -> Weather {
    Weather {
        clean: share,
        reorder: 0.0,
        ..Weather::SPREAD
    }
}

/// The kept negative control: with the recovery off, which is what
/// `rc_media_legacy=sctp_recovery` gives, the same path freezes.
#[tokio::test(start_paused = true)]
#[should_panic(expected = "a loss waited for the timer")]
async fn off_a_loss_on_a_short_path_waits_for_the_timer() {
    repaired_in_time(false).await;
}

/// RFC 9260 §7.2.4: on a 300 ms path a copy of the first chunk out gives T3-rtx
/// its whole wait again. Without that it expired before the copy's answer,
/// about three times a minute, cut the window to a packet and sent again what
/// was on its way. The load, a small frame every 100 ms, is within the four
/// packets a round trip that such a path's window falls to.
#[tokio::test(start_paused = true)]
async fn a_loss_on_a_long_path_leaves_the_timer_time_for_its_copy() {
    let [off, on] = off_and_on("300 ms, spread", 5, 60, |seed, secs| {
        let path = noisy_path(BPS, ms(150), Some(Weather::SPREAD), None, seed);
        let frames = (0..secs * 10).map(|i| Frame {
            at: ms(i * 100),
            len: 200 + (i % 5) as usize * 100,
        });
        (path, Load::Frames(frames.collect(), None))
    })
    .await;
    assert_eq!((on.missing, off.missing), (0, 0));
    assert!(on.t3 <= 1 && off.t3 > 10, "{} and {}", on.t3, off.t3);
    assert!(on.unneeded <= 15, "{} needless", on.unneeded);
    assert!(on.age(99.0) < off.age(99.0) / 1.5, "{}", on.age(99.0));
}

/// The first flight lost whole: its timeout is a second from the handshake's
/// round trip, where one that measured nothing yet waits three.
#[tokio::test(start_paused = true)]
async fn a_lost_first_flight_waits_a_second_and_not_three() {
    let first = Weather {
        clean: 1.0,
        bad: 0.0,
        clean_for: ms(400),
        bad_for: Duration::from_secs(3_600),
        reorder: 0.0,
    };
    let [off, on] = off_and_on("first flight", 3, 5, |seed, _| {
        let frame = Frame {
            at: Duration::ZERO,
            len: 3_000,
        };
        let path = lossy_path(Some(first), None, seed);
        (path, Load::Frames(vec![frame], None))
    })
    .await;
    assert!(on.ages.iter().all(|&a| a < 1_200.0), "{:?}", on.ages);
    assert!(off.ages.iter().all(|&a| a > 2_900.0), "{:?}", off.ages);
}

/// A path that holds its packets and loses none, up to 900 ms, as a relay over
/// TCP does while it waits out a retransmission of its own; and the mesh
/// relay's writer. Nothing goes twice, no probe goes and no window is cut: the
/// pictures come when they come with the recovery off.
#[tokio::test(start_paused = true)]
async fn a_path_that_only_holds_packets_is_left_alone() {
    let holds = [(7, 300), (7, 600), (30, 600), (40, 752), (30, 900)];
    for (one_way, held) in holds {
        let name = format!("{one_way} ms, held {held}");
        let [off, on] = off_and_on(&name, 3, 60, |seed, secs| {
            on_screen(holding_path(ms(one_way), ms(4_000), ms(held)), seed, secs)
        })
        .await;
        left_alone(&name, &off, &on);
    }
    let [off, on] = off_and_on("relay", 3, 60, |seed, secs| {
        on_screen(relay_path(Some(ms(100)), false), seed, secs)
    })
    .await;
    left_alone("relay", &off, &on);
}

fn left_alone(name: &str, off: &Pool, on: &Pool) {
    let did = (on.t3, on.needed, on.unneeded, on.by_time, on.probes);
    assert_eq!(did, (0, 0, 0, 0, 0), "{name}");
    assert_eq!((on.cuts, on.missing), (0, 0), "{name}");
    for q in [50.0, 90.0, 99.0] {
        let (on, off) = (on.age(q), off.age(q));
        assert!(
            on <= off * 1.02 + 1.0,
            "{name}: p{q} {on:.0} ms for {off:.0}"
        );
    }
}

/// A path that reorders by one or two places and loses nothing: a chunk that
/// was only late may go twice, now and then, and no picture is later for it.
/// 3 % is what the captures show.
#[tokio::test(start_paused = true)]
async fn a_path_that_reorders_costs_a_resend_now_and_then() {
    for (share, most) in [(0.03, 3), (0.10, 15)] {
        let weather = Weather {
            reorder: share,
            ..losing(0.0)
        };
        let [off, on] = off_and_on(&format!("reorders {share}"), 5, 60, |seed, secs| {
            on_screen(lossy_path(Some(weather), None, seed), seed, secs)
        })
        .await;
        assert_eq!((on.missing, on.t3), (0, 0));
        assert!(on.unneeded <= most, "{} at {share}", on.unneeded);
        assert!(on.age(99.0) <= off.age(99.0) + 5.0, "{share}");
    }
}

/// A path that both loses packets and holds them: the freezes end. A probe
/// into a hold resends what is only late, a cost taken with open eyes.
#[tokio::test(start_paused = true)]
async fn a_path_that_loses_and_holds_no_longer_freezes() {
    let [off, on] = off_and_on("clustered, held 600", 5, 60, |seed, secs| {
        let w = Some(Weather::CLUSTERED);
        on_screen(
            held_and_lossy(ms(7), ms(4_000), ms(600), w, seed),
            seed,
            secs,
        )
    })
    .await;
    assert_eq!(on.missing, 0);
    assert!(on.t3 <= 2 && off.t3 > 30, "{} and {}", on.t3, off.t3);
    assert!(on.age(99.0) < 800.0, "{}", on.age(99.0));
    assert!(on.unneeded < 200, "{} needless", on.unneeded);
}

/// A policer drops what comes over its rate, copies too, and a queue what does
/// not fit: the window is cut for a copy lost as for a chunk, at most once a
/// round trip, and more gets through than with the recovery off.
#[tokio::test(start_paused = true)]
async fn a_path_that_drops_what_is_over_its_rate_carries_no_less() {
    let policed = |bps, depth| {
        let (a, b) = shaped(50_000_000, ms(10), DEEP);
        let a = a.with_policer(bps, depth);
        Path::air(Air::new(a, None, 0), Air::new(b, None, 0))
    };
    let queued = |queue| {
        let (a, b) = shaped(8_000_000, ms(20), queue);
        Path::air(Air::new(a, None, 0), Air::new(b, None, 0))
    };
    let [off, on] = off_and_on("screen, policed", 5, 60, |seed, secs| {
        on_screen(policed(1_500_000, 15_000), seed, secs)
    })
    .await;
    assert_eq!((on.missing, on.t3), (0, 0));
    assert!(on.age(99.0) < off.age(99.0) / 2.0, "{}", on.age(99.0));
    type Cell<'a> = (&'a str, f64, Box<dyn Fn(u64) -> Path + 'a>);
    let cells: [Cell; 4] = [
        ("policed", 1.2, Box::new(|_| policed(4_000_000, 30_000))),
        ("a short queue", 1.0, Box::new(|_| queued(ms(50)))),
        ("a deep queue", 1.2, Box::new(|_| queued(ms(400)))),
        (
            "1 % lost",
            1.0,
            Box::new(|seed| lossy_path(Some(losing(0.01)), None, seed)),
        ),
    ];
    for (name, times, path) in cells {
        let [off, on] = off_and_on(&format!("bulk, {name}"), 2, 20, |seed, secs| {
            in_bulk(path(seed), secs)
        })
        .await;
        assert_eq!(on.t3, 0, "{name}");
        let (on, off) = (on.bytes as f64, off.bytes as f64);
        assert!(on >= off * times, "{name}: {on:.0} B for {off:.0}");
    }
}

/// FR-148 D55's deadline stream on this path: what it loses it does not send
/// again, and the recovery leaves it so. Its frames come as they came, and the
/// key frames, on the reliable stream beside it, no later.
#[tokio::test(start_paused = true)]
async fn a_deadline_stream_loses_no_more_and_its_key_frames_come_no_later() {
    for (name, weather) in [
        ("clustered", Weather::CLUSTERED),
        ("spread", Weather::SPREAD),
    ] {
        let [off, on] = off_and_on(&format!("deadline, {name}"), 5, 60, |seed, secs| {
            let path = lossy_path(Some(weather), None, seed);
            (path, Load::Deadline(screen(seed, secs), KEY))
        })
        .await;
        println!("    keys: off {:.0?}, on {:.0?}", off.keys, on.keys);
        assert!(on.age(99.0) <= off.age(99.0), "{}", on.age(99.0));
        assert!(
            on.missing as f64 <= off.missing as f64 * 1.1,
            "{} lost for {}",
            on.missing,
            off.missing
        );
        assert_eq!(on.keys.len(), off.keys.len());
        assert!(pct(&on.keys, 100.0) <= pct(&off.keys, 100.0));
        assert!(on.t3 <= off.t3, "{} and {}", on.t3, off.t3);
    }
}

/// `sessions` runs of `cell` with the recovery off, and as many with it on,
/// each on a thread and a paused clock of its own.
fn sessions_of(sessions: u64, cell: impl Fn(u64) -> (Path, Load) + Sync) -> [Vec<Run>; 2] {
    let next = AtomicU64::new(0);
    let runs = StdMutex::new(Vec::new());
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get().min(10));
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= 2 * sessions {
                        return;
                    }
                    let run = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .start_paused(true)
                        .build()
                        .unwrap()
                        .block_on(async {
                            let (path, load) = cell(i / 2 + 1);
                            drive(path, load, i % 2 == 1).await
                        });
                    runs.lock().unwrap().push((i, run));
                }
            });
        }
    });
    let mut runs = runs.into_inner().unwrap();
    runs.sort_by_key(|r| r.0);
    let (off, on): (Vec<_>, Vec<_>) = runs.into_iter().partition(|r| r.0 % 2 == 0);
    [off, on].map(|v| v.into_iter().map(|r| r.1).collect())
}

/// 90 s of a person's screen (`closed_loop::person`), whose scroll makes
/// frames of `scroll` bytes on average.
fn scrolled(seed: u64, scroll: usize) -> Load {
    let frames = closed_loop::person(seed, 90 * 30, scroll);
    let frames = (0..).zip(frames).filter_map(|(k, w)| {
        w.map(|(len, _)| Frame {
            at: Duration::from_nanos(1_000_000_000 / 30) * k,
            len,
        })
    });
    Load::Frames(frames.collect(), None)
}

/// The bar of #5424: a path that loses nothing and delivers a `share` of its
/// packets a place or two late, under a person's scroll, shows its pictures as
/// soon as with the recovery off. A window halved for a late packet as a scroll
/// begins fails it.
fn a_scroll_is_as_quick_as_before(sessions: u64, shares: &[f64]) {
    let mut late = Vec::new();
    for &reorder in shares {
        for scroll in [25_000, 80_000] {
            let weather = Weather {
                reorder,
                ..losing(0.0)
            };
            let [off, on] = sessions_of(sessions, |seed| {
                let path = lossy_path(Some(weather), None, seed);
                (path, scrolled(seed, scroll))
            });
            let taken_back = on.iter().map(|r| r.taken_back).sum::<u64>();
            let [off, on] = [off, on].map(|runs| Pool::of(&runs));
            let name = format!("reorders {reorder}, scroll {} kB", scroll / 1_000);
            for (arm, p) in [("off", &off), ("on", &on)] {
                println!(
                    "#5424 {name}, {arm}: p50 {:.0} p90 {:.0} p99 {:.1} p99.9 {:.1} worst {:.1} ms",
                    p.age(50.0),
                    p.age(90.0),
                    p.age(99.0),
                    p.age(99.9),
                    p.age(100.0)
                );
            }
            println!(
                "    late taken for lost {}, cuts taken back {taken_back}",
                on.by_time
            );
            assert_eq!((on.missing, on.t3), (0, 0), "{name}");
            assert!(on.by_time > 0, "{name}: nothing was taken for lost");
            for q in [99.0, 99.9, 100.0] {
                let (on, off) = (on.age(q), off.age(q));
                let most = if q < 100.0 {
                    (off * 1.1).max(off + 3.0)
                } else {
                    off * 1.25
                };
                if on > most {
                    late.push(format!("{name}: p{q} {on:.1} ms for {off:.1}"));
                }
            }
        }
    }
    assert!(
        late.is_empty(),
        "later than with the recovery off: {late:#?}"
    );
}

/// The bar on a part of its sessions. At 3 %, the share the captures show, a
/// cut that is never given back meets a scroll's start in five sets of twelve
/// sessions of eight; at 10 % in all eight.
#[test]
fn a_scroll_on_a_path_that_reorders_is_as_quick_as_before() {
    a_scroll_is_as_quick_as_before(12, &[0.03, 0.10]);
}

/// All of it.
#[test]
#[ignore = "25 min of one core, over ten threads"]
fn a_scroll_on_a_path_that_reorders_over_the_whole_bar() {
    a_scroll_is_as_quick_as_before(60, &[0.03, 0.10]);
}

/// A loss is a loss: where the path loses packets and reorders none, on the
/// SACKs' way too, no cut is taken back.
#[test]
fn a_path_that_loses_packets_keeps_its_cuts() {
    for (weather, back) in [(Weather::CLUSTERED, true), (Weather::SPREAD, false)] {
        let weather = Weather {
            reorder: 0.0,
            ..weather
        };
        let [_, on] = sessions_of(8, |seed| {
            let path = lossy_path(Some(weather), back.then_some(weather), seed);
            (path, Load::Frames(screen(seed, 60), None))
        });
        println!("#5424 {}", report("loses, reorders none", &on));
        let sum = |f: fn(&Run) -> u64| on.iter().map(f).sum::<u64>();
        assert!(sum(|r| r.needed) > 1_000);
        assert_eq!(sum(|r| r.taken_back), 0);
    }
}

/// An outage of 1 to 3 s with a deadline stream's flight behind a reliable
/// chunk: what the stream gave up is never acknowledged, and no FORWARD TSN
/// passes the reliable chunk, so that chunk has to go again beside it. Every
/// reliable message comes, and the stream goes on. Each message is a packet:
/// one only partly out as T3-rtx expires is another matter.
#[tokio::test(start_paused = true)]
async fn a_deadline_stream_outlasts_an_outage() {
    let outages = Weather {
        clean: 0.0,
        bad: 1.0,
        clean_for: ms(6_000),
        bad_for: ms(2_000),
        reorder: 0.0,
    };
    const RELIABLE: usize = 1_100;
    let secs = 60;
    let [off, on] = off_and_on("deadline, outages", 5, secs, |seed, secs| {
        let frame = |i: u64| Frame {
            at: ms(i * 33),
            len: if i.is_multiple_of(15) {
                RELIABLE
            } else {
                1_000
            },
        };
        let frames = (0..secs * 30).map(frame).collect();
        let path = lossy_path(Some(outages), None, seed);
        (path, Load::Deadline(frames, RELIABLE))
    })
    .await;
    let reliable = 5 * secs as usize * 2;
    assert!(off.t3 > 10, "{} outages reached the timer", off.t3);
    assert_eq!((off.keys.len(), on.keys.len()), (reliable, reliable));
    assert!(
        on.missing as f64 <= off.missing as f64 * 1.1,
        "{} given up for {}",
        on.missing,
        off.missing
    );
}
