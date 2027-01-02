// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5337, #5345 — a notice belongs to the session that sees the picture: what a
//! session that shares another one's picture is told, and what the person at
//! the screen reads of it, when it joins, takes the pump over, and leaves.
//!
//! The person's side is read from the device's own list of its live sessions:
//! the companion's "Being viewed" banner comes up as soon as one row of it is
//! neither `asking` nor `nothing_yet` (`wants_banner` in
//! `agents/roomler-desktop/src/main.rs`).

// The guard only serializes the registry tests, as in `tests`.
#![allow(clippy::await_holding_lock)]

use super::tests::sink;
use super::*;
use crate::capture::{
    CaptureArm, Frame, NoopCapture, OnOpenWait, OpenWait, ScreenCapture, WaitFor,
};
use crate::input::reach::{InputReach, Reach};
use crate::media_pair_memory::PairFacts;
use crate::rc_sessions::{KillOrder, RcSessionRegistry};
use crate::session_given::cells::the_desktop_here_asks_first;
use crate::session_notices::{self, SessionNotices};
use bson::oid::ObjectId;

/// The desktop's own dialog: it asks the person at the screen whether it may be
/// shared, and gives up after two minutes. This one asks for remote control too,
/// as a per-user install's automatic portal does.
const DIALOG: OpenWait = OpenWait {
    gives_up_in: Duration::from_secs(120),
    why: WaitFor::Dialog { control: true },
};

/// #5632 — an open that waits for a dark display, as one tells it whose session had
/// a picture (`capture::display::opens_in_the_dark`).
const DARK: OpenWait = OpenWait {
    gives_up_in: Duration::from_secs(60 * 60),
    why: WaitFor::DisplayWake,
};

const NOBODY: [&str; 0] = [];
const NOTHING: [&str; 0] = [];

/// A follower that may be the owner's page, loaded again, is not asked for
/// before this ([`MAY_COME_BACK_FOR`] in a test, and a moment).
const MAY_COME_BACK: Duration = Duration::from_millis(1_100);

/// What the device answers when it is asked how far a session's input reaches,
/// and how often it was asked since that was given.
static INPUT: Mutex<Option<(InputReach, u32)>> = Mutex::new(None);

/// [`how_far_input_reaches`]'s answer while a cell gives one.
pub(super) fn given_answer() -> Option<Option<InputReach>> {
    let mut input = INPUT.lock().unwrap_or_else(|p| p.into_inner());
    let (answer, asked) = input.as_mut()?;
    *asked += 1;
    Some(Some(answer.clone()))
}

/// The device's input, given for as long as this lives. The cells hold
/// [`test_serial`] with it.
struct Input;

impl Input {
    fn is(answer: InputReach) -> Self {
        let input = Self;
        input.is_now(answer);
        input
    }

    fn is_now(&self, answer: InputReach) {
        *INPUT.lock().unwrap() = Some((answer, 0));
    }

