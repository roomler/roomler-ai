// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5632 — the viewers that were told that their picture may be old, and the
//! word that ends it.
//!
//! The notice over the picture of an unlocked computer whose display is off
//! ([`crate::capture::WaitFor::DisplayOld`]) is the only thing that tells an
//! old picture from a live one. So no frame takes it away: on a slow link one
//! from before the notice comes at any time after it. The viewer's page lets it
//! stand until the agent says `rc:media-live`, or the session ends.
//!
//! - **By session, not by pump.** A codec or a monitor that is switched in the
//!   dark brings another pump, and a viewer that shares the picture has none of
//!   its own. Each pump asks here at its frames and empties, for its own viewer
//!   and for those that share its picture.
//! - **The last word wins** ([`Turn`]). Each notice is a task of its own that
//!   tries again until the control channel takes it, so one that waits for the
//!   channel would come after the word that ends it, and stand for ever.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use bson::oid::ObjectId;
use tracing::{info, warn};
use webrtc::data_channel::RTCDataChannel;

type Channel = tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>;

/// What ends the notice. An older page knows no such message and does nothing
/// with it: there a frame ends the notice, as any.
pub(super) const LIVE: &str = r#"{"t":"rc:media-live"}"#;

/// A viewer that was told so.
struct Viewer {
    session: ObjectId,
    /// Its session's own channel, and gone with it.
    channel: Weak<Channel>,
    words: Arc<Words>,
    /// Its page says so now, or will once the word is there.
    old: bool,
}

/// The words of one viewer.
#[derive(Default)]
struct Words {
    last: AtomicU64,
    /// Held while one is sent, so that a later one does not overtake it.
    sending: tokio::sync::Mutex<()>,
}

/// One word, among those of its viewer.
pub(super) struct Turn {
    words: Arc<Words>,
    number: u64,
}

impl Turn {
    /// To be held while the word is sent. `None`: a later one is on its way,
    /// so this one is not to be sent any more.
    pub(super) async fn comes(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        let sending = self.words.sending.lock().await;
        self.stands().then_some(sending)
    }

    fn stands(&self) -> bool {
        self.words.last.load(Ordering::Acquire) == self.number
    }
}

static VIEWERS: Mutex<Vec<Viewer>> = Mutex::new(Vec::new());
/// How many of them are `old`, as far as the last change knows: the pumps ask
/// at each frame.
static OLD: AtomicUsize = AtomicUsize::new(0);

fn viewers() -> MutexGuard<'static, Vec<Viewer>> {
    VIEWERS.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Viewer {
    fn next(&mut self, old: bool) -> Turn {
        self.old = old;
        Turn {
            number: self.words.last.fetch_add(1, Ordering::AcqRel) + 1,
            words: self.words.clone(),
        }
    }
}

fn counted(all: &mut Vec<Viewer>) {
    all.retain(|viewer| viewer.channel.strong_count() > 0);
    OLD.store(all.iter().filter(|v| v.old).count(), Ordering::Release);
}

/// A notice for this viewer. `old`: that its picture may be old; another notice
/// takes its place on the page. `None`: this viewer was never told so, and the
/// notice goes out as ever.
pub(super) fn told(session: ObjectId, channel: &Arc<Channel>, old: bool) -> Option<Turn> {
    let mut all = viewers();
    let known = all
        .iter()
        .position(|v| v.session == session && v.channel.as_ptr() == Arc::as_ptr(channel));
    let at = match known {
        Some(at) => at,
        None if old => {
            all.push(Viewer {
                session,
                channel: Arc::downgrade(channel),
                words: Arc::default(),
                old,
            });
            all.len() - 1
        }
        None => return None,
    };
    let turn = all[at].next(old);
    counted(&mut all);
    Some(turn)
}

/// Whether any viewer's page says so.
pub(crate) fn any() -> bool {
    OLD.load(Ordering::Acquire) > 0
}

