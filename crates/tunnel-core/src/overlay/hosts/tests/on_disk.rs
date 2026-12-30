// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5247 — the hosts file apart from its bytes: whose it is, what it may be used
//! for, where it is, and what a write that fails leaves. Every file is in a folder
//! of the test's own.

use super::*;

/// The block comes, changes and goes, and `check` holds after each step. Each time a
/// new file takes the place, or the file is written `in_place`, for a reason with
/// these words in it.
#[track_caller]
fn through_the_rung(path: &Path, in_place: Option<&str>, check: impl Fn(&str)) {
    for (step, entries) in [
        ("the write", one()),
        ("the update", two()),
        ("the clear", Vec::new()),
    ] {
        let way = super::super::write_block(0, path, MINE, &entries).unwrap();
        match (in_place, way.expect(step)) {
            (None, file::Way::New) => {}
            (Some(words), file::Way::InPlace(why)) if why.contains(words) => {}
            (_, way) => panic!("{step}: {way:?}"),
        }
        assert_eq!(
            has(&std::fs::read(path).unwrap(), " alpha.myorg.example"),
            !entries.is_empty(),
            "{step}"
        );
        check(step);
    }
}

/// The names in the folder `dir`, sorted.
fn listed(dir: &Path) -> Vec<String> {
    let all = std::fs::read_dir(dir).unwrap();
    let mut all: Vec<_> = all
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    all.sort();
    all
}

/// What the file is apart from its bytes, in words: its mode, owner and group, its
/// access list, and on Linux its SELinux label.
#[cfg(unix)]
fn rights(path: &Path) -> String {
    use std::os::unix::fs::MetadataExt as _;
    let m = std::fs::metadata(path).unwrap();
    #[cfg(target_os = "linux")]
    let label = label(path);
    #[cfg(not(target_os = "linux"))]
    let label = "";
    let list = list(path);
    let mode = m.mode() & 0o7777;
    format!("{mode:o} {}:{} [{list}] {label}", m.uid(), m.gid())
}

#[cfg(target_os = "linux")]
fn c_path(path: &Path) -> std::ffi::CString {
    use std::os::unix::ffi::OsStrExt as _;
    std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap()
}

