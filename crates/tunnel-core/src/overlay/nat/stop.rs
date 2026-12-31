// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5050 — a stop undoes what a Windows router turned on, before anything can
//! cut it short.
//!
//! The router's guard was the only revert a stop ran, and it ran last: as the
//! runtime drops the overlay's task, behind the MagicDNS revert, within the 3 s
//! the daemon gives its runtime. On a laptop in two orgs the DNS reverts alone
//! took 3.5 s. The exit's purge came next, behind its own DNS purge, and the
//! service host ended the worker at its 8 s with the WinNAT instance and the
//! forwarding still on.
//!
//! So the stop undoes them itself, first and beside everything else
//! ([`super::note_stopping`]):
//!
//! - **One child process does it all** ([`undo_script`]), where the guard's
//!   revert takes one a step. It needs nothing of the daemon's, so it ends its
//!   work even when the worker is terminated.
//! - **The setup and the stop never cross** ([`StopGate`]). A step on its way is
//!   waited for, and what it turned on is undone; a later one is refused.
//! - **The ledger is cleared only once the child has read the host back**, and a
//!   read that fails says nothing. What may be left stays recorded, and the next
//!   start's purge undoes it.
//! - **The child clears it itself** ([`Record`]), because it outlives a worker
//!   that its host ends. It can be at work into the next start, too, and gives
//!   way to that: it stops where it finds a record of another run, or finds that
//!   its own run's is gone.

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard};
use std::time::Duration;

/// Orders the routers' steps on the host against the stop's revert.
pub(super) struct StopGate {
    stopping: AtomicBool,
    /// Read by each step for as long as it runs; written once, by the stop.
    steps: RwLock<()>,
    revert: Mutex<Revert>,
    /// Says that `revert` has [`Revert::Ended`].
    ended: Condvar,
}

/// How far the stop's revert is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Revert {
    /// No stop has begun one.
    None,
    Running,
    /// Still running, and the exit has waited for it as long as it does: a
    /// requested restart purges twice, and must not wait twice.
    Overdue,
    Ended {
        undone: bool,
    },
}

impl StopGate {
    pub(super) const fn new() -> Self {
        Self {
            stopping: AtomicBool::new(false),
            steps: RwLock::new(()),
            revert: Mutex::new(Revert::None),
            ended: Condvar::new(),
        }
    }

    fn revert(&self) -> MutexGuard<'_, Revert> {
        self.revert.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// #5310 — whether a stop has begun. One of our PowerShells that undoes something
    /// ends then, and the revert begins behind it.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// A test's stop is over: the gate is as it was at the start.
    #[cfg(all(test, windows))]
    pub(super) fn reset(&self) {
        *self.revert() = Revert::None;
        self.stopping.store(false, Ordering::SeqCst);
    }

    /// Hold this for as long as a step changes the host and records what it
    /// changed. `None` once a stop has begun: the host is the revert's then.
    pub(super) fn enter(&self) -> Option<RwLockReadGuard<'_, ()>> {
        // Asked before the lock too: the revert queues for it behind the steps
        // on their way, and a later one would queue behind the revert.
        if self.stopping.load(Ordering::SeqCst) {
            return None;
        }
        let step = self.steps.read().unwrap_or_else(|e| e.into_inner());
        (!self.stopping.load(Ordering::SeqCst)).then_some(step)
    }

    /// A stop has begun: refuse every later step, and run `revert` once those
    /// on their way have ended, on a thread of its own. It says whether it
    /// undid everything. Returns at once. Only the first call does anything.
    pub(super) fn begin(&'static self, revert: impl FnOnce() -> bool + Clone + Send + 'static) {
        {
            let mut now = self.revert();
            if self.stopping.swap(true, Ordering::SeqCst) {
                return;
            }
            *now = Revert::Running;
        }
        let run = move || {
            drop(self.steps.write().unwrap_or_else(|e| e.into_inner()));
            let undone = revert();
            *self.revert() = Revert::Ended { undone };
            self.ended.notify_all();
        };
        let thread = std::thread::Builder::new()
            .name("router-stop-revert".into())
            .spawn(run.clone());
        // No thread to run it on: the revert matters more than the wait.
        if thread.is_err() {
            run();
        }
    }

    /// Wait for the revert a stop began, for at most `bound` in all of this
    /// process's waits together. `false` where that revert left something of
    /// the router on the host, or has not ended; `true` where it undid all of
    /// it, and where no stop began one.
    pub(super) fn wait(&self, bound: Duration) -> bool {
        let (mut now, _) = self
            .ended
            .wait_timeout_while(self.revert(), bound, |r| *r == Revert::Running)
            .unwrap_or_else(|e| e.into_inner());
        if *now == Revert::Running {
            *now = Revert::Overdue;
            tracing::warn!(
                waited_s = bound.as_secs(),
                "overlay: the stop's revert of the router has not ended, and the exit goes on \
                 without it; the ledger keeps the forwarding and WinNAT until it ends (#5050)"
            );
        }
        matches!(*now, Revert::None | Revert::Ended { undone: true })
    }
}

/// This run's record in the ledger, for a child that may outlive the run.
///
/// The next start has a router of its own, on the same adapters and with an
/// instance of the same name, and it records each before it turns it on. So the
/// run in the record is all that tells the two apart, and the child asks for it
/// before each step.
pub(super) struct Record {
    /// The key it is in, as PowerShell names it.
    key: String,
    /// The run that wrote it (`host_ledger::this_run`).
    run: String,
    /// It stood, with a router in it, when the child began. Nothing of this
    /// process's takes such a record out before the child has ended: one that is
    /// gone was purged by the next start, which undoes it first.
    stood: bool,
    /// The child undoes all that a router put in it, so it may clear it.
    whole: bool,
}

