// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3316 — a session's input on two channels: keys and buttons on a reliable,
//! ordered one, motion on the one that loses and reorders. Through the
//! arbiter's queue and its worker's own code, with a stand-in injector.

use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::peer_connection::RTCPeerConnection;

use super::*;
use crate::input::{WheelMode, door};

const SHIFT: u32 = 0xe1;
const LETTER: u32 = 0x04;

fn joins(arbiter: &Arbiter, can_input: bool) -> ObjectId {
    let session = ObjectId::new();
    let stash = || Arc::new(tokio::sync::Mutex::new(None));
    arbiter.session_open(session, "viewer".into(), can_input, None, stash(), stash());
    session
}

fn key(code: u32, down: bool) -> InputMsg {
    InputMsg::Key {
        code,
        down,
        mods: 0,
    }
}

fn free() -> tokio::sync::watch::Sender<Observed> {
    tokio::sync::watch::Sender::new(Observed::user_desktop(
        crate::lock_state::LockState::Unlocked,
    ))
}

/// The two channels of one session, as `peer.rs` attaches them.
struct Two {
    keys: SessionInput,
    motion: SessionInput,
}

fn two(worker: &WorkerHere, arbiter: &Arbiter, session: ObjectId) -> Two {
    let lock = free();
    Two {
        keys: worker.channel(arbiter, session, &lock, true),
        motion: worker.channel(arbiter, session, &lock, false),
    }
}

/// `text` as a channel's message handler takes it.
fn hears(channel: &SessionInput, text: &str, now: Instant) {
    channel.takes_at(serde_json::from_str::<Frame>(text).expect(text), now);
}

/// How long after a test's start.
fn ms(at: u64) -> Duration {
    Duration::from_millis(at)
}

