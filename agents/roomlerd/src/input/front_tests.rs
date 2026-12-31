// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3316 — what a controller lets go of while a window with more rights than
//! this worker is in front. Through the arbiter's queue and its worker's own
//! code, on a stand-in machine that does what Windows did in the field: it
//! takes nothing from the worker then, and does not say so.

use super::*;
use crate::presence::{Notes, Tracker};

const CTRL: u32 = 0xe0;
const ALT_GR: u32 = 0xe6;
const LETTER: u32 = 0x04;
const LEFT: Held = Held::Btn(Button::Left);

/// The machine behind [`Keeps`].
#[derive(Default)]
pub(super) struct Machine {
    /// The window in front has more rights than the worker.
    above: bool,
    /// Such a window comes to the front as the worker's next input goes in.
    comes_up: bool,
    /// The window in front goes right behind the worker's next input, which it
    /// has refused.
    goes: bool,
    /// The worker takes the window for one that refuses its input, and it does
    /// not.
    wrongly: bool,
    /// What it holds down.
    down: HashSet<Held>,
    /// Its clock, in ms, and that of the last input it took.
    now: u32,
    last_input: u32,
    /// When the worker noted inputs of its own.
    noted: Notes,
    /// Who touched it, as presence tells it.
    tracker: Tracker,
    /// How often presence reads it by itself: at every step, or as the daemon's
    /// sampler does (#5512).
    every: u32,
    read_at: u32,
}

impl Machine {
    /// An input of the worker's goes in.
    pub(super) fn takes(&mut self, msg: &InputMsg) {
        self.sample();
        self.noted.note(self.now);
        self.above |= std::mem::take(&mut self.comes_up);
        if self.above && !self.wrongly {
            self.above = !std::mem::take(&mut self.goes);
            return;
        }
        self.last_input = self.now;
        if let Some(held) = Held::pressed_by(msg) {
            self.down.insert(held);
        } else if let Some(held) = Held::let_go_by(msg) {
            self.down.remove(&held);
        }
    }
    /// A person at the machine touches a key, a button or the mouse.
    fn touched(&mut self) {
        self.sample();
        self.last_input = self.now;
        self.sample();
    }
    fn sample(&mut self) {
        if self.now - self.read_at >= self.every {
            self.read();
        }
    }
    fn read(&mut self) {
        self.read_at = self.now;
        self.tracker.observe(self.last_input, &self.noted.ticks());
    }
}

/// The worker's reads of that machine, with what Windows was read to answer.
pub(super) struct InFront(pub(super) Arc<std::sync::Mutex<Machine>>);

impl Front for InFront {
    fn refuses(&self) -> Option<bool> {
        Some(self.0.lock().unwrap().above)
    }
    /// ⚠️ Under such a window a normal program reads that nothing is down.
    fn down(&self, held: Held) -> bool {
        let machine = self.0.lock().unwrap();
        !machine.above && machine.down.contains(&held)
    }
    fn person_idle(&self) -> Option<Duration> {
        let mut machine = self.0.lock().unwrap();
        machine.read();
        let now = machine.now;
        let ago = machine.tracker.person_ms_ago(now);
        ago.map(Duration::from_millis)
    }
}

/// A worker with one viewer that may input, and a machine nobody has touched
/// for a minute.
fn one_viewer() -> (Arbiter, WorkerHere, ObjectId) {
    let (arbiter, mut worker) = WorkerHere::new();
    let viewer = joins(&arbiter);
    worker.machine().touched();
    passes(&mut worker, 60_000);
    (arbiter, worker, viewer)
}

fn joins(arbiter: &Arbiter) -> ObjectId {
    let session = ObjectId::new();
    let stash = || Arc::new(tokio::sync::Mutex::new(None));
    arbiter.session_open(session, "viewer".into(), true, None, stash(), stash());
    session
}

impl WorkerHere {
    fn machine(&self) -> std::sync::MutexGuard<'_, Machine> {
        self.machine.lock().unwrap()
    }
}

