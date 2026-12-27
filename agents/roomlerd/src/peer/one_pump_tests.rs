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

/// Whether a viewer hears why there is no picture, within 2 s in all. What
/// else it hears is passed over: the pump tells it from tasks of their own, in
/// no fixed order. If it is not told: what it heard instead.
async fn told_why(heard: &mut UnboundedReceiver<String>) -> Result<(), Vec<String>> {
    let until = tokio::time::Instant::now() + WHILE_STARTING;
    let mut others = Vec::new();
    while let Ok(Some(message)) = tokio::time::timeout_at(until, heard.recv()).await {
        if message.starts_with(r#"{"t":"rc:media-unavailable","#) {
            return Ok(());
        }
        others.push(message);
    }
    Err(others)
}

impl Session {
    /// Its viewer hears why there is no picture.
    async fn hears_why(&mut self, who: &str) {
        if let Err(heard) = told_why(&mut self.heard).await {
            panic!("{who} did not hear why there is no picture. It heard: {heard:?}");
        }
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

/// What a viewer hears within 2 s of how far its input reaches, and whether it
/// hears why there is no picture: the open it was told of has run.
async fn input_answers(heard: &mut UnboundedReceiver<String>) -> (Vec<String>, bool) {
    let until = tokio::time::Instant::now() + WHILE_STARTING;
    let (mut answers, mut why) = (Vec::new(), false);
    while let Ok(Some(message)) = tokio::time::timeout_at(until, heard.recv()).await {
        why |= message.contains(r#""t":"rc:media-unavailable""#);
        if message.contains(r#""t":"rc:input-reach""#) {
            answers.push(message);
        }
    }
    (answers, why)
}

/// What this device tells a session of its input, or nothing. The cells below
/// need a device whose input does not reach the desktop. A runner with no X
/// server is one; a desktop of your own is not (`env -u DISPLAY -u WAYLAND_DISPLAY`).
fn told_of_its_input() -> Option<String> {
    let answer = crate::input::reach::told()
        .filter(|told| told.reach != crate::input::reach::Reach::Full)
        .map(|told| crate::input::reach::payload(&told));
    assert!(
        answer.is_some() || std::env::var_os("CI").is_none(),
        "this runner's input reaches its desktop: the cell reads nothing"
    );
    answer
}

/// #5337 — the device's input does not reach its desktop. Every viewer of the
/// picture hears it once: the one whose session runs the pump, the one who
/// shares it from the start, and the one who comes later. Then the owner
/// leaves, one of the two who stay takes the pump over and opens the capture
/// again, and neither hears it a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::await_holding_lock)]
async fn every_viewer_of_the_picture_hears_once_how_far_its_input_reaches() {
    let _serial = crate::media_share::test_serial();
    let Some(answer) = told_of_its_input() else {
        eprintln!("skipped: this device's input reaches its desktop");
        return;
    };
    let once = (vec![answer], true);
    let (mut a, mut b) = tokio::join!(connects(), connects());
    let owner = one_pump(1, &[&a, &b]).await;
    let (first, second) = tokio::join!(input_answers(&mut a.heard), input_answers(&mut b.heard));
    let (runs, shares) = if owner == a.id {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(runs, once, "who runs the pump");
    assert_eq!(shares, once, "who shares it");

    let mut late = connects().await;
    assert_eq!(
        input_answers(&mut late.heard).await,
        once,
        "who comes later"
    );

    let (gone, mut stays) = if owner == a.id { (a, b) } else { (b, a) };
    gone.ends().await;
    let next = one_pump(1, &[&stays, &late]).await;
    assert_ne!(next, owner);
    // The new owner's open is refused as the first was, and says so to both.
    let (stayed, came_late) = tokio::join!(
        input_answers(&mut stays.heard),
        input_answers(&mut late.heard),
    );
    let not_again = (Vec::new(), true);
    assert_eq!(stayed, not_again, "who stayed knew it already");
    assert_eq!(came_late, not_again, "so did who came later");
    stays.ends().await;
    late.ends().await;
}

/// The two things a viewer is told as a pump opens on a host with no screen:
/// that its input reaches nothing, and why there is no picture.
fn what_an_open_tells() -> (String, String) {
    let reach = crate::input::reach::payload(&crate::input::reach::InputReach {
        reach: crate::input::reach::Reach::None,
        reason: "no X display".to_owned(),
    });
    let why = super::capture_unavailable_payload(&crate::capture::CaptureUnavailable::new(
        crate::capture::CaptureUnavailableCode::NoDisplay,
        "no desktop session",
    ));
    (reach, why)
}

/// The pump sends each of the two from a task of its own, so either can be
/// there first. They are two facts, and the page keeps each in its own place:
/// both orders are right.
#[tokio::test(start_paused = true)]
async fn the_reason_is_heard_whichever_message_comes_first() {
    let (reach, why) = what_an_open_tells();
    for order in [[&why, &reach], [&reach, &why]] {
        let (viewer, mut heard) = tokio::sync::mpsc::unbounded_channel();
        for message in order {
            viewer.send(message.clone()).unwrap();
        }
        assert_eq!(told_why(&mut heard).await, Ok(()), "sent: {order:?}");
    }
}

/// A viewer that is not told why is waited for 2 s in all, however much else
/// it hears meanwhile, and the failure names what that was.
#[tokio::test(start_paused = true)]
async fn a_viewer_who_is_not_told_why_says_what_it_heard() {
    let (reach, _) = what_an_open_tells();
    let (viewer, mut heard) = tokio::sync::mpsc::unbounded_channel();
    let says = tokio::spawn({
        let reach = reach.clone();
        async move {
            viewer.send(reach.clone()).unwrap();
            tokio::time::sleep(Duration::from_millis(1_500)).await;
            viewer.send(reach).unwrap();
            // The channel stays open: silence, not an end.
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
    let from = tokio::time::Instant::now();
    assert_eq!(
        told_why(&mut heard).await,
        Err(vec![reach.clone(), reach]),
        "what it heard"
    );
    let took = from.elapsed();
    assert!(
        (WHILE_STARTING..WHILE_STARTING + Duration::from_millis(100)).contains(&took),
        "waited {took:?}"
    );
    says.abort();
}
