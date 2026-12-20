// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! Fleet RPC end-to-end: the browser/API leg driven against a live `TestApp`
//! with the real `roomlerd` library on the other end.
//!
//! What these lock is the thing unit tests can't: that the four gates are
//! actually wired into the ONE path a command takes, that a refusal is a
//! result rather than a hang, and that every attempt — allowed or denied —
//! leaves an audit row. A gate that exists in `authorize()` but is bypassed
//! by some other route into the push would pass every unit test and fail
//! here.

use crate::fixtures::test_app::TestApp;
use roomlerd::{config::AgentConfig, encode::EncoderPreference, enrollment, signaling};
use serde_json::{Value, json};
use std::time::Duration;
use tunnel_core::transport::webrtc_dc::Gather;

/// A command that prints `hello` on whichever shell the host defaults to.
/// CI is Linux, the dev box is Windows, and the agent resolves `""` to the
/// host's own default — so the test has to speak both.
fn echo_hello() -> &'static str {
    if cfg!(windows) {
        "Write-Output hello"
    } else {
        "echo hello"
    }
}

/// Spawn the agent signalling loop, mirroring `run_cmd`'s wiring. Local copy
/// rather than a shared helper because this module needs to vary the config
/// (`exec_enabled`) per test, which is the whole point of gate 4.
pub(crate) fn spawn_agent(
    cfg: AgentConfig,
    stop_rx: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let connected = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (view_tx, _view_rx) = tokio::sync::watch::channel(Default::default());
        let broker = roomlerd::consent::ConsentBroker::new(
            roomlerd::consent::Mode::AutoGrant,
            std::env::temp_dir().join(format!("roomler-exec-consent-{}", cfg.agent_id)),
        )
        .expect("consent broker init");
        // Read before `cfg` is moved into the call below.
        let exec_enabled = cfg.exec_enabled;
        let remote_config_enabled = cfg.remote_config_enabled;
        let _ = signaling::run(
            // #4611 — every session peer this loop builds gathers on loopback.
            signaling::OrgCtx::primary(roomlerd::token_slot::TokenSlot::new(
                cfg.agent_token.clone(),
            ))
            .with_rc_gather(Gather::LoopbackOnly),
            // FR-43 P2b — no GUI-worker delegation in tests: `Off` is not a
            // stub but the real production value on every platform except a
            // macOS daemon supervising a worker, or the worker it supervises.
            roomlerd::delegate::Delegation::Off,
            cfg,
            EncoderPreference::Software,
            stop_rx,
            connected,
            view_tx,
            Default::default(),
            broker,
            roomlerd::tunnel::client_mgr::TunnelClientHub::new_with(
                "test".into(),
                Gather::LoopbackOnly,
            ),
            // Remote config: tests never PUSH one, but the live `exec_enabled`
            // must still be SEEDED from the config this agent was handed —
            // which is exactly what `main.rs` does. Hardcoding `false` made the
            // harness disagree with production about gate 4, so every test that
            // sets `cfg.exec_enabled = true` was answered "remote execution is
            // disabled on this device".
            roomlerd::remote_config::RemoteConfigServices::new(
                std::path::PathBuf::from("unused-in-tests.toml"),
                std::sync::Arc::new(tokio::sync::Mutex::new(())),
                exec_enabled,
                remote_config_enabled,
            ),
            // FR-27 — the live remote-control session registry. Tests never
            // read it back, but the signalling loop registers into it, so a
            // fresh one per harness is the honest value (not a shared global
            // that would leak sessions between tests).
            roomlerd::rc_sessions::RcSessionRegistry::new(),
        )
        .await;
    })
}

