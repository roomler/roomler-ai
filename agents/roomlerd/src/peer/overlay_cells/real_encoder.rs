// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! The lock overlay through a whole FFmpeg data-channel session: the
//! dispatcher, its pump, an encoder of this computer and a loopback channel, as
//! `AgentPeer` runs them, with a capture and a lock watch of the cell's own. The
//! pictures are decoded from the bytes the far end received.
//!
//! Needs an H.264 encoder of FFmpeg's, which is a graphics card's. Without one
//! each cell says that it did not run; `ROOMLER_EXPECT_FFMPEG_H264_ENCODER=1`
//! turns that into a failure. The cells on GPU frames (Windows) also need
//! `ROOMLERD_ZERO_COPY=1`, and run only under it; the others only without it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::Duration;

use bson::oid::ObjectId;
use tokio::sync::mpsc::UnboundedReceiver;
use webrtc::peer_connection::RTCPeerConnection;

use super::super::{FfmpegDcCodec, TargetResolution, run_ffmpeg_dc_session};
use crate::capture::{Damage, Frame, PixelFormat, ScreenCapture, ZeroCopy};
use crate::encode::resample::{Resampler, apply_target_resolution};
use crate::lock_state::{LockState, Observed};
use crate::media_paths::MediaPath;
use crate::recording::decode::ffmpeg::H264;

const SCREEN: (u32, u32) = (1280, 800);
const CAPPED: (u32, u32) = (960, 600);

/// How long a picture may take to follow the lock: a few keepalives (60 ms),
/// with room for a busy computer.
const FOLLOWS: Duration = Duration::from_secs(3);
/// How long a picture is read on after it followed.
const STAYS: Duration = Duration::from_millis(1500);

/// The screen's own picture: four flat quarters, none near the overlay's greys.
fn screen((width, height): (u32, u32)) -> Frame {
    let mut data = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let [b, g, r] = match (x < width / 2, y < height / 2) {
                (true, true) => [0, 180, 0],
                (false, true) => [220, 60, 0],
                (true, false) => [0, 0, 220],
                (false, false) => [200, 0, 200],
            };
            data.extend_from_slice(&[b, g, r, 0xff]);
        }
    }
    Frame {
        width,
        height,
        stride: width * 4,
        pixel_format: PixelFormat::Bgra,
        data: data.into(),
        monotonic_us: 0,
        monitor: 0,
        damage: Damage::Unknown,
        source: None,
    }
}

/// A capture that hands the screen's picture three times, then nothing while
/// the screen stands still.
struct Screen {
    picture: Frame,
    moves: Arc<AtomicBool>,
    due: u32,
    handed: u64,
}

impl Screen {
    fn new(picture: Frame) -> (Self, Arc<AtomicBool>) {
        let moves = Arc::new(AtomicBool::new(false));
        let capture = Self {
            picture,
            moves: Arc::clone(&moves),
            due: 3,
            handed: 0,
        };
        (capture, moves)
    }
}

#[async_trait::async_trait]
impl ScreenCapture for Screen {
    async fn next_frame(&mut self) -> anyhow::Result<Option<Frame>> {
        tokio::time::sleep(Duration::from_millis(33)).await;
        if self.due == 0 && !self.moves.load(Ordering::Relaxed) {
            return Ok(None);
        }
        self.due = self.due.saturating_sub(1);
        self.handed += 1;
        let mut frame = self.picture.clone();
        frame.monotonic_us = self.handed * 33_000;
        Ok(Some(frame))
    }

    fn monitor_count(&self) -> u8 {
        1
    }

    fn refresh_hz(&self) -> Option<u16> {
        None
    }
}

