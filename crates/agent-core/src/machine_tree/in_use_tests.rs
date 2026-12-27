// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! An entry of the machine folder that another program has open and has not let
//! go of: every open of the folder's repair, check and reads ends, and says it
//! apart from "it is not there" and from "it is not the machine's".

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::test_support::{elevated_or_skip, enrolled_tree, junction, program_data};
use super::*;
use crate::no_wait::test_support::{Holder, Kind, done_beside, until_asked, within};

/// Far more than a call here takes that waits for nobody.
const AT_ONCE: Duration = Duration::from_secs(8);

/// Nothing repaired and nothing judged: what this account may read is taken,
/// so a case needs no administrator.
const BY_ITS_OPEN: Switches = Switches {
    repair: false,
    check: false,
    held: true,
};

/// A machine folder with a config, made by this process.
fn a_tree(root: &Path) -> MachineTree {
    let tree = MachineTree::under(root);
    std::fs::create_dir_all(tree.folder()).expect("the folder");
    std::fs::write(tree.config(), "agent_token = \"t\"\n").expect("the config");
    tree
}

fn ends<T: Send + 'static>(act: impl FnOnce() -> T + Send + 'static) -> T {
    within(AT_ONCE, act).expect("it waits for the other program")
}

#[test]
fn a_config_in_use_is_there_and_never_absent() {
    for kind in Kind::STOP_A_READ {
        let root = tempfile::tempdir().unwrap();
        let tree = a_tree(root.path());
        assert_eq!(private_machine_config(&tree, BY_ITS_OPEN), Ok(()));
        let holder = Holder::of(&tree.config(), kind);
        let of = tree.clone();
        let got = ends(move || private_machine_config(&of, BY_ITS_OPEN));
        assert!(matches!(got, Err(Refusal::Held(_))), "{kind:?}: {got:?}");
        let of = tree.clone();
        assert!(ends(move || machine_config_opens(&of, BY_ITS_OPEN)));
        let of = tree.clone();
        let opened = ends(move || match open_config(&of, &of.config()) {
            ConfigOpen::Held(why) => why,
            _ => panic!("{kind:?}: not held"),
        });
        assert!(opened.contains("config.toml"), "{opened}");
        drop(holder);
        assert_eq!(private_machine_config(&tree, BY_ITS_OPEN), Ok(()));
        std::fs::remove_file(tree.config()).unwrap();
        let got = private_machine_config(&tree, BY_ITS_OPEN);
        assert_eq!(got, Err(Refusal::Absent), "one that is not there is not");
        assert!(!machine_config_opens(&tree, BY_ITS_OPEN));
    }
}

/// The whole chain of a sealed machine folder: the config, and a key file that
/// the check judges with it.
#[test]
fn a_sealed_entry_in_use_is_held_and_not_refused_as_a_strangers() {
    if !elevated_or_skip("the check of an entry in use") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let tree = enrolled_tree(root.path());
    assert_eq!(private_machine_config(&tree, Switches::ON), Ok(()));
    let key = tree.keys().join("66f0c0ffee00000000000a01.json");
    for path in [tree.config(), key] {
        let holder = Holder::of(&path, Kind::Batch);
        let of = tree.clone();
        let got = ends(move || private_machine_config(&of, Switches::ON));
        assert!(
            matches!(got, Err(Refusal::Held(_))),
            "{}: {got:?}",
            path.display()
        );
        let of = tree.clone();
        assert!(ends(move || machine_config_opens(&of, Switches::ON)));
        drop(holder);
        assert_eq!(private_machine_config(&tree, Switches::ON), Ok(()));
    }
}

/// An open that may change the entry's DACL is told that it is in use, and
/// does not go on as one that may only read it.
#[test]
fn an_open_for_the_repair_does_not_fall_back_to_a_read() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("file.txt");
    std::fs::write(&path, "x").unwrap();
    let of = path.clone();
    let free = win::open(&of, win::Kind::File, false, true).expect("opens");
    assert!(free.expect("there").writable, "control");
    // This holder is asked to let go by who may write, and by no reader.
    let _holder = Holder::of(&path, Kind::Filter);
    let got = ends(move || {
        win::open(&of, win::Kind::File, false, true).map(|e| e.map(|entry| entry.writable))
    });
    assert!(matches!(&got, Err(not) if not.held), "{got:?}");
}

/// A change by handle, of a file or a folder that `Kind::Rh` has: the ones of
/// the tree, and [`held`]'s. Its deadline is there already.
type Change = fn(&std::fs::File) -> std::io::Result<()>;