/// `ms` pass on the machine's clock and for the worker's tasks: what the
/// worker put in meanwhile.
fn passes(worker: &mut WorkerHere, ms: u32) -> Vec<InputMsg> {
    let mut reached = worker.run();
    let mut left = ms;
    while left > 0 {
        let step = left.min(50);
        left -= step;
        {
            let mut machine = worker.machine();
            machine.now += step;
            machine.sample();
        }
        reached.append(&mut worker.after(Duration::from_millis(step.into())));
    }
    reached
}

fn key(code: u32, down: bool) -> InputMsg {
    InputMsg::Key {
        code,
        down,
        mods: 0,
    }
}
fn button(btn: Button, down: bool) -> InputMsg {
    InputMsg::MouseButton {
        btn,
        down,
        x: 0.5,
        y: 0.5,
        mon: 0,
    }
}
fn moved(x: f32) -> InputMsg {
    InputMsg::MouseMove { x, y: 0.5, mon: 0 }
}

/// A second, the bar of the field's read.
const SOON: u32 = 1_000;
/// Many looks.
const LONG: u32 = 30_000;

/// The controller's key, AltGr (which is two keys) and button, down in a
/// normal window and let go once Event Viewer stands in front of it. In the
/// field each stayed down for good. Now each comes up when a normal window is
/// back, once.
#[test]
fn what_is_let_go_under_a_window_above_comes_up_when_it_is_gone() {
    let left = Button::Left;
    for (down, up, again) in [
        (
            vec![key(CTRL, true)],
            vec![key(CTRL, false)],
            vec![key(CTRL, false)],
        ),
        (
            vec![key(CTRL, true), key(ALT_GR, true)],
            vec![key(ALT_GR, false), key(CTRL, false)],
            vec![key(ALT_GR, false), key(CTRL, false)],
        ),
        (
            vec![button(left, true)],
            vec![button(left, false)],
            vec![InputMsg::MouseRelease { btn: left }],
        ),
    ] {
        let (arbiter, mut worker, a) = one_viewer();
        for msg in &down {
            arbiter.event(a, msg.clone());
        }
        assert_eq!(worker.run(), down);
        worker.machine().above = true;
        for msg in &up {
            arbiter.event(a, msg.clone());
        }
        assert_eq!(passes(&mut worker, LONG), up, "put in once, and refused");
        assert_eq!(worker.machine().down.len(), down.len());

        worker.machine().above = false;
        assert_eq!(passes(&mut worker, SOON), again);
        assert!(worker.machine().down.is_empty());
        assert_eq!(passes(&mut worker, LONG), [], "let go once");
    }
}

/// The controller goes on as soon as the normal window is back, before any
/// look: the letter must not become Ctrl+letter.
#[test]
fn the_next_event_finds_the_key_up() {
    let (arbiter, mut worker, a) = one_viewer();
    arbiter.event(a, key(CTRL, true));
    worker.run();
    worker.machine().above = true;
    arbiter.event(a, key(CTRL, false));
    worker.run();
    worker.machine().above = false;
    arbiter.event(a, key(LETTER, true));
    assert_eq!(worker.run(), [key(CTRL, false), key(LETTER, true)]);
    assert_eq!(worker.machine().down, HashSet::from([Held::Key(LETTER)]));
}

/// The session ends while the window is in front, with a key let go before it
/// and a button that is still down: the viewer hung up (its channels close
/// first), or it simply vanished, and only the session's end comes. No session
/// is left when the window goes.
#[test]
fn a_session_that_ends_under_it_leaves_nothing_down() {
    for vanished in [false, true] {
        let (arbiter, mut worker, a) = one_viewer();
        let lock = tokio::sync::watch::Sender::new(Observed::user_desktop(
            crate::lock_state::LockState::Unlocked,
        ));
        let input = worker.input(&arbiter, a, &lock);
        assert!(input.takes(key(CTRL, true)));
        assert!(input.takes(button(Button::Left, true)));
        worker.run();
        worker.machine().above = true;
        assert!(input.takes(key(CTRL, false)));
        if !vanished {
            input.closed();
        }
        drop(lock);
        arbiter.session_closed(a);
        passes(&mut worker, LONG);
        assert_eq!(worker.state.session_count(), 0);
        assert_eq!(worker.machine().down.len(), 2, "vanished: {vanished}");

        worker.machine().above = false;
        passes(&mut worker, SOON);
        assert_eq!(worker.machine().down, HashSet::new(), "{vanished}");
        assert_eq!(passes(&mut worker, LONG), [], "let go once");
    }
}