    fn was_asked(&self) -> u32 {
        INPUT.lock().unwrap().as_ref().expect("given").1
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        *INPUT.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

fn answer(reach: Reach, reason: &str) -> InputReach {
    InputReach {
        reach,
        reason: reason.to_owned(),
    }
}

/// The owner's pump sends a key frame: every follower sees the picture.
fn shows(owner: &Pipeline) {
    owner.fan_out(&bytes::Bytes::from_static(b"key"), true, 0, 0);
}

/// The owner's pump runs: a picture goes out every 50 ms, for as long as `during`
/// takes.
async fn while_it_shows<T>(owner: &Pipeline, during: impl std::future::Future<Output = T>) -> T {
    let pump = async {
        loop {
            shows(owner);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::select! {
        done = during => done,
        () = pump => unreachable!("it runs on"),
    }
}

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
        self.connects_and_is_sent_for(Duration::from_secs(30), name)
    }

    /// [`Self::connects`], and an answer is sent to it for `sends_for`.
    fn connects_and_is_sent_for(&self, sends_for: Duration, name: &str) -> Viewer {
        let id = ObjectId::new();
        self.lists(id, name);
        self.starts(id, sends_for, name)
    }

    /// The session is on the list: the answer to its offer goes out.
    fn lists(&self, id: ObjectId, name: &str) {
        self.sessions.insert(
            id,
            name.to_owned(),
            "VIEW | INPUT".to_owned(),
            String::new(),
            self.kill.clone(),
        );
    }

    /// The session's media task starts, which is before it is on the list.
    fn starts(&self, id: ObjectId, sends_for: Duration, name: &str) -> Viewer {
        let control_dc = sink(id).control_dc;
        let at_the_screen = Arc::new(Mutex::new(Vec::new()));
        let put_up = at_the_screen.clone();
        let _notices = SessionNotices::that_sends_for(sends_for, id, &control_dc, move |arm| {
            put_up.lock().unwrap().push(arm);
        });
        Viewer {
            id,
            control_dc,
            at_the_screen,
            heard: None,
            _notices,
            _facts: PairFacts::named(id, name),
        }
    }

    /// The viewer's session ends: its media task goes, and its row.
    fn ends(&self, viewer: Viewer) {
        self.sessions.remove(&viewer.id);
    }

    /// The one session on the list.
    fn only_id(&self) -> ObjectId {
        let rows = self.sessions.list();
        assert_eq!(rows.len(), 1);
        ObjectId::parse_str(&rows[0].session_id).expect("its id")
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
        self.sessions
            .list()
            .iter()
            .any(|row| !row.asking && !row.nothing_yet)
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
    _facts: Arc<PairFacts>,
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

    /// Whether its page hears a message of this type within a second.
    async fn hears(&mut self, wanted: &str) -> bool {
        let (_, heard) = self.heard.as_mut().expect("it listens");
        let until = tokio::time::Instant::now() + Duration::from_secs(1);
        while let Ok(Some(message)) = tokio::time::timeout_at(until, heard.recv()).await {
            if message.contains(&format!(r#""t":"{wanted}""#)) {
                return true;
            }
        }
        false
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
/// away, so it does not land on the dialog, whether that asks for the screen or
/// for remote control too. It comes up once the dialog is answered. The second
/// one is `asking` until the first picture, and with it nobody is any more.
#[tokio::test]
async fn the_banner_stays_away_when_a_second_viewer_joins_during_the_dialog() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5345-JOINS");
    for control in [false, true] {
        let device = Device::new();
        let first = device.connects("first");
        let owner = Pipeline::register(key, first.id);
        let open = first.opens(&owner);
        open(OpenWait {
            why: WaitFor::Dialog { control },
            ..DIALOG
        });
        assert!(!device.wants_banner(), "one viewer: {:?}", device.asking());

        let second = device.connects("second");
        let follower = second.joins(key);
        assert_eq!(device.asking(), ["first", "second"], "control: {control}");
        assert!(!device.wants_banner(), "nobody sees the screen yet");

        drop(open);
        owner.opened(Some(CaptureArm::Portal));
        assert_eq!(device.asking(), ["second"], "no picture yet");
        owner.on_frame(None);
        assert_eq!(device.asking(), NOBODY, "the first picture");
        assert!(device.wants_banner());

        let third = device.connects("third");
        let late = third.joins(key);
        assert_eq!(device.asking(), NOBODY, "who joins after the first picture");
        drop((late, follower, owner));
    }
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
    owner.on_frame(None);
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
/// picture takes to end it. The picture's moment goes through the whole join, by
/// what the join before it took, so that it falls into every part of one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_join_beside_the_first_picture_leaves_nobody_asking() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5345-RACE");
    let device = Device::new();
    let first = device.connects("first");
    let mut a_join = Duration::ZERO;
    for round in 0..1_000u32 {
        let owner = Arc::new(Pipeline::register(key, first.id));
        owner.tell_waiting(DIALOG);
        let second = device.connects("second");
        let together = Arc::new(std::sync::Barrier::new(2));
        let picture = std::thread::spawn({
            let (owner, together) = (owner.clone(), together.clone());
            let after = a_join * (round % 50) / 25;
            move || {
                together.wait();
                let since = std::time::Instant::now();
                while since.elapsed() < after {
                    std::hint::spin_loop();
                }
                owner.on_frame(None);
            }
        });
        together.wait();
        let since = std::time::Instant::now();
        let follower = second.joins(key);
        a_join = since.elapsed().min(Duration::from_millis(1));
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
    for refused in [false, true] {
        owner.tell_waiting(DIALOG);
        assert_eq!(device.asking(), ["second"], "refused: {refused}");
        if refused {
            owner.tell_unavailable(&crate::capture::CaptureUnavailable::new(
                crate::capture::CaptureUnavailableCode::NoDisplay,
                "no desktop session",
            ));
        } else {
            owner.tell_waiting(OpenWait {
                why: WaitFor::Unlock,
                ..DIALOG
            });
        }
        assert_eq!(device.asking(), NOBODY, "refused: {refused}");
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
    owner.on_frame(None);
    assert_eq!(device.asking(), NOBODY);
    drop((follower, owner));
}

/// Each session that sees the picture has its own notice on the screen.
#[tokio::test]
async fn each_session_has_its_own_notice_on_the_screen() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-ON-THE-SCREEN");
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
    let _input = Input::is(answer(Reach::None, "no way in"));
    let key = PipelineKey::FfmpegDc("TEST-5337-REACH");
    let device = Device::new();
    let mut first = device.connects("first");
    let mut second = device.connects("second");
    let mut third = device.connects("third");
    tokio::join!(first.listens(), second.listens());
    let owner = Pipeline::register(key, first.id);
    let follower = second.joins(key);
    tell_reach(&owner.inner, answer(Reach::None, "no way in"));
    let late = third.joins(key);
    shows(&owner);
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

/// The first viewer's pump opened its capture while the device answered `then`. It
/// answers `now` when the second one joins: what each of them hears, and how often
/// the device was asked since.
async fn who_joins_later_hears(
    then: InputReach,
    now: InputReach,
) -> (Vec<String>, Vec<String>, u32) {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5337-NOW");
    let device = Device::new();
    let (mut first, mut second) = (device.connects("first"), device.connects("second"));
    tokio::join!(first.listens(), second.listens());
    let input = Input::is(then);
    let owner = Pipeline::register(key, first.id);
    owner.opened(Some(CaptureArm::Portal));
    let first_heard = first.input_answers().await;

    input.is_now(now);
    let follower = second.joins(key);
    for _ in 0..3 {
        shows(&owner);
    }
    let (again, second_heard) = tokio::join!(first.input_answers(), second.input_answers());
    assert_eq!(again, NOTHING, "the first one's is told at its own open");
    let asked = input.was_asked();
    drop((follower, owner));
    first.hangs_up().await;
    second.hangs_up().await;
    (first_heard, second_heard, asked)
}

fn not_granted() -> InputReach {
    answer(Reach::None, "Accessibility is not granted")
}

fn granted() -> InputReach {
    answer(Reach::Full, "Accessibility is granted")
}

const WARNED: &str = "none: Accessibility is not granted";

/// Who joins hears what holds now, not what the owner was told: the person at the
/// device has granted the input since.
#[tokio::test]
async fn who_comes_after_the_input_was_granted_hears_no_warning() {
    let (first, second, _) = who_joins_later_hears(not_granted(), granted()).await;
    assert_eq!(first, [WARNED]);
    assert_eq!(second, NOTHING);
}

/// The input was lost since the owner's open.
#[tokio::test]
async fn who_comes_after_the_input_was_lost_hears_it() {
    let (first, second, _) = who_joins_later_hears(granted(), not_granted()).await;
    assert_eq!(first, NOTHING);
    assert_eq!(second, [WARNED]);
}

/// Nothing changed: the second one hears what the first one did. The device is
/// asked once for a join, whatever is shown.
#[tokio::test]
async fn who_comes_later_hears_what_still_holds() {
    let (first, second, asked) = who_joins_later_hears(not_granted(), not_granted()).await;
    assert_eq!(
        (&first[..], &second[..]),
        (&[WARNED.to_owned()][..], &first[..])
    );
    assert_eq!(asked, 1);
}

/// The input route can come and go with the capture (a portal's RemoteDesktop
/// session). While the capture is opened again, the device would answer that
/// nothing is reached. So a viewer who joins then is asked for at their first
/// picture, also where the desktop asks the person at the screen again: that wait
/// is not the word that there is no picture.
#[tokio::test]
async fn nobody_is_asked_for_while_the_capture_is_opened_again() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5337-REOPEN");
    for asks in [false, true] {
        let device = Device::new();
        let (first, mut second) = (device.connects("first"), device.connects("second"));
        second.listens().await;
        let input = Input::is(answer(Reach::Full, "the portal's session"));
        let owner = Pipeline::register(key, first.id);
        tell_reach(&owner.inner, answer(Reach::Full, "the portal's session"));
        let open = first.opens(&owner);
        if asks {
            open(DIALOG);
        }
        input.is_now(answer(Reach::None, "no input path"));
        let follower = second.joins(key);
        let heard = second.input_answers().await;
        assert_eq!(heard, NOTHING, "asks: {asks}: the capture opens");
        assert_eq!(input.was_asked(), 0, "asks: {asks}");

        input.is_now(answer(Reach::XwaylandOnly, "some windows"));
        drop(open);
        owner.on_frame(None);
        shows(&owner);
        assert_eq!(
            second.input_answers().await,
            ["xwayland_only: some windows"],
            "asks: {asks}: their first picture"
        );
        drop((follower, owner));
        second.hangs_up().await;
    }
}

/// A viewer leaves the pump between the question to the device and its answer.
/// The next pump they are on asks for itself, so the one they left tells them
/// nothing.
#[tokio::test]
async fn who_left_before_the_answer_is_not_told_by_the_pump_they_left() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5337-LEFT");
    let device = Device::new();
    let (first, mut second) = (device.connects("first"), device.connects("second"));
    second.listens().await;
    let input = Input::is(answer(Reach::None, "no input path"));
    let owner = Pipeline::register(key, first.id);
    tell_reach(&owner.inner, answer(Reach::Full, "all of it"));
    let follower = second.joins(key);
    // On this one thread the question runs only after the viewer has left.
    shows(&owner);
    drop(follower);
    assert_eq!(second.input_answers().await, NOTHING);
    assert_eq!(input.was_asked(), 1, "the question was on its way");
    drop(owner);
    second.hangs_up().await;
}

/// One person reloads the page. The device still has the old session, whose
/// viewer is gone, and the new one shares its picture until that session ends
/// and it takes the pump over. What it hears of its input is what its own open
/// finds, as with no pump to share: an answer before that could be untrue by
/// then, and the page would keep it.
#[tokio::test]
async fn a_page_loaded_again_hears_what_its_own_open_finds() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5337-RELOAD");
    let refused = || answer(Reach::None, "remote control was refused");
    let gone = tests::lone_peer().await;
    let _ = gone.close().await;
    for (found, hears) in [
        (answer(Reach::Full, "remote control is allowed"), None),
        (refused(), Some("none: remote control was refused")),
    ] {
        let case = format!("then {:?}", found.reach);
        let device = Device::new();
        let old = device.connects("one person");
        let mut new = device.connects("one person");
        new.listens().await;
        let input = Input::is(refused());
        let owner = Pipeline::register(key, old.id);
        owner.watch_owner_peer(&gone);
        let early = new.joins(key);
        owner.opened(Some(CaptureArm::Portal));
        tokio::time::sleep(Duration::from_millis(100)).await;
        shows(&owner);
        drop(early);
        let follower = new.joins(key);
        shows(&owner);
        tokio::time::sleep(MAY_COME_BACK).await;
        assert_eq!(new.input_answers().await, NOTHING, "{case}: shares");

        drop(owner);
        device.ends(old);
        drop(follower);
        input.is_now(found);
        let owner = Pipeline::register(key, new.id);
        owner.opened(Some(CaptureArm::Portal));
        let hears: Vec<&str> = hears.into_iter().collect();
        assert_eq!(new.input_answers().await, hears, "{case}: takes over");
        drop(owner);
        new.hangs_up().await;
    }
}

/// Two windows of one person, both there: the second one hears it too, once the
/// first one is known not to be an old page.
#[tokio::test]
async fn two_windows_of_one_person_both_hear_how_far_the_input_reaches() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5337-WINDOWS");
    let device = Device::new();
    let (one, mut other) = (device.connects("one person"), device.connects("one person"));
    other.listens().await;
    let _input = Input::is(answer(Reach::None, "no way in"));
    let owner = Pipeline::register(key, one.id);
    let follower = other.joins(key);
    owner.opened(Some(CaptureArm::Portal));
    let later = async {
        tokio::time::sleep(MAY_COME_BACK).await;
        other.input_answers().await
    };
    assert_eq!(while_it_shows(&owner, later).await, ["none: no way in"]);
    drop((follower, owner));
    other.hangs_up().await;
}

/// The same two windows, and the time after which the second one is asked for is
/// over while the capture is opened again. The device would answer for a desktop
/// that nobody sees, and the page would keep that. So it is asked once pictures go
/// out again.
#[tokio::test]
async fn a_second_window_is_not_asked_for_while_the_capture_is_opened_again() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5337-WINDOWS-REOPEN");
    let device = Device::new();
    let (one, mut other) = (device.connects("one person"), device.connects("one person"));
    other.listens().await;
    let input = Input::is(answer(Reach::Full, "the portal's session"));
    let owner = Pipeline::register(key, one.id);
    tell_reach(&owner.inner, answer(Reach::Full, "the portal's session"));
    let follower = other.joins(key);
    shows(&owner);
    let open = one.opens(&owner);
    open(DIALOG);
    input.is_now(answer(Reach::None, "no input path"));
    tokio::time::sleep(MAY_COME_BACK).await;
    assert_eq!(other.input_answers().await, NOTHING, "the capture opens");

    input.is_now(answer(Reach::XwaylandOnly, "some windows"));
    drop(open);
    owner.on_frame(None);
    let later = async {
        tokio::time::sleep(MAY_COME_BACK).await;
        other.input_answers().await
    };
    let heard = while_it_shows(&owner, later).await;
    assert_eq!(heard, ["xwayland_only: some windows"], "pictures go out");
    assert_eq!(input.was_asked(), 1);
    drop((follower, owner));
    other.hangs_up().await;
}

/// A capture on a stage of its own, as each DC pump has it on `capture_stage`:
/// the stage lets a lost capture go, waits its backoff and opens it again, all
/// by itself, while the pump goes on and sends its last picture again.
struct OnAStage {
    /// The pump's end of the stage, and its handle on it.
    pump: Box<dyn ScreenCapture>,
    stage: crate::capture::stage::Stage,
    lost: Arc<AtomicBool>,
    let_go: Arc<AtomicBool>,
    /// What the open that runs comes to.
    comes_to: tokio::sync::watch::Sender<Option<OpensTo>>,
}

/// What a stage's open comes to.
#[derive(Clone, Copy)]
enum OpensTo {
    ACapture,
    NoCapture,
}

/// A desktop on which nothing moves, until its session goes.
struct Still {
    lost: Arc<AtomicBool>,
    let_go: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl ScreenCapture for Still {
    async fn next_frame(&mut self) -> anyhow::Result<Option<Frame>> {
        tokio::time::sleep(Duration::from_millis(5)).await;
        anyhow::ensure!(!self.lost.load(Relaxed), "the desktop's session is gone");
        Ok(None)
    }
    fn monitor_count(&self) -> u8 {
        1
    }
    fn refresh_hz(&self) -> Option<u16> {
        None
    }
}

impl Drop for Still {
    fn drop(&mut self) {
        self.let_go.store(true, Relaxed);
    }
}

impl OnAStage {
    fn of(session: &Viewer, owner: &Pipeline) -> Self {
        let (lost, let_go) = (Arc::<AtomicBool>::default(), Arc::<AtomicBool>::default());
        let (comes_to, opens_to) = tokio::sync::watch::channel(None);
        let first = Still {
            lost: lost.clone(),
            let_go: let_go.clone(),
        };
        let (id, control_dc, opens) = (session.id, session.control_dc.clone(), owner.opens());
        let (pump, stage) = owner.on_a_stage(crate::capture::stage::start(
            Box::new(first),
            60,
            "5337",
            Box::new(move |_fps| {
                let hook =
                    crate::peer::shared_media_waiting_hook_as(id, control_dc.clone(), &opens, true);
                let mut opens_to = opens_to.clone();
                Box::pin(async move {
                    let to = match opens_to.wait_for(Option::is_some).await {
                        Ok(to) => *to,
                        Err(_) => None,
                    };
                    drop(hook);
                    let fresh: Box<dyn ScreenCapture> = match to {
                        Some(OpensTo::ACapture) => Box::new(Still {
                            lost: Arc::default(),
                            let_go: Arc::default(),
                        }),
                        Some(OpensTo::NoCapture) | None => Box::new(NoopCapture::new()),
                    };
                    fresh
                })
            }),
            Box::new(|_, _, _| {}),
        ));
        Self {
            pump,
            stage: stage.expect("a stage"),
            lost,
            let_go,
            comes_to,
        }
    }

    /// The capture is lost, and the stage has let it go. It waits its backoff
    /// (500 ms) now, and then its open runs until [`Self::opens_again`] or
    /// [`Self::finds_no_capture`].
    async fn is_lost(&self) {
        self.lost.store(true, Relaxed);
        for _ in 0..400 {
            if self.let_go.load(Relaxed) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the stage never let its lost capture go");
    }

    async fn opens_again(&self) {
        self.comes_to.send_replace(Some(OpensTo::ACapture));
        for _ in 0..400 {
            if self.stage.take_reopens() > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the stage never opened its capture again");
    }

    /// The open finds none, and the stage ends: the pump's next ask says so.
    async fn finds_no_capture(&mut self) {
        self.comes_to.send_replace(Some(OpensTo::NoCapture));
        for _ in 0..400 {
            if self.pump.next_frame().await.is_err() {
                return;
            }
        }
        panic!("the stage never ended");
    }
}

/// On a capture stage the pump goes on while the capture is opened again, and
/// sends its last picture again: every 60 ms, and as a key frame for who joins.
/// That is no first picture. The input route is gone with the old capture, so
/// the device would say that nothing is reached, and the page would keep the
/// warning. The device is asked once the capture is there again, also when the
/// loss is a moment old and the stage still waits its backoff.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picture_sent_again_while_a_stage_opens_the_capture_is_no_first_picture() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5337-STAGE");
    let device = Device::new();
    let (first, mut second) = (device.connects("first"), device.connects("second"));
    second.listens().await;
    let input = Input::is(answer(Reach::Full, "the portal's session"));
    let owner = Pipeline::register(key, first.id);
    tell_reach(&owner.inner, answer(Reach::Full, "the portal's session"));
    let capture = OnAStage::of(&first, &owner);
    shows(&owner);

    capture.is_lost().await;
    input.is_now(answer(Reach::None, "no input path"));
    let follower = second.joins(key);
    let heard = while_it_shows(&owner, second.input_answers()).await;
    assert_eq!(heard, NOTHING, "the last picture, sent again");
    assert_eq!(input.was_asked(), 0);

    input.is_now(answer(Reach::XwaylandOnly, "some windows"));
    capture.opens_again().await;
    let heard = while_it_shows(&owner, second.input_answers()).await;
    assert_eq!(heard, ["xwayland_only: some windows"], "it is there again");
    assert_eq!(input.was_asked(), 1);
    drop((capture, follower, owner));
    second.hangs_up().await;
}

/// The two windows of one person again, on a capture stage: the time after which
/// the second one is asked for is over while the capture is opened again. The
/// pump sends its last picture again, so that a picture goes out does not say
/// that the capture is there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_window_is_not_asked_for_while_a_stage_opens_the_capture() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5337-WINDOWS-STAGE");
    let device = Device::new();
    let (one, mut other) = (device.connects("one person"), device.connects("one person"));
    other.listens().await;
    let input = Input::is(answer(Reach::Full, "the portal's session"));
    let owner = Pipeline::register(key, one.id);
    tell_reach(&owner.inner, answer(Reach::Full, "the portal's session"));
    let capture = OnAStage::of(&one, &owner);
    let follower = other.joins(key);
    shows(&owner);

    capture.is_lost().await;
    input.is_now(answer(Reach::None, "no input path"));
    let later = async {
        tokio::time::sleep(MAY_COME_BACK).await;
        other.input_answers().await
    };
    let heard = while_it_shows(&owner, later).await;
    assert_eq!(heard, NOTHING, "the last picture, sent again");
    assert_eq!(input.was_asked(), 0);

    input.is_now(answer(Reach::XwaylandOnly, "some windows"));
    capture.opens_again().await;
    let later = async {
        tokio::time::sleep(MAY_COME_BACK).await;
        other.input_answers().await
    };
    let heard = while_it_shows(&owner, later).await;
    assert_eq!(heard, ["xwayland_only: some windows"], "it is there again");
    assert_eq!(input.was_asked(), 1);
    drop((capture, follower, owner));
    other.hangs_up().await;
}

/// A stage that ends with its capture still gone holds nobody back: what the
/// pump sends from then on is what there is to see.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stage_that_ended_holds_no_question_back() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5337-STAGE-ENDS");
    let device = Device::new();
    let (first, mut second) = (device.connects("first"), device.connects("second"));
    second.listens().await;
    let input = Input::is(answer(Reach::XwaylandOnly, "some windows"));
    let owner = Pipeline::register(key, first.id);
    tell_reach(&owner.inner, answer(Reach::Full, "all of it"));
    let mut capture = OnAStage::of(&first, &owner);
    capture.is_lost().await;
    capture.finds_no_capture().await;
    let follower = second.joins(key);
    let heard = while_it_shows(&owner, second.input_answers()).await;
    assert_eq!(heard, ["xwayland_only: some windows"]);
    assert_eq!(input.was_asked(), 1);
    drop((capture, follower, owner));
    second.hangs_up().await;
}

/// Each pump that puts its capture on a stage says so to its pipeline, which
/// then knows when the stage opens it again. Read from the code as compiled: a
/// pump that starts a stage beside its pipeline fails here.
#[test]
fn each_pumps_stage_is_known_to_its_pipeline() {
    let code = |src: &str| -> String {
        src.lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .flat_map(str::split_whitespace)
            .collect()
    };
    for (file, src) in [
        ("peer.rs", include_str!("../peer.rs")),
        ("peer/vp9_stage.rs", include_str!("../peer/vp9_stage.rs")),
    ] {
        let code = code(src);
        let starts = code.matches("capture::stage::start(").count();
        let known = ["", "crate::"]
            .map(|at| format!("pipeline.on_a_stage({at}capture::stage::start("))
            .iter()
            .map(|known| code.matches(known.as_str()).count())
            .sum::<usize>();
        assert_eq!((starts, known), (1, 1), "{file}");
    }
}

/// Two answers, one after the other, before the page is there: it hears the
/// newer one, and not the older one after it.
#[tokio::test]
async fn a_newer_answer_stops_the_older_one_on_its_way() {
    let _s = test_serial();
    let device = Device::new();
    let mut viewer = device.connects("first");
    session_notices::input_reaches(viewer.id, &answer(Reach::None, "no way in"));
    session_notices::input_reaches(viewer.id, &answer(Reach::XwaylandOnly, "some windows"));
    viewer.listens().await;
    assert_eq!(
        viewer.input_answers().await,
        ["xwayland_only: some windows"]
    );
    viewer.hangs_up().await;
}

/// The same, and the newer answer is that everything is reached. That is told to
/// nobody, and the older one does not go out either: the page would keep it. So it
/// was not told, and is once it holds again.
#[tokio::test]
async fn an_answer_on_its_way_is_dropped_when_everything_is_reached() {
    let _s = test_serial();
    let device = Device::new();
    let mut viewer = device.connects("first");
    let no_way_in = answer(Reach::None, "no way in");
    session_notices::input_reaches(viewer.id, &no_way_in);
    session_notices::input_reaches(viewer.id, &answer(Reach::Full, "all of it"));
    viewer.listens().await;
    assert_eq!(viewer.input_answers().await, NOTHING);
    session_notices::input_reaches(viewer.id, &no_way_in);
    assert_eq!(viewer.input_answers().await, ["none: no way in"]);
    viewer.hangs_up().await;
}

/// The page's control channel never took the answer. So it was not told, and the
/// next pump the session is on tells it.
#[tokio::test]
async fn an_answer_that_never_went_out_is_told_again() {
    let _s = test_serial();
    let device = Device::new();
    let mut viewer = device.connects_and_is_sent_for(Duration::from_millis(50), "first");
    let no_way_in = answer(Reach::None, "no way in");
    session_notices::input_reaches(viewer.id, &no_way_in);
    tokio::time::sleep(Duration::from_millis(900)).await;
    viewer.listens().await;
    assert_eq!(viewer.input_answers().await, NOTHING, "it gave up");
    session_notices::input_reaches(viewer.id, &no_way_in);
    assert_eq!(viewer.input_answers().await, ["none: no way in"]);
    viewer.hangs_up().await;
}

/// A session's media task that ends late takes nothing from the one that was
/// started after it.
#[tokio::test]
async fn an_older_media_tasks_end_leaves_the_newer_ones_notices() {
    let _s = test_serial();
    let device = Device::new();
    let older = device.connects("first");
    let _newer = SessionNotices::with_screen(older.id, &older.control_dc, |_| {});
    drop(older);
    session_notices::asking(device.only_id(), true);
    assert_eq!(device.asking(), ["first"]);
}

/// The wiring, read from the source: a session's notices reach the screen, and
/// its viewer's name is known before its media task runs.
#[test]
fn what_a_session_starts_with() {
    let bare = |src: &str| src.split_whitespace().collect::<String>();
    let notices = bare(include_str!("../session_notices.rs"));
    let start = notices.find("pubfnstart(").expect("start");
    let next = notices.find("pub(crate)fnwith_screen(").expect("after it");
    let screen = "crate::peer::tell_the_screen(session,Some(arm),&rc_sessions);";
    assert!(notices[start..next].contains(screen));
    let peer = bare(include_str!("../peer.rs"));
    let named = peer.find(
        "letpair_facts=crate::media_pair_memory::PairFacts::named(session_id,&controller_name);",
    );
    let media = peer.find("None=>tokio::spawn(media_pump(");
    assert!(media.is_some() && named.is_some() && named < media);
}

/// The dialog has been open for longer than the 10 s after which a silent owner
/// reads as dead (rc.443): the first viewer's open holds their pump, so it does
/// not beat. The person at the screen has two minutes to answer, and a second
/// viewer who comes in that time joins and waits with the first. A pump of
/// their own would take the desktop's one request over: the first viewer's open
/// ends with nothing, and the banner comes up over the dialog.
#[tokio::test]
async fn a_viewer_who_comes_late_to_the_dialog_joins_it() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5345-LATE");
    let device = Device::new();
    let (first, second) = (device.connects("first"), device.connects("second"));
    let owner = Pipeline::register(key, first.id);
    let open = first.opens(&owner);
    open(DIALOG);
    owner.force_stale();
    let follower = try_join(key, sink(second.id), 60);
    assert!(
        follower.is_some(),
        "the owner waits for a person, it is not dead"
    );
    assert_eq!(device.asking(), ["first", "second"]);
    drop((follower, open, owner));
}

/// The dialog's own deadline bounds that: a moment after it, a silent owner is
/// evicted as it always was. A joiner does not put it off.
#[tokio::test]
async fn past_the_dialogs_deadline_a_silent_owner_is_evicted_as_before() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5345-DEADLINE");
    let device = Device::new();
    let first = device.connects("first");
    let owner = Pipeline::register(key, first.id);
    owner.tell_waiting(OpenWait {
        gives_up_in: Duration::from_millis(400),
        ..DIALOG
    });
    owner.force_stale();
    let second = device.connects("second").joins(key);
    let (_, left) = owner.kept_wait().expect("the wait");
    assert!(left <= Duration::from_millis(400), "{left:?}");
    tokio::time::sleep(left + Duration::from_millis(50)).await;
    let third = device.connects("third");
    assert!(try_join(key, sink(third.id), 60).is_none(), "it is evicted");
    assert!(registry().lock().unwrap().get(&key).is_none());
    assert_eq!(second.detached().await, DetachReason::PipelineClosed);
    drop((second, owner));
}

