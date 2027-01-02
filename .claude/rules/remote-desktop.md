---
paths:
  - "agents/roomlerd/src/**"
  - "agents/roomler-desktop/**"
  - "crates/remote_control/**"
  - "crates/modules/remote/**"
  - "crates/modules/fleet/**"
  - "ui/src/components/remote/**"
  - "ui/src/views/remote/**"
  - "ui/src/composables/useRemote*"
---

# Remote desktop — pillar 1 invariants

<!-- Moved from CLAUDE.md on 2026-10-28 (verbatim then; re-worded on 2026-12-12 into one rule a bullet, no rule changed), when that file had grown to 58 KB and was
     loaded on every prompt and into every subagent. docs/development.md keeps the encoder preference order, and CLAUDE.md a pointer here. This file loads only when Claude reads
     or edits a file matching `paths:` (Claude Code path-scoped rules). Keep it under 40,000
     characters: from Claude Code 2.1.309 an on-demand file is cut there. Block HTML comments like
     this one are stripped before the model sees the file. -->

Design: `docs/remote-control.md` · encoders: `docs/encoders.md` + the `encoder-cells` skill · rate control: `docs/rate-control.md`.

### Remote desktop

- One native agent per controlled host, the API as a signalling-only relay, the browser as controller.
- All media + input flow over direct WebRTC P2P (TURN-relayed if needed): the server never sees raw pixels or keystrokes.

**Wire**:

- `rc:*` JSON over the existing `/ws`.
- `ClientMsg`/`ServerMsg` in `crates/remote_control/src/signaling.rs`.
- ObjectIds are raw hex strings, and `Permissions` serialises pipe-separated (bitflags 2.x convention). Tests lock both.

**Agent capability verbs** (`AgentCaps.rpc`):

- The wire stays `Vec<String>`, because fleet agents span many releases and a typed wire format would strand them. Both sides go through `models::RpcCap`.
- Adding a verb: variant → `wire()` arm (the match is exhaustive, so the compiler makes you) → `ALL` entry (a test makes you).
- ⚠️ **Unrecognised verbs are IGNORED, never an error.** A newer agent may advertise something this server has never heard of, and an additive list is only additive if old readers skip what they don't know.
- ⚠️ **`ssh` is a PREFIX of `ssh-consent`** ("runs a server" vs "honours `consent_mode`"), and `config` is a prefix of `config-report`.
  - Matching must stay equality: `starts_with`/`contains` would silently mark every ssh-capable agent consent-capable, fleet-wide.
  - Locked by `ssh_does_not_imply_ssh_consent`.
- ⚠️ The wire spellings are a compatibility surface: renaming one doesn't fail loudly, it makes every deployed device look like it lacks the feature.

### Input: a chord only `mods` names (#3046)

- The arbiter reads `InputMsg::Key.mods`, and no backend does.
- A key press naming a modifier the session does not hold (the soft keyboard's sticky keys, a controller's one-key chord) is tapped whole on its `down` frame, with nothing recorded as held (`chord_tap`, `docs/remote-control.md` §6).
- ⚠️ **Don't split it into a press now and a release on the up frame, and don't have the viewer send modifier frames for it.** An older viewer's one input channel is `ordered: false, maxRetransmits: 0`, so a lost up frame is a stuck Ctrl on the host, which is worse than a bare letter.
- ⚠️ On a Mac host a held Cmd answers the Ctrl bit, because a viewer rewrites Ctrl to Cmd in the key's code and not in `mods` (FR-13). Without it every Ctrl+C from a viewer presses a second, literal Ctrl.

### Input: a release always reaches the host (#3316, #3701)

- ⚠️ While a per-user Windows worker is locked or on UAC (`Observed::holds`) no session's input is injected: every release goes through `let_go` or the `Event` arm, which owe it to `HeldBack` until the hold is over. A new road to the injector takes the same gate.
  - Keep busy's moves do not pass it: they have a lock gate of their own (`keep_busy::host_win`, `session`).
  - ⚠️ A FAILED lock read holds its own session alone (`Observed::host_holds`). Counted for everyone, one viewer's slow probe drops every other viewer's input in silence.
  - `peer.rs` reaches the arbiter through `SessionInput::takes` alone, which hands an event on BEFORE it asks whether the host is held. The other order loses the release.
