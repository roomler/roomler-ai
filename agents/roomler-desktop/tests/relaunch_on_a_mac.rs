// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! #5339 — the app itself on a real Mac: what macOS holds of it when it was
//! opened for a question, once the person has opened its window, and when they
//! started it themselves.
//!
//! The app as built runs here from a bundle marked as the package marks its
//! own, opened by LaunchServices as the root daemon and the Finder open it.
//! What macOS holds is read from outside with `lsappinfo`: at a log-out the
//! login window opens an app again only where
//! `LSPersistenceSuppressRelaunchAtLogin` is not true for it. The count behind
//! that flag cannot be read, only whether it is 0. A log-out cannot be tested
//! here, so that the app stays away after one is a field cell.
//!
//! It opens a window and takes the app's one-instance socket, so it runs only
//! under `ROOMLER_DESKTOP_TEST_RELAUNCH=1`: on a Mac where the installed app
//! runs, these launches would reach that one.
#![cfg(target_os = "macos")]

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

const OPT_IN: &str = "ROOMLER_DESKTOP_TEST_RELAUNCH";
const HELD_BACK: &str = "LSPersistenceSuppressRelaunchAtLogin";

fn output(program: &str, args: &[&str]) -> String {
    let out = Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("{program}: {e}"));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// What macOS holds of the process `pid` under `key`; `None` where it holds
/// nothing, or knows no such process.
fn held(pid: u32, key: &str) -> Option<String> {
    let asn = output("/usr/bin/lsappinfo", &["find", &format!("pid={pid}")]);
    let asn = asn.trim();
    if asn.is_empty() {
        return None;
    }
    let start = format!("\"{key}\"=");
    output("/usr/bin/lsappinfo", &["info", "-long", asn])
        .lines()
        .find_map(|l| l.trim().strip_prefix(&start))
        .map(|v| v.trim().trim_matches('"').to_string())
}

/// The app in a bundle of its own, in a folder of its own. Whatever still runs
/// from it ends with the test, a failed one too.
struct App {
    _dir: tempfile::TempDir,
    bundle: PathBuf,
    program: PathBuf,
}

impl App {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("a folder");
        let root = dir.path().canonicalize().expect("its real path");
        let bundle = root.join("RoomlerRelaunchTest.app");
        let folder = bundle.join("Contents/MacOS");
        std::fs::create_dir_all(&folder).expect("the bundle's folders");
        let program = folder.join("roomler-desktop");
        std::fs::copy(env!("CARGO_BIN_EXE_roomler-desktop"), &program).expect("the program");
        std::fs::write(
            bundle.join("Contents/Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>roomler-desktop</string>
<key>CFBundleIdentifier</key><string>ai.roomler.relaunch-test</string>
<key>CFBundleName</key><string>RoomlerRelaunchTest</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSUIElement</key><true/>
</dict></plist>
"#,
        )
        .expect("the Info.plist");
        let signed = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&bundle)
            .status()
            .expect("codesign");
        assert!(signed.success(), "codesign: {signed}");
        Self {
            _dir: dir,
            bundle,
            program,
        }
    }

    /// Opened by LaunchServices: `-g --args --for-prompt` as the root daemon
    /// opens it for a question (`companion::open_the_app`), with nothing as the
    /// Finder does. An app that runs already hears a reopen, the Dock's click.
    fn open(&self, options: &[&str], args: &[&str]) {
        let mut cmd = Command::new("/usr/bin/open");
        cmd.args(options).arg("-a").arg(&self.bundle);
        if !args.is_empty() {
            cmd.arg("--args").args(args);
        }
        let opened = cmd.status().expect("open");
        assert!(opened.success(), "open {options:?} {args:?}: {opened}");
    }

    /// The program started beside the running app: it hands its arguments over
    /// and ends.
    fn launch_again(&self, args: &[&str]) {
        let mut second = Command::new(&self.program)
            .args(args)
            .spawn()
            .expect("a second launch");
        let id = second.id();
        until(&format!("the second launch {args:?} ends"), || {
            second.try_wait().expect("its end").is_some()
        });
        assert_ne!(Some(id), self.pid(), "the second launch took over");
    }

    fn pid(&self) -> Option<u32> {
        let path = self.program.to_str().expect("a plain path");
        output("/usr/bin/pgrep", &["-f", path])
            .lines()
            .next()
            .and_then(|l| l.trim().parse().ok())
    }

    fn started(&self) -> u32 {
        until("the app is up", || {
            self.pid()
                .is_some_and(|p| held(p, "ApplicationType").as_deref() == Some("Foreground"))
        });
        self.pid().expect("the app that was up")
    }

    fn end(&self) {
        let path = self.program.to_str().expect("a plain path");
        let _ = Command::new("/usr/bin/pkill").args(["-f", path]).status();
        until("the app is gone", || self.pid().is_none());
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(path) = self.program.to_str() {
            let _ = Command::new("/usr/bin/pkill")
                .args(["-9", "-f", path])
                .status();
        }
    }
}

