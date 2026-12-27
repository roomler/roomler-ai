// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Our program never waits for another program that has a file open, the overlay's
//! loop least of all: each open of the hosts file, and of the new one beside it, with
//! somebody there. Every file is in a folder of the test's own.

use roomler_no_wait::test_support::{Holder, Kind, between_the_opens, within};

use super::*;

/// Far more than a pass takes that waits for nobody.
const AT_ONCE: Duration = Duration::from_secs(4);
const THEIRS: &[u8] = b"# B\xfcro\r\n2001:db8::5 fileserver\r\n";

/// The kinds that let the file be written: a program that has it open to read and
/// shares it.
fn lets_us_write(kind: Kind) -> bool {
    matches!(kind, Kind::Level2 | Kind::R | Kind::Rh)
}

fn temp(s: &Scratch) -> PathBuf {
    s.0.join("hosts.roomler-tmp")
}

/// One pass on a thread of its own; `None` where it waits.
fn pass(path: &Path, entries: &[Entry]) -> Option<io::Result<bool>> {
    let (at, with) = (path.to_path_buf(), entries.to_vec());
    within(AT_ONCE, move || write_block(&at, &with))
}

/// The block brought up to date, and taken out, while another program has the file
/// open in each way there is, from before the pass to its end: done, or an error and
/// nothing written. Once it is let go of, the same pass goes through. By a new file,
/// and written in place.
#[test]
fn a_pass_over_a_file_in_use_ends_and_does_all_or_nothing() {
    for kind in Kind::EVERY {
        for (entries, in_place) in [
            (two(), false),
            (Vec::new(), false),
            (two(), true),
            (Vec::new(), true),
        ] {
            let what = format!("{kind:?}, {} names, in place: {in_place}", entries.len());
            let s = Scratch::with(THEIRS);
            assert!(write_block(&s.hosts(), &one()).unwrap());
            if in_place {
                std::fs::create_dir(temp(&s)).unwrap();
            }
            let before = s.get();
            let holder = Holder::of(&s.hosts(), kind);
            let done = pass(&s.hosts(), &entries);
            drop(holder);
            let done = done.unwrap_or_else(|| panic!("{what}: it waits"));
            assert_eq!(done.is_ok(), lets_us_write(kind), "{what}: {done:?}");
            match done {
                Ok(rewritten) => assert!(rewritten, "{what}"),
                Err(e) => {
                    assert!(e.to_string().contains("could not be"), "{what}: {e}");
                    assert_eq!(s.get(), before, "{what}");
                    assert!(write_block(&s.hosts(), &entries).unwrap(), "{what}");
                }
            }
            if entries.is_empty() {
                assert_eq!(s.get(), THEIRS, "{what}");
            } else {
                assert!(has(&s.get(), "fileserver"), "{what}");
                assert!(!write_block(&s.hosts(), &entries).unwrap(), "{what}");
            }
            let left = std::fs::read_dir(&s.0).unwrap().count();
            assert_eq!(left, 1 + usize::from(in_place), "{what}");
        }
    }
}

/// The new file is another program's before its rights are set: that ends, and says
/// so. With nobody there the rights are the old file's.
#[test]
fn the_rights_of_the_new_file_wait_for_nobody() {
    use std::os::windows::fs::OpenOptionsExt as _;
    const GENERIC_WRITE_AND_RIGHTS: u32 = 0x4000_0000 | 0x4_0000 | 0x8_0000;
    let s = Scratch::with(THEIRS);
    let mut how = std::fs::OpenOptions::new();
    how.write(true).create_new(true);
    how.access_mode(GENERIC_WRITE_AND_RIGHTS);
    for kind in [None, Some(Kind::Rh)] {
        let new = how.open(temp(&s)).unwrap();
        let old = std::fs::File::open(s.hosts()).unwrap();
        let holder = kind.map(|kind| Holder::of(&temp(&s), kind));
        let done = within(AT_ONCE, move || file::copy_rights(&old, &new));
        drop(holder);
        let done = done.unwrap_or_else(|| panic!("{kind:?}: it waits"));
        match (kind, done) {
            (None, Ok(())) => {}
            (Some(_), Err(e)) if roomler_no_wait::is_held(&e) => {}
            (_, done) => panic!("{kind:?}: {done:?}"),
        }
        std::fs::remove_file(temp(&s)).unwrap();
    }
}