/// Ctrl+Shift+Esc on an administrator's machine: the window comes to the front
/// as the keys come up, after the worker looked and before Windows had the
/// release.
#[test]
fn a_window_that_comes_up_with_the_release_is_seen_by_the_look_after_it() {
    let (arbiter, mut worker, a) = one_viewer();
    arbiter.event(a, key(CTRL, true));
    worker.run();
    worker.machine().comes_up = true;
    arbiter.event(a, key(CTRL, false));
    passes(&mut worker, LONG);
    assert_eq!(worker.machine().down, HashSet::from([Held::Key(CTRL)]));
    worker.machine().above = false;
    // The next one comes up right as the key is let go again.
    worker.machine().comes_up = true;
    assert_eq!(passes(&mut worker, LONG), [key(CTRL, false)]);
    assert_eq!(worker.machine().down, HashSet::from([Held::Key(CTRL)]));
    worker.machine().above = false;
    assert_eq!(passes(&mut worker, SOON), [key(CTRL, false)]);
    assert!(worker.machine().down.is_empty());
}

/// The other way round: the window is in front as the key is let go, or as the
/// viewer leaves with it down, and is gone a moment later. Only a look BEFORE
/// the release goes in can say that it was refused: one behind it finds a normal
/// window, and the key would stay down.
#[test]
fn a_window_that_goes_right_behind_the_release_has_refused_it() {
    for leaves in [false, true] {
        let (arbiter, mut worker, a) = one_viewer();
        arbiter.event(a, key(CTRL, true));
        worker.run();
        worker.machine().above = true;
        worker.machine().goes = true;
        if leaves {
            arbiter.session_closed(a);
        } else {
            arbiter.event(a, key(CTRL, false));
        }
        assert_eq!(worker.run(), [key(CTRL, false)], "leaves: {leaves}");
        assert!(!worker.machine().above, "the window is gone");
        assert_eq!(worker.machine().down, HashSet::from([Held::Key(CTRL)]));
        assert_eq!(
            passes(&mut worker, SOON),
            [key(CTRL, false)],
            "leaves: {leaves}"
        );
        assert!(worker.machine().down.is_empty(), "leaves: {leaves}");
    }
}

/// The queue is full as the look comes: the injector is behind, and 512
/// commands wait. A look that was dropped would never be asked for again, and
/// the key would stay down until the next event of whoever comes next.
#[test]
fn a_full_queue_loses_no_look() {
    let (arbiter, mut worker, a) = one_viewer();
    arbiter.event(a, key(CTRL, true));
    worker.run();
    worker.machine().above = true;
    arbiter.event(a, key(CTRL, false));
    worker.run();
    for _ in 0..QUEUE {
        arbiter.event(a, moved(0.1));
    }
    arbiter.event(a, moved(0.9));
    let soon = Duration::from_millis(SOON.into());
    worker.rt.block_on(async { tokio::time::sleep(soon).await });
    assert_eq!(worker.run(), vec![moved(0.1); QUEUE], "it was full");

    worker.machine().above = false;
    assert_eq!(passes(&mut worker, SOON), [key(CTRL, false)]);
    assert!(worker.machine().down.is_empty());
}

