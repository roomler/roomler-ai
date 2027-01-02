# Remote configuration — enabling exec / SSH from the dashboard

**Status: steps 1–6 SHIPPED** (#626, #630, #640, #645, #668). Step 4 took
option **C** from the fork in §7b — `exec_enabled` is live, `ssh_*` are
persisted and honestly reported as needing a restart. Option **A**
(supervisor-detected exit-to-restart) now exists **for the LOCAL path only**
(FR-84 D3: the LocalAPI's `RestartDaemon`, the companion's "Apply now",
`roomler restart`); remote configuration still never restarts a daemon, and
§7b records why both halves of that are deliberate.

This documents a design and the reasoning that constrains it. Claims about
behaviour were checked against the code at `5b60dacc` unless noted; the file
says where a check would need repeating.

## 1. The problem

Turning on `roomler exec` or roomler SSH for a device today means editing
`config.toml` on that host by hand and restarting the daemon. For one machine
that is fine. For a fleet it is the reason both features are still off nearly
everywhere: the last gate is the one nobody can reach.

The ask is to flip those keys — and other device-owned config — from the web
dashboard, by the device's owner or an org admin, with offline devices picking
up the change when they next connect.

## 2. The tension this design exists to resolve

`exec_enabled` and `ssh_enabled` are gate 4 of four, and gate 4 is documented as
**"the only refusal that survives a compromised server"**. It has that property
for exactly one reason: the server cannot write it.

A naive remote-config feature deletes that property. If the server can set
`exec_enabled`, then an attacker holding the server can set it too, and the
four-gate chain becomes a three-gate chain with a longer description. That is
not a hypothetical distinction — it is the whole reason the key is on disk.

So the design constraint is not "add a config-push message". It is:

> **Make the device remotely configurable without making it server-configurable.**

### The resolution: a device-local opt-in

A new device-owned key, `remote_config_enabled`, **default OFF and never
settable by the server**. The device opts in to accepting pushed config.

This preserves gate 4's meaning rather than eroding it. A device that has not
opted in cannot be opened by any server, compromised or not — the opt-in *is*
the refusal that survives. What changes is that opting in becomes a one-time
local decision instead of a per-key local decision, which is a real reduction in
safety and should be stated plainly rather than glossed: **a host with
`remote_config_enabled = true` has delegated gate 4 to its control plane.** The
default is OFF so that delegation is always a deliberate act.

## 3. Rejected: server-derived state (Design B)

The first plan had the agent derive `exec_enabled` / `ssh_enabled` from server
state at connect, with no local key at all. It was rejected on review for two
independent reasons, both worth recording so it is not re-proposed.

**It breaks break-glass.** Key-list SSH is the documented path for when the
control plane is the broken thing. It works during an outage *because*
`ssh_enabled` is on disk. Server-derived means "server unreachable at boot ⇒ no
SSH", which removes the capability precisely when it is needed.

**It would not have worked anyway.** `overlay.rs`'s `RuntimeFingerprint` — the
guard that decides whether a respawned overlay runtime re-attaches or rebuilds —
contains **no SSH field**. Flipping `ssh_enabled` and respawning re-attaches and
returns early, so `crate::ssh::maybe_intercept` never re-runs and the `SplitTun`
splice never happens. A live flip needed more than the plan accounted for. (This
is why the design below restarts the daemon rather than reconfiguring in place.)

## 4. Multi-org: primary-only

**Verified at `5b60dacc`:** `AgentConfig::for_org` scopes `server_url`, `ws_url`,
tokens, ids, overlay keys, routes and the netstack port — and **none** of
`exec_enabled`, `ssh_enabled`, `ssh_authorized_keys`, `ssh_account_mode`,
`ssh_port`, `ssh_host_key`. A derived org config inherits the primary's by
`clone()`.

So those keys are **host-global** while the server models exec/SSH policy
**per-org**. Left alone, org B's admin flipping a switch would change org A's
access to the same host.

The codebase already answers this shape for `rc:agent.update`:

```rust
// Multi-org P1: the self-updater is machine-wide, so only the PRIMARY
// enrollment may drive it — a secondary org's admin must not force-update
// a binary shared with every other org.
if !ctx.is_primary { /* counter + warn, then ignore */ }
```

Config push takes the same rule: **honored only on the primary org's WS**,
ignored-and-surfaced on secondaries via an `OrgStatus` counter, never silently
swallowed. A machine-wide key may only be driven by the machine's primary
enrollment.

⚠️ This means an org that is a *secondary* on a host cannot enable exec/SSH
there from its dashboard. That is a real limitation and the UI must say so
rather than showing a switch that does nothing.

## 5. Who may flip it

Not just `MANAGE_AGENTS`. Enabling exec on a device is granting a power, and the
role work in #600/#605 established the rule that governs this:

> **You cannot grant a permission you do not hold.**

Enabling `exec_enabled` on a device opens a door; a caller who cannot walk
through that door should not be able to open it for others. So:

| action | requires |
|---|---|
| enable exec on a device | `MANAGE_AGENTS` **and** `EXEC_DEVICE` |
| enable SSH on a device | `MANAGE_AGENTS` **and** `SSH_DEVICE` |
| add an `rc_media_canary` entry (FR-167 D23, [below](#the-canary-list-pushable-inside-its-own-line-fr-167-d23)) | `ADMINISTRATOR` |
| other device config, taking canary entries away included | `MANAGE_AGENTS` |

Device owners (`owner_user_id`) are subject to the same rule. Both bits are
deliberately absent from `DEFAULT_ADMIN`, which is what makes this meaningful.
The canary add has no bit of its own: no role below `ADMINISTRATOR` holds it,
whatever other bits it carries.

## 6. Shape

**Desired state on the agent row.** A `desired_config` sub-document on `agents`:
the keys an operator has asked for, plus who asked and when. This is the
offline story — nothing is "pushed" so much as *reconciled*, and a device that
was offline for a week converges on connect by the same path as one that was
online.

**Reconcile on connect, not just on change.** The agent compares its live config
against `desired_config` after hello. A change while connected is a nudge to
re-run that comparison, not a separate code path. One path means the
offline case is exercised on every single connect rather than only in the case
nobody tests.

As built ([FR-132](fr/FR-132-zero-copy-by-default.md) P1b): the nudge is the same
`rc:agent.config` frame, sent when a save lands on a connected device, directly
from the pod that holds the socket or over the rc ctrl lane from the pod that
took the PUT. It is best effort, and reconcile-on-connect stays what a device
converges by, so a lost nudge costs only the wait for the next connect.

⚠️ **The device has no revision check.** `apply` writes whatever frame arrived
last, in every released agent. So every `rc:agent.config` leaves through one
call, `Hub::push_desired_config`, which never sends a connection a revision at
or below one it already carried. Without it the connect path can read the row, a
save can push something newer, and the older read then goes out second and puts
the device back on a config the operator replaced. Never send this frame any
other way.

Two races remain, and what each costs differs. Reports are written by separate
tasks, so two answers milliseconds apart can land out of order. One save landing
right after a connect's push is enough, most likely during a pod roll, and it fails
safe: the row reads `pending`. The other takes two PUTs inside the window between
reading the row and writing it, so a script or two operators, not one person in the
dialog. They take the same revision and the hub sends only the first, so the device
can hold the document the row did not keep, and the row still reads as confirmed,
because the report's revision matches. A later save or the next connect heals both,
and on a stable link the next connect can be days away. After scripted saves, read
the device, not only the row.

**Wire.** A new `ServerMsg` variant carrying the desired keys.

⚠️ It must be gated on a hello capability flag. An older agent does not break on
an unknown frame — the parse-error arm logs at `debug!` and continues, which I
verified — but the frame **vanishes silently**, and the dashboard would show a
change that never landed. The server must know whether the agent understands it,
and the UI must show "device too old" rather than a spinner.

**Apply → persist → restart.** `config::save` already does atomic + fsync +
`.prev` + 0600/ACL, and is already called at runtime by `localapi_state.rs`
(the desktop companion's settings path). ⚠️ It needs the daemon's privilege —
`main.rs` records that a non-elevated `config::save` fails ACCESS_DENIED — which
is satisfied because the daemon is SYSTEM/root.

On a one-row Mac, root's daemon takes the one-row lock before this save (FR-155
P3b, `agents/roomlerd/src/signaling.rs:4561-4679`). While a conversion or a
`--revert` holds it, a push that needs no write to the file is answered at once;
one that needs a write writes nothing and is not answered yet: the newest such
push is kept, then written and answered on its connection once the lock is free,
and an older one never is. A daemon that stops or reconnects first drops the
kept push, and the server pushes again at the next connect, as on every connect.

**Restart, staggered 0–120 s.** `config_surface`'s own doc says every key but the
two live gate-4 flags (§7b) is read at daemon startup, so the surface is
`restart_required = true` for everything else — and since FR-84 D2 each
`ConfigEntry` says which. A fleet-wide push without jitter restarts every device
at once. The jitter is
per-device and derived from the machine id, so it is stable across retries
rather than re-rolled.

**The device reports back** (`rc:agent.config_status`). Every outcome, refusals
included. This is not telemetry — it is what makes the dashboard capable of
being honest, and it was promised by `ConfigPush::revision`'s own doc long
before it existed.

Without it, four situations are one situation on screen:

| what actually happened | what an operator must do |
|---|---|
| applied, in force | nothing |
| applied, waiting on a restart | restart the daemon |
| refused — not opted in | set `remote_config_enabled` **on the host** |
| refused — secondary org | ask the primary org's admin (§4) |
| never arrived — agent too old | update the device |

All five look like "nothing happened" from the server alone, and every one has
a different fix.

⚠️ **A report is a CLAIM BY THE DEVICE**, in the same sense as `ssh_activity`
and the opposite sense to `config_audit`. The audit collection holds the
server's own decision and is authoritative; this is what a host — possibly
compromised, possibly lying, possibly just old — says happened afterwards.
Stored on the agent row rather than folded into the audit trail so a reader can
always tell which is which.

⚠️ **`needs_restart` means this process does not run the value yet, whatever the
file holds** ([FR-132](fr/FR-132-zero-copy-by-default.md) P1c). `apply` compares
the desired value with the file, so once a value was written, every later frame
found the file matching and answered `noop`. A report is last-write-wins, so any
reconnect turned the row to `applied` while the daemon still ran the old value,
and a pod roll did that to every such device at once. The server cannot tell a
reconnect from a restart, so the device does it: the daemon records what it started
on (`running_on`, `agents/roomlerd/src/remote_config.rs:539`), and a key the pushed
document manages stays in `needs_restart` until this process runs it. A reconnect
still writes nothing to disk. A local edit waiting on a restart is left out,
because this report is about the push. A save back to the value this process runs
leaves nothing waiting, so it reads `applied` at once, and a restart would change
nothing. The record is of what the process runs, not of the file: a device whose
start could not mint its SSH host key runs SSH off while the file keeps the
owner's `ssh_enabled = true` (#3353), so a pushed `true` waits on a restart there
and never reads `applied`.

Two limits. A build before P1c, which shipped in 0.4.199, still turns the row to
`applied` at a reconnect, and no capability word marks the difference, so read the
row's `agent_version`. And an environment variable beats the file
for the encoder keys (`crates/tunnel-core/src/env.rs:30`), so a key set in the
daemon's environment reads `applied` after a restart while the environment's value
is in force, and no restart changes that. A supervised Mac worker gets the root's
value that way (`agents/roomlerd/src/macos_supervisor.rs:409`).

⚠️ **`held` (FR-167 D23) is never `applied` either.** The device took the
document, but its crash guard holds `rc_media_canary` entries a session ran when
the daemon last ended without a clean stop, and names them in the report's
`held` (`<path>:crashed`). The state beats `needs_restart` and `applied`
(`crates/modules/fleet/src/agent.rs`, `remote_config_view`), because the list reads
in force while those paths run their old code. What lifts it is in
[the canary's line](#the-canary-list-pushable-inside-its-own-line-fr-167-d23).

⚠️ **`config-report` is a SEPARATE capability verb from `config`**, and this is
the `ssh` / `ssh-consent` split recurring exactly as that doc predicted it
would. Agents rc.457 and rc.458 shipped `config`: they apply a pushed config
and say nothing. Reading "reports back" out of `config` would make the
dashboard wait forever for an answer from most of the fleet. ⚠️ `config` is a
PREFIX of `config-report` — matching must stay equality.

⚠️ **Compare revisions, not just outcomes.** A report about revision 3 says
nothing about revision 4. Reading only `outcome` shows a stale "applied" over a
change that never landed; reading only "there is a report" shows success for
the same reason. `RemoteConfigState` does that comparison once, server-side,
rather than in every client.

**Audit.** Every change and every refusal, in the same shape as `exec_audit` /
`ssh_audit`: who asked, which device, which keys, what the outcome was. The
refusals are the load-bearing rows — as in `agent_ssh.rs::dispatch`, the
decision function should return `Result<Applied, Reason>` and one call site
should record both arms, so "a new refusal that forgets to audit itself" stays
unrepresentable.

**Keys that are never the server's (FR-52).** Every `external_*` key is the device
owner's: gate 3 of cross-org access, and the password record behind it. `DesiredConfig`
cannot hold one, under a prefix test, so the key that matters is also the one added
after the test was written. The route says so instead of answering 200 for a key it
dropped: a body naming one is refused with a 403 and audited as `device_owned_key`
(`names_a_device_owned_key`, `crates/modules/fleet/src/remote_config.rs:368`). That
refusal is a courtesy to the admin who asked. What stops a compromised server is the
device, whose frame type drops the key whatever a frame carries
(`a_pushed_external_key_never_reaches_the_device`,
`agents/roomlerd/src/remote_config.rs:1366`).

**A non-security key on the same surface (FR-77 P3).** `encoder_cells_deny`
— the cell matrix's denylist, comma-separated `name:chroma` entries or `none`
— is pushable through the same `desired_config` document, reported the same
way (`needs_restart`: the probe runs once per process), and audited the same
way. It needs only `MANAGE_AGENTS`: unlike every other key here it is NOT a
gate — it only ever *removes* encoder cells a device would otherwise open, so
pushing it cannot grant anything. The device's opt-in (`remote_config_enabled`)
still applies, because the opt-in is about accepting pushed config at all, not
about any one key. ⚠️ A blank value from the dialog is "not managed"; a pushed
empty string CLEARS the device's key back to the built-in list.

**A second one (FR-119 P2b).** `fps_deny`, the frame-rate denylist
(comma-separated `name:fps` entries, `*` for every encoder, or `none`), rides
the same document on the same terms: `MANAGE_AGENTS` alone, because it only
ever *removes* rates above 60 a device would otherwise grant;
`needs_restart`, because the pump reads it through the config fallbacks,
registered once per process; audited like the rest. Unset on the device denies
nothing, so `none` is how a push says the same thing while a blank box hands the
key back to the device. A pushed value is not validated by the server, as with
`encoder_cells_deny`: an entry the device cannot parse is skipped, never widened
into a match, and `roomler config set fps_deny` refuses it locally.

**A third (FR-130 P1b).** `color_description`, the switch that has every
encoder write the BT.601 colour description it converted with
([FR-130](fr/FR-130-colours-decode-true.md)), rides the same document on the
same terms: `MANAGE_AGENTS` alone, because it is not a gate and grants nothing
either way (`off` only removes metadata from the stream, and `on` writes what
the built-in default writes), and `needs_restart`, because the encoders read it
through the config fallbacks, registered once per process. It is the kill
switch for a viewer or a player that misreads the description, reachable
without a person at each device. On the device the key is a tribool, so a push
carries a word:

| pushed `color_description` | what the device's key becomes |
|---|---|
| absent | not managed: left as it is |
| `""` | cleared, back to the built-in default (on) |
| `off` | `false`: no description, the stream earlier agents sent |
| `on` | `true` |

Unlike the two denylists, the server reads the word. It takes the words
`roomler config set` takes (`true`/`false`, `1`/`0`, `yes`/`no`, in any case),
stores the spelling above, and refuses anything else with a 400 that names the
key, recording nothing (`pushed_tribool`,
`crates/modules/fleet/src/remote_config.rs:379`). A tribool has no entries a
device could skip, so an unreadable word would reach every device as a no-op
reported as applied. Both ends read the word with one function
(`parse_pushed_tribool`, `crates/remote_control/src/models.rs:3532`), and a test
holds it to what `roomler config set` reads. A word that reaches a device anyway,
from some other server, leaves its key as it is, logged, and never fails the
keys beside it (`agents/roomlerd/src/remote_config.rs:847`).

⚠️ **Not managed is not a revert.** A device keeps what it was pushed last, so
an `off` is undone by pushing the default, and only then stopping management:
"Stop managing" alone leaves every device off. The dialog's select therefore
has four states, not the switches' three: cleared (not managed), the built-in
default, off and on (`ui/src/utils/managedTribool.ts`). An agent from before
P1b ignores the key and reports the push applied, as it does any key it
predates; no released agent before it writes a description at all, because P1
ships with P1b.

**A fourth (FR-132 P1).** `zero_copy_deny`, the GPU-input denylist and
[FR-118](fr/FR-118-gpu-resident-frames.md)'s kill switch (comma-separated
`name:gpu` entries such as `hevc_qsv:gpu`, or `none`), rides the same document
on the terms of the two other denylists. It needs `MANAGE_AGENTS` alone, because
it only ever *removes* a GPU form a device would otherwise open. It reports
`needs_restart`, because the probe reads it once per process and the encoders
read it through the config fallbacks
(`agents/roomlerd/src/remote_config.rs:883`). The server passes it on unread
(`crates/modules/fleet/src/remote_config.rs:503`): an entry the gate cannot read
denies nothing, because `gpu_hint::is_denied` matches only an exact `name:gpu`.
It exists so that a GPU-input cell can be turned off from the server before any
cell is on by default ([FR-132](fr/FR-132-zero-copy-by-default.md)). It binds a
cell on the built-in default list exactly as it binds one a device turned on by
hand: the deny is read after the switch's gate, whichever way that gate let the
cell through (FR-132 P2,
[encoders.md](encoders.md#the-default-list-fr-132-p2)).

| pushed `zero_copy_deny` | what the device's key becomes |
|---|---|
| absent | not managed: left as it is |
| `""` | cleared: deny nothing |
| `none` | `none`: deny nothing |
| `hevc_qsv:gpu, av1_nvenc:gpu` | that list: those encoders take CPU frames, reason `denied` |

⚠️ **`zero_copy` itself, the switch that turns the GPU path on, is NOT
pushable** (FR-132 decision 1). Turning a cell on stays the device's decision,
or a release's. `zero_copy` is a PREFIX of `zero_copy_deny`, so the test that
guards it compares whole keys (`the_device_owned_refusals_are_not_pushable`,
`crates/remote_control/src/models.rs:11012`); a prefix match would refuse the
kill switch along with the switch. `qsv_rate_mode`, FR-148 P2's switch that opens a QSV encoder off constant bitrate ([encoders.md](encoders.md#qsv-off-constant-bitrate-fr-148-p2)), is not pushable for the same reason: `DesiredConfig` has no such field, and it is not one of `DeviceSwitch`'s keys yet, so a push naming it is dropped unread with the body's other unknown keys and answers 200 having changed nothing. `rc_carrier_rank`, FR-148 P4's switch that ranks a session's mesh candidates below every TURN relay ([remote-control.md](remote-control.md#the-carrier-rank-fr-148-p4)), is not pushable the same way, and neither is `path_model`, FR-148 P1's switch that lets the path memory open a relayed session ([rate-control.md](rate-control.md#the-switch-d28)), nor `inflight_budget`, FR-148 D46's switch that computes the in-flight budget on the data-channel pumps and, under `on`, lets it hold a relayed session's frames in place of the relay byte gate and the VP9-444 watermark ([rate-control.md](rate-control.md#the-budgets-switch)), nor `video_deadline`, FR-148 P4b-3's switch for the deadline-limited video channel ([rate-control.md](rate-control.md#the-deadline-channel-fr-148-p4b-3--a-frame-that-cannot-arrive-in-time-is-not-sent)), nor `path_probe`, FR-148 P0's switch for the open-time train ([rate-control.md](rate-control.md#the-switch-and-its-entry-points)), whose `session` (FR-148 P3-3) also probes the path after the first frame on both data-channel pumps ([rate-control.md](rate-control.md#probes-in-a-session-p3-3)); an agent before P3-3 reads `session` as `off`.

⚠️ **A push reaches a connected device within seconds, and takes effect at the
restart after it.** A device that is offline picks it up at its next connect, and
its row reads `pending` until then. Either way the running daemon stays on the
old value: it writes the pushed one and reports `needs_restart`. Restart once the
device reports `needs_restart`, because restarting a device that has not reported
only delivers the push, and it takes a second restart. The same holds for every
`needs_restart` key here.

`roomler restart` at the device does it, with no `roomler exec` and no elevation.
Taking a deny off costs the same: `none` arrives the same way, and the deny holds
until the restart after it ([FR-132](fr/FR-132-zero-copy-by-default.md) §8).

**A fifth (FR-135 §7.1), and the first that is live.** `rc_media_legacy` sends a
device's remote-desktop sessions back to a media path's OLD code: comma-separated
path names, one per [FR-135](fr/FR-135-one-rc-media-pipeline.md) phase
(`media_plan` today, `stats` and the rest as their phases land), or `none`. It is
every FR-135 phase's kill switch. It needs `MANAGE_AGENTS` alone: a push sends
sessions back to code the device already ran, or clears the list back to the
built-in defaults, and never further, because nothing pushed can turn a path's new
code on ahead of its default. The server checks the value's shape and refuses a
spelling no device could read with a 400 (`check_media_path_list`,
`crates/remote_control/src/models.rs:3556`, called at
`crates/modules/fleet/src/remote_config.rs:467`), so `media-plan` or `Media_Plan`
never reads as applied while doing nothing. It does not check the names, which
belong to the device's build: it stores the value as given
(`crates/modules/fleet/src/remote_config.rs:504`), and a device ignores a name its
build does not know. A newer phase's name therefore reaches an older agent as
nothing, and still sits in its file for the release that knows it.

It is **live**, unlike the four before it. Its one read site is each session's
open (`RemoteConfigServices::media_paths_with`,
`agents/roomlerd/src/remote_config.rs:360`), so a push applies from the device's
next session with no restart, and the device reports it under `live`, never
`needs_restart` (`agents/roomlerd/src/remote_config.rs:910`). A session never
changes path mid-flight.

| pushed `rc_media_legacy` | what the device's key becomes |
|---|---|
| absent | not managed: left as it is |
| `""` | cleared: no entries |
| `none` | `none`: no entries, still managed |
| `media_plan` | that list: the next session sends no `rc:media-plan` |

⚠️ **Pushed and local values share the one key**, as `zero_copy_deny`'s do. A
push of `none`, or a clear, also removes an entry the owner set on the device,
and the next session runs that path's new code again. That stays within the
opt-in's bargain (§2), and it is why the owner's lasting remedy is the opt-in.

**On a supervised Mac** the GUI worker builds each session from its own file,
which a push to the root's row never reaches. So the daemon sends its entries
along with each session (`SessionParams::media_legacy`,
`agents/roomlerd/src/delegate.rs:774`, from `media_legacy_for_delegate`,
`agents/roomlerd/src/remote_config.rs:517`). The worker adds them to its own
before it decides the session's paths. Adding legacy entries can only send a path
back, so this never turns code on, and a daemon older than the field sends
nothing.

Entries match whole names by equality, never by prefix, and an old path forces
the paths that stand on it onto the old path too (§7.1's second table, in
`agents/roomlerd/src/media_paths.rs`). The session's `rc:media-plan` names both,
in `legacy`, so a reader sees what the key did. `ROOMLERD_MEDIA_PLAN=0`, R2's
first switch, still works and reads as a `media_plan` entry. Alone it adds no log
line, so a host that set it before the keys existed logs nothing new.

⚠️ **An agent that predates the key ignores it and reports the push applied**, as
it does any key it predates. Until a device runs a release with R0a, its row reads
`applied` while its sessions are unchanged. The release that carries R0a is named
in [FR-135](fr/FR-135-one-rc-media-pipeline.md)'s step log.

`rc_media_canary`, the key that turns a path's new code on before its default
does, is set on the device (`roomler config set rc_media_canary <names>`) or
pushed inside its own line (below). It is live the same way, and loses to
`rc_media_legacy`. A canary entry this build has no new code for, or whose
requirement is on the old path, is refused and named in the plan's `refused`. The
first name a build honours is `capture_wait`, from the release that carries
FR-135 R4a: the two DataChannel pumps wait in the capture
([remote-control.md §5.1g](remote-control.md#the-datachannel-pumps-wait-behind-capture_wait-fr-135-r4a)).
The second is `capture_stage`, from the release that carries FR-135 R4b, and it
stands on the first, so a device names both (`capture_wait,capture_stage`): the
FFmpeg DataChannel pump captures on a thread of its own
([remote-control.md §5.1g](remote-control.md#the-ffmpeg-datachannel-pump-captures-on-a-stage-behind-capture_stage-fr-135-r4b)).

#### The canary list, pushable inside its own line (FR-167 D23)

Until FR-167 D23 the canary was not pushable, for `zero_copy`'s reason (FR-132
decision 1), and a body naming it was refused as a `device_owned_switch`. D23 made
it pushable so that a phase's new path can be turned on for opted-in devices with
no release ([FR-167](fr/FR-167-rc-media-pipeline-finished.md) §5.1). It stays the
one media key that turns new code on in a SYSTEM or root process before its field
proof, so it has a line of its own, decided against the **stored** request:

| the request, against the stored list | needs | refused with |
|---|---|---|
| adds a name (from not managed, every name is one) | `ADMINISTRATOR` | 403 `cannot_add_media_canary` |
| adds a name to a device whose last hello lacks `media-canary` | the verb as well | 403 `media_canary_unsupported` |
| a shorter list, `none`, `""` (a clear), or not managed | `MANAGE_AGENTS` alone, on an agent of any version | — |
| the same names, in any order or spacing | nothing extra | — |

- **An add is a set difference of whole names**
  (`DesiredConfig::adds_media_canary`, `crates/remote_control/src/models.rs:3450`, on
  `media_path_names`, `:3595`). `none` and blanks name nothing. `none` (managed, no
  entries) and an absent key (not managed) stay two requests on the wire, in the
  store, on the device and in the dialog. ⚠️ Not managed is no kill: the device
  keeps what its file holds, a name pushed earlier included. The kill is `none`, a
  shorter list or a clear.
- **The bit** is `decide`'s own arm, after SSH's
  (`crates/modules/fleet/src/remote_config.rs:295`). ⚠️ It is never `MANAGE_AGENTS` "for
  symmetry with `rc_media_legacy`": legacy only sends a session back to code it
  already ran, and the canary runs code no field read has proven yet. No new
  permission bit either: `ADMINISTRATOR` is the bypass every role below it lacks.
- **The verb.** A device whose agent predates D23 drops the field unread and
  reports the push applied, with no crash guard behind it, so an add needs the
  device's last hello to carry `media-canary` (`media_canary_supported`,
  `crates/modules/fleet/src/remote_config.rs:319`). ⚠️ The verb is matched by equality,
  never by prefix: a later `media-canary-v2` is not it
  (`media_canary_matches_by_equality_only`). The bit is asked first, so a device
  admin is told about the bit, never about the device's build.
- **One audit call site** records every arm, the two new refusals included
  (`route_verdict`, `crates/modules/fleet/src/remote_config.rs:338`).
- **The store is a compare-and-swap** on the revision the route read and decided
  on (`AgentDao::set_desired_config`, review F2). Two requests that read one
  revision cannot both land: without it, a device admin's re-statement of an
  entry, decided against the list before an `ADMINISTRATOR`'s `none`, was stored
  over that kill, and the kill's nudge was skipped as a revision already sent.
  The loser stores nothing and answers 409, audited `stale_revision`; the
  dialog says so, reloads the device and keeps the admin's draft, and saving
  again is decided against the new request. The write comes before the one
  audit call, so the row says what happened (a device removed in between is
  `device_removed`, 404; a database error is `store_failed`, 500, answered after
  the audit call, #4991; such a write can still have landed, and the device's
  stored revision tells). The route reads the row on the primary.

Version skew, each way:

| server | agent | an add | a take-away |
|---|---|---|---|
| before D23 | any | 403 `device_owned_switch`, as before | 403 `device_owned_switch` |
| D23 | before D23 (no `media-canary`) | 403 `media_canary_unsupported` | 200, and it changes nothing there: the old agent drops the key unread either way |
| D23 | D23 | 200, and the device's gates decide | 200 |

⚠️ **On an agent before D23 the stored list does nothing in either direction**
(review F3). Such an agent runs `rc_media_canary` from its own file only (FR-135
R4a), so a take-away push is stored and answered `noop`, and its file keeps its
entries. The listing says so: `remote_config.ignored` holds `rc_media_canary`
whenever the request manages the key and the device's hello lacks
`media-canary` (`remote_config_view`), and the dialog adds that the kill there is
`rc_media_legacy`, which every agent since FR-135 §7.1 reads. A pushed entry that
outlives a rollback to an agent before D23 runs there with no crash guard: the
residual risk, with `rc_media_legacy` as its kill.

**The device keeps its gates** (`agents/roomlerd/src/remote_config.rs`): only the
primary org's push is taken, the opt-in is read live and is never in
`DesiredConfig`, and the list is read at each session's open, so a session never
changes path mid-flight. A push parked while another run held the one-row lock
reads the opt-in again before it is written (review F9), and is answered
`not_opted_in` when it was revoked meanwhile. ⚠️ Revoking the opt-in afterwards
does not undo an entry already written: the way back is a take-away push before
the revoke, a local `roomler config clear rc_media_canary`, or the crash guard. On a one-row Mac the
root hands its screen worker its LEGACY entries only (`media_legacy_for_delegate`),
so a pushed canary entry runs in no delegated session
(`a_pushed_canary_entry_is_never_handed_to_a_one_row_macs_worker`). `zero_copy`
stays local: the route still knows no such key.

**The crash guard** (`agents/roomlerd/src/canary_guard.rs`). A session about to run
a canary entry beyond the build's default writes a record beside the config first
(`rc-media-canary.json`, through the machine folder's held write on Windows), off
the signalling task (`spawn_blocking`, review F8). That write is **durable before
the session runs the entry** (review F1): the bytes and the rename are flushed
(Unix: the folder is fsynced after the rename; Windows by path:
`MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH)`; the machine folder: the held
file's handle is flushed after the rename by handle), so an OS crash cannot take
the record back. A write or a flush that fails refuses the session's entries
`unguarded`. The session's paths carry the mark (`MediaPaths::with_mark`), and
the peer, the pump and the capture stage each hold a clone: the record goes
`RELEASE_GRACE` (30 s) after the LAST of them drops (review F6), a floor rather
than the whole wait, since an encoder, a capture or a GPU context is released as
its own owner drops, and a crash in that teardown is still a crash under the
entry. A record left open when the daemon ended, however it ended, HOLDS its
entries at the next start:

- every session refuses a held entry as `<path>:crashed`, and that path runs its
  old code;
- the config report names it under `held` on every answer of the primary org's
  push (`applied`, `noop`, `not_opted_in`, `failed`: review F7; never on
  `not_primary`, since the guard is machine-wide state a secondary org's admin must
  not read), and the server's state is `held`, never `applied`
  (`RemoteConfigState::Held`);
- the hold lifts only when **nothing names the entry any more**: neither the
  device's own list nor the last push that carried the key, whose names the
  guard keeps (`CanaryGuard::note_push`, `Inner::lift_unnamed`). Who lifts which
  hold is the table below. Naming it again after a lift is a new add, so an
  `ADMINISTRATOR`'s.

| The held entry is named by | Its hold lifts on | Why |
|---|---|---|
| the last push that carried the key, whatever the file says | a push that stops naming it: the kill, a shorter list, `none` | a local `none` would be undone by the standing request, re-sent at every reconnect, which writes the entry back with no new add (review F4, the hub's ruling A) |
| the device's own list only: no push carried the key, or the last one did not name it | a local edit that stops naming it (`roomler config set`, `roomler config clear`) | a push that once carried the key does not decide an entry it never named. After the opt-in is revoked (gate 4 refuses every later push) or the key goes back to *not managed*, no push may ever come, and a crash under the device's own entry must still hold (the hub's second review, P1) |
| every name the list held, at a start whose record could not be read or parsed | a push only | what a push named went with the record, so the guard counts the list as pushed: the conservative reading (P3). A device that takes no push gets out by a kill push once it opts in, or by an administrator of the machine deleting `rc-media-canary.json` while the daemon is stopped |


⚠️ **One false hold, on the safe side** (the hub's ruling of 2026-12-15): a removal
and a re-add the device never saw, because it was offline in between, leave the
entry held, since the device only ever sees the newest request. The way out:
with the device ONLINE, push a removal (the hold lifts as the push stops naming
the entry), then the `ADMINISTRATOR`'s add. The listing shows `held` meanwhile.

⚠️ **The guard's verdict is conservative, on purpose, and differs from #3289's.**
The crash bookkeeping reads a run its host ended (an OS restart, a power loss)
as no crash. The guard does not: a record left by a session that did not end
cleanly holds its entries even across an unclean OS restart, because a GPU path
can take the operating system down with it. Only a clean stop or the session's
real end, its teardown's grace included, clears a record, and a clean stop is
read where no media code can still run (review F5): `run`'s graceful door only
asks for it (`CanaryGuard::ask_clean_stop`), and `main` clears the records after
the runtime has shut down within its budget (`run_end::finish_clean_stop`; a
blocking task left behind keeps them); a deliberate end of the daemon's own
clears them last, just before its exit (`run_end::mark_deliberate_end`). Both
hold for a run whose start could not save its crash mark too (#4991): that run
has no mark to take off, and `run_end` keeps its guard beside the run's book,
not in it. A process the OS or a supervisor ends between the two keeps its records, and the
next start holds them. A false hold costs one
`ADMINISTRATOR` re-add; a false clear risks a crash loop on a fleet device. A
record that cannot be read holds every entry beyond the default the list names,
and counts the list as pushed (the table above), and one that cannot be written
refuses the session's entries as `unguarded`. The guard's lock is held across
its writes' flushes, so nothing on an org's signalling task waits on it: the
config report reads the held entries on a blocking thread (`canary_held`), and
a session's mark copies the grace at its open, so its drop takes no lock (the
hub's second review, P2).

⚠️ **`rc_sessions_survive_reattach`, FR-138's switch that keeps a live remote
session through the loss of the control socket, is not pushable.** It
stays the device's decision, as `ws_flat_redial`, `ws_path_wake` and
`tunnel_peers_survive_reattach` do: `DesiredConfig` has no such field
(`crates/remote_control/src/models.rs:3291`), and the daemon reads the key when it
starts (`crates/agent-core/src/config_surface.rs:742`). A body that names it is
refused, as one naming `rc_media_canary` was before FR-167 D23: a 403 whose message names this key,
audited as `device_owned_switch`, by whole name, so a key that only starts like it
is not it (`DeviceSwitch`, `crates/modules/fleet/src/remote_config.rs:148`;
`a_push_naming_the_resume_switch_is_refused_by_its_whole_name`,
`crates/tests/src/rc_resume_tests.rs:521`). Until FR-138's AC6 it was dropped
unread with the body's other unknown keys (`rest`,
`crates/modules/fleet/src/remote_config.rs:72`), and the push answered 200 as if it
had taken. It is on by default since FR-138 P4-1, and changes nothing until the server announces a window.
Turn it off on the device (`roomler config set rc_sessions_survive_reattach off`, then
`roomler restart`); `roomler config clear` returns it to the default, on.
The fleet is staged server-side instead, through the resume scope, which a platform
admin keeps
([deployment.md](deployment.md#a-roll-and-a-live-remote-session-fr-138)).

⚠️ **`tunnel_sessions_survive_reattach`, FR-158's switch that keeps a device's live
tunnel sessions through the loss of its control socket, is not pushable either.**
It is the device's decision, or a release's, as FR-138's is: `DesiredConfig` has no
such field, and the daemon reads the key when it starts
(`crates/agent-core/src/config_surface.rs:670`). A body that names it is refused the
same way: a 403 whose message names this key, audited as `device_owned_switch`, by
whole name, so neither a key that only starts like it nor R3's
`tunnel_peers_survive_reattach` is it (`DeviceSwitch::TunnelSessionsSurviveReattach`,
`crates/modules/fleet/src/remote_config.rs:156`;
`a_device_switch_is_refused_by_its_whole_name`, `:1192`;
`a_push_naming_the_tunnel_resume_switch_is_refused_by_its_whole_name`,
`crates/tests/src/rc_resume_tests.rs:585`). It is off by default, and on it changes
nothing until the server announces a window. Turn it on or off on the device
(`roomler config set tunnel_sessions_survive_reattach on`, then `roomler restart`);
`roomler config clear` returns it to the default, off. The fleet is staged
server-side through the same resume scope
([deployment.md](deployment.md#a-roll-and-a-live-tunnel-session-fr-158),
[tunnels.md](tunnels.md#the-exit-keeps-its-sessions-for-the-window-p3a)).

**A sixth (#4947): the IPv6 host switch.** `ice_host_ipv6` decides whether the
device offers ICE host candidates on its IPv6 addresses. One read decides that
(`HostV6::now`, `crates/tunnel-core/src/transport/host_v6/mod.rs:522`), and two
filters apply it: each remote-desktop session's (`RcOverlay::local_ip_filter`,
`agents/roomlerd/src/rc_overlay.rs:866`) and each tunnel data-channel peer's
(`host_ip_filter`, `crates/tunnel-core/src/transport/webrtc_dc.rs:458`). It is on
by default, and the daemon never turns it off by itself, so on a device where
nobody can run `roomler config set`, such as a GPO-locked desktop, a push is an
admin's only lever. It rides the same document on `color_description`'s terms. It
is a tribool carried as a word, which the server reads with `pushed_tribool` and
keeps in one spelling (`crates/modules/fleet/src/remote_config.rs:458`).
It needs `MANAGE_AGENTS` alone. It reports `needs_restart`, because that read
reaches it through the config fallbacks, registered once per process
(`agents/roomlerd/src/app.rs:4665`).

| pushed `ice_host_ipv6` | what the device's key becomes | what its sessions and tunnels offer after the restart |
|---|---|---|
| absent | not managed: left as it is | what they offered before |
| `""` | cleared, back to the built-in default (on), which follows each release | host candidates on its IPv4 addresses and on the IPv6 addresses Chrome would use |
| `off` | `false` | no host candidate on an IPv6 address; IPv4 host, server-reflexive and relay candidates as before |
| `on` | `true`, pinned: it stays on should a release turn the default off | host candidates on its IPv4 addresses and on the IPv6 addresses Chrome would use |

```mermaid
flowchart LR
    A["admin: the dialog, or PUT desired-config"] -- "MANAGE_AGENTS, the word kept in one spelling" --> S["agents.desired_config"]
    S -- "rc:agent.config, at connect or on a save" --> D{"the device"}
    D -- "remote_config_enabled unset" --> R1["refused: not_opted_in"]
    D -- "this org is a secondary on it" --> R2["refused: not_primary"]
    D -- "opted in, this org its primary" --> W["ice_host_ipv6 written to its config file"]
    W --> N["needs_restart, until this process runs it"]
    N -- "a local restart" --> F["run_cmd registers the file's fallback"]
    F --> P["its sessions and tunnels read ICE_HOST_IPV6"]
    F -- "supervised Mac" --> M["the root hands ROOMLERD_ICE_HOST_IPV6<br/>to the GUI worker"]
    F -- "two-row Mac" --> T["the person's sessions: on only while<br/>both halves read on (an off wins)"]
```

**It meets the rule the five keys above meet.** Each of their reasons in the code
states it for its own key. A key needs `MANAGE_AGENTS` alone when it is not a gate
and grants nothing, so a push only ever *removes* what a device would otherwise
open (`encoder_cells_deny`, `crates/remote_control/src/models.rs:3302-3307`), or
sends the device back to code it already ran, or clears the key back to the
built-in default, "and never further" (`rc_media_legacy`, `:3345-3350`). Turning
new code on ahead of its default stays the device's decision, or a release's
(`zero_copy`, `:3338-3342`; the device switches,
`crates/modules/fleet/src/remote_config.rs:140-142`). `ice_host_ipv6` meets each
part:

- **`off` only removes.** The ICE agent applies the session's IP filter to host
  candidates and to nothing else (`gather_candidates_local`,
  `crates/vendored/webrtc-ice/src/agent/agent_gather.rs:391`, and its UDP-mux twin,
  `:566`). Server-reflexive candidates bind the unspecified address of each family
  (`:841`), the UDP relay binds IPv4 (`:1006`), the TURNS relay connects over TCP to
  the TURN server's name (`:1028`), and none of them reads the filter. On
  Windows, `off` is what every agent before #4949 offered: code the device already
  ran. Linux and macOS agents offered IPv6 host candidates before #4949 as well, so
  on them `off` removes candidates the device would otherwise offer. That is the
  denylists' clause, under which a push removes encoder cells a device has always
  opened.
- **`on` and a clear ask for what the built-in default runs today**, so neither
  turns anything on ahead of the device's release. A clear follows the default
  as each release sets it. `on` pins `true`: should a release turn the default
  off, a device pushed `on` stays on until a push of the default or of `off`
  (#4967's review, N6; `color_description`'s `on` has the same shape). The
  caption says so.
- **`on` and a clear also undo an `off` the owner set on the device.** Pushed
  and local values share the one key, and the file keeps no mark of who set it.
  So a push of `on`, or of the default, to a device whose person turned the
  switch off with `roomler config set`, for a VPN that carries IPv4 only, say,
  turns it back on at the next restart, and nothing at the device says so.
  The allowlist keeps `ssh_exec_streaming` out on exactly that ground: it is the
  owner's kill switch for a data path
  (`crates/remote_control/src/models.rs:3255-3262`). This key is not one. It
  chooses which of the device's addresses a session's ICE offers, and the
  session's data flows either way, over its IPv4, server-reflexive and relay
  candidates. The operator kept both directions behind the device's opt-in,
  the bargain under which `exec_enabled` is pushed (§2; the ruling of
  2026-12-14, on #4967's review). The owner's lasting `off` is
  `ROOMLERD_ICE_HOST_IPV6=0` in the daemon's environment, which beats every
  push (below). The caption says all of it.
- **It is no gate.** It decides which of the device's addresses a session's ICE
  offers, never whether a session, a tunnel or a person is let in. Consent, the
  tunnel policies and SSH's gates read nothing of it.
- **It cannot cut the device off.** The control socket is TCP and TLS, with no ICE
  in it (`agents/roomlerd/src/ws_connect.rs:416`), and DERP dials the same way.
  Fleet RPC rides that socket (`agents/roomlerd/src/signaling.rs:7296`), and a
  SYSTEM exec claims its command over HTTPS
  (`agents/roomlerd/src/exec_service.rs:2118`). Roomler SSH rides the overlay,
  whose WireGuard carriers gather LAN endpoints on IPv4 only
  (`crates/tunnel-core/src/overlay/direct.rs:212-215`) and read no ICE filter. So a
  wrong push degrades the path of a session or a tunnel, and the push that undoes
  it arrives the same way. On a host with no IPv4 address at all, `off` can leave
  a session or a data-channel tunnel with no path. All that is left there is a
  server-reflexive candidate on IPv6, where a STUN server answers on IPv6, and a
  relay over TURNS on TCP: its connect resolves the TURN server's name through the
  OS (`crates/vendored/webrtc-ice/src/agent/agent_gather.rs:988`, `:1028`), so it
  reaches the server over IPv6 or through NAT64, while the UDP relay binds IPv4
  (`:995`). Where neither answers, nothing is left. The operator accepted this
  for an IPv6-only host, and `off` is pushable to a device on every OS (#4947's
  review); the dialog's caption says it. The control socket, exec and SSH stay up
  through it.

**What an admin sees.** The dialog offers the colour description's four states
(`ui/src/components/admin/RemoteConfigDialog.vue:303`), and its caption
says what `off` leaves, that a push cannot take the device offline, and that
`on` pins the value while the built-in default follows each release (above).
It says that `on`, or the default, also undoes an `off` set on the device, and
that an `off` in the daemon's environment beats every push (above).
It also says the four cases this section states where that is not the whole
story: on a host with no IPv4 address `off` can leave a session no path
(above); a value in a daemon's environment still wins over a push to its row
and reads applied (below); on a two-row Mac an `on` pushed to one row reads
applied while the other row's `off` keeps the person's sessions off (below);
and a roomlerd older than the key reads applied with its sessions unchanged
(the table's last row). After a Request:

| the device | the row's chip | the dialog |
|---|---|---|
| online, opted in, this org its primary | `restart needed` | "Saved on the device — restart required", and "Saved on the device, waiting for a restart: `ice_host_ipv6`"; after a restart, "Applied" |
| offline | `config pending` | "Waiting for the device"; at its next connect, as above |
| not opted in (`remote_config_enabled`) | `config refused` | "Refused — the device has not opted in", with the command a person at the machine runs |
| this org a secondary on that host (§4) | `config refused` | "Refused — this organization is a secondary on that host" |
| its roomlerd predates the key | none, once it answers | "Applied", while its sessions are unchanged: its frame type drops a key it does not know |
| a two-row Mac: `on` pushed to one row while the other row says `off` | as the first row | "Applied" after a restart, while the person's sessions still offer no IPv6 host candidate: an off wins from either half |

Remote config never restarts the daemon (§7b). `roomler restart` at the device
applies the push, as do the companion's Apply now and `roomler exec … -- roomler
restart` under exec's own gates.

**After the restart, a pushed value reaches what a local edit reaches.** A push
writes the file that the daemon holding the control socket loaded at its start
(`RemoteConfigServices::new`, `agents/roomlerd/src/app.rs:5468`, in the `run_cmd`
that registered that file's fallbacks at `:4665`). `roomler config set` writes the
same file (`config_set`, `agents/roomlerd/src/localapi_state.rs:1782`), so the
next start reads either the same way:

- that daemon's own sessions and tunnels read the value as `ICE_HOST_IPV6`'s
  fallback;
- on a supervised Mac the GUI worker builds the sessions, and the root hands the
  value on as `ROOMLERD_ICE_HOST_IPV6`, as it hands every switch in
  `LIVE_WORK_SWITCHES` (`crates/tunnel-core/src/env.rs:341`; `worker_env_args`,
  `agents/roomlerd/src/macos_supervisor.rs:478`);
- on Windows the worker the service starts is that daemon, and it reads its own
  file: the machine's for a SYSTEM worker, the person's for the person's
  (`pick_config_path`, `agents/roomlerd/src/app.rs:1191`). The service hands on
  only a value its own environment sets
  (`agents/roomlerd/src/win_service/supervisor.rs:2113`);
- on a two-row Mac, the default, each half is its own enrollment with its own
  control socket and its own file, so a push writes the file of the half whose
  row it goes to: the root half's for its `-daemon` row, the per-user half's for
  the person's row. The person's sessions are built by the per-user half, which
  offers IPv6 host candidates only while its own read and the root half's word
  are both on: an off wins from either half (`switch_on`,
  `crates/tunnel-core/src/transport/host_v6/mod.rs:739`). The root half's word is
  its status, which the per-user half's footprint feed notes
  (`record_machine_switch`, `agents/roomlerd/src/person_socket.rs:1201`). So an
  `off` pushed to the `-daemon` row reaches the root half's tunnels at its
  restart and the person's next session a few seconds after the root half serves
  its socket again; an `off` pushed to the person's row reaches the person's
  sessions at the per-user half's restart, and not the root half's tunnels. An
  `on` pushed to one row while the other says `off` reads applied and leaves the
  person's sessions off, the safe direction. With the supervisor on, a root half
  that sets the key hands its value on as the worker's environment, which beats
  the person's file
  ([remote-control.md](remote-control.md#whose-switch-a-peer-follows));
- on Linux the daemon that holds the socket builds its sessions and tunnels
  itself, from the file a push writes.

A test follows a pushed `off`, `on` and clear to the value read and the value
handed on, and holds each to what a local edit gives
(`a_pushed_ipv6_host_switch_is_written_reaches_the_worker_and_a_blank_clears_it`,
`agents/roomlerd/src/remote_config.rs:2022`). An environment variable beats
the file here as it does for the encoder keys (the two limits above), so a device
that sets `ROOMLERD_ICE_HOST_IPV6` reads `applied` after a restart while the
environment's value is in force. Pushed and local values share the one key, as
`zero_copy_deny`'s do: `on` or a clear also removes an `off` the owner set on the
device, within the opt-in's bargain (§2, and the bullet above). An `off` in the
daemon's environment is the owner's lasting one: it beats every push, and on a
two-row Mac an `off` in either half's environment keeps the person's sessions
off, the root half's its own tunnels too.

⚠️ **The reach is the opt-in's.** A device that has not set
`remote_config_enabled` refuses every push, this one included (§2), and most
devices have not ([FR-135](fr/FR-135-one-rc-media-pipeline.md) §7.1 measured 4
of 37). On those the kill switch is a person at the device or a forward release.

## 7. What this does not do

- **No bootstrapping problem.** Enabling `exec_enabled` remotely does not
  require exec: the control WS is the channel. Stated because it is the first
  thing that looks circular.
- **No secondary-org control** (§4).
- **No in-place SSH flip** (§3) — enabling SSH restarts the daemon.
- **`remote_config_enabled` is never itself remotely settable.** If it were,
  the whole design would be one push away from meaningless.

## 7b. The restart problem — found building step 4, changes the plan

Step 4 said "apply, persist, staggered restart". Building it turned up four
facts that make the restart the hard part of this whole feature rather than a
detail at the end of it. All verified at `09ada123`.

**A persisted change is inert until restart.** `signaling::run(cfg: AgentConfig)`
takes an OWNED snapshot at startup and passes it down by reference;
`exec_enabled` is read as `agent_cfg.exec_enabled` per request from that
snapshot, never re-read from disk. So writing config.toml changes nothing about
the running daemon. `config_surface`'s `restart_required = true` for every key
but the two live flags is exactly right.

**There is no self-restart primitive.** `restart-service` is Windows-only,
external (an admin runs it), and does an SCM Stop+Start — which a process cannot
perform on itself. The auto-updater's restart is a *side effect of the package
install* (the `.deb` postinst, the MSI), not something callable.

**"Exit and let the supervisor restart me" is the standard mechanism on all
three platforms** — systemd `Restart=always`, the Windows supervisor's
`ExitReaction::Respawn`, launchd `KeepAlive` — **and the daemon cannot currently
tell whether it is supervised.** Nothing in the tree checks `INVOCATION_ID` or
equivalent. Orphan `roomlerd run` processes demonstrably exist in the field (the
pre-rc.435 hosts). A fleet-wide config push that exits them would take every one
**permanently offline**, which is a far worse outcome than the manual edit this
feature exists to remove.

**The Windows respawn path has an open bug** (`decide_exit_reaction` maps exit 0
to `Respawn` with zero backoff — see CLAUDE.md's known issues). Anything built on
exit-to-restart inherits it.

### The fork

- **A — supervisor-detected exit-to-restart.** The real fix. Needs a
  "am I supervised?" probe per platform, and the Windows supervisor bug closed
  first. Highest value, highest blast radius; a mistake takes hosts offline.
- **B — apply + persist now, restart stays manual.** Safe and small, but the
  change does nothing until someone restarts the device — which for `exec_enabled`
  is circular, since remote restart is what exec is for.
- **C — make the keys live instead of restart-required.** Put the config behind
  a watch/`ArcSwap` so a push updates the running value. For `exec_enabled` this
  looks tractable: it is a bool read per request. For `ssh_enabled` it is not —
  `RuntimeFingerprint` has no SSH field (§3), so the `SplitTun` splice would not
  re-run without more work. C avoids the restart entirely for the key that
  matters most, and is independent of A.

### ⚠️ C creates an asymmetry, and the asymmetry has to be fixed with it

Making a key live for the SERVER while the owner's own edit still waits for a
restart inverts the property gate 4 exists for. `exec_enabled` is documented as
*"the only refusal that survives a compromised server"* — a refusal that takes
effect on the next service restart, while the compromise's assertion takes
effect on the next command, is a much weaker claim than that sentence makes.

So the LocalAPI's `ConfigSet` re-seeds the live flags after its save
(`RemoteConfigServices::adopt_local`), and `remote_config_enabled` is live too.
The second one matters more than the first: it is how the owner REVOKES the
delegation, and a revocation that waits for a restart leaves the server pushing
over a decision already made.

⚠️ This does not stop the next reconnect from re-applying a standing
`desired_config`, and it must not — a device with `remote_config_enabled = true`
has delegated the key, which is the bargain in §2. Turning the OPT-IN off is
the owner's actual remedy, which is precisely why that one is live.

**C then A** looks right: it removes the restart from the common case, and
leaves the dangerous mechanism to be built deliberately rather than because
step 4 needed it. But this is a real decision with real trade-offs, not a
detail to settle by momentum — hence written down here rather than chosen
silently.

### A, built — for the local path only (FR-84 D3, 2026-09-25)

Option A now exists, as the LocalAPI verb `RestartDaemon`: the desktop
companion's **Apply now** and `roomler restart` ask the daemon to exit so its
supervisor relaunches it. Every objection above got an answer rather than a
waiver, and one did not — which is why remote configuration still does not use
it.

```mermaid
flowchart TD
    Ask["RestartDaemon over the LocalAPI<br/>(companion Apply now · roomler restart)"] --> Sup{"supervisor PROVEN<br/>at startup?"}
    Sup -- "none (orphan roomlerd run)" --> R1["refuse — exiting would take<br/>the device offline"]
    Sup -- "scm · task · systemd · launchd · FR-43" --> On{"local_restart_enabled<br/>(read from the file)"}
    On -- off --> R2[refuse]
    On -- on --> Rate{"last accepted restart<br/>≥ 30 s ago? (record on disk)"}
    Rate -- no --> R3["refuse, naming the wait"]
    Rate -- yes --> Sd{"systemd: does the unit's<br/>EFFECTIVE policy restart<br/>this pid on exit 9?"}
    Sd -- no --> R4[refuse]
    Sd -- "yes / not systemd" --> Rec["write the record (fsync + rename)<br/>— a restart that cannot be recorded does not happen"]
    Rec --> Ans["answer DaemonRestarting"]
    Ans --> Commit["answer written → internal shutdown<br/>(the auto-updater's graceful path:<br/>mark_clean_shutdown, no crash counted)"]
    Commit --> Exit["exit 0 under the SCM, 9 elsewhere"]
```

| objection (§7b, above) | answer in D3 |
|---|---|
| **The daemon cannot tell whether it is supervised.** | `supervision::detect` decides once at startup, from evidence only a supervisor leaves: the SCM host and the Scheduled Task pass a hidden `run --supervisor scm\|task`; the FR-43 root daemon passes `--supervised`; launchd sets `XPC_SERVICE_NAME` to one of our `com.roomler.*` labels; systemd sets `INVOCATION_ID` **and** the process sits in one of our units' cgroups (the id alone is inherited by every shell under GNOME Terminal). Never the config file. Anything else is `none`. |
| **Orphan `roomlerd run` processes exist.** | `none` always refuses. A pre-rc.435 root daemon, a hand-run process, a container's PID 1 — none of them is ever asked to exit. |
| **systemd: what if the unit does not restart?** | Before accepting, the daemon asks systemd itself (`systemctl show`: `MainPID`, `Restart`, `RestartPreventExitStatus`, `RestartForceExitStatus`, `SuccessExitStatus`) and mirrors `service_shall_restart`: this pid must be the unit's main process, and the effective policy — drop-ins included — must restart exit status 9. Any failure to get that answer is a refusal. |
| **The Windows respawn has zero backoff** (`decide_exit_reaction` maps 0 to `Respawn`). | Exactly what ONE deliberate restart wants, so an SCM worker exits **0**. A loop is impossible because the verb refuses a second request within 30 s of the last *accepted* one, and that record lives on disk beside the config — it binds the relaunched process too. At most one restart per 30 s, whatever a client does. |
| **A restart must not look like a crash.** | It rides the internal-shutdown path the auto-updater already uses: `mark_clean_shutdown`, the runtime torn down as for an update, then the exit code. The SCM supervisor also maps the sentinel 9 to `Respawn` and records no crash for it. |
| **launchd relaunches only a non-zero exit.** | Everything but the SCM exits `RESTART_REQUESTED_EXIT_CODE = 9` — outside the Linux units' `RestartPreventExitStatus=7 8`, and nothing else in the tree exits 9. Tests assert both packaged units and both packaged plists. |

**A second caller: the daemon itself (FR-96 P2b, 2026-10-13).** A per-user Linux
daemon whose binary was replaced restarts through the same door once nothing it
serves would be cut (`RestartHandle::arm_from_within`, `localapi_state.rs:381-440`).
It runs the same supervisor proof, record and systemd read-back, but not
`local_restart_enabled`, because no local client is asking. It is not a server
lever: what sets it off is a file replaced ON the device, by the root update
helper's verified install or an admin's `apt upgrade`. And an install restarting
the daemon is what every other install flavour has always done.

**Why the remote path still does not restart anything.** The objection that
survives is the fleet. A config push lands on every device an admin selects,
and the ones that cannot come back are precisely the ones D3 refuses — the
orphans — so a push would either restart the healthy majority and silently skip
the rest (the dashboard then shows "applied" beside devices still running the
old value), or need its own reporting for a state that has no local person to
read it. And a server able to restart daemons holds every device's uptime on a
button, which is the same compromise this document exists to refuse for
`exec_enabled`. So a pushed key stays `applied-pending-restart` until someone at
the device applies it — or an operator runs `roomler exec … -- roomler restart`,
which needs every one of exec's four gates, the device's own `exec_enabled`
included (exec already runs anything as root, so it grants nothing new), and
which the daemon still refuses on the same terms as a local request.
`DesiredConfig` carries no restart and no `local_restart_enabled`, and
`the_device_owned_refusals_are_not_pushable` fails the build if either appears.

## 8. Order

1. `remote_config_enabled` key + config-surface entry, default OFF. Inert alone.
2. `desired_config` on `agents` + the authz rule in §5 + audit collection.
3. Hello capability flag + the `ServerMsg` variant + reconcile-on-connect.
4. Apply + persist on the agent, primary-only. ⚠️ The restart half is NOT
   settled — see §7b. A persisted change is inert until the daemon restarts;
   the safe self-restart that now exists (FR-84 D3) is deliberately LOCAL, so
   a pushed restart-required key still waits for a person at the device.
4b. `rc:agent.config_status` — the device reports what it did, behind its own
   `config-report` verb, resolved server-side into `RemoteConfigState`. Found
   while starting step 5, which cannot render "secondary org" at all without
   it: only the DEVICE knows it is a secondary, so the server has no way to
   report that state on its own.
5. Dashboard UI, including the "secondary org" and "agent too old" states.
   `RemoteConfigDialog` (a device menu entry + a row chip). Three things it
   does that are not decoration:
   - **Tri-state per key** (`ManagedSwitch`): *leave alone* / *off* / *on*. The
     wire has three states and a switch has two — `undefined` means the device
     keeps what it has, and an operator toggling exec must not silently assert
     a value for every other key.
   - **Combination warnings.** An empty `ssh_authorized_keys` is not one. A
     server grant (`roomler ssh`) is tried before the list and needs no key in
     it and no `ssh_account_mode`: it runs as the device's SSH policy says. So
     the empty default still reaches every caller the server grants, and it
     refuses only a key-list session, the break-glass route (#4325). The dialog
     warns where a key-list session would authenticate and then run nothing:
     keys with an unset `ssh_account_mode`. That is a device "on" for that
     route and doing nothing — the same silent-nothing this whole feature
     exists to remove, so the dialog says so before you save rather than
     leaving you to find out by `ssh`ing at it.
   - **Grant bits mirrored** (`canGrantDeviceExec` / `canGrantDeviceSsh`), so a
     caller without `EXEC_DEVICE` sees a disabled control and the reason,
     rather than a 403 they cannot attribute to themselves or to the device.

   ⚠️ It writes an INTENT and says so at the top. Every other device dialog in
   the admin UI writes a server-side policy that takes effect on save; a reader
   who assumes this one does too will misread every status on it.
6. Desktop companion — **no code needed, verified rather than assumed.** Its
   settings pane is built entirely from `cmd_config_entries`, which is
   `config_surface::SURFACE`, which has carried `remote_config_enabled` with
   its full description since step 1. The generic pane picked it up the day it
   landed.

   What DID need code is the other half: a `ConfigSet` through that pane now
   re-seeds the live flags (`adopt_local`), so an owner's edit takes effect at
   the same moment a pushed one would. See §7b — option C created that
   asymmetry, and leaving it would have made gate 4 the slower of the two.

   ⚠️ **On a root-mode install the pane reaches the root daemon over its
   person socket (#2871, design A).** Through FR-43 P2 a supervised Mac is two
   enrollments with two files, and the companion's LocalAPI client reaches the
   per-user half, so `exec_enabled` / `ssh_enabled` flipped in the pane changed
   a file the root daemon — the one `roomler exec` and `roomler ssh` talk to —
   never reads (measured on 0.4.169: the worker's file read `ssh_enabled =
   false` while the root half served SSH). The root daemon's own socket is
   root-only, and its person socket admitted no config verb at all, on a Mac's
   root half and on a Linux system install alike (#2891: there the pane read
   "Could not load the configuration" and fell back to a per-user file a system
   install does not have). Design A (the operator, 2026-10-25) admits two: the
   listing, and `ConfigSet` of exactly the keys that are the console person's
   own call — the table `localapi::CONSOLE_PERSON_KEYS`
   (`crates/localapi/src/lib.rs:3749`): where incoming files land, whether a
   controller may record, keep busy, privacy mode, lock on end, display match,
   the browser check, what a session may use, external access. Where
   recordings are saved stays root's on a root-mode install, pending a check
   of the folder each time a recording starts. **Gate 4 is not among them.**
   `exec_enabled`, `ssh_enabled` and `remote_config_enabled` are served
   read-only there (`ConfigEntry::read_only = "root_only"`, `person_view`,
   `:4091`), and a `ConfigSet` of them is refused by name with the
   administrator's command (`not_on_the_person_socket_for_key`, `:4135`): on a
   root-mode install gate 4 stays `sudo roomler config set exec_enabled true`,
   on both OSes. The pane shows the root daemon's value of the switch, marked,
   instead of another daemon's — on a two-half Mac the machine-side rows come
   from the root half and the session rows from the worker
   (`config_surface::Owner`, `crates/agent-core/src/config_surface.rs:212`;
   `merge_two_halves`, `agents/roomler-desktop/src/commands.rs:1020`; the table
   in [desktop-companion.md](desktop-companion.md) §5) — and a daemon older
   than design A, which still refuses the listing, gets the administrator's
   path in place of rows (`root_daemon_only`,
   `agents/roomler-desktop/src/commands.rs:1441`). Whether the person at the
   seat may switch gate 4 on a root-mode install — Windows' pipe lets every
   interactive user — is the policy call still open on #2871.

## 9. Not built, on purpose

- **Option A on the remote path** (§7b). Supervisor-detected exit-to-restart
  exists since FR-84 D3, but only behind the LocalAPI; a push never restarts a
  daemon. The `ssh_*` keys are therefore still restart-required after a push,
  reported as such rather than pretended into effect.
- **A server-side restart verb.** A server able to restart daemons would hold
  every device's uptime on a button, and the devices that could not come back
  (orphan `roomlerd run` hosts) are exactly the ones it could not see. The
  local verb refuses those; there is nothing for a server to send.
- **Secondary-org control** (§4). A borrowed device is not yours to
  reconfigure; the UI says so instead of showing a switch that does nothing.
