// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
use mongodb::{
    Client, Database,
    error::ErrorKind,
    options::{ClientOptions, ServerAddress},
};
use roomler_ai_api::{build_router, state::AppState};
use roomler_ai_config::Settings;
use roomler_ai_db::indexes::ensure_indexes;
use std::net::SocketAddr;
use tokio::net::TcpListener;

/// A running test application with its own MongoDB database.
pub struct TestApp {
    /// First, so the database goes before the rest of the app is dropped (the
    /// order the old `impl Drop for TestApp` had).
    _drop_db: DropDatabase,
    pub addr: SocketAddr,
    pub base_url: String,
    pub db: Database,
    pub settings: Settings,
    pub client: reqwest::Client,
    /// The server's own state — lets tests drive in-process surfaces the
    /// HTTP API doesn't expose (rc-hub introspection, `shutdown_cleanup`).
    pub state: AppState,
}

/// Install a tracing subscriber ONCE per test binary, only when `RUST_LOG`
/// is set.
///
/// Without this the harness has no subscriber at all, so every `info!` and
/// `warn!` the server emits is discarded — and several of those lines exist
/// precisely to explain a refusal. `/derp` registration is the worst case: it
/// refuses with `info!` and returns, so the symptom is a directory record that
/// silently never appears, and `RUST_LOG=info` does nothing to help you (it
/// cost a long diagnosis in #612). Failures like that are meant to be readable.
///
/// Opt-in rather than always-on: the suite is chatty and most runs don't want
/// it. `with_test_writer` routes through the harness capture, so output shows
/// up under `--nocapture` and stays attached to the failing test otherwise.
/// Keep each `TestApp`'s connection pool tiny.
///
/// Every test builds its OWN `Client` against its OWN database, and the
/// driver's default pool is 10 connections — so a full suite run can ask one
/// mongod for a couple of thousand sockets, each of which is a file
/// descriptor on the server.
///
/// ⚠️ This fixed NOTHING, and the measurement says so. I read `conn1333` in
/// the crash log as "too many connections" and capped the pool; the next run
/// failed identically. Sampling mongod during a run (CI run 32767662554)
/// settled it — connections are FLAT while files explode:
///
/// ```text
///   19:30:34  fds=51    wt_files=14    conns=5   leaked_dbs=0
///   19:30:50  fds=5192  wt_files=5166  conns=11  leaked_dbs=21
/// ```
///
/// 5 166 files for 21 databases is ~246 WiredTiger files per database (one
/// per collection AND per index), so `fds ≈ 26 + 246 × databases` and the
/// 64 000 `nofile` ceiling arrives at ~260 databases — mid-suite. The cause
/// is the teardown that never ran; see `DropDatabase`.
///
/// The cap stays because it is genuinely free: a test needs ~1 connection at
/// a time, so 2 is generous. It is not a fix for anything.
fn cap_pool(opts: &mut ClientOptions) {
    opts.max_pool_size = Some(2);
    opts.min_pool_size = Some(0);
}

/// The port the test MongoDB listens on: `docker-compose.yml`, the CI lane
/// (`integration-tests.yml`) and `database.url`'s default all publish it there.
const TEST_MONGO_PORT: u16 = 27019;
/// Every database a `TestApp` makes starts with this.
const TEST_DB_PREFIX: &str = "roomler_ai_test_";

/// Whether a MongoDB is the throwaway test server, from the addresses the URL
/// names and the databases the server holds. `Err` says why it is not.
///
/// A server-wide setting may be changed on such a server only. The address
/// alone does not prove it: a port-forward puts any server on loopback
/// (`docs/production-mongo-reads.md` puts production on 27017 there). What the
/// server holds does, because a server with anybody's data on it has a
/// database that no test made.
fn throwaway_test_server(hosts: &[ServerAddress], databases: &[String]) -> Result<(), String> {
    for address in hosts {
        let ServerAddress::Tcp { host, port } = address else {
            return Err(format!("{address} is not a TCP address"));
        };
        let loopback = host.eq_ignore_ascii_case("localhost")
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        if !loopback || *port != Some(TEST_MONGO_PORT) {
            return Err(format!(
                "{address} is not port {TEST_MONGO_PORT} on this machine"
            ));
        }
    }
    if hosts.is_empty() {
        return Err("the URL names no server".to_string());
    }
    match databases.iter().find(|name| {
        !matches!(name.as_str(), "admin" | "config" | "local") && !name.starts_with(TEST_DB_PREFIX)
    }) {
        Some(name) => Err(format!("it holds the database {name}, which no test made")),
        None => Ok(()),
    }
}

