// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Telemetry sink for the rc.44 SystemContext automation slice.
//!
//! When the WiX `EnableSystemContext` / `DisableSystemContext` /
//! `RollbackSystemContext` deferred CAs shell out to the agent's
//! `enable-system-context` / `disable-system-context` composite
//! subcommands, the CA runs as LocalSystem with no console, and any
//! stderr disappears into msiexec's verbose log (`%TEMP%\MSI*.LOG`).
//! Operators rarely think to grep that. So the composite subcommand
//! also writes a single-entry JSON file at a known location; the
//! installer wizard reads it after an MSI failure to surface an
//! actionable error to the operator.
//!
//! ## Path
//!
//! `%PROGRAMDATA%\roomler\last-system-context-attempt.json` —
//! `%PROGRAMDATA%` is admin-write / world-read by default, so the
//! LocalSystem-running CA can write it AND the operator's non-
//! elevated wizard process can read it.
//!
//! FR-145 P3a — written by handle: `%PROGRAMDATA%\roomler` is held at the
//! end of a walk from `%PROGRAMDATA%` that never goes through a link and
//! refuses a folder owned by an account other than an administrator
//! ([`record_in`]); the record is made below that handle with SYSTEM and
//! Administrators alone and read for Users, then renamed onto its name.
//! `ROOMLERD_MACHINE_TREE_HELD=0` writes it by path ([`record_at`]).
//!
//! ## Schema
//!
//! Single entry, overwritten on every invocation (no ring buffer —
//! the wizard only needs to know what the MOST RECENT attempt did).
//! Atomic write via write-tmp-then-rename, so a partial write
//! never leaves corrupt JSON visible to a concurrent reader.
//!
//! ```json
//! {
//!   "version": 1,
//!   "ts": "2026-05-19T10:23:45Z",
//!   "command": "enable-system-context",
//!   "stage": "ok",
//!   "exit_code": 0,
//!   "stderr": "",
//!   "hint": ""
//! }
//! ```

use roomler_node_core::machine_tree::{HeldPath, Seal, Why, held::Refusal, held_switch_on};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The `command` of a record `enable-system-context` wrote.
pub const ENABLE_COMMAND: &str = "enable-system-context";
/// The `command` of a record `disable-system-context` wrote.
pub const DISABLE_COMMAND: &str = "disable-system-context";

/// #1727 — was SystemContext ON after the last recorded switch? What
/// `keep-system-context` (the perMachine MSI with no
/// `ENABLE_SYSTEM_CONTEXT` on its command line) restores.
///
/// The record is the evidence because nothing else survives every install:
/// an upgrade from a release before #5110 deletes the service (its removal
/// runs that product's `service uninstall`) and creates it again, taking
/// `ROOMLERD_ENABLE_SYSTEM_SWAP` with it, while this file is only ever
/// written by an enable or a disable — every MSI since rc.44 runs one.
///
/// ON only for an enable that got past writing the variable: `ok`, or a
/// restart that failed after the write. A disable, a write that failed,
/// any other command or no record at all is OFF — what an install with
/// no property did before #1727.
pub fn last_switched_on(last: Option<&Attempt>) -> bool {
    matches!(
        last,
        Some(a) if a.command == ENABLE_COMMAND
            && matches!(a.stage, Stage::Ok | Stage::ServiceRestart)
    )
}

/// #5098 — did `last` turn SystemContext OFF? A disable that got past removing
/// the variable: `ok`, or a restart that failed after it. Not the opposite of
/// [`last_switched_on`], which takes a switch that failed for OFF: this asks what
/// that one run did.
pub fn last_switched_off(last: &Attempt) -> bool {
    last.command == DISABLE_COMMAND && matches!(last.stage, Stage::Ok | Stage::ServiceRestart)
}

/// Where the attempt was when it terminated. `Ok` only on full
/// success; the other variants name which sub-step the composite
/// subcommand was inside.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Both env-var write AND service restart (when requested)
    /// completed successfully.
    Ok,
    /// `set_service_env_var` / `unset_service_env_var` failed.
    EnvVarWrite,
    /// `restart_service` failed (env-var write had succeeded).
    ServiceRestart,
    /// Catch-all for failures before stage classification (e.g. the
    /// SCM service doesn't exist on this host).
    Unknown,
}