/// This viewer's picture is live again. Said only to one whose page says that
/// it may be old, and once.
pub(crate) fn is_live(session: ObjectId, channel: &Arc<Channel>) {
    if !any() {
        return;
    }
    let turn = {
        let mut all = viewers();
        let Some(viewer) = all
            .iter_mut()
            .find(|v| v.old && v.session == session && v.channel.as_ptr() == Arc::as_ptr(channel))
        else {
            return;
        };
        let turn = viewer.next(false);
        counted(&mut all);
        turn
    };
    info!(%session, "capture: the picture is live again; telling the viewer that was told it may be old (#5632)");
    let channel = channel.clone();
    tokio::spawn(async move {
        const RETRY_EVERY: Duration = Duration::from_millis(500);
        const DEADLINE: Duration = Duration::from_secs(30);
        const SEND_BUDGET: Duration = Duration::from_secs(2);
        let out = super::send_control_word(
            &channel,
            LIVE,
            Some(&turn),
            RETRY_EVERY,
            DEADLINE,
            SEND_BUDGET,
        )
        .await;
        if !out {
            warn!(%session, "the viewer did not hear that its picture is live again; it is told at a later frame (#5632)");
            let mut all = viewers();
            if let Some(viewer) = all.iter_mut().find(|v| Arc::ptr_eq(&v.words, &turn.words))
                && turn.stands()
            {
                viewer.old = true;
            }
            counted(&mut all);
        }
    });
}

#[cfg(all(test, any(feature = "vp9-444", feature = "ffmpeg-encoder")))]
mod tests {
    use super::*;
    use crate::capture::WaitFor::{self, DisplayOld, DisplayWake};
    use crate::capture::display::Locks;
    use crate::media_share::{Pipeline, PipelineKey, tests as share, try_join};
    use crate::peer::CaptureWait;
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;

    /// A viewer whose page listens on the control channel.
    struct Page {
        session: ObjectId,
        channel: Arc<Channel>,
        heard: tokio::sync::mpsc::UnboundedReceiver<String>,
        peers: [Arc<webrtc::peer_connection::RTCPeerConnection>; 2],
    }

    impl Page {
        async fn listens() -> Self {
            let (peers, dc, heard) = share::viewer_channel().await;
            Self {
                session: ObjectId::new(),
                channel: Arc::new(tokio::sync::Mutex::new(Some(dc))),
                heard,
                peers,
            }
        }

        fn joins(&self, key: PipelineKey) -> crate::media_share::FollowerGuard {
            let handles = crate::media_share::FollowerSink {
                control_dc: self.channel.clone(),
                ..share::sink(self.session)
            };
            try_join(key, handles, 60).expect("the pipeline takes joiners")
        }

        /// The kinds of the messages that came since.
        async fn hears(&mut self) -> Vec<&'static str> {
            tokio::time::sleep(Duration::from_millis(300)).await;
            std::iter::from_fn(|| self.heard.try_recv().ok())
                .map(|said| {
                    let said: serde_json::Value = serde_json::from_str(&said).expect("JSON");
                    match (said["t"].as_str(), said["shown"].as_bool()) {
                        (Some("rc:media-live"), None) => "live",
                        (Some("rc:media-waiting"), Some(true)) => "may be old",
                        (Some("rc:media-waiting"), None) => "no picture",
                        _ => panic!("{said}"),
                    }
                })
                .collect()
        }

