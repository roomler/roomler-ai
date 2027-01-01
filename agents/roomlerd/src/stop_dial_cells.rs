// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5369 — the order to stop, given while the signalling loop connects.
//!
//! The loop is `signaling::run`, in process, as `run_cmd` starts it for an
//! org. Its server is a socket the cell drives by hand: it takes the
//! connection, and says as much or as little as the cell wants. Each cell
//! stops the loop in one of `connect_once`'s waits and reads how long the
//! loop then takes, and what the attempt left behind.
//!
//! A child of `signaling`, so that a cell can read the outage clock.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt;
use roomler_ai_remote_control::models::DisplayInfo;
use roomler_ai_remote_control::upgrade_auth::{self, Carrier};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;

use super::OrgCtx;
use crate::config::AgentConfig;
use crate::host_looks::HostLooks;
use crate::session_setup_cells::{Device, GOODBYE, Logged, viewed};
use crate::token_slot::TokenSlot;

/// The bar: from the order to stop to the loop's end.
const BAR: Duration = Duration::from_secs(1);
/// Longer than any bounded wait of an attempt, so that a loop which does not
/// hear the stop still ends here, and the cell says after how long.
const GIVE_UP: Duration = Duration::from_secs(40);
const PATIENCE: Duration = Duration::from_secs(20);

const HELLO: &str = "rc:agent.hello";
const CLOSE: &str = "close";

/// A server that takes every connection and reads its request. The cell
/// answers, or does not.
struct Server {
    url: String,
    ws: String,
    dials: mpsc::Receiver<Dial>,
}

/// One connection, its request read and nothing answered yet.
struct Dial {
    stream: TcpStream,
    head: String,
}

impl Server {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let at = listener.local_addr().unwrap();
        let (tx, dials) = mpsc::channel(8);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let Ok(byte) = stream.read_u8().await else {
                        break;
                    };
                    head.push(byte);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                if tx.send(Dial { stream, head }).await.is_err() {
                    return;
                }
            }
        });
        Self {
            url: format!("http://{at}"),
            ws: format!("ws://{at}/ws"),
            dials,
        }
    }

    /// The device's next dial.
    async fn next(&mut self) -> Dial {
        tokio::time::timeout(PATIENCE, self.dials.recv())
            .await
            .expect("the device dials within PATIENCE")
            .expect("the server is up")
    }

    /// A config that names this server.
    fn config(&self) -> AgentConfig {
        let mut cfg = crate::config::test_fixture();
        cfg.server_url = self.url.clone();
        cfg.ws_url = Some(self.ws.clone());
        cfg
    }
}

impl Dial {
    /// A 401. With `challenge`, the server's word on the token.
    async fn refuse(mut self, challenge: Option<&str>) {
        let challenge = challenge
            .map(|c| format!("WWW-Authenticate: {c}\r\n"))
            .unwrap_or_default();
        let answer = format!("HTTP/1.1 401 Unauthorized\r\n{challenge}Content-Length: 0\r\n\r\n");
        self.stream.write_all(answer.as_bytes()).await.unwrap();
    }

    /// The upgrade.
    async fn accept(mut self) -> TcpStream {
        let key = self
            .head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-key"))
            .map(|(_, key)| derive_accept_key(key.trim().as_bytes()))
            .expect("the request carries a key");
        let answer = format!(
            "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
             Sec-WebSocket-Accept: {key}\r\n\r\n"
        );
        self.stream.write_all(answer.as_bytes()).await.unwrap();
        self.stream
    }

    /// Whether the device gave this connection up: nothing more comes on it.
    async fn given_up(mut self) -> bool {
        let end = tokio::time::timeout(PATIENCE, self.stream.read(&mut [0; 64])).await;
        matches!(end, Ok(Ok(0) | Err(_)))
    }
}

/// What the device says on an accepted socket: each text's `t`, then its
/// close. The channel ends with the socket. A close is answered, as a server
/// answers it.
fn heard(stream: TcpStream) -> mpsc::Receiver<String> {
    let (tx, said) = mpsc::channel(256);
    tokio::spawn(async move {
        let mut ws = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
        while let Some(Ok(frame)) = ws.next().await {
            let said = match frame {
                Message::Text(text) => serde_json::from_str::<serde_json::Value>(text.as_str())
                    .ok()
                    .and_then(|v| v["t"].as_str().map(str::to_string))
                    .unwrap_or_else(|| "no type".into()),
                Message::Close(_) => CLOSE.into(),
                _ => continue,
            };
            if tx.send(said).await.is_err() {
                return;
            }
        }
    });
    said
}

/// All of it, to the socket's end.
async fn all(mut said: mpsc::Receiver<String>) -> Vec<String> {
    let mut all = Vec::new();
    while let Some(one) = tokio::time::timeout(PATIENCE, said.recv())
        .await
        .expect("the device's socket ends within PATIENCE")
    {
        all.push(one);
    }
    all
}