/// The new file is another program's right after it was made: it is not the one that
/// takes the place, and the hosts file is written all the same.
#[test]
fn a_new_file_that_somebody_takes_is_given_up() {
    /// For its attributes alone: that open is let in beside ours.
    const ATTRIBUTES: u32 = 0x80;
    for kind in [Kind::Rw, Kind::Rwh] {
        let s = Scratch::with(THEIRS);
        let theirs = std::sync::Arc::new(Mutex::new(None));
        let (at, tmp, there) = (s.hosts(), temp(&s), theirs.clone());
        let done = within(AT_ONCE, move || {
            between_the_opens(move || {
                let mut there = there.lock().unwrap();
                if there.is_none() && tmp.exists() {
                    let holder = Holder::with(&tmp, kind, ATTRIBUTES, 7);
                    *there = Some(holder.expect("one is there"));
                }
            });
            super::super::write_block(0, &at, MINE, &one())
        });
        let came = theirs.lock().unwrap().take().is_some();
        let way = done.unwrap_or_else(|| panic!("{kind:?}: it waits"));
        assert!(came, "{kind:?}: nobody came: {way:?}");
        assert!(
            matches!(&way, Ok(Some(file::Way::InPlace(why))) if why.contains("another program")),
            "{kind:?}: {way:?}"
        );
        assert!(has(&s.get(), " alpha.myorg.example"), "{kind:?}");
        // The one that was theirs goes with the next write.
        assert!(write_block(&s.hosts(), &[]).unwrap());
        assert_eq!((s.get(), temp(&s).exists()), (THEIRS.to_vec(), false));
    }
}

/// The new file takes the name while no open of ours can write to it. Whoever takes
/// it at that moment, the pass ends and the hosts file has the block, by a new file or
/// written in place.
#[test]
fn a_new_file_takes_the_name_with_none_of_our_opens_to_write_left() {
    use std::os::windows::fs::OpenOptionsExt as _;
    const SHARES_NO_WRITING: u32 = 1 | 4;
    for kind in [None].into_iter().chain(Kind::EVERY.map(Some)) {
        let s = Scratch::with(THEIRS);
        let theirs = std::sync::Arc::new(Mutex::new((false, None)));
        let (at, tmp, there) = (s.hosts(), temp(&s), theirs.clone());
        let done = within(AT_ONCE, move || {
            between_the_opens(move || {
                let mut there = there.lock().unwrap();
                let mut how = std::fs::OpenOptions::new();
                how.read(true).share_mode(SHARES_NO_WRITING);
                if !there.0 && how.open(&tmp).is_ok() {
                    let holder = kind.and_then(|kind| Holder::try_of(&tmp, kind).ok());
                    *there = (true, holder);
                }
            });
            super::super::write_block(0, &at, MINE, &one())
        });
        let (nobody_writes, holder) = std::mem::take(&mut *theirs.lock().unwrap());
        assert!(nobody_writes, "{kind:?}: an open of ours could still write");
        let way = done.unwrap_or_else(|| panic!("{kind:?}: it waits"));
        assert!(matches!(way, Ok(Some(_))), "{kind:?}: {way:?}");
        assert!(has(&s.get(), " alpha.myorg.example"), "{kind:?}");
        drop(holder);
        assert!(write_block(&s.hosts(), &[]).unwrap(), "{kind:?}");
        assert_eq!((s.get(), temp(&s).exists()), (THEIRS.to_vec(), false));
    }
}

/// One that a killed run left is another program's: it stays where it is, and the
/// hosts file is written.
#[test]
fn a_temp_file_in_use_is_in_nobodys_way() {
    for kind in Kind::EVERY {
        let s = Scratch::with(THEIRS);
        std::fs::write(temp(&s), "left").unwrap();
        let holder = Holder::of(&temp(&s), kind);
        let done = pass(&s.hosts(), &one());
        drop(holder);
        let done = done.unwrap_or_else(|| panic!("{kind:?}: it waits"));
        assert!(done.unwrap(), "{kind:?}");
        assert!(has(&s.get(), " alpha.myorg.example"), "{kind:?}");
        assert!(write_block(&s.hosts(), &[]).unwrap(), "{kind:?}");
        assert_eq!((s.get(), temp(&s).exists()), (THEIRS.to_vec(), false));
    }
}

/// The ladder says it once, claims nothing, and its next tick after the file is let
/// go of writes the block.
#[test]
fn a_file_in_use_is_tried_again_by_the_next_tick() {
    let (lines, _guard) = crate::overlay::said::Lines::start();
    let map = names(&[("alpha", [100, 64, 0, 14])]);
    let s = Scratch::with(THEIRS);
    let holder = Holder::of(&s.hosts(), Kind::Batch);
    // Let go of here, or by itself where a tick waits for it.
    let (let_go, told) = std::sync::mpsc::channel::<()>();
    let holds = std::thread::spawn(move || {
        let _ = told.recv_timeout(AT_ONCE);
        drop(holder);
    });
    let began = Instant::now();
    let mut l = ladder(&s, true);
    for _ in 0..8 {
        l.tick(&unanswered(1), &map, false);
        assert!(!l.is_active());
    }
    assert!(began.elapsed() < AT_ONCE / 2, "{:?}", began.elapsed());
    assert_eq!(warned(&lines).len(), 1, "{:?}", warned(&lines));
    drop(let_go);
    holds.join().unwrap();
    l.tick(&unanswered(1), &map, false);
    assert!(l.is_active());
    assert!(has(&s.get(), " alpha.myorg.example"));
}

