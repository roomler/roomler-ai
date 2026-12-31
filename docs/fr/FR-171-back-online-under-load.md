# FR-171: On a busy Windows computer the device is back online seconds after its daemon ends, not when the load ends

**Issue:** [#3473](https://github.com/roomler/roomler-ai/issues/3473) · **Status:** claimed 2026-12-31. The fault and a
prototype of the design are measured on hosted runners ([Evidence](#evidence)). No step is merged, and nothing has been
read on a real device yet. Every `file:line` is at master `6a0dfd5d0a`; the agent's code there is 0.4.271's.

Paths: `app.rs`, `preflight.rs`, `presence.rs`, `signaling.rs`, `machine_guard.rs` and `win32_monitors.rs` are under
`agents/roomlerd/src/`; `supervisor.rs` and `orphan.rs` under its `win_service/`; `winlogon_token.rs` under its
`system_context/`; `caps.rs` under its `encode/`. `hub.rs` is `crates/modules/fleet/src/hub.rs`, `direct.rs` and
`tun.rs` are under `crates/tunnel-core/src/overlay/`.

## Goal

**What a person sees today.** A Windows computer is busy: a game, a render, a build, a virus scan. Its Roomler daemon
ends and starts again, by a crash, a stall, `roomler restart` or an update. The computer then shows as offline, and stays
offline until the *other* programs are done. That can be a minute or an hour. Remote control, `roomler exec` and
`roomler ssh` are all gone, exactly when somebody wants to look at the busy computer.

**What they see with this FR.** The computer is back in the list, and remote control and `exec` work, within half a
minute of the old daemon's end, while the load goes on. On a computer that is not busy nothing changes, except that the
start is a little shorter.

The mesh is not part of that promise: see [What it does not solve](#what-it-does-not-solve).

## Who is who

A Windows system install has three parties. The names are used the same way through this whole document.

- **The service** is `roomlerd service-run`. Windows starts it, and it starts and watches the worker.
- **The worker** is `roomlerd run`: the daemon that holds the connection to the server, the adapter and the pipe.
- **The next worker** is the one that the service starts after the worker ended.

An ending process also has two moments that are easy to take for one:

- **The exit code stands.** From here on no thread of the old worker runs our code again.
- **The signal.** Windows has closed everything the process had, its adapter included. Only now does a wait on the
  process return.

## Evidence

The first reading is the issue's own: a Windows 11 guest with 4 processors and eight programs at High priority. The
worker's exit code stood, and the signal came 80.6 s later. Two earlier runs on that guest read 53.5 s and 67.0 s.

The rest was read on 2026-12-31 on hosted `windows-2025` runners with 4 processors, with the published 0.4.271 or a test
build of it, a real service, a real adapter and a published server on the same runner. The load is eight busy programs at
High or AboveNormal priority. **Times count from the moment the exit code stands.** "Dials" is the moment the next
worker's own log says that it connects to the server.

| Under that load | Our priority | Rows | Dialled while the load ran | When |
|---|---|---|---|---|
| **0.4.271** | above or at the load, 5 rows at Normal | 36 | **0** | with the load's end: 75 s, or up to 400 s |
| the next worker started on the *exit time* Windows records | above, 5 rows at Normal | 34 | 3 | 43, 43, 140 s |
| started on the *exit code* | above | 18 | 16 | 35 to 76 s, two at 108 and 164 s |
| started on the exit code, **with the start repaired** | above or equal | 18 | **18** | **20 to 31 s** |
| start repaired, but started on the signal as today | above | 4 | 2 | 34 and 48 s |
| exit code, start repaired | **Normal, as shipped** | 6 | **0** | with the load's end |

Without a load 0.4.271 dials after 0.4 to 2.9 s, and with the same programs at Normal priority after 7 to 12 s.

So **three things are needed together**. An earlier start of the next worker is worth nothing while that worker's own
start waits for the load, and neither helps while our programs run below the load.

### The three waits

```mermaid
flowchart LR
    A["the exit code stands"] -->|"wait 1: other threads of the old worker<br/>are still inside Windows"| B["exit time"]
    B -->|"wait 2: Wintun's thread, 11 to 75 s"| C["signal:<br/>pipe, sockets, files free"]
    C -->|"at most 0.5 s, then the backoff"| D["the service starts<br/>the next worker"]
    D -->|"wait 3: the start itself"| E["first dial"]
```

1. **Before the exit time.** In 26 of the 36 rows of 0.4.271 even the exit time came only with the load's end, all ten
   graceful restarts among them. The cause is not proven. The suspect is a thread of ours that is inside a call to
   Windows, which waits for a system thread that gets no processor.
2. **Between the exit time and the signal.** Wintun's driver waits for its own receive thread, which runs at normal
   priority: 11 to 75 s. The pipe, the sockets, the ports and the open files are free only after it. The driver cannot
   be hurried from outside: raising that thread was refused in every try, on Windows Server 2022 and 2025.
3. **The next worker's own start.** Each of these is a wait of its own:

| Where | What it waits for | How long |
|---|---|---|
| before the first line of our code | the worker's console host, a second process at Normal priority that nobody reads ([installation.md](../installation.md#what-the-system-workers-console-carries-3438)); the flags are at `winlogon_token.rs:446` | to the load's end |
| `app.rs:2065` | the list of monitors, for a few lines in the log (`win32_monitors.rs:295`) | 24 to 38 s in three rows, to the load's end in others |
| `app.rs:5008` | the preflight checks (name, port, clock), which only write log lines | 5 s (`preflight.rs:26`) |
| `app.rs:5958` | the first look at whether the screen is locked, taken before the sampler's own thread starts (`presence.rs:540`) | 5 s |
| `signaling.rs:1407` | the first answer of the encoder probe, where none is cached | 10 s (`caps.rs:264`) |
| the local pipe | a second try to open it, `crates/localapi/src/lib.rs:5110` | 30 s, beside the dial |

With the console host and the monitor lines out of the way, a starved start still took 20 s, and 20 s is exactly the
three fixed waits one after the other.

### What the signal frees, and what is free before it

| What the next worker needs | When it is free |
|---|---|
| the machine's guard (`machine_guard.rs`) | with the thread that holds it: the next worker took it from 0.4 s after the exit code on, beside an old worker that was not gone |
| the local pipe | with the signal |
| the control connection | the server ends the old one as soon as the new one says hello |
| the Wintun adapter | with the signal; until then each try is refused after 4 to 23 s |
| the program file | until the signal it can be renamed, but not deleted |

## Design

### The word is the exit code

The service waits for the process handle today (`supervisor.rs:618-641`), so it learns of an end only at the signal. The
issue's triage asked for a handover: the worker lets go of everything itself, and says so. The measuring showed that no
handover is needed. Windows already says it, with the exit code, and no code of ours has to run in a process that is
ending, which a crash or a kill would skip.

```mermaid
sequenceDiagram
    participant O as old worker
    participant W as Windows
    participant S as service
    participant N as next worker
    participant H as server
    O->>W: ends (exit, crash or kill)
    W-->>S: the exit code stands
    Note over O,W: no thread of the old worker runs our code from here on
    alt the signal comes within 2 s (a computer that is not busy)
        W-->>S: signal
        S->>N: starts it, as today
    else no signal after 2 s
        S->>S: keeps the old one as "leaving", and says so in the log
        S->>N: starts it, with the process id and the birth time of the one leaving
    end
    par the fixed waits run beside each other, 10 s at most
        N->>N: lock reading, encoder probe
    and nobody waits for these
        N->>N: preflight, monitor lines
    end
    N->>H: hello: the device is online
    H-->>O: the server ends the old connection
    Note over N: remote control, exec and status work, the mesh waits
    W-->>N: signal: the adapter is free
    N->>N: starts the mesh
```

- **One question, one function.** `ended()` is true when the exit code is another one than "still running", or when the
  handle is signaled. The service's look at its worker (`supervisor.rs:618`) and its search for a worker that an
  earlier service left (`orphan.rs:281`, `:353`) ask it.
- **The 2 s bound.** A signal that comes within 2 s of the exit code leads to exactly today's path. That was so in all 47
  rows without a load or with one at Normal priority: 0.07 s in the middle, 1.7 s at worst. So a computer that is not
  busy sees no change at all.
- **A stop of the service keeps waiting for the signal** (`supervisor.rs:1981`, `:2007`), because an installer
  replaces files right after it, and the old program file cannot be deleted before the signal.
- **Only the service's SYSTEM worker is replaced early.** For a worker that runs as the signed-in person nothing changes:
  what it needs is free only with the signal.
- **At most two old workers may be leaving at once.** After that the service waits for the signal, as today.
- **Never two control connections.** The old worker runs no code any more: in 133 rows of the server's own records none
  opened a connection after its exit code stood. The server ends the old connection at the new hello (`hub.rs:1074`), and
  an old connection's end can never take the new one off the list (`hub.rs:1353`).

### The start does not wait in a row

- **Preflight writes lines, so nothing waits for it.** It runs beside the start.
- **The lock reading and the encoder probe count from the same moment**, so together they take 10 s at most, not 15 s
  after preflight's 5. The probe's own 10 s stay as they are: healthy computers have been read with a probe of up to 6.8 s
  (`caps.rs:260-264`), and a shorter bound would send half an answer for them. A computer that is not busy still says
  hello with its whole answer, and the interim answer of
  [#3439](https://github.com/roomler/roomler-ai/issues/3439) stays for the others.
- **No console host.** The worker is started without a console, so there is no second process that has to run first. The
  danger is in the worker's children: a console program whose parent has no console gets a window of its own, in front of
  the person, unless it is started with `CREATE_NO_WINDOW`. So every start of a program is checked for it, by a test.
- **The monitor lines are written beside the start.**

### Our control part runs above the load

The key is `control_priority`: `normal` (the default), `above` or `high`. It ships switched off, is read on a few devices
first, and only then becomes the default. High is a setting for somebody who needs it,
never the default. Capture, encoders and child programs stay at Normal in a running daemon, so the person's own programs
keep their processor. The design first said "only the main thread and the runtime's, all the time". The lab of step 4
refused both halves of that, so it became:

| When | What is raised | The reading behind it |
|---|---|---|
| a SYSTEM worker's start, until its control connection stands, 120 s at most | the whole process, by its class | with those threads alone, 8 of 10 starts beside programs at AboveNormal had not dialled when the load ended: the start waits for threads that are only born then, and a thread is born at its class's priority |
| after it, only while the runtime is late (no answer for 2 s, and for a minute after) | the main thread and the runtime's workers | the same threads carry the mesh. Raised all the time they were not shown to be free: on one of two machines with 2 processors, a fast copy that was sent made an ordinary program 13 ms later in the 99th percentile, and the bar was 5 ms. Beside programs at Normal the runtime is not late, and nothing was raised in 240 readings |

How it is built, and what it does not do:
[remote-control.md §19.8.10](../remote-control.md#19810-the-control-part-above-normal-3473-fr-171).

### The mesh waits for the adapter

The next worker is told which process is leaving. It starts everything except the mesh, and starts the mesh when that
process is gone. Without that it would ask Windows for an adapter that is not free, up to 23 s a try on a thread of the
runtime (`tun.rs:6167`). It would also take another UDP port than the one that every firewall between knows
(`direct.rs:1743`), and keep it for its whole life. `roomler status` says what the mesh is waiting for. This is read from
the code, not measured.

### Old and new versions together

| Service | Worker | What happens |
|---|---|---|
| old | new | the worker is told of nobody, and starts its mesh at once, as today |
| new | old | the worker ignores what it is told. Its adapter tries fail and are repeated, as today; control is back early |
| both change in an update | | the installer stops the service first, and a stop waits for the signal, as today |

### If something goes wrong

| What | Then |
|---|---|
| the old worker never leaves | control works, the mesh stays down and `roomler status` says why; a restart of Windows helps. Today the whole device is offline |
| no exit code comes | nobody told the worker to end. That is the watchdog's case, and it is unchanged |
| the early start itself makes trouble | `early_start_after_secs = 0` in the machine's config is today's behaviour. The service reads it at each decision, as it reads `overlay_netd` (`supervisor.rs:1615-1654`) |

## Alternatives

| Alternative | Why not |
|---|---|
| repair the start only (steps 1 and 2) | It ships first, because it helps every start under load. It is not enough: where the exit time is held, the device stays offline for the whole load (2 of 4 rows) |
| raise the driver's thread for the exit | refused by Windows, every time |
| start on the exit time, or a handover between the workers | 3 of 34 rows: the exit time is what is held, and an ending process runs nothing of ours |
| close the Wintun session before the exit | it waits for the same thread, and a crash or a kill never gets there |
| the adapter in a process of its own | the only one that would save the mesh too. A program of its own, for later |

## Phases

One pull request each. Steps 1 to 4 do not depend on each other; step 6 needs 1, 4 and 5. Nothing that changes the agent
merges before 2027-01-04.

| Step | What | Tests, failing on master first | Way back | Fleet |
|---|---|---|---|---|
| 1 | the worker has no console host; the monitor lines are off the start's path | the flags of each way a worker is started; a check over every start of a program in the daemon; a shell over `roomler ssh` and a command in a terminal on a hosted runner | decided in the step's PR | canary first: a child without the flag shows a window |
| 2 | preflight beside the start; the lock reading and the probe's first answer count from one moment | a paused clock, and a look that never answers | none: no answer is given up that was waited for before | with the release |
| 3 | the local pipe is tried every 0.5 s for a minute, then every 30 s as today, and says so once | the first instance held for 3 s | none | with the release |
| 4 | the control part above Normal: the start as a whole, the running daemon only while it is late | the lab's rows under a Normal load and above it, and the price for an ordinary program; in a running daemon the capture and encoder threads stay at Normal, the children always | the setting itself; it ships off | canary, then the default |
| 5 | the mesh waits for the process that is leaving; the adapter is made off the runtime's threads | a stand-in process that leaves late | without the word from the service it starts at once, as today | with the release |
| 6 | the exit code is the word, the 2 s, the list of those leaving | a table of `ended()`; stand-in workers: not before 2 s, never a person's worker, never a third | `early_start_after_secs = 0` | canary, last |
| 7 | docs | — | — | — |

What each step is worth, read in the lab, from the worker's birth to its first dial:

| Step | Under a Normal load | Under a load above ours |
|---|---|---|
| 1 | 4.5 s becomes 2.0 s | the start no longer waits for the load's end |
| 2 | — | up to 10 s less |
| 3 | — | `roomler status` answers at once and not up to 30 s later |
| 4 | 6.1 s becomes 3.7 s on Windows 2025 and 24.2 s becomes 13.3 s on Windows 2022, read in step 4's own form. With step 1, and whole processes raised by hand, 2.0 s became 1.2 s | without it step 6 does nothing: 0 of 6 rows |
| 6 | — | the fault itself: 20 to 31 s, not the length of the load |

## Acceptance criteria

Each is read on a real Windows computer with a system install, and each red reading comes first, on the release before.
"The log" is `roomlerd.log`, and the service's own lines are in `roomlerd-service.log`, both in `service-logs`.

- [ ] **AC1 (step 1).** After a restart of the daemon the worker has no `conhost.exe` child. For a day no window that the
  person did not open appears on a device where somebody works. A shell over `roomler ssh`, `roomler exec` and a remote
  session's clipboard and file transfer work as before.
- [ ] **AC2 (step 2).** On a device whose lock reading or preflight does not answer, the log's `connecting to signaling
  server` comes at most 10 s after `agent starting`. On the release before it is up to 20 s. On a device that is not
  busy the first hello still names its hardware encoders.
- [ ] **AC3 (step 3).** After a restart in which the old worker's pipe is still held for some seconds, `named-pipe
  listener up` follows within 1 s of the old worker's end. The log holds one line about the wait, not one for each try.
- [ ] **AC4 (step 4).** On the canary devices, with eight busy programs at Normal priority, birth to first dial is shorter
  than on the same device with the setting off, five starts each. Four minutes after each start the process stands at
  Normal and none of its control part's threads is raised, and no child program was ever above Normal. In a week of ordinary use the log holds no
  `the runtime was late` line from a time when no other program ran above Normal.
- [ ] **AC5 (step 5).** While an old worker is leaving, `roomler status` says that the mesh waits for it. The mesh is up
  within 10 s of its end, on the same UDP port as before.
- [ ] **AC6 (step 6), the fault itself.** Eight busy programs at AboveNormal priority on a test computer, the server
  elsewhere. The daemon is ended three times and restarted three times. Each time the server has the next worker's hello
  within 40 s of the old one's exit code, while the load still runs, and the device's row says online. On the release
  before, none of the six comes back before the load ends.
- [ ] **AC7 (step 6), nothing else changes.** On the same computer without a load the next worker starts within 3 s, and
  the service's log says nothing of a worker that is leaving. An update and an uninstall replace and remove the program
  files as before.
- [ ] **AC8 (step 6), one connection.** In AC6's six rows the server never holds two control connections of the device
  that both answer.
- [ ] **AC9 (step 7). Docs.** Updated in house style with diagrams, and linked from `docs/README.md`: how a worker ends
  and the next one starts, and what a person can set, in `docs/installation.md`.

## What it does not solve

- **The mesh under load.** In no row did the adapter come back before the load ended: the mesh waits for the old worker's
  signal and for Windows' own network services, which are starved too. So under load remote control, `exec` and `status`
  are back, and addresses in the private network are not.
- **A crash's own wait.** When the worker crashes under such a load, Windows starts its crash reporter at Normal
  priority. It gets no processor, so 120 to 240 s pass before there is an exit code at all, and the code is then our own
  watchdog's. This FR counts from the exit code and does not shorten that wait.
- **A load above ours.** AboveNormal holds against programs at Normal and AboveNormal (4 of 4 rows). It does not hold
  against programs at High, which is the load of the original report. Few programs run there.
- **The server's name.** Windows' name service stands at Normal, so beside programs at AboveNormal the lookup itself waits:
  with a name the connection stood within 10 s of the dial in 11 of 32 starts, with an address in 8 of 8 (step 4's lab,
  `windows-2025`, the server on the same runner).

## Open points

- **O1.** The wait of a crash before its exit code: measured, no design yet. A question of its own.
- **O2.** Why the exit time is held to the load's end. Not proven, and the design does not depend on it.
- **O3.** "The connection is back" can hardly be read on one runner, because the server there starves too: a hello was
  answered under load in 9 of 36 early rows. AC6 therefore wants the server on another computer.
- **O4.** Closed by step 4's lab: threads alone are not enough for the start, and raised all the time not shown to be free
  in a running daemon.

**Ruled by the coordinator on 2026-12-31:** the bound of 2 s; AboveNormal and only for the main and the runtime threads,
off until the canary; a signed-in person's worker stays as today; the three waits at the same time, and no shorter bound for
the probe; at most two leaving; O1 stays open. Step 4's lab asks for more than that ruling at the start (the whole process)
and for less in a running daemon (only while it is late); accepted the same day, because it ships off
and a canary comes first.

## Out of scope

- Changing Wintun: a bounded wait in the driver, or a thread that does not depend on the scheduler, is upstream's.
- An adapter in a process of its own.
- A per-user install, whose worker no service watches.
- Linux and macOS: there the process is reaped as soon as it has ended, and nothing of this was measured.

## Related

- [#3440](https://github.com/roomler/roomler-ai/issues/3440) and
  [#3291](https://github.com/roomler/roomler-ai/issues/3291): the DNS purge at a stall's exit and at the start, each
  bounded.
- [#3439](https://github.com/roomler/roomler-ai/issues/3439): the interim answer of the encoder probe.
- [#3471](https://github.com/roomler/roomler-ai/issues/3471): the start waits for no look at the network; its last part,
  #5546, is what step 5 builds on.
- [#3438](https://github.com/roomler/roomler-ai/issues/3438): the console host that nobody reads.

## Field log

| Date | Where | What |
|---|---|---|
| 2026-11-04 | a Windows 11 guest, 4 processors, eight programs at High | the issue: the signal came 80.6 s after the exit code, and the next worker started at the load's end |
| 2026-12-31 | hosted runners, `windows-2025` | 0.4.271 red in 36 of 36 rows under load. The prototype (exit code as the word, no console host, no monitor lines, our priority not below the load) dialled 20 to 31 s after the exit code in 18 of 18. No product code was changed |
| 2026-12-31 | — | Claimed. The design is ruled on; the steps start as drafts |
| 2026-12-31 | hosted runners, `windows-2022` and `windows-2025` | Step 4's lab, in its own form (`control_priority`). Beside eight programs at Normal, birth to first dial 24.2 s became 13.3 s and 6.1 s became 3.7 s. Beside eight at AboveNormal a running daemon was silent for 47 and 185 s, and with `above` for 25 and 28 s. No runtime was late beside programs at Normal, so nothing was raised there |
