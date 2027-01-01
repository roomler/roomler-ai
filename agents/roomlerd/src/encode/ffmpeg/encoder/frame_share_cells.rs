// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5484 — a frame's share of the target ([`crate::encode::frame_share`]) on the
//! encoders of this host: moving text on a slow path.

//! The time is the cell's own, not the clock's: a frame's capture time and the
//! moment it is encoded are handed in, and the path is reckoned. So a busy host
//! changes none of the numbers, and each cell takes seconds.
//!
//! `cargo test -p roomlerd --lib --features ffmpeg-encoder,vp9-444 --
//! frame_share_cells --ignored --nocapture --test-threads=1`

use super::*;
use crate::encode::charge::Gate;
use std::time::Duration;

/// The issue's own rate: a target of 2.5 Mbit/s, on the ladder's 2.0 rung.
const TARGET: u32 = 2_500_000;
const NVENC: [&str; 3] = ["av1_nvenc", "hevc_nvenc", "h264_nvenc"];

/// A desktop of made-up text, 1920x1200 in the cells: still, but for a pane in
/// its middle that scrolls. Drawn, never captured, so a cell is the same on
/// every host.
struct Page {
    w: usize,
    h: usize,
    rows: usize,
    px: Vec<u8>,
    pane: (usize, usize),
}

impl Page {
    fn new(w: usize, h: usize, pane: (usize, usize)) -> Self {
        let rows = h * 8;
        let mut px = vec![0xf4u8; w * rows * 4];
        let mut s = 0x5484_5eed_u64;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let glyphs: Vec<[u8; 16]> = (0..64)
            .map(|_| {
                let mut g = [0u8; 16];
                for _ in 0..3 {
                    let r = next();
                    let (y, x) = ((r % 11) as usize + 2, (r >> 8) % 6);
                    if r & 0x1_0000 == 0 {
                        g[y] |= 0x7e;
                    } else {
                        for row in g.iter_mut().skip(2).take(11) {
                            *row |= 1 << (x + 1);
                        }
                    }
                }
                g
            })
            .collect();
        for line in 0..rows / 20 {
            let len = 40 + (next() as usize % (w / 8 - 50));
            for c in 4..len {
                let r = next();
                if r % 6 == 0 {
                    continue;
                }
                let g = &glyphs[(r >> 8) as usize % 64];
                for (gy, bits) in g.iter().enumerate() {
                    for gx in 0..8 {
                        if bits >> gx & 1 == 1 {
                            let i = ((line * 20 + gy) * w + c * 8 + gx) * 4;
                            px[i..i + 3].copy_from_slice(&[0x20, 0x20, 0x24]);
                        }
                    }
                }
            }
        }
        Self {
            w,
            h,
            rows,
            px,
            pane,
        }
    }

    /// The page with its pane scrolled by `scroll` rows, captured at `t_us`.
    fn at(&self, scroll: usize, t_us: u64) -> Frame {
        self.drawn(0, scroll, Changed::Pane, t_us)
    }

    /// The same around the pane's text with desktop number `desk` behind it,
    /// and what of it the capture says changed.
    fn drawn(&self, desk: usize, scroll: usize, changed: Changed, t_us: u64) -> Frame {
        let screen = self.w * self.h * 4;
        let desk = desk % (self.rows / self.h);
        let mut buf = self.px[desk * screen..(desk + 1) * screen].to_vec();
        let (pw, ph) = self.pane;
        let (x0, y0) = ((self.w - pw) / 2, (self.h - ph) / 2);
        let rect = |x: usize, y: usize, w: usize, h: usize| crate::capture::DirtyRect {
            x: x as u32,
            y: y as u32,
            w: w as u32,
            h: h as u32,
        };
        let damage = crate::capture::Damage::Tracked(match changed {
            Changed::Nothing => vec![],
            Changed::Pane => vec![rect(x0, y0, pw, ph)],
            Changed::Page => vec![rect(0, 0, self.w, self.h)],
        });
        let from = self.h + scroll % (self.rows - self.h - ph);
        for y in 0..ph {
            let d = ((y0 + y) * self.w + x0) * 4;
            let o = (from + y) * self.w * 4;
            buf[d..d + pw * 4].copy_from_slice(&self.px[o..o + pw * 4]);
        }
        Frame {
            width: self.w as u32,
            height: self.h as u32,
            stride: (self.w * 4) as u32,
            pixel_format: crate::capture::PixelFormat::Bgra,
            data: buf.into(),
            monotonic_us: t_us,
            monitor: 0,
            damage,
            source: None,
        }
    }
}