/// The mean distance of two pictures of one size, 0 to 255 a colour.
fn apart(a: &Frame, b: &Frame) -> f64 {
    assert_eq!((a.width, a.height), (b.width, b.height), "one size");
    let row = (a.width * 4) as usize;
    let (pa, pb) = (a.cpu(), b.cpu());
    let (mut sum, mut n) = (0u64, 0u64);
    for y in (0..a.height as usize).step_by(4) {
        let (ra, rb) = (&pa[y * a.stride as usize..], &pb[y * b.stride as usize..]);
        for (x, y) in ra[..row].chunks_exact(4).zip(rb[..row].chunks_exact(4)) {
            sum += (0..3).map(|c| x[c].abs_diff(y[c]) as u64).sum::<u64>();
            n += 3;
        }
    }
    sum as f64 / n as f64
}

/// One access unit as the far end received it.
struct Unit {
    key: bool,
    bytes: Vec<u8>,
}

/// The session's far end: the channel's bytes put back into access units, and
/// the decoder they go to.
struct Viewer {
    heard: UnboundedReceiver<Vec<u8>>,
    buffer: Vec<u8>,
    decoder: Option<H264>,
    count: usize,
}

impl Viewer {
    async fn unit(&mut self, until: tokio::time::Instant) -> Option<Unit> {
        const HEADER: usize = 13;
        loop {
            if self.buffer.len() >= HEADER {
                let size = u32::from_le_bytes(self.buffer[..4].try_into().unwrap()) as usize;
                if self.buffer.len() >= HEADER + size {
                    let wire: Vec<u8> = self.buffer.drain(..HEADER + size).collect();
                    let bytes = wire[HEADER..].to_vec();
                    // Annex B, or it is no picture.
                    if bytes.starts_with(&[0, 0, 0, 1]) || bytes.starts_with(&[0, 0, 1]) {
                        let key = super::super::video_bytes_is_keyframe(&wire);
                        return Some(Unit { key, bytes });
                    }
                    continue;
                }
            }
            let chunk = tokio::time::timeout_at(until, self.heard.recv()).await;
            self.buffer.extend(chunk.ok()??);
        }
    }

    /// The next picture, from the first key frame on.
    async fn picture(&mut self, until: tokio::time::Instant) -> Option<Frame> {
        loop {
            let unit = self.unit(until).await?;
            if self.decoder.is_none() && !unit.key {
                continue;
            }
            let decoder = self
                .decoder
                .get_or_insert_with(|| H264::open().expect("FFmpeg's H.264 decoder"));
            self.count += 1;
            let picture = decoder
                .decode(&unit.bytes, self.count, true)
                .expect("the access unit decodes");
            return Some(picture.expect("a picture"));
        }
    }

    /// Reads until a picture is `what`, within [`FOLLOWS`].
    async fn turns_to(&mut self, what: &Frame, name: &str) {
        self.turns_to_within(what, name, FOLLOWS).await;
    }

    async fn turns_to_within(&mut self, what: &Frame, name: &str, within: Duration) {
        let from = tokio::time::Instant::now();
        let (mut read, mut last) = (0, f64::NAN);
        while let Some(picture) = self.picture(from + within).await {
            read += 1;
            if (picture.width, picture.height) != (what.width, what.height) {
                continue;
            }
            last = apart(&picture, what);
            if last < NEAR {
                println!("  {name}: after {read} pictures, {:?}", from.elapsed());
                return;
            }
        }
        panic!("{name}: none of {read} pictures shows it, the last is {last:.1} apart");
    }

    /// Every picture of the next [`STAYS`] is `what`.
    async fn stays(&mut self, what: &Frame, name: &str) {
        let until = tokio::time::Instant::now() + STAYS;
        let mut read = 0;
        while let Some(picture) = self.picture(until).await {
            read += 1;
            let size = (picture.width, picture.height);
            assert_eq!(size, (what.width, what.height), "{name}, its size");
            let d = apart(&picture, what);
            assert!(d < NEAR, "{name}: picture {read} is {d:.1} apart");
        }
        assert!(read >= 2, "{name}: {read} pictures in {STAYS:?}");
        println!("  {name}: {read} pictures in a row");
    }