/// [`throwaway_test_server`] for the server behind `url`, which `client` is
/// connected to. Only reads.
///
/// No server at all ends the test here: it could not run, and going on would
/// spend the driver's 30 s server selection a second time, in every test.
pub(crate) async fn is_throwaway_test_server(client: &Client, url: &str) -> Result<(), String> {
    let hosts = ClientOptions::parse(url)
        .await
        .map_err(|e| format!("its URL does not parse: {e}"))?
        .hosts;
    // The address first, so that a server elsewhere is not even asked.
    throwaway_test_server(&hosts, &[])?;
    let databases = client
        .list_database_names()
        .await
        .map_err(|e| match *e.kind {
            ErrorKind::ServerSelection { .. } => panic!("the test MongoDB does not answer: {e}"),
            _ => format!("it did not list its databases: {e}"),
        })?;
    throwaway_test_server(&hosts, &databases)
}

/// Turns the test server's TTL monitor off (#4894).
///
/// Tests seed rows on fixed days. Once such a day is older than its
/// collection's TTL, the monitor's pass, one a minute, deletes the row in the
/// middle of whichever test it falls into. No test waits for a pass to delete
/// something, and the TTL indexes themselves are still built and read.
///
/// Here and not in the CI job's `docker run`, so that a local run has it too.
/// It holds for the whole mongod until that restarts, so it is done only where
/// [`throwaway_test_server`] says yes. Any other server keeps its monitor, and
/// the test says so in one line, which libtest shows if that test fails.
async fn stop_ttl_monitor(client: &Client, url: &str) {
    let stopped = match is_throwaway_test_server(client, url).await {
        Ok(()) => client
            .database("admin")
            .run_command(bson::doc! { "setParameter": 1, "ttlMonitorEnabled": false })
            .await
            .map(|_| ())
            .map_err(|e| format!("it refused: {e}")),
        Err(why) => Err(why),
    };
    if let Err(why) = stopped {
        eprintln!(
            "this MongoDB's TTL monitor stays as it is ({why}): a row seeded past its TTL can \
             go while its test runs (#4894)"
        );
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the integration tests' log, into the test writer: not a shipped console (root clippy.toml, #3938)"
)]
fn init_tracing() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if std::env::var("RUST_LOG").is_ok() {
            // `try_init` because a global default may already exist; a second
            // install must never abort a test run.
            let _ = tracing_subscriber::fmt()
                .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
                .with_test_writer()
                .try_init();
        }
    });
}