/// An extended attribute of a file, or nothing.
#[cfg(target_os = "linux")]
fn attribute(path: &Path, name: &std::ffi::CStr) -> Vec<u8> {
    let mut value = vec![0u8; 256];
    // SAFETY: both names end in NUL, and the buffer is as long as it says.
    let len = unsafe {
        libc::getxattr(
            c_path(path).as_ptr(),
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };
    value.truncate(usize::try_from(len).unwrap_or(0));
    value
}

#[cfg(target_os = "linux")]
fn set_attribute(path: &Path, name: &std::ffi::CStr, value: &[u8]) -> io::Result<()> {
    // SAFETY: both names end in NUL, and the value is as long as it says.
    let rc = unsafe {
        libc::setxattr(
            c_path(path).as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    match rc {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The SELinux label of a file, or nothing.
#[cfg(target_os = "linux")]
fn label(path: &Path) -> String {
    let label = attribute(path, c"security.selinux");
    String::from_utf8_lossy(&label)
        .trim_end_matches('\0')
        .into()
}

/// Root can give a file a label also where no SELinux runs, but for root in some
/// containers. Whether it did.
#[cfg(target_os = "linux")]
fn set_label(path: &Path, label: &str) -> bool {
    set_attribute(path, c"security.selinux", label.as_bytes()).is_ok()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn set_label(_: &Path, _: &str) -> bool {
    false
}

/// The access list of a file, or nothing.
#[cfg(target_os = "linux")]
fn list(path: &Path) -> String {
    attribute(path, c"system.posix_acl_access")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The access list of a file as `ls` says it, or nothing.
#[cfg(target_os = "macos")]
fn list(path: &Path) -> String {
    let out = std::process::Command::new("/bin/ls")
        .arg("-lde")
        .arg(path)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = said.lines().skip(1).map(str::trim).collect();
    lines.join(", ")
}

/// Entries of an access list: the kind, the rights, and whose.
#[cfg(target_os = "linux")]
type List = [(u16, u16, u32); 5];

/// Two lists, one with an entry for a user and one with an entry for a group.
#[cfg(target_os = "linux")]
const LISTS: [List; 2] = {
    const NOBODY: u32 = u32::MAX;
    [
        [
            (0x01, 6, NOBODY),
            (0x02, 6, 12345),
            (0x04, 4, NOBODY),
            (0x10, 6, NOBODY),
            (0x20, 4, NOBODY),
        ],
        [
            (0x01, 6, NOBODY),
            (0x04, 4, NOBODY),
            (0x08, 6, 23456),
            (0x10, 4, NOBODY),
            (0x20, 0, NOBODY),
        ],
    ]
};

/// Give `path` this list, or a folder the list its new files get. `false` where the
/// file system here has none, which on GitHub's runner is a failure.
#[cfg(target_os = "linux")]
fn set_list(path: &Path, list: &List) -> bool {
    let name = if path.is_dir() {
        c"system.posix_acl_default"
    } else {
        c"system.posix_acl_access"
    };
    let mut value = 2u32.to_le_bytes().to_vec();
    for (kind, rights, whose) in list {
        value.extend_from_slice(&kind.to_le_bytes());
        value.extend_from_slice(&rights.to_le_bytes());
        value.extend_from_slice(&whose.to_le_bytes());
    }
    match set_attribute(path, name, &value) {
        Ok(()) => true,
        Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) && !on_a_runner() => {
            say("SKIPPED, this file system has no access lists");
            false
        }
        Err(e) => panic!("{e}"),
    }
}

#[cfg(unix)]
fn on_a_runner() -> bool {
    std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted")
}

/// A line of the test's own on stderr, past the harness.
#[cfg(unix)]
fn say(line: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr(), "hosts file: {line}");
}

/// What only root can do. On GitHub's runner the `test` runs once more as root, and
/// has to say `done` there; elsewhere it says that it did not run, unless it is root
/// already.
#[cfg(unix)]
#[track_caller]
fn as_root(test: &str, done: &str, cell: impl FnOnce() -> String) {
    // SAFETY: it reads this process's own number and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        say(&cell());
    } else if on_a_runner() {
        let out = std::process::Command::new("sudo")
            .arg("-n")
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", &full_name(test), "--nocapture"])
            .output()
            .expect("sudo runs");
        let said = [out.stdout, out.stderr].concat();
        let said = String::from_utf8_lossy(&said);
        assert!(out.status.success() && said.contains(done), "{said}");
        say(done);
    } else {
        say(&format!("SKIPPED {test}, it takes root"));
    }
}

#[cfg(unix)]
fn full_name(test: &str) -> String {
    format!("overlay::hosts::tests::on_disk::{test}")
}

#[cfg(windows)]
use on_windows::{ATTRIBUTES, NoDeleting, attributes, own_rights, rights};

/// A file like one that somebody set up: rights that no new file in its folder has.
fn set_up(s: &Scratch) {
    s.put(b"::1 localhost\n2001:db8::5 fileserver");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::Permissions::from_mode(0o640);
        std::fs::set_permissions(s.hosts(), mode).unwrap();
    }
    #[cfg(windows)]
    own_rights(&s.hosts(), "D:P");
}

/// #5247 — on Unix the file keeps its mode, whatever the daemon's umask is.
#[cfg(unix)]
#[test]
fn the_file_keeps_its_mode() {
    use std::os::unix::fs::PermissionsExt as _;
    for mode in [0o600, 0o664, 0o444, 0o604] {
        let s = Scratch::with(b"::1 localhost\n");
        std::fs::set_permissions(s.hosts(), std::fs::Permissions::from_mode(mode)).unwrap();
        let before = rights(&s.hosts());
        through_the_rung(&s.hosts(), None, |step| {
            assert_eq!(rights(&s.hosts()), before, "{step}");
        });
        assert_eq!(listed(&s.0), ["hosts"]);
    }
}

/// #5247 — and its owner, its group and its SELinux label. Only root can give a file
/// to somebody else.
#[cfg(unix)]
#[test]
fn the_file_keeps_its_owner_and_its_label() {
    let done = |labelled: bool| format!("its owner stayed, with a label: {labelled}");
    as_root(
        "the_file_keeps_its_owner_and_its_label",
        &done(cfg!(target_os = "linux")),
        || {
            let mut labelled = false;
            for (uid, gid, mode) in [(12345, 23456, 0o640), (0, 23456, 0o664), (12345, 0, 0o600)] {
                use std::os::unix::fs::PermissionsExt as _;
                let s = Scratch::with(b"::1 localhost\n");
                std::os::unix::fs::chown(s.hosts(), Some(uid), Some(gid)).unwrap();
                let mode_ = std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(s.hosts(), mode_).unwrap();
                #[cfg(target_os = "linux")]
                if mode == 0o664 {
                    set_list(&s.hosts(), &LISTS[0]);
                }
                labelled = set_label(&s.hosts(), "system_u:object_r:net_conf_t:s0");
                let before = rights(&s.hosts());
                assert!(before.starts_with(&format!("{mode:o} {uid}:{gid} ")));
                assert_eq!(before.ends_with(":net_conf_t:s0"), labelled);
                through_the_rung(&s.hosts(), None, |step| {
                    assert_eq!(rights(&s.hosts()), before, "{step}");
                });
                assert_eq!(listed(&s.0), ["hosts"]);
            }
            done(labelled)
        },
    );
}

/// #5247 — and its access list.
#[cfg(target_os = "linux")]
#[test]
fn the_file_keeps_its_access_list() {
    for list in &LISTS {
        let s = Scratch::with(b"::1 localhost\n");
        if !set_list(&s.hosts(), list) {
            return;
        }
        let before = rights(&s.hosts());
        assert!(!before.contains("[]"), "{before}");
        through_the_rung(&s.hosts(), None, |step| {
            assert_eq!(rights(&s.hosts()), before, "{step}");
        });
        assert_eq!(listed(&s.0), ["hosts"]);
    }
}

/// A file without an access list gets none, also where its folder has one for new
/// files.
#[cfg(target_os = "linux")]
#[test]
fn a_file_without_an_access_list_gets_none() {
    use std::os::unix::fs::PermissionsExt as _;
    let s = Scratch::with(b"::1 localhost\n");
    std::fs::set_permissions(s.hosts(), std::fs::Permissions::from_mode(0o664)).unwrap();
    if !set_list(&s.0, &LISTS[0]) {
        return;
    }
    std::fs::write(s.0.join("new"), b"").unwrap();
    assert!(!list(&s.0.join("new")).is_empty());
    std::fs::remove_file(s.0.join("new")).unwrap();

    let before = rights(&s.hosts());
    assert!(before.contains("[]"), "{before}");
    through_the_rung(&s.hosts(), None, |step| {
        assert_eq!(rights(&s.hosts()), before, "{step}");
    });
    assert_eq!(listed(&s.0), ["hosts"]);
}

/// Where the list cannot be given to a new file, the file is written in place. Here
/// the writer is in a user namespace, and the list names a user who is not in it.
#[cfg(target_os = "linux")]
#[test]
fn a_file_whose_access_list_cannot_be_copied_is_written_in_place() {
    const TEST: &str = "a_file_whose_access_list_cannot_be_copied_is_written_in_place";
    const FILE: &str = "ROOMLER_TEST_5247_FILE";
    if let Some(path) = std::env::var_os(FILE).map(PathBuf::from) {
        let before = rights(&path);
        through_the_rung(&path, Some("os error 22"), |step| {
            assert_eq!(rights(&path), before, "{step}");
        });
        return;
    }
    let done = "a list that names a stranger stayed";
    as_root(TEST, done, || {
        let s = Scratch::with(b"::1 localhost\n");
        if !set_list(&s.hosts(), &LISTS[0]) {
            return "no access list here".into();
        }
        let before = rights(&s.hosts());
        // By its descriptor: in the namespace, the folders above the program are
        // somebody else's.
        let program = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        let out = std::process::Command::new("unshare")
            .args(["--user", "--map-root-user", "/proc/self/fd/0"])
            .args(["--exact", &full_name(TEST), "--nocapture"])
            .env(FILE, s.hosts())
            .stdin(program)
            .output()
            .expect("unshare runs");
        let said = [out.stdout, out.stderr].concat();
        let said = String::from_utf8_lossy(&said);
        assert!(out.status.success() && said.contains("1 passed"), "{said}");
        assert_eq!(rights(&s.hosts()), before);
        assert_eq!(listed(&s.0), ["hosts"]);
        done.into()
    });
}

/// #5247 — on macOS a file with an access list is written in place, and keeps it. So
/// is one without a list where its folder would give a new file one.
#[cfg(target_os = "macos")]
#[test]
fn the_file_keeps_its_access_list() {
    let chmod = |what: &[&str], path: &Path| {
        let mut chmod = std::process::Command::new("/bin/chmod");
        let out = chmod.args(what).arg(path).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    for its_own in [true, false] {
        let s = Scratch::with(b"::1 localhost\n");
        if its_own {
            chmod(&["+a", "daemon allow read"], &s.hosts());
        } else {
            chmod(&["+a", "daemon allow read,write,file_inherit"], &s.0);
        }
        let before = rights(&s.hosts());
        assert_eq!(before.contains("[]"), !its_own, "{before}");
        through_the_rung(&s.hosts(), Some("access list"), |step| {
            assert_eq!(rights(&s.hosts()), before, "{step}");
        });
        assert_eq!(listed(&s.0), ["hosts"]);
    }
}

/// #5247 — on Windows the file keeps its owner, its group and its access rights: a
/// list of its own, and one that takes its folder's entries as well.
#[cfg(windows)]
#[test]
fn the_file_keeps_its_owner_and_its_rights() {
    for kind in ["D:P", "D:AI"] {
        let s = Scratch::with(b"::1 localhost\r\n");
        own_rights(&s.hosts(), kind);
        let before = rights(&s.hosts());
        assert!(before.contains(kind), "{before}");
        through_the_rung(&s.hosts(), None, |step| {
            assert_eq!(rights(&s.hosts()), before, "{step}");
        });
        assert_eq!(listed(&s.0), ["hosts"]);
    }
}

/// #5247 — and its attributes.
#[cfg(windows)]
#[test]
fn a_hidden_file_stays_hidden() {
    let s = Scratch::new();
    on_windows::put_hidden(&s.hosts(), b"::1 localhost\r\n");
    let before = attributes(&s.hosts());
    assert_eq!(before & ATTRIBUTES, ATTRIBUTES);
    through_the_rung(&s.hosts(), None, |step| {
        assert_eq!(attributes(&s.hosts()), before, "{step}");
    });
}

/// Somebody made the file read-only so that it stays as it is: it does, and the
/// error says so.
#[cfg(windows)]
#[test]
fn a_read_only_file_stays_as_it_is() {
    let s = Scratch::with(b"::1 localhost\r\n");
    let set = |read_only: bool| {
        let mut p = std::fs::metadata(s.hosts()).unwrap().permissions();
        p.set_readonly(read_only);
        std::fs::set_permissions(s.hosts(), p).unwrap();
    };
    set(true);
    let before = (rights(&s.hosts()), attributes(&s.hosts()));
    let err = write_block(&s.hosts(), &one()).expect_err("read-only");
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
    assert_eq!(s.get(), b"::1 localhost\r\n");
    assert_eq!((rights(&s.hosts()), attributes(&s.hosts())), before);
    assert_eq!(listed(&s.0), ["hosts"]);
    set(false);
}

/// #5353 — the file's rights, which a new one gets, and its folder's let nobody delete
/// anything there. The rename is refused, the file is written in place and stays the
/// one it was, and no new file is left beside it.
#[cfg(windows)]
#[test]
fn a_refused_rename_leaves_no_temp_file() {
    let s = Scratch::with(b"::1 localhost\r\n");
    let _may_again = NoDeleting::at(&s.0, &s.hosts());
    let before = rights(&s.hosts());
    let by_name = std::fs::remove_file(s.hosts()).expect_err("nothing is deleted here");
    assert_eq!(by_name.kind(), io::ErrorKind::PermissionDenied, "{by_name}");
    through_the_rung(&s.hosts(), Some("os error 5"), |step| {
        assert_eq!(listed(&s.0), ["hosts"], "{step}");
        assert_eq!(rights(&s.hosts()), before, "{step}");
    });
    assert_eq!(s.get(), b"::1 localhost\r\n");
}

/// #5353 — nor is one left where the write stops before its rename.
#[cfg(windows)]
#[test]
fn a_write_that_stops_before_its_rename_leaves_no_temp_file() {
    let s = Scratch::with(b"::1 localhost\r\n2001:db8::5 new\r\n");
    let _may_again = NoDeleting::at(&s.0, &s.hosts());
    let err = file::write(
        &s.hosts(),
        b"::1 localhost\r\n",
        b"::1 localhost\r\nours\r\n",
    )
    .expect_err("it is another content");
    assert!(err.to_string().contains("changed"), "{err}");
    assert_eq!(listed(&s.0), ["hosts"]);
    assert_eq!(s.get(), b"::1 localhost\r\n2001:db8::5 new\r\n");
}

/// #5353 — where the new file has the name by then, and the rename all the same answers
/// an error, it is the hosts file: it stays.
#[cfg(windows)]
#[test]
fn a_new_file_that_has_the_name_is_never_deleted() {
    const NEXT: &[u8] = b"::1 localhost\r\nours\r\n";
    let s = Scratch::with(b"::1 localhost\r\n");
    let _may_again = NoDeleting::at(&s.0, &s.hosts());
    let (folder, hosts) = (s.0.clone(), s.hosts());
    let tmp = hosts.with_extension("roomler-tmp");
    // The hook is its thread's.
    let written = std::thread::spawn(move || {
        let (from, to) = (tmp, hosts.clone());
        roomler_no_wait::test_support::between_the_opens(move || {
            // Filled, so right before our own rename: another one takes effect.
            if std::fs::read(&from).is_ok_and(|filled| filled == NEXT) {
                NoDeleting::but_for(&folder, || std::fs::rename(&from, &to).unwrap());
            }
        });
        file::write(&hosts, b"::1 localhost\r\n", NEXT)
    });
    let err = written.join().unwrap().expect_err("it has other content");
    assert!(err.to_string().contains("changed"), "{err}");
    assert_eq!(listed(&s.0), ["hosts"]);
    assert_eq!(s.get(), NEXT);
}

/// A link at `at` to `target`. `false` where this account may not make one, which
/// on Windows is the rule.
fn link(target: &Path, at: &Path) -> bool {
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(target, at);
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_file(target, at);
    match made {
        Ok(()) => true,
        // ERROR_PRIVILEGE_NOT_HELD
        Err(e) if cfg!(windows) && e.raw_os_error() == Some(1314) => {
            use std::io::Write as _;
            let _ = writeln!(std::io::stderr(), "hosts file: SKIPPED, no link here: {e}");
            false
        }
        Err(e) => panic!("{e}"),
    }
}

/// #5247 — a hosts file that is a link stays one. The file it leads to gets the
/// block, keeps its rights, and nothing is left beside either.
#[test]
fn a_link_stays_a_link() {
    let (s, far) = (Scratch::new(), Scratch::new());
    set_up(&far);
    let original = far.get();
    let before = rights(&far.hosts());
    if !link(&far.hosts(), &s.hosts()) {
        return;
    }
    through_the_rung(&s.hosts(), Some("it is a link"), |step| {
        assert_eq!(
            std::fs::read_link(s.hosts()).unwrap(),
            far.hosts(),
            "{step}"
        );
        assert_eq!(s.get(), far.get(), "{step}");
        assert_eq!(rights(&far.hosts()), before, "{step}");
        assert_eq!(
            (listed(&s.0), listed(&far.0)),
            (vec!["hosts".into()], vec!["hosts".into()])
        );
    });
    assert_eq!(far.get(), original);
}

/// One that leads to a file that is not there makes it.
#[test]
fn a_link_to_no_file_makes_the_file_it_leads_to() {
    let (s, far) = (Scratch::new(), Scratch::new());
    if !link(&far.hosts(), &s.hosts()) {
        return;
    }
    through_the_rung(&s.hosts(), Some("it is a link"), |step| {
        assert_eq!(
            std::fs::read_link(s.hosts()).unwrap(),
            far.hosts(),
            "{step}"
        );
        assert_eq!(s.get(), far.get(), "{step}");
    });
    assert_eq!(far.get(), b"");
}

/// A run that was killed can leave its temp file. The next pass makes a new one:
/// nothing of the old one is in the hosts file, and where a link has that name, what
/// it leads to stays as it is.
#[test]
fn a_temp_file_that_was_left_is_made_anew() {
    for a_link in [false, true] {
        let (s, far) = (Scratch::new(), Scratch::with(b"a file of its own\n"));
        set_up(&s);
        let before = rights(&s.hosts());
        let left = s.0.join("hosts.roomler-tmp");
        if !a_link {
            std::fs::write(&left, [b'x'; 5000]).unwrap();
        } else if !link(&far.hosts(), &left) {
            return;
        }
        through_the_rung(&s.hosts(), None, |step| {
            assert_eq!(rights(&s.hosts()), before, "{step}");
            assert_eq!(listed(&s.0), ["hosts"], "{step}");
        });
        assert_eq!(s.get(), b"::1 localhost\n2001:db8::5 fileserver");
        assert_eq!(far.get(), b"a file of its own\n");
    }
}

/// Where no new file can take its place, the file is written in place: the same
/// file, with its rights, and every byte as it should be, longer or shorter.
#[test]
fn a_file_that_cannot_be_replaced_is_written_in_place() {
    let s = Scratch::new();
    set_up(&s);
    let (original, before) = (s.get(), rights(&s.hosts()));
    // A folder with something in it, where the new file would be made.
    let in_the_way = s.0.join("hosts.roomler-tmp");
    std::fs::create_dir(&in_the_way).unwrap();
    std::fs::write(in_the_way.join("x"), b"").unwrap();
    #[cfg(unix)]
    let number = |p: &Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
    #[cfg(unix)]
    let inode = number(&s.hosts());

    through_the_rung(&s.hosts(), Some("os error"), |step| {
        assert_eq!(rights(&s.hosts()), before, "{step}");
        #[cfg(unix)]
        assert_eq!(number(&s.hosts()), inode, "{step}");
    });
    assert_eq!(s.get(), original);
    assert_eq!(listed(&in_the_way), ["x"]);
}

/// The log says it when a write in place begins, not at each one: seen by nobody, the
/// step from one whole file to the next would be lost for good.
#[test]
fn a_write_in_place_is_said_once_until_a_new_file_works_again() {
    let (lines, _guard) = crate::overlay::said::Lines::start();
    let s = Scratch::with(b"::1 localhost\n");
    let in_the_way = s.0.join("hosts.roomler-tmp");
    let mut l = ladder(&s, true);
    let mut n = 0;
    let mut write = |times: usize| {
        for _ in 0..times {
            n += 1;
            l.tick(&unanswered(1), &names(&[("alpha", [100, 64, 0, n])]), false);
            assert!(l.is_active());
        }
        lines.with("written in place").len()
    };
    assert_eq!(write(2), 0);
    for said in [1, 2] {
        std::fs::create_dir(&in_the_way).unwrap();
        assert_eq!(write(3), said);
        std::fs::remove_dir(&in_the_way).unwrap();
        assert_eq!(write(2), said);
    }
}

/// What somebody else wrote after the read stays, whichever way the write takes. The
/// next tick reads it.
#[test]
fn a_change_since_the_read_is_not_written_over() {
    for (in_the_way, now) in [
        (false, "::1 localhost\n2001:db8::5 new\n"),
        (true, "::1 new\n"),
        (true, ""),
    ] {
        let s = Scratch::with(now.as_bytes());
        if in_the_way {
            std::fs::create_dir(s.0.join("hosts.roomler-tmp")).unwrap();
        }
        let err = file::write(&s.hosts(), b"::1 localhost\n", b"::1 localhost\nours\n")
            .expect_err("it is another content");
        assert!(err.to_string().contains("changed"), "{err}");
        assert_eq!(s.get(), now.as_bytes());
        assert_eq!(listed(&s.0).len(), 1 + usize::from(in_the_way));
    }
}

/// A write in place that fails part of the way leaves the file as it was. The file
/// here is one in memory that may not grow, as on a disk that is full: the first
/// part of a longer content goes in, and the rest does not.
#[cfg(target_os = "linux")]
#[test]
fn a_write_in_place_that_fails_part_of_the_way_leaves_the_file_as_it_was() {
    use std::io::Write as _;
    use std::os::fd::{AsRawFd as _, FromRawFd as _};

    let mut original = with_block(b"::1 localhost\n", &one()).unwrap();
    for n in 0..500 {
        original.extend_from_slice(format!("2001:db8::{n} own-{n}\n").as_bytes());
    }
    // SAFETY: a name that ends in NUL, and known flags; the result is looked at below.
    let fd = unsafe { libc::memfd_create(c"hosts-5247".as_ptr(), libc::MFD_ALLOW_SEALING) };
    assert!(fd >= 0, "{}", io::Error::last_os_error());
    // SAFETY: a descriptor just made, which nothing else owns.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    file.write_all(&original).unwrap();
    // SAFETY: a live descriptor and a known seal.
    let sealed = unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_GROW) };
    assert_eq!(sealed, 0, "{}", io::Error::last_os_error());

    let path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
    assert_eq!(std::fs::read(&path).unwrap(), original);
    write_block(&path, &two()).expect_err("it may not grow");
    let after = std::fs::read(&path).unwrap();
    let same = after.iter().zip(&original).take_while(|(a, b)| a == b);
    assert!(
        after == original,
        "{} bytes, the first {} as they were, of {}",
        after.len(),
        same.count(),
        original.len()
    );

    // A content that is no longer than the old one has its room.
    assert!(write_block(&path, &[]).unwrap());
    assert!(!has(&std::fs::read(&path).unwrap(), "alpha.myorg.example"));
}

/// The rights and attributes of a file on Windows.
#[cfg(windows)]
mod on_windows {
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::path::Path;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{CloseHandle, LUID, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW,
        ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION,
        GetSecurityDescriptorDacl, GetSecurityDescriptorGroup, GetSecurityDescriptorOwner,
        LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, OWNER_SECURITY_INFORMATION, PRIVILEGE_SET,
        PROTECTED_DACL_SECURITY_INFORMATION, PrivilegeCheck, SE_RESTORE_NAME,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
        UNPROTECTED_DACL_SECURITY_INFORMATION,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const PARTS: u32 =
        OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;

    /// Hidden, and of the system.
    pub(super) const ATTRIBUTES: u32 = 0x2 | 0x4;

    pub(super) fn attributes(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().file_attributes()
    }

    pub(super) fn put_hidden(path: &Path, bytes: &[u8]) {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .attributes(ATTRIBUTES)
            .open(path)
            .unwrap();
        std::io::Write::write_all(&mut file, bytes).unwrap();
    }

    fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain([0]).collect()
    }

    /// The account the test runs as.
    fn me() -> String {
        let root = std::env::var("SystemRoot").unwrap();
        let out = std::process::Command::new(format!(r"{root}\System32\whoami.exe"))
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        let sid = said.trim().trim_end_matches('"').rsplit('"').next();
        let sid = sid.unwrap().to_string();
        assert!(sid.starts_with("S-1-"), "{said}");
        sid
    }

    /// Owner, group and rights of `path`, as text.
    pub(super) fn rights(path: &Path) -> String {
        let (name, mut sd, mut text) = (wide(path), null_mut(), null_mut());
        // SAFETY: `name` ends in NUL, `sd` and `text` are out-parameters, and both
        // blocks are given back below with the call their documentation names.
        unsafe {
            let rc = GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                PARTS,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                &mut sd,
            );
            assert_eq!(rc, 0, "{}", std::io::Error::from_raw_os_error(rc as i32));
            let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                SDDL_REVISION_1,
                PARTS,
                &mut text,
                null_mut(),
            );
            assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
            let len = (0..).take_while(|i| *text.add(*i) != 0).count();
            let out = String::from_utf16(std::slice::from_raw_parts(text, len)).unwrap();
            LocalFree(text.cast());
            LocalFree(sd);
            out
        }
    }

    /// Give `path` rights that no new file has: another owner, Users as the group, and
    /// an entry for Guests. `D:P` is a list of its own, `D:AI` one that has the entries
    /// of the folder as well. The other owner is the Administrators or, where a new file
    /// is theirs, this account; an account that is no administrator can give the file to
    /// nobody, and the test then says that the owner is not in it.
    pub(super) fn own_rights(path: &Path, kind: &str) {
        let me = me();
        let list = format!("G:BU{kind}(A;;FA;;;{me})(A;;FR;;;BG)");
        let theirs = rights(path).starts_with("O:BA");
        let other = if theirs { me.as_str() } else { "BA" };
        match set(path, &format!("O:{other}{list}"), kind) {
            0 => {}
            // ERROR_INVALID_OWNER
            1307 => {
                assert_eq!(set(path, &format!("O:{me}{list}"), kind), 0);
                let mut out = std::io::stderr();
                let _ = std::io::Write::write_all(
                    &mut out,
                    b"hosts file: SKIPPED for the owner, this account can give a file to nobody\n",
                );
            }
            rc => panic!("{}", std::io::Error::from_raw_os_error(rc as i32)),
        }
    }

    /// All rights on a folder but the one to delete what it holds.
    const NOT_ITS_FILES: &str = "0x1f01bf";

    /// The file and its folder give this account every right but the one to delete: for
    /// the file `DELETE`, for the folder `FILE_DELETE_CHILD`, which is that right for
    /// all it holds. Dropped, the folder gives it again, and can be taken away.
    pub(super) struct NoDeleting(std::path::PathBuf);

    impl NoDeleting {
        pub(super) fn at(folder: &Path, file: &Path) -> Self {
            restore_off();
            // The file first: it still has from its folder what lets this be set.
            gives(file, "0x1e01ff");
            gives(folder, NOT_ITS_FILES);
            Self(folder.to_path_buf())
        }

        /// `act`, while the folder lets what it holds be renamed and deleted.
        pub(super) fn but_for(folder: &Path, act: impl FnOnce()) {
            gives(folder, "FA");
            act();
            gives(folder, NOT_ITS_FILES);
        }
    }

    impl Drop for NoDeleting {
        fn drop(&mut self) {
            // Not by `gives`: a test that fails already must not panic once more.
            let me = me();
            set(&self.0, &format!("O:{me}G:BUD:P(A;;FA;;;{me})"), "D:P");
        }
    }

    /// The right to restore files off for this process, as the daemon's service has it.
    /// A shell can start an administrator's test with it on, and then a file is deleted
    /// by its name whatever its rights say (#3073). Where it stays on, the test fails
    /// here: nothing it reads after that would be about the file's rights.
    fn restore_off() {
        const WANTED: u32 = TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY;
        // SAFETY: this process's pseudo-handle, a name that ends in NUL, and
        // out-parameters; the token is closed once. Without attributes, the right is off.
        unsafe {
            let (mut token, mut luid) = (null_mut(), LUID::default());
            let opened = OpenProcessToken(GetCurrentProcess(), WANTED, &mut token);
            assert_ne!(opened, 0, "{}", std::io::Error::last_os_error());
            let known = LookupPrivilegeValueW(std::ptr::null(), SE_RESTORE_NAME, &mut luid);
            assert_ne!(known, 0, "{}", std::io::Error::last_os_error());
            let right = [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: 0,
            }];
            let off = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: right,
            };
            let done = AdjustTokenPrivileges(token, 0, &off, 0, null_mut(), null_mut());
            assert_ne!(done, 0, "{}", std::io::Error::last_os_error());
            let mut asked = PRIVILEGE_SET {
                PrivilegeCount: 1,
                Control: 0,
                Privilege: right,
            };
            let mut on = 1;
            let told = PrivilegeCheck(token, &mut asked, &mut on);
            assert_ne!(told, 0, "{}", std::io::Error::last_os_error());
            CloseHandle(token);
            assert_eq!(
                on, 0,
                "this process may still delete against a file's rights"
            );
        }
    }

    /// This account gets `rights` at `path`, and nobody else any.
    fn gives(path: &Path, rights: &str) {
        let me = me();
        let sddl = format!("O:{me}G:BUD:P(A;;{rights};;;{me})");
        assert_eq!(set(path, &sddl, "D:P"), 0, "{}", path.display());
    }

    /// Set the rights in `sddl`. The error, or 0.
    fn set(path: &Path, sddl: &str, kind: &str) -> u32 {
        let (sddl, name, mut sd) = (wide(sddl), wide(path), null_mut());
        // SAFETY: both texts end in NUL; the pointers read from `sd` are into it, and
        // it lives until the last line gives it back.
        unsafe {
            let ok = ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            );
            assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
            let (mut owner, mut group, mut dacl) = (null_mut(), null_mut(), null_mut());
            let (mut there, mut default) = (0, 0);
            assert_ne!(GetSecurityDescriptorOwner(sd, &mut owner, &mut default), 0);
            assert_ne!(GetSecurityDescriptorGroup(sd, &mut group, &mut default), 0);
            assert_ne!(
                GetSecurityDescriptorDacl(sd, &mut there, &mut dacl, &mut default),
                0
            );
            let inherits = if kind == "D:P" {
                PROTECTED_DACL_SECURITY_INFORMATION
            } else {
                UNPROTECTED_DACL_SECURITY_INFORMATION
            };
            let rc = SetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                PARTS | inherits,
                owner,
                group,
                dacl,
                null_mut(),
            );
            LocalFree(sd);
            rc
        }
    }
}
