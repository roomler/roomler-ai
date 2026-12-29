// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-145 T1-T10 — `HeldPath` never acts through a link. Each case carries
//! its control: the same act with no link succeeds, so a helper that refuses
//! everything fails them. Junctions (`mklink /J`) need no privilege; a case
//! that needs a symbolic link, Administrators as an owner, or another
//! account's folder starts with `elevated_or_skip`, which fails in CI's
//! elevated lane instead of skipping.

use std::path::{Path, PathBuf};

use super::{Below, HeldPath, Seal, Why, content_is_here};
use crate::machine_tree::test_support::{
    between_check_and_use, elevated_or_skip, icacls, junction, local_guest, me, owner, protected,
    same_account, sddl, sealed,
};

const CHECKED: &str = "held-path case: checked";
const CHILD: &str = "ROOMLER_NODE_TEST_HELD_CHILD";

fn base_of(dir: &Path) -> HeldPath {
    HeldPath::base(dir).expect("a test's own folder is a base")
}

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// The names in `dir`, sorted; none when it is not there.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// The one entry of `dir` whose name starts with `prefix`.
fn moved_in(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    names_in(dir)
        .into_iter()
        .filter(|n| n.starts_with(prefix))
        .map(|n| dir.join(n))
        .collect()
}

fn named(at: &Path, name: &str) -> bool {
    at.file_name().and_then(|n| n.to_str()) == Some(name)
}

/// The case `name`, in a child process of this test binary with one test
/// thread: a case that sets #3743's swap hook, which is process-wide. `true`
/// in the child, which runs the case; the parent waits for it and checks it
/// said it ran.
fn in_child(name: &str) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let module = module_path!();
    let test = format!(
        "{}::{name}",
        module.split_once("::").map_or(module, |(_, rest)| rest)
    );
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test.as_str(), "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{said}");
    assert!(said.contains(CHECKED), "the child ran the case: {said}");
    false
}

/// T1 — a junction as a middle name: `walk_sealed` is refused there, and
/// nothing is made where it leads. Control: a real folder on the way, the
/// leaf made.
#[test]
fn a_walk_refuses_a_junction_on_the_way() {
    let root = tempfile::tempdir().unwrap();
    let elsewhere = root.path().join("elsewhere");
    let base = root.path().join("base");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::create_dir(&base).unwrap();
    junction(&base.join("a"), &elsewhere);
    let refused = base_of(&base)
        .walk_sealed(&["a", "b", "crashes"], Seal::Private)
        .expect_err("a junction on the way is refused");
    assert!(matches!(refused.why, Why::Link), "{refused}");
    assert!(named(&refused.at, "a"), "{refused}");
    assert!(names_in(&elsewhere).is_empty(), "nothing made where it led");

    let control = root.path().join("control");
    std::fs::create_dir_all(control.join("a").join("b")).unwrap();
    let held = base_of(&control)
        .walk_sealed(&["a", "b", "crashes"], Seal::Private)
        .expect("a real folder on the way");
    let crashes = control.join("a").join("b").join("crashes");
    assert!(crashes.is_dir() && !is_link(&crashes), "{held:?}");
    assert!(named(held.path(), "crashes"), "{held:?}");
}

/// T2 — T1 with a directory symbolic link.
#[test]
fn a_walk_refuses_a_symbolic_link_on_the_way() {
    if !elevated_or_skip("T2: a directory symbolic link on the way") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let elsewhere = root.path().join("elsewhere");
    let base = root.path().join("base");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::create_dir(&base).unwrap();
    std::os::windows::fs::symlink_dir(&elsewhere, base.join("a")).expect("a symbolic link");
    let refused = base_of(&base)
        .walk_sealed(&["a", "b", "crashes"], Seal::Private)
        .expect_err("a symbolic link on the way is refused");
    assert!(matches!(refused.why, Why::Link), "{refused}");
    assert!(names_in(&elsewhere).is_empty(), "nothing made where it led");

    let control = root.path().join("control");
    std::fs::create_dir_all(control.join("a").join("b")).unwrap();
    base_of(&control)
        .walk_sealed(&["a", "b", "crashes"], Seal::Private)
        .expect("a real folder on the way");
    assert!(control.join("a").join("b").join("crashes").is_dir());
    println!("{CHECKED}");
}

/// T3 — once a name is held, it is renamed and a junction put at its name
/// (#3743's `between_check_and_use`): the file lands in the held folder, or
/// the walk is refused; never where the junction leads. (a) the walk's last
/// name, once held; (b) a middle name, between two halves of a walk, so the
/// second half starts below the renamed folder. (While a walk holds a folder
/// below a name, NTFS itself refuses to rename that name.)
#[test]
fn a_folder_swapped_for_a_junction_mid_walk_is_not_followed() {
    if !in_child("a_folder_swapped_for_a_junction_mid_walk_is_not_followed") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    // The swap of `dir\name`: renamed to `<name>.old`, a junction in its
    // place, to `elsewhere`.
    let swap = |dir: &Path, name: &str, elsewhere: &Path| {
        let (at, elsewhere) = (dir.join(name), elsewhere.to_path_buf());
        move || {
            std::fs::rename(&at, at.with_extension("old")).unwrap();
            junction(&at, &elsewhere);
        }
    };

    // (a) `crashes`, once the walk holds it.
    let base = root.path().join("a-case");
    let elsewhere = root.path().join("a-elsewhere");
    let b = base.join("a").join("b");
    std::fs::create_dir_all(b.join("crashes")).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    between_check_and_use(swap(&b, "crashes", &elsewhere));
    let held = base_of(&base)
        .walk(&["a", "b", "crashes"])
        .unwrap()
        .expect("held");
    held.write_file("x.json", b"{}", Seal::Private)
        .expect("written below the held folder");
    assert!(is_link(&b.join("crashes")), "the swap ran");
    assert_eq!(
        names_in(&b.join("crashes.old")),
        ["x.json"],
        "where it was held"
    );
    assert!(
        names_in(&elsewhere).is_empty(),
        "nothing where the junction leads"
    );

    // (b) `a`, between `walk(["a"])` and the rest of the way.
    let base = root.path().join("b-case");
    let elsewhere = root.path().join("b-elsewhere");
    std::fs::create_dir_all(base.join("a").join("b").join("crashes")).unwrap();
    std::fs::create_dir_all(elsewhere.join("b").join("crashes")).unwrap();
    between_check_and_use(swap(&base, "a", &elsewhere));
    let a = base_of(&base).walk(&["a"]).unwrap().expect("a held");
    assert!(is_link(&base.join("a")), "the swap ran");
    let landed = base.join("a.old").join("b").join("crashes");
    match a.walk_sealed(&["b", "crashes"], Seal::Private) {
        Ok(held) => {
            held.write_file("y.json", b"{}", Seal::Private).unwrap();
            assert_eq!(names_in(&landed), ["y.json"], "{held:?}");
        }
        Err(refused) => assert!(
            matches!(refused.why, Why::Elsewhere { .. }),
            "refused because the held folder moved: {refused}"
        ),
    }
    assert!(
        names_in(&elsewhere.join("b").join("crashes")).is_empty(),
        "nothing where the junction leads"
    );
    println!("{CHECKED}");
}

/// T4 — a base reached through a junction is refused, naming its final path.
/// Control: the same base named by its 8.3 short name is accepted, as
/// GitHub's runners name `TEMP` (skipped, with a note, on a volume without
/// short names).
#[test]
fn a_base_reached_through_a_link_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let real = root.path().join("real");
    std::fs::create_dir_all(real.join("base")).unwrap();
    junction(&root.path().join("j"), &real);
    let refused = HeldPath::base(&root.path().join("j").join("base"))
        .expect_err("a base through a junction is refused");
    match &refused.why {
        Why::Elsewhere { final_path } => {
            assert!(
                final_path.ends_with(Path::new("real").join("base")),
                "{refused}"
            )
        }
        other => panic!("refused as elsewhere, not {other:?}"),
    }

    let long = root.path().join("a folder with a long name");
    std::fs::create_dir(&long).unwrap();
    let short = short_path(&long);
    if short == long {
        eprintln!(
            "NOTE T4's control: this volume makes no 8.3 names; the short-name case is not exercised here"
        );
    }
    std::fs::create_dir(long.join("below")).unwrap();
    let held = HeldPath::base(&short).expect("a short name of a real folder is accepted");
    assert_eq!(held.path(), short, "named as the caller named it");
    let below = held.open_dir("below").unwrap().expect("a walk below it");
    assert!(named(below.path(), "below"), "{below:?}");
}

fn short_path(path: &Path) -> PathBuf {
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut buf = vec![0u16; 1024];
    // SAFETY: a NUL-terminated path; `buf` holds its length in units.
    let n = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetShortPathNameW(
            wide.as_ptr(),
            buf.as_mut_ptr(),
            buf.len() as u32,
        )
    } as usize;
    assert!(n > 0 && n < buf.len(), "GetShortPathNameW");
    PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]))
}

