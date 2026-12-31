// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3473 — the service starts its worker with no console. A terminal over
//! `roomler ssh` brings a console of its own (ConPTY) and a command gets one with
//! no window, so both work in such a process as they did in one with a console.

use std::os::windows::process::CommandExt;

/// Set in the copy of this test binary that has no console.
const CHILD: &str = "ROOMLERD_TEST_NO_CONSOLE";

/// The cells that a process with no console runs again, each with a real shell.
const CELLS: &[&str] = &[
    "pty::windows::tests::a_session_streams_output_and_reports_its_exit_status",
    "pty::windows::tests::a_live_console_can_be_resized",
    "exec::tests::runs_a_command_and_captures_stdout",
    "exec::tests::reports_a_nonzero_exit_code",
    "exec::tests::a_fed_stdin_reaches_the_command_in_order",
    "exec::tests::streamed_run_delivers_stdout_and_a_zero_exit",
    "exec::tests::streamed_stdin_reaches_the_command",
    #[cfg(feature = "ssh-server")]
    "ssh::tests::an_interactive_session_gets_a_real_console",
];

/// Not a test by itself: the copy with no console says that it has none. The
/// daemon ends when its wait for Ctrl-C does, and there that wait goes on.
#[test]
fn this_process_has_no_console() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let console = std::fs::OpenOptions::new().write(true).open("CONOUT$");
    assert!(console.is_err(), "this process has a console");
    println!("no console here");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let ctrl_c = async {
        let a_while = std::time::Duration::from_millis(300);
        tokio::time::timeout(a_while, tokio::signal::ctrl_c()).await
    };
    let ended = rt.block_on(ctrl_c);
    assert!(
        ended.is_err(),
        "the wait for Ctrl-C ended by itself: {ended:?}"
    );
}

/// A terminal session and commands, in a copy of this test binary that is started
/// as the service starts its worker (`DETACHED_PROCESS`).
#[test]
fn a_terminal_and_a_command_work_with_no_console() {
    use windows_sys::Win32::System::Threading::DETACHED_PROCESS;
    let module = module_path!().split_once("::").unwrap().1;
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .arg(format!("{module}::this_process_has_no_console"))
        .args(CELLS)
        .args(["--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .creation_flags(DETACHED_PROCESS)
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{said}");
    assert!(said.contains("no console here"), "the premise: {said}");
    let passed = format!("{} passed; 0 failed", CELLS.len() + 1);
    assert!(said.contains(&passed), "{passed}: {said}");
}
