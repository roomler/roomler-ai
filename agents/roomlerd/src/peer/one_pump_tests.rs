// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5081 — sessions of one profile through the real VP9-444 dispatcher
//! (`run_vp9_444_dc_session`) and its pump, on a build with no screen to
//! capture: the capture is refused, and the pump goes on without one. Their
//! peers never connect, so the pump's transport detection takes its full 3 s
//! after the open. What these cells read in the first 2 s is what a session
//! finds while another one is still starting.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64};
use std::time::Duration;

use bson::oid::ObjectId;
use tokio::sync::mpsc::UnboundedReceiver;
use webrtc::peer_connection::RTCPeerConnection;

use super::{TargetResolution, run_vp9_444_dc_session};
use crate::lock_state::{LockState, Observed};
use crate::media_share::{PipelineKey, lone_peer, viewer_channel, who_shares};

const KEY: PipelineKey = PipelineKey::Vp9Dc { chroma_444: true };

/// Under the transport detection's 3 s.
const WHILE_STARTING: Duration = Duration::from_secs(2);

/// A session as `AgentPeer::new` dispatches it, and what its viewer hears.
struct Session {
    id: ObjectId,
    task: tokio::task::JoinHandle<()>,
    heard: UnboundedReceiver<String>,
    control: [Arc<RTCPeerConnection>; 2],
    pc: Arc<RTCPeerConnection>,
}

/// What a session's own peers are, made before any session starts.
async fn viewer() -> (
    Arc<RTCPeerConnection>,
    [Arc<RTCPeerConnection>; 2],
    Arc<webrtc::data_channel::RTCDataChannel>,
    UnboundedReceiver<String>,
) {
    let (control, dc, heard) = viewer_channel().await;
    (lone_peer().await, control, dc, heard)
}

async fn connects() -> Session {
    let (pc, control, dc, heard) = viewer().await;
    let id = ObjectId::new();
    let task = tokio::spawn({
        let pc = pc.clone();
        async move {
            let (_lock, lock_state_rx) =
                tokio::sync::watch::channel(Observed::user_desktop(LockState::Unlocked));
            let (stats_now, _stats) = tokio::sync::mpsc::channel(4);
            let none = crate::media_paths::parse(None);
            run_vp9_444_dc_session(
                id,
                Arc::new(tokio::sync::Mutex::new(None)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(std::sync::Mutex::new(TargetResolution::Native)),
                lock_state_rx,
                Arc::new(AtomicU8::new(2)),
                Some("yuv444".to_owned()),
                Arc::new(tokio::sync::Mutex::new(Some(dc))),
                pc,
                Arc::new(AtomicU64::new(0)),
                Arc::new(AtomicU64::new(0)),
                Arc::new(crate::encode::viewer_rate::ViewerFeedback::new()),
                Arc::new(AtomicU8::new(1)),
                false,
                crate::rc_sessions::RcSessionRegistry::new(),
                stats_now,
                crate::media_paths::resolve(&none, &none),
            )
            .await;
        }
    });
    Session {
        id,
        task,
        heard,
        control,
        pc,
    }
}

impl Session {
    /// Its viewer hears why there is no picture.
    async fn hears_why(&mut self, who: &str) {
        let first = tokio::time::timeout(WHILE_STARTING, self.heard.recv()).await;
        let Ok(Some(first)) = first else {
            panic!("{who} heard nothing while the owner was starting");
        };
        assert!(
            first.starts_with(r#"{"t":"rc:media-unavailable","#),
            "{who} heard {first}"
        );
    }

    async fn ends(self) {
        self.task.abort();
        let _ = self.task.await;
        let [viewer, device] = self.control;
        for pc in [viewer, device, self.pc] {
            let _ = pc.close().await;
        }
    }
}

/// Waits until the profile's pipeline has an owner and `followers` followers:
/// the owner's id.
async fn one_pump(followers: usize, sessions: &[&Session]) -> ObjectId {
    let until = tokio::time::Instant::now() + WHILE_STARTING;
    loop {
        let now = who_shares(KEY);
        if let Some((Some(owner), who)) = &now
            && who.len() == followers
            && sessions
                .iter()
                .all(|s| s.id == *owner || who.contains(&s.id))
        {
            return *owner;
        }
        assert!(
            tokio::time::Instant::now() < until,
            "{} sessions of one profile run more than one pump: the profile's owner and its followers are {now:?}",
            sessions.len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Two viewers connect at the same moment. One session runs the pump, and the
/// other follows it, while that pump is still starting. Both viewers hear at
/// once why there is no picture, and so does a third who comes after it was
/// said. Before, each ran a capture and an encoder of its own: the pump put its
/// pipeline up only after its transport detection.
///
/// Then the owner leaves, its capture refused as it was. Exactly one of the two
/// it leaves opens the capture again, and the other joins that one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
// The guard is held across awaits on purpose, as in `media_share::tests`.
#[allow(clippy::await_holding_lock)]
async fn viewers_who_connect_together_share_one_pump() {
    let _serial = crate::media_share::test_serial();
    let (mut a, mut b) = tokio::join!(connects(), connects());
    let owner = one_pump(1, &[&a, &b]).await;
    a.hears_why("the first viewer").await;
    b.hears_why("the second viewer").await;

    let mut late = connects().await;
    assert_eq!(one_pump(2, &[&a, &b, &late]).await, owner);
    late.hears_why("a viewer who came after the reason was told")
        .await;

    let (gone, mut stays) = if owner == a.id { (a, b) } else { (b, a) };
    gone.ends().await;
    let next = one_pump(1, &[&stays, &late]).await;
    assert_ne!(next, owner);
    // The new owner's own open, refused too, is told to both.
    stays.hears_why("the viewer who stayed").await;
    late.hears_why("the late viewer").await;
    stays.ends().await;
    late.ends().await;
    assert!(
        who_shares(KEY).is_none(),
        "the last one takes the pipeline with it"
    );
}

/// The owner's session ends while its pump is still starting. Its follower owns
/// the profile's pipeline at once, not at the 7 s its own watch allows an owner
/// that starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::await_holding_lock)]
async fn a_session_that_ends_while_its_pump_starts_hands_over_at_once() {
    let _serial = crate::media_share::test_serial();
    let first = connects().await;
    assert_eq!(one_pump(0, &[&first]).await, first.id);
    let second = connects().await;
    assert_eq!(one_pump(1, &[&first, &second]).await, first.id);
    let from = tokio::time::Instant::now();
    first.ends().await;
    assert_eq!(one_pump(0, &[&second]).await, second.id);
    assert!(
        from.elapsed() < Duration::from_secs(1),
        "handed over after {:?}",
        from.elapsed()
    );
    second.ends().await;
}