/// Every change by handle ends while another program has the entry, says that
/// it is held, and leaves the entry its name and its DACL. It goes through once
/// the entry is let go of.
#[test]
fn an_entry_in_use_is_neither_deleted_nor_given_another_dacl() {
    const DELETE: u32 = 0x1_0000;
    const READ_CONTROL: u32 = 0x2_0000;
    const WRITE_DAC: u32 = 0x4_0000;
    const DACL: &str = "D:P(A;;FA;;;WD)";
    let changes: [(&str, bool, Change); 6] = [
        ("delete", false, |f| {
            win::delete_by_handle(f, Deadline::one_ask())
        }),
        ("set as found", false, |f| {
            win::set_own(f, DACL, true, Deadline::one_ask())
        }),
        ("set as found, a folder", true, |f| {
            win::set_own(f, DACL, true, Deadline::one_ask())
        }),
        ("seal", false, |f| {
            let everyone = Ace {
                kind: 0,
                flags: 0,
                mask: 0x1F_01FF,
                sid: "S-1-1-0".into(),
            };
            win::write_sd(f, false, Some((&[everyone], true)), Deadline::one_ask())
        }),
        ("held: seal", false, |f| {
            held::set_own_sd(f, DACL, false, Deadline::one_ask())
        }),
        ("held: seal a folder", true, |f| {
            held::set_own_sd(f, DACL, false, Deadline::one_ask())
        }),
    ];
    for (what, a_folder, change) in changes {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("entry");
        if a_folder {
            std::fs::create_dir(&path).unwrap();
        } else {
            std::fs::write(&path, "x").unwrap();
        }
        let ours = || {
            use std::os::windows::fs::OpenOptionsExt as _;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x200_0000;
            let mut open = std::fs::OpenOptions::new();
            open.access_mode(DELETE | WRITE_DAC | READ_CONTROL)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
            open.open(&path).expect("opens")
        };
        let dacl = || win::read_found(&ours()).expect("reads").1;
        let before = dacl();
        let holder = Holder::of(&path, Kind::Rh);
        let held = |done: &Option<std::io::Result<()>>| matches!(done, Some(Err(_)));
        let done = until_asked(&holder, held, || {
            let file = ours();
            done_beside(Some(&holder), AT_ONCE, move || change(&file))
        });
        let asked = holder.was_asked();
        drop(holder);
        let done = done.unwrap_or_else(|| panic!("{what}: it waits"));
        let e = done.expect_err(what);
        assert!(crate::no_wait::is_held(&e), "{what}: {e}");
        assert!(asked, "{what}");
        assert_eq!(dacl(), before, "{what}");
        change(&ours()).expect(what);
        if what == "delete" {
            assert!(!path.exists(), "{what}");
        } else {
            assert_ne!(dacl(), before, "{what}");
        }
    }
}

#[test]
fn a_file_of_a_held_folder_in_use_is_said_to_be_so() {
    for open_for in [OpenFor::Read, OpenFor::Delete] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file.txt");
        std::fs::write(&path, "x").unwrap();
        let holder = Holder::of(&path, Kind::Batch);
        let at = root.path().to_path_buf();
        let not = ends(move || {
            let held = HeldPath::base(&at).unwrap().into_folder();
            held.file("file.txt", open_for).map(drop)
        })
        .expect_err("held");
        assert!(not.held && not.why.contains("file.txt"), "{not:?}");
        assert!(matches!(Refusal::from(not), Refusal::Held(_)));
        drop(holder);
        let held = HeldPath::base(root.path()).unwrap().into_folder();
        assert!(held.file("file.txt", open_for).unwrap().is_some());
        assert!(held.file("other.txt", open_for).unwrap().is_none());
        junction(&root.path().join("link"), root.path());
        let link = held.file("link", open_for).map(drop).expect_err("a link");
        assert!(
            !link.held && link.why.contains("not a plain file"),
            "{link:?}"
        );
    }
}

/// A range that another program has locked: the file opens, and cannot be read.
#[test]
fn a_file_with_a_locked_range_is_in_use() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("file.txt");
    std::fs::write(&path, "x").unwrap();
    let locked = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    locked.lock().unwrap();
    let held = HeldPath::base(root.path()).unwrap();
    let refused = held.read_file("file.txt", 64).expect_err("locked");
    assert!(matches!(refused.why, Why::Held), "{refused}");
    let refused = held.read_file_tail("file.txt", 64).expect_err("locked");
    assert!(matches!(refused.why, Why::Held), "{refused}");
    let file = held.folder().file("file.txt", OpenFor::Read).unwrap();
    let not = file.expect("opens").read_bytes(64).expect_err("locked");
    assert!(not.held, "{not:?}");
    locked.unlock().unwrap();
    assert_eq!(held.read_file("file.txt", 64).unwrap().unwrap(), b"x");
}

/// An elevated save judges a file it would keep aside: one in use is not known
/// to be a stranger's, so the save stops, and the file stays where it is.
#[test]
fn a_file_in_use_is_not_judged_as_not_the_machines() {
    let root = tempfile::tempdir().unwrap();
    let tree = a_tree(root.path());
    let path = tree.config();
    assert!(
        judged_file(&root.path().join("none"), &Ok(()))
            .unwrap()
            .is_none()
    );
    let holder = Holder::of(&path, Kind::Batch);
    let of = path.clone();
    let why = ends(move || judged_file(&of, &Ok(()))).expect_err("not judged");
    assert!(why.contains("config.toml") && why.contains("run"), "{why}");
    drop(holder);
    assert!(judged_file(&path, &Ok(())).is_ok());
}

