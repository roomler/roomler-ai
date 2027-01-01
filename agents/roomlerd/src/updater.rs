// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Self-update against the release feed.
//!
//! Reads the update feed on roomler.ai ([`DEFAULT_PROXY_URL`], a cached copy
//! of GitHub's release list) every 4 h, compares the newest tag to the running
//! binary's `CARGO_PKG_VERSION`, and — when newer — downloads the platform-
//! appropriate installer (MSI / .deb / .pkg) and spawns it detached.
//!
//! Scope: the agent exits after spawning the installer so the installer
//! can overwrite the binary without `ERROR_SHARING_VIOLATION`. The
//! Scheduled Task / systemd unit / LaunchAgent registered via
//! `roomlerd service install` re-launches the new version within a
//! minute of the install (Windows, the registration's one-shot starts,
//! #3292) or immediately (Restart=on-failure on Linux, KeepAlive on macOS).
//!
//! Trust model: the feed is not a trust anchor. `download_asset` checks
//! whose bytes they are (Authenticode and the publisher, or the pinned `.asc`)
//! and which release they are (`artifact_version`) before anything runs.

use anyhow::{Context, Result, bail};
#[cfg(target_os = "windows")]
use roomler_node_core::no_wait::{self, Deadline};
use serde::Deserialize;
use std::path::PathBuf;
use std::time::Duration;
use tunnel_core::env::node_env;

use crate::held_files::Asker;

/// GitHub "Releases" repo slug. Centralised here so a fork can redirect
/// its update feed without grepping the codebase.
pub const RELEASES_REPO: &str = "roomler/roomler-ai";

/// Default proxy endpoint that caches GitHub's releases response on
/// the roomler-ai API server. Eliminates the per-IP GitHub rate
/// limit (60 req/hr unauth) that bites fleets of agents behind one
/// NAT. Override via `ROOMLERD_UPDATE_URL` env var for self-hosted
/// deployments or in dev. The update check falls back to direct GitHub
/// when it is unreachable; a lookup by tag follows `release_sources`.
pub const DEFAULT_PROXY_URL: &str = "https://roomler.ai/api/agent/latest-release";

/// How often `run_periodic` wakes up and checks for a newer release.
///
/// A5 (2026-08-02): 24 h → **4 h**. The 24 h default was the fleet's
/// wedge-heal ceiling: an agent whose control WS was wedged/split missed
/// the server-pushed `rc:agent.update` (it rides that WS) and then sat
/// broken for up to a day (field: winhost-a/winhost-b ran a 4-day-old build
/// through the S6 split because their next check was hours away). The
/// original 24 h choice guarded GitHub's 60-req/IP/h unauthenticated
/// quota (field 2026-04-27: 8 MSI installs across 5 NAT'd boxes hit 403)
/// — but the check has been roomler.ai-proxy-first for a long time
/// (`DEFAULT_PROXY_URL`, server-side 1 h cache), so GitHub only sees
/// fallback traffic. 4 h keeps even a large NAT'd office far under the
/// quota on the fallback path. Operators tune via
/// `update_check_interval_h` / `ROOMLERD_UPDATE_INTERVAL_H`.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(4 * 3600);

/// Minimum download size before we trust an installer artifact. A
/// GitHub redirect to a deleted asset returns a tiny HTML page; this
/// guards against running that as an installer.
pub const MIN_INSTALLER_BYTES: usize = 1_000_000;

/// At-startup update-check cooldown. If we last spawned an installer
/// within this window, skip the immediate `check_once` and proceed
/// straight to the periodic interval. Prevents the install-storm
/// failure mode found on host `operator` (2026-05-02): SCM service
/// supervisor + auto-updater + freshly-downloaded MSI = each newly
/// spawned worker re-detects the same pending update, fires another
/// installer, exits clean (code=0), supervisor respawns, repeat. The
/// 0.1.61 supervisor patch (code=0 -> immediate respawn, no backoff)
/// makes the cycle tighter (~1.5 s per turn). 5 minutes is more than
/// enough headroom for a Win11 MSI to land + the new binary to start
/// up + reach the clean-run threshold.
pub const STARTUP_UPDATE_COOLDOWN: Duration = Duration::from_secs(300);

/// rc.19, #3429: short-cycle interval when the auto-updater defers for
/// live work (a session, SSH, an exec run, a transfer or a recording).
/// Keeps checking every hour so the install fires shortly after the work
/// ends, without waiting the full 4 h [`CHECK_INTERVAL`] between checks.
pub const TRANSFER_DEFER_RECHECK: Duration = Duration::from_secs(3600);

/// rc.19: max number of consecutive defers before the auto-updater
/// fires anyway. Prevents a power-user who uploads every few hours
/// from indefinitely delaying security patches. 7 consecutive
/// defers at 1h cadence = ~7h max delay window (after the 4 h
/// [`CHECK_INTERVAL`] elapsed); 7 at 4 h = ~28 h.
pub const MAX_CONSECUTIVE_DEFERS: u32 = 7;

/// R5b — the network moved within this window ⇒ defer the periodic
/// update. An install restarts the daemon, which forfeits every
/// ESTABLISHED (grandfathered) flow — and on a corp path that
/// blackholes fresh TLS, a restart adjacent to a VPN transition locks
/// the machine out until the next transition (field 2026-08-16: both
/// control WSs RST at capture; only established flows rode through).
pub const NET_TRANSITION_WINDOW: Duration = Duration::from_secs(600);

/// R5b — short-cycle recheck while net-transition-deferred (the
/// transition settles in minutes, unlike an operator's upload session).
/// With the shared MAX_CONSECUTIVE_DEFERS cap the worst added delay is
/// ~14 min before the update forces through.
pub const NET_DEFER_RECHECK: Duration = Duration::from_secs(120);

/// #1755 — how soon a check that failed in passing runs again, by consecutive
/// failure, each wait longer by a random part of itself ([`EarlyLooks`]); past the
/// end of the table, the periodic interval.
/// Field: a machine used a few hours a day checks at boot, before its network
/// is up (a DNS failure one day, an asset download timing out the next). Each
/// failure cost the full interval, and it fell three releases behind while
/// online every day. A VERDICT (up to date, a draft, no installer for this
/// platform, a digest/signature/version refusal, a 4xx such as GitHub's 403 rate
/// limit) keeps the full interval, so a bad release or a spent quota is never
/// hammered. A 5xx was a verdict too until #3509: right after a release GitHub's
/// edge answered one for minutes, and each device that met it waited for hours.
pub const TRANSPORT_RETRY: [Duration; 3] = [
    Duration::from_secs(5 * 60),
    Duration::from_secs(15 * 60),
    Duration::from_secs(60 * 60),
];

/// #3509 — how long the early looks go on, beside [`TRANSPORT_RETRY`]'s count of them:
/// the waits that were ordered and the time the checks took. A look that would end past
/// it is not taken, and the next check comes at the interval.
///
/// ⚠️ Hours in which the computer slept do not count, nor hours in which live work held a
/// look back. #1755's laptop is used a few hours a day: its check fails at boot, before the
/// network is up, and the lid is closed a little later. By the clock on the wall its
/// looks would be over when it is opened again, and the update would wait for the
/// interval as it did before #1755. So a wait counts as it was ordered, and a check for
/// [`CHECK_AT_MOST`] at most.
pub const RETRY_WITHIN: Duration = Duration::from_secs(150 * 60);

/// What one check counts for at most in [`RETRY_WITHIN`]: about as long as its requests can
/// take, each to its own bound. In a check that took longer the computer slept.
const CHECK_AT_MOST: Duration = Duration::from_secs(20 * 60);

/// How much longer than its step an early look's wait can be: by half.
const RETRY_SPREAD: f64 = 0.5;

/// #1755, #3509 — the early looks after checks that failed in passing
/// ([`roomler_fetch::is_passing`]), kept by the loop: at most three
/// ([`TRANSPORT_RETRY`]), within [`RETRY_WITHIN`], and then the interval until a check
/// works again.
///
/// Each wait is longer than its step by a random part, up to half: devices that met one
/// fault in the same minute do not all come back in the same minute. Random, and not drawn
/// from something of the device: that would put the same device last each time, and copies
/// of one machine would share it. Never shorter than the step, so no device asks more often
/// than before.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EarlyLooks {
    /// How many checks in a row failed in passing.
    failures: u32,
    /// What is used of [`RETRY_WITHIN`].
    spent: Duration,
    /// When the check that runs now began.
    began: Option<tokio::time::Instant>,
    /// #3509 — the release the looks are for, where they follow an operator's push that
    /// named a newer one: they are for that release, and not for the newest.
    pin: Option<String>,
}

impl EarlyLooks {
    /// A check begins: from here its time counts.
    fn check_begins(&mut self) {
        self.began = Some(tokio::time::Instant::now());
    }

    /// One more check failed in passing, after `took`: how long until the early look, or
    /// `None` where there is none and the interval stands. `spread` is drawn from 0 to 1.
    /// Pure — tested directly.
    fn one_more(&mut self, took: Duration, spread: f64, interval: Duration) -> Option<Duration> {
        self.failures = self.failures.saturating_add(1);
        self.spent += took.min(CHECK_AT_MOST);
        let wait = TRANSPORT_RETRY
            .get(self.failures as usize - 1)
            .map(|step| step.mul_f64(1.0 + spread * RETRY_SPREAD).min(interval))
            .filter(|wait| self.spent + *wait <= RETRY_WITHIN);
        match wait {
            Some(wait) => self.spent += wait,
            None => self.pin = None,
        }
        wait
    }
}

/// The wait after `consecutive` updates in a row were put off (1-based), never
/// longer than the periodic `interval`. Pure — tested directly.
pub fn transport_retry_after(consecutive: u32, interval: Duration) -> Duration {
    let step = TRANSPORT_RETRY
        .get(consecutive.saturating_sub(1) as usize)
        .copied()
        .unwrap_or(interval);
    step.min(interval)
}

/// How many updates in a row were put off ([`CheckOutcome::PutOff`]), and since
/// when. Kept by the loop: a restart of the daemon starts again.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct PutOffs {
    in_a_row: u32,
    since_ms: Option<u64>,
}

impl PutOffs {
    /// The third in a row is told to the person, and so is one a day after the
    /// first.
    const TOLD_AFTER: u32 = 3;
    const TOLD_AFTER_MS: u64 = 24 * 60 * 60 * 1000;

    /// One more, at `now_ms`: how long until the next look, on the steps of a check that
    /// failed in passing ([`transport_retry_after`]), and whether the person is told.
    fn one_more(&mut self, now_ms: u64, interval: Duration) -> (Duration, bool) {
        self.in_a_row = self.in_a_row.saturating_add(1);
        let since = *self.since_ms.get_or_insert(now_ms);
        let told = self.in_a_row >= Self::TOLD_AFTER
            || now_ms.saturating_sub(since) >= Self::TOLD_AFTER_MS;
        (transport_retry_after(self.in_a_row, interval), told)
    }

    /// `outcome` is a check's: one that found nothing to install ends the row. A
    /// check that could not say, and an installer that did not start, leave it.
    fn checked(&mut self, outcome: &CheckOutcome) {
        if matches!(
            outcome,
            CheckOutcome::UpToDate { .. }
                | CheckOutcome::HeldBack { .. }
                | CheckOutcome::WaitsForRestart { .. }
        ) {
            *self = Self::default();
        }
    }
}

/// What a person is told of an update that is put off again and again.
fn put_off_words(latest: &str) -> String {
    format!(
        "An update to {} is waiting: another program has one of Roomler's files open. Roomler \
         tries again by itself. If this stays, restart the computer.",
        bare_version(latest)
    )
}

/// The update to `latest` was put off: how long until the next look. The person is
/// told where it is time to.
fn look_again_after_a_put_off(
    put_offs: &mut PutOffs,
    latest: &str,
    interval: Duration,
) -> Duration {
    let (after, told) = put_offs.one_more(PUSH_CLOCK.now_ms(), interval);
    tracing::info!(
        latest,
        in_a_row = put_offs.in_a_row,
        next_look_secs = after.as_secs(),
        "auto-updater: the update is put off, and looked at again"
    );
    if told && !cfg!(test) {
        let _ = crate::notify::raise_attention_machine_aware(&put_off_words(latest));
    }
    after
}

/// #3509 — how long a check waits before its second request: 2 to 6 s, at random. A
/// push reaches the whole fleet at once, and a release host in trouble is not to be asked
/// again by all of it in one second.
fn before_the_second_request() -> Duration {
    Duration::from_millis(rand::random_range(2_000..=6_000))
}

/// #3509 — GET `url`, a file of a release, and hand back its answer, a success, with the
/// body unread. `what` names the file in the error.
///
/// Where the host ANSWERS with an error that passes, a 5xx, it is asked once more, under
/// an address that no request had before ([`roomler_fetch::another_address`]): right after
/// a release GitHub's edge kept a 504 for minutes under a file's exact address, and
/// answered the same address with any query. The early looks cannot help a push or the root
/// helpers there, which have none.
///
/// Where no answer came there is no second request here, nor where a body broke off: that
/// would be the whole download again. Those are for [`EarlyLooks`].
///
/// The redirects are followed and the bytes are checked as for the first address.
async fn get_release_file(
    client: &reqwest::Client,
    url: &str,
    what: &'static str,
) -> Result<reqwest::Response> {
    let e = match get_release_file_once(client, url, what).await {
        Err(e) if roomler_fetch::status_of(&e).is_some_and(roomler_fetch::passes) => e,
        answered => return answered,
    };
    let after = before_the_second_request();
    tracing::info!(
        error = %format!("{e:#}"),
        after_ms = after.as_millis() as u64,
        "auto-updater: the release host failed; asking it once more, at another address"
    );
    tokio::time::sleep(after).await;
    get_release_file_once(client, &roomler_fetch::another_address(url), what).await
}

/// One request of [`get_release_file`].
async fn get_release_file_once(
    client: &reqwest::Client,
    url: &str,
    what: &'static str,
) -> Result<reqwest::Response> {
    let resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("GET {what}"))?;
    if !resp.status().is_success() {
        return Err(roomler_fetch::Answered::new(
            format!("{what} download returned"),
            resp.status(),
        )
        .into());
    }
    Ok(resp)
}

/// A failed fetch/download as its outcome: [`CheckOutcome::Unreachable`] where
/// asking again can get past it (#1755, and a 5xx since #3509:
/// [`roomler_fetch::is_passing`], by the error's type and never by its text), else
/// [`CheckOutcome::Skipped`].
fn failed(what: &str, e: anyhow::Error) -> CheckOutcome {
    let reason = format!("{what}: {e:#}");
    if roomler_fetch::is_passing(&e) {
        CheckOutcome::Unreachable(reason)
    } else {
        CheckOutcome::Skipped(reason)
    }
}

/// #1755 — the periodic loop's bookkeeping after a check: one that failed in passing
/// has an early look, while there is one left ([`EarlyLooks`]); any other outcome ends
/// the row and leaves the normal cadence.
pub fn recheck_after(
    outcome: &CheckOutcome,
    early: &mut EarlyLooks,
    interval: Duration,
) -> Option<Duration> {
    if !matches!(outcome, CheckOutcome::Unreachable(_)) {
        *early = EarlyLooks::default();
        return None;
    }
    let took = early.began.take().map_or(Duration::ZERO, |b| b.elapsed());
    let after = early.one_more(took, rand::random(), interval);
    if after.is_none() {
        tracing::info!(
            in_a_row = early.failures,
            next_check_secs = interval.as_secs(),
            "auto-updater: no early look any more — the next check comes at its interval"
        );
    }
    after
}

/// rc.19: gating decision for the periodic loop given the count of live
/// work a restart would cut (#3429: `busy::Busy::cuttable_count`) and the
/// consecutive-defer counter. Pure helper so the gating logic is
/// unit-testable without spinning the full loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferDecision {
    /// Run the update check this cycle.
    Proceed,
    /// Skip this cycle; re-check in `TRANSFER_DEFER_RECHECK`.
    DeferOnce,
    /// Force the update through (consecutive defer limit reached).
    /// Logs warn at the call site.
    ForceAfterDefers,
}

/// Decide whether to gate the update check this cycle: `Proceed` when
/// nothing gates (no live work, no wedge), else a defer, until the
/// consecutive-defer limit forces it through over live work. FR-156 P2b: the
/// cap never forces over a wedge (`Busy::unforceable`: a move of the control
/// path in the last 10 min, an install in flight), which is waited out, up to
/// D6's backstop ([`periodic_gate_with`]). Pure / no I/O — tested directly.
pub fn decide_defer(active: usize, wedge: bool, consecutive_defers: u32) -> DeferDecision {
    if active == 0 && !wedge {
        DeferDecision::Proceed
    } else if consecutive_defers >= MAX_CONSECUTIVE_DEFERS && !wedge {
        DeferDecision::ForceAfterDefers
    } else {
        DeferDecision::DeferOnce
    }
}

/// [`decide_defer`] as it was before FR-156 P2b: the cap forces over a move
/// too. The rule of `ROOMLERD_UPDATE_DEADLINE=0` (K2b), and of the Mac's
/// helper until P2c ([`GateRules::AS_BEFORE`]). Pure.
pub fn decide_defer_as_before(
    active: usize,
    net_transition: bool,
    consecutive_defers: u32,
) -> DeferDecision {
    if active == 0 && !net_transition {
        DeferDecision::Proceed
    } else if consecutive_defers >= MAX_CONSECUTIVE_DEFERS {
        DeferDecision::ForceAfterDefers
    } else {
        DeferDecision::DeferOnce
    }
}

/// Work an installer would cut short: file transfers in flight, plus an
/// active screen recording (FR-85). An update restarts the daemon, and its
/// recorder child finishes the file then; from a Windows release before #5122
/// the installer's Restart Manager can kill it first, and the partial is
/// finalized `interrupted` later. Neither is the recording the person was
/// making. Same defer budget as a transfer: ≤ MAX_CONSECUTIVE_DEFERS.
pub(crate) fn active_work() -> usize {
    let transfers = crate::files::active_transfer_count();
    #[cfg(feature = "recording")]
    let recording = usize::from(crate::recording::manager::is_recording());
    #[cfg(not(feature = "recording"))]
    let recording = 0;
    transfers + recording
}

/// R5b — did the network move inside [`NET_TRANSITION_WINDOW`]? FR-156 D6: the
/// move [`gate_moved`] waits out. Feature-shaped: no-overlay builds have no
/// netstate and never defer on this input.
pub(crate) fn net_transition_recent() -> bool {
    #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
    {
        gate_moved(control_path_move_only(), netstate_moves())
    }
    #[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
    {
        gate_moved(control_path_move_only(), NetMoves::default())
    }
}

/// Marker file the agent touches *before* spawning the installer.
/// Path lives next to `last-install.json` so all update-related
/// state is in one directory and gets cleaned up by the same log-
/// retention policy. Returns `None` only when the platform doesn't
/// expose a data dir (very-stripped-down environments + tests
/// without `init()`).
pub fn update_attempt_marker_path() -> Option<PathBuf> {
    crate::logging::log_dir().map(|d| d.join("update-attempt"))
}

/// Touch the update-attempt marker. Call right before
/// `spawn_installer_inner` so the cooldown starts ticking from the
/// moment the installer process is launched. Best-effort: any I/O
/// failure is logged but does not block the update path (we'd
/// rather have a working install with a noisy crash counter than
/// no install at all). The per-user MSI's `service stop --for-upgrade`
/// (#3292) calls it too: an upgrade by hand has no installer spawn of ours,
/// and that caller reads the answer: whether the marker is on disk.
pub fn record_update_attempt() -> bool {
    let stamp = format!("{}\n", chrono::Utc::now().to_rfc3339());
    update_attempt_marker_path().is_some_and(|p| write_attempt_marker(&p, &stamp))
}

/// Write `stamp` into one of the updater's markers: whether it is on disk. Its
/// by-path branch has the row in FR-145's gate (`machine_folder_gate::BY_PATH`)
/// that names this function.
pub(crate) fn write_attempt_marker(p: &std::path::Path, stamp: &str) -> bool {
    // FR-145 P2 — in a process that holds its `service-logs`, by handle.
    #[cfg(windows)]
    if let Some((held, name)) = crate::logging::held_logs::held_file(p) {
        return match held.write_file(name, stamp.as_bytes()) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(error = %e, path = %p.display(), "could not write an updater's marker");
                false
            }
        };
    }
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::write(p, stamp) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(error = %e, path = %p.display(), "could not write an updater's marker");
            false
        }
    }
}

/// Whether an update was attempted within the last `cooldown` seconds.
/// Read by `run_periodic` on its first iteration to suppress the
/// at-startup check when an install is already in flight.
fn recent_update_attempt(cooldown: Duration) -> bool {
    update_attempt_marker_path().is_some_and(|p| recent_update_attempt_at(&p, cooldown))
}

/// Inner pure-fn variant of `recent_update_attempt`. Takes the marker
/// path as an explicit argument so unit tests can drive it against a
/// `tempfile::TempDir` without depending on `logging::init()`.
fn recent_update_attempt_at(marker_path: &std::path::Path, cooldown: Duration) -> bool {
    let Ok(meta) = std::fs::metadata(marker_path) else {
        return false;
    };
    let Ok(mtime) = meta.modified() else {
        return false;
    };
    let elapsed = std::time::SystemTime::now()
        .duration_since(mtime)
        .unwrap_or_default();
    elapsed < cooldown
}

// ── FR-96 (#2055): the root update helper's run-spacing gate ─────────
// The Linux helper is woken by a world-writable wake path, so a local user can
// fire it as fast as they like. launchd throttles the macOS helper with
// `ThrottleInterval=60`; systemd's path unit has no equivalent that spaces
// rather than FAILS (its start/trigger limits are cliffs — see the unit file).
// So the helper spaces its OWN runs: a stamp in root's log dir, and a sleep for
// the remainder of the gap at the start of each run.

/// The least time between two update-helper runs — launchd's `ThrottleInterval`
/// (`com.roomler.update.plist`), made explicit for systemd. Locked to the plist
/// by `update_helper_min_gap_matches_launchd_throttle_interval`. FR-151: a
/// Mac's waiting helper spaces the wakes it reads by the same gap
/// (`helper_gate::next_step`), so a wake costs at most one cycle a minute
/// whether launchd or the helper itself reads it.
pub(crate) const UPDATE_HELPER_MIN_GAP: Duration = Duration::from_secs(60);

/// The helper's run-spacing stamp, beside `update-attempt` in the root-owned
/// log dir. Only root can write it, so no local user can shorten the gap.
#[cfg(target_os = "linux")]
fn update_helper_gate_marker_path() -> Option<PathBuf> {
    crate::logging::log_dir().map(|d| d.join("update-helper-run"))
}

/// How long this run must wait so runs are ≥ `min_gap` apart: the remainder of
/// the gap since `last`, or zero once it has passed.
///
/// ⚠️ No last run (`None`) or one in the FUTURE (a clock stepped back) means
/// the FULL gap — a missing or nonsensical stamp can only SLOW the helper,
/// never let it spin.
#[cfg(target_os = "linux")]
fn helper_gate_wait(
    last: Option<std::time::SystemTime>,
    now: std::time::SystemTime,
    min_gap: Duration,
) -> Duration {
    match last {
        Some(last) => match now.duration_since(last) {
            Ok(elapsed) => min_gap.saturating_sub(elapsed),
            Err(_) => min_gap, // `last` is in the future
        },
        None => min_gap,
    }
}

/// [`helper_gate_wait`] reading the stamp's mtime. ANY error reading it (absent,
/// unreadable, a non-directory in the path) yields the full gap — fail-safe.
#[cfg(target_os = "linux")]
fn helper_gate_wait_at(
    stamp: &std::path::Path,
    now: std::time::SystemTime,
    min_gap: Duration,
) -> Duration {
    let last = std::fs::metadata(stamp).and_then(|m| m.modified()).ok();
    helper_gate_wait(last, now, min_gap)
}

/// Record that the helper ran now, for the next run's [`helper_gate_wait`].
/// Best-effort like [`record_update_attempt`]; the caller logs a failure and
/// then the next run simply waits the full gap, which is safe.
#[cfg(target_os = "linux")]
fn stamp_helper_gate(stamp: &std::path::Path) -> std::io::Result<()> {
    if let Some(parent) = stamp.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(stamp, format!("{}\n", chrono::Utc::now().to_rfc3339()))
}

/// What consuming the wake file did (FR-96), for the log line and the tests.
#[cfg(unix)]
#[derive(Debug)]
enum WakeConsumed {
    /// Nothing was there.
    Nothing,
    /// A plain file — or a symlink, unlinked NOT followed — was removed.
    Removed,
    /// Something `unlink` refused (a planted directory) was moved aside into a
    /// fresh root-owned dir and removed there. `cleanup` is any error removing
    /// that dir afterwards; the move itself succeeded.
    MovedAside { cleanup: Option<std::io::Error> },
    /// The entry could be neither unlinked nor moved aside — e.g. a mount point
    /// (`EBUSY`) a local user planted with `fusermount3`. Logged; the helper
    /// continues. The wake path stays, so the service re-fires each gap, but
    /// the unit-level `StartLimitIntervalSec=0` + `Restart=` keep the PATH unit
    /// from failing.
    Stuck(std::io::Error),
}

/// Consume the wake file so `roomler-update.path`'s `PathExists=` turns false
/// and the unit returns to waiting.
///
/// `remove_file` never follows a symlink, so a planted link is unlinked, not
/// dereferenced. Anything `unlink` refuses — a planted DIRECTORY — is `rename`d
/// into a FRESH root-owned dir beside it (mkdtemp, so a local user cannot
/// pre-plant its name: a guessable `<wake>.<pid>` sibling could be planted
/// non-empty to make the rename fail) and removed there.
///
/// ⚠️ Why move-aside rather than leave it: `PathExists=` is level-triggered, so
/// an entry left at the path re-triggers the service the instant it ends — and
/// a helper that exits fast enough would hit the path unit's own trigger limit
/// and fail it. A local user must not be able to do that by planting one
/// directory.
#[cfg(unix)]
fn consume_wake(wake: &std::path::Path) -> WakeConsumed {
    match std::fs::remove_file(wake) {
        Ok(()) => return WakeConsumed::Removed,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return WakeConsumed::Nothing,
        Err(_) => {} // not an unlinkable file (a planted dir) — move it aside
    }
    let parent = wake
        .parent()
        .unwrap_or_else(|| std::path::Path::new("/var/tmp"));
    let aside = match tempfile::Builder::new()
        .prefix(".roomler-update-check.aside.")
        .tempdir_in(parent)
    {
        Ok(d) => d,
        Err(e) => return WakeConsumed::Stuck(e),
    };
    match std::fs::rename(wake, aside.path().join("planted")) {
        Ok(()) => {
            let dir = aside.keep(); // ours to remove now; don't double-remove on Drop
            WakeConsumed::MovedAside {
                cleanup: std::fs::remove_dir_all(&dir).err(),
            }
        }
        // A mount point (EBUSY) or a race: `aside` drops and cleans itself (it
        // is empty); the entry stays, bounded by the unit-level guards above.
        Err(e) => WakeConsumed::Stuck(e),
    }
}

/// #1683 — how long after an installer was spawned a service stop is read as
/// **the installer's own stop**, not an operator's or the OS's.
///
/// On Windows the MSI always stops the `Roomler` service (a `StopServices`
/// standard action / the `RegisterService` CA's `delete_service`), and by then
/// the worker that spawned `msiexec` has already exited 0 and the SCM host has
/// respawned a fresh one. That fresh worker receives the stop as an
/// `os_initiated_stop` — the same arm a `sc stop` takes — so without this gate an
/// EPHEMERAL device would self-unenroll on every auto-update and the new version
/// would come up holding a dead token, exactly what FR-51 rules out ("the
/// internal arm is the updater restarting us; de-enrolling there would delete
/// the device on every update"). Linux never had this: `dpkg -i` does not
/// restart `roomlerd` at all.
///
/// 10 minutes because the MSI's stop can lag the spawn by minutes under EDR /
/// a slow host. The cost of a long window is small and fails safe: an operator
/// stop *inside* it leaves the ephemeral row to the server-side reaper — which
/// is today's behaviour on every Windows service host.
pub const UPDATE_STOP_WINDOW: Duration = Duration::from_secs(600);

/// #1683 — is an update in flight right now? True when this daemon (or the
/// worker this one replaced under the SCM host) spawned an installer within
/// [`UPDATE_STOP_WINDOW`]: `spawn_installer_with_watch` touches the
/// `update-attempt` marker right before it launches the installer, and the
/// rollback path goes through the same function. Platform-neutral.
pub fn update_in_flight() -> bool {
    recent_update_attempt(UPDATE_STOP_WINDOW)
}

/// #1683 — may an ephemeral device remove itself on this exit? Pure so the
/// whole policy is one table test. True ONLY for an ephemeral device, on an
/// OS/service-manager-initiated stop, with NO update in flight: the internal
/// arm (the updater restarting us) never unenrolls, and neither does the stop
/// the installer itself issues while it replaces the binary.
pub fn should_self_unenroll(
    ephemeral: bool,
    os_initiated_stop: bool,
    update_in_flight: bool,
) -> bool {
    ephemeral && os_initiated_stop && !update_in_flight
}

/// A parsed release from the GitHub API. Only the fields we need.
#[derive(Debug, Deserialize)]
pub struct GithubRelease {
    pub tag_name: String,
    pub assets: Vec<GithubAsset>,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    #[allow(dead_code)]
    pub prerelease: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GithubAsset {
    pub name: String,
    pub browser_download_url: String,
    /// Kept in the wire deserialisation so future logic (e.g.
    /// comparing against a content-length header) can consult it.
    /// Not currently read by the in-loop path.
    #[serde(default)]
    #[allow(dead_code)]
    pub size: u64,
    /// GitHub Releases API exposes a `digest` field per asset of
    /// the form `"sha256:<hex>"` (added late 2024). When present,
    /// [`download_asset`] verifies the bytes' SHA256 against this
    /// hash and rejects mismatches. Absent on pre-2024 releases or
    /// when the proxy isn't forwarding it (older API server) — in
    /// that case we fall through to the [`MIN_INSTALLER_BYTES`]
    /// size floor as the only integrity gate.
    #[serde(default)]
    pub digest: Option<String>,
}

/// The outcome of a single check cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// Running the latest (or newer) version; nothing to do.
    UpToDate { current: String, latest: String },
    /// #5125 — a newer release exists, and it is the one this device leaves alone
    /// (`held_release`). Neither up to date nor a failure.
    HeldBack {
        current: String,
        latest: String,
        why: String,
    },
    /// #5132 — the release is `installed` here, and only `roomlerd.exe` is still the
    /// old one: another program had it open. A restart of Windows puts the new file in,
    /// or that program's end does; another install now would not. Not a held-back
    /// release ([`Self::HeldBack`]): that one is not installed.
    WaitsForRestart {
        current: String,
        installed: String,
        why: String,
    },
    /// Newer release found; installer downloaded to `installer_path`.
    /// Caller is responsible for spawning it and exiting.
    UpdateReady {
        current: String,
        latest: String,
        installer_path: PathBuf,
    },
    /// `latest` is to be installed, and another program has a file open that it
    /// replaces, or what installs it (Windows). Nothing of it was downloaded or
    /// begun, and the loop looks again soon ([`PutOffs`]). For a person's own check
    /// also: an install of ours is at work, and `latest` is its release
    /// ([`check_for_a_person`]).
    PutOff {
        current: String,
        latest: String,
        why: String,
    },
    /// Check ended without an install for a reason that will not change by
    /// asking again soon (GitHub 403, no matching asset for this platform, a
    /// digest/signature/version refusal). Logged but non-fatal.
    Skipped(String),
    /// #1755 — the check could not reach the release server or finish the
    /// download (DNS, connect, timeout), or the server answered a 5xx (#3509).
    /// Transient: the periodic loop looks again on [`EarlyLooks`] instead of the full
    /// interval.
    Unreachable(String),
}

/// Parse a git tag like `agent-v0.1.36`, `v0.1.36`, or
/// `agent-v0.3.0-rc.4` into a 4-tuple `(major, minor, patch, pre)`
/// for ordering. The `pre` field is `u64::MAX` for a non-pre-release
/// (final) version and the rc number for `-rc.N` / `-rcN` /
/// `-rc-N` pre-releases. This makes the natural tuple ordering match
/// semver: `0.3.0-rc.1 < 0.3.0-rc.4 < 0.3.0-rc.99 < 0.3.0`.
///
/// Unparseable tags compare as None and are treated as "not newer"
/// so a malformed server-side tag can't force a downgrade.
///
/// Field bug 2026-05-06: pre-0.3.0 implementation only returned a
/// 3-tuple; rc.3 vs rc.4 both parsed to `(0, 3, 0)` and
/// `is_newer(rc.4, rc.3)` returned false. The auto-updater logged
/// "up to date current=rc.3 latest=rc.4" indefinitely.
pub fn parse_version(tag: &str) -> Option<(u64, u64, u64, u64)> {
    let stripped = tag.trim_start_matches("agent-");
    let stripped = stripped.trim_start_matches('v');

    // Split on the FIRST '-' so the core (major.minor.patch) and the
    // pre-release suffix (rc.N / build.42 / etc.) are isolated.
    let (core, pre) = match stripped.find('-') {
        Some(i) => (&stripped[..i], Some(&stripped[i + 1..])),
        None => (stripped, None),
    };

    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() < 3 {
        return None;
    }
    let major = parts[0].parse::<u64>().ok()?;
    let minor = parts[1].parse::<u64>().ok()?;
    // After the '-' split, the patch is bare digits. If anything
    // non-digit-trailing snuck through (e.g. a build-metadata "+42"
    // that the find('-') missed), strip it for tolerance.
    let patch_str = parts[2].split(|c: char| !c.is_ascii_digit()).next()?;
    let patch = patch_str.parse::<u64>().ok()?;

    // Pre-release rank. Final (no pre-release) is highest so it
    // outranks every rc.N. Unknown pre-release labels also rank
    // u64::MAX so a forward-compat tag like `1.0.0-beta.5` doesn't
    // accidentally rank below an rc.
    let pre_rank = match pre {
        None => u64::MAX,
        Some(p) => parse_rc_rank(p).unwrap_or(u64::MAX),
    };

    Some((major, minor, patch, pre_rank))
}

/// Parse the pre-release suffix portion (after the leading `-`) for
/// `rc.N` / `rcN` / `rc-N` shapes. Returns `None` for non-rc
/// pre-releases — caller treats those as final-equivalent.
fn parse_rc_rank(pre: &str) -> Option<u64> {
    let after_rc = pre
        .strip_prefix("rc.")
        .or_else(|| pre.strip_prefix("rc-"))
        .or_else(|| pre.strip_prefix("rc"))?;
    after_rc.parse::<u64>().ok()
}

/// Return true if `latest` strictly outranks `current`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// Which Windows MSI flavour the running agent was installed with.
/// Used by [`pick_asset_for_platform`] to download the matching MSI
/// for in-place upgrade — installing the wrong flavour silently fails
/// the launch-condition check shipped in 0.2.5 and the auto-update
/// loop never makes forward progress (field repro: the field-test host
/// 2026-05-02, perUser agent on 0.2.0 picked the perMachine 0.2.5 MSI
/// alphabetically; UAC-elevated install rejected by the cross-flavour
/// guard; agent restarted at 0.2.0 forever).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsInstallFlavour {
    PerUser,
    PerMachine,
}

/// Discover this agent's install flavour from the running exe path: under
/// `\Program Files` (with or without ` (x86)`) it is perMachine, anywhere else
/// (`%LOCALAPPDATA%\Programs\` too) perUser. The path can say it because neither
/// MSI takes a folder (#3331, `neither_msi_takes_a_folder`; up to 0.4.261 both
/// did). perUser on lookup failure: that matches the historical install mode
/// shipped before 0.2.1, and is the safe-side guess because the perUser MSI
/// installs without UAC and works against any account.
#[cfg(target_os = "windows")]
pub fn current_install_flavour() -> WindowsInstallFlavour {
    let Ok(exe) = std::env::current_exe() else {
        return WindowsInstallFlavour::PerUser;
    };
    classify_install_flavour_from_path(&exe)
}

/// Pure-fn variant of [`current_install_flavour`] so unit tests can
/// drive it without a real filesystem. Lowercases for case-insensitive
/// match against the Windows convention `C:\Program Files\…`.
#[cfg(target_os = "windows")]
pub fn classify_install_flavour_from_path(p: &std::path::Path) -> WindowsInstallFlavour {
    let lower = p.to_string_lossy().to_lowercase();
    // Match both `\program files\` and `\program files (x86)\`. Use
    // path-separator-bracketed substring so a project literally named
    // "ProgramFiles" elsewhere on disk doesn't trip the check.
    if lower.contains("\\program files (x86)\\") || lower.contains("\\program files\\") {
        WindowsInstallFlavour::PerMachine
    } else {
        WindowsInstallFlavour::PerUser
    }
}

/// The MSI install folder name since P4b — both wxs files set
/// `RoomlerFolder Name='Roomler'`. `pub` (not `pub(crate)`): the
/// roomler-setup wizard's daemon orchestrator derives the CLI's
/// post-install path from it (same visibility-lift precedent as the
/// rc.27 wizard helpers).
#[cfg(target_os = "windows")]
pub const INSTALL_FOLDER_NAME: &str = "Roomler";

/// The pre-P4b install folder name both MSI flavours used through
/// rc.194. The `cleanup-legacy-install` vacated-dir sweep targets
/// this after a rename-hop upgrade.
#[cfg(target_os = "windows")]
// RETIRED-NAME-ANCHOR: the cleanup sweep needs the OLD folder name to find the
// vacated directory after a rename-hop upgrade. See docs/fr/FR-21.
pub(crate) const LEGACY_INSTALL_FOLDER_NAME: &str = "roomler-agent";

/// Resolve a flavour's MSI install directory for a given folder name:
/// perUser → `<LocalAppData>\Programs\<name>`, the running account's own
/// known folder ([`crate::appdirs::local_app_data`]), perMachine →
/// `C:\Program Files\<name>` as the system names it
/// ([`crate::appdirs::machine_program_files`]): the same roots the two wxs
/// files install under. Callers pass [`INSTALL_FOLDER_NAME`] to find the
/// current install (post-install watcher fallback) or
/// [`LEGACY_INSTALL_FOLDER_NAME`] to find the directory a rename-hop upgrade
/// vacated (`install_cleanup` sweep). `None` only for perUser, when the shell
/// names no `LocalAppData` folder for the account.
#[cfg(target_os = "windows")]
pub fn install_dir_with_name(
    flavour: WindowsInstallFlavour,
    folder_name: &str,
) -> Option<std::path::PathBuf> {
    match flavour {
        WindowsInstallFlavour::PerUser => {
            crate::appdirs::local_app_data().map(|root| root.join("Programs").join(folder_name))
        }
        WindowsInstallFlavour::PerMachine => {
            Some(crate::appdirs::machine_program_files().join(folder_name))
        }
    }
}

/// Pick the asset that matches this build's platform. Returns an
/// explicit `None` when there's no match so the caller can log + skip
/// rather than downloading something wrong.
///
/// On Windows the GitHub Release ships two MSI flavours per tag
/// (perUser + perMachine); pick the one matching the running install
/// so the in-place upgrade actually lands. See
/// [`WindowsInstallFlavour`] for the why.
pub fn pick_asset_for_platform(assets: &[GithubAsset]) -> Option<&GithubAsset> {
    #[cfg(target_os = "windows")]
    {
        pick_asset_for_windows(assets, current_install_flavour())
    }
    #[cfg(not(target_os = "windows"))]
    {
        pick_asset_for_unix(assets)
    }
}

// RETIRED-NAME-ANCHOR(2): PUBLISHED asset names. Already-released files cannot be
// renamed and the picker matches them, so they stay verbatim. docs/fr/FR-21
/// Pure Windows asset picker. Filters by the `-perMachine-` infix in
/// the asset filename (cargo-wix names them
/// `roomler-agent-<v>-perMachine-x86_64-…msi`; the perUser MSI uses
/// `roomler-agent-<v>-x86_64-…msi` with no infix). Falls back to "any
/// MSI" only if the matching flavour is missing — better to attempt a
/// cross-flavour install (which will silently no-op) than to skip the
/// update entirely on a release that, for whatever reason, only shipped
/// one flavour.
#[cfg(any(target_os = "windows", test))]
pub fn pick_asset_for_windows(
    assets: &[GithubAsset],
    flavour: WindowsInstallFlavour,
) -> Option<&GithubAsset> {
    let want_per_machine = matches!(flavour, WindowsInstallFlavour::PerMachine);
    // First pass: prefer the matching flavour.
    for a in assets {
        let lower = a.name.to_lowercase();
        if !lower.ends_with(".msi") {
            continue;
        }
        let is_per_machine = lower.contains("-permachine-");
        if is_per_machine == want_per_machine {
            return Some(a);
        }
    }
    // Fallback: any MSI. Logged at warn so the field can see when the
    // release is missing the matching flavour.
    for a in assets {
        if a.name.to_lowercase().ends_with(".msi") {
            tracing::warn!(
                asset = %a.name,
                flavour = ?flavour,
                "no MSI matching install flavour; falling back to any MSI"
            );
            return Some(a);
        }
    }
    None
}

/// Pure non-Windows asset picker. .deb on Linux, .pkg on macOS. Kept
/// separate from the Windows path so the flavour-discovery branch
/// doesn't compile on platforms that don't need it. `allow(dead_code)`
/// because Windows test builds compile this for symmetry but don't
/// call it (`pick_asset_for_platform` short-circuits to the Windows
/// path on Windows).
#[cfg(any(not(target_os = "windows"), test))]
#[cfg_attr(target_os = "windows", allow(dead_code))]
pub fn pick_asset_for_unix(assets: &[GithubAsset]) -> Option<&GithubAsset> {
    let mac = cfg!(target_os = "macos");
    let linux = cfg!(target_os = "linux");
    // The .deb match MUST be arch-qualified. It used to accept any `.deb`,
    // which was harmless only while exactly one Linux .deb existed per
    // release; the moment a second architecture ships, an x86_64 agent
    // would happily download an arm64 package (asset order is GitHub's,
    // not ours) and dpkg it. Match the arch token the release filenames
    // already carry (`…-x86_64-unknown-linux-gnu.deb`), keeping the
    // legacy `_amd64.deb` cargo-deb spelling for old releases.
    let arch_tokens = linux_arch_tokens();
    if mac {
        return assets
            .iter()
            .find(|a| a.name.to_lowercase().ends_with(".pkg"));
    }
    if !linux {
        return None;
    }
    pick_linux_asset(assets, arch_tokens, host_has_debian_tooling())
}

/// The arch tokens a Linux release asset's name carries for THIS build's
/// architecture (`…-x86_64-unknown-linux-gnu.deb`, plus cargo-deb's legacy
/// `_amd64.deb`). Empty for an architecture no release ships. One list for the
/// daemon's picker and FR-117's companion picker, so the two cannot drift.
#[cfg(any(not(target_os = "windows"), test))]
#[cfg_attr(target_os = "windows", allow(dead_code))]
pub(crate) fn linux_arch_tokens() -> &'static [&'static str] {
    if cfg!(target_arch = "x86_64") {
        &["x86_64", "amd64"]
    } else if cfg!(target_arch = "aarch64") {
        &["aarch64", "arm64"]
    } else {
        &[]
    }
}

/// Is there anything on this host that can install a `.deb`?
///
/// Probes for the TOOL rather than reading `/etc/os-release`, because the
/// question that decides the download is "can the install actually run",
/// and a distro ID is only a proxy for it (a Debian derivative with dpkg
/// removed, or a Fedora box with dpkg added, both answer correctly here).
#[cfg(any(not(target_os = "windows"), test))]
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn host_has_debian_tooling() -> bool {
    ["dpkg", "apt-get"].iter().any(|bin| {
        std::env::var_os("PATH")
            .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(bin).is_file()))
            .unwrap_or(false)
    })
}

// RETIRED-NAME-ANCHOR: published asset names, as above. docs/fr/FR-21
/// Is this release asset the DAEMON's own package, as opposed to something
/// else in the same release that happens to be a `.deb` for the same arch?
///
/// FR-27 made this necessary: the Linux desktop companion now ships as its own
/// `roomler-desktop-…-x86_64-unknown-linux-gnu.deb`, so a release carries two
/// arch-matching `.deb`s and asset order is GitHub's, not ours. Without this
/// the daemon could download the COMPANION, `dpkg -i` it — which succeeds —
/// and never update itself: a silent, permanent freeze that looks like a
/// working update. Exactly the shape the arch guard in [`pick_linux_asset`]
/// was added for, one axis over.
///
/// Positive match, not a denylist of names we happen to know today. The
/// daemon's published asset names are a deliberately immutable surface
/// (`roomler-agent-…`, plus cargo-deb's `roomlerd_…` spelling on old
/// releases), so naming them is safe and a new sibling asset cannot creep
/// through by being unlisted. Locked by
/// `pick_linux_asset_never_takes_the_desktop_companion`.
///
/// Gated like its only caller: a Windows build has no Linux picker to call it.
#[cfg(any(not(target_os = "windows"), test))]
#[cfg_attr(target_os = "windows", allow(dead_code))]
// RETIRED-NAME-ANCHOR(2): the legacy arm. Since FR-46 (#1051) new releases publish
// `roomlerd-…`, so this prefix names only ALREADY-PUBLISHED assets — but it is a LIVE
// fallback, not decoration: a host updating from a release cut before the rename still
// finds its own `.deb` through it. Deletable once no such release is a candidate.
// Locked by `pick_linux_asset_takes_the_renamed_daemon_deb`. docs/fr/FR-46
fn is_daemon_asset(lower_name: &str) -> bool {
    lower_name.starts_with("roomler-agent") || lower_name.starts_with("roomlerd")
}

/// Choose the Linux asset: the right ARCH always, and the format this host
/// can actually install.
///
/// A `.deb` is preferred where dpkg/apt exist so the distro's package
/// manager stays the source of truth; everywhere else the self-contained
/// tarball is the only installable form. Falling back to the tarball when
/// a Debian host's `.deb` is missing keeps an absent artifact from becoming
/// a dead end. See `docs/linux-self-update.md`.
#[cfg(any(not(target_os = "windows"), test))]
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn pick_linux_asset<'a>(
    assets: &'a [GithubAsset],
    arch_tokens: &[&str],
    debian_tooling: bool,
) -> Option<&'a GithubAsset> {
    let for_arch = |suffix: &str| {
        assets.iter().find(|a| {
            let lower = a.name.to_lowercase();
            lower.ends_with(suffix)
                && arch_tokens.iter().any(|t| lower.contains(t))
                && is_daemon_asset(&lower)
        })
    };
    let deb = for_arch(".deb");
    let tar = for_arch(".tar.gz");
    let picked = if debian_tooling {
        deb.or(tar)
    } else {
        // No dpkg/apt: a .deb here would download and then fail to install,
        // which is how `Update all` looked like a silent no-op on a Fedora
        // host (2026-08-15).
        tar
    };
    match picked {
        Some(a) => tracing::debug!(
            asset = %a.name,
            debian_tooling,
            deb_available = deb.is_some(),
            tar_available = tar.is_some(),
            "update: picked Linux asset"
        ),
        None => tracing::warn!(
            debian_tooling,
            deb_available = deb.is_some(),
            tar_available = tar.is_some(),
            "update: no installable Linux asset for this host — \
             a .deb needs dpkg/apt, otherwise a .tar.gz is required"
        ),
    }
    picked
}

/// Fetch the list of releases. Uses the roomler-ai backend proxy by
/// default (caches GitHub's response for 1h on the API server, so a
/// fleet of agents shares a single upstream call), falls back to
/// direct GitHub when the proxy is unreachable. Override via
/// `ROOMLERD_UPDATE_URL` env var for self-hosted deployments.
///
/// We do NOT use GitHub's `/releases/latest` because that endpoint
/// excludes prereleases unconditionally, and our v0.x policy briefly
/// marked everything as prerelease — agents shipped with 0.1.36
/// silently 404'd on every check until the proxy + workflow fix
/// landed. Always pull the full list and let `pick_latest_release`
/// apply our own filter (draft=false + tag prefix + parseable).
async fn fetch_latest_release() -> Result<GithubRelease> {
    #[cfg(test)]
    if let Some(feed) = FEED_HERE.with(|f| f.borrow().clone()) {
        return fetch_releases_from(&feed).await;
    }
    let proxy_url = update_feed_url();
    // Proxy first — handles rate limiting, returns the same JSON shape
    // as GitHub's /releases endpoint (slimmed to fields we read).
    match fetch_releases_from(&proxy_url).await {
        Ok(release) => return Ok(release),
        Err(e) => {
            tracing::info!(
                proxy = %proxy_url,
                error = %format!("{e:#}"),
                "update proxy unreachable; trying direct GitHub"
            );
        }
    }
    // Fallback — direct GitHub. Subject to the 60/hr unauth quota
    // but fine for occasional use when the proxy is offline.
    let github_url = format!("https://api.github.com/repos/{RELEASES_REPO}/releases?per_page=30");
    fetch_releases_from(&github_url).await
}

#[cfg(test)]
thread_local! {
    /// `Some(url)` is the one feed a check on this thread asks, as [`TRIGGER_HERE`] is
    /// the trigger.
    static FEED_HERE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The update feed's URL, read where the update check reads it:
/// `ROOMLERD_UPDATE_URL` when set, else [`DEFAULT_PROXY_URL`].
fn update_feed_url() -> String {
    update_feed_url_from(node_env("UPDATE_URL"))
}

/// [`update_feed_url`] from the override as read, so a test needs no
/// environment. A blank override counts as none: a lookup that asks the feed
/// alone would otherwise fail on every try.
fn update_feed_url_from(over: Option<String>) -> String {
    over.map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| DEFAULT_PROXY_URL.to_string())
}

async fn fetch_releases_from(url: &str) -> Result<GithubRelease> {
    let client = crate::http_client::builder()
        .user_agent(concat!("roomlerd/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .build()
        .context("building reqwest client")?;
    let resp = client
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("GET releases")?;
    if !resp.status().is_success() {
        // 403 from GitHub's REST API is the unauthenticated 60-req-per-
        // IP-per-hour quota tripping. Surface the reset window from
        // the rate-limit headers so the operator can see "wait 47
        // minutes" instead of just "got 403". Headers may be absent
        // on edge-network errors; default to a vague message when
        // they are.
        let status = resp.status();
        if status.as_u16() == 403 {
            let limit = resp
                .headers()
                .get("x-ratelimit-limit")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("?")
                .to_string();
            let remaining = resp
                .headers()
                .get("x-ratelimit-remaining")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("?")
                .to_string();
            let reset_unix = resp
                .headers()
                .get("x-ratelimit-reset")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok());
            let resets_in_secs = reset_unix
                .map(|t| {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    t.saturating_sub(now)
                })
                .unwrap_or(0);
            bail!(
                "GitHub API returned 403 Forbidden — rate-limited (limit={limit}, remaining={remaining}, resets in {resets_in_secs}s). Multiple devices on one IP share the unauthenticated 60/hr quota; the check reads GitHub only when the update feed fails, and runs every 4 h by default."
            );
        }
        return Err(roomler_fetch::Answered::new("GitHub API returned", status).into());
    }
    let releases: Vec<GithubRelease> = resp.json().await.context("parsing GitHub releases JSON")?;
    pick_latest_release(releases).context("no published agent-v* release found")
}

/// Given a vector of releases from GitHub (newest-first per API
/// contract), pick the highest-versioned `agent-v*` that isn't a
/// draft. Prereleases are tolerated because our 0.x history marked
/// them all that way and we still want those agents to update.
/// Exported for tests so the selection rule is locked.
pub fn pick_latest_release(mut releases: Vec<GithubRelease>) -> Option<GithubRelease> {
    releases.retain(|r| {
        !r.draft && r.tag_name.starts_with("agent-v") && parse_version(&r.tag_name).is_some()
    });
    if releases.is_empty() {
        return None;
    }
    releases.sort_by_key(|r| std::cmp::Reverse(parse_version(&r.tag_name)));
    releases.into_iter().next()
}

/// Name prefix of a private per-download staging directory. A cleanup
/// recognises its own by this prefix and removes nothing else.
#[cfg(any(target_os = "linux", target_os = "windows"))]
const STAGING_DIR_PREFIX: &str = "roomlerd-update.";

/// Where a just-downloaded installer is staged before it runs.
///
/// ⚠️ Linux: a FRESH private directory per download (mkdtemp — a random name,
/// created 0700 then relaxed to 0755, owned by the caller). NEVER the old fixed
/// `/tmp/roomlerd-update/<asset>`: `/tmp` is sticky but a SUBDIRECTORY of it is
/// not, so any local user could `mkdir /tmp/roomlerd-update` first (and own
/// it), then — in the window between this download's in-memory signature check
/// and the installer's own read of the PATH (`apt-get install <path>`,
/// `tar -xzf <path>`) — `rename` an attacker package over the genuine one,
/// making root install arbitrary code (dpkg maintainer scripts run as root).
/// A directory nobody else owns closes it: a non-owner cannot create, rename
/// or unlink inside it. 0755 (not 0700) so apt's `_apt` sandbox user can read
/// the `.deb` — else apt warns and falls back to an unsandboxed-root install
/// anyway, but the warning is noise we can avoid. FR-96 security review (#2055).
#[cfg(target_os = "linux")]
fn stage_dir() -> std::io::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let td = tempfile::Builder::new()
        .prefix(STAGING_DIR_PREFIX)
        .tempdir_in(std::env::temp_dir())?;
    // mkdtemp created it 0700 and ours; relax to exactly 0755 with an explicit
    // chmod (bypassing umask) now that it exists and only we can reach it.
    std::fs::set_permissions(td.path(), std::fs::Permissions::from_mode(0o755))?;
    Ok(td.keep())
}

/// Windows: a fresh, private staging directory per download — Linux's #2055
/// fix, applied to the second OS with the identical flaw.
///
/// GHSA-r3xj-4wh9-xh2v: on an **unpatched Win10 SYSTEM** install (no
/// KB5053594 or the equivalent; Win11 and Server 2022+ are unaffected, and a
/// patched Win10 is not either — see the advisory for the version split),
/// `std::env::temp_dir()` for the SYSTEM account falls back to the Win32
/// `GetTempPath` behaviour and resolves to the SHARED `C:\Windows\Temp`,
/// whose default ACL lets any authenticated standard user create a
/// subdirectory there and own it. That is Linux's #2055 shape one OS over: a
/// local user pre-creates `roomlerd-update\`, owns it, and in the window
/// between this download's in-memory verification and `msiexec`'s own
/// re-read of the PATH, swaps in their own MSI — SYSTEM installs it.
///
/// Two cases, because only ONE of them can safely carry a hardened DACL:
///
/// * **This process is actually holding the SYSTEM token right now**
///   ([`running_as_system`] — the LIVE token, never "SystemContext is
///   configured": a perMachine service that has winlogon-token-swapped to
///   the console user (M3 A1) is no longer SYSTEM by the time this runs).
///   [`create_fresh_protected_dir`] makes a directory nobody but SYSTEM and
///   Administrators can read or write, DACL applied AT CREATION so there is
///   no window where it exists with the parent's permissive, inherited ACL.
/// * **Everyone else** — a perUser install (runs as the signed-in user, whose
///   `%TEMP%` is already a private, per-user trust boundary — nobody else
///   can write there regardless of the dir's own ACL) or a perMachine worker
///   that is not, right now, SYSTEM. A SYSTEM-and-Administrators-only DACL
///   would lock either of those OUT of its own staging dir, so they get
///   [`stage_dir_as_current_user`] instead: still fresh and privately named
///   (closing the swap window the same way Linux's mkdtemp does — a
///   non-owner cannot create, rename or unlink inside a directory it does
///   not own), just without the extra DACL that would backfire here.
///
/// A fresh dir per call also retires the old reason the shared name existed
/// (the companion refresh re-downloading `roomler-desktop.exe` under the same
/// name): each download is alone in its own directory now, so there is
/// nothing left for a shared name to coordinate.
#[cfg(target_os = "windows")]
fn stage_dir() -> std::io::Result<PathBuf> {
    if running_as_system() {
        create_fresh_protected_dir(&std::env::temp_dir())
    } else {
        stage_dir_as_current_user()
    }
}

/// Is this process, right now, holding the LocalSystem token? `S-1-5-18` is
/// the one well-known SID LocalSystem always has, on every Windows version —
/// unlike "is SystemContext configured", this reads the LIVE token, so a
/// worker that has winlogon-token-swapped to the console user (M3 A1)
/// correctly reads `false` here even on a SystemContext-enabled install.
#[cfg(target_os = "windows")]
fn running_as_system() -> bool {
    is_system_sid(crate::win_token::own_user_sid().as_deref())
}

/// Pure half of [`running_as_system`], so the comparison is unit-testable
/// without a real token.
#[cfg(target_os = "windows")]
fn is_system_sid(sid: Option<&str>) -> bool {
    sid == Some("S-1-5-18")
}

/// The non-SYSTEM staging dir: fresh and privately named, exactly like
/// Linux's mkdtemp (no chmod step needed — a per-user `%TEMP%` already keeps
/// other accounts out, so there is no inherited ACL here to harden).
#[cfg(target_os = "windows")]
fn stage_dir_as_current_user() -> std::io::Result<PathBuf> {
    let td = tempfile::Builder::new()
        .prefix(STAGING_DIR_PREFIX)
        .tempdir_in(std::env::temp_dir())?;
    Ok(td.keep())
}

/// A security descriptor built from SDDL, and the `SECURITY_ATTRIBUTES` that
/// hand it to `CreateDirectoryW`. Freed on drop.
///
/// Deliberately its own copy rather than a shared import:
/// `win_service::stop_event` builds its descriptor inline for one event, which
/// is not reachable from every Windows build the way this fix must be.
/// `exec_service.rs` has one of the same shape for its pipes (`win::Sddl`);
/// since #3737 it makes no folder (the anchor is a registry key).
#[cfg(target_os = "windows")]
struct ProtectedDirSd {
    sa: windows_sys::Win32::Security::SECURITY_ATTRIBUTES,
    psd: windows_sys::Win32::Security::PSECURITY_DESCRIPTOR,
}

#[cfg(target_os = "windows")]
impl ProtectedDirSd {
    /// `O:BA` — owner explicitly Administrators, as the registry key holding
    /// the SYSTEM service's anchor has (#3737, `machine_key.rs`), and for the
    /// same reason: an owner always keeps WRITE_DAC on its own object regardless
    /// of the DACL, so leaving the owner field out would default it to
    /// whichever token happened to call `CreateDirectoryW` — correct when
    /// that is SYSTEM (the only caller [`running_as_system`] permits in
    /// production), but a silent weakening if this were ever reached by
    /// anyone else. Naming the owner makes that reachable only by failing
    /// outright instead: an unprivileged caller cannot assign an owner it is
    /// not itself or a member of, so `CreateDirectoryW` refuses rather than
    /// quietly creating something weaker than the DACL below promises.
    /// `D:P` protected (no inheritance from the world-writable parent);
    /// SYSTEM and BUILTIN\Administrators get `FILE_ALL_ACCESS` (`OICI` —
    /// object+container inherit, so the installer, its `.log`, and the
    /// staged watcher copy this directory holds all inherit the same grant);
    /// nobody else is named, so nobody else gets anything.
    const SDDL: &'static str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

    fn new() -> std::io::Result<Self> {
        use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
        use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
        let wide: Vec<u16> = Self::SDDL
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut psd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: a NUL-terminated string; `psd` receives a LocalAlloc'd
        // descriptor, freed in Drop. The size out-param is optional.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                1, // SDDL_REVISION_1
                &mut psd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            sa: SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: psd,
                bInheritHandle: 0,
            },
            psd,
        })
    }

    fn attributes(&mut self) -> *mut windows_sys::Win32::Security::SECURITY_ATTRIBUTES {
        &raw mut self.sa
    }
}

#[cfg(target_os = "windows")]
impl Drop for ProtectedDirSd {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::LocalFree;
        // SAFETY: the one descriptor ConvertStringSecurityDescriptor… made.
        unsafe { LocalFree(self.psd as _) };
    }
}

/// Make a fresh, uniquely-named directory under `base`, its DACL set AT
/// CREATION ([`ProtectedDirSd`]) so there is never a moment where it exists
/// with the parent's permissive, inherited ACL. Retries on a name collision
/// with a fresh random suffix (mkdtemp semantics) — `tempfile` cannot be used
/// here because its `Builder` has no way to pass Windows security attributes.
#[cfg(target_os = "windows")]
fn create_fresh_protected_dir(base: &std::path::Path) -> std::io::Result<PathBuf> {
    for _ in 0..8 {
        let name = format!("{}{:016x}", STAGING_DIR_PREFIX, rand::random::<u64>());
        let dir = base.join(name);
        match create_protected_dir(&dir) {
            Ok(()) => return Ok(dir),
            // Name collision — try again with a fresh random suffix.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique staging dir name",
    ))
}

/// Make `dir`, which must not exist yet, readable and writable by SYSTEM and
/// Administrators alone: the DACL is set AT CREATION ([`ProtectedDirSd`]), and
/// the create fails if anything is already at the name, so a folder someone else
/// made first is never taken for ours. It also fails for a caller who cannot
/// name Administrators as the owner. The setup wizard stages what it runs
/// elevated in one of these (#3246).
#[cfg(target_os = "windows")]
pub fn create_protected_dir(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;

    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut sd = ProtectedDirSd::new()?;
    // SAFETY: a NUL-terminated path; the descriptor lives in `sd` for the
    // duration of this call.
    let ok = unsafe { CreateDirectoryW(wide.as_ptr(), sd.attributes()) };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// macOS: the per-user `confstr(_CS_DARWIN_USER_TEMP_DIR)` temp dir is
/// already a trust boundary, so the historical shared dir is kept as-is.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn stage_dir() -> std::io::Result<PathBuf> {
    let dir = std::env::temp_dir().join("roomlerd-update");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Write the downloaded installer to its staging path.
///
/// ⚠️ Linux and Windows: `O_CREAT|O_EXCL` (`create_new`) — refuse to write
/// through anything already at the name rather than follow a symlink or
/// truncate a planted file. Belt to [`stage_dir`]'s braces (the fresh private
/// dir already means nobody else can plant here); kept because the cost is
/// one flag and what is written runs as root/SYSTEM.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn write_installer(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    f.write_all(bytes)
}

/// macOS: the shared staging dir reuses a file name per release, so a
/// create-or-truncate is what a repeated download needs.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn write_installer(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

/// Whether `dir` is one of our private staging directories, by name
/// (`STAGING_DIR_PREFIX` + a random suffix) and location (directly in
/// `temp_dir()`). Name-and-place only, on purpose: the guard's job is to stop a
/// cleanup touching a path that is NOT ours — the old fixed `roomlerd-update`
/// (no trailing dot, so excluded) from a pre-fix build, or a wizard-supplied
/// installer elsewhere.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn is_staging_dir(dir: &std::path::Path) -> bool {
    dir.parent() == Some(std::env::temp_dir().as_path())
        && dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(STAGING_DIR_PREFIX))
}

/// Remove the private staging directory that holds `installer_path`, if it is
/// one of ours. Best-effort: a failure is logged, never fatal. `remove_dir_all`
/// does not follow symlinks (std ≥ 1.58.1); nobody else could have planted one
/// in a directory only we own (Linux: 0755 and caller-owned; Windows: SYSTEM
/// is the caller, or the per-user `%TEMP%` already keeps everyone else out).
/// On Windows it waits [`DISCARD_WAIT`] at most (#5372).
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(crate) fn discard_staging(installer_path: &std::path::Path) {
    let Some(dir) = installer_path.parent() else {
        return;
    };
    if !is_staging_dir(dir) {
        return;
    }
    #[cfg(target_os = "windows")]
    discard_aside(dir, |dir| std::fs::remove_dir_all(dir));
    #[cfg(target_os = "linux")]
    match std::fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(
            error = %e,
            dir = %dir.display(),
            "update: could not remove the private staging dir"
        ),
    }
}

/// #5372 — how long [`discard_staging`] waits for its removal. Most take
/// milliseconds, and the wait is for them: `roomlerd self-update` ends right
/// after a download it does not use, and no daemon sweeps the temp dir of a
/// person whose account it does not run as.
#[cfg(target_os = "windows")]
const DISCARD_WAIT: Duration = Duration::from_secs(2);

/// [`discard_staging`] of `dir`, a staging dir of ours. A removal that takes
/// longer than [`DISCARD_WAIT`] goes on without the updater, which looks for the
/// next update meanwhile.
#[cfg(target_os = "windows")]
fn discard_aside(
    dir: &std::path::Path,
    remove: impl Fn(&std::path::Path) -> std::io::Result<()> + Send + 'static,
) {
    use std::sync::mpsc::RecvTimeoutError;
    let removed = remove_aside(vec![dir.to_path_buf()], "the private staging dir", remove);
    if removed.recv_timeout(DISCARD_WAIT) == Err(RecvTimeoutError::Timeout) {
        tracing::info!(
            dir = %dir.display(),
            "update: the private staging dir is not removed yet, and the updater goes on. What \
             is left of it when this process ends stays until a later start finds it in its temp \
             dir, more than three hours old"
        );
    }
}

/// #5372 — remove `dirs` with `remove`, one after another, on a thread of its
/// own. The caller judged them: this thread looks for nothing. The receiver
/// disconnects once it is through.
///
/// Windows can take more than a minute for one folder, so neither a start nor the
/// updater waits for that thread. A stop does not either, which is why it is none
/// of the runtime's: it ends with the process, and what it has not removed by then
/// stays for a later start. So do all of `dirs` where the thread does not start:
/// they are never removed on the caller's own.
#[cfg(target_os = "windows")]
fn remove_aside(
    dirs: Vec<PathBuf>,
    what: &'static str,
    remove: impl Fn(&std::path::Path) -> std::io::Result<()> + Send + 'static,
) -> std::sync::mpsc::Receiver<()> {
    let (through, removed) = std::sync::mpsc::channel();
    let started = std::thread::Builder::new()
        .name("old-downloads".into())
        .spawn(move || {
            let _through: std::sync::mpsc::Sender<()> = through;
            for dir in dirs {
                let began = std::time::Instant::now();
                let done = remove(&dir);
                let took_ms = began.elapsed().as_millis() as u64;
                match done {
                    Ok(()) => {
                        tracing::info!(dir = %dir.display(), took_ms, "update: removed {what}");
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => tracing::warn!(
                        error = %e,
                        dir = %dir.display(),
                        took_ms,
                        "update: could not remove {what}"
                    ),
                }
            }
        });
    if let Err(e) = started {
        tracing::warn!(error = %e, "update: no thread to remove {what}, so it stays");
    }
    removed
}

/// How old an abandoned Windows staging directory must be before
/// [`sweep_stale_update_staging_at_start`] will remove it. Generous relative
/// to how long this daemon's own post-install watcher ever runs (a wedged
/// msiexec resolves via RestartManager well under a minute in every field
/// case logged here; the FR-93 lab's own forced-exit watchdog fires around
/// 90s) specifically so the sweep at the NEXT startup can never be unsure
/// whether THIS update's watcher might still be using its directory. Three hours
/// since a watcher waits for a slow installer and can run the package again from
/// there (#5196); `the_watchers_life_covers_its_budgets` compares the two.
#[cfg(target_os = "windows")]
pub(crate) const STALE_STAGING_DIR_AGE: Duration = Duration::from_secs(3 * 3600);

/// Pure half of the sweep's age gate, so the threshold is unit-testable
/// without fabricating directory timestamps.
#[cfg(target_os = "windows")]
fn is_stale(age: Duration) -> bool {
    age >= STALE_STAGING_DIR_AGE
}

/// GHSA-r3xj-4wh9-xh2v — remove this daemon's own abandoned staging
/// directories from a PRIOR update, once, at startup (called from `app.rs`
/// next to the Linux `tarball_owner` repair, behind the same single-instance
/// lock).
///
/// ⚠️ Why startup, and not inside [`download_asset`] where the directory is
/// made: `download_asset` is shared plumbing — `check_once`, `pin_version`,
/// and the companion refresh (`crate::companion`) all call it, from
/// independent tokio tasks that are **not** serialised against each other. A
/// sweep run there could find and remove another call's directory while its
/// download is still in flight, or — worse — remove the directory a
/// just-spawned watcher is still retrying an install from. Neither hazard
/// exists at startup: this runs once, before any update task is spawned, so
/// every directory it can find was made by a PREVIOUS process generation
/// that already exited after creating it (every success path here ends in
/// [`spawn_installer_with_watch`] and an exit: a graceful one, or `process::exit`
/// for `roomlerd self-update`). [`STALE_STAGING_DIR_AGE`] is the second, independent guard
/// for the one remaining edge: an update's watcher may still be running when
/// the FRESH binary it just installed reaches ITS OWN startup (an MSI install
/// restarts the service while the watcher is still polling it), so a
/// directory younger than the gate is left for a later start to reconsider
/// rather than risk deleting what that watcher is still using.
///
/// ⚠️ #5372 — the start waits for no removal ([`remove_aside`]), but the list is
/// made and judged here, before that thread exists. On the thread it could hold a
/// directory this process made meanwhile, which a sleep or a step of the clock
/// makes older than the gate while its download is in use.
///
/// Best-effort: nothing to sweep is the normal case on every start, and a
/// removal failure — most likely a file a surviving watcher still holds open
/// — is logged and skipped, never fatal, exactly like Linux's
/// [`discard_staging`].
#[cfg(target_os = "windows")]
pub fn sweep_stale_update_staging_at_start() {
    sweep_with(|dir| std::fs::remove_dir_all(dir));
}

/// [`sweep_stale_update_staging_at_start`], with what removes a folder handed in.
#[cfg(target_os = "windows")]
fn sweep_with(remove: impl Fn(&std::path::Path) -> std::io::Result<()> + Send + 'static) {
    let stale = stale_staging_dirs();
    if stale.is_empty() {
        return;
    }
    tracing::info!(
        count = stale.len(),
        "update: removing the staging dirs left by prior updates, beside the start"
    );
    remove_aside(stale, "a staging dir left by a prior update", remove);
}

/// The staging dirs the sweep removes: ours, and older than the gate.
#[cfg(target_os = "windows")]
fn stale_staging_dirs() -> Vec<PathBuf> {
    let mut stale = Vec::new();
    let base = std::env::temp_dir();
    let entries = match std::fs::read_dir(&base) {
        Ok(e) => e,
        Err(e) => {
            tracing::debug!(
                error = %e,
                dir = %base.display(),
                "update: could not list the temp dir for the staging sweep"
            );
            return stale;
        }
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !is_staging_dir(&dir) {
            continue;
        }
        let age = std::fs::metadata(&dir)
            .ok()
            .and_then(|m| m.created().ok())
            .and_then(|created| created.elapsed().ok());
        // Unknown age (exotic on NTFS) is treated the same as "too young":
        // the safe default when staleness can't be proven is to leave it for
        // a later start to judge, not to guess and remove it now.
        if !age.is_some_and(is_stale) {
            continue;
        }
        stale.push(dir);
    }
    stale
}

/// Discard a staged download that will not be installed (a failed verification,
/// or the debug dry-run). Linux and Windows: the whole private dir (it holds
/// only this file). macOS: the file alone — its staging dir is shared across
/// downloads.
fn discard_download(path: &std::path::Path) {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        discard_staging(path);
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = std::fs::remove_file(path);
    }
}

/// Download an asset to a temp file and return the path. Verifies the
/// downloaded size against the asset metadata + the minimum plausible
/// size so we don't run a ~200 byte HTML error page as an installer.
/// `pub(crate)`: the S1a companion-refresh (`crate::companion`) reuses
/// the same verified-download plumbing for `roomler-desktop.exe`.
///
/// `claimed_release` is the tag the manifest offered this asset AS
/// (`agent-v0.3.0-rc.458`). It is not decoration: the artifact has to
/// self-identify as that release or it is discarded — see
/// [`crate::artifact_version`] for the downgrade this closes.
///
/// An asset's name must be a plain file name ([`plain_file_name`]); any other
/// is refused before anything is downloaded or written.
pub(crate) async fn download_asset(asset: &GithubAsset, claimed_release: &str) -> Result<PathBuf> {
    let file_name = plain_file_name(&asset.name)?;
    let client = crate::http_client::builder()
        .user_agent(concat!("roomlerd/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(600))
        .build()
        .context("building download client")?;
    let resp = get_release_file(&client, &asset.browser_download_url, "asset").await?;
    let bytes = resp.bytes().await.context("reading asset body")?;
    if bytes.len() < MIN_INSTALLER_BYTES {
        bail!(
            "asset {} is implausibly small: {} bytes (minimum {})",
            asset.name,
            bytes.len(),
            MIN_INSTALLER_BYTES
        );
    }
    // Transport-integrity check: when GitHub / our proxy gave us a digest,
    // verify the downloaded bytes match. This catches corruption mid-flight
    // (rare with TLS but possible with broken middleboxes).
    //
    // ⚠️ It is NOT a tamper anchor, which is why the signature check below
    // exists: this digest arrives in the SAME manifest, from the SAME origin,
    // as the URL we just fetched — anyone able to serve one can serve the
    // other, so a hostile mirror simply supplies a matching hash.
    if let Some(digest) = asset.digest.as_deref() {
        verify_sha256(&bytes, digest)
            .with_context(|| format!("verifying digest for {}", asset.name))?;
    } else {
        tracing::warn!(
            asset = %asset.name,
            "no digest field on asset; falling through to size floor only"
        );
    }
    let dir = stage_dir().context("creating the staging dir")?;
    let path = dir.join(file_name);
    write_installer(&path, &bytes).context("writing installer to disk")?;

    // Publisher check — the anchor the serving channel cannot forge. Whatever
    // is on disk here is about to run as SYSTEM, so it must be attributable to
    // us and not merely to "someone with a code-signing certificate": a valid
    // Authenticode signature alone would let any commercial cert holder
    // through, so the signer's name is checked too.
    //
    // Fail-closed, and the failure is SKIPPING the update: the file is
    // discarded and the agent keeps running the version it already has. That
    // is deliberately the safe direction — a false negative costs an update
    // cycle, a false positive costs the fleet.
    //
    // Windows: Authenticode + the signer-name check.
    #[cfg(windows)]
    {
        use crate::code_signature::{EXPECTED_PUBLISHER, verify_publisher};
        match verify_publisher(&path, EXPECTED_PUBLISHER) {
            Ok(signer) => {
                tracing::info!(asset = %asset.name, %signer, "installer signature verified");
            }
            Err(e) => {
                discard_download(&path);
                bail!(
                    "refusing to install {}: {e}. The download was discarded and this \
                     device keeps its current version.",
                    asset.name
                );
            }
        }
    }

    // Linux/macOS: the detached GPG `.asc` verified against the key PINNED
    // in this binary (`pgp_verify`). Same fail-closed direction as Windows,
    // and the sidecar is REQUIRED: every release since rc.458 ships one, the
    // updater only ever moves FORWARD, and "the .asc is missing" means the
    // release's signing job failed — freezing on it, loudly, is correct.
    // (⚠️ the release workflow skips GPG signing gracefully when its secret
    // is absent; from this change on, that grace would freeze Linux/macOS
    // updates — the freeze is visible here as a refusal + sentinel, which is
    // the intended alarm, not a silent stall.)
    //
    // The sidecar URL is derived (`<asset-url>.asc` — GitHub names release
    // assets verbatim) and fetched over the SAME channel as the artifact.
    // That is fine: the point of the pin is that the channel cannot mint a
    // signature, only withhold one — and withholding is a refusal, not an
    // install. #3509 — where the sidecar could not be FETCHED just now, a 5xx or no
    // answer, nothing is installed either, and the next look comes sooner. One that is
    // not there (a 404) stays a refusal.
    #[cfg(not(windows))]
    {
        let asc_url = format!("{}.asc", asset.browser_download_url);
        let asc = async {
            let resp = get_release_file(&client, &asc_url, "sidecar").await?;
            resp.text().await.context("reading .asc body")
        }
        .await;
        let verdict = match asc {
            Ok(asc) => crate::pgp_verify::verify_release_artifact(&bytes, &asc),
            Err(e) if roomler_fetch::is_passing(&e) => {
                discard_download(&path);
                return Err(e.context(format!(
                    "fetching {asc_url}; without it {} is not installed",
                    asset.name
                )));
            }
            Err(e) => Err(e.context(format!("fetching {asc_url}"))),
        };
        match verdict {
            Ok(()) => {
                tracing::info!(
                    asset = %asset.name,
                    "installer .asc verified against the pinned release signing key"
                );
            }
            Err(e) => {
                discard_download(&path);
                bail!(
                    "refusing to install {}: {e:#}. The download was discarded and this \
                     device keeps its current version.",
                    asset.name
                );
            }
        }
    }

    // Version binding — the check above proves the bytes are OURS, this one
    // proves they are the RELEASE we were told to install. Both are needed:
    // `is_newer` decided to upgrade by reading the MANIFEST's tag, while the
    // signature verified the ARTIFACT, and until now nothing connected the
    // two. See `crate::artifact_version` for the full downgrade.
    //
    // Same fail-closed direction as the signature check, for the same reason:
    // a refusal costs an update cycle, a wrongly-accepted payload costs the
    // fleet.
    match crate::artifact_version::verify_artifact_version(&path, claimed_release) {
        Ok(found) => {
            tracing::info!(
                asset = %asset.name,
                claimed = %claimed_release,
                artifact_version = %found,
                "artifact self-identifies as the release it was offered as"
            );
        }
        // Not a refusal: nothing was proved either way. Since FR-97 P6a the
        // `.deb`, `.pkg` and tarball are bound too, so this is now a format no
        // reader handles, a reader that cannot run here (a `.deb` with no
        // `dpkg-deb`), or `ROOMLERD_ARTIFACT_VERSION_CHECK=0`. Logged at INFO:
        // a warning per update check would train operators to ignore it.
        Err(e @ crate::artifact_version::VersionError::Unsupported(_)) => {
            tracing::info!(asset = %asset.name, reason = %e, "no artifact-version binding available");
        }
        Err(e) => {
            discard_download(&path);
            bail!(
                "refusing to install {}: {e}. The download was discarded and this \
                 device keeps its current version.",
                asset.name
            );
        }
    }

    Ok(path)
}

/// An asset's name must be a plain file name: exactly one normal path
/// component, with no separator of either kind, no colon and no control
/// character.
fn plain_file_name(name: &str) -> Result<&str> {
    use std::path::{Component, Path};
    let mut parts = Path::new(name).components();
    let one_normal = matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(only)), None) if only == std::ffi::OsStr::new(name)
    );
    let odd_char = name.contains(|c: char| matches!(c, '/' | '\\' | ':') || c.is_control());
    if !one_normal || odd_char {
        bail!("refusing the asset {name:?}: an asset's name must be a plain file name");
    }
    Ok(name)
}

/// Verify a payload's SHA256 against a `"<algo>:<hex>"` formatted
/// digest string (GitHub's convention as of late 2024). Returns
/// `Err` on mismatch, unsupported algorithm, or malformed digest.
/// Pure function — no I/O — so the test suite can drive it without
/// network or filesystem.
pub(crate) fn verify_sha256(bytes: &[u8], digest: &str) -> Result<()> {
    use sha2::{Digest, Sha256};
    // Today only sha256 is in scope. Reject anything else explicitly
    // so a future GitHub change to e.g. `"sha512:..."` doesn't
    // silently disable verification — we'd rather fail loud and
    // ship a fix.
    let Some(expected_hex) = digest.strip_prefix("sha256:") else {
        bail!("unsupported digest algorithm in {digest:?}; expected sha256:<hex>");
    };
    if expected_hex.len() != 64 {
        bail!(
            "malformed sha256 digest length: got {} hex chars, want 64",
            expected_hex.len()
        );
    }
    let mut h = Sha256::new();
    h.update(bytes);
    let computed_hex = hex::encode(h.finalize());
    if !computed_hex.eq_ignore_ascii_case(expected_hex) {
        bail!("sha256 mismatch: computed {computed_hex}, expected {expected_hex}",);
    }
    Ok(())
}

/// #3818 — what a release is looked up FOR, which decides where
/// ([`release_sources`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReleaseLookup {
    /// This daemon's OWN release, `agent-v<CARGO_PKG_VERSION>`: the Windows
    /// tray refresh (`companion::refresh_inner`) and the Linux companion's
    /// package sync (`companion::package_sync`), both through
    /// [`fetch_release_by_tag`].
    Own,
    /// A PINNED release, through [`pin_version`]: the crash-loop rollback's
    /// last known good version, or an operator's pin.
    Pinned,
}

/// #3818 — one place a release can be looked up by its tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReleaseSource {
    /// The update feed (`/api/agent/latest-release` on roomler.ai, or
    /// `ROOMLERD_UPDATE_URL`): the list of releases the update check reads,
    /// searched for the tag.
    Feed(String),
    /// GitHub's by-tag endpoint, unauthenticated: that one release.
    GithubByTag(String),
}

impl ReleaseSource {
    /// The URL this source asks.
    pub(crate) fn url(&self) -> &str {
        match self {
            Self::Feed(url) | Self::GithubByTag(url) => url,
        }
    }

    /// What a log line or an error calls this source.
    fn label(&self) -> &'static str {
        match self {
            Self::Feed(_) => "the update feed",
            Self::GithubByTag(_) => "GitHub by tag",
        }
    }
}

/// #3818 — where a lookup of `tag` asks, in order: the first source that
/// names the release wins. `feed` is the update feed ([`update_feed_url`]).
///
/// - [`ReleaseLookup::Own`] asks the feed alone. Every device asks for its own
///   release at every release, and behind a corporate network's shared egress
///   address GitHub's unauthenticated per-address limit refused that call
///   (403). A lookup that fails is the caller's skip-and-retry.
/// - [`ReleaseLookup::Pinned`] asks the feed, then GitHub by tag. The feed
///   lists the newest releases only (the server's cache of GitHub's first
///   page), and a pinned lookup runs on one device, once per crash loop or per
///   operator's pin, where reaching the release counts for more than one
///   origin.
pub(crate) fn release_sources(lookup: ReleaseLookup, feed: &str, tag: &str) -> Vec<ReleaseSource> {
    let feed = ReleaseSource::Feed(feed.to_string());
    match lookup {
        ReleaseLookup::Own => vec![feed],
        ReleaseLookup::Pinned => vec![
            feed,
            ReleaseSource::GithubByTag(github_release_by_tag_url(tag)),
        ],
    }
}

/// GitHub's by-tag endpoint for `tag`.
fn github_release_by_tag_url(tag: &str) -> String {
    format!("https://api.github.com/repos/{RELEASES_REPO}/releases/tags/{tag}")
}

/// #3818 — this daemon's OWN release by its tag, `agent-v<CARGO_PKG_VERSION>`,
/// for the Windows tray refresh (`companion::refresh_inner`) and the Linux
/// companion's package sync (`companion::package_sync`): looked up in the
/// update feed alone ([`ReleaseLookup::Own`]), never at GitHub's API. An error
/// is the caller's to log, and its retry's to clear.
pub(crate) async fn fetch_release_by_tag(tag: &str) -> Result<GithubRelease> {
    fetch_release_from(
        &release_sources(ReleaseLookup::Own, &update_feed_url(), tag),
        tag,
    )
    .await
}

/// #3818 — look `tag` up in `sources`, in order; the first that names the
/// release wins. A source that cannot is logged when another follows it (the
/// pinned lookup's fallback), and the last one's error is the lookup's, after
/// the earlier ones' (each named by its source).
async fn fetch_release_from(sources: &[ReleaseSource], tag: &str) -> Result<GithubRelease> {
    let mut earlier: Vec<String> = Vec::new();
    for (i, source) in sources.iter().enumerate() {
        let found = match source {
            ReleaseSource::Feed(url) => fetch_release_in_feed(url, tag).await,
            ReleaseSource::GithubByTag(url) => fetch_github_release(url, tag).await,
        };
        let e = match found {
            Ok(release) => return Ok(release),
            Err(e) => e,
        };
        let Some(next) = sources.get(i + 1) else {
            if earlier.is_empty() {
                return Err(e);
            }
            earlier.push(source.label().to_string());
            return Err(e.context(earlier.join("; ")));
        };
        tracing::info!(
            %tag,
            source = source.label(),
            next = next.label(),
            next_url = %next.url(),
            error = %format!("{e:#}"),
            "release lookup: a source could not name the release; asking the next"
        );
        earlier.push(format!("{}: {e:#}", source.label()));
    }
    bail!("no source to look release {tag} up in")
}

/// #3818 — the release tagged exactly `tag` in the update feed at `url`. A
/// draft never counts.
async fn fetch_release_in_feed(url: &str, tag: &str) -> Result<GithubRelease> {
    let releases = fetch_feed(url).await?;
    pick_release_by_tag(releases, tag)
        .ok_or_else(|| anyhow::anyhow!("release {tag} is not in the update feed {url}"))
}

/// #3818 — every release the update feed at `url` lists. Its errors keep their types
/// in the chain, so [`failed`] tells what passes from what is final.
async fn fetch_feed(url: &str) -> Result<Vec<GithubRelease>> {
    let client = crate::http_client::builder()
        .user_agent(concat!("roomlerd/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .build()
        .context("building reqwest client")?;
    let resp = client
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .with_context(|| format!("GET the update feed {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        let what = format!("the update feed {url} answered");
        return Err(roomler_fetch::Answered::new(what, status).into());
    }
    resp.json()
        .await
        .with_context(|| format!("parsing the update feed {url}"))
}

/// #3818 — the release tagged exactly `tag` in a feed's list, never a draft.
pub(crate) fn pick_release_by_tag(
    releases: Vec<GithubRelease>,
    tag: &str,
) -> Option<GithubRelease> {
    releases
        .into_iter()
        .find(|release| !release.draft && release.tag_name == tag)
}

/// One release from GitHub's by-tag endpoint at `url`.
async fn fetch_github_release(url: &str, tag: &str) -> Result<GithubRelease> {
    let client = crate::http_client::builder()
        .user_agent(concat!("roomlerd/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .build()
        .context("building reqwest client")?;
    let resp = client
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("GET release by tag")?;
    if !resp.status().is_success() {
        let what = format!("asked for tag {tag}, GitHub returned");
        return Err(roomler_fetch::Answered::new(what, resp.status()).into());
    }
    let release: GithubRelease = resp.json().await.context("parsing release JSON")?;
    Ok(release)
}

/// #3289 — whether a crash loop's rollback can put an older version in place here.
///
/// On Windows it cannot. Both MSI flavours refuse a downgrade
/// (`DowngradeErrorMessage`), so an attempt spent a download and a daemon exit to
/// change nothing: measured 1603 in about a second on both flavours of released
/// 0.4.197, with the newer files still there. Nothing raised the sentinel either way,
/// and on a per-user device the exit took it offline: nothing restarts that daemon
/// (#3295).
pub const ROLLBACK_CAN_DOWNGRADE: bool = cfg!(not(target_os = "windows"));

/// Pin to a specific release tag. Used by the rollback path when
/// the crash-loop detector decides the current version is broken
/// and the last known-good version should be reinstalled, and by an
/// operator's pinned update (`rc:agent.update`).
///
/// #3818 — the release is looked up in the update feed first, and at
/// GitHub's by-tag endpoint only when the feed cannot name it
/// (`ReleaseLookup::Pinned`).
///
/// Returns `CheckOutcome::UpdateReady` with an installer path on
/// success — caller spawns the installer. Returns `Skipped` on any
/// fetch / asset-pick / download failure so the agent can keep
/// running (broken rollback is better than a hard exit because
/// "the rollback recovery itself failed").
///
/// Network errors fold into `Unreachable`, verdicts into `Skipped`
/// (`failed`), like the rest of the updater paths, so a flaky link
/// can't crash the agent.
///
/// #5125 — the one install that never asks which releases this device leaves alone:
/// somebody named this one.
pub async fn pin_version(tag: &str) -> CheckOutcome {
    let sources = release_sources(ReleaseLookup::Pinned, &update_feed_url(), tag);
    pin_version_from(&sources, tag).await
}

async fn pin_version_from(sources: &[ReleaseSource], tag: &str) -> CheckOutcome {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let release = match fetch_release_from(sources, tag).await {
        Ok(r) => r,
        Err(e) => return failed(&format!("pin fetch {tag}"), e),
    };
    let asset = match pick_asset_for_platform(&release.assets) {
        Some(a) => a,
        None => {
            return CheckOutcome::Skipped(format!("no platform installer in release {tag}"));
        }
    };
    // Bound before the match so the borrow for the version check ends before
    // the arm moves the tag into the outcome.
    let downloaded = download_asset(asset, &release.tag_name).await;
    match downloaded {
        Ok(path) => CheckOutcome::UpdateReady {
            current,
            latest: release.tag_name,
            installer_path: path,
        },
        Err(e) => failed(&format!("pin download {tag}"), e),
    }
}

/// Run one check cycle: GET releases → compare → download if needed.
/// Returns the outcome so the caller can log + decide whether to
/// spawn the installer. Never panics; network errors fold into
/// `Unreachable(...)` (#1755) and verdicts into `Skipped(...)`, so a flaky
/// link doesn't crash the agent.
///
/// The timer's: nobody asked for it.
pub async fn check_once() -> CheckOutcome {
    check_once_with(HeldRule::LeaveAlone, &Asker::Timer).await
}

/// [`check_once`] for `asker`, with `rule` for a release this device holds back.
pub async fn check_once_with(rule: HeldRule, asker: &Asker) -> CheckOutcome {
    match probe_once_with(rule, asker).await {
        Ok(newer) => {
            let latest = newer.latest.clone();
            unless_in_use(&latest, starts_with(), download_newer(newer)).await
        }
        Err(outcome) => outcome,
    }
}

/// The files that have to be free for an update of this program
/// ([`files_of_an_update`]). None but on Windows, and none in a test that names
/// none.
fn starts_with() -> Vec<PathBuf> {
    #[cfg(all(target_os = "windows", test))]
    return STARTS_WITH_HERE.with(|files| files.borrow().clone());
    #[cfg(all(target_os = "windows", not(test)))]
    {
        let Ok(own) = std::env::current_exe() else {
            return Vec::new();
        };
        files_of_an_update(&what_installs(), &own)
    }
    #[cfg(not(target_os = "windows"))]
    Vec::new()
}

/// The text files of a package. The others are its programs and libraries
/// ([`crate::held_files::PROGRAM_FILES`]).
#[cfg(any(target_os = "windows", test))]
const TEXT_FILES: [&str; 2] = ["LICENSE.txt", "README.txt"];

/// What an update of the program `own` opens or replaces: `installs`, which
/// installs the package, `own`, and those of the package's other files that are
/// beside it.
#[cfg(any(target_os = "windows", test))]
fn files_of_an_update(installs: &std::path::Path, own: &std::path::Path) -> Vec<PathBuf> {
    let others = crate::held_files::PROGRAM_FILES
        .into_iter()
        .chain(TEXT_FILES)
        .map(|name| own.with_file_name(name))
        .filter(|file| file != own && file.is_file());
    [installs, own]
        .map(PathBuf::from)
        .into_iter()
        .chain(others)
        .collect()
}

#[cfg(all(test, target_os = "windows"))]
thread_local! {
    /// [`starts_with`] on this thread, for a test with files of its own.
    static STARTS_WITH_HERE: std::cell::RefCell<Vec<PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// What `download` brings of the release `latest`. It is not begun while another
/// program has one of `files` open: the update is put off then, before anything is
/// downloaded for it ([`CheckOutcome::PutOff`]).
async fn unless_in_use(
    latest: &str,
    files: Vec<PathBuf>,
    download: impl std::future::Future<Output = CheckOutcome>,
) -> CheckOutcome {
    #[cfg(target_os = "windows")]
    {
        // Asked for some seconds, so not on this thread.
        let used = tokio::task::spawn_blocking(move || first_in_use(&files)).await;
        if let Ok(Some(file)) = used {
            return CheckOutcome::PutOff {
                current: env!("CARGO_PKG_VERSION").to_string(),
                latest: latest.to_string(),
                why: format!(
                    "the update to {latest} is put off, because another program has {} open",
                    file.display()
                ),
            };
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (latest, files);
    download.await
}

/// The first of `files` that another program has open and does not let go of.
#[cfg(target_os = "windows")]
fn first_in_use(files: &[PathBuf]) -> Option<PathBuf> {
    keep_all(files).err().map(|(file, _)| file)
}

/// `files`, each open until the answer is dropped, or the first of them that
/// another program has open and does not let go of. One limit is for all of them.
/// Each is asked for as a copy opens it, which a program that runs from the file
/// does not refuse. Per user, one that cannot be replaced ([`stays_held`]) is in use
/// as well.
#[cfg(target_os = "windows")]
fn keep_all(files: &[PathBuf]) -> Result<Vec<no_wait::Kept>, (PathBuf, std::io::Error)> {
    let ends = std::time::Instant::now() + crate::post_install::HELD_WAIT;
    let until = Deadline::after(crate::post_install::HELD_WAIT);
    let keep = |file: &PathBuf| {
        no_wait::keep(file, no_wait::Use::Copy, until).map_err(|e| (file.clone(), e))
    };
    let kept = files.iter().map(keep).collect::<Result<Vec<_>, _>>()?;
    let replaced = files.iter().filter(|file| replaced_per_user(file));
    match stays_held(replaced.collect(), ends) {
        Some(file) => Err((file, no_wait::Held.into())),
        None => Ok(kept),
    }
}

/// Whether `file` is one of the package's, in a per-user install.
#[cfg(target_os = "windows")]
fn replaced_per_user(file: &std::path::Path) -> bool {
    let name = file.file_name().and_then(|name| name.to_str());
    let mut package = crate::held_files::PROGRAM_FILES.iter().chain(&TEXT_FILES);
    classify_install_flavour_from_path(file) == WindowsInstallFlavour::PerUser
        && package.any(|its| name.is_some_and(|name| name.eq_ignore_ascii_case(its)))
}

/// The first of `files` that no look until `ends` found free to be replaced
/// ([`crate::held_files::hold`]). Once found free is enough: a program that reads one
/// after the other is not waited for. Where this process may not ask, the file counts
/// as free.
///
/// A look that opens a file has it open for that moment only, and shares everything
/// meanwhile. A file that was found free is not looked at again.
#[cfg(target_os = "windows")]
fn stays_held(mut files: Vec<&PathBuf>, ends: std::time::Instant) -> Option<PathBuf> {
    const LOOK_EVERY: Duration = Duration::from_millis(50);
    loop {
        files.retain(|file| crate::held_files::is_held(file));
        let first = files.first()?;
        if std::time::Instant::now() >= ends {
            return Some(first.to_path_buf());
        }
        std::thread::sleep(LOOK_EVERY);
    }
}

/// #5125 — what a check does where the newest release is the one this device holds
/// back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldRule {
    /// Every check nobody named that release for: the timer, a push with no pin, a
    /// plain `self-update`.
    LeaveAlone,
    /// Somebody asked for exactly that one again.
    TryAgain,
}

/// `latest`, left alone on a device that runs `current` under `rule`: the outcome that
/// says so, or `None` where `records` hold it not.
fn left_alone(
    latest: &str,
    current: &str,
    records: &[crate::held_release::Record],
    rule: HeldRule,
) -> Option<CheckOutcome> {
    let record = crate::held_release::held(records, latest, current)?;
    (rule == HeldRule::LeaveAlone).then(|| CheckOutcome::HeldBack {
        current: current.to_string(),
        latest: latest.to_string(),
        why: record.sentence(),
    })
}

/// Whether a check installs `latest` on a device that runs `current`, or the
/// outcome that says why not. `there` is #5122's word on a release whose product is
/// installed already, and it comes first: such a release did not fail, and finishing
/// it is no new try of it. `records` is what this device holds back. The rule it
/// answers is the download's, which asks the records again ([`download_newer`]).
fn may_install(
    latest: &str,
    current: &str,
    there: impl FnOnce() -> crate::held_files::Next,
    records: impl FnOnce() -> Vec<crate::held_release::Record>,
    rule: HeldRule,
) -> Result<HeldRule, CheckOutcome> {
    use crate::held_files::Next;
    if !is_newer(latest, current) {
        return Err(CheckOutcome::UpToDate {
            current: current.to_string(),
            latest: latest.to_string(),
        });
    }
    match there() {
        // #5122 — that release can be the installed product already, its
        // `roomlerd.exe` held back by another program. While it is, or after a try to
        // finish it within the day, another install would only restart the service.
        Next::Leave { about, why } => return Err(waits_for_restart(current, about, why)),
        Next::Finish => return Ok(HeldRule::TryAgain),
        Next::Go => {}
    }
    match left_alone(latest, current, &records(), rule) {
        Some(held_back) => Err(held_back),
        None => Ok(rule),
    }
}

/// What `roomlerd self-update` prints of a check. `machines_closed`: this account cannot
/// read which releases the machine's own updater leaves alone
/// (`held_release::Store::machines_is_closed`), and then neither answer is a plain one.
pub fn check_says(outcome: &CheckOutcome, check_only: bool, machines_closed: bool) -> String {
    const CLOSED: &str = tunnel_core::localapi::UpdateHoldsInfo::CLOSED;
    match outcome {
        CheckOutcome::UpToDate { current, latest } => {
            let said = format!("Up to date (current: {current}, latest: {latest})");
            if machines_closed {
                format!("{said}. {CLOSED}")
            } else {
                said
            }
        }
        CheckOutcome::HeldBack { current, why, .. }
        | CheckOutcome::WaitsForRestart { current, why, .. }
        | CheckOutcome::PutOff { current, why, .. } => {
            format!("Staying on {current}: {why}.")
        }
        CheckOutcome::UpdateReady {
            current,
            latest,
            installer_path,
        } => {
            let mut said = format!("Update available: {current} -> {latest}");
            if machines_closed {
                said += &format!(", unless this device's service leaves it alone. {CLOSED}");
            }
            if check_only {
                said + "\n(skipping install — --check-only)"
            } else {
                let installer = installer_path.display();
                if !machines_closed {
                    said += ".";
                }
                format!("{said} Installer at {installer}. Spawning + exiting.")
            }
        }
        CheckOutcome::Skipped(reason) => format!("Update check skipped: {reason}"),
        CheckOutcome::Unreachable(reason) => {
            format!("Update check could not fetch the release this time: {reason}")
        }
    }
}

/// `roomlerd self-update`'s check under `rule`, for the person who runs it, and what it
/// prints of it ([`check_says`]).
///
/// #5132 — a person's process can tell neither that an installed release's file is still
/// held nor that the service holds a release back, and the service can: it is asked first.
/// Who asked for the held release (`--retry-held`) needs no word on what is held (#5125).
/// Anybody else is told where the machine's record is closed: to the service, where that
/// answered, and else to this process.
///
/// #5379 — while an install of ours is at work nothing is looked for, and the answer
/// says so: the service's word, or what this process sees itself. Another install would
/// end at once (1618), and nobody would be told.
pub async fn check_for_a_person(rule: HeldRule, check_only: bool) -> (CheckOutcome, String) {
    let told = crate::update_holds::ask_the_service().await;
    let at_work = told
        .as_ref()
        .and_then(|told| told.installing().cloned())
        .or_else(crate::update_holds::installing);
    if let Some(hold) = at_work {
        let outcome = CheckOutcome::PutOff {
            current: env!("CARGO_PKG_VERSION").to_string(),
            latest: hold.version,
            why: hold.why,
        };
        let says = check_says(&outcome, check_only, false);
        return (outcome, says);
    }
    let machines_closed = rule == HeldRule::LeaveAlone
        && told.as_ref().map_or_else(
            || crate::held_release::Store::here().machines_is_closed(),
            |told| told.closed,
        );
    let outcome = check_once_with(rule, &Asker::Person { told }).await;
    let says = check_says(&outcome, check_only, machines_closed);
    (outcome, says)
}

/// #5132 — the outcome of a check that leaves an installed release to a restart of
/// Windows. The last install's record says it too: that is where a person looks.
fn waits_for_restart(current: &str, installed: String, why: String) -> CheckOutcome {
    crate::post_install::note_on_last_install(&installed, &why);
    CheckOutcome::WaitsForRestart {
        current: current.to_string(),
        installed,
        why,
    }
}

/// #5132 — why a push of `tag` starts no installer here, or `None` where it does: that
/// release, or a newer one, is installed, and its `roomlerd.exe` waits. A push that
/// names the release asks this too, as a check does ([`Asker::ByName`]). The release
/// this device holds BACK is not asked about: it is not installed, and a push that
/// names it installs it (#5125). A tag that is not newer than this daemon is the
/// repair or the refusal it was where nothing waits. While a newer release does, Windows
/// Installer refuses it, and the outage would be for nothing.
fn left_to_a_restart(tag: &str, asker: &Asker) -> Option<CheckOutcome> {
    let current = env!("CARGO_PKG_VERSION");
    if !is_newer(tag, current) && crate::held_files::waiting_here().is_none() {
        return None;
    }
    match crate::held_files::next_here(tag, asker) {
        crate::held_files::Next::Leave { about, why } => {
            Some(waits_for_restart(current, about, why))
        }
        crate::held_files::Next::Go | crate::held_files::Next::Finish => None,
    }
}

/// #5132 — [`may_install`]'s last word for a person's process on a per-Machine install:
/// it cannot read the service's record, and the service told it that `latest` is held
/// back there.
fn told_held_back(
    latest: &str,
    current: &str,
    asker: &Asker,
    rule: HeldRule,
) -> Result<HeldRule, CheckOutcome> {
    match asker.held_back(latest) {
        Some(why) if rule == HeldRule::LeaveAlone => Err(CheckOutcome::HeldBack {
            current: current.to_string(),
            latest: latest.to_string(),
            why: why.to_string(),
        }),
        _ => Ok(rule),
    }
}

/// FR-151 — a newer release with an installer for this platform, found by
/// [`probe_once_with`] and not yet downloaded.
#[derive(Debug, Clone)]
pub struct NewerRelease {
    pub current: String,
    pub latest: String,
    asset: GithubAsset,
    /// What its download asks the records of this device ([`download_newer`]).
    rule: HeldRule,
}

/// FR-151 — [`check_once`]'s first half: the feed, and nothing downloaded.
/// `Ok` when a newer release has an installer for this platform; otherwise
/// the outcome `check_once` gives. The Mac's helper reads live work between
/// the two halves, so a busy Mac with nothing to install never waits, and a
/// deferred cycle downloads nothing ([`download_asset`] keeps no cache).
/// `rule` is for a release this device holds back, `asker` for one that is installed
/// and waits for its file, and for what the service told a person's process of both.
pub async fn probe_once_with(rule: HeldRule, asker: &Asker) -> Result<NewerRelease, CheckOutcome> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let release = match fetch_latest_release().await {
        Ok(r) => r,
        Err(e) => return Err(failed("fetch", e)),
    };
    // Drafts are always skipped; prereleases are tolerated because
    // our 0.x release history marked them all `prerelease: true` and
    // we want those agents to update even though GitHub's own
    // /releases/latest endpoint excludes them. pick_latest_release
    // has already filtered by tag prefix.
    if release.draft {
        return Err(CheckOutcome::Skipped(format!(
            "latest release is draft: {}",
            release.tag_name
        )));
    }
    let latest_parsed = match parse_version(&release.tag_name) {
        Some(_) => release.tag_name.clone(),
        None => {
            return Err(CheckOutcome::Skipped(format!(
                "unparseable tag {}",
                release.tag_name
            )));
        }
    };
    let rule = may_install(
        &latest_parsed,
        &current,
        || crate::held_files::next_here(&latest_parsed, asker),
        held_here,
        rule,
    )
    .and_then(|rule| told_held_back(&latest_parsed, &current, asker, rule))
    .inspect_err(|outcome| {
        // The last install's record says it too: that is where a person looks.
        if let CheckOutcome::HeldBack { latest, why, .. } = outcome {
            crate::post_install::note_on_last_install(latest, why);
        }
    })?;
    let asset = match pick_asset_for_platform(&release.assets) {
        Some(a) => a.clone(),
        None => {
            return Err(CheckOutcome::Skipped(format!(
                "no installer asset for this platform in release {latest_parsed}"
            )));
        }
    };
    Ok(NewerRelease {
        current,
        latest: latest_parsed,
        asset,
        rule,
    })
}

/// FR-151 — [`check_once`]'s second half: download and verify the newer
/// release's installer.
///
/// #5125 — the records are asked again first. A push or a Mac's helper can wait hours
/// between the look and this, and the release can fail here in the meantime.
pub async fn download_newer(newer: NewerRelease) -> CheckOutcome {
    let NewerRelease {
        current,
        latest,
        asset,
        rule,
    } = newer;
    if let Some(held_back) = left_alone(&latest, &current, &held_here(), rule) {
        return held_back;
    }
    match download_asset(&asset, &latest).await {
        Ok(path) => CheckOutcome::UpdateReady {
            current,
            latest,
            installer_path: path,
        },
        Err(e) => failed("download", e),
    }
}

/// Spawn the installer detached. Returns after the installer is
/// running so the caller can exit (a graceful shutdown, or `process::exit`
/// for `roomlerd self-update`) — the agent's binary is about to be overwritten.
///
/// - **Windows**: `msiexec /i <path> /qn /norestart`. Requires
///   per-user MSI (no UAC) — which is what cargo-wix emits by
///   default for our install mode.
/// - **Linux**: a `.deb` through `linux_install_candidates` (root: `apt-get`,
///   then `dpkg`; otherwise `pkexec`, then `sudo -n`, each in front of
///   `apt-get`), with dpkg's [`tunnel_core::dpkg::OPTIONS`] and a null stdin;
///   a `.tar.gz` in-process (`install_tarball_linux`).
/// - **macOS**: `installer -pkg <path> -target /` — the same target
///   `scripts/install.sh` uses. It must be the volume root: the payload
///   paths are absolute and the launchd plists name them literally.
pub fn spawn_installer(installer_path: &std::path::Path) -> Result<()> {
    spawn_installer_with_watch(installer_path, None)
}

/// Spawn the installer for `installer_path` AND, when an
/// `expected_version` tag is provided, spawn a sibling
/// `roomlerd post-install-watch` process that captures the
/// installer's exit code + verifies the new binary's `--version`.
///
/// The watcher must be spawned *before* this function returns so the
/// installer's PID is still in the process table; once the parent
/// agent exits the installer is reparented to init/explorer and the
/// watcher polls it from there.
///
/// `expected_version=None` keeps the legacy "fire and forget" path
/// ([`spawn_installer`]). No caller takes it: every install the daemon spawns,
/// the manual `self-update` CLI's included since rc.18, passes its version.
///
/// For an install that is not to be put off: the crash-loop rollback has one
/// try. Where another program has a file of ours open that the watcher's copy
/// is made from, it goes on with what there is ([`WhenHeld::GoOn`]). An update
/// is [`spawn_update_with_watch`]'s.
pub fn spawn_installer_with_watch(
    installer_path: &std::path::Path,
    expected_version: Option<&str>,
) -> Result<()> {
    spawn_watched(installer_path, expected_version, WhenHeld::GoOn)
}

/// [`spawn_installer_with_watch`] for an update, which another check can bring
/// as well. Where another program has a file open that the update replaces, or
/// what installs it, nothing is begun: no attempt is recorded, no installer
/// starts, the download is dropped, and the error is [`NotBegun`].
pub fn spawn_update_with_watch(
    installer_path: &std::path::Path,
    expected_version: Option<&str>,
) -> Result<()> {
    spawn_watched(installer_path, expected_version, WhenHeld::PutOff)
}

/// The crash-loop rollback's [`spawn_installer_with_watch`], on a thread that
/// nothing else needs ([`act_on_outcome_aside`] is an update's).
pub async fn start_a_rollback(installer_path: PathBuf, tag: String) -> Result<()> {
    tokio::task::spawn_blocking(move || spawn_installer_with_watch(&installer_path, Some(&tag)))
        .await
        .context("the step of the rollback that installs did not end")?
}

/// What an install does when another program has a file of ours open and does not
/// let go of it. Windows only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WhenHeld {
    /// Nothing is begun ([`NotBegun`]), whichever file of the package it is.
    PutOff,
    /// It is begun with what there is. The files that only the package replaces are
    /// not asked for.
    GoOn,
}

/// The error of an update that was put off ([`spawn_update_with_watch`]): no
/// failed install, since nothing of it was begun.
#[cfg(target_os = "windows")]
#[derive(Debug)]
pub struct NotBegun;

#[cfg(target_os = "windows")]
impl std::fmt::Display for NotBegun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("nothing was installed, and a later try can go through")
    }
}

fn spawn_watched(
    installer_path: &std::path::Path,
    expected_version: Option<&str>,
    when_held: WhenHeld,
) -> Result<()> {
    // A DEBUG build under ROOMLERD_UPDATE_DRY_RUN installs
    // nothing by ANY path. The periodic and pushed updates stop earlier, in
    // `act_on_outcome`; this also covers the crash-loop rollback and the CLI.
    // Its field checks run on workstations whose packaged daemon must not be
    // replaced. Not compiled into a release build.
    #[cfg(debug_assertions)]
    if std::env::var_os("ROOMLERD_UPDATE_DRY_RUN").is_some() {
        bail!(
            "ROOMLERD_UPDATE_DRY_RUN is set: this debug build installs nothing ({})",
            installer_path.display()
        );
    }
    // Nor does a test: it is told what would have been done.
    if cfg!(test) {
        bail!("no install in a test: {expected_version:?}, {when_held:?}");
    }
    spawn_watched_with(
        installer_path,
        expected_version,
        when_held,
        std::env::current_exe,
        &what_installs(),
        || {
            record_update_attempt();
        },
        spawn_installer_inner,
    )
}

/// The program that installs a package on Windows, by its full path. The other
/// platforms name none: only Windows keeps it open.
fn what_installs() -> PathBuf {
    #[cfg(target_os = "windows")]
    return no_wait::windows_tool("msiexec.exe");
    #[cfg(not(target_os = "windows"))]
    PathBuf::new()
}

/// [`spawn_watched`] with this program's own file, what installs a package, the
/// attempt's record and the installer's start handed in, so that a test sees
/// what is begun and when.
fn spawn_watched_with(
    installer_path: &std::path::Path,
    expected_version: Option<&str>,
    when_held: WhenHeld,
    own_exe: impl Fn() -> std::io::Result<PathBuf>,
    installs_with: &std::path::Path,
    record_attempt: impl FnOnce(),
    start_installer: impl FnOnce(&std::path::Path, Option<&str>) -> Result<InstallerSpawn>,
) -> Result<()> {
    // An update has every one of its files before anything says that an install
    // began, within one limit, and keeps them until the installer has started. The
    // two steps after it wait for none of them then.
    #[cfg(target_os = "windows")]
    let files = match (when_held, own_exe()) {
        (WhenHeld::PutOff, Ok(own)) => {
            keep_for_an_update(&files_of_an_update(installs_with, &own), installer_path)?
        }
        _ => Vec::new(),
    };
    // The watcher's copy comes before anything that says an install began: it is
    // made from files that another program can have open. So is the program that
    // installs it, which stays open until it has started.
    #[cfg(target_os = "windows")]
    let program = expected_version
        .map(|_| watcher_before_the_install(own_exe(), installer_path, when_held))
        .transpose()?;
    #[cfg(target_os = "windows")]
    let installs = keep_what_installs(installs_with, installer_path, when_held)?;
    #[cfg(not(target_os = "windows"))]
    let _ = (when_held, installs_with);
    // Touch the cooldown marker BEFORE spawning the installer. The
    // run_periodic loop in any newly-spawned sibling worker (typical
    // under SCM supervision) reads this marker on its first iteration
    // to skip the immediate update check. Without this, the worker
    // detects the same pending update, spawns another installer, and
    // we get an install-storm. Field repro: operator 2026-05-02.
    record_attempt();
    // #5098 — before the installer: one that fails can leave the per-Machine
    // service gone, its Environment with it, or in the other mode.
    #[cfg(target_os = "windows")]
    let service_before = (expected_version.is_some()
        && current_install_flavour() == WindowsInstallFlavour::PerMachine)
        .then(crate::post_install::missing_service::read_before)
        .and_then(|before| before.encode());
    #[cfg(not(target_os = "windows"))]
    let service_before: Option<String> = None;
    #[cfg(target_os = "linux")]
    let started_unix = now_unix();
    let spawned = start_installer(installer_path, expected_version);
    #[cfg(target_os = "windows")]
    drop((installs, files));
    // #5125 — on Linux the install is over here. Elsewhere its watcher says how it
    // ended.
    #[cfg(target_os = "linux")]
    if let Some(tag) = expected_version {
        let store = crate::held_release::Store::here();
        crate::held_release::package_install_ended(&store, tag, started_unix, &spawned);
    }
    let spawned = spawned?;
    // Read after the install here: it is the new program's by now, and
    // `spawn_watcher` finds the way back to it.
    #[cfg(not(target_os = "windows"))]
    let program = expected_version.map(|_| WatcherProgram::unstaged(own_exe()));
    if let (Some(tag), Some(program)) = (expected_version, program)
        && let Err(e) = program.and_then(|program| {
            spawn_watcher(
                spawned,
                installer_path,
                tag,
                service_before.as_deref(),
                program,
            )
        })
    {
        // Don't fail the whole self-update flow on a watcher spawn
        // failure — the installer is already running and the agent
        // is about to exit; we lose the outcome JSON but the user
        // still gets the upgrade.
        // `{:#}` not `%e`: the anyhow *chain*. The bare display shows only
        // "spawning post-install-watch subprocess" and hides the ENOENT that
        // actually explains it — which is why 21 consecutive failures read as
        // one uninformative line.
        tracing::warn!(
            error = format!("{e:#}"),
            "post-install watcher spawn failed"
        );
    }
    Ok(())
}

/// Build the msiexec argv for this MSI flavour. Pure so it's unit-
/// testable without spawning processes.
///
/// - **perUser**: `/qn` (fully silent — no UI, no UAC). The MSI's
///   `InstallScope='perUser'` doesn't require elevation, so silent
///   install works from any user-token process (Scheduled Task,
///   interactive shell).
/// - **perMachine**: ALSO `/qn` since rc.236. History: rc.18 chose
///   `/qb!` because a perMachine MSI spawned non-elevated with `/qn`
///   silently fails (2026-05-10 field repro — msiexec can't raise
///   UAC in silent mode). That rationale is obsolete: every
///   perMachine spawn now goes through `spawn_msiexec_elevated`
///   (`ShellExecuteExW` verb=runas), so elevation happens BEFORE
///   msiexec runs and `/qn` has no UAC left to suppress. And `/qb!`
///   turned out to be the root cause of the 5/5-reproduced
///   self-update wedge (rc.226→rc.235 on the dev host): upgrading
///   over the RUNNING service trips FilesInUse (MSI error 1607,
///   confirmed via /l*v — the server loops on `SELECT Message FROM
///   Error WHERE Error = 1607`), and basic UI can neither display
///   nor auto-answer that dialog → msiexec sits at "Gathering
///   required information…" forever. Under `/qn` nobody is asked. In
///   an update FROM a release before #5122 Restart Manager then ends
///   whoever has a file open, the manual recovery that worked 4/4; from
///   a later one the package has it off (`MSIRESTARTMANAGERCONTROL`),
///   stops our own service itself, and replaces a file somebody else
///   holds beside it (exit 3010).
///
/// Both flavours append `/l*v <installer>.log` — a verbose MSI log
/// next to the staged installer. Three field wedges (rc.226, rc.228,
/// rc.232 self-updates on the dev host: msiexec alive but never
/// exiting, service left stopped) were undiagnosable because silent
/// installs leave no trace; the log names the exact action a wedged
/// run was in. The staging dir is recycled per update, so the log
/// doesn't accumulate. #2107 — each attempt on one staged installer
/// gets its own name ([`next_msi_log`]): the watcher retries a wedged
/// install from the same path, and `/l*v` truncates.
#[cfg(any(target_os = "windows", test))]
pub fn msiexec_argv(installer: &std::path::Path, flavour: WindowsInstallFlavour) -> Vec<String> {
    let path = installer.to_string_lossy().into_owned();
    let ui = match flavour {
        WindowsInstallFlavour::PerUser => "/qn",
        WindowsInstallFlavour::PerMachine => "/qn",
    };
    let log = next_msi_log(&path, |candidate| std::path::Path::new(candidate).exists());
    vec![
        "/i".to_string(),
        path,
        ui.to_string(),
        "/norestart".to_string(),
        "/l*v".to_string(),
        log,
    ]
}

/// #2107 — the first free verbose-log name for one more attempt on `installer`:
/// `<installer>.log`, then `<installer>.2.log`, and so on.
#[cfg(any(target_os = "windows", test))]
fn next_msi_log(installer: &str, exists: impl Fn(&str) -> bool) -> String {
    let first = format!("{installer}.log");
    if !exists(&first) {
        return first;
    }
    (2u32..)
        .map(|attempt| format!("{installer}.{attempt}.log"))
        .find(|name| !exists(name))
        .unwrap_or(first)
}

/// rc.44: variant of [`msiexec_argv`] that appends operator-supplied
/// MSI public properties (`KEY=VALUE`) after the base argv. Used by
/// the install wizard to flip `ENABLE_SYSTEM_CONTEXT=1` when the
/// operator picks the `permachine-system-context` flavour.
///
/// Properties are appended verbatim — no shell-quoting, no escaping.
/// Callers must ensure `VALUE` contains no whitespace; msiexec's
/// public-property grammar is space-separated `KEY=VALUE` tokens.
///
/// cfg-gated to match [`msiexec_argv`] (which it calls) — `msiexec_argv`
/// is `cfg(any(windows, test))`, so an ungated wrapper fails the
/// Linux/macOS release build with `E0425: cannot find function
/// msiexec_argv`. The `test` arm keeps the unit tests below buildable
/// on every CI runner.
#[cfg(any(target_os = "windows", test))]
pub fn msiexec_argv_with_properties(
    installer: &std::path::Path,
    flavour: WindowsInstallFlavour,
    properties: &[(&str, &str)],
) -> Vec<String> {
    let mut argv = msiexec_argv(installer, flavour);
    for (k, v) in properties {
        argv.push(format!("{k}={v}"));
    }
    argv
}

/// What [`spawn_installer_inner`] observed: the installer's pid, and whether it
/// had ALREADY finished by the time we returned.
///
/// ⚠️ The flag is reported by the dispatch itself rather than re-derived from the
/// artifact name, so the two cannot drift apart — the same coupling rule as
/// `install_path_before_rename` and the installer's own `.prev` rename.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstallerSpawn {
    pub pid: u32,
    /// True when the install completed synchronously inside this call, so the
    /// pid names either this process or a corpse. Waiting on it is never
    /// correct — see `post_install::should_wait_for_installer`.
    pub already_exited: bool,
}

pub fn spawn_installer_inner(
    installer_path: &std::path::Path,
    expected_version: Option<&str>,
) -> Result<InstallerSpawn> {
    // Auto-updater entry point: classify the RUNNING agent EXE's
    // location to decide whether the in-place MSI swap needs UAC
    // elevation. Correct for self-update because the running EXE
    // IS the install whose flavour we're matching.
    //
    // **DO NOT** call this from the install wizard. The wizard's EXE
    // runs from wherever the operator double-clicked (`%TEMP%`,
    // Downloads, Desktop) so [`current_install_flavour`] returns
    // `PerUser` regardless of the host install state OR the operator-
    // selected flavour, and a perMachine MSI launched non-elevated
    // exits with `1625 ERROR_INSTALL_PACKAGE_REJECTED`. Wizard callers
    // must use [`spawn_installer_for_flavour`] with the SPA-selected
    // [`WindowsInstallFlavour`]. Field repro 2026-05-15 on a Windows
    // field-test host; see BLOCKER B6 in the rc.27/rc.28 master plan.
    #[cfg(target_os = "windows")]
    {
        // msiexec runs asynchronously; the watcher must observe its exit and
        // `recover_wedged_install` depends on that wait.
        spawn_installer_as_flavour(installer_path, current_install_flavour(), expected_version).map(
            |pid| InstallerSpawn {
                pid,
                already_exited: false,
            },
        )
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = expected_version;
        spawn_installer_for_flavour_inner(installer_path).map(|pid| InstallerSpawn {
            pid,
            // ⚠️ Linux only. BOTH arms of the Linux dispatch complete before
            // returning — the tarball path installs inline and hands back
            // `std::process::id()`, the `.deb` path `wait()`s on its child.
            // macOS spawns `installer -pkg` and genuinely must be waited on.
            already_exited: cfg!(target_os = "linux"),
        })
    }
}

// RETIRED-NAME-ANCHOR: the pre-rename machine-global path this cleanup exists to
// find. docs/fr/FR-21
/// Windows auto-update spawn for a caller that already KNOWS the
/// flavour of the install being replaced. [`spawn_installer_inner`]
/// delegates here with the running EXE's classification; the
/// post-install watcher's wedge retry passes the `--origin-exe`
/// flavour instead, because the watcher runs from a staged copy in
/// the %TEMP% staging dir and its own path would misclassify as
/// PerUser (the same trap as the wizard, documented above).
///
/// rc.56 SystemContext-preserve hotfix lives here so BOTH callers
/// get it.
///
/// Without this branch, the WiX `DisableSystemContext` deferred
/// CA fires on every auto-update msiexec because the WiX
/// `ENABLE_SYSTEM_CONTEXT` property defaults to `'0'` and the
/// CA is conditioned on `ENABLE_SYSTEM_CONTEXT="0" AND NOT
/// (REMOVE="ALL")` (see `wix-perMachine/main.wxs:344-346`).
/// The CA runs `roomlerd disable-system-context` which
/// strips `ROOMLERD_ENABLE_SYSTEM_SWAP` from the SCM
/// Environment block and restarts the service. After auto-update
/// the supervisor sees env-var-off, doesn't perform the M3 A1
/// winlogon-token swap, and the resulting LocalSystem worker
/// tries to read its config from `%APPDATA%` (LocalSystem
/// profile, empty) instead of the rc.52 machine-global
/// `%PROGRAMDATA%\roomler\roomler-agent\config.toml` path. Net
/// effect: every SystemContext-enabled host that auto-updates
/// loses pre-logon capability and crash-loops until an operator
/// re-runs the wizard. Field-reproduced 2026-05-24 on WINHOST-A
/// (rc.55 → reinstall).
///
/// Fix: detect the env var BEFORE invoking msiexec and pass
/// `ENABLE_SYSTEM_CONTEXT=1` so the WiX `EnableSystemContext`
/// CA fires instead. The detection reads the SCM Environment
/// REG_MULTI_SZ via the rc.27 helper — robust whether the
/// SystemContext was enabled via the wizard, the
/// `enable-system-context` CLI subcommand, or a prior MSI run.
///
/// #1727: the MSI itself no longer defaults the property to `'0'`. With
/// nothing passed it keeps the mode the machine was last switched to
/// (`roomlerd keep-system-context`, from the product's record of the last
/// enable/disable), which is what saves a person running `msiexec` by
/// hand. This branch stays: the live Environment it reads is better
/// evidence than that record.
///
/// #5122: `expected_version` is the release of `installer_path`. Where a
/// per-Machine product of it is installed already, the run is told to put that
/// product's older files right (`held_files::finishes`): a held `roomlerd.exe` an
/// earlier run could not replace. The retry after a wedge names none
/// (`post_install::retry_killed_installer`).
#[cfg(target_os = "windows")]
pub fn spawn_installer_as_flavour(
    installer_path: &std::path::Path,
    flavour: WindowsInstallFlavour,
    expected_version: Option<&str>,
) -> Result<u32> {
    let mut properties = preserve_system_context_property(flavour);
    let finishing = match expected_version {
        Some(version) if flavour == WindowsInstallFlavour::PerMachine => {
            crate::held_files::finishes(version)?
        }
        _ => false,
    };
    if finishing {
        let (name, value) = crate::held_files::FINISH_PROPERTY;
        properties.push((name.to_string(), value.to_string()));
    }
    let props_ref: Vec<(&str, &str)> = properties
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let spawned = spawn_installer_for_flavour_with_properties(installer_path, flavour, &props_ref);
    if finishing && spawned.is_err() {
        crate::held_files::never_began();
    }
    spawned
}

/// rc.56: read the current SCM Environment block. If the perMachine
/// service has `ROOMLERD_ENABLE_SYSTEM_SWAP=1` set, return
/// `vec![("ENABLE_SYSTEM_CONTEXT", "1")]` so the auto-update msiexec
/// invocation re-asserts the env var via the WiX `EnableSystemContext`
/// CA instead of stripping it via `DisableSystemContext`.
///
/// Thin wrapper around [`preserve_system_context_property_for`], which
/// makes the SCM read only for a perMachine install (#3889); the helper
/// is unit-tested against synthetic reads without an SCM dependency.
#[cfg(target_os = "windows")]
fn preserve_system_context_property(flavour: WindowsInstallFlavour) -> Vec<(String, String)> {
    preserve_system_context_property_for(flavour, || {
        crate::win_service::environment::read_service_env_var("ROOMLERD_ENABLE_SYSTEM_SWAP")
            .map_err(|e| format!("{e}"))
    })
}

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
fn preserve_system_context_property(_flavour: WindowsInstallFlavour) -> Vec<(String, String)> {
    Vec::new()
}

/// rc.56 pure decision logic. Split from the SCM read so the rules
/// are unit-testable without mocking the registry.
///
/// #3889 — the flavour comes FIRST: `read_service_env` is called only for
/// a PerMachine install. A perUser install registers no service, so the
/// read could only fail, and its WARN named a SystemContext that install
/// cannot have, on every perUser self-update.
///
/// Returns `vec![("ENABLE_SYSTEM_CONTEXT", "1")]` iff:
///   * flavour is PerMachine (perUser installs have no SCM service)
///   * the read answers Ok(Some("1")) — the SCM block has the swap on
///
/// All other paths return an empty vec (pass nothing to msiexec):
///   * PerUser flavour: no read, and no log line
///   * env var absent (plain perMachine install — DisableSystemContext
///     is a harmless idempotent no-op)
///   * env var present but != "1" (operator may have set a non-"1"
///     truthy variant the agent's `system_swap_enabled` accepts, but
///     the WiX CA condition compares strictly against the string
///     `"1"`; we follow WiX's strictness here)
///   * SCM read error (best-effort, WARNed; falling back matches pre-rc.56
///     behaviour — `enable-system-context` CLI remains the manual
///     escape hatch)
//
// cfg-gate so the function is only compiled where it's actually
// reachable: on Windows (`preserve_system_context_property` calls it) and
// under `cfg(test)` (the `preserve_system_context_*` and #3889 tests
// exercise it directly without going through the Windows wrapper). Without
// the gate, the Linux clippy job fails with `-D dead_code` because the
// non-Windows `preserve_system_context_property` stub returns early
// and never reaches this helper. Pre-existing master regression
// repro'd in CI run 26375071253; fix landed alongside the
// tunnel-wizard feature so the branch's CI can be green.
#[cfg(any(target_os = "windows", test))]
fn preserve_system_context_property_for(
    flavour: WindowsInstallFlavour,
    read_service_env: impl FnOnce() -> Result<Option<String>, String>,
) -> Vec<(String, String)> {
    if flavour != WindowsInstallFlavour::PerMachine {
        return Vec::new();
    }
    match read_service_env() {
        Ok(Some(v)) if v == "1" => {
            tracing::info!(
                "updater: detected ROOMLERD_ENABLE_SYSTEM_SWAP=1 in service env; \
                 passing ENABLE_SYSTEM_CONTEXT=1 to msiexec to preserve SystemContext mode \
                 across auto-update (rc.56 hotfix)"
            );
            vec![("ENABLE_SYSTEM_CONTEXT".to_string(), "1".to_string())]
        }
        Ok(_) => Vec::new(),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "updater: failed to read SCM env var ROOMLERD_ENABLE_SYSTEM_SWAP; \
                 not passing ENABLE_SYSTEM_CONTEXT to msiexec (auto-update will proceed \
                 but may strip SystemContext if it was enabled)"
            );
            Vec::new()
        }
    }
}

/// Launch the platform installer for a downloaded artefact, using the
/// CALLER-SUPPLIED flavour to choose the elevation path on Windows.
/// Non-Windows ignores the flavour (Linux + macOS don't have perUser /
/// perMachine MSI variants).
///
/// Use this entry point from the install wizard, which already knows
/// the operator-selected flavour from the SPA's radio cards. The
/// auto-updater path stays on [`spawn_installer_inner`] which infers
/// the flavour from the running EXE — correct for self-update because
/// the running EXE IS the install being replaced.
pub fn spawn_installer_for_flavour(
    installer_path: &std::path::Path,
    #[cfg(target_os = "windows")] flavour: WindowsInstallFlavour,
    #[cfg(not(target_os = "windows"))] _flavour: WindowsInstallFlavour,
) -> Result<u32> {
    #[cfg(target_os = "windows")]
    {
        spawn_installer_for_flavour_with_properties(installer_path, flavour, &[])
    }
    #[cfg(not(target_os = "windows"))]
    {
        spawn_installer_for_flavour_inner(installer_path)
    }
}

/// rc.44: variant of [`spawn_installer_for_flavour`] that passes
/// MSI public properties (e.g. `ENABLE_SYSTEM_CONTEXT=1`) to msiexec.
/// Used by the install wizard to drive the WiX
/// `EnableSystemContext` / `DisableSystemContext` deferred custom
/// actions added in rc.44 P2.
///
/// Non-Windows ignores both the flavour and the properties — there's
/// no msiexec on Linux/macOS, so the properties are not surfaceable
/// to the platform installer anyway.
pub fn spawn_installer_for_flavour_with_properties(
    installer_path: &std::path::Path,
    #[cfg(target_os = "windows")] flavour: WindowsInstallFlavour,
    #[cfg(not(target_os = "windows"))] _flavour: WindowsInstallFlavour,
    #[cfg(target_os = "windows")] properties: &[(&str, &str)],
    #[cfg(not(target_os = "windows"))] _properties: &[(&str, &str)],
) -> Result<u32> {
    #[cfg(target_os = "windows")]
    {
        let argv = msiexec_argv_with_properties(installer_path, flavour, properties);
        match flavour {
            WindowsInstallFlavour::PerUser => {
                // /qn silent install; non-elevated msiexec inherits
                // the user token and writes under %LOCALAPPDATA%.
                // #2718 — `/qn` prints nothing, and an inherited copy of our
                // stdio held a caller's pipes for the whole install.
                let mut msiexec = std::process::Command::new(no_wait::windows_tool("msiexec.exe"));
                without_caller_stdio(msiexec.args(&argv));
                let until = Deadline::after(crate::post_install::HELD_WAIT);
                let child = no_wait::spawn_kept(&mut msiexec, until)
                    .context("spawning msiexec (perUser)")?;
                Ok(child.id())
            }
            WindowsInstallFlavour::PerMachine => {
                // Elevate via ShellExecuteExW + verb="runas" so UAC
                // prompts (when caller is non-elevated) AND so msiexec
                // gets the admin token it needs to write under
                // %ProgramFiles%. Field bug 2026-05-10 the field-test host: plain
                // `Command::new("msiexec").args(["/i", path, "/qn"])`
                // silently fails because /qn suppresses the UAC
                // prompt on a perMachine manifest.
                spawn_msiexec_elevated(&argv)
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        spawn_installer_for_flavour_inner(installer_path)
    }
}

/// The ordered `.deb` install commands to try, for a given effective uid.
///
/// Pure so the ordering is unit-testable without spawning anything (same
/// shape as [`msiexec_argv`] on the Windows side).
///
/// * **root** — install directly. No polkit, no sudo, nothing that can
///   prompt. `apt-get` first because it resolves the package's `depends`;
///   `dpkg` as the offline fallback when apt's lists are unusable.
/// * **non-root** — escalate. `pkexec` needs a polkit *authentication
///   agent*, which does NOT exist in a systemd service / headless / WSL
///   context; `sudo -n` needs a passwordless rule. Both routinely fail,
///   which is exactly why the caller must check the exit status.
///
/// The historical bug this replaces: the old code did `pkexec …spawn()`
/// and treated a successful *spawn* as a successful *install*, falling
/// back to `dpkg` only when the pkexec BINARY was missing. On any host
/// with pkexec installed but no polkit agent (every headless box), the
/// spawn succeeded, pkexec died immediately, nothing was installed, and
/// the agent exited anyway — a silent no-op that left field hosts pinned
/// to an old build across many update attempts.
///
/// Every candidate hands dpkg [`tunnel_core::dpkg::OPTIONS`] (#3932): a
/// configuration file the host edited stays as it is, and dpkg asks nothing.
/// `dpkg` takes them before its action, `apt-get` as
/// `-o Dpkg::Options::=<option>`.
#[cfg(any(target_os = "linux", test))]
fn linux_install_candidates(euid: u32, path: &str) -> Vec<(&'static str, Vec<String>)> {
    use tunnel_core::dpkg;
    // apt-get's own arguments, whoever runs it.
    let mut apt: Vec<String> = vec!["install".into(), "-y".into()];
    apt.extend(dpkg::apt_get_args());
    apt.push(path.into());
    if euid == 0 {
        let mut by_dpkg: Vec<String> = dpkg::dpkg_args().collect();
        by_dpkg.extend(["--install", path].map(String::from));
        vec![("apt-get", apt), ("dpkg", by_dpkg)]
    } else {
        let pkexec = [vec!["apt-get".to_string()], apt].concat();
        let sudo = [vec!["-n".to_string()], pkexec.clone()].concat();
        vec![("pkexec", pkexec), ("sudo", sudo)]
    }
}

/// The payload members a tarball MUST carry, relative to its prefix dir.
/// Asserted before anything installed is touched — a truncated download that
/// cleared the size floor must not half-install a host.
#[cfg(target_os = "linux")]
const TARBALL_REQUIRED: &[&str] = &["usr/bin/roomlerd", "usr/bin/roomler"];

/// Units ship in the tarball but are only written when ABSENT. An upgrade
/// must never revert a unit the operator edited — the field host carries a
/// hand-written unit with `ROOMLERD_VIRTUAL_DESKTOP=1`, and silently
/// reverting that would be a data-loss-class bug. A package manager does not
/// clobber modified conffiles either.
#[cfg(target_os = "linux")]
const TARBALL_INSTALL_IF_ABSENT: &[&str] = &[
    "usr/lib/systemd/system/roomlerd.service",
    "usr/lib/systemd/user/roomler.service",
    // FR-96 — the update half of a per-user install.
    "usr/lib/systemd/system/roomler-update.service",
    "usr/lib/systemd/system/roomler-update.timer",
    "usr/lib/systemd/system/roomler-update.path",
    // RETIRED-NAME-ANCHOR: a path INSIDE the shipped .deb; moving it needs the
    // package layout to move with it. docs/fr/FR-21
    "usr/share/doc/roomler-agent/README.Debian",
];

/// Install the universal tarball — the path for hosts with no dpkg/apt.
///
/// Extract to a staging dir, verify the payload, then move each file into
/// place. Replacing a RUNNING executable is safe on Linux when done by
/// rename-over: the running process keeps its inode and only new execs see
/// the new file. That is what dpkg does, and why the .deb path has always
/// been able to replace a live `/usr/bin/roomlerd`.
///
/// Returns a pid to match `run_linux_install_candidates`' contract; the work
/// is synchronous, so it reports our own.
#[cfg(target_os = "linux")]
fn install_tarball_linux(euid: u32, tarball: &std::path::Path) -> Result<u32> {
    use std::path::Path;

    if euid != 0 {
        // Unlike the .deb path there is no pkexec/sudo helper to delegate to:
        // extracting into /usr needs the privilege directly. Say so plainly
        // rather than failing deep inside a copy.
        bail!(
            "the tarball install needs root (euid {euid}); run the daemon as a \
             system service, or install {} manually",
            tarball.display()
        );
    }

    let stage = tarball.with_extension("stage");
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage).context("creating the staging dir")?;

    let st = std::process::Command::new("tar")
        .arg("-xzf")
        .arg(tarball)
        .arg("-C")
        .arg(&stage)
        .status()
        .context("spawning tar (is it installed?)")?;
    if !st.success() {
        bail!(
            "tar exited {:?} extracting {}",
            st.code(),
            tarball.display()
        );
    }

    // The archive carries a single versioned prefix dir.
    let prefix = std::fs::read_dir(&stage)
        .context("reading the staging dir")?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .with_context(|| format!("{} contained no payload dir", tarball.display()))?;

    for rel in TARBALL_REQUIRED {
        let src = prefix.join(rel);
        if !src.is_file() {
            bail!(
                "tarball is missing {rel} — refusing to install a partial payload \
                 from {}",
                tarball.display()
            );
        }
    }

    let place = |rel: &str, only_if_absent: bool| -> Result<bool> {
        let src = prefix.join(rel);
        if !src.is_file() {
            return Ok(false);
        }
        let dst = Path::new("/").join(rel);
        if only_if_absent && dst.exists() {
            tracing::info!(path = %dst.display(), "update: keeping the existing file");
            return Ok(false);
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        // Stage beside the target so the rename is same-filesystem (atomic),
        // then swap. Copy-then-rename, never write-in-place: a partial write
        // over a live binary would brick the host.
        let tmp = dst.with_extension("new");
        std::fs::copy(&src, &tmp).with_context(|| format!("copying {rel}"))?;
        let mode = std::fs::metadata(&src)?.permissions();
        std::fs::set_permissions(&tmp, mode).with_context(|| format!("chmod {rel}"))?;
        // Keep the outgoing binary for the rollback path.
        if dst.exists() && rel.starts_with("usr/bin/") {
            let _ = std::fs::rename(&dst, dst.with_extension("prev"));
        }
        std::fs::rename(&tmp, &dst).with_context(|| format!("installing {rel}"))?;
        Ok(true)
    };

    let mut installed = 0usize;
    for rel in TARBALL_REQUIRED {
        if place(rel, false)? {
            installed += 1;
        }
    }
    // Bundled libs are discovered, not enumerated: the set differs per arch
    // (FFmpeg + libvpx on x86_64, libvpx alone on aarch64) and shrinks as
    // linkage is trimmed.
    // RETIRED-NAME-ANCHOR: RPATH-bound — the binary resolves its bundled FFmpeg from
    // this directory, so the name cannot move without relinking. docs/fr/FR-21
    let libdir = prefix.join("usr/lib/roomler-agent");
    if libdir.is_dir() {
        for entry in std::fs::read_dir(&libdir).context("reading the bundled libs")? {
            let entry = entry?;
            if entry.path().is_file() {
                let rel = format!(
                    // RETIRED-NAME-ANCHOR(2): the bundled-library directory is
                    // baked into the binary as an RPATH. It cannot move without
                    // a relink, so the updater must stage into the same name.
                    "usr/lib/roomler-agent/{}",
                    entry.file_name().to_string_lossy()
                );
                if place(&rel, false)? {
                    installed += 1;
                }
            }
        }
    }
    for rel in TARBALL_INSTALL_IF_ABSENT {
        if place(rel, true)? {
            installed += 1;
        }
    }

    let _ = std::fs::remove_dir_all(&stage);
    tracing::info!(
        installed,
        tarball = %tarball.display(),
        "update install: tarball installed"
    );
    Ok(std::process::id())
}

/// Run [`linux_install_candidates`] in order and return the pid of the
/// first one that exits 0.
///
/// Deliberately WAITS on each child instead of firing and forgetting:
/// dpkg replacing a running `/usr/bin/roomlerd` is safe on Linux (it
/// unlinks and recreates) and takes seconds, and waiting is the only way
/// to know the install actually happened. The returned pid belongs to an
/// already-exited process, which is what the post-install watcher expects
/// on Unix anyway: `wait_pid_unix` reads `ESRCH`, reports `Exited(0)`, and
/// `verify_new_binary` re-runs `--version` — now a truthful check, because
/// the install really did finish before we got here.
///
/// Every candidate failing is a hard `Err`, so `run_periodic`'s existing
/// "installer spawn failed; will retry next cycle" branch keeps the
/// daemon ALIVE rather than exiting into a pointless restart.
///
/// Each candidate reads its own `/dev/null` (#3932), never the daemon's
/// stdin, which is a person's terminal for a daemon or a `roomlerd
/// self-update` started by hand: no install takes an answer from there.
#[cfg(target_os = "linux")]
fn run_linux_install_candidates(euid: u32, path: &str) -> Result<u32> {
    let mut attempts: Vec<String> = Vec::new();
    let mut refused = false;
    for (bin, args) in linux_install_candidates(euid, path) {
        let mut cmd = std::process::Command::new(bin);
        cmd.args(&args);
        // The installer may outlive this daemon: it keeps our stdout and
        // stderr and nothing else of ours, and reads its own /dev/null.
        cmd.stdin(std::process::Stdio::null());
        tunnel_core::child::inherit_only_stdio(&mut cmd);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!(bin, error = %e, "update install: candidate not spawnable");
                attempts.push(format!("{bin}: not spawnable ({e})"));
                continue;
            }
        };
        let pid = child.id();
        match child.wait() {
            Ok(st) if st.success() => {
                tracing::info!(bin, euid, "update install: package installed");
                return Ok(pid);
            }
            Ok(st) => {
                // pkexec exits 127 when it cannot find an authentication
                // agent — the headless case that used to pass silently.
                tracing::warn!(bin, code = st.code(), "update install: candidate failed");
                attempts.push(format!("{bin}: exit {:?}", st.code()));
                refused |= crate::held_release::dpkg_refused(euid, bin, st.code());
            }
            Err(e) => {
                tracing::warn!(bin, error = %e, "update install: wait failed");
                attempts.push(format!("{bin}: wait failed ({e})"));
            }
        }
    }
    let why = format!(
        "no usable way to install the .deb as uid {euid} (tried {}). \
         Run the daemon as root via the packaged `roomlerd.service` system \
         unit, or install manually: sudo dpkg -i {path}",
        attempts.join("; ")
    );
    if refused {
        return Err(crate::held_release::PackageRefused(why).into());
    }
    bail!(why)
}

/// Linux + macOS spawn body shared between
/// [`spawn_installer_inner`] and [`spawn_installer_for_flavour`].
/// Flavour is irrelevant outside Windows.
#[cfg(not(target_os = "windows"))]
fn spawn_installer_for_flavour_inner(installer_path: &std::path::Path) -> Result<u32> {
    #[cfg(target_os = "linux")]
    {
        let path_str = installer_path.to_string_lossy().into_owned();
        // SAFETY: `geteuid` is always-succeeding and takes no arguments.
        let euid = unsafe { libc::geteuid() };
        let result = if path_str.ends_with(".tar.gz") {
            install_tarball_linux(euid, installer_path)
        } else {
            run_linux_install_candidates(euid, &path_str)
        };
        // FR-96 review — the installer file has now been consumed (apt/dpkg
        // read it, the tarball was extracted and placed), and on Linux no
        // watcher ever re-runs it (that path is Windows-only, post_install.rs).
        // Remove our private per-download staging dir — ours alone, guarded by
        // the prefix so a wizard-supplied path outside temp_dir() is untouched.
        // Without this a fresh mkdtemp dir per download would accrete in /tmp.
        discard_staging(installer_path);
        result
    }
    #[cfg(target_os = "macos")]
    {
        let path_str = installer_path.to_string_lossy().into_owned();

        // `installer -target /` writes /Library and /usr/local, so it REFUSES
        // to run as anyone but root — "Must be run as root to install this
        // package" — and exits immediately.
        //
        // Checking first is not defensive politeness. `Command::spawn`
        // SUCCEEDS here regardless, because the process really does start; it
        // is the installer that then fails. So without this check the agent
        // reads a guaranteed failure as a successful handoff and exits 0 —
        // and the LaunchAgent's `KeepAlive{SuccessfulExit=false}` deliberately
        // does NOT restart a clean exit. The two behaviours are individually
        // right and together they take the device off the network until a
        // human intervenes.
        //
        // Field-hit 2026-08-25: a per-user agent attempting rc.467 -> rc.468
        // put a MacBook offline for ~25 minutes. `/var/log/install.log` had no
        // entry at all, because the installer never got far enough to log one
        // — which is also why it looked like a mysterious "failed handoff"
        // rather than a permission error.
        //
        // The per-user half legitimately CANNOT self-update on macOS: the pkg
        // is a system install. Returning Err routes into the caller's existing
        // failure path, which logs, raises the operator sentinel, and keeps
        // running on the current version — the correct outcome for an agent
        // that cannot update. On a two-half install the ROOT daemon updates
        // the shared bundle, so the host still moves forward.
        let euid = unsafe { libc::geteuid() };
        // RETIRED-NAME-ANCHOR(21): the pre-P4b /Applications/roomler-agent.app path
        // this sweep still has to name, plus the .app bundle itself, which keys the
        // TCC grants and stays frozen until P5b. The macOS LOG path is no longer
        // among them — FR-46 P5a moved it to /var/log/roomler. docs/fr/FR-46
        if euid != 0 {
            bail!(
                "refusing to self-update: `installer -target /` requires root, but this \
                 daemon runs as uid {euid} (the per-user LaunchAgent). Exiting here would \
                 take the daemon offline without installing anything. Updates on macOS are \
                 owned by the root update helper (com.roomler.update) — wake it with \
                 `touch {MACOS_UPDATE_TRIGGER}` and watch /var/log/roomler/update.log, \
                 or install by hand: `sudo installer -pkg <pkg> -target /`."
            );
        }

        // `-target /`, NOT `CurrentUserHomeDirectory`.
        //
        // RETIRED-NAME-ANCHOR(3): the PRE-P4b /Applications bundle, swept on upgrade.
        // Without the old name the vacated .app is orphaned forever. docs/fr/FR-21
        // The pkg's payload is absolute: /Applications/roomler-agent.app plus
        // /usr/local/bin/roomler, and BOTH launchd plists name the bundle path
        // literally. A home-directory install relocates the payload under
        // ~/Applications, so the update "succeeds" and launchd keeps starting
        // the OLD binary at the path it still points to — an update that
        // silently does nothing, on the one platform whose grants are keyed to
        // the binary. `/` is also what scripts/install.sh uses, so the update
        // path and the install path finally agree.
        let mut cmd = std::process::Command::new("installer");
        cmd.args(["-pkg", &path_str, "-target", "/"]);
        // The installer outlives this daemon, and a session of its that asked for the
        // update (#5457): it keeps its stdio and nothing else of ours.
        crate::session_stop::in_its_own_session(tunnel_core::child::inherit_only_stdio(&mut cmd));
        let child = cmd.spawn().context("spawning installer(8)")?;
        Ok(child.id())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        bail!(
            "self-update spawn is not implemented on this platform ({:?})",
            installer_path
        )
    }
}

/// Launch msiexec with UAC elevation via `ShellExecuteExW` + verb=
/// "runas". This is the perMachine path: the MSI's perMachine manifest
/// requires admin rights, the Scheduled-Task / interactive-shell caller
/// holds only a Limited token, so the OS must prompt for consent
/// before msiexec gets a privileged token.
///
/// Returns the spawned msiexec's PID for the post-install watcher.
/// Returns `Err` when UAC was declined OR no interactive session is
/// present to display the dialog — the caller surfaces this to the
/// operator (CLI: stderr message; service mode: log + retry next
/// cycle).
#[cfg(target_os = "windows")]
pub fn spawn_msiexec_elevated(argv: &[String]) -> Result<u32> {
    spawn_elevated(
        &no_wait::windows_tool("msiexec.exe").display().to_string(),
        argv,
    )
    .map_err(|e| e.context("elevated msiexec — install not started"))
}

/// FR-104 — [`spawn_msiexec_elevated`] for any program: `ShellExecuteExW`
/// with the `runas` verb, so Windows shows its administrator prompt, and the
/// PID of the elevated process. The setup wizard runs `roomlerd anchor
/// create` this way after it enrolls a machine-wide install: the anchor's
/// POST, and the SYSTEM service's credential it returns, must stay inside an
/// elevated process (FR-94 §4).
///
/// ⚠️ Arguments are joined with spaces; one that contains a space is quoted.
/// An argument containing a `"` is not escaped, so none may (paths, origins,
/// ids and JWTs never do).
///
/// ⚠️ `file` is a full path; anything else is refused. The shell looks for a
/// bare name in the current directory first, and a wizard started from the
/// person's Downloads sits among whatever a site left there: the prompt would
/// be for that file (FR-129 C).
///
/// It is kept open across the call ([`no_wait::keep`]), a prompt that a person
/// answers included. An error that [`no_wait::comes_from_held`]: another program
/// has it open, and nothing was started.
#[cfg(target_os = "windows")]
pub fn spawn_elevated(file: &str, argv: &[String]) -> Result<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::System::Threading::GetProcessId;
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };

    anyhow::ensure!(
        std::path::Path::new(file).is_absolute(),
        "{file} is not a full path; refusing to ask for administrator rights for it"
    );

    // Build wide-string buffers for ShellExecuteExW. The Win32 API
    // wants null-terminated UTF-16; OsStr::encode_wide returns the
    // codepoints sans terminator so we append a 0.
    fn to_wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
    // ShellExecuteExW takes the args concatenated as a single string with
    // spaces between. Paths are quoted to survive any embedded spaces
    // in the temp-dir / installer name. Other args are bare.
    let parameters = argv
        .iter()
        .map(|a| {
            if a.contains(' ') {
                format!("\"{a}\"")
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let verb_w = to_wide("runas");
    let file_w = to_wide(file);
    let params_w = to_wide(&parameters);

    // SAFETY: SHELLEXECUTEINFOW is a plain POD struct; zero-init is
    // valid. cbSize must match the struct size. All pointer fields
    // outlive the call (locals on the stack live until after
    // ShellExecuteExW returns). hProcess is initialised to NULL and
    // populated by the API on success because SEE_MASK_NOCLOSEPROCESS
    // is set.
    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    sei.lpVerb = verb_w.as_ptr();
    sei.lpFile = file_w.as_ptr();
    sei.lpParameters = params_w.as_ptr();
    sei.nShow = 1; // SW_SHOWNORMAL — harmless under /qn (no UI to draw)

    let until = Deadline::after(crate::post_install::HELD_WAIT);
    let kept = no_wait::keep_program(file.as_ref(), until)
        .with_context(|| format!("{file} was not started"))?;
    // SAFETY: all required fields populated above; passing a valid
    // pointer to a stack-allocated struct.
    let ok = unsafe { ShellExecuteExW(&mut sei) };
    // Before the handles close, which can change it.
    let err = unsafe { GetLastError() };
    drop(kept);
    if ok == 0 {
        // ERROR_CANCELLED = 1223 is the UAC-declined code. Other
        // errors (file not found, etc.) surface as "elevation
        // failed (err N)" — operator can paste into the issue.
        if err == 1223 {
            bail!("the administrator prompt was declined (UAC)");
        }
        bail!("ShellExecuteExW(runas) failed (err {err})");
    }
    if sei.hProcess.is_null() {
        // The API returned success but didn't give us a process
        // handle. Documented behaviour for cases like: no interactive
        // session, the verb didn't actually launch anything, the
        // launched program is already running and DDE-merged into
        // an existing instance. None of those are recoverable here.
        bail!("ShellExecuteExW returned success but no process handle (no interactive session?)");
    }
    // SAFETY: hProcess is a valid HANDLE from a successful
    // SEE_MASK_NOCLOSEPROCESS call. We MUST CloseHandle after
    // GetProcessId; the OS would otherwise leak the kernel object
    // for the elevated process until the agent itself exits.
    let pid = unsafe { GetProcessId(sei.hProcess) };
    unsafe { CloseHandle(sei.hProcess) };
    if pid == 0 {
        bail!("GetProcessId on the elevated {file} returned 0");
    }
    Ok(pid)
}

/// The real install path, when `exe` is the outgoing binary the installer
/// has just renamed aside.
///
/// The Unix tarball installer keeps the previous image for rollback with
/// `rename(dst, dst.with_extension("prev"))`, and only *then* is the watcher
/// spawned — so `current_exe()` resolves through `/proc/self/exe` to
/// `<name>.prev`, the OLD binary. A watcher that verifies its own path
/// therefore reads the pre-update version and reports a mismatch for a
/// perfectly good install.
///
/// Stripping the suffix is the exact inverse of the rename above, so the two
/// cannot drift apart without this function's test failing.
///
/// Returns `None` when `exe` is not a `.prev` path — there is then nothing to
/// correct and the caller keeps its existing behaviour.
#[cfg(not(target_os = "windows"))]
fn install_path_before_rename(exe: &std::path::Path) -> Option<PathBuf> {
    if exe.extension().and_then(|e| e.to_str()) != Some("prev") {
        return None;
    }
    Some(exe.with_extension(""))
}

/// Recover the real path when `/proc/self/exe` has picked up Linux's
/// `" (deleted)"` marker.
///
/// ⚠️ This is why the `.deb` path has never had a post-install watcher. `apt`
/// replaces `/usr/bin/roomlerd`, which unlinks the running image, so from that
/// moment `current_exe()` reads `/usr/bin/roomlerd (deleted)` — a path that does
/// not exist. `Command::spawn` on it fails ENOENT and the watcher is never born.
/// Field-measured 2026-09-06: **21 `post-install watcher spawn failed` in 7 days
/// and zero `post-install watcher started`**, with `last-install.json` frozen
/// since August on every host on that path.
///
/// The marker is appended by the kernel to the readlink result, so stripping it
/// is the exact inverse and the two cannot drift.
///
/// Returns `None` when there is no marker to strip — the caller then keeps the
/// path it already had.
#[cfg(not(target_os = "windows"))]
pub(crate) fn strip_deleted_suffix(exe: &std::path::Path) -> Option<PathBuf> {
    const MARKER: &str = " (deleted)";
    let s = exe.to_str()?;
    let stripped = s.strip_suffix(MARKER)?;
    if stripped.is_empty() {
        return None;
    }
    Some(PathBuf::from(stripped))
}

/// #2718 — a process the updater leaves running (the post-install watcher,
/// a perUser msiexec) gets none of its caller's stdio. One that outlives its
/// caller and holds a copy of the caller's stdout keeps the caller's reader
/// from ever seeing EOF. Under `roomler exec … self-update` that reader is
/// the worker's: the exec hung, and a service stop during the update found
/// the worker's runtime drop waiting on it, so the worker overran its 8 s
/// stop budget into a terminate. That happened on every exec-driven update
/// (NEO16: 0.4.169, 0.4.172, 0.4.174); the updates its own updater ran
/// exited in ~1 s.
///
/// ⚠️ On Windows nulling the child's std handles is not enough. `Command`
/// creates the child with `bInheritHandles = TRUE`, which passes EVERY
/// inheritable handle of this process. This process's own std handles are
/// inheritable whenever it inherited them (an exec'd `self-update` did), so
/// the child got a copy of our stdout anyway: measured, EOF still waited the
/// full 5 s in the test below. Their inherit flag is cleared first, which
/// costs no later child anything: `Stdio::inherit` hands a child a fresh
/// inheritable duplicate.
fn without_caller_stdio(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(target_os = "windows")]
    stop_own_std_handles_inheriting();
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
}

/// Clear `HANDLE_FLAG_INHERIT` on this process's stdin/stdout/stderr
/// ([`without_caller_stdio`]). Best effort: a console handle may refuse, and
/// nothing is lost when it does.
#[cfg(target_os = "windows")]
fn stop_own_std_handles_inheriting() {
    use windows_sys::Win32::Foundation::{
        HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: `GetStdHandle` takes a constant and returns this process's
        // own handle, or null / INVALID_HANDLE_VALUE when there is none;
        // `SetHandleInformation` changes only that handle's inherit flag.
        let h = unsafe { GetStdHandle(id) };
        if !h.is_null() && h != INVALID_HANDLE_VALUE {
            unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) };
        }
    }
}

/// What the post-install watcher is started from.
#[derive(Debug)]
struct WatcherProgram {
    /// The installed daemon's own file.
    exe: PathBuf,
    /// The file to start: a staged copy of `exe`, or `exe` itself.
    launch: PathBuf,
    /// Whether `launch` is the copy.
    staged: bool,
    /// The file it is made from that another program had open past the
    /// deadline: there is no copy then.
    #[cfg(target_os = "windows")]
    held: Option<anyhow::Error>,
}

impl WatcherProgram {
    /// The installed daemon itself.
    fn unstaged(own_exe: std::io::Result<PathBuf>) -> Result<Self> {
        let exe = own_exe.context("locating own exe for watcher spawn")?;
        Ok(Self {
            launch: exe.clone(),
            exe,
            staged: false,
            #[cfg(target_os = "windows")]
            held: None,
        })
    }
}

/// The watcher's program, made before the install begins. The outer error is
/// [`NotBegun`], where `when_held` puts the install off. The inner one is a
/// watcher that cannot be started and stops no install.
///
/// Windows: launch the watcher from a staged COPY so it doesn't
/// hold the install-dir image — RestartManager shuts down every
/// manageable process holding a file the MSI replaces, and a
/// watcher killed at install start defends nothing (field
/// forensic 2026-08-21: last-install.json frozen at InProgress,
/// watcher born 02:54:11, RM app-shutdown 02:54:12). Unix package
/// managers replace files without stopping readers, so the
/// in-place spawn stays correct there.
#[cfg(target_os = "windows")]
fn watcher_before_the_install(
    own_exe: std::io::Result<PathBuf>,
    installer_path: &std::path::Path,
    when_held: WhenHeld,
) -> Result<Result<WatcherProgram>> {
    let until = Deadline::after(crate::post_install::HELD_WAIT);
    let mut program =
        WatcherProgram::unstaged(own_exe).map(|p| stage_watcher_exe(&p.exe, installer_path, until));
    if let Ok(program) = &mut program
        && let Some(held) = program.held.take()
    {
        if when_held == WhenHeld::PutOff {
            // The next check downloads into a folder of its own, so the copy
            // that was begun here goes with this one.
            discard_download(installer_path);
            return Err(held.context(NotBegun));
        }
        tracing::warn!(
            error = format!("{held:#}"),
            "another program has a file open that the post-install watcher's copy is made from; \
             the install goes on without the copy"
        );
    }
    Ok(program)
}

/// `files`, every one that an update opens or replaces, open until its installer
/// has started: until then nobody takes one. Where another program has one, the
/// update is put off ([`NotBegun`]).
#[cfg(target_os = "windows")]
fn keep_for_an_update(
    files: &[PathBuf],
    installer_path: &std::path::Path,
) -> Result<Vec<no_wait::Kept>> {
    keep_all(files).map_err(|(file, e)| {
        // As for the watcher's copy: the next check downloads again.
        discard_download(installer_path);
        anyhow::Error::from(e)
            .context(file.display().to_string())
            .context(NotBegun)
    })
}

/// The program that installs the package, open until it has started. Where
/// another program has it, an update is put off ([`NotBegun`]); a rollback goes
/// on, and its start asks once more.
#[cfg(target_os = "windows")]
fn keep_what_installs(
    program: &std::path::Path,
    installer_path: &std::path::Path,
    when_held: WhenHeld,
) -> Result<Option<no_wait::Kept>> {
    let until = Deadline::after(crate::post_install::HELD_WAIT);
    match no_wait::keep_program(program.as_os_str(), until) {
        Ok(kept) => Ok(Some(kept)),
        Err(e) if when_held == WhenHeld::PutOff => {
            discard_download(installer_path);
            Err(anyhow::Error::from(e)
                .context(program.display().to_string())
                .context(NotBegun))
        }
        Err(e) => {
            tracing::warn!(
                program = %program.display(), error = %e,
                "another program has the program open that installs the package; its start asks \
                 for it once more"
            );
            Ok(None)
        }
    }
}

fn spawn_watcher(
    spawned: InstallerSpawn,
    installer_path: &std::path::Path,
    expected_version: &str,
    service_before: Option<&str>,
    program: WatcherProgram,
) -> Result<()> {
    let installer_pid = spawned.pid;
    let WatcherProgram {
        exe,
        launch,
        staged,
        ..
    } = program;
    // The image we are about to re-exec may have been replaced by the install
    // that just ran. Recover the real path, and refuse rather than hand
    // `Command` something that is not there — an ENOENT here is silent apart
    // from one context-less WARN, which is how this went unnoticed for months.
    #[cfg(not(target_os = "windows"))]
    let launch = match strip_deleted_suffix(&launch) {
        Some(real) if real.is_file() => {
            tracing::info!(
                was = %launch.display(),
                now = %real.display(),
                "watcher exe was replaced by the install; using the new image"
            );
            real
        }
        _ => launch,
    };
    #[cfg(not(target_os = "windows"))]
    if !launch.is_file() {
        anyhow::bail!(
            "watcher exe {} does not exist (the install replaced it and the path              could not be recovered)",
            launch.display()
        );
    }
    let mut cmd = std::process::Command::new(&launch);
    cmd.arg("post-install-watch")
        .arg("--installer-pid")
        .arg(installer_pid.to_string())
        .arg("--installer-path")
        .arg(installer_path)
        .arg("--expected-version")
        .arg(expected_version);
    if spawned.already_exited {
        cmd.arg("--installer-already-exited");
    }
    if staged {
        // The copy's own path misclassifies flavour (%TEMP% →
        // PerUser) and probes the wrong binary; hand it the real
        // install path explicitly.
        cmd.arg("--origin-exe").arg(&exe);
    }
    // Unix has the SAME problem for a different reason (#1206): the tarball
    // installer renames the outgoing binary to `<name>.prev` BEFORE spawning
    // the watcher, so the watcher's own path is the old image. Without this
    // the verdict is always `SucceededUnverified` — which is worse than
    // useless, because a genuinely broken install then looks exactly like a
    // healthy one.
    #[cfg(not(target_os = "windows"))]
    if let Some(origin) = install_path_before_rename(&exe).filter(|_| !staged) {
        cmd.arg("--origin-exe").arg(&origin);
    }
    // #2718 — the watcher outlives whoever ran this (by ~30 s). It logs to its
    // file; nothing reads its stdio.
    without_caller_stdio(&mut cmd);
    // #5098 — what the service was before the installer started.
    #[cfg(target_os = "windows")]
    crate::post_install::missing_service::hand_over(&mut cmd, service_before);
    #[cfg(not(target_os = "windows"))]
    let _ = service_before;
    // #5362 — and which process this is. Only a copy of this very program is told:
    // the installed file can be another release's by now, which would not know it.
    #[cfg(target_os = "windows")]
    if staged {
        crate::post_install::starter::hand_over(&mut cmd);
    }
    // ...and it keeps nothing else of ours either, nor a place in the session it began in (#5457).
    #[cfg(unix)]
    crate::session_stop::in_its_own_session(tunnel_core::child::inherit_only_stdio(&mut cmd));
    // #4302 — nor our console: it gets one of its own ([`watcher_creation_flags`]).
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(watcher_creation_flags());
    }
    // The file that is started is the one kept: `launch` is a full path.
    #[cfg(target_os = "windows")]
    let kept = no_wait::keep(
        &launch,
        no_wait::Use::Start,
        Deadline::after(crate::post_install::HELD_WAIT),
    )
    .with_context(|| format!("{} was not started", launch.display()))?;
    let child = cmd.spawn();
    #[cfg(target_os = "windows")]
    drop(kept);
    let _child = child.context("spawning post-install-watch subprocess")?;
    tracing::info!(
        watcher_exe = %launch.display(),
        staged,
        "post-install watcher spawned"
    );
    // We deliberately don't capture the Child — when the parent
    // agent exits, the watcher is reparented to init/explorer
    // (Unix) / orphaned (Windows, where there's no init). Either
    // way it runs to completion on its own.
    Ok(())
}

/// #4302 — the watcher's creation flags on Windows: a console of its own, with
/// no window. With no flag a console program shares the console of the process
/// that started it, so the watcher was in the old worker's console, and a
/// control event sent to that console reaches every process in it. Not
/// `DETACHED_PROCESS`: with no console at all, a console tool the watcher runs
/// (`taskkill` on a wedge) would open a window of its own on the signed-in
/// desktop. Not a new process group either: that turns Ctrl+C off for the
/// watcher, and Restart Manager must still be able to stop it.
#[cfg(target_os = "windows")]
fn watcher_creation_flags() -> u32 {
    windows_sys::Win32::System::Threading::CREATE_NO_WINDOW
}

/// #4302 — the runtime libraries both MSIs place beside `roomlerd.exe`
/// (`VcRedistCrt`), which are what its import table names besides Windows'
/// own. A staged copy of the EXE gets them beside it too
/// ([`stage_runtime_libs`]), so everything the copy loads sits beside it.
#[cfg(target_os = "windows")]
const WATCHER_RUNTIME_LIBS: [&str; 3] = crate::held_files::LOADED_AT_ITS_START;

/// Whether [`stage_watcher_exe`] places the runtime libraries beside the copy:
/// only in a staging dir of ours ([`is_staging_dir`]), made by this process
/// holding the SYSTEM token ([`create_fresh_protected_dir`]). Anywhere else
/// the copy is staged exactly as before.
#[cfg(target_os = "windows")]
fn may_stage_runtime_libs(staging: &std::path::Path, as_system: bool) -> bool {
    as_system && is_staging_dir(staging)
}

/// Copy each of [`WATCHER_RUNTIME_LIBS`] found beside `exe` into `staging`.
/// A library that is not beside `exe` (a build that does not ship it) is
/// skipped. Returns how many were placed. Best effort: a failed copy is
/// logged, and the watcher still runs. One that another program has open past
/// `until` is the error: what is there then is no copy to start.
#[cfg(target_os = "windows")]
fn stage_runtime_libs(
    exe: &std::path::Path,
    staging: &std::path::Path,
    until: Deadline,
) -> Result<usize> {
    let Some(exe_dir) = exe.parent() else {
        return Ok(0);
    };
    let mut placed = 0;
    for lib in WATCHER_RUNTIME_LIBS {
        let from = exe_dir.join(lib);
        if !from.is_file() {
            continue;
        }
        let kept = keep_to_copy(&from, until)?;
        let copied = std::fs::copy(&from, staging.join(lib));
        drop(kept);
        match copied {
            Ok(_) => placed += 1,
            Err(e) => tracing::warn!(
                error = %e,
                lib,
                "could not place a runtime library beside the staged watcher"
            ),
        }
    }
    Ok(placed)
}

/// `from`, open while it is copied, so that the copy waits for no other program
/// ([`no_wait::keep`]). Not what is copied to: a sharing violation there is an
/// image that runs, and [`stage_watcher_exe`] has a second name for that.
#[cfg(target_os = "windows")]
fn keep_to_copy(from: &std::path::Path, until: Deadline) -> Result<no_wait::Kept> {
    no_wait::keep(from, no_wait::Use::Copy, until)
        .with_context(|| format!("{} was not copied", from.display()))
}

/// Copy the running daemon EXE into the update staging directory
/// (the installer's own directory) and return the path to launch the
/// watcher from, plus whether it IS a staged copy. Fallback chain:
/// fixed name → PID-suffixed name (a previous update's watcher may
/// still be running from the fixed name; copying onto a running
/// image fails with a sharing violation) → the original EXE
/// (pre-fix behaviour — a watcher RestartManager may kill beats no
/// watcher at all).
///
/// #4302 — in a staging dir of ours ([`may_stage_runtime_libs`]) the copy
/// gets its runtime libraries beside it ([`stage_runtime_libs`]).
///
/// What another program has open past `until`, one deadline for all of it, is
/// not copied and is in [`WatcherProgram::held`]. A copy without one of its
/// libraries might not start, so there is none then, and the original EXE it is.
///
/// The name deliberately avoids the "install"/"setup"/"update"/
/// "patch" substrings (Windows UAC's installer-detection heuristic
/// auto-elevates EXEs matching them — the P4 lib-naming rule).
#[cfg(target_os = "windows")]
fn stage_watcher_exe(
    exe: &std::path::Path,
    installer_path: &std::path::Path,
    until: Deadline,
) -> WatcherProgram {
    let with_libs = installer_path
        .parent()
        .is_some_and(|dir| may_stage_runtime_libs(dir, running_as_system()));
    stage_watcher_exe_with(exe, installer_path, with_libs, until)
}

/// [`stage_watcher_exe`] with the runtime-library decision made by the caller.
#[cfg(target_os = "windows")]
fn stage_watcher_exe_with(
    exe: &std::path::Path,
    installer_path: &std::path::Path,
    with_libs: bool,
    until: Deadline,
) -> WatcherProgram {
    let unstaged = |held| WatcherProgram {
        exe: exe.to_path_buf(),
        launch: exe.to_path_buf(),
        staged: false,
        held,
    };
    let Some(staging) = installer_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    else {
        return unstaged(None);
    };
    let kept = match keep_to_copy(exe, until) {
        Ok(kept) => kept,
        Err(e) => return unstaged(Some(e)),
    };
    let fixed = staging.join("roomlerd-watch.exe");
    let staged = match std::fs::copy(exe, &fixed) {
        Ok(_) => Some(fixed),
        Err(e) => {
            tracing::debug!(error = %e, dest = %fixed.display(), "watcher stage copy (fixed name) failed; trying pid-suffixed name");
            let suffixed = staging.join(format!("roomlerd-watch-{}.exe", std::process::id()));
            match std::fs::copy(exe, &suffixed) {
                Ok(_) => Some(suffixed),
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "staging watcher copy failed; spawning watcher from the install-dir EXE \
                         (RestartManager may shut it down mid-install)"
                    );
                    None
                }
            }
        }
    };
    drop(kept);
    let Some(copy) = staged else {
        return unstaged(None);
    };
    if with_libs {
        match stage_runtime_libs(exe, staging, until) {
            Ok(placed) => {
                tracing::info!(placed, "runtime libraries placed beside the staged watcher");
            }
            Err(e) => return unstaged(Some(e)),
        }
    }
    WatcherProgram {
        exe: exe.to_path_buf(),
        launch: copy,
        staged: true,
        held: None,
    }
}

/// Resolve the effective update-check cadence for this run. Order:
///
/// 1. `ROOMLERD_UPDATE_INTERVAL_H` env var (parses an unsigned
///    integer count of hours; non-positive or non-numeric is ignored
///    so a typo can't accidentally disable updates).
/// 2. `update_check_interval_h` field on `AgentConfig`, if set.
/// 3. Built-in [`CHECK_INTERVAL`] (4 h).
///
/// Logged at startup for operator transparency. Pure resolver lives
/// in [`resolve_check_interval_with`] so tests don't have to mutate
/// process env (which races between parallel test runs).
pub fn resolve_check_interval(cfg: &crate::config::AgentConfig) -> Duration {
    let env_val = node_env("UPDATE_INTERVAL_H");
    resolve_check_interval_with(env_val.as_deref(), cfg.update_check_interval_h)
}

/// Pure cadence resolver. Mirrors the precedence documented on
/// [`resolve_check_interval`]; `env_value` is whatever the env var
/// would have parsed to (caller's responsibility), `cfg_value` is
/// the config-file field. Both default-to-fall-through on invalid
/// input so a typo in either layer can't disable updates.
pub(crate) fn resolve_check_interval_with(
    env_value: Option<&str>,
    cfg_value: Option<u32>,
) -> Duration {
    if let Some(s) = env_value
        && let Ok(h) = s.trim().parse::<u32>()
        && h > 0
    {
        return Duration::from_secs(u64::from(h) * 3600);
    }
    if let Some(h) = cfg_value
        && h > 0
    {
        return Duration::from_secs(u64::from(h) * 3600);
    }
    CHECK_INTERVAL
}

/// S1a — process-wide update trigger. The WS handler (`rc:agent.update`)
/// calls [`request_update_now`], and the signalling loop calls
/// [`request_update_recheck`] when its control socket comes back after a long
/// outage; the periodic loop consumes the channel. A `OnceLock` (not a
/// threaded parameter) so the signaling stack's signatures stay untouched —
/// one updater per process makes the singleton honest.
static UPDATE_TRIGGER: std::sync::OnceLock<tokio::sync::mpsc::Sender<UpdateAsk>> =
    std::sync::OnceLock::new();

/// #4245 — who asked for an update cycle out of turn: what the trigger
/// channel carries. Only an operator's push leaves the timer's gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateAsk {
    /// An operator's push (`rc:agent.update`, [`request_update_now`]): its
    /// pin (`None` = the latest release), its deadline and its id
    /// ([`Push`]). It waits for live work until its deadline ([`look_at_push`],
    /// FR-156 P2b); with the switch off it skips the live-work gate, and the
    /// warning names what the update cuts ([`forced_update_warning`]).
    Operator(Push),
    /// The daemon's own recheck when its control socket comes back after a
    /// long outage ([`request_update_recheck`]; `UPDATE_RECHECK_AFTER_DOWN` in
    /// `signaling.rs`): the timer's cycle, run early. It goes through the
    /// same gate, on the same defer budget.
    OutageRecheck,
}

impl UpdateAsk {
    /// The ask as a log line names it: the push by its frame, the recheck by
    /// what started it. A recheck is never called `rc:agent.update`.
    pub fn label(&self) -> &'static str {
        match self {
            UpdateAsk::Operator(_) => "rc:agent.update",
            UpdateAsk::OutageRecheck => "the update recheck after a long control-socket outage",
        }
    }
}

/// FR-151 — who asked this daemon for an update, as its [`AskBook`] keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskedBy {
    /// An operator's push to this daemon's row (`rc:agent.update`), with its
    /// pin, which a Mac's helper ignores: it installs the latest release.
    Operator { pin: Option<String> },
    /// The person this daemon runs as, through "Apply update"
    /// (`tunnel_core::localapi::Request::AskForUpdate`).
    Person,
}

/// FR-151 — one recorded ask: when, on the wall clock, and by whom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedAsk {
    pub at: std::time::SystemTime,
    pub by: AskedBy,
}

/// FR-151 — the newest ask for an update this daemon recorded, which the
/// LocalAPI's `live_work` answers as an age. The Mac's root update helper
/// reads it to tell an operator's push, or the person's own ask, from a plain
/// wake of `com.roomler.update`, whose wake file carries nothing
/// ([`MACOS_UPDATE_TRIGGER`]). Kept in memory only: a daemon that restarts
/// has recorded none.
#[derive(Debug, Default)]
pub struct AskBook(std::sync::Mutex<Option<RecordedAsk>>);

impl AskBook {
    /// Record an ask now.
    pub fn record(&self, by: AskedBy) {
        self.record_at(by, std::time::SystemTime::now());
    }

    /// Record an ask made at `at`.
    pub fn record_at(&self, by: AskedBy, at: std::time::SystemTime) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(RecordedAsk { at, by });
    }

    /// The newest ask recorded.
    pub fn newest(&self) -> Option<RecordedAsk> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Whole seconds since the newest ask, as of `now`. `None` when none was
    /// recorded, or when it reads as made after `now` (the clock went back):
    /// such an ask is never fresh.
    pub fn age_secs(&self, now: std::time::SystemTime) -> Option<u64> {
        let newest = self.newest()?;
        now.duration_since(newest.at).ok().map(|age| age.as_secs())
    }
}

/// FR-151 — this process's [`AskBook`], which the trigger forwarder writes
/// and the LocalAPI reads.
pub fn ask_book() -> std::sync::Arc<AskBook> {
    static BOOK: std::sync::OnceLock<std::sync::Arc<AskBook>> = std::sync::OnceLock::new();
    BOOK.get_or_init(Default::default).clone()
}

/// Create the update trigger channel and register its sender — for a daemon
/// whose updater will run. Called once from `run_cmd`; the receiver goes to
/// [`run_periodic`].
///
/// ⚠️ #1689: with auto-update off, NOTHING is installed, so
/// [`request_update_now`] and [`request_update_recheck`] report `false` and
/// their callers say so (the `rc:agent.update` arm warns the push was
/// dropped). Installing it anyway with the receiver merely unused — the doc
/// once promised it would be "simply dropped" — kept that receiver alive for
/// the whole of `run_cmd`: every push queued into a channel nobody reads and
/// reported delivered, while the device stayed where it was.
pub fn install_update_trigger(
    auto_update_enabled: bool,
) -> Option<tokio::sync::mpsc::Receiver<UpdateAsk>> {
    if !auto_update_enabled {
        return None;
    }
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let _ = UPDATE_TRIGGER.set(tx);
    Some(rx)
}

/// FR-67 P7 — what an enrollment's caps say about a pushed `rc:agent.update`
/// (`AgentCaps::update_mode`, stamped by `signaling::stub_caps` at every
/// announcement): `self` when it acts on one, `primary_org` on a secondary
/// enrollment (the `rc:agent.update` arm ignores it there), `off` when
/// auto-update is off (no trigger is installed, so the arm drops it). The
/// trigger is installed in `run_cmd` before any signalling loop starts, so a
/// hello always reads it settled.
pub fn update_mode(is_primary: bool) -> &'static str {
    update_mode_for(is_primary, UPDATE_TRIGGER.get().is_some())
}

/// [`update_mode`] as a pure function of its two facts.
pub(crate) fn update_mode_for(is_primary: bool, takes_triggers: bool) -> &'static str {
    if !is_primary {
        "primary_org"
    } else if !takes_triggers {
        "off"
    } else {
        "self"
    }
}

/// Whether this device looks for updates by itself, as [`note_updates_itself`] was told.
static UPDATES_ITSELF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// #5132 — note whether this device looks for updates by itself ([`AutoUpdate::On`]): what
/// a person is told about a release that waits promises a check only where one comes.
pub fn note_updates_itself(on: bool) {
    UPDATES_ITSELF.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// [`note_updates_itself`], and yes where nobody noted it.
pub(crate) fn updates_itself() -> bool {
    UPDATES_ITSELF.load(std::sync::atomic::Ordering::Relaxed)
}

/// Request an immediate update cycle (server-pushed `rc:agent.update`): an
/// operator's push, which waits for live work until its deadline. `push` carries
/// its pin (`None` = latest), deadline and id ([`Push::from_frame`]). Returns
/// `false` when nothing is listening (auto-update disabled, trigger not
/// installed) or the small queue is full.
pub fn request_update_now(push: Push) -> bool {
    ask_for_update(UpdateAsk::Operator(push))
}

/// #4245 — request the daemon's own update recheck, when its control socket
/// comes back after a long outage: the periodic cycle, run early, through the
/// live-work gate and on its defer budget. `false` as for
/// [`request_update_now`].
pub fn request_update_recheck() -> bool {
    ask_for_update(UpdateAsk::OutageRecheck)
}

/// Queue `ask` on the trigger channel: `false` with no channel installed, or
/// with its small queue full.
fn ask_for_update(ask: UpdateAsk) -> bool {
    #[cfg(test)]
    if let Some(here) = TRIGGER_HERE.with(|t| t.borrow().clone()) {
        return here.try_send(ask).is_ok();
    }
    match UPDATE_TRIGGER.get() {
        Some(tx) => tx.try_send(ask).is_ok(),
        None => false,
    }
}

#[cfg(test)]
thread_local! {
    /// `Some(sender)` is the trigger channel on this thread, as
    /// `busy::EXEC_RUNS_HERE` is the exec count: a test reads its own asks,
    /// and never installs the process-wide [`UPDATE_TRIGGER`] (see
    /// `a_disabled_updater_reports_a_push_undeliverable`).
    static TRIGGER_HERE: std::cell::RefCell<Option<tokio::sync::mpsc::Sender<UpdateAsk>>> =
        const { std::cell::RefCell::new(None) };
}

/// What came of acting on a check's outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Acted {
    /// Nothing was installed. The next check comes at its time.
    Nothing,
    /// The update to `latest` was put off, and nothing of it was begun.
    PutOff { latest: String },
    /// The installer runs, and this daemon is about to be replaced: the loop ends.
    Installs,
}

/// Act on a check outcome: log, and on `UpdateReady` spawn the
/// installer + signal shutdown. Shared by the periodic and forced paths.
async fn act_on_outcome(
    outcome: CheckOutcome,
    shutdown_tx: &tokio::sync::watch::Sender<bool>,
) -> Acted {
    act_on_outcome_aside(outcome, shutdown_tx, spawn_update_with_watch).await
}

/// [`act_on_outcome_with`] on a thread that nothing else needs: the install's
/// first step copies this daemon's own files, and asks for some seconds for one
/// that another program has open.
async fn act_on_outcome_aside(
    outcome: CheckOutcome,
    shutdown_tx: &tokio::sync::watch::Sender<bool>,
    spawn: impl FnOnce(&std::path::Path, Option<&str>) -> Result<()> + Send + 'static,
) -> Acted {
    let tx = shutdown_tx.clone();
    tokio::task::spawn_blocking(move || act_on_outcome_with(outcome, &tx, spawn))
        .await
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "the step of the update that installs did not end");
            Acted::Nothing
        })
}

/// [`act_on_outcome`] with the installer's spawn handed in, so a test reaches
/// the shutdown an update signals without running an installer (FR-138 AC6).
fn act_on_outcome_with(
    outcome: CheckOutcome,
    shutdown_tx: &tokio::sync::watch::Sender<bool>,
    spawn: impl FnOnce(&std::path::Path, Option<&str>) -> Result<()>,
) -> Acted {
    match outcome {
        CheckOutcome::UpToDate { current, latest } => {
            tracing::info!(current = %current, latest = %latest, "up to date");
            Acted::Nothing
        }
        CheckOutcome::HeldBack {
            current,
            latest,
            why,
        } => {
            tracing::info!(%current, %latest, "update check: {why}");
            Acted::Nothing
        }
        CheckOutcome::WaitsForRestart {
            current,
            installed,
            why,
        } => {
            tracing::info!(%current, %installed, "update check: {why}");
            Acted::Nothing
        }
        CheckOutcome::PutOff {
            current,
            latest,
            why,
        } => {
            tracing::warn!(%current, %latest, "update check: {why}");
            Acted::PutOff { latest }
        }
        CheckOutcome::UpdateReady {
            current,
            latest,
            installer_path,
        } => {
            // A DEBUG build's dry run: it downloads exactly as a real update
            // does, then installs nothing (a debug daemon on a workstation
            // must not replace the packaged one there). Not compiled into a
            // release build.
            #[cfg(debug_assertions)]
            if std::env::var_os("ROOMLERD_UPDATE_DRY_RUN").is_some() {
                tracing::warn!(
                    current = %current,
                    latest = %latest,
                    path = %installer_path.display(),
                    "auto-updater: DRY RUN — would spawn the installer now; nothing installed"
                );
                // FR-96 review — the dry run downloaded but will not install, so
                // nothing else will clean the private staging dir up.
                #[cfg(target_os = "linux")]
                discard_staging(&installer_path);
                return Acted::Nothing;
            }
            tracing::warn!(
                current = %current,
                latest = %latest,
                path = %installer_path.display(),
                "new release available — spawning installer and exiting"
            );
            if let Err(e) = spawn(&installer_path, Some(&latest)) {
                // A failed install is otherwise INVISIBLE: the version the
                // server sees simply never moves, which reads as "the update
                // button does nothing". Raise the same operator sentinel the
                // fatal-Goodbye path uses so the host says why.
                let Some(words) = failed_spawn_words(&current, &latest, &e) else {
                    return Acted::PutOff { latest };
                };
                let _ = crate::notify::raise_attention_machine_aware(&words);
                return Acted::Nothing;
            }
            let _ = shutdown_tx.send(true);
            Acted::Installs
        }
        CheckOutcome::Skipped(reason) => {
            tracing::info!(reason = %reason, "update check skipped");
            Acted::Nothing
        }
        CheckOutcome::Unreachable(reason) => {
            tracing::info!(
                reason = %reason,
                "update check could not fetch the release this time"
            );
            Acted::Nothing
        }
    }
}

/// Log an installer that did not start, and what the operator's sentinel says of
/// it. Nothing, where the update was put off (`NotBegun`): no install has failed
/// then, and the loop looks again soon ([`PutOffs`]).
fn failed_spawn_words(current: &str, latest: &str, e: &anyhow::Error) -> Option<String> {
    #[cfg(target_os = "windows")]
    if e.is::<NotBegun>() {
        tracing::warn!(
            current,
            latest,
            error = format!("{e:#}"),
            "the update was not begun"
        );
        return None;
    }
    tracing::error!(error = %e, "installer spawn failed; will retry next cycle");
    Some(format!(
        "Self-update to {latest} failed and this node is still on {current}. {e}"
    ))
}

/// Periodic update loop. Returns only on shutdown. Runs `check_once`
/// immediately, then on a fixed cadence. On `UpdateReady` the loop
/// spawns the installer and sends `true` on the shutdown channel so
/// the rest of the agent tears down cleanly.
///
/// `trigger_rx` (S1a) delivers the asks that wake the loop early
/// ([`UpdateAsk`], #4245), each through [`cycle_arm_with`]. An operator's push
/// over the WS (`rc:agent.update`) waits for live work until its deadline
/// (FR-156 P2b, [`look_at_push`]), on its own looks and its own budget; with
/// `ROOMLERD_UPDATE_DEADLINE=0` it bypasses the live-work gate as before (a
/// warn names the live work, #3429). The recheck after a long control-socket
/// outage is the timer's cycle run early: the same gate, on the same defer
/// budget. Both honour the install-storm cooldown marker, which a waiting
/// push waits out instead. `rc_sessions` is the daemon's registry.
pub async fn run_periodic(
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    interval: Duration,
    mut trigger_rx: tokio::sync::mpsc::Receiver<UpdateAsk>,
    rc_sessions: crate::rc_sessions::RcSessionRegistry,
) {
    // macOS: the agent processes install NOTHING — `com.roomler.update`
    // (the root update helper) owns check+download+verify+install, and this
    // loop reduces to forwarding each ask (an rc:agent.update push, the
    // outage recheck) to its wake file.
    // A runtime `cfg!` (not an attribute) so both bodies stay type-checked
    // on every platform.
    if cfg!(target_os = "macos") {
        return forward_triggers(shutdown, trigger_rx).await;
    }
    // FR-96 P2a — Linux has the same root half, `roomler-update.service`, on a
    // host whose installer enabled it (P3: a per-user install). There a
    // per-user daemon installs nothing either: it cannot write /usr, which is
    // the whole of #2046. Decided once, here, at the daemon's start; a change
    // takes effect at the next one (install.sh restarts a daemon whose answer
    // it just made stale: `restart_old_user_daemon`).
    #[cfg(target_os = "linux")]
    {
        let owner = linux_owner();
        match &owner.owner {
            UpdateOwner::Helper(link) => {
                tracing::info!(
                    enabled_by = %link.display(),
                    "auto-updater: the root update helper (roomler-update.service) owns updates \
                     on this host — forwarding rc:agent.update to its wake file, installing nothing here"
                );
                // FR-117 P1 — the helper moves the companion package too, but on
                // its own timer. A skew this daemon can see (it reads the package
                // database as well) wakes it now: the restart after the helper
                // installed this very binary is exactly that moment.
                if crate::companion::package_needs_sync() {
                    match queue_update_check() {
                        Ok(()) => tracing::info!(
                            "auto-updater: the desktop companion is behind this daemon; woke the \
                             root update helper to move it"
                        ),
                        Err(e) => tracing::warn!(
                            error = %e,
                            "auto-updater: could not wake the root update helper for the companion"
                        ),
                    }
                }
                return forward_triggers(shutdown, trigger_rx).await;
            }
            // FR-96 P5 — the helper is off, and nothing this daemon spawns can
            // elevate (its unit's NoNewPrivileges): the in-process path would
            // download every release only to fail pkexec and sudo. Wait for the
            // helper instead. Not under the kill switch: that one is AC7's
            // "today's behaviour exactly".
            UpdateOwner::InProcess(_) if owner.path() == InstallPath::Nowhere => {
                return wait_for_the_helper(shutdown, trigger_rx, interval).await;
            }
            UpdateOwner::InProcess(why) => {
                tracing::info!(%why, "auto-updater: this daemon installs its own updates");
            }
            // FR-96 P5 — the .deb enables the helper on every install, a system
            // install's too, and there it steps aside (`run_update_helper`).
            UpdateOwner::InProcessBesideHelper(link) => tracing::info!(
                enabled_by = %link.display(),
                "auto-updater: this root daemon installs its own updates; the root update helper is \
                 enabled here too (the .deb enables it) and steps aside for a system install"
            ),
        }
    }
    let mut first = true;
    let mut consecutive_defers: u32 = 0;
    // #1755 — the early looks after checks that failed in passing.
    let mut early = EarlyLooks::default();
    let mut put_offs = PutOffs::default();
    // The recheck the LAST defer chose (fast for a net transition, the
    // hour for transfers), a held outage recheck's look (#4407), or a
    // transport failure's early retry (#1755); `None` = full periodic interval.
    let mut defer_recheck: Option<Duration> = None;
    // #4407 — the last cycle held an outage recheck ([`CycleArm::Held`]), so
    // this one never holds: one hold per recheck, never two in a row.
    let mut after_hold = false;
    // FR-156 P2b — the one operator's push this loop keeps while it waits for
    // live work ([`take_push`]), looked at on its own clock.
    let mut pending: Option<Pending> = None;
    // FR-156 P2b — when the timer's cycle comes. A push's look leaves it where
    // it was, so a push neither delays the timer's cycle nor spends its budget
    // (W6); every other cycle sets it again, as before.
    let mut timer_due: Option<tokio::time::Instant> = None;
    // FR-156 D6 — how long the looks have read a wedge, for the backstop.
    let mut wedge = WedgeClock::default();
    // FR-156 P2b — the push the last process installed for is answered `done`
    // when this process runs the version that install brought.
    let record = read_push_record().filter(|r| r.is_fresh(now_unix()));
    if let Some(word) = done_word(record.as_ref(), env!("CARGO_PKG_VERSION")) {
        tracing::info!(
            push_id = %word.push_id,
            version = word.version.as_deref().unwrap_or("-"),
            "auto-updater: the operator's push the last process installed for is done"
        );
        report(word);
    } else {
        // #5132 — or it went in with a held file, which Windows Installer may not have
        // registered yet: it is starting this service.
        *UNANSWERED.lock().unwrap_or_else(|e| e.into_inner()) = record;
    }
    loop {
        if *shutdown.borrow() {
            return;
        }
        // Cooldown carve-out: if this worker started inside the
        // recent-install window (a previous instance just spawned an
        // installer), skip the immediate check and treat the loop as
        // if the periodic interval had already elapsed once. Prevents
        // the install-storm — see STARTUP_UPDATE_COOLDOWN doc.
        //
        // The log line is intentionally emitted *before* the sleep so
        // operators verifying the storm fix in the field can grep the
        // log for "suppressed by recent-install cooldown" within the
        // 5-min window — the previous (0.1.62) ordering put the log
        // *after* the 24h sleep (4 h since A5), which made the suppression invisible
        // until the next periodic wake-up. Field repro on operator
        // 2026-05-02: cooldown was working (no storm) but verification
        // by grep failed because the line hadn't been written yet.
        // #5098 — and one started by what follows a failed install, minutes later.
        let held = first
            .then(|| recent_update_attempt(STARTUP_UPDATE_COOLDOWN))
            .and_then(|recent| {
                crate::post_install::first_check_held(recent, STARTUP_UPDATE_COOLDOWN)
            });
        if let Some(why) = held {
            tracing::info!(
                cooldown_secs = STARTUP_UPDATE_COOLDOWN.as_secs(),
                "auto-updater: at-startup check suppressed by {why}"
            );
            // FR-117 P1 — a daemon that just updated itself moves the companion
            // NOW, not after the full interval this cooldown makes it sleep.
            #[cfg(target_os = "linux")]
            crate::companion::sync_package().await;
        }
        // Last-iteration's defer (if any) shortens the sleep — the hour
        // for transfers, [`NET_DEFER_RECHECK`] for a network transition —
        // so the install fires soon after the gate clears instead of
        // waiting the full periodic interval again.
        let due = *timer_due.get_or_insert_with(|| {
            tokio::time::Instant::now() + defer_recheck.take().unwrap_or(interval)
        });
        // What woke this cycle out of turn; `None` = the timer.
        let mut ask: Option<UpdateAsk> = None;
        // FR-156 P2b — the pending push's look woke it.
        let mut look = false;
        if !first || held.is_some() {
            let look_at = pending.as_ref().map(|p| p.look_at);
            tokio::select! {
                _ = tokio::time::sleep_until(due) => {},
                _ = sleep_until_some(look_at) => look = true,
                _ = shutdown.changed() => {
                    if *shutdown.borrow() { return; }
                },
                maybe = trigger_rx.recv() => {
                    // Sender lives in the process-wide OnceLock, so None
                    // (channel closed) is unreachable in practice; guard
                    // anyway so a closed channel can't hot-loop us.
                    if let Some(woke) = maybe {
                        ask = Some(woke);
                    }
                },
            }
        }
        first = false;

        // #4245 — one arm per cycle, from what woke it ([`cycle_arm_with`]). An ask
        // keeps the install-storm cooldown, whoever asked; with FR-156 P2b's
        // switch off, only an operator's push skips the live-work gate. The
        // cooldown marker is read for an ask only: the timer's carve-out is the
        // skipped first check above.
        let in_cooldown = ask.is_some() && recent_update_attempt(STARTUP_UPDATE_COOLDOWN);
        let busy = crate::busy::gate_now(&rc_sessions).await;
        // FR-156 D6 — every look notes the wedge, the timer's and a push's, and
        // the backstop is due after a day of it at a look whose control path
        // has been still for [`BACKSTOP_QUIET`].
        let now_ms = PUSH_CLOCK.now_ms();
        wedge.note(busy.unforceable(), now_ms);
        let rules = GateRules {
            waits: push_waits(),
            backstop: wedge.due(now_ms, !moved_within(BACKSTOP_QUIET)),
        };
        if look {
            let looked = look_at_push(
                &mut pending,
                &busy,
                &mut wedge,
                &rc_sessions,
                &shutdown_tx,
                &mut early,
                &mut put_offs,
                interval,
            )
            .await;
            if after_push_look(looked, &mut timer_due, &mut defer_recheck, early.failures) {
                return;
            }
            continue;
        }
        let cycle = cycle_name(ask.as_ref());
        let arm = cycle_arm_with(
            ask.as_ref(),
            &busy,
            consecutive_defers,
            in_cooldown,
            after_hold,
            rules,
        );
        // A push's arm is no cycle of the timer's: its sleep, its hold and its
        // budget stay as they were. Every other arm sets the timer again.
        if !matches!(arm, CycleArm::Push(_)) {
            timer_due = None;
            after_hold = matches!(arm, CycleArm::Held { .. });
        }
        let defers_before = consecutive_defers;
        consecutive_defers = books_after(&arm, consecutive_defers, &mut early);
        match arm {
            // FR-156 P2b — the push waits for live work until its deadline, and
            // waits out a wedge: it is the pending push now, looked at at once.
            CycleArm::Push(push) => {
                if let Some(replaced) = take_push(&mut pending, &mut early, push) {
                    tracing::info!(
                        replaced = replaced.push_id.as_deref().unwrap_or("-"),
                        "auto-updater: a later operator's push replaces the one waiting"
                    );
                }
                let looked = look_at_push(
                    &mut pending,
                    &busy,
                    &mut wedge,
                    &rc_sessions,
                    &shutdown_tx,
                    &mut early,
                    &mut put_offs,
                    interval,
                )
                .await;
                if after_push_look(looked, &mut timer_due, &mut defer_recheck, early.failures) {
                    return;
                }
                continue;
            }
            CycleArm::Cooldown => {
                if matches!(ask, Some(UpdateAsk::OutageRecheck)) {
                    tracing::info!(
                        %cycle,
                        "auto-updater: recheck suppressed by recent-install cooldown; the timer checks next"
                    );
                } else {
                    tracing::info!(
                        "forced update suppressed by recent-install cooldown; try again shortly"
                    );
                }
                continue;
            }
            // S1a — operator-forced cycle (rc:agent.update). Bypasses the
            // live-work gate (explicit operator intent) but keeps the
            // install-storm cooldown; a pinned tag skips the is-newer check
            // (pin_version semantics — the admin chose the version). Not a
            // release that is installed and waits for its file (#5132).
            CycleArm::Forced { pin, warning } => {
                if let Some(warning) = warning {
                    tracing::warn!("{warning}");
                }
                early.check_begins();
                let outcome = forced_check(pin.as_deref()).await;
                // FR-117 P1 — an operator's update moves the companion too: on a
                // device whose daemon is already current, the companion lagging
                // behind it is all there is to update.
                #[cfg(target_os = "linux")]
                if !matches!(outcome, CheckOutcome::UpdateReady { .. }) {
                    crate::companion::sync_package().await;
                }
                if act_and_look_again(
                    outcome,
                    &shutdown_tx,
                    &mut early,
                    &mut put_offs,
                    interval,
                    &mut defer_recheck,
                    (&mut consecutive_defers, defers_before),
                )
                .await
                {
                    return;
                }
                continue;
            }
            // #4407 — an outage recheck met live work beside a network move,
            // which may have ended that work unheard: no check, no defer
            // counted, one look after the hold. That look is the timer's cycle,
            // on the rule below, with the live work read again.
            CycleArm::Held { recheck } => {
                defer_recheck = Some(recheck);
                tracing::info!(
                    %busy,
                    consecutive_defers,
                    next_check_secs = recheck.as_secs(),
                    %cycle,
                    "auto-updater: deferring once, uncounted — the network just moved, and the live \
                     work counted may have ended with it"
                );
                continue;
            }
            // rc.19 gate, #3429: don't fire an installer over live work. The
            // install restarts the daemon, which cuts every session, SSH
            // connection, Fleet RPC run, transfer and recording it serves
            // (`busy`). Skip the cycle while any is live, or the network just
            // moved (R5b), unless we've deferred MAX_CONSECUTIVE_DEFERS times
            // in a row (security-vs-uptime trade-off documented in the rc.19
            // plan M3 fix). The timer's cycle, and since #4245 the recheck
            // after a long control-socket outage (`cycle`).
            CycleArm::Gated {
                decision: DeferDecision::DeferOnce,
                recheck,
            } => {
                defer_recheck = Some(recheck);
                tracing::info!(
                    %busy,
                    consecutive_defers,
                    next_check_secs = recheck.as_secs(),
                    %cycle,
                    "auto-updater: deferring — live work a restart would cut, or the network just moved"
                );
                continue;
            }
            CycleArm::Gated {
                decision: DeferDecision::ForceAfterDefers,
                ..
            } => {
                tracing::warn!(
                    %busy,
                    consecutive_defers = defers_before,
                    %cycle,
                    "auto-updater: forcing update after {} consecutive defers",
                    MAX_CONSECUTIVE_DEFERS
                );
                // FR-156 D6 — the cap forces over a wedge only at the backstop.
                if rules.waits && busy.unforceable() {
                    tracing::warn!(
                        %busy,
                        backstop_hours = WEDGE_BACKSTOP.as_secs() / 3600,
                        "auto-updater: a network move or an install in flight has held updates for a \
                         day — installing over it at FR-156 D6's backstop"
                    );
                }
                // Fall through to check_once.
            }
            CycleArm::Gated {
                decision: DeferDecision::Proceed,
                ..
            } => {}
        }

        let outcome = timers_check(&mut early).await;
        // FR-117 P1 — the companion package follows this daemon. Here, in the
        // loop that runs the daemon's own install and never beside it, so two
        // package-manager runs of ours can never contend for dpkg's lock. Not
        // when an update is about to install: this daemon is on its way out,
        // and the next one moves the companion to ITS version at its start.
        #[cfg(target_os = "linux")]
        if !matches!(outcome, CheckOutcome::UpdateReady { .. }) {
            crate::companion::sync_package().await;
        }
        // FR-156 P2b — an install ends the push that waits too.
        if let CheckOutcome::UpdateReady { latest, .. } = &outcome {
            record_the_waiting_push(pending.as_ref(), latest);
        }
        if act_and_look_again(
            outcome,
            &shutdown_tx,
            &mut early,
            &mut put_offs,
            interval,
            &mut defer_recheck,
            (&mut consecutive_defers, defers_before),
        )
        .await
        {
            return;
        }
    }
}

/// [`act_on_outcome`] on a check of [`run_periodic`]'s own, and when the next one
/// comes, where that is sooner than its interval: after a check that failed in
/// passing, and after an update that was put off. `true` when the loop ends.
///
/// `defers`: the consecutive-defer count, and what it was before this cycle. A check
/// starts it again ([`CycleArm::defers_after`]), but an update that was put off
/// installed nothing, so it leaves the count as it was: a device at the cap is not
/// deferred another [`MAX_CONSECUTIVE_DEFERS`] times over a file in use.
async fn act_and_look_again(
    outcome: CheckOutcome,
    shutdown_tx: &tokio::sync::watch::Sender<bool>,
    early: &mut EarlyLooks,
    put_offs: &mut PutOffs,
    interval: Duration,
    defer_recheck: &mut Option<Duration>,
    (defers, defers_before): (&mut u32, u32),
) -> bool {
    let retry = recheck_after(&outcome, early, interval);
    put_offs.checked(&outcome);
    match act_on_outcome(outcome, shutdown_tx).await {
        Acted::Installs => return true,
        Acted::PutOff { latest } => {
            *defers = defers_before;
            *defer_recheck = Some(look_again_after_a_put_off(put_offs, &latest, interval));
        }
        Acted::Nothing => schedule_transport_retry(defer_recheck, retry, early.failures),
    }
    false
}

/// The check of the timer's cycle: for the newest release, or for the newer one that an
/// operator's push named where this is the early look after that push failed in passing
/// (#3509). The person chose that release, and the newest can be another.
async fn timers_check(early: &mut EarlyLooks) -> CheckOutcome {
    early.check_begins();
    match early.pin.clone() {
        Some(pin) => forced_check(Some(&pin)).await,
        None => check_once().await,
    }
}

/// What the forced arm of [`run_periodic`] installs for a push that names `pin`, or no
/// release.
async fn forced_check(pin: Option<&str>) -> CheckOutcome {
    match pin {
        Some(tag) => match left_to_a_restart(tag, &Asker::ByName) {
            Some(waits) => waits,
            None => unless_in_use(tag, starts_with(), pin_version(tag)).await,
        },
        None => check_once_with(HeldRule::LeaveAlone, &Asker::PUSH).await,
    }
}

/// FR-156 P2b — sleeps until `at`, or for ever when there is none: the
/// pending push's next look in [`run_periodic`]'s `select!`.
async fn sleep_until_some(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// FR-156 P2b — what a push's look leaves [`run_periodic`] to do
/// ([`look_at_push`]).
#[derive(Debug, PartialEq, Eq)]
enum PushLook {
    /// It waits, or it ended: nothing more this cycle.
    Settled,
    /// It ended on a check that failed in passing: the timer's cycle comes early, after
    /// this, as after the forced arm's check (#1755).
    RetryAfter(Duration),
    /// The installer runs: the loop ends.
    Exit,
}

/// [`run_periodic`]'s bookkeeping after a push's look: `true` when the loop
/// ends. Only the early look after a failure that passes moves the timer's cycle.
fn after_push_look(
    looked: PushLook,
    timer_due: &mut Option<tokio::time::Instant>,
    defer_recheck: &mut Option<Duration>,
    transport_failures: u32,
) -> bool {
    match looked {
        PushLook::Exit => true,
        PushLook::Settled => false,
        PushLook::RetryAfter(after) => {
            *timer_due = None;
            schedule_transport_retry(defer_recheck, Some(after), transport_failures);
            false
        }
    }
}

/// FR-156 P2b — one look at the pending push, on what the gate read (`busy`).
/// Its first look finds what it installs: the tag a pin names, or the feed's
/// newer release, and a device already up to date answers `up_to_date` and
/// ends the push. So does, at any look, a release that is installed already and
/// whose file waits for a restart of Windows (#5132, [`left_to_a_restart`]). Then
/// [`push_step`]: a wait looks again in [`PUSH_LOOK`]; an install downloads and
/// verifies, reads the gate again (W15), and installs or goes back to waiting. An
/// update that is put off goes back to waiting too ([`waits_for_its_file`]). A
/// check that fails, or an installer that does not start, answers `dropped` and
/// ends the push.
#[expect(
    clippy::too_many_arguments,
    reason = "what `run_periodic` keeps between two looks, each by its own name"
)]
async fn look_at_push(
    pending: &mut Option<Pending>,
    busy: &crate::busy::Busy,
    wedge: &mut WedgeClock,
    rc_sessions: &crate::rc_sessions::RcSessionRegistry,
    shutdown_tx: &tokio::sync::watch::Sender<bool>,
    early: &mut EarlyLooks,
    put_offs: &mut PutOffs,
    interval: Duration,
) -> PushLook {
    use roomler_ai_remote_control::models::UpdateWaitWord as W;
    let Some(mut p) = pending.take() else {
        return PushLook::Settled;
    };
    early.check_begins();
    let release = match p.release.clone() {
        Some(release) => release,
        None => {
            let found = match &p.push.pin {
                Some(tag) => PushRelease::Pinned(tag.clone()),
                None => match probe_once_with(HeldRule::LeaveAlone, &Asker::PUSH).await {
                    Ok(newer) => PushRelease::Newer(newer),
                    Err(outcome) => {
                        let (state, version) = push_answer(&outcome, None);
                        return push_ends(
                            &p.push,
                            state,
                            version,
                            outcome,
                            shutdown_tx,
                            early,
                            interval,
                        )
                        .await;
                    }
                },
            };
            p.release = Some(found.clone());
            found
        }
    };
    // Again at every look: it can have waited for live work for hours.
    if let Some(outcome) = left_to_a_restart(release.tag(), &release.asker()) {
        let (state, version) = push_answer(&outcome, Some(release.version()));
        return push_ends(
            &p.push,
            state,
            version,
            outcome,
            shutdown_tx,
            early,
            interval,
        )
        .await;
    }
    let version = Some(release.version());
    let backstop = wedge.due(PUSH_CLOCK.now_ms(), !moved_within(BACKSTOP_QUIET));
    let past_deadline = p.push.past_deadline(PUSH_CLOCK.now_ms());
    if let PushStep::Wait { bounded } = push_step(busy, past_deadline, backstop) {
        keep_waiting(&mut p, busy, bounded, version);
        *pending = Some(p);
        return PushLook::Settled;
    }
    let tag = release.tag().to_string();
    let installing = word_for(&p.push, W::INSTALLING, version.clone());
    let download = async {
        if let Some(word) = installing {
            report(word);
        }
        match release {
            PushRelease::Pinned(tag) => pin_version(&tag).await,
            PushRelease::Newer(newer) => download_newer(newer).await,
        }
    };
    let (current, latest, installer_path) = match unless_in_use(&tag, starts_with(), download).await
    {
        CheckOutcome::UpdateReady {
            current,
            latest,
            installer_path,
        } => (current, latest, installer_path),
        CheckOutcome::PutOff { latest, why, .. } => {
            tracing::warn!(%latest, "auto-updater: {why}");
            waits_for_its_file(&mut p, put_offs, &latest, interval, version);
            *pending = Some(p);
            return PushLook::Settled;
        }
        outcome => {
            let (state, version) = push_answer(&outcome, version);
            return push_ends(
                &p.push,
                state,
                version,
                outcome,
                shutdown_tx,
                early,
                interval,
            )
            .await;
        }
    };
    // W15 — the gate again: live work may have started, or the network moved,
    // while the download ran.
    let busy = crate::busy::gate_now(rc_sessions).await;
    let now_ms = PUSH_CLOCK.now_ms();
    wedge.note(busy.unforceable(), now_ms);
    let backstop = wedge.due(now_ms, !moved_within(BACKSTOP_QUIET));
    match push_step(&busy, p.push.past_deadline(now_ms), backstop) {
        PushStep::Wait { bounded } => {
            discard_download(&installer_path);
            keep_waiting(&mut p, &busy, bounded, version);
            *pending = Some(p);
            PushLook::Settled
        }
        PushStep::Install { warning, backstop } => {
            if let Some(warning) = warning {
                tracing::warn!(
                    push_id = p.push.push_id.as_deref().unwrap_or("-"),
                    "{warning}"
                );
            }
            if backstop {
                tracing::warn!(
                    %busy,
                    backstop_hours = WEDGE_BACKSTOP.as_secs() / 3600,
                    "auto-updater: a network move or an install in flight has held the operator's \
                     push for a day — installing over it at FR-156 D6's backstop"
                );
            }
            let push_id = p.push.push_id.clone();
            if let Some(push_id) = &push_id {
                record_push(&PushRecord {
                    push_id: push_id.clone(),
                    version: bare_version(&latest),
                    at_unix: now_unix(),
                });
            }
            let ready = CheckOutcome::UpdateReady {
                current,
                latest,
                installer_path,
            };
            let acted = act_on_outcome(ready, shutdown_tx).await;
            if acted == Acted::Installs {
                return PushLook::Exit;
            }
            // The installer did not start, or the update was put off (logged,
            // [`failed_spawn_words`]): the record answers no start. The push ends,
            // or waits for its next look.
            if let Some(push_id) = push_id {
                record_push(&PushRecord {
                    push_id,
                    version: String::new(),
                    at_unix: now_unix(),
                });
            }
            if let Acted::PutOff { latest } = acted {
                waits_for_its_file(&mut p, put_offs, &latest, interval, version);
                *pending = Some(p);
            } else if let Some(word) = word_for(&p.push, W::DROPPED, version) {
                report(word);
            }
            PushLook::Settled
        }
    }
}

/// The word that ends a push on `outcome`, which installs nothing, and the version it
/// names: `sought` is what the push was to install, once that is known.
fn push_answer(outcome: &CheckOutcome, sought: Option<String>) -> (&'static str, Option<String>) {
    use roomler_ai_remote_control::models::UpdateWaitWord as W;
    match outcome {
        CheckOutcome::UpToDate { current, .. } => (W::UP_TO_DATE, Some(bare_version(current))),
        CheckOutcome::HeldBack { latest, .. } => (W::HELD_BACK, Some(bare_version(latest))),
        CheckOutcome::WaitsForRestart { installed, .. } => {
            (W::WAITS_FOR_RESTART, Some(bare_version(installed)))
        }
        _ => (W::DROPPED, sought),
    }
}

/// FR-156 P2b — a push that ends on `outcome`, which installs nothing: answered `state`,
/// logged as the forced arm logged its check, with the companion moved (FR-117 P1) and #1755's
/// bookkeeping kept. An early look that follows is for the release the push named only where
/// that is newer (#3509): the push has been answered as over, and nobody expects an older one.
async fn push_ends(
    push: &Push,
    state: &str,
    version: Option<String>,
    outcome: CheckOutcome,
    shutdown_tx: &tokio::sync::watch::Sender<bool>,
    early: &mut EarlyLooks,
    interval: Duration,
) -> PushLook {
    if let Some(word) = word_for(push, state, version) {
        report(word);
    }
    #[cfg(target_os = "linux")]
    crate::companion::sync_package().await;
    let retry = recheck_after(&outcome, early, interval);
    // Asked here, because the look for a named release does not ask it ([`pin_version`]).
    let newer = |tag: &String| is_newer(tag, env!("CARGO_PKG_VERSION"));
    early.pin = push.pin.clone().filter(|tag| retry.is_some() && newer(tag));
    if act_on_outcome(outcome, shutdown_tx).await == Acted::Installs {
        return PushLook::Exit;
    }
    retry.map_or(PushLook::Settled, PushLook::RetryAfter)
}

/// FR-156 P2b — a push that waits: looked at again in [`PUSH_LOOK`], answered
/// `waiting` with what it waits for, and its deadline while live work holds
/// it, and logged when that changes.
fn keep_waiting(p: &mut Pending, busy: &crate::busy::Busy, bounded: bool, version: Option<String>) {
    let waits_for = busy.words();
    let until_unix = bounded.then_some(p.push.until_unix);
    let waiting = Some((bounded, waits_for.clone()));
    if p.waiting != waiting {
        tracing::info!(
            push_id = p.push.push_id.as_deref().unwrap_or("-"),
            %busy,
            until_unix = until_unix.unwrap_or(0),
            "auto-updater: the operator's push waits — {}",
            if bounded {
                "for live work a restart would cut, until its deadline"
            } else {
                "out a network move or an install in flight"
            }
        );
        p.waiting = waiting;
    }
    if let Some(mut word) = word_for(
        &p.push,
        roomler_ai_remote_control::models::UpdateWaitWord::WAITING,
        version,
    ) {
        word.waits_for = waits_for;
        word.until_unix = until_unix;
        report(word);
    }
    p.look_at = tokio::time::Instant::now() + PUSH_LOOK;
}

/// What a push that was put off waits for, as its word says it. The devices page
/// makes "The update waits for … to end." of it (`ui/src/utils/updateWait.ts`).
const ITS_FILE: &str = "another program that has one of its files open";

/// The longest that a push which was put off waits for its next look: somebody asked
/// for it.
const PUSH_LOOKS_WITHIN: Duration = Duration::from_secs(60 * 60);

/// A push whose update to `latest` was put off: looked at again soon
/// ([`PUSH_LOOKS_WITHIN`]), and answered `waiting` until then. Its deadline is one for
/// live work, so the word names none.
fn waits_for_its_file(
    p: &mut Pending,
    put_offs: &mut PutOffs,
    latest: &str,
    interval: Duration,
    version: Option<String>,
) {
    let after = look_again_after_a_put_off(put_offs, latest, interval.min(PUSH_LOOKS_WITHIN));
    let waits_for = vec![ITS_FILE.to_string()];
    let waiting = Some((false, waits_for.clone()));
    if p.waiting != waiting {
        tracing::info!(
            push_id = p.push.push_id.as_deref().unwrap_or("-"),
            "auto-updater: the operator's push waits — {ITS_FILE}"
        );
        p.waiting = waiting;
    }
    if let Some(mut word) = word_for(
        &p.push,
        roomler_ai_remote_control::models::UpdateWaitWord::WAITING,
        version,
    ) {
        word.waits_for = waits_for;
        report(word);
    }
    p.look_at = tokio::time::Instant::now() + after;
}

/// FR-156 P2b — an install by the timer's cycle while a push waits ends that
/// push too: it is recorded for the next start's `done`, unless it pins
/// another version than the one installing.
fn record_the_waiting_push(pending: Option<&Pending>, latest: &str) {
    let Some(p) = pending else {
        return;
    };
    let version = bare_version(latest);
    let pinned_elsewhere = p
        .push
        .pin
        .as_deref()
        .is_some_and(|pin| bare_version(pin) != version);
    if let (Some(push_id), false) = (&p.push.push_id, pinned_elsewhere) {
        record_push(&PushRecord {
            push_id: push_id.clone(),
            version,
            at_unix: now_unix(),
        });
    }
}

/// #1755 — arm the loop's next sleep for the early look after a check that failed in
/// passing.
fn schedule_transport_retry(
    defer_recheck: &mut Option<Duration>,
    retry: Option<Duration>,
    in_a_row: u32,
) {
    if let Some(after) = retry {
        tracing::info!(
            consecutive = in_a_row,
            next_check_secs = after.as_secs(),
            "auto-updater: rechecking early — the last check could not fetch the release"
        );
        *defer_recheck = Some(after);
    }
}

/// [`periodic_gate_with`] with the switch on and the backstop not due: the
/// cells' shorthand.
#[cfg(test)]
pub(crate) fn periodic_gate(
    busy: &crate::busy::Busy,
    consecutive_defers: u32,
) -> (DeferDecision, Duration) {
    periodic_gate_with(busy, consecutive_defers, GateRules::ON)
}

/// #3429 — the periodic check's gate, on what [`crate::busy::now`] read. The
/// work a restart would cut (`Busy::cuttable_count`: sessions, SSH
/// connections, Fleet RPC runs, transfers and a recording) is
/// [`decide_defer`]'s `active`, on the budget transfers always had: a recheck
/// after [`TRANSFER_DEFER_RECHECK`], forced after [`MAX_CONSECUTIVE_DEFERS`]
/// defers in a row. FR-156 P2b: a wedge (a move of the control path in the
/// last 10 min, an install in flight) is never forced: it defers, rechecked
/// after [`NET_DEFER_RECHECK`] alone or at the cap, and the hour beside live
/// work under the cap. At D6's backstop (`rules`) the cap forces over the
/// wedge too, with the warning. With the switch off, the rule before P2b: the
/// move alone is waited out, an install in flight is no input, and the cap
/// forces over both (K2b). Pure: the unit cells' entry, and the loop's.
pub(crate) fn periodic_gate_with(
    busy: &crate::busy::Busy,
    consecutive_defers: u32,
    rules: GateRules,
) -> (DeferDecision, Duration) {
    let active = busy.cuttable_count();
    if !rules.waits {
        let decision = decide_defer_as_before(active, busy.net_transition, consecutive_defers);
        // R5b — a transition defer rechecks fast (the network settles in
        // minutes); a defer for live work keeps its hour.
        let recheck = if busy.net_transition && active == 0 {
            NET_DEFER_RECHECK
        } else {
            TRANSFER_DEFER_RECHECK
        };
        return (decision, recheck);
    }
    let wedge = busy.unforceable();
    let at_cap = consecutive_defers >= MAX_CONSECUTIVE_DEFERS;
    let decision = if wedge && at_cap && rules.backstop {
        DeferDecision::ForceAfterDefers
    } else {
        decide_defer(active, wedge, consecutive_defers)
    };
    // A wedge settles in minutes: alone, or at the cap, where the force over
    // the live work waits only for it, it rechecks fast. Live work under the
    // cap keeps its hour, a move beside it too.
    let recheck = if wedge && (active == 0 || at_cap) {
        NET_DEFER_RECHECK
    } else {
        TRANSFER_DEFER_RECHECK
    };
    (decision, recheck)
}

/// #3429 — what a forced update warns before it proceeds anyway: everything a
/// restart now cuts or wedges, in `Busy`'s words. `None` when that is
/// nothing. Pure.
pub(crate) fn forced_update_warning(busy: &crate::busy::Busy) -> Option<String> {
    (busy.cuttable() || busy.unforceable())
        .then(|| format!("forced update proceeding despite: {busy}"))
}

/// #4407 — how long an outage recheck that meets live work beside a network
/// move is held, once and uncounted ([`CycleArm::Held`]): the move's own
/// window, [`NET_TRANSITION_WINDOW`]. FR-156's D4 keeps it. P1 counts an SSH
/// connection or a tunnel flow until it goes 90 s unheard (D1), so one the
/// move ended still counts at a recheck within those 90 s, as when the move
/// brought the control socket back. P1 proves no other work: a remote-control
/// session, a transfer, a Fleet RPC run, a recording. With the proof off
/// (`ROOMLERD_LIVE_WORK_PROOF=0`), a quiet SSH session's end is heard only at
/// its 10-minute inactivity timeout (`ssh.rs`), run since the move. The move
/// came before the recheck, so the look after the hold is past its window and
/// those timers: what the move ended is gone, and work still counted is live.
pub const OUTAGE_RECHECK_HOLD: Duration = NET_TRANSITION_WINDOW;

/// #4245 — the arm one cycle of [`run_periodic`] takes ([`cycle_arm_with`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CycleArm {
    /// An ask inside the install-storm cooldown ([`STARTUP_UPDATE_COOLDOWN`]):
    /// nothing runs this cycle.
    Cooldown,
    /// An operator's push (S1a) with FR-156 P2b's switch off: a check now,
    /// live work or not, of `pin` when it names a release. `warning` names
    /// what the update cuts.
    Forced {
        pin: Option<String>,
        warning: Option<String>,
    },
    /// The live-work gate's verdict ([`periodic_gate_with`]). `DeferOnce` runs no
    /// check and looks again after `recheck`; the other two check now.
    Gated {
        decision: DeferDecision,
        recheck: Duration,
    },
    /// #4407 — an outage recheck that met live work beside a network move:
    /// no check, and one look again after `recheck` ([`OUTAGE_RECHECK_HOLD`]),
    /// with no defer counted.
    Held { recheck: Duration },
    /// FR-156 P2b — an operator's push, with the switch on: it becomes the
    /// pending push ([`take_push`]) and is looked at now ([`push_step`]),
    /// inside the install cooldown too, whose install in flight it waits out.
    Push(Push),
}

impl CycleArm {
    /// The consecutive-defer count after this cycle: ONE budget, whichever
    /// cycle spends it. A defer adds one, a check the gate let through
    /// (forced at the cap or not) starts it again, and an operator's push, a
    /// suppressed ask or a held recheck (#4407) leaves it as it was.
    pub(crate) fn defers_after(&self, consecutive_defers: u32) -> u32 {
        match self {
            CycleArm::Gated {
                decision: DeferDecision::DeferOnce,
                ..
            } => consecutive_defers.saturating_add(1),
            CycleArm::Gated { .. } => 0,
            CycleArm::Cooldown
            | CycleArm::Forced { .. }
            | CycleArm::Held { .. }
            | CycleArm::Push(_) => consecutive_defers,
        }
    }
}

/// What a cycle of [`run_periodic`] leaves of the loop's books before its arm runs: the
/// consecutive defers ([`CycleArm::defers_after`]), and the release that the early looks
/// are for, where an operator's push named one that failed in passing (#3509). The looks
/// keep it only while the next one still comes for it:
///
/// - The timer's own cycle is that look, or puts it off.
/// - A push is a later word, on either of its arms.
/// - A cycle in the cooldown leaves the next check to the interval, which is for the
///   newest release.
fn books_after(arm: &CycleArm, consecutive_defers: u32, early: &mut EarlyLooks) -> u32 {
    match arm {
        CycleArm::Gated { .. } | CycleArm::Held { .. } => {}
        CycleArm::Push(_) | CycleArm::Forced { .. } | CycleArm::Cooldown => early.pin = None,
    }
    arm.defers_after(consecutive_defers)
}

/// [`cycle_arm_with`] with the switch on and the backstop not due: the cells'
/// shorthand.
#[cfg(test)]
pub(crate) fn cycle_arm(
    ask: Option<&UpdateAsk>,
    busy: &crate::busy::Busy,
    consecutive_defers: u32,
    in_cooldown: bool,
    after_hold: bool,
) -> CycleArm {
    cycle_arm_with(
        ask,
        busy,
        consecutive_defers,
        in_cooldown,
        after_hold,
        GateRules::ON,
    )
}

/// #4245 — which arm a cycle of [`run_periodic`] takes. `ask` is what woke
/// it, `None` for the loop's own timer; `in_cooldown`, an install attempt
/// younger than [`STARTUP_UPDATE_COOLDOWN`], suppresses an ask of either
/// kind (the timer has its own carve-out, the skipped first check), except an
/// operator's push under FR-156 P2b (`rules`), which takes the push's arm
/// ([`CycleArm::Push`]) and waits the install out. With P2b's switch off, an
/// operator's push takes the forced arm, as before. The recheck after a long
/// control-socket outage is the timer's cycle run early: before #4245 it
/// took the push's arm and installed over live work. Since #4407 it holds
/// once instead where the gate would defer it for live work beside a
/// network move ([`CycleArm::Held`]); `after_hold`, the cycle before this
/// one held, keeps that to one hold. Pure: the cells' entry, and the loop's.
pub(crate) fn cycle_arm_with(
    ask: Option<&UpdateAsk>,
    busy: &crate::busy::Busy,
    consecutive_defers: u32,
    in_cooldown: bool,
    after_hold: bool,
    rules: GateRules,
) -> CycleArm {
    match ask {
        // FR-156 P2b — the push waits for live work until its deadline, and
        // waits out the install the cooldown guards (W8).
        Some(UpdateAsk::Operator(push)) if rules.waits => CycleArm::Push(push.clone()),
        Some(_) if in_cooldown => CycleArm::Cooldown,
        // S1a — the operator asked NOW: with the switch off, the one ask the
        // gate never holds.
        Some(UpdateAsk::Operator(push)) => CycleArm::Forced {
            pin: push.pin.clone(),
            warning: forced_update_warning(busy),
        },
        // The gate, on the one defer budget: a recheck that defers counts,
        // and one at the cap forces, as the timer's cycle does.
        Some(UpdateAsk::OutageRecheck) | None => {
            let (decision, recheck) = periodic_gate_with(busy, consecutive_defers, rules);
            // #4407 — but a recheck the gate would defer for live work beside
            // a network move holds once instead, uncounted: the move may have
            // ended that work, which counts until its end is heard or, under
            // P1, for up to 90 s unheard (`OUTAGE_RECHECK_HOLD`). The look after
            // the hold is the timer's cycle, which never holds. Not right after
            // a hold, and not at the cap: before FR-156 P2b the gate forced
            // there, and since, a move at the cap rechecks in 2 min, which
            // the hold's 10 min would only delay. Only the hour's defer holds.
            let hold = matches!(ask, Some(UpdateAsk::OutageRecheck))
                && !after_hold
                && decision == DeferDecision::DeferOnce
                && recheck == TRANSFER_DEFER_RECHECK
                && busy.net_transition
                && busy.cuttable();
            if hold {
                CycleArm::Held {
                    recheck: OUTAGE_RECHECK_HOLD,
                }
            } else {
                CycleArm::Gated { decision, recheck }
            }
        }
    }
}

/// #4245 — the `cycle` the gate's log lines carry: `periodic` for the timer's
/// own cycle, `outage_recheck` for the recheck after a long control-socket
/// outage, which takes the same gate.
fn cycle_name(ask: Option<&UpdateAsk>) -> &'static str {
    match ask {
        None => "periodic",
        Some(UpdateAsk::OutageRecheck) => "outage_recheck",
        Some(UpdateAsk::Operator(_)) => "operator_push",
    }
}

// ── FR-156 P2b: an operator's push waits for live work until its deadline ──

/// FR-156 P2b — a push's deadline when its frame names none: a server older
/// than P2a, or one rolled back to it (Decision 12). The server names one on
/// every push since P2a.
pub const PUSH_DEADLINE_DEFAULT: Duration = Duration::from_secs(900);

/// FR-156 P2b — the longest deadline the daemon keeps, whatever the frame
/// says: the periodic budget, seven defers of an hour. The server clamps to
/// the same, and the daemon clamps again.
pub const PUSH_DEADLINE_MAX: Duration =
    Duration::from_secs(MAX_CONSECUTIVE_DEFERS as u64 * TRANSFER_DEFER_RECHECK.as_secs());

/// FR-156 P2b — how soon a waiting push looks again.
pub const PUSH_LOOK: Duration = Duration::from_secs(60);

/// FR-156 D6 — how long a wedge holds the push and the cap before they install
/// over it: a day, the replaced-binary watch's `CEILING`.
pub const WEDGE_BACKSTOP: Duration = Duration::from_secs(24 * 3600);

/// FR-156 D6 — at the backstop, how long the control path must have been
/// still: the install comes at the first look whose last move is older.
pub const BACKSTOP_QUIET: Duration = Duration::from_secs(120);

/// FR-156 P2b — how long the report keeps a word for a push that ended (up to
/// date, done, dropped) on the caps. A page follows its own push until such a
/// word, at most its deadline and 15 min.
pub const ENDED_WORD_KEPT: Duration = Duration::from_secs(3600);

/// FR-156 P2b — the clock a push's deadline and D6's wedge run on: P1's host
/// clock, which counts the time the host slept, so a device that slept past
/// its deadline reads it as passed (W18).
pub(crate) const PUSH_CLOCK: tunnel_core::liveness::Clock = tunnel_core::liveness::Clock::Host;

/// FR-156 P2b — an operator's push as the daemon keeps it: the release it
/// names, how long it may wait for live work, and the id its report answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Push {
    /// The release tag it pins (`agent-v0.4.243`), or `None` for the latest.
    pub pin: Option<String>,
    /// How long it waits for live work from its arrival: the frame's number,
    /// [`PUSH_DEADLINE_DEFAULT`] when it names none (Decision 12), never over
    /// [`PUSH_DEADLINE_MAX`].
    pub deadline: Duration,
    /// The server's id for it, which the report repeats: `None` from a server
    /// older than P2a, or for an id this daemon will not repeat
    /// ([`push_id_ok`]). No word answers such a push.
    pub push_id: Option<String>,
    /// When it arrived, on [`PUSH_CLOCK`].
    pub arrived_ms: u64,
    /// When its deadline passes, unix seconds on this device's clock: the
    /// report's `until_unix`.
    pub until_unix: u64,
}

impl Push {
    /// The push a frame carries, arriving now.
    pub fn from_frame(
        pin: Option<String>,
        deadline_secs: Option<u32>,
        push_id: Option<String>,
    ) -> Push {
        Push::from_frame_at(pin, deadline_secs, push_id, PUSH_CLOCK.now_ms(), now_unix())
    }

    /// [`Self::from_frame`], arriving at `arrived_ms` on the push's clock and
    /// at `now_unix` on the wall clock. Pure.
    pub(crate) fn from_frame_at(
        pin: Option<String>,
        deadline_secs: Option<u32>,
        push_id: Option<String>,
        arrived_ms: u64,
        now_unix: u64,
    ) -> Push {
        let deadline = deadline_secs
            .map_or(PUSH_DEADLINE_DEFAULT, |secs| {
                Duration::from_secs(u64::from(secs))
            })
            .min(PUSH_DEADLINE_MAX);
        Push {
            pin,
            deadline,
            push_id: push_id.filter(|id| push_id_ok(id)),
            arrived_ms,
            until_unix: now_unix.saturating_add(deadline.as_secs()),
        }
    }

    /// Whether its deadline has passed at `now_ms` on the push's clock.
    pub(crate) fn past_deadline(&self, now_ms: u64) -> bool {
        let deadline_ms = u64::try_from(self.deadline.as_millis()).unwrap_or(u64::MAX);
        now_ms.saturating_sub(self.arrived_ms) >= deadline_ms
    }
}

/// An id the report repeats: what the server mints (an ObjectId's hex), 1 to
/// 64 letters, digits, `-` and `_`, and nothing a reader could take for markup
/// or a path.
fn push_id_ok(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Now, unix seconds on the wall clock; 0 before 1970.
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A version as the report names it: `agent-v0.4.243` and `v0.4.243` read
/// `0.4.243`.
pub(crate) fn bare_version(tag: &str) -> String {
    tag.trim()
        .trim_start_matches("agent-")
        .trim_start_matches('v')
        .to_string()
}

/// FR-156 P2b — what a cycle's arm reads besides `Busy` and the budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GateRules {
    /// `ROOMLERD_UPDATE_DEADLINE`, on by default ([`push_waits`]): a push waits
    /// for live work until its deadline and waits out a wedge, and the cap
    /// never forces over a wedge. Off: a push installs at once, and the cap
    /// forces over a move, as before P2b (K2b).
    pub waits: bool,
    /// D6's backstop is due ([`WedgeClock::due`]): the cap forces over the
    /// wedge, with the warning.
    pub backstop: bool,
}

impl GateRules {
    /// The switch on, and the backstop not due: the cells' shorthand.
    #[cfg(test)]
    pub const ON: GateRules = GateRules {
        waits: true,
        backstop: false,
    };
    /// The rule before P2b: `ROOMLERD_UPDATE_DEADLINE=0`, and the Mac's helper until P2c.
    pub const AS_BEFORE: GateRules = GateRules {
        waits: false,
        backstop: false,
    };
}

/// FR-156 P2b's kill switch, `ROOMLERD_UPDATE_DEADLINE` (default on). On
/// Windows the service hands it to the worker that runs this loop
/// (`tunnel_core::env::LIVE_WORK_SWITCHES`).
pub(crate) fn push_waits() -> bool {
    tunnel_core::env::flag(tunnel_core::env::UPDATE_DEADLINE, true)
}

/// FR-156 P2b — what one look of a push does ([`push_step`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PushStep {
    /// Look again in [`PUSH_LOOK`]. `bounded`: live work holds it, and its
    /// deadline ends the wait; otherwise a wedge does, which only D6's
    /// backstop ends.
    Wait { bounded: bool },
    /// Download, verify and install. `warning` names what the install cuts or
    /// wedges ([`forced_update_warning`]); `backstop`: over a wedge, at D6's
    /// backstop.
    Install {
        warning: Option<String>,
        backstop: bool,
    },
}

/// FR-156 P2b — a push's look, on what the gate read: at each look, and again
/// after the download (W15). A wedge is waited out, deadline or not, up to
/// D6's backstop, where the push installs over it with the warning. With
/// nothing cuttable it installs. Live work holds it until its deadline has
/// passed, and then the install cuts that work, with the warning (P3 puts the
/// notice before it). Pure: the cells' entry, and the loop's.
pub(crate) fn push_step(busy: &crate::busy::Busy, past_deadline: bool, backstop: bool) -> PushStep {
    if busy.unforceable() {
        return if backstop {
            PushStep::Install {
                warning: forced_update_warning(busy),
                backstop: true,
            }
        } else {
            PushStep::Wait { bounded: false }
        };
    }
    if !busy.cuttable() {
        return PushStep::Install {
            warning: None,
            backstop: false,
        };
    }
    if past_deadline {
        PushStep::Install {
            warning: forced_update_warning(busy),
            backstop: false,
        }
    } else {
        PushStep::Wait { bounded: true }
    }
}

/// FR-156 P2b — what a pending push installs, once its first look found it.
#[derive(Debug, Clone)]
pub(crate) enum PushRelease {
    /// The tag the push pins: `pin_version` fetches it.
    Pinned(String),
    /// The feed's newer release: `download_newer` fetches it.
    Newer(NewerRelease),
}

impl PushRelease {
    /// Its tag, as the pin or the feed names it.
    fn tag(&self) -> &str {
        match self {
            PushRelease::Pinned(tag) => tag,
            PushRelease::Newer(newer) => &newer.latest,
        }
    }

    /// Its version, as the report names it.
    pub(crate) fn version(&self) -> String {
        bare_version(self.tag())
    }

    /// Who asks for it, by whether the push names it.
    fn asker(&self) -> Asker {
        match self {
            PushRelease::Pinned(_) => Asker::ByName,
            PushRelease::Newer(_) => Asker::PUSH,
        }
    }
}

/// FR-156 P2b — the one push the loop keeps while it waits.
#[derive(Debug)]
pub(crate) struct Pending {
    pub push: Push,
    /// What its first look found to install; `None` before that look.
    pub release: Option<PushRelease>,
    /// When it looks next, on the loop's own clock.
    pub look_at: tokio::time::Instant,
    /// What its last wait logged: whether live work held it, and what it
    /// waited for. A look logs only a change.
    pub waiting: Option<(bool, Vec<String>)>,
}

/// FR-156 P2b — keep `push` as the pending one, to look at now: a later push
/// replaces the one pending, its deadline and its pin with it, and its first
/// look reads the feed again (W5). Returns the push it replaced.
///
/// #3509 — it ends the claim of an earlier push that failed in passing too: the early look
/// for that push's release can come due while this one waits for live work, and it would
/// install a release that is no longer the last word.
pub(crate) fn take_push(
    pending: &mut Option<Pending>,
    early: &mut EarlyLooks,
    push: Push,
) -> Option<Push> {
    early.pin = None;
    pending
        .replace(Pending {
            push,
            release: None,
            look_at: tokio::time::Instant::now(),
            waiting: None,
        })
        .map(|replaced| replaced.push)
}

/// FR-156 D6 — how long the loop has read a wedge, on [`PUSH_CLOCK`]: from
/// the first look that read one, until a look reads none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WedgeClock {
    since_ms: Option<u64>,
}

impl WedgeClock {
    /// What a look read at `now_ms`.
    pub(crate) fn note(&mut self, wedged: bool, now_ms: u64) {
        if !wedged {
            self.since_ms = None;
        } else if self.since_ms.is_none() {
            self.since_ms = Some(now_ms);
        }
    }

    /// Whether D6's backstop is due at `now_ms`: a wedge read for
    /// [`WEDGE_BACKSTOP`], at a look whose control path has not moved for
    /// [`BACKSTOP_QUIET`] (`quiet`).
    pub(crate) fn due(&self, now_ms: u64, quiet: bool) -> bool {
        let day = u64::try_from(WEDGE_BACKSTOP.as_millis()).unwrap_or(u64::MAX);
        quiet
            && self
                .since_ms
                .is_some_and(|since| now_ms.saturating_sub(since) >= day)
    }
}

// The report (Decision 15): the word for the push this daemon answers, which
// `signaling::stub_caps` stamps on the primary enrollment's caps at every
// announcement.

/// The report's word, and when its push ended (an ended word leaves the caps
/// [`ENDED_WORD_KEPT`] later).
struct Reported {
    word: roomler_ai_remote_control::models::UpdateWaitWord,
    ended_at: Option<std::time::Instant>,
}

static REPORTED: std::sync::Mutex<Option<Reported>> = std::sync::Mutex::new(None);

/// Whether `state` ends its push: nothing more is said about it.
fn ends_the_push(state: &str) -> bool {
    use roomler_ai_remote_control::models::UpdateWaitWord as W;
    [
        W::UP_TO_DATE,
        W::DONE,
        W::DROPPED,
        W::HELD_BACK,
        W::WAITS_FOR_RESTART,
    ]
    .contains(&state)
}

/// #5132 — the push the last process installed for, where this one does not run the
/// version it brought. It ended 3010 perhaps, with the old file still in place, and
/// then [`waits_word`] answers it once the health words have read the installed
/// product (`health_words`, every half minute). A failed install says so in its own
/// record, and leaves this without an answer, as before.
static UNANSWERED: std::sync::Mutex<Option<PushRecord>> = std::sync::Mutex::new(None);

/// The answer to the push `record` tells of, whose release is installed here while its
/// file waits (`held`, the caps' word). Pure.
fn waits_word(
    record: Option<&PushRecord>,
    held: Option<&roomler_ai_remote_control::models::HeldFile>,
) -> Option<roomler_ai_remote_control::models::UpdateWaitWord> {
    use roomler_ai_remote_control::models::UpdateWaitWord as W;
    let record = record.filter(|r| held.is_some_and(|held| held.version == r.version))?;
    Some(record.answer(W::WAITS_FOR_RESTART))
}

/// FR-156 P2b — say `word` about its push, from the next announcement on.
pub(crate) fn report(word: roomler_ai_remote_control::models::UpdateWaitWord) {
    let ended_at = ends_the_push(&word.state).then(std::time::Instant::now);
    *REPORTED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Reported { word, ended_at });
}

/// FR-156 P2b — the report's word as an announcement stamps it: `None` before
/// any push is answered, and once an ended word is [`ENDED_WORD_KEPT`] old.
pub(crate) fn update_wait_word() -> Option<roomler_ai_remote_control::models::UpdateWaitWord> {
    #[cfg(test)]
    if let Some(here) = WORD_HERE.with(|w| w.borrow().clone()) {
        return here;
    }
    let mut reported = REPORTED.lock().unwrap_or_else(|e| e.into_inner());
    if reported.is_none() {
        // #5132 — a later push's word would stand; none was said yet.
        let mut unanswered = UNANSWERED.lock().unwrap_or_else(|e| e.into_inner());
        let held = crate::health_words::current().held_file;
        if let Some(word) = waits_word(unanswered.as_ref(), held.as_ref()) {
            *unanswered = None;
            *reported = Some(Reported {
                word,
                ended_at: Some(std::time::Instant::now()),
            });
        }
    }
    let reported = reported.as_ref()?;
    if reported
        .ended_at
        .is_some_and(|at| at.elapsed() >= ENDED_WORD_KEPT)
    {
        return None;
    }
    Some(reported.word.clone())
}

#[cfg(test)]
thread_local! {
    /// `Some(word)` is the report's word on this thread, as `TRIGGER_HERE` is
    /// the trigger: an announcement cell reads its own word, and never the
    /// process-wide [`REPORTED`].
    static WORD_HERE: std::cell::RefCell<
        Option<Option<roomler_ai_remote_control::models::UpdateWaitWord>>,
    > = const { std::cell::RefCell::new(None) };
}

/// The report's word on this thread for a test, until the guard drops.
#[cfg(test)]
pub(crate) fn word_here_for_test(
    word: Option<roomler_ai_remote_control::models::UpdateWaitWord>,
) -> WordHereGuard {
    WORD_HERE.with(|w| *w.borrow_mut() = Some(word));
    WordHereGuard
}

#[cfg(test)]
pub(crate) struct WordHereGuard;

#[cfg(test)]
impl Drop for WordHereGuard {
    fn drop(&mut self) {
        WORD_HERE.with(|w| *w.borrow_mut() = None);
    }
}

/// FR-156 P2b — a word about `push`. Pure.
pub(crate) fn word_for(
    push: &Push,
    state: &str,
    version: Option<String>,
) -> Option<roomler_ai_remote_control::models::UpdateWaitWord> {
    Some(roomler_ai_remote_control::models::UpdateWaitWord {
        push_id: push.push_id.clone()?,
        state: state.to_string(),
        waits_for: Vec::new(),
        until_unix: None,
        version,
    })
}

/// FR-156 P2b — the report for a push as it arrives, on the enrollment that
/// got it (W19): `dropped` on the primary when the updater did not take it
/// (auto-update off, or its queue full). A secondary drops a push as before
/// and says nothing, and a push the updater took is its loop's to answer.
pub(crate) fn arrival_report(
    is_primary: bool,
    taken: bool,
    push: &Push,
) -> Option<roomler_ai_remote_control::models::UpdateWaitWord> {
    if is_primary && !taken {
        word_for(
            push,
            roomler_ai_remote_control::models::UpdateWaitWord::DROPPED,
            None,
        )
    } else {
        None
    }
}

/// FR-156 P2b — a push the daemon installs, kept beside the `update-attempt`
/// marker so the process the install starts can say `done`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PushRecord {
    pub push_id: String,
    /// The version it installs, bare.
    pub version: String,
    /// When it was written, unix seconds.
    pub at_unix: u64,
}

impl PushRecord {
    /// Whether it still answers for its push ([`PUSH_RECORD_FRESH`]; one dated more
    /// than 5 min ahead of this clock does not), under an id the report may repeat.
    fn is_fresh(&self, now_unix: u64) -> bool {
        now_unix.saturating_sub(self.at_unix) <= PUSH_RECORD_FRESH.as_secs()
            && self.at_unix <= now_unix.saturating_add(300)
            && push_id_ok(&self.push_id)
    }

    /// Its push, answered `state`.
    fn answer(&self, state: &str) -> roomler_ai_remote_control::models::UpdateWaitWord {
        roomler_ai_remote_control::models::UpdateWaitWord {
            push_id: self.push_id.clone(),
            state: state.to_string(),
            waits_for: Vec::new(),
            until_unix: None,
            version: Some(self.version.clone()),
        }
    }
}

/// How long a [`PushRecord`] answers for its push.
pub(crate) const PUSH_RECORD_FRESH: Duration = Duration::from_secs(3600);

/// The record's path: `update-push` beside `update-attempt`.
fn push_record_path() -> Option<PathBuf> {
    crate::logging::log_dir().map(|d| d.join("update-push"))
}

/// FR-156 P2b — keep `record` for the next start. Best-effort, as the marker.
pub(crate) fn record_push(record: &PushRecord) {
    if let Some(p) = push_record_path() {
        record_push_at(&p, record);
    }
}

/// [`record_push`] at `path`.
fn record_push_at(path: &std::path::Path, record: &PushRecord) {
    let Ok(bytes) = serde_json::to_vec(record) else {
        return;
    };
    // FR-145 P2 — in a process that holds its `service-logs`, by handle.
    #[cfg(windows)]
    if let Some((held, name)) = crate::logging::held_logs::held_file(path) {
        if let Err(e) = held.write_file(name, &bytes) {
            tracing::warn!(error = %e, path = %path.display(), "could not write the push record");
        }
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = std::fs::write(path, bytes) {
        tracing::warn!(error = %e, path = %path.display(), "could not write the push record");
    }
}

/// The largest record read: an id, a version and a number.
const PUSH_RECORD_MAX_BYTES: u64 = 1024;

/// FR-156 P2b — the push record the last install left, if any.
pub(crate) fn read_push_record() -> Option<PushRecord> {
    #[cfg(test)]
    if let Some(here) = PUSH_RECORD_HERE.with(|r| r.borrow().clone()) {
        return Some(here);
    }
    read_push_record_at(&push_record_path()?)
}

#[cfg(test)]
thread_local! {
    /// `Some(record)` is the push the last process installed for, on this thread.
    static PUSH_RECORD_HERE: std::cell::RefCell<Option<PushRecord>> =
        const { std::cell::RefCell::new(None) };
}

/// [`read_push_record`] at `path`: bounded, and strict.
fn read_push_record_at(path: &std::path::Path) -> Option<PushRecord> {
    #[cfg(windows)]
    if let Some((held, name)) = crate::logging::held_logs::held_file(path) {
        let bytes = held.read_file(name, PUSH_RECORD_MAX_BYTES).ok()??;
        return serde_json::from_slice(&bytes).ok();
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(PUSH_RECORD_MAX_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// FR-156 P2b — the `done` word a start says for the push the last process
/// installed: when this process runs the version the record names. The record is a
/// fresh one ([`PushRecord::is_fresh`]). Pure.
pub(crate) fn done_word(
    record: Option<&PushRecord>,
    running: &str,
) -> Option<roomler_ai_remote_control::models::UpdateWaitWord> {
    record
        .filter(|record| bare_version(running) == record.version)
        .map(|record| record.answer(roomler_ai_remote_control::models::UpdateWaitWord::DONE))
}

/// FR-156 P2b — who installs this daemon's updates, as the verb reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum InstallPath {
    /// This daemon, in-process: it runs a push's wait itself.
    Itself,
    /// A root update helper: a Mac's, or a per-user Linux daemon's under its
    /// helper. The push is forwarded; the helper's wait is P2b2's and P2c's.
    Helper,
    /// Nobody until a helper is enabled: a per-user Linux daemon that cannot install.
    Nowhere,
}

/// FR-156 P2b — whether a daemon says `update-wait` (W16): with the switch on
/// (`waits`), auto-update on (`takes_triggers`), where this daemon installs
/// itself, so its own loop runs the push's wait. A Mac's or a per-user Linux
/// daemon's helper installs as before P2b until P2c and P2b2. Pure.
pub(crate) fn update_wait_verb(waits: bool, takes_triggers: bool, path: InstallPath) -> bool {
    waits && takes_triggers && path == InstallPath::Itself
}

/// Who installs this daemon's updates: Windows' daemon itself, a Mac's helper,
/// and on Linux what [`linux_owner`] decided at the start.
pub(crate) fn install_path() -> InstallPath {
    #[cfg(target_os = "linux")]
    {
        linux_owner().path()
    }
    #[cfg(target_os = "macos")]
    {
        InstallPath::Helper
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        InstallPath::Itself
    }
}

/// FR-156 P2b — whether this enrollment's caps say `update-wait`: the
/// primary's, on a daemon whose loop runs a push's wait.
pub(crate) fn advertises_update_wait(is_primary: bool) -> bool {
    is_primary && update_wait_verb(push_waits(), UPDATE_TRIGGER.get().is_some(), install_path())
}

/// FR-156 P2b — `update-wait` written into, or taken out of, `rpc`.
pub(crate) fn apply_update_wait_verb(rpc: &mut Vec<String>, on: bool) {
    let word = roomler_ai_remote_control::models::RpcCap::UpdateWait.wire();
    if !on {
        rpc.retain(|w| w != word);
    } else if !rpc.iter().any(|w| w == word) {
        rpc.push(word.to_string());
    }
}

// ─── macOS update half (`com.roomler.update` + `update-helper`) ──────────
//
// `installer -target /` needs root and the DEFAULT macOS install is the
// per-user LaunchAgent alone, so an in-process self-update is structurally
// impossible there (and on two-half Macs the exit-to-update dance raced
// launchd — field 2026-08-24/25: four UpdateNow pushes knocked the MacBook
// offline). The fix is a THIRD launchd unit the pkg installs by default:
// a root, non-long-running helper that owns check+download+verify+install,
// with the agents reduced to touching a wake file. No agent process is ever
// the installer's parent and none exits for an update — the pkg postinstall
// re-bootstraps both halves.

/// The wake file the agents touch and `com.roomler.update`'s `WatchPaths`
/// watches. Lives in the sticky world-writable /var/tmp ON PURPOSE: the
/// per-user agent is not root, and the file is a pure WAKE SIGNAL —
/// **its content is deliberately ignored**. Anything else would hand every
/// local user a primitive: a pin honoured from here would let an
/// unprivileged writer make root install a GENUINE-BUT-OLD release (the
/// exact downgrade class `artifact_version` closed on Windows). Whoever
/// writes it can cause an update CHECK, never choose what gets installed.
pub const MACOS_UPDATE_TRIGGER: &str = "/private/var/tmp/roomler-update-check";

/// FR-96 — the Linux twin of [`MACOS_UPDATE_TRIGGER`], watched by
/// `roomler-update.path`. The same rules for the same reasons: a WAKE whose
/// content is never read.
pub const LINUX_UPDATE_TRIGGER: &str = "/var/tmp/roomler-update-check";

/// #5125 — beside the wake file: somebody named the release this device holds back,
/// so the helper's next run tries it once more. As the wake file it names nothing, and
/// its content is never read: the helper still installs only the feed's newest
/// release. What a local user can do with it is what they could do before there was a
/// held release: have the newest one tried.
fn try_again_path(wake: &std::path::Path) -> PathBuf {
    let mut path = wake.as_os_str().to_owned();
    path.push("-held");
    path.into()
}

/// Ask the root update helper to try the release it holds back once more. The wake is
/// the caller's next step.
pub fn ask_helper_to_try_again() -> std::io::Result<()> {
    queue_update_check_at(&try_again_path(std::path::Path::new(update_trigger_path())))
}

/// When somebody asked for the held release at `ask`. `None`: nobody did, or what lies
/// there is no file.
#[cfg(unix)]
fn ask_made(ask: &std::path::Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(ask)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .and_then(|m| u64::try_from(m.mtime()).ok())
}

/// Take away whatever lies at `ask`, as the wake beside it is taken ([`consume_wake`]).
/// The folder is everybody's, so only root can: another account's file or a folder left
/// there would keep every later ask of a person's daemon out.
#[cfg(unix)]
fn take_ask_away(ask: &std::path::Path) {
    if let WakeConsumed::Stuck(e) = consume_wake(ask) {
        tracing::warn!(error = %e, path = %ask.display(), "update-helper: what lies at the ask's path stays");
    }
}

/// A Mac helper's cycle that `began` then is over: whatever lies at `ask` goes, but for an
/// ask that was made since. The cycle did not know of that one, so the next run judges it.
/// One dated later than `now` is none.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn take_ask_known_to(began: u64, ask: &std::path::Path, now: u64) {
    if !ask_made(ask).is_some_and(|at| at > began && at <= now) {
        take_ask_away(ask);
    }
}

/// The helper's rule for this run: try the held release again when somebody `asked` later
/// than all that `before` knows, the records as the run found them. An older ask was
/// answered, or came before that release was held. A time that is still to come says
/// nothing: the clock was ahead when a record was written, and an ask dated ahead would be
/// later than every try that follows it.
#[cfg(any(unix, test))]
fn helper_rule(
    asked: Option<u64>,
    before: &[crate::held_release::Record],
    now_unix: u64,
) -> HeldRule {
    let last = before
        .iter()
        .flat_map(|record| [record.since_unix, record.last_try_unix])
        .filter(|at| *at <= now_unix)
        .max()
        .unwrap_or(0);
    if asked.is_some_and(|at| at > now_unix) {
        tracing::warn!(
            "update-helper: an ask for the held release is dated later than now; it is no ask"
        );
        return HeldRule::LeaveAlone;
    }
    if asked.is_some_and(|at| at > last) {
        tracing::warn!("update-helper: asked for the release this device holds back");
        HeldRule::TryAgain
    } else {
        HeldRule::LeaveAlone
    }
}

/// The Linux helper's start, with `installed` the release it finds: its records brought up
/// to date, and its rule. The ask is read against the records from before: that an older
/// release was put back is noted only now, and an ask that followed it is no older ask.
/// The ask goes here, whatever the run then does, so it never answers for a later release.
/// A run that ends before this (opted out, just installed, a system install's) leaves it,
/// and the next run judges it by its time.
#[cfg(any(target_os = "linux", all(test, unix)))]
fn helper_opens(
    store: &crate::held_release::Store,
    ask: &std::path::Path,
    installed: &str,
) -> HeldRule {
    let before = store.records();
    store.helper_starts(installed);
    // The clock after the ask's own time: one that is made meanwhile is not of a time to come.
    let asked = ask_made(ask);
    let rule = helper_rule(asked, &before, now_unix());
    take_ask_away(ask);
    rule
}

/// The helper's run under `rule` ended before it could install anything: the feed was not
/// reached, or the download failed. An ask it had is used up all the same.
#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn say_an_unanswered_ask(rule: HeldRule) {
    if rule == HeldRule::TryAgain {
        tracing::warn!(
            "update-helper: the ask for the held release is used up by this run, which did not \
             get to install it; to ask again, run `{}`",
            crate::held_release::RETRY
        );
    }
}

/// Where the ask for a held release lies for this platform's helper.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn helper_ask() -> PathBuf {
    try_again_path(std::path::Path::new(update_trigger_path()))
}

/// How the helper's install of `version` ended, in the held release's record; and the
/// ask to try it again is answered.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn helper_install_ended<T>(version: &str, started_unix: u64, ended: &Result<T>) {
    let store = crate::held_release::Store::here();
    crate::held_release::package_install_ended(&store, version, started_unix, ended);
    take_ask_away(&helper_ask());
}

/// The wake file this platform's root update helper watches.
pub fn update_trigger_path() -> &'static str {
    if cfg!(target_os = "macos") {
        MACOS_UPDATE_TRIGGER
    } else {
        LINUX_UPDATE_TRIGGER
    }
}

/// FR-96 P2a — where `systemctl enable` (and `enable --runtime`) puts the
/// links for the root helper's two wake sources: each unit's `WantedBy=`
/// target's `.wants` directory (locked to the units by
/// `the_enable_links_are_where_systemctl_enable_puts_the_units`).
///
/// A file check, deliberately not `systemctl is-enabled`: it needs no bus and
/// no child process, and it reads the same under the per-user unit's sandbox.
#[cfg(target_os = "linux")]
const UPDATE_HELPER_ENABLE_LINKS: [&str; 4] = [
    "/etc/systemd/system/paths.target.wants/roomler-update.path",
    "/etc/systemd/system/timers.target.wants/roomler-update.timer",
    "/run/systemd/system/paths.target.wants/roomler-update.path",
    "/run/systemd/system/timers.target.wants/roomler-update.timer",
];

/// The first of `links` that leads to a unit file, if any — a host whose root
/// update helper is enabled.
///
/// `exists()` FOLLOWS the link, on purpose: a link left dangling by a removed
/// package is not an enabled helper, and treating it as one would stop this
/// daemon updating at all (it would forward wakes nobody hears).
#[cfg(target_os = "linux")]
fn helper_enable_link_in(links: &[&std::path::Path]) -> Option<PathBuf> {
    links.iter().find(|l| l.exists()).map(|l| l.to_path_buf())
}

/// FR-96 P5 — a system install: `roomlerd.service` (`WantedBy=multi-user.target`)
/// enabled, read by link as [`UPDATE_HELPER_ENABLE_LINKS`] reads the helper's.
/// The helper steps aside there, because that root daemon installs its own
/// updates. Locked to the unit by `the_system_daemon_links_are_its_install_target`.
#[cfg(target_os = "linux")]
const SYSTEM_DAEMON_ENABLE_LINKS: [&str; 2] = [
    "/etc/systemd/system/multi-user.target.wants/roomlerd.service",
    "/run/systemd/system/multi-user.target.wants/roomlerd.service",
];

/// FR-96 P5 — does this process run with `no_new_privs`? A per-user daemon
/// under its unit's `NoNewPrivileges=true` does. The kernel then ignores the
/// setuid bit of everything it spawns: pkexec says "must be setuid root", and
/// sudo says the flag "prevents sudo from running as root" (measured on Ubuntu
/// 26.04, 2026-10-15).
#[cfg(target_os = "linux")]
fn no_new_privs() -> bool {
    // SAFETY: PR_GET_NO_NEW_PRIVS takes no pointer and only reads a flag.
    unsafe { libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) == 1 }
}

/// FR-96 P5 — can THIS process install a release itself? Root can. A non-root
/// process can try the `.deb` ladder (pkexec, then `sudo -n`) only without
/// `no_new_privs`: a daemon started by hand, say. Under its unit, nothing it
/// spawns can elevate. Pure, so the rule is a unit test.
#[cfg(target_os = "linux")]
fn can_install_in_process(euid: u32, no_new_privs: bool) -> bool {
    euid == 0 || !no_new_privs
}

/// FR-96 P5 — how often a daemon waiting for the helper looks for it: the
/// check is one `stat` per link.
#[cfg(target_os = "linux")]
const HELPER_RECHECK: Duration = Duration::from_secs(10 * 60);

/// What turns updates on for a daemon that cannot install them itself.
#[cfg(target_os = "linux")]
const ENABLE_THE_HELPER: &str = "sudo systemctl enable --now roomler-update.timer roomler-update.path \
    (or reinstall the .deb, or re-run install.sh)";

/// FR-96 P5 — the [`run_periodic`] body of a per-user daemon that cannot install
/// (it runs with `no_new_privs`) on a host whose root update helper is off.
///
/// It downloads nothing and installs nothing: the in-process path would fetch
/// every release only to fail pkexec and sudo. It says once what turns updates
/// on, and again for each push. It hands over to the helper as soon as one is
/// enabled, on the next push or within [`HELPER_RECHECK`], with no restart: that
/// push is forwarded, and so is every later one.
#[cfg(target_os = "linux")]
async fn wait_for_the_helper(
    shutdown: tokio::sync::watch::Receiver<bool>,
    trigger_rx: tokio::sync::mpsc::Receiver<UpdateAsk>,
    interval: Duration,
) {
    tracing::warn!(
        how = ENABLE_THE_HELPER,
        "auto-updater: this daemon cannot install updates — it runs with no_new_privs (its \
         unit's NoNewPrivileges), so pkexec and sudo cannot elevate — and the root update helper \
         is not enabled. Nothing is downloaded until the helper is on"
    );
    wait_for_the_helper_with(
        std::path::Path::new(LINUX_UPDATE_TRIGGER),
        || helper_enable_link_in(&UPDATE_HELPER_ENABLE_LINKS.map(std::path::Path::new)),
        interval.min(HELPER_RECHECK),
        shutdown,
        trigger_rx,
    )
    .await
}

/// [`wait_for_the_helper`] against an explicit wake path and helper probe, so
/// a test can turn the helper on mid-wait.
#[cfg(target_os = "linux")]
async fn wait_for_the_helper_with(
    wake: &std::path::Path,
    helper_on: impl Fn() -> Option<PathBuf>,
    recheck: Duration,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    mut trigger_rx: tokio::sync::mpsc::Receiver<UpdateAsk>,
) {
    loop {
        let asked = tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() { return; }
                continue;
            }
            _ = tokio::time::sleep(recheck) => None,
            maybe = trigger_rx.recv() => {
                // The sender lives in a process-wide OnceLock, so a closed
                // channel is unreachable in practice; never hot-loop on one.
                let Some(ask) = maybe else { return };
                Some(ask.label())
            }
        };
        let Some(link) = helper_on() else {
            if let Some(asked) = asked {
                tracing::warn!(
                    how = ENABLE_THE_HELPER,
                    "{asked} received, but this daemon cannot install updates and the root \
                     update helper is not enabled"
                );
            }
            continue;
        };
        tracing::info!(
            enabled_by = %link.display(),
            "auto-updater: the root update helper is enabled now — handing updates to it"
        );
        if let Some(asked) = asked {
            match queue_update_check_at(wake) {
                Ok(()) => tracing::info!(
                    trigger = %wake.display(),
                    "{asked} queued for the root update helper (roomler-update.service); \
                     watch `journalctl -u roomler-update.service`"
                ),
                Err(e) => tracing::warn!(error = %e, "could not write the update-helper wake file"),
            }
        }
        return forward_triggers_to(wake, &ask_book(), shutdown, trigger_rx).await;
    }
}

/// Who installs this Linux daemon's updates (FR-96 P2a).
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq)]
enum UpdateOwner {
    /// The root helper; this daemon forwards pushes to its wake file. Carries
    /// the enable link that said so, for the log line.
    Helper(PathBuf),
    /// This daemon, in-process, as before FR-96 — and why.
    InProcess(&'static str),
    /// A ROOT daemon on a host whose helper is ALSO enabled. It keeps
    /// installing (AC4: a system install is unchanged), and the caller warns:
    /// two updaters can race on the package manager's lock.
    InProcessBesideHelper(PathBuf),
}

/// FR-156 P2b — who installs this Linux daemon's updates, decided once, at
/// the first read: [`run_periodic`] takes its body from it at the daemon's
/// start, and the verb ([`install_path`]) reads the same answer, so the caps
/// never say a wait this loop does not run.
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct LinuxOwner {
    owner: UpdateOwner,
    /// `ROOMLERD_UPDATE_HELPER` (FR-96's kill switch).
    helper_switch: bool,
    /// This process can install a release itself ([`can_install_in_process`]).
    can_install: bool,
}

#[cfg(target_os = "linux")]
impl LinuxOwner {
    /// The install path this owner gives. FR-96 P5: a per-user daemon that
    /// cannot install, on a host whose helper is off, waits for the helper
    /// ([`wait_for_the_helper`]); not under the helper's kill switch, which is
    /// AC7's "today's behaviour exactly".
    fn path(&self) -> InstallPath {
        match &self.owner {
            UpdateOwner::Helper(_) => InstallPath::Helper,
            UpdateOwner::InProcess(_) if self.helper_switch && !self.can_install => {
                InstallPath::Nowhere
            }
            UpdateOwner::InProcess(_) | UpdateOwner::InProcessBesideHelper(_) => {
                InstallPath::Itself
            }
        }
    }
}

/// This process's [`LinuxOwner`].
#[cfg(target_os = "linux")]
fn linux_owner() -> &'static LinuxOwner {
    static OWNER: std::sync::OnceLock<LinuxOwner> = std::sync::OnceLock::new();
    OWNER.get_or_init(|| {
        // SAFETY: geteuid takes no arguments and cannot fail.
        let euid = unsafe { libc::geteuid() };
        let enabled = helper_enable_link_in(&UPDATE_HELPER_ENABLE_LINKS.map(std::path::Path::new));
        let helper_switch = tunnel_core::env::flag("UPDATE_HELPER", true);
        LinuxOwner {
            owner: decide_update_owner(euid, helper_switch, enabled),
            helper_switch,
            can_install: can_install_in_process(euid, no_new_privs()),
        }
    })
}

/// FR-96 P2a — pure, so every combination is a unit test.
///
/// - A **root** daemon installs its own updates, helper or not. The helper is
///   the root half of a PER-USER install; a system install already has one.
/// - `ROOMLERD_UPDATE_HELPER=0` (`helper_switch == false`) gives back today's
///   in-process path exactly — FR-96's kill switch.
/// - Otherwise a per-user daemon steps aside iff the helper is enabled.
///
/// ⚠️ The safe direction on doubt is IN-PROCESS: a wrong "helper" answer
/// freezes the host (it forwards wakes nobody hears — #2046 again), while a
/// wrong "in-process" answer costs a failed pkexec at most, and the helper's
/// own timer still runs if it exists.
#[cfg(target_os = "linux")]
fn decide_update_owner(euid: u32, helper_switch: bool, enabled_by: Option<PathBuf>) -> UpdateOwner {
    if euid == 0 {
        return match enabled_by {
            Some(link) => UpdateOwner::InProcessBesideHelper(link),
            None => UpdateOwner::InProcess("a root daemon installs its own updates"),
        };
    }
    if !helper_switch {
        return UpdateOwner::InProcess(
            "ROOMLERD_UPDATE_HELPER=0 — the in-process path, as before FR-96",
        );
    }
    match enabled_by {
        Some(link) => UpdateOwner::Helper(link),
        None => UpdateOwner::InProcess(
            "the root update helper is not enabled on this host (roomler-update.path / .timer)",
        ),
    }
}

/// Touch the update-helper wake file. Portable (plain fs) so the forwarder
/// type-checks on every platform; called at runtime on macOS, and on Linux by
/// a per-user daemon whose host has the root helper enabled (FR-96 P2a,
/// through [`forward_triggers`]).
///
/// O_NOFOLLOW + O_EXCL-free create: /var/tmp is sticky, another local user
/// could have planted a symlink at this exact name — refuse to write
/// through it rather than clobber whatever it points at with our bytes.
pub fn queue_update_check() -> std::io::Result<()> {
    queue_update_check_at(std::path::Path::new(update_trigger_path()))
}

/// [`queue_update_check`] against an explicit path, so the `O_NOFOLLOW` rule
/// can be exercised without touching the real `/var/tmp`.
pub(crate) fn queue_update_check_at(path: &std::path::Path) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut f = opts.open(path)?;
    // Timestamp only — human courtesy for whoever cats the file. The helper
    // never reads it (see the const doc: content is not trusted).
    writeln!(f, "{}", chrono::Utc::now().to_rfc3339())
}

/// The records of the release this device holds back, as this process reads them.
fn held_here() -> Vec<crate::held_release::Record> {
    #[cfg(test)]
    if let Some(here) = HELD_HERE.with(|h| h.borrow().clone()) {
        return here;
    }
    crate::held_release::Store::here().records()
}

#[cfg(test)]
thread_local! {
    /// `Some(records)` is what this device holds back on this thread, as
    /// [`TRIGGER_HERE`] is the trigger.
    static HELD_HERE: std::cell::RefCell<Option<Vec<crate::held_release::Record>>> =
        const { std::cell::RefCell::new(None) };
}

/// #5125 — whether a push that names `tag` names the newest release held back here: the one
/// the root helper would install if it is asked. An ask names none, so a pin on an older one
/// that is held back too would have the newest tried again.
///
/// Where the newest held one was pulled, this goes the wrong way round: a pin on the older
/// held one, which the feed offers then, is ignored, and a pin on the pulled one makes the
/// helper try that older one, which nobody named. `--retry-held` on the device says what is
/// meant.
fn pins_the_held_release(tag: &str, records: Vec<crate::held_release::Record>) -> bool {
    crate::held_release::to_tell(&records, env!("CARGO_PKG_VERSION"))
        .is_some_and(|newest| parse_version(&newest.version) == parse_version(tag))
}

/// The [`run_periodic`] body wherever a root update helper owns updates:
/// forward every ask, an `rc:agent.update` push or the outage recheck
/// ([`UpdateAsk`]), to the wake file and do nothing else. The periodic
/// cadence lives in the helper's own schedule (the plist's `StartInterval` on
/// macOS, `roomler-update.timer` on Linux) — ONE owner of
/// "check+download+verify+install", zero in-process installs.
///
/// Taken by every macOS agent, and from FR-96 P2a by a Linux per-user daemon
/// on a host whose helper is enabled ([`decide_update_owner`]). Compiles on
/// every platform (portable tokio + fs) so the whole updater keeps
/// type-checking in cross-platform CI lanes.
async fn forward_triggers(
    shutdown: tokio::sync::watch::Receiver<bool>,
    trigger_rx: tokio::sync::mpsc::Receiver<UpdateAsk>,
) {
    forward_triggers_to(
        std::path::Path::new(update_trigger_path()),
        &ask_book(),
        shutdown,
        trigger_rx,
    )
    .await
}

/// [`forward_triggers`] against an explicit wake path and [`AskBook`], so a
/// test can prove a push writes the wake file and takes no install path at
/// all. FR-151: an operator's push is recorded in `book` before the wake
/// file is written, so the helper it wakes reads the push; the outage
/// recheck records nothing, and is a plain wake.
async fn forward_triggers_to(
    wake: &std::path::Path,
    book: &AskBook,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    mut trigger_rx: tokio::sync::mpsc::Receiver<UpdateAsk>,
) {
    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() { return; }
            }
            maybe = trigger_rx.recv() => {
                let Some(ask) = maybe else { return };
                let asked = ask.label();
                // FR-151 — before the wake file, so the helper it wakes reads
                // the push. The recheck is a plain wake: nothing recorded.
                if let UpdateAsk::Operator(push) = &ask {
                    book.record(AskedBy::Operator {
                        pin: push.pin.clone(),
                    });
                }
                if let UpdateAsk::Operator(Push { pin: Some(tag), .. }) = &ask
                    && pins_the_held_release(tag, held_here())
                {
                    // #5125 — the one pin the helper can follow: the newest release,
                    // which it leaves alone until somebody names it.
                    match queue_update_check_at(&try_again_path(wake)) {
                        Ok(()) => tracing::warn!(
                            %tag,
                            "rc:agent.update names the release this device holds back: the root \
                             update helper tries it again, while it is the newest"
                        ),
                        Err(e) => tracing::warn!(
                            error = %e,
                            %tag,
                            "could not ask the root update helper for the release it holds back; \
                             it clears what is in the way at its next run"
                        ),
                    }
                } else if let UpdateAsk::Operator(Push { pin: Some(tag), .. }) = ask {
                    // Deliberate: pins do NOT cross the trigger boundary
                    // (see MACOS_UPDATE_TRIGGER — content is untrusted).
                    // The helper installs LATEST, or leaves it alone (#5125); a
                    // pinned downgrade is a manual root install by design, on
                    // both platforms.
                    if cfg!(target_os = "macos") {
                        tracing::warn!(
                            %tag,
                            "rc:agent.update pin ignored on macOS — the update helper installs \
                             the latest release, unless this device holds it back; pinned \
                             installs are manual (sudo installer -pkg …)"
                        );
                    } else {
                        tracing::warn!(
                            %tag,
                            "rc:agent.update pin ignored — the root update helper \
                             (roomler-update.service) installs the latest release, unless \
                             this device holds it back; a pinned install is manual \
                             (sudo apt-get install ./<deb>, or the tarball)"
                        );
                    }
                }
                // RETIRED-NAME-ANCHOR(2): the anchor now covers only this comment's own
                // mention of the legacy paths. FR-46 P5a moved the live strings below to
                // /var/log/roomler and /etc/roomler; the legacy /var/log/roomler-agent and
                // /etc/roomler-agent are migrated by the .pkg postinstall. docs/fr/FR-46
                match queue_update_check_at(wake) {
                    // #4484 — the file is written, and nobody reads it.
                    Ok(()) if cfg!(target_os = "macos") && !crate::helper_gate::helper_here() => {
                        tracing::warn!(
                            "{asked} installs nothing: this Mac has no update helper \
                             (com.roomler.update), so updates are manual (sudo roomlerd \
                             self-update)"
                        );
                    }
                    Ok(()) if cfg!(target_os = "macos") => tracing::info!(
                        trigger = %wake.display(),
                        "{asked} queued for the root update helper (com.roomler.update); \
                         watch /var/log/roomler/update.log"
                    ),
                    Ok(()) => tracing::info!(
                        trigger = %wake.display(),
                        "{asked} queued for the root update helper (roomler-update.service); \
                         watch `journalctl -u roomler-update.service`"
                    ),
                    Err(e) if cfg!(target_os = "macos") => tracing::warn!(
                        error = %e,
                        "could not write the update-helper wake file — if this Mac has \
                         /etc/roomler/disable-auto-update set, updates are manual"
                    ),
                    // FR-96 P2a — on Linux the likely cause is the unit's own
                    // sandbox: a `roomler.service` from before P2a has no
                    // `ReadWritePaths=-/var/tmp`, and ProtectSystem=strict makes
                    // /var/tmp read-only (EROFS) wherever the user manager
                    // applies it (Fedora). Nothing is lost but latency.
                    Err(e) => tracing::warn!(
                        error = %e,
                        wake = %wake.display(),
                        "could not write the update-helper wake file — the check waits for the \
                         helper's own timer (every 6 h). Read-only file system = this daemon's \
                         unit predates FR-96 P2a: re-run install.sh to refresh it"
                    ),
                }
            }
        }
    }
}

// The operator's opt-out, current path first.
// FR-46 P5a — dual-read, and the SENSE is what makes it mandatory: this is
// an OPT-OUT. Reading only the current path would auto-update a host whose
// operator opted out under the legacy one, which is the one outcome the
// marker exists to prevent. The .pkg postinstall migrates the directory, so
// the legacy arm is normally dead; it covers a host whose move could not
// happen and a helper still running from before the migration.
// RETIRED-NAME-ANCHOR(6): the legacy opt-out marker, honoured as a fallback.
// Deletable once no host can still have one. docs/fr/FR-46
pub(crate) const OPT_OUT_MARKERS: [&str; 2] = [
    "/etc/roomler/disable-auto-update",
    "/etc/roomler-agent/disable-auto-update",
];

/// #2901 — the opt-out marker present on this host, if any. One list, read by
/// the root update helper AND by a daemon deciding whether to arm its own
/// updater. Before #2901 only the helper read it, so a Linux SYSTEM install,
/// whose root daemon installs its own updates, kept updating itself (and kept
/// moving its companion package, FR-117) on a host frozen the documented way.
/// Unix only: the markers are `/etc` paths, and Windows has no such opt-out.
pub fn opt_out_marker() -> Option<&'static str> {
    #[cfg(unix)]
    {
        opt_out_marker_in(|p| std::path::Path::new(p).exists())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg_attr(not(any(unix, test)), allow(dead_code))]
fn opt_out_marker_in(exists: impl Fn(&str) -> bool) -> Option<&'static str> {
    OPT_OUT_MARKERS.iter().copied().find(|p| exists(p))
}

/// #2901 — whether this daemon arms its own updater at its start, and if not,
/// which of the two opt-outs said so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoUpdate {
    On,
    /// `auto_update = false` or `ROOMLERD_AUTO_UPDATE=0`.
    OffBySetting,
    /// The operator's marker file: updates on this host are manual.
    OptedOut(&'static str),
}

/// #2901 — the start-up decision, pure so a test can pin it without starting a
/// daemon. `setting` is the resolved
/// `AUTO_UPDATE` value (config key or env); `marker` is [`opt_out_marker`].
/// Either opt-out turns the updater off. A setting that says off is reported
/// first, because it is the one the operator set on this daemon.
pub fn auto_update_decision(setting: Option<&str>, marker: Option<&'static str>) -> AutoUpdate {
    let on_by_setting = setting
        .map(|v| !matches!(v, "0" | "false" | "no" | "off"))
        .unwrap_or(true);
    if !on_by_setting {
        return AutoUpdate::OffBySetting;
    }
    match marker {
        Some(m) => AutoUpdate::OptedOut(m),
        None => AutoUpdate::On,
    }
}

/// `roomlerd update-helper` — the body of `com.roomler.update` on macOS, and
/// of `roomler-update.service` on Linux (FR-96).
///
/// Root-only, single-shot: consume the wake file, honour the opt-out marker
/// and the install-storm cooldown, then check → download → verify → install,
/// **waiting** on the install (unlike every agent-side spawn there is nothing
/// here the install replaces-and-restarts, so waiting is safe and gives the
/// real outcome).
/// - macOS: `installer -pkg … -target /`, whose postinstall restarts the agent
///   halves.
/// - Linux: the root ladder the in-process updater uses on a system install
///   (`apt-get`/`dpkg`, or the tarball's own placement). A per-user daemon runs
///   the new binary from its next restart.
///
/// FR-151: `stop` resolves on SIGTERM. Only the Mac's gate polls it, while
/// it reads the halves and while it waits, so the handler is installed then
/// and not before; Linux never polls it.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub async fn run_update_helper(stop: impl std::future::Future<Output = ()>) -> anyhow::Result<()> {
    use anyhow::bail;

    // SAFETY: geteuid takes no arguments and cannot fail.
    let euid = unsafe { libc::geteuid() };
    if euid != 0 {
        bail!(
            "update-helper must run as root (launchd's system domain on macOS, \
             roomler-update.service on Linux); euid={euid}. It is the body of that \
             unit, not meant to be run by hand except as `sudo roomlerd update-helper`."
        );
    }

    // Consume the wake file FIRST, unconditionally, content unread, before any
    // gate below — so a wake that loses to the cooldown does not re-fire the
    // job, and a `systemctl stop` during the Linux gate's sleep finds the file
    // already gone and does not re-trigger the path unit.
    #[cfg(target_os = "macos")]
    let wake = {
        // The helper keeps its own file at the wake path and reads a wake as a
        // change to it, so its own consume no longer starts launchd again;
        // anything else at the path is replaced once (#4372, `helper_gate::wake`).
        crate::helper_gate::wake::settle(std::path::Path::new(update_trigger_path()), euid)
    };
    #[cfg(target_os = "linux")]
    {
        match consume_wake(std::path::Path::new(LINUX_UPDATE_TRIGGER)) {
            WakeConsumed::Nothing | WakeConsumed::Removed => {}
            WakeConsumed::MovedAside { cleanup: None } => tracing::warn!(
                "update-helper: a non-file was planted at the wake path; moved aside and removed"
            ),
            WakeConsumed::MovedAside { cleanup: Some(e) } => tracing::warn!(
                error = %e,
                "update-helper: moved a planted wake-path entry aside but could not remove it"
            ),
            WakeConsumed::Stuck(e) => tracing::warn!(
                error = %e,
                path = LINUX_UPDATE_TRIGGER,
                "update-helper: could not consume the wake path (a mount point planted there?); \
                 continuing — the path unit does not fail, the helper re-runs each gap"
            ),
        }

        // launchd's ThrottleInterval twin: space runs ≥ UPDATE_HELPER_MIN_GAP
        // apart whatever a local user does to the wake path. BEFORE the opt-out
        // and cooldown early-exits below — else an opted-out or cooled-down host
        // would return in milliseconds per wake, and a re-touching user is back
        // at the path unit's trigger limit. A broken or absent stamp means the
        // FULL gap (fail-safe: it can only slow us, never let us spin).
        let now = std::time::SystemTime::now();
        let wait = match update_helper_gate_marker_path() {
            Some(stamp) => helper_gate_wait_at(&stamp, now, UPDATE_HELPER_MIN_GAP),
            None => {
                tracing::warn!(
                    "update-helper: no log dir for the run-spacing stamp; waiting the full gap"
                );
                UPDATE_HELPER_MIN_GAP
            }
        };
        if !wait.is_zero() {
            tracing::info!(
                wait_secs = wait.as_secs(),
                "update-helper: spacing this run from the last (ThrottleInterval twin)"
            );
            tokio::time::sleep(wait).await;
        }
        if let Some(stamp) = update_helper_gate_marker_path()
            && let Err(e) = stamp_helper_gate(&stamp)
        {
            tracing::warn!(
                error = %e,
                "update-helper: could not write the run-spacing stamp; the next run waits the full gap"
            );
        }
        // FR-96 P5 — the .deb enables this helper on every install, a system
        // install's too. There the root daemon installs its own updates, so the
        // helper steps aside: one updater per host, whoever enabled what. After
        // the gate, so a flood of wakes is still paced.
        if let Some(link) =
            helper_enable_link_in(&SYSTEM_DAEMON_ENABLE_LINKS.map(std::path::Path::new))
        {
            tracing::info!(
                enabled_by = %link.display(),
                "update-helper: a system install — its root daemon (roomlerd.service) installs its \
                 own updates; stepping aside"
            );
            return Ok(());
        }
    }

    // The operator's opt-out. postinstall removes the launchd unit when this
    // marker is set, but a loaded job can linger until reboot (it must not
    // bootout its own ancestor mid-install) — so the helper honours the
    // marker itself, making the lingering job harmless. The list, and why it
    // dual-reads, is [`OPT_OUT_MARKERS`] — shared with the daemon's own
    // updater since #2901.
    if let Some(marker) = opt_out_marker() {
        tracing::info!(marker = %marker, "auto-update opted out — exiting");
        return Ok(());
    }

    // FR-117 P1 — the companion package follows the INSTALLED daemon, which is
    // this binary (the unit runs /usr/bin/roomlerd). Before the install
    // cooldown, which guards the DAEMON's install: the run a per-user daemon's
    // restart wakes right after an update is exactly the one that must move
    // the companion, and it always falls inside that cooldown. If this run then
    // installs a newer daemon, that daemon's restart wakes the next run.
    #[cfg(target_os = "linux")]
    crate::companion::sync_package().await;

    if recent_update_attempt(STARTUP_UPDATE_COOLDOWN) {
        tracing::info!(
            cooldown_secs = STARTUP_UPDATE_COOLDOWN.as_secs(),
            "update-helper: suppressed by recent-install cooldown"
        );
        return Ok(());
    }

    // FR-151 — a Mac's install restarts both halves: the gate reads them
    // first, and waits in place for live work to end.
    #[cfg(target_os = "macos")]
    {
        mac_gate::run(stop, wake).await
    }
    #[cfg(target_os = "linux")]
    {
        // A per-user Linux install's helper only replaces the binary: the
        // daemon restarts onto it when it reads idle (`replaced_binary`).
        // It never waits, so it never reads the stop signal either.
        drop(stop);
        let store = crate::held_release::Store::here();
        let rule = helper_opens(&store, &helper_ask(), env!("CARGO_PKG_VERSION"));
        match check_once_with(rule, &Asker::Timer).await {
            CheckOutcome::UpToDate { current, latest } => {
                tracing::info!(%current, %latest, "update-helper: up to date");
                Ok(())
            }
            CheckOutcome::HeldBack { why, .. }
            | CheckOutcome::WaitsForRestart { why, .. }
            | CheckOutcome::PutOff { why, .. } => {
                tracing::info!("update-helper: {why}");
                Ok(())
            }
            // #1755 — no early retry here: the unit owns this helper's cadence.
            CheckOutcome::Skipped(reason) | CheckOutcome::Unreachable(reason) => {
                tracing::info!(%reason, "update-helper: check skipped");
                say_an_unanswered_ask(rule);
                Ok(())
            }
            CheckOutcome::UpdateReady {
                current,
                latest,
                installer_path,
            } => install_from_helper(current, latest, installer_path).await,
        }
    }
}

/// FR-151 — the Mac helper's gate, its effects: the lock, the budget's file,
/// the two readings, a cycle and the wait. Every decision is
/// [`crate::helper_gate`]'s, pure and tested on every OS.
#[cfg(target_os = "macos")]
mod mac_gate {
    use super::*;
    use crate::helper_gate::wake::Watch;
    use crate::helper_gate::{self as gate, Budget, HelperArm, Observed, ProbeSaid, Reading, Step};
    use std::future::Future;
    use std::io::{Read as _, Write as _};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::path::Path;
    use std::pin::Pin;

    /// How a cycle ended.
    enum Ended {
        /// It looked, and installed or found nothing to install: exit. An ask for a
        /// held release is answered, but for one made since the cycle began.
        Done,
        /// Opted out, an install just ran, or SIGTERM: exit before the answer. An ask
        /// stays for the next run.
        Left,
        /// It deferred: wait for the next due cycle or a wake.
        Waiting,
    }

    /// The helper's cycles, and its wait between them.
    pub(super) async fn run(stop: impl Future<Output = ()>, mut wake: Watch) -> anyhow::Result<()> {
        tokio::pin!(stop);
        let dir = crate::logging::log_dir();
        let _lock = match dir.as_deref().map(take_lock) {
            Some(Ok(Some(lock))) => Some(lock),
            Some(Ok(None)) => {
                tracing::info!("update-helper: another update helper runs; exiting");
                return Ok(());
            }
            Some(Err(e)) => {
                tracing::warn!(error = %e, "update-helper: its lock could not be taken; going on");
                None
            }
            None => None,
        };
        let path = dir.as_ref().map(|d| d.join(gate::BUDGET_FILE));
        let mut budget = path.as_deref().map_or(Budget::RESET, read_budget);
        let started = std::time::Instant::now();
        let exe = std::env::current_exe().ok();
        let program = exe.as_deref().and_then(program_id);
        let mut stopped = false;
        loop {
            let began = unix_now();
            match cycle(&mut budget, path.as_deref(), &mut stop).await? {
                Ended::Done => {
                    take_ask_known_to(began, &helper_ask(), unix_now());
                    return Ok(());
                }
                Ended::Left => return Ok(()),
                Ended::Waiting => {}
            }
            let last_cycle = std::time::Instant::now();
            loop {
                let seen = Observed {
                    stop: stopped,
                    opt_out: opt_out_marker().is_some(),
                    kill_switch: Path::new(gate::KILL_SWITCH).exists(),
                    program_replaced: program.is_some()
                        && exe.as_deref().and_then(program_id) != program,
                    awake: started.elapsed(),
                    now: unix_now(),
                    wake: wake.look(),
                    since_cycle: last_cycle.elapsed(),
                };
                match gate::next_step(&seen, budget) {
                    Step::Exit(why) => {
                        tracing::info!(
                            ?why,
                            consecutive_defers = budget.defers,
                            "update-helper: stops waiting without installing; the budget \
                             stays for the next run"
                        );
                        return Ok(());
                    }
                    Step::InstallOverAll | Step::Cycle => {
                        // The wake file stays as it is: the baseline becomes
                        // this tick's read, so a write made during the cycle
                        // is the next tick's wake.
                        wake.cycled();
                        break;
                    }
                    Step::Wait(rest) => {
                        tokio::select! {
                            _ = tokio::time::sleep(rest.min(gate::TICK)) => {}
                            _ = stop.as_mut() => stopped = true,
                        }
                    }
                }
            }
        }
    }

    /// One cycle: the cooldown, the probe, the readings and the arm, the
    /// download, the second reading, `installer(8)`.
    async fn cycle<F: Future<Output = ()>>(
        budget: &mut Budget,
        path: Option<&Path>,
        stop: &mut Pin<&mut F>,
    ) -> anyhow::Result<Ended> {
        if let Some(marker) = opt_out_marker() {
            tracing::info!(marker = %marker, "auto-update opted out — exiting");
            return Ok(Ended::Left);
        }
        if recent_update_attempt(STARTUP_UPDATE_COOLDOWN) {
            tracing::info!(
                cooldown_secs = STARTUP_UPDATE_COOLDOWN.as_secs(),
                "update-helper: suppressed by recent-install cooldown"
            );
            return Ok(Ended::Left);
        }
        // Read again in every cycle: it stays while this helper waits for live work.
        let rule = helper_rule(
            ask_made(&helper_ask()),
            &crate::held_release::Store::here().records(),
            unix_now(),
        );
        // SIGTERM ends the cycle at every await before `installer(8)`: once the
        // gate has polled `stop`, the handler holds SIGTERM for the whole run,
        // so nothing else would end a probe or a download that it reaches.
        let probed = tokio::select! {
            biased;
            _ = stop.as_mut() => {
                tracing::info!(
                    "update-helper: SIGTERM while checking; exiting without installing"
                );
                return Ok(Ended::Left);
            }
            probed = probe_once_with(rule, &Asker::Timer) => probed,
        };
        let newer = match probed {
            Ok(newer) => newer,
            Err(CheckOutcome::UpToDate { current, latest }) => {
                tracing::info!(%current, %latest, "update-helper: up to date");
                let after = gate::budget_after_probe(ProbeSaid::UpToDate, *budget);
                save(budget, after, path);
                return Ok(Ended::Done);
            }
            Err(CheckOutcome::Skipped(reason) | CheckOutcome::Unreachable(reason)) => {
                tracing::info!(%reason, "update-helper: check skipped");
                say_an_unanswered_ask(rule);
                return Ok(Ended::Done);
            }
            Err(
                CheckOutcome::HeldBack { why, .. }
                | CheckOutcome::WaitsForRestart { why, .. }
                | CheckOutcome::PutOff { why, .. },
            ) => {
                tracing::info!("update-helper: {why}");
                return Ok(Ended::Done);
            }
            Err(CheckOutcome::UpdateReady { .. }) => return Ok(Ended::Done),
        };
        let now = unix_now();
        let first = if gate::reads_before_install(Path::new(gate::KILL_SWITCH).exists()) {
            let Some((root, person)) = read_halves(stop).await else {
                tracing::info!("update-helper: SIGTERM while reading; exiting without installing");
                return Ok(Ended::Left);
            };
            let arm = gate::helper_arm(&root, &person, *budget, now);
            if let HelperArm::Defer {
                budget: kept,
                counted,
            } = arm
            {
                tracing::warn!(
                    "update-helper: deferring the install: {}",
                    gate::defer_line(&root, &person, kept, now, counted)
                );
                save(budget, kept, path);
                return Ok(Ended::Waiting);
            }
            tracing::info!(
                root = root.word(),
                person = person.word(),
                "update-helper: the install goes ahead"
            );
            arm
        } else {
            tracing::warn!(
                switch = gate::KILL_SWITCH,
                "update-helper: installing over live work with no reading (the kill switch)"
            );
            HelperArm::Install {
                warning: None,
                forced: true,
            }
        };
        let downloaded = tokio::select! {
            biased;
            _ = stop.as_mut() => {
                tracing::info!(
                    "update-helper: SIGTERM while downloading; exiting without installing"
                );
                return Ok(Ended::Left);
            }
            downloaded = download_newer(newer) => downloaded,
        };
        let (current, latest, installer_path) = match downloaded {
            CheckOutcome::UpdateReady {
                current,
                latest,
                installer_path,
            } => (current, latest, installer_path),
            CheckOutcome::Skipped(reason) | CheckOutcome::Unreachable(reason) => {
                tracing::info!(%reason, "update-helper: download skipped");
                say_an_unanswered_ask(rule);
                return Ok(Ended::Done);
            }
            CheckOutcome::HeldBack { why, .. }
            | CheckOutcome::WaitsForRestart { why, .. }
            | CheckOutcome::PutOff { why, .. } => {
                tracing::info!("update-helper: {why}");
                return Ok(Ended::Done);
            }
            CheckOutcome::UpToDate { .. } => return Ok(Ended::Done),
        };
        let arm = match first {
            HelperArm::Install { forced: true, .. } => first,
            _ => {
                let Some((root, person)) = read_halves(stop).await else {
                    tracing::info!(
                        "update-helper: SIGTERM while reading; exiting without installing"
                    );
                    let _ = std::fs::remove_file(&installer_path);
                    return Ok(Ended::Left);
                };
                let arm = gate::second_arm(&first, &root, &person, *budget, now);
                if let HelperArm::Defer {
                    budget: kept,
                    counted,
                } = arm
                {
                    tracing::warn!(
                        "update-helper: deferring the install after the download: {}",
                        gate::defer_line(&root, &person, kept, now, counted)
                    );
                    let _ = std::fs::remove_file(&installer_path);
                    save(budget, kept, path);
                    return Ok(Ended::Waiting);
                }
                arm
            }
        };
        if let HelperArm::Install {
            warning: Some(warning),
            ..
        } = &arm
        {
            tracing::warn!("update-helper: {warning}");
        }
        // One last look before `installer(8)`: a SIGTERM after the last await
        // (a forced install reads no half after its download) ends it too.
        if futures::FutureExt::now_or_never(stop.as_mut()).is_some() {
            tracing::info!("update-helper: SIGTERM before installing; exiting without installing");
            let _ = std::fs::remove_file(&installer_path);
            return Ok(Ended::Left);
        }
        // The budget resets just before `installer(8)` is spawned.
        save(budget, gate::budget_for(&arm, *budget), path);
        install_from_helper(current, latest, installer_path).await?;
        Ok(Ended::Done)
    }

    /// Both halves, or `None` when SIGTERM came first.
    async fn read_halves<F: Future<Output = ()>>(
        stop: &mut Pin<&mut F>,
    ) -> Option<(Reading, Reading)> {
        tokio::select! {
            halves = async { (read_root_half().await, read_persons_half().await) } => Some(halves),
            _ = stop.as_mut() => None,
        }
    }

    /// The root half, over the system socket, kept only when root serves it.
    async fn read_root_half() -> Reading {
        crate::one_row_home::read_live_work(
            async {
                let mut client = tunnel_core::localapi::connect_unix_served_by_root(
                    tunnel_core::localapi::system_socket_path(),
                )
                .await?;
                client.live_work().await
            },
            gate::ASK_TIMEOUT,
        )
        .await
        .reading()
    }

    /// The console person's half, through FR-147's child as that person:
    /// `one-row-home live-work`, read bounded and parsed strictly. Nobody at
    /// the console (the login window is root's) is `not_running`.
    async fn read_persons_half() -> Reading {
        let uid = match std::fs::metadata("/dev/console") {
            Ok(m) if m.uid() == 0 => return Reading::NotRunning,
            Ok(m) => m.uid(),
            Err(e) => {
                tracing::warn!(error = %e, "update-helper: who is at the console could not be read");
                return Reading::NoAnswer;
            }
        };
        let Some(account) = crate::one_row::person_account(uid) else {
            tracing::warn!(
                uid,
                "update-helper: the console's account could not be read"
            );
            return Reading::NoAnswer;
        };
        let verb = crate::one_row_home::Verb::LiveWork;
        let out = match crate::one_row::spawn_person(&account, verb, b"").await {
            Ok(out) => out,
            Err(e) => {
                tracing::warn!(error = %e, uid, "update-helper: the person's live-work child did not run");
                return Reading::NoAnswer;
            }
        };
        match crate::one_row::reply_of(&account, verb, &out) {
            Ok(reply) => reply.live_work.map_or(Reading::NoAnswer, |a| a.reading()),
            Err(fail) => {
                tracing::warn!(why = %fail.why, uid, "update-helper: the person's live-work reply was not read");
                Reading::NoAnswer
            }
        }
    }

    /// One helper at a time: an exclusive `flock` on [`gate::LOCK_FILE`].
    /// `Ok(None)` when another helper holds it.
    fn take_lock(dir: &Path) -> std::io::Result<Option<std::fs::File>> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join(gate::LOCK_FILE))?;
        // SAFETY: flock on a descriptor this process owns; it never blocks.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(file));
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
            Ok(None)
        } else {
            Err(e)
        }
    }

    /// The budget root wrote, or no chain: never through a link, a regular
    /// file only, bounded, parsed strictly ([`Budget::parse`]).
    fn read_budget(path: &Path) -> Budget {
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Budget::RESET,
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "update-helper: the defer budget could not be read; no chain is pending");
                return Budget::RESET;
            }
        };
        let regular = file.metadata().is_ok_and(|m| m.is_file());
        let mut bytes = Vec::new();
        let read = regular
            && (&file)
                .take(gate::BUDGET_MAX_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .is_ok();
        match read.then(|| Budget::parse(&bytes)).flatten() {
            Some(budget) => budget,
            None => {
                tracing::warn!(path = %path.display(), "update-helper: the defer budget is not one root wrote; no chain is pending");
                Budget::RESET
            }
        }
    }

    /// Root's write: a new file of its own (0600), synced, renamed over.
    fn write_budget(path: &Path, budget: &Budget) -> std::io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        let _ = std::fs::remove_file(&tmp);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        file.write_all(&budget.to_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    }

    /// Keep `new` (it counts in memory whatever the write does), and write it.
    fn save(mem: &mut Budget, new: Budget, path: Option<&Path>) {
        if *mem == new {
            return;
        }
        let wrote = gate::keep_budget(mem, new, |budget| match path {
            Some(path) => write_budget(path, budget),
            None => Err(std::io::Error::other("root has no log folder")),
        });
        if let Err(e) = wrote {
            tracing::warn!(error = %e, "update-helper: the defer budget was not written; it counts in memory for this run");
        }
    }

    /// The program's device and inode: another means a manual install.
    fn program_id(path: &Path) -> Option<(u64, u64)> {
        std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }

    fn unix_now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }
}

/// The macOS helper's install: hold the root daemon, then `installer(8)`.
#[cfg(target_os = "macos")]
async fn install_from_helper(
    current: String,
    latest: String,
    installer_path: PathBuf,
) -> anyhow::Result<()> {
    use anyhow::{Context, bail};
    record_update_attempt();
    tracing::warn!(
        %current,
        %latest,
        pkg = %installer_path.display(),
        "update-helper: installing (installer -pkg … -target /)"
    );
    let started_unix = now_unix();
    let status = std::process::Command::new("installer")
        .args(["-pkg"])
        .arg(&installer_path)
        .args(["-target", "/"])
        .status()
        .context("running installer(8)");
    let status = status?;
    // #5125 — an exit of its own that is not 0 is its word on the package; a signal
    // that ended it is not.
    let ended = match status.code() {
        Some(0) => Ok(()),
        Some(code) => {
            Err(crate::held_release::PackageRefused(format!("installer(8) exited {code}")).into())
        }
        None => Err(anyhow::anyhow!("installer(8) was ended: {status}")),
    };
    helper_install_ended(&latest, started_unix, &ended);
    // #3808 — and in the record `roomler status` reads, on either half.
    crate::post_install::mac_record::helper_install_ended(
        &latest,
        &installer_path,
        started_unix,
        ended.map_err(|e| (status.code(), format!("{e:#}"))),
    );
    if !status.success() {
        // Same operator sentinel act_on_outcome raises: a failed install is
        // otherwise invisible — the fleet version simply never moves.
        let _ = crate::notify::raise_attention_machine_aware(&format!(
            "Self-update to {latest} failed (installer exited {status}) and this \
             Mac is still on {current}. See /var/log/install.log."
        ));
        bail!(
            "installer(8) exited {status} installing {latest}; this Mac stays on \
             {current}. Details: /var/log/install.log"
        );
    }
    tracing::info!(
        %latest,
        "update-helper: installer(8) exited 0; this helper cannot see what postinstall \
         reloaded. /var/log/install.log says it: the root daemon when it is enabled, a \
         person's login items when that person is signed in, and any WARNING"
    );
    Ok(())
}

/// FR-96 — the Linux helper's install: the ROOT ladder the in-process updater
/// uses on a system install (`apt-get`/`dpkg` for the `.deb`, the tarball's own
/// placement), waited on, then the new binary asked its version.
///
/// No hold: the daemon this serves runs as the user, and is not restarted by
/// the install at all. It runs the new binary from its next restart (P2 asks
/// it to restart once idle).
#[cfg(target_os = "linux")]
async fn install_from_helper(
    current: String,
    latest: String,
    installer_path: PathBuf,
) -> anyhow::Result<()> {
    use anyhow::bail;
    record_update_attempt();
    tracing::warn!(
        %current,
        %latest,
        package = %installer_path.display(),
        "update-helper: installing as root"
    );
    // Both arms of the Linux install finish before they return (a `.deb` is
    // waited on, the tarball is placed in-process), so the outcome is known.
    let path = installer_path.clone();
    let started_unix = now_unix();
    let installed = tokio::task::spawn_blocking(move || spawn_installer_for_flavour_inner(&path))
        .await
        .map_err(|e| anyhow::anyhow!("the install did not finish: {e}"))
        .and_then(|r| r);
    helper_install_ended(&latest, started_unix, &installed);
    if installed.is_ok() {
        crate::held_release::Store::here().helper_installed(&latest);
    }
    if let Err(e) = installed {
        let _ = crate::notify::raise_attention_machine_aware(&format!(
            "Self-update to {latest} failed ({e:#}) and this machine is still on {current}."
        ));
        bail!("installing {latest} failed: {e:#}; this machine stays on {current}");
    }
    // What a per-user daemon will run next: the installed binary itself.
    let version = std::process::Command::new("/usr/bin/roomlerd")
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    match version {
        Some(v) if crate::post_install::version_matches(&v, &latest) => tracing::info!(
            %latest,
            installed = %v,
            "update-helper: installed and verified — a per-user daemon restarts onto it once idle \
             (FR-96 P2b; an older one, at its next restart)"
        ),
        other => tracing::warn!(
            %latest,
            installed = ?other,
            "update-helper: installed, but /usr/bin/roomlerd does not report the release it was given"
        ),
    }
    Ok(())
}

/// FR-96 P3 — what this binary's update half can do, one word per line, for
/// an installer to read before it enables a per-user install's root helper
/// (`roomlerd update-helper --capabilities`, which any user may run):
///
/// - `wake-file`: the root helper exists and consumes the wake file (P1).
/// - `step-aside`: a per-user daemon on a host whose helper is enabled
///   forwards pushes to it and installs nothing itself (P2a). Enabling the
///   helper beside a daemon WITHOUT this would put two updaters on one host,
///   so `install.sh` enables it only when the installed binary lists it.
/// - `restart-on-replace`: a per-user daemon restarts onto its replaced
///   binary once idle (P2b). `install.sh` asks the RUNNING image (through
///   `/proc/<pid>/exe`) and leaves the restart to it when it can.
///
/// ⚠️ A word is never renamed or removed, because an installer matches on it;
/// words are only added. `the_capabilities_are_the_words_install_sh_matches`
/// pins the pair.
#[cfg(target_os = "linux")]
pub const UPDATE_HELPER_CAPABILITIES: &[&str] = &["wake-file", "step-aside", "restart-on-replace"];
/// macOS: the agents have always forwarded to `com.roomler.update`.
#[cfg(target_os = "macos")]
pub const UPDATE_HELPER_CAPABILITIES: &[&str] = &["wake-file", "step-aside"];
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub const UPDATE_HELPER_CAPABILITIES: &[&str] = &[];

/// FR-96 P3 — is this command line exactly `roomlerd update-helper
/// --capabilities`? `install.sh` runs that form and no other, so nothing else
/// is answered before the command line is parsed.
pub fn is_capabilities_query<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut rest = args.into_iter().skip(1);
    match (rest.next(), rest.next(), rest.next()) {
        (Some(verb), Some(flag), None) => {
            verb.as_ref() == "update-helper" && flag.as_ref() == "--capabilities"
        }
        _ => false,
    }
}

/// Answers `update-helper --capabilities` when that is this process's command
/// line, one word per line, and says whether it did. `daemon_main` asks before
/// clap parses anything: see there for why.
pub fn answer_capabilities_query() -> bool {
    if !is_capabilities_query(std::env::args_os()) {
        return false;
    }
    for word in UPDATE_HELPER_CAPABILITIES {
        println!("{word}");
    }
    true
}

/// FR-96 P3 — P2a's decision for THIS process: the enable link when the root
/// update helper owns this host's updates (a non-root process, the kill switch
/// unset, the helper enabled), `None` when this process installs its own.
/// `self-update` asks it through the same [`decide_update_owner`] the daemon's
/// [`run_periodic`] uses, so the CLI and the daemon can never disagree about
/// who installs.
#[cfg(target_os = "linux")]
pub fn helper_owns_updates() -> Option<PathBuf> {
    // SAFETY: geteuid takes no arguments and cannot fail.
    let euid = unsafe { libc::geteuid() };
    let enabled = helper_enable_link_in(&UPDATE_HELPER_ENABLE_LINKS.map(std::path::Path::new));
    match decide_update_owner(euid, tunnel_core::env::flag("UPDATE_HELPER", true), enabled) {
        UpdateOwner::Helper(link) => Some(link),
        UpdateOwner::InProcess(_) | UpdateOwner::InProcessBesideHelper(_) => None,
    }
}

/// #4352 rule 2 — the row a run started as: its primary enrollment's server,
/// org, device id and kind, kept from the config the run starts from
/// (`run_cmd`), never read again from the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRow {
    pub server_url: String,
    pub tenant_id: String,
    pub agent_id: String,
    pub ephemeral: bool,
}

impl RunRow {
    /// The primary of `cfg`, the config a run starts from.
    pub fn of(cfg: &crate::config::AgentConfig) -> Self {
        Self {
            server_url: cfg.server_url.clone(),
            tenant_id: cfg.tenant_id.clone(),
            agent_id: cfg.agent_id.clone(),
            ephemeral: cfg.ephemeral,
        }
    }
}

/// What an OS stop removes ([`stop_removal`]): a row's server, and the token to
/// remove it with.
#[derive(Clone, PartialEq, Eq)]
pub struct StopRemoval {
    pub server_url: String,
    pub agent_token: String,
}

/// Never prints the agent token.
impl std::fmt::Debug for StopRemoval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StopRemoval")
            .field("server_url", &self.server_url)
            .field("agent_token", &"<redacted>")
            .finish()
    }
}

/// #4352 rule 2 — which row a stop removes, and with which token: the second
/// pure helper of the stop, after [`should_self_unenroll`] (which decides
/// whether, from the RUN's own `ephemeral`). `run` is the row the run started
/// as and `run_token` the token it holds now (its live slot); `file` is the
/// config as the stop reads it, `None` when it does not load. A worker with no
/// enrollment (`unenrolled`) is no row at all.
pub fn stop_removal(
    run: &RunRow,
    run_token: &str,
    file: Option<&crate::config::AgentConfig>,
    unenrolled: bool,
    os_initiated_stop: bool,
    update_in_flight: bool,
) -> Option<StopRemoval> {
    // The gate decides from the RUN's own kind: a row the file names and the
    // run did not start as is never this stop's to remove.
    if !should_self_unenroll(
        run.ephemeral && !unenrolled,
        os_initiated_stop,
        update_in_flight,
    ) {
        return None;
    }
    // The run's own row, with the newest token for it: the file's while the
    // file still names that row (an FR-103 renewal, a re-enrollment of the
    // same row, `org set-primary` moving it to an `[[orgs]]` entry), else the
    // run's own.
    let agent_token = file
        .and_then(|file| token_the_file_holds_for(file, run))
        .unwrap_or(run_token)
        .to_string();
    Some(StopRemoval {
        server_url: run.server_url.clone(),
        agent_token,
    })
}

/// The token `file` holds for the run's row, found as FR-103's renewal finds
/// it (`RemoteConfigServices::stored_agent_token`): by the enrollment's
/// (server, org), as the primary or an `[[orgs]]` entry, and only while that
/// enrollment still names the run's device.
fn token_the_file_holds_for<'a>(
    file: &'a crate::config::AgentConfig,
    run: &RunRow,
) -> Option<&'a str> {
    let (token, agent_id) = if file.is_primary_identity(&run.server_url, &run.tenant_id) {
        (&file.agent_token, &file.agent_id)
    } else {
        let org = file
            .orgs
            .iter()
            .find(|o| o.server_url == run.server_url && o.tenant_id == run.tenant_id)?;
        (&org.agent_token, &org.agent_id)
    };
    (*agent_id == run.agent_id).then_some(token.as_str())
}

// ── FR-156 D6: the network move the update gate waits out ─────────────────

/// What netstate saw move inside a window: any material Major, and the
/// control path (`netstate::last_control_path_move_within`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct NetMoves {
    pub any_major: bool,
    pub control_path: bool,
}

/// Netstate's two stamps, read for [`NET_TRANSITION_WINDOW`].
#[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
fn netstate_moves() -> NetMoves {
    use tunnel_core::overlay::netstate;
    NetMoves {
        any_major: netstate::last_major_within(NET_TRANSITION_WINDOW),
        control_path: netstate::last_control_path_move_within(NET_TRANSITION_WINDOW),
    }
}

/// FR-156 D6 — the move [`net_transition_recent`] reports, and so every gate
/// that reads `Busy`'s: with the switch on, a move of the control path; off,
/// any material Major, as before.
fn gate_moved(control_path_only: bool, moves: NetMoves) -> bool {
    if control_path_only {
        moves.control_path
    } else {
        moves.any_major
    }
}

/// FR-156 D6's kill switch, `ROOMLERD_UPDATE_CONTROL_PATH_MOVE` (default on).
/// On Windows the service hands it to the worker that runs this gate
/// (`tunnel_core::env::LIVE_WORK_SWITCHES`).
fn control_path_move_only() -> bool {
    tunnel_core::env::flag(tunnel_core::env::UPDATE_CONTROL_PATH_MOVE, true)
}

/// FR-156 D6's backstop — whether the gate's move came inside `window`: a move
/// of the control path, or with D6's switch off any material Major, as
/// [`net_transition_recent`] reads it for its own window. No overlay, no
/// netstate: never.
fn moved_within(window: Duration) -> bool {
    #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
    {
        use tunnel_core::overlay::netstate;
        gate_moved(
            control_path_move_only(),
            NetMoves {
                any_major: netstate::last_major_within(window),
                control_path: netstate::last_control_path_move_within(window),
            },
        )
    }
    #[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
    {
        let _ = window;
        false
    }
}

// RETIRED-NAME-ANCHOR-BEGIN
// The fixtures below are REAL published release-asset names. Rewriting them would
// make these tests assert against files that never existed, and the picker they
// exercise matches on exactly those strings.
// INVARIANT: a retired name here must be one that was actually shipped.
// docs/fr/FR-21
#[cfg(test)]
mod tests {
    /// FR-129 C — a bare name is refused before any prompt: the shell would look
    /// for it in the current directory first.
    #[cfg(target_os = "windows")]
    #[test]
    fn asking_for_administrator_rights_takes_a_full_path_only() {
        for file in ["msiexec.exe", "msiexec", r"sub\msiexec.exe"] {
            let refused = super::spawn_elevated(file, &[]).unwrap_err();
            assert!(format!("{refused:#}").contains("not a full path"), "{file}");
        }
    }

    /// #2901 — the documented opt-out marker turns a daemon's own updater off,
    /// exactly as `auto_update = false` does. Field 2026-10-25, a Linux system
    /// install on 0.4.170: with the marker present the daemon logged
    /// `auto-updater armed` and FR-117 installed a package.
    #[test]
    fn the_opt_out_marker_turns_the_daemons_updater_off() {
        use super::{AutoUpdate, OPT_OUT_MARKERS, auto_update_decision};
        let marker = OPT_OUT_MARKERS[0];
        assert_eq!(auto_update_decision(None, None), AutoUpdate::On);
        assert_eq!(auto_update_decision(Some("true"), None), AutoUpdate::On);
        assert_eq!(
            auto_update_decision(None, Some(marker)),
            AutoUpdate::OptedOut(marker)
        );
        assert_eq!(
            auto_update_decision(Some("1"), Some(marker)),
            AutoUpdate::OptedOut(marker),
            "a setting that says ON does not override the operator's marker"
        );
        for off in ["0", "false", "no", "off"] {
            assert_eq!(
                auto_update_decision(Some(off), None),
                AutoUpdate::OffBySetting
            );
            // Both say off: the daemon's own setting is the reason reported.
            assert_eq!(
                auto_update_decision(Some(off), Some(marker)),
                AutoUpdate::OffBySetting
            );
        }
    }

    /// #2901 — one list for the helper and the daemon, current path first, the
    /// legacy one still honoured (an opt-out that read only the new path would
    /// update a host whose operator opted out under the old one).
    #[test]
    fn the_opt_out_marker_reads_both_paths_current_first() {
        use super::{OPT_OUT_MARKERS, opt_out_marker_in};
        assert_eq!(OPT_OUT_MARKERS[0], "/etc/roomler/disable-auto-update");
        assert_eq!(opt_out_marker_in(|_| false), None);
        assert_eq!(opt_out_marker_in(|_| true), Some(OPT_OUT_MARKERS[0]));
        assert_eq!(
            opt_out_marker_in(|p| p == OPT_OUT_MARKERS[1]),
            Some(OPT_OUT_MARKERS[1])
        );
    }

    /// FR-67 P7 — the hello's word for each case the `rc:agent.update` arm
    /// handles: a secondary ignores the push whatever its updater, a primary
    /// with no trigger drops it, and only a primary with one acts.
    #[test]
    fn update_mode_names_what_the_update_arm_will_do() {
        assert_eq!(super::update_mode_for(false, true), "primary_org");
        assert_eq!(super::update_mode_for(false, false), "primary_org");
        assert_eq!(super::update_mode_for(true, false), "off");
        assert_eq!(super::update_mode_for(true, true), "self");
    }

    /// #1689 — a daemon whose updater is off must report an `rc:agent.update`
    /// push as undeliverable, so the arm's "update trigger dropped" warning
    /// fires. RED-FIRST against the old wiring (install unconditionally, hold
    /// the receiver unread until `run_cmd` returns): this assertion failed
    /// there, as in the field on 2026-09-26 — `{"delivered":true}`, one INFO
    /// line, no update, no warning. Installing nothing is what makes a held,
    /// unread receiver impossible rather than merely avoided.
    ///
    /// ⚠️ `UPDATE_TRIGGER` is process-global and tests share one process: a
    /// future test here that calls `install_update_trigger(true)` makes this
    /// one fail at random. Give such a test its own process, or none at all.
    #[test]
    fn a_disabled_updater_reports_a_push_undeliverable() {
        assert!(
            super::install_update_trigger(false).is_none(),
            "a disabled updater must install no trigger"
        );
        assert!(
            !super::request_update_now(a_push(None)),
            "a push to a daemon whose updater is off must report undeliverable"
        );
        assert!(
            !super::request_update_recheck(),
            "#4245: so must the recheck after a long control-socket outage"
        );
    }

    /// #1206 — the post-install watcher must verify the INSTALL path, never
    /// its own path.
    ///
    /// The Unix tarball installer renames the outgoing binary to `<name>.prev`
    /// for rollback and only then spawns the watcher, so `current_exe()`
    /// resolves to the OLD image. Verifying that path made every healthy
    /// tarball update record `SucceededUnverified` — and a verdict that is
    /// always the same cannot distinguish a broken install from a good one,
    /// which is the entire reason the check exists.
    ///
    /// ⚠️ The first assertion is the load-bearing one: it is the exact input
    /// observed in the field (`/usr/bin/roomlerd.prev`, expected 0.4.48,
    /// reported 0.4.45). The second guards the inverse — a path that was NOT
    /// renamed must yield `None` so the caller's existing behaviour is
    /// untouched on every other platform and flow.
    /// FR-67 P2 — the `.deb` path had no watcher at all, and this is why.
    ///
    /// `apt` replaces `/usr/bin/roomlerd`, unlinking the running image, so from
    /// that instant `current_exe()` reads `/usr/bin/roomlerd (deleted)`.
    /// `Command::spawn` on that path fails ENOENT and the watcher is never born.
    ///
    /// Field-measured on a cluster node, 2026-09-06: **21 `post-install watcher
    /// spawn failed` in seven days and ZERO `post-install watcher started`**,
    /// with `last-install.json` untouched since 2026-08-29 while the host had
    /// moved from 0.4.16 to 0.4.73.
    ///
    /// ⚠️ The suffix is appended by the kernel to the readlink result, so
    /// stripping it is the exact inverse — the same coupling rule that keeps
    /// `install_path_before_rename` honest against the installer's own rename.
    ///
    /// ⚠️ The negative cases matter as much: a path that merely *contains* the
    /// word, or ends in it without the leading space, must be left alone.
    /// Mangling a real path would turn a spawn failure into a spawn of the
    /// wrong binary, which is worse.
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn a_deleted_exe_path_is_recovered_so_the_watcher_can_spawn() {
        use std::path::{Path, PathBuf};

        assert_eq!(
            strip_deleted_suffix(Path::new("/usr/bin/roomlerd (deleted)")),
            Some(PathBuf::from("/usr/bin/roomlerd")),
            "the field case: apt replaced the image, so /proc/self/exe carries the marker"
        );

        assert_eq!(
            strip_deleted_suffix(Path::new("/usr/bin/roomlerd")),
            None,
            "an ordinary path has nothing to strip and must be left alone"
        );

        assert_eq!(
            strip_deleted_suffix(Path::new("/opt/my (deleted) tools/roomlerd")),
            None,
            "the marker only counts as a SUFFIX; a path that merely contains it is real"
        );

        assert_eq!(
            strip_deleted_suffix(Path::new("/usr/bin/roomlerd(deleted)")),
            None,
            "without the separating space this is a legitimate filename, not a marker"
        );

        assert_eq!(
            strip_deleted_suffix(Path::new(" (deleted)")),
            None,
            "stripping must never yield an empty path"
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn watcher_verifies_the_install_path_not_its_own_renamed_path() {
        use super::install_path_before_rename;
        use std::path::{Path, PathBuf};

        // The field case.
        assert_eq!(
            install_path_before_rename(Path::new("/usr/bin/roomlerd.prev")),
            Some(PathBuf::from("/usr/bin/roomlerd")),
            "a `.prev` watcher path must resolve to the binary the installer wrote"
        );

        // Not renamed => nothing to correct.
        assert_eq!(
            install_path_before_rename(Path::new("/usr/bin/roomlerd")),
            None,
            "a non-`.prev` path must be left alone rather than mangled"
        );

        // The inverse of the installer's own rename, so the two cannot drift.
        let dst = Path::new("/usr/bin/roomlerd");
        let renamed = dst.with_extension("prev");
        assert_eq!(
            install_path_before_rename(&renamed).as_deref(),
            Some(dst),
            "must be the exact inverse of the installer's with_extension(\"prev\")"
        );
    }

    use super::*;

    /// FR-156 P2b — an operator's push as a frame from P2a's server carries
    /// it: `pin`, 900 s, and an id.
    fn a_push(pin: Option<&str>) -> Push {
        Push::from_frame_at(pin.map(String::from), Some(900), Some("p".into()), 0, 0)
    }

    /// A non-root macOS agent must FAIL the spawn rather than report a
    /// successful handoff.
    ///
    /// This is the whole bug in one assertion: `installer -target /` cannot
    /// run as the per-user LaunchAgent, but `Command::spawn` succeeds anyway
    /// (the process starts, then dies), so the agent used to exit 0 — and
    /// `KeepAlive{SuccessfulExit=false}` then declines to restart it. An
    /// error here is what keeps the agent alive on the old version.
    #[cfg(target_os = "macos")]
    #[test]
    fn refuses_to_self_update_when_not_root() {
        // Running as root is a legitimate configuration (the system daemon),
        // and there the guard correctly does not apply — so skip rather than
        // assert the opposite and make the test environment-dependent.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        // The path is never touched: the euid check comes first, which is the
        // point — a guaranteed-doomed install must not even be attempted.
        let err = spawn_installer_inner(std::path::Path::new("/tmp/nonexistent-roomler.pkg"), None)
            .expect_err("a non-root self-update must be an error, not a handoff");
        let msg = err.to_string();
        assert!(
            msg.contains("requires root"),
            "the refusal must say WHY, so an operator reading the log knows the \
             update did not silently fail — got: {msg}"
        );
    }

    #[test]
    fn resolve_check_interval_default_is_the_builtin() {
        assert_eq!(
            resolve_check_interval_with(None, None),
            CHECK_INTERVAL,
            "no env, no config → built-in default"
        );
    }

    #[test]
    fn resolve_check_interval_uses_config_field_when_no_env() {
        assert_eq!(
            resolve_check_interval_with(None, Some(168)),
            Duration::from_secs(168 * 3600),
            "weekly via config field"
        );
    }

    #[test]
    fn resolve_check_interval_env_overrides_config() {
        assert_eq!(
            resolve_check_interval_with(Some("6"), Some(168)),
            Duration::from_secs(6 * 3600),
            "env must win over config when both set"
        );
    }

    #[test]
    fn resolve_check_interval_ignores_invalid_env() {
        // A typo in the env var must NOT silently fall back to "no
        // updates" — it falls through to the config / default layers.
        assert_eq!(
            resolve_check_interval_with(Some("not-a-number"), Some(48)),
            Duration::from_secs(48 * 3600)
        );
    }

    #[test]
    fn resolve_check_interval_ignores_zero_env_and_zero_config() {
        // Zero is ambiguous ("disable?" vs "tight loop?"). Both
        // layers fall through; the built-in default ultimately wins.
        assert_eq!(
            resolve_check_interval_with(Some("0"), Some(48)),
            Duration::from_secs(48 * 3600),
            "zero env → fall through to config"
        );
        assert_eq!(
            resolve_check_interval_with(None, Some(0)),
            CHECK_INTERVAL,
            "zero config → fall through to default"
        );
    }

    #[test]
    fn resolve_check_interval_trims_env_whitespace() {
        assert_eq!(
            resolve_check_interval_with(Some(" 12 "), None),
            Duration::from_secs(12 * 3600)
        );
    }

    #[test]
    fn recent_update_attempt_at_returns_false_when_marker_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("update-attempt");
        // No file at `p`: the OS returns ENOENT, function returns false.
        assert!(!recent_update_attempt_at(&p, Duration::from_secs(300)));
    }

    #[test]
    fn recent_update_attempt_at_returns_true_when_marker_fresh() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("update-attempt");
        std::fs::write(&p, b"now").expect("write marker");
        // File just written: mtime is roughly Instant::now(); a 5-min
        // cooldown definitely covers a sub-millisecond elapsed.
        assert!(recent_update_attempt_at(&p, Duration::from_secs(300)));
    }

    #[test]
    fn recent_update_attempt_at_returns_false_when_cooldown_too_short() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("update-attempt");
        std::fs::write(&p, b"now").expect("write marker");
        // Cooldown == 0: no window can be fresh enough. Locks the
        // boundary: a pathological zero must not bypass the gate.
        assert!(!recent_update_attempt_at(&p, Duration::ZERO));
    }

    #[test]
    fn recent_update_attempt_at_returns_false_when_marker_old() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("update-attempt");
        std::fs::write(&p, b"now").expect("write marker");
        // Sleep past the (tiny) cooldown so elapsed > cooldown.
        std::thread::sleep(Duration::from_millis(60));
        assert!(!recent_update_attempt_at(&p, Duration::from_millis(20)));
    }

    #[test]
    fn startup_update_cooldown_is_five_minutes() {
        // Lock the value: any future "make it shorter to retry faster"
        // change should require an explicit reason to land. A too-short
        // cooldown re-opens the install-storm window from operator.
        assert_eq!(STARTUP_UPDATE_COOLDOWN, Duration::from_secs(300));
    }

    /// #1683 — the whole self-unenroll policy as one table. The
    /// `(ephemeral, os_initiated_stop, update_in_flight) = (true, true, true)`
    /// row is the MSI update's own service stop: the SCM host respawned a
    /// worker after the updater's exit-0, and the installer then stopped the
    /// service. Before the gate, the inline condition unenrolled the device on
    /// every auto-update and the new version came up holding a dead token.
    #[test]
    fn should_self_unenroll_only_on_an_os_stop_with_no_update_in_flight() {
        let table: [((bool, bool, bool), bool); 8] = [
            ((false, false, false), false),
            ((false, false, true), false),
            // A permanent device never removes itself, whatever stopped it.
            ((false, true, false), false),
            ((false, true, true), false),
            // The internal arm (the updater restarting us): never.
            ((true, false, false), false),
            ((true, false, true), false),
            // The ONE case: ephemeral, an OS/service-manager stop, no update.
            ((true, true, false), true),
            // The installer's own service stop: the device stays enrolled.
            ((true, true, true), false),
        ];
        for ((ephemeral, os_stop, in_flight), want) in table {
            assert_eq!(
                should_self_unenroll(ephemeral, os_stop, in_flight),
                want,
                "ephemeral={ephemeral} os_initiated_stop={os_stop} update_in_flight={in_flight}"
            );
        }
    }

    // ---- #4352 rule 2: a stop removes only the row its run started as -----

    const STOP_SERVER: &str = "https://roomler.invalid";

    /// Row A, the one the run started as: ephemeral unless said otherwise.
    fn run_a(ephemeral: bool) -> RunRow {
        RunRow {
            server_url: STOP_SERVER.into(),
            tenant_id: "t-1".into(),
            agent_id: "row-a".into(),
            ephemeral,
        }
    }

    /// The config file as the stop reads it, its primary naming `agent_id`.
    fn file_naming(
        tenant_id: &str,
        agent_id: &str,
        token: &str,
        ephemeral: bool,
    ) -> crate::config::AgentConfig {
        let mut cfg = crate::config::test_fixture();
        cfg.server_url = STOP_SERVER.into();
        cfg.tenant_id = tenant_id.into();
        cfg.agent_id = agent_id.into();
        cfg.agent_token = token.into();
        cfg.ephemeral = ephemeral;
        cfg
    }

    fn removal(token: &str) -> Option<StopRemoval> {
        Some(StopRemoval {
            server_url: STOP_SERVER.into(),
            agent_token: token.into(),
        })
    }

    /// An OS stop with no update in flight, of an enrolled worker.
    fn os_stop(
        run: &RunRow,
        run_token: &str,
        file: Option<&crate::config::AgentConfig>,
    ) -> Option<StopRemoval> {
        stop_removal(run, run_token, file, false, true, false)
    }

    /// T7 — the run started ephemeral as row A, and the file now names an
    /// ephemeral row B (a re-enrollment written while the daemon ran, then
    /// any OS stop): A is removed, with the run's token; B is not. Also when
    /// B is in another org (`enroll --replace`), and when the file does not
    /// load at the stop.
    #[test]
    fn t7_a_stop_removes_the_runs_row_not_the_one_the_file_names() {
        let run = run_a(true);
        let b_same_org = file_naming("t-1", "row-b", "B-TOK", true);
        let b_other_org = file_naming("t-2", "row-b", "B-TOK", true);
        for (case, file) in [
            ("B in the same org", Some(&b_same_org)),
            ("B in another org", Some(&b_other_org)),
            ("a file that does not load", None),
        ] {
            assert_eq!(os_stop(&run, "A-TOK", file), removal("A-TOK"), "{case}");
        }
    }

    /// T8 — the run started PERMANENT as row A, and the file names an
    /// ephemeral row B: nothing is removed.
    #[test]
    fn t8_a_permanent_run_removes_nothing_whatever_the_file_names() {
        let run = run_a(false);
        let b = file_naming("t-1", "row-b", "B-TOK", true);
        assert_eq!(os_stop(&run, "A-TOK", Some(&b)), None);
    }

    /// T9 — the common case is unchanged: the run started ephemeral as row A,
    /// the file still names A, with a newer token (an FR-103 renewal, or a
    /// re-enrollment of the same row): A is removed, with the newer token.
    /// The same when `org set-primary` has moved A to an `[[orgs]]` entry.
    #[test]
    fn t9_the_runs_row_still_in_the_file_is_removed_with_the_files_newer_token() {
        let run = run_a(true);
        let a = file_naming("t-1", "row-a", "A-NEWER-TOK", true);
        assert_eq!(os_stop(&run, "A-TOK", Some(&a)), removal("A-NEWER-TOK"));
        let same = file_naming("t-1", "row-a", "A-TOK", true);
        assert_eq!(os_stop(&run, "A-TOK", Some(&same)), removal("A-TOK"));
    }

    /// T9 — row A moved beside a new primary by `org set-primary`: the file
    /// still names A, in its `[[orgs]]` entry, and that entry's token is used.
    #[test]
    fn t9_the_runs_row_moved_to_an_org_entry_takes_that_entrys_token() {
        let run = run_a(true);
        let mut file = file_naming("t-9", "row-c", "C-TOK", false);
        file.orgs = vec![crate::config::OrgEntry {
            label: "was-primary".into(),
            server_url: STOP_SERVER.into(),
            ws_url: None,
            agent_token: "A-ENTRY-TOK".into(),
            agent_id: "row-a".into(),
            tenant_id: "t-1".into(),
            enabled: true,
            overlay_mode: crate::config::OrgOverlayMode::Off,
            overlay_wg_secret_key: None,
            overlay_wg_key_epoch: 0,
            overlay_advertised_routes: Vec::new(),
            overlay_exit_node_enabled: false,
            advertise_routes: Vec::new(),
            netstack_socks_port: None,
        }];
        assert_eq!(os_stop(&run, "A-TOK", Some(&file)), removal("A-ENTRY-TOK"));
    }

    /// T10 — today's table is unchanged: the internal arm (the updater
    /// restarting us), an update in flight, and a worker with no enrollment
    /// remove nothing, whatever the file names.
    #[test]
    fn t10_the_internal_arm_an_update_and_unenrolled_remove_nothing() {
        let run = run_a(true);
        let a = file_naming("t-1", "row-a", "A-TOK", true);
        let b = file_naming("t-1", "row-b", "B-TOK", true);
        for file in [Some(&a), Some(&b), None] {
            for (case, unenrolled, os_initiated_stop, update_in_flight) in [
                ("the internal arm", false, false, false),
                ("the internal arm, an update in flight", false, false, true),
                ("an update in flight", false, true, true),
                ("unenrolled", true, true, false),
                ("unenrolled, the internal arm", true, false, false),
            ] {
                assert_eq!(
                    stop_removal(
                        &run,
                        "A-TOK",
                        file,
                        unenrolled,
                        os_initiated_stop,
                        update_in_flight
                    ),
                    None,
                    "{case}, file {:?}",
                    file.map(|f| &f.agent_id)
                );
            }
        }
    }

    #[test]
    fn update_stop_window_is_ten_minutes_and_outlasts_the_startup_cooldown() {
        // Lock the value and its relation: the MSI's stop can lag the installer
        // spawn by minutes under EDR, and the window must not be shorter than
        // the startup cooldown that already reads a fresh marker as "an
        // install is in flight".
        assert_eq!(UPDATE_STOP_WINDOW, Duration::from_secs(600));
        assert!(UPDATE_STOP_WINDOW >= STARTUP_UPDATE_COOLDOWN);
    }

    #[test]
    fn verify_sha256_accepts_matching_digest() {
        // Known SHA256 of "hello" (sha256sum gives this).
        let bytes = b"hello";
        let digest = "sha256:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert!(verify_sha256(bytes, digest).is_ok());
    }

    #[test]
    fn verify_sha256_is_case_insensitive_on_hex() {
        let bytes = b"hello";
        let digest = "sha256:2CF24DBA5FB0A30E26E83B2AC5B9E29E1B161E5C1FA7425E73043362938B9824";
        assert!(verify_sha256(bytes, digest).is_ok());
    }

    #[test]
    fn verify_sha256_rejects_mismatch() {
        let bytes = b"hello";
        let digest = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
        let err = verify_sha256(bytes, digest).unwrap_err();
        assert!(err.to_string().contains("sha256 mismatch"));
    }

    #[test]
    fn verify_sha256_rejects_wrong_algorithm() {
        let bytes = b"hello";
        // sha512 of "hello" is *much* longer than 64 hex chars but
        // we don't even reach that check — the prefix mismatch
        // fires first.
        let digest = "sha512:abc";
        let err = verify_sha256(bytes, digest).unwrap_err();
        assert!(err.to_string().contains("unsupported digest algorithm"));
    }

    #[test]
    fn verify_sha256_rejects_malformed_length() {
        let bytes = b"hello";
        let digest = "sha256:abc"; // far too short
        let err = verify_sha256(bytes, digest).unwrap_err();
        assert!(err.to_string().contains("malformed sha256 digest length"));
    }

    #[test]
    fn verify_sha256_rejects_missing_prefix() {
        // A bare hex string without the `sha256:` prefix would slip
        // past a naive `strip_prefix`. Reject explicitly.
        let bytes = b"hello";
        let digest = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let err = verify_sha256(bytes, digest).unwrap_err();
        assert!(err.to_string().contains("unsupported digest algorithm"));
    }

    #[test]
    fn parse_version_handles_agent_prefix_and_v_prefix() {
        assert_eq!(parse_version("agent-v0.1.36"), Some((0, 1, 36, u64::MAX)));
        assert_eq!(parse_version("v0.1.36"), Some((0, 1, 36, u64::MAX)));
        assert_eq!(parse_version("0.1.36"), Some((0, 1, 36, u64::MAX)));
    }

    #[test]
    fn parse_version_handles_final_and_rc_shapes() {
        // Final versions: pre rank = u64::MAX so they outrank rc.N.
        assert_eq!(parse_version("agent-v1.2.3"), Some((1, 2, 3, u64::MAX)));
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3, u64::MAX)));
        // rc.N with dot separator (current convention as of 0.3.0).
        assert_eq!(parse_version("agent-v0.3.0-rc.1"), Some((0, 3, 0, 1)));
        assert_eq!(parse_version("agent-v0.3.0-rc.4"), Some((0, 3, 0, 4)));
        // rc.N without dot separator (legacy `0.1.36-rc1` shape).
        assert_eq!(parse_version("v1.2.3-rc1"), Some((1, 2, 3, 1)));
        // rc.N with hyphen separator (semver-ish).
        assert_eq!(parse_version("v1.2.3-rc-7"), Some((1, 2, 3, 7)));
        // Build metadata or other pre-release labels rank as final
        // so a forward-compat `-beta.5` tag doesn't accidentally
        // rank below an rc.
        assert_eq!(parse_version("v1.2.3-beta.5"), Some((1, 2, 3, u64::MAX)));
    }

    #[test]
    fn parse_version_rejects_malformed() {
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("v1.2"), None);
        assert_eq!(parse_version("not-a-version"), None);
        assert_eq!(parse_version("v1.2.x"), None);
    }

    #[test]
    fn is_newer_compares_major_minor_patch() {
        assert!(is_newer("agent-v0.2.0", "agent-v0.1.99"));
        assert!(is_newer("agent-v0.1.36", "agent-v0.1.35"));
        assert!(is_newer("agent-v1.0.0", "agent-v0.99.99"));
        assert!(!is_newer("agent-v0.1.35", "agent-v0.1.35"));
        assert!(!is_newer("agent-v0.1.34", "agent-v0.1.35"));
    }

    #[test]
    fn is_newer_orders_rc_within_same_release() {
        // Field bug 2026-05-06: rc.3 vs rc.4 both parsed to (0,3,0)
        // and `is_newer(rc.4, rc.3)` returned false. Lock the contract.
        assert!(is_newer("agent-v0.3.0-rc.4", "agent-v0.3.0-rc.3"));
        assert!(is_newer("agent-v0.3.0-rc.10", "agent-v0.3.0-rc.9"));
        assert!(!is_newer("agent-v0.3.0-rc.3", "agent-v0.3.0-rc.4"));
        assert!(!is_newer("agent-v0.3.0-rc.4", "agent-v0.3.0-rc.4"));
    }

    #[test]
    fn is_newer_ranks_final_above_rc_of_same_release() {
        // Final 0.3.0 is newer than every 0.3.0-rc.N.
        assert!(is_newer("agent-v0.3.0", "agent-v0.3.0-rc.4"));
        assert!(is_newer("agent-v0.3.0", "agent-v0.3.0-rc.99"));
        // And final does NOT trigger downgrade if the running version
        // is already final.
        assert!(!is_newer("agent-v0.3.0-rc.99", "agent-v0.3.0"));
    }

    #[test]
    fn is_newer_handles_cross_release_with_rc() {
        // 0.2.7 (final) < 0.3.0-rc.1 (early rc of next minor).
        assert!(is_newer("agent-v0.3.0-rc.1", "agent-v0.2.7"));
        // 0.3.0-rc.99 (very late rc) < 0.3.1 (next patch).
        assert!(is_newer("agent-v0.3.1", "agent-v0.3.0-rc.99"));
    }

    #[test]
    fn is_newer_refuses_downgrade_on_parse_failure() {
        // A malformed "latest" tag must NOT trigger a downgrade.
        assert!(!is_newer("bogus", "agent-v0.1.35"));
        assert!(!is_newer("agent-v0.1.36", "bogus"));
    }

    #[test]
    fn pick_asset_matches_platform_extension() {
        let assets = vec![
            GithubAsset {
                name: "roomler-agent-0.1.36-x86_64-pc-windows-msvc-unsigned.msi".into(),
                browser_download_url: "https://example.invalid/foo.msi".into(),
                size: 1234,
                digest: None,
            },
            GithubAsset {
                name: "roomler-agent-0.1.36_amd64.deb".into(),
                browser_download_url: "https://example.invalid/foo.deb".into(),
                size: 2345,
                digest: None,
            },
            // Both Linux arches, so this stays meaningful wherever it runs.
            // The fixture used to carry only the amd64 .deb, which quietly
            // assumed an x86_64 host — it fails on an aarch64 Linux box
            // (found by running this suite on a real arm64 agent, a target
            // CI has no job for).
            GithubAsset {
                name: "roomler-agent-0.1.36-aarch64-unknown-linux-gnu.deb".into(),
                browser_download_url: "https://example.invalid/foo-arm64.deb".into(),
                size: 2346,
                digest: None,
            },
            // Both Linux FORMATS too. `pick_asset_for_platform` consults the
            // host for dpkg/apt, so a .deb-only fixture makes this test pass
            // on Debian CI and fail on a Fedora box — an environment-dependent
            // test, which is how the arch assumption above hid for so long.
            // Carrying both keeps the assertion about the PLATFORM, not about
            // whatever package manager the runner happens to have.
            GithubAsset {
                name: "roomler-agent-0.1.36-x86_64-unknown-linux-gnu.tar.gz".into(),
                browser_download_url: "https://example.invalid/foo.tgz".into(),
                size: 2347,
                digest: None,
            },
            GithubAsset {
                name: "roomler-agent-0.1.36-aarch64-unknown-linux-gnu.tar.gz".into(),
                browser_download_url: "https://example.invalid/foo-arm64.tgz".into(),
                size: 2348,
                digest: None,
            },
            GithubAsset {
                name: "roomler-agent-0.1.36-x86_64-apple-darwin.pkg".into(),
                browser_download_url: "https://example.invalid/foo.pkg".into(),
                size: 3456,
                digest: None,
            },
        ];
        let pick = pick_asset_for_platform(&assets);
        assert!(pick.is_some(), "expected a pick on this platform");
        let name = &pick.unwrap().name;
        #[cfg(target_os = "windows")]
        assert!(name.ends_with(".msi"));
        #[cfg(target_os = "linux")]
        {
            // Either Linux format is correct — which one depends on whether
            // THIS host can run dpkg, which is not what this test is about.
            assert!(
                name.ends_with(".deb") || name.ends_with(".tar.gz"),
                "linux host took {name}"
            );
            // …and the one built for THIS arch, never the sibling.
            #[cfg(target_arch = "x86_64")]
            assert!(!name.contains("aarch64"), "x86_64 host picked {name}");
            #[cfg(target_arch = "aarch64")]
            assert!(name.contains("aarch64"), "aarch64 host picked {name}");
        }
        #[cfg(target_os = "macos")]
        assert!(name.ends_with(".pkg"));
        let _ = name; // silence unused warning on non-matched targets
    }

    // ── FR-96: the Linux update half ─────────────────────────────────

    /// The path unit must watch exactly the file the helper consumes and the
    /// per-user daemon touches. Three copies of one string; drift between them
    /// would leave every wake unheard, with nothing failing anywhere.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_update_units_watch_the_helper_wake_file() {
        assert_eq!(update_trigger_path(), LINUX_UPDATE_TRIGGER);
        let path_unit = include_str!("../packaging/linux/roomler-update.path");
        let watch = format!("PathExists={LINUX_UPDATE_TRIGGER}");
        assert!(
            path_unit.lines().any(|l| l.trim() == watch.as_str()),
            "roomler-update.path must watch {LINUX_UPDATE_TRIGGER}"
        );
        assert!(
            path_unit
                .lines()
                .any(|l| l.trim() == "Unit=roomler-update.service")
        );
        let service = include_str!("../packaging/linux/roomler-update.service");
        assert!(service.lines().any(|l| l.trim() == "Type=oneshot"));
        assert!(
            service
                .lines()
                .any(|l| l.trim() == "ExecStart=/usr/bin/roomlerd update-helper"),
            "roomler-update.service must run the helper"
        );
        // Woken by its timer and its path, never enabled on its own.
        assert!(!service.contains("[Install]"));
        // FR-96 review — the guards that keep a local user from wedging the
        // path unit (a touch burst, or an exec-failing helper). See the unit
        // comments for the measured cliffs these remove.
        assert!(
            service
                .lines()
                .any(|l| l.trim() == "StartLimitIntervalSec=0"),
            "the service must disable the start limit"
        );
        assert!(
            service.lines().any(|l| l.trim() == "Restart=on-failure"),
            "an exec-failing helper must auto-restart, not fail the path unit"
        );
        assert!(service.lines().any(|l| l.trim() == "RestartSec=60s"));
        assert!(
            !service
                .lines()
                .any(|l| l.trim_start().starts_with("PrivateTmp")),
            "PrivateTmp as a directive would hide /var/tmp; the wake could never be consumed \
             (the comment naming it is fine)"
        );
        let timer = include_str!("../packaging/linux/roomler-update.timer");
        assert!(timer.lines().any(|l| l.trim() == "OnUnitActiveSec=6h"));
        assert!(
            timer.lines().any(|l| l.trim() == "OnBootSec=5min"),
            "the first run: OnUnitActiveSec counts from a run, so without OnBootSec a timer \
             started after boot (by the .deb's postinst, or install.sh) would never fire. An \
             OnBootSec already past elapses at once"
        );
        assert!(timer.lines().any(|l| l.trim() == "WantedBy=timers.target"));
    }

    /// Every unit ships in both packages, and the tarball installs each only
    /// where absent, so an operator's edit survives an upgrade.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_update_units_ship_in_the_deb_and_the_tarball() {
        let cargo = include_str!("../Cargo.toml");
        let stage = include_str!("../../../scripts/stage-linux-tarball.sh");
        // The stage script installs all three in one loop line — assert once,
        // not per unit (it does not vary with `unit`).
        assert!(
            stage.contains("roomler-update.service roomler-update.timer roomler-update.path"),
            "the tarball stage must ship the three update units"
        );
        for unit in [
            "roomler-update.service",
            "roomler-update.timer",
            "roomler-update.path",
        ] {
            let dest = format!("usr/lib/systemd/system/{unit}");
            assert!(
                cargo.contains(&format!(r#"["packaging/linux/{unit}", "{dest}", "644"]"#)),
                "the .deb assets must ship {unit}"
            );
            assert!(
                TARBALL_INSTALL_IF_ABSENT.contains(&dest.as_str()),
                "the tarball installs {unit} only where absent"
            );
        }
    }

    /// The helper is root's alone. Run as anyone else it refuses before it
    /// touches the wake file, the network or the install.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_update_helper_refuses_to_run_as_anyone_but_root() {
        // SAFETY: geteuid takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            // A root runner would go on to the network; the refusal is the
            // only thing under test here.
            return;
        }
        let err = run_update_helper(std::future::pending())
            .await
            .expect_err("must refuse non-root");
        assert!(
            err.to_string().contains("must run as root"),
            "unexpected refusal: {err:#}"
        );
    }

    // ── FR-96 security review (#2055): the private staging dir ───────

    /// Every download gets its own directory, 0755 and owned by the caller, so
    /// no other local user can swap the installer between its verification and
    /// the installer's own read of the path.
    #[cfg(target_os = "linux")]
    #[test]
    fn staging_dir_is_fresh_private_and_ours() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let a = stage_dir().expect("stage_dir a");
        let b = stage_dir().expect("stage_dir b");
        assert_ne!(a, b, "each download gets a fresh directory");
        for d in [&a, &b] {
            assert!(
                is_staging_dir(d),
                "our own dir is recognised: {}",
                d.display()
            );
            let meta = std::fs::metadata(d).expect("stat");
            assert_eq!(
                meta.permissions().mode() & 0o777,
                0o755,
                "staging dir is 0755"
            );
            // SAFETY: geteuid takes no arguments and cannot fail.
            assert_eq!(
                meta.uid(),
                unsafe { libc::geteuid() },
                "owned by the caller"
            );
        }
        assert!(
            !is_staging_dir(std::env::temp_dir().as_path()),
            "temp_dir itself is not one of ours"
        );
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    /// The write refuses anything already at the name — a planted symlink
    /// (never followed) or a planted file (never truncated).
    #[cfg(target_os = "linux")]
    #[test]
    fn write_installer_refuses_a_planted_symlink_and_a_planted_file() {
        use std::io::ErrorKind;
        let tmp = tempfile::tempdir().expect("tempdir");
        // A symlink at the target: refused, and NOT written through.
        let canary = tmp.path().join("canary");
        std::fs::write(&canary, b"original").expect("canary");
        let link = tmp.path().join("installer-link");
        std::os::unix::fs::symlink(&canary, &link).expect("symlink");
        let err = write_installer(&link, b"payload").expect_err("must refuse a symlink");
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(&canary).unwrap(),
            b"original",
            "the symlink target was not written through"
        );
        // A plain file at the target: refused, NOT truncated.
        let existing = tmp.path().join("installer");
        std::fs::write(&existing, b"existing").expect("existing");
        let err = write_installer(&existing, b"payload").expect_err("must refuse an existing file");
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(&existing).unwrap(),
            b"existing",
            "not truncated"
        );
    }

    /// Cleanup removes our own staging dir whole, and refuses to touch anything
    /// that is not ours (a wrong-prefix sibling, a path outside temp_dir()).
    #[cfg(target_os = "linux")]
    #[test]
    fn discard_staging_removes_only_our_own_dir() {
        // Our own dir, with the installer in it: removed whole.
        let ours = stage_dir().expect("stage_dir");
        let installer = ours.join("roomlerd-0.4.0-x86_64-unknown-linux-gnu.deb");
        std::fs::write(&installer, b"x").expect("write installer");
        discard_staging(&installer);
        assert!(!ours.exists(), "our own staging dir is removed");

        // A sibling in temp_dir() with a DIFFERENT prefix: left alone.
        let not_ours = tempfile::Builder::new()
            .prefix("not-ours.")
            .tempdir_in(std::env::temp_dir())
            .expect("not-ours dir");
        let other = not_ours.path().join("foo.deb");
        std::fs::write(&other, b"y").expect("write other");
        discard_staging(&other);
        assert!(other.exists(), "a dir that is not ours is left alone");

        // A path whose parent is not a staging dir at all: a no-op, no panic.
        discard_staging(std::path::Path::new("/usr/bin/roomlerd"));
    }

    // ── GHSA-r3xj-4wh9-xh2v: the Windows private staging dir ──────────

    /// Every download gets its own directory, recognised by [`is_staging_dir`]
    /// and never the shared legacy name — exercised through the real
    /// [`stage_dir`] dispatcher, so this passes whichever branch the test
    /// process's own identity happens to route through (ordinary dev/CI
    /// accounts take the non-SYSTEM path; a field-verification run as SYSTEM
    /// — see the advisory's own field-verification note — takes the hardened
    /// one; both produce a fresh, recognised directory, which is all this
    /// asserts).
    #[cfg(target_os = "windows")]
    #[test]
    fn staging_dir_is_fresh_and_ours() {
        let a = stage_dir().expect("stage_dir a");
        let b = stage_dir().expect("stage_dir b");
        assert_ne!(a, b, "each download gets a fresh directory");
        for d in [&a, &b] {
            assert!(
                is_staging_dir(d),
                "our own dir is recognised: {}",
                d.display()
            );
        }
        assert!(
            !is_staging_dir(std::env::temp_dir().as_path()),
            "temp_dir itself is not one of ours"
        );
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn is_system_sid_recognises_only_local_system() {
        assert!(is_system_sid(Some("S-1-5-18")));
        assert!(!is_system_sid(None));
        assert!(!is_system_sid(Some("S-1-5-21-111-222-333-1001")));
        // BUILTIN\Administrators — a trusted group, but not SYSTEM, and the
        // whole point of the gate is to tell the two apart.
        assert!(!is_system_sid(Some("S-1-5-32-544")));
    }

    /// Read back `dir`'s owner + DACL and confirm only SYSTEM or
    /// BUILTIN\Administrators have any write-like access — the rule of
    /// `machine_tree::verdict` (FR-94's reader), written out here for the
    /// same reason [`ProtectedDirSd`] is (see its doc comment).
    #[cfg(target_os = "windows")]
    fn assert_dacl_is_system_and_admins_only(dir: &std::path::Path) {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{
            CloseHandle, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
        };
        use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
        use windows_sys::Win32::Security::{
            ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, DACL_SECURITY_INFORMATION,
            GetAce, GetAclInformation, IsWellKnownSid, OWNER_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR, PSID, WinBuiltinAdministratorsSid, WinLocalSystemSid,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, OPEN_EXISTING, READ_CONTROL,
        };

        const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
        const ACCESS_DENIED_ACE_TYPE: u8 = 1;
        const INHERIT_ONLY_ACE: u8 = 0x08;
        const WRITE_LIKE: u32 = 0x2 // FILE_WRITE_DATA / FILE_ADD_FILE
            | 0x4 // FILE_APPEND_DATA / FILE_ADD_SUBDIRECTORY
            | 0x10 // FILE_WRITE_EA
            | 0x40 // FILE_DELETE_CHILD
            | 0x100 // FILE_WRITE_ATTRIBUTES
            | 0x1_0000 // DELETE
            | 0x4_0000 // WRITE_DAC
            | 0x8_0000 // WRITE_OWNER
            | 0x1000_0000 // GENERIC_ALL
            | 0x4000_0000; // GENERIC_WRITE

        fn is_well_known(sid: PSID, kind: i32) -> bool {
            // SAFETY: `sid` points into a descriptor that outlives the call.
            !sid.is_null() && unsafe { IsWellKnownSid(sid, kind) } != 0
        }
        fn is_trusted(sid: PSID) -> bool {
            is_well_known(sid, WinLocalSystemSid) || is_well_known(sid, WinBuiltinAdministratorsSid)
        }

        let wide: Vec<u16> = dir
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: a NUL-terminated directory path; FILE_FLAG_BACKUP_SEMANTICS
        // is required to open a directory handle at all.
        let handle: HANDLE = unsafe {
            CreateFileW(
                wide.as_ptr(),
                READ_CONTROL,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(
            handle, INVALID_HANDLE_VALUE,
            "opening the staging dir for READ_CONTROL"
        );

        let mut owner: PSID = std::ptr::null_mut();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut psd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `handle` was just opened with READ_CONTROL; the out-params
        // point into `psd`, freed below.
        let rc = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut psd,
            )
        };
        // SAFETY: a handle this function opened and owns exclusively.
        unsafe { CloseHandle(handle) };
        assert_eq!(rc, 0, "GetSecurityInfo on the staging dir");

        assert!(
            is_trusted(owner),
            "staging dir is owned by SYSTEM or Administrators"
        );
        assert!(
            !dacl.is_null(),
            "staging dir has a DACL (not NULL — everyone)"
        );

        let mut info = ACL_SIZE_INFORMATION {
            AceCount: 0,
            AclBytesInUse: 0,
            AclBytesFree: 0,
        };
        // SAFETY: `dacl` is valid inside `psd`, which outlives this block.
        let ok = unsafe {
            GetAclInformation(
                dacl,
                (&raw mut info).cast(),
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        };
        assert_ne!(ok, 0, "reading the DACL's ACE count");

        for i in 0..info.AceCount {
            let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
            // SAFETY: `i` < AceCount; `ace` points into the ACL inside `psd`.
            assert_ne!(unsafe { GetAce(dacl, i, &mut ace) }, 0, "reading ACE {i}");
            // SAFETY: every ACE starts with an ACE_HEADER.
            let header = unsafe { &*(ace as *const ACE_HEADER) };
            if header.AceFlags & INHERIT_ONLY_ACE != 0 {
                continue;
            }
            match header.AceType {
                ACCESS_DENIED_ACE_TYPE => {}
                ACCESS_ALLOWED_ACE_TYPE => {
                    // SAFETY: ACCESS_ALLOWED_ACE layout — header(4) + mask(4)
                    // + SID, which GetAce guarantees fits within AceSize.
                    let mask = unsafe {
                        std::ptr::read_unaligned((ace as *const u8).add(4) as *const u32)
                    };
                    let sid = unsafe { (ace as *mut u8).add(8) } as PSID;
                    if mask & WRITE_LIKE != 0 {
                        assert!(
                            is_trusted(sid),
                            "an ACE grants write-like access to someone other than \
                             SYSTEM/Administrators"
                        );
                    }
                }
                other => panic!("unexpected ACE type {other} on the staging dir"),
            }
        }
        // SAFETY: the descriptor GetSecurityInfo allocated.
        unsafe { LocalFree(psd as _) };
    }

    /// [`create_fresh_protected_dir`] is what [`stage_dir`] calls when
    /// [`running_as_system`] is true — exercised directly here because the
    /// test process itself is not SYSTEM. `ProtectedDirSd`'s SDDL names
    /// `O:BA` explicitly (see its doc comment), so an ordinary, unelevated
    /// test account cannot even assign that owner: `CreateDirectoryW` is
    /// expected to refuse outright rather than silently create something
    /// weaker than the DACL promises. Either outcome is correct and this
    /// asserts on whichever one this process's own privilege produces: if
    /// creation succeeds (a SYSTEM test run, or an elevated/Administrator
    /// one), the result MUST be exactly as hardened as designed; if it
    /// fails, nothing was left behind, which is the fail-closed direction
    /// every other check in [`download_asset`] already takes.
    #[cfg(target_os = "windows")]
    #[test]
    fn protected_staging_dir_either_locks_down_or_cleanly_refuses() {
        match create_fresh_protected_dir(&std::env::temp_dir()) {
            Ok(dir) => {
                assert!(
                    is_staging_dir(&dir),
                    "our own dir is recognised: {}",
                    dir.display()
                );
                assert_dacl_is_system_and_admins_only(&dir);
                let _ = std::fs::remove_dir_all(&dir);
            }
            Err(e) => eprintln!(
                "create_fresh_protected_dir refused, as expected for an unprivileged \
                 caller (a real Win10 SYSTEM host must still be field-verified): {e}"
            ),
        }
    }

    /// The SDDL string itself parses on every run, with no filesystem or
    /// privilege involved — the one assertion from the test above that does
    /// not depend on this process's own elevation.
    #[cfg(target_os = "windows")]
    #[test]
    fn protected_dir_sddl_parses() {
        ProtectedDirSd::new().expect("the staging dir's SDDL parses");
    }

    /// The write refuses anything already at the name — a planted file (never
    /// truncated) always; a planted symlink (never followed) when the test
    /// process holds `SeCreateSymbolicLinkPrivilege` (Developer Mode or
    /// elevation) to even create one — CI may have neither, so that half
    /// skips cleanly instead of flaking on an environment it doesn't control.
    #[cfg(target_os = "windows")]
    #[test]
    fn write_installer_refuses_a_planted_symlink_and_a_planted_file() {
        use std::io::ErrorKind;
        let tmp = tempfile::tempdir().expect("tempdir");
        let canary = tmp.path().join("canary");
        std::fs::write(&canary, b"original").expect("canary");
        let link = tmp.path().join("installer-link");
        match std::os::windows::fs::symlink_file(&canary, &link) {
            Ok(()) => {
                let err = write_installer(&link, b"payload").expect_err("must refuse a symlink");
                assert_eq!(err.kind(), ErrorKind::AlreadyExists);
                assert_eq!(
                    std::fs::read(&canary).unwrap(),
                    b"original",
                    "the symlink target was not written through"
                );
            }
            Err(e) => eprintln!(
                "skipping the symlink half: this test process cannot create one ({e}) — \
                 Developer Mode or elevation is not guaranteed on every runner"
            ),
        }
        let existing = tmp.path().join("installer");
        std::fs::write(&existing, b"existing").expect("existing");
        let err = write_installer(&existing, b"payload").expect_err("must refuse an existing file");
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(&existing).unwrap(),
            b"existing",
            "not truncated"
        );
    }

    /// Cleanup removes our own staging dir whole, and refuses to touch
    /// anything that is not ours (a wrong-prefix sibling, a path outside
    /// temp_dir()).
    #[cfg(target_os = "windows")]
    #[test]
    fn discard_staging_removes_only_our_own_dir_windows() {
        let ours = stage_dir().expect("stage_dir");
        let installer = ours.join("roomlerd-0.4.0-x86_64-pc-windows-msvc.msi");
        std::fs::write(&installer, b"x").expect("write installer");
        discard_staging(&installer);
        assert!(is_gone(&ours), "our own staging dir is removed");

        let not_ours = tempfile::Builder::new()
            .prefix("not-ours.")
            .tempdir_in(std::env::temp_dir())
            .expect("not-ours dir");
        let other = not_ours.path().join("foo.msi");
        std::fs::write(&other, b"y").expect("write other");
        discard_staging(&other);
        assert!(other.exists(), "a dir that is not ours is left alone");

        // A path whose parent is not a staging dir at all: a no-op, no panic.
        discard_staging(std::path::Path::new(r"C:\Windows\System32\cmd.exe"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn staging_dir_is_stale_uses_the_three_hour_gate() {
        assert!(!is_stale(Duration::from_secs(0)));
        assert!(!is_stale(Duration::from_secs(3 * 3600 - 1)));
        assert!(is_stale(Duration::from_secs(3 * 3600)));
        assert!(is_stale(Duration::from_secs(6 * 3600)));
    }

    /// A freshly-made staging dir is, by definition, younger than the gate —
    /// the sweep must leave it alone (this is the regression test for the
    /// hazard [`sweep_stale_update_staging_at_start`]'s doc comment names:
    /// never race a directory that could still be in use). A non-staging
    /// sibling is untouched regardless of age. An old one of ours goes.
    #[cfg(target_os = "windows")]
    #[test]
    fn sweep_leaves_a_fresh_staging_dir_alone() {
        let _alone = OLD_DIRS.lock().unwrap_or_else(|e| e.into_inner());
        let old = old_staging_dir();
        let ours = stage_dir().expect("stage_dir");
        let sibling = tempfile::Builder::new()
            .prefix("not-ours.")
            .tempdir_in(std::env::temp_dir())
            .expect("sibling dir");
        make_two_hours_old(sibling.path());
        let stale = stale_staging_dirs();
        assert!(stale.contains(&old), "an old one of ours is on the list");
        assert!(!stale.contains(&ours), "a fresh one is not");
        assert!(!stale.iter().any(|dir| dir == sibling.path()), "not ours");
        sweep_stale_update_staging_at_start();
        assert!(is_gone(&old), "an old staging dir is removed");
        assert!(ours.exists(), "a fresh staging dir survives the sweep");
        assert!(
            sibling.path().exists(),
            "a non-staging sibling is never touched"
        );
        let _ = std::fs::remove_dir_all(&ours);
    }

    /// One test at a time has old staging dirs: a sweep removes every one there is.
    #[cfg(target_os = "windows")]
    static OLD_DIRS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A staging dir with a download in it, made two hours ago.
    #[cfg(target_os = "windows")]
    fn old_staging_dir() -> PathBuf {
        let dir = stage_dir().expect("stage_dir");
        std::fs::write(dir.join("pkg.msi"), b"no package").expect("write the installer");
        make_two_hours_old(&dir);
        dir
    }

    #[cfg(target_os = "windows")]
    fn make_two_hours_old(dir: &std::path::Path) {
        use std::os::windows::fs::{FileTimesExt, OpenOptionsExt};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
        };
        let made = std::time::SystemTime::now() - STALE_STAGING_DIR_AGE * 2;
        std::fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)
            .and_then(|dir| dir.set_times(std::fs::FileTimes::new().set_created(made)))
            .expect("set the time it was made");
    }

    /// Whether `dir` goes: its removal runs on a thread of its own.
    #[cfg(target_os = "windows")]
    fn is_gone(dir: &std::path::Path) -> bool {
        let end = std::time::Instant::now() + Duration::from_secs(20);
        while dir.exists() && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        !dir.exists()
    }

    /// #5372 — a removal that ends only once the sender is dropped, and what it was
    /// asked to remove.
    #[cfg(target_os = "windows")]
    fn a_removal_that_does_not_end() -> (
        impl Fn(&std::path::Path) -> std::io::Result<()> + Send + 'static,
        std::sync::mpsc::Receiver<PathBuf>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (ask, asked) = std::sync::mpsc::channel();
        let (let_go, until) = std::sync::mpsc::channel::<()>();
        let remove = move |dir: &std::path::Path| {
            let _ = ask.send(dir.to_path_buf());
            let _ = until.recv();
            Ok(())
        };
        (remove, asked, let_go)
    }

    /// #5372 — a start goes on while an old download folder is being removed,
    /// however long that takes. A folder made after it is never removed with them,
    /// not even one that the clock makes look old.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_start_goes_on_while_an_old_download_folder_is_removed() {
        let _alone = OLD_DIRS.lock().unwrap_or_else(|e| e.into_inner());
        let old = old_staging_dir();
        let (remove, asked, let_go) = a_removal_that_does_not_end();
        assert!(
            within(AT_ONCE, move || sweep_with(remove)).is_some(),
            "the start waited for the removal"
        );
        let first = asked.recv_timeout(AT_ONCE).expect("a removal has begun");
        let new = old_staging_dir();
        drop(let_go);
        let all: Vec<PathBuf> = std::iter::once(first).chain(asked).collect();
        assert!(all.contains(&old), "{all:?}");
        assert!(!all.contains(&new), "a new download's folder: {all:?}");
        for dir in [old, new] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// #5372 — nor does the updater wait for the folder of a download it does not
    /// use, and the log says that it stays. A quick removal is over when it goes on.
    #[cfg(target_os = "windows")]
    #[test]
    fn the_updater_goes_on_while_an_unused_download_is_removed() {
        let dir = stage_dir().expect("stage_dir");
        let (remove, asked, let_go) = a_removal_that_does_not_end();
        let (log, unused) = (roomler_log_capture::Captured::default(), dir.clone());
        let to = roomler_log_capture::fmt(log.clone()).finish();
        let went_on = within(DISCARD_WAIT + AT_ONCE, move || {
            roomler_log_capture::with_default(to, || discard_aside(&unused, remove));
        });
        assert!(went_on.is_some(), "the updater waited for the removal");
        assert_eq!(asked.try_recv().as_ref(), Ok(&dir));
        let said = log.text();
        assert!(
            said.contains("not removed yet, and the updater goes on"),
            "{said}"
        );
        assert!(said.contains("until a later start"), "{said}");
        drop(let_go);

        let (over, quick) = std::sync::mpsc::channel();
        discard_aside(&dir, move |dir| {
            std::thread::sleep(Duration::from_millis(100));
            let _ = over.send(());
            std::fs::remove_dir_all(dir)
        });
        assert_eq!(quick.try_recv(), Ok(()), "the updater did not wait");
        assert!(is_gone(&dir));
    }

    // ── FR-96 security review (#2055): the run-spacing gate ──────────

    #[cfg(target_os = "linux")]
    #[test]
    fn helper_gate_wait_is_the_remainder_of_the_gap() {
        let now = std::time::SystemTime::now();
        let last = now - Duration::from_secs(20);
        assert_eq!(
            helper_gate_wait(Some(last), now, Duration::from_secs(60)),
            Duration::from_secs(40)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn helper_gate_wait_is_zero_after_the_gap() {
        let now = std::time::SystemTime::now();
        let last = now - Duration::from_secs(61);
        assert_eq!(
            helper_gate_wait(Some(last), now, Duration::from_secs(60)),
            Duration::ZERO
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn helper_gate_wait_is_the_full_gap_with_no_stamp() {
        let now = std::time::SystemTime::now();
        assert_eq!(
            helper_gate_wait(None, now, Duration::from_secs(60)),
            Duration::from_secs(60)
        );
    }

    /// A stamp in the future (the clock stepped back) must not disable the gap.
    #[cfg(target_os = "linux")]
    #[test]
    fn helper_gate_wait_is_the_full_gap_for_a_future_stamp() {
        let now = std::time::SystemTime::now();
        let last = now + Duration::from_secs(5);
        assert_eq!(
            helper_gate_wait(Some(last), now, Duration::from_secs(60)),
            Duration::from_secs(60)
        );
    }

    /// A fresh stamp waits ≈ the gap; an unreadable one waits the FULL gap.
    #[cfg(target_os = "linux")]
    #[test]
    fn helper_gate_wait_at_reads_the_stamp_and_fails_safe_when_unreadable() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let stamp = tmp.path().join("update-helper-run");
        stamp_helper_gate(&stamp).expect("write stamp");
        let now = std::time::SystemTime::now();
        let wait = helper_gate_wait_at(&stamp, now, Duration::from_secs(60));
        assert!(
            wait > Duration::from_secs(55) && wait <= Duration::from_secs(60),
            "a fresh stamp waits ~the gap, got {wait:?}"
        );
        // A stamp PATH that lies under a regular file (ENOTDIR on metadata):
        // the full gap, never zero.
        let a_file = tmp.path().join("afile");
        std::fs::write(&a_file, b"x").expect("write file");
        let bogus = a_file.join("update-helper-run");
        assert_eq!(
            helper_gate_wait_at(&bogus, now, Duration::from_secs(60)),
            Duration::from_secs(60),
            "an unreadable stamp must wait the full gap"
        );
    }

    /// The Linux gate must equal launchd's ThrottleInterval, so the two update
    /// halves cannot drift to different cadences unseen.
    #[cfg(target_os = "linux")]
    #[test]
    fn update_helper_min_gap_matches_launchd_throttle_interval() {
        assert_eq!(UPDATE_HELPER_MIN_GAP, Duration::from_secs(60));
        let plist = include_str!("../packaging/macos/com.roomler.update.plist");
        assert!(
            plist.contains("<key>ThrottleInterval</key>"),
            "the plist still carries the twin"
        );
        assert!(
            plist.contains("<integer>60</integer>"),
            "ThrottleInterval is 60 s"
        );
    }

    // ── FR-96 security review (#2055): consuming the wake ────────────

    #[cfg(target_os = "linux")]
    #[test]
    fn consume_wake_removes_a_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wake = tmp.path().join("wake");
        std::fs::write(&wake, b"ts").expect("write");
        assert!(matches!(consume_wake(&wake), WakeConsumed::Removed));
        assert!(!wake.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn consume_wake_is_quiet_when_nothing_is_there() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(matches!(
            consume_wake(&tmp.path().join("absent")),
            WakeConsumed::Nothing
        ));
    }

    /// A symlink planted at the wake path is unlinked, never followed.
    #[cfg(target_os = "linux")]
    #[test]
    fn consume_wake_unlinks_a_symlink_without_following_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let canary = tmp.path().join("canary");
        std::fs::write(&canary, b"keep").expect("canary");
        let wake = tmp.path().join("wake");
        std::os::unix::fs::symlink(&canary, &wake).expect("symlink");
        assert!(matches!(consume_wake(&wake), WakeConsumed::Removed));
        assert!(!wake.exists(), "the link is gone");
        assert_eq!(
            std::fs::read(&canary).unwrap(),
            b"keep",
            "the symlink target was not followed"
        );
    }

    /// A directory planted at the wake path (what unlink refuses, and what left
    /// in place would re-trigger the path unit forever) is moved aside and
    /// removed, leaving nothing behind.
    #[cfg(target_os = "linux")]
    #[test]
    fn consume_wake_moves_a_planted_directory_aside_and_removes_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wake = tmp.path().join("wake");
        std::fs::create_dir(&wake).expect("mkdir wake");
        std::fs::write(wake.join("x"), b"planted").expect("file in planted dir");
        match consume_wake(&wake) {
            WakeConsumed::MovedAside { cleanup } => {
                assert!(cleanup.is_none(), "removed cleanly: {cleanup:?}")
            }
            other => panic!("expected MovedAside, got {other:?}"),
        }
        assert!(!wake.exists(), "the planted directory is gone");
        let leftovers = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".roomler-update-check.aside.")
            })
            .count();
        assert_eq!(leftovers, 0, "no aside dir left behind");
    }

    /// `queue_update_check` refuses to write through a planted symlink
    /// (`O_NOFOLLOW`) — a per-user daemon must not be tricked into clobbering
    /// an arbitrary file through the sticky /var/tmp name.
    #[cfg(unix)]
    #[test]
    fn queue_update_check_refuses_a_planted_symlink() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let canary = tmp.path().join("canary");
        std::fs::write(&canary, b"keep").expect("canary");
        let link = tmp.path().join("wake");
        std::os::unix::fs::symlink(&canary, &link).expect("symlink");
        assert!(
            queue_update_check_at(&link).is_err(),
            "writing must refuse a symlink at the wake path"
        );
        assert_eq!(
            std::fs::read(&canary).unwrap(),
            b"keep",
            "the symlink target was not written through"
        );
    }

    // ── FR-96 P2a: the per-user daemon steps aside for the root helper ─

    /// Every combination of who-is-asking × the kill switch × enabled. The
    /// only one that steps aside is a per-user daemon, switch on, helper
    /// enabled; a root daemon never does (AC4), and warns when it sees one.
    #[cfg(target_os = "linux")]
    #[test]
    fn update_owner_is_the_helper_only_for_a_per_user_daemon_with_it_enabled() {
        let link = || Some(PathBuf::from("/etc/systemd/system/paths.target.wants/x"));
        assert_eq!(
            decide_update_owner(1000, true, link()),
            UpdateOwner::Helper(link().unwrap())
        );
        assert!(matches!(
            decide_update_owner(1000, true, None),
            UpdateOwner::InProcess(_)
        ));
        assert!(
            matches!(
                decide_update_owner(1000, false, link()),
                UpdateOwner::InProcess(_)
            ),
            "ROOMLERD_UPDATE_HELPER=0 must give back the in-process path"
        );
        assert_eq!(
            decide_update_owner(0, true, link()),
            UpdateOwner::InProcessBesideHelper(link().unwrap()),
            "a root daemon keeps installing, and is told the two may race"
        );
        assert!(matches!(
            decide_update_owner(0, true, None),
            UpdateOwner::InProcess(_)
        ));
        assert!(matches!(
            decide_update_owner(0, false, link()),
            UpdateOwner::InProcessBesideHelper(_)
        ));
    }

    /// An enable link counts only if it LEADS to a unit file: a link left
    /// dangling by a removed package must not make this daemon forward wakes
    /// nobody hears (the safe direction is in-process).
    #[cfg(target_os = "linux")]
    #[test]
    fn helper_enable_link_follows_the_link_to_the_unit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let unit = tmp.path().join("roomler-update.path");
        let live = tmp.path().join("paths.target.wants-roomler-update.path");
        let dangling = tmp.path().join("timers.target.wants-roomler-update.timer");
        let absent = tmp.path().join("never-made");
        std::fs::write(&unit, b"[Path]\n").expect("unit");
        std::os::unix::fs::symlink(&unit, &live).expect("live link");
        std::os::unix::fs::symlink(tmp.path().join("removed.timer"), &dangling)
            .expect("dangling link");

        assert_eq!(
            helper_enable_link_in(&[absent.as_path(), dangling.as_path(), live.as_path()]),
            Some(live.clone()),
            "the first link that leads to a unit"
        );
        assert_eq!(
            helper_enable_link_in(&[absent.as_path(), dangling.as_path()]),
            None,
            "a dangling link is not an enabled helper"
        );
        assert_eq!(helper_enable_link_in(&[]), None);
    }

    /// The links the daemon looks for must be where `systemctl enable` (and
    /// `enable --runtime`) puts each unit: its `WantedBy=` target's `.wants`.
    /// Changing a unit's target without this list would leave every per-user
    /// daemon installing in-process beside an enabled helper, unseen.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_enable_links_are_where_systemctl_enable_puts_the_units() {
        let mut want = Vec::new();
        for (unit, text) in [
            (
                "roomler-update.path",
                include_str!("../packaging/linux/roomler-update.path"),
            ),
            (
                "roomler-update.timer",
                include_str!("../packaging/linux/roomler-update.timer"),
            ),
        ] {
            let target = text
                .lines()
                .find_map(|l| l.trim().strip_prefix("WantedBy="))
                .unwrap_or_else(|| panic!("{unit} has no WantedBy="));
            for root in ["/etc/systemd/system", "/run/systemd/system"] {
                want.push(format!("{root}/{target}.wants/{unit}"));
            }
        }
        let mut have: Vec<String> = UPDATE_HELPER_ENABLE_LINKS
            .iter()
            .map(|s| s.to_string())
            .collect();
        want.sort();
        have.sort();
        assert_eq!(have, want);
    }

    /// The per-user unit must let the daemon write the wake file: its sandbox
    /// (ProtectSystem=strict) leaves /var/tmp read-only wherever the user
    /// manager applies it, and then every push fails EROFS (Fedora).
    #[cfg(target_os = "linux")]
    #[test]
    fn the_user_unit_lets_the_daemon_write_the_wake_file() {
        let unit = include_str!("../packaging/linux/roomler.service");
        let dir = std::path::Path::new(LINUX_UPDATE_TRIGGER)
            .parent()
            .expect("the wake file has a directory");
        let granted = unit
            .lines()
            .filter_map(|l| l.trim().strip_prefix("ReadWritePaths="))
            .flat_map(str::split_whitespace)
            .map(|p| p.trim_start_matches('-'))
            .any(|p| std::path::Path::new(p) == dir);
        assert!(
            granted,
            "roomler.service must carry ReadWritePaths= for {}",
            dir.display()
        );
    }

    /// FR-96 P5 — who can install a release in-process: root always, a non-root
    /// process only without `no_new_privs` (under its unit, never).
    #[cfg(target_os = "linux")]
    #[test]
    fn only_root_or_a_process_without_no_new_privs_installs_in_process() {
        assert!(can_install_in_process(0, false));
        assert!(can_install_in_process(0, true));
        assert!(
            can_install_in_process(1000, false),
            "a daemon started by hand"
        );
        assert!(
            !can_install_in_process(1000, true),
            "a per-user daemon under its unit"
        );
    }

    /// FR-96 P5 — the helper's step-aside reads the links that `systemctl
    /// enable roomlerd.service` makes.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_system_daemon_links_are_its_install_target() {
        let unit = include_str!("../packaging/linux/roomlerd.service");
        assert!(
            unit.lines()
                .any(|l| l.trim() == "WantedBy=multi-user.target"),
            "roomlerd.service's install target moved: update SYSTEM_DAEMON_ENABLE_LINKS"
        );
        for link in SYSTEM_DAEMON_ENABLE_LINKS {
            assert!(
                link.ends_with("/multi-user.target.wants/roomlerd.service"),
                "{link}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    async fn drained(tx: &tokio::sync::mpsc::Sender<UpdateAsk>) {
        for _ in 0..200 {
            if tx.capacity() == tx.max_capacity() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the push was never taken");
    }

    #[cfg(target_os = "linux")]
    async fn appears_soon(p: &std::path::Path) -> bool {
        for _ in 0..200 {
            if p.exists() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    /// FR-96 P5 — a daemon that cannot install, on a host whose helper is off:
    /// a push writes no wake (nothing would hear it). Once the helper is on,
    /// the push that finds it is forwarded, and so is every later one. The
    /// loop ends on shutdown.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_daemon_waiting_for_the_helper_hands_over_once_it_is_enabled() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wake = tmp.path().join("roomler-update-check");
        let on = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let (trigger_tx, trigger_rx) = tokio::sync::mpsc::channel(4);
        let (w, o) = (wake.clone(), on.clone());
        let task = tokio::spawn(async move {
            let probe = move || {
                o.load(std::sync::atomic::Ordering::SeqCst).then(|| {
                    PathBuf::from("/etc/systemd/system/paths.target.wants/roomler-update.path")
                })
            };
            wait_for_the_helper_with(
                &w,
                probe,
                Duration::from_secs(3600),
                shutdown_rx,
                trigger_rx,
            )
            .await
        });

        trigger_tx
            .send(UpdateAsk::Operator(a_push(None)))
            .await
            .expect("push");
        drained(&trigger_tx).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!wake.exists(), "with the helper off, a push wakes nothing");

        on.store(true, std::sync::atomic::Ordering::SeqCst);
        trigger_tx
            .send(UpdateAsk::Operator(a_push(None)))
            .await
            .expect("push");
        assert!(
            appears_soon(&wake).await,
            "the push that finds the helper on is forwarded"
        );

        std::fs::remove_file(&wake).expect("the helper consumes it");
        trigger_tx
            .send(UpdateAsk::Operator(a_push(None)))
            .await
            .expect("push");
        assert!(appears_soon(&wake).await, "and so is every later one");

        // #4245 — the recheck after a long control-socket outage wakes the
        // helper as a push does.
        std::fs::remove_file(&wake).expect("the helper consumes it");
        trigger_tx
            .send(UpdateAsk::OutageRecheck)
            .await
            .expect("recheck");
        assert!(appears_soon(&wake).await, "a recheck is forwarded too");

        shutdown_tx.send(true).expect("shutdown");
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the loop ends on shutdown")
            .expect("join");
    }

    /// FR-96 P5 — the periodic recheck hands over without a push, and invents
    /// no wake while doing it; the next push is then forwarded.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_daemon_waiting_for_the_helper_hands_over_on_its_recheck_too() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wake = tmp.path().join("roomler-update-check");
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let (trigger_tx, trigger_rx) = tokio::sync::mpsc::channel(4);
        let w = wake.clone();
        let task = tokio::spawn(async move {
            let probe = || {
                Some(PathBuf::from(
                    "/etc/systemd/system/timers.target.wants/roomler-update.timer",
                ))
            };
            wait_for_the_helper_with(
                &w,
                probe,
                Duration::from_millis(20),
                shutdown_rx,
                trigger_rx,
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !wake.exists(),
            "the recheck hands over without inventing a wake"
        );
        trigger_tx
            .send(UpdateAsk::Operator(a_push(None)))
            .await
            .expect("push");
        assert!(appears_soon(&wake).await, "the next push is forwarded");

        shutdown_tx.send(true).expect("shutdown");
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the loop ends on shutdown")
            .expect("join");
    }

    /// The record of 0.4.9990, held back by `cause`, or counted once.
    fn a_record(cause: crate::held_release::Cause, tries: u32) -> crate::held_release::Record {
        crate::held_release::Record {
            version: "0.4.9990".into(),
            cause,
            tries,
            since_unix: 1_795_000_000,
            last_try_unix: 1_795_000_000,
            why: String::new(),
        }
    }

    /// #5125, #3346 — the one decision under every automatic check and every push that
    /// names no release. N+1 failed twice here, or was rolled back from: left alone,
    /// and said so in a word of its own, never "up to date" and never a skipped check.
    /// N+2 installs. A pin asks none of this.
    #[test]
    fn a_held_release_is_left_alone_and_the_next_one_installs() {
        use crate::held_files::Next;
        use crate::held_release::Cause;
        let (n, n1, n2) = ("0.4.9989", "agent-v0.4.9990", "agent-v0.4.9991");
        let check =
            |latest: &str, record, rule| may_install(latest, n, || Next::Go, || vec![record], rule);
        let alone = HeldRule::LeaveAlone;
        assert_eq!(
            check(n1, a_record(Cause::InstallFailed, 1), alone),
            Ok(alone)
        );
        for (record, says) in [
            (a_record(Cause::InstallFailed, 2), "failed 2 times"),
            (a_record(Cause::RolledBack, 0), "rolled itself back"),
            (a_record(Cause::PutBack, 0), "an older release was put back"),
        ] {
            let Err(CheckOutcome::HeldBack {
                current,
                latest,
                why,
            }) = check(n1, record.clone(), alone)
            else {
                panic!("{n1} was not held back");
            };
            assert_eq!((current.as_str(), latest.as_str()), (n, n1));
            assert!(
                why.contains("0.4.9990 is held back") && why.contains(says),
                "{why}"
            );
            assert_eq!(check(n2, record.clone(), alone), Ok(alone));
            let again = HeldRule::TryAgain;
            assert_eq!(check(n1, record.clone(), again), Ok(again));
            assert!(matches!(
                check(n, record, alone),
                Err(CheckOutcome::UpToDate { .. })
            ));
        }
        assert_eq!(may_install(n1, n, || Next::Go, Vec::new, alone), Ok(alone));
    }

    /// #5122 — a release that is installed, with one file still held, is not a failed
    /// one: its own rule decides, whatever the record says.
    #[test]
    fn an_installed_release_with_a_held_file_keeps_its_own_rule() {
        use crate::held_files::Next;
        let held = || vec![a_record(crate::held_release::Cause::InstallFailed, 2)];
        let check = |there: Next| {
            may_install(
                "agent-v0.4.9990",
                "0.4.9989",
                || there,
                held,
                HeldRule::LeaveAlone,
            )
        };
        // Its download asks the records no more either.
        assert_eq!(check(Next::Finish), Ok(HeldRule::TryAgain));
        let left = check(Next::Leave {
            about: "0.4.9990".into(),
            why: "another program has the file open".into(),
        });
        // #5132 — and in a word of its own: neither a failed check, which `Skipped`
        // is, nor a release held back.
        let Err(outcome @ CheckOutcome::WaitsForRestart { .. }) = left else {
            panic!("{left:?}");
        };
        let word = roomler_ai_remote_control::models::UpdateWaitWord::WAITS_FOR_RESTART;
        assert_eq!(push_answer(&outcome, None), (word, Some("0.4.9990".into())));
        assert!(ends_the_push(word));
        let mut early = EarlyLooks::default();
        early.one_more(Duration::ZERO, 0.0, CHECK_INTERVAL);
        let next = recheck_after(&outcome, &mut early, CHECK_INTERVAL);
        assert_eq!((next, early), (None, EarlyLooks::default()));
        let log = crate::peer::files_log_tests::Logged::start(tracing::Level::INFO);
        let (tx, rx) = tokio::sync::watch::channel(false);
        let acted = act_on_outcome_with(outcome, &tx, |_, _| panic!("an installer ran"));
        assert!(acted == Acted::Nothing && !*rx.borrow());
        assert!(log.text().contains("has the file open"), "{}", log.text());
    }

    /// The device of [`crate::held_files::DeviceForTest`], until the guard drops.
    struct OnADevice;

    impl OnADevice {
        fn with(installed: &str, hold: crate::held_files::Hold) -> Self {
            let device = crate::held_files::DeviceForTest {
                installed: installed.into(),
                hold,
            };
            crate::held_files::DeviceForTest::set(Some(device));
            Self
        }
    }

    impl Drop for OnADevice {
        fn drop(&mut self) {
            crate::held_files::DeviceForTest::set(None);
        }
    }

    /// #5132 — a push that names a release looks first, as a check does. Installed, with
    /// the file held: no installer. Not installed: it installs, held back (#5125) or
    /// not, because a pin does not ask that record. The release this daemon runs, or an
    /// older one, is the repair or the refusal it was, unless a newer release waits.
    #[test]
    fn a_push_that_names_the_installed_release_starts_nothing_over_a_held_file() {
        use crate::held_files::Hold;
        let (named, version) = ("agent-v99.0.1", "99.0.1");
        for hold in [Hold::Held, Hold::Unknown] {
            let _device = OnADevice::with(version, hold);
            for asker in [Asker::ByName, Asker::PUSH] {
                let outcome = left_to_a_restart(named, &asker).expect("it waits");
                assert_eq!(
                    push_answer(&outcome, None),
                    ("waits_for_restart", Some(version.into())),
                    "{hold:?}, {asker:?}"
                );
            }
            assert_eq!(left_to_a_restart("agent-v99.0.2", &Asker::ByName), None);
        }
        // The version this daemon runs, or an older one: Windows Installer refuses it
        // over the newer product, so its install would be an outage for nothing.
        for hold in [Hold::Held, Hold::Free, Hold::Unknown] {
            let _device = OnADevice::with(version, hold);
            for older in [env!("CARGO_PKG_VERSION"), "agent-v0.0.1"] {
                let outcome = left_to_a_restart(older, &Asker::ByName).expect(older);
                assert_eq!(
                    push_answer(&outcome, None),
                    ("waits_for_restart", Some(version.into()))
                );
                let CheckOutcome::WaitsForRestart { why, .. } = outcome else {
                    panic!("{outcome:?}");
                };
                assert!(why.contains("cannot go in over a newer one"), "{why}");
            }
        }
        // Nothing waits: a pin on the version that runs is the repair it was.
        for hold in [Hold::Held, Hold::Free] {
            let _device = OnADevice::with(env!("CARGO_PKG_VERSION"), hold);
            for older in [env!("CARGO_PKG_VERSION"), "agent-v0.0.1"] {
                assert_eq!(left_to_a_restart(older, &Asker::ByName), None, "{older}");
            }
        }
        // An older release than the installed one: Windows Installer refuses it.
        {
            let _device = OnADevice::with("99.0.2", Hold::Free);
            let outcome = left_to_a_restart(named, &Asker::ByName).expect("refused");
            assert_eq!(push_answer(&outcome, None).1.as_deref(), Some("99.0.2"));
        }
        // Let go: the push finishes it. Not installed: it installs.
        for (installed, hold) in [(version, Hold::Free), ("0.0.1", Hold::Held)] {
            let _device = OnADevice::with(installed, hold);
            assert_eq!(left_to_a_restart(named, &Asker::ByName), None);
        }
    }

    /// #5132 — the arm a push takes with FR-156's switch off looks first too: nothing is
    /// asked of the feed, and nothing installed.
    #[tokio::test]
    async fn a_forced_push_starts_nothing_over_a_held_file() {
        let feed = Feed::of(serde_json::json!([])).await;
        let _device = OnADevice::with("99.0.1", crate::held_files::Hold::Held);
        for named in ["agent-v99.0.1", env!("CARGO_PKG_VERSION")] {
            let outcome = forced_check(Some(named)).await;
            assert_eq!(
                push_answer(&outcome, None),
                ("waits_for_restart", Some("99.0.1".into())),
                "{named}: {outcome:?}"
            );
        }
        assert!(feed.0.requests().is_empty(), "{:?}", feed.0.requests());
    }

    /// The one update feed of this thread, until it drops.
    struct Feed(FakeEndpoint);

    impl Feed {
        async fn of(releases: serde_json::Value) -> Self {
            let feed = FakeEndpoint::start(FEED_PATH, "200 OK", releases.to_string()).await;
            FEED_HERE.with(|f| *f.borrow_mut() = Some(feed.url.clone()));
            Self(feed)
        }

        /// A release with no installer: a check that would take it says so.
        fn release(tag: &str) -> serde_json::Value {
            serde_json::json!([{
                "tag_name": tag, "draft": false, "prerelease": false, "assets": [],
            }])
        }
    }

    impl Drop for Feed {
        fn drop(&mut self) {
            FEED_HERE.with(|f| *f.borrow_mut() = None);
        }
    }

    /// #5132 — `self-update` asks the service, over the daemon's own dispatcher, and goes
    /// by the answer: a release that waits there and one that is held back there are left
    /// alone in the service's words. Where the machine's record is closed to the service
    /// too, or the service does not answer, the person is told what is not known.
    #[tokio::test]
    async fn a_persons_check_goes_by_what_the_service_answers() {
        use crate::held_files::Hold;
        use crate::held_release::Store;
        use crate::update_holds::tests::Asks;
        use tunnel_core::localapi::{UpdateHold, UpdateHoldsInfo};
        struct NoStore;
        impl Drop for NoStore {
            fn drop(&mut self) {
                Store::set_for_test(None);
            }
        }
        const CLOSED: &str = UpdateHoldsInfo::CLOSED;
        let dir = tempfile::tempdir().expect("a folder");
        let _no_store = NoStore;
        Store::set_for_test(Some(Store::beside_a_closed_one(dir.path())));
        let alone = HeldRule::LeaveAlone;
        let says = |state: &str, file: &str, closed| UpdateHoldsInfo {
            running: env!("CARGO_PKG_VERSION").into(),
            holds: vec![UpdateHold {
                version: "99.0.1".into(),
                state: state.into(),
                file: file.into(),
                why: format!("the service says {state}"),
            }],
            closed,
        };
        {
            let _feed = Feed::of(Feed::release("agent-v99.0.1")).await;
            for (installed, state, file) in [
                ("99.0.1", UpdateHold::WAITS_FOR_RESTART, UpdateHold::HELD),
                (env!("CARGO_PKG_VERSION"), UpdateHold::HELD_BACK, ""),
            ] {
                let _device = OnADevice::with(installed, Hold::Unknown);
                let _asks = Asks::a_service_that_says(Some(says(state, file, true)));
                let (outcome, said) = check_for_a_person(alone, false).await;
                assert_eq!(push_answer(&outcome, None).0, state, "{outcome:?}");
                assert!(said.starts_with("Staying on "), "{said}");
                assert!(
                    said.contains(&format!("the service says {state}")),
                    "{said}"
                );
            }
            // What the service says of another release is nothing about this one.
            let _device = OnADevice::with(env!("CARGO_PKG_VERSION"), Hold::Unknown);
            let nothing = UpdateHoldsInfo::default();
            let _asks = Asks::a_service_that_says(Some(nothing));
            let (outcome, _) = check_for_a_person(alone, false).await;
            assert!(matches!(outcome, CheckOutcome::Skipped(_)), "{outcome:?}");
        }
        let newest = concat!("agent-v", env!("CARGO_PKG_VERSION"));
        let _feed = Feed::of(Feed::release(newest)).await;
        let closed = |closed| UpdateHoldsInfo {
            closed,
            ..Default::default()
        };
        for (service, not_known) in [
            (Some(closed(true)), true),
            (Some(closed(false)), false),
            (None, true),
        ] {
            let _asks = Asks::a_service_that_says(service.clone());
            let (_, said) = check_for_a_person(alone, true).await;
            assert!(said.starts_with("Up to date"), "{said}");
            assert_eq!(said.contains(CLOSED), not_known, "{service:?}: {said}");
            let (_, said) = check_for_a_person(HeldRule::TryAgain, true).await;
            assert!(!said.contains(CLOSED), "asked for it: {said}");
        }
    }

    /// #5379 — a person who asks for an update while one of ours is at work is told so, by
    /// what this process sees itself or by the service, and nothing is looked for or
    /// started. Asked for a release that is held back they are told the same.
    #[tokio::test]
    async fn a_person_who_asks_during_an_install_is_told_of_it() {
        use crate::post_install::{AtWorkHere, OurInstall};
        use crate::update_holds::tests::Asks;
        use tunnel_core::localapi::{UpdateHold, UpdateHoldsInfo};
        // A newer one is out by now.
        let _feed = Feed::of(Feed::release("agent-v99.0.2")).await;
        let ours = OurInstall {
            version: "99.0.1".into(),
            began_unix: 1_800_000_000,
        };
        let told = UpdateHoldsInfo {
            running: env!("CARGO_PKG_VERSION").into(),
            holds: vec![UpdateHold {
                version: "99.0.1".into(),
                state: UpdateHold::INSTALLING.into(),
                why: ours.sentence(),
                ..Default::default()
            }],
            closed: true,
        };
        for by_the_service in [false, true] {
            let _asks = Asks::a_service_that_says(by_the_service.then(|| told.clone()));
            let _at_work = AtWorkHere::on((!by_the_service).then(|| ours.clone()));
            for rule in [HeldRule::LeaveAlone, HeldRule::TryAgain] {
                for check_only in [false, true] {
                    let (outcome, said) = check_for_a_person(rule, check_only).await;
                    let CheckOutcome::PutOff { latest, .. } = outcome else {
                        panic!("{by_the_service}: {outcome:?}");
                    };
                    assert_eq!(latest, "99.0.1");
                    let current = env!("CARGO_PKG_VERSION");
                    let why = ours.sentence();
                    assert_eq!(said, format!("Staying on {current}: {why}."));
                }
            }
        }
    }

    /// #5132 — a person's process that cannot read the service's record goes by what the
    /// service told it: the release it holds back is left alone there too, unless the
    /// person asks for it again. Every other release installs, and so does this one where
    /// the service said nothing, as an older one does.
    #[test]
    fn a_person_told_that_a_release_is_held_back_is_offered_no_install_of_it() {
        use tunnel_core::localapi::{UpdateHold, UpdateHoldsInfo};
        let hold = |state: &str| UpdateHold {
            version: "0.4.9990".into(),
            state: state.into(),
            why: "0.4.9990 is held back: its install failed 2 times on this device".into(),
            ..Default::default()
        };
        let person = |holds| Asker::Person {
            told: Some(UpdateHoldsInfo {
                running: "0.4.9989".into(),
                holds,
                ..Default::default()
            }),
        };
        let told = person(vec![hold(UpdateHold::HELD_BACK)]);
        let check = |latest: &str, asker: &Asker, rule| {
            told_held_back(latest, "0.4.9989", asker, rule).map_err(|outcome| match outcome {
                CheckOutcome::HeldBack { latest, why, .. } => (latest, why),
                other => panic!("{other:?}"),
            })
        };
        let (latest, why) = check("0.4.9990", &told, HeldRule::LeaveAlone).unwrap_err();
        assert_eq!(latest, "0.4.9990");
        assert!(why.contains("its install failed 2 times"), "{why}");
        let (again, alone) = (HeldRule::TryAgain, HeldRule::LeaveAlone);
        assert_eq!(check("0.4.9990", &told, again), Ok(again));
        assert_eq!(check("0.4.9991", &told, alone), Ok(alone));
        let waits = person(vec![hold(UpdateHold::WAITS_FOR_RESTART)]);
        for asker in [&waits, &person(vec![]), &Asker::PUSH, &Asker::Timer] {
            assert_eq!(check("0.4.9990", asker, alone), Ok(alone));
        }
    }

    /// #5132 — the same in the loop's own look: a push that names the release waits for
    /// live work as before, and ends with the word at the first look that finds the
    /// release installed and its file held. Not on Linux, where the end of a push moves
    /// the companion's package.
    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn a_push_ends_at_the_look_that_finds_the_file_held() {
        use crate::held_files::Hold;
        let _turn = REPORT_TURN.lock().await;
        let registry = crate::rc_sessions::RcSessionRegistry::new();
        let (shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let mut push = Push::from_frame_at(
            Some("agent-v99.0.1".into()),
            Some(900),
            Some("p-5132".into()),
            PUSH_CLOCK.now_ms(),
            now_unix(),
        );
        push.until_unix = now_unix() + 900;
        let mut pending = None;
        let mut early = EarlyLooks::default();
        take_push(&mut pending, &mut early, push);
        let busy = busy_in_a_session();
        let mut wedge = WedgeClock::default();
        for (installed, waits) in [("0.0.1", true), ("99.0.1", false)] {
            let _device = OnADevice::with(installed, Hold::Held);
            let looked = look_at_push(
                &mut pending,
                &busy,
                &mut wedge,
                &registry,
                &shutdown_tx,
                &mut early,
                &mut PutOffs::default(),
                CHECK_INTERVAL,
            )
            .await;
            assert_eq!(looked, PushLook::Settled);
            assert_eq!(pending.is_some(), waits, "installed: {installed}");
            let said = REPORTED.lock().unwrap_or_else(|e| e.into_inner());
            let word = &said.as_ref().expect("the push is answered").word;
            assert_eq!(word.push_id, "p-5132");
            assert_eq!(word.version.as_deref(), Some("99.0.1"));
            let state = if waits {
                "waiting"
            } else {
                "waits_for_restart"
            };
            assert_eq!(word.state, state);
        }
        assert!(!*shutdown.borrow(), "nothing was installed");
        *REPORTED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The looks after an update that was put off: soon, then at the interval. The
    /// person is told at the third in a row, or a day after the first. A check that
    /// finds nothing to install ends the row, and one that could not say does not.
    #[test]
    fn an_update_put_off_is_looked_at_again_soon_and_then_told() {
        let minutes = |m: u64| Duration::from_secs(m * 60);
        let mut put_offs = PutOffs::default();
        let looks = [0, 5, 20, 80].map(|m| put_offs.one_more(m * 60_000, CHECK_INTERVAL));
        let expected = [
            (minutes(5), false),
            (minutes(15), false),
            (minutes(60), true),
            (CHECK_INTERVAL, true),
        ];
        assert_eq!(looks, expected);

        let mut put_offs = PutOffs::default();
        let day = 24 * 60 * 60_000;
        assert!(!put_offs.one_more(7, CHECK_INTERVAL).1);
        let mut other = put_offs.clone();
        assert!(!other.one_more(7 + day - 1, CHECK_INTERVAL).1);
        assert!(put_offs.one_more(7 + day, CHECK_INTERVAL).1);

        let since = put_offs.clone();
        put_offs.checked(&CheckOutcome::Unreachable("no network".into()));
        put_offs.checked(&CheckOutcome::Skipped("403".into()));
        assert_eq!(put_offs, since);
        put_offs.checked(&CheckOutcome::UpToDate {
            current: "0.4.1".into(),
            latest: "agent-v0.4.1".into(),
        });
        assert_eq!(put_offs, PutOffs::default());

        assert_eq!(
            put_off_words("agent-v0.4.999"),
            "An update to 0.4.999 is waiting: another program has one of Roomler's files open. \
             Roomler tries again by itself. If this stays, restart the computer."
        );
    }

    fn put_off() -> CheckOutcome {
        CheckOutcome::PutOff {
            current: "0.4.1".into(),
            latest: "agent-v0.4.999".into(),
            why: "the update to agent-v0.4.999 is put off, because of a file".into(),
        }
    }

    /// The loop's own check: an update that is put off moves the next look and leaves
    /// the defer budget as it was, and a check after it that finds the daemon up to date
    /// leaves the interval, with the budget started again.
    #[tokio::test]
    async fn the_loop_looks_again_soon_after_a_put_off() {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let (mut early, mut put_offs) = (EarlyLooks::default(), PutOffs::default());
        early.one_more(Duration::ZERO, 0.0, CHECK_INTERVAL);
        for minutes in [5, 15, 60] {
            let mut next = None;
            // What the cap's forced check left ([`CycleArm::defers_after`]).
            let mut defers = 0;
            let ends = act_and_look_again(
                put_off(),
                &tx,
                &mut early,
                &mut put_offs,
                CHECK_INTERVAL,
                &mut next,
                (&mut defers, MAX_CONSECUTIVE_DEFERS),
            );
            assert!(!ends.await);
            assert_eq!(next, Some(Duration::from_secs(minutes * 60)));
            assert_eq!(
                defers, MAX_CONSECUTIVE_DEFERS,
                "the next look is at the cap"
            );
            assert_eq!(early, EarlyLooks::default(), "the server was reached");
        }
        let up_to_date = CheckOutcome::UpToDate {
            current: "0.4.1".into(),
            latest: "agent-v0.4.1".into(),
        };
        let mut next = None;
        let mut defers = 0;
        let ends = act_and_look_again(
            up_to_date,
            &tx,
            &mut early,
            &mut put_offs,
            CHECK_INTERVAL,
            &mut next,
            (&mut defers, MAX_CONSECUTIVE_DEFERS),
        );
        assert!(!ends.await && !*rx.borrow());
        assert_eq!(defers, 0);
        assert_eq!((next, put_offs), (None, PutOffs::default()));
        assert_eq!(
            check_says(&put_off(), false, false),
            "Staying on 0.4.1: the update to agent-v0.4.999 is put off, because of a file."
        );
    }

    /// An install that began nothing is a put-off, and any other that did not start
    /// is none.
    #[cfg(target_os = "windows")]
    #[test]
    fn an_install_not_begun_is_a_put_off() {
        let ready = CheckOutcome::UpdateReady {
            current: "0.4.1".into(),
            latest: "agent-v0.4.999".into(),
            installer_path: "installer".into(),
        };
        let (tx, rx) = tokio::sync::watch::channel(false);
        let acted = act_on_outcome_with(ready, &tx, |_, _| {
            Err(anyhow::anyhow!("a file is in use").context(NotBegun))
        });
        let latest = "agent-v0.4.999".to_string();
        assert_eq!(acted, Acted::PutOff { latest });
        assert!(!*rx.borrow());
    }

    /// Nothing is downloaded for an update while another program has a file open
    /// that the install starts with.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn nothing_is_downloaded_while_a_file_is_in_use() {
        let dir = tempfile::tempdir().expect("a folder");
        let files = ["installs.exe", "roomlerd.exe"].map(|name| dir.path().join(name));
        for file in &files {
            std::fs::write(file, b"no program").expect("write a file");
        }
        let look = async |files: Vec<PathBuf>| {
            let downloaded = std::cell::Cell::new(false);
            let download = async {
                downloaded.set(true);
                CheckOutcome::Skipped("downloaded".into())
            };
            let outcome = unless_in_use("agent-v0.4.999", files, download).await;
            (outcome, downloaded.get())
        };
        for (used, kind) in files.iter().zip(Kind::STOP_A_READ) {
            let holder = Holder::of(used, kind);
            let (outcome, downloaded) = look(files.to_vec()).await;
            assert!(!downloaded, "{kind:?}");
            let CheckOutcome::PutOff { latest, why, .. } = outcome else {
                panic!("{kind:?}: {outcome:?}");
            };
            assert_eq!(latest, "agent-v0.4.999");
            assert!(why.contains(&used.display().to_string()), "{why}");
            drop(holder);
            let (_, downloaded) = look(files.to_vec()).await;
            assert!(downloaded, "{kind:?}: it is free");
        }
    }

    /// What installs a package here, and every file of both.
    #[cfg(target_os = "windows")]
    fn package_files() -> std::collections::BTreeSet<String> {
        let names = BOTH_MSIS.into_iter().flat_map(|(_, wxs)| packaged(wxs));
        names.chain(["installs.exe".to_string()]).collect()
    }

    /// A folder with [`package_files`], none of them a program, and what an update
    /// there opens or replaces: first what installs it, then the daemon.
    #[cfg(target_os = "windows")]
    fn a_package_folder() -> (tempfile::TempDir, Vec<PathBuf>) {
        let dir = tempfile::tempdir().expect("a folder");
        for name in package_files() {
            std::fs::write(dir.path().join(name), b"no program").expect("write a file");
        }
        let [installs, own] = ["installs.exe", "roomlerd.exe"].map(|n| dir.path().join(n));
        let files = files_of_an_update(&installs, &own);
        (dir, files)
    }

    #[cfg(target_os = "windows")]
    async fn no_download() -> CheckOutcome {
        panic!("downloaded")
    }

    /// Each file that an update replaces puts it off by itself, and is named.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn an_update_is_put_off_for_each_file_that_it_replaces() {
        let one = |(i, name): (usize, String)| async move {
            let (dir, files) = a_package_folder();
            let kind = Kind::STOP_A_READ[i % 2];
            let used = dir.path().join(name);
            let _holder = Holder::of(&used, kind);
            let outcome = unless_in_use("agent-v0.4.999", files, no_download()).await;
            let CheckOutcome::PutOff { why, .. } = outcome else {
                panic!("{kind:?}: {outcome:?}");
            };
            assert!(why.contains(&used.display().to_string()), "{why}");
        };
        futures::future::join_all(package_files().into_iter().enumerate().map(one)).await;
    }

    /// One limit is for all of them: each of two lets go within it, one after the
    /// other, and both together do not.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn an_update_waits_once_for_all_of_its_files() {
        let (_dir, files) = a_package_folder();
        let after = crate::post_install::HELD_WAIT * 4 / 5;
        let holders = [&files[1], &files[2]].map(|f| Holder::of(f, Kind::Batch).lets_go(after));
        let outcome = unless_in_use("agent-v0.4.999", files, no_download()).await;
        assert!(
            matches!(outcome, CheckOutcome::PutOff { .. }),
            "{outcome:?}"
        );
        for holder in holders {
            holder.join().expect("it lets go");
        }
    }

    /// A program of the package that runs puts no update off, neither before its
    /// download nor before its installer starts: the command line and the launcher can
    /// run for days.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn an_update_is_not_put_off_for_a_program_that_runs() {
        let (dir, files) = a_package_folder();
        let (_folder, _, installer) = installed_and_downloaded();
        let mut running = ["roomler.exe", "roomlerdw.exe"].map(|name| {
            let program = dir.path().join(name);
            std::fs::copy(no_wait::windows_tool("ping.exe"), &program).expect("copy a tool");
            let mut ping = std::process::Command::new(&program);
            ping.args(["-n", "60", "localhost"])
                .stdout(std::process::Stdio::null());
            no_wait::spawn_kept(&mut ping, Deadline::after(NOBODYS)).expect("it starts")
        });
        let (installs, own) = (files[0].clone(), files[1].clone());
        let download = async { CheckOutcome::Skipped("downloaded".into()) };
        let outcome = unless_in_use("agent-v0.4.999", files, download).await;
        let begun = spawn_watched_with(
            &installer,
            Some("agent-v0.4.999"),
            WhenHeld::PutOff,
            || Ok(own.clone()),
            &installs,
            || (),
            |_, _| bail!("no installer in a test"),
        );
        let ran = running.each_mut().map(|program| {
            let runs = program.try_wait().expect("asks").is_none();
            let _ = program.kill();
            let _ = program.wait();
            runs
        });
        discard_staging(&installer);
        assert!(matches!(outcome, CheckOutcome::Skipped(_)), "{outcome:?}");
        let e = begun.expect_err("the installer's own error");
        assert!(!e.is::<NotBegun>(), "{e:#}");
        assert_eq!(ran, [true; 2], "each ran all the while");
    }

    /// Reads `file` and lets others read and write it, and not delete it.
    #[cfg(target_os = "windows")]
    fn a_reader(file: &std::path::Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        let mut reads = std::fs::OpenOptions::new();
        reads.read(true).share_mode(0x1 | 0x2);
        reads.open(file).expect("it reads")
    }

    /// [`a_package_folder`], in a folder as a per-Machine install has it.
    #[cfg(target_os = "windows")]
    fn a_per_machine_folder() -> (tempfile::TempDir, Vec<PathBuf>) {
        let dir = tempfile::tempdir().expect("a folder");
        let folder = dir.path().join("Program Files").join(INSTALL_FOLDER_NAME);
        std::fs::create_dir_all(&folder).expect("make it");
        for name in package_files() {
            std::fs::write(folder.join(name), b"no program").expect("write a file");
        }
        let [installs, own] = ["installs.exe", "roomlerd.exe"].map(|n| folder.join(n));
        let files = files_of_an_update(&installs, &own);
        (dir, files)
    }

    /// Whether an update of `files` goes on to its download.
    #[cfg(target_os = "windows")]
    async fn goes_on(files: Vec<PathBuf>) -> bool {
        let download = async { CheckOutcome::Skipped("downloaded".into()) };
        let outcome = unless_in_use("agent-v0.4.999", files, download).await;
        matches!(outcome, CheckOutcome::Skipped(_))
    }

    /// Per user, a file that cannot be replaced puts an update off by itself, before the
    /// download and before the installer, and is named.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn per_user_a_file_that_cannot_be_replaced_puts_an_update_off() {
        let one = |name: String| async move {
            let (dir, files) = a_package_folder();
            let used = dir.path().join(&name);
            let named = used.display().to_string();
            let reader = a_reader(&used);
            if name == "installs.exe" {
                // It installs the package, and is not replaced.
                assert!(goes_on(files).await, "{named}");
                return;
            }
            let outcome = unless_in_use("agent-v0.4.999", files.clone(), no_download()).await;
            let CheckOutcome::PutOff { why, .. } = outcome else {
                panic!("{named}: {outcome:?}");
            };
            assert!(why.contains(&named), "{why}");
            let e = tokio::task::spawn_blocking({
                let files = files.clone();
                move || install_over(&files, WhenHeld::PutOff, || panic!("an installer started"))
            });
            let e = e.await.expect("it ends");
            assert!(e.is::<NotBegun>() && no_wait::comes_from_held(&e), "{e:#}");
            assert!(format!("{e:#}").contains(&named), "{e:#}");
            drop(reader);
            assert!(goes_on(files).await, "{named} is let go of");
        };
        futures::future::join_all(package_files().into_iter().map(one)).await;
    }

    /// Per Machine such a file is the installer's to deal with, as before.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn per_machine_a_file_that_is_only_read_puts_nothing_off() {
        let (_dir, files) = a_per_machine_folder();
        assert!(files.len() > 2, "{files:?}");
        let _readers: Vec<_> = files.iter().map(|file| a_reader(file)).collect();
        assert!(goes_on(files.clone()).await);
        let mut started = false;
        let start = || started = true;
        let e = install_over(&files, WhenHeld::PutOff, start);
        assert!(started && !e.is::<NotBegun>(), "{e:#}");
    }

    /// Our own programs put no update off: the daemon, the launcher, the command line
    /// and the desktop app run from the folder, the launcher keeps the libraries open
    /// beside the daemon, and the daemon has loaded one.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn our_own_programs_put_no_update_off() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::FreeLibrary;
        use windows_sys::Win32::System::LibraryLoader::LoadLibraryExW;
        let (dir, files) = a_package_folder();
        let programs = [
            "roomlerd.exe",
            "roomlerdw.exe",
            "roomler.exe",
            "roomler-desktop.exe",
        ];
        let mut running = programs.map(|name| {
            let program = dir.path().join(name);
            std::fs::copy(no_wait::windows_tool("ping.exe"), &program).expect("copy a tool");
            let mut ping = std::process::Command::new(&program);
            ping.args(["-n", "60", "localhost"])
                .stdout(std::process::Stdio::null());
            no_wait::spawn_kept(&mut ping, Deadline::after(NOBODYS)).expect("it starts")
        });
        let until = Deadline::after(NOBODYS);
        let libraries = crate::held_files::LOADED_AT_ITS_START;
        let kept = no_wait::keep_open(dir.path(), &libraries, until).expect("they are free");
        let starts = no_wait::keep(&files[1], no_wait::Use::Start, until).expect("it is free");
        let library = dir.path().join("wintun.dll");
        std::fs::copy(no_wait::windows_tool("version.dll"), &library).expect("copy a library");
        let name: Vec<u16> = library.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: a name that ends with a zero; the library is Windows' own, under another.
        let loaded = unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), 0) };
        assert!(!loaded.is_null(), "{}", std::io::Error::last_os_error());

        let on = goes_on(files.clone()).await;
        let mut started = false;
        let e = install_over(&files, WhenHeld::PutOff, || started = true);
        // SAFETY: the module loaded above, freed once.
        unsafe { FreeLibrary(loaded) };
        drop((kept, starts));
        let ran = running.each_mut().map(|program| {
            let runs = program.try_wait().expect("asks").is_none();
            let _ = program.kill();
            let _ = program.wait();
            runs
        });
        assert!(on, "before the download");
        assert!(started && !e.is::<NotBegun>(), "{e:#}");
        assert_eq!(ran, [true; 4], "each ran all the while");
    }

    /// A program that reads one file after the other has one of them at every moment, and
    /// puts nothing off: each is free once.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn a_reader_that_goes_from_file_to_file_puts_nothing_off() {
        let (_dir, files) = a_package_folder();
        let ends = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, began) = std::sync::mpsc::channel();
        let reads = std::thread::spawn({
            let (ends, files) = (ends.clone(), files[1..].to_vec());
            move || {
                let mut reader = a_reader(&files[0]);
                tx.send(()).expect("the test waits");
                for next in files.iter().skip(1).chain(files.iter().cycle()) {
                    std::thread::sleep(Duration::from_millis(700));
                    if ends.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    reader = a_reader(next);
                }
                drop(reader);
            }
        });
        began.recv().expect("it reads");
        let on = goes_on(files).await;
        ends.store(true, std::sync::atomic::Ordering::Relaxed);
        reads.join().expect("it ends");
        assert!(on, "it is not waited for");
    }

    /// While the question is asked again and again, another program reads the same file,
    /// starts it, moves it as Windows Installer does, and deletes it, and is never refused.
    #[cfg(target_os = "windows")]
    #[test]
    fn the_question_is_in_nobodys_way() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
        let dir = tempfile::tempdir().expect("a folder");
        let [file, aside] = ["roomler.exe", "aside.tmp"].map(|name| dir.path().join(name));
        std::fs::copy(no_wait::windows_tool("ping.exe"), &file).expect("copy a tool");
        let (looks, ends) = (AtomicU32::new(0), AtomicBool::new(false));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !ends.load(Relaxed) {
                    let _ = stays_held(vec![&file], std::time::Instant::now());
                    looks.fetch_add(1, Relaxed);
                }
            });
            let all = || -> std::io::Result<()> {
                for _ in 0..20 {
                    for _ in 0..200 {
                        // To read it, and to delete it, as Windows' own calls open it.
                        for (access, shares) in [(0x8000_0000, 0x1 | 0x4), (0x1_0000, 0x7)] {
                            let mut opens = std::fs::OpenOptions::new();
                            opens.access_mode(access).share_mode(shares).open(&file)?;
                        }
                        std::fs::rename(&file, &aside)?;
                        std::fs::rename(&aside, &file)?;
                    }
                    let mut ping = std::process::Command::new(&file);
                    ping.args(["-n", "1", "localhost"]);
                    ping.stdout(std::process::Stdio::null()).status()?;
                }
                std::fs::remove_file(&file)
            };
            let went = all();
            ends.store(true, Relaxed);
            went.expect("nobody is refused");
        });
        assert!(looks.load(Relaxed) > 1000, "{looks:?}");
    }

    /// Both questions have one limit together.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn a_file_that_cannot_be_replaced_has_no_limit_of_its_own() {
        let (_dir, files) = a_package_folder();
        let limit = crate::post_install::HELD_WAIT;
        let _reader = a_reader(&files[2]);
        let holder = Holder::of(&files[1], Kind::Batch).lets_go(limit * 3 / 5);
        let looked = std::time::Instant::now();
        assert!(!goes_on(files).await);
        let looked = looked.elapsed();
        holder.join().expect("it lets go");
        assert!(looked < limit * 7 / 5, "{looked:?}");
    }

    /// Where this process may not ask whether a file can be replaced, it is not held.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn a_file_that_may_not_be_asked_for_puts_nothing_off() {
        use roomler_node_core::machine_tree::test_support as acl;
        let (dir, files) = a_package_folder();
        assert!(acl::icacls(&files[1], &["/deny", "*S-1-1-0:(DE)"]));
        assert!(acl::icacls(dir.path(), &["/deny", "*S-1-1-0:(DC)"]));
        let _reader = a_reader(&files[1]);
        let answer = crate::held_files::hold(&files[1]);
        let on = goes_on(files.clone()).await;
        for path in [dir.path(), &files[1]] {
            assert!(acl::icacls(path, &["/reset"]), "{}", path.display());
        }
        assert_eq!(answer, crate::held_files::Hold::Unknown);
        assert!(on);
    }

    /// The timer's put-off, again and again for days: each look finds the same, names the
    /// file and comes at its time, and the row gets no word that the device is up to date.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn the_timers_put_off_never_reads_as_up_to_date() {
        let _turn = REPORT_TURN.lock().await;
        *REPORTED.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let (_dir, files) = a_package_folder();
        let _reader = a_reader(&files[3]);
        let log = crate::peer::files_log_tests::Logged::start(tracing::Level::WARN);
        let (tx, rx) = tokio::sync::watch::channel(false);
        let (mut early, mut put_offs, mut defers) = (EarlyLooks::default(), PutOffs::default(), 0);
        let named = files[3].display().to_string();
        let first = unless_in_use("agent-v0.4.999", files.clone(), no_download()).await;
        let acted = act_on_outcome_with(first, &tx, |_, _| bail!("no installer in a test"));
        assert!(matches!(acted, Acted::PutOff { .. }), "{acted:?}");
        assert!(log.text().contains(&named), "{}", log.text());
        for (minutes, in_a_row) in [(5, 0), (60, 2), (6 * 60, 40)] {
            put_offs.in_a_row = in_a_row;
            let outcome = unless_in_use("agent-v0.4.999", files.clone(), no_download()).await;
            let CheckOutcome::PutOff { why, .. } = &outcome else {
                panic!("{outcome:?}");
            };
            assert!(why.contains(&named), "{why}");
            let mut next = None;
            let ends = act_and_look_again(
                outcome,
                &tx,
                &mut early,
                &mut put_offs,
                CHECK_INTERVAL,
                &mut next,
                (&mut defers, 0),
            );
            assert!(!ends.await);
            assert_eq!(put_offs.in_a_row, in_a_row + 1);
            assert_eq!(
                next,
                Some(Duration::from_secs(minutes * 60).min(CHECK_INTERVAL))
            );
            let said = REPORTED.lock().unwrap_or_else(|e| e.into_inner());
            assert!(said.is_none(), "{:?}", said.as_ref().map(|s| &s.word));
        }
        assert!(!*rx.borrow(), "nothing was installed");
    }

    /// A push whose update is put off is not dropped: it waits, says for what, and is
    /// looked at again in some minutes.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn a_push_that_is_put_off_waits() {
        let _turn = REPORT_TURN.lock().await;
        let _device = OnADevice::with("0.0.1", crate::held_files::Hold::Free);
        let dir = tempfile::tempdir().expect("a folder");
        let own = dir.path().join("roomlerd.exe");
        std::fs::write(&own, b"no program").expect("write a file");
        STARTS_WITH_HERE.with(|files| *files.borrow_mut() = vec![own.clone()]);
        let mut holder = Some(Holder::of(&own, Kind::Batch));
        let mut reader = None;
        let log = crate::peer::files_log_tests::Logged::start(tracing::Level::WARN);

        let registry = crate::rc_sessions::RcSessionRegistry::new();
        let (shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let mut pending = None;
        let push = Push::from_frame_at(
            Some("agent-v99.0.1".into()),
            Some(0),
            Some("p-163".into()),
            PUSH_CLOCK.now_ms(),
            now_unix(),
        );
        let (mut wedge, mut early) = (WedgeClock::default(), EarlyLooks::default());
        take_push(&mut pending, &mut early, push);
        let mut put_offs = PutOffs::default();
        for minutes in [5, 15, 60] {
            if minutes == 60 {
                // Many looks later, and the file cannot be replaced.
                put_offs.in_a_row = 9;
                drop(holder.take());
                reader = Some(a_reader(&own));
            }
            let looked = look_at_push(
                &mut pending,
                &crate::busy::Busy::IDLE,
                &mut wedge,
                &registry,
                &shutdown_tx,
                &mut early,
                &mut put_offs,
                CHECK_INTERVAL,
            )
            .await;
            assert_eq!(looked, PushLook::Settled);
            let look_at = pending.as_ref().expect("the push waits").look_at;
            let after = look_at.duration_since(tokio::time::Instant::now());
            assert!(after > Duration::from_secs(minutes * 60 - 30), "{after:?}");
            assert!(after <= Duration::from_secs(minutes * 60), "{after:?}");
            let said = REPORTED.lock().unwrap_or_else(|e| e.into_inner());
            let word = &said.as_ref().expect("the push is answered").word;
            assert_eq!(
                (word.push_id.as_str(), word.state.as_str()),
                ("p-163", "waiting")
            );
            assert_eq!(
                word.waits_for,
                ["another program that has one of its files open"],
                "the page's own test has this word in its sentence"
            );
            assert_eq!(word.version.as_deref(), Some("99.0.1"));
            assert_eq!(word.until_unix, None);
        }
        let named = own.display().to_string();
        assert!(log.text().contains(&named), "{}", log.text());
        assert!(!*shutdown.borrow(), "nothing was installed");
        drop(reader);
        STARTS_WITH_HERE.with(|files| files.borrow_mut().clear());
        *REPORTED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// One test at a time says what this process reports of its push ([`REPORTED`]).
    #[cfg(not(target_os = "linux"))]
    static REPORT_TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// #5132 — and the loop's own start does it: it keeps the record of the push the last
    /// process installed for, and the announcement after the health words have read the
    /// held file says the word. Windows alone has such a file; elsewhere a root helper may
    /// own the loop.
    #[cfg(target_os = "windows")]
    #[test]
    fn the_start_after_a_held_install_answers_its_push() {
        let announcers = crate::encode::caps::loop_fixture();
        let _words = crate::health_words::restore_after_test();
        PUSH_RECORD_HERE.with(|r| {
            *r.borrow_mut() = Some(PushRecord {
                push_id: "p-start".into(),
                version: "99.0.1".into(),
                at_unix: now_unix(),
            })
        });
        let word = announcers.block_on(async {
            let _turn = REPORT_TURN.lock().await;
            // A loop that is told to end: it does what a start does, and no more.
            let (shutdown_tx, shutdown) = tokio::sync::watch::channel(true);
            let (_trigger, asks) = tokio::sync::mpsc::channel(1);
            let sessions = crate::rc_sessions::RcSessionRegistry::new();
            run_periodic(shutdown, shutdown_tx, CHECK_INTERVAL, asks, sessions).await;
            let held = |version: &str| crate::health_words::Words {
                held_file: Some(roomler_ai_remote_control::models::HeldFile {
                    version: version.into(),
                    file: "held".into(),
                }),
                ..Default::default()
            };
            crate::health_words::set_for_test(held("99.0.0"));
            assert_eq!(update_wait_word(), None, "another release waits");
            crate::health_words::set_for_test(held("99.0.1"));
            let word = update_wait_word();
            *REPORTED.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *UNANSWERED.lock().unwrap_or_else(|e| e.into_inner()) = None;
            word
        });
        PUSH_RECORD_HERE.with(|r| *r.borrow_mut() = None);
        let word = word.expect("the push is answered");
        assert_eq!(word.push_id, "p-start");
        assert_eq!(word.state, "waits_for_restart");
        assert_eq!(word.version.as_deref(), Some("99.0.1"));
    }

    /// #5132 — the push whose own install met the held file (3010) is answered by the
    /// start after it, which runs the old version still: once the installed product
    /// reads as the release the push brought. A failed install, whose release is not
    /// installed, is not answered so.
    #[test]
    fn a_push_whose_install_left_the_file_waiting_is_answered_by_the_next_start() {
        let record = PushRecord {
            push_id: "p-3010".into(),
            version: "0.4.9990".into(),
            at_unix: 1_795_000_000,
        };
        let held = |version: &str| roomler_ai_remote_control::models::HeldFile {
            version: version.into(),
            file: "held".into(),
        };
        let word = waits_word(Some(&record), Some(&held("0.4.9990"))).expect("answered");
        assert_eq!(word.push_id, "p-3010");
        assert_eq!(word.state, "waits_for_restart");
        assert_eq!(word.version.as_deref(), Some("0.4.9990"));
        assert_eq!(waits_word(Some(&record), Some(&held("0.4.9991"))), None);
        assert_eq!(waits_word(Some(&record), None), None);
        assert_eq!(waits_word(None, Some(&held("0.4.9990"))), None);
        // An installer that never started leaves a record of no version.
        let none = PushRecord {
            version: String::new(),
            ..record
        };
        assert_eq!(waits_word(Some(&none), Some(&held("0.4.9990"))), None);
    }

    /// A check that ends held back installs nothing and keeps the timer's interval; as
    /// a push's answer it ends that push.
    #[test]
    fn a_held_back_check_installs_nothing_and_ends_its_push() {
        let outcome = CheckOutcome::HeldBack {
            current: "0.4.9989".into(),
            latest: "agent-v0.4.9990".into(),
            why: "0.4.9990 is held back".into(),
        };
        let mut early = EarlyLooks::default();
        early.one_more(Duration::ZERO, 0.0, CHECK_INTERVAL);
        let next = recheck_after(&outcome, &mut early, CHECK_INTERVAL);
        assert_eq!((next, early), (None, EarlyLooks::default()));
        let log = crate::peer::files_log_tests::Logged::start(tracing::Level::INFO);
        let (tx, rx) = tokio::sync::watch::channel(false);
        let acted = act_on_outcome_with(outcome, &tx, |_, _| panic!("an installer ran"));
        assert!(acted == Acted::Nothing && !*rx.borrow());
        assert!(
            log.text().contains("0.4.9990 is held back"),
            "{}",
            log.text()
        );
        assert!(ends_the_push(
            roomler_ai_remote_control::models::UpdateWaitWord::HELD_BACK
        ));
    }

    /// The records `here` are what this device holds back while `f` runs.
    async fn holding<T>(
        here: Vec<crate::held_release::Record>,
        f: impl std::future::Future<Output = T>,
    ) -> T {
        HELD_HERE.with(|h| *h.borrow_mut() = Some(here));
        let done = f.await;
        HELD_HERE.with(|h| *h.borrow_mut() = None);
        done
    }

    /// #5125 — between its look and its download a push can wait hours for live work, and
    /// the timer's own check can fail to install that release in the meantime. The
    /// records are asked again before the download, and the push ends with that word. A
    /// release somebody asked for goes on.
    #[tokio::test]
    async fn a_release_held_since_the_look_is_not_downloaded() {
        let asset = FakeEndpoint::start("/x.msi", "200 OK", "small".into()).await;
        let newer = |rule| NewerRelease {
            current: "0.4.9989".into(),
            latest: "agent-v0.4.9990".into(),
            asset: GithubAsset {
                name: "x.msi".into(),
                browser_download_url: asset.url.clone(),
                size: 5,
                digest: None,
            },
            rule,
        };
        let held = || vec![a_record(crate::held_release::Cause::InstallFailed, 2)];
        let outcome = holding(held(), download_newer(newer(HeldRule::LeaveAlone))).await;
        assert!(
            matches!(outcome, CheckOutcome::HeldBack { .. }),
            "{outcome:?}"
        );
        assert!(asset.requests().is_empty(), "{:?}", asset.requests());
        let sought = Some("0.4.9990".to_string());
        assert_eq!(push_answer(&outcome, sought.clone()), ("held_back", sought));

        for (records, rule) in [
            (held(), HeldRule::TryAgain),
            (Vec::new(), HeldRule::LeaveAlone),
        ] {
            let outcome = holding(records, download_newer(newer(rule))).await;
            assert!(
                matches!(&outcome, CheckOutcome::Skipped(why) if why.contains("implausibly small")),
                "{outcome:?}"
            );
        }
        assert_eq!(asset.requests().len(), 2);
    }

    /// The word a push ends with, from what its check or download came to.
    #[test]
    fn what_a_push_that_installs_nothing_answers() {
        let sought = Some("0.4.9990".to_string());
        let current = CheckOutcome::UpToDate {
            current: "0.4.9989".into(),
            latest: "agent-v0.4.9989".into(),
        };
        let up_to_date = ("up_to_date", Some("0.4.9989".to_string()));
        assert_eq!(push_answer(&current, None), up_to_date);
        for failed in [
            CheckOutcome::Skipped("a bad digest".into()),
            CheckOutcome::Unreachable("no route".into()),
        ] {
            assert_eq!(
                push_answer(&failed, sought.clone()),
                ("dropped", sought.clone())
            );
            assert_eq!(push_answer(&failed, None), ("dropped", None));
        }
    }

    /// #5125 — a push that names the held release installs it: the look by tag never asks
    /// the records, and goes on to that release's installer. The install that goes through
    /// then ends the record; one that fails again is a try more, and it stays held. What
    /// is not here is the installer itself.
    #[tokio::test]
    async fn a_pin_on_the_held_release_installs_it_and_ends_its_record() {
        use crate::held_release::{Store, held, watched_install_ended};
        let tag = "agent-v99.0.1";
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());
        store.rolled_back(tag, "3 crashes");
        let holds = || held(&store.records(), tag, env!("CARGO_PKG_VERSION")).is_some();
        assert!(holds());

        let asset = FakeEndpoint::start("/installer", "200 OK", "small".into()).await;
        let names = [
            "roomlerd-99.0.1-perMachine-x86_64-pc-windows-msvc.msi",
            "roomlerd-99.0.1-x86_64-pc-windows-msvc.msi",
            "roomlerd_99.0.1_amd64.deb",
            "roomlerd_99.0.1_arm64.deb",
            "roomlerd-99.0.1-aarch64-apple-darwin.pkg",
            "roomlerd-99.0.1-x86_64-apple-darwin.pkg",
        ];
        let assets: Vec<_> = names
            .iter()
            .map(|name| serde_json::json!({ "name": name, "browser_download_url": asset.url }))
            .collect();
        let releases = serde_json::json!([{
            "tag_name": tag, "draft": false, "prerelease": false, "assets": assets,
        }]);
        let feed = FakeEndpoint::start(FEED_PATH, "200 OK", releases.to_string()).await;
        let sources = pinned_sources(&feed.url, &feed.url, tag);
        let outcome = holding(store.records(), pin_version_from(&sources, tag)).await;
        assert!(
            matches!(&outcome, CheckOutcome::Skipped(why) if why.contains("implausibly small")),
            "it went for the installer: {outcome:?}"
        );
        assert_eq!(asset.requests().len(), 1);

        // From here as the watcher tells it, for a real download.
        for (exit, still_held) in [(1603, true), (0, false)] {
            let ready = CheckOutcome::UpdateReady {
                current: env!("CARGO_PKG_VERSION").into(),
                latest: tag.into(),
                installer_path: "installer".into(),
            };
            let (tx, _rx) = tokio::sync::watch::channel(false);
            let acted = act_on_outcome_with(ready, &tx, |_, version| {
                let version = version.expect("the watcher is told which release it is");
                let counts = crate::held_release::msi_try_counts(Some(exit), false);
                watched_install_ended(&store, version, 100, counts, exit == 0, "exit");
                Ok(())
            });
            assert_eq!(acted, Acted::Installs);
            assert_eq!(holds(), still_held, "{exit}");
        }
        assert!(store.records().is_empty());
    }

    /// #5125 — what `self-update` prints. An account that cannot read what the machine's
    /// updater leaves alone is told so, and never plainly that an update is there to be
    /// installed: the service may have left it alone. The desktop app shows its Install
    /// button by the words "Update available", which stay.
    #[test]
    fn self_update_says_what_it_cannot_know() {
        let ready = CheckOutcome::UpdateReady {
            current: "0.4.9989".into(),
            latest: "agent-v0.4.9990".into(),
            installer_path: "x.msi".into(),
        };
        let current = CheckOutcome::UpToDate {
            current: "0.4.9990".into(),
            latest: "agent-v0.4.9990".into(),
        };
        let held = CheckOutcome::HeldBack {
            current: "0.4.9989".into(),
            latest: "agent-v0.4.9990".into(),
            why: a_record(crate::held_release::Cause::InstallFailed, 2).sentence(),
        };
        let only = check_says(&ready, true, false);
        assert_eq!(
            only,
            "Update available: 0.4.9989 -> agent-v0.4.9990\n(skipping install — --check-only)"
        );
        assert_eq!(
            check_says(&ready, false, false),
            "Update available: 0.4.9989 -> agent-v0.4.9990. Installer at x.msi. Spawning + exiting."
        );
        assert_eq!(
            check_says(&current, true, false),
            "Up to date (current: 0.4.9990, latest: agent-v0.4.9990)"
        );
        for (outcome, check_only) in [(&ready, true), (&ready, false), (&current, true)] {
            let said = check_says(outcome, check_only, true);
            assert!(
                said.contains("This account cannot read which releases"),
                "{said}"
            );
        }
        for check_only in [true, false] {
            let said = check_says(&ready, check_only, true);
            let first = said.lines().next().unwrap_or_default();
            assert!(
                first.starts_with("Update available: 0.4.9989 -> agent-v0.4.9990, unless"),
                "{said}"
            );
        }
        for closed in [true, false] {
            let said = check_says(&held, true, closed);
            assert!(
                said.starts_with("Staying on 0.4.9989: 0.4.9990 is held back")
                    && said.contains("roomlerd self-update --retry-held"),
                "{said}"
            );
            assert!(!said.contains("Up to date") && !said.contains("Update available"));
            // #5132 — nor is the installed release that waits for its file.
            let waits = CheckOutcome::WaitsForRestart {
                current: "0.4.9989".into(),
                installed: "0.4.9990".into(),
                why: "0.4.9990 is installed, but its file is held".into(),
            };
            assert_eq!(
                check_says(&waits, true, closed),
                "Staying on 0.4.9989: 0.4.9990 is installed, but its file is held."
            );
        }
    }

    /// #5125 — the root helper tries a held release again once somebody asked for it after
    /// all that is known of it: its last try, or the rollback, which has none. A record
    /// written while the clock was ahead says nothing about when it was.
    #[test]
    fn the_helper_tries_a_held_release_again_when_asked_after_it_was_held() {
        use crate::held_release::Cause;
        let now = 1_795_100_000;
        let mut failed = a_record(Cause::InstallFailed, 2);
        failed.last_try_unix += 1000;
        let mut rolled_back = a_record(Cause::RolledBack, 0);
        rolled_back.last_try_unix = 0;
        rolled_back.since_unix += 1000;
        for record in [failed, rolled_back] {
            let at = 1_795_001_000;
            let rule = |asked, now| helper_rule(asked, std::slice::from_ref(&record), now);
            assert_eq!(rule(None, now), HeldRule::LeaveAlone);
            assert_eq!(rule(Some(at - 1), now), HeldRule::LeaveAlone, "{record:?}");
            assert_eq!(rule(Some(at), now), HeldRule::LeaveAlone);
            assert_eq!(rule(Some(at + 1), now), HeldRule::TryAgain);
            // The clock was a day ahead then, and is right now.
            let day = 86_400;
            assert_eq!(rule(Some(at - day), at - day + 5), HeldRule::TryAgain);
        }
        // Of several releases the last word counts, whichever it is about.
        let mut newer = a_record(Cause::InstallFailed, 1);
        newer.version = "0.4.9991".into();
        newer.last_try_unix = 1_795_050_000;
        let both = [newer, a_record(Cause::InstallFailed, 2)];
        assert_eq!(
            helper_rule(Some(1_795_040_000), &both, now),
            HeldRule::LeaveAlone
        );
        assert_eq!(
            helper_rule(Some(1_795_060_000), &both, now),
            HeldRule::TryAgain
        );
        assert_eq!(
            helper_rule(Some(1), &[], now),
            HeldRule::TryAgain,
            "none known"
        );
        // An ask from a time to come would be later than every try that follows it.
        for (asked, rule) in [(now, HeldRule::TryAgain), (now + 1, HeldRule::LeaveAlone)] {
            let held = [a_record(Cause::InstallFailed, 2)];
            assert_eq!(helper_rule(Some(asked), &held, now), rule, "{asked}");
        }
    }

    /// #5125 — an ask whose run did not get to the feed is gone, and the helper's log says so.
    #[test]
    fn a_run_that_could_not_look_says_that_the_ask_is_used_up() {
        let log = crate::peer::files_log_tests::Logged::start(tracing::Level::WARN);
        say_an_unanswered_ask(HeldRule::LeaveAlone);
        assert_eq!(log.text(), "", "nobody asked");
        say_an_unanswered_ask(HeldRule::TryAgain);
        let said = log.text();
        assert!(
            said.contains("used up by this run") && said.contains("--retry-held"),
            "{said}"
        );
    }

    /// #5125 — the ask is for one run: whatever lies at its path goes, so it never answers
    /// for a later release, and what another account left there never keeps an ask out.
    #[cfg(unix)]
    #[test]
    fn the_helpers_run_takes_whatever_lies_at_the_asks_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ask = try_again_path(&tmp.path().join("roomler-update-check"));
        let store = crate::held_release::Store::at(&tmp.path().join("root"));
        let canary = tmp.path().join("canary");
        std::fs::write(&canary, b"keep").expect("canary");
        let opens = || helper_opens(&store, &ask, "0.4.9989");
        assert_eq!(opens(), HeldRule::LeaveAlone, "nothing there");

        std::fs::create_dir(&ask).expect("a planted folder");
        std::fs::write(ask.join("x"), b"planted").expect("in it");
        std::os::unix::fs::symlink(&canary, ask.join("link")).expect("a link in it");
        assert!(queue_update_check_at(&ask).is_err(), "it keeps an ask out");
        assert_eq!(opens(), HeldRule::LeaveAlone);
        assert!(std::fs::symlink_metadata(&ask).is_err(), "gone");
        std::os::unix::fs::symlink(&canary, &ask).expect("a planted link");
        assert_eq!(opens(), HeldRule::LeaveAlone);
        assert!(std::fs::symlink_metadata(&ask).is_err(), "gone");
        assert_eq!(std::fs::read(&canary).expect("canary"), b"keep");

        queue_update_check_at(&ask).expect("the ask gets in again");
        assert_eq!(opens(), HeldRule::TryAgain);
        assert!(!ask.exists(), "answered, whatever the run then finds");
        assert_eq!(opens(), HeldRule::LeaveAlone, "once");
    }

    /// #5125 — a Mac's helper takes the ask away at the end of a cycle. One that was made
    /// while the cycle ran is not used up by it; one from a time to come is no ask.
    #[cfg(unix)]
    #[test]
    fn an_ask_made_during_a_cycle_is_left_for_the_next_run() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ask = try_again_path(&tmp.path().join("roomler-update-check"));
        for (began, now, stays) in [
            (10, 0, false),
            (0, 0, false),
            (-10, 0, true),
            (-10, -5, false),
        ] {
            queue_update_check_at(&ask).expect("ask");
            let made = ask_made(&ask).expect("its time");
            let at = |from: i64| made.saturating_add_signed(from);
            take_ask_known_to(at(began), &ask, at(now));
            assert_eq!(ask.exists(), stays, "{began} {now}");
        }
        std::fs::create_dir(&ask).expect("a planted folder");
        take_ask_known_to(0, &ask, u64::MAX);
        assert!(!ask.exists(), "what is no ask goes");
    }

    /// #3346 — on a per-user Linux install the person's daemon goes back by itself, an
    /// admin names the release again, and only then does the helper run. It learns in this
    /// run that an older release was put back, and the ask is no older for that.
    #[cfg(unix)]
    #[test]
    fn an_ask_that_followed_a_rollback_is_followed_at_the_helpers_next_run() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ask = try_again_path(&tmp.path().join("roomler-update-check"));
        let store = crate::held_release::Store::at(&tmp.path().join("root"));
        let holds =
            || crate::held_release::held(&store.records(), "0.4.9990", "0.4.9989").is_some();
        store.helper_installed("agent-v0.4.9990");
        queue_update_check_at(&ask).expect("ask");
        assert_eq!(helper_opens(&store, &ask, "0.4.9989"), HeldRule::TryAgain);
        assert!(
            holds(),
            "noted all the same, for a try that does not get in"
        );
        assert_eq!(helper_opens(&store, &ask, "0.4.9989"), HeldRule::LeaveAlone);
        // An ask that is older than that note is none.
        queue_update_check_at(&ask).expect("ask");
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        let file = std::fs::File::options()
            .write(true)
            .open(&ask)
            .expect("open");
        file.set_modified(old).expect("its time");
        assert_eq!(helper_opens(&store, &ask, "0.4.9989"), HeldRule::LeaveAlone);
    }

    /// #5125 — a push that names the newest release this device holds back is the one pin
    /// that reaches the root helper, as a file beside the wake that names nothing. The
    /// helper would answer an ask with that newest one, so a pin on an older one that is held
    /// back too asks for nothing.
    #[tokio::test]
    async fn a_pin_on_the_held_release_asks_the_helper_to_try_it_again() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wake = tmp.path().join("roomler-update-check");
        let ask = try_again_path(&wake);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let (trigger_tx, trigger_rx) = tokio::sync::mpsc::channel(4);
        let mut newest = a_record(crate::held_release::Cause::RolledBack, 0);
        newest.version = "0.4.9991".into();
        let older = a_record(crate::held_release::Cause::InstallFailed, 2);
        let here = vec![newest, older];
        let log = crate::peer::files_log_tests::Logged::start(tracing::Level::WARN);
        let book = AskBook::default();
        let forwarding = forward_triggers_to(&wake, &book, shutdown_rx, trigger_rx);
        let pushing = async {
            for (pin, asked) in [
                (None, false),
                (Some("agent-v0.4.9989"), false),
                (Some("agent-v0.4.9990"), false),
                (Some("agent-v0.4.9992"), false),
                (Some("agent-v0.4.9991"), true),
            ] {
                let push = UpdateAsk::Operator(a_push(pin));
                trigger_tx.send(push).await.expect("push");
                for _ in 0..200 {
                    if wake.exists() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                std::fs::remove_file(&wake).expect("every push wakes the helper");
                assert_eq!(ask.exists(), asked, "{pin:?}");
            }
            shutdown_tx.send(true).expect("shutdown");
        };
        holding(here, async { tokio::join!(forwarding, pushing) }).await;
        let said = log.text();
        let about = |tag: &str| -> String {
            let of = |line: &&str| line.contains(tag);
            said.lines().filter(of).collect::<Vec<_>>().join("\n")
        };
        for ignored in ["agent-v0.4.9989", "agent-v0.4.9990", "agent-v0.4.9992"] {
            let said = about(ignored);
            assert!(
                said.contains("pin ignored") && said.contains("unless this device holds it back"),
                "{ignored}: {said}"
            );
        }
        let followed = about("agent-v0.4.9991");
        assert!(!followed.contains("pin ignored"), "{followed}");
    }

    /// A push, on a host whose helper owns updates, writes the wake file and
    /// nothing else — a pinned push too (the pin never crosses the boundary;
    /// the helper installs the latest). #4245 cell 8: the recheck after a long
    /// control-socket outage writes it as a push does, and its line names the
    /// recheck, never `rc:agent.update`. The loop ends on shutdown.
    #[tokio::test]
    async fn a_forwarded_push_or_recheck_writes_the_wake_file_and_nothing_else() {
        let log = crate::peer::files_log_tests::Logged::start(tracing::Level::INFO);
        let tmp = tempfile::tempdir().expect("tempdir");
        let wake = tmp.path().join("roomler-update-check");
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let (trigger_tx, trigger_rx) = tokio::sync::mpsc::channel(4);
        let w = wake.clone();
        let book = std::sync::Arc::new(AskBook::default());
        let b = book.clone();
        let task =
            tokio::spawn(async move { forward_triggers_to(&w, &b, shutdown_rx, trigger_rx).await });

        async fn appears(p: &std::path::Path) -> bool {
            for _ in 0..200 {
                if p.exists() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            false
        }

        assert_eq!(book.newest(), None);
        trigger_tx
            .send(UpdateAsk::Operator(a_push(None)))
            .await
            .expect("push");
        assert!(appears(&wake).await, "a push writes the wake file");
        // FR-151 D3 — recorded before the wake file was written, so the
        // helper it wakes reads the push.
        assert_eq!(
            book.newest().map(|ask| ask.by),
            Some(AskedBy::Operator { pin: None }),
            "a push is recorded before its wake"
        );

        std::fs::remove_file(&wake).expect("the helper consumes it");
        trigger_tx
            .send(UpdateAsk::Operator(a_push(Some("agent-v0.4.1"))))
            .await
            .expect("pinned push");
        assert!(
            appears(&wake).await,
            "a pinned push still only wakes the helper"
        );
        let pinned = book.newest().expect("the pinned push is recorded");
        assert_eq!(
            pinned.by,
            AskedBy::Operator {
                pin: Some("agent-v0.4.1".to_string())
            },
            "with its pin, which the helper ignores"
        );

        std::fs::remove_file(&wake).expect("the helper consumes it");
        trigger_tx
            .send(UpdateAsk::OutageRecheck)
            .await
            .expect("recheck");
        assert!(
            appears(&wake).await,
            "a recheck writes the wake file as a push does"
        );
        assert_eq!(
            book.newest(),
            Some(pinned),
            "a recheck records no ask: on a Mac it is a plain wake"
        );

        shutdown_tx.send(true).expect("shutdown");
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the forwarder ends on shutdown")
            .expect("no panic");

        let text = log.text();
        let queued: Vec<&str> = text
            .lines()
            .filter(|l| l.contains("queued for the root update helper"))
            .collect();
        assert_eq!(queued.len(), 3, "one line a wake:\n{text}");
        for push in &queued[..2] {
            assert!(push.contains("rc:agent.update queued"), "{push}");
        }
        assert!(
            queued[2].contains("the update recheck after a long control-socket outage queued"),
            "{text}"
        );
        assert!(
            !queued[2].contains("rc:agent.update"),
            "a recheck is never called rc:agent.update: {text}"
        );
    }

    /// FR-96 P3 — the words `install.sh` matches are the words this binary
    /// prints. A rename on either side would silently leave every per-user
    /// install with its helper off, or its daemon never restarted onto a new
    /// binary.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_capabilities_are_the_words_install_sh_matches() {
        let script = include_str!("../../../scripts/install.sh");
        assert!(script.contains("update-helper --capabilities"));
        for word in ["step-aside", "restart-on-replace"] {
            assert!(UPDATE_HELPER_CAPABILITIES.contains(&word), "{word}");
            assert!(
                script.contains(&format!("grep -qx '{word}'")),
                "install.sh must match `{word}` as a whole line (grep -qx)"
            );
        }
        // `helper_on` is the daemon's own test, link for link: a script that
        // read the helper as off where the daemon reads it as on would skip
        // the restart that hands the daemon's updates over.
        for link in UPDATE_HELPER_ENABLE_LINKS {
            assert!(
                script.contains(link),
                "install.sh's helper_on must test {link}"
            );
        }
    }

    /// FR-96 P3 — only the exact form `install.sh` runs is answered before
    /// clap: any other command line, near misses included, goes to the parser.
    #[test]
    fn only_the_exact_capabilities_query_is_answered_before_parsing() {
        assert!(is_capabilities_query([
            "roomlerd",
            "update-helper",
            "--capabilities"
        ]));
        assert!(is_capabilities_query([
            "/proc/4242/exe",
            "update-helper",
            "--capabilities"
        ]));
        for argv in [
            &["roomlerd"][..],
            &["roomlerd", "update-helper"],
            &["roomlerd", "--capabilities"],
            &["roomlerd", "--capabilities", "update-helper"],
            &["roomlerd", "update-helper", "--capabilities", "extra"],
            &["roomlerd", "update-helper", "--capabilitie"],
            &["roomlerd", "run"],
        ] {
            assert!(!is_capabilities_query(argv), "{argv:?}");
        }
    }

    // ── Linux .deb install candidates ───────────────────────────────
    // The regression these lock: a non-root daemon must not be able to
    // conclude "installed" from pkexec merely being spawnable, and a
    // root daemon must never route through an escalator that can block
    // on a polkit agent that does not exist on a headless host.

    const DEB: &str = "/tmp/roomler-agent-update/roomler-agent.deb";

    #[test]
    fn linux_install_root_never_escalates() {
        let c = linux_install_candidates(0, DEB);
        assert!(
            c.iter().all(|(bin, _)| *bin != "pkexec" && *bin != "sudo"),
            "root must install directly — an escalator can hang on a \
             missing polkit agent: {c:?}"
        );
        assert_eq!(c[0].0, "apt-get", "apt-get first — it resolves depends");
        assert_eq!(c[1].0, "dpkg", "dpkg is the offline fallback");
    }

    #[test]
    fn linux_install_non_root_escalates_pkexec_then_sudo() {
        let c = linux_install_candidates(1000, DEB);
        let bins: Vec<&str> = c.iter().map(|(b, _)| *b).collect();
        assert_eq!(bins, vec!["pkexec", "sudo"]);
        assert_eq!(
            c[1].1.first().map(String::as_str),
            Some("-n"),
            "sudo must be non-interactive — a service has no tty to prompt on"
        );
    }

    #[test]
    fn linux_install_candidates_always_end_with_the_package_path() {
        for euid in [0, 1000] {
            for (bin, args) in linux_install_candidates(euid, DEB) {
                assert_eq!(
                    args.last().map(String::as_str),
                    Some(DEB),
                    "{bin} must receive the .deb path as its last argument"
                );
            }
        }
    }

    /// #3932 — every candidate hands dpkg `tunnel_core::dpkg::OPTIONS` where
    /// dpkg reads them: `dpkg` before its action (it stops reading options at
    /// the first argument that is not one), `apt-get` as
    /// `-o Dpkg::Options::=<option>`. These are the argv the real-dpkg cell
    /// ran: an edited configuration file stays, exit 0, the package
    /// configured, nothing read from stdin.
    #[test]
    fn linux_install_candidates_keep_an_edited_configuration_file() {
        let s = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let to_dpkg = "Dpkg::Options::=--force-confold";
        assert_eq!(
            linux_install_candidates(0, DEB),
            vec![
                ("apt-get", s(&["install", "-y", "-o", to_dpkg, DEB])),
                ("dpkg", s(&["--force-confold", "--install", DEB])),
            ]
        );
        let apt = s(&["apt-get", "install", "-y", "-o", to_dpkg, DEB]);
        let sudo = [s(&["-n"]), apt.clone()].concat();
        assert_eq!(
            linux_install_candidates(1000, DEB),
            vec![("pkexec", apt), ("sudo", sudo)]
        );
        // The vectors above are the whole set: a new option is a new cell run.
        assert_eq!(tunnel_core::dpkg::OPTIONS, ["--force-confold"]);
    }

    fn mk_release(tag: &str, draft: bool, prerelease: bool) -> GithubRelease {
        GithubRelease {
            tag_name: tag.to_string(),
            assets: vec![],
            draft,
            prerelease,
        }
    }

    #[test]
    fn pick_latest_release_picks_highest_agent_tag() {
        // GitHub returns newest-first but we shouldn't rely on that.
        // Mix them up on purpose.
        let releases = vec![
            mk_release("agent-v0.1.30", false, true),
            mk_release("agent-v0.1.36", false, true),
            mk_release("agent-v0.1.35", false, true),
            mk_release("agent-v0.2.0", false, true),
        ];
        let picked = pick_latest_release(releases).expect("should pick one");
        assert_eq!(picked.tag_name, "agent-v0.2.0");
    }

    #[test]
    fn pick_latest_release_skips_drafts() {
        let releases = vec![
            mk_release("agent-v0.2.0", true, false),
            mk_release("agent-v0.1.36", false, true),
        ];
        let picked = pick_latest_release(releases).expect("should pick non-draft");
        assert_eq!(picked.tag_name, "agent-v0.1.36");
    }

    #[test]
    fn pick_latest_release_tolerates_prereleases() {
        // Our 0.x policy marked every release as prerelease. The
        // picker must NOT filter them out — otherwise auto-update
        // is stuck at "no release found" for every existing agent.
        let releases = vec![mk_release("agent-v0.1.37", false, true)];
        assert_eq!(
            pick_latest_release(releases).map(|r| r.tag_name),
            Some("agent-v0.1.37".to_string())
        );
    }

    #[test]
    fn pick_latest_release_ignores_non_agent_tags() {
        // Stray tags from other subsystems on the same repo must be
        // ignored — we only consume agent-v* releases.
        let releases = vec![
            mk_release("v1.2.3", false, false),
            mk_release("backend-v9.9.9", false, false),
            mk_release("agent-v0.1.36", false, true),
        ];
        let picked = pick_latest_release(releases).expect("should pick agent tag");
        assert_eq!(picked.tag_name, "agent-v0.1.36");
    }

    #[test]
    fn pick_latest_release_returns_none_when_nothing_matches() {
        assert!(pick_latest_release(vec![]).is_none());
        assert!(pick_latest_release(vec![mk_release("random-1.0.0", false, false)]).is_none());
        assert!(pick_latest_release(vec![mk_release("agent-v0.1.0", true, false)]).is_none());
    }

    /// A release carrying BOTH Linux architectures must never hand an
    /// agent the other one. Before the arch qualifier, `ends_with(".deb")`
    /// matched whichever .deb GitHub listed first, so publishing an arm64
    /// package would have made every x86_64 agent dpkg a foreign binary.
    #[cfg(target_os = "linux")]
    #[test]
    fn pick_asset_never_crosses_linux_architectures() {
        let mk = |name: &str| GithubAsset {
            name: name.into(),
            browser_download_url: "https://example.invalid/x.deb".into(),
            size: 1,
            digest: None,
        };
        // arm64 deliberately FIRST, so a naive picker would take it. Both
        // FORMATS are present so the fixture is installable whether or not
        // this host has dpkg — `pick_asset_for_unix` probes for it, and a
        // .deb-only fixture would make the test's outcome depend on the
        // runner's distro instead of on the arch logic under test.
        let assets = vec![
            mk("roomler-agent-0.3.0-rc.366-aarch64-unknown-linux-gnu.deb"),
            mk("roomler-agent-0.3.0-rc.366-aarch64-unknown-linux-gnu.tar.gz"),
            mk("roomler-agent-0.3.0-rc.366-x86_64-unknown-linux-gnu.deb"),
            mk("roomler-agent-0.3.0-rc.366-x86_64-unknown-linux-gnu.tar.gz"),
        ];
        let name = &pick_asset_for_unix(&assets)
            .expect("a Linux asset must match")
            .name;
        #[cfg(target_arch = "x86_64")]
        assert!(name.contains("x86_64"), "x86_64 agent took {name}");
        #[cfg(target_arch = "aarch64")]
        assert!(name.contains("aarch64"), "aarch64 agent took {name}");
        let _ = name;
    }

    /// An x86_64-only release must be SKIPPED on arm64 rather than
    /// installed — the field case that made `Update all` a silent no-op
    /// on the aarch64 host (2026-08-15).
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    #[test]
    fn pick_asset_skips_x86_only_release_on_arm64() {
        let assets = vec![GithubAsset {
            name: "roomler-agent-0.3.0-rc.366-x86_64-unknown-linux-gnu.deb".into(),
            browser_download_url: "https://example.invalid/x.deb".into(),
            size: 1,
            digest: None,
        }];
        assert!(pick_asset_for_unix(&assets).is_none());
    }

    /// The format preference matrix. `.deb` where dpkg/apt exist so the
    /// distro's package manager stays the source of truth; the tarball
    /// everywhere else, because a .deb there downloads and then fails to
    /// install — exactly how `Update all` looked like a silent no-op on the
    /// Fedora field host.
    #[test]
    fn pick_linux_asset_prefers_the_installable_format() {
        let mk = |name: &str| GithubAsset {
            name: name.into(),
            browser_download_url: "https://example.invalid/x".into(),
            size: 1,
            digest: None,
        };
        let both = vec![
            mk("roomler-agent-0.3.0-x86_64-unknown-linux-gnu.deb"),
            mk("roomler-agent-0.3.0-x86_64-unknown-linux-gnu.tar.gz"),
        ];
        let x86 = &["x86_64", "amd64"][..];

        let debian = pick_linux_asset(&both, x86, true).expect("deb host picks something");
        assert!(
            debian.name.ends_with(".deb"),
            "debian host took {}",
            debian.name
        );

        let other = pick_linux_asset(&both, x86, false).expect("non-deb host picks something");
        assert!(
            other.name.ends_with(".tar.gz"),
            "fedora-like host took {}",
            other.name
        );

        // A Debian host whose .deb is missing still updates via the tarball
        // rather than treating an absent artifact as a dead end.
        let tar_only = vec![mk("roomler-agent-0.3.0-x86_64-unknown-linux-gnu.tar.gz")];
        assert!(
            pick_linux_asset(&tar_only, x86, true)
                .expect("falls back")
                .name
                .ends_with(".tar.gz")
        );

        // …but a host with no dpkg and only a .deb published must SKIP, not
        // download something it cannot install.
        let deb_only = vec![mk("roomler-agent-0.3.0-x86_64-unknown-linux-gnu.deb")];
        assert!(pick_linux_asset(&deb_only, x86, false).is_none());
    }

    /// FR-27 — a release now carries TWO arch-matching Linux `.deb`s: the
    /// daemon's and the desktop companion's. Installing the companion as a
    /// daemon update would succeed at the dpkg level and freeze the daemon on
    /// its old version forever, which is worse than a failed update because
    /// nothing reports it.
    #[test]
    fn pick_linux_asset_never_takes_the_desktop_companion() {
        let mk = |name: &str| GithubAsset {
            name: name.into(),
            browser_download_url: "https://example.invalid/x".into(),
            size: 1,
            digest: None,
        };
        let x86 = &["x86_64", "amd64"][..];

        // The companion listed FIRST — asset order is GitHub's, not ours, so
        // "the daemon's happens to come first" is not a property we may rely on.
        // RETIRED-NAME-ANCHOR(8): these are real PUBLISHED asset names, frozen by
        // release-agent.yml as an immutable surface. Renaming them here would make the
        // test pass against names no release actually carries. docs/fr/FR-21
        let release = vec![
            mk("roomler-desktop-0.4.15-x86_64-unknown-linux-gnu.deb"),
            mk("roomler-agent-0.4.15-x86_64-unknown-linux-gnu.deb"),
            mk("roomler-agent-0.4.15-x86_64-unknown-linux-gnu.tar.gz"),
        ];
        let picked = pick_linux_asset(&release, x86, true).expect("must still find the daemon deb");
        assert_eq!(
            picked.name,
            "roomler-agent-0.4.15-x86_64-unknown-linux-gnu.deb"
        );

        // With ONLY the companion published, there is nothing installable —
        // skipping is right; taking it is the freeze.
        let companion_only = vec![mk("roomler-desktop-0.4.15-x86_64-unknown-linux-gnu.deb")];
        assert!(pick_linux_asset(&companion_only, x86, true).is_none());

        // cargo-deb's own spelling, as old releases carry it, still counts.
        // RETIRED-NAME-ANCHOR(4): same published-asset surface as above. docs/fr/FR-21
        assert!(is_daemon_asset("roomlerd_0.4.15-1_amd64.deb"));
        assert!(is_daemon_asset(
            "roomler-agent-0.4.15-x86_64-unknown-linux-gnu.tar.gz"
        ));
        assert!(!is_daemon_asset(
            "roomler-desktop-0.4.15-x86_64-unknown-linux-gnu.deb"
        ));
    }

    /// FR-46 (#1051): the daemon's published asset is named `roomlerd-…` from
    /// this release on. The rename was argued from reading every picker; this
    /// asserts it instead, on the one path where the prefix is load-bearing.
    ///
    /// The other three paths cannot regress from a rename because they never
    /// look at the prefix (Windows keys on `.msi` + `-permachine-`, macOS on
    /// `.pkg`, `scripts/install.sh` on an arch+format suffix), and a pre-0.4.16
    /// agent takes the first arch-matching `.deb`, which the server orders
    /// daemon-first via a `roomler-desktop-` DENYLIST — so it is unaffected by
    /// what the daemon is called.
    ///
    /// ⚠️ The legacy arm must stay: already-published releases carry the old
    /// name and an older host may still be updating from one.
    #[test]
    fn pick_linux_asset_takes_the_renamed_daemon_deb() {
        let mk = |name: &str| GithubAsset {
            name: name.into(),
            browser_download_url: "https://example.invalid/x".into(),
            size: 1,
            digest: None,
        };
        let x86 = &["x86_64", "amd64"][..];

        // Companion FIRST again — asset order is GitHub's, not ours.
        let release = vec![
            mk("roomler-desktop-0.4.38-x86_64-unknown-linux-gnu.deb"),
            mk("roomlerd-0.4.38-x86_64-unknown-linux-gnu.deb"),
            mk("roomlerd-0.4.38-x86_64-unknown-linux-gnu.tar.gz"),
        ];
        let picked =
            pick_linux_asset(&release, x86, true).expect("must find the renamed daemon deb");
        assert_eq!(picked.name, "roomlerd-0.4.38-x86_64-unknown-linux-gnu.deb");

        assert!(is_daemon_asset(
            "roomlerd-0.4.38-x86_64-unknown-linux-gnu.deb"
        ));
        assert!(is_daemon_asset(
            "roomlerd-0.4.38-x86_64-unknown-linux-gnu.tar.gz"
        ));

        // RETIRED-NAME-ANCHOR(3): the legacy arm is a LIVE fallback for releases
        // already published under the old name — not decoration. docs/fr/FR-46
        assert!(is_daemon_asset(
            "roomler-agent-0.4.15-x86_64-unknown-linux-gnu.deb"
        ));
    }

    /// Format preference must never override architecture: a tarball for the
    /// wrong arch is as unusable as a .deb for the wrong arch.
    #[test]
    fn pick_linux_asset_never_crosses_arch_for_either_format() {
        let mk = |name: &str| GithubAsset {
            name: name.into(),
            browser_download_url: "https://example.invalid/x".into(),
            size: 1,
            digest: None,
        };
        // Wrong arch listed FIRST for both formats.
        let assets = vec![
            mk("roomler-agent-0.3.0-aarch64-unknown-linux-gnu.tar.gz"),
            mk("roomler-agent-0.3.0-aarch64-unknown-linux-gnu.deb"),
            mk("roomler-agent-0.3.0-x86_64-unknown-linux-gnu.tar.gz"),
            mk("roomler-agent-0.3.0-x86_64-unknown-linux-gnu.deb"),
        ];
        let x86 = &["x86_64", "amd64"][..];
        for tooling in [true, false] {
            let got = pick_linux_asset(&assets, x86, tooling).expect("a pick");
            assert!(got.name.contains("x86_64"), "x86_64 host took {}", got.name);
        }
        let arm = &["aarch64", "arm64"][..];
        for tooling in [true, false] {
            let got = pick_linux_asset(&assets, arm, tooling).expect("a pick");
            assert!(got.name.contains("aarch64"), "arm64 host took {}", got.name);
        }
    }

    #[test]
    fn pick_asset_returns_none_when_no_platform_match() {
        let assets = vec![GithubAsset {
            name: "roomler-agent-0.1.36.tar.gz".into(),
            browser_download_url: "https://example.invalid/foo.tgz".into(),
            size: 10,
            digest: None,
        }];
        assert!(pick_asset_for_platform(&assets).is_none());
    }

    fn mk_msi(name: &str) -> GithubAsset {
        GithubAsset {
            name: name.into(),
            browser_download_url: format!("https://example.invalid/{name}"),
            size: 2_000_000,
            digest: None,
        }
    }

    /// Field repro: the GitHub release listing returns assets in
    /// alphabetical order, which puts `…-perMachine-…msi` ahead of
    /// the plain `…-x86_64-…msi`. A perUser agent calling the OLD
    /// (pre-0.2.6) picker happily returned the perMachine MSI as the
    /// "first .msi" and the cross-flavour launch condition silently
    /// rejected the install. Lock the new behaviour: perUser flavour
    /// picks the perUser MSI even when perMachine is alphabetically
    /// first.
    #[test]
    fn pick_asset_per_user_skips_per_machine_msi() {
        let assets = vec![
            mk_msi("roomler-agent-0.2.5-perMachine-x86_64-pc-windows-msvc-unsigned.msi"),
            mk_msi("roomler-agent-0.2.5-x86_64-pc-windows-msvc-unsigned.msi"),
        ];
        let pick = pick_asset_for_windows(&assets, WindowsInstallFlavour::PerUser)
            .expect("perUser must find its MSI");
        assert!(
            !pick.name.to_lowercase().contains("-permachine-"),
            "perUser picked {}",
            pick.name
        );
    }

    #[test]
    fn pick_asset_per_machine_picks_per_machine_msi() {
        let assets = vec![
            mk_msi("roomler-agent-0.2.5-x86_64-pc-windows-msvc-unsigned.msi"),
            mk_msi("roomler-agent-0.2.5-perMachine-x86_64-pc-windows-msvc-unsigned.msi"),
        ];
        let pick = pick_asset_for_windows(&assets, WindowsInstallFlavour::PerMachine)
            .expect("perMachine must find its MSI");
        assert!(
            pick.name.to_lowercase().contains("-permachine-"),
            "perMachine picked {}",
            pick.name
        );
    }

    /// Defensive fallback: if the release ships only one MSI flavour
    /// (e.g. an old 0.2.0 tag that predates the perMachine MSI), the
    /// agent should still self-update against the available MSI rather
    /// than skip the release entirely. The cross-flavour install will
    /// silently no-op against the launch condition; that's strictly
    /// better than agents stuck on an old version forever.
    #[test]
    fn pick_asset_per_machine_falls_back_when_only_per_user_present() {
        let assets = vec![mk_msi(
            "roomler-agent-0.2.0-x86_64-pc-windows-msvc-unsigned.msi",
        )];
        let pick = pick_asset_for_windows(&assets, WindowsInstallFlavour::PerMachine)
            .expect("fallback must produce something");
        assert!(pick.name.to_lowercase().ends_with(".msi"));
    }

    #[test]
    fn pick_asset_per_user_falls_back_when_only_per_machine_present() {
        let assets = vec![mk_msi(
            "roomler-agent-0.2.5-perMachine-x86_64-pc-windows-msvc-unsigned.msi",
        )];
        let pick = pick_asset_for_windows(&assets, WindowsInstallFlavour::PerUser)
            .expect("fallback must produce something");
        assert!(pick.name.to_lowercase().ends_with(".msi"));
    }

    #[test]
    fn pick_asset_per_user_returns_none_when_no_msi_at_all() {
        let assets = vec![GithubAsset {
            name: "roomler-agent-0.2.5_amd64.deb".into(),
            browser_download_url: "https://example.invalid/foo.deb".into(),
            size: 2_000_000,
            digest: None,
        }];
        assert!(pick_asset_for_windows(&assets, WindowsInstallFlavour::PerUser).is_none());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn classify_install_flavour_recognises_program_files() {
        assert_eq!(
            classify_install_flavour_from_path(std::path::Path::new(
                r"C:\Program Files\roomler-agent\roomler-agent.exe"
            )),
            WindowsInstallFlavour::PerMachine
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn classify_install_flavour_recognises_program_files_x86() {
        // 32-bit installer on a 64-bit host lands here. We don't
        // ship one today but the path matcher must cover it so a
        // future 32-bit MSI doesn't get mis-classified as perUser.
        assert_eq!(
            classify_install_flavour_from_path(std::path::Path::new(
                r"C:\Program Files (x86)\roomler-agent\roomler-agent.exe"
            )),
            WindowsInstallFlavour::PerMachine
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn classify_install_flavour_recognises_localappdata() {
        // Default cargo-wix perUser destination on Win11.
        assert_eq!(
            classify_install_flavour_from_path(std::path::Path::new(
                r"C:\Users\operator\AppData\Local\Programs\roomler-agent\roomler-agent.exe"
            )),
            WindowsInstallFlavour::PerUser
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn classify_install_flavour_is_case_insensitive() {
        // Win32 paths are case-insensitive; a `PROGRAM FILES` spelling
        // (rare but possible from a misbehaving installer or
        // GetModuleFileName quirk) must still classify as perMachine.
        assert_eq!(
            classify_install_flavour_from_path(std::path::Path::new(
                r"C:\PROGRAM FILES\roomler-agent\roomler-agent.exe"
            )),
            WindowsInstallFlavour::PerMachine
        );
    }

    /// #3331 — the folder of the running program says which MSI it is from only while
    /// neither MSI takes a folder. An Id all in capitals is a public property, which
    /// `msiexec`'s command line sets: up to 0.4.261 a per-Machine install could be put
    /// anywhere. It then took itself for a per-user one, fetched that package at every
    /// update, stayed at its release and reported a verified update.
    #[test]
    fn neither_msi_takes_a_folder() {
        for (msi, wxs) in BOTH_MSIS {
            let ways = ways_to_another_folder(wxs);
            assert!(ways.is_empty(), "{msi}: {ways:?}");
        }
    }

    const BOTH_MSIS: [(&str, &str); 2] = [
        ("per-user", include_str!("../wix/main.wxs")),
        ("per-Machine", include_str!("../wix-perMachine/main.wxs")),
    ];

    fn without_comments(wxs: &str) -> String {
        wxs.split("<!--")
            .enumerate()
            .map(|(i, part)| match i {
                0 => part,
                _ => part.split_once("-->").expect("a comment ends").1,
            })
            .collect()
    }

    /// Each element of a WiX text with its attributes, whichever quotes and however
    /// many lines they take.
    fn elements_of(text: &str) -> Vec<(&str, Vec<(&str, &str)>)> {
        text.split('<')
            .filter_map(|element| element.split_once(char::is_whitespace))
            .map(|(tag, mut rest)| {
                let mut attributes = Vec::new();
                while let Some((name, value)) = rest.split_once('=') {
                    let value = value.trim_start();
                    let Some(quote) = value.chars().next().filter(|c| "'\"".contains(*c)) else {
                        break;
                    };
                    let Some((value, next)) = value[1..].split_once(quote) else {
                        break;
                    };
                    attributes.push((name.trim(), value));
                    rest = next;
                }
                (tag, attributes)
            })
            .collect()
    }

    /// The attribute `name`, or nothing where there is none.
    fn attribute(attributes: &[(&str, &str)], name: &str) -> String {
        let found = attributes.iter().find(|(n, _)| *n == name);
        found.map_or(String::new(), |(_, value)| value.to_string())
    }

    /// What in a WiX file lets somebody put the install folder elsewhere.
    fn ways_to_another_folder(wxs: &str) -> Vec<String> {
        let text = without_comments(wxs);
        let elements = elements_of(&text);
        let get = attribute;
        let folders: Vec<String> = elements
            .iter()
            .filter(|(tag, _)| *tag == "Directory")
            .map(|(_, attributes)| get(attributes, "Id"))
            .collect();

        let mut ways = Vec::new();
        if !folders.iter().any(|id| id == "RoomlerFolder") {
            ways.push(format!("RoomlerFolder is not among {folders:?}"));
        }
        for id in &folders {
            // The Installer's own root, which no folder of ours hangs from by itself.
            if id != "TARGETDIR" && !id.contains(|c: char| c.is_lowercase()) {
                ways.push(format!("the command line can set '{id}'"));
            }
        }
        for (tag, attributes) in &elements {
            let ours = |name| folders.contains(&get(attributes, name));
            let sets = match *tag {
                "SetDirectory" => true,
                "Property" | "SetProperty" => ours("Id"),
                "CustomAction" => {
                    ours("Property") || ours("Directory") && !get(attributes, "Value").is_empty()
                }
                _ => ours("Property"),
            };
            if sets {
                ways.push(format!("a {tag} sets a folder: {attributes:?}"));
            }
            if !get(attributes, "ConfigurableDirectory").is_empty() {
                ways.push(format!("a {tag} offers its folder"));
            }
        }
        ways
    }

    /// #3331 — one wrong version for each of those ways, in each MSI.
    #[test]
    fn a_folder_that_somebody_could_set_is_found() {
        const OURS: &str = "<Directory Id='RoomlerFolder'";
        const END: &str = "</Product>";
        for (msi, wxs) in BOTH_MSIS {
            for (from, to, want) in [
                (OURS, "<Directory Id='APPLICATIONFOLDER'", "can set 'APP"),
                (OURS, "<Directory Id=\"APPLICATIONFOLDER\"", "can set 'APP"),
                (
                    OURS,
                    "<Directory\n    Id = 'APPLICATIONFOLDER'",
                    "can set 'APP",
                ),
                (OURS, "<Directory Id='OtherFolder'", "is not among"),
                (OURS, "<Directory", "is not among"),
                (
                    END,
                    "<SetDirectory Id='RoomlerFolder' Value='[X]' /></Product>",
                    "a SetDirectory sets",
                ),
                (
                    END,
                    "<SetProperty Id='RoomlerFolder' Value='[X]' /></Product>",
                    "a SetProperty sets",
                ),
                (
                    END,
                    "<CustomAction Id='Put' Property='RoomlerFolder' Value='[X]' /></Product>",
                    "a CustomAction sets",
                ),
                (
                    END,
                    "<CustomAction Id='Put' Directory=\"RoomlerFolder\" Value='[X]' /></Product>",
                    "a CustomAction sets",
                ),
                (
                    END,
                    "<Property\n Id='RoomlerFolder'><RegistrySearch Id='Was' /></Property></Product>",
                    "a Property sets",
                ),
                (
                    "<Feature",
                    "<Feature ConfigurableDirectory=\"RoomlerFolder\"",
                    "offers its folder",
                ),
            ] {
                assert_eq!(wxs.matches(from).count(), 1, "{msi}: {from}");
                let ways = ways_to_another_folder(&wxs.replace(from, to));
                assert!(
                    ways.iter().any(|way| way.contains(want)),
                    "{msi}: {to} was let through: {ways:?}"
                );
            }
        }
    }

    /// The files that a WiX file installs, by the names they have then.
    fn packaged(wxs: &str) -> Vec<String> {
        let text = without_comments(wxs);
        let files = elements_of(&text)
            .into_iter()
            .filter(|(tag, _)| *tag == "File");
        files
            .map(|(_, attributes)| match attribute(&attributes, "Name") {
                none if none.is_empty() => {
                    let source = attribute(&attributes, "Source");
                    source.rsplit('\\').next().unwrap_or_default().to_string()
                }
                name => name,
            })
            .collect()
    }

    /// The files of a WiX file that an update does not ask for.
    fn not_asked_for(wxs: &str) -> Vec<String> {
        let dir = tempfile::tempdir().expect("a folder");
        let there = |name: &String| dir.path().join(name);
        let mut names = packaged(wxs);
        for name in &names {
            std::fs::write(there(name), b"no program").expect("write a file");
        }
        let own = dir.path().join("roomlerd.exe");
        assert!(own.is_file(), "{names:?}");
        let asked = files_of_an_update(&dir.path().join("installs.exe"), &own);
        names.retain(|name| !asked.contains(&there(name)));
        names
    }

    /// An update asks for every file that either package puts in the install folder.
    /// One that a package gets fails here until it is in `held_files::PROGRAM_FILES`
    /// or [`TEXT_FILES`].
    #[test]
    fn an_update_asks_for_every_file_of_both_packages() {
        for (msi, wxs) in BOTH_MSIS {
            assert_eq!(not_asked_for(wxs), Vec::<String>::new(), "{msi}");
            // And one more would be found, whichever way it is named.
            for more in [
                "<File Id='new' Source='target\\release\\new.dll' /></Product>",
                "<File\n Id=\"new\"\n Name=\"new.dll\"\n Source='other.dll' /></Product>",
            ] {
                let wxs = wxs.replace("</Product>", more);
                assert_eq!(not_asked_for(&wxs), ["new.dll"], "{msi}: {more}");
            }
        }
    }

    /// A file that is not there is passed over: another program can have none open.
    #[test]
    fn an_update_asks_for_no_file_that_is_not_there() {
        let dir = tempfile::tempdir().expect("a folder");
        let files = ["installs.exe", "roomlerd.exe", "roomler.exe"].map(|n| dir.path().join(n));
        for file in &files[1..] {
            std::fs::write(file, b"no program").expect("write a file");
        }
        assert_eq!(files_of_an_update(&files[0], &files[1]), files);
    }

    // ----- B6 regression: wizard-EXE locations are NOT classifiable ---

    #[cfg(target_os = "windows")]
    #[test]
    fn classify_wizard_exe_locations_returns_peruser_not_permachine() {
        // The install wizard EXE runs from wherever the operator
        // double-clicked it. Each of these paths classifies as
        // PerUser — which is wrong for the host's install state when
        // the operator picked perMachine in the wizard. Locks the
        // contract that the wizard MUST NOT rely on
        // `current_install_flavour`/`classify_install_flavour_from_path`
        // when deciding the spawn elevation path; instead use
        // `spawn_installer_for_flavour(path, operator_selected_flavour)`.
        // Field repro 2026-05-15 on a Windows field-test host: wizard ran from
        // %TEMP%, classified as PerUser, spawned msiexec /qn against
        // a perMachine MSI, Windows Installer returned 1625
        // ERROR_INSTALL_PACKAGE_REJECTED.
        let wizard_paths = [
            r"C:\Users\operator\Downloads\roomler-installer-0.3.0-rc.28-x86_64-pc-windows-msvc.exe",
            r"C:\Users\operator\Desktop\roomler-installer.exe",
            r"C:\Users\operator\AppData\Local\Temp\roomler-installer.exe",
            r"D:\Installers\roomler-installer.exe",
        ];
        for p in wizard_paths {
            assert_eq!(
                classify_install_flavour_from_path(std::path::Path::new(p)),
                WindowsInstallFlavour::PerUser,
                "wizard EXE at {p} unexpectedly classified as PerMachine"
            );
        }
    }

    // ----- stage_watcher_exe (RM-survivable watcher, 2026-08-21) ------

    #[cfg(target_os = "windows")]
    #[test]
    fn stage_watcher_exe_copies_next_to_the_installer() {
        let staging = std::env::temp_dir().join(format!("rw-stage-test-{}", std::process::id()));
        std::fs::create_dir_all(&staging).unwrap();
        let fake_exe = staging.join("fake-daemon.exe");
        std::fs::write(&fake_exe, b"MZ-fake").unwrap();
        let installer = staging.join("pkg.msi");

        let until = Deadline::for_a_start();
        let WatcherProgram {
            launch,
            staged,
            held,
            ..
        } = stage_watcher_exe(&fake_exe, &installer, until);
        assert!(held.is_none(), "{held:?}");
        assert!(staged, "copy into an existing staging dir must stage");
        assert_eq!(launch, staging.join("roomlerd-watch.exe"));
        assert_eq!(std::fs::read(&launch).unwrap(), b"MZ-fake");

        // A parent-less installer path has no staging dir — fall back
        // to spawning from the original EXE (pre-fix behaviour).
        let bare = std::path::Path::new("pkg.msi");
        let fallback = stage_watcher_exe(&fake_exe, bare, until);
        assert!(!fallback.staged);
        assert_eq!(fallback.launch, fake_exe);

        let _ = std::fs::remove_dir_all(&staging);
    }

    /// #4302 — asked, the copy gets the runtime libraries that sit beside the
    /// EXE; not asked, it is staged alone, as before.
    #[cfg(target_os = "windows")]
    #[test]
    fn staged_watcher_gets_its_runtime_libraries_beside_it() {
        let root = tempfile::tempdir().unwrap();
        let install = root.path().join("install");
        let staging = root.path().join("staging");
        let bare = root.path().join("bare");
        for dir in [&install, &staging, &bare] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let exe = install.join("roomlerd.exe");
        std::fs::write(&exe, b"MZ-fake").unwrap();
        for lib in WATCHER_RUNTIME_LIBS {
            std::fs::write(install.join(lib), lib.as_bytes()).unwrap();
        }

        let until = Deadline::for_a_start();
        let program = stage_watcher_exe_with(&exe, &staging.join("pkg.msi"), true, until);
        assert!(program.staged && program.held.is_none(), "{program:?}");
        assert_eq!(program.launch, staging.join("roomlerd-watch.exe"));
        for lib in WATCHER_RUNTIME_LIBS {
            assert_eq!(
                std::fs::read(staging.join(lib)).unwrap(),
                lib.as_bytes(),
                "{lib} is not beside the copy"
            );
        }

        let program = stage_watcher_exe_with(&exe, &bare.join("pkg.msi"), false, until);
        assert!(program.staged);
        assert_eq!(program.launch, bare.join("roomlerd-watch.exe"));
        for lib in WATCHER_RUNTIME_LIBS {
            assert!(!bare.join(lib).exists(), "{lib} placed without being asked");
        }
    }

    // ----- an install while another program has a file of ours open -----

    #[cfg(target_os = "windows")]
    use roomler_node_core::no_wait::test_support::{Holder, Kind, NOBODYS, within};

    /// What a step that must not wait for another program may take besides the
    /// time it asks for.
    #[cfg(target_os = "windows")]
    const AT_ONCE: Duration = Duration::from_secs(5);

    /// An installed daemon that never runs here, and a download in a staging
    /// folder of ours: the folder of the first, its EXE, the installer.
    #[cfg(target_os = "windows")]
    fn installed_and_downloaded() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let install = tempfile::tempdir().expect("tempdir");
        let exe = install.path().join("roomlerd.exe");
        std::fs::write(&exe, b"no program").expect("write the EXE");
        let installer = stage_dir().expect("stage_dir").join("pkg.msi");
        std::fs::write(&installer, b"no package").expect("write the installer");
        (install, exe, installer)
    }

    /// Each caller says for itself what it does when an install has not begun,
    /// here where a test starts no installer.
    #[test]
    fn each_caller_says_what_it_does_when_an_install_has_not_begun() {
        type Start = fn(&std::path::Path, Option<&str>) -> Result<()>;
        let asks: [(Start, WhenHeld); 2] = [
            (spawn_update_with_watch, WhenHeld::PutOff),
            (spawn_installer_with_watch, WhenHeld::GoOn),
        ];
        let package = std::path::Path::new("no-package.msi");
        for (start, when_held) in asks {
            let said = start(package, Some("agent-v0.4.999")).expect_err("a test installs nothing");
            assert_eq!(
                said.to_string(),
                format!("no install in a test: Some(\"agent-v0.4.999\"), {when_held:?}")
            );
        }
    }

    /// An update begins with all of its files, or not at all: no attempt is
    /// recorded then, so no cooldown runs and no try counts, no installer starts,
    /// and the download goes. The next try goes through.
    #[cfg(target_os = "windows")]
    #[test]
    fn an_update_begins_with_all_of_its_files_or_not_at_all() {
        let each = |kind| ["roomlerd.exe", "installs.exe"].map(|used| (kind, used));
        for (kind, used) in Kind::STOP_A_READ.into_iter().flat_map(each) {
            let (install, exe, installer) = installed_and_downloaded();
            let installs = install.path().join("installs.exe");
            std::fs::write(&installs, b"no program").expect("write the other one");
            let holder = Holder::of(&install.path().join(used), kind);
            let (own, package, with) = (exe.clone(), installer.clone(), installs.clone());
            let put_off = within(crate::post_install::HELD_WAIT + AT_ONCE, move || {
                spawn_watched_with(
                    &package,
                    Some("agent-v0.4.999"),
                    WhenHeld::PutOff,
                    || Ok(own.clone()),
                    &with,
                    || panic!("an attempt was recorded"),
                    |_, _| panic!("an installer was started"),
                )
            });
            let e = put_off
                .unwrap_or_else(|| panic!("{kind:?}: waited for the other program"))
                .expect_err("nothing to copy");
            assert!(e.is::<NotBegun>(), "{kind:?}: {e:#}");
            assert!(no_wait::comes_from_held(&e), "{kind:?}: {e:#}");
            assert!(format!("{e:#}").contains(used), "{e:#}");
            assert!(is_gone(&installer), "{kind:?}: the download was left");
            // Put off, it is no failed update, and nobody is called to look.
            assert_eq!(failed_spawn_words("0.4.1", "agent-v0.4.999", &e), None);

            drop(holder);
            let (_folder, _, installer) = installed_and_downloaded();
            let mut recorded = false;
            let tried = spawn_watched_with(
                &installer,
                Some("agent-v0.4.999"),
                WhenHeld::PutOff,
                || Ok(exe.clone()),
                &installs,
                || {
                    // The copy is made before anything says that an install began.
                    let copy = installer.with_file_name("roomlerd-watch.exe");
                    assert!(copy.is_file(), "no copy yet");
                    recorded = true;
                },
                |_, _| bail!("no installer in a test"),
            );
            assert!(recorded, "{kind:?}: free again, and not begun");
            let e = tried.expect_err("the installer's own error");
            assert!(!e.is::<NotBegun>(), "{e:#}");
            assert!(failed_spawn_words("0.4.1", "agent-v0.4.999", &e).is_some());
            discard_staging(&installer);
        }
    }

    /// How an install over `files` ([`a_package_folder`]) ended. In the place of its
    /// installer's start, `starts` is called.
    #[cfg(target_os = "windows")]
    fn install_over(
        files: &[PathBuf],
        when_held: WhenHeld,
        starts: impl FnOnce(),
    ) -> anyhow::Error {
        let (_folder, _, installer) = installed_and_downloaded();
        let tried = spawn_watched_with(
            &installer,
            Some("agent-v0.4.999"),
            when_held,
            || Ok(files[1].clone()),
            &files[0],
            || (),
            |_, _| {
                starts();
                bail!("no installer in a test")
            },
        );
        let e = tried.expect_err("no installer in a test");
        assert_eq!(e.is::<NotBegun>(), !installer.exists(), "{e:#}");
        discard_staging(&installer);
        e
    }

    /// No update begins while another program has one of the files that it replaces,
    /// and once it has them nobody takes one until its installer has started.
    #[cfg(target_os = "windows")]
    #[test]
    fn an_update_has_each_file_that_it_replaces_until_its_installer_starts() {
        let one = |i: usize, name: String| {
            let (dir, files) = a_package_folder();
            let used = dir.path().join(name);
            let holder = Holder::of(&used, Kind::STOP_A_READ[i % 2]);
            let e = install_over(&files, WhenHeld::PutOff, || panic!("an installer started"));
            assert!(e.is::<NotBegun>() && no_wait::comes_from_held(&e), "{e:#}");
            let named = used.display().to_string();
            assert!(format!("{e:#}").contains(&named), "{e:#}");

            drop(holder);
            let mut taken = None;
            let e = install_over(&files, WhenHeld::PutOff, || {
                taken = Some(Holder::try_of(&used, Kind::Batch).is_ok());
            });
            assert_eq!(taken, Some(false), "{named}: {e:#}");
            // Once it has started they are let go of.
            drop(Holder::of(&used, Kind::Batch));
        };
        std::thread::scope(|each| {
            for (i, name) in package_files().into_iter().enumerate() {
                each.spawn(move || one(i, name));
            }
        });
    }

    /// A rollback has one try, and asks for no file that only the package replaces.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_rollback_asks_for_no_file_that_only_the_package_replaces() {
        let (_dir, files) = a_package_folder();
        let its_own = |file: &&PathBuf| {
            let name = file.file_name().and_then(|n| n.to_str()).expect("a name");
            WATCHER_RUNTIME_LIBS.contains(&name)
        };
        let others: Vec<_> = files[2..].iter().filter(|f| !its_own(f)).collect();
        assert!(others.len() > 1, "{others:?}");
        let holders: Vec<_> = others.iter().map(|f| Holder::of(f, Kind::Batch)).collect();
        let mut started = false;
        install_over(&files, WhenHeld::GoOn, || started = true);
        assert!(started);
        let asked: Vec<_> = holders.iter().map(Holder::was_asked).collect();
        assert!(!asked.contains(&true), "{others:?}: {asked:?}");
    }

    /// A rollback has one try, and it goes on ([`WhenHeld::GoOn`]).
    #[cfg(target_os = "windows")]
    #[test]
    fn a_rollback_goes_on_while_another_program_has_the_daemons_file() {
        let (install, exe, installer) = installed_and_downloaded();
        let installs = install.path().join("installs.exe");
        std::fs::write(&installs, b"no program").expect("write the other one");
        let _holders = [&exe, &installs].map(|file| Holder::of(file, Kind::Batch));
        let package = installer.clone();
        let (tx, steps) = std::sync::mpsc::channel();
        let gone_on = within(crate::post_install::HELD_WAIT * 3 + AT_ONCE, move || {
            let mark = tx.clone();
            spawn_watched_with(
                &package,
                Some("agent-v0.4.1"),
                WhenHeld::GoOn,
                || Ok(exe.clone()),
                &installs,
                || mark.send("recorded").expect("send"),
                |_, _| {
                    tx.send("installer").expect("send");
                    Ok(InstallerSpawn {
                        pid: 0,
                        already_exited: false,
                    })
                },
            )
        });
        gone_on
            .expect("waited for the other program")
            .expect("the installer runs, with a watcher or not");
        assert_eq!(steps.iter().collect::<Vec<_>>(), ["recorded", "installer"]);
        assert!(
            installer.is_file(),
            "the installer that runs keeps its file"
        );
        discard_staging(&installer);
    }

    /// One deadline is for the whole copy. With a runtime library in use there is
    /// no copy to start: the watcher is the installed EXE, and the library is said.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_library_in_use_leaves_the_installed_exe_as_the_watcher() {
        let (install, exe, installer) = installed_and_downloaded();
        let from = |lib: &str| install.path().join(lib);
        for lib in WATCHER_RUNTIME_LIBS {
            std::fs::write(from(lib), lib.as_bytes()).expect("write a library");
        }
        let limit = Duration::from_millis(300);
        for (lib, kind) in [
            (WATCHER_RUNTIME_LIBS[0], Kind::Batch),
            (WATCHER_RUNTIME_LIBS[2], Kind::Rwh),
        ] {
            let _holder = Holder::of(&from(lib), kind);
            let (own, package) = (exe.clone(), installer.clone());
            let program = within(limit + AT_ONCE, move || {
                stage_watcher_exe_with(&own, &package, true, Deadline::after(limit))
            });
            let program = program.expect("waited for the other program");
            assert!(!program.staged, "{program:?}");
            assert_eq!((&program.launch, &program.exe), (&exe, &exe));
            let why = program.held.expect("a library was in use");
            assert!(no_wait::comes_from_held(&why), "{why:#}");
            assert!(format!("{why:#}").contains(lib), "{why:#}");
        }
        discard_staging(&installer);
    }

    /// What a check, a push and a person's `self-update` install can be put off,
    /// and the crash-loop rollback goes on. Which of the two each caller asks for
    /// is read from the source, since none of them installs in a test.
    fn asks_for_the_wrong_install(updater: &str, app: &str) -> Option<&'static str> {
        const PUT_OFF: &str = "spawn_update_with_watch";
        const GO_ON: &str = "spawn_installer_with_watch";
        let body = |source: &str, signature: &str| {
            let from = &source[source.find(signature).expect(signature)..];
            from[..from.find("\n}\n").expect("its end")].to_string()
        };
        // Whether the function calls or hands on `right`, and never the other.
        let only = |body: &str, right: &str| {
            let other = if right == PUT_OFF { GO_ON } else { PUT_OFF };
            let code = body.lines().filter(|l| !l.trim_start().starts_with("//"));
            let code = code.collect::<Vec<_>>().join("\n");
            code.matches(right).count() == 1 && !code.contains(other)
        };
        let rollback = body(updater, "pub async fn start_a_rollback(");
        let (mut calls, own_call) = (Vec::new(), "updater::start_a_rollback(");
        for call in [own_call, "updater::spawn_"] {
            calls.extend(app.match_indices(call).map(|(at, _)| &app[at..]));
        }
        let of_app = |call: &str| calls.iter().filter(|c| c.starts_with(call)).count();
        if !only(&body(updater, "async fn act_on_outcome("), PUT_OFF) {
            Some("a check's or a push's update")
        } else if !only(&body(app, "async fn self_update_cmd("), PUT_OFF) {
            Some("`self-update`")
        } else if !only(&rollback, GO_ON) {
            Some("the rollback")
        } else if !rollback.contains("spawn_blocking(") {
            Some("the rollback, on a thread that others need")
        } else if of_app(own_call) != 1 || calls.len() != 2 {
            Some("an install of app.rs's own")
        } else {
            None
        }
    }

    #[test]
    fn each_caller_of_the_two_installs_asks_for_its_own() {
        let read = |source: &str| source.replace("\r\n", "\n");
        let updater = read(include_str!("updater.rs"));
        let app = read(include_str!("app.rs"));
        assert_eq!(asks_for_the_wrong_install(&updater, &app), None);

        // Either one swapped is found, and a call that goes around the two.
        let (put_off, go_on) = ("spawn_update_with_watch", "spawn_installer_with_watch");
        let swapped = |source: &str, at: &str, from: &str, to: &str| {
            let (before, rest) = source.split_at(source.find(at).expect(at));
            assert!(rest.contains(from));
            format!("{before}{}", rest.replacen(from, to, 1))
        };
        for (updater, app, wrong) in [
            (
                swapped(&updater, "async fn act_on_outcome(", put_off, go_on),
                app.clone(),
                "a check's or a push's update",
            ),
            (
                updater.clone(),
                swapped(
                    &app,
                    "async fn self_update_cmd(",
                    "updater::spawn_update_with_watch",
                    "updater::spawn_installer_with_watch",
                ),
                "`self-update`",
            ),
            (
                swapped(&updater, "pub async fn start_a_rollback(", go_on, put_off),
                app.clone(),
                "the rollback",
            ),
            (
                updater.clone(),
                app.replacen(
                    "updater::start_a_rollback(",
                    "updater::spawn_installer_with_watch(",
                    1,
                ),
                "an install of app.rs's own",
            ),
        ] {
            assert_eq!(asks_for_the_wrong_install(&updater, &app), Some(wrong));
        }
    }

    /// The rollback's start says for itself that it goes on, and its end is the
    /// caller's to read.
    #[tokio::test]
    async fn the_rollbacks_start_goes_on_and_answers() {
        let said = start_a_rollback("no-package.msi".into(), "agent-v0.4.1".into())
            .await
            .expect_err("a test installs nothing");
        let went_on = "no install in a test: Some(\"agent-v0.4.1\"), GoOn";
        assert_eq!(said.to_string(), went_on);
    }

    /// The step that installs can ask for a file for some seconds, so it is not on
    /// a thread that other work needs. Here there is one such thread, and what the
    /// step waits for comes from there.
    #[tokio::test]
    async fn the_step_that_installs_is_not_on_a_thread_that_others_need() {
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let (others, from_others) = std::sync::mpsc::channel();
        tokio::spawn(async move { others.send(()) });
        let acted = act_on_outcome_aside(
            CheckOutcome::UpdateReady {
                current: "0.4.216".into(),
                latest: "agent-v0.4.217".into(),
                installer_path: PathBuf::from("staged-installer.msi"),
            },
            &shutdown_tx,
            move |_, _| {
                let went_on = from_others.recv_timeout(Duration::from_secs(10)).is_ok();
                assert!(went_on, "nothing else ran beside it");
                Ok(())
            },
        )
        .await;
        assert!(
            acted == Acted::Installs && *shutdown_rx.borrow(),
            "the installer is running"
        );
    }

    /// #4302 — the libraries go beside the copy only in a staging dir of ours,
    /// made holding the SYSTEM token.
    #[cfg(target_os = "windows")]
    #[test]
    fn runtime_libraries_only_in_a_staging_dir_of_ours() {
        let ours = stage_dir().expect("stage_dir");
        assert!(may_stage_runtime_libs(&ours, true));
        assert!(!may_stage_runtime_libs(&ours, false), "not holding SYSTEM");
        let other = std::env::temp_dir().join("rw-libs-not-ours");
        assert!(!may_stage_runtime_libs(&other, true), "not a staging dir");
        let _ = std::fs::remove_dir_all(&ours);
    }

    /// #4302 — the list is what both MSIs place beside the EXE. `wintun.dll` is
    /// the one library left out: the overlay opens it when it starts, and the
    /// watcher never starts the overlay. A library added to either MSI fails
    /// here until it is placed on this list or left out by name.
    #[cfg(target_os = "windows")]
    #[test]
    fn watcher_runtime_libraries_are_what_the_msis_ship() {
        let mut ours = WATCHER_RUNTIME_LIBS.to_vec();
        ours.sort_unstable();
        for table in [
            include_str!("../wix/main.wxs"),
            include_str!("../wix-perMachine/main.wxs"),
        ] {
            let mut shipped: Vec<&str> = table
                .split("Name='")
                .skip(1)
                .filter_map(|rest| rest.split('\'').next())
                .filter(|name| name.ends_with(".dll") && *name != "wintun.dll")
                .collect();
            shipped.sort_unstable();
            shipped.dedup();
            assert_eq!(shipped, ours);
        }
    }

    /// #4302 — the watcher gets a console of its own, with no window, and is no
    /// process without a console.
    #[cfg(target_os = "windows")]
    #[test]
    fn watcher_gets_a_console_of_its_own() {
        use windows_sys::Win32::System::Threading::{
            CREATE_NEW_CONSOLE, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS,
        };
        let flags = watcher_creation_flags();
        assert_eq!(flags & CREATE_NO_WINDOW, CREATE_NO_WINDOW);
        assert_eq!(
            flags & (DETACHED_PROCESS | CREATE_NEW_CONSOLE | CREATE_NEW_PROCESS_GROUP),
            0
        );
    }

    // ----- msiexec_argv (Plan rc.18 P1) -------------------------------

    /// #3289 — the constant is only as true as the two tables it describes. Whoever
    /// lets an MSI downgrade (`AllowDowngrades`, or a schedule that drops the refusal)
    /// lands here, and a crash loop on Windows can then go back to rolling back.
    #[test]
    fn no_rollback_runs_where_the_msis_refuse_a_downgrade() {
        for table in [
            include_str!("../wix/main.wxs"),
            include_str!("../wix-perMachine/main.wxs"),
        ] {
            assert!(table.contains("DowngradeErrorMessage="));
            assert!(!table.contains("AllowDowngrades"));
        }
        assert_eq!(ROLLBACK_CAN_DOWNGRADE, !cfg!(target_os = "windows"));
    }

    /// #2107 — the verbose log exists to name the action a wedged run was in, and
    /// the watcher's retry of the same staged installer truncated it.
    #[test]
    fn a_retry_never_reuses_the_log_of_the_attempt_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let msi = dir.path().join("roomlerd.msi");
        let next_log = || {
            msiexec_argv(&msi, WindowsInstallFlavour::PerMachine)
                .pop()
                .unwrap()
        };
        let first = next_log();
        assert_eq!(first, format!("{}.log", msi.display()));
        std::fs::write(&first, "the wedged attempt").unwrap();
        let second = next_log();
        assert_ne!(second, first);
        std::fs::write(&second, "the retry").unwrap();
        let third = next_log();
        assert_ne!(third, first);
        assert_ne!(third, second);
    }

    #[test]
    fn msiexec_argv_per_user_uses_qn() {
        // perUser MSI installs without UAC; /qn (fully silent) is
        // correct AND the historical default — must not regress.
        let argv = msiexec_argv(
            std::path::Path::new(r"C:\Temp\roomler-agent.msi"),
            WindowsInstallFlavour::PerUser,
        );
        assert_eq!(argv[0], "/i");
        assert_eq!(argv[1], r"C:\Temp\roomler-agent.msi");
        assert_eq!(argv[2], "/qn");
        assert_eq!(argv[3], "/norestart");
        assert_eq!(argv[4], "/l*v");
        assert_eq!(argv[5], r"C:\Temp\roomler-agent.msi.log");
        assert_eq!(argv.len(), 6);
    }

    #[test]
    fn msiexec_argv_per_machine_uses_qn() {
        // rc.236: /qn, NOT /qb!. Basic UI can't display or answer the
        // FilesInUse dialog (MSI error 1607) raised when upgrading
        // over the running service → the 5/5-reproduced self-update
        // wedge. Elevation is handled by ShellExecuteExW(runas)
        // BEFORE msiexec runs, so /qn has no UAC to suppress — the
        // original rc.18 reason for /qb! no longer applies. Locks
        // against a well-meaning revert.
        let argv = msiexec_argv(
            std::path::Path::new(r"C:\Temp\roomler-agent-perMachine.msi"),
            WindowsInstallFlavour::PerMachine,
        );
        assert_eq!(argv[2], "/qn");
        // Other args identical to perUser shape.
        assert_eq!(argv[0], "/i");
        assert_eq!(argv[3], "/norestart");
    }

    #[test]
    fn msiexec_argv_always_includes_norestart() {
        // Both flavours: /norestart prevents a surprise reboot during
        // a service-context install. The post-install watcher restarts
        // the agent itself; the OS reboot is never needed.
        for flavour in [
            WindowsInstallFlavour::PerUser,
            WindowsInstallFlavour::PerMachine,
        ] {
            let argv = msiexec_argv(std::path::Path::new(r"C:\x.msi"), flavour);
            assert!(
                argv.iter().any(|a| a == "/norestart"),
                "missing /norestart for {flavour:?}"
            );
        }
    }

    #[test]
    fn msiexec_argv_path_is_second_arg() {
        // Argv order matters: msiexec expects `/i <path>` as the
        // first two tokens. Locks against a future refactor that
        // accidentally reorders.
        let argv = msiexec_argv(
            std::path::Path::new(r"D:\roomler-agent.msi"),
            WindowsInstallFlavour::PerUser,
        );
        assert_eq!(argv[0], "/i");
        assert_eq!(argv[1], r"D:\roomler-agent.msi");
    }

    // ----- rc.44 P4: msiexec_argv_with_properties (SystemContext) ----

    #[test]
    fn msiexec_argv_with_properties_appends_kv() {
        // Operator-supplied properties land AFTER the base /i path /qn
        // /norestart shape. Locks the wire format for the WiX CA's
        // condition (`ENABLE_SYSTEM_CONTEXT="1"`).
        let argv = msiexec_argv_with_properties(
            std::path::Path::new(r"C:\Temp\roomler-agent-perMachine.msi"),
            WindowsInstallFlavour::PerMachine,
            &[("ENABLE_SYSTEM_CONTEXT", "1")],
        );
        // Base shape preserved.
        assert_eq!(argv[0], "/i");
        assert_eq!(argv[2], "/qn");
        assert_eq!(argv[3], "/norestart");
        assert_eq!(argv[4], "/l*v");
        // Property appended verbatim after the base argv (incl. the
        // verbose-log pair), no shell-quoting.
        assert_eq!(argv[6], "ENABLE_SYSTEM_CONTEXT=1");
        assert_eq!(argv.len(), 7);
    }

    #[test]
    fn msiexec_argv_with_properties_explicit_disable_passes_zero() {
        // Plain perMachine over a SystemContext-on host: wizard passes
        // =0 explicitly so the WiX DisableSystemContext CA's condition
        // (`ENABLE_SYSTEM_CONTEXT="0"`) matches. Verifies the explicit
        // value survives the formatter.
        let argv = msiexec_argv_with_properties(
            std::path::Path::new(r"C:\Temp\roomler-agent-perMachine.msi"),
            WindowsInstallFlavour::PerMachine,
            &[("ENABLE_SYSTEM_CONTEXT", "0")],
        );
        assert!(argv.iter().any(|s| s == "ENABLE_SYSTEM_CONTEXT=0"));
    }

    #[test]
    fn msiexec_argv_with_properties_empty_matches_base() {
        // When the wizard passes no properties (perUser flavour), the
        // wrapper must produce byte-identical output to the base
        // msiexec_argv — no trailing whitespace, no extra tokens.
        let p = std::path::Path::new(r"C:\Temp\roomler-agent.msi");
        let base = msiexec_argv(p, WindowsInstallFlavour::PerUser);
        let with_empty = msiexec_argv_with_properties(p, WindowsInstallFlavour::PerUser, &[]);
        assert_eq!(base, with_empty);
    }

    #[test]
    fn msiexec_argv_with_properties_appends_multiple_in_order() {
        // Forward-compat: WiX may need additional public properties
        // in a future cycle (e.g. ENABLE_SYSTEM_CONTEXT=1 +
        // SYSTEM_CONTEXT_TIMEOUT_SECS=180). Order must be preserved.
        let argv = msiexec_argv_with_properties(
            std::path::Path::new(r"C:\Temp\roomler-agent-perMachine.msi"),
            WindowsInstallFlavour::PerMachine,
            &[("A", "1"), ("B", "two"), ("C", "3")],
        );
        let tail: Vec<&String> = argv.iter().skip(6).collect();
        assert_eq!(tail[0], "A=1");
        assert_eq!(tail[1], "B=two");
        assert_eq!(tail[2], "C=3");
    }

    // ----- rc.56 SystemContext-preserve hotfix (preserve_system_context_property_for) --

    #[test]
    fn preserve_system_context_per_user_always_empty() {
        // perUser installs have no SCM service to read from; even if the
        // env_value somehow returns "1" (impossible in production but
        // the test asserts robustness) the function must NOT pass the
        // property because perUser MSIs don't define the WiX
        // `EnableSystemContext` CA at all.
        assert_eq!(
            preserve_system_context_property_for(WindowsInstallFlavour::PerUser, || Ok(Some(
                "1".into()
            )),),
            Vec::<(String, String)>::new()
        );
        assert_eq!(
            preserve_system_context_property_for(WindowsInstallFlavour::PerUser, || Ok(None)),
            Vec::<(String, String)>::new()
        );
        assert_eq!(
            preserve_system_context_property_for(WindowsInstallFlavour::PerUser, || Err(
                "nope".into()
            ),),
            Vec::<(String, String)>::new()
        );
    }

    #[test]
    fn preserve_system_context_per_machine_with_env_one_passes_property() {
        // THE headline rc.56 case: perMachine + service env var "1" ⇒
        // pass `ENABLE_SYSTEM_CONTEXT=1`. Without this assertion the
        // WiX DisableSystemContext CA would strip the env var on every
        // auto-update (field-repro WINHOST-A 2026-05-24, rc.55 self-update).
        let result =
            preserve_system_context_property_for(WindowsInstallFlavour::PerMachine, || {
                Ok(Some("1".into()))
            });
        assert_eq!(
            result,
            vec![("ENABLE_SYSTEM_CONTEXT".to_string(), "1".to_string())]
        );
    }

    #[test]
    fn preserve_system_context_per_machine_with_env_absent_returns_empty() {
        // Plain perMachine install (no SystemContext ever enabled):
        // env var absent ⇒ pass nothing. WiX default property `'0'`
        // runs DisableSystemContext which is an idempotent no-op when
        // there's nothing to disable.
        assert_eq!(
            preserve_system_context_property_for(WindowsInstallFlavour::PerMachine, || Ok(None)),
            Vec::<(String, String)>::new()
        );
    }

    #[test]
    fn preserve_system_context_per_machine_with_env_non_one_returns_empty() {
        // Defensive: the WiX CA condition is strict (`="1"`). If the
        // operator set the env var to "true" / "yes" / "on" (which
        // `system_swap_enabled` ACCEPTS as truthy), we conservatively
        // do NOT pass the property — WiX wouldn't match the condition
        // anyway. The mismatch between agent truthy-parse and WiX
        // strict-compare is documented; rc.57 candidate: tighten
        // `system_swap_enabled` to also be strict.
        for v in ["0", "true", "yes", "on", "TRUE", "", "anything"] {
            assert_eq!(
                preserve_system_context_property_for(WindowsInstallFlavour::PerMachine, || Ok(
                    Some(v.into())
                ),),
                Vec::<(String, String)>::new(),
                "non-\"1\" env value {v:?} must NOT pass ENABLE_SYSTEM_CONTEXT"
            );
        }
    }

    #[test]
    fn preserve_system_context_per_machine_with_read_error_returns_empty() {
        // SCM read error (e.g. service masked or missing): fall back to
        // pre-rc.56 behaviour rather than blocking the auto-update.
        // Operator can re-enable SystemContext manually via
        // `roomlerd enable-system-context` if needed.
        assert_eq!(
            preserve_system_context_property_for(WindowsInstallFlavour::PerMachine, || Err(
                "SCM RegOpenKeyEx returned 5 ERROR_ACCESS_DENIED".into()
            ),),
            Vec::<(String, String)>::new()
        );
    }

    /// #3889 — a per-user install registers no service, so its self-update
    /// never asks for the service's environment and logs nothing about the
    /// SystemContext switch: the flavour is checked first. Whatever the read
    /// would have answered, it is never made.
    #[test]
    fn a_per_user_update_never_reads_the_service_environment() {
        /// What the service's environment would have answered.
        type Answer = fn() -> Result<Option<String>, String>;
        let log = crate::peer::files_log_tests::Logged::start(tracing::Level::INFO);
        let answers: [Answer; 3] = [
            || Ok(Some("1".into())),
            || Ok(None),
            || Err("the service is not installed".into()),
        ];
        for answer in answers {
            let asked = std::cell::Cell::new(false);
            let props =
                preserve_system_context_property_for(WindowsInstallFlavour::PerUser, || {
                    asked.set(true);
                    answer()
                });
            assert!(props.is_empty(), "{props:?}");
            assert!(
                !asked.get(),
                "a per-user update asked for the service environment ({:?})",
                answer()
            );
        }
        let text = log.text();
        assert!(
            !text.contains("ROOMLERD_ENABLE_SYSTEM_SWAP"),
            "a per-user update logged about the SystemContext switch:\n{text}"
        );
    }

    /// #3889 — a per-Machine update keeps its read, one per update, its INFO
    /// when the switch is on and its WARN when the read fails.
    #[test]
    fn a_per_machine_update_reads_the_service_environment_and_says_what_it_found() {
        let log = crate::peer::files_log_tests::Logged::start(tracing::Level::INFO);
        let reads = std::cell::Cell::new(0);
        let on = preserve_system_context_property_for(WindowsInstallFlavour::PerMachine, || {
            reads.set(reads.get() + 1);
            Ok(Some("1".into()))
        });
        assert_eq!(
            on,
            vec![("ENABLE_SYSTEM_CONTEXT".to_string(), "1".to_string())]
        );
        let failed =
            preserve_system_context_property_for(WindowsInstallFlavour::PerMachine, || {
                reads.set(reads.get() + 1);
                Err("SCM RegOpenKeyEx returned 5 ERROR_ACCESS_DENIED".into())
            });
        assert!(failed.is_empty(), "{failed:?}");
        assert_eq!(reads.get(), 2, "one read per update");
        let text = log.text();
        assert!(
            text.lines().any(|l| l.contains("INFO")
                && l.contains("updater: detected ROOMLERD_ENABLE_SYSTEM_SWAP=1 in service env")),
            "no INFO for the switch that was on:\n{text}"
        );
        assert!(
            text.lines().any(|l| l.contains("WARN")
                && l.contains("updater: failed to read SCM env var ROOMLERD_ENABLE_SYSTEM_SWAP")
                && l.contains("ERROR_ACCESS_DENIED")),
            "no WARN for the read that failed:\n{text}"
        );
    }

    // ---- rc.19 P3 — transfer-gated update timing ----

    #[test]
    fn decide_defer_proceeds_with_no_active_transfers() {
        assert_eq!(decide_defer(0, false, 0), DeferDecision::Proceed);
        // Defers counter is irrelevant when active=0 — the gate
        // resets at every Proceed.
        assert_eq!(decide_defer(0, false, 5), DeferDecision::Proceed);
    }

    #[test]
    fn decide_defer_defers_when_active_and_under_limit() {
        assert_eq!(decide_defer(1, false, 0), DeferDecision::DeferOnce);
        assert_eq!(decide_defer(3, false, 6), DeferDecision::DeferOnce);
    }

    /// R5b — a fresh network transition gates exactly like an active
    /// transfer: an install restart adjacent to a VPN capture forfeits
    /// every grandfathered flow (field 2026-08-16), so the cycle defers
    /// (fast recheck) until the window passes. FR-156 P2b: the cap no longer
    /// forces over it (W7); the rule before P2b did, and still does with the
    /// switch off.
    #[test]
    fn decide_defer_defers_on_a_fresh_network_transition() {
        assert_eq!(decide_defer(0, true, 0), DeferDecision::DeferOnce);
        assert_eq!(decide_defer(0, true, 6), DeferDecision::DeferOnce);
        assert_eq!(
            decide_defer(0, true, MAX_CONSECUTIVE_DEFERS),
            DeferDecision::DeferOnce
        );
        assert_eq!(
            decide_defer_as_before(0, true, MAX_CONSECUTIVE_DEFERS),
            DeferDecision::ForceAfterDefers
        );
        // Both gates at once still just defers once per cycle.
        assert_eq!(decide_defer(2, true, 0), DeferDecision::DeferOnce);
    }

    #[test]
    fn decide_defer_forces_at_max_defers() {
        // Exactly at MAX_CONSECUTIVE_DEFERS should force.
        assert_eq!(
            decide_defer(1, false, MAX_CONSECUTIVE_DEFERS),
            DeferDecision::ForceAfterDefers
        );
        // And anything above it.
        assert_eq!(
            decide_defer(99, false, MAX_CONSECUTIVE_DEFERS + 50),
            DeferDecision::ForceAfterDefers
        );
        // FR-156 P2b — but never over a wedge (W7); before P2b, over that too.
        assert_eq!(
            decide_defer(99, true, MAX_CONSECUTIVE_DEFERS + 50),
            DeferDecision::DeferOnce
        );
        assert_eq!(
            decide_defer_as_before(99, true, MAX_CONSECUTIVE_DEFERS + 50),
            DeferDecision::ForceAfterDefers
        );
    }

    #[test]
    // Compile-time contract lock — the constant-ness IS the point.
    #[allow(clippy::assertions_on_constants)]
    fn defer_constants_have_sensible_values() {
        // TRANSFER_DEFER_RECHECK should be shorter than CHECK_INTERVAL
        // (the whole point — react faster when uploads finish).
        assert!(TRANSFER_DEFER_RECHECK < CHECK_INTERVAL);
        // MAX_CONSECUTIVE_DEFERS at 1h cadence + the 4 h CHECK_INTERVAL
        // = at most ~11h between successful update fires for a
        // chronically-busy host. Bounded.
        assert!(MAX_CONSECUTIVE_DEFERS >= 3 && MAX_CONSECUTIVE_DEFERS <= 24);
    }

    // ---- #3429 — the periodic check waits for live remote work ----
    //
    // Each cell reads the daemon's own counts through `busy::now`, as the
    // loop does, and decides with `periodic_gate`. Tests share the process:
    // a cell only ever ADDS work to what another test may hold, so each
    // asserts what its own work decides, never that nothing else is live.

    /// The daemon's registry, holding one live remote-control session as the
    /// signalling loop registers it.
    fn one_live_session() -> crate::rc_sessions::RcSessionRegistry {
        let sessions = crate::rc_sessions::RcSessionRegistry::new();
        let (kill, _) = tokio::sync::mpsc::channel(1);
        sessions.insert(
            bson::oid::ObjectId::new(),
            "viewer".into(),
            "VIEW".into(),
            String::new(),
            kill,
        );
        sessions
    }

    /// Cell 1 — a remote-control session in the registry defers the periodic
    /// update, rechecked in the hour a transfer gets.
    #[test]
    fn a_live_session_defers_the_periodic_update_by_the_hour() {
        let busy = crate::busy::now(&one_live_session());
        assert_eq!(busy.rc_sessions, 1, "{busy}");
        assert_eq!(
            periodic_gate(&busy, 0),
            (DeferDecision::DeferOnce, TRANSFER_DEFER_RECHECK),
            "{busy}"
        );
    }

    /// Cell 2 — an open SSH connection defers it the same way: the count
    /// `serve_conn`, and the carry to the SYSTEM service, hold.
    #[cfg(feature = "ssh-server")]
    #[test]
    fn a_live_ssh_connection_defers_the_periodic_update() {
        let _connection = crate::ssh::LiveConnection::open();
        let busy = crate::busy::now(&crate::rc_sessions::RcSessionRegistry::new());
        assert!(busy.ssh_connections >= 1, "{busy}");
        assert_eq!(
            periodic_gate(&busy, 0),
            (DeferDecision::DeferOnce, TRANSFER_DEFER_RECHECK),
            "{busy}"
        );
    }

    /// Cell 3 — a Fleet RPC run defers it: a guard on the count the gate
    /// reads, as the exec engine holds one for each run (`busy::exec_run`).
    /// This thread's count, so no other test's command is read here.
    #[test]
    fn a_live_exec_run_defers_the_periodic_update() {
        let runs = crate::power::new_activity_counter();
        crate::busy::EXEC_RUNS_HERE.with(|h| *h.borrow_mut() = Some(runs.clone()));
        let run = crate::power::ActivityGuard::new(&runs);
        let during = crate::busy::now(&crate::rc_sessions::RcSessionRegistry::new());
        drop(run);
        let after = crate::busy::now(&crate::rc_sessions::RcSessionRegistry::new());
        crate::busy::EXEC_RUNS_HERE.with(|h| *h.borrow_mut() = None);
        assert_eq!(during.exec_runs, 1, "{during}");
        assert_eq!(
            periodic_gate(&during, 0),
            (DeferDecision::DeferOnce, TRANSFER_DEFER_RECHECK),
            "{during}"
        );
        assert_eq!(after.exec_runs, 0, "{after}");
    }

    /// Cell 4 — the control: with nothing live the check proceeds, whatever
    /// came before, so the gate never holds an idle device back.
    #[test]
    fn with_nothing_live_the_periodic_update_proceeds() {
        let idle = crate::busy::Busy::IDLE;
        assert_eq!(periodic_gate(&idle, 0).0, DeferDecision::Proceed);
        assert_eq!(
            periodic_gate(&idle, MAX_CONSECUTIVE_DEFERS).0,
            DeferDecision::Proceed
        );
    }

    /// Cell 5 — the budget is the transfers': a session that never ends is
    /// deferred seven times in a row, and the eighth check forces through.
    #[test]
    fn a_session_that_stays_is_forced_after_seven_defers() {
        let busy = crate::busy::now(&one_live_session());
        for defers in 0..MAX_CONSECUTIVE_DEFERS {
            assert_eq!(
                periodic_gate(&busy, defers).0,
                DeferDecision::DeferOnce,
                "after {defers} defers: {busy}"
            );
        }
        assert_eq!(
            periodic_gate(&busy, MAX_CONSECUTIVE_DEFERS).0,
            DeferDecision::ForceAfterDefers,
            "{busy}"
        );
    }

    /// Cell 6 — an operator's forced update still proceeds over a live
    /// session, and its warning names the session.
    #[test]
    fn the_forced_updates_warning_names_a_live_session() {
        let busy = crate::busy::now(&one_live_session());
        let warning = forced_update_warning(&busy);
        assert!(
            warning
                .as_deref()
                .is_some_and(|w| w.contains("1 remote-control session")),
            "{warning:?} for {busy}"
        );
        assert_eq!(forced_update_warning(&crate::busy::Busy::IDLE), None);
    }

    /// R5b: a network transition alone rechecks in two minutes, the hour once
    /// live work stands beside it. FR-156 P2b: at the cap it defers again, two
    /// minutes at a time (W7), and an install of the daemon's own in flight
    /// is a wedge the gate waits out like a move. With the switch off, the
    /// rule before P2b: the cap forces over a move, and an install in flight
    /// is no input here (the replaced-binary watch's alone).
    #[test]
    fn a_network_transition_alone_keeps_its_fast_recheck() {
        use crate::busy::Busy;
        let moved = Busy {
            net_transition: true,
            ..Busy::IDLE
        };
        assert_eq!(
            periodic_gate(&moved, 0),
            (DeferDecision::DeferOnce, NET_DEFER_RECHECK)
        );
        assert_eq!(
            periodic_gate(&moved, MAX_CONSECUTIVE_DEFERS),
            (DeferDecision::DeferOnce, NET_DEFER_RECHECK)
        );
        assert_eq!(
            periodic_gate_with(&moved, MAX_CONSECUTIVE_DEFERS, GateRules::AS_BEFORE).0,
            DeferDecision::ForceAfterDefers
        );
        let moved_in_a_session = Busy {
            rc_sessions: 1,
            ..moved
        };
        assert_eq!(
            periodic_gate(&moved_in_a_session, 0),
            (DeferDecision::DeferOnce, TRANSFER_DEFER_RECHECK)
        );
        let installing = Busy {
            install_in_flight: true,
            ..Busy::IDLE
        };
        assert_eq!(
            periodic_gate(&installing, 0),
            (DeferDecision::DeferOnce, NET_DEFER_RECHECK)
        );
        assert_eq!(
            periodic_gate_with(&installing, 0, GateRules::AS_BEFORE).0,
            DeferDecision::Proceed
        );
    }

    // ---- #4245 — the recheck after a long control-socket outage waits too ----
    //
    // The recheck is the timer's cycle run early: `cycle_arm` decides it with
    // `periodic_gate`, on the one defer budget, and only an operator's push
    // takes the forced arm (since FR-156 P2b, with its switch off; on, the
    // push's own arm). Each cell decides from a `Busy` it builds or reads
    // (as the #3429 cells above do), never through the process-wide trigger.

    /// Cell 1 — an outage recheck with a remote-control session in the
    /// daemon's registry: the gate defers it, rechecked in the hour, and no
    /// check runs this cycle.
    #[test]
    fn an_outage_recheck_with_a_live_session_defers_by_the_hour() {
        let busy = crate::busy::now(&one_live_session());
        assert_eq!(busy.rc_sessions, 1, "{busy}");
        assert_eq!(
            cycle_arm(Some(&UpdateAsk::OutageRecheck), &busy, 0, false, false),
            CycleArm::Gated {
                decision: DeferDecision::DeferOnce,
                recheck: TRANSFER_DEFER_RECHECK,
            },
            "{busy}"
        );
    }

    /// Cell 2 — an open SSH connection defers it the same way. One on the
    /// mesh needs no control socket, so it outlives any outage of it. Built,
    /// not opened: the count is the process's, and other cells read it
    /// (`a_live_ssh_connection_defers_the_periodic_update` reads a real one).
    #[test]
    fn an_outage_recheck_with_a_live_ssh_connection_defers() {
        let busy = crate::busy::Busy {
            ssh_connections: 1,
            ..crate::busy::Busy::IDLE
        };
        assert_eq!(
            cycle_arm(Some(&UpdateAsk::OutageRecheck), &busy, 0, false, false),
            CycleArm::Gated {
                decision: DeferDecision::DeferOnce,
                recheck: TRANSFER_DEFER_RECHECK,
            },
            "{busy}"
        );
    }

    /// Cell 3 — with nothing live the recheck proceeds through the gate: the
    /// check runs at once, the fleet-heal the recheck is for.
    #[test]
    fn an_outage_recheck_with_nothing_live_proceeds() {
        let arm = cycle_arm(
            Some(&UpdateAsk::OutageRecheck),
            &crate::busy::Busy::IDLE,
            0,
            false,
            false,
        );
        assert!(
            matches!(
                arm,
                CycleArm::Gated {
                    decision: DeferDecision::Proceed,
                    ..
                }
            ),
            "{arm:?}"
        );
    }

    /// Cell 4 — one budget: timer cycles and outage rechecks, in turn, with a
    /// session that stays, spend the same consecutive-defer count, and a
    /// recheck at [`MAX_CONSECUTIVE_DEFERS`] forces as the timer's would.
    #[test]
    fn an_outage_recheck_at_the_cap_forces_on_the_one_budget() {
        let busy = crate::busy::now(&one_live_session());
        let recheck = UpdateAsk::OutageRecheck;
        let mut defers = 0;
        for cycle in 0..MAX_CONSECUTIVE_DEFERS {
            let ask = (cycle % 2 == 1).then_some(&recheck);
            let arm = cycle_arm(ask, &busy, defers, false, false);
            assert!(
                matches!(
                    arm,
                    CycleArm::Gated {
                        decision: DeferDecision::DeferOnce,
                        ..
                    }
                ),
                "cycle {cycle} ({ask:?}) after {defers} defers: {arm:?} for {busy}"
            );
            defers = arm.defers_after(defers);
        }
        assert_eq!(
            defers, MAX_CONSECUTIVE_DEFERS,
            "each defer counts once, whichever cycle it was"
        );
        let at_cap = cycle_arm(Some(&recheck), &busy, defers, false, false);
        assert_eq!(
            at_cap,
            CycleArm::Gated {
                decision: DeferDecision::ForceAfterDefers,
                recheck: TRANSFER_DEFER_RECHECK,
            },
            "{busy}"
        );
        assert_eq!(
            at_cap.defers_after(defers),
            0,
            "a check the gate let through starts the budget again"
        );
    }

    /// Cell 5 — an operator's push with a session live takes the push's arm
    /// since FR-156 P2b, its pin kept, at the cap too; with P2b's switch off it
    /// takes the forced arm, as before, and its warning names the session.
    /// Either way a push neither spends nor resets the defer budget.
    #[test]
    fn an_operators_push_with_a_live_session_takes_the_push_arm() {
        let busy = crate::busy::now(&one_live_session());
        let push = a_push(Some("agent-v0.4.1"));
        let arm = cycle_arm(
            Some(&UpdateAsk::Operator(push.clone())),
            &busy,
            MAX_CONSECUTIVE_DEFERS,
            false,
            false,
        );
        assert_eq!(arm, CycleArm::Push(push.clone()), "{busy}");
        let off = cycle_arm_with(
            Some(&UpdateAsk::Operator(a_push(None))),
            &busy,
            0,
            false,
            false,
            GateRules::AS_BEFORE,
        );
        let CycleArm::Forced {
            pin: None,
            warning: Some(warning),
        } = &off
        else {
            panic!("{off:?} for {busy}");
        };
        assert!(warning.contains("1 remote-control session"), "{warning}");
        let pinned = cycle_arm_with(
            Some(&UpdateAsk::Operator(push)),
            &busy,
            MAX_CONSECUTIVE_DEFERS,
            false,
            false,
            GateRules::AS_BEFORE,
        );
        assert!(
            matches!(&pinned, CycleArm::Forced { pin: Some(tag), .. } if tag == "agent-v0.4.1"),
            "{pinned:?}"
        );
        for arm in [arm, pinned] {
            assert_eq!(
                arm.defers_after(3),
                3,
                "a push neither spends nor resets the budget"
            );
        }
    }

    /// Cell 6 — the long-outage path in `signaling.rs` asks for the recheck
    /// kind, never the operator kind: `note_ws_up_and_maybe_recheck_update`
    /// calls [`request_update_recheck`], and `request_update_now` is called
    /// once in the signalling loop's code, by the `rc:agent.update` arm. Each
    /// request function puts its own kind on the channel (this thread's).
    #[test]
    fn the_long_outage_path_asks_for_the_recheck_never_the_operator() {
        let src = include_str!("signaling.rs").replace("\r\n", "\n");
        let code = src.split("\nmod tests {").next().unwrap();
        let start = code
            .find("    fn note_ws_up_and_maybe_recheck_update(&self) {\n")
            .expect("the long-outage path");
        let body = &code[start..];
        let body = &body[..body.find("\n    }\n").expect("its end")];
        assert!(
            body.contains("UPDATE_RECHECK_AFTER_DOWN"),
            "not the long-outage path:\n{body}"
        );
        assert!(
            !body.contains("request_update_now"),
            "the long-outage path asks as the operator:\n{body}"
        );
        assert!(
            body.contains("crate::updater::request_update_recheck()"),
            "the long-outage path asks for no recheck:\n{body}"
        );
        assert_eq!(
            code.matches("crate::updater::request_update_now(").count(),
            1,
            "only the rc:agent.update arm asks as the operator"
        );

        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        TRIGGER_HERE.with(|t| *t.borrow_mut() = Some(tx));
        let recheck_sent = request_update_recheck();
        let push_sent = request_update_now(a_push(Some("agent-v0.4.1")));
        TRIGGER_HERE.with(|t| *t.borrow_mut() = None);
        assert!(recheck_sent && push_sent);
        assert_eq!(rx.try_recv().ok(), Some(UpdateAsk::OutageRecheck));
        assert_eq!(
            rx.try_recv().ok(),
            Some(UpdateAsk::Operator(a_push(Some("agent-v0.4.1"))))
        );
    }

    /// Cell 7 — an outage recheck inside the install-storm cooldown is
    /// suppressed, as it was when it took the forced arm, and so is a push
    /// with FR-156 P2b's switch off; neither touches the budget. With the
    /// switch on, a push takes its own arm and waits the install out (W8). The
    /// timer's own cycle never reads the flag: its carve-out is the skipped
    /// first check.
    #[test]
    fn an_outage_recheck_inside_the_install_storm_cooldown_is_suppressed() {
        let live = crate::busy::now(&one_live_session());
        for busy in [crate::busy::Busy::IDLE, live] {
            for (ask, rules) in [
                (UpdateAsk::OutageRecheck, GateRules::ON),
                (UpdateAsk::OutageRecheck, GateRules::AS_BEFORE),
                (UpdateAsk::Operator(a_push(None)), GateRules::AS_BEFORE),
            ] {
                let arm = cycle_arm_with(Some(&ask), &busy, 2, true, false, rules);
                assert_eq!(arm, CycleArm::Cooldown, "{ask:?} with {busy}");
                assert_eq!(arm.defers_after(2), 2, "{ask:?}");
            }
            let push = cycle_arm(
                Some(&UpdateAsk::Operator(a_push(None))),
                &busy,
                2,
                true,
                false,
            );
            assert_eq!(push, CycleArm::Push(a_push(None)), "{busy}");
            assert_eq!(push.defers_after(2), 2);
        }
        assert!(
            matches!(
                cycle_arm(None, &crate::busy::Busy::IDLE, 0, true, false),
                CycleArm::Gated {
                    decision: DeferDecision::Proceed,
                    ..
                }
            ),
            "the timer's cycle is the gate's"
        );
    }

    /// The recheck IS the timer's cycle, run early: outside the cooldown it
    /// takes the timer's arm for every `Busy` and every count. R5b included:
    /// a long outage often ends because the network moved, and a transition
    /// alone defers the recheck two minutes, as it does the timer's cycle.
    /// One carve-out since #4407: where the timer's arm is a defer for live
    /// work beside a network move, a recheck holds once instead; right after
    /// a hold it takes the timer's arm there too.
    #[test]
    fn an_outage_recheck_is_the_timers_cycle_run_early() {
        use crate::busy::Busy;
        let moved = Busy {
            net_transition: true,
            ..Busy::IDLE
        };
        let recheck = UpdateAsk::OutageRecheck;
        for busy in busy_cases() {
            for defers in [0, 1, MAX_CONSECUTIVE_DEFERS - 1, MAX_CONSECUTIVE_DEFERS] {
                let timer = cycle_arm(None, &busy, defers, false, false);
                assert_eq!(
                    cycle_arm(Some(&recheck), &busy, defers, false, true),
                    timer,
                    "{busy} after {defers} defers, right after a hold"
                );
                let held = busy.net_transition && busy.cuttable() && timer == the_hour();
                assert_eq!(
                    cycle_arm(Some(&recheck), &busy, defers, false, false),
                    if held { the_hold() } else { timer },
                    "{busy} after {defers} defers"
                );
            }
        }
        assert_eq!(
            cycle_arm(Some(&UpdateAsk::OutageRecheck), &moved, 0, false, false),
            CycleArm::Gated {
                decision: DeferDecision::DeferOnce,
                recheck: NET_DEFER_RECHECK,
            }
        );
    }

    /// #4245 — the gate's lines say which cycle they decided, and no line
    /// calls a recheck `rc:agent.update`.
    #[test]
    fn the_gate_lines_name_the_outage_recheck() {
        assert_eq!(cycle_name(None), "periodic");
        assert_eq!(
            cycle_name(Some(&UpdateAsk::OutageRecheck)),
            "outage_recheck"
        );
        assert_eq!(
            cycle_name(Some(&UpdateAsk::Operator(a_push(None)))),
            "operator_push"
        );
        assert_eq!(
            UpdateAsk::Operator(a_push(Some("agent-v0.4.1"))).label(),
            "rc:agent.update"
        );
        assert!(!UpdateAsk::OutageRecheck.label().contains("rc:agent.update"));
    }

    // ---- #4407 — the outage recheck holds once for work a network move ended ----
    //
    // A move during a long control-socket outage can end an SSH session on the
    // mesh that the device still counts when the socket comes back: it hears
    // the end only once the mesh carries it. The outage recheck that finds live
    // work beside a move holds once, for `OUTAGE_RECHECK_HOLD`, with no defer
    // counted, and the look after it is the timer's cycle on #3429's rule,
    // deciding from what it reads then. Each cell decides from `Busy` values it
    // builds, as the #4245 cells above do.

    /// What the outage recheck read in #4407's lab case: one SSH connection
    /// (the session the move ended, still open on the device's side), and the
    /// network moved in the last 10 min.
    fn moved_with_a_session() -> crate::busy::Busy {
        crate::busy::Busy {
            ssh_connections: 1,
            net_transition: true,
            ..crate::busy::Busy::IDLE
        }
    }

    /// The `Busy` values the arm cells sweep: nothing, each kind of live work
    /// alone, a move alone, a move beside a session and beside an SSH
    /// connection, and an install in flight.
    fn busy_cases() -> [crate::busy::Busy; 9] {
        use crate::busy::Busy;
        let session = Busy {
            rc_sessions: 1,
            ..Busy::IDLE
        };
        [
            Busy::IDLE,
            session,
            Busy {
                ssh_connections: 1,
                ..Busy::IDLE
            },
            Busy {
                exec_runs: 1,
                ..Busy::IDLE
            },
            Busy {
                work: 1,
                ..Busy::IDLE
            },
            Busy {
                net_transition: true,
                ..Busy::IDLE
            },
            Busy {
                net_transition: true,
                ..session
            },
            moved_with_a_session(),
            Busy {
                install_in_flight: true,
                ..Busy::IDLE
            },
        ]
    }

    /// `run_periodic`'s bookkeeping over a run of cycles outside the
    /// install-storm cooldown, each cycle given by what woke it and the `Busy`
    /// it read: every cycle's arm, with the defer count after it.
    fn cycles(run: &[(Option<UpdateAsk>, crate::busy::Busy)]) -> Vec<(CycleArm, u32)> {
        let (mut defers, mut after_hold) = (0, false);
        run.iter()
            .map(|(ask, busy)| {
                let arm = cycle_arm(ask.as_ref(), busy, defers, false, after_hold);
                after_hold = matches!(arm, CycleArm::Held { .. });
                defers = arm.defers_after(defers);
                (arm, defers)
            })
            .collect()
    }

    /// How long a run of cycles waits in all: each hold's or defer's recheck.
    fn waited(run: &[(CycleArm, u32)]) -> Duration {
        run.iter()
            .map(|(arm, _)| match arm {
                CycleArm::Held { recheck }
                | CycleArm::Gated {
                    decision: DeferDecision::DeferOnce,
                    recheck,
                } => *recheck,
                _ => Duration::ZERO,
            })
            .sum()
    }

    /// The arm of a defer for live work: rechecked in the hour, counted.
    fn the_hour() -> CycleArm {
        CycleArm::Gated {
            decision: DeferDecision::DeferOnce,
            recheck: TRANSFER_DEFER_RECHECK,
        }
    }

    /// The arm of the one hold.
    fn the_hold() -> CycleArm {
        CycleArm::Held {
            recheck: OUTAGE_RECHECK_HOLD,
        }
    }

    /// RED first (#4407): the outage recheck finds an SSH session beside a
    /// network move. Before #4407 it deferred by the hour and counted the
    /// defer. It holds once: no check, a look again after
    /// [`OUTAGE_RECHECK_HOLD`], and the count as it was.
    #[test]
    fn an_outage_recheck_with_a_session_beside_a_move_holds_once_uncounted() {
        let busy = moved_with_a_session();
        let arm = cycle_arm(Some(&UpdateAsk::OutageRecheck), &busy, 0, false, false);
        assert_eq!(arm, the_hold(), "{busy}");
        assert_eq!(arm.defers_after(0), 0, "the hold counted a defer");
        assert_eq!(arm.defers_after(3), 3, "the hold reset the count");
    }

    /// Criterion 1 (#4407): the session the move ended is gone by the look.
    /// The hold is the move's own window, and the move came before the
    /// recheck, so the look is the first check after that window, and it
    /// checks, as a recheck with no session does once R5b's window has passed.
    /// Had the network moved again meanwhile, the look takes R5b's 2-minute
    /// recheck as the timer's cycle does, and the check after it proceeds.
    #[test]
    fn the_look_after_the_hold_checks_once_the_ended_session_is_gone() {
        use crate::busy::Busy;
        const {
            assert!(OUTAGE_RECHECK_HOLD.as_secs() >= NET_TRANSITION_WINDOW.as_secs());
            assert!(OUTAGE_RECHECK_HOLD.as_secs() < TRANSFER_DEFER_RECHECK.as_secs());
        }
        let recheck = Some(UpdateAsk::OutageRecheck);
        let run = cycles(&[
            (recheck.clone(), moved_with_a_session()),
            (None, Busy::IDLE),
        ]);
        assert_eq!(run[0], (the_hold(), 0));
        assert_eq!(
            waited(&run[..1]),
            OUTAGE_RECHECK_HOLD,
            "the look comes after the hold, not the hour"
        );
        assert!(
            matches!(
                run[1],
                (
                    CycleArm::Gated {
                        decision: DeferDecision::Proceed,
                        ..
                    },
                    0
                )
            ),
            "the look does not check: {:?}",
            run[1]
        );

        let moved_again = Busy {
            net_transition: true,
            ..Busy::IDLE
        };
        let run = cycles(&[
            (recheck, moved_with_a_session()),
            (None, moved_again),
            (None, Busy::IDLE),
        ]);
        assert_eq!(
            run[1],
            (
                CycleArm::Gated {
                    decision: DeferDecision::DeferOnce,
                    recheck: NET_DEFER_RECHECK,
                },
                1
            )
        );
        assert!(
            matches!(
                run[2].0,
                CycleArm::Gated {
                    decision: DeferDecision::Proceed,
                    ..
                }
            ),
            "{:?}",
            run[2]
        );
    }

    /// Criterion 2 (#4407): a session that stays live across the recheck. The
    /// hold counts nothing; the look reads the session and defers by the hour,
    /// counted, as the recheck did before #4407. The force still takes seven
    /// counted defers in a row, so it comes one hold later than before, never
    /// sooner. At the cap the recheck never holds: beside a move it defers
    /// again, two minutes on, since FR-156 P2b (the cap no longer forces over
    /// a move, W7), and with P2b's switch off it forces at once, as before.
    #[test]
    fn a_live_session_keeps_the_hour_and_the_count_so_the_force_comes_no_sooner() {
        let cap = MAX_CONSECUTIVE_DEFERS as usize;
        let still_live = crate::busy::Busy {
            ssh_connections: 1,
            ..crate::busy::Busy::IDLE
        };
        let mut run = vec![(Some(UpdateAsk::OutageRecheck), moved_with_a_session())];
        run.extend(std::iter::repeat_n((None, still_live), cap + 1));
        let run = cycles(&run);
        assert_eq!(run[0], (the_hold(), 0));
        for (n, cycle) in run[1..=cap].iter().enumerate() {
            assert_eq!(*cycle, (the_hour(), n as u32 + 1), "look {n}");
        }
        assert!(
            matches!(
                run[cap + 1].0,
                CycleArm::Gated {
                    decision: DeferDecision::ForceAfterDefers,
                    ..
                }
            ),
            "{:?}",
            run[cap + 1]
        );
        // Before #4407 the recheck was the first of the seven counted defers,
        // and the force came seven hours after it.
        assert_eq!(
            waited(&run[..=cap]),
            OUTAGE_RECHECK_HOLD + MAX_CONSECUTIVE_DEFERS * TRANSFER_DEFER_RECHECK
        );
        assert_eq!(
            cycle_arm(
                Some(&UpdateAsk::OutageRecheck),
                &moved_with_a_session(),
                MAX_CONSECUTIVE_DEFERS,
                false,
                false,
            ),
            CycleArm::Gated {
                decision: DeferDecision::DeferOnce,
                recheck: NET_DEFER_RECHECK,
            },
            "at the cap"
        );
        assert_eq!(
            cycle_arm_with(
                Some(&UpdateAsk::OutageRecheck),
                &moved_with_a_session(),
                MAX_CONSECUTIVE_DEFERS,
                false,
                false,
                GateRules::AS_BEFORE,
            ),
            CycleArm::Gated {
                decision: DeferDecision::ForceAfterDefers,
                recheck: TRANSFER_DEFER_RECHECK,
            },
            "at the cap, the switch off"
        );
    }

    /// Criterion 3 (#4407): one hold per recheck, and then today's rule, so no
    /// short recheck repeats. An outage recheck right after a hold defers by
    /// the hour and counts; the look, still reading a session beside a move,
    /// takes the hour too, since the timer's cycle never holds; and a later
    /// recheck, after another long outage, may hold once again.
    #[test]
    fn after_one_hold_the_rule_is_todays() {
        let busy = moved_with_a_session();
        let recheck = Some(UpdateAsk::OutageRecheck);
        assert_eq!(
            cycle_arm(recheck.as_ref(), &busy, 0, false, true),
            the_hour(),
            "a second hold in a row"
        );
        let run = cycles(&[
            (recheck.clone(), busy),
            (recheck.clone(), busy),
            (None, busy),
            (recheck, busy),
        ]);
        assert_eq!(
            run,
            vec![
                (the_hold(), 0),
                (the_hour(), 1),
                (the_hour(), 2),
                (the_hold(), 2)
            ]
        );
    }

    /// Criterion 4 (#4407): only the outage recheck holds. The timer's cycle,
    /// an operator's push and an ask inside the install-storm cooldown never
    /// do, for every `Busy`, every count, either side of a hold, and either
    /// way FR-156 P2b's switch reads: a push takes its own arm with the switch
    /// on, in the cooldown too, and the arms it took before #4407 with it off.
    #[test]
    fn the_timer_a_push_and_the_cooldown_never_hold() {
        let push = UpdateAsk::Operator(a_push(None));
        for busy in busy_cases() {
            for defers in [0, 1, MAX_CONSECUTIVE_DEFERS - 1, MAX_CONSECUTIVE_DEFERS] {
                for after_hold in [false, true] {
                    for rules in [GateRules::ON, GateRules::AS_BEFORE] {
                        let at = format!(
                            "{busy} after {defers} defers, after a hold: {after_hold}, {rules:?}"
                        );
                        let (decision, recheck) = periodic_gate_with(&busy, defers, rules);
                        assert_eq!(
                            cycle_arm_with(None, &busy, defers, false, after_hold, rules),
                            CycleArm::Gated { decision, recheck },
                            "the timer, {at}"
                        );
                        let pushed = if rules.waits {
                            CycleArm::Push(a_push(None))
                        } else {
                            CycleArm::Forced {
                                pin: None,
                                warning: forced_update_warning(&busy),
                            }
                        };
                        assert_eq!(
                            cycle_arm_with(Some(&push), &busy, defers, false, after_hold, rules),
                            pushed,
                            "a push, {at}"
                        );
                        assert_eq!(
                            cycle_arm_with(
                                Some(&UpdateAsk::OutageRecheck),
                                &busy,
                                defers,
                                true,
                                after_hold,
                                rules
                            ),
                            CycleArm::Cooldown,
                            "a recheck in the cooldown, {at}"
                        );
                        let in_cooldown = if rules.waits {
                            CycleArm::Push(a_push(None))
                        } else {
                            CycleArm::Cooldown
                        };
                        assert_eq!(
                            cycle_arm_with(Some(&push), &busy, defers, true, after_hold, rules),
                            in_cooldown,
                            "a push in the cooldown, {at}"
                        );
                    }
                }
            }
        }
    }

    /// FR-156 U1 — #4407's lab case with proven liveness: the move ended the
    /// session, its client is silent, and the connection is still open on the
    /// device's side. Once its client was last heard more than 90 s ago it is
    /// no live work, so the outage recheck beside the move does not hold: it
    /// takes the transition's own 2-minute recheck, as with no session.
    #[tokio::test(start_paused = true)]
    async fn an_outage_recheck_beside_a_move_with_a_silent_connection_never_holds() {
        use tunnel_core::liveness::{Clock, LiveList};
        let open = LiveList::new();
        let _ended_by_the_move = open.join(Clock::tokio());
        tokio::time::advance(Duration::from_secs(91)).await;
        let busy = crate::busy::Busy {
            ssh_connections: crate::busy::ssh_counted(&open, true),
            net_transition: true,
            ..crate::busy::Busy::IDLE
        };
        assert_eq!(
            cycle_arm(Some(&UpdateAsk::OutageRecheck), &busy, 0, false, false),
            CycleArm::Gated {
                decision: DeferDecision::DeferOnce,
                recheck: NET_DEFER_RECHECK,
            },
            "{busy}"
        );
    }

    // ---- FR-156 P2b — an operator's push waits for live work until its deadline ----
    //
    // The pure pieces the loop's push arm is made of: `push_step` at each look
    // and after the download, `take_push` for the one pending push, `Push`'s
    // deadline on the host clock, `WedgeClock` for D6's backstop, the gate's
    // rules, the report's words and the verb. Each cell decides from a `Busy`
    // it builds, never through the process-wide trigger.

    /// A remote-control session: work a restart cuts.
    fn busy_in_a_session() -> crate::busy::Busy {
        crate::busy::Busy {
            rc_sessions: 1,
            ..crate::busy::Busy::IDLE
        }
    }

    /// A move of the control path in the last 10 min, alone.
    fn busy_moved() -> crate::busy::Busy {
        crate::busy::Busy {
            net_transition: true,
            ..crate::busy::Busy::IDLE
        }
    }

    /// An install of the daemon's own in flight, alone.
    fn busy_installing() -> crate::busy::Busy {
        crate::busy::Busy {
            install_in_flight: true,
            ..crate::busy::Busy::IDLE
        }
    }

    /// FR-156 P2b — a frame with no number reads as 900 s (Decision 12), a
    /// number over the periodic budget as 7 h, and an id the report would not
    /// repeat as none.
    #[test]
    fn a_push_frame_with_no_number_waits_900_s_and_never_past_7_h() {
        let at = |deadline_secs, push_id: &str| {
            Push::from_frame_at(None, deadline_secs, Some(push_id.into()), 5_000, 1_000)
        };
        assert_eq!(at(None, "a1").deadline, Duration::from_secs(900));
        assert_eq!(at(Some(0), "a1").deadline, Duration::ZERO);
        assert_eq!(at(Some(30_000), "a1").deadline, Duration::from_secs(25_200));
        assert_eq!(PUSH_DEADLINE_MAX, Duration::from_secs(25_200));
        assert_eq!(at(Some(600), "a1").until_unix, 1_600);
        assert_eq!(
            at(Some(600), "65f0c2d4e1b3a79f00a1b2c3").push_id.as_deref(),
            Some("65f0c2d4e1b3a79f00a1b2c3")
        );
        for refused in ["", "<b>", "a/b", "a b", &"x".repeat(65)] {
            assert_eq!(at(Some(600), refused).push_id, None, "{refused:?}");
        }
        let push = at(Some(600), "a1");
        assert!(!push.past_deadline(5_000 + 599_999));
        assert!(push.past_deadline(5_000 + 600_000));
        assert_eq!(bare_version("agent-v0.4.243"), "0.4.243");
        assert_eq!(bare_version("v0.4.243"), "0.4.243");
        assert_eq!(bare_version("0.4.243"), "0.4.243");
    }

    /// FR-156 W1 — a push with nothing live installs at once, with no warning.
    /// A guard: today's push does the same.
    #[test]
    fn a_push_with_nothing_live_installs_at_once() {
        assert_eq!(
            push_step(&crate::busy::Busy::IDLE, false, false),
            PushStep::Install {
                warning: None,
                backstop: false
            }
        );
    }

    /// FR-156 W2 — a push waits while a session is live, and looks again in
    /// 60 s; the first look that finds the session ended installs, with no
    /// warning.
    #[test]
    fn a_push_waits_for_live_work_and_installs_when_it_ends() {
        assert_eq!(PUSH_LOOK, Duration::from_secs(60));
        assert_eq!(
            push_step(&busy_in_a_session(), false, false),
            PushStep::Wait { bounded: true },
            "a session before the deadline"
        );
        assert_eq!(
            push_step(&crate::busy::Busy::IDLE, false, false),
            PushStep::Install {
                warning: None,
                backstop: false
            },
            "the session ended"
        );
    }

    /// FR-156 W3 — before its deadline a push waits for the session; at it, it
    /// installs over the session with the warning that names it. No notice
    /// comes before it until P3 (N1).
    #[test]
    fn a_push_at_its_deadline_installs_with_the_warning() {
        let busy = busy_in_a_session();
        let push = Push::from_frame_at(None, Some(300), Some("p3".into()), 0, 0);
        assert_eq!(
            push_step(&busy, push.past_deadline(299_999), false),
            PushStep::Wait { bounded: true },
            "a millisecond before its deadline"
        );
        assert_eq!(
            push_step(&busy, push.past_deadline(300_000), false),
            PushStep::Install {
                warning: Some(
                    "forced update proceeding despite: 1 remote-control session(s)".into()
                ),
                backstop: false,
            },
            "at its deadline"
        );
    }

    /// FR-156 W4 — every push waits out a wedge, "now" included: a deadline of
    /// 0 beside a move, and a passed deadline beside an install in flight.
    #[test]
    fn every_push_waits_out_a_wedge_now_included() {
        let now = Push::from_frame_at(None, Some(0), Some("p4".into()), 0, 0);
        assert!(now.past_deadline(0), "0 is now");
        assert_eq!(
            push_step(&busy_moved(), now.past_deadline(0), false),
            PushStep::Wait { bounded: false },
            "now, beside a move"
        );
        let passed = Push::from_frame_at(None, Some(900), Some("p4".into()), 0, 0);
        let installing_in_a_session = crate::busy::Busy {
            rc_sessions: 1,
            ..busy_installing()
        };
        assert_eq!(
            push_step(
                &installing_in_a_session,
                passed.past_deadline(900_001),
                false
            ),
            PushStep::Wait { bounded: false },
            "a passed deadline, beside an install in flight"
        );
    }

    /// FR-156 W5 — a later push replaces the pending one, its deadline and its
    /// pin with it, and looks at the feed again.
    #[tokio::test]
    async fn a_later_push_replaces_the_pending_one() {
        let mut pending = None;
        let first = Push::from_frame_at(
            Some("agent-v0.4.1".into()),
            Some(3600),
            Some("first".into()),
            0,
            0,
        );
        let later = Push::from_frame_at(None, Some(60), Some("later".into()), 5_000, 5);
        let mut early = EarlyLooks::default();
        assert_eq!(take_push(&mut pending, &mut early, first.clone()), None);
        assert_eq!(
            take_push(&mut pending, &mut early, later.clone()),
            Some(first),
            "the first push is not the one replaced"
        );
        let kept = pending.expect("a push is pending");
        assert_eq!(kept.push, later);
        assert_eq!(kept.push.pin, None);
        assert_eq!(kept.push.deadline, Duration::from_secs(60));
        assert!(
            kept.release.is_none(),
            "the later push looks at the feed again"
        );
    }

    /// FR-156 W6 — the budgets stay apart. A push's arm leaves the periodic
    /// count as it was (a guard: today's forced arm does too), and the timer's
    /// cap installs first when it comes first: at the cap the timer forces over
    /// the session while the push, an hour from its deadline, still waits.
    #[test]
    fn a_push_leaves_the_periodic_budget_alone() {
        let busy = busy_in_a_session();
        let push = UpdateAsk::Operator(a_push(None));
        for defers in [0, 3, MAX_CONSECUTIVE_DEFERS] {
            let arm = cycle_arm(Some(&push), &busy, defers, false, false);
            assert_eq!(arm.defers_after(defers), defers, "{arm:?}");
        }
        assert_eq!(
            cycle_arm(None, &busy, MAX_CONSECUTIVE_DEFERS, false, false),
            CycleArm::Gated {
                decision: DeferDecision::ForceAfterDefers,
                recheck: TRANSFER_DEFER_RECHECK,
            },
            "the timer at its cap"
        );
        let waiting = Push::from_frame_at(None, Some(7200), Some("p6".into()), 0, 0);
        assert_eq!(
            push_step(&busy, waiting.past_deadline(3_600_000), false),
            PushStep::Wait { bounded: true },
            "the push, an hour from its deadline"
        );
    }

    /// FR-156 W7 — the cap never forces over a wedge. `decide_defer(0, true, 7)`
    /// defers; at the cap a move, or an install in flight, defers again with
    /// the 2-minute recheck, live work counted or not. Live work alone is still
    /// forced at the cap.
    #[test]
    fn the_cap_never_forces_over_a_wedge() {
        assert_eq!(MAX_CONSECUTIVE_DEFERS, 7);
        assert_eq!(decide_defer(0, true, 7), DeferDecision::DeferOnce);
        assert_eq!(decide_defer(9, true, 57), DeferDecision::DeferOnce);
        assert_eq!(decide_defer(1, false, 7), DeferDecision::ForceAfterDefers);
        let mut wedges = Vec::new();
        for wedge in [busy_moved(), busy_installing()] {
            wedges.push(wedge);
            wedges.push(crate::busy::Busy {
                rc_sessions: 1,
                ..wedge
            });
        }
        for busy in wedges {
            assert_eq!(
                periodic_gate(&busy, MAX_CONSECUTIVE_DEFERS),
                (DeferDecision::DeferOnce, NET_DEFER_RECHECK),
                "at the cap: {busy}"
            );
        }
        assert_eq!(
            periodic_gate(&busy_in_a_session(), MAX_CONSECUTIVE_DEFERS).0,
            DeferDecision::ForceAfterDefers
        );
    }

    /// FR-156 W8 — a push inside the install cooldown is no longer dropped. The
    /// install the cooldown guards is in flight, a wedge, so the push waits it
    /// out and then runs. A marker 3 min old is inside both windows.
    #[test]
    fn a_push_in_the_cooldown_waits_it_out() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("update-attempt");
        std::fs::write(&marker, "x").unwrap();
        let three_min_ago = std::time::SystemTime::now() - Duration::from_secs(180);
        std::fs::File::options()
            .write(true)
            .open(&marker)
            .unwrap()
            .set_modified(three_min_ago)
            .unwrap();
        assert!(recent_update_attempt_at(&marker, STARTUP_UPDATE_COOLDOWN));
        assert!(recent_update_attempt_at(&marker, UPDATE_STOP_WINDOW));
        let push = UpdateAsk::Operator(a_push(None));
        assert_ne!(
            cycle_arm(Some(&push), &busy_installing(), 0, true, false),
            CycleArm::Cooldown,
            "the push was dropped in the cooldown"
        );
        assert_eq!(
            push_step(&busy_installing(), false, false),
            PushStep::Wait { bounded: false },
            "the install in flight"
        );
        assert_eq!(
            push_step(&crate::busy::Busy::IDLE, false, false),
            PushStep::Install {
                warning: None,
                backstop: false
            },
            "then it runs"
        );
    }

    /// FR-156 W15 — the gate is read again after the download: a session that
    /// started during it is waited for, and so is a move, at the deadline too.
    #[test]
    fn a_push_reads_the_gate_again_after_its_download() {
        assert_eq!(
            push_step(&busy_in_a_session(), false, false),
            PushStep::Wait { bounded: true },
            "a session that started during the download"
        );
        assert_eq!(
            push_step(&busy_moved(), true, false),
            PushStep::Wait { bounded: false },
            "a move during the download, the deadline passed"
        );
    }

    /// FR-156 W16 — `update-wait` is said only where this daemon installs
    /// itself, with the switch on and auto-update on: Windows and a Linux
    /// system daemon. Not a Mac, a per-user Linux daemon under its helper, one
    /// waiting for a helper, or with the switch off.
    #[test]
    fn update_wait_is_advertised_only_where_the_daemon_installs_itself() {
        assert!(
            update_wait_verb(true, true, InstallPath::Itself),
            "this daemon installs"
        );
        assert!(!update_wait_verb(true, true, InstallPath::Helper));
        assert!(!update_wait_verb(true, true, InstallPath::Nowhere));
        assert!(
            !update_wait_verb(false, true, InstallPath::Itself),
            "the switch off"
        );
        assert!(
            !update_wait_verb(true, false, InstallPath::Itself),
            "auto-update off"
        );
        if cfg!(target_os = "macos") {
            assert_eq!(install_path(), InstallPath::Helper);
        } else if cfg!(windows) {
            assert_eq!(install_path(), InstallPath::Itself);
        }
        #[cfg(target_os = "linux")]
        {
            let path = |owner: UpdateOwner, helper_switch: bool, can_install: bool| {
                LinuxOwner {
                    owner,
                    helper_switch,
                    can_install,
                }
                .path()
            };
            let link =
                || PathBuf::from("/etc/systemd/system/paths.target.wants/roomler-update.path");
            assert_eq!(
                path(UpdateOwner::InProcess("root"), true, true),
                InstallPath::Itself
            );
            assert_eq!(
                path(UpdateOwner::InProcessBesideHelper(link()), true, true),
                InstallPath::Itself
            );
            assert_eq!(
                path(UpdateOwner::Helper(link()), true, false),
                InstallPath::Helper
            );
            assert_eq!(
                path(UpdateOwner::InProcess("no helper"), true, false),
                InstallPath::Nowhere
            );
            assert_eq!(
                path(UpdateOwner::InProcess("FR-96's switch"), false, false),
                InstallPath::Itself
            );
        }
        let mut rpc = vec!["exec".to_string()];
        apply_update_wait_verb(&mut rpc, true);
        apply_update_wait_verb(&mut rpc, true);
        assert_eq!(rpc, ["exec", "update-wait"]);
        apply_update_wait_verb(&mut rpc, false);
        assert_eq!(rpc, ["exec"]);
    }

    /// FR-156 W18 — a push's deadline runs on the host clock, which counts the
    /// time the host slept: a device that slept past its deadline reads it as
    /// passed at its next look, and installs over the session. The cell runs
    /// on a paused test clock; the loop's is `Clock::Host`.
    #[tokio::test(start_paused = true)]
    async fn a_push_deadline_runs_on_the_host_clock() {
        assert!(matches!(PUSH_CLOCK, tunnel_core::liveness::Clock::Host));
        let clock = tunnel_core::liveness::Clock::tokio();
        let push = Push::from_frame_at(None, Some(900), Some("p18".into()), clock.now_ms(), 0);
        let busy = busy_in_a_session();
        assert_eq!(
            push_step(&busy, push.past_deadline(clock.now_ms()), false),
            PushStep::Wait { bounded: true },
            "at its arrival"
        );
        tokio::time::advance(Duration::from_secs(3 * 3600)).await;
        assert!(
            push.past_deadline(clock.now_ms()),
            "slept past its deadline"
        );
        assert!(matches!(
            push_step(&busy, push.past_deadline(clock.now_ms()), false),
            PushStep::Install {
                warning: Some(_),
                backstop: false
            }
        ));
    }

    /// FR-156 W19 — a push the device drops is answered. On the primary, a push
    /// the updater did not take (auto-update off, or its queue full) reads
    /// dropped. A secondary drops it as before and says no word, and a push the
    /// updater took is its loop's to answer.
    #[test]
    fn a_push_the_device_drops_is_reported() {
        use roomler_ai_remote_control::models::UpdateWaitWord;
        let push = Push::from_frame_at(None, Some(900), Some("p19".into()), 0, 0);
        let dropped = arrival_report(true, false, &push).expect("the primary answers the push");
        assert_eq!(dropped.push_id, "p19");
        assert_eq!(dropped.state, UpdateWaitWord::DROPPED);
        assert_eq!(arrival_report(false, false, &push), None, "a secondary");
        assert_eq!(arrival_report(true, true, &push), None, "a push taken");
        let unnamed = Push::from_frame_at(None, Some(900), None, 0, 0);
        assert_eq!(
            arrival_report(true, false, &unnamed),
            None,
            "no id to answer"
        );
    }

    /// FR-156 K2b — `ROOMLERD_UPDATE_DEADLINE=0`: a push takes today's forced
    /// arm, a push in the cooldown is suppressed as today, the cap forces over a
    /// move, an install in flight is no input to the periodic gate, and the
    /// daemon says no `update-wait`. Green on the seam by design.
    #[test]
    fn the_deadline_switch_off_keeps_todays_push_and_cap() {
        let off = GateRules::AS_BEFORE;
        let busy = moved_with_a_session();
        let pinned = UpdateAsk::Operator(a_push(Some("agent-v0.4.1")));
        assert_eq!(
            cycle_arm_with(Some(&pinned), &busy, 0, false, false, off),
            CycleArm::Forced {
                pin: Some("agent-v0.4.1".into()),
                warning: forced_update_warning(&busy),
            }
        );
        assert_eq!(
            cycle_arm_with(Some(&pinned), &busy, 0, true, false, off),
            CycleArm::Cooldown
        );
        assert_eq!(
            periodic_gate_with(&busy_moved(), MAX_CONSECUTIVE_DEFERS, off).0,
            DeferDecision::ForceAfterDefers
        );
        assert_eq!(
            periodic_gate_with(&busy, MAX_CONSECUTIVE_DEFERS, off),
            (DeferDecision::ForceAfterDefers, TRANSFER_DEFER_RECHECK)
        );
        assert_eq!(
            periodic_gate_with(&busy_installing(), 0, off).0,
            DeferDecision::Proceed
        );
        assert!(!update_wait_verb(false, true, InstallPath::Itself));
        assert_eq!(
            format!("ROOMLERD_{}", tunnel_core::env::UPDATE_DEADLINE),
            "ROOMLERD_UPDATE_DEADLINE"
        );
        assert!(!tunnel_core::env::flag_value(Some("0"), true));
        assert!(tunnel_core::env::flag_value(None, true), "on by default");
    }

    /// FR-156 D6's backstop — after a day of wedge, at the first look whose
    /// control path has been still for 120 s, the push and the cap install
    /// over it with the warning. A minute short of the day, or a move in the
    /// last 120 s, still waits, and a look that reads no wedge starts the day
    /// again.
    #[test]
    fn a_day_of_wedge_meets_the_backstop() {
        let day = u64::try_from(WEDGE_BACKSTOP.as_millis()).unwrap();
        let mut wedge = WedgeClock::default();
        wedge.note(true, 1_000);
        wedge.note(true, 1_000 + day / 2);
        assert!(
            !wedge.due(1_000 + day - 60_000, true),
            "a minute short of a day"
        );
        assert!(
            !wedge.due(1_000 + day, false),
            "the control path moved in the last 120 s"
        );
        assert!(
            wedge.due(1_000 + day, true),
            "a day, and a still control path"
        );
        let mut ended = wedge;
        ended.note(false, 1_000 + day / 2 + 1);
        ended.note(true, 1_000 + day);
        assert!(
            !ended.due(1_000 + day + 1, true),
            "a look with no wedge starts the day again"
        );
        let busy = moved_with_a_session();
        assert_eq!(
            push_step(&busy, false, true),
            PushStep::Install {
                warning: forced_update_warning(&busy),
                backstop: true
            }
        );
        let backstop = GateRules {
            waits: true,
            backstop: true,
        };
        assert_eq!(
            periodic_gate_with(&busy, MAX_CONSECUTIVE_DEFERS, backstop).0,
            DeferDecision::ForceAfterDefers
        );
        assert_eq!(BACKSTOP_QUIET, NET_DEFER_RECHECK);
    }

    /// FR-156 P2b — the push an install ran for is kept beside the marker, and
    /// the next start answers it `done` when it runs the version the push
    /// installed, within the hour. Another version, an older record, a record
    /// too large to be one, or none, says nothing.
    #[test]
    fn a_push_the_install_ran_for_is_answered_done_by_the_next_start() {
        use roomler_ai_remote_control::models::UpdateWaitWord;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update-push");
        let record = PushRecord {
            push_id: "p-done".into(),
            version: "0.4.243".into(),
            at_unix: 1_795_000_000,
        };
        record_push_at(&path, &record);
        let read = read_push_record_at(&path);
        assert_eq!(read.as_ref(), Some(&record));
        let fresh = |now| read.as_ref().filter(|r| r.is_fresh(now));
        let done =
            done_word(fresh(1_795_000_060), "0.4.243").expect("the start that runs it says done");
        assert_eq!(done.push_id, "p-done");
        assert_eq!(done.state, UpdateWaitWord::DONE);
        assert_eq!(done.version.as_deref(), Some("0.4.243"));
        assert_eq!(done_word(fresh(1_795_000_060), "0.4.242"), None);
        assert_eq!(fresh(1_795_000_000 + 3_601), None);
        assert_eq!(done_word(None, "0.4.243"), None);
        std::fs::write(&path, vec![b' '; 4096]).unwrap();
        assert_eq!(read_push_record_at(&path), None, "an oversized record");
    }

    // ---- #1755, #3509 — a check that failed in passing looks again early ----

    /// The steps of an update that is put off climb 5 → 15 → 60 min and then fall back
    /// to the periodic interval, and are never longer than the interval.
    #[test]
    fn transport_retry_climbs_then_falls_back_to_the_interval() {
        let four_h = Duration::from_secs(4 * 3600);
        assert_eq!(transport_retry_after(1, four_h), Duration::from_secs(300));
        assert_eq!(transport_retry_after(2, four_h), Duration::from_secs(900));
        assert_eq!(transport_retry_after(3, four_h), Duration::from_secs(3600));
        assert_eq!(transport_retry_after(4, four_h), four_h);
        assert_eq!(transport_retry_after(40, four_h), four_h);
        let ten_min = Duration::from_secs(600);
        assert_eq!(
            transport_retry_after(2, ten_min),
            ten_min,
            "never longer than the interval"
        );
    }

    /// `minutes`, which may be a part of one.
    fn mins(minutes: f64) -> Duration {
        Duration::from_secs_f64(minutes * 60.0)
    }

    /// The field bug: a failure at boot cost the full interval. Only a failure that
    /// passes looks again early; a verdict or a success keeps the cadence and ends the
    /// row, so a bad release is never hammered.
    #[test]
    fn only_a_failure_that_passes_looks_again_early() {
        let mut early = EarlyLooks::default();
        let unreachable = CheckOutcome::Unreachable("download: operation timed out".into());
        let look = |early: &mut EarlyLooks, step: f64| {
            let after = recheck_after(&unreachable, early, CHECK_INTERVAL).expect("a look");
            assert!(
                (mins(step)..=mins(step * 1.5)).contains(&after),
                "{step}: {after:?}"
            );
        };
        look(&mut early, 5.0);
        look(&mut early, 15.0);
        assert_eq!(early.failures, 2);

        let verdict = CheckOutcome::Skipped("no installer asset for this platform".into());
        assert_eq!(recheck_after(&verdict, &mut early, CHECK_INTERVAL), None);
        assert_eq!(early, EarlyLooks::default(), "a verdict ends the row");
        look(&mut early, 5.0);
        let up = CheckOutcome::UpToDate {
            current: "0.4.110".into(),
            latest: "agent-v0.4.110".into(),
        };
        assert_eq!(recheck_after(&up, &mut early, CHECK_INTERVAL), None);
        assert_eq!(early, EarlyLooks::default());
    }

    /// #3509 — a fault that stays: three early looks, whatever was drawn, and then the
    /// interval, without a new row at each check that fails there. All of it is within
    /// [`RETRY_WITHIN`].
    #[test]
    fn the_early_looks_end_and_do_not_begin_again() {
        for (spread, waits) in [(0.0, [5.0, 15.0, 60.0]), (1.0, [7.5, 22.5, 90.0])] {
            let mut early = EarlyLooks {
                pin: Some("agent-v99.0.1".into()),
                ..Default::default()
            };
            let mut one = || early.one_more(mins(0.5), spread, CHECK_INTERVAL);
            assert_eq!([one(), one(), one()], waits.map(|m| Some(mins(m))));
            assert_eq!([one(), one(), one(), one()], [None; 4], "the interval");
            assert_eq!(early.pin, None, "and then for the newest release");
        }
        let mut early = EarlyLooks::default();
        let ten = mins(10.0);
        assert_eq!(early.one_more(Duration::ZERO, 1.0, ten), Some(mins(7.5)));
        assert_eq!(
            early.one_more(Duration::ZERO, 1.0, ten),
            Some(ten),
            "never longer than the interval"
        );
    }

    /// #3509 — the time is a limit of its own: where each check hangs for as long as it
    /// can, the third look would end past it and is not taken. A check in which the
    /// computer slept for a night counts as one that hung (#1755's laptop).
    #[test]
    fn checks_that_hang_use_up_the_time_of_the_early_looks() {
        for took in [CHECK_AT_MOST, mins(9.0 * 60.0)] {
            let mut early = EarlyLooks::default();
            let mut one = || early.one_more(took, 1.0, CHECK_INTERVAL);
            assert_eq!(
                [one(), one(), one()],
                [Some(mins(7.5)), Some(mins(22.5)), None],
                "{took:?}"
            );
        }
        let mut asleep_once = EarlyLooks::default();
        let mut one = |took| asleep_once.one_more(took, 1.0, CHECK_INTERVAL);
        let looks = [one(mins(9.0 * 60.0)), one(mins(0.1)), one(mins(0.1))];
        assert_eq!(looks, [7.5, 22.5, 90.0].map(|m| Some(mins(m))));
    }

    /// #3509 — two devices that met one fault in the same minute do not come back in the
    /// same second, and a check's second request is spread too.
    #[test]
    fn the_looks_and_the_second_requests_are_spread() {
        let unreachable = CheckOutcome::Unreachable("a 504".into());
        let looks: std::collections::HashSet<_> = (0..50)
            .map(|_| recheck_after(&unreachable, &mut EarlyLooks::default(), CHECK_INTERVAL))
            .collect();
        assert!(looks.len() > 40, "{looks:?}");
        let seconds: Vec<_> = (0..500).map(|_| before_the_second_request()).collect();
        let (least, most) = (seconds.iter().min().unwrap(), seconds.iter().max().unwrap());
        assert!(*least >= Duration::from_secs(2) && *most <= Duration::from_secs(6));
        assert!(
            *most - *least > Duration::from_secs(3),
            "{least:?} {most:?}"
        );
    }

    /// In place of a status: the connection closes without an answer.
    const NO_ANSWER: &str = "no answer";
    /// In place of a status: a 200 whose body is a byte short of what it announced.
    const CUT: &str = "cut";

    /// A release host on 127.0.0.1: `answer` says for a request's path the status, more
    /// headers, and the body. What was asked is kept.
    struct ReleaseHost {
        origin: String,
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl ReleaseHost {
        async fn start(
            answer: impl Fn(&str) -> (&'static str, &'static str, Vec<u8>) + Send + 'static,
        ) -> Self {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let log = seen.clone();
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = head.split(' ').nth(1).unwrap_or_default().to_string();
                    let (status, more, body) = answer(&path);
                    log.lock().unwrap().push(path);
                    let (status, length) = match status {
                        NO_ANSWER => continue,
                        CUT => ("200 OK", body.len() + 1),
                        status => (status, body.len()),
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\n{more}content-length: {length}\r\nconnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                    let _ = sock.shutdown().await;
                }
            });
            Self { origin, seen }
        }

        fn asked(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }

        /// The asset at `/file`, with `digest`.
        fn asset(&self, digest: &str) -> GithubAsset {
            GithubAsset {
                name: "roomlerd-0.4.999-x86_64-unknown-linux-gnu.deb".into(),
                browser_download_url: format!("{}/file", self.origin),
                size: 0,
                digest: Some(format!("sha256:{digest}")),
            }
        }
    }

    /// Bytes that are large enough for an installer, and their digest.
    fn a_file() -> (Vec<u8>, String) {
        use sha2::{Digest, Sha256};
        let file = vec![7u8; MIN_INSTALLER_BYTES];
        let digest = hex::encode(Sha256::digest(&file));
        (file, digest)
    }

    /// #3509 — what each status of the release host leads to. A final answer sends no
    /// second request; a 5xx sends one, at another address, and then the early looks. Where
    /// no whole answer came, they come without one. A file that arrives goes to its checks,
    /// and fails at the first of them here: its digest is not the one the release names.
    #[tokio::test]
    async fn what_each_answer_of_the_release_host_leads_to() {
        #[derive(Debug, PartialEq)]
        enum Leads {
            ToItsChecks,
            Nowhere,
            ToEarlyLooks,
        }
        use Leads::*;
        let table = [
            ("200 OK", ToItsChecks, 1),
            // Followed, as before; the second request is the redirect's.
            ("302 Found", ToItsChecks, 2),
            ("404 Not Found", Nowhere, 1),
            ("408 Request Timeout", Nowhere, 1),
            ("416 Range Not Satisfiable", Nowhere, 1),
            ("429 Too Many Requests", Nowhere, 1),
            ("500 Internal Server Error", ToEarlyLooks, 2),
            ("502 Bad Gateway", ToEarlyLooks, 2),
            ("503 Service Unavailable", ToEarlyLooks, 2),
            ("504 Gateway Timeout", ToEarlyLooks, 2),
            ("599 Unknown", ToEarlyLooks, 2),
            (NO_ANSWER, ToEarlyLooks, 1),
            (CUT, ToEarlyLooks, 1),
        ];
        futures::future::join_all(table.map(|(status, leads, requests)| async move {
            let host = ReleaseHost::start(move |path| match (status, path) {
                ("302 Found", "/file") => ("302 Found", "location: /there\r\n", vec![]),
                ("200 OK", _) | (_, "/there") => ("200 OK", "", a_file().0),
                _ => (status, "", b"no".to_vec()),
            })
            .await;
            let e = download_asset(&host.asset(&"ab".repeat(32)), "agent-v0.4.999")
                .await
                .expect_err("no file ends well here");
            let text = format!("{e:#}");
            let asked = host.asked();
            assert_eq!(asked.len(), requests, "{status}: {asked:?}");
            assert_eq!(asked[0], "/file", "{status}");
            let led = match failed("download", e) {
                CheckOutcome::Unreachable(_) => ToEarlyLooks,
                CheckOutcome::Skipped(_) if text.contains("verifying digest") => ToItsChecks,
                CheckOutcome::Skipped(_) => Nowhere,
                other => panic!("{other:?}"),
            };
            assert_eq!(led, leads, "{status}: {text}");
            if leads == ToEarlyLooks && requests == 2 {
                assert!(asked[1].starts_with("/file?retry="), "{asked:?}");
                let words = format!("asset download returned {}", &status[..3]);
                assert!(text.contains(&words), "{text}");
            }
        }))
        .await;
    }

    /// #3509 — the fault of the issue: a 504 kept for the exact address. The file comes
    /// under the other one in the same check, its digest is right, and what follows is
    /// the signature's check, which refuses these bytes as it refuses any others.
    #[tokio::test]
    async fn an_error_kept_for_one_address_does_not_end_the_check() {
        let host = ReleaseHost::start(|path| {
            if path.contains('?') {
                ("200 OK", "", a_file().0)
            } else {
                ("504 Gateway Timeout", "", b"no".to_vec())
            }
        })
        .await;
        let e = download_asset(&host.asset(&a_file().1), "agent-v0.4.999")
            .await
            .expect_err("nobody signed these bytes");
        let text = format!("{e:#}");
        assert!(text.contains("refusing to install"), "{text}");
        assert!(matches!(failed("download", e), CheckOutcome::Skipped(_)));
        let asked = host.asked();
        assert_eq!(asked[0], "/file");
        assert!(asked[1].starts_with("/file?retry="), "{asked:?}");
    }

    /// #3509 — the signature beside a file that arrived. One that cannot be fetched just now
    /// installs nothing and looks again early; one that is not there is a refusal, as
    /// before, after one request. The file is gone each time.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn a_signature_that_cannot_be_fetched_installs_nothing_and_looks_again() {
        for (status, looks_again, requests) in [
            ("504 Gateway Timeout", true, 2),
            ("404 Not Found", false, 1),
        ] {
            let host = ReleaseHost::start(move |path| {
                if path.starts_with("/file.asc") {
                    (status, "", b"no".to_vec())
                } else {
                    ("200 OK", "", a_file().0)
                }
            })
            .await;
            let e = download_asset(&host.asset(&a_file().1), "agent-v0.4.999")
                .await
                .expect_err("no signature");
            let text = format!("{e:#}");
            assert!(text.contains("/file.asc"), "{text}");
            assert_eq!(roomler_fetch::is_passing(&e), looks_again, "{text}");
            assert_eq!(text.contains("refusing to install"), !looks_again, "{text}");
            let asked = host.asked();
            assert_eq!(asked[..2], ["/file", "/file.asc"]);
            assert_eq!(asked.len(), 1 + requests, "{asked:?}");
        }
    }

    /// #3509 — the early look after a push that named a release is for that release: here
    /// it is installed already and waits for a restart, which only a look for it can
    /// find. Without a name the look asks the feed, which nobody serves here. A later push
    /// ends that: while it waits, the early look is not for the earlier one's release.
    #[tokio::test]
    async fn the_early_look_after_a_pinned_push_keeps_the_pin() {
        use crate::held_files::Hold;
        let _device = OnADevice::with("99.0.1", Hold::Held);
        let feed = nothing_listens_at(FEED_PATH);
        FEED_HERE.with(|f| *f.borrow_mut() = Some(feed));
        let mut early = EarlyLooks::default();
        assert!(matches!(
            timers_check(&mut early).await,
            CheckOutcome::Unreachable(_)
        ));
        early.pin = Some("agent-v99.0.1".into());
        let looked = timers_check(&mut early).await;
        assert!(
            matches!(&looked, CheckOutcome::WaitsForRestart { installed, .. } if installed.contains("99.0.1")),
            "{looked:?}"
        );
        let later = Push::from_frame_at(
            Some("agent-v99.0.2".into()),
            None,
            None,
            PUSH_CLOCK.now_ms(),
            now_unix(),
        );
        take_push(&mut None, &mut early, later);
        let looked = timers_check(&mut early).await;
        FEED_HERE.with(|f| *f.borrow_mut() = None);
        assert!(matches!(looked, CheckOutcome::Unreachable(_)), "{looked:?}");
    }

    /// #3509 — and it is the push's end that hands the name on: only where an early look
    /// follows, and only of a release newer than this one. The push was answered `dropped`,
    /// and the look for a named release does not ask whether it is newer. Not on Linux, where
    /// the end of a push moves the companion's package.
    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn a_push_that_ends_in_passing_hands_its_pin_to_the_early_look() {
        let (shutdown_tx, _shutdown) = tokio::sync::watch::channel(false);
        let named = |tag: &str| Some(tag.to_string());
        let newer = named("agent-v99.0.1");
        let older = named("agent-v0.0.1");
        let the_same = named(concat!("agent-v", env!("CARGO_PKG_VERSION")));
        let in_passing = || CheckOutcome::Unreachable("a 504".into());
        let mut handed = Vec::new();
        for (pin, outcome) in [
            (newer.clone(), in_passing()),
            (older, in_passing()),
            (the_same, in_passing()),
            (None, in_passing()),
            (newer.clone(), CheckOutcome::Skipped("a 404".into())),
        ] {
            let mut early = EarlyLooks::default();
            let push = Push::from_frame_at(pin, None, None, PUSH_CLOCK.now_ms(), now_unix());
            let looked = push_ends(
                &push,
                "dropped",
                None,
                outcome,
                &shutdown_tx,
                &mut early,
                CHECK_INTERVAL,
            )
            .await;
            assert_eq!(
                matches!(looked, PushLook::RetryAfter(_)),
                early.failures > 0
            );
            handed.push(early.pin);
        }
        assert_eq!(
            handed,
            [newer, None, None, None, None],
            "a newer release, an older one, the running one, none named, a 404"
        );
    }

    /// #3509 — and the early looks keep the name only while the next one comes for it: a
    /// push on either arm is a later word, also one that fails in passing itself, and after
    /// a cycle in the cooldown the next check comes at the interval.
    #[test]
    fn the_early_look_keeps_its_pin_only_while_it_still_comes() {
        let push = UpdateAsk::Operator(a_push(Some("agent-v99.0.2")));
        let recheck = UpdateAsk::OutageRecheck;
        let idle = crate::busy::Busy::IDLE;
        let moved_in_a_session = crate::busy::Busy {
            rc_sessions: 1,
            ..busy_moved()
        };
        let (on, before) = (GateRules::ON, GateRules::AS_BEFORE);
        for (what, ask, busy, in_cooldown, rules, keeps) in [
            ("the look", None, &idle, false, on, true),
            (
                "waits for live work",
                None,
                &busy_in_a_session(),
                false,
                on,
                true,
            ),
            ("held", Some(&recheck), &moved_in_a_session, false, on, true),
            ("a push", Some(&push), &idle, false, on, false),
            ("forced", Some(&push), &idle, false, before, false),
            ("not now", Some(&push), &idle, true, before, false),
            ("cooldown", Some(&recheck), &idle, true, on, false),
        ] {
            let mut early = EarlyLooks::default();
            early.one_more(Duration::ZERO, 0.0, CHECK_INTERVAL);
            let row = early.clone();
            early.pin = Some("agent-v99.0.1".into());
            let arm = cycle_arm_with(ask, busy, 0, in_cooldown, false, rules);
            assert_eq!(books_after(&arm, 2, &mut early), arm.defers_after(2));
            assert_eq!(early.pin.is_some(), keeps, "{what}: {arm:?}");
            early.pin = None;
            assert_eq!(early, row, "{what}: the row of failures stays");
        }
    }

    /// Classified by TYPE: a real `reqwest` connect failure, under `anyhow`
    /// context the way the updater wraps it, is a transport failure. The same
    /// words without the type are not, and neither is a verdict.
    #[tokio::test]
    async fn a_real_connect_failure_is_transport_and_its_text_is_not() {
        // A port that was just free: bind, read it, release it.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let err = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/"))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .expect_err("nothing listens there");
        let e = anyhow::Error::new(err).context("GET releases");
        assert!(matches!(failed("fetch", e), CheckOutcome::Unreachable(_)));

        let lookalike = anyhow::anyhow!(
            "GET releases: error sending request for url (http://127.0.0.1:{port}/): \
             client error (Connect): dns error"
        );
        assert!(
            matches!(failed("fetch", lookalike), CheckOutcome::Skipped(_)),
            "text never classifies"
        );
        let rate_limited = anyhow::anyhow!("GitHub API returned 403 Forbidden — rate-limited");
        assert!(matches!(
            failed("fetch", rate_limited),
            CheckOutcome::Skipped(_)
        ));
    }

    // ── #2718: a process the updater leaves running holds none of its caller's stdio ──

    const STDIO_2718: &str = "ROOMLER_STDIO_2718";

    /// The lingering half of the test below, run by this test binary itself:
    /// what the updater leaves running (the watcher). Nothing in an ordinary
    /// run.
    #[test]
    fn stdio_lingerer_child() {
        if std::env::var(STDIO_2718).as_deref() == Ok("linger") {
            std::thread::sleep(Duration::from_secs(5));
        }
    }

    /// The caller half: `roomlerd self-update` under an exec. It starts the
    /// lingerer, with or without `without_caller_stdio`, and exits without
    /// waiting for it. Nothing in an ordinary run.
    // Not waiting is the point: the caller must exit while the lingerer runs,
    // as `self-update` leaves the watcher.
    #[allow(clippy::zombie_processes)]
    #[test]
    fn stdio_caller_child() {
        let detach = match std::env::var(STDIO_2718).as_deref() {
            Ok("caller-inherit") => false,
            Ok("caller-detached") => true,
            _ => return,
        };
        let mut cmd = std::process::Command::new(std::env::current_exe().expect("the test binary"));
        cmd.args([
            "--exact",
            "updater::tests::stdio_lingerer_child",
            "--test-threads=1",
        ])
        .env(STDIO_2718, "linger");
        if detach {
            without_caller_stdio(&mut cmd);
        }
        cmd.spawn().expect("start the lingerer");
    }

    /// How long reading the caller's stdout to EOF takes, as the worker's
    /// exec drain threads do.
    fn eof_after(mode: &str) -> Duration {
        use std::io::Read;
        let started = std::time::Instant::now();
        let mut caller =
            std::process::Command::new(std::env::current_exe().expect("the test binary"))
                .args([
                    "--exact",
                    "updater::tests::stdio_caller_child",
                    "--test-threads=1",
                ])
                .env(STDIO_2718, mode)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("start the caller");
        let mut out = Vec::new();
        caller
            .stdout
            .take()
            .expect("a piped stdout")
            .read_to_end(&mut out)
            .expect("read to EOF");
        let _ = caller.wait();
        started.elapsed()
    }

    #[test]
    fn a_process_left_running_does_not_hold_its_callers_stdout() {
        // The control first: inherited, EOF waits for the 5 s lingerer, so
        // this test can tell the helper from a pipe that closes anyway.
        let inherited = eof_after("caller-inherit");
        assert!(
            inherited >= Duration::from_secs(4),
            "the control should wait for the lingerer: {inherited:?}"
        );
        let detached = eof_after("caller-detached");
        assert!(
            detached < Duration::from_secs(3),
            "EOF should come when the caller exits, not the lingerer: {detached:?}"
        );
    }

    /// FR-138 AC6 — an update ends every session as a shutdown does. Once the
    /// installer is running, the updater sends `true` on the daemon's shutdown
    /// watch (`app.rs` hands it a clone of the one sender), which the
    /// connection's shutdown arm reads, and that arm closes every peer, a kept
    /// one included (`session_table`'s `arm_shutdown_closes_every_peer`).
    #[test]
    fn an_update_reaches_the_shutdown_that_closes_every_peer() {
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let mut spawned = None;
        let acted = act_on_outcome_with(
            CheckOutcome::UpdateReady {
                current: "0.4.216".into(),
                latest: "agent-v0.4.217".into(),
                installer_path: PathBuf::from("staged-installer.msi"),
            },
            &shutdown_tx,
            |path, version| {
                spawned = Some((path.to_path_buf(), version.map(str::to_owned)));
                Ok(())
            },
        );
        assert_eq!(
            spawned,
            Some((
                PathBuf::from("staged-installer.msi"),
                Some("agent-v0.4.217".to_owned())
            )),
            "the installer is spawned, watched for the version it installs \
             (a debug build under ROOMLERD_UPDATE_DRY_RUN spawns none)"
        );
        assert!(
            *shutdown_rx.borrow(),
            "the installer is running: the daemon is told to shut down"
        );
        assert_eq!(acted, Acted::Installs, "and the update loop ends");
    }

    // ── #3818: where a release is looked up by its tag ──

    /// The tag the field case asked for, in the agent-v0.4.218 push.
    const TAG_3818: &str = "agent-v0.4.218";

    fn urls_of(sources: &[ReleaseSource]) -> Vec<String> {
        sources.iter().map(|s| s.url().to_string()).collect()
    }

    /// #3818 — the tray refresh, and the Linux companion's package sync, look
    /// the daemon's own release up in the update feed on roomler.ai, the origin
    /// the update check already reads, and nowhere else. They asked GitHub's
    /// API by tag, unauthenticated, from every device at every release, and
    /// behind a corporate network's shared egress GitHub answered 403.
    #[test]
    fn the_tray_refresh_looks_its_release_up_on_roomler_ai_alone() {
        let urls = urls_of(&release_sources(
            ReleaseLookup::Own,
            &update_feed_url_from(None),
            TAG_3818,
        ));
        assert_eq!(urls, ["https://roomler.ai/api/agent/latest-release"]);
        assert!(
            urls.iter().all(|u| !u.contains("api.github.com")),
            "no api.github.com anywhere in the refresh's lookup: {urls:?}"
        );
    }

    /// #3818 — a deployment that overrides the update feed
    /// (`ROOMLERD_UPDATE_URL`) has the tray's release looked up there, as its
    /// update check is.
    #[test]
    fn the_tray_refresh_reads_an_overridden_update_feed() {
        let feed = update_feed_url_from(Some(
            "https://feed.example/api/agent/latest-release".to_string(),
        ));
        assert_eq!(
            urls_of(&release_sources(ReleaseLookup::Own, &feed, TAG_3818)),
            ["https://feed.example/api/agent/latest-release"]
        );
    }

    /// #3818 — a pinned release (the crash-loop rollback's, an operator's) is
    /// looked up on roomler.ai first. GitHub's by-tag endpoint follows it only
    /// as the fallback, for a tag the feed cannot name.
    #[test]
    fn a_pinned_release_is_looked_up_on_roomler_ai_first() {
        let sources = release_sources(ReleaseLookup::Pinned, &update_feed_url_from(None), TAG_3818);
        assert_eq!(
            urls_of(&sources),
            [
                "https://roomler.ai/api/agent/latest-release",
                "https://api.github.com/repos/roomler/roomler-ai/releases/tags/agent-v0.4.218",
            ]
        );
    }

    /// #3818 — a blank override is no override: the own-release lookup asks the
    /// feed alone, so a blank URL would fail it on every try.
    #[test]
    fn a_blank_feed_override_counts_as_none() {
        for blank in ["", "   "] {
            assert_eq!(
                update_feed_url_from(Some(blank.to_string())),
                DEFAULT_PROXY_URL
            );
        }
        assert_eq!(
            update_feed_url_from(Some(" https://feed.example/x ".to_string())),
            "https://feed.example/x"
        );
    }

    /// #3818 — a stand-in for an HTTP endpoint on 127.0.0.1: every request is
    /// answered with `status` and `body`, and its request line is kept.
    struct FakeEndpoint {
        url: String,
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl FakeEndpoint {
        async fn start(path: &str, status: &'static str, body: String) -> Self {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}{path}", listener.local_addr().unwrap());
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let log = seen.clone();
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let line = String::from_utf8_lossy(&head)
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    log.lock().unwrap().push(line);
                    let reply = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(reply.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            });
            Self { url, seen }
        }

        fn requests(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    /// A URL nothing listens on: a port that was just free.
    fn nothing_listens_at(path: &str) -> String {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        format!("http://127.0.0.1:{port}{path}")
    }

    const FEED_PATH: &str = "/api/agent/latest-release";

    /// A release as `/api/agent/latest-release` lists one: the per-Machine
    /// MSI and the desktop companion's EXE, each with GitHub's download URL
    /// and a digest.
    fn release_value(tag: &str, draft: bool) -> serde_json::Value {
        let version = tag.trim_start_matches("agent-v");
        let asset = |name: String| {
            serde_json::json!({
                "name": name,
                "browser_download_url":
                    format!("https://github.com/roomler/roomler-ai/releases/download/{tag}/{name}"),
                "size": 16_000_000,
                "digest": format!("sha256:{}", "ab".repeat(32)),
            })
        };
        serde_json::json!({
            "tag_name": tag,
            "draft": draft,
            "prerelease": false,
            "published_at": "2026-11-12T17:00:00Z",
            "assets": [
                asset(format!("roomlerd-{version}-perMachine-x86_64-pc-windows-msvc.msi")),
                asset(format!("roomler-desktop-{version}-x86_64-pc-windows-msvc.exe")),
            ],
        })
    }

    /// The update feed's answer: these releases, newest first.
    fn feed_json(releases: &[(&str, bool)]) -> String {
        serde_json::Value::Array(
            releases
                .iter()
                .map(|(tag, draft)| release_value(tag, *draft))
                .collect(),
        )
        .to_string()
    }

    /// The pinned lookup's sources, in `release_sources`' order, with GitHub's
    /// by-tag endpoint swapped for `by_tag`: nothing here reaches GitHub.
    fn pinned_sources(feed: &str, by_tag: &str, tag: &str) -> Vec<ReleaseSource> {
        release_sources(ReleaseLookup::Pinned, feed, tag)
            .into_iter()
            .map(|source| match source {
                ReleaseSource::GithubByTag(_) => ReleaseSource::GithubByTag(by_tag.to_string()),
                feed => feed,
            })
            .collect()
    }

    /// #3818 — the feed names the release of the tag asked for, with the assets
    /// the refresh picks from, their download URLs and their digests as the feed
    /// lists them. One request, to the feed.
    #[tokio::test]
    async fn the_feed_names_the_release_of_its_tag_with_its_assets() {
        let feed = FakeEndpoint::start(
            FEED_PATH,
            "200 OK",
            feed_json(&[("agent-v0.4.218", false), ("agent-v0.4.217", false)]),
        )
        .await;
        let tag = "agent-v0.4.217";
        let release = fetch_release_from(&release_sources(ReleaseLookup::Own, &feed.url, tag), tag)
            .await
            .expect("the feed lists it");
        assert_eq!(release.tag_name, tag);
        let desktop = release
            .assets
            .iter()
            .find(|a| a.name == "roomler-desktop-0.4.217-x86_64-pc-windows-msvc.exe")
            .expect("the desktop companion's EXE");
        assert_eq!(
            desktop.browser_download_url,
            "https://github.com/roomler/roomler-ai/releases/download/agent-v0.4.217/\
             roomler-desktop-0.4.217-x86_64-pc-windows-msvc.exe"
        );
        assert_eq!(
            desktop.digest.as_deref(),
            Some(format!("sha256:{}", "ab".repeat(32)).as_str())
        );
        assert_eq!(feed.requests(), [format!("GET {FEED_PATH} HTTP/1.1")]);
    }

    /// #3818 — a tag the feed lacks (an older release, a build never released,
    /// a bare version) or lists only as a draft is an error that names the tag
    /// and the feed: a verdict, not a transport failure.
    #[tokio::test]
    async fn a_tag_the_feed_lacks_is_an_error_naming_the_tag_and_the_feed() {
        let feed = FakeEndpoint::start(
            FEED_PATH,
            "200 OK",
            feed_json(&[("agent-v0.4.218", false), ("agent-v0.4.150", true)]),
        )
        .await;
        for tag in ["agent-v0.4.150", "agent-v0.4.149", "0.4.218"] {
            let e = fetch_release_from(&release_sources(ReleaseLookup::Own, &feed.url, tag), tag)
                .await
                .expect_err(tag);
            let text = format!("{e:#}");
            assert!(
                text.contains(&format!(
                    "release {tag} is not in the update feed {}",
                    feed.url
                )),
                "{text}"
            );
            assert!(
                matches!(failed("fetch", e), CheckOutcome::Skipped(_)),
                "a verdict"
            );
        }
        assert_eq!(
            feed.requests().len(),
            3,
            "one request a lookup, to the feed"
        );
    }

    /// #3818 — when roomler.ai cannot answer, the own-release lookup is an error
    /// and asks nothing else: the tray refresh logs `desktop companion refresh
    /// skipped` and its retry tries again, as it did when GitHub refused. A 503
    /// passes (#3509), as a refused connection does.
    #[tokio::test]
    async fn an_unavailable_feed_is_an_error_and_the_own_lookup_asks_nothing_else() {
        let down = FakeEndpoint::start(FEED_PATH, "503 Service Unavailable", "{}".into()).await;
        let sources = release_sources(ReleaseLookup::Own, &down.url, TAG_3818);
        assert_eq!(sources, [ReleaseSource::Feed(down.url.clone())]);
        let e = fetch_release_from(&sources, TAG_3818)
            .await
            .expect_err("a 503");
        let text = format!("{e:#}");
        assert!(
            text.contains(&format!("the update feed {} answered 503", down.url)),
            "{text}"
        );
        assert!(roomler_fetch::is_passing(&e), "{text}");
        assert_eq!(down.requests().len(), 1);

        let gone = nothing_listens_at(FEED_PATH);
        let e = fetch_release_from(
            &release_sources(ReleaseLookup::Own, &gone, TAG_3818),
            TAG_3818,
        )
        .await
        .expect_err("nothing listens");
        let text = format!("{e:#}");
        assert!(
            text.contains(&format!("GET the update feed {gone}")),
            "{text}"
        );
        assert!(matches!(failed("fetch", e), CheckOutcome::Unreachable(_)));
    }

    /// #3818 — the pinned lookup takes the feed's answer when the feed lists the
    /// tag, and only then leaves GitHub alone. A tag the feed lacks, or a feed
    /// that answers 503, is asked of GitHub by tag, once.
    #[tokio::test]
    async fn a_pinned_lookup_asks_github_only_when_the_feed_cannot_name_the_tag() {
        let old = "agent-v0.4.150";
        let feed =
            FakeEndpoint::start(FEED_PATH, "200 OK", feed_json(&[("agent-v0.4.218", false)])).await;
        let by_tag = FakeEndpoint::start(
            "/releases/tags/agent-v0.4.150",
            "200 OK",
            release_value(old, false).to_string(),
        )
        .await;

        let r = fetch_release_from(&pinned_sources(&feed.url, &by_tag.url, TAG_3818), TAG_3818)
            .await
            .expect("in the feed");
        assert_eq!(r.tag_name, TAG_3818);
        assert!(by_tag.requests().is_empty(), "GitHub is not asked");

        let r = fetch_release_from(&pinned_sources(&feed.url, &by_tag.url, old), old)
            .await
            .expect("from GitHub by tag");
        assert_eq!(r.tag_name, old);
        assert_eq!(
            by_tag.requests(),
            ["GET /releases/tags/agent-v0.4.150 HTTP/1.1"]
        );
        assert_eq!(
            feed.requests().len(),
            2,
            "the feed is asked first, each time"
        );

        let down = FakeEndpoint::start(FEED_PATH, "503 Service Unavailable", "{}".into()).await;
        let r = fetch_release_from(&pinned_sources(&down.url, &by_tag.url, old), old)
            .await
            .expect("from GitHub by tag");
        assert_eq!(r.tag_name, old);
        assert_eq!(down.requests().len(), 1);
        assert_eq!(by_tag.requests().len(), 2);
    }

    /// #3818 — when neither source names the tag, the error says what each
    /// answered, the feed first, and the last answer decides the outcome: a
    /// rate-limited GitHub is a verdict, so the rollback raises its sentinel
    /// with the reason.
    #[tokio::test]
    async fn a_pinned_lookup_that_finds_nothing_names_both_answers() {
        let old = "agent-v0.4.150";
        let feed =
            FakeEndpoint::start(FEED_PATH, "200 OK", feed_json(&[("agent-v0.4.218", false)])).await;
        let refused = FakeEndpoint::start(
            "/releases/tags/agent-v0.4.150",
            "403 Forbidden",
            "{}".into(),
        )
        .await;
        let e = fetch_release_from(&pinned_sources(&feed.url, &refused.url, old), old)
            .await
            .expect_err("neither names it");
        let text = format!("{e:#}");
        let feed_part = format!(
            "the update feed: release {old} is not in the update feed {}",
            feed.url
        );
        let github_part =
            format!("GitHub by tag: asked for tag {old}, GitHub returned 403 Forbidden");
        assert!(
            text.contains(&feed_part) && text.contains(&github_part),
            "{text}"
        );
        assert!(
            text.find(&feed_part) < text.find(&github_part),
            "the feed's answer first: {text}"
        );
        assert!(matches!(failed("pin fetch", e), CheckOutcome::Skipped(_)));
    }

    /// An asset's name must be a plain file name. Every name a release
    /// publishes is one; a name with a separator, or with `..`, is refused.
    #[test]
    fn an_asset_name_must_be_a_plain_file_name() {
        for name in [
            "roomlerd-0.4.218-x86_64-pc-windows-msvc.msi",
            "roomlerd-0.4.218-perMachine-x86_64-pc-windows-msvc.msi",
            "roomler-desktop-0.4.218-x86_64-pc-windows-msvc.exe",
            "roomlerd-0.4.218-x86_64-unknown-linux-gnu.deb",
            "roomler-desktop-0.4.218-aarch64-unknown-linux-gnu.rpm",
            "roomlerd-0.4.218-x86_64-unknown-linux-gnu.tar.gz",
            "roomlerd-0.4.218-aarch64-apple-darwin.pkg",
        ] {
            assert_eq!(plain_file_name(name).ok(), Some(name), "{name}");
        }
        for name in [
            "sub/roomlerd-0.4.218-x86_64-unknown-linux-gnu.deb",
            r"sub\roomlerd-0.4.218-x86_64-pc-windows-msvc.msi",
            "/roomlerd-0.4.218-x86_64-unknown-linux-gnu.deb",
            "..",
            "../roomlerd-0.4.218-x86_64-unknown-linux-gnu.deb",
            r"..\roomler-desktop-0.4.218-x86_64-pc-windows-msvc.exe",
            "",
            ".",
            "roomlerd-0.4.218.msi:x",
            "roomlerd-0.4.218\n.deb",
        ] {
            let e = plain_file_name(name).expect_err(name);
            assert!(
                format!("{e:#}").contains("an asset's name must be a plain file name"),
                "{name:?}: {e:#}"
            );
        }
    }

    /// The name is refused before the download is asked for: nothing listens
    /// at the asset's URL here, so a request would have failed as a connect
    /// error instead.
    #[tokio::test]
    async fn a_name_that_is_not_plain_is_refused_before_any_download() {
        for name in [
            "sub/roomlerd-0.4.218-x86_64-unknown-linux-gnu.deb",
            "../roomlerd-0.4.218-x86_64-pc-windows-msvc.msi",
        ] {
            let asset = GithubAsset {
                name: name.to_string(),
                browser_download_url: nothing_listens_at("/asset"),
                size: 0,
                digest: None,
            };
            let e = download_asset(&asset, TAG_3818).await.expect_err(name);
            let text = format!("{e:#}");
            assert!(
                text.contains("an asset's name must be a plain file name"),
                "{name}: {text}"
            );
            assert!(!roomler_fetch::is_passing(&e), "not even attempted: {text}");
        }
    }

    /// FR-145 P2 (AC3) — a process that holds its `service-logs` writes the
    /// update-attempt marker there by handle. With the folder swapped for a
    /// junction, it lands in a sealed `service-logs` made again and nothing
    /// where the junction leads, and the cooldown reads it. At its seam it goes
    /// by path. In a child, elevated.
    #[cfg(windows)]
    #[test]
    fn the_update_attempt_marker_goes_by_handle_below_the_held_folder() {
        use roomler_node_core::logging::held_logs::test_fixture::{
            CHECKED, Case, child, parent, swap_for_junction,
        };
        let Some(Case { dir, elsewhere, .. }) = child(true) else {
            let root = tempfile::tempdir().unwrap();
            let case = "the_update_attempt_marker_goes_by_handle_below_the_held_folder";
            return parent(module_path!(), case, root.path());
        };
        swap_for_junction(&dir, &elsewhere);
        assert!(super::record_update_attempt(), "the marker is written");
        assert!(
            std::fs::read_dir(&elsewhere).unwrap().next().is_none(),
            "the marker went where the junction leads"
        );
        assert!(dir.join("update-attempt").is_file());
        assert!(super::recent_update_attempt(
            std::time::Duration::from_secs(60)
        ));
        println!("{CHECKED}");
    }

    // ── FR-156 D6: the network move the update gate waits out ─────────────

    /// What netstate's two stamps read after a container's interface ended
    /// and nothing else moved: a Major, and no move of the control path.
    const A_CONTAINERS_MAJOR: NetMoves = NetMoves {
        any_major: true,
        control_path: false,
    };

    /// FR-156 D6 — `net_transition_recent` holds for a move of the control
    /// path, a lookup move for one, and no longer for a container's Major
    /// alone. Which delta stamps which is netstate's to say, in its own cells
    /// (`netstate::tests`, the cooldown's case among them).
    #[test]
    fn the_gate_holds_for_a_control_path_move_and_not_for_a_containers_major_alone() {
        let a_lookup_move = NetMoves {
            any_major: true,
            control_path: true,
        };
        assert!(
            !gate_moved(true, A_CONTAINERS_MAJOR),
            "a container's Major alone held the update"
        );
        assert!(gate_moved(true, a_lookup_move));
        assert!(!gate_moved(true, NetMoves::default()));
    }

    /// FR-156 D6 — `ROOMLERD_UPDATE_CONTROL_PATH_MOVE=0` restores today's
    /// move, any material Major, and nothing else.
    #[test]
    fn the_control_path_switch_off_restores_todays_major() {
        assert!(gate_moved(false, A_CONTAINERS_MAJOR));
        assert!(!gate_moved(false, NetMoves::default()));
        assert_eq!(
            format!("ROOMLERD_{}", tunnel_core::env::UPDATE_CONTROL_PATH_MOVE),
            "ROOMLERD_UPDATE_CONTROL_PATH_MOVE"
        );
        assert!(!tunnel_core::env::flag_value(Some("0"), true));
        assert!(tunnel_core::env::flag_value(None, true), "on by default");
    }

    /// What netstate's two stamps read after the route to the server moved
    /// and nothing else did (FR-156 P2b1b): a move of the control path, and
    /// no Major.
    const A_MOVE_OF_THE_ROUTE_TO_THE_SERVER: NetMoves = NetMoves {
        any_major: false,
        control_path: true,
    };

    /// FR-156 P2b1b — the gate holds for a move of the route to the server,
    /// which netstate stamps as a move of the control path and never as a
    /// Major (`netstate::tests` say which delta stamps which), and
    /// `ROOMLERD_UPDATE_CONTROL_PATH_MOVE=0` still restores any material Major
    /// and nothing else.
    #[test]
    fn the_gate_holds_for_a_move_of_the_route_to_the_server() {
        assert!(
            gate_moved(true, A_MOVE_OF_THE_ROUTE_TO_THE_SERVER),
            "a move of the route to the server did not hold the update"
        );
        assert!(
            !gate_moved(false, A_MOVE_OF_THE_ROUTE_TO_THE_SERVER),
            "the control-path switch off waits out a Major only"
        );
    }
}
// RETIRED-NAME-ANCHOR-END