/// The person has answered, the open is back, and the pump hangs before its next
/// picture. It waits for nobody any more: who comes then is not told to wait for
/// the person and is not `asking`, and 10 s of silence later the pump is evicted
/// as it always was. The same where a capture that ran was opened again; there
/// nobody is `asking` once the open is back, because all of them saw the desktop
/// before, and an open that was refused brings no picture to end a mark.
#[tokio::test]
async fn once_the_person_answered_a_silent_owner_is_evicted_as_before() {
    let _s = test_serial();
    let _input = Input::is(answer(Reach::Full, "uinput"));
    let key = PipelineKey::FfmpegDc("TEST-5345-ANSWERED");
    for again in [false, true] {
        let device = Device::new();
        let (first, second) = (device.connects("first"), device.connects("second"));
        let owner = Pipeline::register(key, first.id);
        if again {
            owner.opened(Some(CaptureArm::Portal));
            owner.on_frame(None);
            shows(&owner);
        }
        let follower = second.joins(key);
        let open = first.opens(&owner);
        open(DIALOG);
        owner.force_stale();
        assert_eq!(device.asking(), ["first", "second"], "again: {again}");
        drop(open);
        if again {
            assert_eq!(device.asking(), NOBODY, "they saw the desktop before");
        } else {
            owner.opened(Some(CaptureArm::Portal));
            assert_eq!(device.asking(), ["second"], "until the first picture");
        }

        let asking = device.asking();
        let mut third = device.connects("third");
        third.listens().await;
        let late = third.joins(key);
        assert_eq!(device.asking(), asking, "again: {again}: who comes now");
        assert!(!third.hears("rc:media-waiting").await, "again: {again}");
        owner.force_stale();
        let fourth = device.connects("fourth");
        let joined = try_join(key, sink(fourth.id), 60).is_some();
        assert!(!joined, "again: {again}: the owner is dead");
        third.hangs_up().await;
        drop((late, follower, owner));
    }
}

