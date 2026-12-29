# FR-164: One lock state — every part of the agent reads the console's lock from the session's own lock state

**CLOSED 2026-12-29, field-verified** (#4853) on agents 0.4.246 to 0.4.263. The lock after a drop (AC9) was read on
Windows and on Linux. Its clause about another account was read on Linux alone; on Windows the unit cells hold it. How it
works today: [`remote-control.md`](../remote-control.md#windows-one-lock-state-fr-164) §5.1d, and
[`privacy-mode.md`](../privacy-mode.md#a-dropped-session-the-lock-waits-20-seconds-4853) for the 20 s after a drop.

**Anchors:** master `c8db06e895` (closed 2026-12-29): this spec is the record of the work, and its line anchors read at that
commit, except where a section names another.

**Issue:** [#4853](https://github.com/roomler/roomler-ai/issues/4853) · **Status before the close:** claimed with #4853. P1 merged as
#4862 and rides agent-v0.4.245; P2a merged as #4882, gives each kind of lock read one read in flight, bounded, with a
ceiling for a read that never returns and a kill switch of its own, and rides agent-v0.4.246; P2's field reads are of 2026-12-10
and 2026-12-26. P3 lets the lock at a session's end wait up to 20 s after a drop (D7), merged as #5289 and rides
agent-v0.4.262; its field reads (AC9) are of 2026-12-27 and 2026-12-29 (the field log).

## Goal

Every part of the agent that asks whether the console is locked gets its answer from one place: the lock state of the
session the device shows, as Windows reports it for that session (WTS). That session is the daemon's own, or the
console's for a daemon in session 0, by the daemon's one definition of the screen's session. A per-user install used
over Remote Desktop so reads the session it runs in, not the one at the console, which belongs to someone else then.
The input desktop's name stays the answer to a different question, whether input reaches the desktop this process is
attached to, and it answers the lock question only when the session's own state cannot be read. The idle reading that
decides `lock_on_end = auto` counts a person's input, never the agent's own.

- One function answers, and the answer names the reading that gave it: `source=wts`, `source=desktop`, or
  `source=none` when neither could.
- A guard fails the tests when code outside `lock_state` calls a raw probe, so the next caller cannot pick the other
  source by accident.
- A kill switch per device, set at the device only, gives each caller back the reading it had before.
- Off Windows nothing changes.

## Evidence

The architecture this FR changes, read on master `727a52b16`:

| What | Where (master `727a52b16`) | What follows |
|---|---|---|
| Two probes answer "is the console locked": the input desktop's name (`probe_lock_state`, through `OpenInputDesktop`) and the console session's own lock state (`probe_lock_state_service`, through WTS's `WTSSessionInfoEx`) | `agents/roomlerd/src/lock_state.rs:212`, `:233` | one question has two answers, and each new caller picks one |
| The input desktop's name depends on the caller's window station: from the service's station it is that station's own `Default`, whatever the console shows (FR-34 P3b) | `lock_state.rs:221-232` | where a caller runs changes what it reads |
| The input desktop's name answers another question, whether input reaches the desktop this process is attached to: a UAC prompt or Ctrl+Alt+Del moves it as a lock does | `lock_state.rs:24-34`, `:43-50` | the right reading for capture and input, which bind to that desktop |
| Who reads which: consent's notice reads WTS, then the name (FR-34 P3b); the cross-adapter trigger reads WTS alone (FR-135 R17); `lock_on_end`, keep busy, presence (and through it display match) and the capture path's monitor read the name alone | `signaling.rs:5770-5771`, `system_context/gpu_cross.rs:433`, `lock_on_end.rs:273`, `keep_busy/host_win.rs:67`, `presence.rs:344`, `lock_state.rs:416` | one fact, read two ways, by caller |
| `auto`'s idle reading is the session's raw idle clock, which the controller's injected input and keep busy's own moves move too; presence's tracker already tells a person's input from the machine's | `lock_on_end.rs:281-283`, `presence.rs:126-139` | `auto` reads the tracker (AC3) |

## Design

### One question, one function

```mermaid
flowchart TD
    Q["console_lock(caller)"] --> K{"lock_from_session on?"}
    K -- "off: the kill switch" --> B["the reading this caller had before FR-164<br/>(Caller::before)"]
    K -- "on: the default" --> W{"WTS: the lock state of the session the device shows"}
    W -- "locked or unlocked" --> RW["the answer, source=wts"]
    W -- "no session to ask, a failed query, unknown" --> N{"can the input desktop's name answer here?<br/>this process on WinSta0, and the probe did not fail"}
    N -- "yes" --> RD["the answer, source=desktop"]
    N -- "no" --> RN["no answer, source=none<br/>(each caller's own rule, D3)"]
```

`console_lock(caller)` (`agents/roomlerd/src/lock_state.rs:622`) answers the lock question for every
caller. Its precedence is one pure function over stand-ins, `answer` (`:570`):

1. **The session's own state first.** WTS's lock state for the session the device shows (`win::session_lock_probe`,
   `lock_state.rs:1201`), whatever this process's window station. One pure function picks that session,
   `session_to_ask` (`lock_state.rs:449`), over the daemon's one definition, `localapi::screen_session`
   (`crates/localapi/src/lib.rs:3023`): this process's own session when it is not session 0, else the console's.
   Locked or unlocked is the answer, `source=wts`.
2. **The input desktop's name only when WTS cannot answer:** no session to ask (this process's own session could not
   be read, or a daemon in session 0 finds no session on the console), a failed query, or a state WTS reports as
   unknown. The name answers in its place only where it can (D3): this process is on the interactive window
   station (`win::on_interactive_station`, `lock_state.rs:1166`), and the probe did not fail (`Desktop::says`,
   `:720`). A refusal to open the input desktop still reads locked. The answer says `source=desktop`.
3. **Otherwise no answer** (`ConsoleLock::neither`, `lock_state.rs:303`): `source=none`, and each caller acts by its own
   rule (D3, the caller table's last column).

The answer, `ConsoleLock` (`lock_state.rs:258`), carries the state and its source (`LockSource`,
`:216`), and the words a decision line prints.

**The desktop question keeps its probe** (D5). Three callers ask "locked, or is input on a desktop this process cannot
reach", by their own documentation: keep busy, presence (and through it display match) and `lock_on_end`'s `auto`.
They read `console_lock_or_secure_desktop(caller)` (`lock_state.rs:828`): the lock from `console_lock`, and the input
desktop's name only when the console reads unlocked from the session's own state. A UAC prompt or Ctrl+Alt+Del then
reads `secure_desktop`, `source=desktop`. The input desktop is read at most once for both questions.

**The capture path's monitor carries both readings** (D1). Each poll is an `Observed` (`lock_state.rs:886`): the
desktop question as it always read it, and the lock question. Each consumer reads the row its own question needs (the
monitor's table below).

**Off Windows** the session's own state is a Mac's lock hint, read through the same function
(`nowin::session_lock_probe`, `lock_state.rs:1274`, FR-97 P2d-1); Linux answers nothing there, and its callers read
logind themselves, as before. The monitor reads nothing off Windows (`observe`, `:1018`), so a Mac's hint
never paints the overlay or holds input (`docs/remote-control.md` §5.1d).

### The caller table

Every caller that asks "is the console locked": what its own documentation says it asks, what it read before FR-164
(what the kill switch gives back), and what it does when neither source answers (`source=none`, D3).

| Caller | Reads at | Its question | Before FR-164 | Now | `source=none` |
|---|---|---|---|---|---|
| `lock_on_end`'s `auto` (FR-99) | `lock_on_end.rs:599`, through presence (`presence.rs:588`); at a session's start, from its kind's read in flight through presence's tracker (`found_with`, `lock_on_end.rs:616`, P2a) | locked or on the secure desktop (`lock_on_end.rs:60`), and nobody at the computer | the input desktop's name; the raw idle clock | `console_lock_or_secure_desktop`; the idle from presence's tracker (`found_from`, `lock_on_end.rs:560`) | read as locked, so the end locks; the line says `lock=unknown source=none` |
| keep busy's gate (FR-92) | `keep_busy/host_win.rs:88` | the lock screen or a secure desktop (`keep_busy/host_win.rs:84`) | the input desktop's name | `console_lock_or_secure_desktop` (`session_of`, `keep_busy/host_win.rs:50`) | waits as `locked` |
| presence's sampler (FR-108) | `presence.rs:380` | the secure desktop is up: locked, or the logon screen (`presence.rs:18`, `:72`) | the input desktop's name | `console_lock_or_secure_desktop` | `Locked` (`decided`, `presence.rs:573`); the tracker records no lock (`lock_seen`, `:429`) |
| display match (FR-108) | through presence (`display_match.rs:1700`) | presence's | presence's | presence's | refuses as `locked`, and waits for the unlock |
| consent's notice, `rc:consent.pending{host_locked}` (FR-34) | `signaling.rs:5847`, on a task of its own (`tell_if_locked`, `:10702`, P2a) | the console is locked | WTS about the console session, then the input desktop's name (FR-34 P3b) | `console_lock`, through its form for an async caller (`console_lock_soon`, `lock_state.rs:639`) | no notice: it is advisory |
| the cross-adapter trigger (FR-135 R17) | `system_context/gpu_cross.rs:451` | the console is locked, then its own desktop question | WTS about the console session alone | `console_lock`, then its own desktop question, unchanged | waits, in its own words: `the console's lock cannot be read (source=none)` |
| the capture path's monitor (M3's Z-path) | `lock_state.rs:1404`, started at `peer.rs:1224` | both questions, a row each (D1) | the input desktop's name | both readings, in `Observed` | a User worker holds on its desktop reading (a probe error stays locked); the SystemContext arm holds nothing and shows no chip |

Every caller that asks WTS now asks it about the session the device shows. Under the kill switch consent's notice and
the cross-adapter trigger ask it about the console session again, as they did before FR-164 (`Reading::asks`,
`lock_state.rs:420`).

Not callers: the code that binds capture and input to the input desktop asks the desktop question through
`win_service::desktop`, never through `lock_state`: `system_context/desktop_rebind.rs`, `system_context/capture_pump.rs`,
the cross-adapter child's own bind, and the capture smoke test. Off Windows the lock hints (`lock_state::locked_hint`,
`keep_busy::mac_screen_locked`, logind in `lock_on_end`'s Linux arm and in keep busy's Linux hosts) stay as they are.

### The monitor's rows (D1)

| Row | Reads | User worker | SystemContext arm | Where |
|---|---|---|---|---|
| 7a the "Host locked" overlay | `Observed::holds` (`lock_state.rs:904`) | the console locked, or input not on its desktop, a failed probe included | never: its capture follows the input desktop | `peer.rs:3163`, `:5015` |
| 7b the input hold | `holds` for the session's own input, `host_holds` (`lock_state.rs:913`) for every other session's | the same; a failed probe holds the session whose read it was, and no other (#3316) | never: its input follows the input desktop | `input/arbiter.rs:1320` (`SessionInput::takes`), `input/held_back.rs:196`; its first line names `source=` (`input/arbiter.rs:1343`) |
| 7c keyframe edges | `keyframe_edge` (`lock_state.rs:947`) | an edge of either reading | an edge of either reading | `peer.rs:3163`, `:5015`, `:9936` (`encode/kf_policy.rs:233`) |
| 7d `rc:host_locked`, the viewer's chip | `chip` (`lock_state.rs:922`) | what holds it | the console's lock alone | `peer.rs:1464`, `:1468` |
| 7e display match's re-decision | `presence_released_since` (`lock_state.rs:985`) | the falling edge of what presence reads: the console locked, or input not on this worker's desktop | the same | `peer.rs:1476`, `display_match.rs:1619` |

The arm is read inside `lock_state` (`system_arm`, `lock_state.rs:1002`), as `peer.rs` reads it. The
monitor's lines keep their words and fields, and add `console=` and `source=` (`lock_state: monitor starting`,
`lock_state.rs:1440`; `lock_state: transition observed`, `:1500`).

**The one visible change:** under SystemContext a UAC prompt no longer shows the locked chip. The viewer sees the
prompt itself, as before.

**Every lock reading: one in flight per kind, off the runtime's threads, and bounded (P2a, AC8).** Each kind of lock
read, one per caller (`Caller::kind`, `lock_state.rs:383`), has one read in flight in the process at most, across
sessions (`Slot`, `lock_state.rs:1857`; `join_or_start`, `:1992`). A read asks WTS, a call into the session manager
that can answer slowly while sessions change, so no runtime worker thread waits on it: a kind's reads run one at a
time on its reader, one thread named `lock-read` that is reused from read to read (`hand_over`, `lock_state.rs:2056`;
`read_on`, `:1945`). A reader that has had no read for `IDLE`, 30 s (`lock_state.rs:1696`), ends, and the kind's next
read starts a new one: a kind that reads holds one thread, and a kind that has stopped reading holds none. A reader
decides to end only under its kind's lock, once it finds no read waiting, and a read is handed to it under that same
lock, so no read is lost to a reader that is ending. A read that finds a fresh one of its kind in flight joins it and
takes its answer. Each caller waits `READ_BOUND`, 5 s, at most (`lock_state.rs:116`): on its own thread (`read_here`,
`lock_state.rs:2293`), or on the runtime with no thread held (`read_soon`, `:2323`). Past the bound a caller reads
what it reads when nothing answered, D3's `source=none` by its own rule (`ConsoleLock::NOTHING`,
`lock_state.rs:278`), and the read finishes on its kind's reader. A caller that does not WARN in words of its own says
so once per run of reads past the bound (`say`, `lock_state.rs:2142`). Only a reading that answers within the bound of
its own start ends the run, decided as it returns, against its starter's bound, which every caller of a kind shares
on a device (`returned`, `:2105`): a caller that joins a slow reading late and takes its answer within its
own bound ends none. A read whose probe panics answers failed to every caller that waits on it, with one WARN for a
run of them, and the next read starts a new one, on the same reader. A read whose kind's reader cannot start, because
the OS gives no thread, reads as before P2a, that read alone: on the blocking pool when a runtime is current, else on
its caller's thread (`as_before`, `lock_state.rs:2216`). A run of such reads WARNs once, and the next reader that starts
ends the run. The callers that read on a thread wait the same bound: presence's sampler and its first sample at the
daemon's start, display match through presence (its `spawn_blocking`, which runs the mode switch, stays), keep busy's
gate and the cross-adapter trigger.

The monitor's first read waits the bound (`first_read`, `lock_state.rs:1522`): past it the monitor starts on a failed
probe's row, D1's row for a probe error (`failed_read`, `lock_state.rs:1060`), with one WARN, and its polls join the
read still in flight. At its kind's cap (below) no read starts: the monitor starts on that row with no line of its
own, and the cap's line says so. A poll (`read_off_runtime`, `lock_state.rs:1577`) logs one WARN per run of reads past
the bound (a read that ends within its bound ends the run, a panicked one too) and waits on for its read, with no
thread held, up to the read's ceiling (below); meanwhile the row keeps its last value. After a read whose probe
panicked the next waits `AFTER_A_PANIC`, 30 s (`lock_state.rs:121`), so a probe that keeps panicking does not panic at
every poll; the row stays a failed probe's meanwhile. Monitors of either arm can join one read: `observe` reads WTS and
the input desktop's name the same way for both (`lock_state.rs:1018`), only `Observed::system` differs
(`observed_from`, `:1038`), and each monitor sets its own on the answer it takes (`as_arm`, `:1665`). Off Windows the
monitor's reading is a constant (AC6): it is read on the monitor's own task, with no read in flight and no thread,
whatever the switch (`Pace::inline`, `lock_state.rs:137`).

`lock_on_end`'s `auto` reads at a session's start, which the signalling loop awaits before the session goes live
(`read_start`, `lock_on_end.rs:333`; `signaling.rs:6399`). On Windows the start joins its kind's read
(`read_in_flight`, `lock_on_end.rs:234`) and reads presence's tracker once the lock is in (`found_with`, `:616`); off
Windows it reads on the blocking pool under the same bound, as before (`read_off_runtime`, `:278`). Past the bound
`auto` reads nothing answered, so it locks at the end, with one WARN that names the bound and the caller. At its kind's
cap no read starts, and `auto` reads nothing answered with no line of its own: the cap's line says so
(`lock_on_end.rs:259`). The session's start takes the reading and records the decision synchronously
(`session_started`, `lock_on_end.rs:524`), so no end can come between the reading and the record.

Consent's notice reads on a task of its own (`tell_if_locked`, `signaling.rs:10702`, started at `:5846`): the
signalling loop goes on at once, and the notice follows when the console reads locked within the bound. Past the
bound, after a read whose probe panicked, or at its kind's cap, there is no notice: it is advisory. A late notice is
harmless, since the viewer takes it only while it awaits consent and the server relays it to a live session only.

**A read that never returns** (D6). A read in flight longer than `STALE`, 30 s (`lock_state.rs:1685`), takes no more
joiners: it stays in flight, parked, with its reader, which the park retires, and the next read of its kind starts
another on a new reader. At most `STALE_CAP`, 2 (`lock_state.rs:1692`), parked reads stay in flight per kind. With
that many, and the kind's own read past its ceiling too, no read starts until one of them returns: each caller reads
nothing answered at once (`Came::Capped`, `lock_state.rs:1737`), the monitor's poll keeps its row, and the cap says so
once per run, the one line at the cap. A parked read that returns frees its place and lands for the callers still
waiting on it, so a caller that joined it before the park takes its answer within its own bound; then its reader ends
(`returned`, `lock_state.rs:2105`). So a kind whose reads answer holds one thread, an idle kind none, and a WTS that
never answers holds at most 1 + `STALE_CAP` busy threads per kind. A kind stops reading only while all of its 1 +
`STALE_CAP` reads are stuck, and it reads again as soon as any of them returns. The monitor's poll stops waiting on a
read at its ceiling (`Flight::ceiling`, `lock_state.rs:1849`), and its next poll starts or joins a fresh one.

**Its kill switch** is the device's own key `lock_one_flight` (D6; `adopt_one_flight`, `lock_state.rs:532`): off,
every read is a read of its own, never joined, as before P2a, no reader starts and no kind's slot is touched. A read
asked on a thread then runs on that thread, as long as it takes (`read_here`, `lock_state.rs:2293`). The monitor's
first read and its polls, `auto`'s and consent's run on the blocking pool (`spawn_read`, `lock_state.rs:1654`;
`on_the_pool`, `:2361`), as P1's monitor and `auto` did: each is waited for its bound, and the monitor's poll waits on
for its read as long as it takes, with no ceiling. With no run kept, consent's notice WARNs for each of its reads past
the bound.

### A person's idle time (AC3)

`auto`'s "nobody at the computer" is presence's tracker: no person's input for `UNATTENDED_AFTER` (`unattended`,
`lock_on_end.rs:572`). The tracker leaves out the controller's injected input and keep busy's own moves
(`Tracker::observe`, `presence.rs:126`), so neither counts as a person's. Presence starts before
keep busy when the daemon starts (`app.rs:5944`), so the tracker's first reading, which it counts as a
person's, comes before any move of keep busy's. No person's input known is never an empty chair, as before.

### Each decision line names its source

| Line | Adds |
|---|---|
| `lock_on_end: decided at the session's start` (`lock_on_end.rs:538`) | `lock=` (`locked`, `secure_desktop`, `unlocked` or `unknown`) and `source=` (`wts`, `desktop`, `hint` or `none`); `-` for a policy that reads nothing |
| `keep-busy: state` (`keep_busy/mod.rs:718`) | `lock=` and `source=` from the gate's last reading |
| `display-match: not switched`, `display-match: switched host display mode`, `display-match: the screen is handed back` (`display_match.rs:1432`, `:1445`, `:1692`) | `lock=` and `source=` of presence's reading; `-` when the decision read none |
| consent's `consent prompt on a LOCKED host` (`signaling.rs:10721`) | `source=` |
| the cross-adapter trigger's wait (`system_context/gpu_cross.rs:451`) | `(source=wts)` or `(source=desktop)` in its words, and `(source=none)` when neither answered |
| `lock_state: monitor starting`, `lock_state: transition observed` | `console=` and `source=` |
| `input: lock_state=Locked — suppressing input` | `source=` |
| new: `lock_state: the monitor's first lock reading did not return within its bound`, `lock_state: a poll's lock reading has been in flight longer than its bound`, `lock_on_end: the lock reading at a session's start did not return within its bound`; none of them at a kind's cap, where no read started | `bound_ms=` and `caller=` |
| P2a, past a caller's bound: `lock_state: a lock reading has been in flight longer than its caller's bound` (`lock_state.rs:2162`), once per run of such reads, which only a reading that answers within the bound of its own start ends: a WTS that answers every call in about 6 s logs it once per kind, however many callers join its readings | `caller=` and `bound_ms=` |
| P2a, a probe that panicked: `lock_state: a lock reading did not return; read as nothing answered until one does` (`lock_state.rs:2169`), once per run | `caller=` |
| P2a, past a ceiling: `lock_state: a lock reading has been in flight past its ceiling` (`lock_state.rs:2029`), and when that read returns, at INFO, `lock_state: a lock reading past its ceiling returned` (`:2128`) | `caller=`, `after_ms=` and `parked=` |
| P2a, at the cap: `lock_state: this kind's lock readings past their ceiling are at their cap; no reading starts, and each reads as nothing answered, until one of them returns` (`lock_state.rs:2014`), once per run, the one line at the cap: each caller does what the caller table's `source=none` column says, and the monitor's poll keeps its row | `caller=`, `parked=` and `stale_ms=` |
| P2a, no reader: `lock_state: a lock reading could not start its kind's reader` (`lock_state.rs:2080`), once per run, which the next reader that starts ends | `caller=` and `error=` |
| P2a's kill switch: `lock_state: each kind of lock reading shares one reading in flight`, `lock_state: every lock reading is a reading of its own, as before P2a (the kill switch)` (`lock_state.rs:541`, `:543`), on a change of the switch only (`adopt_one_flight`, `lock_state.rs:535`): the switch starts on, so a daemon that starts with it on writes neither line, one that starts with it off writes the second once, and a set of the key that changes it writes the line of its new state | `lock_one_flight=` and `from_env=` |

### The guard

Every raw probe is private to `lock_state`, in its module `win` (`lock_state.rs:1127`,
`:1201`), and so are the pure functions that read their answers (`classify`, `classify_session_flags`,
`lock_state.rs:169`, `:204`), so the compiler holds every path to them. A test,
`no_code_outside_lock_state_reads_a_raw_probe` (`:5452`), reads every source file of the crate but `lock_state.rs`,
and each file a `#[path]` or an `include!` pulls in from outside `src`, with comments left out, and fails on the name
of a raw probe, of the WTS session query or of its session flags anywhere in them. A `//` or a `/*` inside a string
or a character literal starts no comment (`the_guard_reads_a_comment_only_outside_a_literal`, `lock_state.rs:5411`).
It stops at a line it cannot read that way: an attribute that names a `path =` other than `#[path = "…"]`, read
whole on every line `cargo fmt` wraps it on (`logical_lines`, `lock_state.rs:5181`), whatever whitespace stands
between its `#`, `!` and `[`, or an `include!`, with any of its brackets, of anything but a literal path or a
generated one (`the_guard_reads_each_file_a_line_pulls_in_or_stops`, `lock_state.rs:5338`). An attribute still open
at the end of a file stops it too. The crate's sources hold no `include!` today. It has no allowlist.

### The kill switch: `lock_from_session` (D4)

- **The key:** `lock_from_session`, a tribool on `AgentConfig` (`crates/agent-core/src/config.rs:1717`). Unset
  or `true` reads the session's own state first; `false` gives each caller the reading it had before. On the config
  surface: remote desktop, advanced, live (`crates/agent-core/src/config_surface.rs:1926`).
- **Set at the device, as `lock_on_end` is, never pushed.** It is not on the server's pushable list, and a test pins
  that (`crates/remote_control/src/models.rs:11552`). It is not on the person socket's list. On the daemon's own
  endpoint only the console person may set it, as for `lock_on_end` (`crates/localapi/src/lib.rs:3959`).
- **`ROOMLERD_LOCK_FROM_SESSION` wins when set** (`0`, `false`, `no` or `off` switch it off). One pure function resolves
  the switch: the variable, then the key, then on (`from_session_setting`, `lock_state.rs:473`). The variable
  is read directly at each seed, not through the config bridge, whose values are read once at start, so a set made
  since never reads stale. It reaches only a process whose own environment carries it: on Windows a per-user worker
  does not inherit the service's environment (#3814), so the key is what a lab or field read sets.
- **Live.** The start seeds it (`app.rs:5934`), and a local `ConfigSet` of the key re-seeds it
  (`localapi_state.rs:1814`). Only a set of that key does, by equality, as `files_dir`'s rule (#2886): a hand
  edit of the file is picked up at the next start, as every key's is. A change is logged (`adopt_from_session`,
  `lock_state.rs:485`).
- **Its reach:** each caller reads exactly what it read before (`Caller::before`, `lock_state.rs:365`): the
  input desktop's name for `lock_on_end`, keep busy, presence and every row of the monitor; WTS about the console
  session, then the name, for consent's notice; WTS about the console session alone for the cross-adapter trigger. The
  idle source stays presence's tracker: it is not the lock question.

### The lock waits after a drop (P3, #4853)

The operator ruled on 2026-12-18 (D7) that a session that was only dropped is no reason to lock at once: its controller
is often back within seconds. What the owner sees, and each end in a table:
[privacy-mode.md](../privacy-mode.md#a-dropped-session-the-lock-waits-20-seconds-4853). How it is built:

- **One place decides.** `Tracker` (`lock_on_end/grace.rs:192`) holds the live sessions, whether a lock is owed, and the one
  wait there can be. It reads no clock and locks nothing: the time comes in, and it answers with a `Step`: nothing,
  lock, or wait. `Keeper` (`:406`) holds the lock's call and the thread that waits. So every rule is a unit cell
  on a stand-in clock.
- **How a session ended is said by who knows** (`End`, `:65`). The session table says what it closes itself: a socket lost
  with no window to keep the session, a kept session past its deadline, a claim that came too late (`Closed`,
  `session_table.rs:406`). For an end the server sends, `by_server` (`:98`) reads its reason, its `limit` and
  what the table still holds, before the table lets it go (`held`, `session_table.rs:1582`). A word it does not
  know is an end, and locks at once.
- **The redial says it is one.** The page's redial and its Disconnect button both hang up `controller_hangup`, so the
  redial adds `limit: redial`, which the hub hands to the device alone (`controller_end_word`,
  `crates/modules/fleet/src/hub.rs:768`; `end_lost`, `:2844`;
  [remote-control.md §11.6](../remote-control.md#a-hang-up-that-is-a-redial-4853)).
- **Only a connected peer cancels** (`Tracker::connected`, `lock_on_end/grace.rs:254`, from the peer's state handler). An
  answer that left is no proof that anybody is there.
- **Another controller's start locks first** (`lock_first`, `lock_on_end.rs:417`): the call, then the session it locked reading
  locked, 2 s at most (`LOCK_FIRST_BOUND`), and then that start reads the console as it is. Where the lock did not fall in
  that time, that start counts as one read in the wait, so its session's end locks.
- **A lock that waited is for the session the drop left** (`Target`, `lock_on_end/grace.rs:132`). The thread that waits
  reads seat0's active session as the wait begins, off the signalling loop, and every way out of the wait hands that
  id to the call. `lock_session` (`lock_on_end.rs:719`) locks it by name, also when the screen shows another session
  by then, and locks nothing where it has signed out. With no id read, and for a lock that does not wait, it is the
  active one at the call, as before. On Windows the lock is the worker's own session's.
- **Every way out takes a lock that waits:** a stop (`note_stopping`), the hard exits (`before_exit`), a sleep
  (`asleep`) and the switch turned off. `every_way_out_takes_a_lock_that_waits` reads each of those places. A crash or
  a kill inside the wait takes no lock, as one inside a live session never did; the Windows service's own kill of its
  worker is one: when the console moves to another session, and, with the same person's screen still on, when a person's
  own enrollment gives way to the machine's (`decide_spawn`'s swap up, `win_service/supervisor.rs:823`). That one is
  accepted: the worker's stop event would take the lock, and an ephemeral enrollment out of its organization with it.
- **The time is this device's own** (`Instant`), from the moment it knew of the loss. A session FR-138 kept has had it
  already, so the two waits never add up.
- **The kill switch** is `lock_on_end_grace` (`crates/agent-core/src/config.rs:1742`), a tribool set, gated and re-seeded as
  `lock_one_flight` is (D6), on when unset. Off, every end locks at once, and a lock that waits is taken at the set
  (`adopt_grace`, `lock_on_end.rs:474`). `ROOMLERD_LOCK_ON_END_GRACE` wins when set.

### Tests

| Cell | Where | Shows |
|---|---|---|
| `the_session_s_own_state_answers_before_the_desktop_name` | `lock_state.rs:2725` | AC1: WTS answers first, `source=wts`, whatever the name would say |
| `the_desktop_name_answers_only_when_the_session_s_state_cannot` | `lock_state.rs:2755` | AC1: each fallback, `source=desktop` |
| `neither_answers_off_the_interactive_station_or_after_a_failed_probe` | `lock_state.rs:2781` | AC1, D3: `source=none` |
| `wts_is_asked_about_the_session_the_device_shows` | `lock_state.rs:2885` | AC1: WTS is asked about the session the device shows, its own or, from session 0, the console's; no session to ask reads as no console, an own session it cannot read as unread |
| `under_the_switch_consent_asks_about_the_console_session` | `lock_state.rs:2928` | D4's reach: consent's notice and the cross-adapter trigger ask about the console session, as before |
| `the_kill_switch_gives_each_caller_the_reading_it_had`, `under_the_switch_every_row_reads_the_desktop_name` | `lock_state.rs:2834`, `:3211` | D4's reach |
| `the_switch_reads_the_environment_then_the_device_then_on` | `lock_state.rs:2969` | D4, D6: each switch's variable and key, every row |
| `the_system_arm_never_holds_and_its_chip_reads_the_lock_alone`, `an_edge_of_either_reading_keyframes_in_both_arms`, `a_request_refused_on_a_secure_desktop_is_decided_again_when_it_is_gone`, `the_monitor_reads_what_presence_reads` | `lock_state.rs:3120`, `:3139`, `:3165`, `:3185` | D1's rows |
| `the_monitor_s_first_read_runs_off_the_runtime_s_threads`, `a_poll_s_reading_runs_off_the_runtime_s_threads` | `lock_state.rs:3315`, `:3324` | no reading on a runtime thread: a stand-in probe waits at a gate only a task on a one-thread runtime opens |
| `a_reading_that_panics_is_a_failed_probe_and_the_monitor_goes_on`, `a_failed_reading_is_the_probe_error_row` | `lock_state.rs:3334`, `:3371` | D1 for a reading whose probe panicked |
| `a_first_read_past_its_bound_starts_the_monitor_on_a_failed_probe`, `a_poll_s_read_past_its_bound_warns_once_and_the_poll_waits_for_it` | `lock_state.rs:3468`, `:3526` | the bound: a first read past it starts the monitor on a failed probe's row with one WARN, P2a's switch on or off, and with it on a poll takes that read's answer once it returns; a poll's read past it WARNs once and the poll waits on, with no second read |
| `slow_reads_in_a_row_warn_once_and_a_read_in_time_ends_the_run` | `lock_state.rs:3594` | the slow-read WARN, once per run of slow reads: a second poll in a row whose read is past the bound says nothing, and a read that ends within the bound ends the run; a bound of 1 s, so a read that returns at once is within it on a busy host |
| `a_probe_that_keeps_panicking_is_read_again_only_after_a_wait` | `lock_state.rs:3652` | after a read whose probe panicked the next waits, the row stays a failed probe's, and the run WARNs once |
| `lock_edge_fires_on_either_reading` | `encode/kf_policy.rs:451` | D1 row 7c in the FFmpeg pump's gate |
| `auto_finds_a_lock_a_secure_desktop_or_a_lock_it_cannot_read` | `lock_on_end.rs:798` | D3, D5 for `auto` |
| `keep_busy_s_moves_alone_leave_the_console_unattended` | `lock_on_end.rs:818` | AC3 |
| `auto_s_start_reads_the_lock_off_the_runtime_s_threads`, `a_sessions_start_is_taken_once` | `lock_on_end.rs:1294`, `:894` | `auto`'s reading at a session's start off Windows (`read_off_runtime`), off the runtime's threads and nothing under `never` or `always`; taken once by the session's start |
| `auto_s_start_reading_past_its_bound_is_nothing_answered` | `lock_on_end.rs:1340` | the bound off Windows: `auto`'s reading past it is nothing answered, so `auto` locks at the end, with one WARN |
| `keep_busy_waits_on_a_lock_or_a_secure_desktop`, `keep_busy_waits_when_nothing_answers` | `keep_busy/host_win.rs:193`, `:210` | D3, D5 for keep busy |
| `a_lock_a_secure_desktop_or_no_answer_reads_locked` | `presence.rs:795` | D3, D5 for presence |
| `no_code_outside_lock_state_reads_a_raw_probe` | `lock_state.rs:5452` | AC2: the guard |
| `the_guard_reads_a_comment_only_outside_a_literal` | `lock_state.rs:5411` | AC2: the guard's reader of comments, strings and `#[path]` |
| `the_guard_reads_each_file_a_line_pulls_in_or_stops` | `lock_state.rs:5338` | AC2: each file a `#[path]` or an `include!` (any of its brackets) pulls in, an attribute read whole on the lines `cargo fmt` wraps it on, whatever whitespace stands between its `#`, `!` and `[`, and a stop at a line the guard cannot read that way or at an attribute still open at the end |
| `off_windows_the_monitor_reads_nothing` | `lock_state.rs:3237` | AC6: off Windows the monitor reads nothing |
| `config_set_lock_from_session_is_live_and_no_other_set_moves_it` | `agents/roomlerd/src/localapi_state.rs:4917` | D4: live, and only a set of the key moves it |
| `lock_from_session_set_echo_clear` | `crates/agent-core/src/config_surface.rs:4032` | D4: the key on the surface |
| `only_the_console_user_sets_how_the_lock_is_read` | `crates/localapi/src/lib.rs:13715` | D4, D6: the console gate, for both keys |
| `each_caller_is_a_kind_of_its_own`, `a_read_past_its_bound_reads_as_nothing_answered` | `lock_state.rs:3740`, `:3759` | AC8: a kind per caller; a caller past its bound, or after a read whose probe panicked, reads nothing answered (`source=none`) |
| `a_wts_that_does_not_answer_leaves_one_read_in_flight_per_kind` | `lock_state.rs:3775` | AC8: eight monitors, eight callers on threads and eight on the runtime, on a stand-in that never answers: one probe entry and one reader per kind, and each caller answered within its bound |
| `joiners_take_the_answer_of_the_one_read_in_flight` | `lock_state.rs:3909` | AC8: callers that join a read take its one answer from one probe entry, and none fails; the read is let go only once every caller holds it, each counted as it is handed the read; two monitors of different arms that join one read each hold as their own arm does (D1) |
| `a_read_that_panics_answers_failed_to_every_joiner_and_frees_its_slot` | `lock_state.rs:4003` | a read whose probe panics: every joiner reads failed, the kind's slot clears, and the next read starts a new one, on the same reader |
| `a_read_that_never_returns_does_not_wedge_its_kind` | `lock_state.rs:4083` | AC8, D6: a first read that never returns; past the ceiling (twenty bounds) a read answers again, on a new reader, with the stuck read parked and the probe entered twice, and a monitor whose first read never returned has its polls move again; a parked read that returns frees its place, and its reader ends |
| `stale_reads_stop_at_the_cap` | `lock_state.rs:4182` | D6: with `STALE_CAP` reads parked and the kind's own read past its ceiling, no read starts, and a caller reads nothing answered at once, said once per run; when one returns, the next read starts one. A bound of 1 s and a ceiling of 3 s, and each step waits for the read it started to be entered |
| `with_the_switch_off_every_read_is_its_own` | `lock_state.rs:4246` | D6's kill switch: a read asked on a thread runs on that thread, as long as it takes; reads on the runtime each enter the probe on the blocking pool, none joined, each bounded; no reader starts, and the kind's slot is not touched |
| `a_kind_s_reads_in_a_row_run_on_one_reader` | `lock_state.rs:4343` | P2a: forty reads in a row, on a thread and on the runtime, run on one thread that is not their caller's, and the kind starts one reader |
| `a_reader_with_no_read_for_its_idle_while_ends` | `lock_state.rs:4405` | P2a: a reader idle past its while ends and clears its own place; the next read starts exactly one new reader, and the read after it reuses that one |
| `hand_overs_racing_the_idle_exit_lose_no_read` | `lock_state.rs:4449` | P2a: a thousand reads at pauses around a 2 ms idle while, a reader ended for sure every hundredth: every read answers, with its own answer; then a hook hands a read over between a reader's timeout and the kind's lock, so the race's own branch is taken on every OS, and a test-only counter shows that the reader found the read there and ran it |
| `a_park_retires_its_reader_and_the_next_read_starts_another` | `lock_state.rs:4529` | D6: past the ceiling the next read runs on a new reader, which takes the read after it, and the stuck reader ends once its read returns |
| `a_read_whose_reader_cannot_start_reads_as_before` | `lock_state.rs:4599` | P2a: with a start that refuses every reader, a read answers on its caller's thread with no runtime, and on the blocking pool on one; one WARN for the run, and a reader that starts ends the run |
| `a_parked_read_that_returns_lands_for_its_own_joiners` | `lock_state.rs:4688` | D6: a caller that joined a read before its park takes that read's answer when it returns within the caller's bound, while a new read answers the callers after the park |
| `slow_reads_of_a_kind_say_so_once_per_run` | `lock_state.rs:4751` | the kind's WARN past a caller's bound, once per run: a second slow read says nothing, and a read that answers within the bound of its own start ends the run |
| `a_joiner_s_answer_does_not_end_a_run_of_slow_reads` | `lock_state.rs:4807` | the kind's run of slow reads ends only on a reading that answers within the bound of its own start: a joiner that takes a slow reading's answer within its own bound ends none, so the next slow read says nothing. One bound of 1 s for the starter and the joiner, as every caller of a kind waits one bound on a device, so the joiner's answer is within it on a busy host |
| `at_the_cap_a_monitor_starts_on_a_failed_probe_with_no_line_of_its_own` | `lock_state.rs:4864` | D6: at the cap a monitor's first read starts none, and the monitor starts on a failed probe's row with no line that says a bound was missed; the cap says so once, with `caller=Monitor` |
| `with_the_switch_off_a_poll_waits_on_its_read_past_any_ceiling` | `lock_state.rs:4919` | D6's kill switch: the monitor's poll waits on its read past a ceiling a poll with the switch on would stop at, starts no other read, takes its answer when it returns, and touches no slot |
| `where_a_read_is_a_constant_the_monitor_reads_it_on_its_own_task` | `lock_state.rs:4995` | AC6: where the reading is a constant, the monitor reads it on its own task, the switch on or off, with no read in flight and no reader |
| `many_auto_reads_leave_one_read_in_flight` | `lock_on_end.rs:1385` | AC8 for `auto` on Windows: eight session starts, one probe entry, each nothing answered within its bound with one WARN; nothing read under `never` or `always`; a start at the cap reads nothing answered with no WARN of its own |
| `consent_s_notice_waits_off_the_signalling_loop_s_thread` | `signaling.rs:10741` | consent's notice on a task of its own: the call returns while its read waits at a gate only a task on the runtime opens, and the notice follows; no notice after a read past its bound, a panicked read, a kind at its cap, or a console that reads unlocked |
| `config_set_lock_one_flight_is_live_and_no_other_set_moves_it` | `agents/roomlerd/src/localapi_state.rs:4998` | D6: live, and only a set of the key moves it |
| `lock_one_flight_set_echo_clear` | `crates/agent-core/src/config_surface.rs:4054` | D6: the key on the surface |
| `a_dropped_sessions_lock_waits_and_falls_when_nobody_is_back`, `the_wait_ends_in_the_lock_by_itself` | `lock_on_end/grace.rs:789`, `:1215` | P3: the wait after a drop, and its end in the lock, on a stand-in clock and by the thread that waits |
| `every_end_but_a_drop_locks_at_once`, `the_servers_end_is_a_drop_only_when_something_was_lost` | `lock_on_end/grace.rs:777`, `:1095` | P3: which end is a drop; every other reason and every word this build does not know locks at once |
| `a_return_in_time_cancels_and_the_first_decision_carries`, `a_session_begun_in_the_grace_locks_at_its_own_end`, `a_return_leaves_the_screen_open_until_that_session_ends` | `lock_on_end/grace.rs:806`, `:865`, `:1239` | P3: the return, and the lock that stays owed |
| `a_return_that_never_connects_cancels_and_prolongs_nothing`, `a_disconnect_during_the_redial_locks_at_once` | `lock_on_end/grace.rs:831`, `:850` | P3: only a connected session cancels, and a Disconnect during the redial locks at once |
| `another_controller_takes_the_waiting_lock_first`, `a_drop_between_another_controllers_reading_and_start_still_locks`, `an_outside_viewers_drop_locks_at_once` | `lock_on_end/grace.rs:896`, `:919`, `:938` | P3: another account, the same account from another organization, and an outside viewer |
| `the_time_a_session_was_kept_counts`, `a_second_drop_has_its_own_time` | `lock_on_end/grace.rs:957`, `:1004` | P3: the time FR-138 kept a session counts into the 20 s |
| `leaving_or_switched_off_takes_the_lock_now`, `a_leaving_process_takes_the_lock_and_waits_for_it` | `lock_on_end/grace.rs:1023`, `:1255` | P3: a stop, a hard exit, a sleep and the switch |
| `a_drop_while_others_are_live_leaves_the_last_end_to_decide`, `an_aborted_answer_leaves_no_owed_lock_behind` | `lock_on_end/grace.rs:976`, `:1073` | P3: the last end decides, and a session that was only being set up takes no owed lock with it |
| `another_controllers_start_reads_the_screen_after_the_lock_fell`, `a_lock_that_does_not_fall_holds_the_next_start_for_its_bound_only`, `the_same_controllers_start_in_the_grace_locks_nothing` | `lock_on_end.rs:1069`, `:1098`, `:1145` | P3: another controller's start, on a stand-in screen |
| `a_lock_that_waited_is_for_the_session_the_drop_left`, `a_second_drops_lock_is_for_what_it_left_itself`, `any_other_lock_is_for_the_screen_as_it_is`, `another_controllers_start_watches_the_session_that_is_locked` | `lock_on_end/grace.rs:1367`, `:1482`, `:1499`, `:1438` | P3: which session is locked, on every way out of the wait, with the screen switched to another one meanwhile |
| `a_session_that_was_left_is_locked_by_name_and_no_other_in_its_place`, `a_lock_that_did_not_fall_for_the_next_start_falls_at_its_end` | `lock_on_end.rs:1233`, `:1175` | P3: the `loginctl` calls on Linux, a session that signed out among them; a lock that failed or was not seen to fall stays owed |
| `the_shipped_hooks_wait_after_a_drop_and_lose_no_lock`, `only_a_peer_that_connects_ends_the_wait` | `lock_on_end/shipped_tests.rs:119`, `:217` | P3: the hooks the daemon itself calls, on its one keeper and in a process of their own: a drop waits, and a return, another controller, the exits, a sleep, the switch and a stop each end it; and a real peer on loopback, whose connecting is what cancels |
| `every_way_out_takes_a_lock_that_waits`, `the_grace_is_on_unless_the_device_or_its_environment_says_off` | `lock_on_end.rs:961`, `:945` | P3: each exit, the sleep and the peer say so in the code; the switch |
| `a_session_closed_with_its_socket_was_dropped_unless_the_exit_ends_it`, `a_kept_session_that_comes_to_nothing_was_dropped_when_its_socket_went`, `the_word_for_a_redial_never_reaches_a_viewer` | `session_table.rs:3255`, `:3300`, `:3234` | P3: what the table closes itself, and the word that no viewer hears |
| `config_set_lock_on_end_grace_is_live_and_no_other_set_moves_it` | `agents/roomlerd/src/localapi_state.rs:5077` | P3: live, and only a set of the key moves it |
| `only_a_controllers_hangup_says_it_redials` | `crates/modules/fleet/src/hub.rs:5047` | P3: the hub takes the word from a controller only, with that hang-up only |
| `a_redials_hangup_says_so_to_the_device_alone`, `an_end_for_a_viewer_that_is_gone_says_so_to_the_device` | `crates/modules/fleet/src/hub/hold.rs:565`, `:600` | P3: the device hears it; the viewer, the row and the audit do not |

The callers' cells read stand-ins of each source (`lock_state::stand_in`, `lock_state.rs:2374`), never a
live probe.

## Phases

| Phase | What | Kill switch |
|---|---|---|
| P1 | One PR: the function, the callers, the guard, the idle source, the source on every decision line, the kill switch, and the docs (`docs/remote-control.md` §5.1d) | `lock_from_session` (the device's own key; `ROOMLERD_LOCK_FROM_SESSION` wins) |
| P2 | P2a, one PR: each kind of lock read has one read in flight in the process, on one reader thread per kind, joined and bounded, with a ceiling and a cap for a read that never returns (AC8, D6), and the docs. Then the field reads, AC4, AC5 and AC8, on an agent release that carries P1 and P2a | `lock_from_session` for the reading, as P1's; `lock_one_flight` for P2a's reads (the device's own key; `ROOMLERD_LOCK_ONE_FLIGHT` wins): off, the reads are as before P2a |
| P3 | One PR: the lock waits up to 20 s after a drop, for the same controller (D7), with the page's and the hub's `limit: redial`, and the docs. Then its field read, AC9, on an agent release and a server that both carry it | `lock_on_end_grace` (the device's own key; `ROOMLERD_LOCK_ON_END_GRACE` wins) |

## Acceptance criteria

- [x] **AC1:** On Windows one function answers the lock question: WTS first, the desktop name only when WTS cannot
  answer, with its source in the answer. Unit cells cover locked, unlocked, unknown and each fallback, on a stand-in.
  Met 2026-12-11, by its cells in CI.
- [x] **AC2:** Every caller in the caller table that asks the lock question reads that function, and the guard test
  fails on a raw probe called outside `lock_state` (shown red on a planted call).
  Met 2026-12-11: the table read against the code, and the guard shown red on a planted call.
- [x] **AC3:** `auto`'s idle reading leaves out the agent's own input: a unit cell where keep busy's moves alone leave
  the console unattended.
  Met 2026-12-26: its cell in CI, and the same read on a lab guest.
- [x] **AC4:** Field, on two Windows 11 hosts on different builds, with the console locked and then unlocked: the
  decision lines of `lock_on_end`, keep busy and display match name `source=wts` and the state the console is in.
  Read from the decision lines only.
  Met: the first host on 2026-12-10, the second, on another build, on 2026-12-26.
- [x] **AC5:** The kill switch restores today's reading on one device, read from the same lines.
  Met 2026-12-10.
- [x] **AC6:** macOS and Linux: today's tests hold, unchanged. Met 2026-12-11.
- [x] **AC7:** Docs: the lock-state section with the caller table (mermaid, `file:line` anchors) and a
  `docs/README.md` row. Met with P1's PR; the lines the section names were read again at the close.
- [x] **AC8:** A WTS that does not answer leaves at most one read of each kind in flight across sessions, and at most
  two stale ones (in flight past 30 s). A read that finds a fresh one of its kind joins it and takes its answer within
  its own bound. A read past the cap starts none and answers at once, as nothing answered. A stuck read never stops
  later reads: a kind stops reading only while all three of its reads are stuck, and reads again as soon as one
  returns. Unit cells cover a stand-in that never answers and one whose first read never returns.
  Met by those cells in CI. Not read in the field: no host was met whose WTS does not answer.
- [x] **AC9:** Field, on an agent release and a server that both carry P3, with a lock owed: a viewer whose browser is
  killed and who is back within 15 s finds the screen open, and their Disconnect then locks at once. Killed and not
  back, the screen locks 20 s after the device's line of the drop (`why=nobody_back`). Another account that comes in
  the wait finds the screen locked. A restart of the daemon in the wait locks first (`why=stopping`). With
  `lock_on_end_grace` off the drop locks at once. On Linux, with the screen switched to a text console in the wait, the
  desktop session the viewer left reads locked.
  Met 2026-12-27 on 0.4.262, on Windows 11 and on Ubuntu 24.04 (GNOME, Wayland), all but the clause about another account.
  That clause was read on 2026-12-29 on 0.4.263, on Ubuntu 24.04 alone (two rounds and a control, 3 of 3). Not read: the same clause on Windows. Its
  cells hold it there (`another_controller_takes_the_waiting_lock_first`,
  `another_controllers_start_reads_the_screen_after_the_lock_fell`).

## Decisions

- **D1, the capture path's monitor.** Ruled: the monitor carries both readings, and each consumer reads the row its
  question needs (the monitor's table above). In a User worker the overlay and the input hold read "the console
  locked, or input not on its desktop", and a probe error stays locked, so input never goes blind. The SystemContext
  arm holds nothing, as before. The keyframe edges follow either reading, in both arms, so one lock or unlock can log
  two `lock_state: transition observed` lines and force two keyframes about one poll apart, when WTS and the input
  desktop flip on different polls; that is not a flap. The chip in a User worker is
  what holds it; under SystemContext it is the console's lock alone, since a UAC prompt is no lock and the viewer sees
  the prompt. Display match's re-decision comes at the falling edge of what presence reads, in both arms, so a request
  is decided again on the question that refused it; this row was corrected before P1's code from the lock question's
  edge, because a wait must end on the edge of the question that began it. Off Windows the monitor reads nothing.
  Under the kill switch every row reads the input desktop's name.
- **D2, event-driven state.** Ruled: later, not P1. The query stays the check, and each read asks it. The
  session-change events land in the service process while every reader lives in the worker, a per-user install has
  no service, and a cache fed by events is wrong until the next event when one is missed. A sketch for later: the
  supervisor forwards lock and unlock to its worker, the worker keeps the last event, and the query stays the check on
  each read. No phase is opened for it.
- **D3, when neither source can answer.** Ruled. The input desktop's name cannot answer from a process off the
  interactive window station (FR-34 P3b), or when `OpenInputDesktop` fails with an error other than access denied;
  access denied stays locked (`source=desktop`). When neither answers (`source=none`): `auto` locks; keep busy waits
  as `locked` (it runs in a worker, in a session that is not 0, which is the session it shows, so no reading there
  says no session is on the console); display match refuses, as locked; consent shows no notice, since it is advisory; the cross-adapter
  trigger waits, in its own words; the monitor in a User worker holds on its desktop reading, and under SystemContext
  holds nothing while its keyframe edges still follow the desktop reading. The secure-desktop question (D5) reads this
  process's own input desktop on any window station, as before FR-164: off `WinSta0` a good probe never sees a secure
  desktop, and a failed probe reads as one. Off Windows nothing changes.
- **D4, the kill switch.** Ruled: `lock_from_session`, a device-only live tribool, set at the device as `lock_on_end`
  is, never pushed, and set on the daemon's own endpoint only by the console person (the console gate, as
  `lock_on_end`'s). The variable wins and is read directly, not through the config bridge, and only a set of the key
  re-seeds the switch (#2886's rule). Its reach is each caller's reading before FR-164; the idle source stays
  presence's tracker. No server, UI or remote-control model change.
- **D5, the callers that ask both questions.** Ruled: two functions. `console_lock(caller)` for the lock question
  (consent, the cross-adapter trigger); `console_lock_or_secure_desktop(caller)` for keep busy, presence (and through
  it display match) and `lock_on_end`, each keeping its documented meaning, "locked, or on the secure desktop", with
  the lock part from the session's own state and the input desktop read only when the console reads unlocked. Every
  raw probe is private, and the guard has no allowlist.
- **D6, a read that finds one of its kind in flight, and a read that never returns (P2a).** Ruled: a read that finds
  a fresh one of its kind in flight joins it and takes its answer within its own bound, rather than answering failed
  at once as AC8 first read. A slow WTS then costs each caller its own bound at most, and a poll keeps its row instead
  of reading failed, which in a User worker would hold input. A read in flight past `STALE` (30 s) takes no more
  joiners, and the next read of its kind starts another, so one stuck call holds its kind up no longer than `STALE`;
  at most `STALE_CAP` (2) such reads stay parked per kind, and a read past that cap starts none and answers at once,
  as nothing answered, with the cap's line alone. A kind's reads run on its reader, one thread reused from read to
  read, which ends once the kind has read nothing for 30 s; a park retires its read's reader, and the next read starts
  a new one. A kind whose reads answer so holds one thread, an idle kind none, and a WTS that never answers 1 +
  `STALE_CAP` busy threads per kind at most. A kind stops reading only while all of its 1 + `STALE_CAP` reads are
  stuck, and it reads again as soon as any of them returns. The kill switch is `lock_one_flight`, a device-only live
  tribool set as `lock_from_session` is (D4): never pushed, set on the daemon's own endpoint only by the console
  person, `ROOMLERD_LOCK_ONE_FLIGHT` wins, and like `lock_from_session` it is read directly, not through the config
  bridge, whose values are read once at the start. Off, the reads are as before P2a, with no reader: a read asked on a
  thread runs on that thread, as long as it takes; the monitor's, `auto`'s and consent's run on the blocking pool and
  are waited for their bound. Consent's, which read on the signalling loop's own thread before, keeps its task either
  way.

- **D7, the lock after a drop (P3).** Ruled by the operator on 2026-12-18: a grace only when the last remote session
  ended by a drop (a lost peer, socket or stall). A session of the same controller within about 20 s cancels the lock,
  and the pending decision carries forward. A Disconnect, an admin's end, a limit and the person's own end lock at once.
  Settled for the build on 2026-12-26: only a CONNECTED session cancels; a session begun in the wait locks at its own
  end; another controller's start makes the lock fall first; the time a session was kept (FR-138) counts into the 20 s;
  every way out of the process takes the lock; a lock that waited is for the session the drop left, whatever the screen
  shows by then; and the page says which hang-up is a redial's, since the device cannot tell. A closed tab waits too, by choice: the page does not hang up as it closes, and the server cannot tell a closed
  tab from a browser that died, which is the case the wait is for.

## Out of scope

- Unlocking remotely, and capturing the lock screen (FR-34's).
- `lock_on_end`'s policies and its default (`never`).
- Privacy mode (FR-99).
- Lock detection off Windows beyond today's.
- Event-driven lock state (D2).
- The desktop question's own callers: the code that binds capture and input to the input desktop.

## Related

FR-34 (#917: the consent notice, and the WTS probe), FR-92 (#1942: keep busy), FR-108 (#2322: display match and
presence), FR-99 (#2091: `lock_on_end`), FR-97 P2d-1 (a Mac's lock hint), FR-135 R17 (the cross-adapter trigger).

## Field log

Not read, and no criterion asks for it: what WTS reports as the lock state of a session that shows the logon screen with nobody signed in,
as the console session does on a client edition once a Remote Desktop connection has moved the person's session off
it. A service install's worker sits in the console session and asks about that session then; locked, unlocked and
unknown each read as the caller table says; which one Windows gives was not read before the close.

The reads a WTS that does not answer leaves parked, for P2 (AC8). Before P2a nothing capped them across session
starts: while WTS did not answer, each session's start could leave up to three threads of the blocking pool parked
(the monitor's first read past its bound, the poll's read after it, which the session's end left in flight, and
`auto`'s read past its bound), and display match's presence reads (`display_match.rs:1701`) parked threads the same
way, each through `spawn_blocking`: the 250 ms watcher's (`peer.rs:1584`) and a viewer's request's (`peer.rs:12120`,
`:12135`). P2a gives each kind of lock read one read in flight in the process, which every caller of that kind joins
and waits for its own bound at most, with a ceiling for a read that never returns and a cap on the parked ones (the
design's bound paragraph, D6). A WTS that never answers so leaves at most 1 + `STALE_CAP` reads in flight per kind,
whatever the number of sessions, and display match's `spawn_blocking` threads (the mode switch) each wait the bound
at most. When a session starts while its kind's read is past its bound, its start waits its bound at most, and its
lock row then waits for that read, or for that read's ceiling. A WTS that does not answer was not met in the field and
cannot be made on purpose, so AC8 rests on its cells.

| Date | Version | Read | Result |
|---|---|---|---|
| 2026-12-10 16:53Z | 0.4.246 | P2, the first Windows 11 host, the agent as the SYSTEM service, `lock_on_end = auto`. The console was locked, a session was started, and the console was unlocked through it. The same again with `lock_from_session` off. | Every decision line of `lock_on_end`, keep busy and display match named `source=wts` and the state the console was in. With the switch off, every one named `source=desktop`. At most 4 `lock-read` threads in one process (the cap is 6). 🟢 **AC5**, and half of **AC4**. |
| 2026-12-11 | master `f5f2609ca` | The cells and the docs of P1 and P2a, read against the code and in CI. A raw WTS read planted in `presence.rs`. | The cells are green on Windows and on Linux. The guard was red on the plant, and green again without it. 🟢 **AC1, AC2, AC6, AC7.** |
| 2026-12-26 03:49Z | 0.4.260 | P2, a second Windows 11 host on another build, a lab guest with nobody at it: unlocked, locked and unlocked again, with a session started in each state. Then keep busy moved the pointer for 330 s and nobody touched the guest. | The decision lines at a session's start named `source=wts` and the right state each time. Within about a second of a lock keep busy also wrote `lock=secure_desktop source=desktop` (2 of 2), the documented answer while the session still reads unlocked. After keep busy's 330 s the next session began with `unattended=true`. 🟢 **AC3, AC4.** AC8 was not met in the field; its cells are green. |
| 2026-12-27 04:47Z | 0.4.262; red on 0.4.261, on Ubuntu alone | P3 with `lock_on_end = always`, on Windows 11 and on Ubuntu 24.04 (GNOME, Wayland). The viewer's browser was killed; the lock was read from the session itself beside the daemon's lines. | RED: 0.4.261 locks at the drop, and who comes back meets a locked screen. GREEN on both: back 3 to 5 s after the device's line of the drop, the screen stays open and their Disconnect locks it; nobody back, it locks 20.0 s after that line (`nobody_back`); a restart in the wait locks first (`stopping`); with `lock_on_end_grace` off it locks at the drop. On Ubuntu, with a text console on the screen, the session the viewer left is the one locked. The device learnt of a killed browser 8 to 40 s after it. **AC9 waits for one clause, another account in the wait.** |
| 2026-12-29 07:48Z to 07:52Z | 0.4.263, on the server `hosted-20261227-9b8486b` | P3, the clause about another account: a Linux guest (Ubuntu 24.04, GNOME, Wayland) with `lock_on_end = always`. The first person's browser was killed, and somebody connected about 4.5 s after the device's line of the drop. Two rounds with another account, one in each direction, and a control where the same person comes back. | Both rounds: the lock fell 0.1 s before the other person's session began (`why=another_controller`), the screen read locked at its start and 12 s later, and they saw no picture of the desktop. The control: the screen stayed open for the 25 s until their Disconnect, which locked it. No red is claimed: 0.4.261 locks at the drop, whoever comes. Not read with a second account: Windows. 🟢 **AC9.** |