/// A move to `x`, behind press or release number `edge`.
fn moves(channel: &SessionInput, x: f32, edge: u64, now: Instant) {
    let text = format!(r#"{{"t":"mouse_move","x":{x},"y":0,"mon":0,"edge":{edge}}}"#);
    hears(channel, &text, now);
}

/// Press or release number `edge`, at `x`.
fn clicks(channel: &SessionInput, down: bool, x: f32, edge: u64, now: Instant) {
    let text = format!(
        r#"{{"t":"mouse_button","btn":"left","down":{down},"x":{x},"y":0,"mon":0,"edge":{edge}}}"#
    );
    hears(channel, &text, now);
}

fn place(x: f32) -> InputMsg {
    InputMsg::MouseMove { x, y: 0.0, mon: 0 }
}

fn click(down: bool, x: f32) -> InputMsg {
    InputMsg::MouseButton {
        btn: Button::Left,
        down,
        x,
        y: 0.0,
        mon: 0,
    }
}

fn rel(dx: i32, dy: i32) -> InputMsg {
    InputMsg::MouseRel { dx, dy }
}

const PRESS: InputMsg = InputMsg::MousePress { btn: Button::Left };
const RELEASE: InputMsg = InputMsg::MouseRelease { btn: Button::Left };

/// A fixed order of pseudo-random numbers a seed gives (xorshift).
struct Dice(u64);
impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// What the viewer sent: a drag, a click, a drag. Motion `id` is one bit of
/// `dx`, or a place along `x`, so what reached the host names it: four behind
/// each edge. A relative edge names the four before it.
fn drags(relative: bool) -> (Vec<String>, Vec<(String, u64)>) {
    let (mut keys, mut motion) = (Vec::new(), Vec::new());
    for edge in 0..6u64 {
        let ids = 4 * edge..4 * edge + 4;
        for id in ids.clone() {
            let (n, dx) = (id + 1, 1 << id);
            let text = if relative {
                format!(r#"{{"t":"mouse_rel","dx":{dx},"dy":0,"edge":{edge},"n":{n}}}"#)
            } else {
                format!(r#"{{"t":"mouse_move","x":{id},"y":0,"mon":0,"edge":{edge}}}"#)
            };
            motion.push((text, id));
        }
        let (down, number) = (edge % 2 == 0, edge + 1);
        keys.push(if relative {
            let t = if down { "mouse_press" } else { "mouse_release" };
            let counts: Vec<_> = ids.map(|id| (id + 1, 1 << id, 0)).collect();
            let counts = serde_json::to_string::<Vec<(u64, i32, i32)>>(&counts).unwrap();
            format!(r#"{{"t":"{t}","btn":"left","edge":{number},"counts":{counts}}}"#)
        } else {
            let x = ids.end;
            format!(
                r#"{{"t":"mouse_button","btn":"left","down":{down},"x":{x},"y":0,"mon":0,"edge":{number}}}"#
            )
        });
    }
    (keys, motion)
}

/// A click keeps its position: whatever the lossy channel loses, delays and
/// reorders, and however late the reliable one is, no motion the viewer sent
/// before a press or a release acts after it, and none sent after it acts
/// before it. Every edge reaches the host, once and in order. Of positions the
/// last that came in time between two edges reaches it. Of counts all do, lost
/// or not, each once and ahead of the edge that names them.
#[test]
fn motion_and_a_buttons_edge_never_swap_places() {
    for relative in [false, true] {
        let mut waited = 0;
        for seed in 1..=300u64 {
            let mut dice = Dice(seed * 0x9e37_79b9);
            let (arbiter, mut worker) = WorkerHere::new();
            let session = joins(&arbiter, true);
            let two = two(&worker, &arbiter, session);
            let now = Instant::now();
            let (keys, mut motion) = drags(relative);
            // Lost, then delayed: each one that is left trades places with
            // one a few behind it.
            motion.retain(|_| dice.below(5) != 0);
            for at in 0..motion.len() {
                let other = (at + dice.below(4)).min(motion.len() - 1);
                motion.swap(at, other);
            }
            let (mut keys, mut motion) = (keys.into_iter(), motion.into_iter());
            let mut came = 0;
            let mut in_time = [None; 6];
            loop {
                let first = dice.below(5) == 0;
                let edge = first.then(|| keys.next()).flatten();
                if let Some(edge) = edge {
                    came += 1;
                    hears(&two.keys, &edge, now);
                } else if let Some((text, id)) = motion.next() {
                    let behind = id / 4;
                    waited += usize::from(behind > came);
                    if behind >= came {
                        in_time[behind as usize] = Some(id);
                    }
                    hears(&two.motion, &text, now);
                } else if let Some(edge) = keys.next() {
                    came += 1;
                    hears(&two.keys, &edge, now);
                } else {
                    break;
                }
            }
            let (mut edges, mut sum, mut reached) = (0u64, 0, Vec::new());
            for msg in worker.run() {
                let ids: Vec<u64> = match msg {
                    InputMsg::MouseRel { dx, .. } => {
                        sum += dx;
                        (0..24).filter(|n| dx >> n & 1 == 1).collect()
                    }
                    InputMsg::MouseMove { x, .. } => vec![x as u64],
                    InputMsg::MousePress { .. } | InputMsg::MouseButton { down: true, .. } => {
                        assert_eq!(edges % 2, 0, "seed {seed}: a press twice");
                        edges += 1;
                        continue;
                    }
                    _ => {
                        assert_eq!(edges % 2, 1, "seed {seed}: a release twice");
                        edges += 1;
                        continue;
                    }
                };
                for id in ids {
                    assert_eq!(
                        id / 4,
                        edges,
                        "relative {relative}, seed {seed}: motion {id} acted behind {edges} edges"
                    );
                    reached.push(id);
                }
            }
            assert_eq!(edges, 6, "seed {seed}: every edge reached the host");
            if relative {
                assert_eq!(sum, (1 << 24) - 1, "seed {seed}: every count, once");
            } else {
                for id in in_time.into_iter().flatten() {
                    assert!(reached.contains(&id), "seed {seed}: motion {id} was lost");
                }
            }
        }
        assert!(waited > 300, "the edges were hardly ever late: {waited}");
    }
}

/// The motion's channel closes and the keys' lives: what is down stays down,
/// as it is in the person's hand, and each release comes once.
#[test]
fn a_motion_channel_that_closes_lets_go_of_nothing() {
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let two = two(&worker, &arbiter, session);
    two.keys.takes(key(SHIFT, true));
    two.keys.takes(InputMsg::MousePress { btn: Button::Left });
    assert_eq!(worker.run().len(), 2);
    two.motion.closed();
    assert_eq!(worker.run(), [], "let go with the finger still on the key");
    let up = InputMsg::MouseRelease { btn: Button::Left };
    two.keys.takes(up.clone());
    two.keys.takes(key(SHIFT, false));
    assert_eq!(worker.run(), [up, key(SHIFT, false)]);
    two.keys.closed();
    arbiter.session_closed(session);
    assert_eq!(worker.run(), [], "let go once");
}

/// The keys' channel closes: everything is let go, once, whichever channel or
/// the session's end follows. So it is on the one channel of an older viewer.
#[test]
fn the_channel_that_carries_the_keys_lets_go_of_everything_once() {
    for apart in [true, false] {
        let (arbiter, mut worker) = WorkerHere::new();
        let session = joins(&arbiter, true);
        let lock = free();
        let keys = worker.channel(&arbiter, session, &lock, apart);
        let motion = apart.then(|| worker.channel(&arbiter, session, &lock, false));
        keys.takes(key(SHIFT, true));
        keys.takes(key(LETTER, true));
        worker.run();
        keys.closed();
        let mut up = worker.run();
        up.sort_by_key(|m| matches!(m, InputMsg::Key { code, .. } if *code == SHIFT));
        assert_eq!(up, [key(LETTER, false), key(SHIFT, false)], "{apart}");
        if let Some(motion) = motion {
            motion.closed();
        }
        arbiter.session_closed(session);
        assert_eq!(worker.run(), [], "let go once: {apart}");
    }
}

/// The session ends with both channels open: once, and what comes behind it on
/// either channel reaches nothing.
#[test]
fn a_sessions_end_lets_go_once_and_ends_both_channels() {
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let two = two(&worker, &arbiter, session);
    two.keys.takes(key(SHIFT, true));
    worker.run();
    arbiter.session_closed(session);
    assert_eq!(worker.run(), [key(SHIFT, false)]);
    two.motion.closed();
    two.keys.closed();
    two.keys.takes(key(LETTER, true));
    two.motion.takes(key(LETTER, true));
    assert_eq!(worker.run(), []);
    assert!(arbiter.doors().is_empty(), "its door goes with it");
}

/// The keys' channel is gone and a key comes on the other one all the same.
/// That one's close lets go of it then, and a full queue makes room for no
/// release of what the first close let go of.
#[test]
fn behind_the_keys_channels_end_the_other_one_lets_go() {
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let two = two(&worker, &arbiter, session);
    two.keys.takes(key(SHIFT, true));
    worker.run();
    two.keys.closed();
    assert_eq!(worker.run(), [key(SHIFT, false)]);
    two.motion.takes(key(LETTER, true));
    assert_eq!(worker.run(), [key(LETTER, true)]);
    two.motion.closed();
    assert_eq!(worker.run(), [key(LETTER, false)]);
    for _ in 0..QUEUE {
        two.motion.takes(rel(1, 0));
    }
    two.motion.takes(key(SHIFT, false));
    two.motion.takes(key(LETTER, false));
    assert_eq!(arbiter.tx.waiting.load(Ordering::Relaxed), QUEUE);
}

/// Every channel of a session reads the same lock, so the worker is told once
/// that it moved, however many a viewer opens. One that comes behind the
/// session's end leaves nothing behind.
#[test]
fn a_session_follows_the_hosts_lock_once() {
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let lock = free();
    for n in 0..50 {
        worker.channel(&arbiter, session, &lock, n % 2 == 0);
    }
    worker.run();
    let follows = |w: &WorkerHere| (w.rt.metrics().num_alive_tasks(), w.held_back.rows_len());
    assert_eq!(follows(&worker), (1, 1));
    arbiter.session_closed(session);
    let late = worker.channel(&arbiter, session, &lock, true);
    late.takes(key(LETTER, true));
    drop(lock);
    assert_eq!(worker.after(ms(5000)), []);
    assert_eq!(follows(&worker), (0, 0));
}

/// A session that may not input is refused at the door, on both channels:
/// nothing of it waits in the queue, whatever kind it is.
#[test]
fn a_session_without_the_right_queues_nothing_on_either_channel() {
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, false);
    let two = two(&worker, &arbiter, session);
    worker.run();
    for n in 0..2 * QUEUE as u32 {
        for channel in [&two.keys, &two.motion] {
            channel.takes(key(n, false));
            channel.takes(key(n, true));
            channel.takes(InputMsg::KeyText { text: "x".into() });
        }
    }
    assert_eq!(arbiter.tx.waiting.load(Ordering::Relaxed), 0);
    assert_eq!(worker.run(), []);
}

/// The queue has one bound for every kind of input. A full one takes the
/// release of what is down, and no release of anything else.
#[test]
fn a_full_queue_takes_the_releases_of_what_is_down_and_no_others() {
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let two = two(&worker, &arbiter, session);
    worker.run();
    two.keys.takes(key(SHIFT, true));
    two.keys.takes(InputMsg::MousePress { btn: Button::Left });
    for _ in 0..QUEUE {
        two.motion.takes(InputMsg::MouseRel { dx: 1, dy: 0 });
    }
    let waiting = || arbiter.tx.waiting.load(Ordering::Relaxed);
    assert_eq!(waiting(), QUEUE);
    // Never pressed, or its press was one the full queue dropped.
    for code in 0..4 * QUEUE as u32 {
        two.keys.takes(key(0x100 + code, true));
        two.keys.takes(key(0x100 + code, false));
    }
    assert_eq!(waiting(), QUEUE, "the queue grew past its bound");
    let up = InputMsg::MouseRelease { btn: Button::Left };
    for _ in 0..3 {
        two.keys.takes(key(SHIFT, false));
        two.keys.takes(up.clone());
    }
    assert_eq!(waiting(), QUEUE + 2, "each once");
    let reached = worker.run();
    assert_eq!(reached[reached.len() - 2..], [key(SHIFT, false), up]);
}

/// Two viewers, and B takes the control for itself alone. What A holds is let
/// go then: A's own release is refused from now on.
#[test]
fn a_switch_to_exclusive_lets_go_of_what_the_others_hold() {
    let (arbiter, mut worker) = WorkerHere::new();
    let (a, b) = (joins(&arbiter, true), joins(&arbiter, true));
    arbiter.event(a, key(LETTER, true));
    arbiter.event(a, InputMsg::MousePress { btn: Button::Left });
    arbiter.event(b, key(0x05, true));
    assert_eq!(worker.run().len(), 3);
    arbiter.set_mode(b, Mode::Exclusive);
    let up = worker.run();
    assert!(up.contains(&key(LETTER, false)), "{up:?}");
    let button = InputMsg::MouseRelease { btn: Button::Left };
    assert!(up.contains(&button), "{up:?}");
    assert_eq!(up.len(), 2, "what B holds stays: {up:?}");
    assert!(!worker.state.any_button_held());
    arbiter.event(a, key(LETTER, false));
    assert_eq!(worker.run(), []);
}

/// Both hold the same button, and B switches: B still drags, so the button
/// stays down on the host until B lets go.
#[test]
fn a_switch_to_exclusive_keeps_down_what_the_switcher_holds_too() {
    let (arbiter, mut worker) = WorkerHere::new();
    let (a, b) = (joins(&arbiter, true), joins(&arbiter, true));
    arbiter.event(a, PRESS);
    arbiter.event(a, key(LETTER, true));
    arbiter.event(b, PRESS);
    assert_eq!(worker.run().len(), 3);
    arbiter.set_mode(b, Mode::Exclusive);
    assert_eq!(worker.run(), [key(LETTER, false)]);
    arbiter.event(a, RELEASE);
    assert_eq!(worker.run(), [], "A has no say any more");
    arbiter.event(b, RELEASE);
    assert_eq!(worker.run(), [RELEASE]);
}

/// A switch to free takes nothing from anybody: what the holder has down
/// stays down, and its own release still comes.
#[test]
fn a_switch_to_free_lets_go_of_nothing() {
    let (arbiter, mut worker) = WorkerHere::new();
    let (a, b) = (joins(&arbiter, true), joins(&arbiter, true));
    arbiter.set_mode(b, Mode::Exclusive);
    arbiter.event(b, key(LETTER, true));
    assert_eq!(worker.run(), [key(LETTER, true)]);
    arbiter.set_mode(a, Mode::Free);
    assert_eq!(worker.run(), []);
    arbiter.event(b, key(LETTER, false));
    assert_eq!(worker.run(), [key(LETTER, false)]);
}

/// A relative press has no position, and it can come ahead of the counts sent
/// right before it. It names them, so what is not here yet goes ahead of it.
/// Nothing moves the pointer twice, whatever a viewer names.
#[test]
fn counts_a_relative_press_overtook_go_ahead_of_it_once() {
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let two = two(&worker, &arbiter, session);
    let now = Instant::now();
    let motion = |n: u64, dx: i32, dy: i32, edge: u64| {
        let text = format!(r#"{{"t":"mouse_rel","dx":{dx},"dy":{dy},"edge":{edge},"n":{n}}}"#);
        hears(&two.motion, &text, now);
    };
    let button = |t: &str, edge: u64, counts: &str| {
        let text = format!(r#"{{"t":"{t}","btn":"left","edge":{edge}{counts}}}"#);
        hears(&two.keys, &text, now);
    };
    motion(1, 5, 0, 0);
    button("mouse_press", 1, r#","counts":[[1,5,0],[2,7,-1]]"#);
    assert_eq!(worker.run(), [rel(5, 0), rel(7, -1), PRESS]);
    motion(2, 7, -1, 0);
    assert_eq!(
        worker.run(),
        [],
        "it moved the pointer again, behind the press"
    );
    // One it named before, and two whose sum no count holds.
    let big = i32::MAX;
    let counts = format!(r#","counts":[[2,7,-1],[3,{big},1],[4,{big},1]]"#);
    button("mouse_release", 2, &counts);
    assert_eq!(worker.run(), [rel(big, 2), RELEASE]);
    // A viewer that names none.
    button("mouse_press", 3, "");
    assert_eq!(worker.run(), [PRESS]);
    // Behind a number far ahead nobody knows what came: nothing is put in.
    let counts = format!(r#","counts":[[{},1,0]]"#, u64::MAX);
    button("mouse_release", 4, &counts);
    assert_eq!(worker.run(), [rel(1, 0), RELEASE]);
    button("mouse_press", 5, r#","counts":[[5,9,9]]"#);
    assert_eq!(worker.run(), [PRESS]);
}

/// A drag in relative mode, a move of one count every `gap` ms. Its press is
/// sent in the middle and comes `late` ms behind that. The moves of the `lost`
/// stretch, in ms before the press (behind it below 0), never come. How far
/// off the pointer is at the press, and at the end.
fn off_by(gap: u64, late: u64, lost: std::ops::Range<i64>) -> (i32, i32) {
    const PRESSED: u64 = 1200;
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let two = two(&worker, &arbiter, session);
    let start = Instant::now();
    let (mut n, mut lost_behind, mut at, mut at_the_press) = (0, 0, 0, None);
    let mut named: Vec<(u64, i32, i32)> = Vec::new();
    for t in 0..PRESSED + late + 100 {
        let now = start + ms(t);
        if t == PRESSED + late {
            let counts = serde_json::to_string(&named).unwrap();
            let text = format!(r#"{{"t":"mouse_press","btn":"left","edge":1,"counts":{counts}}}"#);
            hears(&two.keys, &text, now);
        }
        if t % gap == 0 {
            n += 1;
            let (edge, ahead) = (u64::from(t >= PRESSED), PRESSED as i64 - t as i64);
            if (1..100).contains(&ahead) {
                named.push((n, 1, 0));
            }
            if !lost.contains(&ahead) {
                let text = format!(r#"{{"t":"mouse_rel","dx":1,"dy":0,"edge":{edge},"n":{n}}}"#);
                hears(&two.motion, &text, now);
            } else if ahead <= 0 {
                lost_behind += 1;
            }
        }
        for msg in worker.run() {
            match msg {
                InputMsg::MouseRel { dx, .. } => at += dx,
                _ => at_the_press = Some(at),
            }
        }
    }
    let before = (PRESSED / gap) as i32;
    let sent = n as i32 - lost_behind;
    (at_the_press.expect("a press") - before, at - sent)
}

/// A press that comes while the motion behind it still waits lands where it was
/// made, whatever of the counts it names was lost, and however short the gap
/// of the moves: each one that waits puts those counts one number further back.
#[test]
fn a_late_press_lands_in_its_place_at_every_gap() {
    let mut off = Vec::new();
    for gap in [2, 3, 4, 8] {
        for (late, lost) in [
            (0, 60..91),
            (300, 0..0),
            (300, 60..91),
            (350, 60..91),
            (399, 0..100),
            // The motion behind it was lost too at first, so the wait began later.
            (499, -100..100),
        ] {
            let by = off_by(gap, late, lost.clone());
            if by != (0, 0) {
                off.push(format!("gap {gap}, late {late}, lost {lost:?}: {by:?}"));
            }
        }
    }
    assert!(off.is_empty(), "off at the press and at the end: {off:#?}");
}

/// Motion went on without the press: its place is gone, and the person moves
/// on from what they see. Only the last moments are still made good then, about
/// a second at a move every 8 ms.
#[test]
fn a_press_that_motion_went_on_without_makes_good_the_last_moments_alone() {
    let at_the_end = |gap, late| off_by(gap, late, 60..91).1;
    assert_eq!(at_the_end(8, 900), 0);
    assert_eq!(at_the_end(8, 1000), -4);
    assert_eq!(at_the_end(3, 450), -11);
}

/// Numbers in any order through one door, by motion and by presses that name
/// them: on by one, over a jump of any length, and back again and again. Each
/// press's answer goes to `each`: the number, the newest before it, whether
/// the number moved the pointer before, and whether it did now.
fn numbers_walk(mut each: impl FnMut(u64, u64, bool, bool)) {
    let jumps = [
        1, 1, 1, 2, 63, 64, 65, 127, 128, 447, 448, 511, 512, 513, 576, 577, 640, 5000,
    ];
    for start in [0, 1, u64::MAX - 20_000] {
        for seed in 1..=20u64 {
            let mut dice = Dice(seed * 0x9e37_79b9);
            let (mut door, mut newest, mut edge) = (door::Door::default(), 0u64, 0u64);
            let mut moved = std::collections::HashSet::new();
            for step in 0..2000 {
                let n = match dice.below(3) {
                    _ if step == 0 => start,
                    0 => newest.saturating_add(jumps[dice.below(jumps.len())]),
                    _ => newest.saturating_sub(dice.below(1300) as u64),
                };
                let before = moved.contains(&n);
                let by_motion = !before && dice.below(2) == 0;
                let frame = if by_motion {
                    Frame {
                        edge: Some(edge),
                        n: Some(n),
                        ..rel(1, 0).into()
                    }
                } else {
                    edge += 1;
                    Frame {
                        edge: Some(edge),
                        counts: vec![(n, 1, 0)],
                        ..PRESS.into()
                    }
                };
                let moves = door.in_order(frame, Instant::now()).contains(&rel(1, 0));
                if !by_motion {
                    each(n, newest, before, moves);
                }
                if moves {
                    moved.insert(n);
                }
                newest = newest.max(n);
            }
        }
    }
}

/// The door's first rule.
#[test]
fn no_number_moves_the_pointer_twice() {
    let mut again = 0;
    numbers_walk(|n, newest, before, moves| {
        assert!(!(before && moves), "{n} twice, {newest} the newest");
        again += usize::from(before);
    });
    assert!(again > 10_000, "hardly one was named again: {again}");
}

/// A number the door did not hear of is put in when a press names it, up to
/// 511 behind the newest. Further back it may have come: it stays out.
#[test]
fn a_press_makes_good_what_is_up_to_511_numbers_back() {
    let (mut made_good, mut too_old) = (0, 0);
    numbers_walk(|n, newest, before, moves| {
        let known = newest.saturating_sub(n) < 512;
        assert_eq!(moves, known && !before, "{n}, {newest} the newest");
        made_good += usize::from(moves);
        too_old += usize::from(!known);
    });
    assert!(
        made_good > 10_000 && too_old > 10_000,
        "{made_good} {too_old}"
    );
}

/// Each wait is a new one. One that ended, with its edge or with the 400 ms,
/// takes nothing from the next.
#[test]
fn motion_waits_again_for_the_next_late_edge() {
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let two = two(&worker, &arbiter, session);
    let start = Instant::now();
    moves(&two.motion, 0.125, 1, start);
    clicks(&two.keys, true, 0.0, 1, start + ms(300));
    assert_eq!(worker.run(), [click(true, 0.0), place(0.125)]);
    moves(&two.motion, 0.25, 2, start + ms(600));
    assert_eq!(worker.run(), [], "ahead of the second edge");
    moves(&two.motion, 0.5, 2, start + ms(1000));
    assert_eq!(worker.run(), [place(0.25), place(0.5)]);
    moves(&two.motion, 0.75, 3, start + ms(1010));
    assert_eq!(worker.run(), [], "ahead of the third edge");
}

/// Neither an edge that comes late nor motion the network turned round moves
/// the rule back to an older number.
#[test]
fn an_older_number_never_moves_the_rule_back() {
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let two = two(&worker, &arbiter, session);
    let start = Instant::now();
    moves(&two.motion, 0.75, 3, start);
    moves(&two.motion, 0.5, 2, start + ms(10));
    assert_eq!(worker.run(), []);
    moves(&two.motion, 0.25, 1, start + ms(400));
    assert_eq!(worker.run(), [place(0.75), place(0.5), place(0.25)]);
    for at in [410, 420] {
        moves(&two.motion, 0.5, 2, start + ms(at));
        assert_eq!(worker.run(), [], "older than the third edge");
        moves(&two.motion, 0.75, 3, start + ms(at + 1));
        assert_eq!(worker.run(), [place(0.75)]);
        clicks(&two.keys, true, 0.0, 2, start + ms(at + 2));
        assert_eq!(worker.run(), [click(true, 0.0)]);
    }
    // An edge that never comes takes the motion behind it along.
    moves(&two.motion, 1.0, 4, start + ms(500));
    clicks(&two.keys, false, 0.0, 5, start + ms(501));
    assert_eq!(worker.run(), [click(false, 0.0)]);
}

/// Whatever numbers a viewer sends, only so many messages wait.
#[test]
fn only_so_many_messages_wait() {
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let two = two(&worker, &arbiter, session);
    let now = Instant::now();
    let most = door::WAITING_MOST;
    for edge in 1..=most as u64 {
        moves(&two.motion, 0.5, edge, now);
    }
    assert_eq!(worker.run(), []);
    moves(&two.motion, 0.5, 100, now);
    assert_eq!(worker.run().len(), most + 1);
}

/// A press and its release both come after motion went on without them. They
/// are a click where it was made, with no drag between them, and then the
/// pointer is back where the person has it.
#[test]
fn a_late_click_stays_a_click_and_the_pointer_comes_back() {
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let two = two(&worker, &arbiter, session);
    let start = Instant::now();
    moves(&two.motion, 0.5, 2, start);
    moves(&two.motion, 0.75, 2, start + ms(400));
    assert_eq!(worker.run(), [place(0.5), place(0.75)]);
    clicks(&two.keys, true, 0.125, 1, start + ms(900));
    clicks(&two.keys, false, 0.125, 2, start + ms(900));
    assert_eq!(
        worker.run(),
        [click(true, 0.125), click(false, 0.125), place(0.75)]
    );
    // One that comes in time brings nothing back.
    moves(&two.motion, 1.0, 2, start + ms(910));
    clicks(&two.keys, true, 0.25, 3, start + ms(920));
    assert_eq!(worker.run(), [place(1.0), click(true, 0.25)]);
}

/// The channel of a press closes with that press on its way. What waited for
/// it goes on, behind the letting go, so the pointer is not left behind. While
/// the host is held it goes nowhere, as all motion does.
#[test]
fn motion_goes_on_when_the_channel_of_its_edge_closes() {
    for held in [false, true] {
        let (arbiter, mut worker) = WorkerHere::new();
        let session = joins(&arbiter, true);
        let lock = free();
        let keys = worker.channel(&arbiter, session, &lock, true);
        let motion = worker.channel(&arbiter, session, &lock, false);
        let now = Instant::now();
        keys.takes(PRESS);
        moves(&motion, 0.5, 2, now);
        assert_eq!(worker.run(), [PRESS]);
        if held {
            let locked = crate::lock_state::LockState::Locked;
            lock.send_replace(Observed::user_desktop(locked));
        }
        keys.closed();
        let waiting = arbiter.tx.waiting.load(Ordering::Relaxed);
        assert_eq!(waiting, if held { 1 } else { 2 });
        if !held {
            assert_eq!(worker.run(), [RELEASE, place(0.5)]);
        }
    }
}

/// Click, then scroll, and the click is late: the wheel waits for it, or it
/// would scroll what is about to be clicked. No step of it is ever dropped.
#[test]
fn the_wheel_waits_for_the_click_before_it() {
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let two = two(&worker, &arbiter, session);
    let now = Instant::now();
    let scrolls = |dy: u32, mode: &str, edge: u64| {
        let text =
            format!(r#"{{"t":"mouse_wheel","dx":0,"dy":{dy},"mode":"{mode}","edge":{edge}}}"#);
        hears(&two.motion, &text, now);
    };
    let wheel = |dy: f32, mode: WheelMode| InputMsg::MouseWheel { dx: 0.0, dy, mode };
    for _ in 0..20 {
        scrolls(1, "line", 1);
    }
    scrolls(100, "pixel", 1);
    assert_eq!(worker.run(), []);
    clicks(&two.keys, true, 0.5, 1, now);
    assert_eq!(
        worker.run(),
        [
            click(true, 0.5),
            wheel(20.0, WheelMode::Line),
            wheel(100.0, WheelMode::Pixel)
        ]
    );
    scrolls(2, "line", 0);
    assert_eq!(worker.run(), [wheel(2.0, WheelMode::Line)]);
}

/// Motion does not stand still for an edge that does not come: a click behind
/// a long paste. The click comes late, once, at its own position, and the
/// pointer goes back to where the person has it.
#[test]
fn motion_waits_for_an_edge_only_so_long() {
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let two = two(&worker, &arbiter, session);
    let start = Instant::now();
    let moves = |x: f32, at: u64| moves(&two.motion, x, 1, start + ms(at));
    moves(0.25, 0);
    moves(0.5, 100);
    assert_eq!(worker.run(), [], "the click is not here yet");
    moves(0.75, 100 + door::WAIT_MOST.as_millis() as u64);
    assert_eq!(worker.run(), [place(0.5), place(0.75)]);
    moves(1.0, 600);
    assert_eq!(worker.run(), [place(1.0)], "it waited twice");
    clicks(&two.keys, true, 0.125, 1, start + ms(700));
    assert_eq!(worker.run(), [click(true, 0.125), place(1.0)]);
    moves(0.25, 710);
    assert_eq!(worker.run(), [place(0.25)]);
}

/// One session has a bounded number of things down. A press past that is
/// refused, so nothing is down that a full queue would not let go of.
#[test]
fn a_session_has_a_bounded_number_of_keys_down() {
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    for code in 0..2 * door::DOWN_MOST as u32 {
        arbiter.event(session, key(code, true));
        worker.run();
    }
    assert_eq!(worker.state.sessions[&session].held.len(), door::DOWN_MOST);
    arbiter.event(session, key(0, true));
    assert_eq!(worker.run(), [key(0, true)], "a repeat of one that is down");
    arbiter.event(session, key(0, false));
    arbiter.event(session, key(0xffff, true));
    assert_eq!(worker.run(), [key(0, false), key(0xffff, true)]);
}

/// The frames a viewer sends, held against the viewer's own spec
/// (`useRemoteControl.inputChannels.spec.ts` reads the same file): a new
/// viewer on this device's two channels, and on the one channel it opens for
/// an older device, which is what an older viewer sends to this one. The host
/// gets the same input both ways. An older device parses the frames of its one
/// channel with this same type, `InputMsg`, and they carry nothing it does not
/// know. One whose row still has the word, from before it went back to an older
/// release, gets the frames of two channels, and reads the same input in them.
#[test]
fn every_pair_of_old_and_new_gives_the_host_the_same_input() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/fixtures/input-channels.json")).unwrap();
    let says = |age: &str| fixture["device_words"][age].as_array().unwrap().clone();
    let words = crate::input::fixed_words();
    assert_eq!(says("new"), words, "what this device says");
    assert!(!says("old").contains(&crate::input::RELIABLE_KEYS.into()));

    for fixture in [&fixture, &fixture["relative"]] {
        the_host_gets_the_same_input(
            fixture["one_channel"].as_array().unwrap(),
            fixture["two_channels"].as_array().unwrap(),
        );
    }
}

fn the_host_gets_the_same_input(one: &[serde_json::Value], two_channels: &[serde_json::Value]) {
    let expected: Vec<InputMsg> = one
        .iter()
        .map(|f| serde_json::from_value(f.clone()).unwrap())
        .collect();
    for (sent, msg) in one.iter().zip(&expected) {
        let back = serde_json::to_value(msg).unwrap();
        let names = |v: &serde_json::Value| -> Vec<String> {
            v.as_object().unwrap().keys().cloned().collect()
        };
        assert_eq!(names(sent), names(&back), "a field no older device knows");
    }

    let now = Instant::now();
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let only = worker.channel(&arbiter, session, &free(), false);
    for frame in one {
        hears(&only, &frame.to_string(), now);
    }
    assert_eq!(worker.run(), expected, "one channel");

    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let two = two(&worker, &arbiter, session);
    for (frame, msg) in two_channels.iter().zip(&expected) {
        let older: InputMsg = serde_json::from_value(frame[1].clone()).unwrap();
        assert_eq!(older, *msg, "what an older device reads");
        let channel = match frame[0].as_str().unwrap() {
            "keys" => &two.keys,
            _ => &two.motion,
        };
        hears(channel, &frame[1].to_string(), now);
    }
    assert_eq!(worker.run(), expected, "two channels");

    // The keys' channel ahead of the other one: each press and release still
    // finds the pointer where the person had it.
    let mut keys_first: Vec<_> = two_channels.iter().collect();
    keys_first.sort_by_key(|frame| frame[0] != "keys");
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let two = self::two(&worker, &arbiter, session);
    for frame in keys_first {
        let channel = if frame[0] == "keys" {
            &two.keys
        } else {
            &two.motion
        };
        hears(channel, &frame[1].to_string(), now);
    }
    assert_eq!(edges_and_where(&worker.run()), edges_and_where(&expected));
}

/// Each press and release, and where the pointer is then: its own position, or
/// the counts so far.
fn edges_and_where(reached: &[InputMsg]) -> Vec<(InputMsg, i32, i32)> {
    let mut at = (0, 0);
    let mut edges = Vec::new();
    for msg in reached {
        match msg {
            InputMsg::MouseRel { dx, dy } => at = (at.0 + dx, at.1 + dy),
            InputMsg::MousePress { .. }
            | InputMsg::MouseRelease { .. }
            | InputMsg::MouseButton { .. } => edges.push((msg.clone(), at.0, at.1)),
            _ => {}
        }
    }
    edges
}

/// 500 presses over a real connection, each sent right behind ten counts on
/// the other channel. The device's two readers bring many of them in ahead of
/// their counts, and each still lands where the person had the pointer.
#[test]
fn a_press_right_behind_a_motion_lands_in_its_place_over_a_connection() {
    let net = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let Two { keys, motion } = two(&worker, &arbiter, session);
    let (keys, motion) = (Arc::new(keys), Arc::new(motion));
    let (viewer, device, to_motion, to_keys) = net.block_on(async {
        let (viewer, device) = (peer().await, peer().await);
        device.on_data_channel(Box::new(move |dc| {
            let keys_channel = crate::input::is_keys_channel(&dc);
            let to = if keys_channel { &keys } else { &motion }.clone();
            dc.on_message(Box::new(move |msg| {
                to.takes(serde_json::from_slice::<Frame>(&msg.data).unwrap());
                Box::pin(async {})
            }));
            Box::pin(async {})
        }));
        let to_motion = opens(&viewer, false, Some(0), None, "motion").await;
        let to_keys = opens(&viewer, true, None, None, "keys").await;
        joined(&viewer, &device).await;
        let open = |dc: &RTCDataChannel| dc.ready_state() == RTCDataChannelState::Open;
        for _ in 0..1500 {
            if open(&to_motion) && open(&to_keys) {
                break;
            }
            tokio::time::sleep(ms(10)).await;
        }
        (viewer, device, to_motion, to_keys)
    });
    let (mut sum, mut presses, mut releases, mut short) = (0, 0, 0, 0);
    for some in 0..10u64 {
        net.block_on(async {
            for press in 50 * some..50 * (some + 1) {
                let (edge, n) = (2 * press, press + 1);
                let counts = format!(r#"{{"t":"mouse_rel","dx":10,"dy":0,"edge":{edge},"n":{n}}}"#);
                to_motion.send_text(counts).await.unwrap();
                let (down, up) = (edge + 1, edge + 2);
                let press = format!(
                    r#"{{"t":"mouse_press","btn":"left","edge":{down},"counts":[[{n},10,0]]}}"#
                );
                to_keys.send_text(press).await.unwrap();
                let release = format!(r#"{{"t":"mouse_release","btn":"left","edge":{up}}}"#);
                to_keys.send_text(release).await.unwrap();
                tokio::time::sleep(ms(1)).await;
            }
        });
        for _ in 0..1500 {
            for msg in worker.run() {
                match msg {
                    InputMsg::MouseRel { dx, .. } => sum += dx,
                    InputMsg::MousePress { .. } => {
                        presses += 1;
                        short += usize::from(sum < 10 * presses);
                    }
                    _ => releases += 1,
                }
            }
            if releases == 50 * (some + 1) {
                break;
            }
            std::thread::sleep(ms(10));
        }
    }
    // The end that closes second can find the link gone; that is no failure here.
    net.block_on(async {
        let _ = viewer.close().await;
        let _ = device.close().await;
    });
    assert_eq!(presses, 500);
    assert_eq!(short, 0, "of 500 presses, this many short of their place");
    assert_eq!(sum, 5000, "every count, once");
}

async fn peer() -> RTCPeerConnection {
    let config = webrtc::peer_connection::configuration::RTCConfiguration::default();
    crate::test_net::api()
        .new_peer_connection(config)
        .await
        .unwrap()
}

/// One of the viewer's channels. The `name` is not the shipped viewer's: it
/// tells a test which one the device saw.
async fn opens(
    viewer: &RTCPeerConnection,
    ordered: bool,
    max_retransmits: Option<u16>,
    max_packet_life_time: Option<u16>,
    name: &str,
) -> Arc<RTCDataChannel> {
    let init = RTCDataChannelInit {
        ordered: Some(ordered),
        max_retransmits,
        max_packet_life_time,
        protocol: Some(name.into()),
        ..Default::default()
    };
    let made = viewer.create_data_channel("input", Some(init)).await;
    made.unwrap()
}

/// The two find each other over the loopback.
async fn joined(viewer: &RTCPeerConnection, device: &RTCPeerConnection) {
    let offer = viewer.create_offer(None).await.unwrap();
    let mut gathered = viewer.gathering_complete_promise().await;
    viewer.set_local_description(offer).await.unwrap();
    let _ = gathered.recv().await;
    let offer = viewer.local_description().await.unwrap();
    device.set_remote_description(offer).await.unwrap();
    let answer = device.create_answer(None).await.unwrap();
    let mut gathered = device.gathering_complete_promise().await;
    device.set_local_description(answer).await.unwrap();
    let _ = gathered.recv().await;
    let answer = device.local_description().await.unwrap();
    viewer.set_remote_description(answer).await.unwrap();
}

/// What tells the two channels apart is their kind, as the device's end of a
/// real connection reads it: the viewer says it when it opens them.
#[tokio::test]
async fn the_channel_for_the_keys_is_the_reliable_ordered_one() {
    let (viewer, device) = (peer().await, peer().await);
    let (tx, mut opened) = tokio::sync::mpsc::unbounded_channel();
    device.on_data_channel(Box::new(move |dc| {
        let _ = tx.send((dc.protocol().to_owned(), crate::input::is_keys_channel(&dc)));
        Box::pin(async {})
    }));
    for (name, ordered, max_retransmits, max_packet_life_time) in [
        ("motion", false, Some(0), None),
        ("keys", true, None, None),
        ("unordered", false, None, None),
        ("resent once", true, Some(1), None),
        ("resent for a while", true, None, Some(100)),
    ] {
        opens(
            &viewer,
            ordered,
            max_retransmits,
            max_packet_life_time,
            name,
        )
        .await;
    }
    joined(&viewer, &device).await;
    let mut seen = Vec::new();
    while seen.len() < 5 {
        let next = tokio::time::timeout(Duration::from_secs(15), opened.recv());
        let Ok(Some(channel)) = next.await else { break };
        seen.push(channel);
    }
    let _ = viewer.close().await;
    let _ = device.close().await;
    assert_eq!(seen.len(), 5, "every channel opened: {seen:?}");
    let keys: Vec<_> = seen.iter().filter(|(_, keys)| *keys).collect();
    assert_eq!(keys, [&("keys".to_owned(), true)]);
}

/// The two channels have one label, and the router asks a label for the right
/// ahead of attaching either: a view-only session has no way in here at all.
#[test]
fn the_router_asks_for_the_right_ahead_of_either_channel() {
    let peer = include_str!("../peer.rs");
    let at = |arm: &str| peer.find(arm).expect(arm);
    let refused = at(r#""input" if !permissions.contains(Permissions::INPUT) => {"#);
    let served = at(r#""input" => attach_input_handler("#);
    assert!(refused < served);
    assert_eq!(
        peer.matches("attach_input_handler(").count(),
        2,
        "the handler, and the one arm that attaches it"
    );
}
