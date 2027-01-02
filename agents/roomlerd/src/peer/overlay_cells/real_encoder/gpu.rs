// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! The cells on GPU frames: the capture's frames are textures on the card of
//! the encoder (NVENC, or QSV on an Intel one), and the overlay comes in memory
//! between them. They run only under `ROOMLERD_ZERO_COPY=1`, as a process of
//! their own.

use std::sync::{Arc, OnceLock};

use windows::Win32::Graphics::Direct3D11::ID3D11Device;

use super::{
    Arm, CAPPED, FIXED, SCREEN, TargetResolution, a_session_follows_the_lock, on_gpu_frames, screen,
};
use crate::capture::gpu_frame::{TexturePool, device_on_vendor};
use crate::capture::{Frame, FrameData};
use crate::encode::VideoEncoder;
use crate::peer::FfmpegDcCodec;

/// The card the frames are on, with the encoder that takes them from it.
fn card() -> Option<&'static ID3D11Device> {
    static CARD: OnceLock<Option<ID3D11Device>> = OnceLock::new();
    CARD.get_or_init(|| {
        [(0x10DE, "h264_nvenc"), (0x8086, "h264_qsv")]
            .into_iter()
            .find_map(|(vendor, name)| {
                let device = device_on_vendor(vendor)?;
                crate::encode::ffmpeg::gpu_input::install_proven(vec![name.to_string()]);
                Some(device)
            })
    })
    .as_ref()
}

/// Whether the cells on GPU frames run here, else why not.
fn runs() -> bool {
    let why = if !on_gpu_frames() {
        "ROOMLERD_ZERO_COPY=1 is not set"
    } else if card().is_none() {
        "no NVIDIA or Intel card"
    } else {
        return true;
    };
    let expected = on_gpu_frames()
        && std::env::var("ROOMLER_EXPECT_FFMPEG_H264_ENCODER").is_ok_and(|v| v == "1");
    assert!(!expected, "no GPU frames: {why}");
    eprintln!("DID NOT RUN: no GPU frames ({why})");
    false
}

/// `frame` as a texture on the card.
fn textured(pool: &TexturePool, frame: Frame) -> Frame {
    let texture = pool.take(frame.width, frame.height).expect("a texture");
    // SAFETY: the bytes are the texture's size at four bytes a pixel, in rows
    // of `stride`; the immediate context is this device's.
    unsafe {
        let context = pool.device().GetImmediateContext().expect("a context");
        let bytes = frame.cpu().as_ptr().cast();
        context.UpdateSubresource(&texture, 0, None, bytes, frame.stride, 0);
    }
    let gpu = pool.frame(texture, frame.width, frame.height);
    Frame {
        data: FrameData::Gpu(gpu),
        ..frame
    }
}

pub(super) fn on_the_card(picture: Frame) -> Frame {
    let pool = TexturePool::new(card().expect("a card")).expect("a pool");
    textured(&pool, picture)
}

/// At the screen's own size, and capped: the pump scales in memory then, so
/// the encoder is given frames in memory throughout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_on_gpu_frames_follows_the_lock() {
    if !runs() {
        return;
    }
    for target in [TargetResolution::Native, FIXED] {
        let (stage, gpu) = (false, true);
        a_session_follows_the_lock(Arm { stage, target, gpu }).await;
    }
}

/// The overlay is a frame in memory between two on the card: an encoder that
/// opened on GPU frames takes it and goes on with theirs, and one that opened
/// on the overlay moves to the card once, at the first of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_encoder_takes_gpu_frames_around_the_overlay() {
    if !runs() {
        return;
    }
    let pool = TexturePool::new(card().expect("a card")).expect("a pool");
    let gpu = Arc::new(textured(&pool, screen(CAPPED)));
    let overlay = crate::lock_overlay::over(Arc::clone(&gpu), true);
    assert!(matches!(overlay.data, FrameData::Cpu(_)), "in memory");
    for (first, rebuilds) in [(&gpu, 0), (&overlay, 1)] {
        let device = crate::encode::ffmpeg::gpu_hint::device_of(first);
        let mut encoder = crate::encode::ffmpeg::opening(device, false, || {
            FfmpegDcCodec::H264.open(CAPPED.0, CAPPED.1, 30, 4_000_000, 0, false, false, None)
        })
        .expect("an encoder");
        for frame in [first, &overlay, &gpu, &overlay, &gpu] {
            let units = encoder.encode(Arc::clone(frame)).await.expect("it encodes");
            assert_eq!(units.len(), 1, "a picture a frame");
        }
        let stats = encoder.rate_stats();
        assert_eq!(stats.rebuilds, rebuilds, "{:?}", stats.input);
        assert_eq!(stats.input.path(), "gpu", "{:?}", stats.input);
    }
}