/// [`undo_script`] has read the host back, and an instance is still there.
pub(super) const AN_INSTANCE_STAYS: i32 = 3;
/// It has, the instances are gone, and an interface forwards again.
pub(super) const FORWARDS_AGAIN: i32 = 4;

/// The stop's one child: forwarding off on `if_indexes`, then our WinNAT
/// instances out, then the host read back. Exit 0 = nothing of it is left,
/// [`AN_INSTANCE_STAYS`] and [`FORWARDS_AGAIN`] = what is, and 1 = it does not read.
/// #5310 — what is still to be undone of a router goes out through it as well.
///
/// With `record`, it ends with 1 at the first step that finds another run's in
/// its place, or finds it gone where it stood, and clears it behind a read that
/// found nothing left. One that never stood, or does not read, holds no step up:
/// the undo matters more. One with a pin in it stays, for the exit client's purge.
///
/// Both lists are read whole, and a read that fails is no answer. A read by
/// index fails for an adapter that is gone as it does for a provider that
/// never answered, and "nothing left" would drop the only record there is. With no
/// instance to take out none is read: a Windows without Hyper-V has no such list.
pub(super) fn undo_script(if_indexes: &[u32], nat: &[String], record: Option<&Record>) -> String {
    let indexes: Vec<String> = if_indexes.iter().map(u32::to_string).collect();
    let nat: Vec<String> = nat.iter().map(|n| format!("'{n}'")).collect();
    // Cmdlets and string methods alone: a host that locks PowerShell down to its
    // constrained language runs these, and refuses the registry's .NET classes.
    let (read, step, clear) = match record {
        None => Default::default(),
        Some(Record {
            key,
            run,
            stood,
            whole,
        }) => (
            // The key is read whole: a missing value is told from a failed read.
            format!(
                "$run = '\"run\":\"{run}\"'; \
                 function Read-Record {{ try {{ $l = (Get-ItemProperty -LiteralPath '{key}' \
                   -ErrorAction Stop).HostLedger; if ($l) {{ [string]$l }} else {{ '{}' }} }} \
                   catch {{ '' }} }}; ",
                if *stood { "gone" } else { "" }
            ),
            "$r = [string](Read-Record); if ($r -and -not $r.Contains($run)) { exit 1 }; ",
            if *whole {
                format!(
                    "$r = [string](Read-Record); \
                     if ($r.Contains($run) -and $r.Contains('\"pins\":[]')) {{ \
                       Remove-ItemProperty -LiteralPath '{key}' -Name HostLedger \
                         -ErrorAction SilentlyContinue }}; "
                )
            } else {
                String::new()
            },
        ),
    };
    format!(
        "$ifs = @({}); $nat = @({}); {read}\
         foreach ($i in $ifs) {{ {step}Set-NetIPInterface -ifIndex $i -AddressFamily IPv4 \
           -Forwarding Disabled -ErrorAction SilentlyContinue }}; \
         foreach ($n in $nat) {{ {step}Remove-NetNat -Name $n -Confirm:$false \
           -ErrorAction SilentlyContinue }}; \
         try {{ \
           $left = 0; if ($nat.Count) {{ $left = @(Get-NetNat -ErrorAction Stop | \
             Where-Object {{ $nat -contains $_.Name }}).Count }}; \
           $on = @(Get-NetIPInterface -AddressFamily IPv4 -ErrorAction Stop | \
             Where-Object {{ ($ifs -contains $_.ifIndex) -and \
               ($_.Forwarding -eq 'Enabled') }}).Count \
         }} catch {{ exit 1 }}; \
         if ($left -gt 0) {{ exit {AN_INSTANCE_STAYS} }}; \
         if ($on -gt 0) {{ exit {FORWARDS_AGAIN} }}; {clear}exit 0",
        indexes.join(","),
        nat.join(",")
    )
}