/// #5330 — each of the three attributes says that a file's content is elsewhere,
/// and a listing says it of the file, without opening it. Of the three only
/// "offline" can be set by hand; the others are a cloud client's.
#[test]
fn a_listing_says_whose_content_is_not_on_this_disk() {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_OFFLINE, SetFileAttributesW,
    };
    for here in [0, FILE_ATTRIBUTE_NORMAL, 0x20, 0x8_0020, 0x10_0020] {
        assert!(content_is_here(here), "{here:#x}");
    }
    for elsewhere in [0x1000, 0x4_0000, 0x40_0000] {
        assert!(!content_is_here(elsewhere | 0x20), "{elsewhere:#x}");
    }
    let root = tempfile::tempdir().unwrap();
    for name in ["here.txt", "away.txt"] {
        std::fs::write(root.path().join(name), name).unwrap();
    }
    let away = root.path().join("away.txt");
    let away: Vec<u16> = away.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: a NUL-terminated name that outlives the call.
    let set = unsafe { SetFileAttributesW(away.as_ptr(), FILE_ATTRIBUTE_OFFLINE) };
    assert_ne!(set, 0);
    let mut listed: Vec<(String, bool)> = base_of(root.path())
        .entries()
        .unwrap()
        .into_iter()
        .map(|e| (e.name, e.is_here))
        .collect();
    listed.sort();
    assert_eq!(
        listed,
        [("away.txt".to_string(), false), ("here.txt".into(), true)]
    );
}

/// #5131 — one certain file is removed, and nothing else that is at its name by
/// then. The number a listing gives is the one its handle gives, or the control
/// fails.
#[test]
fn a_certain_file_is_removed_and_not_another_at_its_name() {
    let root = tempfile::tempdir().unwrap();
    let held = base_of(root.path());
    let id = |name: &str| {
        let entries = held.entries().unwrap();
        entries.iter().find(|e| e.name == name).unwrap().id
    };
    let write = |name: &str, what: &str| std::fs::write(root.path().join(name), what).unwrap();

    // Another file came to the name meanwhile: the first is still there, so its
    // number is not given again.
    write("a.tmp", "the first");
    let first = id("a.tmp");
    std::fs::rename(root.path().join("a.tmp"), root.path().join("b.tmp")).unwrap();
    write("a.tmp", "another");
    assert_eq!(id("b.tmp"), first);
    let never = || panic!("asked about a file it is not");
    assert!(!held.remove_file_if("a.tmp", first, never).unwrap());
    assert!(!held.remove_file_if("gone.tmp", first, never).unwrap());
    // The caller's last word, asked with the file still there.
    let no = || {
        assert_eq!(names_in(root.path()), ["a.tmp", "b.tmp"]);
        false
    };
    assert!(!held.remove_file_if("b.tmp", first, no).unwrap());
    assert_eq!(names_in(root.path()), ["a.tmp", "b.tmp"]);
    // Control.
    assert!(held.remove_file_if("b.tmp", first, || true).unwrap());
    assert_eq!(names_in(root.path()), ["a.tmp"]);

    // A link at the name, with the number the listing gives for it.
    let elsewhere = tempfile::tempdir().unwrap();
    junction(&root.path().join("link.tmp"), elsewhere.path());
    held.remove_file_if("link.tmp", id("link.tmp"), || true)
        .expect_err("a link is refused");
    assert!(is_link(&root.path().join("link.tmp")));
}

/// T5 — at the name a write publishes: (a) a file symbolic link, (b) a
/// junction, (c) a hard link. (a) and (c) are replaced as names, and what
/// they led to is byte-identical; (b) is refused, nothing left behind.
/// Control: a plain file is replaced.
#[test]
fn a_write_replaces_the_name_and_never_writes_through_it() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("dir");
    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir(&dir).unwrap();
    std::fs::create_dir(&elsewhere).unwrap();
    let held = base_of(&dir);

    // Control: a plain file.
    std::fs::write(dir.join("rec.json"), b"old").unwrap();
    held.write_file("rec.json", b"new", Seal::Private).unwrap();
    assert_eq!(std::fs::read(dir.join("rec.json")).unwrap(), b"new");

    // (c) A hard link.
    std::fs::remove_file(dir.join("rec.json")).unwrap();
    let outside2 = root.path().join("outside2.txt");
    std::fs::write(&outside2, b"theirs").unwrap();
    std::fs::hard_link(&outside2, dir.join("rec.json")).unwrap();
    held.write_file("rec.json", b"new", Seal::Private).unwrap();
    assert_eq!(std::fs::read(&outside2).unwrap(), b"theirs");
    assert_eq!(std::fs::read(dir.join("rec.json")).unwrap(), b"new");
    let one = HeldPath::base(&dir)
        .unwrap()
        .read_file("rec.json", 64)
        .expect("a file of one name");
    assert_eq!(one.as_deref(), Some(&b"new"[..]));

    // (b) A junction.
    std::fs::remove_file(dir.join("rec.json")).unwrap();
    junction(&dir.join("rec.json"), &elsewhere);
    let refused = held
        .write_file("rec.json", b"new", Seal::Private)
        .expect_err("a junction at the name is refused");
    assert!(names_in(&elsewhere).is_empty(), "{refused}");
    assert_eq!(names_in(&dir), ["rec.json"], "no temp file left: {refused}");
    assert!(is_link(&dir.join("rec.json")));

    // (a) A file symbolic link.
    if elevated_or_skip("T5 (a): a file symbolic link at the name") {
        std::fs::remove_dir(dir.join("rec.json")).unwrap();
        let outside = root.path().join("outside.txt");
        std::fs::write(&outside, b"theirs").unwrap();
        std::os::windows::fs::symlink_file(&outside, dir.join("rec.json")).unwrap();
        held.write_file("rec.json", b"new", Seal::Private).unwrap();
        assert_eq!(std::fs::read(&outside).unwrap(), b"theirs");
        assert!(!is_link(&dir.join("rec.json")));
        assert_eq!(std::fs::read(dir.join("rec.json")).unwrap(), b"new");
        println!("{CHECKED}: T5 (a)");
    }
}

/// T6 — a log name that is a hard link to another file: the line goes to a
/// new file of one name, and the other file is unchanged. Control: a name
/// that is not there is made, and the line written.
#[test]
fn an_append_never_writes_into_a_hard_link() {
    use std::io::Write as _;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("logs");
    std::fs::create_dir(&dir).unwrap();
    let outside = root.path().join("outside.txt");
    std::fs::write(&outside, b"theirs\n").unwrap();
    let log = dir.join("roomlerd.log.2026-11-12");
    std::fs::hard_link(&outside, &log).unwrap();
    let held = base_of(&dir);
    let mut file = held
        .append_file("roomlerd.log.2026-11-12", Seal::Readable)
        .expect("a fresh log file");
    file.write_all(b"a line\n").unwrap();
    drop(file);
    assert_eq!(std::fs::read(&outside).unwrap(), b"theirs\n");
    assert_eq!(std::fs::read(&log).unwrap(), b"a line\n");

    let mut file = held
        .append_file("roomlerd.log.2026-11-13", Seal::Readable)
        .expect("made");
    file.write_all(b"a line\n").unwrap();
    drop(file);
    assert_eq!(
        std::fs::read(dir.join("roomlerd.log.2026-11-13")).unwrap(),
        b"a line\n"
    );
}

/// T7 — `crashes` is a junction: a real, sealed `crashes` is made, the
/// junction kept beside it as `crashes.moved-<unix>`, nothing where it led.
#[test]
fn a_junction_where_the_leaf_goes_is_moved_aside() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("machine");
    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir(&dir).unwrap();
    std::fs::create_dir(&elsewhere).unwrap();
    junction(&dir.join("crashes"), &elsewhere);
    let held = base_of(&dir)
        .sealed_dir("crashes", Seal::Private)
        .expect("a sealed folder in its place");
    let crashes = dir.join("crashes");
    assert!(crashes.is_dir() && !is_link(&crashes), "{held:?}");
    let moved = moved_in(&dir, "crashes.moved-");
    assert!(moved.len() == 1 && is_link(&moved[0]), "{moved:?}");
    assert!(names_in(&elsewhere).is_empty());
    assert!(!held.resealed());
}

/// T7b — a plain file where the leaf goes is moved aside whole, its content
/// kept, and a sealed folder made.
#[test]
fn a_file_where_the_leaf_goes_is_moved_aside() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("machine");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("crashes"), b"a file").unwrap();
    base_of(&dir)
        .sealed_dir("crashes", Seal::Private)
        .expect("a sealed folder in its place");
    assert!(dir.join("crashes").is_dir());
    let moved = moved_in(&dir, "crashes.moved-");
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(std::fs::read(&moved[0]).unwrap(), b"a file");
}

