// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5379: the library step of the two small installers beside this file. It notes in
//! which process it ran, and waits as many seconds as a file says, or works for that long
//! where `at work` stands behind them. `build.ps1` builds it with plain `rustc`: it is no
//! part of the workspace.
#![crate_type = "cdylib"]

use std::{
    fs,
    io::Write,
    thread::sleep,
    time::{Duration, Instant},
};

fn ran(who: &str) {
    let noted = format!("C:\\ProgramData\\roomler-test-{who}.on");
    let file = fs::OpenOptions::new().create(true).append(true).open(noted);
    if let Ok(mut file) = file {
        let _ = writeln!(file, "{}", std::process::id());
    }
}

fn waits(who: &str) {
    let what = fs::read_to_string(format!("C:\\ProgramData\\roomler-test-{who}.txt"));
    let what = what.unwrap_or_default();
    let secs = what.split_whitespace().next();
    let secs = Duration::from_secs(secs.and_then(|secs| secs.parse().ok()).unwrap_or(0));
    if !what.trim_end().ends_with("at work") {
        return sleep(secs);
    }
    let (began, file) = (Instant::now(), format!("C:\\ProgramData\\roomler-test-{who}.tmp"));
    while began.elapsed() < secs {
        let _ = fs::write(&file, [7; 32 << 10]);
        let _ = fs::read(&file);
        sleep(Duration::from_millis(50));
    }
    let _ = fs::remove_file(file);
}

#[no_mangle]
pub extern "system" fn OurWait(_install: u32) -> u32 {
    ran("ours");
    waits("ours");
    0
}

#[no_mangle]
pub extern "system" fn ItsWait(_install: u32) -> u32 {
    ran("other");
    waits("other");
    0
}

#[no_mangle]
pub extern "system" fn ItsLook(_install: u32) -> u32 {
    0
}