/// What a picture changes of the one before.
#[derive(Clone, Copy, PartialEq)]
enum Changed {
    Nothing,
    Pane,
    Page,
}

/// A codec context nobody opened: what an encoder's fields are written into,
/// without a driver.
fn unopened() -> Opened {
    let context = codec::Context::new().encoder().video().expect("a context");
    Opened {
        encoder: codec::encoder::video::Encoder(context),
        hw: None,
        #[cfg(all(
            target_os = "windows",
            any(feature = "mf-encoder", feature = "wgc-capture")
        ))]
        gpu: None,
        #[cfg(all(target_os = "macos", feature = "scrap-capture"))]
        vt: None,
        input: super::super::gpu_hint::InputForm::cpu("no driver"),
    }
}

/// An AV1 encoder of NVENC's at 60 frames a second, on the 2.0 rung, over a
/// context nobody opened. It has taken a frame, so the next is no first one.
fn without_a_driver() -> FfmpegEncoder {
    let opened = unopened();
    let rung = 2_000_000;
    FfmpegEncoder {
        encoder_name: "av1_nvenc",
        width: 64,
        height: 64,
        encoder: opened.encoder,
        frame_count: 1,
        spent: false,
        force_keyframe: false,
        plane_y: Vec::new(),
        plane_u: Vec::new(),
        plane_v: Vec::new(),
        chroma444: false,
        packed444: false,
        frame_pool: Vec::new(),
        hw: opened.hw,
        #[cfg(all(
            target_os = "windows",
            any(feature = "mf-encoder", feature = "wgc-capture")
        ))]
        gpu: opened.gpu,
        #[cfg(all(
            target_os = "windows",
            any(feature = "mf-encoder", feature = "wgc-capture")
        ))]
        refused_device: None,
        #[cfg(all(target_os = "macos", feature = "scrap-capture"))]
        vt: opened.vt,
        input: opened.input,
        gpu_form: None,
        fps: 60,
        cq: 23,
        maxrate_bps: rung,
        rate_mode: RateReconfig::InPlaceVbr,
        hrd_pct: 100,
        inplace_rate: false,
        given: Given::at(rung, RateReconfig::InPlaceVbr),
        constrained: false,
        high_refresh: false,
        rate_moves: 0,
        rebuilds: 0,
        swaps: 0,
        idr_count: 0,
        stage: StageTimes::for_new_encoder(),
        gop_override: None,
        counter_pts: false,
    }
}

