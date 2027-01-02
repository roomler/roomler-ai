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
    /// pipeline, or left out of `hold_while`; `spoke` not asked; `LIVE_AFTER` zero; `is_live` for a
    /// viewer that is not `old`.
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
        let opens = || CaptureWait::of(session, &channel, &Arc::default());
        let empty = |pump: &mut CaptureWait, waits: Option<WaitFor>| {
            pump.hold_while(waits, false, Some(&pipeline))
        };
        let frame = |pump: &mut CaptureWait, waits| pump.took(waits, Some(&pipeline));

        // A pump that never waited says nothing.
        let mut pump = opens();
        frame(&mut pump, None);
        assert!(!empty(&mut pump, None));
        assert_eq!(own.hears().await, NOTHING);

        assert!(empty(&mut pump, Some(DisplayOld)));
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
        assert!(empty(&mut pump, Some(DisplayOld)));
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
        assert!(empty(&mut pump, Some(DisplayOld)));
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
        let mut pump = CaptureWait::of(own.session, &own.channel, &Arc::default());
        pump.took(Some(DisplayOld), Some(&pipeline));
        assert!(pump.hold_while(Some(DisplayOld), false, Some(&pipeline)));
        assert_eq!(own.hears().await, ["may be old"]);

        pump.took(Some(DisplayOld), Some(&pipeline));
        let mut late = Page::listens().await;
        let follows = late.joins(key);
        assert_eq!(late.hears().await, ["may be old"]);
        pump.took(None, Some(&pipeline));
        assert_eq!(late.hears().await, ["live"]);
        let mut later = Page::listens().await;
        let follows_later = later.joins(key);
        assert_eq!(later.hears().await, NOTHING, "it is over");

        // Locked in the dark there is no picture, so a frame ends that notice,
        // as ever: of a dark display too, unlocked since.
        pipeline.tell_waiting(crate::capture::OpenWait {
            gives_up_in: Duration::from_secs(60),
            why: DisplayWake,
        });
        assert!(pipeline.kept_wait().is_some());
        pump.took(Some(DisplayOld), Some(&pipeline));
        assert_eq!(pipeline.kept_wait(), None);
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
        let mut pump = CaptureWait::of(page.session, &page.channel, &Arc::default());
        let mut ticks = async |time: Duration| {
            let from = Instant::now();
            while from.elapsed() < time {
                pump.hold_while(capture.waits_for(), false, None);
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
        // The telling after the quiet may come here. It is no word of a live one.
        assert!(!page.hears().await.contains(&"live"), "nobody looked yet");

        // The display is on, and the new capture is asked.
        dark.store(false, Ordering::SeqCst);
        stage.pace(None);
        ticks(CaptureWait::LIVE_AFTER * 3 / 2).await;
        assert!(asks.load(Ordering::SeqCst) > before);
        assert_eq!(page.hears().await, ["live"]);
        drop((capture, stage));
        page.leaves().await;
    }

    /// A capture that only fails in the dark is let go after ten looks and opened
    /// again, and the notice that the picture may be old stands through that
    /// ([`crate::capture::display`]). Where the new one's first look fails as
    /// well, it has no picture to show: said after the quiet, for there is none to
    /// be had. Where a look succeeds before that, the viewer hears nothing of it.
    ///
    /// Red: `QUIET_BEFORE_TELL` zero, or `over_a_picture` for every wait.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_picture_is_said_of_looks_that_go_on_failing_alone() {
        for (fails, says) in [(1, None), (4, Some("no picture"))] {
            let mut page = Page::listens().await;
            let mut pump = CaptureWait::of(page.session, &page.channel, &Arc::default());
            assert!(pump.hold_while(Some(DisplayOld), false, None));
            assert_eq!(page.hears().await, ["may be old"]);
            let from = Instant::now();
            while from.elapsed() < Duration::from_secs(fails) {
                assert!(pump.hold_while(Some(DisplayWake), false, None));
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            pump.took(Some(DisplayOld), None);
            assert_eq!(page.hears().await, says.into_iter().collect::<Vec<_>>());
            page.leaves().await;
        }
    }

    /// A viewer that asks for a key frame every second, because its path loses
    /// frames or its page drops them, has the picture sent again each time, so it
    /// is never out. The word over it comes all the same, within 4 s and once, and
    /// the keepalives go on beside it. After the last ask the sending ends, and
    /// the word comes once more, as it always does then.
    ///
    /// Red: `owes_the_word` not asked at an empty under which the picture is sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_picture_that_is_asked_for_again_and_again_gets_its_word() {
        let mut page = Page::listens().await;
        let asked = Arc::new(AtomicBool::new(false));
        let mut pump = CaptureWait::of(page.session, &page.channel, &asked);
        let empty = |pump: &mut CaptureWait| pump.hold(Some(DisplayOld), None);
        let pass = Duration::from_millis(50);
        let (from, mut asks, mut told) = (Instant::now(), 0, Vec::new());
        while from.elapsed() < Duration::from_secs(30) {
            if from.elapsed().as_secs() >= asks {
                asks += 1;
                asked.store(true, Ordering::SeqCst);
            }
            let waits = empty(&mut pump);
            assert!(!waits, "no keepalive goes out at {:?}", from.elapsed());
            // The encoder takes the ask with the next of them.
            asked.store(false, Ordering::SeqCst);
            tokio::time::sleep(pass).await;
            while let Ok(said) = page.heard.try_recv() {
                told.push((from.elapsed(), said));
            }
        }
        assert_eq!(told.len(), 1, "after {asks} asks: {told:?}");
        assert!(told[0].1.contains(r#""shown":true"#), "{told:?}");
        assert!(told[0].0 <= Duration::from_secs(4), "{told:?}");

        let last = Instant::now();
        while !empty(&mut pump) {
            assert!(last.elapsed() < Duration::from_secs(4), "sent for ever");
            tokio::time::sleep(pass).await;
        }
        assert_eq!(page.hears().await, ["may be old"]);
        page.leaves().await;
    }

    /// A gate that stays shut ends each pass before it asks the capture. The
    /// picture that went out before it is shown all the same, so the word comes
    /// from there, to those who share the picture too, and once.
    ///
    /// Red: `at_gate` telling nobody, or telling at each pass.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_gate_that_stays_shut_does_not_put_the_word_off() {
        let _serial = crate::media_share::test_serial();
        let key = PipelineKey::FfmpegDc("TEST-5632-GATE");
        let (mut own, mut shares) = (Page::listens().await, Page::listens().await);
        let pipeline = Pipeline::register(key, own.session);
        let follows = shares.joins(key);
        let mut pump = CaptureWait::of(own.session, &own.channel, &Arc::default());
        pump.took(Some(DisplayOld), Some(&pipeline));
        let mut shut = async |time: Duration| {
            let from = Instant::now();
            while from.elapsed() < time {
                pump.at_gate(Some(&pipeline));
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        shut(Duration::from_secs(2)).await;
        assert_eq!(own.hears().await, NOTHING, "it may still be over soon");
        shut(Duration::from_secs(2)).await;
        assert_eq!(own.hears().await, ["may be old"]);
        assert_eq!(shares.hears().await, ["may be old"]);
        drop(follows);
        for page in [own, shares] {
            page.leaves().await;
        }
    }

    /// Both data-channel pumps end a pass at their gate and nowhere else before
    /// they ask the capture, so each asks for the word there. Proved on the
    /// pumps' text, which no cell runs.
    ///
    /// Red: the call left out of either.
    #[test]
    fn each_shut_gate_asks_for_the_word() {
        const GATE: &str = "\n        if send_tx.capacity() == 0 \
            || pipeline.followers_congested() || delivery.shuts() {\n";
        let pumps = include_str!("../peer.rs").replace("\r\n", "\n");
        let asks = format!("{GATE}            capture_wait.at_gate(Some(&pipeline));");
        assert_eq!(pumps.matches(GATE).count(), 2, "the two pumps' gates");
        assert_eq!(pumps.matches(&asks).count(), 2, "each asks first");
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