/// The teardown has no next tick, so it asks for longer.
#[test]
fn the_teardown_asks_for_the_file_for_longer() {
    let map = names(&[("alpha", [100, 64, 0, 14])]);
    let s = Scratch::with(THEIRS);
    let mut l = ladder(&s, true);
    l.tick(&unanswered(1), &map, false);
    assert!(has(&s.get(), " alpha.myorg.example"));
    let gone = Holder::of(&s.hosts(), Kind::Batch).lets_go(Duration::ZERO);
    l.shutdown();
    gone.join().unwrap();
    assert_eq!(s.get(), THEIRS);
}

/// Nor has the end of the process, and no ladder is there to do it later.
#[test]
fn the_end_of_the_process_asks_for_the_file_for_longer() {
    let s = Scratch::with(THEIRS);
    let _ladders = ["one.example", "two.example"].map(|d| on_the_rung(&s, d));
    assert_eq!(count(&s.get(), BEGIN), 2);
    let gone = Holder::of(&s.hosts(), Kind::Batch).lets_go(Duration::ZERO);
    let done = exit::clear(&s.hosts(), exit::WAIT);
    gone.join().unwrap();
    assert_eq!((done, s.get()), (AtExit::Cleared, THEIRS.to_vec()));
}

/// A file that stays in use to the end does not make the end of the process longer: its
/// own answer comes within the bound, and it is not that nothing came. The file is as it
/// was, or our blocks are out of it. One of each, for the other tests wait meanwhile.
#[test]
fn the_end_of_the_process_leaves_a_file_that_stays_in_use() {
    for kind in [Kind::Batch, Kind::Rh] {
        let s = Scratch::with(THEIRS);
        let (_l, _) = on_the_rung(&s, "one.example");
        let before = s.get();
        let holder = Holder::of(&s.hosts(), kind);
        let at = s.hosts();
        let done = within(AT_ONCE, move || exit::clear(&at, exit::WAIT));
        drop(holder);
        match done.unwrap_or_else(|| panic!("{kind:?}: it waits")) {
            AtExit::Cleared if lets_us_write(kind) => assert_eq!(s.get(), THEIRS, "{kind:?}"),
            AtExit::Left(why) if !lets_us_write(kind) && why.contains("another program") => {
                assert_eq!(s.get(), before, "{kind:?}");
            }
            done => panic!("{kind:?}: {done:?}"),
        }
    }
}

/// It asks again only where somebody else is at the file: another try gives UTF-16
/// text no other answer.
#[test]
fn the_teardown_makes_no_second_pass_over_a_file_that_nobody_has() {
    let map = names(&[("alpha", [100, 64, 0, 14])]);
    let at_once = (0..5).any(|_| {
        let s = Scratch::with(THEIRS);
        let mut l = ladder(&s, true);
        l.tick(&unanswered(1), &map, false);
        std::fs::write(s.hosts(), b"\xff\xfe#\0\r\0\n\0").unwrap();
        let began = Instant::now();
        l.shutdown();
        assert!(!l.is_active());
        began.elapsed() < AT_THE_END / 2
    });
    assert!(at_once, "it asked to its end");
}

/// A pass holds the lock of all organisations, so the teardown's tries leave it free
/// between two: another organisation's pass comes in between.
#[test]
fn the_teardown_lets_the_other_organisations_pass() {
    let came_between = (0..20).any(|_| {
        let s = Scratch::with(THEIRS);
        let (mut a, _) = on_the_rung(&s, "one.example");
        let (mut b, map) = on_the_rung(&s, "two.example");
        let holder = Holder::of(&s.hosts(), Kind::Batch);
        let ends = std::thread::spawn(move || {
            a.shutdown();
            Instant::now()
        });
        while !holder.was_asked() && !ends.is_finished() {
            std::thread::yield_now();
        }
        // By itself where the tick waits for it, well after the teardown's end.
        let gone = holder.lets_go(AT_THE_END * 2);
        b.tick(&unanswered(1), &map, false);
        let passed = Instant::now();
        let ended = ends.join().unwrap();
        gone.join().unwrap();
        ended > passed + AT_THE_END / 5
    });
    assert!(came_between, "its lock is free for nobody before its end");
}
