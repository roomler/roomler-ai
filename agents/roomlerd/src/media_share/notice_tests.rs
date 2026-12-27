// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5337, #5345 — a notice belongs to the session that sees the picture: what a
//! session that shares another one's picture is told, and what the person at
//! the screen reads of it, when it joins, takes the pump over, and leaves.
//!
//! The person's side is read from the device's own list of its live sessions:
//! the companion's "Being viewed" banner comes up as soon as one row of it is
//! not `asking` (`wants_banner` in `agents/roomler-desktop/src/main.rs`).

use super::tests::sink;
use super::*;
use crate::capture::{CaptureArm, OnOpenWait, OpenWait, WaitFor};
use crate::input::reach::{InputReach, Reach};
use crate::rc_sessions::{KillOrder, RcSessionRegistry};
use crate::session_notices::SessionNotices;
use bson::oid::ObjectId;

/// The desktop's own dialog: it asks the person at the screen whether it may be
/// shared, and gives up after two minutes.
const DIALOG: OpenWait = OpenWait {
    gives_up_in: Duration::from_secs(120),
    why: WaitFor::Dialog { control: false },
};

const NOBODY: [&str; 0] = [];

/// The device: its live sessions, as its companion reads them.
struct Device {
    sessions: RcSessionRegistry,
    kill: tokio::sync::mpsc::Sender<KillOrder>,
    _orders: tokio::sync::mpsc::Receiver<KillOrder>,
}

impl Device {
    fn new() -> Self {
        let (kill, _orders) = tokio::sync::mpsc::channel(4);
        Self {
            sessions: RcSessionRegistry::new(),
            kill,
            _orders,
        }
    }

    /// A viewer connects: its session is listed from now on.
    fn connects(&self, name: &str) -> Viewer {
        let id = ObjectId::new();
        self.sessions.insert(
            id,
            name.to_owned(),
            "VIEW | INPUT".to_owned(),
            String::new(),
            self.kill.clone(),
        );
        let control_dc = sink(id).control_dc;
        let at_the_screen = Arc::new(Mutex::new(Vec::new()));
        let put_up = at_the_screen.clone();
        let _notices = SessionNotices::with_screen(id, &control_dc, move |arm| {
            put_up.lock().unwrap().push(arm);
        });
        Viewer {
            id,
            control_dc,
            at_the_screen,
            heard: None,
            _notices,
        }
    }

    /// The viewer's session ends: its media task goes, and its row.
    fn ends(&self, viewer: Viewer) {
        self.sessions.remove(&viewer.id);
    }

    /// The names the list has as `asking`.
    fn asking(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .sessions
            .list()
            .into_iter()
            .filter(|row| row.asking)
            .map(|row| row.controller_name)
            .collect();
        names.sort();
        names
    }

    /// The banner's rule, as `wants_banner` has it.
    fn wants_banner(&self) -> bool {
        self.sessions.list().iter().any(|row| !row.asking)
    }
}

/// One session, for as long as its media task runs.
struct Viewer {
    id: ObjectId,
    control_dc: Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    /// The notices put up at the screen for this session: what captures it.
    at_the_screen: Arc<Mutex<Vec<CaptureArm>>>,
    heard: Option<(
        [Arc<RTCPeerConnection>; 2],
        tokio::sync::mpsc::UnboundedReceiver<String>,
    )>,
    _notices: SessionNotices,
}

impl Viewer {
    fn joins(&self, key: PipelineKey) -> FollowerGuard {
        let handles = FollowerSink {
            control_dc: self.control_dc.clone(),
            ..sink(self.id)
        };
        try_join(key, handles, 60).expect("the pipeline takes joiners")
    }

    /// Its page is there: the control channel is open.
    async fn listens(&mut self) {
        let (pcs, dc, heard) = tests::viewer_channel().await;
        *self.control_dc.lock().await = Some(dc);
        self.heard = Some((pcs, heard));
    }

    /// How far its input reaches, as its page hears it: every answer of the
    /// next 1.2 s, two of the sender's retries.
    async fn input_answers(&mut self) -> Vec<String> {
        let (_, heard) = self.heard.as_mut().expect("it listens");
        let until = tokio::time::Instant::now() + Duration::from_millis(1_200);
        let mut answers = Vec::new();
        while let Ok(Some(message)) = tokio::time::timeout_at(until, heard.recv()).await {
            let told: serde_json::Value = serde_json::from_str(&message).expect("JSON");
            if told["t"] == "rc:input-reach" {
                answers.push(format!("{}: {}", told["reach"], told["reason"]).replace('"', ""));
            }
        }
        answers
    }

    async fn hangs_up(&mut self) {
        if let Some((pcs, _)) = self.heard.take() {
            for pc in pcs {
                let _ = pc.close().await;
            }
        }
    }

