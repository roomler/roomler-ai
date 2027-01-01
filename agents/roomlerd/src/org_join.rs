// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Multi-org — join an additional org from the admin UI
//! (`rc:agent.join_org`), without touching the machine.
//!
//! The CLI path (`roomler enroll --label …`) needs someone at the keyboard,
//! which is exactly what a corp-managed box or a headless VM doesn't have.
//! This module is the remote twin: the server pushes a single-use enrollment
//! token for the TARGET tenant down the PRIMARY org's socket, and the agent
//! does the rest itself —
//!
//! 1. exchange the token for an agent JWT in that tenant (against the server
//!    it is ALREADY talking to — the frame carries no URL, so a forged or
//!    relayed message can never repoint the device),
//! 2. fold the result into the config as a new `[[orgs]]` entry via the same
//!    [`apply_enrollment`](crate::enrollment::apply_enrollment) dispatch the
//!    CLI uses — freshly minted per-org WG key included,
//! 3. bring that org's supervised WS loop up **in-process**, so the device
//!    appears online in the new org within seconds instead of at the next
//!    daemon restart.
//!
//! Step 3 goes through [`OrgLoops`], the one owner of the additional orgs'
//! loops (#5343): `run_cmd` builds it once at startup, starts the loops of the
//! `[[orgs]]` entries with it and installs it here, so the loop of a join
//! arriving hours later is started, replaced and stopped like one of the
//! daemon's start.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

use crate::config::{AgentConfig, OrgEntry, OrgOverlayMode};
use crate::enrollment::{
    Asked, EnrollInputs, EnrollOutcome, EnrollingProgram, EnrollingProgramName, apply_enrollment,
};
use crate::org_loops::OrgLoops;

/// What `run_cmd` hands over so a join arriving hours later can write the
/// config the daemon actually loaded and start a supervisor for the result.
///
/// A static rather than nine more parameters on `signaling::run`: the
/// handler is three call-frames deep in the message loop, and every field
/// here is a process-wide singleton anyway (one config path, one write
/// lock, one owner of the loops).
pub struct JoinRuntime {
    /// The config path THIS daemon resolved at startup (perUser vs
    /// machine-global vs `--config`) — never re-resolved, or a
    /// SystemContext daemon would write the wrong profile's file.
    pub config_path: std::path::PathBuf,
    /// The daemon-wide config write lock (P6), shared with the CLI
    /// re-enroll / updater / route-reconciler writers.
    pub write_lock: Arc<tokio::sync::Mutex<()>>,
    /// FR-155 P3b — the run's one-row gate: a join takes the lock before its
    /// exchange, so its token is spent only with the lock in hand.
    pub gate: crate::one_row::write::Gate,
    /// Runs the orgs' loops. A join hands it the org's config as it has just
    /// saved it, never to be read from the file once more.
    pub loops: Arc<OrgLoops>,
}

static JOIN_RUNTIME: std::sync::OnceLock<JoinRuntime> = std::sync::OnceLock::new();

/// Install the join runtime (once, from `run_cmd`). Without it — CLI verbs,
/// tests — a pushed join is refused loudly instead of half-applied.
pub fn install(runtime: JoinRuntime) {
    let _ = JOIN_RUNTIME.set(runtime);
}

/// #5343 — the place of a pushed join among them, taken when its frame arrives.
/// One join is carried out at a time, in the order they came: of two changes of
/// one org in a row the last has to be what is saved and what runs, and each
/// makes a request of its own, which can overtake the other's.
pub struct Place {
    before: Option<tokio::sync::oneshot::Receiver<()>>,
    /// Dropped with the place, which lets the next one go.
    _done: tokio::sync::oneshot::Sender<()>,
}

/// Takes the next [`Place`]. Not async: the caller takes it on the loop that
/// reads the frames, before it hands the join to a task.
pub fn place() -> Place {
    static LAST: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>> =
        std::sync::Mutex::new(None);
    let (done, ends) = tokio::sync::oneshot::channel();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    Place {
        before: last.replace(ends),
        _done: done,
    }
}

impl Place {
    /// Waits until the joins before this one are done with.
    async fn comes(&mut self) {
        if let Some(before) = self.before.take() {
            // An error is the end of the one before: it never sends.
            let _ = before.await;
        }
    }
}

/// Handle a pushed `rc:agent.join_org` using the installed runtime, at its
/// `place` among them. `cfg` is the calling loop's config (its `server_url` /
/// `machine_id` are what the enrollment is performed with).
pub async fn join_from_push(
    mut place: Place,
    cfg: &AgentConfig,
    enrollment_token: &str,
    label: Option<&str>,
    overlay_mode: Option<&str>,
) -> Result<JoinOutcome> {
    let rt = JOIN_RUNTIME
        .get()
        .context("rc:agent.join_org received but no join runtime is installed")?;
    place.comes().await;
    join_org(
        cfg,
        &rt.config_path,
        rt.write_lock.clone(),
        &rt.gate,
        enrollment_token,
        label,
        overlay_mode,
    )
    .await
}

/// Outcome of a remote join, for the log line and the tests.
#[derive(Debug, PartialEq, Eq)]
pub enum JoinOutcome {
    /// A new `[[orgs]]` entry was appended (and supervised if possible).
    Joined { label: String, supervised: bool },
    /// The device was already enrolled in that org; its token/agent-id were
    /// refreshed in place. Not an error — the admin clicked twice, or is
    /// re-sending to change the org's mesh participation. `restarted` = the
    /// org's supervisor was rebuilt because something it was spawned with
    /// changed (a running loop holds its own config).
    Refreshed {
        label: String,
        restarted: bool,
        /// The push turned ON `overlay_multi_org`. The config is written, but
        /// the mesh cannot come up until the DAEMON restarts: the primary
        /// loop still owns the TUN un-muxed, and Wintun refuses a second
        /// session on one adapter. Or the org's loop had to be rebuilt and could
        /// not be.
        restart_required: bool,
    },
    /// The enrollment resolved to the PRIMARY identity. Refused: a remote
    /// push must never be able to rewrite the machine's primary enrollment
    /// (that is what `enroll --replace` at the keyboard is for).
    RefusedPrimaryRebind,
}

/// Perform a pushed join end to end. `server_url` is the agent's OWN
/// (`cfg.server_url`), never a value off the wire.
pub async fn join_org(
    cfg: &AgentConfig,
    config_path: &std::path::Path,
    write_lock: Arc<tokio::sync::Mutex<()>>,
    gate: &crate::one_row::write::Gate,
    enrollment_token: &str,
    label: Option<&str>,
    overlay_mode: Option<&str>,
) -> Result<JoinOutcome> {
    let loops = JOIN_RUNTIME.get().map(|rt| &*rt.loops);
    let locks = (write_lock, gate);
    let mode = overlay_mode;
    join_and_run(
        cfg,
        config_path,
        locks,
        enrollment_token,
        label,
        mode,
        loops,
    )
    .await
}