- ⚠️ A window with more rights refuses a per-user Windows worker's input without a word (`input/front.rs`). Never hold input back for it: every event is injected, and a release it refused is repeated once a normal window is in front.
  - **Don't read the key's state right after the release** to see whether it landed: under such a window Windows tells a normal program that nothing is down.
  - The repeat needs all three: the key reads down, no session holds it, no person has touched the machine for a moment. Windows has one state for a person's key and the controller's.
  - One read of one key we let go of, never a loop over the keyboard (EDR).
- ⚠️ The arbiter's queue never merges, evicts or reorders, and a full one still takes a session's end (`Cmd::always_arrives`) and the release of what is down (`Door::pass`), and no other release. A new command that ends something goes there too.
- ⚠️ Keys and buttons have a reliable, ordered channel of their own, motion the lossy one (`docs/remote-control.md` §6.5). Both are labelled `input`, so the INPUT check on the label covers both: never give one a label of its own.
  - The viewer opens it only for a device that says `reliable-keys`, by equality, and never sends a press on one and its release on the other.
  - Everything from either channel goes through the session's one `Door`, under its lock. It holds motion and the wheel to the order of the clicks around them, by `edge`, and moving motion for 400 ms at most: a wait with no end freezes the pointer.
  - ⚠️ A relative press names the counts of the last 100 ms (`COUNTS_NAMED_MS`), and the door puts in those that did not come. Never name more: what a poor link lost earlier the person has made up for by hand, and it would throw the pointer off its target at the click.
  - The motion channel's close releases nothing while the keys' channel lives.
- ⚠️ An input is noted before it is injected (`input::noted`), and presence reads the idle clock before the notes. The other order makes the controller a person at the machine. So does a new way for a controller to sign the computer in that notes nothing: a lock that ends without a controller's note in the last minute was ended by a person (#5512, `docs/display-match.md`).

### Input: until the first picture, only a wake (#3696)

- ⚠️ While a system install's automatic capture waits, at its open, for a display that is off, and until a second after its first frame went out, the viewer's input moves the pointer and does nothing else (`only_wakes`, `docs/linux-capture.md` §1.2.1).
  - **Don't count that wait as viewing** (`ViewingMark`): it reads as the shorter fix, and it lets a click and typed text into a screen nobody at the viewer's end has seen.
  - **Don't end it with the open** (`DrmCapture::guarded`): the rest of what a person types to wake the screen then lands in an application they cannot see yet.
  - The seat is read at each input (`seat_guard::waking`), never when the wait began: the screen can lock in the dark.
- A release goes through while everything else is dropped, a button's without its position (`lets_go`): the device outlives the session, and a dropped one leaves the key down.

### Encoders — load the `encoder-cells` skill

Preference resolution: **CLI `--encoder` > env `ROOMLERD_ENCODER` > `encoder_preference` in config TOML > `Auto`**.

Everything else about the encoder surface lives in the `encoder-cells` skill and `docs/encoders.md`:

- the child-process capability probe and its two phases;
- the cache;
- the `encoder_cells_deny` kill switch;
- the codec × backend × chroma cell matrix;
- the per-backend traps (NVENC / QSV / AMF / VAAPI / D3D12 / Vulkan / VideoToolbox).

Three that must not be re-learned the hard way:

