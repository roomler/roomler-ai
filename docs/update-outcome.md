# An update's outcome — the record, who writes it, who reads it

**Status:** the read half is built (FR-67 P3, #2924) on top of the two fixes
that made a verdict reach the disk at all on Linux — P1 (#1400, the watcher no
longer waits on its own parent's pid) and P2 (#1427, the `.deb` path spawns a
watcher at all). The fleet half is built too (P5, #4534): the daemon stamps
the verdict into its caps at every announcement, beside the host's crash-loop
state (#3332), and the devices page marks a device whose last install needs a
look (§8); its field read is owed. Field, 2026-10-26: three systemd `.deb`
hosts and one Windows perMachine host (attended), read on 0.4.172 and again on
0.4.174 and 0.4.177, §7.

Claims about behaviour were checked against the code at `5f126955b` plus
#2924; anchors say where a check would need repeating. The #4302 parts (§2's
`watcher` row and the record written whole, §3's per-Machine hop) were checked
against the code of #4330, and the P5 parts (§3's last messages, §8) against
the code of #4534.

## 1. The problem

Every self-update ends in a verdict. The updater spawns a **post-install
watcher** beside the installer (`updater::spawn_installer_with_watch`,
`agents/roomlerd/src/updater.rs:2141` → `spawn_watcher`, `:3162`), the watcher
waits the installer out where there is anything to wait for, runs the new
binary's `--version`, and writes a typed record to `<log_dir>/last-install.json`
(`post_install::watch`, `agents/roomlerd/src/post_install.rs:468`).

Then nothing read it. `post_install::read_outcome` (`post_install.rs:429`) had
no caller on any platform; the module doc's "the new binary reads
`last-install.json` at startup" described a wire that was never run. The only
hosts anyone ever looked at were the ones somebody SSHed into — which is how a
record frozen at `InProgress` for `agent-v0.4.16`, written 2026-08-29, sat on a
host running 0.4.50 for a month before it was found (FR-67, #1267).

Two defects kept the Linux verdict off the disk in the first place, and the
reading was wrong about which mattered:

| | What | Fixed |
|---|---|---|
| 1 | Both Linux install paths complete **inside the daemon** (the tarball path inline, the `.deb` path `wait()`ing on `apt-get`), so the pid handed to the watcher was the daemon's own or a corpse. Polling it made the watcher's only exit condition **its parent's death**, which is also what tears down the unit's cgroup (`KillMode=control-group`) and kills it | P1, #1400: `should_wait_for_installer` skips the wait for an install that already finished (`post_install.rs:459`); #1457 dropped the 2 s settle for the same case, the whole remaining window |
| 2 | On the `.deb` path there was **no watcher to kill**: `apt` replaces `/usr/bin/roomlerd`, the running image is unlinked, `current_exe()` reads `/usr/bin/roomlerd (deleted)`, and `Command::spawn` on that path fails ENOENT. 21 `post-install watcher spawn failed` in seven days against zero `post-install watcher started` | P2, #1427: `strip_deleted_suffix` recovers the path and the spawn refuses a path that is not there (`updater.rs:3116`) |

## 2. The record

`<log_dir>/last-install.json`, one file, rewritten at every attempt
(`post_install::write_outcome`, `post_install.rs:256`; `InstallOutcome`,
`:157`):

| Field | What |
|---|---|
| `status` | `InProgress` · `SucceededVerified` · `SucceededUnverified` · `InstallerFailed` · `Timeout` · `WatcherStopped` (`InstallStatus`, `post_install.rs:217`) |
| `expected_version` | the release tag the install was for, `agent-v0.4.172` |
| `started_unix` / `finished_unix` | when the watcher started and when it wrote its verdict; `finished_unix` is null while `InProgress` |
| `installer_pid`, `installer_path`, `installer_exit_code` | the installer as the watcher saw it. ⚠️ On Linux the pid is the daemon's own or already reaped — forensic, never waited on (§1) |
| `new_binary_path`, `new_binary_version` | the binary the version probe ran, and what it printed |
| `note` | the watcher's own sentence: the probe's answer, the exit code, on Windows the service settle's verdict (`service Roomler: running (0 starts; seen Running)`) |
| `watcher` | Windows, since #4302: which process the watcher is (`pid`) and which files of the install folder it held when it began (`held`, left out when empty), written with the first `InProgress` (`InstallWatcher`, `post_install.rs:208`; filled in `watch`, `:491-511`). A record an older watcher wrote has no such field and still parses |
| `missing_service` | Windows per-Machine, since #5098, and only when the install left no `Roomler` service: `registered` (it is registered again) and `steps`, what the watcher did and each answer, in order, or why it left it (`MissingService`, `post_install.rs`; [§3](#on-a-per-machine-hop-a-service-the-install-left-unregistered-5098)). It names `Environment` entries, never a value. The `note` says the same in words, which is what `roomler status` and `--json` carry; the server gets neither, as before (§8). An older daemon ignores the field, and a record without it still parses |

**The record is written whole** (#4302). Each write goes into a fresh file beside the record,
named for the process and the write (`fresh_record_path`, `post_install.rs:361`), which is
then renamed over it, so a reader finds the last record or the new one and never part of one
(`write_record_file`, `:316`). A refused rename is tried again after 10 and 40 ms, for a
scanner holding a file it has just seen (`RECORD_RENAME_PAUSES`, `:305`). After the third
refusal the fresh file is removed and the record is written in place, as before. One lock
covers every write in the process (`RECORD_LOCK`, `:269`), because the watcher's console
control handler writes from a thread of its own (§3). A daemon's settle runs in another
process and stays outside that lock, as before.

`<log_dir>` is `logging::resolve_log_dir`'s
(`crates/agent-core/src/logging.rs:1159`): the process's per-user data dir plus
`logs`, except a Windows process with a service role, which logs under
`%PROGRAMDATA%\Roomler\roomler\service-logs`: the SCM host, the SystemContext
worker, `netd` and the per-Machine MSI's own steps (`ServiceLogRole`;
[installation.md](installation.md#where-the-per-machine-msis-own-steps-log-3230-3640)).
The watcher never has one, so the record
always lands in its own account's data dir. Where that lands:

| Who | `<log_dir>` |
|---|---|
| Linux root daemon (`.deb` or tarball system install) | `/root/.local/share/roomler/logs` |
| Linux per-user daemon | `~/.local/share/roomler/logs` |
| Windows per-user daemon | `%LOCALAPPDATA%\roomler\roomler\data\logs` of the signed-in person |
| Windows, the console-session worker (where the updater runs), attended perMachine | `%LOCALAPPDATA%\roomler\roomler\data\logs` of the signed-in user (§5) |
| Windows, the SystemContext worker (LocalSystem) | its own log in `%PROGRAMDATA%\Roomler\roomler\service-logs`. The record is in SYSTEM's profile, `%LOCALAPPDATA%\roomler\roomler\data\logs` as SYSTEM: its watcher writes it there and the reader reads it there too (§5) |
| Windows, the SCM host (`service-run`) | `%PROGRAMDATA%\Roomler\roomler\service-logs` — **never written**: it spawns no watcher (§5) |
| macOS, root: the update helper, and `sudo roomlerd self-update` | not a log dir: `/var/db/roomler/last-install.json`, the machine's record (#3808, §5). Root writes it, 0644, and every account may read it |
| macOS, a person's daemon | `~/Library/Application Support/…/logs` of the signed-in person. Nothing it runs installs an update any more, so a record there is from before the update helper took over |

## 3. The life of a verdict

```mermaid
sequenceDiagram
    participant U as updater (in the outgoing daemon)
    participant I as installer (apt-get · tarball · msiexec · installer -pkg)
    participant W as post-install watcher
    participant F as last-install.json
    participant D as the new daemon
    participant S as the server
    U->>U: Windows: the watcher's copy, before anything of the install begins
    U->>I: run (Linux: to completion, inline) · spawn (Windows, macOS)
    U->>W: spawn, --expected-version, --installer-already-exited on Linux
    U-->>U: exit (systemd restarts it in 5 s, the MSI starts the new service or task)
    W->>F: InProgress
    W->>I: wait, only where the installer is still alive
    W->>W: <new binary> --version
    W->>F: the verdict (SucceededVerified …)
    D->>F: read at startup → one `last install:` log line (P3)
    D->>F: read on every `roomler status` (P3)
    D->>F: read every 30 s off the signalling loop, and at once after a settle (P5)
    D->>S: the caps' `last_install`, in the hello and again on the first heartbeat after it changed (P5, §8)
```

> ⚠️ **On Windows the new daemon starts before the verdict exists.** The MSI
> starts the new service mid-install, and the watcher is still waiting on
> msiexec and then settling the service (#2711). Field, this dev box, 0.4.172:
> the daemon's `started_at_ms` is 1792967954; the watcher's `finished_unix` is
> 1792967960. For those seconds the record honestly reads `InProgress`, which
> is why the daemon reads the file **on every answer** rather than once at
> startup (`DaemonState::status`, `agents/roomlerd/src/localapi_state.rs:1319`),
> and why a fresh `InProgress` is "still at work", not a failure (§4).

### On a per-Machine hop: what ended the watcher, and what #4302 changes

Read on a Windows 11 guest, the released per-Machine 0.4.232 updating itself to 0.4.233
(§7): when the upgrade removes the old version, the installer opens a second Restart Manager
session. The staged watcher still held files that the update replaces, so that session ended
it with a console control event (`0xC000013A`) 1.88 s after it started, before its verdict and
its service check (#2711). The record stayed `InProgress` until the next daemon settled it at
its clean-run threshold (§4, #3302). The service came back by itself on every hop read; the
watcher's service check is the net for the hop where it does not.

| | What changed | Where |
|---|---|---|
| 1 | The staged copy has the runtime libraries the MSIs place beside `roomlerd.exe` beside it, so everything it loads sits beside it. They go only into the updater's own staging folder; anywhere else the copy is staged as before | `stage_watcher_exe`, `agents/roomlerd/src/updater.rs:3348`; the list, `WATCHER_RUNTIME_LIBS`, `:3294`, which a test ties to what both MSIs ship |
| 2 | A console of its own, with no window: `CREATE_NO_WINDOW` alone. Before, the watcher shared the old worker's console, and a control event sent to a console reaches every process in it. Not `DETACHED_PROCESS`: a console tool the watcher runs (`taskkill` on a wedge) would open a window on the signed-in desktop. Not a new process group: that turns Ctrl+C off for the watcher | `watcher_creation_flags`, `updater.rs:3285`, at the spawn `:3259` |
| 3 | The record names the watcher and any file of the install folder it holds when it begins (`watcher`, §2), and a console control event that stops it is noted in the record before the stop goes on | `watch`, `post_install.rs:491-519` |

The console control handler (`on_console_event`, `post_install.rs:759`) never handles an
event. It answers FALSE, so Windows' own handler ends the watcher as it did before, and the
installer can still stop it. For Ctrl+C, Ctrl+Break and a closed console it adds "the watcher
was stopped by a console control event before its verdict" to the record's note, or "after its
verdict" when the record already holds one, a stop during the service check. A log-off or a
shut-down adds nothing (`console_event_answer`, `:700`). It waits at most 200 ms for the
record's lock (`CONSOLE_NOTE_WAIT`, `:690`; `note_console_event_at`, `:716`) and then lets the
stop go on without its note.

A note the watcher wrote stays first when the next daemon settles the record, the wedge's or
a console stop's, and the settle's words follow it (`settle_unreported`, `:1924`):

```text
the watcher was stopped by a console control event before its verdict; the watcher left no
verdict; this daemon is <version>, and has stayed up on it; the watcher (pid <pid>) held no
file in the install folder when it began
```

Read on candidates of this change, three hops on one guest (§7,
[the cells](https://github.com/gjovanov/roomler-ai/issues/4302#issuecomment-7099732479)). From the
released 0.4.233 the watcher shared its parent's console host, the removal's Restart Manager
session named it (event 10002, application type console), and it exited `0xC000013A` 2.16 s
after it started; the record stayed `InProgress` until the next daemon settled it. From a
candidate the watcher had a console host of its own, started 7 ms after it, the removal's
session shut nothing down, and the watcher itself wrote `SucceededVerified` with its service
check's note. On the third hop a task stopped the service when the installer logged its
success (MsiInstaller 1033): the watcher saw the service Running, StopPending and Stopped,
started it 2.5 s into its check and saw it Running (`verdict=running starts=1`). The next daemon
read the watcher's verdict at its start and settled nothing at its clean-run mark.

### On Windows: a file that another program has open

Our program never waits for another program that has a file open. The updater and the watcher open a file
they copy or start with a call that answers at once, ask again for at most 5 s (`HELD_WAIT`,
`agents/roomlerd/src/post_install.rs`), and keep it open across the copy or the start (`no_wait::keep`,
`crates/no-wait/src/lib.rs`).

- The watcher's copy is made before the `update-attempt` marker is written and before the installer starts.
  `msiexec` itself is opened before the marker too, and stays open until it has started (`keep_what_installs`).
- An update is put off while another program has one of the files open that it replaces: a program, a library or
  a text file of the package, or `msiexec`, which installs it (`files_of_an_update`,
  `agents/roomlerd/src/updater.rs`; a test compares the list with both packages). One that is not there is passed
  over, and a program of the package that runs, as `roomler` and the launcher do, is not in use by that. The 5 s
  are for all of the files together.
- Per user, an update is put off as well while a file cannot be replaced (`stays_held`, with the same question
  that `held_files::hold` asks for the installer's steps). The question is part of the same 5 s. A file that was
  found free once in that time is free, and so is one that the updater has no right to ask for. Per Machine, in
  its usual folder, the installer's own steps see to such a file.
- A check asks for them before it downloads anything (`unless_in_use`). The install asks again before it begins,
  and keeps them open until its installer has started (`spawn_update_with_watch`). An update begins with all of
  them, or not at all (`CheckOutcome::PutOff`), and the log names the file: no attempt is recorded then, and the
  loop looks again by itself (`PutOffs`). It installed nothing, so the count of defers stays what it was
  (`act_and_look_again`). A push stays `waiting` meanwhile, and the attention file tells the person
  when it goes on. The crash-loop rollback goes on, and asks only for what it starts and copies
  (`spawn_installer_with_watch`).
- The record `last-install.json` is read the same way (`logging::read_text`): `status` answers what it said before,
  a settle looks again until the record is settled (`until_settled`), beside the clean run's marks in the config
  and not after them (`once_clean`), and a daemon that has just started checks after its cooldown.
- The new binary has 60 s to answer `--version` (`VERSION_BUDGET`), and the service check follows either way.
- After its verdict the watcher asks for the installed binary again, within a budget of its own
  (`IN_USE_BUDGET`, `agents/roomlerd/src/post_install/missing_service.rs`).

### On a per-Machine hop: a service the install left unregistered (#5098)

A major upgrade removes the old product first, and in an update FROM a release before #5110 that
removal deletes the `Roomler` service. `RegisterService` creates it again, and it is `Return="ignore"`
([installation.md](installation.md#what-an-msi-run-does-to-the-roomler-service)). When it does not run or fails,
the install ends with the new files and no service, or, with SystemContext on, rolls back to the old
files and no service. Until #5098 the watcher then wrote "not installed" and left, and the
device stayed offline, across restarts too. Now it registers the service again
(`settle_or_register`, `agents/roomlerd/src/post_install/missing_service.rs`):

```mermaid
sequenceDiagram
    participant U as updater (in the outgoing worker)
    participant S as SCM
    participant I as msiexec
    participant W as post-install watcher
    participant X as the installed roomlerd.exe
    U->>S: the service: registered, disabled or absent, and its Environment
    U->>I: spawn
    U->>W: spawn, with what it read in the watcher's own environment
    I->>S: the old product's removal deletes the service (a release that does not keep it)
    I->>I: RegisterService fails, the install goes on or rolls back
    W->>I: wait for its end, then the verdict
    W->>S: look, no service
    loop at most three tries
        W->>I: look again, and wait until Windows Installer runs nothing, 3 min in all
        W->>X: service install --as-service
        X->>S: wait out a 1072, then create
        X-->>W: created it, or found one
    end
    W->>S: the Environment back
    W->>X: enable-system-context, when it was on
    W->>S: settle, as after every install
```

| Question | Answer |
|---|---|
| Was the service there? | Only the updater can say, before the installer runs. It hands on what it read in one variable (`ROOMLERD_WATCH_SERVICE_BEFORE`), set or removed at every spawn: no file another account could write, and no value on a command line or in a log |
| When is it not registered? | It was absent, marked for deletion or disabled before the install; nobody read it (a watcher started by hand, or by an older updater); the watcher saw it registered after the install and then removed; the installed `roomlerd.exe` is gone, as after an uninstall; `ROOMLERD_WATCHER_RELAUNCH=0`, in the watcher's own environment or in the service's `Environment`, where `roomlerd set-service-env-var` puts it: an attended worker does not inherit that block, so it is read from what the updater handed on |
| When is a missing service final? | Once Windows Installer runs nothing (`Global\_MSIExecute`), asked before every try: between the old product's removal and `RegisterService` it is normal, and an uninstall removes the service before the files. After 3 min in all it is registered anyway, so another product's installs do not keep the device offline. That is safe against an install still at work: `service install` rewrites an entry it finds in place (#3115) |
| Which program registers it? | `roomlerd.exe` in the machine's own `Program Files\Roomler`, as Windows names that folder. Never the path the watcher was handed, its staged copy, or a name found on `PATH` |
| Is the service that is there now the watcher's own? | When a try says that it created it, also one that then ended in an error or at its budget: the answer of `service install` tells that apart from an entry it found (`Registered::answer`, `agents/roomlerd/src/win_service/lifecycle.rs`). A try that says neither counts by its exit code. A service somebody else registered, before a try or during one, is settled and nothing more, and the record says that its `Environment` and its SystemContext mode were left as they are |
| What comes back? | The whole `Environment`, an operator's kill switches with it, then SystemContext through the MSI's own verb. That also sets the product's record of the last switch right: one tried on a service that was gone reads as off, and the next hand-run MSI would have followed it |
| How long can it take? | About 30 min at the very most (`longest_after_the_verdict`). Each `service install` has 134 s, with the 52 s it waits for a 1072 inside, and there are 10 s between two; `enable-system-context` has 270 s. There are two settles at most, each of 2 min, and of 3 more where an install runs then. The waits for Windows Installer before a registration have 3 min in all, and those for the installed binary 5. A child past its time is ended, and the record says so. The verdict itself is on disk before any of it |
| Who can do it? | A watcher that may create a service. A SystemContext host's runs as LocalSystem. An attended worker's has that worker's rights: a signed-in administrator's may (the worker is elevated by default), a standard user's may not, and writes so, with the command to run |

**From a release that has #5110 the service is never deleted** in an update
([installation.md](installation.md#an-upgrade-keeps-the-service-5110)), so the watcher finds it, settles it
as after every install and registers nothing, whatever `RegisterService` did. What is above stays for an
update from an older release, and for a service that is gone some other way while the installer runs.

⚠️ The updater and the watcher are the OUTGOING release's, so the first update that is protected is
the first one FROM a release with #5098. A person's own `service uninstall` in the seconds between the
installer's end and the watcher's first look cannot be told from a registration that failed.

⚠️ What the updater read lives in the watcher's process alone. A reboot, or a watcher ended between the
installer's end and the registration, leaves the device without its service, as before #5098, and so do
three tries against a handle that never closes: `roomlerd service install --as-service` from an elevated
shell registers it. And an old host that did not stop in time is deleted all the same and reads as
Running until it exits (`Retired::DeletedWhileRunning`), so the watcher takes it for the service.

**A rollback that kept the service and lost its mode.** `RegisterService` can work and
`EnableSystemContext` fail, when the service does not come up in time. The MSI then rolls back, and
nothing removes the registration. Up to #5113 its rollback always turned the switch off: the device
ran on, but no longer in SystemContext, and every later update read the live switch and kept it off.
Now the rollback puts back the mode from before the install
([installation.md](installation.md#the-mode-a-rollback-puts-back-5113)), the watcher finds the switch
on, and does nothing. What follows is for a rollback that could not know it (the MSI's DLL did not
load), and for one into a release before #5113.
(From a release with #5110 the rollback then restarts the service once more, on the old file it has put
back. That changes neither the switch nor the record.)
After an install that ended with 1603, which is how `msiexec` ends when it has rolled back, and once
the service is settled, the watcher runs the product's own `enable-system-context` again
(`put_the_mode_back`, `agents/roomlerd/src/post_install/rolled_back_mode.rs`), and settles the service
once more. Only when:

- the install was a per-Machine one and its exit code is 1603 (`rolled_back_install`). An `msiexec`
  that would not start (1618, another install runs; 1602, 1625) rolled nothing back, so a switch that
  is off then is somebody else's doing. Where nobody read the exit, or the watcher gave up
  (`Timeout`), nobody knows, and the mode is left alone;
- the updater read SystemContext ON, on a registered service that was not disabled, and
  `ROOMLERD_WATCHER_RELAUNCH=0` is set in neither place. Read as off, or not read: nothing is done;
- the switch is gone from the registered service now, and Windows Installer runs nothing (at most
  3 min; past that the mode is left, and the record says so);
- the product's record of the last switch (`last-system-context-attempt.json`), read as soon as the
  watcher knew that the install had failed, just before the verdict is written, is a
  `disable-system-context` from after the watcher's start, and is still the same one now. A person who
  turned it off since has written a newer one.

The `note` says what was found and what the verb answered, or why the mode was left. ⚠️ A person who
turned SystemContext off WHILE an install ran that then ended with 1603 cannot be told from the
rollback: the record holds one entry, to the second, and 1603 is also the end of some installs that
failed before they changed anything. After a wedge and its retry that stretch is the watcher's whole
time, up to 112 min ([below](#on-windows-an-install-that-does-not-come-to-its-end-5379-5196)).

The retry itself reads the live switch again and passes `ENABLE_SYSTEM_CONTEXT=1` only when it is on.
It is not told what the updater read before the first try: since #5113 a rollback leaves the switch on
where it was on, so one that is off by then was turned off by a person, or by the rollback of an MSI
that could not read it (its DLL did not load). The retry cannot tell the two apart, and leaves it off.

**The worker that comes up does not install the same release again at once.** A worker checks for an
update when it starts, and what follows a failed install starts one: the rollback, the settle, the
verbs above. The `update-attempt` marker keeps a worker that starts within 5 min of it from trying
again (`STARTUP_UPDATE_COOLDOWN`), but the marker is written before the installer starts, and a step
that fails only after minutes, its rollback and the watcher's work take longer. So a worker on Windows
leaves its first check to the 4 h timer also when the newest record says so (`first_check_held`,
`agents/roomlerd/src/post_install/failed_lately.rs`):

| The record | Holds the first check |
|---|---|
| `InstallerFailed` or `Timeout` | for 5 min after it was last WRITTEN. Not after `finished_unix`, the installer's end: the watcher can restart the service many minutes later. It writes the record right before each step that restarts it, and no step has 5 min |
| `InProgress` | for 25 min after its start, and past them while Windows Installer runs an install (#5196): the rollback can start the service before there is a verdict. One whose watcher died holds no longer than that |
| any other, none, or one that does not read (a log line says so) | not at all |
| from the future, because the clock was set back | only while it is ahead by less than 5 min |

It is one check that is skipped, never the timer, and the log says `at-startup check suppressed by the
last install, which failed moments ago or is still at work`. An operator's push and `self-update` are
not held by it; while an install of ours is at work they start none either
([below](#no-second-install-beside-one-that-runs-5379)). A device whose update fails every time therefore tries at each timer
cycle and at a later start, not in a loop. The record is the one §5 describes, so a worker that comes
up in the other mode, under another account, does not find it and checks as before; its update no
longer passes `ENABLE_SYSTEM_CONTEXT`, so it does not run the step that failed. Since #5113 a failed
install brings no worker up in the other mode, except where the rollback could not know the one before
it. Linux and macOS have
no such rule: a failed install on Linux is an error inside the daemon, which goes on running, and on a
Mac the daemon installs nothing.

`installer-smoke` runs all three ends on a real install: the installed daemon's own `self-update` installs
an MSI with one step made to fail in its built table. `RegisterService`, once with SystemContext on and
a handle held on the service, and once with it off, both from a product with the removal of a release before
#5110; and `EnableSystemContext`, with the service registered, from an MSI whose read of the mode is
turned off as well, so that the watcher has something to put back. One more `self-update`, with the same handle
held and nothing made to fail, ends with the same service and nothing for the watcher to register (#5110).

### On Windows: an install that does not come to its end (#5379, #5196)

Up to this the watcher gave every installer 10 min, then ended every `msiexec.exe` on the computer
and ran the package again. That also ended an installer of another program that stood open just then,
and an install of ours that was slow and not stuck. Now it ends only what belongs to OUR install, in
steps of growing force, and nothing that is at work (`recover`,
`agents/roomlerd/src/post_install/stuck_install.rs`).

Windows Installer runs one install at a time. Its service does the work, and the `msiexec` that asked
for it, the client, only waits. The lock `Global\_MSIExecute` is there as long as the service has an
install, and the client holds it while it lives. So with our client gone the lock says whose install
it is:

```mermaid
flowchart TD
    W["wait 10 min; with our service running then, go on, 45 min in all;<br/>once it goes away after minute 10, 10 min from there"] -->|over| V["the verdict, as ever"]
    W -->|"its time is up"| C["end our client, by its process number"]
    C --> L{"the lock, for up to 60 s"}
    L -->|gone| R{"is the new version registered?"}
    L -->|"there, held: another program's install"| O["end nothing, wait for it: up to 10 min,<br/>and then there is no second try"]
    O --> L
    L -->|"there, not held: ours is not over"| B{"did it work meanwhile?"}
    B -->|"yes, and less than 15 min of that so far"| L
    B -->|"no: it hangs"| S["end the program that hangs; where none does,<br/>the helper of the library steps"]
    S --> L
    B -->|"no, and no step is left to end"| H{"the lock, once more"}
    H -->|"there, held: a passer-by, or another's install"| L
    H -->|"there, not held"| M["end the process of Windows Installer's service"]
    M --> T
    R -->|"yes, and no step was cut short"| V
    R -->|"yes, but a step was cut short"| E["the second try, with every step"]
    R -->|no| T["the second try, as the first"]
    E --> V
    T --> V
```

| Question | Answer |
|---|---|
| Which step hangs? | A child of the service's process that began after our client did and was there for the whole look, in an install that did nothing in that look. Where a PROGRAM is among them it is ended alone: it is what Windows Installer waits for. The helper that runs the library steps stands beside it, idle, and its end would take the library steps with it that are still to come. So that helper is ended only where no program hangs |
| What when the service is away at minute 10? | The installer is given up then, as before, also where the service went away a moment earlier. What follows is the look, and an install that is at work in it is not ended |
| How many looks are there? | Six, beside those in which the install was at work. After each but the last a step can be ended; after the last only the process of Windows Installer's service. So that process is never ended right after a step |
| Somebody starts an `msiexec` meanwhile? | It holds the lock for a moment and ends with 1618, because ours hangs on. So a lock that is held right before the service's process would be ended says nothing of ours, and there is another look. Where that happens at every look nothing of the service is ended, there is no second try unless the lock goes, and the record says so |
| A process that does not go at once? | An end that Windows has taken counts, also where the process is still there 5 s later: `a step of it that hung was told to end (…), and was still there 5 s later`. The next look decides, and it is not told twice. Our client is waited for one look long, and then for up to the 20 min of the second try, out of whose time that comes. However late it goes, its exit code is the one it was told to end with and says nothing of the install, so the lock is looked at all the same. Where it never goes, nothing else is ended |
| When is an install at work? | When a step of it, what a step has started, or the service's own process took 1 s of processor time or moved 1 MB in that look of 60 s. Also when a step, or a program that one started, came or went. The service's process counts because it copies the files, puts them back and looks for files in use itself, with no step that works: the helper of the library steps is idle then, and is not ended for it |
| And one that goes round in a circle? | It works too. So that time has an end, 15 min in all, and after it the install counts as stuck. ⚠️ The numbers of a real hang have not been read on a device. One that is taken for work costs those 15 min, and the record says so |
| What is never ended? | An `msiexec.exe` whose command line ends in ` C`: the helper of an installer's window part, which our package does not have. An installer whose helper is ended stays stuck. Nor a process whose command line cannot be read, nor anything while the lock is held. Where the start of our client cannot be read, no step counts as ours |
| What does the last step cost? | An installer of another program that is open then ends with an error and has to be started again. So it comes last, and the record says it |
| A per-user install without administrator rights? | There the watcher can end its own client and nothing else. The service's process is the system's, and Windows gives an ordinary process no look into it (error 5), and without that nothing says which processes are steps of ours. Slow and stuck cannot be told apart either, so it waits for the lock, up to 10 min. Once that is gone the package runs again; if it stays there is no second try, and the record says `Windows Installer was still at work on the first try, which could not be ended` |
| What is a process here? | Its number AND its start time: Windows gives a number to a new process again. The service's own comes from the service control manager. Nothing asks WMI, whose every question takes two minutes while that service hangs |
| Why does the second try need every step? | A library step that is ended counts as done for Windows Installer, one that has to succeed (`Return='check'`) as well (8 of 8 measured): it goes on and registers the new version. Only a program step that has to succeed makes it take the install back. A plain second run of a registered product does nothing. `REINSTALL=ALL` repeats the steps, all but `DropOlderReplacements`, which an upgrade alone runs. It is passed for a per-Machine install alone, so only there does the record say `with every step of it` |
| And when 1618 ends the second try? | Another install got in first. The watcher waits until the lock is gone and makes it once more; the same after a try that did not start |
| Is the second try ended? | Never. It is watched for 20 min, and then the record is `Timeout` and says that it was left at work |
| A watcher without the right to end anything? | It says so in the record, ends nothing, makes no second try, and waits for the first for 20 min more |
| What does the record say? | Each step as it is made, in plain words: `the installer that was waited for was ended; a step of it that hung was cut short (msiexec.exe, after 11 min); …`. Where it was at work: `our install was still at work, so it was given more time, up to 15 min`, and at that limit `it was at work for 15 min more and came to no end, which counts as stuck`. While a slow one is waited for: `the installer is still at work after 10 min; the service runs meanwhile, …` |

- **All of it is time the computer was awake.** A lid that was closed for an hour is no hour the
  installer had. The longest it can take is 112 min. The record's age counts the closed lid, so past its
  2 h it is not given up while Windows Installer runs an install: the daemon looks again every 5 min
  (`settle_unreported`, `agents/roomlerd/src/post_install.rs`).
- **A stopped service is not started while an installer runs.** After the verdict the watcher starts
  our service when it finds it stopped. Now it waits up to 3 min for an install that is at work, which
  can be replacing the service's files, and then starts it all the same. That is for each settle, and
  there are two where the watcher registers the service or puts its mode back.
- **An ephemeral device does not take the second try's stop for a person's.** The `update-attempt`
  marker says for 10 min that a stop can be the installer's. Past that the install's own record does
  (`an_install_may_stop_us`, `agents/roomlerd/src/post_install/failed_lately.rs`): while it is
  `InProgress`, for 2 h, and past them while Windows Installer runs an install, and for 5 min after
  its last word.
- **The way back.** `ROOMLERD_WATCHER_ONLY_OURS=0`, in the daemon's environment or in the service's
  `Environment` (`roomlerd set-service-env-var`), brings back the old way of ENDING: 10 min whatever
  runs, every `msiexec.exe`, a second try that is ended after 10 min too, and a service that is started
  whatever installs. The rest stays: the answer that an update is being installed
  ([below](#no-second-install-beside-one-that-runs-5379)), the record's 2 h, the longer time in which a stop
  can be the installer's, and the 3 h the staged package is kept.
- ⚠️ **It acts one release later.** The watcher is the outgoing release's, so an update INTO the first
  release that has this is still watched by the old one.
- **Not read on a real installer:** a step that runs with the rights of the person who installs, as in
  the per-user package; a rollback or a commit step that hangs; a process that is told to end and stays.

The pure half runs in the tests on every OS. What Windows Installer does when something of it is ended
is measured on the real one: `on_the_real_installer`
(`agents/roomlerd/src/post_install/stuck_install/on_windows_tests.rs`), with three small installers, in the
Windows unit lane. One of them has a program for a step, as the long steps of our own package are, between two
library steps. It never runs on a person's PC.

#### No second install beside one that runs (#5379)

A slow install runs while the device is online, so somebody can ask for an update meanwhile. Another
`msiexec` would end with 1618 at once, and its watcher would write over the first one's record. The
`update-attempt` marker keeps the timer and a push from it for 10 min, and nobody else. So now an install
of ours counts as at work, without a limit in time, while the newest record is `InProgress` AND Windows Installer runs an install (`our_install`,
`agents/roomlerd/src/post_install/failed_lately.rs`):

| Who asks | What happens |
|---|---|
| the timer, and the check after a long outage | they wait, and look again in 2 min |
| an operator's push | it waits, and the device answers `waiting`, for `an install of this daemon's own is in flight`. It goes on when that is over |
| a person: `self-update`, or the desktop app | nothing is started, and they read which release is being installed and since when. A process without administrator rights asks the service, whose answer has a hold in the state `installing` (§11). One with them reads the service's record itself |
| a daemon that goes back to the release before, after a crash loop | it does not ask. On Windows that starts no installer today, because neither MSI installs an older release over a newer one (`ROLLBACK_CAN_DOWNGRADE`, #3289) |

- Off Windows nothing changes: an install there is over before the daemon is asked again.
- With `ROOMLERD_UPDATE_DEADLINE=0` a push and the timer install over it, as they do over every other
  reason to wait.
- ⚠️ An install by a `self-update` in another account's session has its record in that account's folder,
  where the service does not look. Then the second one ends with 1618, as before.

## 4. The eight words

The daemon reports the record as `NodeStatus.last_install`
(`crates/localapi/src/lib.rs:510`), a `LastInstallStatus` (`:644`) whose
`status` is one of eight words — the six a record can hold, spelled exactly
as the file and the watcher's `post-install verdict:` stdout line spell them so
one grep finds all three surfaces (locked by
`install_status_words_match_the_file_spelling`), plus two only the reader can
say:

| Word | Meaning | `roomler status` says | Startup log |
|---|---|---|---|
| `Absent` | no record: this daemon's updater has installed nothing yet, or the record sits in another process role's log dir (`path` says where this one looked, §5) | `none recorded — no update has left a record here yet` | INFO |
| `InProgress`, younger than 25 min (Windows: 2 h) | the watcher is still at work (Windows: waiting on msiexec, which it does for up to 55 min while the service runs, or settling the service) | `in progress — agent-v0.4.172 started 17s ago; the post-install watcher has not reported yet` | INFO |
| `InProgress`, older | an install that **never reported**: the watcher was killed before it could write a verdict. The bug FR-67 was opened on | `NEVER REPORTED — agent-v0.4.16 started 3d ago and no verdict followed: the watcher was killed before it could write one (<path>)` | **WARN** |
| `SucceededVerified` | the new binary answers the expected tag: by the watcher's probe after an installer that went through (0, 3010, 1641) or was gone before its exit could be read, or, when the watcher left nothing, by the next daemon being that version (`docs/remote-control.md` §19.2) | `ok — agent-v0.4.172 installed 2h ago, verified: roomlerd 0.4.172` — and `— but this daemon runs 0.4.171` when the record is for a newer release than the one running: this daemon never restarted onto it, or somebody put an older one in by hand since | INFO |
| `SucceededUnverified` | the installer went through, the version probe did not confirm it. After `sudo roomlerd self-update` on macOS the 0 is a stand-in: that watcher does not read the installer's exit. The update helper does | `UNVERIFIED — … the installer exited 0 but the version probe did not confirm it (<note>)` | WARN |
| `InstallerFailed` | the installer exited with anything else, or it was gone before its exit could be read and the expected version is not on disk: `installer_exit_code` is then null, never a stand-in 0 | `FAILED — … the installer exited 1603 (<note>)`, or `exited with no code`; and `; this daemon runs 0.4.172 all the same` where the release it names is the one running, as after a Mac's package whose script failed with the new program in place | WARN |
| `Timeout` | the installer did not exit within the watcher's budget (Windows: nor did the second try, or there could be none; the note says which, §3) | `TIMED OUT — … (<note>)` | WARN |
| `WatcherStopped` | nothing wrote a verdict in the watcher's whole life, and the daemon that settled the record is not the version it was for (#3302) | `WATCHER STOPPED — agent-v0.4.172 started 3d ago: <note>` | WARN |
| `Unreadable` | a file is there and does not parse; `note` carries the error chain | `record UNREADABLE — <error> (<path>)` | WARN |

**A record older than the version that runs does not say how this version came (#3808).** A
later install left no record then: one by hand, or one a Mac's update helper made before it kept
any. `roomler status` says `none recorded for 0.4.217 — the newest record here is about an older
release, so it does not say how this one was installed` (`last_install_line`,
`agents/roomler-cli/src/localclient.rs`), and quotes no `ok` of that release. Every other verdict
follows the sentence (`That record: FAILED — agent-v0.4.216 2m ago: the installer exited 1603
(…)`): it may be of a step down that failed, an older release somebody pushed or a rollback, and
the person at the machine reads that nowhere else. A record that is still `InProgress` keeps its own
sentence: its verdict never came, whatever was installed since. `--json` and the caps carry the
record as it is.

**A held file on Windows is `SucceededUnverified` with exit 3010 (#5122).** The new product is
registered, and `roomlerd.exe` is the old one until the program that holds it lets go or Windows
restarts. The updater's later checks add what they wait for to that record's `note`
(`note_on_last_install`, `agents/roomlerd/src/post_install.rs`), once, and leave the word as it is, so
the devices page shows what it showed and `roomler status` on the device gives the reason. What the
checks do is in
[installation.md](installation.md#a-program-that-holds-our-file-through-the-update-5122).

That line is `LastInstallStatus::STALE_AFTER_SECS` (`crates/localapi/src/lib.rs:722`), 25 min and on
Windows 2 h: the watcher has 10 min on the installer, and on Windows up to 112 min with all of §3's steps,
and writes its verdict then. What follows is bounded too, 2 min settling the
service and about 16 more when the install left none, or 10 when it left the
wrong mode (§3), but the verdict is on disk before it, so no watcher writes one for an `InProgress` older than
that (`never_reported`, `:732`).

> ⚠️ **Three states must stay apart, and they do by construction.** A daemon
> that predates the field sends no `last_install` key, and the CLI prints
> **nothing** — silence is never read as "never updated". A daemon with no
> record says `Absent`. A record whose verdict never came says `InProgress`
> and, once stale, `NEVER REPORTED`. Folding any two of these into one
> "nothing to show" recreates the original bug one layer up: an operator
> would read a frozen record as a quiet host. Since #3302 a healthy daemon
> settles a frozen record, so `NEVER REPORTED` lasts only until that daemon
> reaches its clean-run threshold. The split is pinned by
> `summarize_keeps_absent_and_in_progress_apart` (daemon) and
> `absent_never_reported_and_in_progress_are_three_sentences` (CLI).

## 5. Who reads it, and from which process

The reader has to look where the watcher wrote. On every platform's plain
daemon that is the reader's own `<log_dir>`. It reads two places
(`post_install::last_install_status`, `post_install.rs:2540`, through
`outcome_paths`, #3302): its own `<log_dir>` first, then its account's
profile data dir. It reports the record written last, and `path` names that
record's file. On a Mac the machine's record speaks before both (#3808, below). Two topologies split roles:

- **Windows perMachine host — an SCM service plus a console-session worker.**
  The SCM host (`roomlerd service-run`, session 0, SYSTEM) spawns a worker in
  the console session (`roomlerd run --supervisor scm`, session 1). The
  **worker** runs the signaling loop, the updater — and so the watcher — and
  the LocalAPI `roomler status` reaches, so the record is in the worker's
  account's `%LOCALAPPDATA%…\logs`. Which account is the install mode's
  (`docs/installation.md` §Windows): the **signed-in user** on an attended
  install, **LocalSystem** under SystemContext — `WorkerRole` classifies the
  worker's own token, and only the S-1-5-18 SID is `SystemContext`
  (`agents/roomlerd/src/system_context/worker_role.rs:208`); `roomler status`
  shows the same fact as `privileged` (`process_is_privileged`,
  `agents/roomlerd/src/localapi_state.rs:527`), `service (per-user)` when it is
  false. The dev box is the attended case (`privileged: false`): the 0.4.172
  and 0.4.174 records sit under the signed-in user's profile, while the SYSTEM
  profile's copy is a July `InProgress` for `agent-v0.3.0-rc.183` — a watcher
  spawned under SYSTEM before the worker existed, frozen exactly the way P3
  would report as `NEVER REPORTED` had a SystemContext worker read it.
  ⚠️ **Under SystemContext the worker and its watcher log apart.** The
  worker takes the `service-logs` role (S1b,
  `agents/roomlerd/src/app.rs:1973`). The watcher it spawns has none and
  writes the record into SYSTEM's profile. Read on a per-machine guest, a
  real self-update from candidate 0.4.220 to 0.4.221 left the record
  `InProgress` in SYSTEM's profile past the clean-run threshold, with no
  record in `service-logs`. So a reader of its own `<log_dir>` alone answers
  `none recorded` after every update. Reading both, candidate 0.4.223 settled
  that record, and `roomler status` read `ok` with `path` in SYSTEM's profile
  (§7). The SCM host reads nothing: it spawns no watcher, and `roomler status`
  reaches the worker.
- **A Mac, on every shape (#3808).** The root update helper (`com.roomler.update`)
  installs every update, one package for both halves, and neither half's
  `<log_dir>` is a place for its record: root's is closed to the person, and
  root writes in nobody's home (FR-147). A per-user Mac has no root half to ask
  either. So root's installs go into the machine's record,
  `/var/db/roomler/last-install.json`, beside the release a device leaves alone
  (§10): only root can write there, and every account can read.
  - **Who writes it.** The helper, once, when `installer(8)` has ended: the verdict
    of the new program's own `--version`, or the installer's exit code
    (`helper_install_ended`, `agents/roomlerd/src/post_install/mac_record.rs`). It spawns no
    watcher, so there is no `InProgress` from it, and a helper that is ended
    first leaves the record of the install before. `sudo roomlerd self-update`
    has a watcher, which runs as root and writes the same file.
  - **Who reads it.** Both halves (`outcome_paths`). Where it is there, it speaks
    alone: every install that leaves a record leaves it there, so a half's own is an
    old one, whatever its file time says. Root reads nothing in a person's folder.
  - **Before the release with #3808** the helper recorded nothing, and the update TO
    that release is still the older helper's: the first record is of the update
    after it. Until then `roomler status` says that none is recorded (§4).
  - `with_machine_network` (`agents/roomlerd/src/person_socket.rs:299`) lends the
    per-user half the root half's **network** fields only, as before.

## 6. Reading it

Three surfaces, no SSH needed for any of them:

```text
$ roomler status
● mars
  node id     6a074fe5…
  version     0.4.172
  last update ok — agent-v0.4.172 installed 2h ago, verified: roomlerd 0.4.172
  mode        service (root)
  …
```

- **Over the control plane**, from anywhere: `roomler exec <device> -- roomler
  status` (fleet RPC, `docs/fleet-rpc.md`), or `roomler status --json` and read
  `.last_install`. The line sits right under `version` — the record and the
  binary it produced, together — and is printed only when the daemon reports
  the field (`print_status`, `agents/roomler-cli/src/localclient.rs:2579`;
  the sentence per word, `last_install_line`, `:3015`).
- **The startup log**: one line, always prefixed `last install:`, right after
  `agent starting` (`post_install::log_at_startup`, `post_install.rs:2618`,
  called from `run_cmd`, `agents/roomlerd/src/app.rs:4896`). `journalctl -u
  roomlerd -g "last install"`, `roomler logs --grep "last install"`, or the
  dashboard's log viewer, since WARN lines ride the centralized upload. The
  level is `startup_level`'s (`post_install.rs:2602`): the two quiet states and a watcher
  still at work are INFO; everything else is WARN.
- **The watcher's own line — a surface that ends at 0.4.176.** Written as
  the verdict lands: `post-install verdict: SucceededVerified (new binary at
  /usr/bin/roomlerd reports roomlerd 0.4.172)` on the watcher's stdout
  (`post_install_watch_cmd`, `app.rs:2982`), which journald captured on a
  systemd host, beside the watcher's `post-install watcher started` tracing
  line on its stderr. This is the line the P7 field log read on 2026-10-19
  and the rows of §7 read on 10-26; it was the only reader before P3.
  ⚠️ It is printed **after** the record is written, and until #2935 the print
  itself could kill the watcher: under `roomler exec … roomlerd self-update`
  the watcher inherited the exec's stdout pipe, the install closed it, and
  `println!` panicked (`failed printing to stdout: The pipe is being closed.
  (os error 232)`) — a panic log and a false crash report after a clean
  install, on every exec-driven Windows update (#2934; three on the dev box,
  10-25 → 10-26, each ~10 ms after its record). The record was complete every
  time, so P3's readers never saw it. #2935 (0.4.175+) writes the line without
  panicking; **#2943 (0.4.176+) then takes the watcher's stdio away
  altogether** — the same inherited pipe kept the exec's reader from EOF and
  made the outgoing worker overrun its stop budget — so `spawn_watcher` gives
  it `/dev/null` for all three on every platform (`without_caller_stdio`,
  `agents/roomlerd/src/updater.rs:3144`, called at `:3246`). From the first
  update a 0.4.176+ daemon spawns, the journal shows the daemon's own
  `post-install watcher spawned` line and nothing from the watcher; the
  verdict reaches the record file and P3's two readers, and nothing else.
  On Windows the watcher's own log also carries its `post-install service
  check` line (§3).
  As of 2026-10-26 17:32Z every watcher on the three fleet hosts was still a
  ≤0.4.175 daemon's (mars went 0.4.175 → 0.4.177 directly), so that end is
  read off the code, not yet observed.

## 7. What is field-verified, and what is not yet

| Date | Where | Read | Result |
|---|---|---|---|
| 2026-09-05 | three Ubuntu cluster nodes, 0.4.70, **before** P1/P2 | `last-install.json` | all `InProgress`: two for `agent-v0.4.16` (written 2026-08-29), one for `agent-v0.4.13` (08-28), ~54 releases stale |
| 2026-10-26 | mars, jupiter, zeus — systemd, `KillMode=control-group`, the `.deb` path, 0.4.172 | `last-install.json` + the unit's journal | every record `SucceededVerified` for `agent-v0.4.172`, `installer_exit_code 0`, `started_unix == finished_unix`, mtime = the journal's verdict line (22:39:17–26Z). On mars, **13 consecutive organic updates** (0.4.155 → 0.4.172) each logged `post-install watcher started … already_exited=true` → `post-install verdict: SucceededVerified`. Every one began with `rc:agent.update — operator-triggered self-update` → `new release available — spawning installer and exiting` → `update install: package installed bin="apt-get"`: the auto-update path through the daemon's own updater, not a foreground `roomlerd self-update` |
| 2026-10-26 | the dev box, Windows perMachine, attended (the worker as the signed-in user, `privileged: false`; first written up as "SystemContext" — corrected, §5), 0.4.172 | the worker's `last-install.json` | `SucceededVerified`, `started_unix` 1792967937 → `finished_unix` 1792967960: the Windows watcher **kept its 23 s wait** on msiexec and then settled the service (`note: … service Roomler: running (0 starts; seen Running)`). The Windows path is as it was. Beside it, `panic-30080-1792967976.log`: the #2934 stdout panic, 16 s after the verdict, once the record was complete |
| 2026-10-26, 09:40Z | mars, jupiter, zeus again, now on **0.4.174** | `roomler exec <host> -- cat …/last-install.json`, `stat`, `journalctl -u roomlerd -g post-install` | every record `SucceededVerified` for `agent-v0.4.174`, `installer_exit_code 0`, `started_unix == finished_unix` (1793005414 · 1793005401 · 1793005402), mtime = the journal's verdict line (09:03:34Z · 09:03:21Z · 09:03:22Z). Each host took **two** more organic updates since the row above: 0.4.173 at 02:39Z and 0.4.174 at 09:03Z, each `spawning installer and exiting` → `package installed bin="apt-get"` → `watcher started … already_exited=true` → `SucceededVerified`. ⚠️ The 0.4.173 one had **no `rc:agent.update` push at all** on mars (its pushes: 10-25 22:39Z, 10-26 07:35Z and 09:03Z) — the daemon's own poll, the purest form of the auto-update path. mars: **15 of 15** since 0.4.155 |
| 2026-10-26, 08:01Z | the dev box again, on 0.4.174 | the worker's `last-install.json` + the logs dir | `SucceededVerified` for `agent-v0.4.174`, `started_unix` 1793001660 → `finished_unix` 1793001677 (17 s on msiexec), `note: … service Roomler: running (0 starts; seen Running)`, the file written at 1793001692 once the service had settled — and `panic-58744-1793001692.log` in the same second: `failed printing to stdout: The pipe is being closed. (os error 232)` at `std/src/io/stdio.rs:1165`, the #2934 signature, after the record. Neither 0.4.173 nor 0.4.174 carries #2935 (merged 09:27Z, after the 0.4.174 tag) |
| 2026-10-26, 09:55Z | the dev box's released 0.4.174 daemon (pre-P3), read by the branch's CLI | `roomler status`, `roomler status --json` | no `last update` line, no `last_install` key: a daemon that predates the field is **silent**, never `none recorded` — the third state of §4's callout, on a live daemon |
| 2026-10-26, 23:20Z | mars, jupiter, zeus, now on **0.4.177** | the same files + the journal over `roomler exec` | every record `SucceededVerified` for `agent-v0.4.177`, `started_unix == finished_unix` (1793035976 · 1793035969 · 1793035969), mtime = the journal's verdict line (17:32:56Z · 17:32:49Z · 17:32:49Z). Two more organic updates each since the 0.4.174 row — 0.4.175 at 13:03Z and 0.4.177 at 17:32Z; mars and zeus **skipped 0.4.176** (`current=0.4.175 latest=agent-v0.4.177`; jupiter's journal not read) — each `spawning installer and exiting` → `package installed bin="apt-get"` → `watcher started … already_exited=true` → the verdict. mars: **17 of 17** since 0.4.155. ⚠️ Every watcher so far was a ≤0.4.175 daemon's, so the journal still carries its lines; §6 says why it will not from 0.4.176 on |
| 2026-10-26, 15:34Z | the dev box, on **0.4.177** | the worker's `last-install.json` + the logs dir | `SucceededVerified` for `agent-v0.4.177`, `started_unix 1793028879 → finished_unix 1793028892` (13 s on msiexec), the service settled — and **no panic log beside it**, the first Windows record this FR has read without one: the watcher was the 0.4.175 daemon's (the box went 0.4.175 → 0.4.177 directly), and 0.4.175 is the first release with #2935. #2943 (0.4.176+) goes further and gives the watcher no stdio at all, §6 |
| 2026-11-03 | a Win11 guest, per-user, a standard user at the console; candidate 0.4.223 (#2924 with #3345 and the `WatcherStopped` word), after a self-update from 0.4.221 | `roomler status`, `--json`, the startup line | the watcher's own verdict: `ok — agent-v0.4.223 installed 6m ago, verified: roomlerd 0.4.223`, INFO. An hour-old `InProgress` for the running version, written by hand: `NEVER REPORTED`, WARN, and after the clean-run threshold the daemon settled it to `ok`. A two-hour-old `InProgress` for another release: `WATCHER STOPPED`, WARN. The record deleted: `none recorded`, INFO. `--json` carried `last_install` with `path` in every state |
| 2026-11-03 | a Win11 guest, per-machine SystemContext; released 0.4.197 updated itself to candidate 0.4.223 | the startup line; `roomler status`, elevated | 0.4.197's watcher was stopped before its verdict. The new daemon logged `last install: in progress` at its start and settled the record at its threshold, and `roomler status` read `ok — agent-v0.4.223 installed 6m ago, verified: roomlerd 0.4.223` with `path` in SYSTEM's profile (§5) |
| 2026-11-03 | an Ubuntu guest, a root `.deb` daemon under systemd, candidate 0.4.223 installed by hand | `roomler status`, `journalctl -u roomlerd` | `none recorded` with no record, INFO; `NEVER REPORTED` for an hour-old `InProgress`, WARN. A crash loop rolled the device back to 0.4.197 on a real `dpkg` downgrade, and the candidate went in again by hand: `ok — agent-v0.4.197 installed 4m ago, verified: roomlerd 0.4.197 — but this daemon runs 0.4.223`, from the record the rollback's own watcher wrote. `none recorded` after the delete |
| 2026-11-23 | a Win11 guest, the per-Machine service install; released 0.4.232 updating itself to 0.4.233 from a local feed (#4302) | a process sampler at 250 ms (start, parent, console host, exit code) and the installer's verbose log | the upgrade's second Restart Manager session logged "Successfully shut down all applications that held files in use" at 03:21:09.782Z, and the staged watcher exited 8 ms later with `0xC000013A`, 1.88 s after it started, with no verdict: the record stayed `InProgress`. The old daemon processes had exited `0x0` 0.8 s before, no `taskkill`, `sc` or `net` ran in the window, and the console host stayed up until the installer finished. Restart Manager's own event naming the process was not captured ([the read](https://github.com/gjovanov/roomler-ai/issues/4302#issuecomment-7091434679)) |
| 2026-11-23 | a Win11 guest, the per-Machine service install; released 0.4.233 updating itself to candidate 0.4.305 from a local feed (#4302, RED) | the same sampler, Restart Manager's events and the installer's verbose log, then the record past the new daemon's clean-run mark | 0.4.233's watcher shared its parent's console host. The removal's Restart Manager session named it in event 10002 (application type console), the installer logged "Successfully shut down all applications that held files in use" at 09:44:04.129Z, and the watcher exited `0xC000013A` 8 ms later, 2.16 s after it started, with no verdict. The record stayed `InProgress` until the 0.4.305 daemon settled it at its clean-run mark: "the watcher left no verdict" ([the cells](https://github.com/gjovanov/roomler-ai/issues/4302#issuecomment-7099732479)) |
| 2026-11-23 | the same guest; candidate 0.4.305 updating itself to candidate 0.4.306 (#4302, GREEN) | the same reads | the watcher had a console host of its own, started 7 ms after it; the removal's Restart Manager session shut nothing down, and no event named it. It outlived the old worker and the installer, wrote `SucceededVerified` (exit code 0, `roomlerd 0.4.306`) with its `watcher` field, ran its service check (`verdict=running starts=0`) and exited 0 after 21.3 s. The 0.4.306 daemon settled nothing at its clean-run mark |
| 2026-11-23 | the same guest; candidate 0.4.306 updating itself to candidate 0.4.307, the service stopped by a task on the installer's success event, MsiInstaller 1033 (#4302, GREEN) | the same reads, the service's states and process creation | the watcher saw the service Running, StopPending and Stopped, logged "the service is STOPPED after the install - starting it" 2.5 s into its check, and the service's new process was created 1 ms later. It saw it Running (`verdict=running starts=1`), wrote the start into the record's note and exited 0 after 24.3 s. The stop task ran one stop, the service manager logged no failure or recovery event, and the 0.4.307 daemon the watcher started read its verdict 1.3 s later |
| — | the release that carries P3 — none yet: 0.4.198, the newest at this writing, predates #2924, and the three rows above are candidates | `roomler exec <host> -- roomler status`, `journalctl -g "last install"` | **owed**: the `last update` line and the startup line on a fleet host; then a synthetic stale `InProgress` and a deleted record on one host, to read `NEVER REPORTED` and `none recorded` apart in the field |
| — | the release after the first one with #3808, on a Mac the root update helper updates to it | `roomler status` as the person, and `sudo roomler status` | **owed**: both read `ok — agent-v… installed … ago, verified: …` for the release that runs, from `/var/db/roomler/last-install.json`. On the update to the first release with #3808 both read `none recorded`, or `none recorded for …` where the person's half still has a record of its own |
| — | the release that carries P5 (#4534) — none yet | the devices page, and `capabilities` in the org's device list | **owed**: a verified install with no marker; on a Windows host, the `updating` marker of the first hello after an update gone a beat after the verdict lands. #3332's cells: a Win11 SystemContext guest whose worker is force-ended three times in 10 min reads `crash loop: <version>` with its presence still online, and a newer release run 5 min clean drops it; a root `.deb` guest killed three times reads `rolled back to <version>` until the promotion clears it (the build it rolls back to must carry P5 too, or nothing reports); a row on the current release with no word shows no marker |

## 8. The fleet answer (P5)

Built 2026-11-27 (#4534), with #3332's crash word beside it. The daemon stamps
two words into its caps at every announcement, the server stores them with the
caps, and every device row the org's device list serves carries them, so "did
this update succeed on each host" needs no SSH (two more came later the same way,
`held_release` in §10 and `held_file` in §11):

- `last_install`: this doc's verdict (§4), as the daemon's own reader reads
  the record (§5).
- `crash_health`: the crash ladder's state on the host
  (`docs/remote-control.md` §19.3): crashes inside the current window, and
  whether it rolled back or could not.

```mermaid
sequenceDiagram
    participant R as health-words refresher (a thread of the daemon)
    participant L as the signalling loop
    participant S as the server
    participant UI as the devices page
    R->>R: every 30 s, and at once after a clean-run promotion or a settle, read last-install.json, the crash ladder in the config and the attention sentinels
    R->>R: keep two words in a cache, never a path or a note
    L->>R: current(), a clone of the cache, no file read
    L->>S: rc:agent.hello, its caps stamped by stub_caps
    S->>S: update_hello stores the caps
    loop every heartbeat
        L->>R: current()
        alt a word changed since the last announcement
            L->>S: the heartbeat re-announces the caps
            S->>S: update_capabilities replaces the stored caps whole
        end
    end
    UI->>S: GET the org's devices
    S-->>UI: capabilities.last_install and capabilities.crash_health, as stored
    Note over UI: a marker beside presence, never instead of it
```

**`last_install`** (`LastInstallWord`, `crates/remote_control/src/models.rs:2235`;
the field, `:483`):

| Field | What it says | From |
|---|---|---|
| `status` | one of §4's eight words, spelled as there (`LastInstallWord::STATUSES`). A word the reader does not know goes out as `Unreadable` | `LastInstallStatus.status` |
| `never_reported` | `true` for an `InProgress` older than 25 min, 2 h on Windows (§4), absent otherwise | `LastInstallStatus::never_reported` |
| `expected_version` | the release the install was for (`agent-v0.4.240`) | the record |
| `new_binary_version` | what the new binary answered, its last word (`0.4.240`) | the record's version probe |
| `started_unix`, `finished_unix` | unix seconds | the record |

**`crash_health`** (`CrashHealth`, `crates/remote_control/src/models.rs:2305`; the field, `:493`): `crashes`
inside the window (0 once the last crash is older), `window_secs` (600),
`last_crash_unix` while there are crashes in the window, `accused_version` with
`rollback_failed`, `last_known_good`. Its `state`, the first that holds
(`crash_health_from`, `agents/roomlerd/src/health_words.rs:234`):

| `state` | When | The device's marker |
|---|---|---|
| `rollback_failed` | an attention sentinel `rollback_failed` accuses the running build, by FR-53's rule (`notify::rollback_accuses`, `crates/agent-core/src/notify.rs:274`). Windows raises it whenever the ladder trips, since its installer cannot go back; Linux and macOS when the rollback's install could not run (`docs/remote-control.md` §19.3) | `crash loop: 0.4.240`, red |
| `rolled_back` | the ladder's `rollback_attempted` is set **and** the running build is its `last_known_good_version` | `rolled back to 0.4.239`, amber |
| `crashing` | crashes inside the window: the ladder's `crash_count`, while its last crash is at most `CRASH_WINDOW_SECS` (10 min) old | `2 crashes in 10 min`, amber |
| `ok` | none of these | none |

Every version goes out only if it reads as one (`version_word`,
`health_words.rs:310`: at most 64 bytes, a digit first once an `agent-v` or a
`v` is taken off, then letters, digits and `.+_-`), and is left out otherwise.
A record's `note` and `path` and a sentinel's message never leave the device:
caps are stored on the server and shown to the org's admins, and a local path
can name a person.

- ⚠️ **Three states stay apart, as in §4.** No key: an agent older than the
  words, or one whose first read has not landed, and the row shows nothing new.
  Nothing to report (`Absent`, `ok`): no marker. Something to report: a marker.
  A word the page does not know shows nothing, as an unrecognised `update_mode`
  does, so a newer agent's word never puts a marker on a healthy device
  (`the_health_words_decode_absent_unknown_and_short` on the wire,
  `ui/src/__tests__/utils/deviceHealth.spec.ts` on the page).
- ⚠️ **The signalling loop never reads a record** (#3439's rule). The
  refresher is a thread of its own (`health_words::start`,
  `health_words.rs:95`, started by `run_cmd` once enrolled,
  `agents/roomlerd/src/app.rs:5849`), and the hello and the heartbeat read only
  its cache (`Announcer::now`, `agents/roomlerd/src/signaling.rs:9350`).
  `start` waits up to 2 s for the first read (`FIRST_READ_WAIT`,
  `health_words.rs:43`), before the loop connects; a hello sent before it
  landed carries neither word, and the first beat after it re-announces.
- ⚠️ **Stamped in `stub_caps`, as P7's `update_mode` is**
  (`signaling.rs:9588`, `:9589`). A heartbeat that re-announces replaces the
  stored caps whole (`AgentDao::update_capabilities`,
  `crates/services/src/dao/agent.rs:662`), so a word stamped in the hello alone
  would be erased at the first re-announce. The same beat gives §3's Windows
  case its re-announce: it compares what it read with what it last announced,
  `Announced` whole (`if now == last.0`, `signaling.rs:9547`), so the
  `InProgress` of the first hello after an update is replaced on the first beat
  after the verdict lands: within the refresher's 30 s, or at once, since the
  settle asks for a read (`refresh_soon`, `app.rs:6316`).
- ⚠️ **`rolled_back` compares like for like.** `last_known_good_version` is
  written only by the clean-run promotion (`record_clean_run_at`,
  `crates/agent-core/src/config.rs:2760`), from the running daemon's own
  `CARGO_PKG_VERSION`, so the raw stored string, trimmed, is compared with the
  running version: never a parsed version, never the shown form. The mark
  alone says nothing, because it is saved before the rollback runs and a
  daemon still on the accused build holds it too
  (`rolled_back_needs_the_last_known_good_running_not_the_mark_alone`). Five
  minutes into a clean run the promotion resets the count and the mark, and
  asks for a read (`app.rs:1263`), and the word goes back to `ok`.
- **Host-wide.** One daemon, one updater, one ladder: every org's connection
  of a multi-org device announces the same two words.
- **The devices page** (`docs/ui.md`, the "needs a person" chips): the install
  marker (`installChip`, `ui/src/utils/deviceHealth.ts:136`) for an install at
  work, one that never reported, or a verdict short of verified; the crash
  marker (`crashChip`, `:210`), whose tap opens the device's crash reports with
  the word's meaning at their top (`AgentCrashesDialog.vue`). A verified
  install shows no marker. Its sentence (`installSentence`, `:93`) is in the
  version's title and in a card's Details.
- The server has no code of its own for either word: the hello and the
  heartbeat store the parsed caps (`update_hello`,
  `crates/services/src/dao/agent.rs:683`), and the
  device list serves them as stored (`caps_as_served`,
  `crates/modules/fleet/src/agent.rs:3149`, which takes out `gui_worker`
  alone). A word only reaches a row because `AgentCaps` declares it: the parse
  drops a key the struct does not know
  (`the_caps_keep_the_install_verdict_and_the_crash_health`).

## 9. Not built

- **P4 — macOS.** `com.roomler.update` sets no `AbandonProcessGroup`, so launchd
  may reap what the helper leaves behind. The helper spawns no watcher: it waits
  for the installer and, since #3808, writes the record itself (§5).
- **P6 — a transient systemd unit**, only if P1 leaves a measurable race. The
  10-26 reads say it does not on the `.deb` path: 17 of 17 on one host, and
  the last four on each of three.

## 10. The release a device leaves alone (#5125, #3346)

A release whose install fails on a device, or that the device rolled back from in a
crash loop, used to be taken again at every check for as long as it was the newest: an
outage every 4 h on Windows, and on Linux the same crash loop again after every
rollback. Now the device keeps a short list of the releases it leaves alone, one record
each (`agents/roomlerd/src/held_release.rs`), and everything that installs the newest
release asks it first. A push that waits for live work asks it again right before its
download.

```mermaid
flowchart TD
    C["a check: the timer, a push that names no version,<br/>self-update, the root update helper"] --> N{"is the newest release<br/>newer than this daemon?"}
    N -->|no| OK["up to date"]
    N -->|yes| R{"does a record hold<br/>exactly this release?"}
    R -->|no| I["install it"]
    R -->|yes| L["leave it alone, and say why"]
    P["a push that pins exactly it,<br/>or self-update --retry-held"] --> I
    I -->|"it went in, or it is found running"| G["its record goes, and those of older releases"]
    I -->|"its installer ran and failed"| T["count the try: held from the second on"]
    B["a crash loop rolls the device back from it"] --> H["held at once"]
```

- ⚠️ **It is not a held file** (#5122, `docs/installation.md`): there the release IS
  installed and one file waits. That is no failure, counts nothing, and keeps its own rule,
  which is asked first.
- ⚠️ **A record matches one version, by equality.** Only the newest release is ever offered,
  so the next one always installs, and no content of the file can stop updates for good. A
  file that is missing, torn or over 32 KiB holds nothing. One entry that says nothing (no
  version, no cause) holds nothing either, and costs the others nothing. A cause that only a
  later daemon knows holds, and its word stays in the file: the device can have gone back from
  that daemon to this one.
- The clean-run promotion does not touch it. The build the device went back to runs clean,
  and that is no verdict on the one it left.
- Who has to do something also differs: nobody here, somebody at that device there
  ([§11](#11-a-release-that-is-installed-and-waits-for-its-file-5132)).
- ⚠️ **What happens with one release never touches the record of another.** A release that
  is pulled makes an older one the newest again. With one record for all, a newer release
  that failed once and was pulled gave the held one its tries back, and so did a failed pin
  on an older one. A rollback whose installer did not start takes back its own entry alone.
- The file keeps the newest 8 (`KEPT`). An entry past the first matters only once every
  release above it was pulled, so 8 is far more than one device should ever meet, and still
  a file a person reads at a glance. The release that just failed always stays in it.
- The record has no digest. **A release that is pulled and published again under the same
  version stays held**; a pin on it or `roomlerd self-update --retry-held` is the way out,
  and so is the next version.

**What counts as a failed install** (`msi_try_counts`, `dpkg_refused`):

| Platform | Counts | Does not count |
|---|---|---|
| Windows | exit 1603, in the first run or the second try; neither the run nor its second try over in its time (§3) | 1618 (another install runs), 1602 and a declined prompt, every other code, no exit code read, a wait that failed, `WatcherStopped`; 3010 and a held file, which are installs; a download, digest or signature error, which starts no installer |
| Linux, root | `dpkg -i` that ran as root and exited 1 | dpkg's 2 (its lock or database), an `apt-get`, `pkexec` or `sudo` code, which does not say which it was; a tarball install's error |
| macOS, the root update helper | `installer(8)` that ended with a code other than 0 | an end by a signal; `sudo roomlerd self-update`, whose watcher reads no exit code there |

`WatcherStopped` is not counted because nobody saw how that install ended: a restart of
Windows in the middle of a good one reads the same.

⚠️ **One loop remains.** An MSI that Windows Installer refuses so fast that the watcher reads
no exit code (`verdict_with_no_exit_code`) counts nothing, so it is tried at every check for
as long as it is the newest release; it replaced nothing by then, and each try is short.

**What holds a release at once** is that this device left it, and the record says how:
`rolled_back` where the daemon itself went back from a crash loop, `put_back` where the root
update helper found an older release in the place of the one it had put in.

**Where the file is.** `held-release.json`, with the account the updater runs as:

| Who updates | Keeps its record in | Reads |
|---|---|---|
| Windows, SYSTEM or an administrator, a per-Machine install | `%ProgramData%\roomler\roomler\updates\` | that one, and only where nobody but SYSTEM and administrators can change it. They alone can read it too: each write seals the file and its folder, which holds nothing else |
| Windows, a person (an attended worker, a per-user install) | the person's `%LOCALAPPDATA%\roomler\roomler\data\` | that one. ⚠️ On a per-Machine install it **cannot read the machine's beside it**, and says so (below) |
| Linux and macOS, root: the system daemon, the update helper | `/var/lib/roomler/`, `/var/db/roomler/` on a Mac | that one, and only where root alone can change it |
| Linux and macOS, a person's daemon | its own data folder | that one, and root's beside it |

The write, and a read, are tried three times over 50 ms, as `last-install.json` is (#4302): a
scanner that has the file open for a moment would otherwise cost a counted failure. A failed
install and a rollback are told once, so while the file is in use (Windows) they go on trying
for up to 2.5 s (`PATIENCE`): in the watcher once the installer is done, and in a daemon about
to go back, off its runtime's threads. A check, the health words and the start never wait so long.
⚠️ **Where the read is still refused then** (a Windows sharing violation), nothing is written
over the file: the write could still get through, and would drop every hold that could not be
read. That one failed install or rollback is then not counted, and the log says which. A file
that IS read and is no record is replaced at the next write.

A process that installs for the whole machine takes **no hold** from a file a person can
write, so nobody without the right to it can stop a machine's updates. On an attended
per-Machine host each account that signs in therefore counts for itself, and a release that
fails there gets at most two tries an account. The other way round a person does have a say:
`self-update --retry-held`, and the file it leaves for the root helper, are somebody at the
device asking for that release once more. That file names no release, and the installer still
takes the feed's newest one alone, with every check it always makes.

⚠️ **An account that cannot read the machine's file does not know what the service leaves
alone**, and says so. That is every account but an administrator's elevated one, on any
per-Machine Windows host whose service has kept a record, or that Setup enrolled:
`self-update` and `--check-only` never answer a plain "Update available" or "Up to date"
there (`updater::check_says`). The service's own log and the devices page
have the answer.

**The root update helper** (FR-96, FR-151) goes by root's record. A per-user daemon that
rolls back with `pkexec` or `sudo` keeps its record in its own folder, which root does not
read. So the helper notes what it installed itself; where an older release is installed when
it next starts, somebody put that back, and the noted one is held as `put_back`. A downgrade
by hand reads the same: the helper does not undo it, and the next release installs.

A pin on the newest release that is held back, or `--retry-held`, reaches the helper as one
more empty file beside its trigger (`try_again_path`); the helper still picks the release
itself, the feed's newest one. ⚠️ So a pin on an older release that is held back too does not
cross (`pins_the_held_release`): it is ignored there as every other pin is, and the log says
so. ⚠️ Where the newest held release was pulled, that goes the wrong way round: a pin on the
older held one, which the feed offers then, is ignored, and a pin on the pulled one makes the
helper try that older one, which nobody named. `--retry-held` on the device is the way there.
The rule for the ask is `helper_rule`:

- The ask has to be newer than all that is known of the held releases: the last failed try,
  and the time the device left one. A record from a time that is still to come says nothing
  about when it was, so a clock that was ahead then keeps no ask out. An ask dated later than
  now is none: it would be newer than every try that follows it.
- It is judged by the records from before this run. The hold that a run notes for a person's
  own rollback is older than an ask that woke that run.
- Whatever lies at that path goes at every run that looks for a release, also a folder or a
  link that somebody else put there, so an ask never answers for a later release and never
  keeps the next one out. A run that ends before it looks (opted out, an install in the last
  five minutes, on Linux a system install that updates itself, on a Mac also a stop) leaves
  it, and so does a Mac's helper that waits for live work. The next run judges it by its time.
  An ask that is made while a Mac's helper looks is left for the next run too
  (`take_ask_known_to`); an install that this run then makes answers it.
- ⚠️ **An ask is good for one run, also for one that could not reach the feed** or whose
  download failed. The helper's log says that the ask is used up; `--retry-held` asks again.

**When a record goes.** At the install of that release or a newer one, or when the device is
found running one: at the daemon's start, and again after its clean run. Records of newer
releases stay. ⚠️ Not while Windows Installer is at work. An upgrade that fails starts the new release's service for a
moment before its rollback, and clearing the record then would forget the failures so far at
every try.

**Who says it.**

- `roomlerd self-update` and `--check-only`: `… 0.4.256 is held back: its install failed 2
  times on this device. A newer release is not held back; to try this one all the same, run
  `roomlerd self-update --retry-held` on this device`. No install is promised there, because a
  device with automatic updates off says the same.
- `last-install.json`'s note, and the daemon's log at each check.
- `capabilities.held_release` (`HeldRelease`: `version`, `cause`, `tries`, `since_unix`):
  the newest release the device holds back, stamped as §8's two words are. The devices page shows `0.4.256 held back` in place of
  `update failed` for that release, says that the next one installs by itself only where the
  device's `update_mode` is `self`, and the "Update all" dialog names such devices
  (`ui/src/utils/heldRelease.ts`).
- The answer to a push that names no version: the device ends it with the word `held_back`.
  The server refuses it before that, with the same `refused_code`, only while the newest
  release it knows is the held one. Where it knows none, it sends the push and the device
  answers. Neither says to push again.

⚠️ **The way out they name works on that device.** `roomlerd self-update --retry-held` on the
device always does: where a root helper installs, it asks the helper. A pin from the CLI does
not everywhere: a device whose root helper installs (a Mac, a per-user Linux install)
advertises no `update-wait` and is sent no pin from there. So the server names
`roomler update push <device> --pin 0.4.256` only where it would take that very push
(`update_push::target_refusal`), and the page, which has no pin, names the command alone.

An older server drops the caps' new field, sends the push and passes the device's word on.
An older page shows that word as it came, and a cause it does not know as "held back".

**Tests.** The rules are pure and run on every platform (`held_release_tests.rs`, `updater.rs`
from `a_held_release_is_left_alone_and_the_next_one_installs` on). installer-smoke publishes a
release whose install fails to the daemon's own updater (`scripts/installer-smoke/failed-release.ps1`):
two tries, then two checks that start no installer and leave the service's process as it was;
one more try when asked by name; a newer release that fails once and is pulled, after which
the first is still left alone; the same version published again, which only `--retry-held`
installs; and the next release, which installs by itself and ends the last record.
Owed in the field: a failed update on a Windows guest, a push that pins the held release and
installs it, and a rollback on Linux between two builds that both carry this.

## 11. A release that is installed and waits for its file (#5132)

On Windows another program can have `roomlerd.exe` open while an update runs. The update
then ends 3010: the release is installed, the service goes on with the old file, and the new
one goes in at the next restart of Windows, or at a check once the program let go
([installation.md](installation.md#a-program-that-holds-our-file-through-the-update-5122)). The
device used to say so only in `last-install.json`. A push was answered `dropped`, which the
page explained with a check that failed. A push that named the release ran the installer
again, for nothing but an outage. The desktop app offered the update again and again.

Now every place that a person reads says that the release is installed and what puts it in, and
nothing a person starts installs it again meanwhile.

| Where | What it says or does |
|---|---|
| the answer to a push | the word `waits_for_restart` with the installed version, beside `held_back` and `dropped`. The push ends, the service is not stopped |
| a push that names the release | looks first, as a check does (`left_to_a_restart`, `updater.rs`). Not where the release is held back (§10): that one is not installed, and naming it installs it. Where it names the version that runs and nothing waits, it stays the repair it was; while a newer release waits for its file, Windows Installer would refuse the older package after the service had stopped, so it starts nothing and says why |
| `capabilities.held_file` | `HeldFile`: `version`, and `file`, which is `held`, `free` or `unknown`. On every row of the org's list, whether or not anybody pushed, because the person who can restart that computer has to learn of it from somewhere |
| the devices page | the marker `0.4.256 waits for a restart` in place of `update unverified` and `not updating` for that release, the reason in its tooltip and in Details, and the devices named in the "Update all" dialog (`ui/src/utils/heldFile.ts`) |
| `roomlerd self-update` and `--check-only` | `Staying on 0.4.255: 0.4.256 is installed, but …`, and nothing is started |
| the desktop app | the same sentence, and the button reads **Restart Windows to finish**, disabled ([desktop-companion.md](desktop-companion.md#131-checking-for-updates-one-click-from-the-tray-2936)) |

**Who can tell that a file is held.** Only a process that may delete it (`held_files::hold`). The
service, its SystemContext worker and an administrator may. The worker of an attended install
runs as the signed-in person, and so do the desktop app and a plain `self-update`: Windows
refuses them the question, which used to read as "nobody holds it". That is now a third answer,
`unknown`, and who asked decides what it means:

| The file is | the timer | a push or `self-update` that names no release | a push that names it |
|---|---|---|---|
| held | leaves it | leaves it, and says why | leaves it, and says why |
| free | finishes the update, at most once in 24 h | the same | finishes it |
| unknown | tries, at most once in 24 h, as before | leaves it: a restart of Windows is the sure way | leaves it |

The look never waits for another program. Where a person's `self-update` or the app asks the daemon, it is
taken off the daemon's own threads, one at a time (`one_at_a_time`, `update_holds.rs`): a slow disk costs
the asker an answer and the daemon nothing. A check and a push look in the updater's own task.

**What is promised.** A free file is finished "at an update check within a day", because a finish that did
not help is tried again only after 24 h. On a device that does not update itself (`auto_update = false`,
or a package manager that does it) no check comes, so the device and the page name the restart alone.

**One reason a release.** A release that failed twice (§10) and is older than the one that waits, or the
same, is over with it: while one waits, the health words and the daemon's answer leave its record out
(`held_release::beside`).

**One question for both reasons.** `self-update` without administrator rights and the desktop app ask
the running daemon over the LocalAPI why it does not install a release (`update_holds`,
`agents/roomlerd/src/update_holds.rs`). The answer lists each such release with a state, `waits_for_restart` or
`held_back` (§10), and the sentence for a person. An install of ours that is at work is in it too,
`installing`, and holds every release ([§3](#no-second-install-beside-one-that-runs-5379)). On a SystemContext install the daemon is the
service, which may look at the file and read its own record. A person may not look at the file, and
Windows refuses them that record (§10).

- ⚠️ On an attended install that daemon runs as the same person. It knows its own record of a release
  held back, and of the file its answer stays `unknown`. Windows refuses it the machine's
  record too (§10), so its answer says that (`closed`), and `self-update` and the app add that
  sentence: a release may be held back there that they cannot name. A record that another program has
  open for the moment is not that: the daemon tries it again for up to about a second, and then
  answers nothing, as an older one does.
- ⚠️ An elevated `self-update` does not ask. It can look for itself, and a process that installs for the
  whole machine goes by nothing that a person's daemon says.
- On Linux and on a Mac nobody asks: a person can read root's record there.

**The push that met the held file.** Its own install ends 3010 and starts the old version again, so
that start cannot say `done`. It says `waits_for_restart` for the push once the health words
have read that the installed release is the one the push brought: the read is at most half a minute
old and the word leaves with a beat, every 30 s, so within about a minute, and only while the push's record is less than an hour old. Without that the page would wait for a word
that never comes.

**The server refuses nothing.** The file can be let go at any moment, and only the device can
look, so a push goes through and the device answers it or finishes the update.

**Older ends.**

| Older | What happens |
|---|---|
| page | shows the push's word as it came: `update: waits_for_restart` |
| server | drops the caps' new field and passes the push's word on |
| device | answers `dropped`, as before |
| daemon under a newer desktop app or `self-update` | does not know the question. The app does as it did, and `self-update` adds that this account cannot read which releases the service leaves alone |
| desktop app or `self-update` under a newer daemon | reads the answer without `closed` and shows what it showed |

**Limits.** The sentence cannot name the program: Windows tells which one it is only to Restart
Manager and to an administrator. A device whose `roomlerd.exe` is from before this says nothing new
until it runs a release that has it, so the first update that brings it may still wait in silence.

**Tests.** The table above is pure and runs on every platform (`held_files.rs`), and so are the
push's look and its answer after the restart (`updater.rs`, from
`a_push_that_names_the_installed_release_starts_nothing_over_a_held_file` on), the daemon's
answer (`update_holds.rs`), the app's card for each of the two reasons and for an older daemon
(`agents/roomler-desktop/src/commands.rs`) and the page's words. So are the connections: the
question over the socket's own serving loop with the daemon's real state, the health word, the push's
start and the start after it, and the app's ask before an install. installer-smoke holds
the file with a program of its own, and asks as an administrator and as a plain user, that user once
with no daemon and once over the real pipe of a running service
(`scripts/installer-smoke/held-file.ps1`). Owed in the field: a push, a push that names the
release and the desktop app on a Windows guest, for both reasons.