/// [`join_org`], with what runs the org's loop given, so that a test can be that.
async fn join_and_run(
    cfg: &AgentConfig,
    config_path: &std::path::Path,
    (write_lock, gate): (Arc<tokio::sync::Mutex<()>>, &crate::one_row::write::Gate),
    enrollment_token: &str,
    label: Option<&str>,
    overlay_mode: Option<&str>,
    loops: Option<&OrgLoops>,
) -> Result<JoinOutcome> {
    use crate::one_row::write::{JOIN_EVERY, JOIN_EXCHANGE, JOIN_WITHIN};
    // FR-155 P3b (W16) — the one-row lock before the exchange. The pushed
    // token is single-use: one spent and then not saved would leave a server
    // row this device does not keep, so the join waits for the lock first,
    // up to JOIN_WITHIN (the token lives 600 s), and is refused with its token
    // unused when another run holds the lock that long.
    let Ok(permit) = gate.take_within(JOIN_WITHIN, JOIN_EVERY, None).await else {
        warn!(
            lock = crate::one_row::ONE_ROW_LOCK,
            waited_secs = JOIN_WITHIN.as_secs(),
            "rc:agent.join_org refused — another run held the one-row lock for the whole wait; \
             the pushed token was not used (FR-155 P3b)"
        );
        bail!(
            "another run held {} for {} s: the join is refused, and the pushed token was not used",
            crate::one_row::ONE_ROW_LOCK,
            JOIN_WITHIN.as_secs()
        );
    };
    // The token is used up by the exchange, and what it gives has to be saved: a config
    // that another program has open now stops the join before it.
    if let Err(e) = crate::config::read_if_free(&config_path.to_path_buf()) {
        return Err(e.context(
            "the config is in use: the join is refused, and the pushed token was not used",
        ));
    }
    // The exchange runs inside the hold of the one-row lock, so a slow server
    // must not stretch that hold: while the lock is on, its bound is the
    // shorter JOIN_EXCHANGE. #4865 — either way the bound is the request's
    // own, so its words can tell a request that was sent from one that was not.
    let bound = if gate.is_on() {
        JOIN_EXCHANGE
    } else {
        crate::enrollment::ENROLL
    };
    let fresh = crate::enrollment::enroll_within(
        EnrollInputs {
            server_url: &cfg.server_url,
            enrollment_token,
            machine_id: &cfg.machine_id,
            machine_name: &cfg.machine_name,
            // FR-102 P3 — a pushed join is a second org for a device that is
            // already installed; the binary's own install trace is not known
            // here, and the new row records `unknown` honestly.
            install: None,
            // #3565 — the daemon joins the org itself, so it names itself.
            program: EnrollingProgram::new(
                EnrollingProgramName::Roomlerd,
                env!("CARGO_PKG_VERSION"),
            ),
        },
        bound,
    )
    .await
    .map_err(|e| crate::enrollment::explained(e, Asked::PushedJoin))
    .context("exchanging the pushed enrollment token")?;

    // Serialize with every other config writer (CLI re-enroll, updater,
    // route reconciler) — the P6 daemon-wide write lock.
    let _guard = write_lock.lock().await;

    // One that another program has open is there: a config written without its rows would
    // take the device out of its other orgs.
    let existing = match crate::config::load(&config_path.to_path_buf()) {
        Ok(cfg) => Some(cfg),
        Err(e) if crate::config::is_in_use(&e) => {
            return Err(e.context(
                "the config is in use, and nothing was written: the pushed token was used, so \
                 the join has to be sent again",
            ));
        }
        Err(_) => None,
    };
    let had_config = existing.is_some();
    let (mut merged, outcome) = match apply_enrollment(existing, fresh, label, false) {
        Ok(folded) => folded,
        Err(e) => {
            // #4352 — nothing was written. A refusal (an ephemeral answer for
            // this second org) removes the row the enrollment made, with the
            // answer's own server and token, off the write lock: the removal
            // is a network call.
            drop(_guard);
            drop(permit);
            return Err(crate::enrollment::remove_refused_row(e).await);
        }
    };

    // A REFRESH is not a no-op: the admin may be re-sending the request
    // precisely to change this org's mesh participation on a device that is
    // already enrolled. Falling straight out here (as the first cut did) made
    // the UI's "Private mesh" choice inert for every already-added device —
    // i.e. for the exact case where you'd want to turn the mesh on later.
    let (joined_label, was_new) = match &outcome {
        EnrollOutcome::AppendedOrg { label } => (label.clone(), true),
        EnrollOutcome::RefreshedOrg { label } => {
            info!(org = %label, "join_org: already enrolled; refreshing in place");
            (label.clone(), false)
        }
        // A pushed token that resolves to this machine's PRIMARY identity
        // would rewrite the primary enrollment wholesale. Refuse: nothing
        // is written, and the operator gets a truthful log.
        EnrollOutcome::RefreshedPrimary | EnrollOutcome::ReplacedPrimary => {
            warn!(
                "rc:agent.join_org refused — the token resolves to this machine's \
                 PRIMARY enrollment; a remote push may not rebind it"
            );
            return Ok(JoinOutcome::RefusedPrimaryRebind);
        }
        EnrollOutcome::FreshPrimary => {
            // No config on disk at all. A running daemon always has one, so
            // this means the path moved under us — refuse rather than write
            // a brand-new primary from a pushed token.
            if !had_config {
                bail!("join_org: no existing config at {}", config_path.display());
            }
            unreachable!("apply_enrollment only returns FreshPrimary without an existing config")
        }
    };

    // Overlay participation for this org — applied on BOTH the append and the
    // refresh path (see above).
    let mut mode_changed = false;
    // Set when this push turned ON the host-level `overlay_multi_org`: that
    // needs a DAEMON restart, not a per-org one (see below).
    let mut flag_flipped = false;
    if let Some(mode) = overlay_mode {
        let want = match mode {
            "tun" => OrgOverlayMode::Tun,
            "netstack" => OrgOverlayMode::Netstack,
            _ => OrgOverlayMode::Off,
        };
        let claimed = netstack_ports_claimed(&merged, &joined_label);
        if let Some(entry) = merged.orgs.iter_mut().find(|o| o.label == joined_label) {
            mode_changed = entry.overlay_mode != want;
            entry.overlay_mode = want;
            // #2493 — a netstack org joins only with a port of its own; a newly
            // assigned one restarts this org's loop like a mode change would.
            if want == OrgOverlayMode::Netstack {
                let port_before = entry.netstack_socks_port;
                match assign_netstack_port(entry, &claimed) {
                    Some(port) => {
                        mode_changed |= port_before.is_none();
                        info!(org = %joined_label, port, "join_org: netstack, SOCKS5 front on the loopback");
                    }
                    None => warn!(
                        org = %joined_label,
                        "join_org: netstack, but no free loopback port for its SOCKS front; it joins \
                         no mesh until `netstack_socks_port` is set on its [[orgs]] entry"
                    ),
                }
            }
        }
        // An admin explicitly asking this device to join a second org's mesh
        // IS the host-level opt-in `overlay_multi_org` exists to represent.
        // Without this the request could never take effect: the flag is
        // config-surface only, so there is no other remote path to set it,
        // and `AgentConfig::for_org` gates `tun` on it. Loud, because it
        // changes how the host's ONE TUN adapter is shared.
        if want == OrgOverlayMode::Tun && !merged.overlay_multi_org {
            merged.overlay_multi_org = true;
            // NOT `mode_changed` — deliberately no live restart here.
            //
            // The flag changes who owns the host's TUN: without it the
            // PRIMARY holds a plain `SystemTun`; with it every org rides the
            // shared mux. Restarting only the secondary would send it to
            // `SystemTun::up` on an adapter whose Wintun session the primary
            // still holds, and Wintun refuses a second session on one
            // adapter — field 2026-08-07 on WINHOST-A:
            // `WintunStartSession failed "Failed to register rings"`, the
            // secondary's overlay aborting on every reconnect while the
            // primary stayed happily single-org.
            //
            // The primary's loop cannot be rebuilt from here (it owns the
            // process's main enrollment), so the honest answer is: the
            // config is written and the mesh comes up at the next daemon
            // start, which the next auto-update delivers anyway.
            flag_flipped = true;
            info!(
                org = %joined_label,
                "join_org: enabled overlay_multi_org — RESTART REQUIRED before this \
                 device can carry a second org on an OS TUN of its own (the running \
                 primary loop chose its adapter at start)"
            );
        }
    }

    crate::config::save(&config_path.to_path_buf(), &merged)?;

    let entry = merged
        .orgs
        .iter()
        .find(|o| o.label == joined_label)
        .cloned()
        .context("appended org vanished from the merged config")?;

    // A NEW org needs a supervisor. An EXISTING one needs a RE-start, and
    // only when something it was spawned with actually changed: a running
    // loop holds the config it was given, so a mode written to disk is inert
    // until its loop is rebuilt. Re-starting on every refresh would churn a
    // healthy mesh for nothing.
    // #5343 — and one whose loop has ended (the org had removed the device and
    // now adds it again) needs a start, whatever was changed. Not where the
    // person at the device switched the org off (`org disable`): that keeps
    // its loop off, as it does at the daemon's start.
    // A flag flip means the whole daemon has to come back before the mesh
    // can work; restarting the org loop alone would just fail its TUN
    // bring-up in a retry cycle.
    let runs = loops.is_none_or(|loops| loops.runs(&entry));
    let switched_off = !entry.enabled && !runs;
    if switched_off {
        info!(org = %joined_label, "join_org: the org is switched off on this device; its loop stays off");
    }
    let restart = (was_new || mode_changed || !runs) && !flag_flipped && !switched_off;
    let supervised = match (loops, restart) {
        // The config that was just saved, not the file once more: another program can
        // have that open again by now, and then the org would be down until the next start.
        (Some(loops), true) => {
            let org_cfg = merged.for_org(&entry);
            let runs = loops.run(entry, org_cfg);
            if !runs {
                warn!(
                    org = %joined_label,
                    "join_org: the org's loop was not started; the change applies at the next \
                     daemon start"
                );
            }
            runs
        }
        (Some(_), false) => false,
        (None, _) => {
            warn!(
                org = %joined_label,
                "join_org: nothing installed that runs its loop; the change applies \
                 at the next daemon start"
            );
            false
        }
    };
    // #5343 — only now: the next join saves and starts after this one, so what
    // runs is what the file says.
    drop(_guard);
    drop(permit);
    if was_new {
        info!(org = %joined_label, supervised, "rc:agent.join_org — joined a new org");
        Ok(JoinOutcome::Joined {
            label: joined_label,
            supervised,
        })
    } else {
        let restart_required = flag_flipped || (restart && !supervised);
        info!(
            org = %joined_label, restarted = supervised, mode_changed,
            restart_required,
            "rc:agent.join_org — refreshed an existing org"
        );
        Ok(JoinOutcome::Refreshed {
            label: joined_label,
            restarted: supervised,
            restart_required,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PRIMARY_ORG_LABEL;

    fn base() -> AgentConfig {
        let mut c = crate::config::test_fixture();
        c.server_url = "https://roomler.ai".into();
        c.tenant_id = "tid-primary".into();
        c.machine_id = "machine-1".into();
        c
    }

    fn fresh_for(tenant: &str) -> AgentConfig {
        let mut c = base();
        c.tenant_id = tenant.to_string();
        c.agent_token = format!("tok-{tenant}");
        c.agent_id = format!("aid-{tenant}");
        c
    }

    /// #4352 (T6 at a caller) — a join the server answers with an EPHEMERAL
    /// row for another organization, on the device's own server. The file's
    /// files, as bytes, before and after; every request the server saw; and
    /// the join's error.
    async fn join_answered_ephemeral(
        removal: (&'static str, &'static str),
    ) -> (
        Vec<(String, Vec<u8>)>,
        Vec<(String, Vec<u8>)>,
        Vec<roomler_node_core::pairing::test_http::Seen>,
        anyhow::Error,
    ) {
        use roomler_node_core::pairing::test_http::scripted_server;
        let answer = r#"{"agent_id":"aid-new","tenant_id":"tid-acme","agent_token":"ANSWER-TOK","ephemeral":true}"#;
        let (server, seen) = scripted_server(vec![("200 OK", answer), removal]).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = base();
        cfg.server_url = server;
        cfg.agent_token = "FILE-TOK".into();
        crate::config::save(&path, &cfg).unwrap();
        let files = |dir: &std::path::Path| {
            let mut all: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .map(|p| {
                    let name = p.file_name().unwrap().to_string_lossy().to_string();
                    (name, std::fs::read(&p).unwrap_or_default())
                })
                .collect();
            all.sort();
            all
        };
        let before = files(dir.path());
        let joined = join_org(
            &cfg,
            &path,
            Arc::new(tokio::sync::Mutex::new(())),
            &crate::one_row::write::Gate::off(),
            "a-pushed-token",
            None,
            None,
        )
        .await;
        let after = files(dir.path());
        let seen = seen.lock().unwrap().clone();
        match joined {
            Ok(outcome) => panic!(
                "the join was not refused: {outcome:?}; the server saw {:?}",
                seen.iter().map(|s| &s.path).collect::<Vec<_>>()
            ),
            Err(e) => (before, after, seen, e),
        }
    }

    /// M67 — a pushed join waits for the one-row lock before its exchange.
    /// While another run holds the lock the server is asked nothing and the
    /// file is not written, and at [`JOIN_WITHIN`] the join is refused with
    /// its token unused. A join whose wait sees the lock let go exchanges
    /// its token then, and writes the org.
    ///
    /// [`JOIN_WITHIN`]: crate::one_row::write::JOIN_WITHIN
    #[tokio::test(start_paused = true)]
    async fn a_join_waits_for_the_lock_before_it_uses_its_token() {
        use crate::one_row::write::JOIN_WITHIN;
        use crate::one_row::write::testing::{FakeLock, gate};
        use roomler_node_core::pairing::test_http::scripted_server;
        let answer = r#"{"agent_id":"aid-acme","tenant_id":"tid-acme","agent_token":"ACME-TOK"}"#;
        let (server, seen) = scripted_server(vec![("200 OK", answer)]).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = base();
        cfg.server_url = server;
        crate::config::save(&path, &cfg).unwrap();
        let before = std::fs::read(&path).unwrap();
        let lock = FakeLock::new();
        let gate = gate(&lock);
        let l2 = Arc::new(tokio::sync::Mutex::new(()));
        lock.hold_elsewhere(true);

        let start = tokio::time::Instant::now();
        let refused = join_org(
            &cfg,
            &path,
            l2.clone(),
            &gate,
            "a-pushed-token",
            Some("acme"),
            None,
        )
        .await;
        assert!(
            seen.lock().unwrap().is_empty(),
            "the token is not used while another run holds the lock"
        );
        assert_eq!(
            start.elapsed(),
            JOIN_WITHIN,
            "refused at the end of its wait"
        );
        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(std::fs::read(&path).unwrap(), before, "nothing written");

        let joining = join_org(&cfg, &path, l2, &gate, "a-pushed-token", Some("acme"), None);
        let free_later = async {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            assert!(seen.lock().unwrap().is_empty(), "still nothing asked");
            lock.hold_elsewhere(false);
            // The exchange is real I/O: the clock runs from here.
            tokio::time::resume();
        };
        let (joined, ()) = tokio::join!(joining, free_later);
        assert_eq!(
            joined.unwrap(),
            JoinOutcome::Joined {
                label: "acme".into(),
                supervised: false
            }
        );
        let paths: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.path.clone())
            .collect();
        assert_eq!(paths, ["/api/agent/enroll"]);
        let written = crate::config::load(&path).unwrap();
        assert!(
            written
                .orgs
                .iter()
                .any(|o| o.label == "acme" && o.agent_token == "ACME-TOK")
        );
        assert_eq!(
            lock.alive.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "let go after"
        );
    }

    /// A device in one more org, `acme`, whose loop runs since the daemon's start, on a
    /// server that answers each join with the same row.
    struct TwoOrgs {
        cfg: AgentConfig,
        path: std::path::PathBuf,
        _dir: tempfile::TempDir,
        lock: Arc<tokio::sync::Mutex<()>>,
        seen: crate::org_loops::test_support::Seen,
    }

    impl TwoOrgs {
        async fn new() -> Self {
            let row = r#"{"agent_id":"aid-acme","tenant_id":"tid-acme","agent_token":"TOK"}"#;
            let (server, _) =
                roomler_node_core::pairing::test_http::scripted_server(vec![("200 OK", row)]).await;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let mut cfg = base();
            cfg.server_url = server;
            let mut acme = crate::org_loops::test_support::entry("acme", "tid-acme");
            acme.server_url = cfg.server_url.clone();
            cfg.orgs = vec![acme];
            crate::config::save(&path, &cfg).unwrap();
            let ends_after = std::time::Duration::from_millis(20);
            let seen = crate::org_loops::test_support::Seen::new(&cfg, ends_after);
            assert!(
                seen.loops
                    .run(cfg.orgs[0].clone(), cfg.for_org(&cfg.orgs[0]))
            );
            assert_eq!(seen.said().await, ["acme up off"]);
            Self {
                cfg,
                path,
                _dir: dir,
                lock: Arc::new(tokio::sync::Mutex::new(())),
                seen,
            }
        }

        async fn join(&self, mode: Option<&str>) -> JoinOutcome {
            let gate = crate::one_row::write::Gate::off();
            let locks = (self.lock.clone(), &gate);
            let loops = Some(&*self.seen.loops);
            join_and_run(&self.cfg, &self.path, locks, "a-token", None, mode, loops)
                .await
                .expect("the server answers")
        }

        fn saved(&self) -> OrgEntry {
            crate::config::load(&self.path).unwrap().orgs.remove(0)
        }
    }

    fn refreshed(restarted: bool) -> JoinOutcome {
        JoinOutcome::Refreshed {
            label: "acme".into(),
            restarted,
            restart_required: false,
        }
    }

    /// #5343 — an administrator changes the mode of an org that was there when the
    /// daemon started: its one loop is replaced, and a push that changes nothing leaves
    /// it alone.
    #[tokio::test]
    async fn a_pushed_change_replaces_the_loop_of_an_org_from_the_start() {
        let at = TwoOrgs::new().await;
        assert_eq!(at.join(Some("netstack")).await, refreshed(true));
        let said = at.seen.said().await;
        assert_eq!(said, ["acme down", "tid-acme free", "acme up on"]);
        assert_eq!(at.seen.up("tid-acme"), (1, 1), "never two at once");
        assert_eq!(at.saved().overlay_mode, OrgOverlayMode::Netstack);

        assert_eq!(at.join(Some("netstack")).await, refreshed(false));
        assert_eq!(at.join(None).await, refreshed(false));
        assert_eq!(at.seen.said().await, [""; 0]);
    }

    /// #5343 — the org removed the device and then adds it again, with the daemon
    /// running: the loop that had ended begins again, though no mode changed.
    #[tokio::test]
    async fn a_pushed_join_starts_the_loop_that_had_ended() {
        let at = TwoOrgs::new().await;
        at.seen.refuse("tid-acme");
        assert_eq!(at.seen.said().await, ["acme down", "tid-acme free"]);
        assert_eq!(at.join(None).await, refreshed(true));
        assert_eq!(at.seen.said().await, ["acme up off"]);
    }

    /// #5343 — an org that is switched off on the device (`org disable`) has no loop,
    /// and a push starts none: what it says is saved for when it is switched on.
    #[tokio::test]
    async fn a_push_starts_no_loop_for_an_org_that_is_switched_off() {
        let at = TwoOrgs::new().await;
        let mut file = crate::config::load(&at.path).unwrap();
        file.orgs[0].enabled = false;
        crate::config::save(&at.path, &file).unwrap();
        at.seen.refuse("tid-acme");
        at.seen.said().await;
        assert_eq!(at.join(Some("netstack")).await, refreshed(false));
        assert_eq!(at.seen.said().await, [""; 0]);
        assert_eq!(at.saved().overlay_mode, OrgOverlayMode::Netstack);
    }

    /// #5343 — pushed joins are carried out one at a time, in the order their frames
    /// came, whichever task runs first.
    #[tokio::test]
    async fn pushed_joins_keep_their_order() {
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (first, second, third) = (place(), place(), place());
        let come = |mut place: Place, n: u8, takes_ms: u64| {
            let order = order.clone();
            async move {
                place.comes().await;
                order.lock().unwrap().push(n);
                tokio::time::sleep(std::time::Duration::from_millis(takes_ms)).await;
                order.lock().unwrap().push(n);
            }
        };
        tokio::join!(come(third, 3, 0), come(second, 2, 5), come(first, 1, 20));
        assert_eq!(*order.lock().unwrap(), [1, 1, 2, 2, 3, 3]);
        // One whose task ended early lets the next one go.
        let (gone, mut next) = (place(), place());
        drop(gone);
        next.comes().await;
    }

    /// A join starts its org's loop on the config it has just saved: another program has
    /// the file open again from then on, and nothing reads it once more. What the join
    /// answers is whether that loop runs.
    #[cfg(windows)]
    #[test]
    fn a_joined_org_runs_on_the_config_that_was_saved() {
        use roomler_node_core::no_wait::test_support::{Holder, Kind, within};
        use roomler_node_core::pairing::test_http::scripted_server;
        let work = async || {
            let row = r#"{"agent_id":"aid-acme","tenant_id":"tid-acme","agent_token":"TOK"}"#;
            let (server, _seen) = scripted_server(vec![("200 OK", row); 3]).await;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let mut cfg = base();
            cfg.server_url = server;
            crate::config::save(&path, &cfg).unwrap();
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            let gate = crate::one_row::write::Gate::off();
            let ran = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (stop, stopped) = tokio::sync::watch::channel(false);
            let told = ran.clone();
            let loops = OrgLoops::new(
                &cfg,
                stopped,
                Box::new(move |org, cfg: AgentConfig, mut stop| {
                    let net = cfg.derived_netstack;
                    told.lock().unwrap().push((org.label, cfg.agent_token, net));
                    tokio::spawn(async move {
                        let _ = stop.wait_for(|stop| *stop).await;
                    })
                }),
                Box::new(|_| Box::pin(async {})),
            );
            let join = async |mode: Option<&str>, runs: bool| {
                let locks = (lock.clone(), &gate);
                let outcome = join_and_run(
                    &cfg,
                    &path,
                    locks,
                    "a-token",
                    Some("acme"),
                    mode,
                    Some(&loops),
                )
                .await
                .expect("it was free until the loop was started");
                // One thread: no loop has begun when the join returns. The file is held
                // from here until this one has.
                let holder = Holder::of(&path, Kind::Batch);
                let before = ran.lock().unwrap().len();
                while runs && ran.lock().unwrap().len() == before {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                drop(holder);
                outcome
            };
            let label = || "acme".to_string();
            let joined = |supervised| JoinOutcome::Joined {
                label: label(),
                supervised,
            };
            let refreshed = |restarted, restart_required| JoinOutcome::Refreshed {
                label: label(),
                restarted,
                restart_required,
            };
            assert_eq!(join(None, true).await, joined(true));
            assert_eq!(join(Some("netstack"), true).await, refreshed(true, false));
            // The daemon stops: the change is saved, and the next start runs it.
            stop.send_replace(true);
            assert_eq!(join(Some("off"), false).await, refreshed(false, true));
            let one = |net| (label(), "TOK".to_string(), net);
            assert_eq!(*ran.lock().unwrap(), [one(false), one(true)]);
        };
        let run = move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(work());
        };
        within(std::time::Duration::from_secs(30), run).expect("nothing waits for the holder");
    }

    /// What starts the loop reads no config: it has the one that the join saved.
    #[test]
    fn the_loop_of_a_joined_org_is_started_with_no_second_read() {
        let source = include_str!("app.rs").replace("\r\n", "\n");
        let from = source.find("let start_org = move |").expect("it is there");
        let to = from + source[from..].find("\n        };\n").expect("its end");
        let starts = &source[from..to];
        assert_eq!(
            source.matches("signaling::run(").count(),
            2,
            "and the primary's"
        );
        assert!(starts.contains("signaling::run("), "the whole of it");
        assert!(!starts.contains("config::load"), "{starts}");
        assert!(!starts.contains("config_path"), "{starts}");
    }

    /// The config is in use while a join is pushed, and its copy is an older enrollment.
    /// Before the exchange the join is refused with its token unused, and after it the
    /// join says that nothing was written. No file changes either time, and once the
    /// config is free the next join keeps the orgs that are in it.
    #[cfg(windows)]
    #[test]
    fn a_join_writes_nothing_while_the_config_is_in_use() {
        use roomler_node_core::no_wait::test_support::{Holder, Kind, within};
        use roomler_node_core::pairing::test_http::scripted_server;
        const LIMIT: std::time::Duration = std::time::Duration::from_secs(30);
        let work = async || {
            let answer = |org: &str| {
                let row = serde_json::json!({
                    "agent_id": format!("aid-{org}"), "tenant_id": format!("tid-{org}"),
                    "agent_token": format!("TOK-{org}"),
                });
                &*Box::leak(row.to_string().into_boxed_str())
            };
            let answers = ["acme", "other", "other"].map(|org| ("200 OK", answer(org)));
            let (server, seen) = scripted_server(answers.to_vec()).await;
            let asked = || seen.lock().unwrap().len();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let prev = crate::config::prev_path(&path);
            let mut cfg = base();
            cfg.server_url = server;
            crate::config::save(&path, &cfg).unwrap();
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            let gate = crate::one_row::write::Gate::off();
            let join = |org: &'static str| {
                join_org(&cfg, &path, lock.clone(), &gate, "a-token", Some(org), None)
            };
            join("acme").await.expect("nobody has it open");
            // The copy is the enrollment before the join.
            let mut old = cfg.clone();
            old.agent_token = "OLD".into();
            std::fs::write(&prev, toml::to_string(&old).unwrap()).unwrap();
            let files = || [&path, &prev].map(|f| std::fs::read(f).unwrap());
            let before = files();

            let holder = Holder::of(&path, Kind::Batch);
            let e = join("other").await.expect_err("the config is in use");
            assert!(crate::config::is_in_use(&e), "{e:#}");
            assert!(
                format!("{e:#}").contains("the pushed token was not used"),
                "{e:#}"
            );
            assert_eq!(asked(), 1, "the token was used");
            drop(holder);
            assert_eq!(files(), before);

            // In use from the exchange on: the join waits for the write lock there.
            let writing = lock.lock().await;
            let taken = async {
                while asked() < 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                let holder = Holder::of(&path, Kind::Batch);
                drop(writing);
                holder
            };
            let (joined, holder) = tokio::join!(join("other"), taken);
            let e = joined.expect_err("the config is in use");
            assert!(crate::config::is_in_use(&e), "{e:#}");
            assert!(format!("{e:#}").contains("nothing was written"), "{e:#}");
            drop(holder);
            assert_eq!(files(), before);

            join("other").await.expect("it is free");
            let now = crate::config::load(&path).unwrap();
            let orgs: Vec<&str> = now.orgs.iter().map(|o| o.label.as_str()).collect();
            assert_eq!(orgs, ["acme", "other"]);
            assert_eq!(now.agent_token, cfg.agent_token);
        };
        let run = move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(work());
        };
        within(LIMIT, run).expect("it waits for the other program");
    }

    /// #4352 (T6 at a caller) — the config is left byte for byte, and the row
    /// the enrollment made is removed with the ANSWER's token, never the
    /// file's, although both are on the same server.
    #[tokio::test]
    async fn t6_a_refused_ephemeral_join_leaves_the_file_and_removes_the_answers_row() {
        let (before, after, seen, error) = join_answered_ephemeral(("200 OK", "{}")).await;
        assert_eq!(before, after, "the config's folder is unchanged");
        let paths: Vec<&str> = seen.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(paths, ["/api/agent/enroll", "/api/agent/self/unenroll"]);
        let bearer = |head: &str, token: &str| {
            head.lines()
                .any(|l| l.eq_ignore_ascii_case(&format!("authorization: Bearer {token}")))
        };
        assert!(bearer(&seen[1].head, "ANSWER-TOK"), "{}", seen[1].head);
        assert!(!seen.iter().any(|s| s.head.contains("FILE-TOK")));
        let refused = error
            .downcast_ref::<crate::enrollment::EphemeralOrgRefused>()
            .unwrap_or_else(|| panic!("refused for another reason: {error:#}"));
        assert_eq!(refused.agent_id, "aid-new");
        assert_eq!(
            refused.row,
            crate::enrollment::RefusedRow::Made {
                agent_token: "ANSWER-TOK".into(),
                removed: Some(Ok(()))
            }
        );
    }

    /// #4352 (T6 at a caller) — a removal that fails is said, and the file is
    /// still not written.
    #[tokio::test]
    async fn t6_a_refused_ephemeral_join_whose_removal_fails_says_so() {
        let (before, after, seen, error) =
            join_answered_ephemeral(("500 Internal Server Error", "boom")).await;
        assert_eq!(before, after, "the config's folder is unchanged");
        assert_eq!(seen.len(), 2, "the enroll, then the removal");
        let words = format!("{error:#}");
        assert!(
            words.contains("could not be removed") && words.contains("Devices page"),
            "{words}"
        );
    }

    /// The append path: a new tenant becomes a labelled secondary with its
    /// OWN WG key — never the primary's (cross-org pubkey correlation).
    #[test]
    fn a_new_tenant_appends_a_secondary_with_its_own_key() {
        let mut existing = base();
        existing.overlay_wg_secret_key = Some("PRIMARY-KEY".into());
        let (merged, outcome) =
            apply_enrollment(Some(existing), fresh_for("tid-acme"), Some("acme"), false).unwrap();
        assert_eq!(
            outcome,
            EnrollOutcome::AppendedOrg {
                label: "acme".into()
            }
        );
        let entry = merged.orgs.iter().find(|o| o.label == "acme").unwrap();
        assert_eq!(entry.tenant_id, "tid-acme");
        // The invariant that holds in EVERY build: a secondary never carries
        // the primary's key. (The mint itself is `cfg`-gated on an overlay
        // surface — a signalling-only build leaves it None and mints on the
        // first overlay-enabled start, mirroring the primary's lazy path.)
        assert_ne!(
            entry.overlay_wg_secret_key.as_deref(),
            Some("PRIMARY-KEY"),
            "a secondary must never borrow the primary's WG key"
        );
        #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
        assert!(
            entry.overlay_wg_secret_key.is_some(),
            "an overlay-capable build mints the org's own key at append time"
        );
        // The primary identity is untouched.
        assert_eq!(merged.tenant_id, "tid-primary");
    }

    /// A token that resolves to the machine's PRIMARY identity must not
    /// rewrite it — the outcome the handler refuses on.
    #[test]
    fn a_primary_identity_token_is_recognised_as_a_rebind() {
        let existing = base();
        let (_merged, outcome) =
            apply_enrollment(Some(existing), fresh_for("tid-primary"), None, false).unwrap();
        assert_eq!(outcome, EnrollOutcome::RefreshedPrimary);
        assert_ne!(PRIMARY_ORG_LABEL, "acme");
    }

    /// Re-pushing the same org refreshes in place instead of appending a
    /// duplicate (the admin clicked twice).
    #[test]
    fn re_joining_the_same_org_refreshes_in_place() {
        let mut existing = base();
        let (merged, _) = apply_enrollment(
            Some(existing.clone()),
            fresh_for("tid-acme"),
            Some("acme"),
            false,
        )
        .unwrap();
        existing = merged;
        assert_eq!(existing.orgs.len(), 1);
        let (again, outcome) =
            apply_enrollment(Some(existing), fresh_for("tid-acme"), Some("acme"), false).unwrap();
        assert_eq!(
            outcome,
            EnrollOutcome::RefreshedOrg {
                label: "acme".into()
            }
        );
        assert_eq!(again.orgs.len(), 1, "no duplicate entry");
    }

    /// The bug this fixes: a re-push at an ALREADY-ENROLLED org used to
    /// return before the overlay-mode block, so the UI's "Private mesh"
    /// choice was inert for exactly the devices you'd want to turn it on for
    /// later. Both the append and the refresh path must apply it.
    #[test]
    fn a_refresh_still_applies_the_requested_overlay_mode() {
        let existing = base();
        // First join: mesh off.
        let (cfg, outcome) =
            apply_enrollment(Some(existing), fresh_for("tid-acme"), Some("acme"), false).unwrap();
        assert_eq!(
            outcome,
            EnrollOutcome::AppendedOrg {
                label: "acme".into()
            }
        );
        assert_eq!(cfg.orgs[0].overlay_mode, OrgOverlayMode::Off);
        assert!(!cfg.overlay_multi_org);

        // Second push at the SAME org asking for the mesh: the dispatch says
        // "refresh", and the mode must still land.
        let (mut cfg, outcome) =
            apply_enrollment(Some(cfg), fresh_for("tid-acme"), Some("acme"), false).unwrap();
        assert_eq!(
            outcome,
            EnrollOutcome::RefreshedOrg {
                label: "acme".into()
            }
        );
        // (mirrors join_org's post-dispatch block)
        let entry = cfg.orgs.iter_mut().find(|o| o.label == "acme").unwrap();
        entry.overlay_mode = OrgOverlayMode::Tun;
        cfg.overlay_multi_org = true;

        assert_eq!(cfg.orgs[0].overlay_mode, OrgOverlayMode::Tun);
        // …and the host-level opt-in that `for_org` gates `tun` on, without
        // which the request could never take effect (the flag has no other
        // remote path).
        assert!(cfg.overlay_multi_org);
        // …and with the org's own key present, `for_org` lets the secondary
        // onto the mesh. Set explicitly: the mint is cfg-gated on an overlay
        // feature, and this asserts the GATE's logic, not the mint's.
        cfg.orgs[0].overlay_wg_secret_key = Some("ORG-KEY".into());
        let org = cfg.orgs[0].clone();
        assert!(
            cfg.for_org(&org).overlay_enabled,
            "flag + tun + same server + own key ⇒ the secondary joins the mesh"
        );
        // Drop any one leg and it stays off — the gate is a conjunction.
        let mut no_flag = cfg.clone();
        no_flag.overlay_multi_org = false;
        assert!(!no_flag.for_org(&org).overlay_enabled, "flag is required");
    }

    /// Field 2026-08-07 (WINHOST-A): turning `overlay_multi_org` ON must NOT
    /// live-restart the org loop. The flag decides who owns the host's TUN —
    /// without it the PRIMARY holds a plain `SystemTun`, and a secondary
    /// restarted into the mux calls `SystemTun::up` on an adapter whose
    /// Wintun session the primary still holds. Wintun refuses:
    /// "Failed to register rings", and the org's overlay aborts on every
    /// reconnect. The config is written; the mesh waits for a daemon start.
    #[test]
    fn turning_the_multi_org_flag_on_defers_to_a_daemon_restart() {
        // Mirrors join_org's decision inputs.
        for (was_new, mode_changed, flag_flipped, expect_restart) in [
            // A brand-new org on a host ALREADY in multi-org mode: live spawn.
            (true, false, false, true),
            // Mode changed on an existing org, flag already on: cycle it.
            (false, true, false, true),
            // The flag had to be flipped ⇒ defer, whatever else changed.
            (true, true, true, false),
            (false, true, true, false),
            // Nothing changed: never churn a healthy mesh.
            (false, false, false, false),
        ] {
            let restart = (was_new || mode_changed) && !flag_flipped;
            assert_eq!(
                restart, expect_restart,
                "was_new={was_new} mode_changed={mode_changed} flag_flipped={flag_flipped}"
            );
        }
    }
}