/// T8 — an Administrators-owned folder with an inherited DACL and a file in
/// it: `sealed_dir` keeps the same folder and the file, and seals it.
#[test]
fn an_open_leaf_ours_is_sealed_in_place() {
    if !elevated_or_skip("T8: an open folder Administrators own") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let crashes = root.path().join("crashes");
    std::fs::create_dir(&crashes).unwrap();
    std::fs::write(crashes.join("1-1.json"), b"{}").unwrap();
    assert!(icacls(&crashes, &["/setowner", "*S-1-5-32-544"]));
    assert!(!sealed(&sddl(&crashes), true), "inherited before");
    let held = base_of(root.path())
        .sealed_dir("crashes", Seal::Private)
        .expect("sealed in place");
    assert!(held.resealed());
    let shape = sddl(&crashes);
    assert!(sealed(&shape, true), "sealed: {shape}");
    assert_eq!(owner(&shape), "BA", "{shape}");
    assert_eq!(names_in(&crashes), ["1-1.json"], "the file is kept");
    assert!(moved_in(root.path(), "crashes.moved-").is_empty());

    // Sealed already: nothing more to do.
    let again = base_of(root.path())
        .sealed_dir("crashes", Seal::Private)
        .unwrap();
    assert!(!again.resealed());
    println!("{CHECKED}: T8");
}

/// T9 — `crashes` owned by another local account, with a file in it: moved
/// aside with its file and its owner; the new one sealed.
#[test]
fn a_leaf_another_account_owns_is_moved_aside() {
    if !elevated_or_skip("T9: a folder another account owns") {
        return;
    }
    let Some(guest) = local_guest() else {
        panic!(
            "T9 needs a local account to own the folder: this process runs as no account of this computer"
        );
    };
    let root = tempfile::tempdir().unwrap();
    let crashes = root.path().join("crashes");
    std::fs::create_dir(&crashes).unwrap();
    std::fs::write(crashes.join("keep.txt"), b"theirs").unwrap();
    assert!(icacls(&crashes, &["/setowner", &format!("*{guest}")]));
    base_of(root.path())
        .sealed_dir("crashes", Seal::Private)
        .expect("a sealed folder in its place");
    let moved = moved_in(root.path(), "crashes.moved-");
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(names_in(&moved[0]), ["keep.txt"]);
    let kept = owner(&sddl(&moved[0]));
    assert!(same_account(&kept, &guest), "its owner is kept: {kept}");
    let shape = sddl(&crashes);
    assert!(sealed(&shape, true) && owner(&shape) == "BA", "{shape}");
    assert!(names_in(&crashes).is_empty());
    println!("{CHECKED}: T9");
}

/// #3956 — `open_or_make_dir`, the machine config's `peer-auth`: a folder
/// that is not there is made sealed, Administrators its owner, and a file
/// written in it is sealed from its creation; one that is there is opened as
/// it is, inheriting what it had, never re-sealed or moved (FR-94's repair
/// decides on it, by its as-found rule); a junction there is refused, and
/// nothing is made where it leads.
#[test]
fn a_folder_another_repair_keeps_is_opened_as_it_is_or_made_sealed() {
    if !elevated_or_skip("#3956: open_or_make_dir names Administrators as the owner") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("machine");
    std::fs::create_dir(&base).unwrap();

    let made = base_of(&base)
        .open_or_make_dir("peer-auth", Seal::Private)
        .expect("made");
    assert!(!made.resealed());
    let shape = sddl(&base.join("peer-auth"));
    assert!(sealed(&shape, true) && owner(&shape) == "BA", "{shape}");
    made.write_file("66f0c0ffee00000000000a01.json", b"{}", Seal::Private)
        .expect("written");
    let file = sddl(&base.join("peer-auth").join("66f0c0ffee00000000000a01.json"));
    assert!(file_sealed(&file, false) && owner(&file) == "BA", "{file}");
    assert_eq!(
        names_in(&base.join("peer-auth")),
        ["66f0c0ffee00000000000a01.json"]
    );

    let open = base.join("open");
    std::fs::create_dir(&open).unwrap();
    std::fs::write(open.join("kept.json"), b"{}").unwrap();
    let as_found = sddl(&open);
    assert!(!protected(&as_found), "it inherits: {as_found}");
    let held = base_of(&base)
        .open_or_make_dir("open", Seal::Private)
        .expect("opened");
    assert!(!held.resealed());
    assert_eq!(sddl(&open), as_found, "never re-sealed");
    assert_eq!(names_in(&open), ["kept.json"]);
    assert!(moved_in(&base, "open.moved-").is_empty(), "never moved");

    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    junction(&base.join("linked"), &elsewhere);
    let refused = base_of(&base)
        .open_or_make_dir("linked", Seal::Private)
        .expect_err("a junction is refused");
    assert!(matches!(refused.why, Why::Link), "{refused}");
    assert!(
        is_link(&base.join("linked")),
        "the junction is left as it is"
    );
    assert!(names_in(&elsewhere).is_empty(), "nothing made where it led");
    assert!(moved_in(&base, "linked.moved-").is_empty(), "never moved");
    println!("{CHECKED}: #3956");
}

/// FR-145 P3a — `machine_owned`, the walk of a writer of the machine
/// folder's own files: a parent, then a machine folder, that another account
/// owns is refused where the walk meets it, and left as found (its owner, its
/// DACL, what it holds); nothing is made below it. Control: the same tree
/// owned by Administrators is held as it is, never re-sealed, and a tree
/// that is not there is made sealed. `machine_owned_if_there` makes nothing.
#[test]
fn a_machine_writer_refuses_a_parent_or_folder_another_account_owns() {
    if !elevated_or_skip("P3a: a machine folder another account owns") {
        return;
    }
    let other = local_guest().unwrap_or_else(|| "S-1-5-32-546".to_string());
    for foreign in ["parent", "folder"] {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("ProgramData");
        let parent = base.join("roomler");
        let folder = parent.join("roomler");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("kept.txt"), b"theirs").unwrap();
        for dir in [&parent, &folder] {
            assert!(icacls(dir, &["/setowner", "*S-1-5-32-544"]));
        }
        let theirs = if foreign == "parent" {
            &parent
        } else {
            &folder
        };
        assert!(icacls(theirs, &["/setowner", &format!("*{other}")]));
        let found = [sddl(&parent), sddl(&folder)];
        let refused = HeldPath::machine_owned(&base, &folder, Seal::Private)
            .expect_err("a folder another account owns is refused");
        assert!(matches!(refused.why, Why::Foreign { .. }), "{refused}");
        assert_eq!(&refused.at, theirs, "{refused}");
        assert_eq!([sddl(&parent), sddl(&folder)], found, "{foreign}: as found");
        assert_eq!(names_in(&folder), ["kept.txt"], "{foreign}: nothing made");
        assert_eq!(names_in(&parent), ["roomler"], "{foreign}: nothing moved");

        // Control: Administrators its owner, the same walk holds it as it is.
        assert!(icacls(theirs, &["/setowner", "*S-1-5-32-544"]));
        let found = [sddl(&parent), sddl(&folder)];
        let held = HeldPath::machine_owned(&base, &folder, Seal::Private).expect("held");
        assert!(!held.resealed(), "{held:?}");
        assert_eq!([sddl(&parent), sddl(&folder)], found, "never re-sealed");
    }

    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("ProgramData");
    std::fs::create_dir(&base).unwrap();
    let folder = base.join("roomler").join("roomler");
    let none = HeldPath::machine_owned_if_there(&base, &folder).expect("not there");
    assert!(none.is_none());
    assert!(names_in(&base).is_empty(), "nothing made");
    HeldPath::machine_owned(&base, &folder, Seal::Private).expect("made");
    for dir in [base.join("roomler"), folder] {
        let shape = sddl(&dir);
        assert!(sealed(&shape, true) && owner(&shape) == "BA", "{shape}");
    }
    println!("{CHECKED}: P3a machine_owned");
}

/// The folder seal's shape for a file: protected; SYSTEM and Administrators
/// full control, Users read when `readable`.
fn file_sealed(sddl: &str, readable: bool) -> bool {
    let mut want = vec!["A;;FA;;;BA".to_string(), "A;;FA;;;SY".to_string()];
    if readable {
        want.insert(0, "A;;0x1200a9;;;BU".into());
    }
    let mut got = crate::machine_tree::test_support::aces(sddl);
    got.sort();
    crate::machine_tree::test_support::protected(sddl) && got == want
}