impl TestApp {
    /// Spawn a new test server connected to the test MongoDB.
    ///
    /// Requires a running MongoDB at localhost:27019.
    /// Set ROOMLER__DATABASE__URL env var to override the connection string.
    /// Each test gets a unique database name for isolation.
    pub async fn spawn() -> Self {
        init_tracing();
        let db_name = format!("{TEST_DB_PREFIX}{}", uuid::Uuid::new_v4().simple());

        let mut settings = Settings::load().unwrap_or_else(|_| {
            // Fallback to minimal settings for tests
            test_settings()
        });
        // Allow env var override for database URL
        if let Ok(url) = std::env::var("ROOMLER__DATABASE__URL") {
            settings.database.url = url;
        }
        // FR-127 P1 — Redis too: a dev box whose `:6379` is another project's
        // password-protected instance runs the cluster tests against a
        // throwaway one on another port (`NOAUTH` on the directory read made
        // every two-pod media test build a second island). CI sets neither.
        if let Ok(url) = std::env::var("ROOMLER__REDIS__URL") {
            settings.redis.url = url;
        }
        settings.database.name = db_name.clone();
        // Armed before the first write, so a panic anywhere below still drops it.
        let mut drop_db = DropDatabase::new(&settings.database.url, &db_name);

        let mut client_options = ClientOptions::parse(&settings.database.url)
            .await
            .expect("Failed to parse MongoDB URL");
        cap_pool(&mut client_options);
        let mongo_client =
            Client::with_options(client_options).expect("Failed to create MongoDB client");
        drop_db.closes(&mongo_client);
        stop_ttl_monitor(&mongo_client, &settings.database.url).await;
        let db = mongo_client.database(&db_name);

        ensure_indexes(&db, settings.overlay.multi_block_enabled)
            .await
            .expect("Failed to create indexes");

        // FR-69 P4 — boxed: the server-construction future (every module init,
        // the mediasoup worker pool) is the largest state machine in the crate,
        // and a test that builds several servers in one body carried it inline
        // on the test thread (2 MiB) until `peer_relay_mint_tests` overflowed.
        let app_state = Box::pin(AppState::new(db.clone(), settings.clone()))
            .await
            .expect("Failed to create AppState");
        // FR-69 — the module crates' index sets, after the core plan (the
        // same two steps `main.rs` runs).
        roomler_ai_db::indexes::apply_index_sets(&db, &app_state.modules.index_sets())
            .await
            .expect("Failed to create module indexes");
        let state = app_state.clone();
        let app = build_router(app_state);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind to random port");
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let base_url = format!("http://{}", addr);
        let client = reqwest::Client::builder()
            .cookie_store(true)
            .build()
            .expect("Failed to build HTTP client");

        Self {
            _drop_db: drop_db,
            addr,
            base_url,
            db,
            settings,
            client,
            state,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// Phase A-1 — model TWO pods: two servers over ONE database (and the
    /// one shared Redis at :6379), each with its own pod-local in-memory
    /// state (rc-hub, room manager, …). The second app shortens nothing;
    /// pass a `mutator` applied to BOTH apps' settings for e.g. short
    /// liveness deadlines. A closure works too (FR-115 P4b-2's PoP test hands
    /// both pods the address of a fake PoP it has just bound).
    pub async fn spawn_pair(mutator: impl Fn(&mut Settings) + Clone) -> (Self, Self) {
        init_tracing();
        let shared_db = format!("{TEST_DB_PREFIX}{}", uuid::Uuid::new_v4().simple());
        let run = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        let (db1, pod1) = (shared_db.clone(), format!("testpod1-{run}"));
        let first = mutator.clone();
        let app1 = Self::spawn_with_settings(move |s| {
            s.database.name = db1.clone();
            // C-1: distinct stable pod identities per in-process app (env
            // vars are process-global, so identity must ride Settings).
            s.app.pod_id = Some(pod1.clone());
            first(s);
        })
        .await;
        let (db2, pod2) = (shared_db.clone(), format!("testpod2-{run}"));
        let app2 = Self::spawn_with_settings(move |s| {
            s.database.name = db2.clone();
            s.app.pod_id = Some(pod2.clone());
            mutator(s);
        })
        .await;
        (app1, app2)
    }

    /// Spawn a test server with customized settings.
    ///
    /// The `mutator` closure receives a `&mut Settings` after defaults are applied,
    /// allowing tests to tweak specific fields (e.g., TURN config).
    pub async fn spawn_with_settings(mutator: impl FnOnce(&mut Settings)) -> Self {
        init_tracing();
        let db_name = format!("{TEST_DB_PREFIX}{}", uuid::Uuid::new_v4().simple());

        let mut settings = Settings::load().unwrap_or_else(|_| test_settings());
        if let Ok(url) = std::env::var("ROOMLER__DATABASE__URL") {
            settings.database.url = url;
        }
        // FR-127 P1 — Redis too: a dev box whose `:6379` is another project's
        // password-protected instance runs the cluster tests against a
        // throwaway one on another port (`NOAUTH` on the directory read made
        // every two-pod media test build a second island). CI sets neither.
        if let Ok(url) = std::env::var("ROOMLER__REDIS__URL") {
            settings.redis.url = url;
        }
        settings.database.name = db_name.clone();

        // The server's own address. A mutator may put a `MongoStall` in front
        // of it, and that may be gone when the teardown runs (#5238).
        let own_url = settings.database.url.clone();

        // Apply caller's customizations
        mutator(&mut settings);
        // After the mutator, which may point this app at another database
        // (`spawn_pair`), and before the first write to it.
        let mut drop_db = DropDatabase::new(&own_url, &settings.database.name);

        let mut client_options = ClientOptions::parse(&settings.database.url)
            .await
            .expect("Failed to parse MongoDB URL");
        cap_pool(&mut client_options);
        let mongo_client =
            Client::with_options(client_options).expect("Failed to create MongoDB client");
        drop_db.closes(&mongo_client);
        stop_ttl_monitor(&mongo_client, &settings.database.url).await;
        // Phase A-1: honor a mutator-overridden db name — `spawn_pair`
        // models two pods by pointing two TestApps at ONE database (+ the
        // already-shared Redis). Pre-A-1 this line used the local
        // `db_name`, silently ignoring the override.
        let db = mongo_client.database(&settings.database.name);

        ensure_indexes(&db, settings.overlay.multi_block_enabled)
            .await
            .expect("Failed to create indexes");

        // FR-69 P4 — boxed: the server-construction future (every module init,
        // the mediasoup worker pool) is the largest state machine in the crate,
        // and a test that builds several servers in one body carried it inline
        // on the test thread (2 MiB) until `peer_relay_mint_tests` overflowed.
        let app_state = Box::pin(AppState::new(db.clone(), settings.clone()))
            .await
            .expect("Failed to create AppState");
        // FR-69 — the module crates' index sets, after the core plan (the
        // same two steps `main.rs` runs).
        roomler_ai_db::indexes::apply_index_sets(&db, &app_state.modules.index_sets())
            .await
            .expect("Failed to create module indexes");
        let state = app_state.clone();
        let app = build_router(app_state);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind to random port");
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let base_url = format!("http://{}", addr);
        let client = reqwest::Client::builder()
            .cookie_store(true)
            .build()
            .expect("Failed to build HTTP client");

        Self {
            _drop_db: drop_db,
            addr,
            base_url,
            db,
            settings,
            client,
            state,
        }
    }

    /// Spawn a test server with OAuth providers configured (fake client IDs).
    /// Uses a no-redirect reqwest client so we can inspect the 302/307 Location header.
    pub async fn spawn_with_oauth() -> Self {
        init_tracing();
        let db_name = format!("{TEST_DB_PREFIX}{}", uuid::Uuid::new_v4().simple());

        let mut settings = Settings::load().unwrap_or_else(|_| test_settings());
        if let Ok(url) = std::env::var("ROOMLER__DATABASE__URL") {
            settings.database.url = url;
        }
        // FR-127 P1 — Redis too: a dev box whose `:6379` is another project's
        // password-protected instance runs the cluster tests against a
        // throwaway one on another port (`NOAUTH` on the directory read made
        // every two-pod media test build a second island). CI sets neither.
        if let Ok(url) = std::env::var("ROOMLER__REDIS__URL") {
            settings.redis.url = url;
        }
        settings.database.name = db_name.clone();
        // Armed before the first write, so a panic anywhere below still drops it.
        let mut drop_db = DropDatabase::new(&settings.database.url, &db_name);

        // Configure fake OAuth provider credentials
        settings.oauth.base_url = "http://localhost:5001".to_string();
        settings.oauth.google.client_id = "test-google-id".to_string();
        settings.oauth.google.client_secret = "test-google-secret".to_string();
        settings.oauth.facebook.client_id = "test-facebook-id".to_string();
        settings.oauth.facebook.client_secret = "test-facebook-secret".to_string();
        settings.oauth.github.client_id = "test-github-id".to_string();
        settings.oauth.github.client_secret = "test-github-secret".to_string();
        settings.oauth.linkedin.client_id = "test-linkedin-id".to_string();
        settings.oauth.linkedin.client_secret = "test-linkedin-secret".to_string();
        settings.oauth.microsoft.client_id = "test-microsoft-id".to_string();
        settings.oauth.microsoft.client_secret = "test-microsoft-secret".to_string();

        let mut client_options = ClientOptions::parse(&settings.database.url)
            .await
            .expect("Failed to parse MongoDB URL");
        cap_pool(&mut client_options);
        let mongo_client =
            Client::with_options(client_options).expect("Failed to create MongoDB client");
        drop_db.closes(&mongo_client);
        stop_ttl_monitor(&mongo_client, &settings.database.url).await;
        let db = mongo_client.database(&db_name);

        ensure_indexes(&db, settings.overlay.multi_block_enabled)
            .await
            .expect("Failed to create indexes");

        // FR-69 P4 — boxed: the server-construction future (every module init,
        // the mediasoup worker pool) is the largest state machine in the crate,
        // and a test that builds several servers in one body carried it inline
        // on the test thread (2 MiB) until `peer_relay_mint_tests` overflowed.
        let app_state = Box::pin(AppState::new(db.clone(), settings.clone()))
            .await
            .expect("Failed to create AppState");
        // FR-69 — the module crates' index sets, after the core plan (the
        // same two steps `main.rs` runs).
        roomler_ai_db::indexes::apply_index_sets(&db, &app_state.modules.index_sets())
            .await
            .expect("Failed to create module indexes");
        let state = app_state.clone();
        let app = build_router(app_state);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind to random port");
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let base_url = format!("http://{}", addr);
        // No-redirect client for OAuth redirect tests
        let client = reqwest::Client::builder()
            .cookie_store(true)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("Failed to build HTTP client");

        Self {
            _drop_db: drop_db,
            addr,
            base_url,
            db,
            settings,
            client,
            state,
        }
    }
}

impl TestApp {
    /// Activate a user by email (bypass email verification for tests).
    pub async fn activate_user(&self, email: &str) {
        use bson::doc;
        self.db
            .collection::<bson::Document>("users")
            .update_one(
                doc! { "email": email },
                doc! { "$set": { "is_verified": true } },
            )
            .await
            .expect("Failed to activate user");
    }
}

/// Drops one test database when it goes out of scope.
///
/// Every `spawn*` arms one as soon as its database's name is final, BEFORE the
/// first write to it, and hands it to the `TestApp` it builds. So the database
/// goes when its `TestApp` is dropped, and ALSO when `spawn*` panics part-way:
/// `ensure_indexes`, `AppState::new` or a module's index plan failing used to
/// leave a database behind that no `TestApp` existed yet to drop. Measured: a
/// module run whose mongod stalled mid-setup failed four tests at
/// `ensure_indexes(..).expect(..)` and left four databases of empty
/// collections, each one more set of WiredTiger files for every later run.
///
/// `spawn_pair`'s two apps each hold one for the SAME database; the second
/// drop finds nothing to drop, which is fine.
///
/// It closes the app's own client too (#5238). A `TestApp` dropped while its
/// test runs on leaves its server behind: every task the server spawned lives
/// in the test's runtime, not in the `TestApp`. One of them writes the
/// process's beat, an upsert every 15 s, and an upsert into a dropped database
/// makes the database again. One test that builds seven servers in a row left
/// two or three databases a run that way, more on a slow runner.
pub(crate) struct DropDatabase {
    uri: String,
    name: String,
    /// The client of the app that writes to the database, once there is one.
    writer: Option<Client>,
}

/// One line per event of a test database's life, appended to the file that
/// `ROOMLER_TEST_DB_LEDGER` names (#5238): the time in ms, the event, the
/// database, the test. No variable, no ledger. The CI lane sets it, so a
/// database left behind can be named together with the test that made it.
///
/// The test is the thread's name, which is what libtest gives a test's
/// thread. A fixture built on another thread reads as that thread's name.
fn ledger(event: &str, database: &str, test: &str) {
    use std::io::Write as _;
    let Some(path) = std::env::var_os("ROOMLER_TEST_DB_LEDGER") else {
        return;
    };
    let at = bson::DateTime::now().timestamp_millis();
    // One write a line, appended: the lines of two tests never mix.
    let line = format!("{at}\t{event}\t{database}\t{test}\n");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

fn this_test() -> String {
    std::thread::current().name().unwrap_or("?").to_string()
}

impl DropDatabase {
    pub(crate) fn new(uri: &str, name: &str) -> Self {
        ledger("made", name, &this_test());
        Self {
            uri: uri.to_string(),
            name: name.to_string(),
            writer: None,
        }
    }

    /// Close `writer`, every clone of it included, when the database goes.
    fn closes(&mut self, writer: &Client) {
        self.writer = Some(writer.clone());
    }
}

impl Drop for DropDatabase {
    /// Drop the database — **synchronously**.
    ///
    /// This used to be a detached `tokio::spawn`, which **never ran**. Every
    /// test here is a plain `#[tokio::test]` (all 291 of them), so the body is
    /// driven by `block_on` on a current-thread runtime; this `Drop` fires as
    /// that body completes, queues a task, and `block_on` returns on the very
    /// next step. The runtime is then dropped with the task still queued and
    /// never polled — so *every* test database survived its test. Same shape
    /// as #602: a dropped `JoinHandle` detaches, and detached is not "later",
    /// it is "never" once the runtime goes.
    ///
    /// Measured cost of the leak (CI run 32767662554): 29 tests → 29 databases
    /// → ~246 WiredTiger files each. A full suite crossed mongod's 64 000
    /// descriptor ceiling around the 260th database, hit `EMFILE`, and aborted
    /// on fatal assertion 50853 — which surfaced as dozens of unrelated-looking
    /// tests failing on `Connection refused`.
    ///
    /// ⚠️ The new client is **not** redundant with `TestApp::db`, and reusing
    /// that one deadlocks. We block this thread on `join()`, so the test's
    /// runtime stops driving its IO driver — and `TestApp::db`'s sockets are
    /// registered with exactly that driver, so their readiness would never be
    /// delivered. The cleanup must own every part of its own I/O.
    ///
    /// The app's client is the opposite case: its close is a task of the
    /// test's runtime, since that runtime drives it. If the test runs on, the
    /// task runs at its next await, long before a beat is due, and from then
    /// on each write of the server left behind is refused. If the test is
    /// over, the task never runs, and neither does the server.
    fn drop(&mut self) {
        if let (Some(writer), Ok(runtime)) =
            (self.writer.take(), tokio::runtime::Handle::try_current())
        {
            runtime.spawn(async move { writer.shutdown().immediate(true).await });
        }
        let uri = self.uri.clone();
        let name = self.name.clone();
        let test = this_test();
        let _ = std::thread::spawn(move || {
            ledger("drop-begins", &name, &test);
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async {
                // ⚠️ Bound the wait. If mongod is already gone — which is
                // exactly the state this teardown exists to prevent — the
                // driver's 30 s default server selection would be spent once
                // PER TEST, and ~290 of those turn a diagnosable failure into
                // a job that hits its wall-clock limit having reported
                // nothing. Three seconds is generous for a local socket.
                let Ok(mut opts) = ClientOptions::parse(&uri).await else {
                    return;
                };
                opts.server_selection_timeout = Some(std::time::Duration::from_secs(3));
                opts.connect_timeout = Some(std::time::Duration::from_secs(3));
                opts.max_pool_size = Some(1);
                if let Ok(client) = Client::with_options(opts) {
                    match client.database(&name).drop().await {
                        Ok(()) => ledger("dropped", &name, &test),
                        Err(e) => {
                            let e = e.to_string().replace(['\t', '\n'], " ");
                            ledger(&format!("drop-failed: {e}"), &name, &test);
                        }
                    }
                }
            });
        })
        .join();
    }
}

fn test_settings() -> Settings {
    Settings {
        app: roomler_ai_config::AppSettings {
            rate_limit_per_sec: 1,
            rate_limit_burst: 60,
            // Tests talk to the server directly, so no proxy prepends a
            // hop — trust the peer address, not any client-sent header.
            rate_limit_trusted_hops: 0,
            auth_rate_limit_per_min: 10,
            auth_rate_limit_burst: 20,
            host: "127.0.0.1".to_string(),
            port: 0,
            static_dir: None,
            cors_origins: vec![],
            frontend_url: "http://localhost:5173".to_string(),
            environment: "development".to_string(),
            pod_id: None,
        },
        database: roomler_ai_config::DatabaseSettings {
            url: "mongodb://localhost:27019".to_string(),
            name: "roomler_ai_test".to_string(),
            max_pool_size: Some(5),
            min_pool_size: Some(1),
        },
        jwt: roomler_ai_config::JwtSettings {
            secret: "test-secret-key-for-jwt-signing-minimum-32-chars".to_string(),
            previous_secrets: String::new(),
            access_token_ttl_secs: 3600,
            refresh_token_ttl_secs: 604800,
            issuer: "roomler-ai".to_string(),
        },
        redis: roomler_ai_config::RedisSettings {
            url: "redis://127.0.0.1:6379".to_string(),
            response_timeout_ms: 3000,
            connection_timeout_ms: 3000,
            subscriber_probe_ms: 15_000,
        },
        s3: roomler_ai_config::S3Settings {
            // Tests run on the local-disk backend — the file_tests suite
            // must pass without a MinIO container.
            enabled: false,
            endpoint: "http://localhost:9000".to_string(),
            access_key: "minioadmin".to_string(),
            secret_key: "minioadmin".to_string(),
            bucket: "roomler-ai-test".to_string(),
            region: "us-east-1".to_string(),
        },
        mediasoup: roomler_ai_config::MediasoupSettings {
            num_workers: 1,
            listen_ip: "0.0.0.0".to_string(),
            announced_ip: "127.0.0.1".to_string(),
            announced_ip_map: None,
            rtc_min_port: 40000,
            rtc_max_port: 40100,
        },
        turn: roomler_ai_config::TurnSettings {
            worker_urls: None,
            url: None,
            username: None,
            password: None,
            shared_secret: None,
            force_relay: None,
            ttl_secs: None,
        },
        relay: roomler_ai_config::RelaySettings::default(),
        releases: roomler_ai_config::ReleasesSettings::default(),
        // Stats collection ON (the prod default) so collector-path tests
        // exercise the real write path; platform_admins is set per-test
        // via `spawn_with_settings`.
        stats: roomler_ai_config::StatsSettings::default(),
        // FR-102 — the growth routes on, the digest OFF (the shipped
        // default); a digest test drives the job directly.
        growth: roomler_ai_config::GrowthSettings::default(),
        // FR-20 P5 - no prices configured, which is what a test deployment
        // (and any deployment without the toml) actually looks like. Every
        // cost therefore reads "not priced" rather than 0.00.
        relay_costs: roomler_ai_config::RelayCosts::default(),
        modules: roomler_ai_config::ModulesSettings::default(),
        // #1731 — inert here: the stall watchdog is armed by the binary's
        // `main`, which these in-process servers never run.
        diag: roomler_ai_config::DiagSettings::default(),
        // FR-115 P5 — the meeting cap ON, as a deployment without
        // `[meetings]`; the tests drive its sweep by hand.
        meetings: roomler_ai_config::MeetingsSettings::default(),
        // FR-115 P4a — the relay allowance OFF, as a deployment without
        // `[relay_allowance]`; its tests switch it on and drive the job by hand.
        relay_allowance: roomler_ai_config::RelayAllowanceSettings::default(),
        // FR-129 A1 — device pairing ON with its defaults, as a deployment
        // without `[pairing]`; `pairing_tests` shortens the clocks per test.
        pairing: roomler_ai_config::PairingSettings::default(),
        // FR-129 B1-s — the setup switches OFF, as a deployment without
        // `[setup]`; `setup_features_tests` flips them per test.
        setup: roomler_ai_config::SetupSettings::default(),
        // FR-162 — the socket budget as a deployment without `[ws]`: sockets
        // are counted and none is ended. `socket_budget_tests` sets the
        // level per test.
        ws: roomler_ai_config::WsSettings::default(),
        // P2b — blocks OFF by default, exactly like a fresh deployment. The
        // renumber tests carve explicitly; the block-carve test flips the
        // flag via `spawn_with_settings`.
        overlay: roomler_ai_config::OverlaySettings::default(),
        oauth: roomler_ai_config::OAuthSettings {
            base_url: "http://localhost:5001".to_string(),
            google: roomler_ai_config::OAuthProviderSettings {
                client_id: String::new(),
                client_secret: String::new(),
            },
            facebook: roomler_ai_config::OAuthProviderSettings {
                client_id: String::new(),
                client_secret: String::new(),
            },
            github: roomler_ai_config::OAuthProviderSettings {
                client_id: String::new(),
                client_secret: String::new(),
            },
            linkedin: roomler_ai_config::OAuthProviderSettings {
                client_id: String::new(),
                client_secret: String::new(),
            },
            microsoft: roomler_ai_config::OAuthProviderSettings {
                client_id: String::new(),
                client_secret: String::new(),
            },
        },
        stripe: roomler_ai_config::StripeSettings {
            secret_key: String::new(),
            webhook_secret: String::new(),
            price_pro: String::new(),
            price_business: String::new(),
            // FR-115 — annual off, real Stripe, and the seat sync as the
            // config default has it (on); a test that needs a fake Stripe
            // or annual prices sets them.
            seat_sync: true,
            ..Default::default()
        },
        giphy: roomler_ai_config::GiphySettings {
            api_key: String::new(),
        },
        email: roomler_ai_config::EmailSettings {
            api_key: String::new(),
            from_email: "test@roomler.ai".to_string(),
            from_name: "Roomler Test".to_string(),
            activation_token_ttl_minutes: 5,
            smtp_host: None,
            smtp_port: None,
        },
        newsletter: Default::default(),
        push: roomler_ai_config::PushSettings {
            vapid_public_key: String::new(),
            vapid_private_key: String::new(),
            contact: "mailto:test@roomler.ai".to_string(),
        },
        auth: roomler_ai_config::AuthSettings::default(),
        // Prod-shaped liveness (90 s — an in-process agent heartbeats every
        // 30 s, so existing tests never trip it). The reap test shortens it
        // via `spawn_with_settings`.
        rc: roomler_ai_config::RcSettings::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The decision for `url` on a server that holds `databases`.
    async fn decide(url: &str, databases: &[&str]) -> Result<(), String> {
        let hosts = ClientOptions::parse(url).await.expect("url").hosts;
        let databases: Vec<String> = databases.iter().map(|d| d.to_string()).collect();
        throwaway_test_server(&hosts, &databases)
    }

    #[tokio::test]
    async fn only_the_throwaway_test_server_may_have_its_settings_changed() {
        let fresh = ["admin", "config", "local"];
        for url in [
            "mongodb://localhost:27019",
            "mongodb://127.0.0.1:27019",
            "mongodb://[::1]:27019",
            "mongodb://u:p@localhost:27019/?authSource=admin",
        ] {
            assert_eq!(decide(url, &fresh).await, Ok(()), "{url}");
        }
        assert_eq!(
            decide(
                "mongodb://localhost:27019",
                &["admin", "local", "roomler_ai_test_0123abcd"]
            )
            .await,
            Ok(()),
            "another test's database"
        );

        // Loopback's port 27017 is where a read of production is forwarded.
        for url in [
            "mongodb://127.0.0.1:27017",
            "mongodb://localhost:27017",
            "mongodb://localhost",
            "mongodb://u:p@127.0.0.1:27017/?authSource=admin",
            "mongodb://127.0.0.1:27018",
            "mongodb://db.example.com:27019",
            "mongodb://192.0.2.7:27019",
            "mongodb://localhost:27019,db.example.com:27019",
        ] {
            assert!(decide(url, &fresh).await.is_err(), "{url}");
        }
        assert!(throwaway_test_server(&[], &[]).is_err(), "no address");

        // The right address, with somebody's data behind it.
        for name in ["roomler-ai", "roomler", "roomler_ai", "test"] {
            let why = decide("mongodb://localhost:27019", &["admin", name])
                .await
                .expect_err(name);
            assert!(why.contains(name), "{why}");
        }
    }
}