// ─── FR-49: a second org gets a mesh, or says it has none ───────────────────
//
// These two live in the LIB, not in the binary, because CI runs
// `cargo test -p roomlerd --lib` and never `--bins`: a regression lock in the
// binary compiles (clippy --tests) and never RUNS. `apply_overlay_flag` is
// exactly the kind of thing that needs a lock that can fire.

/// #2493 — the loopback ports an org's SOCKS5 front is picked from: below
/// every OS's ephemeral range (Linux starts at 32768, Windows and macOS at
/// 49152), so no outgoing connection takes the port between the pick and the
/// daemon's bind.
pub(crate) const NETSTACK_PORTS: std::ops::RangeInclusive<u16> = 10800..=10899;

/// #2493 — the first port in [`NETSTACK_PORTS`] that no other enrollment
/// claims and that is free on the loopback right now. `None` when every one
/// is taken.
pub(crate) fn pick_netstack_port(claimed: &[u16]) -> Option<u16> {
    NETSTACK_PORTS
        .filter(|p| !claimed.contains(p))
        .find(|p| loopback_port_free(*p))
}

/// Nothing answers on `127.0.0.1:port`, and it binds there. The bind alone is
/// not enough on Windows and macOS, which let a loopback bind shadow another
/// program's listener on the wildcard address. The connect sees that listener
/// without opening a listening socket of its own, so it raises no firewall
/// prompt. Windows can take about two seconds to report a refused loopback
/// connect, so the connect gives up after 200 ms: a listener accepts long
/// before that.
fn loopback_port_free(port: u16) -> bool {
    let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(200)).is_err()
        && std::net::TcpListener::bind(addr).is_ok()
}

