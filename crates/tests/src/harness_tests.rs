// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! Tests of the test harness itself.
//!
//! Everything else in this crate tests the product. This module tests
//! `TestApp`, because the fixture silently stopped doing one of its two jobs
//! and nothing noticed for months.
//!
//! `Drop for TestApp` dropped each test's database from a detached
//! `tokio::spawn`. Every test here is a plain `#[tokio::test]` — a
//! current-thread runtime — so the body finished, `Drop` queued the task, and
//! `block_on` returned before it was ever polled; the runtime was then dropped
//! with the task still in the queue. Detached is not "later". Once the runtime
//! goes, it is never.
//!
//! It stayed invisible because a leaked database breaks nothing locally: tests
//! pass, the disk grows a little. It surfaced only at scale — ~246 WiredTiger
//! files per database (one per collection AND per index) crossed mongod's
//! 64 000-descriptor ceiling around the 260th database and aborted the server
//! mid-suite (`EMFILE` → fatal assertion 50853), which then read as dozens of
//! unrelated tests failing on `Connection refused`.
//!
//! CI asserts this too, but a check that lives only in one workflow only ever
//! protects that workflow. This one travels with the suite — build host, WSL,
//! a laptop — wherever it is run.

use crate::fixtures::mongo_stall::MongoStall;
use crate::fixtures::test_app::{DropDatabase, TestApp, is_throwaway_test_server};
use futures::TryStreamExt;
use mongodb::{Client, IndexModel};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A `spawn*` that panics part-way must not leave its database behind.
///
/// The shape of the failure: the database has been written to (so it exists
/// on the server), then setup panics before any `TestApp` exists to own the
/// teardown, e.g. `ensure_indexes(..).expect(..)` on a mongod that stalled.
/// The guard `spawn*` arms before its first write must drop it while the
/// panic unwinds.
#[tokio::test]
async fn a_setup_that_panics_after_its_first_write_leaves_no_database() {
    // Learn the test mongod's address the way every test does.
    let uri = TestApp::spawn().await.settings.database.url.clone();
    let name = format!("roomler_ai_test_{}", uuid::Uuid::new_v4().simple());

    // On a thread of its own, so the panic unwinds there and this test can
    // look at the server afterwards.
    let existed = Arc::new(AtomicBool::new(false));
    let (u, n, seen) = (uri.clone(), name.clone(), existed.clone());
    let setup = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let _drop_db = DropDatabase::new(&u, &n);
            let client = Client::with_uri_str(&u).await.expect("client");
            client
                .database(&n)
                .collection::<bson::Document>("first_write")
                .insert_one(bson::doc! { "x": 1 })
                .await
                .expect("the first write");
            let names = client.list_database_names().await.expect("listDatabases");
            seen.store(names.contains(&n), Ordering::SeqCst);
            panic!("setup failed after its first write (deliberate, from this test)");
        })
    })
    .join();
    assert!(setup.is_err(), "the setup thread was meant to panic");
    // ⚠️ Load-bearing, as in the test below: a database that never existed
    // would satisfy the final assertion and prove nothing.
    assert!(
        existed.load(Ordering::SeqCst),
        "precondition failed: {name} did not exist before the setup panicked"
    );

    let probe = Client::with_uri_str(&uri).await.expect("probe client");
    let after = probe
        .list_database_names()
        .await
        .expect("listDatabases should succeed");
    assert!(
        !after.iter().any(|x| x == &name),
        "{name} survived a setup that panicked after its first write. Every \
         `spawn*` must arm its `DropDatabase` BEFORE the first write, or each \
         failed setup leaves one more database (and its WiredTiger files) behind."
    );
}

/// `TestApp`'s teardown must actually drop the database, before `drop` returns.
#[tokio::test]
async fn testapp_teardown_drops_its_database() {
    let app = TestApp::spawn().await;
    let db_name = app.db.name().to_string();
    let uri = app.settings.database.url.clone();

    // Observe through a SEPARATE client. The point of the test is what is true
    // of the server, not what the about-to-be-torn-down client believes.
    let probe = Client::with_uri_str(&uri)
        .await
        .expect("probe client should reach the test mongod");

    // ⚠️ The precondition is load-bearing, not decoration. Without it, a
    // database that never existed would satisfy the assertion below and this
    // test would pass while proving nothing — the exact vacuous-green shape it
    // exists to rule out.
    let before = probe
        .list_database_names()
        .await
        .expect("listDatabases should succeed");
    assert!(
        before.iter().any(|n| n == &db_name),
        "precondition failed: {db_name} does not exist while its TestApp is \
         alive, so this test cannot say anything about teardown"
    );

    drop(app);

    let after = probe
        .list_database_names()
        .await
        .expect("listDatabases should succeed");
    assert!(
        !after.iter().any(|n| n == &db_name),
        "TestApp's teardown did not drop {db_name}. Cleanup must complete \
         BEFORE `drop` returns — a detached `tokio::spawn` here never runs at \
         all, because this test's current-thread runtime is dropped with the \
         task still queued. Left unfixed, each leaked database holds ~246 \
         WiredTiger files open and a full suite exhausts mongod's descriptors \
         mid-run."
    );
}

async fn is_there(uri: &str, name: &str) -> bool {
    let probe = Client::with_uri_str(uri).await.expect("probe client");
    probe
        .list_database_names()
        .await
        .expect("listDatabases should succeed")
        .iter()
        .any(|n| n == name)
}

