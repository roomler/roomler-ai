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
//! - **The ledger is cleared only once the child has read the host back**, so
//!   what is left stays the purge's to undo, at this exit or at the next start.

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, RwLock, RwLockReadGuard};
use std::thread::JoinHandle;

/// Orders the routers' steps on the host against the stop's revert.
pub(super) struct StopGate {
    stopping: AtomicBool,
    /// Read by each step for as long as it runs; written once, by the stop.
    steps: RwLock<()>,
    revert: Mutex<Option<JoinHandle<()>>>,
}

impl StopGate {
    pub(super) const fn new() -> Self {
        Self {
            stopping: AtomicBool::new(false),
            steps: RwLock::new(()),
            revert: Mutex::new(None),
        }
    }

    /// Hold this for as long as a step changes the host and records what it
    /// changed. `None` once a stop has begun: the host is the revert's then.
    pub(super) fn enter(&self) -> Option<RwLockReadGuard<'_, ()>> {
        let step = self.steps.read().unwrap_or_else(|e| e.into_inner());
        (!self.stopping.load(Ordering::SeqCst)).then_some(step)
    }

    /// A stop has begun: refuse every later step, and run `revert` once those
    /// on their way have ended, on a thread of its own. Returns at once. Only
    /// the first call does anything.
    pub(super) fn begin(&'static self, revert: impl FnOnce() + Clone + Send + 'static) {
        if self.stopping.swap(true, Ordering::SeqCst) {
            return;
        }
        let run = move || {
            drop(self.steps.write().unwrap_or_else(|e| e.into_inner()));
            revert();
        };
        let thread = std::thread::Builder::new()
            .name("router-stop-revert".into())
            .spawn(run.clone());
        match thread {
            Ok(t) => *self.revert.lock().unwrap_or_else(|e| e.into_inner()) = Some(t),
            // No thread to run it on: the revert matters more than the wait.
            Err(_) => run(),
        }
    }

    /// Wait for the revert, where a stop began one and nobody waits for it yet.
    pub(super) fn wait(&self) {
        let revert = self.revert.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(t) = revert {
            let _ = t.join();
        }
    }
}

