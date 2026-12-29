// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5484 — a frame's share of the target ([`crate::encode::frame_share`]) on the
//! encoders of this host: moving text on a slow path.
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
        let mut buf = self.px[..self.w * self.h * 4].to_vec();
        let (pw, ph) = self.pane;
        let (x0, y0) = ((self.w - pw) / 2, (self.h - ph) / 2);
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
            damage: crate::capture::Damage::Unknown,
            source: None,
        }
    }
}

/// One frame of a scenario: when it is captured, and how far the pane scrolled.

/// `name` as a session at 60 frames a second opens it, at `target`. `None`:
/// this host has no such encoder.
fn open(name: &str, target: u32) -> Option<FfmpegEncoder> {
    let name = FfmpegEncoder::static_name(name)?;
    let mut e = FfmpegEncoder::new_preferred(name, 1920, 1200, 60, 40_000_000, 0, false).ok()?;
    VideoEncoder::set_bitrate(&mut e, target);
    Some(e)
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