/// What a pump tells the encoder through its handle reaches the encoder's own
/// fields: the target, the time held, what changed, a key frame, a rate move
/// and a replacement. On no driver, so CI runs it; each frame is refused for
/// its size, after its rate is written.
#[test]
fn what_a_pump_tells_reaches_the_encoders_fields() {
    use crate::encode::thread::EncoderOps;
    const GAP: u64 = 34_000;
    let written = |e: &mut FfmpegEncoder| {
        // SAFETY: the context is the encoder's, and this test's alone.
        unsafe {
            let context = e.encoder.as_mut_ptr();
            ((*context).rc_max_rate, (*context).rc_buffer_size)
        }
    };
    let mut t = 0;
    // One more frame, of a movement whose last was short: `changed` of its ten
    // rows changed, and the gate held it for `held` ms of its gap.
    let mut frame = |e: &mut FfmpegEncoder, changed: u32, held: u64| {
        t += GAP;
        let frame = Frame {
            width: 10,
            height: 10,
            stride: 40,
            pixel_format: PixelFormat::Bgra,
            data: Vec::new().into(),
            monotonic_us: t,
            monitor: 0,
            damage: crate::capture::Damage::Tracked(vec![DirtyRect {
                x: 0,
                y: 0,
                w: 10,
                h: changed,
            }]),
            source: None,
        };
        let gate = Gate {
            gated: Duration::from_millis(held),
            interval: Duration::from_micros(16_667),
        };
        assert!(EncoderOps::encode_charged(e, &frame, Some(gate)).is_err());
        e.given.share.spent(1_000, true);
        written(e)
    };
    let e = &mut without_a_driver();
    // On the rung already: only the target is heard.
    EncoderOps::set_bitrate(e, TARGET);
    for _ in 0..7 {
        frame(e, 4, 0);
    }
    // 34 ms of 2.5 Mbit/s in a sixtieth of a second, whole halves of the rung.
    let lifted = (5_000_000, 200_000);
    assert_eq!(frame(e, 4, 0), lifted, "the target `set_bitrate` heard");
    let rung = (2_000_000, 2_000_000);
    assert_eq!(frame(e, 4, 30), rung, "held for 30 of its 34 ms");
    assert_eq!(frame(e, 4, 0), lifted);
    assert_eq!(frame(e, 10, 0), (2_000_000, 16_000), "all of it changed");
    assert_eq!(frame(e, 4, 0), lifted);
    EncoderOps::request_keyframe(e);
    assert_eq!(frame(e, 4, 0), rung, "a key frame asked for");
    e.force_keyframe = false;
    assert_eq!(frame(e, 4, 0), lifted);
    e.frame_count = 0;
    assert_eq!(frame(e, 4, 0), rung, "an encoder's first frame");
    e.frame_count = 1;
    EncoderOps::note_target(e, 1_600_000);
    assert_eq!(frame(e, 4, 0), (3_000_000, 200_000), "a target noted");

    // A rate move and a replacement write the fields themselves: what is
    // compared with next is theirs.
    let given = |e: &FfmpegEncoder| (e.given.bps, e.given.reservoir);
    EncoderOps::set_bitrate(e, 4_500_000);
    assert_eq!(written(e), (4_500_000, 4_500_000));
    assert_eq!(given(e), (4_500_000, None), "a rate move");
    assert_eq!(frame(e, 4, 0), (9_000_000, 450_000));
    let new = unopened();
    let rebuilt = RebuiltEncoder {
        spec: EncoderOps::rebuild_spec_at(e, 64, 64, 60, 3_000_000).expect("a spec"),
        inner: new.encoder,
        hw: new.hw,
        #[cfg(all(
            target_os = "windows",
            any(feature = "mf-encoder", feature = "wgc-capture")
        ))]
        gpu: new.gpu,
        #[cfg(all(target_os = "macos", feature = "scrap-capture"))]
        vt: new.vt,
        input: new.input,
    };
    assert!(EncoderOps::adopt_rebuilt(e, rebuilt));
    assert_eq!(given(e), (e.maxrate_bps, None), "a replacement");
    (e.frame_count, e.force_keyframe) = (1, false);
    assert_ne!(frame(e, 4, 0).0, 0, "written into the replacement");
    e.adopt_opened(unopened());
    assert_eq!(given(e), (e.maxrate_bps, None), "a reopened one");
}

/// `name` as a session at 60 frames a second opens it, at `target`. `None`:
/// this host has no such encoder.
fn open(name: &str, target: u32) -> Option<FfmpegEncoder> {
    let name = FfmpegEncoder::static_name(name)?;
    let mut e = FfmpegEncoder::new_preferred(name, 1920, 1200, 60, 40_000_000, 0, false).ok()?;
    VideoEncoder::set_bitrate(&mut e, target);
    Some(e)
}

/// One frame of a scenario: when, and how far the pane scrolled since the last.
/// None: the last picture, fed again.
#[derive(Clone, Copy)]
struct Shot {
    ms: f64,
    scroll: usize,
    key: bool,
    /// The whole desktop is another one from here on.
    turn: bool,
}

/// `secs` at `fps` from the end of `shots`, `rows` further at each frame.
fn run_at(shots: &mut Vec<Shot>, secs: f64, fps: f64, rows: usize) {
    let from = shots.last().map_or(0.0, |s| s.ms + 1000.0 / fps);
    for i in 0..(secs * fps).round() as usize {
        shots.push(Shot {
            ms: from + i as f64 * 1000.0 / fps,
            scroll: rows,
            key: false,
            turn: false,
        });
    }
}

