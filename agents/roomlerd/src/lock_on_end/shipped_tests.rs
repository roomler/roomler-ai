// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4853 — the lock at a session's end through the hooks the daemon itself
//! calls, on its one process-wide [`keeper`]: a drop waits, a return cancels,
//! and every way out of the wait takes the lock. Each cell runs in a process
//! of its own, since a stop stays for the rest of the process and the count of
//! locks is the process's. The lock call is the cells' stand-in: it counts,
//! and locks nothing.

use std::sync::atomic::AtomicUsize;
use std::time::Instant;

use super::*;
use crate::indicator::ViewerIndicator;
use crate::session_table::{RealEnd, real_end_hook};

static LOCKS: AtomicUsize = AtomicUsize::new(0);

/// The stand-in lock call. It takes a moment, as the real one may, so that a
/// caller that does not wait for it is seen.
pub(super) fn lock_call() {
    std::thread::sleep(Duration::from_millis(60));
    LOCKS.fetch_add(1, Ordering::SeqCst);
}

fn locks() -> usize {
    LOCKS.load(Ordering::SeqCst)
}

const CHILD: &str = "LOCK_ON_END_SHIPPED_CHILD";

/// Run the cell `name` once more, in a process of its own. `true` in that
/// process: there the cell goes on.
fn in_a_process_of_its_own(name: &str) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let cell = format!("lock_on_end::shipped_tests::{name}");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([cell.as_str(), "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        // The device's own switch decides, not the environment's.
        .env_remove("ROOMLERD_LOCK_ON_END_GRACE")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && said.contains("1 passed"),
        "{said}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    false
}

/// When a cell's session was lost: a moment to come, so that the 20 s run
/// longer than the cell, on a machine however slow.
fn lost() -> Instant {
    Instant::now() + Duration::from_secs(600)
}

/// `leaves` returned with the lock taken, the `n`th one, or after its whole
/// `bound`, as on a machine too loaded for even the stand-in call.
#[track_caller]
fn waits_for_the_lock(n: usize, bound: Duration, what: &str, leaves: impl FnOnce()) {
    let began = Instant::now();
    leaves();
    let took = began.elapsed();
    assert!(
        locks() == n || took >= bound,
        "{what}: gone after {took:?} with no lock"
    );
    comes_to(n, what);
}

#[track_caller]
fn comes_to(n: usize, what: &str) {
    let until = Instant::now() + Duration::from_secs(20);
    while locks() != n {
        assert!(Instant::now() < until, "{what}: {} locks, not {n}", locks());
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn somebody() -> Controller {
    Controller {
        org: None,
        user: ObjectId::new(),
    }
}

/// `who`'s session goes live, its peer not connected yet.
async fn begins(ind: &ViewerIndicator, who: &Controller) -> ObjectId {
    let s = ObjectId::new();
    read_start(s, Some(LockOnEnd::Always), Some(who.clone())).await;
    ind.show_session_full(s, "A".into(), "VIEW".into(), String::new());
    s
}

/// `who`'s session goes live, its peer connected.
async fn live(ind: &ViewerIndicator, who: &Controller) -> ObjectId {
    let s = begins(ind, who).await;
    session_connected(s);
    s
}

/// `who`'s session is dropped, and its lock waits with `before` locks taken.
async fn is_dropped(ind: &ViewerIndicator, who: &Controller, before: usize) {
    let s = live(ind, who).await;
    ind.hide_session(s.to_hex(), End::Dropped(lost()));
    waits(before).await;
}

async fn waits(before: usize) {
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(locks(), before, "locked at a drop");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_shipped_hooks_wait_after_a_drop_and_lose_no_lock() {
    if !in_a_process_of_its_own("the_shipped_hooks_wait_after_a_drop_and_lose_no_lock") {
        return;
    }
    let ind = ViewerIndicator::disabled();
    let (a, b) = (somebody(), somebody());

    is_dropped(&ind, &a, 0).await;
    let s = live(&ind, &a).await;
    ind.hide_session(s.to_hex(), End::AtOnce);
    comes_to(1, "back, and then a Disconnect");

    // Another controller: locked before `read_start` returns, so before their
    // answer leaves.
    is_dropped(&ind, &a, 1).await;
    let began = Instant::now();
    let s = begins(&ind, &b).await;
    assert!(
        locks() == 2 || began.elapsed() >= LOCK_FIRST_BOUND,
        "another controller's start came before the lock"
    );
    comes_to(2, "another controller's start");
    ind.hide_session(s.to_hex(), End::AtOnce);
    comes_to(3, "the other controller's own end");

    // The drop came between their reading and their start.
    let first = live(&ind, &a).await;
    let s = ObjectId::new();
    read_start(s, Some(LockOnEnd::Always), Some(b.clone())).await;
    ind.hide_session(first.to_hex(), End::Dropped(lost()));
    waits(3).await;
    ind.show_session_full(s, "B".into(), "VIEW".into(), String::new());
    comes_to(4, "another controller past their reading");
    ind.hide_session(s.to_hex(), End::AtOnce);
    comes_to(5, "and their own end");

    // A session that was being set up when the last live one was dropped, and
    // whose answer never left, takes no owed lock with it.
    let first = live(&ind, &a).await;
    let s = begins(&ind, &b).await;
    ind.hide_session(first.to_hex(), End::Dropped(lost()));
    waits(5).await;
    session_aborted(s);
    comes_to(6, "an answer that never left");

    // The session table's own hook, and a hard exit.
    let hook = real_end_hook(ind.clone());
    let s = live(&ind, &a).await;
    hook(s, RealEnd::Dropped(lost()));
    waits(6).await;
    waits_for_the_lock(7, LEAVE_BOUND, "a hard exit", || before_exit("test"));
    for end in [RealEnd::Ended, RealEnd::HostEnded] {
        let before = locks();
        let s = live(&ind, &a).await;
        hook(s, end);
        comes_to(before + 1, "an end of the table's own");
    }

    is_dropped(&ind, &a, 9).await;
    let bound = Duration::from_secs(20);
    waits_for_the_lock(10, bound, "a sleep", || {
        asleep(true).wait(bound);
    });
    drop(asleep(false));

    is_dropped(&ind, &a, 10).await;
    adopt_grace(Some(false));
    comes_to(11, "the switch turned off");
    adopt_grace(Some(true));

    // Under `auto`, a start read inside the wait that goes live after it: the
    // screen it found is the one the wait left open, so its end locks, though
    // what it found alone restores nothing (put in here: this machine's own
    // reading may say anything).
    is_dropped(&ind, &a, 11).await;
    let s = ObjectId::new();
    read_start(s, Some(LockOnEnd::Auto), Some(a.clone())).await;
    before_exit("test");
    comes_to(12, "the wait ended before that session went live");
    let mut start = take_start(&s).unwrap();
    assert_eq!((start.policy, start.in_grace), (LockOnEnd::Auto, true));
    start.found = Found::default();
    stash(s, start);
    ind.show_session_full(s, "A".into(), "VIEW".into(), String::new());
    ind.hide_session(s.to_hex(), End::AtOnce);
    comes_to(13, "a start read inside the wait");

    // A stop comes last: no drop waits after it.
    is_dropped(&ind, &a, 13).await;
    waits_for_the_lock(14, LEAVE_BOUND, "a stop", crate::note_stopping);
    let s = live(&ind, &a).await;
    ind.hide_session(s.to_hex(), End::Dropped(lost()));
    comes_to(15, "a drop after the stop");
}

/// #5512 — the log says who is at the screen while a session is open, through
/// the hooks the daemon calls. One whose viewer has not connected is none; the
/// second of two is not told again; and the first one's end leaves the changes
/// to the other.
#[tokio::test(flavor = "multi_thread")]
async fn two_sessions_are_told_who_is_there_as_one() {
    use crate::presence::cells::{Seat, log_of};
    if !in_a_process_of_its_own("two_sessions_are_told_who_is_there_as_one") {
        return;
    }
    let ind = ViewerIndicator::disabled();
    let (a, b) = (somebody(), somebody());
    let mut seat = Seat::with_a_person();
    seat.in_session = in_session;
    // Somebody touches it, and nobody does for ten minutes.
    let came_and_went = |seat: &mut Seat| {
        log_of(|| {
            seat.person();
            seat.passes(600_000);
        })
        .len()
    };
    let within_a_second = |seat: &mut Seat| log_of(|| seat.passes(1_000)).len();

    assert_eq!(came_and_went(&mut seat), 0, "no session");
    let first = begins(&ind, &a).await;
    assert_eq!(came_and_went(&mut seat), 0, "nobody has connected");
    session_connected(first);
    assert_eq!(within_a_second(&mut seat), 1, "the first one's start");
    assert_eq!(came_and_went(&mut seat), 2, "one session");
    let second = live(&ind, &b).await;
    assert_eq!(within_a_second(&mut seat), 0, "the second one's start");
    assert_eq!(came_and_went(&mut seat), 2, "two sessions");
    ind.hide_session(first.to_hex(), End::AtOnce);
    assert_eq!(within_a_second(&mut seat), 0, "the first one's end");
    assert_eq!(came_and_went(&mut seat), 2, "the second one goes on");
    ind.hide_session(second.to_hex(), End::AtOnce);
    assert_eq!(came_and_went(&mut seat), 0, "both have ended");
    live(&ind, &a).await;
    assert_eq!(within_a_second(&mut seat), 1, "the next one's start");
}

/// #5512 — and the daemon's own sampler asks for them.
#[cfg(any(
    target_os = "windows",
    all(target_os = "linux", feature = "enigo-input"),
    all(target_os = "macos", feature = "enigo-input")
))]
#[tokio::test(flavor = "multi_thread")]
async fn the_sampler_says_who_is_there_only_in_a_session() {
    use crate::presence::cells::{log_of, the_sampler_reads};
    if !in_a_process_of_its_own("the_sampler_says_who_is_there_only_in_a_session") {
        return;
    }
    let ind = ViewerIndicator::disabled();
    let a = somebody();
    let lines = || log_of(the_sampler_reads).len();

    assert_eq!(lines(), 0, "no session");
    let s = begins(&ind, &a).await;
    assert_eq!(lines(), 0, "nobody has connected");
    session_connected(s);
    assert_eq!(lines(), 1, "its start");
    assert_eq!(lines(), 0, "nothing has changed");
    ind.hide_session(s.to_hex(), End::AtOnce);
    assert_eq!(lines(), 0, "it has ended");
    live(&ind, &a).await;
    assert_eq!(lines(), 1, "the next one's start");
}

/// The peer's own state handler says who is back: a peer that only gathers and
/// tries cancels nothing, and the one that connects ends the wait. #5512 — nor
/// is a session open before it.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_peer_that_connects_ends_the_wait() {
    use tunnel_core::transport::webrtc_dc::Gather;
    use webrtc::api::{APIBuilder, media_engine::MediaEngine};
    use webrtc::peer_connection::configuration::RTCConfiguration;
    use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
    if !in_a_process_of_its_own("only_a_peer_that_connects_ends_the_wait") {
        return;
    }
    let ind = ViewerIndicator::disabled();
    let a = somebody();
    is_dropped(&ind, &a, 0).await;
    let s = begins(&ind, &a).await;

    let mut engine = MediaEngine::default();
    engine.register_default_codecs().unwrap();
    let viewer = APIBuilder::new()
        .with_media_engine(engine)
        .with_setting_engine(crate::test_net::setting_engine())
        .build()
        .new_peer_connection(RTCConfiguration::default())
        .await
        .unwrap();
    viewer.create_data_channel("control", None).await.unwrap();
    let offer = viewer.create_offer(None).await.unwrap();
    let mut gathered = viewer.gathering_complete_promise().await;
    viewer.set_local_description(offer).await.unwrap();
    let _ = gathered.recv().await;
    let offer = viewer.local_description().await.unwrap().sdp;
    let (tx, _rx) = tokio::sync::mpsc::channel(256);
    let device = crate::peer::AgentPeer::new(
        s,
        &[],
        tx,
        crate::encode::EncoderPreference::Software,
        "h264".into(),
        "h264".into(),
        None,
        None,
        false,
        false,
        roomler_ai_remote_control::permissions::Permissions::VIEW,
        "a cell".into(),
        None,
        crate::rc_overlay::RcOverlay::default(),
        crate::rc_sessions::RcSessionRegistry::new(),
        tokio::sync::mpsc::channel(1).0,
        crate::media_paths::MediaPaths::default(),
        None,
        Gather::LoopbackOnly,
    )
    .await
    .unwrap();
    let answer = device.handle_offer(offer).await.unwrap();
    // The device's peer tries, and the viewer has not heard its answer.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let before = keeper().meets(Some(&a));
    let open_before = in_session();
    viewer
        .set_remote_description(RTCSessionDescription::answer(answer).unwrap())
        .await
        .unwrap();
    let until = Instant::now() + Duration::from_secs(60);
    while keeper().meets(Some(&a)) != Meets::None && Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let after = keeper().meets(Some(&a));
    let open_after = in_session();
    let _ = viewer.close().await;
    device.close().await;
    assert_eq!(before, Meets::Own, "a peer that is not connected ended it");
    assert_eq!(after, Meets::None, "the peer that connected did not end it");
    assert_eq!(
        (open_before, open_after),
        (false, true),
        "a session is open"
    );
    assert_eq!(locks(), 0);
}
