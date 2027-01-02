// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5343 — one control connection for each organization, whatever changes.
//!
//! The real daemon, as a process, on a config that names two organizations, and
//! a server this file scripts: it accepts the device's control connections,
//! counts them by organization, and says on them what an administrator does. The
//! real server tells one of two connections of a device to go; this one lets
//! them all stay, so a second loop shows as a second connection at once.
//!
//! Linux, because a daemon there needs nothing but a folder of its own.
#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use roomler_ai_remote_control::signaling::{AgentCloseReason, ServerMsg};
use roomlerd::config::{AgentConfig, OrgOverlayMode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;

const FIRST: &str = "tid-first";
const SECOND: &str = "tid-second";

/// For what has to happen, on a busy runner.
const PATIENCE: Duration = Duration::from_secs(40);
/// Longer than a loop that nobody needs takes to dial.
const QUIET: Duration = Duration::from_secs(4);
/// The primary's loop looks for a new enrollment every minute while its server
/// refuses it (`primary_refused`).
const LOOKED_FOR: Duration = Duration::from_secs(100);

/// One organization's control connections.
#[derive(Default)]
struct Seen {
    /// Up now, with the hello said: what the server says goes to each.
    up: HashMap<usize, mpsc::UnboundedSender<ServerMsg>>,
    /// How many there were, and how many at once at most.
    opened: usize,
    most: usize,
}

#[derive(Clone, Default)]
struct Server(Arc<Mutex<HashMap<String, Seen>>>);

impl Server {
    async fn start(&self) -> String {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let at = listener.local_addr().unwrap();
        let server = self.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(server.clone().answer(stream));
            }
        });
        format!("http://{at}")
    }

    async fn answer(self, mut stream: TcpStream) {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let Ok(byte) = stream.read_u8().await else {
                return;
            };
            head.push(byte);
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let of = |name: &str| {
            head.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case(name).then(|| value.trim())
            })
        };
        let target = head.split_whitespace().nth(1).unwrap_or_default();
        let tenant = target
            .strip_prefix("/ws?")
            .and_then(|query| query.split('&').find_map(|part| part.strip_prefix("tid=")));
        if let (Some(tenant), Some(key)) = (tenant, of("sec-websocket-key")) {
            let answer = format!(
                "HTTP/1.1 101 Switching Protocols\r\nconnection: Upgrade\r\nupgrade: websocket\r\n\
                 sec-websocket-accept: {}\r\n\r\n",
                derive_accept_key(key.as_bytes())
            );
            if stream.write_all(answer.as_bytes()).await.is_ok() {
                let ws = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
                self.serve(tenant, ws).await;
            }
            return;
        }
        let length = of("content-length").and_then(|v| v.parse().ok());
        let mut body = vec![0; length.unwrap_or(0)];
        let _ = stream.read_exact(&mut body).await;
        // The join's exchange: the device's row in the second organization.
        let (status, body) = if target == "/api/agent/enroll" {
            let row = serde_json::json!({
                "agent_id": "aid-second", "tenant_id": SECOND, "agent_token": "second-again",
            });
            ("200 OK", row.to_string())
        } else {
            ("404 Not Found", String::new())
        };
        let answer = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
             connection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(answer.as_bytes()).await;
    }

    async fn serve(self, tenant: &str, mut ws: WebSocketStream<TcpStream>) {
        let (tell, mut told) = mpsc::unbounded_channel();
        let mut me = None;
        loop {
            tokio::select! {
                frame = ws.next() => match frame {
                    Some(Ok(Message::Text(text))) if me.is_none() && text.contains("rc:agent.hello") => {
                        let mut all = self.0.lock().unwrap();
                        let seen = all.entry(tenant.to_string()).or_default();
                        me = Some(seen.opened);
                        seen.up.insert(seen.opened, tell.clone());
                        seen.opened += 1;
                        seen.most = seen.most.max(seen.up.len());
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => break,
                },
                Some(msg) = told.recv() => {
                    let text = serde_json::to_string(&msg).unwrap();
                    let _ = ws.send(Message::Text(text.into())).await;
                    if matches!(msg, ServerMsg::Goodbye { .. }) {
                        let _ = ws.close(None).await;
                    }
                }
            }
        }
        if let (Some(me), Some(seen)) = (me, self.0.lock().unwrap().get_mut(tenant)) {
            seen.up.remove(&me);
        }
    }

    /// How many of the organization's connections are up, how many were at once at
    /// most, and how many there were.
    fn connections(&self, tenant: &str) -> (usize, usize, usize) {
        let all = self.0.lock().unwrap();
        all.get(tenant)
            .map_or((0, 0, 0), |s| (s.up.len(), s.most, s.opened))
    }

    fn say(&self, tenant: &str, msg: &ServerMsg) {
        let all = self.0.lock().unwrap();
        for tell in all[tenant].up.values() {
            let _ = tell.send(msg.clone());
        }
    }

    /// The administrator puts the device into the second organization's network by
    /// `mode`: what the first one's connection carries.
    fn push(&self, mode: &str) {
        let join = ServerMsg::JoinOrg {
            enrollment_token: "a-token".into(),
            label: Some("second".into()),
            overlay_mode: Some(mode.into()),
        };
        self.say(FIRST, &join);
    }
}