/// One org's loop.
struct Org {
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
    connected: Arc<AtomicBool>,
    down_since: Arc<AtomicI64>,
    _view: watch::Receiver<tunnel_core::localapi::OverlayView>,
    _dir: tempfile::TempDir,
}

/// A context whose loop asks for no renewal, so its server hears dials only.
fn no_renewal(ctx: OrgCtx) -> OrgCtx {
    ctx.with_renewal(crate::token_renewal::Settings {
        enabled: false,
        ..Default::default()
    })
}

fn secondary(label: &str) -> OrgCtx {
    no_renewal(OrgCtx::secondary(label, TokenSlot::new("tok")))
}

fn start(cfg: AgentConfig, ctx: OrgCtx, stopped: watch::Receiver<bool>) -> Org {
    let dir = tempfile::tempdir().unwrap();
    let (view_tx, view) = watch::channel(tunnel_core::localapi::OverlayView::default());
    let connected = Arc::new(AtomicBool::new(false));
    let down_since = ctx.down_since_ms.clone();
    let task = tokio::spawn(a_loop(&dir, cfg, ctx, stopped, connected.clone(), view_tx));
    Org {
        task,
        connected,
        down_since,
        _view: view,
        _dir: dir,
    }
}

/// `signaling::run` for one org, not polled yet.
fn a_loop(
    dir: &tempfile::TempDir,
    cfg: AgentConfig,
    ctx: OrgCtx,
    stopped: watch::Receiver<bool>,
    connected: Arc<AtomicBool>,
    view_tx: watch::Sender<tunnel_core::localapi::OverlayView>,
) -> impl Future<Output = anyhow::Result<()>> + Send + use<> {
    let broker = crate::consent::ConsentBroker::new(
        crate::consent::Mode::AutoGrant,
        dir.path().join("consent"),
    )
    .unwrap();
    let remote_cfg = crate::remote_config::RemoteConfigServices::new(
        dir.path().join("config.toml"),
        Arc::new(tokio::sync::Mutex::new(())),
        false,
        false,
    );
    super::run(
        ctx,
        crate::delegate::Delegation::Off,
        cfg,
        crate::encode::EncoderPreference::Software,
        stopped,
        connected,
        view_tx,
        Default::default(),
        broker,
        crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
        remote_cfg,
        crate::rc_sessions::RcSessionRegistry::new(),
    )
}

impl Org {
    /// The loop ends, and how long after `asked` it did.
    async fn ends(&mut self, asked: Instant) -> Duration {
        tokio::time::timeout(GIVE_UP, &mut self.task)
            .await
            .expect("the loop still runs GIVE_UP after the stop")
            .expect("no panic")
            .expect("a stop is no error");
        let took = asked.elapsed();
        println!("the loop ended {took:?} after the stop");
        took
    }

    /// Waits until the loop's socket is up: it has read the upgrade's answer.
    async fn is_up(&self) {
        until("the loop is connected", || {
            self.connected.load(Ordering::SeqCst)
        })
        .await;
    }

    /// The attempt that was stopped started no outage.
    fn no_outage(&self) {
        let down = self.down_since.load(Ordering::SeqCst);
        assert_eq!(down, 0, "the stopped attempt is noted as an outage");
        assert!(!self.connected.load(Ordering::SeqCst), "it reads connected");
    }
}