/// T16 — an open folder Administrators own is sealed in place without
/// handing the seal down: the scrub deletes, as names, a hard link and a
/// junction at names the site uses, and a hard link at a name it does not use
/// is left alone; no file outside changes its DACL or its bytes. Control: the
/// site's own plain record stays, sealed through its own handle.
#[test]
fn a_reseal_in_place_hands_nothing_down_through_a_hard_link() {
    if !elevated_or_skip("T16: hard links in a folder sealed in place") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    // As under `ProgramData`: what is made below inherits automatically (`AI`).
    assert!(icacls(
        root.path(),
        &["/grant", "*S-1-5-32-545:(OI)(CI)(RX)"]
    ));
    let outside = root.path().join("outside");
    std::fs::create_dir_all(outside.join("dir")).unwrap();
    std::fs::write(outside.join("dir").join("kept.txt"), b"kept").unwrap();
    let (t, u) = (outside.join("t.txt"), outside.join("u.txt"));
    std::fs::write(&t, b"t").unwrap();
    std::fs::write(&u, b"u").unwrap();
    let crashes = root.path().join("crashes");
    std::fs::create_dir(&crashes).unwrap();
    std::fs::hard_link(&t, crashes.join("x.dat")).unwrap();
    std::fs::hard_link(&u, crashes.join("a.json")).unwrap();
    junction(&crashes.join("b.json"), &outside.join("dir"));
    std::fs::write(crashes.join("1-1.json"), b"{}").unwrap();
    // A record SYSTEM wrote: the elevated test token makes files its user owns.
    assert!(icacls(
        &crashes.join("1-1.json"),
        &["/setowner", "*S-1-5-32-544"]
    ));
    assert!(icacls(&crashes, &["/setowner", "*S-1-5-32-544"]));
    let (t_before, u_before) = (sddl(&t), sddl(&u));

    let held = base_of(root.path())
        .sealed_dir("crashes", Seal::Readable)
        .expect("sealed in place");
    assert!(held.resealed());
    let gone = held.keep_only_plain(|n| n.ends_with(".json"), Seal::Readable);

    let (t_after, u_after) = (sddl(&t), sddl(&u));
    assert!(
        t_after == t_before && u_after == u_before,
        "no file outside changes its DACL: t {t_before} -> {t_after}; u {u_before} -> {u_after}"
    );
    assert_eq!(std::fs::read(&t).unwrap(), b"t");
    assert_eq!(std::fs::read(&u).unwrap(), b"u");
    assert_eq!(names_in(&outside.join("dir")), ["kept.txt"]);
    assert_eq!(names_in(&crashes), ["1-1.json", "x.dat"], "{gone:?}");
    let mut deleted: Vec<String> = gone
        .iter()
        .filter_map(|r| r.at.file_name()?.to_str().map(str::to_owned))
        .collect();
    deleted.sort();
    assert_eq!(deleted, ["a.json", "b.json"], "{gone:?}");
    let record = sddl(&crashes.join("1-1.json"));
    assert!(
        file_sealed(&record, true),
        "the record is sealed by its own handle: {record}"
    );
    let shape = sddl(&crashes);
    assert!(protected(&shape) && owner(&shape) == "BA", "{shape}");
    println!("{CHECKED}: T16");
}

/// Run `f` on this thread as this process's token with Administrators made
/// deny-only (`CreateRestrictedToken`, then `ImpersonateLoggedOnUser`): as a
/// worker that runs as the signed-in person, or a SYSTEM thread acting as
/// one. The thread is itself again afterwards, a panic included.
fn as_restricted<T>(f: impl FnOnce() -> T) -> T {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        CreateRestrictedToken, CreateWellKnownSid, DISABLE_MAX_PRIVILEGE, ImpersonateLoggedOnUser,
        LUA_TOKEN, RevertToSelf, SID_AND_ATTRIBUTES, TOKEN_DUPLICATE, TOKEN_QUERY,
        WinBuiltinAdministratorsSid,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    struct Revert;
    impl Drop for Revert {
        fn drop(&mut self) {
            // SAFETY: ends this thread's impersonation; no arguments.
            unsafe { RevertToSelf() };
        }
    }
    let mut process: HANDLE = std::ptr::null_mut();
    // SAFETY: the process pseudo-handle; `process` receives a token handle,
    // closed below.
    let ok = unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY,
            &mut process,
        )
    };
    assert!(ok != 0, "{}", std::io::Error::last_os_error());
    let mut sid = [0u64; 9];
    let mut size = std::mem::size_of_val(&sid) as u32;
    // SAFETY: `sid` holds `size` bytes, aligned for a SID.
    let ok = unsafe {
        CreateWellKnownSid(
            WinBuiltinAdministratorsSid,
            std::ptr::null_mut(),
            sid.as_mut_ptr().cast(),
            &mut size,
        )
    };
    assert!(ok != 0, "{}", std::io::Error::last_os_error());
    let disable = SID_AND_ATTRIBUTES {
        Sid: sid.as_mut_ptr().cast(),
        Attributes: 0,
    };
    let mut restricted: HANDLE = std::ptr::null_mut();
    // SAFETY: a token opened for duplication, one SID to make deny-only;
    // `restricted` receives a new token handle, closed below.
    let ok = unsafe {
        CreateRestrictedToken(
            process,
            LUA_TOKEN | DISABLE_MAX_PRIVILEGE,
            1,
            &disable,
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            &mut restricted,
        )
    };
    // SAFETY: the handle OpenProcessToken gave, closed once.
    unsafe { CloseHandle(process) };
    assert!(ok != 0, "{}", std::io::Error::last_os_error());
    // SAFETY: a token this process made from its own; closed once after.
    let ok = unsafe { ImpersonateLoggedOnUser(restricted) };
    let err = std::io::Error::last_os_error();
    // SAFETY: as above.
    unsafe { CloseHandle(restricted) };
    assert!(ok != 0, "{err}");
    let _revert = Revert;
    f()
}

/// T17 — a thread that acts as another account never makes an entry that
/// account owns: the token may not name Administrators as the owner, and the
/// make is refused instead of falling back to the caller as the owner.
/// Control: the same make on a thread that is itself is made, Administrators
/// its owner.
#[test]
fn nothing_is_made_for_the_account_a_thread_acts_as() {
    if !elevated_or_skip("T17: a make while the thread acts as another account") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let made = as_restricted(|| base_of(root.path()).sealed_dir("crashes", Seal::Private));
    let refused = made.expect_err("refused while the thread acts as another account");
    assert!(
        !root.path().join("crashes").exists(),
        "nothing is made: {refused}"
    );
    let held = base_of(root.path())
        .sealed_dir("crashes", Seal::Private)
        .expect("made by a thread that is itself");
    let shape = sddl(&root.path().join("crashes"));
    assert!(
        sealed(&shape, true) && owner(&shape) == "BA",
        "{shape} {held:?}"
    );
    println!("{CHECKED}: impersonation");
}

/// #5354 — the seal is asked by the token the thread acts with: a group that is in
/// it for denials alone, as Administrators is in an administrator's limited one, lets
/// nobody write. Under every seal, for each has SYSTEM and Administrators alone as
/// writers. Control: the thread that is itself, elevated, may.
#[test]
fn a_seal_lets_only_a_token_with_the_rights_write() {
    for seal in [Seal::Private, Seal::Readable] {
        let limited = as_restricted(|| seal.lets_us_write());
        assert!(matches!(limited, Ok(false)), "{limited:?}");
    }
    if !elevated_or_skip("#5354: a token with the rights may write") {
        return;
    }
    for seal in [Seal::Private, Seal::Readable] {
        let ours = seal.lets_us_write();
        assert!(matches!(ours, Ok(true)), "{ours:?}");
    }
    println!("{CHECKED}: #5354");
}

/// T18, D10 — a reader that runs as the person reaches the `Readable`
/// `crashes` below a folder it may not list: a middle folder sealed to SYSTEM
/// and Administrators, `crashes` below it `Readable` with a record in it.
/// Under a token with Administrators deny-only, `walk` passes the middle
/// folder with `FILE_READ_ATTRIBUTES` alone and reads the record. Control:
/// the same walk with that way through turned off is refused there.
#[test]
fn a_reader_as_the_person_reaches_a_readable_folder_below_a_sealed_one() {
    if !elevated_or_skip("D10: a read walk under a token with Administrators deny-only") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    {
        let mid = base_of(root.path())
            .sealed_dir("mid", Seal::Private)
            .unwrap();
        let crashes = mid.sealed_dir("crashes", Seal::Readable).unwrap();
        crashes
            .write_file("1-1.json", b"{}", Seal::Readable)
            .unwrap();
    }
    let read = as_restricted(|| {
        let held = HeldPath::base(root.path())?.walk(&["mid", "crashes"])?;
        held.expect("crashes is there").read_file("1-1.json", 64)
    });
    assert_eq!(
        read.as_ref().ok().cloned().flatten().as_deref(),
        Some(&b"{}"[..]),
        "the record is read through the folder it may not list: {read:?}"
    );
    let off = as_restricted(|| {
        super::NO_READ_THROUGH.with(|off| off.set(true));
        let walked = HeldPath::base(root.path()).and_then(|base| base.walk(&["mid", "crashes"]));
        super::NO_READ_THROUGH.with(|off| off.set(false));
        walked
    });
    let refused = off.expect_err("without the way through, the walk is refused");
    assert!(
        named(&refused.at, "mid"),
        "refused at the folder it may not list: {refused}"
    );
    println!("{CHECKED}: D10");
}

