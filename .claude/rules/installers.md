---
paths:
  - "agents/roomler-setup/**"
  - "crates/roomler-setup-core/**"
  - "agents/roomlerd/packaging/**"
  - "agents/roomlerd/wix/**"
  - "agents/roomlerd/wix-perMachine/**"
  - "agents/roomler-desktop/packaging/**"
  - "crates/modules/fleet/src/setup_release.rs"
  - "crates/modules/fleet/src/agent_release.rs"
  - "agents/roomlerd/Cargo.toml"
  - "agents/roomlerd/src/updater.rs"
  - "agents/roomlerd/src/held_release.rs"
  - "agents/roomlerd/src/win_service/boot_ops.rs"
  - "agents/roomlerd/src/win_service/boot_ops/**"
  - "agents/roomler-msi-ca/**"
  - "crates/boot-ops/**"
  - "crates/no-wait/**"
  - "agents/roomlerd/src/post_install.rs"
  - "agents/roomlerd/src/post_install/**"
  - "agents/roomler-desktop/Cargo.toml"
  - "scripts/install.sh"
  - "scripts/deb-bare-check.sh"
---

# Installation and packaging

<!-- Moved from CLAUDE.md on 2026-10-28 (verbatim then; re-worded on 2026-12-12 into one rule a bullet, no rule changed), when that file had grown to 58 KB and was
     loaded on every prompt and into every subagent. CLAUDE.md keeps the UAC naming rule, which binds any new crate. This file loads only when Claude reads
     or edits a file matching `paths:` (Claude Code path-scoped rules). Keep it under 40,000
     characters: from Claude Code 2.1.309 an on-demand file is cut there. Block HTML comments like
     this one are stripped before the model sees the file. -->

### Installation and packaging

`docs/installation.md` · `docs/code-signing.md` · the `ship-it` skill.

- ONE unified wizard (`agents/roomler-setup`, Tauri 2) covers every role.
- Backend proxies under `/api/setup/*` and `/api/agent/installer/*` stream installer bytes through `roomler.ai`, not `github.com`, so corporate ESET/Defender allow-lists trust the download.

⚠️ **UAC lib-naming rule**: wizard lib targets must dodge the substrings "install"/"setup"/"update"/"patch" (`wizard_app`, `wizard_shared`).
- Windows UAC's "installer detection" heuristic auto-elevates any EXE whose filename contains one, and cargo names test binaries after the lib crate.
- The user-facing bin keeps the marketing name; `[[bin]] test = false` keeps `cargo test -p roomler-setup` off the UAC prompt.

⚠️ **The wizard EXE loads DLLs from System32 alone.**
- It sits in the person's Downloads and the same image later runs elevated, so a DLL left beside it would load behind a UAC prompt naming our publisher.
- `restrict_dll_search()` is `main`'s first line and covers what loads later; `build.rs` sets `/DEPENDENTLOADFLAG:0x800`, which covers the EXE's own imports. Neither does the other's job.
- A DLL shipped beside the EXE will not load.
- The flag does not reach an import's imports. `secur32.dll` carries no flag of its own, so `build.rs` delay-loads it: with it in the import table, its `SSPICLI.DLL` came from the EXE's folder before `main` could run, elevated too.
- CI reads both from the EXE (`pe-dependent-load-flags.ps1 -NotImported`).
- A new static import of a DLL outside KnownDLLs needs the plant test, reading the module list, not a summary of it.

⚠️ **No program on the wizard's Windows path is named by a bare name.**
- `Command` looks for a bare name in the running EXE's folder before System32, and the shell's `runas` looks in the current directory. A bare `icacls` ran a file left beside the EXE with the administrator's token and no prompt (measured, the spec's log).
- Use `appdirs::system32_tool`, which asks the kernel, not `%SystemRoot%`. `spawn_elevated` refuses anything but a full path.
- `agents/roomler-setup/src/spawn_gate.rs` fails CI on a new bare name anywhere that path compiles, and on a program name it does not know.

⚠️ **An elevated wizard takes no override from its user.**
- A limited process can write any variable to `HKCU\Environment`, and an elevated process of that user inherits it, machine folders such as `%ProgramData%` included.
- `launch::start_clean`, `main`'s second line, gives those folders their true values on every run, leaves the current directory, and in an elevated run drops `ROOMLER*`, `WEBVIEW2_*`, `TAURI_*` and `SSL_CERT_*`.
- A new override goes through `launch::distrusted_variable`.
- The elevated WebView2 folder sits where the limited user can write, so `make_elevated_folder` makes it new each time and follows no link.