    /// The next key frame, on a decoder of its own, is `what`.
    async fn next_key_frame_is(&mut self, what: &Frame, name: &str) {
        let until = tokio::time::Instant::now() + FOLLOWS;
        loop {
            let unit = self.unit(until).await;
            let unit = unit.unwrap_or_else(|| panic!("{name}: no key frame came"));
            self.count += 1;
            if let Some(decoder) = self.decoder.as_mut() {
                let _ = decoder.decode(&unit.bytes, self.count, false);
            }
            if unit.key {
                let mut alone = H264::open().expect("FFmpeg's H.264 decoder");
                let picture = alone.decode(&unit.bytes, 0, true).expect("it decodes");
                let d = apart(&picture.expect("a picture"), what);
                assert!(d < NEAR, "{name}: the key frame is {d:.1} apart");
                println!("  {name}: a key frame on its own");
                return;
            }
        }
    }
}

/// Two pictures nearer than this are one picture through an encoder. The
/// screen's and the overlay's are more than twice as far apart, so a picture is
/// near one of them at most.
const NEAR: f64 = 25.0;

/// What a cell's session runs on.
#[derive(Clone, Copy, Debug)]
struct Arm {
    /// The encode stage with the paths under it, else the pump's own loop.
    stage: bool,
    target: TargetResolution,
    gpu: bool,
}

/// An H.264 encoder opens here, or the cell does not run and says so.
async fn an_encoder_opens() -> bool {
    let open = || {
        if !crate::encode::ffmpeg::available() {
            return Err("this build runs without FFmpeg's encoders".to_string());
        }
        let opened = FfmpegDcCodec::H264.open(1280, 800, 30, 4_000_000, 0, false, false, None);
        opened
            .map(|e| crate::encode::VideoEncoder::name(&e))
            .map_err(|e| format!("{e:#}"))
    };
    match tokio::task::spawn_blocking(open).await.expect("the open") {
        Ok(name) => {
            println!("  encoder {name}");
            true
        }
        Err(why) => {
            let expected = std::env::var("ROOMLER_EXPECT_FFMPEG_H264_ENCODER");
            assert!(!expected.is_ok_and(|v| v == "1"), "no H.264 encoder: {why}");
            eprintln!("DID NOT RUN: no H.264 encoder opens here ({why})");
            false
        }
    }
}