async fn until(what: &str, holds: impl Fn() -> bool) {
    tokio::time::timeout(PATIENCE, async {
        while !holds() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("not within PATIENCE: {what}"));
}

/// Asserts that the loop took no stopped attempt for one that failed on its
/// own, for a connection that closed cleanly, or for a refusal beyond the
/// `refusals` the server gave.
fn no_verdict(logs: &Logged, refusals: usize) {
    for line in [
        FAILED,
        "signaling connection closed cleanly",
        "auth recovered",
    ] {
        assert_eq!(logs.lines_with(line), Vec::<String>::new(), "{line:?}");
    }
    assert_eq!(logs.lines_with(REFUSED).len(), refusals, "refusals counted");
}

/// Moves the runtime's clock past a wait of `by`.
async fn jump(by: Duration) {
    tokio::time::pause();
    tokio::time::advance(by + Duration::from_secs(1)).await;
    tokio::time::resume();
}

const REFUSED: &str = "agent token rejected; will retry";
const FAILED: &str = "signaling connect failed";

/// The server refuses the loop's next `times` dials, and the waits after them
/// are jumped over.
async fn refused(server: &mut Server, logs: &Logged, times: u32) {
    for nth in 1..=times {
        let refusal = Some(upgrade_auth::CHALLENGE_REFUSED);
        server.next().await.refuse(refusal).await;
        let said = || logs.lines_with(REFUSED).len() == nth as usize;
        until("the refusal is noted", said).await;
        jump(super::auth_backoff_for(nth)).await;
    }
}

/// The size of the loop's future, which a debug build moves over the stack in
/// every layer that takes it or a part of it by value. A thread has 2 MiB, a
/// test's as well as one of the daemon's runtime. With the setup's waits held by
/// value in `unless_stopped` too, the future had 86,704 bytes and a loop
/// overflowed that stack.
///
/// Red? Box the wait that grew (`Box::pin` where it is called), and give no
/// thread a larger stack.
#[test]
fn the_loops_future_fits_a_thread_of_the_default_size() {
    const AT_MOST: usize = 56 << 10;
    let dir = tempfile::tempdir().unwrap();
    let (_stop, stopped) = watch::channel(false);
    let (view_tx, _view) = watch::channel(Default::default());
    let cfg = crate::config::test_fixture();
    let connected = Arc::new(AtomicBool::new(false));
    let run = a_loop(&dir, cfg, secondary("size"), stopped, connected, view_tx);
    let size = std::mem::size_of_val(&run);
    println!("the loop's future: {size} bytes");
    assert!(size <= AT_MOST, "the loop's future has {size} bytes");
}

/// Every wait between a connection's start and its loop hears the stop, inside
/// `serving_kept`, or is one of these, with the reason it is not cut.
#[test]
fn every_wait_of_the_setup_hears_the_stop() {
    const UNCUT: [&str; 4] = [
        // Closes what cannot be kept, as the stop itself would: 5 s a session.
        "letkept_sessions=peers.begin_connection(survive)",
        // The goodbye of a stop, with its own bound.
        "close_control_socket(&mutws)",
        // An interval's first tick is there at once.
        "keepalive.tick()",
        "heartbeat.tick()",
    ];
    const HEARS: &str = "unless_stopped(&mutshutdown,Box::pin(";
    let setup: String = include_str!("signaling.rs")
        .split("async fn connect_once(")
        .nth(1)
        .and_then(|rest| rest.split("drop(setup_stage);").next())
        .expect("connect_once and the end of its setup")
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(str::split_whitespace)
        .collect();
    let mut heard = 0;
    let waits: Vec<&str> = setup.split(".await").collect();
    for wait in &waits[..waits.len() - 1] {
        if UNCUT.iter().any(|uncut| wait.ends_with(uncut)) {
            continue;
        }
        let served = wait.rfind("serving_kept(").map(|at| &wait[at..]);
        let hears = served.is_some_and(|call| {
            call.starts_with(&format!("serving_kept({HEARS}"))
                || (call.starts_with("serving_kept(dial,")
                    && wait.contains(&format!("letdial={HEARS}dial));")))
        });
        let tail = wait.char_indices().rev().nth(120).map_or(0, |(at, _)| at);
        assert!(
            hears,
            "a wait that does not hear a stop: …{}",
            &wait[tail..]
        );
        heard += 1;
    }
    assert_eq!(heard, 4, "the dial, the looks, the hello, the overlay");
}

/// The issue's own case: the server takes the connection and never answers,
/// and the stop comes a second into the attempt.
#[test]
fn a_server_that_never_answers_does_not_hold_the_stop() {
    let probe = crate::encode::caps::loop_fixture();
    let logs = Logged::start();
    probe.block_on(async {
        let mut server = Server::start().await;
        let (stop, stopped) = watch::channel(false);
        let mut org = start(server.config(), secondary("silent"), stopped);
        let dial = server.next().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let asked = Instant::now();
        stop.send(true).unwrap();
        let took = org.ends(asked).await;
        assert!(took < BAR, "the loop ended {took:?} after the stop");
        org.no_outage();
        assert!(dial.given_up().await, "the attempt's socket outlives it");
    });
    no_verdict(&logs, 0);
}

/// The attempt's second dial, with the credential in the query: a stop there
/// notes nothing of how this server takes one.
#[test]
fn a_stop_in_the_second_dial_notes_no_carrier() {
    let probe = crate::encode::caps::loop_fixture();
    let logs = Logged::start();
    probe.block_on(async {
        let mut server = Server::start().await;
        let (stop, stopped) = watch::channel(false);
        let mut org = start(server.config(), secondary("redial"), stopped);
        server.next().await.refuse(None).await;
        let again = server.next().await;
        assert!(again.head.contains("token="), "{}", again.head);
        let asked = Instant::now();
        stop.send(true).unwrap();
        let took = org.ends(asked).await;
        assert!(took < BAR, "the loop ended {took:?} after the stop");
        org.no_outage();
        assert_eq!(
            upgrade_auth::query_form_notes().carrier_for(&server.ws),
            Carrier::Header
        );
        assert!(again.given_up().await, "the attempt's socket outlives it");
    });
    no_verdict(&logs, 0);
}

/// A token the server refused, then an attempt the stop ends: the loop does
/// not take the token for accepted. On every platform; the notice itself is
/// the next cell's.
#[test]
fn a_refused_token_is_not_recovered_by_a_stop_while_connecting() {
    let probe = crate::encode::caps::loop_fixture();
    let logs = Logged::start();
    probe.block_on(async {
        let mut server = Server::start().await;
        let (stop, stopped) = watch::channel(false);
        let mut org = start(server.config(), secondary("refused"), stopped);
        refused(&mut server, &logs, 1).await;
        let dial = server.next().await;
        let asked = Instant::now();
        stop.send(true).unwrap();
        let took = org.ends(asked).await;
        assert!(took < BAR, "the loop ended {took:?} after the stop");
        assert!(dial.given_up().await, "the attempt's socket outlives it");
    });
    no_verdict(&logs, 1);
}

/// The person's notice of a refused token, which the primary's loop writes at
/// the third refusal: a stop in the attempt after it leaves it there.
///
/// In a child of this test binary with a home of its own, because the loop
/// writes the notice where the person's own is. Linux alone takes that folder
/// from the environment.
#[cfg(target_os = "linux")]
#[test]
fn a_refused_tokens_notice_outlives_a_stop_while_connecting() {
    const HOME: &str = "STOP_DIAL_CELLS_HOME";
    const CHECKED: &str = "the notice outlived the stop";
    let Some(home) = std::env::var_os(HOME) else {
        let home = tempfile::tempdir().unwrap();
        let name = "a_refused_tokens_notice_outlives_a_stop_while_connecting";
        let module = module_path!().split_once("::").unwrap().1;
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(format!("{module}::{name}"))
            .args(["--exact", "--nocapture", "--test-threads=1"])
            .env(HOME, home.path())
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join("config"))
            .env("XDG_DATA_HOME", home.path().join("data"))
            .output()
            .unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{said}");
        assert!(said.contains(CHECKED), "the child ran the cell: {said}");
        return;
    };
    let notice = crate::notify::attention_path().expect("a folder for the notice");
    assert!(
        notice.starts_with(&home),
        "never the person's own notice: {}",
        notice.display()
    );
    let probe = crate::encode::caps::loop_fixture();
    let logs = Logged::start();
    probe.block_on(async {
        let mut server = Server::start().await;
        let (stop, stopped) = watch::channel(false);
        let ctx = no_renewal(OrgCtx::primary(TokenSlot::new("tok")));
        let mut org = start(server.config(), ctx, stopped);
        refused(&mut server, &logs, 3).await;
        assert!(notice.exists(), "the third refusal wrote the notice");
        let dial = server.next().await;
        let asked = Instant::now();
        stop.send(true).unwrap();
        let took = org.ends(asked).await;
        assert!(took < BAR, "the loop ended {took:?} after the stop");
        assert!(notice.exists(), "the stop took the notice away");
        assert!(dial.given_up().await, "the attempt's socket outlives it");
    });
    no_verdict(&logs, 3);
    println!("{CHECKED}");
}