/// One person reloads the page more than 10 s into the dialog. The new session
/// takes the desktop's request over at once, as it always did. Had it waited
/// with its own old session, an answer in the next seconds would go to that one,
/// and the person would be asked again as it ends.
#[tokio::test]
async fn a_page_loaded_again_late_in_the_dialog_takes_the_wait_over() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5345-RELOAD");
    let device = Device::new();
    let (old, new) = (device.connects("one person"), device.connects("one person"));
    let owner = Pipeline::register(key, old.id);
    let open = old.opens(&owner);
    open(DIALOG);
    owner.force_stale();
    let entered = join_or_own(key, new.id, || sink(new.id), 60);
    assert!(matches!(entered, Entered::Owner(_)));
    drop((entered, open, owner));
}

/// Any other wait, and no word at all, leave a silent owner to its eviction.
/// So does a dialog whose owner's viewer is gone.
#[tokio::test]
async fn only_an_open_dialog_with_its_viewer_there_holds_off_the_eviction() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5345-ONLY");
    let device = Device::new();
    let gone = tests::lone_peer().await;
    for how in ["nothing told", "a locked screen", "its viewer is gone"] {
        let first = device.connects("first");
        let owner = Pipeline::register(key, first.id);
        match how {
            "a locked screen" => owner.tell_waiting(OpenWait {
                why: WaitFor::Unlock,
                ..DIALOG
            }),
            "its viewer is gone" => {
                owner.watch_owner_peer(&gone);
                let _ = gone.close().await;
                owner.tell_waiting(DIALOG);
            }
            _ => {}
        }
        owner.force_stale();
        let second = device.connects("second");
        assert!(try_join(key, sink(second.id), 60).is_none(), "{how}");
    }
}