/// The field's rhythm until `to`: 8.4 new pictures a second, `rows` further at
/// each, and the last one again each 60 ms between them.
fn run_field(shots: &mut Vec<Shot>, to: f64, rows: usize) {
    let mut gaps = [50.0, 90.0, 130.0, 170.0, 110.0, 160.0].iter().cycle();
    let mut ms = shots.last().map_or(0.0, |s| s.ms + 16.7);
    while ms < to {
        let gap = *gaps.next().unwrap();
        let mut at = 0.0;
        while at < gap {
            shots.push(Shot {
                ms: ms + at,
                scroll: if at == 0.0 { rows } else { 0 },
                key: false,
                turn: false,
            });
            at += 60.0;
        }
        ms += gap;
    }
}

#[derive(Clone, Copy, Debug)]
struct Sent {
    ms: f64,
    bytes: usize,
    qp: f64,
    /// A picture of its own, not the last one fed again.
    new: bool,
    /// The rate it was given, in the encoder's own.
    lift: f64,
    /// From its capture until its first packet leaves, and until it is over.
    queued: f64,
    done: f64,
}

/// Every shot through the encoder, told of its time or not.
fn play(name: &str, target: u32, page: &Page, shots: &[Shot], told: bool) -> Option<Vec<Sent>> {
    let mut e = open(name, target)?;
    let t0 = std::time::Instant::now();
    let (mut y, mut desk, mut taken) = (0, 0, 0.0);
    let sent = shots.iter().map(|s| {
        y += s.scroll;
        desk += usize::from(s.turn);
        if s.scroll > 0 || s.key {
            taken = s.ms;
        }
        let changed = match (s.turn, s.scroll) {
            (true, _) => Changed::Page,
            (_, 0) => Changed::Nothing,
            _ => Changed::Pane,
        };
        if s.key {
            VideoEncoder::request_keyframe(&mut e);
        }
        let f = page.drawn(desk, y, changed, 1_000 + (taken * 1000.0) as u64);
        let gate = told.then_some(Gate {
            gated: Duration::ZERO,
            interval: Duration::from_micros(16_667),
        });
        let at = t0 + Duration::from_micros((s.ms * 1000.0) as u64);
        let p = e.encode_charged(&f, gate, at).expect("encodes");
        Sent {
            ms: s.ms,
            bytes: p.iter().map(|p| p.data.len()).sum(),
            qp: p.first().and_then(|p| p.qp).map_or(-1.0, f64::from),
            new: s.scroll > 0,
            lift: e.given.bps as f64 / e.maxrate_bps as f64,
            queued: 0.0,
            done: 0.0,
        }
    });
    Some(sent.collect())
}

/// What one packet of the path carries.
const PACKET: usize = 1_150;

/// The frames over a path of `bps` that loses `loss` of its packets, each sent
/// again one round trip after it was lost, and handed over in order.
fn carry(sent: &mut [Sent], bps: f64, loss: f64, rtt_ms: f64, seed: u64) {
    use std::collections::VecDeque;
    let mut fresh: VecDeque<(f64, usize, usize)> = VecDeque::new();
    for (i, s) in sent.iter().enumerate() {
        let mut left = s.bytes;
        while left > 0 {
            fresh.push_back((s.ms, i, left.min(PACKET)));
            left -= left.min(PACKET);
        }
    }
    let (mut again, mut t, mut rng) = (VecDeque::<(f64, usize, usize)>::new(), 0.0f64, seed | 1);
    let (mut first, mut over) = (vec![None; sent.len()], vec![0.0f64; sent.len()]);
    while !(fresh.is_empty() && again.is_empty()) {
        let at = |q: &VecDeque<(f64, usize, usize)>| q.front().map_or(f64::MAX, |p| p.0);
        let (a, f) = (at(&again), at(&fresh));
        t = t.max(a.min(f));
        let (_, i, bytes) = if a <= t {
            again.pop_front()
        } else {
            fresh.pop_front()
        }
        .unwrap();
        first[i].get_or_insert(t);
        t += bytes as f64 * 8.0 / bps * 1000.0;
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        if (rng >> 11) as f64 / (1u64 << 53) as f64 <= loss {
            again.push_back((t + rtt_ms, i, bytes));
        } else {
            over[i] = t;
        }
    }
    let mut held = 0.0f64;
    for (i, s) in sent.iter_mut().enumerate() {
        held = held.max(over[i]).max(s.ms);
        s.queued = first[i].unwrap_or(s.ms) - s.ms;
        s.done = held - s.ms;
    }
}