/// T10 — a tree holding a junction: what it leads to is kept, `left` names
/// it, the root stays. Control: a tree with none is removed.
#[test]
fn a_tree_removal_follows_no_link_and_leaves_what_holds_one() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("dir");
    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir_all(dir.join("t").join("sub")).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("keep.txt"), b"theirs").unwrap();
    std::fs::write(dir.join("t").join("sub").join("a.log"), b"x").unwrap();
    junction(&dir.join("t").join("sub").join("j"), &elsewhere);
    std::fs::create_dir_all(dir.join("u").join("sub")).unwrap();
    std::fs::write(dir.join("u").join("sub").join("a.log"), b"x").unwrap();
    std::fs::write(dir.join("u").join("b.log"), b"x").unwrap();
    let held = base_of(&dir);

    let dry = held.remove_tree("u", true).unwrap();
    assert!(dry.would_remove() && !dry.root_removed, "{dry:?}");
    assert!(
        dir.join("u").join("b.log").is_file(),
        "a dry run removes nothing"
    );

    let done = held.remove_tree("t", false).unwrap();
    assert!(elsewhere.join("keep.txt").is_file(), "{done:?}");
    assert!(!done.root_removed, "{done:?}");
    assert!(
        done.left.len() == 1 && named(&done.left[0].0, "j") && matches!(done.left[0].1, Why::Link),
        "{done:?}"
    );
    assert!(
        dir.join("t").join("sub").join("a.log").is_file(),
        "the whole tree is left"
    );

    let control = held.remove_tree("u", false).unwrap();
    assert!(
        control.root_removed && control.left.is_empty(),
        "{control:?}"
    );
    assert_eq!(control.removed_files, 2, "{control:?}");
    assert!(!dir.join("u").exists());

    let absent = held.remove_tree("v", false).unwrap();
    assert!(!absent.present && absent.left.is_empty(), "{absent:?}");
}