/// A minute at most: a runner's first start of a debug build is slow.
fn until(what: &str, mut is_so: impl FnMut() -> bool) {
    let start = Instant::now();
    while !is_so() {
        assert!(start.elapsed() < Duration::from_secs(60), "never: {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// `pid` runs and macOS holds `wanted` of it, for four seconds on end.
fn stays(when: &str, pid: u32, wanted: Option<&str>) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(4) {
        assert_eq!(
            held(pid, "ApplicationType").as_deref(),
            Some("Foreground"),
            "{when}: the app is not there any more"
        );
        let holds = held(pid, HELD_BACK);
        assert_eq!(holds.as_deref(), wanted, "{when}: what macOS holds");
        std::thread::sleep(Duration::from_millis(250));
    }
    eprintln!("mac-relaunch: {when}: {HELD_BACK}={wanted:?}");
}

#[test]
fn an_app_opened_for_a_question_is_held_back_until_the_person_opens_its_window() {
    if std::env::var_os(OPT_IN).is_none() {
        eprintln!("{OPT_IN} unset: skipping what macOS holds of the app");
        return;
    }
    let app = App::new();

    // The root daemon's opening for a question. That it is up and "Foreground"
    // is the other half of what the docs say: in the Dock, whatever the
    // bundle's LSUIElement says.
    app.open(&["-g"], &["--for-prompt"]);
    let pid = app.started();
    until("macOS is told not to open the app again", || {
        held(pid, HELD_BACK).as_deref() == Some("true")
    });
    stays("opened for a question", pid, Some("true"));

    // The daemon's next start for a question, handed to the app that runs.
    app.launch_again(&["--for-prompt"]);
    stays("a second question", pid, Some("true"));

    // The person opens it: the Finder, Spotlight, the Dock.
    app.open(&[], &[]);
    until("macOS decides again", || {
        held(pid, HELD_BACK).as_deref() == Some("false")
    });

    // Again, and a question after that. A word said twice would show: a second
    // `disable` as true, a second `enable` as an app that ended.
    app.open(&[], &[]);
    app.launch_again(&[]);
    app.launch_again(&["--for-prompt"]);
    stays("opened by the person", pid, Some("false"));

    // Ended and started again by the person: a new process, which has said
    // nothing.
    app.end();
    app.open(&[], &[]);
    let again = app.started();
    assert_ne!(again, pid);
    stays("started by the person", again, None);

    // Ended, and opened for a question again.
    app.end();
    app.open(&["-g"], &["--for-prompt"]);
    let third = app.started();
    until("macOS is told again", || {
        held(third, HELD_BACK).as_deref() == Some("true")
    });

    // This time the person starts the program a second time, as a shell does.
    // That reaches the app on another thread than a reopen, and AppKit is told
    // on the main one all the same.
    app.launch_again(&[]);
    until("macOS decides again after a second start", || {
        held(third, HELD_BACK).as_deref() == Some("false")
    });
    stays("a second start by the person", third, Some("false"));
    eprintln!("mac-relaunch: every step held");
}