/// Nothing is held back for such a window: whatever the controller sends goes
/// in as before, so a window wrongly taken for one costs nobody any input. And
/// a release that did land is not repeated: a second right-button-up would
/// open a menu.
#[test]
fn a_window_wrongly_taken_for_one_costs_nothing() {
    let (arbiter, mut worker, a) = one_viewer();
    {
        let mut machine = worker.machine();
        machine.above = true;
        machine.wrongly = true;
    }
    let right = Button::Right;
    let sent = [
        moved(0.1),
        button(right, true),
        button(right, false),
        InputMsg::KeyText { text: "x".into() },
        key(CTRL, true),
        key(CTRL, false),
    ];
    for msg in &sent {
        arbiter.event(a, msg.clone());
    }
    assert_eq!(passes(&mut worker, LONG), sent);
    worker.machine().above = false;
    assert_eq!(passes(&mut worker, LONG), []);
}

/// A person at the machine closes the window with the mouse there, so they may
/// hold the key too, and Windows keeps one state for both. A key in a hand
/// repeats, and a hand on a button moves the mouse. So the key comes up once
/// they have touched nothing for a moment, and not before.
#[test]
fn a_person_at_the_machine_is_waited_for() {
    let (arbiter, mut worker, a) = one_viewer();
    arbiter.event(a, key(CTRL, true));
    worker.run();
    worker.machine().above = true;
    arbiter.event(a, key(CTRL, false));
    passes(&mut worker, LONG);
    worker.machine().touched();
    worker.machine().above = false;
    assert_eq!(passes(&mut worker, 1_400), []);
    assert_eq!(passes(&mut worker, 600), [key(CTRL, false)]);
    assert!(worker.machine().down.is_empty());
}

/// The person holds the same key as the normal window comes back, and lets go
/// of it later. It is theirs: the worker puts nothing in, then or after.
#[test]
fn a_persons_own_key_is_never_let_go() {
    let (arbiter, mut worker, a) = one_viewer();
    arbiter.event(a, key(CTRL, true));
    arbiter.event(a, button(Button::Left, true));
    worker.run();
    worker.machine().above = true;
    arbiter.event(a, key(CTRL, false));
    arbiter.event(a, button(Button::Left, false));
    passes(&mut worker, LONG);
    worker.machine().above = false;
    for _ in 0..100 {
        worker.machine().touched();
        assert_eq!(passes(&mut worker, 50), [], "their key repeats");
    }
    // They hold the button on, and nothing moves for some seconds.
    worker.machine().down.remove(&Held::Key(CTRL));
    worker.machine().touched();
    assert_eq!(passes(&mut worker, 9_000), []);
    worker.machine().touched();
    worker.machine().down.remove(&LEFT);
    assert_eq!(passes(&mut worker, LONG), []);
}

/// #5512 — the controller moves the pointer, and a moment later lets go of the
/// button under a window that refuses it: noted, and nothing the machine got.
/// Presence reads it twice a second, so it can see both at once, and took the
/// move for a person's: the button then waited out their hand, ten seconds.
#[test]
fn a_refused_release_behind_the_controllers_own_move_shows_no_person() {
    let (arbiter, mut worker, a) = one_viewer();
    let left = Button::Left;
    arbiter.event(a, button(left, true));
    worker.run();
    passes(&mut worker, 1_000);
    {
        let mut machine = worker.machine();
        machine.every = 500;
        machine.read();
    }
    arbiter.event(a, moved(0.2));
    assert_eq!(passes(&mut worker, 300), [moved(0.2)]);
    worker.machine().above = true;
    arbiter.event(a, button(left, false));
    assert_eq!(worker.run(), [button(left, false)], "put in, and refused");
    worker.machine().above = false;
    assert_eq!(
        passes(&mut worker, SOON),
        [InputMsg::MouseRelease { btn: left }]
    );
    assert!(worker.machine().down.is_empty());
}