/// Single attempt record. `version=1` is the current schema; bumps
/// require updating the wizard reader to keep parsing the prior
/// schema (forward-compat by treating unknown fields as ignored).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attempt {
    /// Schema version. Always 1 for v1.
    pub version: u32,
    /// RFC 3339 / ISO 8601 UTC timestamp.
    pub ts: String,
    /// Which composite subcommand ran (`enable-system-context` /
    /// `disable-system-context`).
    pub command: String,
    /// Where the attempt ended.
    pub stage: Stage,
    /// `0` on success; non-zero numeric error code when the CLI exited
    /// with one (kept loose — we don't try to map Win32 GetLastError
    /// codes onto a typed enum).
    pub exit_code: i32,
    /// Diagnostic stderr the failing helper produced. Empty on success.
    pub stderr: String,
    /// Operator-actionable hint composed by the composite subcommand
    /// (e.g. "Close services.msc and run `roomlerd restart-service`
    /// again."). Empty on success.
    pub hint: String,
}

impl Attempt {
    /// Build a success attempt with the current time stamp.
    pub fn ok(command: &str) -> Self {
        Self {
            version: 1,
            ts: now_iso8601(),
            command: command.to_string(),
            stage: Stage::Ok,
            exit_code: 0,
            stderr: String::new(),
            hint: String::new(),
        }
    }

    /// Build a failure attempt with the current time stamp.
    pub fn failure(command: &str, stage: Stage, stderr: &str, hint: &str) -> Self {
        Self {
            version: 1,
            ts: now_iso8601(),
            command: command.to_string(),
            stage,
            // Non-zero numeric placeholder — the actual process exit
            // code is whatever bash sees when the CLI returns. We
            // record 1 here as a "yes there was a failure" sentinel;
            // the stage field carries the actionable shape.
            exit_code: 1,
            stderr: stderr.to_string(),
            hint: hint.to_string(),
        }
    }
}

/// Location where attempts are persisted: `C:\ProgramData\roomler\`, the
/// machine's folder as the system names it
/// ([`crate::appdirs::machine_program_data`]); the parent directory is made
/// on first write, sealed ([`record_in`]).
pub fn path() -> PathBuf {
    crate::appdirs::machine_program_data()
        .join("roomler")
        .join(RECORD_FILE)
}

/// The record's file name, in `%PROGRAMDATA%\roomler`.
const RECORD_FILE: &str = "last-system-context-attempt.json";

/// How long the record is tried for while another program has it open: as long as
/// `keep-system-context` asks for one that is in use. The post-install watcher gives
/// the whole command 30 s more than its service's stop and start may take.
const RECORD_HAS: Duration = Duration::from_secs(5);

/// Between two tries.
const TRY_AGAIN: Duration = Duration::from_millis(100);

/// Persist the attempt ([`record_in`]). The switch has been made by now, or has failed,
/// so a record that is not written does not change what the command answers. It is said,
/// with its reason: the next install that names no mode goes by the record
/// ([`switch_to_keep`]), and so by the switch before this one.
pub fn record(attempt: &Attempt) {
    let program_data = crate::appdirs::machine_program_data();
    record_or_say(&program_data, attempt, RECORD_HAS);
}

fn record_or_say(program_data: &Path, attempt: &Attempt, limit: Duration) {
    if let Err(e) = record_within(program_data, attempt, limit) {
        tracing::warn!(
            command = %attempt.command,
            stage = ?attempt.stage,
            error = %e,
            "the record of this SystemContext switch was not written: the next install that \
             names no mode goes by the switch recorded before it"
        );
    }
}

/// FR-145 P3a — [`record`] under `program_data`, the machine's
/// `%PROGRAMDATA%` (or a test's stand-in): the record written below its
/// `roomler` folder, held by its own handle at the end of a walk from
/// `program_data` (`machine_tree::HeldPath::machine_owned`). Never through a
/// link; a folder that is not there is made sealed for Users to read; one
/// owned by an account other than an administrator is refused, with nothing
/// written. The record is made with Administrators as its owner, SYSTEM and
/// Administrators alone may change it and Users read it, flushed, and renamed
/// onto its name relative to the folder's handle. With
/// `ROOMLERD_MACHINE_TREE_HELD=0`, by path ([`record_at`]), with one WARN.
///
/// ⚠️ Tried again for [`RECORD_HAS`] while another program has the record open
/// ([`in_use`]). The service that a switch has just restarted is one: its host opens the
/// record at each of its checks (`machine_tree::repair`), the first one milliseconds
/// after it runs.
pub fn record_in(program_data: &Path, attempt: &Attempt) -> std::io::Result<()> {
    record_within(program_data, attempt, RECORD_HAS)
}