    fn at_the_screen(&self) -> Vec<CaptureArm> {
        self.at_the_screen.lock().unwrap().clone()
    }

    /// The wait hook of this session's own open, as its pump builds it. The open
    /// drops it as it returns.
    fn opens(&self, pipeline: &Pipeline) -> OnOpenWait {
        crate::peer::shared_media_waiting_hook_as(self.id, self.control_dc.clone(), pipeline, true)
    }
}

/// The dialog is open for the first viewer, and a second one joins their
/// picture. Nobody sees anything yet: both are `asking`, and the banner stays
/// away, so it does not land on the dialog. It comes up once the dialog is
/// answered, and with the first picture nobody is `asking` any more.
#[tokio::test]
async fn the_banner_stays_away_when_a_second_viewer_joins_during_the_dialog() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5345-JOINS");
    let device = Device::new();
    let first = device.connects("first");
    let owner = Pipeline::register(key, first.id);
    let open = first.opens(&owner);
    open(DIALOG);
    assert!(!device.wants_banner(), "one viewer: {:?}", device.asking());

    let second = device.connects("second");
    let follower = second.joins(key);
    assert_eq!(device.asking(), ["first", "second"]);
    assert!(!device.wants_banner(), "nobody sees the screen yet");

    drop(open);
    owner.on_frame();
    assert_eq!(device.asking(), NOBODY, "the first picture");
    assert!(device.wants_banner());

    let third = device.connects("third");
    let late = third.joins(key);
    assert_eq!(device.asking(), NOBODY, "who joins after the first picture");
    drop((late, follower, owner));
}

/// The second viewer is there before the dialog is: two who connect together.
#[tokio::test]
async fn a_viewer_who_is_there_when_the_dialog_opens_is_asking_too() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5345-THERE");
    let device = Device::new();
    let (first, second) = (device.connects("first"), device.connects("second"));
    let owner = Pipeline::register(key, first.id);
    let follower = second.joins(key);
    let open = first.opens(&owner);
    open(DIALOG);
    assert_eq!(device.asking(), ["first", "second"]);
    drop(open);
    owner.on_frame();
    assert_eq!(device.asking(), NOBODY, "the first picture");
    drop((follower, owner));
}

/// The second viewer leaves while the dialog is still open. No mark of theirs
/// stays behind, and the first one's stands as before.
#[tokio::test]
async fn a_viewer_who_leaves_during_the_dialog_leaves_no_mark() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5345-LEAVES");
    let device = Device::new();
    let first = device.connects("first");
    let owner = Pipeline::register(key, first.id);
    let open = first.opens(&owner);
    open(DIALOG);
    let second = device.connects("second");
    let follower = second.joins(key);
    assert_eq!(device.asking(), ["first", "second"]);

    drop((follower, second));
    assert_eq!(device.asking(), ["first"], "who left is not asking");
    drop((open, owner));
    assert_eq!(device.asking(), NOBODY);
}

/// The first viewer leaves while their dialog is open. The desktop's request
/// outlives the session that asked (`capture::portal::pending`), so the dialog is
/// still there, and the one who stays is `asking` until their own open is over:
/// the banner does not land on it in between. The mark ends however that goes:
/// - the open returns at once, with a permission that was stored;
/// - it is refused;
/// - the dialog asks for this session too, and is answered;
/// - the pump ends before it has opened anything, or nobody takes over at all,
///   and the session's end takes the mark.
#[tokio::test]
async fn the_mark_goes_over_to_who_stays_and_ends_with_their_open() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5345-TAKES-OVER");
    for how in [
        "stored permission",
        "refused",
        "asked again",
        "never opens",
        "nobody takes over",
    ] {
        let device = Device::new();
        let (first, second) = (device.connects("first"), device.connects("second"));
        let owner = Pipeline::register(key, first.id);
        let open = first.opens(&owner);
        open(DIALOG);
        let follower = second.joins(key);
        drop((open, owner));
        device.ends(first);
        assert_eq!(follower.detached().await, DetachReason::PipelineClosed);
        drop(follower);
        assert_eq!(device.asking(), ["second"], "{how}: the dialog is there");
        assert!(!device.wants_banner(), "{how}");
        if how == "nobody takes over" {
            drop(second);
            assert_eq!(device.asking(), NOBODY, "{how}");
            continue;
        }

        let owner = Pipeline::register(key, second.id);
        assert_eq!(device.asking(), ["second"], "{how}: its pump starts");
        match how {
            "stored permission" => owner.opened(Some(CaptureArm::Portal)),
            "refused" => {
                owner.tell_unavailable(&crate::capture::CaptureUnavailable::new(
                    crate::capture::CaptureUnavailableCode::NoDisplay,
                    "the person said no",
                ));
                owner.opened(None);
            }
            "asked again" => {
                let open = second.opens(&owner);
                open(DIALOG);
                assert_eq!(device.asking(), ["second"], "{how}");
                drop(open);
                owner.opened(Some(CaptureArm::Portal));
            }
            _ => {
                drop((owner, second));
                assert_eq!(device.asking(), NOBODY, "{how}");
                continue;
            }
        }
        assert_eq!(device.asking(), NOBODY, "{how}");
        assert!(device.wants_banner(), "{how}");
        drop(owner);
    }
}