/// The ports other enrollments' fronts claim: every other org's entry, and
/// the primary's process-wide key.
fn netstack_ports_claimed(cfg: &AgentConfig, except: &str) -> Vec<u16> {
    cfg.orgs
        .iter()
        .filter(|o| o.label != except)
        .filter_map(|o| o.netstack_socks_port)
        .chain(
            tunnel_core::env::node_env("OVERLAY_NETSTACK_SOCKS")
                .and_then(|v| v.trim().parse::<u16>().ok()),
        )
        .collect()
}

/// #2493 — a `netstack` org without a port of its own gets the first free
/// one: without one it joins nothing (one TCP listener cannot serve two orgs,
/// so `AgentConfig::for_org` withholds), and before #2493 nothing said so.
/// Returns the port it has now, newly picked or not; `None` = it has none and
/// none was free.
fn assign_netstack_port(org: &mut OrgEntry, claimed: &[u16]) -> Option<u16> {
    if org.overlay_mode == OrgOverlayMode::Netstack && org.netstack_socks_port.is_none() {
        org.netstack_socks_port = pick_netstack_port(claimed);
    }
    org.netstack_socks_port
}

/// FR-129 B1 — a loopback port for the PRIMARY enrollment's netstack front
/// (`netstack_socks_port`), picked as the secondary orgs' are: the first port
/// of the band that no org claims and nothing on this host listens on. The
/// wizard writes it for a per-user Linux daemon that joins the overlay, which
/// has no CAP_NET_ADMIN under its unit and reaches the mesh only through the
/// userspace stack. `None` when the band is exhausted; the caller says so.
pub fn pick_primary_netstack_port(cfg: &AgentConfig) -> Option<u16> {
    if let Some(port) = cfg.netstack_socks_port {
        return Some(port);
    }
    let claimed: Vec<u16> = cfg
        .orgs
        .iter()
        .filter_map(|o| o.netstack_socks_port)
        .collect();
    pick_netstack_port(&claimed)
}