/// The stop's one child: forwarding off on `if_indexes`, then our WinNAT
/// instances out, then the host read back. Exit 0 = nothing of it is left.
fn undo_script(if_indexes: &[u32], nat: &[String]) -> String {
    let indexes: Vec<String> = if_indexes.iter().map(u32::to_string).collect();
    let nat: Vec<String> = nat.iter().map(|n| format!("'{n}'")).collect();
    format!(
        "$ifs = @({}); $nat = @({}); \
         foreach ($i in $ifs) {{ Set-NetIPInterface -ifIndex $i -AddressFamily IPv4 \
           -Forwarding Disabled -ErrorAction SilentlyContinue }}; \
         foreach ($n in $nat) {{ Remove-NetNat -Name $n -Confirm:$false \
           -ErrorAction SilentlyContinue }}; \
         $left = @(Get-NetNat -ErrorAction SilentlyContinue | \
           Where-Object {{ $nat -contains $_.Name }}).Count; \
         foreach ($i in $ifs) {{ \
           $now = Get-NetIPInterface -ifIndex $i -AddressFamily IPv4 \
             -ErrorAction SilentlyContinue | Select-Object -First 1; \
           if ($now.Forwarding -eq 'Enabled') {{ $left++ }} }}; \
         if ($left -gt 0) {{ exit 1 }}; exit 0",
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
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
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
/// ours to turn off (`ForwardingHolds::release_all`).
#[cfg(target_os = "windows")]
pub(super) fn revert() {
    use crate::overlay::host_ledger;
    let ours = super::FORWARDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .release_all();
    let nat = host_ledger::recorded_nat();
    if ours.is_empty() && nat.is_empty() {
        return;
    }
    let started = std::time::Instant::now();
    let (mut if_indexes, mut gone) = (Vec::new(), Vec::new());
    for id in &ours {
        match id.strip_prefix("guid:") {
            // An adapter that is not there now: the ledger keeps it.
            Some(guid) => match if_index_of(guid) {
                Some(i) => if_indexes.push(i),
                None => gone.push(guid.to_string()),
            },
            None => if_indexes.extend(id.strip_prefix("if:").and_then(|i| i.parse::<u32>().ok())),
        }
    }
    // Null stdio: the child may outlive this process, and must not hang on it.
    let undone = super::hidden_command(&[
        "powershell".into(),
        "-NoProfile".into(),
        "-Command".into(),
        undo_script(&if_indexes, &nat),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status()
    .is_ok_and(|s| s.success());
    let elapsed_ms = started.elapsed().as_millis() as u64;
    if undone {
        host_ledger::forget_nat(&nat);
        host_ledger::record_forwarding(gone);
        tracing::info!(
            elapsed_ms, interfaces = ?if_indexes, instances = ?nat,
            "overlay: the router's forwarding and WinNAT undone as the daemon stops (#5050)"
        );
    } else {
        tracing::warn!(
            elapsed_ms, interfaces = ?if_indexes, instances = ?nat,
            "overlay: the stop could not undo all of the router's forwarding and WinNAT; the \
             ledger keeps them for the purge (#5050)"
        );
    }
}

/// The interface index of an adapter GUID as the ledger writes it. Typed and
/// read-only: `Get-NetAdapter -IncludeHidden` takes seconds, and a stop has
/// few. `None` when no such adapter is there now.
#[cfg(target_os = "windows")]
fn if_index_of(guid: &str) -> Option<u32> {
    use windows_sys::Win32::Foundation::NO_ERROR;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        ConvertInterfaceGuidToLuid, ConvertInterfaceLuidToIndex,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH;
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
    (found && index != 0).then_some(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::Duration;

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
        gate.begin(move || done.store(true, Ordering::SeqCst));
        rt.shutdown_timeout(Duration::from_millis(300));

        assert!(
            !ended.load(Ordering::SeqCst),
            "the control: the runtime was let go with the router's own end still to come"
        );
        gate.wait();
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
                .unwrap()
        });
        assert!(
            what.recv_timeout(Duration::from_millis(200)).is_err(),
            "the revert waits for the step"
        );
        go_on.send(()).unwrap();
        gate.wait();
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
            gate.begin(move || *runs.lock().unwrap() += 1);
        }
        gate.wait();
        gate.wait();
        assert_eq!(*runs.lock().unwrap(), 1);
    }

    #[test]
    fn the_undo_names_only_what_is_ours() {
        let s = undo_script(
            &[7, 12],
            &["roomler-overlay".into(), "roomler-overlay-1".into()],
        );
        assert!(s.starts_with("$ifs = @(7,12); $nat = @('roomler-overlay','roomler-overlay-1');"));
        // A router whose WinNAT never came up, or that found forwarding on.
        assert!(undo_script(&[], &[]).starts_with("$ifs = @(); $nat = @();"));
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

    /// Read-only: every adapter this host has leads back to its own index.
    #[cfg(windows)]
    #[test]
    fn an_adapters_guid_leads_to_its_index() {
        use windows_sys::Win32::Foundation::NO_ERROR;
        use windows_sys::Win32::NetworkManagement::IpHelper::{
            ConvertInterfaceIndexToLuid, ConvertInterfaceLuidToGuid,
        };
        use windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH;
        let mut read = 0;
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
            assert_eq!(if_index_of(&guid), Some(index), "{guid}");
            read += 1;
        }
        assert!(read > 0, "this host has an adapter");
        assert_eq!(if_index_of("{4D36E972-E325-11CE-BFC1-08002BE10318}"), None);
        assert_eq!(if_index_of("{not-a-guid}"), None);
    }
}