        async fn leaves(self) {
            for pc in self.peers {
                let _ = pc.close().await;
            }
        }
    }

    const NOTHING: [&str; 0] = [];

    /// The word that ends the notice: to each viewer whose page says that the
    /// picture may be old, the pump's own and the ones that share it, once, and
    /// to nobody else. Said at a frame of a display that is not dark, and
    /// without a frame once the capture has waited for nothing for a second:
    /// the display came on, and nothing moved. Not at a dark display's own
    /// picture, and not as a capture has just opened and looked at nothing yet,
    /// however long that takes.
    ///
    /// Red: `took` not asked what the capture waits for, `says_live` without the
    /// pipeline, or left out of `hold`; `spoke` not asked; `LIVE_AFTER` zero;
    /// `is_live` for a viewer that is not `old`.
    // The pipeline registry's test guard is held across an await on purpose,
    // as in `media_share`'s own tests: it serializes whole tests.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn who_was_told_that_the_picture_may_be_old_hears_that_it_is_live() {
        let _serial = crate::media_share::test_serial();
        let key = PipelineKey::FfmpegDc("TEST-5632-LIVE");
        let (mut own, mut shares) = (Page::listens().await, Page::listens().await);
        let pipeline = Pipeline::register(key, own.session);
        let follows = shares.joins(key);
        let (session, channel) = (own.session, own.channel.clone());
        let opens = || CaptureWait::of(session, &channel);
        let empty = |pump: &mut CaptureWait, waits: Option<WaitFor>| {
            pump.hold(waits, Some(&pipeline), &mut None, || ())
        };
        let frame = |pump: &mut CaptureWait, waits| {
            pump.took(Locks::now(), waits, Some(&pipeline));
        };

        // A pump that never waited says nothing.
        let mut pump = opens();
        frame(&mut pump, None);
        assert!(!empty(&mut pump, None));
        assert_eq!(own.hears().await, NOTHING);

        assert!(!empty(&mut pump, Some(DisplayOld)));
        assert_eq!(own.hears().await, ["may be old"]);
        assert_eq!(shares.hears().await, ["may be old"]);
        // Another picture of the same dark.
        frame(&mut pump, Some(DisplayOld));
        assert_eq!(own.hears().await, NOTHING, "the display is still dark");

        // A codec is switched: another pump, whose capture has just opened.
        let mut pump = opens();
        // Its gate is shut, so it is asked nothing for as long as that lasts.
        for _ in 0..2 {
            assert!(!empty(&mut pump, None));
            assert_eq!(own.hears().await, NOTHING, "nobody looked yet");
            tokio::time::sleep(CaptureWait::LIVE_AFTER).await;
        }
        assert!(!empty(&mut pump, Some(DisplayOld)));
        assert_eq!(own.hears().await, ["may be old"]);
        shares.hears().await;

        // The display is on, and nothing moves. Said once it has lasted.
        assert!(!empty(&mut pump, None));
        assert_eq!(own.hears().await, NOTHING, "a word that may not last");
        tokio::time::sleep(CaptureWait::LIVE_AFTER).await;
        assert!(!empty(&mut pump, None));
        assert_eq!(own.hears().await, ["live"]);
        assert_eq!(shares.hears().await, ["live"]);

        // No frame came, so the pipeline still tells who joins of the wait.
        let mut late = Page::listens().await;
        let follows_late = late.joins(key);
        assert_eq!(late.hears().await, ["may be old"]);
        assert!(!empty(&mut pump, None));
        assert_eq!(late.hears().await, ["live"]);
        frame(&mut pump, None);
        assert_eq!(own.hears().await, NOTHING, "said once");

        // Dark again, and then a frame of a display that is on.
        assert!(!empty(&mut pump, Some(DisplayOld)));
        assert_eq!(own.hears().await, ["may be old"]);
        frame(&mut pump, None);
        assert_eq!(own.hears().await, ["live"]);
        drop((follows, follows_late));
        for page in [own, shares, late] {
            page.leaves().await;
        }
    }

    /// A second viewer joins while the same dark goes on, after another picture of
    /// it went out: a dialog came up, and the notice was told before. It sees an
    /// old picture, and hears so at once, not with the next telling half an hour
    /// later. Once the display is on, who joins hears nothing.
    ///
    /// Red: in `took`, the pipeline's notice ended whatever the capture waits for.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn who_joins_in_the_dark_hears_the_word_at_once() {
        let _serial = crate::media_share::test_serial();
        let key = PipelineKey::FfmpegDc("TEST-5632-JOIN");
        let mut own = Page::listens().await;
        let pipeline = Pipeline::register(key, own.session);
        let mut pump = CaptureWait::of(own.session, &own.channel);
        pump.took(Locks::now(), Some(DisplayOld), Some(&pipeline));
        assert!(!pump.hold(Some(DisplayOld), Some(&pipeline), &mut None, || ()));
        assert_eq!(own.hears().await, ["may be old"]);

        pump.took(Locks::now(), Some(DisplayOld), Some(&pipeline));
        let mut late = Page::listens().await;
        let follows = late.joins(key);
        assert_eq!(late.hears().await, ["may be old"]);
        pump.took(Locks::now(), None, Some(&pipeline));
        assert_eq!(late.hears().await, ["live"]);
        let mut later = Page::listens().await;
        let follows_later = later.joins(key);
        assert_eq!(later.hears().await, NOTHING, "it is over");

        // Locked in the dark there is no picture, and a frame ends that notice. One
        // of a display that is still dark, unlocked since, brings the other.
        pipeline.tell_waiting(crate::capture::OpenWait {
            gives_up_in: Duration::from_secs(60),
            why: DisplayWake,
        });
        let why = || pipeline.kept_wait().map(|(why, _)| why);
        assert_eq!(why(), Some(DisplayWake));
        pump.took(Locks::now(), Some(DisplayOld), Some(&pipeline));
        assert_eq!(why(), Some(DisplayOld));
        pump.took(Locks::now(), None, Some(&pipeline));
        assert_eq!(why(), None);
        drop((follows, follows_later));
        for page in [own, late, later] {
            page.leaves().await;
        }
    }

    /// The capture is opened again in the dark, and its display is not looked at
    /// until the gate opens: the way changed while the viewer's link is full. Its
    /// wait goes on, so nobody hears that the picture is live. Once asked, the new
    /// capture's own word counts.
    ///
    /// Through `capture::stage`, as the encode stage's shell reads it.
    ///
    /// Red: in `capture::stage`'s `reopen`, the facts of a capture that was asked
    /// nothing yet taken for its word.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_capture_opened_again_under_a_shut_gate_is_not_live() {
        use crate::capture::{Frame, ScreenCapture};
        /// Waits over a picture once it was asked, while the display is dark.
        struct Dark(Arc<AtomicBool>, Arc<AtomicU64>, bool);
        #[async_trait::async_trait]
        impl ScreenCapture for Dark {
            async fn next_frame(&mut self) -> anyhow::Result<Option<Frame>> {
                tokio::time::sleep(Duration::from_millis(5)).await;
                self.1.fetch_add(1, Ordering::SeqCst);
                self.2 = self.0.load(Ordering::SeqCst);
                Ok(None)
            }
            fn monitor_count(&self) -> u8 {
                1
            }
            fn refresh_hz(&self) -> Option<u16> {
                None
            }
            fn waits_for(&self) -> Option<WaitFor> {
                self.2.then_some(DisplayOld)
            }
        }
        let (dark, asks) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicU64::new(0)));
        let opened = Arc::new(AtomicU64::new(0));
        let opens = {
            let (dark, asks, opened) = (dark.clone(), asks.clone(), opened.clone());
            move || {
                opened.fetch_add(1, Ordering::SeqCst);
                Box::new(Dark(dark.clone(), asks.clone(), false)) as Box<dyn ScreenCapture>
            }
        };
        let first = opens();
        let again: crate::capture::stage::Opener = Box::new(move |_| {
            let fresh = opens();
            Box::pin(async move { fresh })
        });
        let (capture, stage) =
            crate::capture::stage::start(first, 30, "t5632", again, Box::new(|_, _, _| {}));
        let stage = stage.expect("a stage");
        let mut page = Page::listens().await;
        let mut pump = CaptureWait::of(page.session, &page.channel);
        let mut ticks = async |time: Duration| {
            let from = Instant::now();
            while from.elapsed() < time {
                pump.hold(capture.waits_for(), None, &mut None, || ());
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        ticks(Duration::from_millis(500)).await;
        assert_eq!(page.hears().await, ["may be old"]);

        stage.hold();
        stage.reopen_at(20);
        ticks(CaptureWait::LIVE_AFTER * 3 / 2).await;
        let before = asks.load(Ordering::SeqCst);
        assert_eq!(opened.load(Ordering::SeqCst), 2, "opened again");
        assert_eq!(page.hears().await, NOTHING, "nobody looked yet");

        // The display is on, and the new capture is asked.
        dark.store(false, Ordering::SeqCst);
        stage.pace(None);
        ticks(CaptureWait::LIVE_AFTER * 3 / 2).await;
        assert!(asks.load(Ordering::SeqCst) > before);
        assert_eq!(page.hears().await, ["live"]);
        drop((capture, stage));
        page.leaves().await;
    }

    /// A screen in the dark, still or not: the word comes at the first frame or
    /// empty that reads it, before any keepalive, and then no more before the last
    /// one runs out, whatever frames come. And nothing is held back: each empty
    /// lets the pump's keepalive go out, as with the display on.
    ///
    /// Red: the word after the quiet spell, told anew at each frame, or an empty
    /// that holds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_word_over_a_picture_is_said_once_and_holds_nothing_back() {
        for frame_first in [true, false] {
            let mut page = Page::listens().await;
            let mut pump = CaptureWait::of(page.session, &page.channel);
            if frame_first {
                pump.took(Locks::now(), Some(DisplayOld), None);
            }
            let from = Instant::now();
            for pass in 0..60 {
                assert!(
                    !pump.hold(Some(DisplayOld), None, &mut None, || ()),
                    "pass {pass}"
                );
                if pass % 7 == 0 {
                    pump.took(Locks::now(), Some(DisplayOld), None);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                if pass == 5 {
                    assert_eq!(page.hears().await, ["may be old"]);
                }
            }
            assert!(from.elapsed() > CaptureWait::QUIET_BEFORE_TELL);
            assert_eq!(page.hears().await, NOTHING, "it stands");
            let runs_out = Instant::now() + CaptureWait::RETELL;
            assert!(pump.says_old(Some(DisplayOld), None, runs_out));
            assert_eq!(page.hears().await, ["may be old"], "before it runs out");

            // Locked under it: another wait, which holds, and has its quiet.
            assert!(pump.hold(Some(DisplayWake), None, &mut None, || ()));
            assert_eq!(page.hears().await, NOTHING);
            tokio::time::sleep(CaptureWait::QUIET_BEFORE_TELL).await;
            assert!(pump.hold(Some(DisplayWake), None, &mut None, || ()));
            assert_eq!(page.hears().await, ["no picture"]);
            page.leaves().await;
        }
    }

    /// A pump's own last picture, which has a colour.
    fn picture() -> Arc<crate::capture::Frame> {
        use crate::capture::{Damage, Frame, FrameData, PixelFormat};
        let (width, height) = (320u32, 200u32);
        Arc::new(Frame {
            width,
            height,
            stride: width * 4,
            pixel_format: PixelFormat::Bgra,
            data: FrameData::Cpu(vec![7; (width * height * 4) as usize]),
            monotonic_us: 0,
            monitor: 0,
            damage: Damage::Unknown,
            source: None,
        })
    }

    /// A pump is held up while the display goes off, the computer is locked and the
    /// display comes on again; its capture waits for nothing as it comes back. Nothing is
    /// there: the lock frame takes the place of its own picture, and its encoder is let go,
    /// once. A frame is there: that one goes out, and the encoder is let go for it, as some
    /// keep a picture back.
    ///
    /// Red: the number not asked in `cover`, or left as it was; `took` without its
    /// answer, or with one for each frame.
    #[tokio::test]
    async fn a_pump_held_up_through_a_lock_in_the_dark_goes_on_with_a_new_picture() {
        let words = crate::capture::display::words_are_mine();
        let (picture, gone) = (picture(), std::cell::Cell::new(0));
        let lets_go = || gone.set(gone.get() + 1);
        let mut kept = Some(picture.clone());
        let mut pump = CaptureWait::default();
        assert!(!pump.took(Locks::now(), None, None));
        assert!(!pump.hold(None, None, &mut kept, lets_go));
        assert!(Arc::ptr_eq(kept.as_ref().expect("kept"), &picture));

        words.off_locked_and_on();
        for _ in 0..3 {
            assert!(!pump.hold(None, None, &mut kept, lets_go));
        }
        let covered = kept.clone().expect("its size is asked");
        assert!(covered.cpu().iter().all(|byte| *byte != 7), "none of it");
        assert_eq!(gone.get(), 1);
        assert!(!pump.took(Locks::now(), None, None), "a fresh one is there");

        words.off_locked_and_on();
        assert!(pump.took(Locks::now(), None, None));
        assert!(!pump.took(Locks::now(), None, None));
        kept = Some(picture.clone());
        assert!(!pump.hold(None, None, &mut kept, lets_go));
        assert!(Arc::ptr_eq(kept.as_ref().expect("kept"), &picture), "new");
        assert_eq!(gone.get(), 1);
    }

    /// The computer is locked while its display is off. The lock frame takes the place
    /// of a pump's own last picture, which its keepalives and key frames are made of,
    /// for its own viewer and for one that joins later. Once, and it stays as the
    /// display comes on and the capture is silent. The size stays too. Under a word over the picture it is
    /// left as it is.
    ///
    /// Red: `cover` or `lets_go` left out of `hold`, or asked of every wait.
    #[tokio::test]
    async fn a_lock_in_the_dark_covers_the_pumps_own_picture() {
        let picture = picture();
        let (width, height) = (picture.width, picture.height);
        let mut kept = Some(picture.clone());
        let mut pump = CaptureWait::default();
        // How often the encoder was let go.
        let gone = std::cell::Cell::new(0);
        for waits in [None, Some(DisplayOld), None] {
            pump.hold(waits, None, &mut kept, || gone.set(gone.get() + 1));
            assert!(Arc::ptr_eq(kept.as_ref().expect("kept"), &picture));
            assert_eq!(gone.get(), 0, "{waits:?}");
        }
        assert!(pump.hold(Some(DisplayWake), None, &mut kept, || {
            gone.set(gone.get() + 1)
        }));
        let covered = kept.clone().expect("its size is asked");
        assert_eq!((covered.width, covered.height), (width, height));
        assert!(covered.cpu().iter().all(|byte| *byte != 7), "none of it");
        assert_eq!(gone.get(), 1);
        for waits in [Some(DisplayWake), None, Some(DisplayOld)] {
            pump.hold(waits, None, &mut kept, || gone.set(gone.get() + 1));
            assert!(Arc::ptr_eq(kept.as_ref().expect("kept"), &covered));
        }
        // Another picture, and another lock in the dark.
        kept = Some(picture.clone());
        pump.took(Locks::now(), None, None);
        gone.set(0);
        pump.hold(Some(DisplayWake), None, &mut kept, || {
            gone.set(gone.get() + 1)
        });
        assert!(!Arc::ptr_eq(kept.as_ref().expect("kept"), &picture));
        assert_eq!(gone.get(), 1);
    }

    /// A pump opens its capture again and finds none: an open that waited for a dark
    /// display has ended with an answer. Its own viewer and the ones that share its
    /// picture hear why, in the words of a first open, and the pipeline tells it to
    /// who joins later in the wait's place. A capture that works says nothing.
    ///
    /// Red: `says_why_none` empty, or without its pipeline.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reopen_that_finds_no_capture_says_why() {
        use crate::capture::{CaptureUnavailable, CaptureUnavailableCode, NoopCapture};
        let _serial = crate::media_share::test_serial();
        let key = PipelineKey::FfmpegDc("TEST-5632-NONE");
        let (mut own, mut shares) = (Page::listens().await, Page::listens().await);
        let pipeline = Pipeline::register(key, own.session);
        let follows = shares.joins(key);
        pipeline.tell_waiting(crate::capture::OpenWait {
            gives_up_in: Duration::from_secs(60),
            why: DisplayWake,
        });
        assert_eq!(shares.hears().await, ["no picture"]);
        let none = NoopCapture::unavailable(CaptureUnavailable::new(
            CaptureUnavailableCode::BackendError,
            "creating scrap::Capturer: permission denied",
        ));
        crate::peer::says_why_none(own.session, &own.channel, &none, Some(&pipeline));
        for page in [&mut own, &mut shares] {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let said = page.heard.try_recv().expect("it is told");
            assert!(said.contains(r#""t":"rc:media-unavailable""#), "{said}");
            assert!(said.contains("permission denied"), "{said}");
            assert!(page.heard.try_recv().is_err(), "once");
        }
        assert_eq!(pipeline.kept_wait(), None, "what it waited for is over");
        drop(follows);
        for page in [own, shares] {
            page.leaves().await;
        }
    }

    /// Each of a pump's own reopens is followed by it: the track pump's one, the VP9
    /// pump's one and the FFmpeg pump's two. Proved on the pumps' text, which no
    /// cell runs.
    ///
    /// Red: left out after one of them.
    #[test]
    fn every_reopen_of_a_pump_says_why_there_is_none() {
        let pumps = include_str!("../peer.rs");
        let product = pumps
            .split("\nmod tests {")
            .next()
            .expect("the product part");
        let product: String = product.split_whitespace().collect();
        let says = |share: &str| {
            let call = format!("says_why_none(session_id,&control_dc,&*capturer,{share});");
            product.matches(&call).count()
        };
        assert_eq!((says("None"), says("Some(&pipeline)")), (1, 3));
        assert_eq!(
            product.matches("capturer=capture::open_async(").count(),
            3 + 4
        );
    }

    /// Each of the three pumps hands `hold` the picture that its keepalives are made
    /// of, and lets go of its encoder under a lock in the dark. It reads the number of
    /// such locks before it asks its capture, and lets go of the encoder at a frame too,
    /// where `took` says so. Proved on the pumps' text, which no cell runs.
    ///
    /// Red: any of them left out of one of the pumps, or the number read after the ask.
    #[test]
    fn each_pump_covers_its_picture_and_lets_go_of_its_encoder() {
        let squeezed = |text: &str| text.split_whitespace().collect::<String>();
        let product = include_str!("../peer.rs").split("\nmod tests {").next();
        let product = squeezed(product.expect("the product part"));
        let arm = "let lets_go = || (encoder, encoder_dims) = (None, None);
            if capture_wait.hold(";
        assert_eq!(
            product.matches("capture_wait.hold(").count(),
            3,
            "the pumps"
        );
        assert_eq!(product.matches(&squeezed(arm)).count(), 3, "each both");
        let hands = product.matches("&mutlast_good_frame,lets_go").count();
        assert_eq!(hands, 3, "each the picture of its keepalives");
        let asks: Vec<&str> = product.split("letlocks=Locks::now();").skip(1).collect();
        assert_eq!(asks.len(), 3, "each its number");
        for (pump, share) in asks
            .iter()
            .zip(["None", "Some(&pipeline)", "Some(&pipeline)"])
        {
            let asked = pump.find("capturer.next_frame().await").expect("asked");
            let took = squeezed(&format!(
                "if capture_wait.took(locks, capturer.waits_for(), {share}) {{
                    (encoder, encoder_dims) = (None, None);
                }}"
            ));
            assert!(asked < pump.find(&took).expect("and its encoder"));
        }
        assert_eq!(product.matches("capturer.next_frame().await").count(), 3);
    }

    /// A notice that waits for the control channel does not come after the word
    /// that ends it: it would stand on the page for ever. And another notice in
    /// its place, locked under it, needs no such word: a frame ends that one.
    ///
    /// Red: `Turn::comes` not asking whether the word still stands, or `told`
    /// leaving a viewer `old` under another notice.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_last_word_wins() {
        let wait = |why| crate::capture::OpenWait {
            gives_up_in: Duration::from_secs(60),
            why,
        };
        let here = tokio::runtime::Handle::current();
        let mut page = Page::listens().await;
        let dc = page.channel.lock().await.take();
        let tells = |page: &Page, why| {
            let channel = page.channel.clone();
            crate::peer::spawn_media_waiting_notice(&here, page.session, channel, wait(why));
        };
        tells(&page, DisplayOld);
        tokio::time::sleep(Duration::from_millis(250)).await;
        is_live(page.session, &page.channel);
        tokio::time::sleep(Duration::from_millis(100)).await;
        *page.channel.lock().await = dc;
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        assert_eq!(page.hears().await, ["live"]);

        tells(&page, DisplayOld);
        assert_eq!(page.hears().await, ["may be old"]);
        tells(&page, DisplayWake);
        assert_eq!(page.hears().await, ["no picture"]);
        is_live(page.session, &page.channel);
        assert_eq!(page.hears().await, NOTHING);
        page.leaves().await;
    }
}