/// Between two attempts, as before: the loop waits 30 s after a refusal, and
/// ends at the stop.
#[test]
fn a_stop_between_two_attempts_ends_the_wait() {
    let probe = crate::encode::caps::loop_fixture();
    let logs = Logged::start();
    probe.block_on(async {
        let mut server = Server::start().await;
        let (stop, stopped) = watch::channel(false);
        let mut org = start(server.config(), secondary("between"), stopped);
        let refusal = Some(upgrade_auth::CHALLENGE_REFUSED);
        server.next().await.refuse(refusal).await;
        let said = || !logs.lines_with(REFUSED).is_empty();
        until("the refusal is noted", said).await;
        let asked = Instant::now();
        stop.send(true).unwrap();
        let took = org.ends(asked).await;
        assert!(took < BAR, "the loop ended {took:?} after the stop");
    });
    no_verdict(&logs, 1);
}

/// The server's answer and the stop, at the same time and a little apart. The
/// loop ends either way, and the server never holds a device that said hello
/// and no goodbye.
#[test]
fn an_answer_that_comes_with_the_stop_leaves_no_device_behind() {
    let probe = crate::encode::caps::loop_fixture();
    probe.block_on(async {
        for (round, apart) in [0, 0, 0, 0, 1, 2, 5, 20].into_iter().enumerate() {
            let mut server = Server::start().await;
            let (stop, stopped) = watch::channel(false);
            let mut org = start(server.config(), secondary("just"), stopped);
            let stream = server.next().await.accept().await;
            if apart > 0 {
                tokio::time::sleep(Duration::from_millis(apart)).await;
            } else if round % 2 == 1 {
                // The answer is read off the socket in this turn, and the
                // loop runs after the stop is given.
                std::thread::sleep(Duration::from_millis(20));
                tokio::task::yield_now().await;
            }
            let asked = Instant::now();
            stop.send(true).unwrap();
            let said = heard(stream);
            let took = org.ends(asked).await;
            assert!(took < BAR, "round {round}: ended {took:?} after the stop");
            let said = all(said).await;
            let first = said.first().map(String::as_str);
            let last = said.last().map(String::as_str);
            assert!(
                said.is_empty() || (first == Some(HELLO) && last == Some(CLOSE)),
                "round {round}: {said:?}"
            );
            assert!(!org.connected.load(Ordering::SeqCst), "it reads connected");
        }
    });
}

