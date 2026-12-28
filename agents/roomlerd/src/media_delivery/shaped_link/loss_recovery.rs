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

/// An end of the link whose packets meet a [`Weather`] ahead of it.
struct Air {
    link: Arc<ShapedConn>,
    sky: Option<StdMutex<Sky>>,
    /// A packet that later ones overtake: its number, how many still, and it.
    held: Arc<StdMutex<Option<(u64, u8, Vec<u8>)>>>,
    log: Arc<StdMutex<Vec<Flown>>>,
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
        self.link.send(b).await?;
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
            50_000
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
    /// Each frame's age at the viewer, ms, in the order written.
    ages: Vec<f64>,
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
) -> (Association, Arc<Association>) {
    let config = |net_conn, window, name: &str| Config {
        net_conn,
        max_receive_buffer_size: window,
        max_message_size: 0,
        max_packet_size: PACKET,
        name: name.to_owned(),
    };
    let agent = tokio::spawn(Association::client(config(a, 0, "agent")));
    let viewer = Association::server(config(b, VIEWER_WINDOW, "viewer")).await;
    let (agent, viewer) = (agent.await.unwrap().unwrap(), Arc::new(viewer.unwrap()));
    let reader = Arc::clone(&viewer);
    tokio::spawn(async move {
        while let Some(stream) = reader.accept_stream().await {
            let came = Arc::clone(&came);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65_536];
                while let Ok(n @ 9..) = stream.read(&mut buf).await {
                    let i = u64::from_le_bytes(buf[..8].try_into().unwrap()) as usize;
                    let last = buf[8] == 1;
                    if last && n >= 9 {
                        came.lock().unwrap()[i] = Some(link_now());
                    }
                }
            });
        }
    });
    (agent, viewer)
}

/// `frames` over the link of `a` and `b`, the agent's end first.
async fn drive(a: Air, b: Air, frames: &[Frame]) -> Run {
    let (up, down) = (Arc::clone(&a.log), Arc::clone(&b.log));
    let came = Arc::new(StdMutex::new(vec![None; frames.len()]));
    let (agent, viewer) = associate(Arc::new(a), Arc::new(b), Arc::clone(&came)).await;
    let stream = agent
        .open_stream(1, PayloadProtocolIdentifier::Binary)
        .await
        .unwrap();
    let gauges = agent.gauges();
    let start = link_now();
    let writer = {
        let frames = frames.to_vec();
        tokio::spawn(async move {
            for (i, f) in (0_u64..).zip(frames) {
                tokio::time::sleep_until(tokio::time::Instant::from_std(start + f.at)).await;
                let mut left = f.len.max(16);
                while left > 0 {
                    let n = left.min(PIECE);
                    // No piece shorter than its head.
                    let n = if left - n < 16 { left } else { n };
                    left -= n;
                    let mut piece = vec![0x6b_u8; n];
                    piece[..8].copy_from_slice(&i.to_le_bytes());
                    piece[8] = u8::from(left == 0);
                    if stream.write(&Bytes::from(piece)).await.is_err() {
                        return;
                    }
                }
            }
        })
    };
    let mut cwnd = Vec::new();
    let end = start + frames.last().map_or(Duration::ZERO, |f| f.at);
    let give_up = end + Duration::from_secs(60);
    while link_now() < end
        || (link_now() < give_up && came.lock().unwrap().iter().any(Option::is_none))
    {
        cwnd.push(gauges.peek().cwnd);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let g = gauges.peek();
    writer.abort();
    let _ = agent.close().await;
    let _ = viewer.close().await;
    let came = came.lock().unwrap().clone();
    let up = up.lock().unwrap().clone();
    let (needed, unneeded) = again(&up);
    let mut run = Run {
        minutes: (end - start).as_secs_f64() / 60.0,
        fast: g.fast_retransmits,
        t3: g.t3_expiries,
        packets: up.iter().filter(|p| !p.data.is_empty()).count() as u64,
        lost: up.iter().filter(|p| p.lost && !p.data.is_empty()).count() as u64,
        needed,
        unneeded,
        sacks: down.lock().unwrap().iter().filter(|p| p.sack).count() as u64,
        cwnd,
        ..Run::default()
    };
    let mut open: Option<(Instant, Instant)> = None;
    for (f, at) in frames.iter().zip(&came) {
        let Some(at) = *at else {
            run.missing += 1;
            continue;
        };
        run.bytes += f.len as u64;
        let age = at.saturating_duration_since(start + f.at);
        run.ages.push(age.as_secs_f64() * 1e3);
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
         (fast {}) | lost {:.1} % of {} | {:.0} kbit/s | cwnd p5 {:.0} p50 {:.0} | SACKs/s {:.0} | missing {}",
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
        sum(|r| r.lost) as f64 * 100.0 / sum(|r| r.packets).max(1) as f64,
        sum(|r| r.packets),
        sum(|r| r.bytes) as f64 * 8.0 / 60_000.0 / minutes,
        pct(&cwnd, 5.0),
        pct(&cwnd, 50.0),
        sum(|r| r.sacks) as f64 / 60.0 / minutes,
        runs.iter().map(|r| r.missing).sum::<usize>(),
    )
}

/// One run on the lossy direct path: the agent's packets under `weather`, the
/// viewer's SACKs under `back`.
async fn lossy_direct(weather: Weather, back: Option<Weather>, seed: u64, secs: u64) -> Run {
    let noise = Noise {
        seed,
        jitter: JITTER,
        stall: Duration::ZERO,
        stall_every: Duration::ZERO,
    };
    let (a, b) = shaped_noisy(BPS, ONE_WAY, DEEP, noise);
    let a = Air::new(a, Some(weather), seed);
    let b = Air::new(b, back, seed ^ 0xbacc);
    drive(a, b, &screen(seed, secs)).await
}

/// #5424 — on a direct path of 14 ms that loses 5 to 8 % of its packets, a
/// loss is repaired within a few round trips, never after the T3-rtx timer's
/// second, whether or not the acknowledgements are lost too.
#[tokio::test(start_paused = true)]
async fn a_loss_on_a_short_path_is_repaired_within_a_few_round_trips() {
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
            runs.push(lossy_direct(weather, back, seed, 60).await);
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
