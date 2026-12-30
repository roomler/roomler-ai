// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #3959 — every log line with an `alert` field is also a row of
//! `server_alerts`, which is there a day and a roll later. The lines here are
//! the test's own, through the two layers `main` installs; the last cell reads
//! the server's sources for the names its lines use.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use bson::{Document, doc, oid::ObjectId};
use futures::TryStreamExt;
use roomler_ai_api::alert_record::{Alerts, COLLECTION, ROWS};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::{Layer, SubscriberExt};
use tracing_subscriber::registry::Registry;

use crate::fixtures::test_app::TestApp;

/// Log what `lines` logs, as a server whose `RUST_LOG` is `rust_log` does:
/// what the log holds then, and what was noted for the record.
fn logged(rust_log: &str, alerts: &Alerts, lines: impl FnOnce()) -> String {
    let log = roomler_log_capture::Captured::default();
    let printed = roomler_log_capture::layer(log.clone()).with_filter(EnvFilter::new(rust_log));
    let server = Registry::default().with(printed).with(alerts.layer());
    roomler_log_capture::with_default(server, lines);
    log.text()
}

async fn rows(app: &TestApp, name: &str) -> Vec<Document> {
    let all = app.db.collection::<Document>(COLLECTION);
    let found = all.find(doc! { "name": name }).sort(doc! { "ts": 1 }).await;
    found.unwrap().try_collect().await.unwrap()
}

/// The count as the docs say to read it.
async fn counted(app: &TestApp, name: &str) -> i64 {
    let rows = rows(app, name).await;
    rows.iter().map(|r| r.get_i64("n").unwrap()).sum()
}

#[tokio::test]
async fn a_line_with_an_alert_is_a_row_with_its_ids_and_no_text() {
    let app = TestApp::spawn().await;
    let alerts = Alerts::default();
    let (tenant, room, device, person) = (
        ObjectId::new(),
        ObjectId::new(),
        ObjectId::new(),
        ObjectId::new(),
    );
    #[derive(Debug)]
    #[expect(dead_code, reason = "read by Debug")]
    struct Node {
        id: ObjectId,
    }
    let log = logged("info", &alerts, || {
        let e = format!("192.0.2.7:27017 refused {:?}", doc! { "user_id": person });
        let node_ref = Node { id: device };
        tracing::warn!(
            %tenant, room = %room, ?node_ref, user = %person, user_id = ?Some(person.to_hex()),
            pod = "192.0.2.7", %e, flows = 3, alert = "record_shape", "a text of its own"
        );
        tracing::warn!(%tenant, "a line without one");
    });
    assert!(log.contains("a line without one"), "{log}");

    alerts.write(&app.db).await.unwrap();
    let found = rows(&app, "record_shape").await;
    assert_eq!(found.len(), 1, "{found:?}");
    let row = &found[0];
    let keys: Vec<&str> = row.keys().map(String::as_str).collect();
    assert_eq!(keys, ["_id", "name", "ts", "n", "ids"]);
    assert_eq!(row.get_i64("n").unwrap(), 1);
    let ids = doc! { "tenant": tenant, "room": room, "node_ref": device };
    assert_eq!(row.get_document("ids").unwrap(), &ids);
    let age = bson::DateTime::now().timestamp_millis()
        - row.get_datetime("ts").unwrap().timestamp_millis();
    assert!((0..60_000).contains(&age), "{age} ms old");

    let every = app.db.collection::<Document>(COLLECTION);
    assert_eq!(every.count_documents(doc! {}).await.unwrap(), 1);
}

#[tokio::test]
async fn a_line_the_log_leaves_out_is_a_row_too() {
    let app = TestApp::spawn().await;
    let alerts = Alerts::default();
    const NAME: &str = "record_level";
    let log = logged("error", &alerts, || {
        tracing::error!(alert = NAME, "at error");
        tracing::warn!(alert = NAME, "at warn");
        tracing::info!(alert = %NAME, "at info");
        tracing::debug!(alert = ?NAME, "at debug");
    });
    assert!(
        log.contains("at error") && !log.contains("at warn"),
        "{log}"
    );

    alerts.write(&app.db).await.unwrap();
    assert_eq!(counted(&app, NAME).await, 4);
}