fn record_within(program_data: &Path, attempt: &Attempt, limit: Duration) -> std::io::Result<()> {
    let folder = program_data.join("roomler");
    if !held_switch_on("attempt record") {
        return record_at(&folder.join(RECORD_FILE), attempt);
    }
    let json = serde_json::to_vec_pretty(attempt)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let write = || {
        HeldPath::machine_owned(program_data, &folder, Seal::Readable)?.write_file(
            RECORD_FILE,
            &json,
            Seal::Readable,
        )
    };
    let began = Instant::now();
    loop {
        match write() {
            Err(refusal) if in_use(&refusal) && began.elapsed() < limit => {
                std::thread::sleep(TRY_AGAIN);
            }
            done => return Ok(done?),
        }
    }
}

/// Whether another program has the record open. Windows denies access to a rename onto a
/// file that anybody has open, at once and however they share it. A writer that could make
/// its new file in this folder is hardly ever denied the record's name for another reason,
/// and one that is waits [`RECORD_HAS`] for nothing, no more.
fn in_use(refusal: &Refusal) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    match &refusal.why {
        Why::Held => true,
        Why::Io(e) => {
            e.raw_os_error() == Some(ERROR_ACCESS_DENIED) && refusal.at.ends_with(RECORD_FILE)
        }
        _ => false,
    }
}

/// Explicit-path variant of [`record`] used by unit tests so they
/// don't have to mutate `PROGRAMDATA` (which races across parallel
/// test threads).
///
/// #3609 — the temp file is one this writer made: a file left under its name
/// is removed first and `create_new` refuses one that appears, because a write
/// into it would keep that file's owner and DACL and the rename would make it
/// the record. Before it takes the name it is given Administrators as its
/// owner and SYSTEM and Administrators as its DACL, with read for Users
/// (`machine_tree::seal_new_record`: Setup reads it as the person who started
/// it, after a failed install), through its handle; a caller that may not (not
/// SYSTEM, not elevated) leaves the DACL its folder hands down, and the next
/// repair does the rest.
pub fn record_at(target: &std::path::Path, attempt: &Attempt) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = target.with_extension("json.tmp");
    let json = serde_json::to_vec_pretty(attempt)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut file = roomler_node_core::machine_tree::create_fresh(&tmp)?;
    let written = file.write_all(&json).and_then(|()| file.sync_all());
    if written.is_ok() {
        let _ = roomler_node_core::machine_tree::seal_new_record(&file);
    }
    drop(file);
    if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, target)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Read the last attempt back. Returns `Ok(None)` when no file exists
/// yet (first run). The wizard calls this after observing an MSI
/// failure on a SystemContext install to surface the actionable
/// stage to the operator.
pub fn read_last() -> std::io::Result<Option<Attempt>> {
    read_last_at(&path())
}

/// #3609 — what `keep-system-context` decides by: the record under this
/// computer's `%ProgramData%\roomler`, repaired first and read only while it
/// is private (`machine_tree::read_record`). A record that is not reads as an
/// error, which the command takes as off, as it does an unreadable one
/// ([`switch_to_keep`]).
pub fn read_last_private() -> std::io::Result<Option<Attempt>> {
    use roomler_node_core::machine_tree::{MachineTree, Switches};
    read_last_private_in(&MachineTree::here(), Switches::from_env())
}

/// [`read_last_private`] over `tree`, with the switches given.
pub fn read_last_private_in(
    tree: &roomler_node_core::machine_tree::MachineTree,
    switches: roomler_node_core::machine_tree::Switches,
) -> std::io::Result<Option<Attempt>> {
    match roomler_node_core::machine_tree::read_record(tree, switches) {
        Ok(Some(bytes)) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        Ok(None) => Ok(None),
        Err(why) => Err(std::io::Error::other(why)),
    }
}