/// Of two who stay, one takes the pump over and the other joins them again. It
/// is `asking` for as long as that pump is opening, and no longer: not when the
/// open is over, and not when it joins after that.
#[tokio::test]
async fn who_joins_the_new_pump_is_asking_until_its_open_is_over() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5345-JOINS-AGAIN");
    for joins_first in [true, false] {
        let device = Device::new();
        let first = device.connects("first");
        let owner = Pipeline::register(key, first.id);
        owner.tell_waiting(DIALOG);
        let (second, third) = (device.connects("second"), device.connects("third"));
        let followers = (second.joins(key), third.joins(key));
        drop(owner);
        device.ends(first);
        drop(followers);

        let owner = Pipeline::register(key, second.id);
        let follower = joins_first.then(|| third.joins(key));
        assert_eq!(device.asking(), ["second", "third"], "{joins_first}");
        owner.opened(Some(CaptureArm::Portal));
        let follower = follower.unwrap_or_else(|| third.joins(key));
        assert_eq!(device.asking(), NOBODY, "{joins_first}");
        drop((follower, owner));
    }
}

/// A viewer joins in the very moment the first picture comes. Whichever is
/// first, nobody is `asking` afterwards: the mark is set under the lock that the
/// picture takes to end it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_join_beside_the_first_picture_leaves_nobody_asking() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5345-RACE");
    let device = Device::new();
    let first = device.connects("first");
    for round in 0..300 {
        let owner = Arc::new(Pipeline::register(key, first.id));
        owner.tell_waiting(DIALOG);
        let second = device.connects("second");
        let together = Arc::new(std::sync::Barrier::new(2));
        let picture = std::thread::spawn({
            let (owner, together) = (owner.clone(), together.clone());
            move || {
                together.wait();
                owner.on_frame();
            }
        });
        together.wait();
        let follower = second.joins(key);
        picture.join().expect("the picture");
        assert_eq!(device.asking(), NOBODY, "round {round}");
        drop((follower, owner));
        device.ends(second);
    }
}

/// Every other wait, and a refusal, end the dialog's mark for all of them.
#[tokio::test]
async fn another_wait_or_a_refusal_ends_the_mark() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5345-MOVES-ON");
    let device = Device::new();
    let (first, second) = (device.connects("first"), device.connects("second"));
    let owner = Pipeline::register(key, first.id);
    let follower = second.joins(key);
    let ends: [(&str, fn(&Pipeline)); 2] = [
        ("the screen is locked now", |owner| {
            owner.tell_waiting(OpenWait {
                why: WaitFor::Unlock,
                ..DIALOG
            });
        }),
        ("no capture", |owner| {
            owner.tell_unavailable(&crate::capture::CaptureUnavailable::new(
                crate::capture::CaptureUnavailableCode::NoDisplay,
                "no desktop session",
            ));
        }),
    ];
    for (how, end) in ends {
        owner.tell_waiting(DIALOG);
        assert_eq!(device.asking(), ["second"], "{how}");
        end(&owner);
        assert_eq!(device.asking(), NOBODY, "{how}");
    }
    drop((follower, owner));
}

/// A pump on the encode stage never says that it captured a frame (#5002). The
/// first one it sends ends what its opening waited for. A later one ends
/// nothing: it can be an old picture, sent again while the dialog asks.
#[tokio::test]
async fn the_first_picture_that_is_sent_ends_the_openings_wait() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5345-STAGE");
    let device = Device::new();
    let (first, second) = (device.connects("first"), device.connects("second"));
    let owner = Pipeline::register(key, first.id);
    owner.tell_waiting(DIALOG);
    let follower = second.joins(key);
    assert_eq!(device.asking(), ["second"]);
    let picture = bytes::Bytes::from_static(b"key");
    owner.fan_out(&picture, true, 0, 0);
    assert_eq!(device.asking(), NOBODY);
    assert_eq!(owner.kept_wait(), None, "nobody is told of it any more");

    owner.tell_waiting(DIALOG);
    owner.fan_out(&picture, true, 0, 0);
    assert_eq!(device.asking(), ["second"], "the dialog asks again");
    owner.on_frame();
    assert_eq!(device.asking(), NOBODY);
    drop((follower, owner));
}

