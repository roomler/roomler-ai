// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3473 — a task that starts the service again after Windows gave up on it.
//!
//! On a busy computer the service's process may not report in within the time
//! Windows gives it, 30 s as a rule. Windows then ends it with error 1053 and
//! writes event 7000, and its recovery actions do not count that as a failure:
//! the service stays stopped until somebody starts it, or until the next boot.
//! So a task of Task Scheduler waits for that event and runs `sc start` a minute
//! later. A start that ends the same way brings the next event, and so the next
//! try, until the computer is quiet enough.
//!
//! The task hears this one fault alone: the event's number, our service's name and
//! error 1053. A stop by hand, a service that is switched off and a missing program
//! start nothing. (A trigger of the service itself would have been less to install.
//! It was read on a hosted runner: it hears the service's name alone, and it undid a
//! stop that was not answered in time.)
//!
//! `service install --as-service` makes the task and `service uninstall
//! --as-service` removes it, so the per-Machine package does both with the steps it
//! has. A task that somebody switched off stays off.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use roomler_node_core::no_wait::{self, Deadline};

use super::{NEW_SERVICE_NAME, SERVICE_DISPLAY_NAME};
use crate::service::user_task::console_text;
use crate::service::windows::xml_escape;

/// The task's name, in the top folder of the library. `Roomler` and the names that
/// begin with `Roomler-` and `Roomler start` are the per-user install's.
pub const TASK_NAME: &str = "Roomler service retry";

/// How long after the event the start is tried: the pause between two tries.
const PAUSE: &str = "PT1M";

/// How long one `schtasks` may need. An installer's step waits for it, and the
/// service starts after that step.
const SCHTASKS_ENDS: Duration = Duration::from_secs(20);

/// Who may see and change the task: SYSTEM and Administrators, who also own it.
/// Windows applies this when it makes a task, never to one that is there (#4128).
const DESCRIPTOR: &str = "O:BAG:SYD:(A;;FA;;;SY)(A;;FA;;;BA)";

/// Which events of the System log the task hears: our service could not be started
/// (7000), because it did not report in in time (1053). The event names the service
/// by its display name.
fn events() -> String {
    format!(
        "<QueryList><Query Id='0' Path='System'><Select Path='System'>\
         *[System[Provider[@Name='Service Control Manager'] and EventID=7000] and \
         EventData[Data[@Name='param1']='{SERVICE_DISPLAY_NAME}' and \
         Data[@Name='param2']='%%1053']]</Select></Query></QueryList>"
    )
}

/// The task's definition. `sc` is Windows' own `sc.exe`, by its full path.
///
/// - `Queue`: with `IgnoreNew` an event that comes while the last `sc.exe` has not
///   left yet would be dropped, and nothing would try again.
/// - Both battery settings are off, or a laptop on battery stays offline.
/// - There is no limit of tries: one costs a failed start in about three minutes, and
///   a limit would end it where the computer stays busy for long.
fn definition(sc: &Path, on: bool) -> String {
    let name = xml_escape(TASK_NAME);
    let descriptor = xml_escape(DESCRIPTOR);
    let events = xml_escape(&events());
    let sc = xml_escape(&sc.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Author>roomlerd</Author>
    <Description>Starts the {NEW_SERVICE_NAME} service again when Windows gave up on starting it because the computer was too busy (event 7000, error 1053). To end that, disable this task: updates leave it disabled.</Description>
    <URI>\{name}</URI>
    <SecurityDescriptor>{descriptor}</SecurityDescriptor>
  </RegistrationInfo>
  <Triggers>
    <EventTrigger>
      <Enabled>true</Enabled>
      <Subscription>{events}</Subscription>
      <Delay>{PAUSE}</Delay>
    </EventTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>S-1-5-18</UserId>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>Queue</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <Enabled>{on}</Enabled>
    <ExecutionTimeLimit>PT1H</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{sc}</Command>
      <Arguments>start {NEW_SERVICE_NAME}</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    )
}

/// What stands under the task's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    Nothing,
    /// A task that SYSTEM or Administrators own. `on`: nobody switched it off.
    Ours {
        on: bool,
    },
    /// A task that another account made.
    Anothers,
}