/// Run `cmd` and hand over each line of its stdout as it comes, while it runs
/// on. Returns whether it left with 0, all it wrote, and its stderr.
pub(super) fn run_by_line(
    mut cmd: Command,
    mut line: impl FnMut(&str),
) -> std::io::Result<(bool, String, String)> {
    use std::io::{BufRead as _, BufReader, Read as _};
    #[cfg(all(test, windows))]
    if let Some(answer) = crate::start::stand_in(&cmd) {
        let out = answer?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.lines().for_each(line);
        let errors = String::from_utf8_lossy(&out.stderr).into_owned();
        return Ok((out.status.success(), text, errors));
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    let mut child = crate::start::spawn_kept(&mut cmd)?;
    #[cfg(not(windows))]
    let mut child = cmd.spawn()?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let mut text = String::new();
    let errors = std::thread::scope(|s| {
        // Beside the lines: a full stderr pipe would hold the child up.
        let errors = s.spawn(move || {
            let mut e = Vec::new();
            if let Some(mut pipe) = stderr {
                let _ = pipe.read_to_end(&mut e);
            }
            String::from_utf8_lossy(&e).into_owned()
        });
        if let Some(pipe) = stdout {
            let (mut out, mut raw) = (BufReader::new(pipe), Vec::new());
            while out.read_until(b'\n', &mut raw).is_ok_and(|n| n > 0) {
                let l = String::from_utf8_lossy(&raw).into_owned();
                line(&l);
                text.push_str(&l);
                raw.clear();
            }
        }
        errors.join().unwrap_or_default()
    });
    Ok((child.wait()?.success(), text, errors))
}

/// The stop's revert: everything this process's routers turned on, all orgs at
/// once, since they all end with it. What was on before us was never held as
/// ours to turn off (`ForwardingHolds::release_all`). Returns whether the
/// ledger has nothing of the router's left.
#[cfg(target_os = "windows")]
pub(super) fn revert() -> bool {
    use crate::overlay::host_ledger;
    // #5310 — no router of this run is there before that is undone, so it is all there
    // is, and a child of ours would go on with it beside the next start's router.
    if super::WAY.is_an_earlier_runs() {
        tracing::info!(
            "overlay: what an earlier run's router left on this device is still to be undone; \
             the ledger keeps it for the next start (#5310)"
        );
        return false;
    }
    let ours = super::FORWARDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .release_all();
    let nat = host_ledger::recorded_nat();
    if ours.is_empty() && nat.is_empty() {
        return true;
    }
    let started = std::time::Instant::now();
    // An adapter that is not there now: the ledger keeps it. With no other, there
    // is nothing for a PowerShell to do.
    let (if_indexes, gone) = here_and_gone(&ours, if_index_of);
    if if_indexes.is_empty() && nat.is_empty() {
        return false;
    }
    // Another run's record there already is one that this run could not
    // replace: nothing newer than us, so nothing to spare.
    let on_disk = host_ledger::HostLedger::load();
    let ours_or_none = on_disk.is_empty() || on_disk.run == host_ledger::this_run();
    // Null stdio: the child may outlive this process, and must not hang on it.
    let undo = || {
        // Asked for each try: the first may have cleared the record and not left with 0.
        let now = host_ledger::HostLedger::load();
        let record = ours_or_none.then(|| Record {
            key: format!(r"HKLM:\{}", host_ledger::store::SUBKEY),
            run: host_ledger::this_run().to_string(),
            stood: !(now.nat.is_empty() && now.forwarding.is_empty()),
            whole: gone.is_empty(),
        });
        let mut powershell = super::hidden_command(&[
            "powershell".into(),
            "-NoProfile".into(),
            "-Command".into(),
            undo_script(&if_indexes, &nat, record.as_ref()),
        ]);
        powershell
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::start::spawn_kept(&mut powershell)
            .and_then(|mut child| child.wait())
            .is_ok_and(|s| s.success())
    };
    // A second try for one that failed: the exit's purge leaves the router to
    // the next start then, and a device that is stopped may not have one.
    let undone = undo() || undo();
    let elapsed_ms = started.elapsed().as_millis() as u64;
    if !undone {
        tracing::warn!(
            elapsed_ms, interfaces = ?if_indexes, instances = ?nat,
            "overlay: the stop could not undo all of the router's forwarding and WinNAT; the \
             ledger keeps them for the next start (#5050)"
        );
        return false;
    }
    tracing::info!(
        elapsed_ms, interfaces = ?if_indexes, instances = ?nat, absent = ?gone,
        "overlay: the router's forwarding and WinNAT undone as the daemon stops (#5050)"
    );
    let all = gone.is_empty();
    host_ledger::forget_routers(&nat, gone);
    all
}

/// `identities` as a forwarding hold names them: the interfaces to switch off
/// now, by index, and the GUIDs whose adapter is not there to be.
pub(super) fn here_and_gone(
    identities: &[String],
    if_index_of: impl Fn(&str) -> Option<u32>,
) -> (Vec<u32>, Vec<String>) {
    let (mut here, mut gone) = (Vec::new(), Vec::new());
    for id in identities {
        match id.strip_prefix("guid:") {
            Some(guid) => match if_index_of(guid) {
                Some(i) => here.push(i),
                None => gone.push(guid.to_string()),
            },
            None => here.extend(id.strip_prefix("if:").and_then(|i| i.parse::<u32>().ok())),
        }
    }
    (here, gone)
}

/// The interface index of an adapter GUID as the ledger writes it. Typed and
/// read-only: `Get-NetAdapter -IncludeHidden` takes seconds, and a stop has
/// few. `None` when no such adapter is there now. One that is unplugged, or
/// switched off, is not: Windows has an index for it still, and no IPv4
/// interface, so nothing can be switched off on it. Windows keeps the setting
/// for it, and it may forward again once it is back.
#[cfg(target_os = "windows")]
pub(super) fn if_index_of(guid: &str) -> Option<u32> {
    use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        ConvertInterfaceGuidToLuid, ConvertInterfaceLuidToIndex, GetIpInterfaceEntry,
        InitializeIpInterfaceEntry, MIB_IPINTERFACE_ROW,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH;
    use windows_sys::Win32::Networking::WinSock::AF_INET;
    if !crate::overlay::host_ledger::is_guid(guid) {
        return None;
    }
    let digits = guid.replace(['{', '}', '-'], "");
    let guid = windows_sys::core::GUID::from_u128(u128::from_str_radix(&digits, 16).ok()?);
    let (mut luid, mut index) = (NET_LUID_LH { Value: 0 }, 0u32);
    // SAFETY: a plain GUID in, and two out-parameters that outlive the calls;
    // each is read only after its call said NO_ERROR.
    let found = unsafe {
        ConvertInterfaceGuidToLuid(&guid, &mut luid) == NO_ERROR
            && ConvertInterfaceLuidToIndex(&luid, &mut index) == NO_ERROR
    };
    if !found || index == 0 {
        return None;
    }
    // SAFETY: Initialize fills a plain row with its defaults, and Get fills the
    // one for (AF_INET, luid).
    let ipv4 = unsafe {
        let mut row: MIB_IPINTERFACE_ROW = std::mem::zeroed();
        InitializeIpInterfaceEntry(&mut row);
        row.Family = AF_INET;
        row.InterfaceLuid = luid;
        GetIpInterfaceEntry(&mut row)
    };
    // Any other answer says nothing about the adapter: it is tried, as before.
    (ipv4 != ERROR_NOT_FOUND).then_some(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::mpsc;

    /// Longer than any test's revert takes.
    const LONG: Duration = Duration::from_secs(60);

    fn gate() -> &'static StopGate {
        Box::leak(Box::new(StopGate::new()))
    }

    /// The stop as the daemon makes it: the revert is on its way before the
    /// runtime is let go. The router's own end, the only revert a stop had,
    /// waits behind a slower one in the same task, and the budget cuts it off.
    #[test]
    fn the_stops_revert_is_not_the_runtimes_to_cut() {
        struct Router(Arc<AtomicBool>);
        impl Drop for Router {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        struct SlowRevert;
        impl Drop for SlowRevert {
            fn drop(&mut self) {
                std::thread::sleep(Duration::from_secs(3));
            }
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .build()
            .unwrap();
        let ended = Arc::new(AtomicBool::new(false));
        let undone = Arc::new(AtomicBool::new(false));
        let (up, is_up) = mpsc::channel();
        let router = Router(ended.clone());
        rt.spawn(async move {
            let _router = router;
            let _slow = SlowRevert;
            let _ = up.send(());
            std::future::pending::<()>().await;
        });
        is_up.recv().unwrap();

        let gate = gate();
        let done = undone.clone();
        gate.begin(move || {
            done.store(true, Ordering::SeqCst);
            true
        });
        rt.shutdown_timeout(Duration::from_millis(300));

        assert!(
            !ended.load(Ordering::SeqCst),
            "the control: the runtime was let go with the router's own end still to come"
        );
        assert!(gate.wait(LONG));
        assert!(undone.load(Ordering::SeqCst), "the stop's revert ran");
    }

    /// A setup that is on its way when the stop comes: its step ends and is
    /// undone, and the setup's next step never starts.
    #[test]
    fn a_step_on_its_way_is_undone_and_the_next_is_refused() {
        let gate = gate();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let (in_step, is_in) = mpsc::channel();
        let (go_on, may_go_on) = mpsc::channel::<()>();
        let theirs = recorded.clone();
        let setup = std::thread::spawn(move || {
            {
                let _step = gate.enter().expect("no stop yet");
                in_step.send(()).unwrap();
                may_go_on.recv().unwrap();
                theirs.lock().unwrap().push("forwarding");
            }
            gate.enter().is_none()
        });
        is_in.recv().unwrap();

        let (undid, what) = mpsc::channel();
        let ledger = recorded.clone();
        gate.begin(move || {
            undid
                .send(std::mem::take(&mut *ledger.lock().unwrap()))
                .is_ok()
        });
        assert!(
            what.recv_timeout(Duration::from_millis(200)).is_err(),
            "the revert waits for the step"
        );
        go_on.send(()).unwrap();
        assert!(gate.wait(LONG));
        assert_eq!(
            what.recv().unwrap(),
            ["forwarding"],
            "the step's change is undone"
        );
        assert!(setup.join().unwrap(), "the setup's next step is refused");
    }

    #[test]
    fn a_stop_reverts_once() {
        let gate = gate();
        let runs = Arc::new(Mutex::new(0));
        for _ in 0..2 {
            let runs = runs.clone();
            gate.begin(move || {
                *runs.lock().unwrap() += 1;
                true
            });
        }
        assert!(gate.wait(LONG));
        assert!(gate.wait(LONG));
        assert_eq!(*runs.lock().unwrap(), 1);
    }

    /// What the exit's purge does with the router's half hangs on this, and a
    /// requested restart purges twice.
    #[test]
    fn a_wait_says_whether_the_router_is_undone_each_time_it_is_asked() {
        assert!(gate().wait(LONG), "no stop began a revert");
        for undone in [true, false] {
            let gate = gate();
            gate.begin(move || undone);
            assert_eq!([gate.wait(LONG), gate.wait(LONG)], [undone; 2]);
        }
    }

    /// A setup step whose PowerShell never answers: the exit goes on at the
    /// bound, waits once for all its purges, and has nothing undone to say.
    /// The router's own end, which asks for a step of its own, is not held up.
    #[test]
    fn an_exit_does_not_wait_for_a_step_that_never_ends() {
        let gate = gate();
        let (in_step, is_in) = mpsc::channel();
        std::thread::spawn(move || {
            let _step = gate.enter().expect("no stop yet");
            in_step.send(()).unwrap();
            loop {
                std::thread::sleep(LONG);
            }
        });
        is_in.recv().unwrap();
        gate.begin(|| true);
        let (left, has_left) = mpsc::channel();
        std::thread::spawn(move || {
            let first = gate.wait(Duration::from_millis(300));
            let again = gate.wait(LONG);
            let _ = left.send((first, again, gate.enter().is_none()));
        });
        assert_eq!(
            has_left.recv_timeout(Duration::from_secs(20)),
            Ok((false, false, true)),
            "(undone, undone at the second purge, a later step refused)"
        );
    }

    /// Our instances are in the ledger before `New-NetNat` makes the first.
    #[tokio::test]
    async fn an_instance_is_recorded_before_it_is_created() {
        let names = ["roomler-overlay", "roomler-overlay-1"].map(String::from);
        let blocks = ["100.127.250.0/24", "100.127.251.0/24"].map(String::from);
        let did = Mutex::new(Vec::new());
        let refused = super::super::create_nat(
            &blocks,
            &names,
            |n| did.lock().unwrap().push(format!("record {}", n.join(" "))),
            |args| {
                let script = args.last().unwrap();
                let (_, new) = script.split_once("New-NetNat -Name ").unwrap();
                let name = new.split_whitespace().next().unwrap().to_string();
                did.lock().unwrap().push(format!("create {name}"));
                async move { (name == "roomler-overlay").then_some(()).ok_or(name) }
            },
        )
        .await;
        assert_eq!(
            *did.lock().unwrap(),
            [
                "record roomler-overlay roomler-overlay-1",
                "create roomler-overlay",
                "create roomler-overlay-1"
            ]
        );
        let second = ("100.127.251.0/24".to_string(), names[1].clone());
        assert_eq!(
            refused,
            [second],
            "the block WinNAT refused, with its reason"
        );
    }

    #[test]
    fn the_undo_names_only_what_is_ours() {
        let s = undo_script(
            &[7, 12],
            &["roomler-overlay".into(), "roomler-overlay-1".into()],
            None,
        );
        assert!(s.starts_with("$ifs = @(7,12); $nat = @('roomler-overlay','roomler-overlay-1');"));
        // A router whose WinNAT never came up, or that found forwarding on.
        assert!(undo_script(&[], &[], None).starts_with("$ifs = @(); $nat = @();"));
        // With no record that is ours to look at, it asks for none.
        assert!(!s.contains("HostLedger"));
        for whole in [true, false] {
            let beside = Record {
                key: r"HKLM:\SOFTWARE\Roomler\Overlay".into(),
                run: "7-1".into(),
                stood: true,
                whole,
            };
            let s = undo_script(&[7], &[], Some(&beside));
            assert!(s.contains(r"'HKLM:\SOFTWARE\Roomler\Overlay'"), "{s}");
            assert!(s.contains(r#"'"run":"7-1"'"#), "{s}");
            assert_eq!(s.contains("Remove-ItemProperty"), whole, "{s}");
        }
    }

    #[test]
    fn what_a_stop_switches_off_and_what_it_leaves_recorded() {
        let ids = ["guid:{here}", "guid:{away}", "if:9"].map(String::from);
        let look = |guid: &str| (guid == "{here}").then_some(7);
        assert_eq!(
            here_and_gone(&ids, look),
            (vec![7, 9], vec!["{away}".to_string()])
        );
    }

    /// `script` as the daemon runs it, behind functions named like the network
    /// cmdlets. ⚠️ Module loading is off, so a cmdlet that `stubs` leaves out is
    /// not found: nothing here can reach the host's network. Returns the exit
    /// code and what was written.
    #[cfg(windows)]
    fn behind_stubs(stubs: &str, script: &str) -> (Option<i32>, Vec<String>) {
        let out = super::super::hidden_command(&[
            "powershell".into(),
            "-NoProfile".into(),
            "-Command".into(),
            format!(
                "Import-Module Microsoft.PowerShell.Utility, Microsoft.PowerShell.Management; \
                 $PSModuleAutoLoadingPreference = 'None'; {stubs}; {script}"
            ),
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let lines = text.lines().map(|l| l.trim().to_string());
        (out.status.code(), lines.collect())
    }

    /// The undo leaves with 0, and the ledger is cleared, only where it has read
    /// that nothing of ours is left.
    #[cfg(windows)]
    #[test]
    fn the_undo_says_undone_only_where_it_has_read_so() {
        const CHANGES: &str = "\
            function Set-NetIPInterface { [CmdletBinding()] \
              param($ifIndex, $AddressFamily, $Forwarding) \
              Write-Output ('SET ' + $ifIndex + ' ' + $Forwarding) }; \
            function Remove-NetNat { [CmdletBinding()] param($Name, [switch]$Confirm) \
              Write-Output ('REMOVE ' + $Name) }; ";
        // A read by index fails for an adapter that is not there, as Windows' does.
        let reads = |nat: &str, interfaces: &str| {
            format!(
                "{CHANGES} function Get-NetNat {{ [CmdletBinding()] param() {nat} }}; \
                 function Get-NetIPInterface {{ [CmdletBinding()] \
                   param($ifIndex, $AddressFamily) \
                   $all = @({interfaces}); \
                   if ($ifIndex) {{ $all = @($all | Where-Object {{ $_.ifIndex -eq $ifIndex }}) }}; \
                   if (-not $all) {{ Write-Error 'no such object' }}; $all }}"
            )
        };
        let fails = "Write-Error 'the provider does not answer'";
        let instance = |name: &str| format!("[pscustomobject]@{{ Name = '{name}' }}");
        let interface = |index: u32, forwarding: &str| {
            format!("[pscustomobject]@{{ ifIndex = {index}; Forwarding = '{forwarding}' }}")
        };
        let theirs = interface(9, "Enabled");
        let off = format!("{}, {theirs}", interface(7, "Disabled"));
        let on = format!("{}, {theirs}", interface(7, "Enabled"));
        let script = undo_script(&[7], &["roomler-overlay".into()], None);
        let mut wrong = Vec::new();
        for (what, stubs, code) in [
            ("undone", reads(&instance("DockerNAT"), &off), 0),
            ("undone, and the adapter is gone", reads("", &theirs), 0),
            (
                "the instance is there",
                reads(&instance("roomler-overlay"), &off),
                AN_INSTANCE_STAYS,
            ),
            ("forwarding is on", reads("", &on), FORWARDS_AGAIN),
            (
                "both are there",
                reads(&instance("roomler-overlay"), &on),
                AN_INSTANCE_STAYS,
            ),
            ("the instances do not read", reads(fails, &off), 1),
            ("the interfaces do not read", reads("", ""), 1),
            ("neither module loads", CHANGES.to_string(), 1),
        ] {
            let (left_with, did) = behind_stubs(&stubs, &script);
            assert_eq!(did, ["SET 7 Disabled", "REMOVE roomler-overlay"], "{what}");
            if left_with != Some(code) {
                wrong.push(format!("{what}: {left_with:?}, not {code}"));
            }
        }
        // #5310 — with no instance to take out, a Windows without WinNAT answers too.
        let forwarding = undo_script(&[7], &[], None);
        let (left_with, did) = behind_stubs(&reads(fails, &off), &forwarding);
        assert_eq!((left_with, did), (Some(0), vec!["SET 7 Disabled".into()]));
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The undo of run `1-1` on two adapters and an instance, beside `record` in
    /// a key of the test's own under `HKCU`, never the daemon's. `as_one_goes_off`
    /// is written as the first change is made, or is [`GONE`] or [`UNREAD`]; so is
    /// `still_there` as the host is read back, where it is a record. Returns its
    /// exit code, what it changed, and what the key holds behind it.
    #[cfg(windows)]
    fn undo_beside(
        record: Option<&str>,
        whole: bool,
        as_one_goes_off: &str,
        still_there: &str,
    ) -> (Option<i32>, Vec<String>, String) {
        use std::sync::atomic::AtomicU32;
        static KEYS: AtomicU32 = AtomicU32::new(0);
        let n = KEYS.fetch_add(1, Ordering::SeqCst);
        let key = format!(
            "HKCU:\\Software\\roomler-test-5050-{}-{n}",
            std::process::id()
        );
        let holds = |record: &str| {
            format!("Set-ItemProperty -Path '{key}' -Name HostLedger -Value '{record}'")
        };
        let script = undo_script(
            &[7, 9],
            &["roomler-overlay".into()],
            Some(&Record {
                key: key.clone(),
                run: "1-1".into(),
                stood: record.is_some(),
                whole,
            }),
        );
        let still_there = &if still_there.starts_with('{') {
            holds(still_there)
        } else {
            still_there.to_string()
        };
        let stubs = format!(
            "function Set-NetIPInterface {{ [CmdletBinding()] \
               param($ifIndex, $AddressFamily, $Forwarding) \
               Write-Output ('SET ' + $ifIndex + ' ' + $Forwarding); \
               if ($ifIndex -eq 7) {{ {} }} }}; \
             function Remove-NetNat {{ [CmdletBinding()] param($Name, [switch]$Confirm) \
               Write-Output ('REMOVE ' + $Name) }}; \
             function Get-NetNat {{ [CmdletBinding()] param() {still_there} }}; \
             function Get-NetIPInterface {{ [CmdletBinding()] param($AddressFamily) \
               [pscustomobject]@{{ ifIndex = 7; Forwarding = 'Disabled' }} }}; \
             $null = New-Item -Path '{key}' -Force; {}",
            match as_one_goes_off {
                "" => String::new(),
                GONE => format!("Remove-ItemProperty -Path '{key}' -Name HostLedger"),
                UNREAD => format!("Remove-Item -Path '{key}' -Recurse"),
                newer => holds(newer),
            },
            record.map(holds).unwrap_or_default(),
        );
        let (code, mut lines) = behind_stubs(
            &stubs,
            &format!(
                "try {{ {script} }} finally {{ \
                   Write-Output ('HOLDS ' + (Get-ItemProperty -Path '{key}' \
                     -ErrorAction SilentlyContinue).HostLedger); \
                   Remove-Item -Path '{key}' -Recurse -ErrorAction SilentlyContinue }}"
            ),
        );
        let held = lines.pop().expect("the key is read back");
        let held = held.strip_prefix("HOLDS").expect("the last line").trim();
        (code, lines, held.to_string())
    }

    /// What a router of run `run` has in the ledger, as it is written. Two
    /// starts of one router differ in their run alone.
    #[cfg(windows)]
    fn recorded_by(run: &str) -> crate::overlay::host_ledger::HostLedger {
        crate::overlay::host_ledger::HostLedger {
            forwarding: vec!["{4D36E972-E325-11CE-BFC1-08002BE10318}".into()],
            nat: vec!["roomler-overlay".into()],
            run: run.into(),
            ..Default::default()
        }
    }

    /// The record goes, as the next start's purge takes it out.
    #[cfg(windows)]
    const GONE: &str = "gone";
    /// The whole key goes, which reads as a registry that does not answer.
    #[cfg(windows)]
    const UNREAD: &str = "unread";

    #[cfg(windows)]
    const ALL_UNDONE: [&str; 3] = ["SET 7 Disabled", "SET 9 Disabled", "REMOVE roomler-overlay"];

    /// #5050 — the service host ends the worker at its 8 s, and the child ends
    /// its work alone. So the child clears the record, once it has read that
    /// nothing is left, and only where the record is no more than it undid.
    #[cfg(windows)]
    #[test]
    fn the_undo_clears_its_runs_record_with_no_daemon_left_to_do_it() {
        let json = |l: &crate::overlay::host_ledger::HostLedger| serde_json::to_string(l).unwrap();
        let record = json(&recorded_by("1-1"));
        let undone = ALL_UNDONE.map(String::from).to_vec();
        let run = |record: &str, whole, still_there: &str| {
            undo_beside(Some(record), whole, "", still_there)
        };

        let cleared = (Some(0), undone.clone(), String::new());
        assert_eq!(run(&record, true, ""), cleared);

        // An adapter that was not there to switch off stays recorded.
        let kept = (Some(0), undone.clone(), record.clone());
        assert_eq!(run(&record, false, ""), kept);

        // So does a pin beside it: that one is the exit client's to take out.
        let mut with_a_pin = recorded_by("1-1");
        with_a_pin
            .pins
            .push(crate::overlay::host_ledger::PinRecord {
                ip: "203.0.113.9".parse().unwrap(),
                gateway: "192.0.2.1".into(),
                interface: "12".into(),
                onlink: false,
            });
        let with_a_pin = json(&with_a_pin);
        let kept = (Some(0), undone.clone(), with_a_pin.clone());
        assert_eq!(run(&with_a_pin, true, ""), kept);

        // And all of it where something is left, or does not read.
        for (still_there, code) in [
            (
                "[pscustomobject]@{ Name = 'roomler-overlay' }",
                AN_INSTANCE_STAYS,
            ),
            ("Write-Error 'the provider does not answer'", 1),
        ] {
            let kept = (Some(code), undone.clone(), record.clone());
            assert_eq!(run(&record, true, still_there), kept, "{still_there}");
        }
    }

    /// #5050 — the next start's router can have written its record while a slow
    /// child of the stop before is still at work. Its adapters and its instance
    /// are the same, and so are the names in it: the child ends there. It takes
    /// nothing out from under that router, and not the only record of it.
    #[cfg(windows)]
    #[test]
    fn a_late_undo_leaves_a_newer_runs_router_and_its_record_alone() {
        let json = |run: &str| serde_json::to_string(&recorded_by(run)).unwrap();
        // One of 0.4.260 or older, after a rollback, names no run.
        for newer in [json("1-2"), json("")] {
            let before_it = undo_beside(Some(&newer), true, "", "");
            assert_eq!(before_it, (Some(1), vec![], newer.clone()));

            // And one that comes while the child is at work.
            let amid_it = undo_beside(Some(&json("1-1")), true, &newer, "");
            let first = vec!["SET 7 Disabled".to_string()];
            assert_eq!(amid_it, (Some(1), first, newer.clone()));

            // And one that comes behind the last change, as the host is read back.
            let behind_it = undo_beside(Some(&json("1-1")), true, "", &newer);
            let undone = ALL_UNDONE.map(String::from).to_vec();
            assert_eq!(behind_it, (Some(0), undone, newer));
        }

        // A start that has purged, and has recorded nothing yet: it undid all of
        // this before it took the record out, and its router may come at any step.
        let purged = undo_beside(Some(&json("1-1")), true, GONE, "");
        let first = vec!["SET 7 Disabled".to_string()];
        assert_eq!(purged, (Some(1), first, String::new()));

        // No start has been here: where no record stood when the child began, or
        // where the registry does not answer, the undo matters more.
        let undone = ALL_UNDONE.map(String::from).to_vec();
        for (record, amid_it) in [(None, ""), (Some(json("1-1")), UNREAD)] {
            let goes_on = undo_beside(record.as_deref(), true, amid_it, "");
            let all = (Some(0), undone.clone(), String::new());
            assert_eq!(goes_on, all, "{record:?} {amid_it}");
        }
    }

    /// The setup names an adapter before it turns it on, and turns none on once
    /// the daemon that records them is gone.
    #[cfg(windows)]
    #[test]
    fn the_setup_turns_nothing_on_that_no_daemon_records() {
        const GUID: &str = "{4D36E972-E325-11CE-BFC1-08002BE10318}";
        // The overlay's adapter is 5, and the two routes leave through 7 and 9.
        let host = |as_one_goes_on: &str| {
            format!(
                "$global:on = @(); \
                 function Get-NetIPInterface {{ [CmdletBinding()] \
                   param($InterfaceAlias, $ifIndex, $AddressFamily) \
                   $i = if ($InterfaceAlias) {{ 5 }} else {{ $ifIndex }}; \
                   $f = if ($global:on -contains $i) {{ 'Enabled' }} else {{ 'Disabled' }}; \
                   [pscustomobject]@{{ ifIndex = $i; Forwarding = $f }} }}; \
                 function Find-NetRoute {{ [CmdletBinding()] param($RemoteIPAddress) \
                   $i = if ($RemoteIPAddress -eq '0.0.0.0') {{ 7 }} else {{ 9 }}; \
                   [pscustomobject]@{{ InterfaceIndex = $i }} }}; \
                 function Get-NetAdapter {{ [CmdletBinding()] \
                   param($InterfaceIndex, [switch]$IncludeHidden) \
                   [pscustomobject]@{{ InterfaceGuid = '{GUID}' }} }}; \
                 function Set-NetIPInterface {{ [CmdletBinding()] \
                   param($ifIndex, $AddressFamily, $Forwarding) \
                   $global:on += $ifIndex; \
                   Write-Output ('SET ' + $ifIndex + ' ' + $Forwarding); {as_one_goes_on} }}"
            )
        };
        let run = |stubs: &str, daemon: u32| {
            let script =
                super::super::forwarding_script("roomler", "'0.0.0.0/0','10.9.0.0/24'", daemon);
            let (code, lines) = behind_stubs(stubs, &script);
            let steps: Vec<String> = lines
                .iter()
                .filter(|l| ["FWD ", "SET ", "AFTER "].iter().any(|w| l.starts_with(w)))
                .map(|l| l.replace(&format!("{GUID} "), ""))
                .collect();
            (code, steps)
        };
        let whole = [
            "FWD 5 Disabled",
            "SET 5 Enabled",
            "AFTER 5 Enabled",
            "FWD 7 Disabled",
            "SET 7 Enabled",
            "AFTER 7 Enabled",
            "FWD 9 Disabled",
            "SET 9 Enabled",
            "AFTER 9 Enabled",
        ]
        .map(String::from);
        assert_eq!(
            run(&host(""), std::process::id()),
            (Some(0), whole.to_vec())
        );

        // The daemon ends as the first adapter goes on. At the second it can
        // still be listed: this handle to it is open, as a service host's is.
        let mut daemon = super::super::hidden_command(&[
            "powershell".into(),
            "-NoProfile".into(),
            "-Command".into(),
            "Start-Sleep -Seconds 300".into(),
        ])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
        let ends = host(&format!(
            "Stop-Process -Id {0} -Force; Wait-Process -Id {0} -ErrorAction SilentlyContinue",
            daemon.id()
        ));
        let ended = run(&ends, daemon.id());
        let _ = daemon.kill();
        let _ = daemon.wait();
        let first = (Some(1), whole[..4].to_vec());
        assert_eq!(ended, first, "the daemon ended at the first adapter");

        // And its pid is another process's by the second.
        let reused = format!(
            "$global:day = 1; function Get-Process {{ [CmdletBinding()] param($Id) \
               [pscustomobject]@{{ HasExited = $false; \
                 StartTime = [datetime]::new(2026, 1, $global:day) }} }}; {}",
            host("$global:day = 2")
        );
        assert_eq!(run(&reused, 1), first, "the pid names another process");
    }

    /// The forwarding script names an adapter before it turns it on, and that
    /// only helps if the line is read while the script goes on: here the child
    /// waits for what the reader does with its line.
    #[test]
    fn a_line_is_read_while_the_child_runs_on() {
        let seen = std::env::temp_dir().join(format!("roomler-5050-seen-{}", std::process::id()));
        let _ = std::fs::remove_file(&seen);
        #[cfg(windows)]
        let cmd = {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-Command"]).arg(format!(
                "Write-Output 'FWD - 7 Disabled'; \
                 foreach ($n in 1..300) {{ if (Test-Path '{}') {{ Write-Output 'on'; exit 0 }}; \
                 Start-Sleep -Milliseconds 100 }}; exit 1",
                seen.display()
            ));
            c
        };
        #[cfg(not(windows))]
        let cmd = {
            let mut c = Command::new("sh");
            c.arg("-c").arg(format!(
                "echo 'FWD - 7 Disabled'; n=0; while [ $n -lt 300 ]; do \
                 [ -e '{}' ] && echo on && exit 0; sleep 0.1; n=$((n+1)); done; exit 1",
                seen.display()
            ));
            c
        };
        let mut lines = Vec::new();
        let (ok, text, _) = run_by_line(cmd, |l| {
            lines.push(l.trim().to_string());
            std::fs::write(&seen, b"").unwrap();
        })
        .unwrap();
        let _ = std::fs::remove_file(&seen);
        assert!(ok, "the child saw its line read before it went on: {text}");
        assert_eq!(lines, ["FWD - 7 Disabled", "on"]);
    }

    /// The LUIDs of all that have an IPv4 interface.
    #[cfg(windows)]
    fn ipv4_luids() -> Vec<u64> {
        use windows_sys::Win32::NetworkManagement::IpHelper::{
            FreeMibTable, GetIpInterfaceTable, MIB_IPINTERFACE_ROW, MIB_IPINTERFACE_TABLE,
        };
        use windows_sys::Win32::Networking::WinSock::AF_INET;
        let mut table: *mut MIB_IPINTERFACE_TABLE = std::ptr::null_mut();
        // SAFETY: the call allocates the table and says how many rows it has;
        // they are copied out before it is freed.
        unsafe {
            assert_eq!(GetIpInterfaceTable(AF_INET, &mut table), 0);
            let rows: &[MIB_IPINTERFACE_ROW] = std::slice::from_raw_parts(
                (&raw const (*table).Table).cast(),
                (*table).NumEntries as usize,
            );
            let out = rows.iter().map(|r| r.InterfaceLuid.Value).collect();
            FreeMibTable(table.cast());
            out
        }
    }

    /// Read-only: every adapter this host has leads back to its own index, where
    /// it has an IPv4 interface. #5050 — one that is unplugged, or switched off,
    /// has an index and none of those: nothing can be switched off on it, and it
    /// may forward again once it is back. Any Windows has some without one.
    #[cfg(windows)]
    #[test]
    fn an_adapters_guid_leads_to_its_index_where_it_has_ipv4() {
        use windows_sys::Win32::Foundation::NO_ERROR;
        use windows_sys::Win32::NetworkManagement::IpHelper::{
            ConvertInterfaceIndexToLuid, ConvertInterfaceLuidToGuid,
        };
        use windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH;
        let ipv4 = ipv4_luids();
        let (mut with, mut without) = (0, 0);
        for index in 1..200u32 {
            let mut luid = NET_LUID_LH { Value: 0 };
            // SAFETY: all-zero is a valid GUID; the calls write out-parameters
            // that outlive them.
            let g = unsafe {
                let mut g: windows_sys::core::GUID = std::mem::zeroed();
                if ConvertInterfaceIndexToLuid(index, &mut luid) != NO_ERROR
                    || ConvertInterfaceLuidToGuid(&luid, &mut g) != NO_ERROR
                {
                    continue;
                }
                g
            };
            let d: String = g.data4.iter().map(|b| format!("{b:02X}")).collect();
            let guid = format!(
                "{{{:08X}-{:04X}-{:04X}-{}-{}}}",
                g.data1,
                g.data2,
                g.data3,
                &d[..4],
                &d[4..]
            );
            // SAFETY: the call above wrote the whole union as a value.
            let want = ipv4.contains(&unsafe { luid.Value }).then_some(index);
            match want {
                Some(_) => with += 1,
                None => without += 1,
            }
            assert_eq!(if_index_of(&guid), want, "{guid}");
        }
        assert!(with > 0 && without > 0, "{with} with, {without} without");
        assert_eq!(if_index_of("{4D36E972-E325-11CE-BFC1-08002BE10318}"), None);
        assert_eq!(if_index_of("{not-a-guid}"), None);
    }
}
