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
    /// picture, and not as a capture has just opened and looked at nothing yet.
    ///
    /// Red: `says_live` not asked what the capture waits for, without the
    /// pipeline, or left out of `hold`; `LIVE_AFTER` zero; `is_live` for a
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
        let empty = |pump: &mut CaptureWait, waits: Option<WaitFor>| {
            pump.hold(waits, false, session, &channel, Some(&pipeline))
        };
        let frame = |waits| CaptureWait::says_live(waits, session, &channel, Some(&pipeline));

        // A pump that never waited says nothing.
        let mut pump = CaptureWait::default();
        frame(None);
        assert!(!empty(&mut pump, None));
        assert_eq!(own.hears().await, NOTHING);

        assert!(empty(&mut pump, Some(DisplayOld)));
        assert_eq!(own.hears().await, ["may be old"]);
        assert_eq!(shares.hears().await, ["may be old"]);
        // Another picture of the same dark.
        frame(Some(DisplayOld));
        assert_eq!(own.hears().await, NOTHING, "the display is still dark");

        // A codec is switched: another pump, whose capture has just opened.
        let mut pump = CaptureWait::default();
        assert!(!empty(&mut pump, None));
        assert_eq!(own.hears().await, NOTHING, "nobody looked yet");
        assert!(empty(&mut pump, Some(DisplayOld)));
        assert_eq!(own.hears().await, ["may be old"]);
        shares.hears().await;

        // The display is on, and nothing moves.
        assert!(!empty(&mut pump, None));
        tokio::time::sleep(CaptureWait::LIVE_AFTER).await;
        assert!(!empty(&mut pump, None));
        assert_eq!(own.hears().await, ["live"]);
        assert_eq!(shares.hears().await, ["live"]);
        assert!(!empty(&mut pump, None));
        frame(None);
        assert_eq!(own.hears().await, NOTHING, "said once");

        // No frame came, so the pipeline still tells who joins of the wait.
        let mut late = Page::listens().await;
        let follows_late = late.joins(key);
        assert_eq!(late.hears().await, ["may be old"]);
        assert!(!empty(&mut pump, None));
        assert_eq!(late.hears().await, ["live"]);

        // Dark again, and then a frame of a display that is on.
        assert!(empty(&mut pump, Some(DisplayOld)));
        assert_eq!(own.hears().await, ["may be old"]);
        frame(None);
        assert_eq!(own.hears().await, ["live"]);
        drop((follows, follows_late));
        for page in [own, shares, late] {
            page.leaves().await;
        }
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