/// The rows of a burst are bounded, and what they count is not.
#[tokio::test]
async fn a_burst_is_counted_whole_in_a_few_rows() {
    let app = TestApp::spawn().await;
    let alerts = Alerts::default();
    logged("off", &alerts, || {
        for _ in 0..1000 {
            tracing::warn!(alert = "record_burst", "again");
        }
        tracing::warn!(alert = "record_beside", "once");
    });
    alerts.write(&app.db).await.unwrap();
    assert_eq!(rows(&app, "record_burst").await.len(), ROWS + 1);
    assert_eq!(counted(&app, "record_burst").await, 1000);
    assert_eq!(counted(&app, "record_beside").await, 1);

    // Nothing is written twice.
    alerts.write(&app.db).await.unwrap();
    assert_eq!(counted(&app, "record_burst").await, 1000);
}

/// What is noted while the database is away is written once it is back, once.
#[tokio::test]
async fn an_alert_of_an_outage_is_written_after_it() {
    let app = TestApp::spawn().await;
    let alerts = Alerts::default();
    let wait = Duration::from_millis(200);
    let mut away = mongodb::options::ClientOptions::parse("mongodb://127.0.0.1:1")
        .await
        .unwrap();
    away.server_selection_timeout = Some(wait);
    let away = mongodb::Client::with_options(away)
        .unwrap()
        .database("away");

    let once = || tracing::error!(alert = "record_outage", "the write failed");
    logged("off", &alerts, once);
    alerts.write(&away).await.expect_err("nobody answers there");
    logged("off", &alerts, once);
    alerts.write(&away).await.expect_err("nobody answers there");

    alerts.write(&app.db).await.unwrap();
    assert_eq!(counted(&app, "record_outage").await, 2);

    // A write that arrived and was answered too late is sent again.
    logged("off", &alerts, once);
    alerts.write(&away).await.expect_err("nobody answers there");
    let again = alerts.unwritten().await;
    let all = app.db.collection::<Document>(COLLECTION);
    all.insert_many(again).await.unwrap();
    alerts.write(&app.db).await.unwrap();
    assert_eq!(counted(&app, "record_outage").await, 3);
}

/// Every name the server's lines use is a constant of the code, and is in the
/// table the reader of the counts is given.
#[test]
fn every_alert_the_server_can_write_is_in_the_docs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    for krate in ["api", "core", "db", "modules", "remote_control", "services"] {
        sources(&root.join("crates").join(krate), &mut files);
    }
    let mut constants: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut used: Vec<(String, String)> = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).unwrap();
        for line in text.lines().filter(|l| !l.trim_start().starts_with("//")) {
            if let Some((name, value)) = line
                .split_once("const ")
                .and_then(|(_, c)| c.split_once(": &str = \""))
            {
                let value = value.split('"').next().unwrap().to_string();
                constants.entry(name.to_string()).or_default().insert(value);
            }
            for (at, _) in line.match_indices("alert = ") {
                let before = line[..at].chars().next_back();
                if before.is_none_or(|c| c == ' ' || c == '(') && !line.contains("let alert") {
                    let value = line[at + "alert = ".len()..].split([',', ')']).next();
                    used.push((
                        value.unwrap().trim().to_string(),
                        file.display().to_string(),
                    ));
                }
            }
        }
    }
    assert!(used.len() >= 20, "the sources were not read: {used:?}");

    let docs = std::fs::read_to_string(root.join("docs/deployment.md")).unwrap();
    let (_, table) = docs
        .split_once("## Reading the server's alerts")
        .expect("the section");
    let table = table.split("\n## ").next().unwrap();
    for (value, file) in used {
        let names = match value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
            Some(name) => BTreeSet::from([name.to_string()]),
            None => {
                let constant = value.rsplit("::").next().unwrap();
                let known = constants.get(constant).cloned();
                known.unwrap_or_else(|| panic!("{file}: `alert = {value}` is no constant"))
            }
        };
        for name in names {
            assert!(
                table.contains(&format!("`{name}`")),
                "{file}: `{name}` is not in the table"
            );
        }
    }
}

fn sources(dir: &Path, into: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, into);
        } else if path.extension().is_some_and(|e| e == "rs") {
            into.push(path);
        }
    }
}
