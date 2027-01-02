# FR-171: On a busy Windows computer the device is back online seconds after its daemon ends, not when the load ends

**Issue:** [#3473](https://github.com/roomler/roomler-ai/issues/3473) · **Status:** claimed 2026-12-31. The fault and a
prototype of the design are measured on hosted runners ([Evidence](#evidence)). No step is merged, and nothing has been
read on a real device yet. Every `file:line` is at master `6a0dfd5d0a`; the agent's code there is 0.4.271's.

Paths: `app.rs`, `preflight.rs`, `presence.rs`, `signaling.rs`, `machine_guard.rs` and `win32_monitors.rs` are under
`agents/roomlerd/src/`; `supervisor.rs` and `orphan.rs` under its `win_service/`; `winlogon_token.rs` under its
`system_context/`; `caps.rs` under its `encode/`. `hub.rs` is `crates/modules/fleet/src/hub.rs`, `direct.rs` and
`tun.rs` are under `crates/tunnel-core/src/overlay/`. `last_address.rs` is step 8's, beside `app.rs`.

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
3. **The next worker's own start.** Each of these is a wait of its own (anchors at `6a0dfd5d0a`,
   before any of the steps):

| Where | What it waits for | How long |
|---|---|---|
| before the first line of our code | the worker's console host, a second process at Normal priority that nobody reads ([installation.md](../installation.md#what-the-system-workers-console-carries-3438)); the flags are at `winlogon_token.rs:446` | to the load's end |
| `app.rs:2060` | the list of monitors, for a few lines in the log (`win32_monitors.rs:295`) | 24 to 38 s in three rows, to the load's end in others |
| `app.rs:4991` | the preflight checks (name, port, clock), which only write log lines | 5 s (`preflight.rs:27`) |
| `app.rs:5915` | the first look at whether the screen is locked, taken before the sampler's own thread starts (`presence.rs:540`) | 5 s |
| `signaling.rs:1407` | the first answer of the encoder probe, where none is cached | 10 s (`caps.rs:264`) |
| the local pipe | a second try to open it, `crates/localapi/src/lib.rs:5175` | 30 s, beside the dial |

With the console host and the monitor lines out of the way, a starved start still took 20 s, and 20 s is exactly the
three fixed waits one after the other.

**And one more, behind the start's own.** "Connecting" in the log is not yet a connection. With steps 1 to 3 the daemon
said it 10 s after its start under a load above ours (20 s with step 1 alone), and in 9 of 10 such starts nothing reached
the server before the load ended. What stood between was the lookup of the server's name: Windows' DNS client answers it,
a process at Normal priority. With the server named by its address the same starts dialled at once, 10 of 10. That is step 8.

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
- **A stop of the service keeps waiting for the signal** (`supervisor.rs:1961`, `:1987`), because an installer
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

### What a start asked other Windows services

The three waits above were found one at a time. Step 9 read the whole way, from the service's birth to its worker's first
dial, with the time of every statement and the stack of every wait. A call to another Windows service is answered within a
millisecond on a computer that is not busy. Under a load above ours it stands until that service gets the processor. Read
in 45 loaded starts, with steps 1, 2, 3 and 8 in the program:

| Who | What it asks | Longest | Rows of 500 ms or more | Does the dial need it? | Step 9 |
|---|---|---|---|---|---|
| the service | `netsh`: delete the daemon's firewall rule and add it again | 10.0 s, its bound | 45 | the rule yes, before the worker's first bind (#1698); a new one only where none stands | it reads the store first and runs `netsh` only where exactly this rule is missing |
| the worker | the power service: tell me before the computer sleeps | 65 s | 0, and 1 of 30 in the rows of step 8 | no | on a thread of its own, as on Linux and macOS |
| the worker | the service manager: does the service run? | 9.4 s | 17 | no, only who launches the desktop app | inside the task that launches it |
| the service | the service manager: I am running | 6.3 s | 36 | no | stays, see below |
| the service | the security service, to read the text of its log folder's access list | 7.1 s | 19 | the list yes, the question no | stays, see below |
| the worker | the encoder probe, a program of our own | 10.0 s, its bound | 45 | its first answer, as ruled | stays |

⚠️ **The firewall rule was the worse half.** A `netsh` that is given up is not ended, it goes on by itself. Under load the
delete took effect when the load ended, long after the add had been left out: in 30 loaded starts of 30 the computer had
the right rule before the start and none after it. The worker makes it again when its mesh adapter comes up, 1 to 46 s
later. With the mesh switched off it was still missing a minute after the load in two rows of three. Whoever binds a port
in that gap from a person's session can meet Windows' own question about it, whose answer leaves Block rules (#1698); that
is possible by the code and was not read.

With step 9 the worker is born 7.2 s after the service instead of 17.1 s, at the median of the loaded starts, and the slowest
start reaches its first dial after 28 s instead of 47 s. The longest that is left is the probe's 10 s and what Windows
itself needs to begin the service.

What a start loses by not waiting: a computer that goes to sleep while the power service has not answered yet does not
announce that one sleep. Nothing else waits for these answers.

Two waits of the service itself stay. "I am running" comes before the worker on purpose, because a stop is only sent to a
service that runs. The access list still took 2.3 to 4.7 s in 15 of 32 loaded starts with step 9. Windows asks at the first
such text of a process, whatever it says, so the texts that the service reads at its start change together, in step 10.
Neither is the whole of what comes before the service's first line: Windows takes up to 7 s to begin the program, and up to
22 s until the service manager hands the start over.

A cell keeps it so (`start_path_tests.rs`): it reads the functions a start runs through and fails on a call to another
service that is not given to a thread or a task. It does not see a call one function deeper, or one inside a library.

### Our control part runs above the load

The threads that hold the connection, not the whole daemon, run at AboveNormal: the main thread and the runtime's. Capture,
encoders and child programs stay at Normal, so the person's own programs keep their processor. It ships switched off, is
read on a few devices first, and only then becomes the default. High is a setting for somebody who needs it, never the
default: it could take the processor away from the person at the computer.

### The mesh waits for the adapter

The next worker is told which process is leaving. It starts everything except the mesh, and starts the mesh when that
process is gone. Without that it would ask Windows for an adapter that is not free, up to 23 s a try on a thread of the
runtime (`tun.rs:6174`). It would also take another UDP port than the one that every firewall between knows
(`direct.rs:1741`), and keep it for its whole life. `roomler status` says what the mesh is waiting for. This is read from
the code, not measured.

### The server's address outlives the restart

A start dials the address at which its server answered last, when the lookup of the name has not come back within 2 s.

- **What is kept.** The address on which a control connection stood: TLS by the server's name, then the websocket. The
  last four of a server, in `server-addresses.json` beside `config.toml`, written as the restart record there is.
- **The lookup goes on beside it**, and the connection that stands first is taken. When the lookup answers first, its
  address is dialled as ever.
- **The name is checked as ever.** Whatever address is dialled, TLS asks for the server's name. A server without TLS, or
  one named by an address, gets none of this.
- **One source.** The daemon's memory of names learns the address the connection stands on, as old as can be: `/derp`
  goes there too, and any lookup's answer replaces it. What an exit node's default route leaves out begins with it and
  [follows the name from there](../overlay-exit-nodes.md#the-servers-addresses-follow-its-name-fr-171).
- **The 2 s.** In 1200 lookups of public names on four hosted systems, each after the cache was emptied, none took 2 s
  and four took over 1 s. Windows and macOS ask again 1 s after a question that was lost, and had their answer after
  1.0 s, 40 of 40. Linux' systemd-resolved asks again after 5 s, so there one lost question is enough to dial the address
  of before. That does no harm.
- **Every system has it.** The fault was read on Windows, but a silent DNS server at a start does the same everywhere.
- **What it does not reach.** A start that stands before it dials. In one of ten starts with steps 1 to 3 and this one,
  the registration for Windows' sleep notices (`app.rs:5977`), a call on the start's path, came back after 65 s, with
  the load's end; in the other nine within 1 ms. Step 9 has it since.

### The new daemon's status beside a held pipe

The local pipe is free only with the old worker's signal. Until then Windows refuses its name to the next worker, and lets a
command open the old pipe, where nobody answers any more: `roomler status` waited there until the old worker was gone.

So a worker that runs as SYSTEM answers one question on a second pipe while the local one is refused to it: its status.

| | |
|---|---|
| **Name** | `\\.\pipe\ProtectedPrefix\Administrators\Roomler\status-1`, and `status-2` where the first is taken: with two old workers leaving, the younger one may still hold `status-1` |
| **When** | from 2 s after the local pipe's first refusal until it is this worker's, as the service's own bound. A restart without a load never gets there |
| **What it takes** | `Status`. Everything else is refused, and no other request reaches the daemon. One question a connection, 4 KB, four at a time. A client has 5 s to ask and 5 s to take the answer; what the worker needs between the two does not count, up to 60 s |
| **Who makes it** | below this prefix Windows lets only administrators and SYSTEM create a pipe. Microsoft does not document it, so cells hold it. Where the worker cannot create it there is none, with one line in the log |
| **Who believes it** | `roomler status`, and only where its owner is SYSTEM |

`roomler status` asks the local pipe first, alone for a second. An answer there ends it, as ever. Without one it asks the
second pipe too, and the first answer wins. A line on stderr then says that another process holds the local pipe, and after
five minutes that a restart of Windows helps; `--json` prints the status alone.

On the computer this is for, a worker can need 8 s and more for each answer. So neither pipe's open question is ended for the
other, and a pipe that is there is waited for: the local one also when all its ends are taken, the second one whatever the
local one does. Without an answer that is an error after 60 s, where the command had no end before. Where neither pipe is
there, the command ends at once, as before.

`roomler restart` counts such a daemon as back and says what has to wait. The companion and the setup wizard go on over the
local pipe, so they wait for it, to their end as before, and then say who holds it. Every other command is as it was: it works
once the old worker is gone. More in [desktop-companion.md](../desktop-companion.md#35-while-another-process-holds-the-pipe-3473)
and [security-baseline.md](../security-baseline.md#4--the-device-plane).

### Old and new versions together

| Service | Worker | What happens |
|---|---|---|
| old | new | the worker is told of nobody, and starts its mesh at once, as today |
| new | old | the worker ignores what it is told. Its adapter tries fail and are repeated, as today; control is back early |
| | a `roomler` from before the second pipe | it knows the local pipe alone, as today |
| | a worker from before it, and a newer `roomler` | no second pipe. `roomler status` has its end after 60 s |
| both change in an update | | the installer stops the service first, and a stop waits for the signal, as today |

### If something goes wrong

| What | Then |
|---|---|
| the server has moved since (step 8) | the dial to the old address fails or hangs, and the lookup's address is dialled as soon as it is known, as today |
| the server is there and restarts at that moment | that dial fails, the loop pauses as after any other, and the next dial goes there again |
| the lookup fails, and an address of before takes the connection without a word | that dial lasts to its end at 30 s, and the next lookup is asked only then: the device can be back up to about 15 s later than without this step. It is so for each such dial, and never for good |
| the server has moved, and the old one still answers with its name proven | the device connects there and stays until that connection ends. What is kept has no age. A server that is given up has to be stopped, as for every device that was connected to it at the move |
| another machine is at the old address now, or the laptop is in a network with the same private address | it cannot prove the server's name, so it is told nothing; an answer of its own is not taken for the server's |
| a VPN, a middlebox or split DNS gives the name another address here | that lookup answers, and its address is dialled. A lookup slower than 2 s meets the address of the network before: it stands only if the server is really there |
| a person changes `server_url` | what is kept is by host and port, so the new server has nothing kept until it was reached once |
| the file is lost, damaged, too large or from a later version | the start has the lookup alone, as today |
| the old worker never leaves | control works. After five minutes the mesh tries as it does today: it comes up beside the old worker if that one has closed its adapter; if not, `roomler status` says why and that a restart of Windows helps, and the mesh is back by itself once the old worker goes. Today the whole device is offline. `roomler status` answers all the time; the other commands and the app need the local pipe, so they need that restart |
| no exit code comes | nobody told the worker to end. That is the watchdog's case, and it is unchanged |
| the early start itself makes trouble | `early_start_after_secs = 0` in the machine's config is today's behaviour. The service reads it at each decision, as it reads `overlay_netd` (`supervisor.rs:1615-1640`) |

## Alternatives

| Alternative | Why not |
|---|---|
| repair the start only (steps 1 and 2) | It ships first, because it helps every start under load. It is not enough: where the exit time is held, the device stays offline for the whole load (2 of 4 rows) |
| raise the driver's thread for the exit | refused by Windows, every time |
| start on the exit time, or a handover between the workers | 3 of 34 rows: the exit time is what is held, and an ending process runs nothing of ours |
| close the Wintun session before the exit | it waits for the same thread, and a crash or a kill never gets there |
| the adapter in a process of its own | the only one that would save the mesh too. A program of its own, for later |

## Phases

One pull request each. Steps 1 to 4 do not depend on each other; step 6 needs 1, 4 and 5. Step 8 needs
[#5522](https://github.com/roomler/roomler-ai/pull/5522), the memory of names it adds to. Nothing that changes the agent
merges before 2027-01-04.

| Step | What | Tests, failing on master first | Way back | Fleet |
|---|---|---|---|---|
| 1 | the worker has no console host; the monitor lines are off the start's path | the flags of each way a worker is started; a check over every start of a program in the daemon; a shell over `roomler ssh` and a command in a terminal on a hosted runner | decided in the step's PR | canary first: a child without the flag shows a window |
| 2 | preflight beside the start; the lock reading and the probe's first answer count from one moment | a paused clock, and a look that never answers | none: no answer is given up that was waited for before | with the release |
| 3 | the local pipe is tried every 0.5 s for a minute, then every 30 s as today, and says so once | the first instance held for 3 s | none | with the release |
| 4 | the control part above Normal | the lab's rows under a Normal load, with threads and not whole processes; the capture and encoder threads and the children stay at Normal | the setting itself; it ships off | canary, then the default |
| 5 | the mesh waits for the process that is leaving; the adapter is made off the runtime's threads | a stand-in process that leaves late | without the word from the service it starts at once, as today | with the release |
| 6 | the exit code is the word, the 2 s, the list of those leaving. Before it, in a pull request of its own on top of step 3: the new daemon's status can be read while the old worker still has the local pipe, also when that one never leaves ([the second pipe](#the-new-daemons-status-beside-a-held-pipe)) | a table of `ended()`; stand-in workers: not before 2 s, never a person's worker, never a third; `roomler status` beside a pipe that stays held | `early_start_after_secs = 0` | canary, last |
| 9 | the start asks no other Windows service for what the dial does not need, and leaves a firewall rule that stands | a registration that is never answered; a rule that stands; a check over the functions a start runs through | none: no answer is given up that the dial needs | with the release |
| 10 | the service asks the security service for no access list at its start: one function in `agent-core` builds each from a constant list, and the text stays its definition | each list built equals the one Windows makes of its text, entry by entry; then the lab's rows, to show that the wait is gone and has not moved | none | with the release, after 9 |
| 7 | docs | — | — | — |
| 8 | a start dials the address its server answered at before, beside a lookup that takes over 2 s | a silent DNS server in a network namespace, with a server that proves its name; another machine and a refusal at the old address; an exit node set | the file can be deleted; it is written again at the next connection | with the release |

**Step 9** came out of the reading for step 8: three questions to other Windows services leave the way to the dial. It was
read with the drafts of steps 1, 2, 3 and 8 in the program, before and after.

What each step is worth, read in the lab, from the worker's birth to its first dial:

| Step | Under a Normal load | Under a load above ours |
|---|---|---|
| 1 | 4.5 s becomes 2.0 s | the start no longer waits for the load's end |
| 2 | — | up to 10 s less |
| 3 | — | `roomler status` answers at once and not up to 30 s later |
| 4 | 4.5 s becomes 1.8 s; after step 1, 2.0 s becomes 1.2 s. Read with whole processes raised, not threads | without it step 6 does nothing: 0 of 6 rows |
| 6 | — | the fault itself: 20 to 31 s, not the length of the load |
| 8 | — | the server by its name: from "connecting" to the hello 42 to 64 s, with the load's end, becomes 4.0 to 4.1 s |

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
- [ ] **AC4 (step 4).** On the canary devices the control part's threads run at AboveNormal, and capture, encoders and
  child programs at Normal. With eight busy programs at Normal priority, birth to first dial is shorter than on the same
  device with the setting off, five starts each.
- [ ] **AC5 (step 5).** While an old worker is leaving, the server has the device online, its address in the private
  network shows as offline to its peers, and the log says what the mesh waits for. `roomler status` and the app say it
  too, as soon as the local pipe is the new daemon's. The mesh is up within 10 s of the old worker's end, on the same
  UDP port as before.
- [ ] **AC6 (step 6), the fault itself.** Eight busy programs at AboveNormal priority on a test computer, the server
  elsewhere. The daemon is ended three times and restarted three times. Each time the server has the next worker's hello
  within 40 s of the old one's exit code, while the load still runs, and the device's row says online. On the release
  before, none of the six comes back before the load ends.
- [ ] **AC7 (step 6), nothing else changes.** On the same computer without a load the next worker starts within 3 s, and
  the service's log says nothing of a worker that is leaving. An update and an uninstall replace and remove the program
  files as before.
- [ ] **AC8 (step 6), one connection.** In AC6's six rows the server never holds two control connections of the device
  that both answer.
- [ ] **AC11 (step 9), the firewall rule stays.** On AC6's computer, with the load, the service is stopped and started five
  times. After each start and again a minute after the load's end, exactly one `Roomler UDP-In (roomlerd)` rule stands, and
  the service's log says `is already current; netsh did not run`. On the release before, the rule is gone when the load ends.
- [ ] **AC12 (before step 6), the status beside a held pipe.** With the packaged program, another process holds
  `\\.\pipe\roomler` and answers nobody, and the service is started. `roomler status`, run by a person who is signed in and is
  no administrator, gives the new daemon's status within 5 s and says that another process holds the local pipe. With
  `--json` it prints the same status and no such line. Once that process is gone, `roomler status` and `roomler config ls`
  answer over the local pipe, and the second pipe is closed. On the release before, `roomler status` has no answer for as
  long as the pipe is held.
- [ ] **AC9 (step 7). Docs.** Updated in house style with diagrams, and linked from `docs/README.md`: how a worker ends
  and the next one starts, and what a person can set, in `docs/installation.md`.
- [ ] **AC10 (step 8), the server by its name.** Eight busy programs at AboveNormal priority on a test computer whose
  server is elsewhere and is named by a name. The service is stopped and started five times. Each time the log says
  `connected at the address of before` and the server has the hello within 15 s of `agent starting`, while the load
  still runs. On the release before, the hello comes with the load's end. Without a load the log never says
  `dialling the address it was reached at before`, five starts.

## What it does not solve

- **The mesh under load.** In no row did the adapter come back before the load ended: the mesh waits for the old worker's
  signal and for Windows' own network services, which are starved too. So under load remote control, `exec` and `status`
  are back, and addresses in the private network are not.
- **A crash's own wait.** When the worker crashes under such a load, Windows starts its crash reporter at Normal
  priority. It gets no processor, so 120 to 240 s pass before there is an exit code at all, and the code is then our own
  watchdog's. This FR counts from the exit code and does not shorten that wait.
- **A load above ours.** AboveNormal holds against programs at Normal and AboveNormal (4 of 4 rows). It does not hold
  against programs at High, which is the load of the original report. Few programs run there.

## Open points

- **O1.** The wait of a crash before its exit code: measured, no design yet. A question of its own.
- **O2.** Why the exit time is held to the load's end. Not proven, and the design does not depend on it.
- **O3.** "The connection is back" can hardly be read on one runner, because the server there starves too: a hello was
  answered under load in 9 of 36 early rows. AC6 therefore wants the server on another computer.
- **O4.** Step 4 was measured with whole processes raised. Its own PR reads it again with threads.

**Ruled by the coordinator on 2026-12-31:** the bound of 2 s; AboveNormal and only for the main and the runtime threads,
off until the canary; a signed-in person's worker stays as today; the three waits at the same time, and no shorter bound for
the probe; at most two leaving; O1 stays open.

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
| 2026-12-31 | hosted runners, `windows-2025` | Step 9, every statement of a start timed. Before, 45 loaded starts: from the start asked for to the first dial 20.7 / 34.1 / 47.5 s (least, median, most), and the firewall rule gone in 6 of 6 looks after the load. With it, 32 loaded starts: 15.5 / 23.7 / 28.0 s, `netsh` in none of 50 starts, and the rule there in every look of 6 starts. Without load the median went from 376 to 221 ms |
| 2026-12-31 | — | Claimed. The design is ruled on; the steps start as drafts |
| 2026-12-31 | hosted runners, `windows-2025`, the server by a name and over TLS, its front not under the load | Step 8, with steps 1 to 3 in both builds, eight programs at AboveNormal. Without it the hello came 42.5 to 63.8 s after "connecting", 10 of 10, nine of them with the load's end. With it 4.0 to 4.1 s in 9 of 9 by the address of before; the tenth stood before it dialled, at the registration for sleep notices. The front answered a client outside the load within 12 ms in every row. Not read: what follows the hello, because the test server behind that front stood under the load and mostly answered with its end |