/// The entries of one pass share its time.
#[test]
fn a_pass_over_many_entries_in_use_takes_the_time_of_one() {
    if !elevated_or_skip("the repair of many entries in use") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let tree = enrolled_tree(&program_data(root.path()));
    let mut paths: Vec<PathBuf> = vec![tree.config(), tree.prev()];
    for n in 0..14 {
        let key = tree
            .keys()
            .join(format!("66f0c0ffee00000000000b{n:02}.json"));
        std::fs::write(&key, br#"{"version":1}"#).unwrap();
        paths.push(key);
    }
    let _holders: Vec<Holder> = paths.iter().map(|p| Holder::of(p, Kind::Batch)).collect();
    let start = Instant::now();
    let of = tree.clone();
    let got = ends(move || private_machine_config(&of, Switches::ON));
    let took = start.elapsed();
    assert!(matches!(got, Err(Refusal::Held(_))), "{got:?}");
    assert!(took < Duration::from_millis(2500), "{took:?}");
}

/// The caller's deadline is the one of the whole pass.
#[test]
fn a_caller_with_time_asks_as_long_as_it_has() {
    let root = tempfile::tempdir().unwrap();
    let tree = a_tree(root.path()).asking_until(Deadline::after(AT_ONCE));
    let holder = Holder::of(&tree.config(), Kind::Batch).lets_go(Duration::from_millis(900));
    let got = within(AT_ONCE * 2, move || {
        private_machine_config(&tree, BY_ITS_OPEN)
    });
    assert_eq!(got, Some(Ok(())));
    holder.join().unwrap();
}

/// What another account may do to the parent as found: everything.
const OPEN: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;WD)";

/// A parent that everybody may change, with a sealed machine folder in it, as
/// a save finds it. This account may go on where Administrators may.
fn an_open_parent(root: &Path) -> MachineTree {
    use super::test_support::{also_open_to_this_account, me, set_dacl};
    also_open_to_this_account(root);
    let tree = MachineTree::under(&root.join("ProgramData").join("roomler"));
    std::fs::create_dir_all(tree.folder()).expect("the folders");
    set_dacl(tree.parent(), OPEN);
    let sealed = format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{})", me());
    set_dacl(tree.folder(), &sealed);
    tree
}

/// Another program that lists `folder` and has not let go of it.
fn who_lists(folder: &Path) -> Holder {
    const FILE_LIST_DIRECTORY: u32 = 1;
    Holder::with(folder, Kind::Rh, FILE_LIST_DIRECTORY, 7).expect("held")
}

/// A folder that a save closed, and that was in use when the save wrote it
/// back, is as it was found once it is free: by the next pass, by a later
/// tick, or by the next save.
#[test]
fn a_folder_in_use_at_a_saves_end_is_written_back_once_it_is_free() {
    use super::test_support::own_sddl;
    type Next = fn(&MachineTree);
    let next: [(&str, Next); 3] = [
        ("a pass", |tree| drop(repair(tree, false))),
        ("a start or a tick", |tree| {
            drop(private_machine_config(tree, Switches::ON))
        }),
        ("the next save", |tree| {
            drop(close_and_keep_aside(tree, Outgoing::Kept, Switches::ON).expect("closed again"))
        }),
    ];
    for (which, next) in next {
        let root = tempfile::tempdir().unwrap();
        let tree = an_open_parent(root.path());
        let found = own_sddl(tree.parent());
        let closed = close_and_keep_aside(&tree, Outgoing::Kept, Switches::ON).expect("closed");
        let as_closed = own_sddl(tree.parent());
        assert_ne!(as_closed, found, "{which}: the save closed the parent");
        let holder = who_lists(tree.parent());
        ends(move || drop(closed));
        assert_eq!(own_sddl(tree.parent()), as_closed, "{which}: in use");
        let of = tree.clone();
        ends(move || drop(repair(&of, false)));
        assert_eq!(own_sddl(tree.parent()), as_closed, "{which}: still in use");
        drop(holder);
        next(&tree);
        assert_eq!(own_sddl(tree.parent()), found, "{which}: as it was found");
        assert_eq!(std::fs::read_dir(tree.folder()).unwrap().count(), 0);
    }
}

/// Until a closed folder is written back, the tree is not the machine's: it
/// was not as found. A start does not take what it holds, and the next save
/// changes nothing and says why.
#[test]
fn a_folder_that_is_still_owed_counts_as_it_was_found() {
    use super::test_support::own_sddl;
    let root = tempfile::tempdir().unwrap();
    let tree = an_open_parent(root.path());
    let closed = close_and_keep_aside(&tree, Outgoing::Kept, Switches::ON).expect("closed");
    let holder = who_lists(tree.parent());
    ends(move || drop(closed));
    let as_closed = own_sddl(tree.parent());
    std::fs::write(tree.config(), "agent_token = \"t\"\n").expect("a config");
    for of_it in [
        as_found(&tree),
        ends({
            let of = tree.clone();
            move || private_machine_config(&of, Switches::ON)
        }),
    ] {
        let Err(Refusal::NotPrivate(why)) = &of_it else {
            panic!("taken: {of_it:?}");
        };
        assert!(why.contains("before a save closed it"), "{why}");
    }
    let of = tree.clone();
    let save = ends(move || close_and_keep_aside(&of, Outgoing::Kept, Switches::ON).map(drop));
    let why = save.expect_err("a save goes on over a folder that is owed");
    assert!(why.contains("Close what has it open"), "{why}");
    assert!(tree.config().exists(), "and it moves nothing");
    std::fs::rename(tree.config(), tree.prev()).expect("only the copy is there");
    let why = read_machine_copy(&tree).expect_err("the copy is taken");
    assert!(why.contains("before a save closed it"), "{why}");
    assert_eq!(own_sddl(tree.parent()), as_closed);
    drop(holder);
}