/// What this build does with `OBJ_DONT_REPARSE` (FR-145 records it): a name
/// with a junction in its middle, opened below a held folder with the flag.
/// Whatever the answer, the helper refuses the junction.
#[test]
fn obj_dont_reparse_is_measured_and_never_relied_on_alone() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("dir");
    let target = root.path().join("target");
    std::fs::create_dir(&dir).unwrap();
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("x"), b"x").unwrap();
    junction(&dir.join("j"), &target);
    let held = base_of(&dir);
    let answer = super::dont_reparse_answer(held.handle(), r"j\x");
    let build = std::process::Command::new(crate::appdirs::system32_tool("cmd.exe"))
        .args(["/c", "ver"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    println!("OBJ_DONT_REPARSE honoured: {answer} ({build})");
    let refused = held.walk(&["j"]).expect_err("the junction is refused");
    assert!(matches!(refused.why, Why::Link), "{refused}");
}

/// Each entry's deny entries for Administrators, taken out when a case ends,
/// passed or failed: the entry's owner may always change its DACL.
struct Undeny(Vec<PathBuf>);

impl Drop for Undeny {
    fn drop(&mut self) {
        for entry in &self.0 {
            icacls(entry, &["/remove:d", "*S-1-5-32-544", "/L"]);
        }
    }
}

/// `base`, under `root`, holding `Link`, a junction, and `plain`, a folder,
/// each denying Administrators every right, and `closed`, a folder that
/// denies them its listing, holding `link`, a junction that denies them every
/// right. No privilege is needed: each entry is this process's own, and an
/// owner may still read and change its DACL.
fn denied_entries(root: &Path) -> (PathBuf, Undeny) {
    let base = root.join("base");
    let target = root.join("target");
    std::fs::create_dir_all(base.join("plain")).unwrap();
    std::fs::create_dir_all(base.join("closed")).unwrap();
    std::fs::create_dir(&target).unwrap();
    junction(&base.join("Link"), &target);
    junction(&base.join("closed").join("link"), &target);
    let undeny = Undeny(vec![
        base.join("closed"),
        base.join("Link"),
        base.join("plain"),
        base.join("closed").join("link"),
    ]);
    for entry in &undeny.0[1..] {
        let denied = icacls(entry, &["/deny", "*S-1-5-32-544:(F)", "/L"]);
        assert!(denied, "{}", entry.display());
    }
    assert!(icacls(&undeny.0[0], &["/deny", "*S-1-5-32-544:(RD)"]));
    (base, undeny)
}

/// The system's own refusal of an open, access denied.
fn denied(why: &Why) -> bool {
    matches!(why, Why::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied)
}

/// FR-145 P3b-3 — a walk's open, refused access, of an entry that the held
/// folder's own listing shows as a reparse point is refused as a link, the
/// name matched without regard to case: a junction whose own DACL keeps
/// this process out, which no open of it as itself can read. Opened, made
/// where it is not there, or given the leaf policy, alike, and nothing is
/// made where it leads. Controls: a plain folder that denies the same stays
/// the system's answer, and so does the junction below a folder the walk
/// holds without its listing.
#[test]
fn a_walk_refuses_as_a_link_an_entry_it_may_not_open_that_its_folder_lists_as_one() {
    let root = tempfile::tempdir().unwrap();
    let (base, _undeny) = denied_entries(root.path());
    let held = base_of(&base);
    let refused = held
        .open_dir("link")
        .expect_err("a junction it may not open is refused");
    assert!(matches!(refused.why, Why::Link), "{refused}");
    assert!(named(&refused.at, "link"), "{refused}");
    let made = held
        .open_or_make_dir("link", Seal::Private)
        .expect_err("a junction it may not open is refused");
    assert!(matches!(made.why, Why::Link), "{made}");
    let leaf = held
        .sealed_dir("link", Seal::Private)
        .expect_err("a junction it may not open to move is refused");
    assert!(matches!(leaf.why, Why::Link), "{leaf}");
    assert!(
        names_in(&root.path().join("target")).is_empty(),
        "nothing made where it leads"
    );

    let plain = held
        .open_dir("plain")
        .expect_err("a folder it may not open is refused");
    assert!(denied(&plain.why), "{plain}");
    let unlisted = held
        .walk(&["closed", "link"])
        .expect_err("a junction it may not open is refused");
    assert!(denied(&unlisted.why), "{unlisted}");
}

/// FR-145 P3b-3 — the same entry, opened as `machine_tree::open_by_walk`
/// opens the last name (the takes, the parent's seal, a save's close), is
/// answered as a link too. Control: the plain folder that denies the same
/// stays the system's answer.
#[test]
fn an_open_any_below_refused_on_an_entry_its_folder_lists_as_a_link_is_a_link() {
    let root = tempfile::tempdir().unwrap();
    let (base, _undeny) = denied_entries(root.path());
    let held = base_of(&base);
    let below = held.open_any_below("link", super::READ_CONTROL);
    assert!(matches!(below, Err(Below::Link)), "{below:?}");
    let plain = held.open_any_below("plain", super::READ_CONTROL);
    assert!(
        matches!(&plain, Err(Below::Failed(e)) if e.kind() == std::io::ErrorKind::PermissionDenied),
        "{plain:?}"
    );
}

/// `GetCurrentProcessToken`'s pseudo-handle: this process's token, to query.
const PROCESS_TOKEN: windows_sys::Win32::Foundation::HANDLE = -4isize as _;
/// `GetCurrentThreadToken`'s pseudo-handle: this thread's own token, to query.
const THREAD_TOKEN: windows_sys::Win32::Foundation::HANDLE = -5isize as _;

/// The attributes `SeRestorePrivilege` has in `token` (`TokenPrivileges`), or
/// `None` where the token does not hold it or cannot be read.
fn restore_attributes(token: windows_sys::Win32::Foundation::HANDLE) -> Option<u32> {
    use windows_sys::Win32::Foundation::LUID;
    use windows_sys::Win32::Security::{
        GetTokenInformation, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_RESTORE_NAME,
        TOKEN_PRIVILEGES, TokenPrivileges,
    };
    let mut luid = LUID {
        LowPart: 0,
        HighPart: 0,
    };
    // SAFETY: a NUL-terminated name, and a LUID to write.
    if unsafe { LookupPrivilegeValueW(std::ptr::null(), SE_RESTORE_NAME, &mut luid) } == 0 {
        return None;
    }
    let mut len = 0u32;
    // SAFETY: a size query: no buffer, and `len` to write.
    unsafe { GetTokenInformation(token, TokenPrivileges, std::ptr::null_mut(), 0, &mut len) };
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: `buf` holds `len` bytes, aligned for the struct.
    let read = unsafe {
        GetTokenInformation(
            token,
            TokenPrivileges,
            buf.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    };
    if read == 0 {
        return None;
    }
    let privileges = buf.as_ptr().cast::<TOKEN_PRIVILEGES>();
    // SAFETY: the struct the call wrote, and the count of entries it holds,
    // each within `buf`.
    let held: &[LUID_AND_ATTRIBUTES] = unsafe {
        std::slice::from_raw_parts(
            (*privileges).Privileges.as_ptr(),
            (*privileges).PrivilegeCount as usize,
        )
    };
    held.iter()
        .find(|p| p.Luid.LowPart == luid.LowPart && p.Luid.HighPart == luid.HighPart)
        .map(|p| p.Attributes)
}

/// FR-145 P3b-3 (T78) — the take's second open runs with the right to restore
/// files and directories in effect on its own thread alone, for that open
/// alone (`restoring`): inside, the thread acts on a token of its own in which
/// the right is on; the process token holds the right disabled before, inside
/// and after; and afterwards the thread acts as itself again, a panic inside
/// included. The process is first put where a prompt from the Start menu and
/// the service are, the right held but disabled, whatever shell started it
/// and whatever ran before: from there only the take can turn it on.
#[test]
fn the_take_turns_the_restore_right_on_for_its_thread_alone_and_reverts() {
    use windows_sys::Win32::Security::SE_PRIVILEGE_ENABLED;
    if !elevated_or_skip("T78: the take's right to restore files, on its thread alone") {
        return;
    }
    crate::machine_tree::tests::on_ntfs::disable_dacl_override_privileges();
    let disabled = |at: &str| {
        let attributes = restore_attributes(PROCESS_TOKEN);
        assert!(
            attributes.is_some_and(|it| it & SE_PRIVILEGE_ENABLED == 0),
            "{at}, the process token holds the right, disabled: {attributes:?}"
        );
    };
    disabled("before");
    let process = restore_attributes(PROCESS_TOKEN);
    assert!(!super::impersonating(), "the test thread acts as itself");
    let inside = super::restoring(|| {
        (
            super::impersonating(),
            restore_attributes(THREAD_TOKEN),
            restore_attributes(PROCESS_TOKEN),
        )
    })
    .expect("an elevated token may turn the right on");
    assert!(inside.0, "inside, the thread acts on a token of its own");
    assert!(
        inside.1.is_some_and(|it| it & SE_PRIVILEGE_ENABLED != 0),
        "the right is on in the thread's own token: {:?}",
        inside.1
    );
    assert!(
        inside.2.is_some_and(|it| it & SE_PRIVILEGE_ENABLED == 0),
        "inside, the process token holds the right, disabled: {:?}",
        inside.2
    );
    assert_eq!(inside.2, process, "inside, the process token is unchanged");
    assert!(!super::impersonating(), "after, the thread acts as itself");
    disabled("after");
    assert_eq!(restore_attributes(PROCESS_TOKEN), process, "after too");
    let panicked = std::panic::catch_unwind(|| {
        super::restoring::<()>(|| panic!("T78: a panic inside the take's second open"))
    });
    assert!(panicked.is_err(), "the panic came out");
    assert!(
        !super::impersonating(),
        "the thread acts as itself after a panic inside"
    );
    disabled("after a panic inside");
    assert_eq!(
        restore_attributes(PROCESS_TOKEN),
        process,
        "and the process token is unchanged"
    );
    println!("{CHECKED}: restoring");
}

/// FR-145 P3b-3 (T78) — a thread that already acts as another account is
/// refused the take's second open, which never runs; what the thread acts as
/// is left as it was. Control: the same thread, itself again, is not
/// impersonating.
#[test]
fn the_take_refuses_its_second_open_to_a_thread_that_acts_as_another_account() {
    use windows_sys::Win32::Security::{ImpersonateSelf, RevertToSelf, SecurityImpersonation};
    struct Revert;
    impl Drop for Revert {
        fn drop(&mut self) {
            // SAFETY: ends this thread's impersonation; no arguments.
            unsafe { RevertToSelf() };
        }
    }
    assert!(!super::impersonating(), "the test thread acts as itself");
    // SAFETY: the impersonation level alone; reverted by the guard below.
    let on = unsafe { ImpersonateSelf(SecurityImpersonation) };
    assert_ne!(on, 0, "{}", std::io::Error::last_os_error());
    let revert = Revert;
    let mut ran = false;
    let refused = super::restoring(|| ran = true);
    assert!(
        refused.is_err() && !ran,
        "refused, and never run: {refused:?}"
    );
    assert!(
        super::impersonating(),
        "what the thread acts as is left as it was"
    );
    drop(revert);
    assert!(!super::impersonating(), "itself again");
}

/// FR-145 P3b-3 (T78) — the take's second open opens what the first could
/// not, below the same held folder, and never through a link: a folder that
/// denies Administrators every right is opened, a plain folder; a junction
/// that denies them every right is opened as the junction itself (the caller
/// refuses it as a link), and what it leads to keeps its owner and DACL. The
/// process holds the rights that override a DACL disabled first, as a prompt
/// from the Start menu and the service do: the open has only what the take
/// turns on for its own thread.
#[test]
fn the_takes_second_open_opens_a_folder_that_keeps_administrators_out_and_never_a_link_through() {
    use std::os::windows::fs::MetadataExt as _;
    const WRITE: u32 = super::READ_CONTROL | super::WRITE_DAC | super::WRITE_OWNER;
    if !elevated_or_skip("T78: the take's second open below a held folder") {
        return;
    }
    crate::machine_tree::tests::on_ntfs::disable_dacl_override_privileges();
    let root = tempfile::tempdir().unwrap();
    let (base, _undeny) = denied_entries(root.path());
    let target = sddl(&root.path().join("target"));
    let held = base_of(&base);
    let first = held.open_any_below("plain", WRITE);
    assert!(
        matches!(&first, Err(Below::Failed(e)) if e.raw_os_error() == Some(5)),
        "the first open is refused: {first:?}"
    );
    let plain = held
        .open_any_below_to_take("plain", WRITE)
        .expect("the second open opens it")
        .expect("it is there");
    let meta = plain.metadata().unwrap();
    assert!(
        meta.is_dir() && meta.file_attributes() & super::FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "a plain folder"
    );
    let link = held
        .open_any_below_to_take("Link", WRITE)
        .expect("the second open opens the junction itself")
        .expect("it is there");
    assert_ne!(
        link.metadata().unwrap().file_attributes() & super::FILE_ATTRIBUTE_REPARSE_POINT,
        0,
        "the junction itself, never what it leads to"
    );
    drop((plain, link));
    assert_eq!(
        sddl(&root.path().join("target")),
        target,
        "what it leads to keeps its owner and DACL"
    );
    println!("{CHECKED}: the second open");
}

/// Entries that another program has open and has not let go of.
mod in_use {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::machine_tree::held::{A_TREE_HAS, Refusal};
    use crate::no_wait::test_support::{
        Holder, Kind, between_the_opens, done_beside, until_asked, within,
    };
    use crate::no_wait::{Deadline, START_WAIT, is_held};

    /// Far more than a call here takes that waits for nobody.
    const AT_ONCE: Duration = Duration::from_secs(8);
    const NAME: &str = "file.txt";
    const ACCESS_DENIED: i32 = 5;

    type Call = fn(&HeldPath) -> Result<(), Refusal>;

    /// Each call that opens one file below a held folder, and whether it only
    /// reads.
    const CALLS: [(&str, bool, Call); 7] = [
        ("read", true, |d| d.read_file(NAME, 64).map(drop)),
        ("read the end", true, |d| {
            d.read_file_tail(NAME, 64).map(drop)
        }),
        ("append", false, |d| {
            d.append_file(NAME, Seal::Private).map(drop)
        }),
        ("rename", false, |d| d.rename_file(NAME, d, "to.txt", false)),
        ("rename as itself", false, |d| {
            d.rename_entry_where_none_is(NAME, d, "to.txt").map(drop)
        }),
        ("remove", false, |d| d.remove_file(NAME).map(drop)),
        ("remove one certain file", false, |d| {
            let entries = d.entries()?;
            let entry = entries.iter().find(|e| e.name == NAME).expect("listed");
            d.remove_file_if(NAME, entry.id, || true).map(drop)
        }),
    ];

    /// A save that is refused its name, as a person's in a machine folder that nobody has
    /// closed yet, gives Windows' own answer and leaves nothing: its temporary file goes by
    /// the handle it was made with. Under the names of `config::place_held`.
    #[test]
    fn a_write_that_is_refused_its_name_leaves_nothing() {
        let root = tempfile::tempdir().unwrap();
        // It may make files there, and not delete those of others.
        let mine = format!("*{}:(OI)(CI)M", me());
        // A new folder may come with entries of its own, as on CI's runner.
        assert!(icacls(root.path(), &["/reset"]));
        assert!(icacls(root.path(), &["/inheritance:r", "/grant:r", &mine]));
        let held = base_of(root.path());
        let mut there = Vec::new();
        for name in ["config.toml", "config.toml.prev"] {
            let (at, temp) = (
                root.path().join(name),
                format!("{name}.tmp.{}", std::process::id()),
            );
            for old in [None, Some("old")] {
                if let Some(old) = old {
                    std::fs::write(&at, old).unwrap();
                    there.push(name);
                }
                // The seal gives an administrator who runs this what a person has not.
                let made = root.path().join(&temp);
                between_the_opens(move || {
                    if made.exists() {
                        assert!(icacls(&made, &["/remove", "*S-1-5-18", "*S-1-5-32-544"]));
                    }
                });
                let refused = held
                    .write_file_through(&temp, name, b"new", Seal::Private, true)
                    .expect_err("refused its name");
                let denied =
                    matches!(&refused.why, Why::Io(e) if e.raw_os_error() == Some(ACCESS_DENIED));
                assert!(denied, "{name}: {refused}");
                assert!(!is_held(&refused.into()), "{name}");
                assert_eq!(names_in(root.path()), there, "{name}");
                assert_eq!(std::fs::read_to_string(&at).ok().as_deref(), old, "{name}");
            }
        }
    }

    fn a_file(dir: &Path) -> PathBuf {
        let path = dir.join(NAME);
        std::fs::write(&path, "kept").expect("write the file");
        path
    }

    /// Each call that reads or writes a file it has opened or made, and whether
    /// that file is a new one.
    const CONTENTS: [(&str, bool, Call); 7] = [
        ("read", false, |d| d.read_file(NAME, 64).map(drop)),
        ("read the end", false, |d| {
            d.read_file_tail(NAME, 64).map(drop)
        }),
        ("append", true, |d| {
            d.append_file("log.txt", Seal::Private).map(drop)
        }),
        ("write", true, |d| d.write_file(NAME, b"new", Seal::Private)),
        ("write for good", true, |d| {
            d.write_file_durable(NAME, b"new", Seal::Private)
        }),
        ("write aside", true, |d| {
            d.write_temp("aside.txt", b"new", Seal::Private).map(drop)
        }),
        ("write where none is", true, |d| {
            d.write_file_new("new.txt", b"new", Seal::Private).map(drop)
        }),
    ];

    /// Each call that deletes or renames a file, or puts one at its name, and
    /// whether it is the last.
    const CHANGES: [(&str, bool, Call); 8] = [
        ("rename", false, |d| d.rename_file(NAME, d, "to.txt", false)),
        ("rename as itself", false, |d| {
            d.rename_entry_where_none_is(NAME, d, "to.txt").map(drop)
        }),
        ("remove", false, |d| d.remove_file(NAME).map(drop)),
        ("remove one certain file", false, |d| {
            let entries = d.entries()?;
            let entry = entries.iter().find(|e| e.name == NAME).expect("listed");
            d.remove_file_if(NAME, entry.id, || true).map(drop)
        }),
        ("write", true, |d| d.write_file(NAME, b"new", Seal::Private)),
        ("write for good", true, |d| {
            d.write_file_durable(NAME, b"new", Seal::Private)
        }),
        ("write aside, and place it", true, |d| {
            d.write_temp("aside.txt", b"new", Seal::Private)?
                .place(NAME, true)
        }),
        ("rename onto it", true, |d| {
            std::fs::write(d.path().join("from.txt"), "new").expect("writes");
            d.rename_file("from.txt", d, NAME, true)
        }),
    ];

    /// A change of a file that another program has open ends, and says that it
    /// is held. The file is as it was, and once it is let go of, the same call
    /// goes through.
    #[test]
    fn a_file_in_use_is_changed_later_and_never_waited_for() {
        let mut wrong = Vec::new();
        for (what, at_its_name, call) in CHANGES {
            for kind in Kind::ALL {
                if !at_its_name && kind != Kind::Rh {
                    continue;
                }
                let root = tempfile::tempdir().unwrap();
                let path = a_file(root.path());
                let holder = Holder::of(&path, kind);
                let done = until_asked(
                    &holder,
                    |done: &Option<Result<(), Refusal>>| matches!(done, Some(Err(r)) if matches!(r.why, Why::Held)),
                    || {
                        let dir = base_of(root.path());
                        done_beside(Some(&holder), AT_ONCE, move || call(&dir))
                    },
                );
                let asked = holder.was_asked();
                drop(holder);
                match done {
                    None => wrong.push(format!("{what}, {kind:?}: it waits")),
                    Some(Err(r)) if matches!(r.why, Why::Held) => {
                        if !asked {
                            let at = r.at.display();
                            wrong.push(format!("{what}, {kind:?}: nobody was asked, {at}"));
                        }
                        if std::fs::read(&path).ok().as_deref() != Some(b"kept") {
                            wrong.push(format!("{what}, {kind:?}: changed"));
                        }
                        let left = names_in(root.path());
                        if left != [NAME] && what != "rename onto it" {
                            wrong.push(format!("{what}, {kind:?}: left {left:?}"));
                        }
                        if let Err(e) = call(&base_of(root.path())) {
                            wrong.push(format!("{what}, {kind:?}: let go of, and {e}"));
                        }
                    }
                    Some(done) => wrong.push(format!("{what}, {kind:?}: {done:?}")),
                }
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// So does the removal of a folder that a program has open.
    #[test]
    fn a_folder_in_use_is_removed_later_and_never_waited_for() {
        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let holder = Holder::of(&sub, Kind::Rh);
        let dir = base_of(root.path());
        let done = within(AT_ONCE, move || dir.remove_empty_dir("sub"));
        drop(holder);
        let refused = done.expect("it waits").expect_err("it is in use");
        assert!(matches!(refused.why, Why::Held), "{refused}");
        assert!(sub.exists());
        assert!(base_of(root.path()).remove_empty_dir("sub").unwrap());
    }

    /// A file that was put at its name and is flushed there: a program that
    /// comes in between is not waited for either, and the file stays.
    #[test]
    fn a_program_that_comes_before_the_flush_of_a_file_holds_it() {
        const ATTRIBUTES: u32 = 0x80;
        let root = tempfile::tempdir().unwrap();
        let path = a_file(root.path());
        let dir = base_of(root.path());
        let theirs = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (there, at) = (theirs.clone(), path.clone());
        let mine = format!("*{}:F", me());
        let mut opens = 0;
        let done = within(AT_ONCE, move || {
            between_the_opens(move || {
                opens += 1;
                if opens == 2 {
                    assert!(icacls(&at, &["/grant", &mine]));
                    let holder = Holder::with(&at, Kind::Rwh, ATTRIBUTES, 7);
                    *there.lock().unwrap() = Some(holder.expect("one is there"));
                }
            });
            dir.write_file_durable(NAME, b"new", Seal::Private)
        });
        assert!(theirs.lock().unwrap().take().is_some(), "it came");
        let refused = done.expect("it waits").expect_err("it is held");
        assert!(matches!(refused.why, Why::Held), "{refused}");
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }

    /// Another program that gets a file right after the call has opened or made
    /// it: the call says that it is held. It neither waits nor reads or writes
    /// through the file, and what it made goes again where it may.
    #[test]
    fn a_program_that_comes_right_after_the_open_holds_the_file() {
        for kind in [Kind::Rw, Kind::Rwh] {
            comes_right_after_the_open(kind);
        }
    }

    fn comes_right_after_the_open(kind: Kind) {
        const ATTRIBUTES: u32 = 0x80;
        let mut wrong = Vec::new();
        for (what, new, call) in CONTENTS {
            let root = tempfile::tempdir().unwrap();
            let path = a_file(root.path());
            // `icacls` below takes longer than one pass has.
            let dir = base_of(root.path()).asking_each();
            let theirs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let (there, folder) = (theirs.clone(), root.path().to_path_buf());
            let mine = format!("*{}:F", me());
            let done = within(AT_ONCE, move || {
                between_the_opens(move || {
                    let mut files = std::fs::read_dir(&folder).unwrap().flatten();
                    let file = files.find(|f| (f.file_name() != NAME) == new);
                    let file = file.expect("the call has opened it").path();
                    if new {
                        // As the daemon may, whom its seal names.
                        assert!(icacls(&file, &["/grant", &mine]));
                        std::thread::sleep(
                            crate::no_wait::START_WAIT + crate::no_wait::CHANGES_HAVE,
                        );
                    }
                    let holder = Holder::with(&file, kind, ATTRIBUTES, 7);
                    there.lock().unwrap().push(holder.expect("one is there"));
                });
                call(&dir)
            });
            let came = theirs.lock().unwrap().drain(..).count();
            match done {
                None => wrong.push(format!("{what}: it waits")),
                Some(Err(r)) if matches!(r.why, Why::Held) => {}
                Some(done) => wrong.push(format!("{what}: {done:?}")),
            }
            if came != 1 {
                wrong.push(format!("{what}: {came} came"));
            }
            if std::fs::read(&path).ok().as_deref() != Some(b"kept") {
                wrong.push(format!("{what}: changed"));
            }
            let left = names_in(root.path());
            if left != [NAME] && what != "append" && kind == Kind::Rw {
                wrong.push(format!("{what}: left {left:?}"));
            }
        }
        assert!(wrong.is_empty(), "{kind:?}\n{}", wrong.join("\n"));
    }

    /// It is there and stays, and the answer is no other refusal: neither
    /// "it is not there" nor an error a caller may read as one.
    #[test]
    fn a_file_that_another_program_has_open_is_held_and_stays_as_it_is() {
        let mut wrong = Vec::new();
        for (what, reads, call) in CALLS {
            for kind in [Kind::Batch, Kind::Filter, Kind::Rwh] {
                if reads && !Kind::STOP_A_READ.contains(&kind) {
                    continue;
                }
                let root = tempfile::tempdir().unwrap();
                let path = a_file(root.path());
                let dir = base_of(root.path());
                let holder = Holder::of(&path, kind);
                let done = within(AT_ONCE, move || call(&dir));
                drop(holder);
                match done {
                    None => wrong.push(format!("{what}, {kind:?}: it waits")),
                    Some(Err(r)) if matches!(r.why, Why::Held) => {
                        let e = std::io::Error::from(r);
                        if !is_held(&e) || !e.to_string().contains(NAME) {
                            wrong.push(format!("{what}, {kind:?}: said as {e:?}"));
                        }
                        if std::fs::read(&path).ok().as_deref() != Some(b"kept") {
                            wrong.push(format!("{what}, {kind:?}: changed"));
                        }
                    }
                    Some(done) => wrong.push(format!("{what}, {kind:?}: {done:?}")),
                }
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// The base of a walk, open in a program that lists it and shares it with
    /// nobody: held, however the walk begins.
    #[test]
    fn a_base_in_use_is_held() {
        type Reach = fn(&Path) -> Result<(), Refusal>;
        const TO_LIST: u32 = 0x8000_0000;
        let ways: [(&str, Reach); 3] = [
            ("base", |b| HeldPath::base(b).map(drop)),
            ("below", |b| HeldPath::below(b, &b.join("sub")).map(drop)),
            ("a walk to make", |b| {
                HeldPath::machine_from(b, &b.join("sub"), Some(Seal::Private), false).map(drop)
            }),
        ];
        for kind in [Kind::R, Kind::Rh] {
            let root = tempfile::tempdir().unwrap();
            let at = root.path().join("base");
            std::fs::create_dir_all(at.join("sub")).unwrap();
            let holder = Holder::with(&at, kind, TO_LIST, 0).expect("nobody has it");
            for (what, reach) in ways {
                let base = at.clone();
                let done = within(AT_ONCE, move || reach(&base));
                let refused = done.unwrap_or_else(|| panic!("{what}, {kind:?}: it waits"));
                let refused = refused.expect_err(what);
                assert!(
                    matches!(refused.why, Why::Held),
                    "{what}, {kind:?}: {refused}"
                );
                assert!(!at.join("sub").join("sub").exists());
            }
            drop(holder);
            assert!(HeldPath::base(&at).is_ok(), "{kind:?}");
        }
    }

    /// A pass over the files of a folder that is held for longer: its asking
    /// ends for all of them together, and the folder's own calls keep theirs.
    #[test]
    fn a_pass_over_files_in_use_has_one_deadline() {
        let root = tempfile::tempdir().unwrap();
        let names: Vec<String> = (0..6).map(|n| format!("{n}.txt")).collect();
        let mut holders = Vec::new();
        for name in &names {
            let path = root.path().join(name);
            std::fs::write(&path, "kept").unwrap();
            holders.push(Holder::of(&path, Kind::Batch));
        }
        let dir = base_of(root.path());
        let took = |dir: HeldPath| {
            let names = names.clone();
            let done = within(AT_ONCE, move || {
                let began = Instant::now();
                for name in &names {
                    let refused = dir.read_file(name, 64).expect_err("it is held");
                    assert!(matches!(refused.why, Why::Held), "{refused}");
                }
                began.elapsed()
            });
            done.expect("it waits")
        };
        let pass = took(dir.for_one_pass().unwrap());
        let each = took(dir);
        let alone = crate::no_wait::START_WAIT;
        assert!(pass < alone * 5, "one pass: {pass:?}");
        assert!(each >= alone * 6, "a call each: {each:?}");
    }

    /// A program that shares its file with nobody is the same answer.
    #[test]
    fn a_file_that_another_program_shares_with_nobody_is_held() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let path = a_file(root.path());
        let dir = base_of(root.path());
        let _open = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        for (what, _, call) in CALLS {
            let refused = call(&dir).expect_err(what);
            assert!(matches!(refused.why, Why::Held), "{what}: {refused}");
        }
    }

    /// One that lets go within the time is waited for, and the call is done.
    #[test]
    fn a_file_that_is_let_go_of_in_time_is_opened() {
        for (what, _, call) in CALLS {
            let root = tempfile::tempdir().unwrap();
            let path = a_file(root.path());
            let dir = base_of(root.path()).asking_until(Deadline::after(AT_ONCE));
            let holder = Holder::of(&path, Kind::Batch).lets_go(Duration::from_millis(300));
            let done = within(AT_ONCE * 2, move || call(&dir));
            holder.join().unwrap();
            assert!(matches!(done, Some(Ok(()))), "{what}: {done:?}");
        }
    }

    /// A folder below one with a deadline has the same.
    #[test]
    fn a_deadline_is_handed_down() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("sub")).unwrap();
        let path = a_file(&root.path().join("sub"));
        let until = Deadline::after(Duration::from_millis(1500));
        let dir = base_of(root.path()).asking_until(until);
        let _holder = Holder::of(&path, Kind::Batch);
        let start = Instant::now();
        let refused = within(AT_ONCE, move || {
            let sub = dir.open_dir("sub").unwrap().expect("there");
            sub.read_file(NAME, 64).expect_err("held")
        })
        .expect("ends");
        assert!(matches!(refused.why, Why::Held), "{refused}");
        assert!(start.elapsed() > Duration::from_millis(1200), "asked until");
    }

    /// The files of one call share its time: a folder full of files in use
    /// takes no longer than one.
    #[test]
    fn a_call_over_many_files_in_use_takes_the_time_of_one() {
        const MANY: usize = 16;
        type Over = fn(&HeldPath) -> Vec<(PathBuf, Why)>;
        let calls: [(&str, Over); 2] = [
            ("remove the tree", |d| {
                let d = d.for_one_pass().unwrap();
                let done = d.remove_tree("sub", false).expect("the folder opens");
                assert!(done.present && !done.root_removed, "{done:?}");
                done.left
            }),
            ("keep what is plain", |d| {
                let sub = d.open_dir("sub").unwrap().expect("there");
                let said = sub.keep_only_plain(|_| true, Seal::Private);
                said.into_iter().map(|r| (r.at, r.why)).collect()
            }),
        ];
        // A batch holder is in the way of the open, one with read and handle
        // caching of the delete that follows.
        for ((what, call), kind) in calls
            .into_iter()
            .flat_map(|one| [(one, Kind::Batch), (one, Kind::Rh)])
        {
            let root = tempfile::tempdir().unwrap();
            let sub = root.path().join("sub");
            std::fs::create_dir(&sub).unwrap();
            let held: Vec<(PathBuf, Holder)> = (0..MANY)
                .map(|n| {
                    let path = sub.join(format!("{n}.txt"));
                    std::fs::write(&path, "kept").unwrap();
                    let holder = Holder::of(&path, kind);
                    (path, holder)
                })
                .collect();
            let dir = base_of(root.path());
            let start = Instant::now();
            let left = within(AT_ONCE, move || call(&dir));
            let took = start.elapsed();
            let files: Vec<PathBuf> = held.into_iter().map(|(path, _)| path).collect();
            let left = left.unwrap_or_else(|| panic!("{what}, {kind:?}: it waits"));
            assert!(took < Duration::from_millis(2500), "{what}: {took:?}");
            for path in &files {
                let said = left
                    .iter()
                    .any(|(at, why)| at == path && matches!(why, Why::Held));
                assert!(said, "{what}: {} in {left:?}", path.display());
                assert!(path.exists(), "{what}: {} stays", path.display());
            }
        }
    }

    /// A tree has more time than one entry: one that is let go of later goes with
    /// the rest, and so does what somebody only reads.
    #[test]
    fn a_tree_has_longer_than_one_of_its_entries() {
        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        for name in ["0.txt", "1.txt"] {
            std::fs::write(sub.join(name), "goes").unwrap();
        }
        let dir = base_of(root.path());
        let _reads = std::fs::File::open(sub.join("1.txt")).unwrap();
        let later = START_WAIT * 6;
        let gone = Holder::of(&sub.join("0.txt"), Kind::Batch).lets_go(later);
        let done = within(A_TREE_HAS * 2, move || dir.remove_tree("sub", false));
        gone.join().unwrap();
        let done = done.expect("it waits").expect("the folder opens");
        assert!(done.root_removed && done.left.is_empty(), "{done:?}");
        assert!(!sub.exists());
    }

    /// The repair's open says it the way the standard library does.
    #[test]
    fn an_entry_that_the_repair_opens_is_held() {
        let root = tempfile::tempdir().unwrap();
        let path = a_file(root.path());
        let dir = base_of(root.path());
        let _holder = Holder::of(&path, Kind::Batch);
        let below = within(AT_ONCE, move || {
            dir.open_any_below(NAME, super::super::READ_CONTROL | super::super::MOVE)
        })
        .expect("ends");
        assert!(
            matches!(&below, Err(Below::Failed(e)) if is_held(e)),
            "{below:?}"
        );
    }

    /// The take gives the right back between two asks, and says it the same.
    #[test]
    fn an_entry_that_the_take_opens_is_held() {
        if !elevated_or_skip("the take of an entry in use") {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let path = a_file(root.path());
        let dir = base_of(root.path());
        let _holder = Holder::of(&path, Kind::Batch);
        let below = within(AT_ONCE, move || {
            dir.open_any_below_to_take(NAME, super::super::MOVE)
        })
        .expect("ends");
        assert!(
            matches!(&below, Err(Below::Failed(e)) if is_held(e)),
            "{below:?}"
        );
    }
}