/// What a stretch of a run reads as.
#[derive(Debug)]
struct Read {
    spent: f64,
    qp_new: f64,
    qp_again: f64,
    /// Bytes of the largest frame, and of the largest that was given more.
    largest: usize,
    largest_lifted: usize,
    /// ms: the longest queue at a frame, a frame's wait (mean, longest), the
    /// longest time between two frames' arrivals.
    queue: f64,
    wait: f64,
    longest: f64,
    gap: f64,
}

fn read(r: &[Sent], from: f64, to: f64) -> Read {
    let x: Vec<&Sent> = r.iter().filter(|s| s.ms >= from && s.ms < to).collect();
    let mean = |v: Vec<f64>| v.iter().sum::<f64>() / v.len().max(1) as f64;
    let most = |f: fn(&Sent) -> f64| x.iter().map(|s| f(s)).fold(0.0, f64::max);
    let qp = |new| mean(x.iter().filter(|s| s.new == new).map(|s| s.qp).collect());
    let lifted = x.iter().filter(|s| s.lift > 1.0);
    let bits = x.iter().map(|s| s.bytes).sum::<usize>() as f64 * 8.0;
    Read {
        spent: bits / (to - from) * 1000.0 / f64::from(TARGET) * 100.0,
        qp_new: qp(true),
        qp_again: qp(false),
        largest: x.iter().map(|s| s.bytes).max().unwrap_or(0),
        largest_lifted: lifted.map(|s| s.bytes).max().unwrap_or(0),
        queue: most(|s| s.queued),
        wait: mean(x.iter().map(|s| s.done).collect()),
        longest: most(|s| s.done),
        gap: x
            .windows(2)
            .map(|w| (w[1].ms + w[1].done) - (w[0].ms + w[0].done))
            .fold(0.0, f64::max),
    }
}

/// A stretch over a path that carries 1.15 of the target, and over one that
/// carries as much and loses 15 % of its packets (60 ms there and back; the
/// mean of 40 such paths).
fn over_the_path(what: &str, sent: &[Sent], from: f64, to: f64) -> (Read, Read) {
    let path = f64::from(TARGET) * 1.15;
    let mut clean = sent.to_vec();
    carry(&mut clean, path, 0.0, 0.0, 1);
    let clean = read(&clean, from, to);
    let mut lossy = read(sent, from, to);
    (lossy.queue, lossy.wait, lossy.longest, lossy.gap) = (0.0, 0.0, 0.0, 0.0);
    for seed in 1..=40u64 {
        let mut one = sent.to_vec();
        let seed = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        carry(&mut one, path / 0.85, 0.15, 60.0, seed);
        let one = read(&one, from, to);
        lossy.queue += one.queue / 40.0;
        lossy.wait += one.wait / 40.0;
        lossy.longest += one.longest / 40.0;
        lossy.gap += one.gap / 40.0;
    }
    println!(
        "5484 {what:<34} spent {:>3.0} % | qp new {:>3.0} again {:>3.0} | largest {:>4.1} KB, lifted {:>4.1} KB = {:>2} packets, {:>3.0} ms | queue {:>3.0} wait {:>3.0} longest {:>3.0} gap {:>3.0} ms | 15 % lost: wait {:>3.0} longest {:>3.0} gap {:>3.0} ms",
        clean.spent,
        clean.qp_new,
        clean.qp_again,
        clean.largest as f64 / 1000.0,
        clean.largest_lifted as f64 / 1000.0,
        clean.largest_lifted.div_ceil(PACKET),
        clean.largest_lifted as f64 * 8000.0 / f64::from(TARGET),
        clean.queue,
        clean.wait,
        clean.longest,
        clean.gap,
        lossy.wait,
        lossy.longest,
        lossy.gap,
    );
    (clean, lossy)
}