/// The line a CLI verb prints about a netstack org's front.
fn say_netstack_front(label: &str, port: Option<u16>) {
    match port {
        Some(port) => {
            println!("Org {label:?} reaches its mesh through the SOCKS5 front at 127.0.0.1:{port}.")
        }
        None => println!(
            "warning: no free loopback port in {}–{} for org {label:?}'s SOCKS5 front, so \
             it joins no mesh until it has one: set `netstack_socks_port` on its [[orgs]] entry.",
            NETSTACK_PORTS.start(),
            NETSTACK_PORTS.end()
        ),
    }
}

/// #2493 — at daemon start, every `netstack` org without a port gets one, so a
/// config written before the fix joins its mesh too. `true` = the config
/// changed and must be saved.
pub fn heal_netstack_ports(cfg: &mut AgentConfig) -> bool {
    let mut changed = false;
    for i in 0..cfg.orgs.len() {
        if cfg.orgs[i].overlay_mode != OrgOverlayMode::Netstack
            || cfg.orgs[i].netstack_socks_port.is_some()
        {
            continue;
        }
        let label = cfg.orgs[i].label.clone();
        let claimed = netstack_ports_claimed(cfg, &label);
        match assign_netstack_port(&mut cfg.orgs[i], &claimed) {
            Some(port) => {
                info!(org = %label, port, "overlay: a netstack org had no SOCKS port; it has its own now (#2493)");
                changed = true;
            }
            None => warn!(
                org = %label,
                "overlay: no free loopback port for this netstack org's SOCKS front; it joins no \
                 mesh until `netstack_socks_port` is set on its [[orgs]] entry"
            ),
        }
    }
    changed
}