/// The controller's own input moves the machine's idle clock as a person's
/// does. A controller who never stops moving the pointer is no person at the
/// machine: the button comes up ahead of their next click, which would
/// otherwise be no click at all.
#[test]
fn a_viewer_who_never_stops_moving_is_no_person_at_the_machine() {
    let (arbiter, mut worker, a) = one_viewer();
    let left = Button::Left;
    arbiter.event(a, button(left, true));
    worker.run();
    let mut x = 0.0;
    let mut moves_for = |worker: &mut WorkerHere, steps: u32| {
        let mut reached = Vec::new();
        for _ in 0..steps {
            x = 0.5 - x;
            arbiter.event(a, moved(x));
            reached.append(&mut passes(worker, 50));
        }
        reached.retain(|m| !matches!(m, InputMsg::MouseMove { .. }));
        reached
    };
    moves_for(&mut worker, 100);
    worker.machine().above = true;
    arbiter.event(a, button(left, false));
    assert_eq!(moves_for(&mut worker, 100), [button(left, false)]);
    worker.machine().above = false;
    let mut reached = moves_for(&mut worker, 1);
    arbiter.event(a, button(left, true));
    reached.append(&mut worker.run());
    let up = InputMsg::MouseRelease { btn: left };
    assert_eq!(reached, [up, button(left, true)]);
}

/// The viewer presses the key again while the window is still in front. It is
/// in their hand, so nothing lets go of it when the window is gone: their own
/// release does.
#[test]
fn a_key_the_viewer_holds_again_is_left_to_them() {
    let (arbiter, mut worker, a) = one_viewer();
    arbiter.event(a, key(CTRL, true));
    worker.run();
    worker.machine().above = true;
    for down in [false, true] {
        arbiter.event(a, key(CTRL, down));
    }
    passes(&mut worker, SOON);
    worker.machine().above = false;
    assert_eq!(passes(&mut worker, LONG), []);
    assert_eq!(worker.machine().down, HashSet::from([Held::Key(CTRL)]));
    arbiter.event(a, key(CTRL, false));
    assert_eq!(passes(&mut worker, LONG), [key(CTRL, false)]);
    assert!(worker.machine().down.is_empty());
}

/// Two viewers hold the same button, and one lets go of it under the window.
/// It stays down for the other, whose own release ends it.
#[test]
fn what_another_viewer_still_holds_is_left_to_them() {
    let (arbiter, mut worker, a) = one_viewer();
    let b = joins(&arbiter);
    let left = Button::Left;
    arbiter.event(a, button(left, true));
    arbiter.event(b, button(left, true));
    worker.run();
    worker.machine().above = true;
    arbiter.event(a, button(left, false));
    passes(&mut worker, SOON);
    worker.machine().above = false;
    assert_eq!(passes(&mut worker, LONG), []);
    assert_eq!(worker.machine().down, HashSet::from([LEFT]));
    arbiter.session_closed(b);
    let up = InputMsg::MouseRelease { btn: left };
    assert_eq!(passes(&mut worker, LONG), [up]);
    assert!(worker.machine().down.is_empty());
}

/// The console locks before the window is gone: the lock holds the repeat back
/// as it holds everything else, and what is still down afterwards comes up. A
/// button, since a modifier would come up by the hold's own road.
#[test]
fn a_lock_on_top_of_it_holds_the_repeat_back() {
    use crate::lock_state::LockState;
    let (free, held) = (
        Observed::user_desktop(LockState::Unlocked),
        Observed::user_desktop(LockState::Locked),
    );
    let (arbiter, mut worker, a) = one_viewer();
    let row = tokio::sync::watch::Sender::new(free);
    let input = worker.input(&arbiter, a, &row);
    assert!(input.takes(button(Button::Left, true)));
    worker.run();
    worker.machine().above = true;
    assert!(input.takes(button(Button::Left, false)));
    passes(&mut worker, SOON);
    worker.host.send_replace(held);
    row.send_replace(held);
    worker.machine().above = false;
    assert_eq!(passes(&mut worker, LONG), [], "nothing under the lock");
    worker.host.send_replace(free);
    row.send_replace(free);
    let btn = Button::Left;
    assert_eq!(passes(&mut worker, SOON), [InputMsg::MouseRelease { btn }]);
    assert!(worker.machine().down.is_empty());
}