/// Is the task of `xml` on? Off is the task, or its only trigger.
fn is_on(xml: &str) -> bool {
    !xml.contains("<Enabled>false</Enabled>")
}

/// The task library, as far as this task needs it.
trait Tasks {
    fn find(&self) -> Result<Found>;
    /// Register `xml`, over a task that is there.
    fn make(&mut self, xml: &str) -> Result<()>;
    fn delete(&mut self) -> Result<()>;
}

/// Make the task, or write it again. Answers whether it is on.
///
/// The old one is read first, so that one that is off stays off. One that cannot be
/// read is left as it is. Another account's is deleted first: written over, it would
/// keep that account's rights to it.
///
/// Then the task is looked at again, after a write that failed too: a `schtasks` that
/// was ended may have written it. One that is the system's stays, on or off as it is
/// by then. Any other is deleted, and so is one that cannot be read, unless the first
/// look found the system's. The answer is then an error that says what stood there and
/// whether it is gone; the next update tries again.
fn make_in(tasks: &mut impl Tasks, sc: &Path) -> Result<bool> {
    let before = tasks.find().context("reading the task that is there")?;
    let on = match before {
        Found::Nothing => true,
        Found::Ours { on } => on,
        Found::Anothers => {
            tasks
                .delete()
                .context("deleting another account's task of this name")?;
            true
        }
    };
    let written = tasks.make(&definition(sc, on));
    let stands = match tasks.find() {
        Ok(Found::Ours { on }) => return written.map(|()| on),
        Ok(Found::Nothing) => {
            return written.and_then(|()| bail!("no task stands there after it was written"));
        }
        Ok(Found::Anothers) => "another account's task".to_string(),
        // Only SYSTEM and Administrators can change the system's, so another program
        // has its file open. Deleted, one that is off would be on after the next update.
        Err(e) if matches!(before, Found::Ours { .. }) => {
            tracing::warn!(
                task = TASK_NAME,
                error = %format!("{e:#}"),
                "the task could not be read again after it was written, and stays: \
                 it was the system's before"
            );
            return written.map(|()| on);
        }
        Err(e) => format!("a task that cannot be read ({e:#})"),
    };
    let said = match tasks.delete() {
        Ok(()) => format!("{stands} stood there after the write, and is deleted"),
        Err(e) => format!("{stands} stands there after the write, and could not be deleted: {e:#}"),
    };
    match written {
        Ok(()) => bail!(said),
        Err(e) => Err(e.context(said)),
    }
}

/// Delete the task. Answers whether there was one.
fn remove_in(tasks: &mut impl Tasks) -> Result<bool> {
    // One that cannot be read is there.
    if matches!(tasks.find(), Ok(Found::Nothing)) {
        return Ok(false);
    }
    tasks.delete()?;
    Ok(true)
}

/// The task for the service whose program is `exe`; see [`make_in`].
pub fn make(exe: &Path) -> Result<bool> {
    make_in(&mut Live::beside(exe), &no_wait::windows_tool("sc.exe"))
}

/// Delete the task; see [`remove_in`].
pub fn remove(exe: &Path) -> Result<bool> {
    remove_in(&mut Live::beside(exe))
}

/// The computer's task library: `schtasks.exe`, and the task's own file under
/// `System32\Tasks`, which says the same in every language of Windows.
struct Live {
    file: PathBuf,
    /// Where a definition is written for `schtasks` to read: beside the service's
    /// program, never in a folder for temporary files. SYSTEM registers what the
    /// file says, and who can write here could replace the service's program too.
    xml: PathBuf,
}

impl Live {
    fn beside(exe: &Path) -> Self {
        Self {
            file: crate::appdirs::system32_tool(&format!(r"Tasks\{TASK_NAME}")),
            xml: exe.with_file_name(format!("service-retry-{}.xml", std::process::id())),
        }
    }
}

