// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5247 — the end of the process, for a hosts file in a folder of the test's own. The
//! ladders are in a task of a runtime, as the daemon's are, and the runtime ends as the
//! daemon's does.

use std::time::{Duration, Instant};

use super::super::exit::{AtExit, clear};
use super::*;

/// Long enough for a busy runner, and a hang is still told from it.
const WAIT: Duration = Duration::from_secs(5);

/// A runtime with a ladder for each domain in a task that never ends by itself.
fn daemon(s: &Scratch, domains: &'static [&'static str], enabled: bool) -> tokio::runtime::Runtime {
    let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    let path = s.hosts();
    let (up, is_up) = std::sync::mpsc::channel();
    rt.spawn(async move {
        let names = names(&[("alpha", [100, 64, 0, 14])]);
        let mut all: Vec<Ladder> = domains
            .iter()
            .map(|d| Ladder::at(path.clone(), (*d).into(), enabled))
            .collect();
        for l in &mut all {
            l.tick(&unanswered(1), &names, false);
        }
        up.send(()).unwrap();
        std::future::pending::<()>().await;
        drop(all);
    });
    is_up.recv().unwrap();
    rt
}

/// Every organisation's block goes, and every other byte stays, with what the file is
/// apart from its bytes.
#[test]
fn the_end_of_the_process_takes_out_the_block_of_every_organisation() {
    for original in [
        &b"::1 localhost\n2001:db8::5 fileserver\n"[..],
        b"# B\xfcro\r\n2001:db8::5 fileserver",
        b"",
    ] {
        let s = Scratch::with(original);
        let rt = daemon(&s, &["one.example", "two.example"], true);
        assert_eq!(count(&s.get(), BEGIN), 2);
        rt.shutdown_timeout(WAIT);
        assert_eq!(count(&s.get(), BEGIN), 2, "nobody told the ladders");

        assert_eq!(clear(&s.hosts(), WAIT), AtExit::Cleared);
        assert_eq!(s.get(), original);
        assert_eq!(clear(&s.hosts(), WAIT), AtExit::Nothing, "a second time");
    }
}

/// A process that wrote nothing has nothing there. It does not look: here somebody has
/// saved an old copy of the file since.
#[test]
fn a_process_with_no_block_in_the_file_leaves_it_alone() {
    for enabled in [false, true] {
        let s = Scratch::with(b"::1 localhost\n");
        let rt = daemon(&s, &["one.example"], enabled);
        if enabled {
            // On the rung, and back on DNS since.
            assert_eq!(count(&s.get(), BEGIN), 1);
            let mut l = Ladder::at(s.hosts(), "one.example".into(), true);
            l.tick(
                &unanswered(1),
                &names(&[("alpha", [100, 64, 0, 14])]),
                false,
            );
            rt.shutdown_timeout(WAIT);
            l.shutdown();
        } else {
            rt.shutdown_timeout(WAIT);
        }
        let old_copy = format!("::1 localhost\n{}", earlier("old.one.example"));
        s.put(old_copy.as_bytes());
        assert_eq!(clear(&s.hosts(), WAIT), AtExit::Nothing, "{enabled}");
        assert_eq!(s.get(), old_copy.as_bytes());
    }
}

/// A ladder that is still there writes nothing after the end has begun, whether it has
/// a block to write or one to change.
#[test]
fn no_ladder_writes_after_the_end_of_the_process() {
    let s = Scratch::with(b"::1 localhost\n");
    let (mut on_it, _) = on_the_rung(&s, "one.example");
    let mut not_yet = Ladder::at(s.hosts(), "two.example".into(), true);
    assert_eq!(clear(&s.hosts(), WAIT), AtExit::Cleared);
    for n in 1..4 {
        let names = names(&[("alpha", [100, 64, 0, n])]);
        on_it.tick(&unanswered(2), &names, false);
        not_yet.tick(&unanswered(2), &names, false);
        assert_eq!(s.get(), b"::1 localhost\n");
    }
}

/// A pass on its way ends first: the end of the process waits for it, up to its bound.
#[test]
fn a_pass_on_its_way_is_waited_for() {
    let s = Scratch::with(b"::1 localhost\n");
    let (_l, _) = on_the_rung(&s, "one.example");
    let pass = ladders();
    std::thread::scope(|t| {
        let end = t.spawn(|| clear(&s.hosts(), WAIT));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(count(&s.get(), BEGIN), 1);
        assert!(!end.is_finished());
        drop(pass);
        assert_eq!(end.join().unwrap(), AtExit::Cleared);
    });
    assert_eq!(s.get(), b"::1 localhost\n");
}

/// Past the bound the end of the process leaves the block where it is, and does not
/// begin with it later either: the process may be gone in the middle of that.
#[test]
fn the_end_of_the_process_waits_no_longer_than_its_bound() {
    let s = Scratch::with(b"::1 localhost\n");
    let (_l, _) = on_the_rung(&s, "one.example");
    let with_block = s.get();
    let bound = Duration::from_millis(100);
    let pass = ladders();
    let (tell, told) = std::sync::mpsc::channel();
    let path = s.hosts();
    let begun = Instant::now();
    std::thread::spawn(move || tell.send(clear(&path, bound)));
    let said = told.recv_timeout(WAIT);
    let took = begun.elapsed();
    drop(pass);
    assert!(matches!(said, Ok(AtExit::Left(_))), "{said:?}");
    assert!(took >= bound && took < WAIT, "{took:?}");

    std::thread::sleep(Duration::from_millis(200));
    drop(ladders());
    assert_eq!(s.get(), with_block);
}

/// A file that cannot be read is said, and nothing is written.
#[test]
fn a_file_that_cannot_be_cleared_is_said() {
    let s = Scratch::with(b"::1 localhost\n");
    let (_l, _) = on_the_rung(&s, "one.example");
    let with_block = s.get();
    s.unreadable();
    let said = clear(&s.hosts(), WAIT);
    assert!(matches!(said, AtExit::Left(_)), "{said:?}");
    s.readable_again(&with_block);
}

/// One that has begun gets as long again to end, and no longer. The file here is a
/// pipe: a read of it waits until somebody writes.
#[cfg(unix)]
#[test]
fn a_clear_that_has_begun_gets_as_long_again() {
    use std::os::unix::ffi::OsStrExt as _;
    // Half of it is the room a busy machine has on either side of the write.
    let bound = Duration::from_secs(1);
    for ends_in_time in [true, false] {
        let s = Scratch::with(b"::1 localhost\n");
        let (_l, _) = on_the_rung(&s, "one.example");
        std::fs::remove_file(s.hosts()).unwrap();
        let pipe = std::ffi::CString::new(s.hosts().as_os_str().as_bytes()).unwrap();
        // SAFETY: a name that ends in NUL.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);

        let begun = Instant::now();
        let (tell, told) = std::sync::mpsc::channel();
        std::thread::spawn({
            let path = s.hosts();
            move || tell.send(clear(&path, bound))
        });
        if ends_in_time {
            std::thread::sleep(bound * 3 / 2);
            s.put(b"::1 localhost\n");
        }
        let said = told.recv_timeout(bound * 2 + WAIT);
        let took = begun.elapsed();
        if ends_in_time {
            assert_eq!(said, Ok(AtExit::Cleared));
        } else {
            // The thread still reads. Nobody else gets its turn before it has ended.
            s.put(b"::1 localhost\n");
            assert!(matches!(said, Ok(AtExit::Left(_))), "{said:?}");
            assert!(took >= bound * 2, "{took:?}");
        }
        drop(ladders());
    }
}