async fn until(what: &str, there: impl FnMut() -> bool) {
    within(PATIENCE, what, there).await;
}

async fn within(patience: Duration, what: &str, mut there: impl FnMut() -> bool) {
    let waited = tokio::time::timeout(patience, async {
        while !there() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    assert!(waited.await.is_ok(), "{what}: not within {patience:?}");
}

/// What the server says when an administrator removed the device.
fn removed() -> ServerMsg {
    ServerMsg::Goodbye {
        reason: AgentCloseReason::AgentDeleted,
        message: "the device was removed".into(),
    }
}

struct Daemon {
    process: tokio::process::Child,
    dir: tempfile::TempDir,
}

impl Daemon {
    /// The daemon on a config that names both organizations, once it is online in
    /// both of them.
    async fn start(server: &Server) -> Self {
        let url = server.start().await;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = roomlerd::config::test_fixture();
        cfg.server_url = url.clone();
        cfg.tenant_id = FIRST.into();
        cfg.agent_id = "aid-first".into();
        cfg.auto_update = Some(false);
        cfg.companion_autostart = false;
        let second = format!(
            "label = \"second\"\nserver_url = \"{url}\"\nagent_token = \"second\"\n\
             agent_id = \"aid-second\"\ntenant_id = \"{SECOND}\"\n"
        );
        cfg.orgs = vec![toml::from_str(&second).unwrap()];
        let path = dir.path().join("config.toml");
        roomlerd::config::save(&path, &cfg).unwrap();
        let run = dir.path().join("run");
        std::fs::create_dir(&run).unwrap();
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();
        let log = std::fs::File::create(dir.path().join("log")).unwrap();
        let process = tokio::process::Command::new(env!("CARGO_BIN_EXE_roomlerd"))
            .arg("--config")
            .arg(&path)
            .arg("run")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", dir.path())
            .env("XDG_RUNTIME_DIR", &run)
            .env("RUST_LOG", "info")
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut daemon = Self { process, dir };
        until("online in both organizations", || {
            assert!(daemon.process.try_wait().unwrap().is_none(), "it went away");
            server.connections(FIRST).0 == 1 && server.connections(SECOND).0 == 1
        })
        .await;
        daemon
    }

    fn saved(&self) -> AgentConfig {
        let text = std::fs::read_to_string(self.dir.path().join("config.toml")).unwrap();
        toml::from_str(&text).unwrap()
    }

    fn is_up(&mut self) -> bool {
        self.process.try_wait().unwrap().is_none()
    }

    fn said(&self, what: &str) -> usize {
        let log = std::fs::read_to_string(self.dir.path().join("log")).unwrap();
        log.matches(what).count()
    }

    /// Waits until the file has the second organization at `mode`.
    async fn has_saved(&self, mode: OrgOverlayMode) {
        until("the change is saved", || {
            self.saved().orgs[0].overlay_mode == mode
        })
        .await;
    }

    /// The service manager's stop. How long the daemon took.
    async fn stop(&mut self) -> Duration {
        let begun = std::time::Instant::now();
        let pid = self.process.id().expect("it runs") as i32;
        // SAFETY: a signal to a child that has not been waited for yet.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        let ended = tokio::time::timeout(PATIENCE, self.process.wait()).await;
        let status = ended.expect("it ends").unwrap();
        assert!(status.success(), "{status}");
        begun.elapsed()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if std::thread::panicking() {
            print_end(&self.dir.path().join("log"));
        }
    }
}

fn print_end(log: &Path) {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    println!("{}", lines[lines.len().saturating_sub(120)..].join("\n"));
}

/// The administrator changes the mode of an organization the daemon started with:
/// one loop runs for it afterwards, the old one ended before it, and the first
/// organization's connection is the one from before. Then two changes in a row, and
/// the daemon's stop.
#[tokio::test]
async fn a_change_of_an_orgs_mode_leaves_it_one_connection() {
    let server = Server::default();
    let mut daemon = Daemon::start(&server).await;

    server.push("netstack");
    daemon.has_saved(OrgOverlayMode::Netstack).await;
    until("the next loop is online", || {
        server.connections(SECOND).2 == 2
    })
    .await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(
        server.connections(SECOND),
        (1, 1, 2),
        "the second organization's connections: up, at once at most, in all"
    );

    // The last of changes in a row is what is saved and what runs.
    server.push("off");
    server.push("netstack");
    server.push("off");
    until("the changes are carried out", || {
        let (up, _, all) = server.connections(SECOND);
        up == 1 && all > 2
    })
    .await;
    tokio::time::sleep(QUIET).await;
    let (up, most, _) = server.connections(SECOND);
    assert_eq!((up, most), (1, 1), "after three changes in a row");
    assert_eq!(daemon.saved().orgs[0].overlay_mode, OrgOverlayMode::Off);
    assert_eq!(
        server.connections(FIRST),
        (1, 1, 1),
        "the first organization heard nothing of it"
    );

    let took = daemon.stop().await;
    assert!(took < Duration::from_secs(8), "the stop took {took:?}");
}

/// The second organization removes the device, whose loop there ends. When it adds
/// the device again, with the daemon still running, the device is online again.
#[tokio::test]
async fn an_org_that_adds_the_device_again_gets_its_loop_back() {
    let server = Server::default();
    let mut daemon = Daemon::start(&server).await;
    server.say(SECOND, &removed());
    until("the loop ends", || server.connections(SECOND).0 == 0).await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(server.connections(SECOND), (0, 1, 1), "it does not dial");

    server.push("off");
    until("online again", || server.connections(SECOND).0 == 1).await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(server.connections(SECOND), (1, 1, 2));
    assert_eq!(server.connections(FIRST), (1, 1, 1));
    daemon.stop().await;
}

/// #5646 — the first organization, the one the daemon runs as, removes the device.
/// The second one keeps it: the same process, on the same connection. When that one
/// removes the device too, nobody is left, and the daemon leaves with 7.
#[tokio::test]
async fn the_first_org_removes_the_device_and_the_second_one_keeps_it() {
    let server = Server::default();
    let mut daemon = Daemon::start(&server).await;
    server.say(FIRST, &removed());
    until("the first one's loop ends", || {
        server.connections(FIRST).0 == 0
    })
    .await;
    tokio::time::sleep(QUIET).await;
    assert!(daemon.is_up(), "the daemon left with the first one");
    assert_eq!(server.connections(FIRST), (0, 1, 1), "it does not dial");
    assert_eq!(
        server.connections(SECOND),
        (1, 1, 1),
        "the second organization heard nothing of it"
    );
    assert_eq!(
        daemon.said("the primary organization refuses this machine"),
        1
    );

    server.say(SECOND, &removed());
    let ended = tokio::time::timeout(PATIENCE, daemon.process.wait()).await;
    let status = ended.expect("nobody is left to serve").unwrap();
    assert_eq!(status.code(), Some(7), "{status}");
}

/// #5646 — the first organization takes the device back while the daemon runs on for
/// the second one: enrolled again, it is online there within a minute, in the same
/// process. Then the service manager's stop is a stop, and no removal.
#[tokio::test]
async fn the_first_org_takes_the_device_back_without_a_restart() {
    let server = Server::default();
    let mut daemon = Daemon::start(&server).await;
    server.say(FIRST, &removed());
    until("the first one's loop ends", || {
        server.connections(FIRST).0 == 0
    })
    .await;

    // What `roomlerd re-enroll` leaves in the file.
    let mut cfg = daemon.saved();
    cfg.agent_token = "first-again".into();
    roomlerd::config::save(&daemon.dir.path().join("config.toml"), &cfg).unwrap();
    within(LOOKED_FOR, "online again", || {
        server.connections(FIRST).0 == 1
    })
    .await;
    assert!(daemon.is_up());
    assert_eq!(server.connections(FIRST), (1, 1, 2));
    assert_eq!(server.connections(SECOND), (1, 1, 1));

    // Refused once more, and stopped while it waits.
    server.say(FIRST, &removed());
    until("the first one's loop ends again", || {
        server.connections(FIRST).0 == 0
    })
    .await;
    let took = daemon.stop().await;
    assert!(took < Duration::from_secs(8), "the stop took {took:?}");
}