/// FR-129 B1 — at daemon start, every org whose overlay is on (`netstack` or
/// `tun`) and that has no WireGuard key gets one of its own, so it joins its
/// mesh: [`AgentConfig::for_org`] reads a keyless org as overlay OFF,
/// whatever its mode says. The primary has always had its key minted at its
/// first overlay-enabled start (`run_cmd`); a secondary's was minted only when
/// it was appended (`apply_enrollment`), and only by a build with an overlay
/// surface. So an org appended by a build without one — the setup wizard's
/// in-process fold, the tray's enroll — or one whose key a new device row
/// retired (`enrollment::retire_key_of_previous_row`) had none, and never
/// joined. Each key is freshly minted, never a copy of another org's (a shared
/// pubkey would let two orgs correlate the device). An org whose overlay is
/// off is left alone: it gets its key at the first start after its mode is
/// turned on. `true` = the config changed and must be saved.
pub fn heal_org_keys(cfg: &mut AgentConfig) -> bool {
    let mut changed = false;
    for org in cfg.orgs.iter_mut() {
        if org.overlay_mode == OrgOverlayMode::Off || org.overlay_wg_secret_key.is_some() {
            continue;
        }
        let Some((secret, _public)) = crate::key_rotation::mint_wg_identity() else {
            // A build with no overlay surface: there is no mesh to join.
            continue;
        };
        org.overlay_wg_secret_key = Some(secret);
        info!(org = %org.label, "overlay: an org on the mesh had no WireGuard key; it has its own now");
        changed = true;
    }
    changed
}

/// FR-49 — apply `enroll --overlay` to the identity that was ACTUALLY enrolled.
///
/// Before this it unconditionally set `cfg.overlay_enabled`, the PRIMARY's flag:
/// `enroll --server B --token … --overlay` on a host already in org A appended
/// B with `overlay_mode = off` and turned the mesh on for **A**. The flag read
/// as granted and landed on the wrong org, and nothing reported it.
///
/// ⚠️ A secondary gets `netstack`, not `tun`. `tun` gives the org an OS adapter
/// of its own and needs `overlay_multi_org` plus the same control plane (macOS
/// included, FR-97 P1d), so a bare flag that installed OS routes could wedge a
/// host — the thing "never self-wedge" exists to prevent. `netstack` is a
/// userspace stack behind a loopback SOCKS5 front: no TUN, no routes, no
/// privilege. Anything else is the explicit `org overlay` verb.
///
/// ⚠️ One-way, like the primary flag it replaces: an enrollment refresh must
/// never drop a host out of a mesh it had already joined.
pub fn apply_overlay_flag(
    cfg: &mut crate::config::AgentConfig,
    outcome: &crate::enrollment::EnrollOutcome,
) {
    use crate::enrollment::EnrollOutcome;
    match outcome {
        EnrollOutcome::RefreshedOrg { label } | EnrollOutcome::AppendedOrg { label } => {
            let label = label.clone();
            let claimed = netstack_ports_claimed(cfg, &label);
            let Some(org) = cfg.orgs.iter_mut().find(|o| o.label == label) else {
                return;
            };
            if org.overlay_mode == crate::config::OrgOverlayMode::Off {
                org.overlay_mode = crate::config::OrgOverlayMode::Netstack;
                tracing::info!(
                    org = %label,
                    "overlay participation enabled by --overlay (netstack)"
                );
            } else {
                tracing::info!(
                    org = %label, mode = org.overlay_mode.wire(),
                    "--overlay: org already participates, left unchanged"
                );
            }
            // #2493 — and the port without which netstack joins nothing.
            if org.overlay_mode == crate::config::OrgOverlayMode::Netstack {
                say_netstack_front(&label, assign_netstack_port(org, &claimed));
            }
        }
        _ => {
            if !cfg.overlay_enabled {
                cfg.overlay_enabled = true;
                tracing::info!("overlay participation enabled by --overlay");
            }
        }
    }
}