/// #5632 — on Windows an open waits for a dark display, for longer than the 10 s
/// after which a silent owner reads as dead. It holds the pump, a session's first
/// one and one after a lost capture. A second viewer who comes in that time joins,
/// hears what the first one hears, and waits with them: a pump of their own would
/// wait for the same display. Nobody is `asking`, for nobody is asked.
///
/// The open comes back with no capture: both hear why, at once.
///
/// Red: a dialog alone held off the eviction, as before this cell.
#[tokio::test]
async fn a_viewer_who_comes_while_an_open_waits_in_the_dark_joins_it() {
    let _s = test_serial();
    let _input = Input::is(answer(Reach::Full, "uinput"));
    let key = PipelineKey::FfmpegDc("TEST-5632-LATE");
    for again in [false, true] {
        let device = Device::new();
        let (mut first, mut second) = (device.connects("first"), device.connects("second"));
        first.listens().await;
        second.listens().await;
        let owner = Pipeline::register(key, first.id);
        if again {
            owner.opened(None);
            owner.on_frame(None);
            shows(&owner);
        }
        let open = first.opens(&owner);
        open(DARK);
        assert!(first.hears("rc:media-waiting").await, "again: {again}");
        owner.force_stale();
        let joined = try_join(
            key,
            FollowerSink {
                control_dc: second.control_dc.clone(),
                ..sink(second.id)
            },
            60,
        );
        assert!(
            joined.is_some(),
            "again: {again}: its open waits, no corpse"
        );
        assert!(second.hears("rc:media-waiting").await, "again: {again}");
        assert_eq!(device.asking(), NOBODY);

        // As the pump does it, after its open.
        drop(open);
        let refused = crate::capture::CaptureUnavailable::new(
            crate::capture::CaptureUnavailableCode::BackendError,
            "the display is on and refuses",
        );
        let own = first.control_dc.clone();
        crate::peer::spawn_capture_unavailable_notice(first.id, own, refused.clone());
        owner.tell_unavailable(&refused);
        for viewer in [&mut first, &mut second] {
            assert!(viewer.hears("rc:media-unavailable").await, "again: {again}");
            viewer.hangs_up().await;
        }
        drop((joined, owner));
    }
}