/// The note is there before a folder is written back, also where nobody has one
/// open, and is gone once each is: a process that ends in between has left word
/// of what it closed.
#[test]
fn a_folder_is_noted_before_it_is_written_back() {
    use super::test_support::own_sddl;
    use std::sync::atomic::{AtomicBool, Ordering};
    let root = tempfile::tempdir().unwrap();
    let tree = an_open_parent(root.path());
    let found = own_sddl(tree.parent());
    let note = tree.folder().join("closed-by-a-save.json");
    let closed = close_and_keep_aside(&tree, Outgoing::Kept, Switches::ON).expect("closed");
    assert!(!note.exists(), "a pass meanwhile would open the folder");
    let done = std::sync::Arc::new(AtomicBool::new(false));
    let was_there = std::thread::spawn({
        let (note, done) = (note.clone(), done.clone());
        move || {
            while !done.load(Ordering::SeqCst) {
                if note.exists() {
                    return true;
                }
                std::thread::yield_now();
            }
            false
        }
    });
    drop(closed);
    done.store(true, Ordering::SeqCst);
    assert!(was_there.join().unwrap(), "nothing says what is closed");
    assert_eq!(own_sddl(tree.parent()), found);
    assert!(!note.exists(), "and nothing is owed");
}

/// Whatever is at the note's name, what is owed is noted: a folder with
/// something in it, or a file that another account may write to, is moved
/// aside as it is.
#[test]
fn what_is_at_the_notes_name_is_moved_aside() {
    use super::test_support::{own_sddl, set_dacl};
    for a_folder in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let tree = an_open_parent(root.path());
        let found = own_sddl(tree.parent());
        let name = tree.folder().join("closed-by-a-save.json");
        if a_folder {
            std::fs::create_dir(&name).unwrap();
            std::fs::write(name.join("theirs"), "x").unwrap();
        } else {
            std::fs::write(&name, "[]").unwrap();
            set_dacl(&name, OPEN);
        }
        let closed = close_and_keep_aside(&tree, Outgoing::Kept, Switches::ON).expect("closed");
        let holder = who_lists(tree.parent());
        ends(move || drop(closed));
        assert_ne!(own_sddl(tree.parent()), found, "in use");
        assert!(owed::still_owed(&tree).is_err(), "it is noted");
        drop(holder);
        drop(repair(&tree, false));
        assert_eq!(own_sddl(tree.parent()), found, "a folder: {a_folder}");
        let left = names_in(tree.folder());
        let [aside] = &left[..] else {
            panic!("{left:?}");
        };
        assert!(aside.starts_with("closed-by-a-save.json.moved-"), "{aside}");
        if a_folder {
            let theirs = tree.folder().join(aside).join("theirs");
            assert_eq!(std::fs::read(theirs).unwrap(), b"x");
        }
    }
}

/// It is said once that a folder stays closed, however often it is tried
/// again, and once that it is as it was found.
#[test]
fn a_folder_that_is_owed_is_said_once_and_once_more_when_it_is_done() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let root = tempfile::tempdir().unwrap();
    let tree = an_open_parent(root.path());
    let closed = close_and_keep_aside(&tree, Outgoing::Kept, Switches::ON).expect("closed");
    let holder = who_lists(tree.parent());
    let said = roomler_log_capture::Captured::default();
    let _scope = roomler_log_capture::set_default(
        tracing_subscriber::registry().with(roomler_log_capture::layer(said.clone())),
    );
    drop(closed);
    for _ in 0..3 {
        log_repairs(&repair(&tree, false));
    }
    let text = said.text();
    assert_eq!(text.matches("another program has a folder open").count(), 1);
    assert_eq!(text.matches("WARN").count(), 1, "{text}");
    drop(holder);
    for _ in 0..3 {
        log_repairs(&repair(&tree, false));
    }
    let text = said.text();
    assert_eq!(text.matches("another program has a folder open").count(), 1);
    assert_eq!(text.matches("written back as it was found, now").count(), 1);
}