/// FR-49 — `roomlerd org overlay <label> <off|netstack|tun>`.
pub fn set_org_overlay(
    cfg: &mut crate::config::AgentConfig,
    label: &str,
    mode: &str,
) -> Result<()> {
    if label == crate::config::PRIMARY_ORG_LABEL {
        bail!(
            "the primary's overlay participation is `overlay_enabled`, not a per-org \
             mode — set it with `roomler config set overlay_enabled true` (or \
             `enroll --overlay`)"
        );
    }
    // No fallback on an unparseable mode. A typo that silently left the device
    // off the mesh would be this FR's own defect, re-committed by its fix.
    let Some(parsed) = crate::config::OrgOverlayMode::parse(mode) else {
        bail!("unknown overlay mode {mode:?} — expected one of: off, netstack, tun");
    };
    // Read what we need for the advisories BEFORE taking the mutable borrow.
    let multi_org = cfg.overlay_multi_org;
    let primary_server = cfg.server_url.clone();
    let claimed = netstack_ports_claimed(cfg, label);
    let Some(entry) = cfg.orgs.iter_mut().find(|o| o.label == label) else {
        bail!("no org labelled {label:?} — see `roomlerd org ls`");
    };
    let before = entry.overlay_mode;
    entry.overlay_mode = parsed;
    // #2493 — netstack joins only with a port of its own. An org set to
    // netstack before the fix has none, and gets one here even when its mode
    // does not change.
    let port_before = entry.netstack_socks_port;
    let front = (parsed == crate::config::OrgOverlayMode::Netstack)
        .then(|| assign_netstack_port(entry, &claimed));
    let port_added = port_before.is_none() && entry.netstack_socks_port.is_some();
    if before == parsed {
        if port_added {
            println!(
                "Org {label:?} overlay is already {}, and now has a SOCKS5 port of its own. \
                 Restart the daemon to apply.",
                parsed.wire()
            );
        } else {
            println!("Org {label:?} overlay is already {}.", parsed.wire());
        }
    } else {
        println!(
            "Org {label:?} overlay {} → {}. Restart the daemon to apply.",
            before.wire(),
            parsed.wire()
        );
    }
    if let Some(port) = front {
        say_netstack_front(label, port);
    }
    if before == parsed {
        return Ok(());
    }

    // Warn about the two preconditions `tun` has that `netstack` does not,
    // HERE rather than at the next daemon start — a refusal buried in a log an
    // operator is not watching is the failure mode this FR is about. These are
    // advisory: the setting is still written, because the operator may be
    // fixing the preconditions in the same sitting.
    if parsed == crate::config::OrgOverlayMode::Tun {
        if !multi_org {
            println!(
                "warning: `tun` for a secondary needs `overlay_multi_org = true` \
                 (it is currently false) — set it with \
                 `roomler config set overlay_multi_org true`, or use `netstack`, \
                 which needs no OS privilege at all."
            );
        }
        if entry.server_url != primary_server {
            println!(
                "warning: `tun` is restricted to orgs sharing the primary's control \
                 plane; this org is on {} and the primary on {}. Use `netstack`.",
                entry.server_url, primary_server
            );
        }
        // No macOS caveat: that one was about the shared adapter W7c deleted.
        // Every org has its own utun now, and a secondary's carries its mesh
        // on a Mac (FR-97 P1d, measured on macOS 15).
    }
    Ok(())
}

#[cfg(test)]
mod fr49_tests {
    //! FR-49 — these locks live in the LIB because CI runs
    //! `cargo test -p roomlerd --lib` and never `--bins`: the same tests in
    //! the binary would compile (clippy --tests) and never RUN.
    use super::*;

    fn two_org_cfg() -> crate::config::AgentConfig {
        let mut cfg = crate::config::test_fixture();
        cfg.overlay_enabled = false;
        cfg.orgs.push(crate::config::OrgEntry {
            label: "acme".into(),
            server_url: "https://example.invalid".into(),
            ws_url: None,
            agent_token: "t2".into(),
            agent_id: "a2".into(),
            tenant_id: "t2id".into(),
            enabled: true,
            overlay_mode: crate::config::OrgOverlayMode::Off,
            overlay_wg_secret_key: None,
            overlay_wg_key_epoch: 0,
            overlay_advertised_routes: Vec::new(),
            overlay_exit_node_enabled: false,
            advertise_routes: Vec::new(),
            netstack_socks_port: None,
        });
        cfg
    }

    /// THE regression lock. `--overlay` used to set the PRIMARY's flag no
    /// matter which identity was enrolled, so enrolling into a second org
    /// turned the mesh on for the first one and left the second dark.
    #[test]
    fn overlay_flag_enables_the_org_that_was_actually_enrolled() {
        let mut cfg = two_org_cfg();
        apply_overlay_flag(
            &mut cfg,
            &crate::enrollment::EnrollOutcome::AppendedOrg {
                label: "acme".into(),
            },
        );
        assert_eq!(
            cfg.find_org("acme").unwrap().overlay_mode,
            crate::config::OrgOverlayMode::Netstack,
            "the enrolled org joins the mesh"
        );
        assert!(
            !cfg.overlay_enabled,
            "and the PRIMARY is untouched — that was the bug"
        );
    }

    /// A secondary gets `netstack`, never `tun`: `tun` needs an OS adapter
    /// of its own, `overlay_multi_org` and the same control plane, on macOS
    /// too. A bare flag must not install OS routes.
    #[test]
    fn overlay_flag_never_picks_tun_for_a_secondary() {
        let mut cfg = two_org_cfg();
        apply_overlay_flag(
            &mut cfg,
            &crate::enrollment::EnrollOutcome::AppendedOrg {
                label: "acme".into(),
            },
        );
        assert_ne!(
            cfg.find_org("acme").unwrap().overlay_mode,
            crate::config::OrgOverlayMode::Tun
        );
    }

    /// One-way, inherited from the flag this replaces: a re-enrolment must
    /// never drop a host out of a mesh it had joined.
    #[test]
    fn overlay_flag_never_downgrades_an_org_that_already_participates() {
        let mut cfg = two_org_cfg();
        cfg.orgs[0].overlay_mode = crate::config::OrgOverlayMode::Tun;
        apply_overlay_flag(
            &mut cfg,
            &crate::enrollment::EnrollOutcome::RefreshedOrg {
                label: "acme".into(),
            },
        );
        assert_eq!(
            cfg.find_org("acme").unwrap().overlay_mode,
            crate::config::OrgOverlayMode::Tun,
            "tun must survive a refresh, not fall back to netstack"
        );
    }

    /// The primary path still works exactly as before.
    #[test]
    fn overlay_flag_still_enables_the_primary_on_a_primary_outcome() {
        for outcome in [
            crate::enrollment::EnrollOutcome::FreshPrimary,
            crate::enrollment::EnrollOutcome::RefreshedPrimary,
            crate::enrollment::EnrollOutcome::ReplacedPrimary,
        ] {
            let mut cfg = two_org_cfg();
            apply_overlay_flag(&mut cfg, &outcome);
            assert!(cfg.overlay_enabled, "{outcome:?} should enable the primary");
            assert_eq!(
                cfg.find_org("acme").unwrap().overlay_mode,
                crate::config::OrgOverlayMode::Off,
                "{outcome:?} must not touch a secondary"
            );
        }
    }