/// #5632 — a dark display holds off the eviction for as long as the owner's own
/// open waits for it, and no longer. A pump that hangs is a corpse after 10 s:
/// under what its own capture waits for, whose pump beats; while its capture stage
/// opens, for that is another thread; once the open is back, counted from there;
/// past the open's own deadline; and with its viewer gone. So with an open that
/// waits for anything else.
///
/// Red: every wait for the display taken for an open's, or the open's wait left
/// standing after it.
#[tokio::test]
async fn a_pump_that_hangs_over_a_dark_display_is_a_corpse_as_before() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5632-HANGS");
    let device = Device::new();
    let gone = tests::lone_peer().await;
    for how in [
        "its own capture waits",
        "its stage's open waits",
        "the open is back",
        "past the deadline",
        "its viewer is gone",
        "an unlock is waited for",
    ] {
        let first = device.connects("first");
        let owner = Pipeline::register(key, first.id);
        let open = first.opens(&owner);
        match how {
            "its own capture waits" => owner.tell_waiting(DARK),
            "its stage's open waits" => {
                owner.inner.lock().unwrap().stage_reopens = Some(Default::default());
                open(DARK);
            }
            "past the deadline" => {
                open(OpenWait {
                    gives_up_in: Duration::from_millis(50),
                    ..DARK
                });
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            "an unlock is waited for" => open(OpenWait {
                why: WaitFor::Unlock,
                ..DARK
            }),
            _ => open(DARK),
        }
        let mut open = Some(open);
        if how == "the open is back" {
            owner.force_stale();
            open = None;
            let (_, left) = owner.kept_wait().expect("until the next frame");
            assert_eq!(left, Duration::ZERO, "nobody is told to wait");
            let second = device.connects("second");
            assert!(
                try_join(key, sink(second.id), 60).is_some(),
                "the open's return is a beat"
            );
        }
        if how == "its viewer is gone" {
            owner.watch_owner_peer(&gone);
            let _ = gone.close().await;
        }
        owner.force_stale();
        let third = device.connects("third");
        assert!(try_join(key, sink(third.id), 60).is_none(), "{how}");
        drop((open, owner));
    }
}