pub(crate) async fn enrol(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    machine_id: &str,
) -> AgentConfig {
    let et: Value = app
        .auth_post(
            &format!("/api/tenant/{}/agent/enroll-token", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    enrollment::enroll(enrollment::EnrollInputs {
        server_url: &app.base_url,
        enrollment_token: et["enrollment_token"].as_str().unwrap(),
        machine_id,
        machine_name: "Exec test host",
        install: None,
        program: enrollment::EnrollingProgram::new(
            enrollment::EnrollingProgramName::Roomlerd,
            env!("CARGO_PKG_VERSION"),
        ),
    })
    .await
    .expect("agent enrollment")
}

/// Wait for the agent's row to report online — the exec push needs a live WS,
/// not just an enrolled row.
pub(crate) async fn wait_online(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    agent_id: &str,
) {
    for _ in 0..80 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let row: Value = app
            .auth_get(
                &format!("/api/tenant/{}/agent/{}", seeded.tenant_id, agent_id),
                &seeded.admin.access_token,
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if row["is_online"].as_bool() == Some(true) {
            return;
        }
    }
    panic!("agent never came online");
}

pub(crate) async fn set_org_exec(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    on: bool,
) {
    let resp = app
        .auth_put(
            &format!("/api/tenant/{}/exec-settings", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .json(&json!({ "remote_exec_enabled": on }))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "org switch: {:?}",
        resp.status()
    );
}

pub(crate) async fn set_device_policy(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    agent_id: &str,
    body: Value,
) {
    let resp = app
        .auth_put(
            &format!(
                "/api/tenant/{}/agent/{}/exec-policy",
                seeded.tenant_id, agent_id
            ),
            &seeded.admin.access_token,
        )
        .json(&body)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "policy: {:?}", resp.status());
}

async fn run_exec(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    token: &str,
    agent_id: &str,
    command: &str,
) -> Value {
    let resp = app
        .auth_post(
            &format!("/api/tenant/{}/agent/{}/exec", seeded.tenant_id, agent_id),
            token,
        )
        .json(&json!({ "command": command, "timeout_ms": 20_000 }))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "exec route returned {:?} — a POLICY refusal must be a 200 with an \
         error body, not a transport failure",
        resp.status()
    );
    resp.json().await.unwrap()
}

pub(crate) async fn audit_rows(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
) -> Vec<Value> {
    let body: Value = app
        .auth_get(
            &format!("/api/tenant/{}/exec-audit", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    body["items"].as_array().cloned().unwrap_or_default()
}

/// The happy path, end to end: all four gates open, a real process runs on the
/// agent side, its stdout comes back, and the attempt is audited.
#[tokio::test]
async fn exec_runs_a_command_and_audits_it() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("execok").await;
    let mut cfg = enrol(&app, &seeded, "mach-exec-ok").await;
    // Gate 4 — the device owner allows it.
    cfg.exec_enabled = true;

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = spawn_agent(cfg.clone(), stop_rx);
    wait_online(&app, &seeded, &cfg.agent_id).await;

    set_org_exec(&app, &seeded, true).await;
    set_device_policy(
        &app,
        &seeded,
        &cfg.agent_id,
        json!({ "mode": "on", "consent_mode": "auto" }),
    )
    .await;

    let out = run_exec(
        &app,
        &seeded,
        &seeded.admin.access_token,
        &cfg.agent_id,
        echo_hello(),
    )
    .await;

    assert_eq!(out["error"], Value::Null, "command should have run: {out}");
    assert_eq!(out["exit_code"], json!(0));
    assert!(
        out["stdout"].as_str().unwrap_or_default().contains("hello"),
        "stdout was {:?}",
        out["stdout"]
    );

    let rows = audit_rows(&app, &seeded).await;
    assert_eq!(rows.len(), 1, "exactly one attempt should be recorded");
    assert_eq!(rows[0]["denied"], Value::Null);
    assert_eq!(rows[0]["exit_code"], json!(0));
    assert_eq!(rows[0]["command"], json!(echo_hello()));
    assert_eq!(rows[0]["source"], json!("ui"));

    // Ids and timestamps must be plain strings, not bson extended JSON.
    // Serialising `ExecAuditEvent` straight to the client yields
    // `{"$oid": …}` / `{"$date": …}`, which no client here parses — the audit
    // table would render `[object Object]` for every id.
    assert!(
        rows[0]["agent_id"].is_string(),
        "agent_id must be a hex string, got {:?}",
        rows[0]["agent_id"]
    );
    assert!(
        rows[0]["user_id"].is_string(),
        "user_id must be a hex string, got {:?}",
        rows[0]["user_id"]
    );
    assert!(
        rows[0]["at"].is_string(),
        "at must be an RFC3339 string, got {:?}",
        rows[0]["at"]
    );
    assert_eq!(rows[0]["agent_id"], json!(cfg.agent_id));

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

/// A non-zero exit is a RESULT, not an error: `error` stays null and the code
/// passes through. The console and the CLI both key off that distinction.
#[tokio::test]
async fn nonzero_exit_is_not_an_error() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("execexit").await;
    let mut cfg = enrol(&app, &seeded, "mach-exec-exit").await;
    cfg.exec_enabled = true;

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = spawn_agent(cfg.clone(), stop_rx);
    wait_online(&app, &seeded, &cfg.agent_id).await;

    set_org_exec(&app, &seeded, true).await;
    set_device_policy(
        &app,
        &seeded,
        &cfg.agent_id,
        json!({ "mode": "on", "consent_mode": "auto" }),
    )
    .await;

    let out = run_exec(
        &app,
        &seeded,
        &seeded.admin.access_token,
        &cfg.agent_id,
        "exit 3",
    )
    .await;
    assert_eq!(
        out["error"],
        Value::Null,
        "a failing command is not a refusal"
    );
    assert_eq!(out["exit_code"], json!(3));

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

/// Gate 1 — the org kill-switch. Off by DEFAULT, so this also proves the
/// feature is inert until an org owner deliberately turns it on.
#[tokio::test]
async fn gate1_org_switch_off_denies_and_is_audited() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("execgate1").await;
    let mut cfg = enrol(&app, &seeded, "mach-exec-g1").await;
    cfg.exec_enabled = true;

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = spawn_agent(cfg.clone(), stop_rx);
    wait_online(&app, &seeded, &cfg.agent_id).await;

    // Device fully open; ONLY the org switch is shut (never touched — this is
    // the default state of a fresh tenant).
    set_device_policy(
        &app,
        &seeded,
        &cfg.agent_id,
        json!({ "mode": "on", "consent_mode": "auto" }),
    )
    .await;

    let out = run_exec(
        &app,
        &seeded,
        &seeded.admin.access_token,
        &cfg.agent_id,
        echo_hello(),
    )
    .await;
    assert!(
        out["error"]
            .as_str()
            .unwrap_or_default()
            .contains("organization"),
        "expected an org-level refusal, got {out}"
    );
    assert_eq!(out["exit_code"], Value::Null);

    let rows = audit_rows(&app, &seeded).await;
    assert_eq!(rows.len(), 1, "a REFUSAL must be audited too");
    assert_eq!(rows[0]["denied"], json!("org_disabled"));

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

/// Gate 2 — the caller's permission. The seeded `member` holds
/// `DEFAULT_MEMBER`, which deliberately excludes `EXEC_DEVICE`.
#[tokio::test]
async fn gate2_missing_permission_denies() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("execgate2").await;
    let mut cfg = enrol(&app, &seeded, "mach-exec-g2").await;
    cfg.exec_enabled = true;

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = spawn_agent(cfg.clone(), stop_rx);
    wait_online(&app, &seeded, &cfg.agent_id).await;

    set_org_exec(&app, &seeded, true).await;
    set_device_policy(
        &app,
        &seeded,
        &cfg.agent_id,
        json!({ "mode": "on", "consent_mode": "auto" }),
    )
    .await;

    // Everything open EXCEPT the caller's role.
    let out = run_exec(
        &app,
        &seeded,
        &seeded.member.access_token,
        &cfg.agent_id,
        echo_hello(),
    )
    .await;
    assert!(
        out["error"]
            .as_str()
            .unwrap_or_default()
            .contains("permission"),
        "expected a permission refusal, got {out}"
    );

    let rows = audit_rows(&app, &seeded).await;
    assert_eq!(rows[0]["denied"], json!("no_permission"));
    assert_eq!(
        rows[0]["user_id"],
        json!(seeded.member.id),
        "the audit row must name WHO was refused"
    );

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

/// Gate 3 — the device's own policy, which is `off` on every device that
/// existed before the feature.
#[tokio::test]
async fn gate3_device_policy_off_denies() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("execgate3").await;
    let mut cfg = enrol(&app, &seeded, "mach-exec-g3").await;
    cfg.exec_enabled = true;

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = spawn_agent(cfg.clone(), stop_rx);
    wait_online(&app, &seeded, &cfg.agent_id).await;

    set_org_exec(&app, &seeded, true).await;
    // Device policy deliberately NOT set — the enrolled default must refuse.

    let out = run_exec(
        &app,
        &seeded,
        &seeded.admin.access_token,
        &cfg.agent_id,
        echo_hello(),
    )
    .await;
    assert!(
        out["error"].as_str().unwrap_or_default().contains("device"),
        "expected a device-level refusal, got {out}"
    );

    let rows = audit_rows(&app, &seeded).await;
    assert_eq!(rows[0]["denied"], json!("device_disabled"));

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

/// Gate 4 — the device's own `exec_enabled`. The server says yes to
/// everything; the AGENT refuses, and that refusal has to travel back as a
/// result rather than as silence, or the caller would hang out its deadline.
#[tokio::test]
async fn gate4_agent_local_switch_off_denies() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("execgate4").await;
    let cfg = enrol(&app, &seeded, "mach-exec-g4").await;
    assert!(
        !cfg.exec_enabled,
        "a freshly enrolled device must default to exec_enabled=false"
    );

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = spawn_agent(cfg.clone(), stop_rx);
    wait_online(&app, &seeded, &cfg.agent_id).await;

    set_org_exec(&app, &seeded, true).await;
    set_device_policy(
        &app,
        &seeded,
        &cfg.agent_id,
        json!({ "mode": "on", "consent_mode": "auto" }),
    )
    .await;

    let out = run_exec(
        &app,
        &seeded,
        &seeded.admin.access_token,
        &cfg.agent_id,
        echo_hello(),
    )
    .await;
    assert!(
        out["error"]
            .as_str()
            .unwrap_or_default()
            .contains("disabled on this device"),
        "expected the agent's own refusal, got {out}"
    );
    assert_eq!(out["exit_code"], Value::Null);

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

/// A shell the device's policy doesn't list is refused BEFORE anything is
/// pushed — the narrowing is real, not decorative.
#[tokio::test]
async fn shell_allowlist_is_enforced() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("execshell").await;
    let mut cfg = enrol(&app, &seeded, "mach-exec-shell").await;
    cfg.exec_enabled = true;

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = spawn_agent(cfg.clone(), stop_rx);
    wait_online(&app, &seeded, &cfg.agent_id).await;

    set_org_exec(&app, &seeded, true).await;
    set_device_policy(
        &app,
        &seeded,
        &cfg.agent_id,
        json!({ "mode": "on", "consent_mode": "auto", "shells": ["nushell"] }),
    )
    .await;

    let resp = app
        .auth_post(
            &format!(
                "/api/tenant/{}/agent/{}/exec",
                seeded.tenant_id, cfg.agent_id
            ),
            &seeded.admin.access_token,
        )
        .json(&json!({ "shell": "bash", "command": "id", "timeout_ms": 10_000 }))
        .send()
        .await
        .unwrap();
    let out: Value = resp.json().await.unwrap();
    assert!(
        out["error"].as_str().unwrap_or_default().contains("shell"),
        "expected a shell refusal, got {out}"
    );

    let rows = audit_rows(&app, &seeded).await;
    assert_eq!(rows[0]["denied"], json!("shell_not_allowed"));

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

/// A device that is enrolled but has no live WS can't be pushed to. The
/// caller must get a prompt "offline", not a deadline-length wait.
#[tokio::test]
async fn offline_device_fails_fast() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("execoffline").await;
    let cfg = enrol(&app, &seeded, "mach-exec-offline").await;
    // Deliberately never start the signalling loop.

    set_org_exec(&app, &seeded, true).await;
    set_device_policy(
        &app,
        &seeded,
        &cfg.agent_id,
        json!({ "mode": "on", "consent_mode": "auto" }),
    )
    .await;

    let started = std::time::Instant::now();
    let out = run_exec(
        &app,
        &seeded,
        &seeded.admin.access_token,
        &cfg.agent_id,
        echo_hello(),
    )
    .await;
    assert!(
        out["error"]
            .as_str()
            .unwrap_or_default()
            .contains("offline"),
        "expected an offline refusal, got {out}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "an offline device must fail fast, took {:?}",
        started.elapsed()
    );

    let rows = audit_rows(&app, &seeded).await;
    assert_eq!(rows[0]["denied"], json!("offline"));
}

/// Cross-tenant: a device enrolled in org A must not be reachable through
/// org B's route even by someone who knows its id.
#[tokio::test]
async fn cross_tenant_exec_is_refused() {
    let app = TestApp::spawn().await;
    let a = app.seed_tenant("execorga").await;
    let b = app.seed_tenant("execorgb").await;
    let mut cfg = enrol(&app, &a, "mach-exec-xorg").await;
    cfg.exec_enabled = true;

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = spawn_agent(cfg.clone(), stop_rx);
    wait_online(&app, &a, &cfg.agent_id).await;

    set_org_exec(&app, &a, true).await;
    set_org_exec(&app, &b, true).await;
    set_device_policy(
        &app,
        &a,
        &cfg.agent_id,
        json!({ "mode": "on", "consent_mode": "auto" }),
    )
    .await;

    // Org B's admin, org B's route, org A's device.
    let resp = app
        .auth_post(
            &format!("/api/tenant/{}/agent/{}/exec", b.tenant_id, cfg.agent_id),
            &b.admin.access_token,
        )
        .json(&json!({ "command": echo_hello() }))
        .send()
        .await
        .unwrap();
    assert!(
        !resp.status().is_success(),
        "a foreign device must not resolve inside another org, got {:?}",
        resp.status()
    );

    // …and org B's audit must hold nothing: the request never reached the
    // dispatch path, so there is no attempt to record for that org.
    let rows = audit_rows(&app, &b).await;
    assert!(rows.is_empty(), "org B should have no audit rows: {rows:?}");

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

/// A non-member is refused BEFORE the device is looked up, so the response
/// can't be used to enumerate an org's fleet.
///
/// Gate 2 lives inside `authorize` so its refusals are audited — which means
/// without a membership check the handler would reach the device lookup on
/// behalf of a total stranger and hand back device names in the refusal body.
#[tokio::test]
async fn non_member_cannot_enumerate_devices_via_exec() {
    let app = TestApp::spawn().await;
    let a = app.seed_tenant("execmemba").await;
    let b = app.seed_tenant("execmembb").await;
    let cfg = enrol(&app, &a, "mach-exec-memb").await;

    set_org_exec(&app, &a, true).await;
    set_device_policy(
        &app,
        &a,
        &cfg.agent_id,
        json!({ "mode": "on", "consent_mode": "auto" }),
    )
    .await;

    // Org B's admin is a stranger to org A.
    let resp = app
        .auth_post(
            &format!("/api/tenant/{}/agent/{}/exec", a.tenant_id, cfg.agent_id),
            &b.admin.access_token,
        )
        .json(&json!({ "command": echo_hello() }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        403,
        "a non-member must be refused outright, not handed a device name"
    );
    let body = resp.text().await.unwrap_or_default();
    assert!(
        !body.contains("Exec test host"),
        "the refusal must not leak the device name: {body}"
    );

    // The fleet sweep must be closed the same way.
    let resp = app
        .auth_post(
            &format!("/api/tenant/{}/agent/exec", a.tenant_id),
            &b.admin.access_token,
        )
        .json(&json!({ "command": echo_hello() }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 403, "bulk sweep leaks the roster");
}

/// The audit sample is capped, and long output is flagged truncated rather
/// than silently shortened.
#[tokio::test]
async fn long_output_is_capped_and_flagged() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("exectrunc").await;
    let mut cfg = enrol(&app, &seeded, "mach-exec-trunc").await;
    cfg.exec_enabled = true;

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = spawn_agent(cfg.clone(), stop_rx);
    wait_online(&app, &seeded, &cfg.agent_id).await;

    set_org_exec(&app, &seeded, true).await;
    set_device_policy(
        &app,
        &seeded,
        &cfg.agent_id,
        json!({ "mode": "on", "consent_mode": "auto" }),
    )
    .await;

    let flood = if cfg!(windows) {
        "1..3000 | ForEach-Object { 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' }"
    } else {
        "for i in $(seq 1 3000); do echo xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; done"
    };
    let resp = app
        .auth_post(
            &format!(
                "/api/tenant/{}/agent/{}/exec",
                seeded.tenant_id, cfg.agent_id
            ),
            &seeded.admin.access_token,
        )
        .json(&json!({ "command": flood, "timeout_ms": 30_000, "max_output_bytes": 4096 }))
        .send()
        .await
        .unwrap();
    let out: Value = resp.json().await.unwrap();
    assert_eq!(out["truncated"], json!(true), "expected truncation: {out}");
    let len = out["stdout"].as_str().unwrap_or_default().len();
    assert!(len <= 4096, "returned {len} bytes past a 4096 cap");

    let rows = audit_rows(&app, &seeded).await;
    assert_eq!(rows[0]["truncated"], json!(true));
    assert!(
        rows[0]["output_sha256"].as_str().unwrap_or_default().len() == 64,
        "the audit row must carry a full-output hash even when the sample is cut"
    );

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

/// #4254 — a device's exec policy (gate 3, `MANAGE_AGENTS`) and the org's
/// exec switch (gate 1, `MANAGE_TENANT`) decide their bit before they read
/// their body at all: a member without the bit gets the one 403 `forbidden`
/// naming it for a body that does not even parse, the answer a body the route
/// reads gets, and someone outside the org the one `not_a_member`. While they
/// took `Json<T>` as an extractor, axum answered such a body before the
/// handler ran, with a 400, 415 or 422 decided by the body alone.
#[tokio::test]
async fn the_exec_policy_and_the_exec_switch_decide_their_bit_before_a_body_that_does_not_parse() {
    use crate::tunnel_policy_permission_tests::{
        Gate, GatedWrite, assert_no_problems, gate_problems,
    };

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("exec-unparsed").await;
    let other = app.seed_tenant("exec-unparsed-b").await;
    let org = format!("/api/tenant/{}", seeded.tenant_id);
    let fresh = bson::oid::ObjectId::new().to_hex();
    let writes = [
        (
            "MANAGE_AGENTS",
            GatedWrite {
                method: "PUT",
                path: format!("{org}/agent/{fresh}/exec-policy"),
                reads: json!({}),
                refused_field: r#"{"can_originate": "x"}"#,
            },
        ),
        (
            "MANAGE_TENANT",
            GatedWrite {
                method: "PUT",
                path: format!("{org}/exec-settings"),
                reads: json!({ "remote_exec_enabled": false }),
                refused_field: r#"{"remote_exec_enabled": "x"}"#,
            },
        ),
    ];

    let mut wrong = Vec::new();
    for (bit, write) in &writes {
        wrong.extend(
            gate_problems(
                &app,
                "a member without the bit",
                &seeded.member.access_token,
                Gate::Bit(bit),
                write,
            )
            .await,
        );
        wrong.extend(
            gate_problems(
                &app,
                "another org's owner",
                &other.admin.access_token,
                Gate::NotAMember,
                write,
            )
            .await,
        );
    }
    assert_no_problems("answered before the bit", &wrong);
}

/// #4254's control. The org's owner is answered an exec policy or an exec
/// switch that does not parse exactly as axum's `Json` extractor answers it,
/// the status and the plain-text words: the policy's body is read before the
/// device is looked up, as the extractor read it before the handler ran.
#[tokio::test]
async fn a_holder_is_answered_an_exec_write_that_does_not_parse_as_the_json_extractor_answers_it() {
    use crate::tunnel_policy_permission_tests::{assert_no_problems, holder_problems};
    use roomler_ai_mod_fleet::agent_exec::{ExecPolicyBody, OrgExecSettings};

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("exec-unparsed-holder").await;
    let owner = &seeded.admin.access_token;
    let org = format!("/api/tenant/{}", seeded.tenant_id);
    let fresh = bson::oid::ObjectId::new().to_hex();

    let mut wrong = holder_problems::<ExecPolicyBody>(
        &app,
        owner,
        "PUT",
        &format!("{org}/agent/{fresh}/exec-policy"),
        r#"{"can_originate": "x"}"#,
    )
    .await;
    wrong.extend(
        holder_problems::<OrgExecSettings>(
            &app,
            owner,
            "PUT",
            &format!("{org}/exec-settings"),
            r#"{"remote_exec_enabled": "x"}"#,
        )
        .await,
    );
    assert_no_problems("the org's owner", &wrong);
}

// ────────────────────────────────────────────────────────────────────────────
// What a row keeps, and the CLI leg's refusal row
// ────────────────────────────────────────────────────────────────────────────

/// The CLI leg's answer to an origin's `rc:rpc.request`.
const CLI_RESPONSE: &str = "rc:rpc.response";

/// A raw device socket enrolled in `seeded` and online, whose hello says it
/// runs `exec`. What the server sends it is read off the wire.
async fn raw_device(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    machine: &str,
) -> (String, crate::push_deadline_tests::AgentWs) {
    use crate::push_deadline_tests::{caps, connect};
    use crate::tunnel_tests::{enroll_agent, wait_agent_online};
    let (id, token) = enroll_agent(app, seeded, machine, machine).await;
    let ws = connect(app, &token, machine, caps(&["exec"], None)).await;
    wait_agent_online(app, seeded, &id).await;
    (id, ws)
}

/// The origin's `rc:rpc.request`, as its daemon sends one for `roomler exec`,
/// sent and not waited on.
async fn send_cli_exec(
    ws: &mut crate::push_deadline_tests::AgentWs,
    request_id: &str,
    target: &str,
    command: &str,
) {
    use futures::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    let frame = json!({
        "t": "rc:rpc.request",
        "request_id": request_id,
        "target": target,
        "shell": "",
        "command": command,
        "timeout_ms": 20_000,
    });
    ws.send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

/// The lowercase-hex SHA-256 of `s`.
fn sha256_hex(s: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// A burst of `rc:rpc.request` frames the gates refuse writes ONE row for
/// the origin in the window, not one a frame: every inbound frame is a task
/// of its own. Every frame is still answered with its refusal, another
/// origin has its own row, and the HTTP leg's refusals each keep theirs.
#[tokio::test]
async fn a_burst_of_refused_cli_requests_writes_one_row_a_window() {
    use crate::tunnel_tests::read_until;
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("exec-cli-burst").await;
    let (origin, mut origin_ws) = raw_device(&app, &seeded, "exec-burst-origin").await;
    let (target, _target_ws) = raw_device(&app, &seeded, "exec-burst-target").await;
    // The org switch stays off, a fresh org's default: gate 1 refuses all.

    const BURST: usize = 12;
    for i in 0..BURST {
        send_cli_exec(&mut origin_ws, &format!("burst-{i}"), &target, "echo hello").await;
    }
    for _ in 0..BURST {
        let a = read_until(&mut origin_ws, CLI_RESPONSE)
            .await
            .expect("every frame is answered");
        assert!(
            a["error"]
                .as_str()
                .unwrap_or_default()
                .contains("organization"),
            "{a}"
        );
    }
    let rows = audit_rows(&app, &seeded).await;
    assert_eq!(rows.len(), 1, "one refusal row a window: {rows:?}");
    assert_eq!(rows[0]["denied"], json!("org_disabled"));
    assert_eq!(rows[0]["source"], json!("cli"));
    assert_eq!(rows[0]["origin_agent_id"], json!(origin));
    assert_eq!(rows[0]["agent_id"], json!(target));

    // Another origin's refusal is its own row.
    let (other, mut other_ws) = raw_device(&app, &seeded, "exec-burst-other").await;
    send_cli_exec(&mut other_ws, "other-1", &target, "echo hello").await;
    read_until(&mut other_ws, CLI_RESPONSE)
        .await
        .expect("answered");
    let rows = audit_rows(&app, &seeded).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0]["origin_agent_id"], json!(other));

    // The HTTP leg is a person's session: each refusal keeps its row.
    for _ in 0..2 {
        let out = run_exec(
            &app,
            &seeded,
            &seeded.admin.access_token,
            &target,
            echo_hello(),
        )
        .await;
        assert!(out["error"].is_string(), "{out}");
    }
    assert_eq!(audit_rows(&app, &seeded).await.len(), 4);
}

/// A row keeps at most `COMMAND_BYTES` (4096) bytes of the command, cut on a
/// character boundary, with the whole command's length and SHA-256, so a
/// cut command still ties to what was asked. A refusal's row too.
#[tokio::test]
async fn an_over_long_command_is_kept_cut_with_its_length_and_hash() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("exec-long-cmd").await;
    let (target, _target_ws) = raw_device(&app, &seeded, "exec-long-target").await;

    // An odd byte count before the two-byte chars, so the cap falls inside one.
    let command = format!("echo {}", "ä".repeat(6_000));
    let out = run_exec(&app, &seeded, &seeded.admin.access_token, &target, &command).await;
    assert!(out["error"].is_string(), "the org switch is off: {out}");

    let rows = audit_rows(&app, &seeded).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let kept = rows[0]["command"].as_str().expect("command");
    assert!(kept.len() <= 4096, "kept {} bytes", kept.len());
    assert!(kept.len() >= 4095, "kept only {} bytes", kept.len());
    assert!(
        command.starts_with(kept),
        "the row keeps the command's start"
    );
    assert_eq!(rows[0]["command_bytes"], json!(command.len()));
    assert_eq!(rows[0]["command_sha256"], json!(sha256_hex(&command)));
}

/// A request that passes the gates on the CLI leg still writes its row, a
/// refusal in the same window notwithstanding, and the device receives the
/// whole command: only the record of it is cut.
#[tokio::test]
async fn an_authorized_cli_exec_still_writes_its_row() {
    use crate::tunnel_tests::read_until;
    use futures::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("exec-cli-ok").await;
    let (origin, mut origin_ws) = raw_device(&app, &seeded, "exec-ok-origin").await;
    let (target, mut target_ws) = raw_device(&app, &seeded, "exec-ok-target").await;

    // First a refusal (the org switch is off): the window's refusal row.
    send_cli_exec(&mut origin_ws, "refused-1", &target, "echo hello").await;
    let a = read_until(&mut origin_ws, CLI_RESPONSE)
        .await
        .expect("answered");
    assert!(a["error"].is_string(), "{a}");
    assert_eq!(audit_rows(&app, &seeded).await.len(), 1);

    // Then every gate open: the org, the target's policy, the origin's flag.
    set_org_exec(&app, &seeded, true).await;
    set_device_policy(
        &app,
        &seeded,
        &target,
        json!({ "mode": "on", "consent_mode": "auto" }),
    )
    .await;
    set_device_policy(&app, &seeded, &origin, json!({ "can_originate": true })).await;

    let command = format!("echo {}", "y".repeat(6_000));
    send_cli_exec(&mut origin_ws, "ok-1", &target, &command).await;
    let exec = read_until(&mut target_ws, "rc:rpc.exec")
        .await
        .expect("the target is asked");
    assert_eq!(
        exec["command"],
        json!(command),
        "the device receives the whole command"
    );
    let result = json!({
        "t": "rc:rpc.result",
        "request_id": exec["request_id"],
        "exit_code": 0,
        "stdout": "hello\n",
        "duration_ms": 5,
    });
    target_ws
        .send(Message::Text(result.to_string().into()))
        .await
        .unwrap();
    let a = read_until(&mut origin_ws, CLI_RESPONSE)
        .await
        .expect("answered");
    assert_eq!(a["request_id"], json!("ok-1"), "{a}");
    assert_eq!(a["error"], Value::Null, "{a}");
    assert_eq!(a["exit_code"], json!(0), "{a}");

    let rows = audit_rows(&app, &seeded).await;
    assert_eq!(rows.len(), 2, "the refusal's row and the run's: {rows:?}");
    let ran = rows
        .iter()
        .find(|r| r["denied"].is_null())
        .expect("the run's row");
    assert_eq!(ran["exit_code"], json!(0));
    assert_eq!(ran["source"], json!("cli"));
    assert_eq!(ran["origin_agent_id"], json!(origin));
    assert_eq!(ran["agent_id"], json!(target));
    assert_eq!(ran["ran_as"], json!("worker"));
    assert_eq!(ran["output_sample"], json!("hello\n"));
    assert_eq!(ran["command"], json!(&command[..4096]));
    assert_eq!(ran["command_bytes"], json!(command.len()));
    assert_eq!(ran["command_sha256"], json!(sha256_hex(&command)));
}