- ⚠️ The probe runs in a child process, and a failure costs the cell it died in or, with no cell to blame, "no hardware" (#3267).
  - A capability probe is untrusted third-party code by definition (vendor drivers, GPU firmware), and does not belong in the daemon's address space. Before this, a fault inside one took `roomlerd` down, and the service manager restarted it straight back into the same probe.
- ⚠️ **A gate applies at every entry point, or it is a courtesy.** The cell denylist was probe-only until 0.4.90, and a session opened a denied cell the hello never advertised.
- ⚠️ **A probe proves an OPEN; only a SESSION proves a CELL.**

### A notice belongs to the session that sees the picture (#5337, #5345)

- Sessions of one profile share a pump. What its capture finds out goes to every session on the pipeline, through `Pipeline::opened`, `tell_waiting`, `tell_unavailable` and `session_notices` (`docs/multi-org.md` §6.2). A pump that tells only its own session leaves the others without a word.
- ⚠️ Never keep the answer on how far the input reaches for who joins later: a permission granted or lost since makes it untrue, and the page keeps a warning until it is closed. Ask again, at the joiner's first picture (while the capture is opened again the input route is gone; a stage's pump sends its last picture again meanwhile, and that one does not count, so a pump starts its stage through `Pipeline::on_a_stage`). A page that is loaded again shares its own old session's pump for 25 to 30 s: it is left to its own open (`may_be_its_owner_again`).
- ⚠️ An `asking` mark is set and ended under the pipeline's lock, and nothing under that lock waits, sends or asks the desktop. Set after the lock, it can outlive the first picture, and the "Being viewed" banner stays away while somebody watches.
- ⚠️ **A new way to give a session something of this computer, or to let its viewer change something on it, calls `session_given::note` BEFORE it does** (#5345). Where the desktop's own dialog comes first, a session is listed as `nothing_yet` until something is noted, and the banner stays away for it, 15 s at most (`AT_MOST`). Never note what the page sends by itself as it connects (its settings, its stored `rc:display-match`): that is every session, and the banner is back on the dialog. The first note of a session says in the log what it was (`the session was given something of this computer`). A step made longer between the listing and the dialog needs a longer bound; a cell holds the sum.

### Input: typed text never attaches per frame (#3047)

`KeyText` reads the target's CapsLock through `AttachThreadInput`, and that call resets the target's key state.

- ⚠️ **The read stays once per run of typing (`caps_for_frame`, `docs/remote-control.md` §6.4), and nothing on the per-frame path may attach to another thread's input.**
  - Read once a frame, it landed between the target reading Shift-down and reading the key Shift was for, and the character came out unshifted.
- ⚠️ A keyboard hook cannot see this bug: every lost character shows Shift held, because the injected keys were right. Read what the target translated.

### Host consent (FR-27, closed)

Moved from CLAUDE.md's Known Issues; the full field log is in `docs/fr/FR-27-consent-surfaces-and-desktop-companion.md`.

**[MEDIUM]** [2026-04-17, rewritten 2026-08-29 by FR-27, #854] Host consent now has a **`PromptSurface` chain**: native (`win`·`mac`·`x11`) → companion (`roomler-desktop` over LocalAPI) → notification (Linux, the desktop's own, with Approve/Deny: FR-93 P6f) → cli (`roomlerd consent`) → none, which reports `no_prompt_surface` instead of a silent deny.

- The chosen surface is logged per prompt (before it, "the prompt didn't appear" was unattributable).
- ⚠️ On Wayland the native panel is the X11 one, and only through an Xwayland that already runs (#2029).
  - It connects at the question and closes the connection after it. Never at the daemon's start, and never to a Wayland session's display with no Xwayland running: the connection itself starts one on GNOME, and holding it keeps it.
  - `native=true` is said only once the X server answered that the window is on the screen, within 2 s; those 2 s are never spent on the signalling loop.
  - A per-user daemon shows it there, with no guarantee of stacking above native windows (mutter offers no `wlr-layer-shell` at all; KWin offers `zwlr_layer_shell_v1`, but only to a native Wayland client, #2286).
  - A root daemon has no `DISPLAY` and falls through to the companion by design, not by omission.
- ⚠️ The X11 panel uses the session's own X server over its local socket, and no other (`indicator::x11`, "Whose X server"): one that runs as the daemon's account, or one of root's where logind names an active X11 session of that account on exactly that display; for a root daemon anyone's session there counts (`docs/remote-control.md` §11.2).
  - An answer that does not come in time is no panel, and the next surface is asked. Never read it as a yes.
- ⚠️ An agent-side prompt timeout must not come back as a bare `granted:false`: "nobody was at the machine" reaching the controller as "a human refused you".
  - The hub waits 5 s longer than the window it announces: with equal timers its own fallback fired ~130 ms before the agent's reasoned verdict.
  - ⚠️ So an RC prompt's window runs from the request, its surfaces beside it (#4000): never make it wait for them again. On a Linux root daemon they take up to 11 s, and the hub's timer then answers a bare timeout first.
- ⚠️ A server directive must never override a device's `auto_grant_session=false`: `consent::strictest_of` makes the local setting a floor.
- ⚠️ The folder whose files can answer a prompt is the daemon's own (`ConsentBroker::for_daemon`, #3939), or there is none. Then the file channel is off, and the broker's books hold the markers and the answers.
  - Never add a stand-in folder (one below the temporary folder, or that folder itself, was removed by #3939).
- ⚠️ On a Mac the tray's socket is never the asking root daemon's: on one row it is the screen worker's, on two rows the per-user half's.
  - Each lists and decides the root's questions over the root's person socket (`consent_relay`, #3864, #3967).
  - The root counts the tray only while that road is open and the person socket answers within 1 s.
  - On one row the road is a worker that said `relay-consent`, matched by equality.
  - On two rows it is a per-user half that said `consent_relaying` over the person socket: taken from that socket's own person only, never root, and held only for that connection's life.
  - A closed road keeps the floor (`no_prompt_surface` at the window's end), never an answer at once.
  - Write nothing into the person's home for this: the announcement lives in the root's memory.
- ⚠️ A Mac's native panel is a surface only while the window server serves its process (#4053).
  - A root daemon that launchd started before login is refused, and a log-out detaches one that was served, each for the rest of its life.
  - Then `indicator::panel_gate` answers `false`, and the question goes to the app as a taken panel's does.
  - Never turn that `false` into a deny or an accept.
  - Never restart the daemon to bring the panel back: a restart ends every live session on the Mac.
  - Drawing from the person's own session is FR-149 (#4054).
- ⚠️ On a Mac the app that counts for a question is the app of the person at the screen, and nobody else's (#4054, `companion::start_tray`): `/dev/console`'s owner first, then `pgrep -u` for that uid.
  - Never ask the process list without the uid: `pgrep -x` alone finds the app of a person who has switched away, and the question is then on no screen.
  - "The app is up" is kept for the person the start looked at, not for the one at the screen when the question came.
  - For a person with no LaunchAgent of the app, a one-row Mac's root daemon opens it, and no other daemon does: on two rows that app has no daemon to ask.
  - launchd's 125 for the person at the screen is "not yet", never "no" (#5375): they are signing in, and launchd starts their app a moment later. Ask again while they are there, and look at the process list first, since `kickstart -k` ends an app that runs.
  - Root opens the bundle only when it is root's own and nobody else can write it (`bundle_refusal`). The rule is `one_row::not_roots_alone`, which `one-row` starts a person's child by: never a second one beside it, and never an opening without it.
- ⚠️ On Linux and Windows too, a question is for the session at the screen, and for no other (#5431, #5299; `companion::start_tray`).
  - Linux, a system daemon: the person whose desktop `seat0` shows (`asked_session`). Never "the first active graphical session": a login screen's session is one, and so is a remote person's, since logind calls every seatless session active.
  - Linux, a per-user daemon: its own person, in an active session of theirs. Behind the login screen or another person they are not asked.
  - Windows: `localapi::screen_session`, the one definition the answer's gate reads, and only while Terminal Services does not call it disconnected. Never `desktop_running` for a question: it finds the app in any session.
  - A verdict is kept for the person or session it was reached for. "Nobody" never keeps an "up".
  - A question's notification goes to the same person (`session_of_a_question`). `helper_session` is for the capture's helpers, not for a question.
- ⚠️ A native panel's refusal says why (#4164, `indicator::NotShown`):
  - `Busy` while it shows another question;
  - `NoPanel` where it cannot reach the screen, whatever it holds (`panel_takes`: no panel first, read with no lock held, then busy).
  - The road is the same, and the caller's words are not: a question nothing else showed reads the busy panel's sentence, which never says that nobody is at the screen, and busy wins over a closed road (`Prompted::why_not_shown`).
  - Never fold the two back into one `false`.
- ⚠️ On a one-row Mac the screen worker draws the root daemon's questions on its own panel (FR-149 P1, `indicator::session_panel`).
  - **A session process's word routes a question and never decides one.** Its `PanelTold` only marks the question `Native`, and the panel's Approve reaches the root over the app's road, the person socket's gates and the seat asked again (`consent_relay::panel_clicked`).
  - Never add a frame or verb that decides a question from the worker's word.
  - Never make `native` from an attached worker, a word said or a seat read: only a `shown` within `PANEL_WITHIN`.
  - **At most one panel on the screen.** Once the session panel was asked, the root daemon's own panel is not tried, and neither panel takes a question while the other shows one.
  - `consent-panel` is matched by equality, as `relay-consent` is.
- ⚠️ The console-session read is a root process's only (`reads_console_session`): a root daemon's window-server connection belongs to the console session it started in.
  - A two-row Mac's per-user half has a GUI session of its own, which a fast user switch away and back leaves alive, and the switch posts the same names: a read there ends its panel at the first switch.
  - Never give a per-user process the reader.
<!-- RETIRED-NAME-ANCHOR: the env-var spelling on the line below carries a
     retired product name deliberately — it is what the daemon actually reads,
     so renaming it would silently disable every virtual-desktop host. FR-27. -->
- ⚠️ A `ROOMLER_AGENT_VIRTUAL_DESKTOP=1` host is not a consent surface, even though its X display connects: the only viewer of that Xvfb is a remote controller, so an unattended host reports `timeout` where the truth is `no_prompt_surface`, and an attended one lets viewer A approve viewer B.
- Field-verified: `no_prompt_surface` (2026-08-29, 2026-09-25), `prompt_owner` on GNOME Wayland (2026-10-23), all five consent modes, two concurrent viewers through `free` ↔ `exclusive`, and the `exec` and `ssh` prompts on the same surface as an RC one (2026-10-24; two BROWSERS on one PC are enough).
- `push` reaches the owner in-app AND by web push. Prod has had a push service since 2026-10-24.
- Each browser opts in through the notification panel's *Turn on* (#2817); a page load never prompts.
- The controller is told who is asked (`consent_asks` on `rc:session.created`, #2810), and words the wait and the outcome for that person.
- The X11 panel was field-verified through Xwayland in FR-93 AC10 (0.4.141), and the macOS panels in FR-149 on a one-row Mac (0.4.260, 2026-12-26): the session panel, and the root daemon's own (`panel=root`).
- Detail: `docs/fr/FR-27-*.md`.

### Input: a Noop is not final (#2066, #3164)

An injector without permission is dropped and opened again, so a first event before a display, `/dev/uinput` or a grant no longer kills input until a restart (`docs/remote-control.md` §6.1b).

- ⚠️ Off macOS each try is a real open and each failure warns, so the wait doubles up to a minute. Don't shorten it: a root daemon with no `DISPLAY` never gets an injector.
- ⚠️ That daemon's try opens nothing (#3787). `input/no_display.rs` says why once a session: at INFO with nobody signed in at the screen, at ERROR when someone is.
  - The kind is read from the error's TYPE (`NoDisplayToOpen`), never from enigo's text.
- ⚠️ Who is at the screen is a look at the seat taken for the session's first line, not the desktop brief alone, which can be a minute old.
  - The look runs on threads of its own, 1.5 s at most: the input arbiter's thread serves every injector and must never wait on logind (#3830).
  - Without an answer in time, the brief's kind stands.
  - Later, only a NEWER read of the seat changes the kind.
- ⚠️ `has_permission()` must stay true for any backend that works: this retry drops whatever reports false.

### A daemon at rest starts no X server (#2029)

On GNOME Wayland the first client that connects to `DISPLAY` starts an Xwayland, and GNOME's own programs then hold it until the person signs out. One read that lets go at once is enough.

- ⚠️ Before the daemon connects to X on its own account (no question, no session), it asks `xwayland::connect_starts_none`, or `is_xwayland` where an Xwayland is of no use (`docs/linux-capture.md` §1.4). `scrap::Display` is an X11 client on Linux too.
- ⚠️ "Not Wayland" is not "X11": logind has no type for a session in the background, and taken for X11 it lets a read start an Xwayland at a user switch.

### The virtual desktop's X server exit (#3671, #3918)

What was open when the daemon's virtual desktop lost its X server follows the new server or is told to reconnect (`docs/linux-capture.md` §2.4, `docs/remote-control.md` §6.1c).

- ⚠️ **No tokio signal listener ahead of the run loop's own.**
  - The supervisor tells a stop from an X server exit by a stop grace, never by a signal.
  - tokio installs the process's SIGTERM handler for good at the first `signal(SignalKind::terminate())`. A listener made earlier, when the desktop starts, would swallow a SIGTERM that lands before the run loop's, and the daemon would run on.
  - `git grep -n 'SignalKind::terminate()' -- agents crates` must show one call in the agent, `terminate_signal` in `app.rs` (the other hits are the server's `crates/api/src/main.rs` and a doc comment).
- ⚠️ **A capture whose X server went away answers `Ok(None)`, never `Err`.**
  - The pumps reopen a capturer that errs, so an error there would reopen the session's capture on the new server by itself, which belongs to FR-135's capture contract (#3293).
  - The CI test counts frames only, so it does not tell the two apart.