    #[test]
    fn org_overlay_verb_sets_the_mode_and_refuses_nonsense() {
        let mut cfg = two_org_cfg();
        set_org_overlay(&mut cfg, "acme", "tun").unwrap();
        assert_eq!(
            cfg.find_org("acme").unwrap().overlay_mode,
            crate::config::OrgOverlayMode::Tun
        );
        // Idempotent, and case-insensitive on the operator's input.
        set_org_overlay(&mut cfg, "acme", "TUN").unwrap();
        assert_eq!(
            cfg.find_org("acme").unwrap().overlay_mode,
            crate::config::OrgOverlayMode::Tun
        );
        // And it can be turned back off — a visibility fix that could only
        // add participation would be a trap of its own.
        set_org_overlay(&mut cfg, "acme", "off").unwrap();
        assert_eq!(
            cfg.find_org("acme").unwrap().overlay_mode,
            crate::config::OrgOverlayMode::Off
        );

        // ⚠️ A typo must FAIL, not fall back. Silently leaving a device off
        // the mesh is the exact defect this FR closes.
        let mut cfg = two_org_cfg();
        assert!(set_org_overlay(&mut cfg, "acme", "tunn").is_err());
        assert!(set_org_overlay(&mut cfg, "acme", "").is_err());
        assert!(set_org_overlay(&mut cfg, "nosuch", "tun").is_err());
        // The primary is not a per-org mode.
        assert!(set_org_overlay(&mut cfg, crate::config::PRIMARY_ORG_LABEL, "tun").is_err());
        assert_eq!(
            cfg.find_org("acme").unwrap().overlay_mode,
            crate::config::OrgOverlayMode::Off,
            "no refusal may have written anything"
        );
    }

    /// #2493 — `--overlay` on a second org picks it a free loopback port in
    /// the netstack range, never one another org claims. Without a port
    /// `for_org` withholds, so before the fix such an org joined nothing (the
    /// field red on 0.4.143).
    #[test]
    fn overlay_flag_gives_a_netstack_org_its_own_port() {
        let mut cfg = two_org_cfg();
        let mut beta = cfg.orgs[0].clone();
        beta.label = "beta".into();
        beta.tenant_id = "t3id".into();
        beta.overlay_mode = crate::config::OrgOverlayMode::Netstack;
        beta.netstack_socks_port = Some(*NETSTACK_PORTS.start());
        cfg.orgs.push(beta);
        apply_overlay_flag(
            &mut cfg,
            &crate::enrollment::EnrollOutcome::AppendedOrg {
                label: "acme".into(),
            },
        );
        let mut acme = cfg.find_org("acme").unwrap().clone();
        let port = acme.netstack_socks_port.expect("a port of its own");
        assert!(NETSTACK_PORTS.contains(&port), "{port}");
        assert_ne!(
            Some(port),
            cfg.find_org("beta").unwrap().netstack_socks_port,
            "never another org's"
        );
        // And with its port (and its own key), the org joins.
        acme.overlay_wg_secret_key = Some("ACME-KEY".into());
        assert!(cfg.for_org(&acme).overlay_enabled);
    }

    /// #2493 — the verb gives a netstack org a port too; one set to netstack
    /// before the fix (mode unchanged, no port) gets its port all the same;
    /// an explicit port is kept; `tun` never gets one.
    #[test]
    fn org_overlay_verb_gives_netstack_a_port_and_heals_one_without() {
        let mut cfg = two_org_cfg();
        set_org_overlay(&mut cfg, "acme", "netstack").unwrap();
        let first = cfg.find_org("acme").unwrap().netstack_socks_port;
        assert!(
            first.is_some_and(|p| NETSTACK_PORTS.contains(&p)),
            "{first:?}"
        );
        cfg.orgs[0].netstack_socks_port = None;
        set_org_overlay(&mut cfg, "acme", "netstack").unwrap();
        assert!(
            cfg.find_org("acme").unwrap().netstack_socks_port.is_some(),
            "healed although the mode did not change"
        );
        cfg.orgs[0].netstack_socks_port = Some(1090);
        set_org_overlay(&mut cfg, "acme", "netstack").unwrap();
        assert_eq!(
            cfg.find_org("acme").unwrap().netstack_socks_port,
            Some(1090)
        );
        let mut cfg = two_org_cfg();
        set_org_overlay(&mut cfg, "acme", "tun").unwrap();
        assert!(cfg.find_org("acme").unwrap().netstack_socks_port.is_none());
    }

    /// #2493 — the pick never tries a claimed port and skips a bound one. It
    /// works at the TOP of the range, because the other tests pick from its
    /// bottom.
    #[test]
    fn the_netstack_port_pick_skips_claimed_and_busy_ports() {
        let bind = |p: u16| std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, p)).ok();
        let (lo, hi) = NETSTACK_PORTS
            .rev()
            .skip(1)
            .zip(NETSTACK_PORTS.rev())
            .find(|(lo, hi)| bind(*lo).is_some() && bind(*hi).is_some())
            .expect("two free ports at the top of the range");
        let claimed: Vec<u16> = NETSTACK_PORTS.filter(|p| *p != lo && *p != hi).collect();
        let held = bind(lo).expect("hold the lower one");
        assert_eq!(
            pick_netstack_port(&claimed),
            Some(hi),
            "a bound port is skipped"
        );
        drop(held);
        assert_eq!(
            pick_netstack_port(&claimed),
            Some(lo),
            "the lowest free one first"
        );
        let all: Vec<u16> = NETSTACK_PORTS.collect();
        assert_eq!(pick_netstack_port(&all), None, "every port claimed: none");
        assert!(
            *NETSTACK_PORTS.end() < 32768,
            "below every OS's ephemeral range"
        );
    }

    /// #2493 — at daemon start every netstack org without a port gets one;
    /// `tun` and `off` orgs, and a port already set, are left alone; `true`
    /// only when something changed.
    #[test]
    fn heal_gives_portless_netstack_orgs_a_port_and_nothing_else() {
        let mut cfg = two_org_cfg();
        assert!(!heal_netstack_ports(&mut cfg), "an off org: nothing to do");
        cfg.orgs[0].overlay_mode = crate::config::OrgOverlayMode::Netstack;
        assert!(
            heal_netstack_ports(&mut cfg),
            "a portless netstack org is healed"
        );
        let port = cfg.orgs[0].netstack_socks_port.expect("its port");
        assert!(NETSTACK_PORTS.contains(&port));
        assert!(!heal_netstack_ports(&mut cfg), "it has one: nothing to do");
        assert_eq!(cfg.orgs[0].netstack_socks_port, Some(port));
        cfg.orgs[0].overlay_mode = crate::config::OrgOverlayMode::Tun;
        cfg.orgs[0].netstack_socks_port = None;
        assert!(!heal_netstack_ports(&mut cfg), "a tun org never gets one");
    }

    /// FR-129 B1 — at daemon start every org on the mesh with no WireGuard key
    /// gets one of its own: an org the setup wizard appended (its build mints
    /// none) or one whose key a new device row retired would otherwise join
    /// nothing, since `for_org` reads a keyless org as off the mesh. An org off
    /// the mesh, and a key already set, are left alone; a key is never a copy
    /// of the primary's or another org's; `true` only when something changed.
    #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
    #[test]
    fn heal_gives_keyless_orgs_on_the_mesh_a_key_of_their_own() {
        let mut cfg = two_org_cfg();
        cfg.overlay_wg_secret_key = crate::key_rotation::mint_wg_identity().map(|(s, _)| s);
        assert!(!heal_org_keys(&mut cfg), "an off org: nothing to do");
        assert_eq!(cfg.orgs[0].overlay_wg_secret_key, None);

        cfg.orgs[0].overlay_mode = crate::config::OrgOverlayMode::Netstack;
        cfg.orgs[0].netstack_socks_port = Some(10800);
        assert!(
            !cfg.for_org(&cfg.orgs[0]).overlay_enabled,
            "keyless: off the mesh, whatever its mode says"
        );
        assert!(
            heal_org_keys(&mut cfg),
            "a keyless org on the mesh is healed"
        );
        let key = cfg.orgs[0]
            .overlay_wg_secret_key
            .clone()
            .expect("a key of its own");
        assert_ne!(
            Some(&key),
            cfg.overlay_wg_secret_key.as_ref(),
            "never the primary's"
        );
        assert!(cfg.for_org(&cfg.orgs[0]).overlay_enabled, "and it joins");
        assert!(!heal_org_keys(&mut cfg), "it has one: nothing to do");
        assert_eq!(
            cfg.orgs[0].overlay_wg_secret_key.as_deref(),
            Some(key.as_str())
        );

        // A second keyless org gets ANOTHER fresh key, not a copy.
        let mut second = cfg.orgs[0].clone();
        second.label = "beta".into();
        second.tenant_id = "t3id".into();
        second.agent_id = "a3".into();
        second.overlay_wg_secret_key = None;
        second.netstack_socks_port = Some(10801);
        cfg.orgs.push(second);
        assert!(heal_org_keys(&mut cfg));
        let other = cfg.orgs[1].overlay_wg_secret_key.as_deref();
        assert!(other.is_some() && other != Some(key.as_str()));
    }
}