/// An owner that is gone while the dialog is open holds nobody until the
/// deadline: its pipeline goes with its pump's task, whether its session ended
/// or the pump panicked, and the next viewer owns one at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_that_is_gone_during_the_dialog_holds_nobody() {
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5345-GONE");
    let device = Device::new();
    for panics in [false, true] {
        let first = device.connects("first");
        let owner = Pipeline::register(key, first.id);
        owner.tell_waiting(DIALOG);
        owner.force_stale();
        let pump = tokio::spawn(async move {
            let _pipeline = owner;
            if panics {
                panic!("the pump fails");
            }
            std::future::pending::<()>().await
        });
        if !panics {
            pump.abort();
        }
        assert!(pump.await.is_err());
        let second = device.connects("second").id;
        assert!(
            matches!(
                join_or_own(key, second, || sink(second), 60),
                Entered::Owner(_)
            ),
            "panics: {panics}"
        );
    }
}

/// The person answers while both viewers wait, the second of them since after
/// the 10 s. There is one request and one open.
/// - Yes: the open's one capture is the picture of both.
/// - No: both are told so at once, and so is a viewer who comes right then.
///   Nobody is let go into an open of their own, which would ask the person
///   again.
///
/// The desktop's request is the real one here (`capture::portal::pending`); only
/// the dialog behind it is stood in for. Its deadline is the request's own: who
/// is told of it later is told the time it has left.
#[cfg(all(target_os = "linux", feature = "portal-capture"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn the_persons_answer_reaches_both_viewers_from_one_open() {
    use crate::capture::portal::pending::Broker;
    let _s = test_serial();
    let key = PipelineKey::FfmpegDc("TEST-5345-ANSWER");
    const GIVES_UP: Duration = Duration::from_secs(20);
    for yes in [true, false] {
        let device = Device::new();
        let (first, mut second) = (device.connects("first"), device.connects("second"));
        second.listens().await;
        let owner = Pipeline::register(key, first.id);
        let broker: Arc<Broker<&'static str>> = Arc::new(Broker::new());
        let asked = Arc::new(AtomicU8::new(0));
        let (answer, answers) = std::sync::mpsc::channel::<Result<&'static str, String>>();
        let answers = Arc::new(Mutex::new(answers));
        let waits = Arc::new(tokio::sync::Notify::new());
        // As a pump opens: the hook goes with the open, and tells the time that
        // the request has left (`pending::open_with`).
        let open = tokio::task::spawn_blocking({
            let (hook, waits) = (first.opens(&owner), waits.clone());
            let (broker, asked) = (broker.clone(), asked.clone());
            move || {
                let start = move || {
                    asked.fetch_add(1, Relaxed);
                    answers.lock().unwrap().recv().expect("an answer")
                };
                let got = broker.open(GIVES_UP, Duration::from_millis(50), start, |started| {
                    hook(OpenWait {
                        gives_up_in: (started + GIVES_UP)
                            .saturating_duration_since(std::time::Instant::now()),
                        ..DIALOG
                    });
                    waits.notify_one();
                });
                drop(hook);
                got
            }
        });
        waits.notified().await;
        owner.force_stale();
        let follower = second.joins(key);
        assert_eq!(device.asking(), ["first", "second"], "{yes}");

        let said = if yes {
            Ok("the screen")
        } else {
            Err("refused".to_owned())
        };
        answer.send(said).expect("the dialog is open");
        let got = open.await.expect("the open");
        if yes {
            assert_eq!(got, Ok("the screen"));
            owner.opened(Some(CaptureArm::Portal));
            owner.on_frame(None);
            owner.fan_out(&bytes::Bytes::from_static(b"key"), true, 0, 0);
            let inner = owner.inner.lock().unwrap();
            assert!(
                inner.followers[0].synced,
                "the second viewer's first picture"
            );
        } else {
            owner.tell_unavailable(&crate::capture::CaptureUnavailable::new(
                crate::capture::CaptureUnavailableCode::BackendError,
                got.expect_err("refused").to_string(),
            ));
            owner.opened(None);
            assert!(second.hears("rc:media-unavailable").await);
        }
        assert_eq!(device.asking(), NOBODY, "{yes}");
        // Its loop has not come round yet: it is not taken for dead.
        let mut third = device.connects("third");
        third.listens().await;
        let late = third.joins(key);
        assert_eq!(third.hears("rc:media-unavailable").await, !yes);
        let stays = tokio::time::timeout(Duration::from_millis(700), follower.detached()).await;
        assert!(
            stays.is_err(),
            "{yes}: the second viewer was let go: {stays:?}"
        );
        assert_eq!(asked.load(Relaxed), 1, "{yes}: the person is asked once");
        drop((late, follower, owner));
        second.hangs_up().await;
        third.hangs_up().await;
    }
}

// ─── #5345, the first viewer: from the listing to the first picture ─────────