/// What `keep-system-context` does by the record that [`read_last_private`]
/// read: SystemContext on, or off. `None`: nothing, for another program has the
/// record open, and what it says is not known. It is there, so a switch was
/// made; read as off, one that was on would stay off from then on.
pub fn switch_to_keep(last: &std::io::Result<Option<Attempt>>) -> Option<bool> {
    match last {
        Ok(last) => Some(last_switched_on(last.as_ref())),
        Err(e) if roomler_node_core::no_wait::is_held(e) => None,
        Err(_) => Some(false),
    }
}

/// Explicit-path variant of [`read_last`] used by unit tests.
pub fn read_last_at(target: &std::path::Path) -> std::io::Result<Option<Attempt>> {
    match std::fs::read(target) {
        Ok(bytes) => match serde_json::from_slice::<Attempt>(&bytes) {
            Ok(a) => Ok(Some(a)),
            Err(e) => Err(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn now_iso8601() -> String {
    use chrono::Utc;
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #5098 — only a disable that removed the variable turned it off.
    #[test]
    fn only_a_disable_past_its_write_switched_it_off() {
        let ended = |command, stage| Attempt {
            stage,
            ..Attempt::ok(command)
        };
        for (command, stage, off) in [
            (DISABLE_COMMAND, Stage::Ok, true),
            (DISABLE_COMMAND, Stage::ServiceRestart, true),
            (DISABLE_COMMAND, Stage::EnvVarWrite, false),
            (DISABLE_COMMAND, Stage::Unknown, false),
            (ENABLE_COMMAND, Stage::Ok, false),
            (ENABLE_COMMAND, Stage::EnvVarWrite, false),
        ] {
            assert_eq!(
                last_switched_off(&ended(command, stage)),
                off,
                "{command} {stage:?}"
            );
        }
    }

    #[test]
    fn ok_attempt_has_zero_exit_code_and_empty_stderr() {
        let a = Attempt::ok("enable-system-context");
        assert_eq!(a.stage, Stage::Ok);
        assert_eq!(a.exit_code, 0);
        assert!(a.stderr.is_empty());
        assert!(a.hint.is_empty());
        assert_eq!(a.command, "enable-system-context");
        assert_eq!(a.version, 1);
    }

    #[test]
    fn failure_attempt_carries_stage_and_hint() {
        let a = Attempt::failure(
            "enable-system-context",
            Stage::ServiceRestart,
            "timeout: service state StartPending, expected Running",
            "Close services.msc and run `roomlerd restart-service` again.",
        );
        assert_eq!(a.stage, Stage::ServiceRestart);
        assert_eq!(a.exit_code, 1);
        assert!(a.stderr.contains("timeout"));
        assert!(a.hint.contains("services.msc"));
    }

    #[test]
    fn stage_round_trips_through_json() {
        for s in [
            Stage::Ok,
            Stage::EnvVarWrite,
            Stage::ServiceRestart,
            Stage::Unknown,
        ] {
            let j = serde_json::to_string(&s).unwrap();
            let back: Stage = serde_json::from_str(&j).unwrap();
            assert_eq!(back, s);
        }
    }

    #[test]
    fn stage_json_uses_snake_case() {
        assert_eq!(serde_json::to_string(&Stage::Ok).unwrap(), "\"ok\"");
        assert_eq!(
            serde_json::to_string(&Stage::EnvVarWrite).unwrap(),
            "\"env_var_write\""
        );
        assert_eq!(
            serde_json::to_string(&Stage::ServiceRestart).unwrap(),
            "\"service_restart\""
        );
    }

    #[test]
    fn record_then_read_round_trips_via_explicit_path() {
        // Use the explicit-path API so we don't mutate PROGRAMDATA
        // (which would race with parallel test threads).
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("last-system-context-attempt.json");
        let original = Attempt::failure(
            "disable-system-context",
            Stage::EnvVarWrite,
            "RegSetValueExW failed: error 5 (ERROR_ACCESS_DENIED)",
            "Run from an elevated shell.",
        );
        record_at(&target, &original).unwrap();
        let read_back = read_last_at(&target).unwrap().expect("file should exist");
        assert_eq!(read_back.command, original.command);
        assert_eq!(read_back.stage, original.stage);
        assert_eq!(read_back.stderr, original.stderr);
        assert_eq!(read_back.hint, original.hint);
    }

    #[test]
    fn read_last_returns_none_when_file_absent() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("does-not-exist.json");
        let result = read_last_at(&target).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn record_atomic_rename_overwrites_prior_attempt() {
        // The composite subcommand records on every invocation — a
        // successful invocation must overwrite a prior failure record
        // so the wizard's read_last() sees the most-recent state.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("last.json");
        let first = Attempt::failure(
            "enable-system-context",
            Stage::EnvVarWrite,
            "first attempt failed",
            "retry",
        );
        record_at(&target, &first).unwrap();
        let second = Attempt::ok("enable-system-context");
        record_at(&target, &second).unwrap();
        let read_back = read_last_at(&target).unwrap().unwrap();
        assert_eq!(read_back.stage, Stage::Ok);
        assert!(read_back.stderr.is_empty());
    }

    #[test]
    fn path_lives_under_programdata_roomler() {
        let p = path();
        let s = p.to_string_lossy().to_lowercase();
        assert!(s.contains("roomler"));
        assert!(s.ends_with("last-system-context-attempt.json"));
    }

    /// #3702 — the machine's folders, as a step on the service account names
    /// them, come from the system: the same test in a child process whose
    /// variables name other folders, as another account's environment would,
    /// reads the same answer.
    #[test]
    fn the_machine_folders_a_step_names_come_from_the_system() {
        const ANSWER: &str = "ROOMLER_TEST_MACHINE_ROOTS=";
        const CHILD: &str = "ROOMLER_TEST_MACHINE_ROOTS_CHILD";
        let roots = vec![
            crate::appdirs::machine_global_dir(),
            path(),
            crate::updater::install_dir_with_name(
                crate::updater::WindowsInstallFlavour::PerMachine,
                crate::updater::INSTALL_FOLDER_NAME,
            )
            .unwrap_or_default(),
        ];
        #[cfg(feature = "system-context")]
        let roots = {
            let mut roots = roots;
            roots.push(crate::system_context::peer_presence::marker_path());
            roots
        };
        let answer = format!("{ANSWER}{roots:?}");
        if std::env::var_os(CHILD).is_some() {
            println!("{answer}");
            return;
        }
        assert!(!answer.contains("poison"), "{answer}");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "win_service::system_context_attempt::tests::the_machine_folders_a_step_names_come_from_the_system",
                "--nocapture",
            ])
            .env(CHILD, "1");
        for name in [
            "ProgramData",
            "ALLUSERSPROFILE",
            "ProgramFiles",
            "ProgramW6432",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
        ] {
            child.env(name, r"C:\poison");
        }
        let out = child.output().unwrap();
        let printed = String::from_utf8_lossy(&out.stdout);
        assert!(printed.contains(&answer), "{printed}");
    }

    fn rec(command: &str, stage: Stage) -> Attempt {
        match stage {
            Stage::Ok => Attempt::ok(command),
            s => Attempt::failure(command, s, "e", "h"),
        }
    }

    /// #1727 — the whole table `keep-system-context` decides by. ON only
    /// for an enable that wrote the variable; everything else is what an
    /// install with no property did before: off.
    #[test]
    fn only_an_enable_that_wrote_the_switch_keeps_system_context_on() {
        let cells = [
            (Some(rec(ENABLE_COMMAND, Stage::Ok)), true),
            // The restart failed AFTER the variable was written: it is on.
            (Some(rec(ENABLE_COMMAND, Stage::ServiceRestart)), true),
            (Some(rec(ENABLE_COMMAND, Stage::EnvVarWrite)), false),
            (Some(rec(ENABLE_COMMAND, Stage::Unknown)), false),
            (Some(rec(DISABLE_COMMAND, Stage::Ok)), false),
            (Some(rec(DISABLE_COMMAND, Stage::EnvVarWrite)), false),
            (Some(rec("set-service-env-var", Stage::Ok)), false),
            (None, false),
        ];
        for (last, want) in cells {
            assert_eq!(
                last_switched_on(last.as_ref()),
                want,
                "{:?}",
                last.as_ref().map(|a| (&a.command, a.stage))
            );
        }
    }

    /// The record as a field host actually has it (CORPLAP-2 after
    /// `enable-system-context`, 2026-09-27), read back through the same
    /// path the subcommand uses. A reader that ever stopped parsing the
    /// shipped shape would turn every SystemContext host OFF on its next
    /// hand-run install — the bug this exists to prevent.
    #[test]
    fn the_shipped_record_shape_reads_as_on() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("last-system-context-attempt.json");
        std::fs::write(
            &target,
            br#"{ "version": 1, "ts": "2026-09-27T08:14:58Z", "command": "enable-system-context", "stage": "ok", "exit_code": 0, "stderr": "", "hint": "" }"#,
        )
        .unwrap();
        let last = read_last_at(&target).unwrap();
        assert!(last_switched_on(last.as_ref()));
        std::fs::write(
            &target,
            br#"{ "version": 1, "ts": "2026-09-26T23:46:52Z", "command": "disable-system-context", "stage": "ok", "exit_code": 0, "stderr": "", "hint": "" }"#,
        )
        .unwrap();
        let last = read_last_at(&target).unwrap();
        assert!(!last_switched_on(last.as_ref()));
    }

    /// #3609 — the record is written only into a file the writer made. A file
    /// left under the temporary name would keep its own owner and DACL
    /// through a write into it, and the rename would make it the record. A
    /// hard link to the file left there is the witness: it still reads what
    /// it held.
    #[test]
    fn the_record_is_never_written_into_a_file_it_did_not_make() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("last-system-context-attempt.json");
        let tmp = target.with_extension("json.tmp");
        std::fs::write(&tmp, b"made before the record").unwrap();
        let witness = dir.path().join("witness");
        std::fs::hard_link(&tmp, &witness).unwrap();
        record_at(&target, &Attempt::ok(ENABLE_COMMAND)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&witness).unwrap(),
            "made before the record",
            "the record was written into a file it did not make"
        );
        let last = read_last_at(&target).unwrap();
        assert!(last_switched_on(last.as_ref()));
    }

    /// The record is Administrators', SYSTEM and Administrators may change it,
    /// and Users may read it: Setup reads it as the person who started it, to
    /// say which stage of a failed background-service install failed.
    #[test]
    fn a_written_record_stays_readable_for_users() {
        use roomler_node_core::machine_tree::test_support::*;
        if !elevated_or_skip("the record's writer") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("last-system-context-attempt.json");
        record_at(&target, &Attempt::ok(ENABLE_COMMAND)).unwrap();
        let got = sddl(&target);
        assert_eq!(owner(&got), "BA", "{got}");
        assert!(protected(&got), "{got}");
        let mut aces = aces(&got);
        aces.sort();
        assert_eq!(
            aces,
            ["A;;0x1200a9;;;BU", "A;;FA;;;BA", "A;;FA;;;SY"],
            "{got}"
        );
    }

    fn an_enable() -> Vec<u8> {
        serde_json::to_vec(&Attempt::ok(ENABLE_COMMAND)).unwrap()
    }

    /// #3609 — `keep-system-context` takes the record only when SYSTEM and
    /// Administrators alone may change it. The field's usual drift (the record
    /// inherits an account's entry, SYSTEM owns it) is repaired first and the
    /// record still reads as on; a record an account that is not an
    /// administrator owns is left alone and reads as no record, which is off.
    #[test]
    fn keep_system_context_reads_the_record_only_when_it_is_private() {
        use roomler_node_core::machine_tree::Switches;
        use roomler_node_core::machine_tree::test_support::*;
        if !elevated_or_skip("the attempt record") {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let tree = waiting_tree(root.path());
        std::fs::write(tree.record(), an_enable()).unwrap();
        assert!(icacls(&tree.record(), &["/setowner", "*S-1-5-18"]));
        assert!(icacls(&tree.record(), &["/grant", "*S-1-5-32-546:(F)"]));
        let repair_off = Switches {
            repair: false,
            ..Switches::ON
        };
        let refused = read_last_private_in(&tree, repair_off);
        assert!(refused.is_err(), "not private: {refused:?}");
        let last = read_last_private_in(&tree, Switches::ON).expect("repaired, then read");
        assert!(last_switched_on(last.as_ref()), "SystemContext stays on");
        assert_eq!(
            owner(&sddl(&tree.record())),
            "SY",
            "SYSTEM keeps its record"
        );

        let other = local_guest().unwrap_or_else(|| USERS.to_string());
        assert!(icacls(&tree.record(), &["/setowner", &format!("*{other}")]));
        let before = sddl(&tree.record());
        let last = read_last_private_in(&tree, Switches::ON);
        assert!(last.is_err(), "another account's record: {last:?}");
        assert_eq!(sddl(&tree.record()), before, "and it is left alone");
    }

    /// `keep-system-context` follows the record, takes one it may not trust or
    /// cannot read as off, and changes nothing by one that is in use.
    #[test]
    fn keep_system_context_changes_nothing_by_a_record_in_use() {
        use roomler_node_core::no_wait::Held;
        let on = serde_json::from_slice::<Attempt>(&an_enable()).expect("an enable");
        assert_eq!(switch_to_keep(&Ok(Some(on))), Some(true));
        assert_eq!(switch_to_keep(&Ok(None)), Some(false));
        let not_private = std::io::Error::other("not private");
        assert_eq!(switch_to_keep(&Err(not_private)), Some(false));
        let in_use = roomler_node_core::machine_tree::NotRead::of("it", &Held.into());
        let in_use = Err(std::io::Error::other(in_use));
        assert_eq!(switch_to_keep(&in_use), None);
    }

    /// The same record through the read itself, open in another program.
    #[test]
    fn a_record_in_use_reads_as_in_use() {
        use roomler_node_core::machine_tree::Switches;
        use roomler_node_core::machine_tree::test_support::*;
        use roomler_node_core::no_wait::test_support::{Holder, Kind, within};
        if !elevated_or_skip("the attempt record in use") {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let tree = waiting_tree(root.path());
        std::fs::write(tree.record(), an_enable()).unwrap();
        assert!(icacls(&tree.record(), &["/setowner", "*S-1-5-18"]));
        assert!(read_last_private_in(&tree, Switches::ON).is_ok());
        let check_off = Switches {
            check: false,
            ..Switches::ON
        };
        for switches in [Switches::ON, check_off] {
            let holder = Holder::of(&tree.record(), Kind::Rwh);
            let asked = tree.clone();
            let last = within(std::time::Duration::from_secs(20), move || {
                read_last_private_in(&asked, switches)
            });
            drop(holder);
            let last = last.expect("it waits");
            assert!(last.is_err(), "{last:?}");
            assert_eq!(switch_to_keep(&last), None, "{last:?}");
        }
    }

    /// The names in `dir`, sorted; none when it is not there.
    fn entries_of(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    /// The record as the service's host opens it at each of its checks, sharing it with
    /// everybody (`machine_tree::repair`).
    fn open_as_the_host_does(record: &Path) -> std::fs::File {
        use roomler_node_core::no_wait::{Deadline, open_itself};
        /// `READ_CONTROL`, `WRITE_DAC` and `WRITE_OWNER`.
        const ITS_SECURITY: u32 = 0xE_0000;
        open_itself(record, ITS_SECURITY, Deadline::for_a_start()).expect("the record opens")
    }

    /// A switch is recorded also where somebody looks at the record as it is written.
    #[test]
    fn a_record_that_is_open_meanwhile_is_written_all_the_same() {
        use roomler_node_core::machine_tree::test_support::*;
        if !elevated_or_skip("the record, open meanwhile") {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let tree = waiting_tree(root.path());
        let pd = tree.program_data();
        record_in(pd, &Attempt::ok(DISABLE_COMMAND)).expect("nobody has it open");
        let theirs = open_as_the_host_does(&tree.record());
        let lets_go = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            drop(theirs);
        });
        let written = record_in(pd, &Attempt::ok(ENABLE_COMMAND));
        let last = read_last_at(&tree.record()).unwrap();
        lets_go.join().unwrap();
        written.expect("written once it is let go of");
        assert!(last_switched_on(last.as_ref()), "{last:?}");
    }

    /// One that nobody lets go of stays as it was, and the log says so, with the reason.
    /// Anything else in the way is said at once.
    #[test]
    fn a_record_that_is_not_written_is_said() {
        use roomler_node_core::machine_tree::test_support::*;
        if !elevated_or_skip("the record that is not written") {
            return;
        }
        let said = |pd: &Path, limit| {
            let log = roomler_log_capture::Captured::default();
            let subscriber = roomler_log_capture::fmt(log.clone()).finish();
            roomler_log_capture::with_default(subscriber, || {
                record_or_say(pd, &Attempt::ok(ENABLE_COMMAND), limit);
            });
            log.text()
        };
        let root = tempfile::tempdir().unwrap();
        let tree = waiting_tree(root.path());
        let pd = tree.program_data();
        record_in(pd, &Attempt::ok(DISABLE_COMMAND)).expect("nobody has it open");
        let theirs = open_as_the_host_does(&tree.record());
        let text = said(pd, Duration::from_millis(300));
        drop(theirs);
        for part in ["WARN", "was not written", ENABLE_COMMAND, RECORD_FILE] {
            assert!(text.contains(part), "{part}: {text}");
        }
        let last = read_last_at(&tree.record()).unwrap().expect("it stays");
        assert_eq!(last.command, DISABLE_COMMAND);
        assert_eq!(entries_of(tree.parent()), [RECORD_FILE, "roomler"]);

        // A file where the folder goes: no wait makes that better.
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("roomler"), b"a file").unwrap();
        let began = Instant::now();
        let text = said(&elsewhere, Duration::from_secs(60));
        let took = began.elapsed();
        assert!(text.contains("was not written"), "{text}");
        assert!(took < Duration::from_secs(30), "tried for {took:?}");
    }

    /// FR-145 P3a — the record is written below the `roomler` folder its
    /// writer holds: with a junction where that folder goes, nothing is
    /// written where it leads, and the write is refused. Control: in the
    /// folder itself the record is written, Administrators its owner, SYSTEM
    /// and Administrators alone may change it, and Users read it.
    #[test]
    fn the_record_is_written_below_the_folder_it_holds() {
        use roomler_node_core::machine_tree::test_support::*;
        if !elevated_or_skip("the record beside a junction") {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let pd = program_data(root.path());
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let folder = pd.join("roomler");
        junction(&folder, &elsewhere);
        let written = record_in(&pd, &Attempt::ok(ENABLE_COMMAND));
        assert!(
            entries_of(&elsewhere).is_empty(),
            "nothing is written where the junction leads: {:?} ({written:?})",
            entries_of(&elsewhere)
        );
        assert!(written.is_err(), "the write is refused");

        std::fs::remove_dir(&folder).unwrap();
        std::fs::create_dir(&folder).unwrap();
        assert!(icacls(&folder, &["/setowner", "*S-1-5-32-544"]));
        record_in(&pd, &Attempt::ok(ENABLE_COMMAND)).expect("written");
        let target = folder.join(RECORD_FILE);
        assert!(last_switched_on(read_last_at(&target).unwrap().as_ref()));
        let got = sddl(&target);
        let mut entries = aces(&got);
        entries.sort();
        assert!(
            owner(&got) == "BA"
                && protected(&got)
                && entries == ["A;;0x1200a9;;;BU", "A;;FA;;;BA", "A;;FA;;;SY"],
            "{got}"
        );
    }

    /// FR-145 P3a — a `roomler` folder that an account that is not an
    /// administrator owns is left as found: no record is written in it, and
    /// its owner and DACL stay as they were.
    #[test]
    fn the_record_leaves_a_folder_another_account_owns_as_found() {
        use roomler_node_core::machine_tree::test_support::*;
        if !elevated_or_skip("the record in a folder another account owns") {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let pd = program_data(root.path());
        let folder = pd.join("roomler");
        std::fs::create_dir(&folder).unwrap();
        let other = local_guest().unwrap_or_else(|| USERS.to_string());
        assert!(icacls(&folder, &["/setowner", &format!("*{other}")]));
        let found = sddl(&folder);
        let written = record_in(&pd, &Attempt::ok(ENABLE_COMMAND));
        assert!(written.is_err(), "refused: {written:?}");
        assert!(entries_of(&folder).is_empty(), "{:?}", entries_of(&folder));
        assert_eq!(sddl(&folder), found, "as found");
    }
}