⚠️ **The MSI the wizard runs is the one it checked (#3246), and the check that counts runs elevated.**
- A process at the person's level can end or inject into a limited wizard, so a handle that wizard holds proves nothing across the prompt.
- A limited machine-wide install `runas`es its own EXE (`package_step.rs`, `--run-package`), which:
  - makes a new `%ProgramData%\roomler-setup-<hex>` with its DACL set at creation;
  - copies the file in, holds it refusing writers, and checks digest and publisher through that handle;
  - runs `msiexec` by full path with `TEMP` set to that folder;
  - takes only a file and a yes-or-no, and builds `msiexec`'s arguments itself;
  - writes and deletes nothing outside its folder.
- An elevated wizard does this in its own process and never re-launches `current_exe`: a limited process can rename another file into that path, and an elevated `runas` raises no prompt. It also does not download under `%TEMP%`, and does not override `TEMP` for itself (WebView2's browser runs as the session's user).
- Any manifest name that becomes a path goes through `asset_resolver::plain_name`.
- A zip has no signature, so every file in one but plain text passes the publisher check: a genuine `roomler.exe` would load a `secur32.dll` left beside it (its imports are no KnownDLLs, and it sets no `DependentLoadFlags`).
- `wintrust.dll` (the publisher check) and `wtsapi32.dll` (#3229's look for the person's shell, which runs before any window) are delay-loaded for the same reason as `secur32.dll`, and `-NotImported` reads all three.

⚠️ **The cards narrow to what can work here** (`role::RoleLimit`), each with its note.
- Another account's password leaves only `daemon-system`: the other roles would install into that administrator's profile and still report Done.
  - Tell: `--session-data`, or, on a start by hand, the folder `LaunchArgs::from_env` finds from the owner of the session's Explorer differs from this process's `%LOCALAPPDATA%`.
- A policy that refuses prompts from a standard user (`ConsentPromptBehaviorUser=0`) leaves `daemon-user` and the tunnel, preselected, so nobody pairs first and meets the refusal after.

⚠️ **The wizard never refuses a server-issued timestamp on the device's own clock (#3523).**
- A fresh enrollment token lives 10 minutes and a cloned Windows VM boots about 3 h ahead, so the device-clock check refused tokens the server would accept and enforced nothing.
- A pasted token's `exp` is judged on the configured server's clock. `server_clock.rs`:
  - keeps the `Date` of the server's own answer to `features::ask` (a 2xx JSON object from the origin asked; a redirect's target, a proxy's or a captive portal's page and an older server's 404 leave the clock unknown);
  - carries it forward on the monotonic clock (a wall-clock step does not move it);
  - retires it after 5 minutes by either clock.
- Expired by the server's clock blocks; expired by this device's clock alone, or with the server's clock unknown, only warns, for the first token and the macOS second one: the server checks the token at enrollment anyway.
- Any new check of a time the server issued follows the same rule (#3511, and #3522 for the SSH grant).

⚠️ **Every request the wizard sends has a bound, and the one builder sets it (#4815).**
- The enroll's client had none: a network that accepted the connection and never answered left the step on its hourglass with no words and no Retry.
- `wizard_shared::http::builder` takes a `Bound` (the whole request, and its connect phase). It is the only place either wizard crate builds a reqwest client or sets a timeout: `request_gate.rs` parses both crates and fails on either anywhere else.
- A new request states its own bound in a `const` beside it. There is no unbounded `Bound`: a request that truly must not time out would have to add one, by name, with its reason.
- An enroll that ran out after its request was sent (`!reqwest::Error::is_connect()`) may have spent its single-use token, and its words say so; one that ran out connecting sent nothing (`docs/installation.md`).

⚠️ **WebView2's browser process runs as the session's user, not as the wizard.**
- Under over-the-shoulder credentials an elevated wizard is the administrator and its browser the standard user, so the data folder must be one that user can open (`launch::elevated_webview_folder`).
- Otherwise the window stays white and goes away after about a minute (`docs/fr/FR-129-guided-cross-platform-installer.md`, C3).
<!-- RETIRED-NAME-ANCHOR(2): these two directories were DELETED under their
     retired names. A history line has to name what actually existed; an
     earlier path sweep rewrote one of them into agents/roomler-cli-installer,
     a directory git has never heard of. FR-21 D6. -->
⚠️ The legacy wizards `agents/roomler-installer` (rc.28) and
`agents/roomler-tunnel-installer` (rc.59) were retired in P4c-2.
- **The tunnel CLI's `self-update` is kept.** It is the sole updater for tunnel-only hosts ("one updater" is per-role; daemon hosts get `roomler.exe` refreshed by the MSI).

⚠️ **The per-user task, BOTH MSIs' custom actions and the Start menu entry run `roomlerdw.exe`, never `roomlerd.exe`** (#3292, FR-169, `docs/installation.md`).
- Windows opens a terminal for a console program started from any of those, on the person's desktop, and closing it stopped the device.
- The per-Machine MSI's too (FR-169): an update opened terminal windows on the person's screen; closing one ends its step and can roll the install back (`EnableSystemContext` is `Return='check'`).
  - A new per-Machine EXE custom action takes FileKey `roomlerdw_exe`; its rollback partner too, since it runs while files that have the launcher are in place. Only the per-user rollback actions, which run once the OLD files are back, run `roomlerd.exe`. `every_msi_step_runs_the_windowless_launcher` and installer-smoke (the built `CustomAction` table; how many times each step starts over seven installer runs, each start line with `console_window=no`) hold it. A new step, or a new installer run in that cell, changes its counts.
  - The first hop onto a release with the launcher still opens one window: the old product's removal runs from the OLD cached MSI.
- `FreeConsole` first thing does not help (the console exists before `main`), and `conhost --headless` is an EDR rule.
- The launcher leaves with the daemon's exit code and holds it in a kill-on-close job, because `schtasks /End` kills the launcher alone (measured).
- A start that failed leaves with 127000000 plus Windows' error number (127000005 is error 5), or the plain 127 without one (#5098, `ends::no_daemon`). The exit code is the only place for it, because the launcher writes nothing: never a log file for it.
- It starts the daemon with Windows' error dialogs off on its own thread (`with_no_error_dialog`), so a damaged `roomlerd.exe` fails at once from the Start menu too. Never `SetErrorMode` there: a child inherits the process's mode, and so would the daemon and all it starts.
- What the daemon spawns stays out of that job, or `msiexec` dies with it on an update.
- **The launcher must not touch the data tree.** Where neither tree holds a config folder, a new local data folder decides the tree (`appdirs::use_old_segment`), so a log folder made from outside the daemon moves a legacy host's logs, markers and stores to the empty new tree. That is why stderr capture lives in the daemon.

⚠️ **The per-user task is each account's own, `Roomler-<SID>`, and every path finds it through one resolver** (#3801, `agents/roomlerd/src/service/user_task.rs`): `service install`, `start`, `stop`, `status` and `uninstall`, so the MSI's actions, the wizard, the tray and the updater's watcher, and the per-user arm of `cleanup-legacy-install`.
- Every account's install held `Roomler` (and the pre-P3d name before it), so a task under one of those is acted on only when its principal is the account acting: a definition this process is refused, one that does not parse, or one that names another account is left.
- Never delete, end or `/Create /F` a task by a shared name.
- Match a task's name whole: `Roomler` is a prefix of every account's own name (`account_of`).

⚠️ **Every per-user task definition names its account's own security descriptor, and only a delete and a create repair a task that lacks it** (FR-150, `agents/roomlerd/src/service/user_task.rs`, `docs/installation.md`).
- A task registered from an elevated token without one is owned by Administrators with read for its account, so every self-update's registration, at medium, is refused and the device stays down until the next sign-in (#3507).
- Task Scheduler applies a descriptor only when it creates a task: a `/Create /F` over a task keeps the old one, whoever asks.
- A medium process may still `/Run` and `/End` such a task, which is what `Roomler start-<SID>` relies on.
- The SDDL stays exactly `O:<sid>D:(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;<sid>)`: the owner and access a medium registration already gives, never a grant to anyone else.
- The start task is no account's autostart, so `account_of` must keep reading no account in its name.

⚠️ **Every custom action of the per-user MSI runs a step that writes its start and end lines in the person's log** (FR-150, `is_per_user_step` in `agents/roomlerd/src/app.rs`), because Windows Installer keeps none of a custom action's output (msiexec's log has its return code alone).
- `every_per_user_msi_step_writes_its_record` holds a new per-user action to it, as `the_installer_role_is_what_each_msi_runs_as_local_system` holds the per-Machine ones.

⚠️ **The per-user arm of `cleanup-legacy-install` ends a task before it deletes it, and stops the account's daemon only after the delete** (#3885, `docs/installation.md`).
- Deleting a task leaves its process running, which made two daemons on one machine. Until the delete, a one-shot, logon or boot trigger or `service start` can start it again, while `/End` needs the task.
- It stops a process only when BOTH its token's SID is the cleaned account's AND the file it was started from is `roomlerd.exe` or `roomlerdw.exe` in that account's per-user install.
- It never stops this step (it is `roomlerd.exe` too), its parent (a launcher's job would end this step), the per-Machine daemon, another account's, or one it cannot read.
- Every stop re-reads the process through the handle that ends it (`companion_procs::terminate_checked`), and a test ends only a child it spawned.

⚠️ **A per-Machine upgrade never deletes the `Roomler` service: `UnregisterService` runs on `REMOVE="ALL" AND NOT UPGRADINGPRODUCTCODE` alone** (#5110, `docs/installation.md`).
- A handle held on a deleted service, as an open Services window can hold one, keeps it marked for deletion. The new product could not register it, and the device ended with no service.
- The old product's removal runs `StopServiceForUpgrade` instead, and so does a maintenance run (#5122): with Restart Manager off nothing else stops the service before its files go.
- `RestartServiceOnRollback` stays right before it in the sequence, so that a rollback runs it once the old files are back. Until then the service can run the failed product's file, where `RollbackSystemContext` started it.
- The removal runs from the OLD product's MSI, so a change to it counts from the first update FROM the release that has it. Keep what serves an update from an older one: the carry, the 1072 wait, the watcher's registration.

⚠️ **The per-Machine MSI ends no program but its own service: `MSIRESTARTMANAGERCONTROL=Disable` stays, and every run that replaces or removes our files has its own stop** (#5122, `docs/installation.md`).
- Without the property a silent run lets Restart Manager shut down whoever has a file of ours open. That was the hosted runner's own daemon, and Windows' inventory service on two laptops.
- `Disable`, never `DisableShutdown`: under the second an upgrade by hand with a UI stops at a Cancel/Retry/Ignore dialog over our own service (measured).
- In an upgrade only the OLD package's property counts (measured), so a change to it counts from the first update FROM the release that has it. A new action that replaces files needs a stop ahead of it: nothing else frees them.
- `SilentRunNeverRestarts` stays with it: a file somebody else holds now ends in 3010, and a run that asks nobody (`/qn`, and `/passive` with its `REBOOTPROMPT=S`) and names no `REBOOT` (`msiexec /f` cannot name one) would restart Windows. `/f` drops the `REBOOTPROMPT` too, so a repair with a basic UI counts by `UILevel=3 AND REINSTALL`.
- A held `roomlerd.exe` leaves the new product registered and the old file running. `held_files.rs` keeps the updater from installing that release again at every check: `msiexec /i` of an installed product replaces nothing and restarts the service. Only `REINSTALL=ALL` finishes it, once the file is free and at most once a day for a release. The retry after a killed installer never passes it: that product may not be installed.
- Whoever a person sends, a push or the app, starts no install over such a file, and says what finishes it (#5132, `Asker`, `left_to_a_restart`, `docs/update-outcome.md` §11). A new path that installs a named release asks that first. ⚠️ A person's process, the worker of an attended install too, is refused the look: that is `Hold::Unknown`, never "free". A person's `self-update` and the app ask the daemon for both reasons (`update_holds.rs`); an elevated process never does.
- In an update over a held file the NEW package's steps run the OLD `roomlerd.exe`, because the launcher starts the file beside it. ⚠️ So a new verb or flag on `EnableSystemContext`, the one step under `Return="check"`, would roll back every held device with SystemContext on. Ship the verb a release before the package uses it.
- A program or library added to the per-Machine package goes into `held_files::PROGRAM_FILES` too (a test compares them).
- installer-smoke keeps Restart Manager off by policy, for the runner's sake, in every per-Machine step of the main Windows job but the one that tests it. The job `windows-held-files` sets no policy: its packages have the property, and only its last step starts from a released one.

⚠️ **A release that failed to install here twice, or that the device rolled back from, is left alone: one record a release, in one short list** (#5125, #3346, `agents/roomlerd/src/held_release.rs`, `docs/update-outcome.md` §10).
- Everything that installs "the newest" goes through `probe_once_with`, which asks the list, and `download_newer` asks it again. A new path that installs without that check brings the loop back: an outage every 4 h.
- What happens with one release never touches the record of another. With one record for all, a newer release that failed once and was pulled gave the held one its tries back.
- A record matches one version by equality, and a list that cannot be read holds nothing: nothing in it may stop updates for good. One bad entry costs the others nothing. A list that is in use (a sharing violation) is never written over: that would drop every hold in it.
- Only an installer that ran and failed counts: exit 1603, a double wedge, root's `dpkg` 1, `installer(8)`. A new exit code counts only once it is shown to be a verdict on the release.
- A process that installs for the machine takes no hold from a file a person can write, and the watcher writes its own before it sees to the service: a daemon that starts first would take the release again.
- The daemon's start clears a record only with no installer at work. A failing upgrade starts the new service for a moment.
- A text about a held release names a way out that works on that device: `roomlerd self-update --retry-held` there. A pin from the CLI only where the server would send it (a root helper's device gets none).
- An account that cannot read the machine's list (Setup closes the folders above it) says so, and never plainly "Update available" or "Up to date".
- Not a held file (the block above): that release is installed, and counts nothing.

⚠️ **The per-Machine MSI stops the service before Windows Installer looks for files in use, and any doubt means the old way** (#5196, `docs/installation.md`, `agents/roomler-msi-ca/src/stop_first.rs`).
- `StopServiceFirst` stands right before `InstallValidate`: after everything slow, and before both looks of an upgrade. It runs in an upgrade, a repair and a reinstall, never in an uninstall or in the old product's removal.
- Nothing is stopped while the updater that started the run lives: it starts the watcher of its install only after `msiexec`.
- Another program at our files, no answer or no right to stop: the service runs through the look, and its own step stops it later. A program is the service's only where every process between it and the host runs a file of the package: the host starts the desktop app too, whose `roomlerd service status` every 10 s (up to 0.4.259) is the app's.
- On Windows the app starts nothing of ours by a clock (#5204, `agents/roomler-desktop/src/service_state.rs`), and says so from its start on by an event the installer looks for: without it an update waits 22 s for a run that never comes. The event is a promise to every later installer: an app that starts a program of ours by a clock again must not make it, and no test would notice.
- An older app's run can be over in 12 ms, and a missed one means a stop at its worst moment. So the action's time passes in `watch`, never in a plain `sleep`, and every list of the processes is `Live::list`, which keeps those runs. Nothing there may wait with `recv_timeout`: it comes back with the scheduler's tick, 15 ms later. While the service is away that app runs twice a round.
- Every way out that does not install starts the service again (`StartServiceAfterError`, `StartServiceAfterCancel`), and only where this run stopped it.

⚠️ **A per-Machine rollback puts back the SystemContext mode from before the install, never a fixed one** (#5113, `docs/installation.md`).
- `RollbackSystemContext` runs the verb in the private property `RoomlerSystemContextUndo`. The table declares `disable-system-context`; `CaptureSystemContext` (`agents/roomler-msi-ca`, before `InstallInitialize`) writes `enable-system-context` when the live switch is on.
- A rollback that always disabled left the switch and the record at off, and every later install goes by one of the two.
- The watcher's retry reads the live switch and is not told the mode before the first try: off by then can be a person's doing. It is the rollback's where the MSI's DLL did not load, and then the retry leaves the mode off.
- The rollback starts the service on the FAILED release's file. Only an old product with #5110 (`RestartServiceOnRollback`) restarts it on its own; from an older one the service runs on from the file moved aside until its next start.

⚠️ **The per-Machine MSI carries the service's `Environment` across an upgrade, and that may never fail one** (#3375, `docs/installation.md`).
- The removal of an old product from before #5110 deletes the service, so `CaptureServiceEnvironment` (`agents/roomler-msi-ca`) reads the block before `InstallInitialize`.
- `RestoreServiceEnvironment` writes it back after `RegisterService` and before every SystemContext action: those restart the service and decide the switch, which is never carried.
- Both stay `Return="ignore"` and return success after a logged miss. A DLL that cannot load is no exception: it carries nothing and the upgrade completes (under `"check"` it would be 1723 and a rollback).
- The DLL stays `+crt-static` with system imports only, so that the carry works without the VC++ runtime.
- No value goes on a command line or into the log: the properties are hidden, the lines name entries.

⚠️ **An entry the installer writes into the service's `Environment` goes into `INSTALLER_OWNED` (`agents/roomler-msi-ca/src/carry.rs`) or is written after the restore.**
- The restore puts a carried entry over any entry of the same name, so a new installer-written value would lose to the old one on every upgrade.
- A carried entry the NEW release cannot start with now fails the upgrade where it used to be dropped: `EnableSystemContext` is `Return="check"` and waits 120 s for RUNNING (`docs/installation.md`).

⚠️ **The per-Machine MSI takes the boot-time deletes of the files it leaves in place back out of `PendingFileRenameOperations` and `PendingFileRenameOperations2`** (#4196, `docs/installation.md`).
- A handle that does not share delete on `roomlerd.exe` during the old product's removal makes Windows Installer schedule a delete of the install path, and the new product's copy does not cancel it: the next boot deleted the daemon (SCM 7000).
- `ListInstalledFiles` (immediate, after `InstallValidate`) and `SpareInstalledFiles` (deferred, LocalSystem, after `InstallFiles`) stay `Return="ignore"` and never run on an uninstall.
- A rollback has a spare of its own, `SpareInstalledFilesOnRollback`, in every run that finds its files there (#5128). Windows Installer takes back only the delete the old product's removal scheduled (`FileUndoRebootReplace`), and under a hold that outlasts the rollback a rename of the old file follows (both measured in #5113). The delete of a NEW file that is held just as the rollback removes it stays, 39 ms before the old file is back at the path (measured).
  - It stays right after `RemoveExistingProducts`: in a rollback that is after the new files are out and before the old ones are back.
  - It is never handed a file whose delete was pending before the run, nor one that was not there: a failed first install leaves no product.
- The spare takes out a DELETE only, and only of a listed path compared by EQUALITY (a prefix match would take `roomlerd.exe2`). It keeps a delete that a later rename onto the same path completes, never touches a rename, and writes every other operation back byte for byte.
- A replacement an EARLIER install left for the boot is not this install's: `ListInstalledFiles` runs before anything of this install is scheduled, so a rename onto an installed file that is pending then is older (#5113).
  - `DropOlderReplacements` takes it out, and stays a COMMIT action: after a rollback the older one can be the file the installed product still waits for. It stays off a maintenance run (`NOT Installed`), where what is pending is that same product's, but for the one limit `docs/installation.md` names.
  - In a maintenance run `DropFinishedReplacements` asks the FILE, never the exit code or the `REINSTALLMODE` (#5133): the pair goes only where the file at the path is the waiting copy, byte for byte, or the copy is gone. The same MSI again replaces nothing, and there the pair is what the device waits for.
  - The undo of the removal takes the FIRST delete of the path back, so with an older pair in front this install's own delete stays last, and the boot leaves no `roomlerd.exe`. `SpareInstalledFilesOnRollback` MOVES its own in front of the pair, and never only drops it: the undo then costs the pair its delete, and a rename alone does nothing at the boot. The spare of an install that goes on drops, and never moves: it would complete a rename of an older file.
- The service host takes out a delete whose replacement has gone missing while it waited (#5133, `agents/roomlerd/src/win_service/boot_ops.rs`): only one that a rename of Windows Installer's own `TBM….tmp` follows, only once that file is not found, never while `Global\_MSIExecute` exists, never without an installed product. ⚠️ A delete that nothing follows is not its to touch: the entry does not say whose it is.
- The host also removes a `TBM….tmp` that a failed held update left in the install folder (#5131, `agents/roomlerd/src/win_service/boot_ops/left_copies.rs`): the rollback takes its rename back and leaves the file, and then nothing else ever removes it.
  - ⚠️ It goes by what is pending, never by the file's age: Windows Installer gives a copy the times from the package. Both values read to their end and neither with its name, no install running or suspended (`%SystemRoot%\Installer\inprogressinstallinfo.ipi`, which stays where msiexec was ended; there is no `InProgress` registry key), a product installed, and all of it so at two looks a minute apart for the same file id.
  - Not at the host's stop: that look stays as short as it is, since Windows may be restarting.
- Read the values raw: their empty strings are the deletes, which `split_multi_sz` drops. The DLL and the host share that code as `crates/boot-ops`. The daemon never depends on `roomler-msi-ca` itself: cargo would build the DLL into the daemon's target folder without `+crt-static`.
- The spare's name sorts after `RegisterService` on purpose (WiX numbers the actions after `InstallFiles` by name), and installer-smoke's held upgrade fails on any boot-time delete it leaves in the install folder.

⚠️ **The per-Machine MSI asks for a restart only where a file waits for one: `DropNeedlessRestart` stays after `InstallFinalize`** (#5216, `docs/installation.md`).
- Windows Installer's note outlives the delete the spare takes out: a file open for a moment made a double click ask for a restart, and a silent run end 3010.
- The step compares the boot lists with those `ListInstalledFiles` kept, and any doubt leaves the note. A file moved to `C:\Config.Msi` is a doubt: a program can still run from it.
- It cannot tell another reason apart. A new `ForceReboot`, `ScheduleReboot`, merge module or `ServiceInstall` row needs a way past it first.

⚠️ **`RegisterAutostart` stays the last action before `InstallFinalize`.** The task names the launcher, and a rollback onto a release without one would leave a task that starts nothing.

⚠️ **`AutostartBackOnRollback` and `DaemonBackOnRollback` stay ahead of `RemoveExistingProducts`.**
- A rollback plays the script backwards, so they run last, with the old files back; anywhere later they would run on files that are not there yet.
- WiX numbers siblings by name, so the names have to sort that way, and `installer-smoke` holds it against the built MSI.

⚠️ **`InstallExecute` stays right before `RemoveExistingProducts`, so the MSI's schedule is `afterInstallExecute`.**
- With anything spooled ahead of it, that action fails every upgrade, healthy ones included: `Error 2613`, exit 1603 (measured on signed candidates).
- ICE63 only warns, and a compile or a sequence read does not see it: only a real upgrade does.

⚠️ **`IgnoreRemoveFailure='yes'` on the per-user `MajorUpgrade` keeps a device updating after a failed upgrade; it does not make a rollback work.**
- A standard user's rollback cannot restore the Installer's registration (error 5 on each registry open, `Error in rollback skipped`), so the failed product stays registered with no package. Without the attribute, every later release stops at Error 1714, System Error 1612 (measured).
- With it a self-update goes on, at the price of a stale Apps entry a person cannot remove.
- The daemon has to be gone first, as on a self-update: by hand with it running, Error 1310, exit 1603, no harm (`docs/installation.md`, "When a per-user upgrade fails").

⚠️ **Nothing a custom action starts proves a policy allows a file.**
- The installer's token is `SANDBOX_INERT`, which AppLocker does not check: the blocked launcher ran every action, with MSI exit 0, and the task it registered could not start (`0x800704EC`).
- A scheduled task is the start with the real token, which is why `launcher_is_blocked` (`agents/roomlerd/src/service.rs`) goes through one.

⚠️ **The check reads `Exe.AppLocker`, the compiled policy, not the registry.** An emptied policy leaves that file enforcing through a reboot, with `SrpV2\Exe` holding no rule (measured).

⚠️ **Restart Manager does not stop a running per-user daemon, so the MSI does, and the two stops are not interchangeable.**
- The daemon declines `ENDSESSION_CLOSEAPP` on purpose, and the log still says "Successfully shut down all applications", with no event 10002 (measured 0.4.196 to 0.4.197).
- Without the actions an upgrade by hand keeps the old daemon until the next sign-in, and an uninstall leaves it running with its files gone, both with exit 0.
- `StopDaemon` is the uninstall's plain `service stop`, so an ephemeral device removes itself. It stays before `UnregisterAutostart`, whose deleted task its fallback needs.
- `StopOldDaemon` is the upgrade's, from the NEW product, with `--for-upgrade`, which records an update attempt first: ⚠️ a plain stop during an upgrade deletes an ephemeral device (#1683, `docs/ephemeral-nodes.md`).

⚠️ **The post-install watcher stays out of Restart Manager's way, and never hides from it (#4302).**
- The installer's Restart Manager session ends a console program that holds a file the install replaces, and one that shares a console with such a program.
- So the staged watcher has everything it loads beside it, in the updater's own staging folder, and a console of its own: `CREATE_NO_WINDOW` alone (`watcher_creation_flags`, `agents/roomlerd/src/updater.rs`).
- Never `CREATE_NEW_PROCESS_GROUP` (it turns Ctrl+C off for the watcher) and never a console handler that answers TRUE (it keeps the watcher through every event): the installer must still be able to stop it.
- Never `DETACHED_PROCESS`: a console tool the watcher runs without `CREATE_NO_WINDOW` of its own would open a window on the signed-in desktop (`run_recovery_cmd`'s `taskkill` has had one since FR-169; a future spawn may not).
- Its handler only notes the stop in `last-install.json`, waiting at most 200 ms for the record (`console_event_answer`, `agents/roomlerd/src/post_install.rs`). `docs/update-outcome.md` §3.

<<<<<<< ef5c56433c5e9221b010cff9e7f8d11a24dfed0d
⚠️ **The watcher's copy is made before the attempt marker and the installer, and the watcher starts after the installer.** Our program never waits for another program that has a file open (`crates/agent-core/src/no_wait.rs`, `docs/update-outcome.md` §3).
- An update begins with its copy or not at all, and the next check tries again (`spawn_update_with_watch`). The rollback goes on (`spawn_installer_with_watch`): its one try is marked as used before it gets there. `each_caller_of_the_two_installs_asks_for_its_own` reads who calls which.
=======
⚠️ **The watcher's copy is made before the attempt marker and the installer, and the watcher starts after the installer.** Our program never waits for another program that has a file open (`crates/no-wait/src/lib.rs`, `docs/update-outcome.md` §3).
- An update can be put off (`spawn_update_with_watch`): the next check tries again. The rollback goes on (`spawn_installer_with_watch`): its one try is marked as used before it gets there. `each_caller_of_the_two_installs_asks_for_its_own` reads who calls which.
>>>>>>> 1375a1bfb0
- A start of the installed binary goes through `run_and_read`, which keeps the file open for the start alone and has a budget. Never a bare `Command`.
- A try that was not started, because the binary was in use, is none of the watcher's three: it is asked again within `IN_USE_BUDGET`. A new wait there is counted in `longest_after_the_verdict`.

⚠️ **The watcher registers a per-Machine service an update left unregistered, and never undoes a person** (#5098, `agents/roomlerd/src/post_install/missing_service.rs`, `docs/update-outcome.md` §3).
- What the service was is read by the UPDATER, before the installer starts, and handed on in the watcher's own environment. Read later it is gone, and after a rollback the record of the last switch can say OFF.
- Only a service that was registered and not disabled comes back, and not one the watcher saw removed after the install. A new reason to register needs its own proof that the service was there.
- `ROOMLERD_WATCHER_RELAUNCH=0` counts in the service's own `Environment` too, read from what the updater handed on: an attended worker does not inherit that block, so a switch read from the watcher's environment alone is dead there.
- Its `Environment` and its mode go back only into a service one of the watcher's own tries created. The answer of `service install` is the evidence (`Registered::answer` and `created_in`, `win_service/lifecycle.rs`), and the child can be another release's: those words are a contract.
- A rollback that kept the service and turned SystemContext off (since #5113 only one that could not read the mode before the install) gets the mode back too, after an install that ended with 1603 alone: no other end of `msiexec` is a rollback's (`rolled_back_mode.rs`). The proof that the rollback did it, and no person, is the product's record of the last switch: read the moment the failure is known, and unchanged when the watcher acts.
- What restarts the service after a failed install writes `last-install.json` right before it: the worker that comes up leaves its first update check to the timer by when that record was last written (`failed_lately.rs`), and without it installs the same release again, in a loop. A new step keeps both, the write and a budget under `STARTUP_UPDATE_COOLDOWN`.
- Only `Program Files\Roomler\roomlerd.exe`, as Windows names the folder, registers it: the watcher runs as LocalSystem on a SystemContext host, so never the `--origin-exe` path, the staged copy or a bare name.
- Names of `Environment` entries go into the record and the log, never a value.
- `installer-smoke` makes `RegisterService` or `EnableSystemContext` fail by editing the built MSI's table. No property or variable of the product may do it.

⚠️ **`<RestartOnFailure>` is not a supervisor**: it restarted nothing after exit 1 or `0xC000013A`.
- The launcher the task runs is one, since FR-150 P2 (#3295): `roomlerdw.exe` starts a daemon that crashed, or whose start failed, again with the service supervisor's backoff, and leaves on the deliberate ends (0, 7, 8, 9, 75, 78, or the session ending), which stay down (`end_of`, `agents/roomlerdw/src/ends.rs`).
- It supervises only the exact `run --supervisor task`, compared by equality, and `ROOMLERDW_SUPERVISE=0` turns it off.
- What brings a device back after a self-update is the one-shot `<TimeTrigger>`s `service install` adds when a config exists, and since FR-150 P1b the watcher's ladder.
- A repeating trigger would cover a crash too, and was rejected: it fires inside the installer's window on the old files, and needs a latch for `service stop` and for a removed row.

⚠️ **A `.deb` can install cleanly and not start** (#3204).
- Any edit to a package's `depends` goes through `scripts/deb-bare-check.sh` on the real package; a hand-written package list proves nothing about what `depends` resolves to.
- The ALSA dependency is `libasound2t64 (>= 1.0.29) | libasound2 (>= 1.0.29)`, and it is not a candidate for simplifying: unversioned, a stub that lacks the daemon's symbols satisfies it, and `libasound2 (>= …)` alone cannot replace that stub. Every spelling was measured (`docs/installation.md`, "What a bare host needs").

⚠️ **Never a bare `apt-get -f install` on the daemon's path.**
- When it cannot reach a dependency it removes the package and exits 0: over a working install that deletes a running daemon.
- `deb_install` in `scripts/install.sh` names the package, so apt refuses instead.

⚠️ **`scripts/install.sh` is one function, `main`, and its last line is the only call** (#3931, `docs/installation.md`, "Nothing the script starts reads the piped script").
- Piped from curl, the script is the shell's stdin, and a command it starts that reads stdin eats the lines not yet read.
- The function makes the shell read every byte first, its first statement `exec </dev/null` covers every command, present and future, and a download cut short never reaches the call.
- So:
  - no code outside `main`;
  - nothing after `main "$@"`;
  - `exit` stays main's last statement;
  - never call it as `main || …`, `if main` or `! main` (each turns `set -e` off).
- A question for the person goes to `/dev/tty`. The harness pins the shape.
