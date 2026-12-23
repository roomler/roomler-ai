# FR-169: An update opens no window — the per-Machine MSI runs its installer steps through the windowless launcher

**Issue:** [#5095](https://github.com/roomler/roomler-ai/issues/5095) · **Status:** CLOSED 2026-12-23. Every
acceptance criterion is verified, the last one on the fleet with agent 0.4.254 (Field log). P1 to P3 shipped in 0.4.253
(#5097). How it works today: [`installation.md`](../installation.md#no-installer-step-opens-a-window-fr-169).

**Anchors:** master `383d279ea3` (closed 2026-12-23): this spec is the record of the work, and its line anchors read at
that commit, the one it was written on.

## Goal

An update of a per-Machine install opens no window on the screen of the person at the machine.

Today an update opens terminal windows on the person's screen, up to four of them; closing one ends its step and can
roll the install back: closed during `enable-system-context` (`Return='check'`), the install fails and rolls back, and
closed during `service install --as-service` (`Return='ignore'`), the step is left half done and the install carries on.

The per-user MSI solved the same thing in #3292 and #3296 with the windowless launcher `roomlerdw.exe`. The
per-Machine MSI never shipped it.

## Evidence

### 1. The field read (2026-12-21, read-only)

Two per-Machine hosts in SystemContext mode, read from their installer logs (`roomlerd-installer.log`, in
`service-logs`) after their last self-update:

| What | Read |
|---|---|
| The steps of one hop | `service uninstall --as-service` (the old product's removal), `cleanup-legacy-install --target-flavour perMachine`, `service install --as-service`, `enable-system-context` (341 ms) |
| The display each step reports in its `monitor_diag` lines | the session's real display (`\\.\DISPLAY1`), not the services session's `WinDisc` |
| The #3438 line "this console has no window" | absent from every step |

What makes those steps windows:

1. The updater runs in the worker, and the worker runs in the signed-in person's session (`docs/update-outcome.md`
   §5). On a per-Machine install it starts `msiexec /qn` through `ShellExecuteExW` with the `runas` verb
   (`agents/roomlerd/src/updater.rs:2399-2408`, `spawn_msiexec_elevated` at `:2793-2801`), in that session.
2. The MSI's seven EXE custom actions are deferred and run `roomlerd.exe` directly, by its File Id
   (`agents/roomlerd/wix-perMachine/main.wxs:362`, `:380`, `:405`, `:448`, `:466`, `:485`,
   `:509`). Windows Installer starts each in the session of the msiexec that asked for the install, and
   `roomlerd.exe` is a console program, so each gets a console of its own with a window.
3. Each step writes its log lines into that console: an installer step keeps its console lines when its console
   has a window (`crates/agent-core/src/logging.rs:261`, `:280-283`; the test is `console_nobody_reads`,
   `:337-351`).

There is no process-creation trail on those hosts, so "a window on the screen" is inferred there from the session
and the missing #3438 line. P4's lab cells measure it.

### 2. Why the docs said otherwise

`docs/installation.md:2066-2080` says Windows Installer throws away what a step prints, and that an upgrade by the
updater "was not run". The first holds for msiexec's own log, which records a custom action's return code and
nothing it prints; what it prints goes to the console the step was given, and on an updater-driven upgrade that
console has a window on the person's screen. The second is out of date: every fleet self-update since the
per-Machine MSI shipped is one.

### 3. What already exists

- `roomlerdw.exe` (`agents/roomlerdw/src/main.rs`): a windows-subsystem program, so it gets no console. It starts
  its sibling `roomlerd.exe` with `CREATE_NO_WINDOW` and `NUL` for stdio (`:111-137`), and for every verb but the
  daemon's own run it waits for the daemon once and leaves with its exit code (`wait_once`,
  `agents/roomlerdw/src/ends.rs:139-144`).
- The per-user MSI ships it as `LauncherExe` (`agents/roomlerd/wix/main.wxs:224-237`) and runs its custom actions
  through it (`:405`, `:420`, `:439`, `:455`, `:504`). Its two rollback actions run `roomlerd.exe` (`:476`, `:483`)
  because they run once the OLD product's files are back, and a release before the launcher has none.
- The release lane already builds `roomlerdw.exe` before both `cargo wix` runs and signs it with the payload
  (`.github/workflows/release-agent.yml:1745-1749`, `:1876-1884`), and `installer-smoke` does the same
  (`.github/workflows/installer-smoke.yml:360-364`, `:393-401`).
- The installer role, which sends a step's log to `service-logs`, is decided by the verb alone
  (`is_installer_step`, `agents/roomlerd/src/app.rs:1491-1505`), so a launcher between msiexec and the step changes
  nothing there.

## Design

```mermaid
flowchart LR
    U["updater, in the worker<br/>(the person's session)"] -->|"msiexec /qn"| M["Windows Installer"]
    M -->|"deferred custom action<br/>today"| D1["roomlerd.exe &lt;verb&gt;<br/>console WITH a window"]
    M -->|"deferred custom action<br/>FR-169"| W["roomlerdw.exe &lt;verb&gt;<br/>windows subsystem, no console"]
    W -->|"CREATE_NO_WINDOW, stdio NUL<br/>waits once, passes the exit code"| D2["roomlerd.exe &lt;verb&gt;<br/>console with NO window"]
    D2 -->|"start and end lines"| L[("roomlerd-installer.log<br/>in service-logs")]
    D1 -->|"start and end lines"| L
```

### P1: the per-Machine MSI ships the launcher and runs every step through it

- A new component `LauncherExe` in `agents/roomlerd/wix-perMachine/main.wxs`, with a new GUID of its own (the
  per-user component's GUID names a per-user path and must not be shared), `Win64='yes'`, keyed on the file itself
  like its per-Machine siblings, and its `ComponentRef` in the feature.
- All seven EXE custom actions take the FileKey `roomlerdw_exe`, the rollback partner `RollbackSystemContext`
  included. Unlike the per-user rollback actions, it runs while THIS product's files are still in place: it is
  scheduled after `InstallFiles`, and a rollback plays the script backwards, so it runs before the files are put
  back.
- `EnableSystemContext` stays `Return='check'`: the launcher leaves with the step's exit code, and a launcher that
  cannot start the step leaves with its own non-zero code.
- What each step logs, and where, is unchanged: the step is still `roomlerd.exe` with the same verb. Its stdout and
  stderr are `NUL` under the launcher, so nothing reaches a console; the start and end lines, the answer and any
  error were in the log already (`logging::begin_step`, `end_step`), and a panic reaches it through the panic hook.
- Each step's start line says whether its console has a window (`console_window=yes` or `no`), so the fleet's own
  installer log answers AC4 with no sampler. It does not name the session the step runs in.
- The release lane's payload audit requires the launcher in BOTH MSIs, and `installer-smoke` reads the built
  per-Machine MSI: every EXE custom action's source is `roomlerdw_exe`, `EnableSystemContext` can still fail the
  install, and the built launcher passes an exit code through. Over its seven per-Machine installer runs it holds the
  count of start lines per verb (26 in all) and `console_window=no` on each, and a `roomlerd.exe` started in a console
  of its own has to say `console_window=yes`.

**The UAC rule.** `roomlerdw` holds none of "install", "setup", "update" or "patch", and the crate has no lib target.

**What the first hop does.** An upgrade removes the old product first, with the OLD product's tables from its
cached MSI, so the first hop onto the fix still runs the old `service uninstall --as-service` as `roomlerd.exe`: one
window. Every later hop removes a product that has the launcher: none.

**Kill switch.** None at run time: what an MSI runs is in its own tables. A release whose custom actions run
`roomlerd.exe` again restores today's behaviour on the next update.

### P2: belt and braces

Spawns of console programs on the daemon's path that open no window today only because they share a console that
has none get `CREATE_NO_WINDOW` of their own, so a future caller without a hidden console cannot open one:

| Site | Program |
|---|---|
| `service_exists`, `agents/roomlerd/src/install_cleanup.rs:1186` | `sc` |
| the watcher's version check, `agents/roomlerd/src/post_install.rs:835` | the new `roomlerd.exe --version` |
| `run_recovery_cmd`, `agents/roomlerd/src/post_install.rs:1031` | `taskkill`, `sc` |
| the NRPT clean-up and `spawn_exit_dns_purge`, `crates/tunnel-core/src/overlay/dns.rs:591`, `:853` | `powershell` |
| the WinNAT and forwarding reverts, `crates/tunnel-core/src/overlay/nat.rs:1176`, `:1227`, `:1361` | `powershell` |

Left as they are: `version_sweep.rs:235` (`msiexec` is a windows-subsystem program and opens no console), and the
test helpers at `install_cleanup.rs:1306`, `recording_dir.rs:139` and `dns.rs:1206`. The spawns off the installer's
path that still have no flag of their own are listed in [#5098](https://github.com/roomler/roomler-ai/issues/5098).

### P3: docs

`docs/installation.md`'s section on where the per-Machine steps log, with the launcher in its diagram and its table,
and its two wrong sentences fixed; the launcher rule in `.claude/rules/installers.md` extended to the per-Machine
MSI; `docs/architecture.md` and `docs/development.md`, which call the launcher per-user's alone.

### P4: the lab cells (AC2, AC3)

A Win11 guest with a per-Machine install, a sampler that lists the top-level windows of class `ConsoleWindowClass`
and `CASCADIA_HOSTING_WINDOW_CLASS` in the interactive session every ≤50 ms with the process behind each, and an
update hop driven from a local feed (as #4302's cells were, `docs/update-outcome.md` §7):

1. released → released (0.4.251 → 0.4.252): the windows, the failing test, first;
2. released → candidate: exactly one, the old product's removal;
3. candidate → candidate: none.

SystemContext first; an attended per-Machine install (the worker as the signed-in person) if the lab allows.

### P5: the fleet read (AC4)

After the release, the first update from a release with the fix to a later one on a fleet per-Machine
SystemContext host (WINHOST-J): every step's start line in `roomlerd-installer.log` says its console has no window.

## Decisions

- **D1: msiexec is not moved out of the person's session (proposed).** Starting msiexec in the services session
  would also keep the steps off the screen. It is not taken:
  - it cannot remove the first hop's window either: the old release's updater starts that msiexec;
  - from a release with the launcher, no step opens a window anyway;
  - it needs the right to set a token's session, which only the SystemContext worker holds; the
    attended worker runs as the signed-in person;
  - it moves every SystemContext host's installer into another session, under Restart Manager behaviour this repo
    measured with msiexec in the person's session (#4302's watcher, #4196's held file), for no window the launcher
    leaves.
- **D2: the rollback partner goes through the launcher too.** See P1.
- **D3: the step's stdio stays `NUL` under the launcher.** It is the launcher's contract for every verb, and what a
  step printed was kept nowhere before either.

## Phases

| Phase | What | Kill switch | Status |
|---|---|---|---|
| P1 | the per-Machine MSI ships `roomlerdw.exe` and runs every EXE custom action through it; the start line names the console | the MSI's FileKeys back to `roomlerd.exe`'s File Id | shipped in 0.4.253 (#5097) |
| P2 | `CREATE_NO_WINDOW` on the spawns above | revert | shipped in 0.4.253 (#5097) |
| P3 | docs | — | done (#5097) |
| P4 | lab cells | — | both read 2026-12-21 |
| P5 | fleet read after the release | — | read 2026-12-23 on 0.4.254 |

## Acceptance criteria

- [x] AC1: every EXE custom action in the BUILT per-Machine MSI runs `roomlerdw.exe` (installer-smoke reads the
  `CustomAction` table), `EnableSystemContext` stays `Return='check'`, and the built launcher passes an exit code
  through.
- [x] AC2: lab, Win11 guest, per-Machine SystemContext, a console-window sampler at ≤50 ms: released → released
  shows the step windows (the failing test, first); released → candidate shows exactly one, the old product's
  removal; candidate → candidate shows none.
- [x] AC3: lab, an attended per-Machine install: the same three hops, or the reason the lab cannot run it.
- [x] AC4: field, after the release: the first update from a release with the fix on a fleet per-Machine
  SystemContext host (WINHOST-J): every step's start line says its console has no window, and the install succeeds.
- [x] AC5: docs updated/created with diagrams, linked from `docs/README.md`: `docs/installation.md`'s per-Machine
  steps section, and the launcher rule in `.claude/rules/installers.md` extended to the per-Machine MSI.

## Out of scope

- The per-user MSI, windowless since #3292.
- A downgrade to a release before the fix: its steps run its own binary directly, as today.
- An update whose `RegisterService` could not run leaves the device without its service, and the watcher does nothing
  about it. That, the launcher keeping no reason for a failed start, and a CI cell that fails a step through the launcher
  in a real install are [#5098](https://github.com/roomler/roomler-ai/issues/5098).

## Field log

| Date | Where | Read | Result |
|---|---|---|---|
| 2026-12-21 | two fleet per-Machine SystemContext hosts, read-only | the installer log of the last self-update | four steps on one hop, each reporting the session's real display and none the #3438 line (Evidence §1) |
| 2026-12-21 | a throwaway Windows 11 lab guest (build 26200), per-Machine, P4's SystemContext cell: three self-updates, a sampler of console windows every 11 ms or so ([the full read](https://github.com/roomler/roomler-ai/issues/5095#issuecomment-7929094681)) | the console windows on the desktop, hop by hop | released 0.4.251 → released 0.4.252: 4, one per step; released 0.4.252 → candidate 0.4.951: 1, the old product's removal; candidate 0.4.951 → candidate 0.4.952: 0, and all four steps say `console_window=no` |
| 2026-12-21 | the same guest image, P4's attended cell: the worker runs as the signed-in person ([the full read](https://github.com/roomler/roomler-ai/issues/5095#issuecomment-7930736369)) | the same | released → released: 3 recorded for 4 steps; released → candidate: 1, the old product's removal; candidate → candidate: 0, and all four steps say `console_window=no` |
| 2026-12-22 | four fleet per-Machine SystemContext devices, WINHOST-J among them, on the first hop onto the fix (to 0.4.253) | the installer log | the old product's removal has no `console_window` field, the one window still expected; the other three steps say `no` |
| 2026-12-23 | five fleet per-Machine SystemContext devices, WINHOST-J among them, on their first update FROM a release with the fix (0.4.253 → 0.4.254) | the installer log, the service, the device's row | 20 of 20 steps say `console_window=no`, the old product's removal included; the service runs and each device is online on 0.4.254 |