/// #5484 — text that moves at 20 frames a second, at 2.5 Mbit/s: an encoder
/// that is told how long each frame has is not left a third of the rate.
#[test]
#[ignore = "needs a hardware encoder"]
fn moving_text_at_twenty_frames_a_second_is_given_the_target() {
    use crate::encode::thread::EncoderOps;
    let page = Page::new(1920, 1200, (900, 600));
    let mut failed = Vec::new();
    for name in NVENC {
        let run = |told: bool| -> Option<(f64, f64)> {
            let mut e = open(name, TARGET)?;
            let (mut qp, mut bytes) = (Vec::new(), 0);
            for i in 0..120usize {
                // Two seconds still, then 40 rows a frame.
                let f = page.at(i.saturating_sub(40) * 40, 1_000 + i as u64 * 50_000);
                let gate = told.then_some(Gate {
                    gated: Duration::ZERO,
                    interval: Duration::from_micros(16_667),
                });
                let p = EncoderOps::encode_charged(&mut e, &f, gate).expect("encodes");
                if i >= 50 {
                    qp.push(f64::from(p[0].qp.expect("NVENC says its quantizer")));
                    bytes += p.iter().map(|p| p.data.len()).sum::<usize>();
                }
            }
            let mean = qp.iter().sum::<f64>() / qp.len() as f64;
            Some((mean, bytes as f64 * 8.0 / 3.5 / f64::from(TARGET) * 100.0))
        };
        let (Some((before, spent_before)), Some((now, spent))) = (run(false), run(true)) else {
            println!("5484 {name}: not on this host");
            continue;
        };
        println!(
            "5484 {name}: qp {before:.0} -> {now:.0}, spent {spent_before:.0} % -> {spent:.0} % of the target"
        );
        if now > before * 0.8 {
            failed.push(format!(
                "{name}: qp {now:.0}, {before:.0} at the encoder's own share"
            ));
        }
    }
    assert!(
        failed.is_empty(),
        "moving text is as blurred as before: {failed:?}"
    );
}

/// The jump: 20 frames a second, 60, and 20 again, of the same movement. The
/// frames at 60 are at 60's share from the first one, so no queue is built that
/// the encoder's own share would not build, and no frame waits longer. At 20
/// a frame meets at most one frame's gap of queue, 50 ms, and takes at most
/// 100 ms, or what it met and took at the encoder's own share.
#[test]
#[ignore = "needs a hardware encoder"]
fn a_jump_from_twenty_to_sixty_and_back_runs_over_no_path() {
    let page = Page::new(1920, 1200, (1400, 800));
    let mut shots = Vec::new();
    run_at(&mut shots, 1.0, 16.7, 0);
    run_at(&mut shots, 2.0, 20.0, 40);
    run_at(&mut shots, 2.0, 60.0, 13);
    run_at(&mut shots, 2.0, 20.0, 40);
    for name in NVENC {
        let (Some(own), Some(share)) = (
            play(name, TARGET, &page, &shots, false),
            play(name, TARGET, &page, &shots, true),
        ) else {
            continue;
        };
        for (what, from, to, at_60) in [
            ("20", 1500.0, 3000.0, false),
            ("the jump to 60", 3000.0, 3500.0, true),
            ("60", 3500.0, 5000.0, true),
            ("back at 20", 5000.0, 7000.0, false),
        ] {
            let (before, _) = over_the_path(&format!("{name} {what}, own"), &own, from, to);
            let (now, _) = over_the_path(&format!("{name} {what}, share"), &share, from, to);
            let (queue, longest) = if at_60 {
                (before.queue + 20.0, before.longest + 20.0)
            } else {
                (before.queue.max(50.0), before.longest.max(100.0))
            };
            assert!(
                now.queue <= queue && now.longest <= longest,
                "{name}, {what}: {now:?}, {before:?} before"
            );
        }
        let lifted = share
            .iter()
            .filter(|s| s.ms > 3050.0 && s.ms < 4950.0 && s.lift > 1.0)
            .count();
        assert_eq!(lifted, 0, "{name}: at 60 the encoder keeps its own share");
    }
}

