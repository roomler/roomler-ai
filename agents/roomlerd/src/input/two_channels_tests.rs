// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3316 — a session's input on two channels: keys and buttons on a reliable,
//! ordered one, motion on the one that loses and reorders. Through the
//! arbiter's queue and its worker's own code, with a stand-in injector.

use super::*;
use crate::input::door;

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

/// What the viewer sent: a drag, a click, a drag. Motion `n` is one bit of
/// `dx`, or a place along `x`, so what reached the host names it.
fn drags(relative: bool) -> (Vec<String>, Vec<(String, u64)>) {
    let (mut keys, mut motion) = (Vec::new(), Vec::new());
    let mut n = 0;
    for edge in 0..6u64 {
        for _ in 0..4 {
            motion.push((
                if relative {
                    format!(
                        r#"{{"t":"mouse_rel","dx":{},"dy":0,"edge":{edge}}}"#,
                        1 << n
                    )
                } else {
                    format!(r#"{{"t":"mouse_move","x":{n},"y":0,"mon":0,"edge":{edge}}}"#)
                },
                edge,
            ));
            n += 1;
        }
        let (down, number) = (edge % 2 == 0, edge + 1);
        keys.push(match (relative, down) {
            (true, true) => format!(r#"{{"t":"mouse_press","btn":"left","edge":{number}}}"#),
            (true, false) => format!(r#"{{"t":"mouse_release","btn":"left","edge":{number}}}"#),
            (false, _) => format!(
                r#"{{"t":"mouse_button","btn":"left","down":{down},"x":{n},"y":0,"mon":0,"edge":{number}}}"#
            ),
        });
    }
    (keys, motion)
}

/// A click keeps its position: whatever the lossy channel loses, delays and
/// reorders, and however late the reliable one is, no motion the viewer sent
/// before a press or a release acts after it, and none sent after it acts
/// before it. Every edge reaches the host, once and in order.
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
            loop {
                let first = dice.below(5) == 0;
                let edge = first.then(|| keys.next()).flatten();
                if let Some(edge) = edge {
                    came += 1;
                    hears(&two.keys, &edge, now);
                } else if let Some((text, behind)) = motion.next() {
                    waited += usize::from(behind > came);
                    hears(&two.motion, &text, now);
                } else if let Some(edge) = keys.next() {
                    came += 1;
                    hears(&two.keys, &edge, now);
                } else {
                    break;
                }
            }
            let mut edges = 0u64;
            for msg in worker.run() {
                let ids: Vec<u64> = match msg {
                    InputMsg::MouseRel { dx, .. } => (0..24).filter(|n| dx >> n & 1 == 1).collect(),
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
                }
            }
            assert_eq!(edges, 6, "seed {seed}: every edge reached the host");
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

/// Motion does not stand still for an edge that does not come: a click behind
/// a long paste. The click comes late, once, at its own position, and the
/// motion goes on.
#[test]
fn motion_waits_for_an_edge_only_so_long() {
    let (arbiter, mut worker) = WorkerHere::new();
    let session = joins(&arbiter, true);
    let two = two(&worker, &arbiter, session);
    let start = Instant::now();
    let moves = |x: f32, at: u64| {
        let text = format!(r#"{{"t":"mouse_move","x":{x},"y":0,"mon":0,"edge":1}}"#);
        hears(&two.motion, &text, start + Duration::from_millis(at));
    };
    let place = |x: f32| InputMsg::MouseMove { x, y: 0.0, mon: 0 };
    moves(0.25, 0);
    moves(0.5, 100);
    assert_eq!(worker.run(), [], "the click is not here yet");
    moves(0.75, 100 + door::WAIT_MOST.as_millis() as u64);
    assert_eq!(worker.run(), [place(0.5), place(0.75)]);
    moves(1.0, 600);
    assert_eq!(worker.run(), [place(1.0)], "it waited twice");
    let press = r#"{"t":"mouse_button","btn":"left","down":true,"x":0.125,"y":0,"mon":0,"edge":1}"#;
    hears(&two.keys, press, start + Duration::from_millis(700));
    moves(0.25, 710);
    let click = InputMsg::MouseButton {
        btn: Button::Left,
        down: true,
        x: 0.125,
        y: 0.0,
        mon: 0,
    };
    assert_eq!(worker.run(), [click, place(0.25)]);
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
/// know.
#[test]
fn every_pair_of_old_and_new_gives_the_host_the_same_input() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/fixtures/input-channels.json")).unwrap();
    let says = |age: &str| fixture["device_words"][age].as_array().unwrap().clone();
    let words = crate::input::fixed_words();
    assert_eq!(says("new"), words, "what this device says");
    assert!(!says("old").contains(&crate::input::RELIABLE_KEYS.into()));

    let one = fixture["one_channel"].as_array().unwrap();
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
    for frame in fixture["two_channels"].as_array().unwrap() {
        let channel = match frame[0].as_str().unwrap() {
            "keys" => &two.keys,
            _ => &two.motion,
        };
        hears(channel, &frame[1].to_string(), now);
    }
    assert_eq!(worker.run(), expected, "two channels");
}

/// What tells the two channels apart is their kind, as the device's end of a
/// real connection reads it: the viewer says it when it opens them.
#[tokio::test]
async fn the_channel_for_the_keys_is_the_reliable_ordered_one() {
    use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
    use webrtc::peer_connection::configuration::RTCConfiguration;
    let api = crate::test_net::api();
    let viewer = api.new_peer_connection(RTCConfiguration::default());
    let viewer = viewer.await.unwrap();
    let device = api.new_peer_connection(RTCConfiguration::default());
    let device = device.await.unwrap();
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
        let init = RTCDataChannelInit {
            ordered: Some(ordered),
            max_retransmits,
            max_packet_life_time,
            // Not the shipped viewer's: it names the channel for this test.
            protocol: Some(name.into()),
            ..Default::default()
        };
        let made = viewer.create_data_channel("input", Some(init)).await;
        made.unwrap();
    }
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
    let mut seen = Vec::new();
    while seen.len() < 5 {
        let next = tokio::time::timeout(Duration::from_secs(15), opened.recv());
        let Ok(Some(channel)) = next.await else { break };
        seen.push(channel);
    }
    viewer.close().await.unwrap();
    device.close().await.unwrap();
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