/// The hello waits up to 2 s for its looks at the computer. A stop there ends
/// the attempt before the server hears a word.
#[test]
fn a_stop_during_the_hellos_looks_ends_the_attempt() {
    static ANSWER: AtomicBool = AtomicBool::new(false);
    fn held() -> Option<Vec<DisplayInfo>> {
        let since = Instant::now();
        while !ANSWER.load(Ordering::SeqCst) && since.elapsed() < PATIENCE {
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }
    static LOOKS: HostLooks = HostLooks::new(held, || Some(Vec::new()));

    let probe = crate::encode::caps::loop_fixture();
    let logs = Logged::start();
    probe.block_on(async {
        let mut server = Server::start().await;
        let (stop, stopped) = watch::channel(false);
        let ctx = secondary("looks").with_host_looks(&LOOKS);
        let mut org = start(server.config(), ctx, stopped);
        let said = heard(server.next().await.accept().await);
        org.is_up().await;
        let asked = Instant::now();
        stop.send(true).unwrap();
        let took = org.ends(asked).await;
        ANSWER.store(true, Ordering::SeqCst);
        assert!(took < BAR, "the loop ended {took:?} after the stop");
        org.no_outage();
        assert_eq!(all(said).await, Vec::<String>::new());
    });
    no_verdict(&logs, 0);
}

/// A server that stops reading holds the hello's send for up to 15 s. A stop
/// there ends the attempt, and the server never has the whole hello.
///
/// Not on Windows: there one send hands the system any length at once, so no
/// hello waits.
#[cfg(unix)]
#[test]
fn a_stop_during_the_hellos_send_ends_the_attempt() {
    /// More than the two sockets' buffers hold.
    const LONG: usize = 24 << 20;
    let probe = crate::encode::caps::loop_fixture();
    let logs = Logged::start();
    probe.block_on(async {
        let mut server = Server::start().await;
        let (stop, stopped) = watch::channel(false);
        let mut cfg = server.config();
        cfg.machine_name = "x".repeat(LONG);
        let mut org = start(cfg, secondary("send"), stopped);
        let mut stream = server.next().await.accept().await;
        let first = tokio::time::timeout(PATIENCE, stream.peek(&mut [0; 1])).await;
        assert!(matches!(first, Ok(Ok(1))), "the hello starts: {first:?}");
        let asked = Instant::now();
        stop.send(true).unwrap();
        let took = org.ends(asked).await;
        assert!(took < BAR, "the loop ended {took:?} after the stop");
        org.no_outage();
        let mut arrived = Vec::new();
        let _ = tokio::time::timeout(PATIENCE, stream.read_to_end(&mut arrived)).await;
        assert!(arrived.len() < LONG, "the whole hello arrived");
    });
    no_verdict(&logs, 0);
}

/// The overlay's running node does not take the re-attach: a wait with no
/// bound of its own. A stop there ends the attempt. The server has heard the
/// hello, so it hears the close too, and the node is still its slot's, which
/// is where a stop of a connected loop leaves it.
#[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
#[test]
fn a_stop_while_the_overlay_re_attaches_says_goodbye() {
    let probe = crate::encode::caps::loop_fixture();
    let logs = Logged::start();
    probe.block_on(async {
        let mut server = Server::start().await;
        let (stop, stopped) = watch::channel(false);
        let mut cfg = server.config();
        cfg.tenant_id = "t-5369-re-attach".into();
        let tenant = cfg.tenant_id.clone();
        let mut node = crate::overlay::a_node_that_takes_nothing(&mut cfg);
        let mut org = start(cfg, secondary("overlay"), stopped);
        let mut said = heard(server.next().await.accept().await);
        let first = tokio::time::timeout(PATIENCE, said.recv()).await;
        assert_eq!(first.ok().flatten().as_deref(), Some(HELLO));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let asked = Instant::now();
        stop.send(true).unwrap();
        let took = org.ends(asked).await;
        assert!(took < BAR, "the loop ended {took:?} after the stop");
        org.no_outage();
        assert_eq!(all(said).await, [CLOSE], "the server hears the goodbye");
        assert!(
            crate::overlay::runtime_alive(&tenant),
            "the node lost its slot"
        );
        assert!(node.try_recv().is_ok(), "what filled the node's queue");
        assert!(node.try_recv().is_err(), "a re-attach nobody waits for");
    });
    no_verdict(&logs, 0);
}

/// With no stop in the attempt, as before: the server answers, the device says
/// hello and serves, and a stop then says goodbye.
#[test]
fn with_no_stop_an_attempt_that_is_answered_serves() {
    let probe = crate::encode::caps::loop_fixture();
    let logs = Logged::start();
    probe.block_on(async {
        let mut server = Server::start().await;
        let (stop, stopped) = watch::channel(false);
        let mut org = start(server.config(), secondary("answered"), stopped);
        let mut said = heard(server.next().await.accept().await);
        let first = tokio::time::timeout(PATIENCE, said.recv()).await;
        assert_eq!(first.ok().flatten().as_deref(), Some(HELLO));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(org.connected.load(Ordering::SeqCst), "it still serves");
        assert_eq!(logs.lines_with(FAILED), Vec::<String>::new());
        let asked = Instant::now();
        stop.send(true).unwrap();
        let took = org.ends(asked).await;
        assert!(took < BAR, "the loop ended {took:?} after the stop");
        assert_eq!(all(said).await.last().map(String::as_str), Some(CLOSE));
    });
}

/// With no stop, as before: a server that never answers costs the attempt its
/// 30 s, give or take the room below: it still runs after 26 s and has failed
/// after 32 s. Then an outage begins, and the loop dials again.
#[test]
fn with_no_stop_a_silent_server_costs_the_attempt_its_whole_limit() {
    /// Room for a slow machine before the limit. [`jump`] goes a second further
    /// than it is told, so the two looks are 26 s and 32 s into the attempt.
    const ROOM: Duration = Duration::from_secs(5);
    let probe = crate::encode::caps::loop_fixture();
    let logs = Logged::start();
    probe.block_on(async {
        let mut server = Server::start().await;
        let (stop, stopped) = watch::channel(false);
        let mut org = start(server.config(), secondary("limit"), stopped);
        let dial = server.next().await;
        jump(super::WS_CONNECT_TIMEOUT - ROOM).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(logs.lines_with(FAILED), Vec::<String>::new(), "too soon");
        org.no_outage();
        jump(ROOM).await;
        let failed = || logs.lines_with(FAILED).len() == 1;
        until("the attempt fails at its limit", failed).await;
        let down = org.down_since.load(Ordering::SeqCst);
        assert_ne!(down, 0, "a failed attempt begins an outage");
        assert!(dial.given_up().await, "the attempt's socket outlives it");
        let _again = server.next().await;
        let asked = Instant::now();
        stop.send(true).unwrap();
        org.ends(asked).await;
    });
}

/// Two loops and one stop: the one that is connected and the one that dials a
/// silent server both end, and neither waits for the other. How the daemon ends
/// its loops is the next cell.
#[test]
fn two_organisations_end_at_one_stop() {
    let probe = crate::encode::caps::loop_fixture();
    probe.block_on(async {
        let (mut up, mut silent) = (Server::start().await, Server::start().await);
        let (stop, stopped) = watch::channel(false);
        let mut one = start(up.config(), secondary("up"), stopped.clone());
        let mut two = start(silent.config(), secondary("dials"), stopped);
        let mut said = heard(up.next().await.accept().await);
        let first = tokio::time::timeout(PATIENCE, said.recv()).await;
        assert_eq!(first.ok().flatten().as_deref(), Some(HELLO));
        let dial = silent.next().await;
        let asked = Instant::now();
        stop.send(true).unwrap();
        let (up, dials) = tokio::join!(one.ends(asked), two.ends(asked));
        assert!(up < BAR, "the connected one ended {up:?} after the stop");
        assert!(dials < BAR, "the dialling one ended {dials:?} after it");
        assert_eq!(all(said).await.last().map(String::as_str), Some(CLOSE));
        two.no_outage();
        assert!(dial.given_up().await, "the attempt's socket outlives it");
    });
}

/// A daemon that stops itself while its primary dials a silent server, in
/// `run_cmd`'s own order, on a runtime with threads as the daemon's is: one
/// order to stop, the primary's end, the others' own end within their limit, the
/// abort. The second organisation is connected, and a viewer has a session open
/// there, whose close takes longer than the primary's end. Its server still
/// hears a goodbye.
#[test]
fn a_connected_organisation_says_goodbye_at_a_stop_while_the_primary_dials() {
    let _probe = crate::encode::caps::loop_fixture();
    let daemon = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    daemon.block_on(async {
        let (second, mut plane) = Device::start().await;
        let mut conn = plane.next().await;
        let browser = viewed(&mut conn).await;
        let mut silent = Server::start().await;
        let stopped = second.stopping.subscribe();
        let mut primary = start(silent.config(), secondary("first"), stopped);
        let _dial = silent.next().await;

        let asked = Instant::now();
        second.stopping.send(true).unwrap();
        primary.ends(asked).await;
        let mut others = [second.task];
        let no_stop = std::future::pending();
        let left = crate::runtime_exit::other_loops_end(&mut others, no_stop).await;
        println!("every loop ended {:?} after the stop", asked.elapsed());
        for one in &others {
            one.abort();
        }

        let goodbye = conn.says(&[GOODBYE], PATIENCE).await;
        assert!(goodbye.is_some(), "the second organisation is cut off");
        assert_eq!(left, 0, "it ended by itself");
        let _ = browser.close().await;
    });
}

/// The system's own stop, as it reaches this process: the SIGTERM of launchd and
/// systemd, the event of Windows' service host.
struct System {
    #[cfg(windows)]
    event: crate::win_service::stop_event::HostStopEvent,
}

impl System {
    fn new() -> Self {
        Self {
            #[cfg(windows)]
            event: crate::win_service::stop_event::HostStopEvent::create().unwrap(),
        }
    }

    /// What `run_cmd` listens with.
    async fn stop(&self) {
        #[cfg(windows)]
        let name = Some(self.event.name());
        #[cfg(not(windows))]
        let name = None;
        crate::app::terminate_signal(name, std::path::Path::new("unused")).await;
    }

    /// Asks, and lets the word arrive.
    async fn asks(&self) {
        #[cfg(windows)]
        self.event.signal();
        // SAFETY: raises a signal in this process, which a listener has a handler for.
        #[cfg(unix)]
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The system's stop ends the wait for the other loops whenever it comes: while
/// the primary's loop still ends, between that and the wait, and in the wait. The
/// first is seen by the wait where both are there at one look and the inside arm
/// has it; else the arm for the system's stop has it, which waits for no loop. In
/// a child, because a SIGTERM is for the whole process.
#[test]
fn a_stop_by_the_system_ends_the_wait_for_the_other_loops() {
    const CHILD: &str = "STOP_DIAL_CELLS_SYSTEM_STOP";
    const CHECKED: &str = "the wait ended at the system's stop, whenever it came";
    if std::env::var_os(CHILD).is_none() {
        let name = "a_stop_by_the_system_ends_the_wait_for_the_other_loops";
        return in_a_child(name, CHILD, CHECKED);
    }
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Comes {
        WhileThePrimaryEnds,
        BeforeTheWait,
        InTheWait,
    }
    let logs = Logged::start();
    let daemon = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    daemon.block_on(async {
        for comes in [
            Comes::WhileThePrimaryEnds,
            Comes::BeforeTheWait,
            Comes::InTheWait,
        ] {
            let system = System::new();
            let mut stop = std::pin::pin!(system.stop());
            let early = tokio::time::timeout(Duration::from_millis(50), stop.as_mut());
            assert!(early.await.is_err(), "{comes:?}: it listens, nobody asked");
            let (end, ends) = tokio::sync::oneshot::channel::<()>();
            let mut primary = tokio::spawn(ends);
            let mut others = [tokio::spawn(std::future::pending::<()>())];

            if comes == Comes::WhileThePrimaryEnds {
                system.asks().await;
            }
            end.send(()).unwrap();
            while !primary.is_finished() {
                tokio::task::yield_now().await;
            }
            tokio::select! {
                biased;
                _ = &mut primary => {}
                _ = stop.as_mut() => unreachable!("the primary's end is looked at first"),
            }
            if comes == Comes::BeforeTheWait {
                system.asks().await;
            }
            let begun = Instant::now();
            let asks = async {
                if comes == Comes::InTheWait {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    system.asks().await;
                }
            };
            let wait = crate::runtime_exit::other_loops_end(&mut others, stop.as_mut());
            let (left, ()) = tokio::join!(wait, asks);
            let took = begun.elapsed();
            println!("{comes:?}: the wait ended after {took:?}");
            assert!(took < BAR, "{comes:?}: the wait ended after {took:?}");
            assert_eq!(left, 1, "{comes:?}: the loop is the caller's to end");
            others[0].abort();
        }
    });
    assert_eq!(logs.lines_with("a stop from outside").len(), 3);
    println!("{CHECKED}");
}

/// `run_cmd` waits for the other loops at a stop from inside and at no other: a
/// stop by the system has less time left than what follows the loops can take. One
/// that comes in that wait ends it, heard by what has listened all along, and is
/// not taken for the reason of the stop: that would take an ephemeral device off
/// its organisation at an update.
#[test]
fn only_a_stop_from_inside_waits_for_the_other_loops() {
    const WAITS: &str = "runtime_exit::other_loops_end(&mutorg_tasks,stop).await;";
    const HEARS: &str = "letstop=async{tokio::select!{_=&mutctrl_c=>{}_=&mutsystem_stop=>{}}};";
    const LISTENS: &str = "letmutctrl_c=std::pin::pin!(tokio::signal::ctrl_c());\
        letmutsystem_stop=std::pin::pin!(terminate_signal(stop_event,config_path));\
        tokio::select!{";
    let app: String = include_str!("app.rs")
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(str::split_whitespace)
        .collect();
    let (before, end) = app.split_once("res=sig_task=>{").expect("the inside arm");
    assert!(before.ends_with(LISTENS), "both listen before it");
    let (inside, rest) = end.split_once("_=&mutctrl_c=>{roomlerd::").unwrap();
    let (_, wait) = inside.split_once(HEARS).expect("the wait hears both");
    assert!(wait.starts_with("roomlerd::runtime_exit::other_loops_end("));
    assert!(
        !inside.contains("os_initiated_stop"),
        "it stays our own stop"
    );
    let made = app.matches("terminate_signal(stop_event,config_path)");
    assert_eq!(made.count(), 1, "one listener for both");
    let (heard, waited) = inside.split_once("if*shutdown_rx.borrow(){").unwrap();
    assert!(waited.contains(WAITS), "the inside arm waits for them");
    // #5343 — for a loop that began later as for one of the start's.
    const TAKES: &str = "org_tasks=org_loops.close();";
    let taken = waited.split_once(TAKES).expect("the owner hands them out");
    assert!(taken.1.contains(WAITS), "before the wait");
    assert!(!heard.contains(WAITS), "and only where they heard a stop");
    assert!(
        rest.contains("org_tasks.extend(org_loops.close());fortinorg_tasks{t.abort();}"),
        "then the abort"
    );
    assert_eq!(app.matches(WAITS).count(), 1, "no other stop waits");
}

/// Runs the cell `name` in a child of this test binary, where `env` is set, and
/// reads there that it came to its end.
fn in_a_child(name: &str, env: &str, checked: &str) {
    let module = module_path!().split_once("::").unwrap().1;
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .arg(format!("{module}::{name}"))
        .args(["--exact", "--nocapture", "--test-threads=1"])
        .env(env, "1")
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{said}");
    assert!(said.contains(checked), "the child ran the cell: {said}");
}

/// The loop's first wait, for the encoder probe's first answer, 10 s at most.
/// In a child of this test binary, because every other cell needs the answer in.
#[test]
fn a_stop_ends_the_wait_for_the_encoders_first_answer() {
    const CHILD: &str = "STOP_DIAL_CELLS_NO_ANSWER";
    const CHECKED: &str = "the loop ended with no answer in";
    if std::env::var_os(CHILD).is_none() {
        let name = "a_stop_ends_the_wait_for_the_encoders_first_answer";
        return in_a_child(name, CHILD, CHECKED);
    }
    let probe = crate::encode::caps::unanswered_fixture();
    probe.block_on(async {
        let mut server = Server::start().await;
        let (stop, stopped) = watch::channel(false);
        let mut org = start(server.config(), secondary("probing"), stopped);
        let early = tokio::time::timeout(Duration::from_millis(500), server.dials.recv());
        assert!(early.await.is_err(), "the loop waits before it dials");
        let asked = Instant::now();
        stop.send(true).unwrap();
        let took = org.ends(asked).await;
        assert!(took < BAR, "the loop ended {took:?} after the stop");
        assert!(server.dials.try_recv().is_err(), "it dials no more");
    });
    println!("{CHECKED}");
}

/// A stop that is there when a wait begins, seen before or not, ends it, and the
/// wait is not looked at.
#[tokio::test]
async fn a_stop_that_is_already_there_ends_a_wait() {
    let (stop, mut stopped) = watch::channel(false);
    stop.send(true).unwrap();
    for seen in [false, true] {
        assert_eq!(stopped.has_changed().unwrap(), !seen);
        let never = Box::pin(std::future::pending::<()>());
        let ends = super::unless_stopped(&mut stopped, never);
        let end = tokio::time::timeout(BAR, ends).await.expect("within BAR");
        assert!(matches!(end, Err(super::ConnectError::Stopped)), "{seen}");
    }
    let looked = AtomicBool::new(false);
    let ready = Box::pin(async { looked.store(true, Ordering::SeqCst) });
    let end = super::unless_stopped(&mut stopped, ready).await;
    assert!(matches!(end, Err(super::ConnectError::Stopped)));
    assert!(!looked.load(Ordering::SeqCst), "the stop comes first");
}