/// The field's own rhythm: 8.4 new pictures a second, and the last one again
/// each 60 ms between them. The new pictures are what a person sees move, so
/// they must gain, not only the ones fed again.
#[test]
#[ignore = "needs a hardware encoder"]
fn the_fields_rhythm_gains_in_its_new_pictures() {
    for (pane, rows) in [((600, 400), 80), ((1400, 800), 40)] {
        let page = Page::new(1920, 1200, pane);
        let mut shots = Vec::new();
        run_at(&mut shots, 2.0, 16.7, 0);
        run_field(&mut shots, 8000.0, rows);
        for name in NVENC {
            let (Some(own), Some(share)) = (
                play(name, TARGET, &page, &shots, false),
                play(name, TARGET, &page, &shots, true),
            ) else {
                continue;
            };
            let what = format!("{name} {}x{}", pane.0, pane.1);
            let (before, _) = over_the_path(&format!("{what}, own"), &own, 2500.0, 8000.0);
            let (now, _) = over_the_path(&format!("{what}, share"), &share, 2500.0, 8000.0);
            assert!(
                now.qp_new <= before.qp_new,
                "{what}: {now:?}, {before:?} before"
            );
            if pane.0 == 600 {
                assert!(
                    now.qp_new < before.qp_new * 0.93,
                    "{what}: {now:?}, {before:?}"
                );
            }
            assert!(
                now.longest <= before.longest.max(50.0) + 20.0,
                "{what}: no frame waits longer than one did: {now:?}, {before:?} before"
            );
        }
    }
}

/// The longest a frame of `from..to` is under way, over a path that carries 1.15
/// of `target`, and the largest one's bytes.
fn longest(sent: &[Sent], target: u32, from: f64, to: f64) -> (f64, usize) {
    let mut sent = sent.to_vec();
    carry(&mut sent, f64::from(target) * 1.15, 0.0, 0.0, 1);
    let r = read(&sent, from, to);
    (r.longest, r.largest)
}