/// The notice at the screen is due where the capture reads below the
/// compositor (DRM), and each session gets its own: the one whose pump
/// captures, the one who shares it, and the one who comes later. No other
/// capture calls for one, and neither does a capturer that names no arm, as
/// those of Windows and macOS do.
#[tokio::test]
async fn each_session_has_its_own_notice_at_the_screen_and_only_for_drm() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5337-SCREEN");
    for arm in [
        None,
        Some(CaptureArm::Mutter),
        Some(CaptureArm::Portal),
        Some(CaptureArm::X11),
        Some(CaptureArm::Drm),
    ] {
        let device = Device::new();
        let (first, second) = (device.connects("first"), device.connects("second"));
        let owner = Pipeline::register(key, first.id);
        let follower = second.joins(key);
        for viewer in [&first, &second] {
            assert_eq!(viewer.at_the_screen(), [], "{arm:?}: nothing is open yet");
        }
        owner.opened(arm);
        let third = device.connects("third");
        let late = third.joins(key);
        let due: Vec<CaptureArm> = arm.filter(|a| *a == CaptureArm::Drm).into_iter().collect();
        for (who, viewer) in [("first", &first), ("second", &second), ("third", &third)] {
            assert_eq!(viewer.at_the_screen(), due, "{arm:?}: {who}");
        }
        drop((late, follower, owner));
    }
}

/// A session that leaves one pipeline and comes to another (a spill, the end of
/// its pump) has the second one's notices: no mark stays from the first, and
/// what the first one says later does not reach it.
#[tokio::test]
async fn a_session_on_its_second_pipeline_has_nothing_of_the_first() {
    let _s = test_serial();
    let device = Device::new();
    let (first, second) = (device.connects("first"), device.connects("second"));
    let asks = PipelineKey::FfmpegDc("TEST-5345-FROM");
    let shows = PipelineKey::FfmpegDc("TEST-5345-TO");
    let dialog = Pipeline::register(asks, first.id);
    dialog.tell_waiting(DIALOG);
    let shown = Pipeline::register(shows, device.connects("other").id);
    shown.opened(Some(CaptureArm::Drm));
    let follower = second.joins(asks);
    assert_eq!(device.asking(), ["second"]);
    drop(follower);
    let follower = second.joins(shows);
    assert_eq!(device.asking(), NOBODY);
    dialog.tell_waiting(DIALOG);
    dialog.opened(Some(CaptureArm::Drm));
    assert_eq!(device.asking(), NOBODY, "the first pipeline's dialog");
    assert_eq!(second.at_the_screen(), [CaptureArm::Drm], "the second's");
    drop((follower, shown, dialog));
}

/// #5337 — how far the input reaches is told once to each session that sees the
/// picture. Who takes the pump over, and who joins it again, are told only what
/// is new to them. An answer that everything is reached is not told: a page of
/// today shows what it hears here as a warning.
#[tokio::test]
async fn each_session_hears_once_how_far_its_input_reaches() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5337-REACH");
    let answer = |reach, reason: &str| InputReach {
        reach,
        reason: reason.to_owned(),
    };
    let device = Device::new();
    let mut first = device.connects("first");
    let mut second = device.connects("second");
    let mut third = device.connects("third");
    tokio::join!(first.listens(), second.listens());
    let owner = Pipeline::register(key, first.id);
    let follower = second.joins(key);
    tell_reach(&owner.inner, answer(Reach::None, "no way in"));
    let late = third.joins(key);
    third.listens().await;
    let heard = tokio::join!(
        first.input_answers(),
        second.input_answers(),
        third.input_answers()
    );
    let once = || vec!["none: no way in".to_owned()];
    assert_eq!(heard, (once(), once(), once()));

    drop(owner);
    first.hangs_up().await;
    device.ends(first);
    drop((follower, late));
    let owner = Pipeline::register(key, second.id);
    let follower = third.joins(key);
    for (reach, reason, heard) in [
        (Reach::None, "no way in", None),
        (
            Reach::XwaylandOnly,
            "some windows",
            Some("xwayland_only: some windows"),
        ),
        (Reach::Full, "all of it", None),
        (Reach::XwaylandOnly, "some windows", None),
    ] {
        tell_reach(&owner.inner, answer(reach, reason));
        let want: Vec<String> = heard.into_iter().map(str::to_owned).collect();
        let got = tokio::join!(second.input_answers(), third.input_answers());
        assert_eq!(got, (want.clone(), want), "{reach:?}");
    }
    drop((follower, owner));
    second.hangs_up().await;
    third.hangs_up().await;
}