/// The same for a machine folder that another account owns, closed to its
/// owner too: owner and DACL are as they were found.
#[test]
fn a_folder_another_account_owns_is_written_back_once_it_is_free() {
    use super::test_support::{icacls, local_guest, own_sddl, waiting_tree};
    if !elevated_or_skip("the write-back of a folder another account owns") {
        return;
    }
    let Some(guest) = local_guest() else {
        eprintln!("SKIPPED: this process does not run as an account of this computer");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let tree = waiting_tree(root.path());
    assert!(icacls(tree.folder(), &["/setowner", &format!("*{guest}")]));
    let found = own_sddl(tree.folder());
    let closed = close_and_keep_aside(&tree, Outgoing::Kept, Switches::ON).expect("closed");
    let holder = who_lists(tree.folder());
    ends(move || drop(closed));
    let as_closed = own_sddl(tree.folder());
    assert!(as_closed.contains(";;;OW)"), "{as_closed}");
    let of = tree.clone();
    ends(move || drop(repair(&of, false)));
    assert_eq!(own_sddl(tree.folder()), as_closed, "still in use");
    drop(holder);
    drop(repair(&tree, false));
    assert_eq!(own_sddl(tree.folder()), found);
}

/// What another write made of a folder while it was owed stays, also where a
/// later one seals it as a save's close does.
#[test]
fn a_folder_that_a_write_has_set_meanwhile_is_owed_no_longer() {
    use super::test_support::{me, own_sddl, set_dacl, set_dacl_here_alone};
    let root = tempfile::tempdir().unwrap();
    let tree = an_open_parent(root.path());
    let closed = close_and_keep_aside(&tree, Outgoing::Kept, Switches::ON).expect("closed");
    let holder = who_lists(tree.parent());
    ends(move || drop(closed));
    let as_closed = own_sddl(tree.parent());
    drop(holder);
    let another = format!("{CLOSED}(A;OICI;0x1200a9;;;BU)");
    set_dacl(tree.parent(), &format!("{another}(A;OICI;FA;;;{})", me()));
    let set = own_sddl(tree.parent());
    drop(repair(&tree, false));
    assert_eq!(own_sddl(tree.parent()), set, "left as the write set it");
    assert_eq!(as_found(&tree), Err(Refusal::Absent), "and nothing is owed");
    set_dacl_here_alone(tree.parent(), &as_closed[as_closed.find("D:").unwrap()..]);
    let sealed = own_sddl(tree.parent());
    assert_eq!(sealed, as_closed);
    drop(repair(&tree, false));
    assert_eq!(own_sddl(tree.parent()), sealed, "a seal is never opened");
}

/// Two folders in use, let go of one after the other: each is written back in
/// its turn.
#[test]
fn each_of_two_folders_in_use_is_written_back_in_its_turn() {
    use super::test_support::{own_sddl, set_dacl, set_dacl_here_alone};
    let root = tempfile::tempdir().unwrap();
    let tree = an_open_parent(root.path());
    set_dacl(tree.folder(), OPEN);
    let found = (own_sddl(tree.parent()), own_sddl(tree.folder()));
    let closed = close_and_keep_aside(&tree, Outgoing::Kept, Switches::ON).expect("closed");
    let (above, below) = (who_lists(tree.parent()), who_lists(tree.folder()));
    ends(move || drop(closed));
    let as_closed = own_sddl(tree.folder());
    drop(below);
    let of = tree.clone();
    ends(move || drop(repair(&of, false)));
    assert_ne!(own_sddl(tree.parent()), found.0, "still in use");
    assert_eq!(own_sddl(tree.folder()), found.1);
    // The one that is done is owed no longer, whatever becomes of it.
    set_dacl_here_alone(tree.folder(), &as_closed[as_closed.find("D:").unwrap()..]);
    drop(above);
    drop(repair(&tree, false));
    assert_eq!(own_sddl(tree.parent()), found.0);
    assert_eq!(own_sddl(tree.folder()), as_closed, "a seal is never opened");
    assert_eq!(std::fs::read_dir(tree.folder()).unwrap().count(), 0);
}

/// The first note names each folder. Where the shorter one cannot be made, the one
/// that stays closed is said to be written back later, as it is.
#[test]
fn a_folder_that_the_first_note_names_is_said_to_be_noted() {
    use super::test_support::{own_sddl, set_dacl};
    use tracing_subscriber::layer::SubscriberExt as _;
    let root = tempfile::tempdir().unwrap();
    let tree = an_open_parent(root.path());
    set_dacl(tree.folder(), OPEN);
    let found = own_sddl(tree.parent());
    let closed = close_and_keep_aside(&tree, Outgoing::Kept, Switches::ON).expect("closed");
    let noted = closed.note_all();
    let names = noted.as_ref().map(|note| note.names);
    assert_eq!(names, Some(2), "the parent and the folder");
    let parent = closed.held.iter().find(|held| held.which == Closes::Parent);
    let parent = parent.expect("the parent is closed");
    let left = [(parent.path.clone(), owed::Owed::of(parent).unwrap())];
    let holder = Holder::of(&tree.folder().join("closed-by-a-save.json"), Kind::Rh);
    let said = roomler_log_capture::Captured::default();
    let scope = roomler_log_capture::set_default(
        tracing_subscriber::registry().with(roomler_log_capture::layer(said.clone())),
    );
    closed.keep_noted(&left, noted);
    drop(scope);
    let text = said.text();
    assert!(text.contains("more folders stay noted"), "{text}");
    assert!(!text.contains("not noted"), "{text}");
    assert_eq!(text.matches("another program has a folder open").count(), 1);
    drop(holder);
    // As a process that ends here leaves it.
    std::mem::forget(closed);
    drop(repair(&tree, false));
    assert_eq!(own_sddl(tree.parent()), found, "the next pass");
}

/// What a folder's DACL gives this account and Administrators, where they may do
/// nothing in it but give it another one: how a folder can be found.
const CLOSED_TO_US: &str = "D:P(A;OICI;FA;;;BG)(A;;0x1e0080;;;SY)(A;;0x1e0080;;;BA)";

/// The parent, the folder in it, or both, found as [`CLOSED_TO_US`].
fn a_tree_closed_to_us(root: &Path, which: &str) -> MachineTree {
    use super::test_support::{me, set_dacl_here_alone};
    let tree = an_open_parent(root);
    let ours = format!("{CLOSED_TO_US}(A;;0x1e0080;;;{})", me());
    if which != "the parent" {
        set_dacl_here_alone(tree.folder(), &ours);
    }
    if which != "the folder" {
        set_dacl_here_alone(tree.parent(), &ours);
    }
    tree
}

fn close(tree: &MachineTree) -> Closed {
    close_and_keep_aside_for_a_take(tree, Outgoing::Kept, Switches::ON).expect("it goes on")
}

/// A folder that is as it was found again may let nobody in, Administrators
/// neither. The save's note is gone all the same, and the next save goes on.
#[test]
fn a_note_goes_from_a_folder_that_lets_nobody_in() {
    use super::test_support::own_sddl;
    for which in ["the folder", "the parent", "both"] {
        let root = tempfile::tempdir().unwrap();
        let tree = a_tree_closed_to_us(root.path(), which);
        let found = [tree.parent(), tree.folder()].map(own_sddl);
        drop(close(&tree));
        assert_eq!([tree.parent(), tree.folder()].map(own_sddl), found);
        assert!(!note_of(&tree).exists(), "{which}: the note stays");
        drop(close(&tree));
    }
}

fn note_of(tree: &MachineTree) -> std::path::PathBuf {
    tree.folder().join("closed-by-a-save.json")
}

/// A save under `tree` whose process ended with its note still there: before a
/// folder was written back, or once each was.
fn a_save_that_ended(tree: &MachineTree, written_back: bool) {
    let mut closed = close(tree);
    assert!(closed.note_all().is_some(), "noted");
    for held in closed.held.drain(..) {
        if written_back {
            let (file, was) = (&held.entry.file, held.found.protected);
            win::set_own(file, &held.found_dacl, was, Deadline::for_a_start()).expect("as found");
        }
    }
    assert!(note_of(tree).exists());
}

/// Whoever comes next writes back what is still owed, deletes the note and goes
/// on, whichever folder lets nobody in once it is as it was found.
#[test]
fn the_note_of_a_save_that_ended_stops_nobody() {
    use super::test_support::own_sddl;
    let mut wrong = Vec::new();
    for written_back in [true, false] {
        for which in ["the folder", "the parent", "both"] {
            let root = tempfile::tempdir().unwrap();
            let tree = a_tree_closed_to_us(root.path(), which);
            let found = [tree.parent(), tree.folder()].map(own_sddl);
            a_save_that_ended(&tree, written_back);
            let is = || [tree.parent(), tree.folder()].map(own_sddl);
            assert_eq!(is() == found, written_back, "the case is another");
            assert_eq!(owed::settle(&tree), Ok(()));
            if is() != found || note_of(&tree).exists() {
                wrong.push(format!("{which}, written back {written_back}: {:?}", is()));
            }
            drop(close(&tree));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Nor does one that may not be deleted: that is said once, however many passes
/// meet it, and it goes with the next save that may delete in the folder.
#[test]
fn a_note_that_cannot_be_deleted_stops_nobody() {
    use super::test_support::{me, own_sddl, set_dacl};
    use tracing_subscriber::layer::SubscriberExt as _;
    let root = tempfile::tempdir().unwrap();
    let tree = a_tree_closed_to_us(root.path(), "the folder");
    let found = own_sddl(tree.folder());
    a_save_that_ended(&tree, true);
    let read = "0x120089";
    let kept = format!("D:P(A;;{read};;;SY)(A;;{read};;;BA)(A;;{read};;;{})", me());
    set_dacl(&note_of(&tree), &kept);
    let said = roomler_log_capture::Captured::default();
    let scope = roomler_log_capture::set_default(
        tracing_subscriber::registry().with(roomler_log_capture::layer(said.clone())),
    );
    for _ in 0..3 {
        assert_eq!(owed::settle(&tree), Ok(()));
    }
    let text = said.text();
    assert!(note_of(&tree).exists(), "the case is another");
    assert_eq!(text.matches("the note of the folders").count(), 1, "{text}");
    drop(close(&tree));
    drop(scope);
    assert!(!note_of(&tree).exists(), "the note stays");
    assert_eq!(own_sddl(tree.folder()), found);
}

/// A folder on the way that another program has for itself: what is owed below it
/// stays owed, and is written back later.
#[test]
fn a_folder_in_use_on_the_way_gives_nothing_up() {
    use super::test_support::{own_sddl, set_dacl};
    use std::os::windows::fs::OpenOptionsExt as _;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x200_0000;
    let root = tempfile::tempdir().unwrap();
    let tree = an_open_parent(root.path());
    set_dacl(tree.folder(), OPEN);
    let found = own_sddl(tree.folder());
    let closed = close_and_keep_aside(&tree, Outgoing::Kept, Switches::ON).expect("closed");
    let holder = who_lists(tree.folder());
    ends(move || drop(closed));
    drop(holder);
    assert_ne!(own_sddl(tree.folder()), found, "owed");
    let mut whole = std::fs::OpenOptions::new();
    let whole = whole.read(true).share_mode(0);
    let whole = whole.custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    let whole = whole.open(tree.parent()).expect("the parent, for itself");
    let of = tree.clone();
    let save = ends(move || close_and_keep_aside(&of, Outgoing::Kept, Switches::ON).map(drop));
    let why = save.expect_err("a save goes on over a folder that is owed");
    assert!(why.contains("Close what has it open"), "{why}");
    drop(whole);
    drop(repair(&tree, false));
    assert_eq!(own_sddl(tree.folder()), found);
}

/// What is refused is told as refused, and never as in use.
#[test]
fn what_is_refused_is_not_said_to_be_in_use() {
    use super::test_support::set_dacl_here_alone;
    for (code, in_use) in [(5, false), (32, true)] {
        let not = NotRead::of("a file", &std::io::Error::from_raw_os_error(code));
        let (NotFolded::Stopped(said) | NotFolded::Refused(said)) =
            fold_on(Err(not.into()), true, Stage::AsFound).expect_err("it goes on");
        assert_eq!(said.contains("Close what has it open"), in_use, "{said}");
    }

    // A folder that a save still owes its DACL, and that may not be looked at now.
    let root = tempfile::tempdir().unwrap();
    let tree = an_open_parent(root.path());
    let closed = close_and_keep_aside(&tree, Outgoing::Kept, Switches::ON).expect("closed");
    let holder = who_lists(tree.parent());
    ends(move || drop(closed));
    drop(holder);
    assert!(note_of(&tree).exists(), "owed");
    let again = win::open(tree.parent(), win::Kind::Dir, false, true);
    let again = again.expect("the parent").expect("it is there");
    set_dacl_here_alone(tree.parent(), "D:P(A;OICI;FA;;;BG)(A;;0x100000;;;OW)");
    let looked = win::open(tree.parent(), win::Kind::Dir, false, false);
    assert!(looked.is_err_and(|not| !not.held), "the case is another");
    assert_eq!(owed::still_owed(&tree), Ok(()), "it is not known to be");
    let Err(Refusal::NotPrivate(why)) = check_folders(&tree) else {
        panic!("the check does not refuse it");
    };
    assert!(why.contains("(os error 5)"), "{why}");
    assert_eq!(owed::settle(&tree), Ok(()));
    assert!(!note_of(&tree).exists(), "owed no longer");
    win::set_own(&again.file, OPEN, true, Deadline::for_a_start()).expect("open again");
}

/// Setup's takes, where such a note is there and Administrators may do nothing in
/// the machine folder, which another account owns: they go through, the note is
/// gone, and the folder ends as a take leaves it. The same with a note that may not
/// be deleted at first.
#[test]
fn a_take_goes_on_over_the_note_of_a_save_that_ended() {
    use super::test_support::{GUESTS, icacls, names, owner, sddl};
    use super::test_support::{set_dacl, waiting_tree};
    if !elevated_or_skip("a take over the note of a save that ended") {
        return;
    }
    super::tests::on_ntfs::disable_dacl_override_privileges();
    for deletable in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let tree = waiting_tree(root.path());
        let folder = tree.folder();
        assert!(icacls(folder, &["/setowner", &format!("*{GUESTS}")]));
        set_dacl(folder, "D:P(A;OICI;FA;;;BG)");
        a_save_that_ended(&tree, true);
        if !deletable {
            let read = "D:P(A;;0x120089;;;SY)(A;;0x120089;;;BA)";
            set_dacl(&note_of(&tree), read);
        }
        for again in [false, true] {
            // The step before the take: it may not look into the folder.
            assert_eq!(
                close_and_keep_aside(&tree, Outgoing::Kept, Switches::ON).map(drop),
                Ok(())
            );
            let took = adopt_foreign_machine_folder_under(&tree, &close(&tree));
            assert_eq!(took.map_err(|e| e.to_string()), Ok(!again));
        }
        let taken = sddl(folder);
        assert_eq!(owner(&taken), "BA", "{taken}");
        assert!(!names(&taken, GUESTS), "{taken}");
        assert!(!note_of(&tree).exists(), "the note stays");
    }
}

/// A file that another account could have written gives no folder another DACL.
#[test]
fn what_is_owed_is_read_from_an_administrators_file_alone() {
    use super::test_support::{own_sddl, set_dacl};
    let root = tempfile::tempdir().unwrap();
    let tree = an_open_parent(root.path());
    let closed = close_and_keep_aside(&tree, Outgoing::Kept, Switches::ON).expect("closed");
    let holder = who_lists(tree.parent());
    ends(move || drop(closed));
    drop(holder);
    let as_closed = own_sddl(tree.parent());
    let file = tree.folder().join("closed-by-a-save.json");
    let genuine = own_sddl(&file);
    set_dacl(&file, OPEN);
    drop(repair(&tree, false));
    assert_eq!(own_sddl(tree.parent()), as_closed, "read from an open file");
    set_dacl(&file, &genuine[genuine.find("D:").unwrap()..]);
    drop(repair(&tree, false));
    assert_ne!(own_sddl(tree.parent()), as_closed, "read once it is sealed");
}

/// [`ends`], with the time that `icacls` takes on a busy machine.
fn ends_some_time<T: Send + 'static>(act: impl FnOnce() -> T + Send + 'static) -> T {
    within(Duration::from_secs(90), act).expect("it waits for the other program")
}

/// Another program that opens each file below `folder` right after it is made,
/// from now on; whoever it has is let go of when the answer is dropped.
fn who_takes_new_files(folder: &Path) -> std::rc::Rc<std::cell::RefCell<Vec<Holder>>> {
    let holders = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let (theirs, folder) = (std::rc::Rc::downgrade(&holders), folder.to_path_buf());
    let mut there = names_in(&folder);
    crate::no_wait::test_support::between_the_opens(move || {
        let Some(holders) = theirs.upgrade() else {
            return;
        };
        for name in names_in(&folder) {
            if there.contains(&name) {
                continue;
            }
            let path = folder.join(&name);
            there.push(name);
            super::test_support::give_to_this_account(&path);
            let holder = Holder::with(&path, Kind::Rwh, 0x80, 7);
            holders.borrow_mut().push(holder.expect("one is there"));
        }
    });
    holders
}

fn names_in(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .expect("the folder")
        .map(|e| e.expect("an entry").file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// As if `name` had been written an hour ago.
fn an_hour_old(folder: &Path, name: &str) {
    super::test_support::give_to_this_account(&folder.join(name));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(folder.join(name))
        .expect("nobody has it");
    let then = std::time::SystemTime::now() - Duration::from_secs(3600);
    file.set_modified(then).expect("its time");
}

/// A write that another program ends right after its file was made leaves that
/// file, under its temporary name. A later write takes it out.
#[test]
fn what_a_write_leaves_goes_with_a_later_one() {
    ends_some_time(|| {
        let root = tempfile::tempdir().unwrap();
        super::test_support::also_open_to_this_account(root.path());
        let held = HeldPath::base(root.path()).unwrap();
        // Its folder is known to have nothing left.
        held.write_file("three", b"0", Seal::Private)
            .expect("nobody's");
        let holders = who_takes_new_files(root.path());
        for through in [false, true] {
            let refused = if through {
                held.write_file_through("two.tmp.42", "two", b"1", Seal::Private, true)
            } else {
                held.write_file("one", b"1", Seal::Private)
            };
            assert!(
                matches!(refused.expect_err("taken").why, held::Why::Held),
                "{through}"
            );
        }
        let mut left = names_in(root.path());
        left.retain(|name| name != "three");
        assert_eq!(left.len(), 2, "{left:?}");
        // Let go of, and young: it could be in the making.
        drop(holders);
        held.write_file("three", b"1", Seal::Private)
            .expect("nobody's");
        assert_eq!(names_in(root.path()).len(), 3);
        for name in &left {
            an_hour_old(root.path(), name);
        }
        held.write_file("three", b"2", Seal::Private)
            .expect("nobody's");
        assert_eq!(names_in(root.path()), ["three"]);
    });
}

/// Only what a write of ours left: neither a file that is being written, in
/// this process or in another, nor one with a name of another kind.
#[test]
fn what_a_write_has_not_left_stays() {
    ends(|| {
        let root = tempfile::tempdir().unwrap();
        let stays = [
            "a.1-2.tmp.txt",
            "a.1.tmp",
            "a.b-2.tmp",
            "a.tmp",
            "a.tmp.1b",
            "open.1-2.tmp",
        ];
        for name in stays.iter().chain(&["a.1-2.tmp", "a.tmp.1"]) {
            std::fs::write(root.path().join(name), "x").unwrap();
            an_hour_old(root.path(), name);
        }
        std::fs::create_dir(root.path().join("dir.1-2.tmp")).unwrap();
        let open = std::fs::File::open(root.path().join("open.1-2.tmp")).unwrap();
        let held = HeldPath::base(root.path()).unwrap();
        held.write_file("three", b"1", Seal::Private)
            .expect("nobody's");
        let mut want = stays.map(str::to_string).to_vec();
        want.extend(["dir.1-2.tmp".to_string(), "three".to_string()]);
        want.sort();
        assert_eq!(names_in(root.path()), want);
        // Whoever has it lets go, and the next write looks again.
        drop(open);
        held.write_file("three", b"2", Seal::Private)
            .expect("nobody's");
        want.retain(|name| name != "open.1-2.tmp");
        assert_eq!(names_in(root.path()), want);
    });
}

/// The first writer wins, and only with the whole of it: a write that did not
/// come to its end has taken nobody's turn.
#[test]
fn a_first_write_that_is_ended_does_not_take_the_name() {
    ends_some_time(|| {
        let root = tempfile::tempdir().unwrap();
        super::test_support::also_open_to_this_account(root.path());
        let held = HeldPath::base(root.path()).unwrap();
        let holders = who_takes_new_files(root.path());
        let refused = held.write_file_new("first", b"1", Seal::Readable);
        assert!(matches!(refused.expect_err("taken").why, held::Why::Held));
        assert!(!root.path().join("first").exists());
        drop(holders);
        for (body, first) in [(b"2", true), (b"3", false)] {
            let got = held.write_file_new("first", body, Seal::Readable);
            assert_eq!(got.expect("nobody's"), first);
        }
        assert_eq!(std::fs::read(root.path().join("first")).unwrap(), b"2");
    });
}
