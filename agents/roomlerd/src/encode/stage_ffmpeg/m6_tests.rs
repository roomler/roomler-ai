// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 R8 part 1 (#5003; #5008's review, M6) — the FFmpeg opener on the
//! stage's thread: what it hands the session's codec cascade, the scope it
//! opens in, and its fault with R2's trail.
//!
//! The cascade here is a closure that records its call and fails: an open
//! that succeeds needs a real FFmpeg encoder, so the success road (the backend
//! it opened kept as the next open's first try, rc.445) is not read here.

use std::sync::{Arc, Mutex};

use roomler_ai_remote_control::models::ChromaFormat;

use super::*;
use crate::capture::{Damage, FrameData, PixelFormat};

/// One call of the cascade: `(w, h, fps, maxrate, cq_bias, chroma444,
/// constrained, the backend that opened last)`, and whether R12's
/// `high_refresh` scope was on while it ran.
type Asked = (
    u32,
    u32,
    u32,
    usize,
    i32,
    bool,
    bool,
    Option<&'static str>,
    bool,
);

fn cpu_frame() -> Frame {
    Frame {
        width: 1280,
        height: 720,
        stride: 1280 * 4,
        pixel_format: PixelFormat::Bgra,
        data: FrameData::Cpu(Vec::new()),
        monotonic_us: 0,
        monitor: 0,
        damage: Damage::Unknown,
        source: None,
    }
}

fn open_at(chroma: ChromaFormat) -> OpenAt {
    OpenAt {
        dims: (1280, 720),
        fps: 60,
        bps: 4_000_000,
        chroma,
        cq_bias: -2,
        constrained: true,
    }
}

/// An opener whose cascade records each call and fails.
fn recording(high_refresh: bool) -> (FfmpegOpener, Arc<Mutex<Vec<Asked>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let opener = FfmpegOpener::new(
        Box::new({
            let asked = asked.clone();
            move |w, h, fps, bps, cq_bias, chroma444, constrained, preferred| {
                let scope = crate::encode::ffmpeg::high_refresh::current();
                asked.lock().unwrap().push((
                    w,
                    h,
                    fps,
                    bps,
                    cq_bias,
                    chroma444,
                    constrained,
                    preferred,
                    scope,
                ));
                anyhow::bail!("m6: no encoder here")
            }
        }),
        high_refresh,
    );
    (opener, asked)
}

/// Property 6 — the cascade gets the plan's open as it is (the dims, the
/// frame rate, the rate, the bias, the transport) and the chroma the plan
/// asks (4:4:4 → `true`); no backend is preferred before one opened; and the
/// cascade runs inside R12's `high_refresh` scope exactly when the session's
/// opener was built with it, and the scope ends with the open.
///
/// Red: `FfmpegOpener::open` reads the chroma inverted (`chroma444` matched
/// against `Yuv420`): a 4:4:4 session would open 4:2:0.
///
/// Seen red: CI run 49608585367, job 152771709236 (mutation vehicle #5016, its
/// second push): the two opens asked `chroma444` false, then true.
#[test]
fn the_cascade_gets_the_plans_open_its_chroma_and_the_sessions_scope() {
    let (mut opener, asked) = recording(true);
    for chroma in [ChromaFormat::Yuv444, ChromaFormat::Yuv420] {
        assert!(
            opener.open(&open_at(chroma), &cpu_frame()).is_err(),
            "the cascade failed"
        );
    }
    assert_eq!(
        *asked.lock().unwrap(),
        vec![
            (1280, 720, 60, 4_000_000, -2, true, true, None, true),
            (1280, 720, 60, 4_000_000, -2, false, true, None, true),
        ],
        "(w, h, fps, bps, cq_bias, chroma444, constrained, preferred, in the \
         high_refresh scope): the plan's open as it is, 4:4:4 asked as true, and \
         a failed open prefers nothing next time either"
    );
    assert!(
        !crate::encode::ffmpeg::high_refresh::current(),
        "the scope ended with the open"
    );

    let (mut opener, asked) = recording(false);
    assert!(
        opener
            .open(&open_at(ChromaFormat::Yuv420), &cpu_frame())
            .is_err()
    );
    assert!(
        !asked.lock().unwrap()[0].8,
        "a session off `high_refresh` opens outside its scope"
    );
}

/// Property 6 — the opener's fault: the cascade's error, word for word, and
/// R2's trail, every candidate the cascade tried and lost on this thread, in
/// order; and a CPU frame names no GPU device (`gpu_frame` false).
///
/// Red: `let _recording = trail.recording();` removed from
/// `FfmpegOpener::open` (the trail comes back empty).
///
/// Seen red: CI run 49608585367, job 152771709236 (mutation vehicle #5016, its
/// second push): the trail came back `[]`.
#[test]
fn a_failed_open_is_a_fault_with_every_candidate_it_tried() {
    let mut opener = FfmpegOpener::new(
        Box::new(|_, _, _, _, _, _, _, _| {
            crate::media_plan::note_candidate_failed("hevc_nvenc", &"m6: no device");
            crate::media_plan::note_candidate_failed("hevc_qsv", &"m6: no adapter");
            anyhow::bail!("m6: every cell failed")
        }),
        false,
    );
    assert!(!opener.gpu_frame(&cpu_frame()), "a CPU frame");
    let Err(fault) = opener.open(&open_at(ChromaFormat::Yuv420), &cpu_frame()) else {
        panic!("the cascade failed, so the open fails");
    };
    assert_eq!(fault.error, "m6: every cell failed");
    assert_eq!(
        fault.trail.take(),
        vec![
            ("hevc_nvenc".to_string(), "m6: no device".to_string()),
            ("hevc_qsv".to_string(), "m6: no adapter".to_string()),
        ]
    );
}

/// FR-132 — the cascade opens under the opener's own record, which the stage's
/// ladder writes: the first open may take GPU frames, and the one after the
/// ladder's rebuild may not.
#[test]
fn the_cascade_opens_under_the_record_the_ladder_writes() {
    use crate::encode::{EncodeErrorLadder, gpu_form};
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut opener = FfmpegOpener::new(
        Box::new({
            let seen = seen.clone();
            move |_, _, _, _, _, _, _, _| {
                seen.lock().unwrap().push(gpu_form::must_give_way());
                anyhow::bail!("fr132: no encoder here")
            }
        }),
        false,
    );
    let mut ladder = EncodeErrorLadder::over(opener.gpu_form());
    let at = open_at(ChromaFormat::Yuv420);
    assert!(opener.open(&at, &cpu_frame()).is_err());
    opener.gpu_form().runs(true);
    for _ in 0..3 {
        ladder.on_error(&anyhow::anyhow!("no frame"));
    }
    assert!(opener.open(&at, &cpu_frame()).is_err());
    assert_eq!(*seen.lock().unwrap(), [false, true]);
    assert!(!gpu_form::must_give_way(), "the scope ended with the open");
}