/// One viewer, and a desktop that asks the person at the screen first. From the
/// moment the session is on the list, through the 2 s in which the open does not
/// tell yet that it waits, and through the dialog, the banner stays away. It is
/// there with the answer, whatever that is: with the picture, and also where the
/// person refused or nobody came, for the session goes on.
#[tokio::test]
async fn the_banner_stays_away_from_the_first_viewers_start_to_the_answer() {
    let _s = test_serial();
    let _desktop = the_desktop_here_asks_first(true);
    for arm in [Some(CaptureArm::Portal), Some(CaptureArm::X11), None] {
        let device = Device::new();
        let viewer = device.connects("first");
        assert!(!device.wants_banner(), "{arm:?}: on the list, nothing more");
        let owner = Pipeline::register(PipelineKey::FfmpegDc("TEST-5345-FIRST"), viewer.id);
        let open = viewer.opens(&owner);
        assert!(!device.wants_banner(), "{arm:?}: its capture opens");
        assert_eq!(device.asking(), NOBODY, "{arm:?}: nobody told of a dialog");
        open(DIALOG);
        assert_eq!(device.asking(), ["first"]);
        assert!(!device.wants_banner(), "{arm:?}: the dialog is up");
        drop(open);
        owner.opened(arm);
        assert!(device.wants_banner(), "{arm:?}: answered");
        drop(owner);
        device.ends(viewer);
    }
}

/// Nothing asks first: a stored permission, or any desktop but the portal's. The
/// banner is there from the session's start, as it always was.
#[tokio::test]
async fn the_banner_is_there_from_the_start_where_nothing_asks_first() {
    let _s = test_serial();
    let _desktop = the_desktop_here_asks_first(false);
    let device = Device::new();
    let viewer = device.connects("first");
    assert!(device.wants_banner());
    let owner = Pipeline::register(PipelineKey::FfmpegDc("TEST-5345-STORED"), viewer.id);
    let open = viewer.opens(&owner);
    assert!(device.wants_banner(), "its capture opens");
    drop(open);
    owner.opened(Some(CaptureArm::Portal));
    assert!(device.wants_banner());
}

/// The second viewer has another profile, so a pump and an open of their own,
/// which waits for the same dialog. Until it tells so, 2 s later, their row is no
/// reason for the banner either.
#[tokio::test]
async fn a_second_viewer_on_a_pump_of_their_own_brings_no_banner_up_either() {
    let _s = test_serial();
    let _desktop = the_desktop_here_asks_first(true);
    let device = Device::new();
    let first = device.connects("first");
    let owner = Pipeline::register(PipelineKey::FfmpegDc("TEST-5345-OWN-A"), first.id);
    let open = first.opens(&owner);
    open(DIALOG);
    let second = device.connects("second");
    let own = Pipeline::register(PipelineKey::FfmpegDc("TEST-5345-OWN-B"), second.id);
    let its_open = second.opens(&own);
    assert_eq!(device.asking(), ["first"], "its open told nothing yet");
    assert!(!device.wants_banner());
    its_open(DIALOG);
    assert!(!device.wants_banner());
    // The answer goes to the newest open; the older one ends without a capture.
    drop(its_open);
    own.opened(Some(CaptureArm::Portal));
    assert!(device.wants_banner(), "the second one sees the screen");
    drop((open, owner));
}

/// A viewer joins a pump while its capture opens, and nothing asks yet: nothing
/// was given to either. With the open's end both have it.
#[tokio::test]
async fn who_joins_a_pump_that_opens_was_given_nothing_until_it_is_open() {
    let _s = test_serial();
    let _desktop = the_desktop_here_asks_first(true);
    let key = PipelineKey::FfmpegDc("TEST-5345-OPENS");
    let device = Device::new();
    let first = device.connects("first");
    let owner = Pipeline::register(key, first.id);
    let open = first.opens(&owner);
    let second = device.connects("second");
    let follower = second.joins(key);
    assert!(!device.wants_banner());
    drop(open);
    owner.opened(Some(CaptureArm::Portal));
    let rows = device.sessions.list();
    assert!(rows.iter().all(|row| !row.nothing_yet), "{rows:?}");
    assert!(device.wants_banner());
    drop((follower, owner));
}

/// Both viewers leave while the dialog is up: their peers take the counters along.
/// The open returns after that, and nothing is noted for them: they were given
/// nothing, and no counters stay behind. Who joined and stayed has the picture,
/// also where the open returned before their session was on the list.
#[tokio::test]
async fn who_left_during_the_dialog_was_given_nothing() {
    let _s = test_serial();
    let _desktop = the_desktop_here_asks_first(true);
    let key = PipelineKey::FfmpegDc("TEST-5345-LEFT");
    let device = Device::new();
    let first = device.connects("first");
    let owner = Pipeline::register(key, first.id);
    let open = first.opens(&owner);
    let second = device.connects("second");
    let left = second.joins(key);
    let id = ObjectId::new();
    let stays = device.starts(id, Duration::from_secs(30), "stays");
    let follower = stays.joins(key);
    open(DIALOG);
    for gone in [first.id, second.id] {
        crate::session_telemetry::forget(gone);
    }
    drop(open);
    owner.opened(Some(CaptureArm::Portal));
    for gone in [first.id, second.id] {
        assert!(crate::session_telemetry::peek(gone).is_none());
        device.sessions.remove(&gone);
    }
    device.lists(id, "stays");
    let rows = device.sessions.list();
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].nothing_yet, "who stayed was given the picture");
    drop((left, follower, owner));
}

/// A viewer who joins a pump that runs has its picture from then on, and that is
/// before their session is on the list. Their row brings the banner up by itself,
/// also when the first viewer is gone. A capture that is opened again, with the
/// dialog once more, takes nothing back: they saw the desktop.
#[tokio::test]
async fn who_joins_a_pump_that_runs_is_viewing_from_the_listing_on() {
    let _s = test_serial();
    let _desktop = the_desktop_here_asks_first(true);
    let key = PipelineKey::FfmpegDc("TEST-5345-RUNS");
    let device = Device::new();
    let first = device.connects("first");
    let owner = Pipeline::register(key, first.id);
    drop(first.opens(&owner));
    owner.opened(Some(CaptureArm::Portal));
    shows(&owner);

    let id = ObjectId::new();
    let second = device.starts(id, Duration::from_secs(30), "second");
    let follower = second.joins(key);
    device.lists(id, "second");
    device.sessions.remove(&first.id);
    assert_eq!(device.sessions.list().len(), 1);
    assert!(device.wants_banner(), "the joiner alone");

    let again = first.opens(&owner);
    assert!(device.wants_banner(), "opened again");
    again(DIALOG);
    assert_eq!(device.asking(), ["second"], "as before: the dialog is up");
    assert!(device.sessions.list().iter().all(|row| !row.nothing_yet));
    drop(again);
    assert!(device.wants_banner(), "answered");
    drop((follower, owner));
}
