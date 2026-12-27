// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5345 — what the person at the screen reads of a session that shares another
//! session's picture. Here the device's own list of its live sessions is read:
//! the companion's "Being viewed" banner comes up as soon as one row of it is
//! not `asking` (`wants_banner` in `agents/roomler-desktop/src/main.rs`).

use super::tests::sink;
use super::*;
use crate::capture::{OnOpenWait, OpenWait, WaitFor};
use crate::rc_sessions::{KillOrder, RcSessionRegistry};
use bson::oid::ObjectId;

/// The desktop's own dialog: it asks the person at the screen whether it may be
/// shared, and gives up after two minutes.
const DIALOG: OpenWait = OpenWait {
    gives_up_in: Duration::from_secs(120),
    why: WaitFor::Dialog { control: false },
};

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
        Viewer { id }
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
}

impl Viewer {
    fn joins(&self, key: PipelineKey) -> FollowerGuard {
        try_join(key, sink(self.id), 60).expect("the pipeline takes joiners")
    }

    /// The wait hook of this session's own open, as its pump builds it. The open
    /// drops it as it returns.
    fn opens(&self, pipeline: &Pipeline) -> OnOpenWait {
        crate::peer::shared_media_waiting_hook_as(self.id, sink(self.id).control_dc, pipeline, true)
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
    assert_eq!(device.asking(), Vec::<String>::new(), "the first picture");
    assert!(device.wants_banner());
    drop((follower, owner));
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
    assert_eq!(device.asking(), Vec::<String>::new(), "the first picture");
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
    assert_eq!(device.asking(), Vec::<String>::new());
}