/// One session: the screen, the overlay while the lock holds, the screen.
#[allow(clippy::await_holding_lock)]
async fn a_session_follows_the_lock(arm: Arm) {
    let _serial = crate::media_share::test_serial();
    println!("{arm:?}");
    if !an_encoder_opens().await {
        return;
    }
    let sized = |f: Frame| {
        let f = apply_target_resolution(&mut Resampler::default(), Arc::new(f), arm.target);
        Arc::unwrap_or_clone(f)
    };
    let shown = sized(screen(SCREEN));
    let overlay = sized((*crate::lock_overlay::produce(SCREEN.0, SCREEN.1, 0, 0)).clone());
    assert!(apart(&shown, &overlay) > 2.0 * NEAR, "two pictures");

    let picture = screen(SCREEN);
    let (capture, moves) = Screen::new(if arm.gpu {
        on_the_card(picture)
    } else {
        picture
    });

    let none = crate::media_paths::parse(None);
    let on = crate::media_paths::parse(Some("capture_wait,capture_stage,dc_sink,encode_stage"));
    let paths = crate::media_paths::resolve(&none, if arm.stage { &on } else { &none });
    assert_eq!(paths.is_new(MediaPath::EncodeStage), arm.stage);
    assert_eq!(
        crate::capture::pace::dc_capture_wait(&paths, true),
        arm.stage,
        "the stage's paths under it"
    );

    let (lock, lock_state_rx) =
        tokio::sync::watch::channel(Observed::user_desktop(LockState::Unlocked));
    let (peers, video, far) = crate::media_share::connected_channel("video-bytes").await;
    let (heard_tx, heard) = tokio::sync::mpsc::unbounded_channel();
    far.on_message(Box::new(move |msg| {
        let _ = heard_tx.send(msg.data.to_vec());
        Box::pin(async {})
    }));
    let keyframe_requested = Arc::new(AtomicBool::new(false));
    let (stats_now, _stats) = tokio::sync::mpsc::channel(4);
    let session = run_ffmpeg_dc_session(
        FfmpegDcCodec::H264,
        ObjectId::new(),
        Arc::new(tokio::sync::Mutex::new(Some(video))),
        Arc::clone(&keyframe_requested),
        Arc::new(std::sync::Mutex::new(arm.target)),
        lock_state_rx,
        Arc::new(AtomicU8::new(2)),
        Arc::new(tokio::sync::Mutex::new(None)),
        Arc::clone(&peers[1]),
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicU64::new(0)),
        Arc::new(crate::encode::viewer_rate::ViewerFeedback::new()),
        Arc::new(AtomicU8::new(1)),
        false,
        false,
        crate::rc_sessions::RcSessionRegistry::new(),
        stats_now,
        paths,
        tokio_util::sync::CancellationToken::new(),
    );
    let task = tokio::spawn(crate::capture::with_capture(Box::new(capture), session));
    let session = Session { task, peers };
    let mut viewer = Viewer {
        heard,
        buffer: Vec::new(),
        decoder: None,
        count: 0,
    };

    let start = Duration::from_secs(20);
    viewer.turns_to_within(&shown, "the screen", start).await;
    viewer.stays(&shown, "the screen").await;

    lock.send_replace(Observed::user_desktop(LockState::Locked));
    viewer.turns_to(&overlay, "the overlay, screen still").await;
    viewer.stays(&overlay, "the overlay, screen still").await;
    keyframe_requested.store(true, Ordering::SeqCst);
    viewer.next_key_frame_is(&overlay, "the overlay").await;
    moves.store(true, Ordering::Relaxed);
    viewer.stays(&overlay, "the overlay, new frames").await;
    moves.store(false, Ordering::Relaxed);
    viewer.stays(&overlay, "the overlay, still again").await;

    lock.send_replace(Observed::user_desktop(LockState::Unlocked));
    viewer.turns_to(&shown, "the screen again").await;
    viewer.stays(&shown, "the screen again").await;
    session.ends().await;
}

struct Session {
    task: tokio::task::JoinHandle<()>,
    peers: [Arc<RTCPeerConnection>; 2],
}

impl Session {
    async fn ends(self) {
        self.task.abort();
        let _ = self.task.await;
        for pc in self.peers {
            let _ = pc.close().await;
        }
    }
}

const FIXED: TargetResolution = TargetResolution::Fixed {
    width: CAPPED.0,
    height: CAPPED.1,
};

/// Whether this run is the one on GPU frames (`ROOMLERD_ZERO_COPY=1`).
fn on_gpu_frames() -> bool {
    crate::capture::zero_copy() == ZeroCopy::On
}

/// At the screen's own size, and capped.
async fn at_each_size(stage: bool) {
    if on_gpu_frames() {
        eprintln!("DID NOT RUN: this run is the one on GPU frames");
        return;
    }
    if stage && cfg!(target_os = "macos") {
        eprintln!("DID NOT RUN: a Mac's capture goes on no encode stage by these paths");
        return;
    }
    for target in [TargetResolution::Native, FIXED] {
        let gpu = false;
        a_session_follows_the_lock(Arm { stage, target, gpu }).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_on_the_pump_s_own_loop_follows_the_lock() {
    at_each_size(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_on_the_encode_stage_follows_the_lock() {
    at_each_size(true).await;
}

#[cfg(all(
    target_os = "windows",
    any(feature = "mf-encoder", feature = "wgc-capture")
))]
mod gpu;
#[cfg(all(
    target_os = "windows",
    any(feature = "mf-encoder", feature = "wgc-capture")
))]
use gpu::on_the_card;

/// No GPU frames on this build: no arm asks for them.
#[cfg(not(all(
    target_os = "windows",
    any(feature = "mf-encoder", feature = "wgc-capture")
)))]
fn on_the_card(picture: Frame) -> Frame {
    picture
}