/// The first half second of a movement: there an encoder that is given more
/// leaves its coarsest quantizer, with a whole pane to code. A path that drops
/// what comes in a burst loses that picture, so none is under way more than
/// 20 ms longer than the longest at the encoder's own share.
#[test]
#[ignore = "needs a hardware encoder"]
fn a_movement_starts_without_a_burst() {
    let mut failed = Vec::new();
    for (pane, rows, field) in [
        ((600, 400), 80, false),
        ((900, 600), 40, false),
        ((1400, 800), 40, false),
        ((600, 400), 80, true),
        ((900, 600), 54, true),
    ] {
        let page = Page::new(1920, 1200, pane);
        let mut shots = Vec::new();
        run_at(&mut shots, 1.0, 16.7, 0);
        let from = shots.last().unwrap().ms + 1.0;
        if field {
            run_field(&mut shots, 1700.0, rows);
        } else {
            run_at(&mut shots, 0.7, 20.0, rows);
        }
        for name in NVENC {
            for target in [TARGET, 3_000_000, 5_000_000, 8_000_000] {
                let (Some(own), Some(share)) = (
                    play(name, target, &page, &shots, false),
                    play(name, target, &page, &shots, true),
                ) else {
                    continue;
                };
                let (before, was) = longest(&own, target, from, from + 500.0);
                let (now, is) = longest(&share, target, from, from + 500.0);
                let what = format!(
                    "{name} {}x{} {} at {target}: {before:.0} -> {now:.0} ms, {:.1} -> {:.1} KB",
                    pane.0,
                    pane.1,
                    if field { "field" } else { "20" },
                    was as f64 / 1000.0,
                    is as f64 / 1000.0
                );
                println!("5484 {what}");
                if now > before + 20.0 {
                    failed.push(what);
                }
            }
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Another page in the middle of a scroll, once a second: the largest picture
/// there is. It takes at most a quarter longer than at the encoder's own share,
/// or one frame's 50 ms.
#[test]
#[ignore = "needs a hardware encoder"]
fn a_page_turned_within_a_scroll_is_a_quarter_longer_at_most() {
    let page = Page::new(1920, 1200, (900, 600));
    let mut failed = Vec::new();
    for (field, every) in [(false, 20), (true, 8)] {
        let mut shots = Vec::new();
        run_at(&mut shots, 1.0, 16.7, 0);
        if field {
            run_field(&mut shots, 7000.0, 54);
        } else {
            run_at(&mut shots, 6.0, 20.0, 40);
        }
        let new = shots.iter_mut().filter(|s| s.scroll > 0).skip(1);
        new.skip(every - 1)
            .step_by(every)
            .for_each(|s| s.turn = true);
        for name in NVENC {
            for target in [TARGET, 5_000_000] {
                let (Some(own), Some(share)) = (
                    play(name, target, &page, &shots, false),
                    play(name, target, &page, &shots, true),
                ) else {
                    continue;
                };
                let (before, was) = longest(&own, target, 1500.0, 7000.0);
                let (now, is) = longest(&share, target, 1500.0, 7000.0);
                let what = format!(
                    "{name} {} at {target}: {before:.0} -> {now:.0} ms, {:.1} -> {:.1} KB",
                    if field { "field" } else { "20" },
                    was as f64 / 1000.0,
                    is as f64 / 1000.0
                );
                println!("5484 page {what}");
                if now > (before * 1.25).max(50.0) {
                    failed.push(what);
                }
            }
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

/// A scroll in a window that fills most of the screen: each of its pictures
/// changes as much as a page does, and they are no pages.
#[test]
#[ignore = "needs a hardware encoder"]
fn a_scroll_in_a_maximised_window_gains() {
    let page = Page::new(1920, 1200, (1400, 1120));
    let mut shots = Vec::new();
    run_at(&mut shots, 1.0, 16.7, 0);
    run_at(&mut shots, 4.0, 20.0, 40);
    for name in NVENC {
        let (Some(own), Some(share)) = (
            play(name, TARGET, &page, &shots, false),
            play(name, TARGET, &page, &shots, true),
        ) else {
            continue;
        };
        let what = format!("{name} maximised");
        let (before, _) = over_the_path(&format!("{what}, own"), &own, 2000.0, 5000.0);
        let (now, _) = over_the_path(&format!("{what}, share"), &share, 2000.0, 5000.0);
        assert!(
            now.qp_new < before.qp_new * 0.93,
            "{what}: {now:?}, {before:?} before"
        );
        assert!(
            now.longest <= before.longest.max(50.0) + 20.0,
            "{what}: {now:?}"
        );
    }
}

/// Where the encoder is not short, or is at its own frame rate, not a byte
/// changes: a fast path at 20 frames a second, and a slow one at 60.
#[test]
#[ignore = "needs a hardware encoder"]
fn a_fast_session_and_sixty_frames_are_byte_for_byte_as_before() {
    let page = Page::new(1920, 1200, (1400, 800));
    for name in NVENC {
        for (target, fps, rows) in [
            (16_000_000, 20.0, 40),
            (12_000_000, 30.0, 40),
            (TARGET, 60.0, 13),
        ] {
            let mut shots = Vec::new();
            run_at(&mut shots, 1.5, fps, 0);
            run_at(&mut shots, 1.5, fps, rows);
            let (Some(own), Some(share)) = (
                play(name, target, &page, &shots, false),
                play(name, target, &page, &shots, true),
            ) else {
                continue;
            };
            let sizes = |r: &[Sent]| r.iter().map(|s| (s.bytes, s.qp as i32)).collect::<Vec<_>>();
            assert_eq!(sizes(&own), sizes(&share), "{name}, {target} at {fps}");
            println!(
                "5484 {name} {target} at {fps}: {} frames, the same",
                own.len()
            );
        }
    }
}

/// An encoder that moves its rate by opening again keeps its own share: a
/// frame's share would cost a key frame each. What it leaves unspent is the
/// issue's, still open for it, and printed here.
#[test]
#[ignore = "needs a hardware encoder"]
fn an_encoder_that_reopens_for_a_rate_keeps_its_own_share() {
    let page = Page::new(1920, 1200, (900, 600));
    let mut shots = Vec::new();
    run_at(&mut shots, 2.0, 20.0, 0);
    run_at(&mut shots, 4.0, 20.0, 40);
    for name in ["hevc_amf", "h264_amf", "hevc_qsv", "h264_qsv"] {
        let Some(sent) = play(name, TARGET, &page, &shots, true) else {
            println!("5484 {name}: not on this host");
            continue;
        };
        over_the_path(&format!("{name} 20, own"), &sent, 2500.0, 6000.0);
        assert!(sent.iter().all(|s| s.lift == 1.0), "{name}");
    }
}