impl Tasks for Live {
    fn find(&self) -> Result<Found> {
        let until = Deadline::after(crate::post_install::HELD_WAIT);
        let xml = match no_wait::read(&self.file, until) {
            Ok(bytes) => console_text(&bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Found::Nothing),
            Err(e) => return Err(e).context("the task's file"),
        };
        let ours =
            crate::win_token::owned_by_the_system(&self.file).map_err(|e| anyhow::anyhow!(e))?;
        Ok(if ours {
            Found::Ours { on: is_on(&xml) }
        } else {
            Found::Anothers
        })
    }

    fn make(&mut self, xml: &str) -> Result<()> {
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(xml.encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(&self.xml, bytes)
            .with_context(|| format!("writing {}", self.xml.display()))?;
        let file = self.xml.to_string_lossy();
        let ran = schtasks(&["/Create", "/TN", TASK_NAME, "/XML", file.as_ref(), "/F"]);
        if let Err(e) = std::fs::remove_file(&self.xml) {
            tracing::warn!(file = %self.xml.display(), error = %e, "the task's definition is left behind");
        }
        ran.context("schtasks /Create")
    }

    fn delete(&mut self) -> Result<()> {
        schtasks(&["/Delete", "/TN", TASK_NAME, "/F"]).context("schtasks /Delete")?;
        ensure!(
            matches!(self.find(), Ok(Found::Nothing)),
            "the task is still there"
        );
        Ok(())
    }
}

/// Run `schtasks` without a window, [`SCHTASKS_ENDS`] at most: one that has not
/// ended by then is ended, so that it does nothing later, when nobody looks.
fn schtasks(args: &[&str]) -> Result<()> {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new(no_wait::windows_tool("schtasks.exe"));
    command.args(args).creation_flags(CREATE_NO_WINDOW);
    let out = ended_within(&mut command, SCHTASKS_ENDS)?;
    if !out.status.success() {
        bail!("{}: {}", out.status, console_text(&out.stderr).trim());
    }
    Ok(())
}

/// What `command` said, if it ends within `limit`; else it is ended. For a program
/// that says little: nobody reads before its end.
fn ended_within(command: &mut Command, limit: Duration) -> Result<Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = no_wait::spawn_kept(command, Deadline::for_a_start())?;
    let began = Instant::now();
    while child.try_wait()?.is_none() {
        if began.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            bail!("no answer within {} s, so it was ended", limit.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(child.wait_with_output()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sc() -> PathBuf {
        PathBuf::from(r"C:\Windows\System32\sc.exe")
    }

    /// The text of `xml`'s one element `name`.
    fn element<'a>(xml: &'a str, name: &str) -> &'a str {
        let (open, close) = (format!("<{name}>"), format!("</{name}>"));
        assert_eq!(xml.matches(&open).count(), 1, "{name} in {xml}");
        xml.split_once(&open)
            .unwrap()
            .1
            .split_once(&close)
            .unwrap()
            .0
    }

    /// A task library of one name that says what was asked of it.
    struct StandIn {
        found: Result<Found, &'static str>,
        /// What stands there after the write, where it is not the task as written.
        after: Option<Result<Found, &'static str>>,
        makes: bool,
        deletes: bool,
        did: Vec<String>,
    }

    impl StandIn {
        fn with(found: Result<Found, &'static str>) -> Self {
            Self {
                found,
                after: None,
                makes: true,
                deletes: true,
                did: Vec::new(),
            }
        }
    }

    impl Tasks for StandIn {
        fn find(&self) -> Result<Found> {
            self.found.map_err(|e| anyhow::anyhow!(e))
        }
        fn make(&mut self, xml: &str) -> Result<()> {
            let on = element(xml.split_once("<Settings>").unwrap().1, "Enabled").to_string();
            self.did.push(format!("make {on}"));
            let as_written = Found::Ours { on: on == "true" };
            self.found = self.after.unwrap_or(Ok(as_written));
            ensure!(self.makes, "ended");
            Ok(())
        }
        fn delete(&mut self) -> Result<()> {
            self.did.push("delete".into());
            ensure!(self.deletes, "refused");
            Ok(())
        }
    }

    /// The event names a service by its display name. The filter takes the one that
    /// is registered, and nothing but the one fault.
    #[test]
    fn the_task_hears_the_one_event_of_the_registered_service() {
        let registered = super::super::service_info(Path::new(r"C:\x\roomlerd.exe"));
        let shown = registered.display_name.to_string_lossy().into_owned();
        assert!(!shown.contains('\''), "it stands in quotes: {shown}");
        let events = events();
        for wanted in [
            "Provider[@Name='Service Control Manager']".to_string(),
            "EventID=7000".to_string(),
            format!("Data[@Name='param1']='{shown}'"),
            "Data[@Name='param2']='%%1053'".to_string(),
        ] {
            assert!(events.contains(&wanted), "{wanted} in {events}");
        }
        assert_eq!(events.matches(" and ").count(), 3, "all four: {events}");
        assert!(!events.contains(" or "), "{events}");
        // The subscription is a document inside the document.
        let xml = definition(&sc(), true);
        assert_eq!(element(&xml, "Subscription"), xml_escape(&events));
        assert!(!element(&xml, "Subscription").contains('<'));
    }

    #[test]
    fn the_task_runs_only_windows_own_start_of_the_service() {
        let xml = definition(&sc(), true);
        assert_eq!(element(&xml, "Command"), r"C:\Windows\System32\sc.exe");
        let registered = super::super::service_info(Path::new(r"C:\x\roomlerd.exe"));
        assert_eq!(
            element(&xml, "Arguments"),
            format!("start {}", registered.name.to_string_lossy())
        );
        assert_eq!(element(&xml, "UserId"), "S-1-5-18");
        assert_eq!(element(&xml, "URI"), format!(r"\{TASK_NAME}"));
        let odd = definition(Path::new(r"D:\R&D\sc.exe"), true);
        assert_eq!(element(&odd, "Command"), r"D:\R&amp;D\sc.exe");
    }

    /// Each of these was Task Scheduler's own choice otherwise, and each would leave a
    /// computer offline.
    #[test]
    fn the_task_tries_on_battery_and_after_a_try_that_has_not_ended() {
        let xml = definition(&sc(), true);
        assert_eq!(element(&xml, "MultipleInstancesPolicy"), "Queue");
        assert_eq!(element(&xml, "DisallowStartIfOnBatteries"), "false");
        assert_eq!(element(&xml, "StopIfGoingOnBatteries"), "false");
        assert_eq!(element(&xml, "ExecutionTimeLimit"), "PT1H");
        assert_eq!(element(&xml, "Delay"), "PT1M");
    }

    /// An install makes the task and an update writes it again. One that somebody
    /// switched off stays off. One that cannot be read stays as it is.
    #[test]
    fn a_task_that_is_off_stays_off() {
        for (found, answer, did) in [
            (Ok(Found::Nothing), Some(true), vec!["make true"]),
            (Ok(Found::Ours { on: true }), Some(true), vec!["make true"]),
            (
                Ok(Found::Ours { on: false }),
                Some(false),
                vec!["make false"],
            ),
            (Err("held"), None, vec![]),
        ] {
            let mut tasks = StandIn::with(found);
            assert_eq!(make_in(&mut tasks, &sc()).ok(), answer, "{found:?}");
            assert_eq!(tasks.did, did, "{found:?}");
        }
    }

    /// What Windows writes back is read as it was meant.
    #[test]
    fn off_is_the_task_or_its_trigger() {
        let (on, off) = (definition(&sc(), true), definition(&sc(), false));
        assert!(is_on(&on));
        assert!(!is_on(&off));
        let trigger_off = on.replacen("<Enabled>true</Enabled>", "<Enabled>false</Enabled>", 1);
        assert_ne!(trigger_off, off);
        assert!(!is_on(&trigger_off));
    }

    /// Written over, another account's task would keep that account's rights to it.
    #[test]
    fn another_accounts_task_is_deleted_before_ours_is_made() {
        let mut tasks = StandIn::with(Ok(Found::Anothers));
        assert!(make_in(&mut tasks, &sc()).unwrap());
        assert_eq!(tasks.did, ["delete", "make true"]);
        let mut tasks = StandIn::with(Ok(Found::Anothers));
        tasks.deletes = false;
        assert!(make_in(&mut tasks, &sc()).is_err());
        assert_eq!(tasks.did, ["delete"], "nothing is written over it");
    }

    /// What [`make_in`] answers and does where `after` stands there once the task is
    /// written, over `found`.
    fn written_over(
        found: Found,
        after: Result<Found, &'static str>,
    ) -> (Result<bool, String>, Vec<String>) {
        let mut tasks = StandIn::with(Ok(found));
        tasks.after = Some(after);
        let answer = make_in(&mut tasks, &sc()).map_err(|e| format!("{e:#}"));
        (answer, tasks.did)
    }

    /// The system's task stays, and the answer is what stands there, not what was
    /// written: an administrator can have switched it meanwhile.
    #[test]
    fn the_systems_task_stays_as_it_is_after_the_write() {
        for (found, after, did) in [
            (true, true, "make true"),
            (true, false, "make true"),
            (false, false, "make false"),
            (false, true, "make false"),
        ] {
            let answer = written_over(Found::Ours { on: found }, Ok(Found::Ours { on: after }));
            assert_eq!(
                answer,
                (Ok(after), vec![did.to_string()]),
                "{found} {after}"
            );
        }
    }

    #[test]
    fn another_accounts_task_after_the_write_is_deleted_and_said() {
        for (found, did) in [
            (Found::Nothing, vec!["make true", "delete"]),
            (Found::Ours { on: false }, vec!["make false", "delete"]),
            (Found::Anothers, vec!["delete", "make true", "delete"]),
        ] {
            let (answer, done) = written_over(found, Ok(Found::Anothers));
            let said = answer.unwrap_err();
            assert!(said.contains("another account's task stood"), "{said}");
            assert!(said.contains("is deleted"), "{said}");
            assert_eq!(done, did, "{found:?}");
        }
    }

    #[test]
    fn a_task_that_cannot_be_read_after_the_write_is_deleted_and_said() {
        for (found, did) in [
            (Found::Nothing, vec!["make true", "delete"]),
            (Found::Anothers, vec!["delete", "make true", "delete"]),
        ] {
            let (answer, done) = written_over(found, Err("held"));
            let said = answer.unwrap_err();
            assert!(said.contains("cannot be read (held)"), "{said}");
            assert!(said.contains("is deleted"), "{said}");
            assert_eq!(done, did, "{found:?}");
        }
    }

    /// It was the system's before, so its file is held and it is nobody else's. Off
    /// stays off.
    #[test]
    fn the_systems_task_that_cannot_be_read_after_the_write_stays() {
        for on in [true, false] {
            let log = roomler_log_capture::Captured::default();
            let subscriber = roomler_log_capture::fmt(log.clone()).finish();
            let answer = roomler_log_capture::with_default(subscriber, || {
                written_over(Found::Ours { on }, Err("held"))
            });
            assert_eq!(answer, (Ok(on), vec![format!("make {on}")]));
            let said = log.text();
            assert!(said.contains("could not be read again"), "{said}");
            assert!(said.contains("held"), "{said}");
        }
    }

    #[test]
    fn no_task_after_the_write_is_said() {
        let (answer, done) = written_over(Found::Nothing, Ok(Found::Nothing));
        let said = answer.unwrap_err();
        assert!(said.contains("no task stands there"), "{said}");
        assert_eq!(done, ["make true"], "there is nothing to delete");
    }

    /// The log says that the task is still there, and why.
    #[test]
    fn a_task_that_is_not_deleted_after_the_write_is_said_to_stand() {
        for after in [Ok(Found::Anothers), Err("held")] {
            let mut tasks = StandIn::with(Ok(Found::Nothing));
            (tasks.after, tasks.deletes) = (Some(after), false);
            let said = format!("{:#}", make_in(&mut tasks, &sc()).unwrap_err());
            assert!(said.contains("could not be deleted: refused"), "{said}");
            assert_eq!(tasks.did, ["make true", "delete"], "{after:?}");
        }
    }

    /// A `schtasks` that was ended may have written the task all the same.
    #[test]
    fn the_task_is_looked_at_after_a_write_that_failed_too() {
        for (after, did) in [
            (Ok(Found::Nothing), vec!["make true"]),
            (Ok(Found::Ours { on: true }), vec!["make true"]),
            (Ok(Found::Anothers), vec!["make true", "delete"]),
            (Err("held"), vec!["make true", "delete"]),
        ] {
            let mut tasks = StandIn::with(Ok(Found::Nothing));
            (tasks.after, tasks.makes) = (Some(after), false);
            let said = format!("{:#}", make_in(&mut tasks, &sc()).unwrap_err());
            assert!(said.ends_with("ended"), "why the write failed: {said}");
            assert_eq!(tasks.did, did, "{after:?}");
        }
    }

    /// Another program may have the task's file open for a moment.
    #[test]
    fn a_task_that_is_held_for_a_second_is_read() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("task");
        std::fs::write(&file, definition(&sc(), true)).unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&file)
            .unwrap();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            drop(held);
        });
        let xml = dir.path().join("xml");
        let found = Live { file, xml }.find();
        holder.join().unwrap();
        assert!(!matches!(found, Ok(Found::Nothing) | Err(_)), "{found:?}");
    }

    #[test]
    fn an_uninstall_deletes_the_task_if_there_may_be_one() {
        for (found, answer, did) in [
            (Ok(Found::Nothing), false, vec![]),
            (Ok(Found::Ours { on: true }), true, vec!["delete"]),
            (Ok(Found::Ours { on: false }), true, vec!["delete"]),
            (Ok(Found::Anothers), true, vec!["delete"]),
            (Err("held"), true, vec!["delete"]),
        ] {
            let mut tasks = StandIn::with(found);
            assert_eq!(remove_in(&mut tasks).unwrap(), answer, "{found:?}");
            assert_eq!(tasks.did, did, "{found:?}");
        }
    }

    /// The package makes and removes the task with the two steps it has. Without one of
    /// them a computer has no such task, or keeps one for a service that is gone.
    #[test]
    fn the_package_runs_the_two_steps_that_make_and_remove_the_task() {
        let wxs = include_str!("../../wix-perMachine/main.wxs");
        for (id, command) in [
            ("RegisterService", "service install --as-service"),
            ("UnregisterService", "service uninstall --as-service"),
        ] {
            let action = wxs
                .split("<CustomAction")
                .find(|a| a.contains(&format!("Id='{id}'")))
                .unwrap_or_else(|| panic!("{id}"));
            assert!(action.contains(&format!("ExeCommand='{command}'")), "{id}");
            assert!(wxs.contains(&format!("<Custom Action='{id}'")), "{id}");
        }
    }

    /// An installer's step does not wait for a `schtasks` that does not end.
    #[test]
    fn a_program_that_does_not_end_is_ended() {
        let mut never = Command::new(no_wait::windows_tool("ping.exe"));
        never.args(["-n", "60", "127.0.0.1"]);
        let began = Instant::now();
        let said = ended_within(&mut never, Duration::from_millis(300)).unwrap_err();
        assert!(said.to_string().contains("no answer"), "{said}");
        assert!(began.elapsed() < Duration::from_secs(30));
        let mut ends = Command::new(no_wait::windows_tool("ping.exe"));
        ends.args(["-n", "1", "127.0.0.1"]);
        let out = ended_within(&mut ends, Duration::from_secs(60)).unwrap();
        assert!(out.status.success());
        assert!(!out.stdout.is_empty(), "what it said is kept");
    }

    /// A file of this account is not the system's.
    #[test]
    fn a_persons_file_is_not_the_systems() {
        let sc = no_wait::windows_tool("sc.exe");
        // TrustedInstaller owns Windows' own programs: neither SYSTEM nor Administrators.
        assert_eq!(crate::win_token::owned_by_the_system(&sc), Ok(false));
        let tasks = no_wait::windows_tool("Tasks");
        assert_eq!(crate::win_token::owned_by_the_system(&tasks), Ok(true));
        let none = std::env::temp_dir().join("no-such-file-3473");
        assert!(crate::win_token::owned_by_the_system(&none).is_err());
    }
}