/// A server whose `TestApp` is gone writes nothing more (#5238).
///
/// A test that builds several servers one after another drops each while its
/// own runtime runs on, and with it every task those servers spawned. One of
/// them, the process's beat (`roomler_core::cluster::process`), is an upsert
/// every 15 s: it made the dropped database again, with one row in it.
#[tokio::test]
async fn a_server_whose_testapp_is_gone_does_not_make_its_database_again() {
    let app = TestApp::spawn().await;
    let (uri, name) = (app.settings.database.url.clone(), app.db.name().to_string());
    let server = app.state.clone();
    assert!(is_there(&uri, &name).await, "precondition: {name} exists");
    drop(app);
    assert!(!is_there(&uri, &name).await, "the teardown dropped {name}");

    // The server's client is closed by a task of this runtime: let it run. A
    // beat comes seconds after the drop, not in the same instant.
    for _ in 0..60 {
        if server
            .db
            .run_command(bson::doc! { "ping": 1 })
            .await
            .is_err()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // The beat itself, now rather than in 15 s.
    roomler_core::cluster::process::stop(&server).await;

    assert!(
        !is_there(&uri, &name).await,
        "{name} is back: a server went on writing after its TestApp was dropped"
    );
}

/// An app that reached its database through a forwarder leaves none behind,
/// also when the forwarder is dropped first (#5238), which is what taking the
/// two out of a struct in the order `app, stall` does.
#[tokio::test]
async fn an_app_whose_forwarder_is_gone_first_leaves_no_database() {
    let mut taken = None;
    let app = TestApp::spawn_with_settings(|s| {
        let forwarder = MongoStall::start(&s.database.url);
        let uri = s.database.url.clone();
        s.database.url = forwarder.url_for(&uri);
        taken = Some((forwarder, uri));
    })
    .await;
    let (forwarder, uri) = taken.expect("the forwarder");
    let name = app.db.name().to_string();
    assert!(is_there(&uri, &name).await, "precondition: {name} exists");

    drop(forwarder);
    drop(app);

    assert!(
        !is_there(&uri, &name).await,
        "{name} was left behind: its teardown went through a forwarder that was gone"
    );
}

/// A test that fails is cleaned up after like one that passes.
#[tokio::test]
async fn a_test_that_panics_leaves_no_database() {
    let (tell, told) = std::sync::mpsc::channel();
    let body = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async move {
                let app = TestApp::spawn().await;
                let (uri, name) = (app.settings.database.url.clone(), app.db.name().to_string());
                let existed = is_there(&uri, &name).await;
                tell.send((uri, name, existed)).expect("told");
                panic!("the body failed with its app alive (deliberate, from this test)");
            })
    })
    .join();
    assert!(body.is_err(), "the body was meant to panic");
    let (uri, name, existed) = told.recv().expect("the body's database");
    assert!(existed, "precondition: {name} existed before the panic");
    assert!(
        !is_there(&uri, &name).await,
        "{name} survived a test that panicked"
    );
}

/// A row past its TTL stays for as long as its test runs (#4894).
///
/// Tests seed rows on fixed days, and MongoDB's TTL pass, one a minute over
/// the whole server, deletes a seeded row that is past its index's age
/// whenever the pass falls inside the test. The growth digest tests' crashes
/// of 2026-10-01 went that way from 2026-10-31 on. The pass is asked for once
/// a second here, so a monitor that is on shows itself at once.
///
/// That is a setting of the whole server, so this runs on the throwaway test
/// server only. CI's is one, so there a skip is a failure.
#[tokio::test]
async fn a_row_past_its_ttl_stays_while_its_test_runs() {
    let app = TestApp::spawn().await;
    if let Err(why) = is_throwaway_test_server(app.db.client(), &app.settings.database.url).await {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI's MongoDB must be recognised as the throwaway test server: {why}"
        );
        eprintln!("skipping: not the throwaway test server ({why})");
        return;
    }
    let reported_at = bson::DateTime::from_millis(1_790_812_800_000); // 2026-10-01
    let age = std::time::SystemTime::now()
        .duration_since(reported_at.to_system_time())
        .expect("2026-10-01 is in the past");
    let crashes = app.db.collection::<bson::Document>("agent_crashes");
    let indexes: Vec<IndexModel> = crashes
        .list_indexes()
        .await
        .expect("listIndexes should succeed")
        .try_collect()
        .await
        .expect("the indexes");
    // ⚠️ Load-bearing: without a TTL index the row is past, it stays whatever
    // the monitor does. The name alone does not say that the index has a TTL.
    assert!(
        indexes.iter().any(|index| {
            index.keys == bson::doc! { "reported_at": 1 }
                && index
                    .options
                    .as_ref()
                    .and_then(|o| o.expire_after)
                    .is_some_and(|ttl| ttl < age)
        }),
        "precondition failed: agent_crashes has no TTL on reported_at that a \
         row of 2026-10-01 is past: {indexes:?}"
    );
    crashes
        .insert_one(bson::doc! { "reported_at": reported_at })
        .await
        .expect("the expired row");

    let admin = app.db.client().database("admin");
    let pass_every = |secs: i32| bson::doc! { "setParameter": 1, "ttlMonitorSleepSecs": secs };
    admin
        .run_command(pass_every(1))
        .await
        .expect("setParameter ttlMonitorSleepSecs");
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    let left = crashes.count_documents(bson::doc! {}).await;
    admin
        .run_command(pass_every(60))
        .await
        .expect("setParameter ttlMonitorSleepSecs back");

    assert_eq!(
        left.expect("count"),
        1,
        "a TTL pass deleted a row this test had just seeded"
    );
}
