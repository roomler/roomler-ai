// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5053 — a user socket's connect path on a real server whose database sits
//! behind [`MongoStall`]: a forwarder that holds the commands a cell names
//! and answers everything else, as a primary under memory pressure that
//! answers its heartbeats and stalls a write.
//!
//! - With the socket's analytics write (`insert` on `ws_sessions`) and its
//!   display-name read (`find` on `users`) both held, a new socket gets its
//!   `connected` frame, and its first `ping` its `pong`, within [`BOUND`].
//! - With only the display-name read held, its first `ping` gets its `pong`
//!   within [`BOUND`]: the read loop does not wait on the read.
//! - A healthy socket's row is written while it is open and closed at its
//!   end.
//! - A socket that ends before its row lands leaves no open row: the row
//!   lands late, and is closed.
//! - #5052 — a dial that names its org waits on the member count before its
//!   upgrade is answered. Held by the database, the count is given up at the
//!   handler's bound and the dial refused 503, with no seat or row taken and
//!   the same answer whether or not the person is a member; answered, it
//!   decides as before.

use std::time::Duration;

use bson::{Document, doc, oid::ObjectId};
use futures::{SinkExt, StreamExt};
use roomler_core::ws::budget::Role;
use tokio::time::{Instant, timeout};
use tokio_tungstenite::tungstenite::Message;

use crate::fixtures::mongo_stall::MongoStall;
use crate::fixtures::test_app::TestApp;

/// What a new socket's `connected` frame, and its first `pong`, may take.
/// The page ends a socket whose `connected` has not come in 30 s (#5049);
/// a healthy server takes milliseconds.
const BOUND: Duration = Duration::from_secs(5);
/// What a row's write or its close may take once the database answers.
const ROW_WITHIN: Duration = Duration::from_secs(10);
/// How often a cell reads.
const SAMPLE: Duration = Duration::from_millis(50);
/// How long a write stays held after its socket ended, before the database
/// answers it: past a bound a write might be given up after, so a write that
/// was given up on, and lands all the same, is seen landing open.
const HELD_PAST_THE_END: Duration = Duration::from_secs(3);

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A server whose database is reached through a [`MongoStall`], and a client
/// of its own that reaches the database directly, to read the rows with.
struct Stalled {
    app: TestApp,
    stall: MongoStall,
    rows: mongodb::Collection<Document>,
}

async fn spawn() -> Stalled {
    let mut stall = None;
    let mut direct = None;
    let app = TestApp::spawn_with_settings(|s| {
        let forwarder = MongoStall::start(&s.database.url);
        direct = Some(s.database.url.clone());
        s.database.url = forwarder.url_for(&s.database.url);
        stall = Some(forwarder);
        // The analytics row is what a cell holds: on, whatever the
        // environment says.
        s.stats.enabled = true;
    })
    .await;
    let direct = mongodb::Client::with_uri_str(direct.expect("the database's own URL"))
        .await
        .expect("a direct client");
    let rows = direct
        .database(&app.settings.database.name)
        .collection::<Document>(roomler_core::user_analytics::WS_SESSIONS);
    Stalled {
        app,
        stall: stall.expect("the forwarder"),
        rows,
    }
}

/// A user's socket, opened with their token: the upgrade answered, no frame
/// read yet.
async fn dial(app: &TestApp, token: &str) -> Ws {
    let token = token
        .replace('+', "%2B")
        .replace('/', "%2F")
        .replace('=', "%3D");
    let (ws, _) = timeout(
        BOUND,
        tokio_tungstenite::connect_async(format!("ws://{}/ws?token={token}", app.addr)),
    )
    .await
    .expect("the upgrade is answered")
    .expect("the user's socket opens");
    ws
}

/// The next text frame within `within`, as JSON; `None` when none came.
async fn next_text(ws: &mut Ws, within: Duration) -> Option<serde_json::Value> {
    timeout(within, async {
        while let Some(Ok(frame)) = ws.next().await {
            if let Message::Text(t) = &frame {
                return serde_json::from_str(t).ok();
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

/// The socket's first frame is `connected`, within [`BOUND`].
async fn connected_within_bound(ws: &mut Ws, why: &str) {
    let started = Instant::now();
    let first = next_text(ws, BOUND).await.unwrap_or_else(|| {
        panic!(
            "no `connected` frame within {BOUND:?} ({:?} waited): {why}",
            started.elapsed()
        )
    });
    assert_eq!(
        first["type"], "connected",
        "the socket's first frame: {first}"
    );
}

/// A `ping` gets its `pong` within [`BOUND`].
async fn pong_within_bound(ws: &mut Ws, why: &str) {
    let started = Instant::now();
    ws.send(Message::Text(
        serde_json::json!({ "type": "ping" }).to_string().into(),
    ))
    .await
    .expect("the ping goes out");
    let pong = timeout(BOUND, async {
        while let Some(Ok(frame)) = ws.next().await {
            if let Message::Text(t) = &frame
                && t.contains("\"pong\"")
            {
                return true;
            }
        }
        false
    })
    .await;
    assert!(
        matches!(pong, Ok(true)),
        "no `pong` within {BOUND:?} ({:?} waited): {why}",
        started.elapsed()
    );
}

/// Whether `ok` holds within `within`, read every [`SAMPLE`].
async fn within(within: Duration, ok: impl Fn() -> bool) -> bool {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if ok() {
            return true;
        }
        tokio::time::sleep(SAMPLE).await;
    }
    ok()
}

/// The user's rows, read directly from the database.
async fn rows_of(rows: &mongodb::Collection<Document>, user: ObjectId) -> Vec<Document> {
    let mut cursor = rows
        .find(doc! { "user_id": user })
        .await
        .expect("read the rows");
    let mut out = Vec::new();
    while let Some(row) = cursor.next().await {
        out.push(row.expect("a row"));
    }
    out
}

/// The user's rows once `ok` holds for them, within [`ROW_WITHIN`]; the rows
/// as last read otherwise.
async fn rows_once(
    rows: &mongodb::Collection<Document>,
    user: ObjectId,
    ok: impl Fn(&[Document]) -> bool,
) -> (bool, Vec<Document>) {
    let until = Instant::now() + ROW_WITHIN;
    loop {
        let now = rows_of(rows, user).await;
        if ok(&now) {
            return (true, now);
        }
        if Instant::now() >= until {
            return (false, now);
        }
        tokio::time::sleep(SAMPLE).await;
    }
}

fn is_open(row: &Document) -> bool {
    matches!(row.get("ended_at"), Some(bson::Bson::Null) | None)
}

fn is_closed(row: &Document) -> bool {
    matches!(row.get("ended_at"), Some(bson::Bson::DateTime(_))) && row.get("duration_s").is_some()
}

/// The AC: a database that takes the socket's analytics write and its
/// display-name read and answers neither. The socket still gets `connected`,
/// and its first `ping` its `pong`, within [`BOUND`]; both commands were sent
/// and are held all the while. Released, the row lands while the socket is
/// open, and the socket's end closes it.
#[tokio::test]
async fn a_held_analytics_write_and_name_read_hold_no_socket() {
    let Stalled { app, stall, rows } = spawn().await;
    let tenant = app.seed_tenant("connectstall1").await;
    let user = ObjectId::parse_str(&tenant.member.id).unwrap();

    stall.hold("insert", roomler_core::user_analytics::WS_SESSIONS);
    stall.hold("find", "users");
    let mut ws = dial(&app, &tenant.member.access_token).await;
    connected_within_bound(
        &mut ws,
        "the socket's analytics write, held by the database, holds its first frame",
    )
    .await;
    pong_within_bound(
        &mut ws,
        "the display-name read, held by the database, holds the read loop",
    )
    .await;
    assert!(
        within(BOUND, || stall.waiting() >= 2).await,
        "the write and the read were both sent, and are held: {} held, {} waiting",
        stall.held(),
        stall.waiting()
    );
    assert!(
        app.state.ws_storage.is_connected(&user),
        "the socket is the pod's"
    );
    assert!(
        rows_of(&rows, user).await.is_empty(),
        "no row while its write is held"
    );

    stall.release();
    let (landed, now) = rows_once(&rows, user, |r| r.len() == 1).await;
    assert!(landed, "the row lands once the database answers: {now:?}");
    assert!(is_open(&now[0]), "an open socket's row is open: {now:?}");

    ws.close(None).await.expect("the close goes out");
    let (closed, now) = rows_once(&rows, user, |r| r.len() == 1 && is_closed(&r[0])).await;
    assert!(closed, "the socket's end closes its row: {now:?}");
}

/// A database that answers the analytics write and holds the display-name
/// read: the socket's first `ping` gets its `pong` within [`BOUND`], the read
/// still held.
#[tokio::test]
async fn a_held_name_read_holds_no_ping() {
    let Stalled {
        app,
        stall,
        rows: _,
    } = spawn().await;
    let tenant = app.seed_tenant("connectstall2").await;

    stall.hold("find", "users");
    let mut ws = dial(&app, &tenant.member.access_token).await;
    connected_within_bound(&mut ws, "nothing it waits on is held").await;
    pong_within_bound(
        &mut ws,
        "the display-name read, held by the database, holds the read loop",
    )
    .await;
    assert!(
        within(BOUND, || stall.waiting() >= 1).await,
        "the read was sent, and is held: {} held",
        stall.held()
    );

    stall.release();
    let _ = ws.close(None).await;
}

/// A healthy database: the socket's row is written while it is open, with
/// what the analytics reads (user, org, browser, platform, country, pod), and
/// its end closes it with a duration. One row, one socket.
#[tokio::test]
async fn a_healthy_sockets_row_is_written_and_closed_at_its_end() {
    let Stalled { app, stall, rows } = spawn().await;
    let tenant = app.seed_tenant("connectstall3").await;
    let user = ObjectId::parse_str(&tenant.member.id).unwrap();

    let mut ws = dial(&app, &tenant.member.access_token).await;
    connected_within_bound(&mut ws, "nothing is held").await;
    pong_within_bound(&mut ws, "nothing is held").await;

    let (landed, now) = rows_once(&rows, user, |r| r.len() == 1).await;
    assert!(landed, "the row is written: {now:?}");
    let row = &now[0];
    assert!(is_open(row), "an open socket's row is open: {row:?}");
    for field in ["started_at", "browser", "platform", "country", "pod"] {
        assert!(row.get(field).is_some(), "the row has `{field}`: {row:?}");
    }

    ws.close(None).await.expect("the close goes out");
    let (closed, now) = rows_once(&rows, user, |r| r.len() == 1 && is_closed(&r[0])).await;
    assert!(closed, "the socket's end closes its row: {now:?}");
    let duration = now[0]
        .get("duration_s")
        .and_then(bson::Bson::as_f64)
        .expect("a duration in seconds");
    assert!(duration >= 0.0, "a duration of {duration} s");
    assert_eq!(stall.held(), 0, "nothing was held");
}

/// A socket that ends while its row's write is held: once the database
/// answers, the row lands and is closed, at the socket's end. Here no socket
/// leaves an open row behind,
/// which the dashboard would count as connected until now (`$ifNull:
/// [$ended_at, $$NOW]`). The write stays held [`HELD_PAST_THE_END`] after the
/// socket ended: a close that ran without waiting for the write, or after
/// giving it up, has found no row by then, and the row lands open.
///
/// The socket's cleanup is held too: the conference module's read for a
/// call session on the connection (`find` on `room_members`), which every
/// ending socket makes and which has no bound of its own. The row still
/// reads the socket's end, not the cleanup's.
#[tokio::test]
async fn a_socket_that_ends_before_its_row_lands_leaves_no_open_row() {
    let Stalled { app, stall, rows } = spawn().await;
    let tenant = app.seed_tenant("connectstall4").await;
    let user = ObjectId::parse_str(&tenant.member.id).unwrap();

    stall.hold("insert", roomler_core::user_analytics::WS_SESSIONS);
    let mut ws = dial(&app, &tenant.member.access_token).await;
    connected_within_bound(
        &mut ws,
        "the socket's analytics write, held by the database, holds its first frame",
    )
    .await;
    assert!(
        within(BOUND, || stall.waiting() >= 1).await,
        "the write was sent, and is held"
    );
    stall.hold("find", roomler_ai_db::models::RoomMember::COLLECTION);
    ws.close(None).await.expect("the close goes out");
    let storage = app.state.ws_storage.clone();
    assert!(
        within(BOUND, || !storage.is_connected(&user)).await,
        "the socket has ended"
    );
    assert!(
        within(BOUND, || stall.waiting() >= 2).await,
        "the cleanup's read was sent, and is held"
    );
    // The server is this process: its clock is the cell's.
    let ended_by = bson::DateTime::now();
    tokio::time::sleep(HELD_PAST_THE_END).await;
    assert!(
        rows_of(&rows, user).await.is_empty(),
        "no row while its write is held"
    );

    stall.release();
    let (closed, now) = rows_once(&rows, user, |r| r.len() == 1 && is_closed(&r[0])).await;
    assert!(
        closed,
        "the row lands once the database answers, and is closed: {now:?}"
    );
    // Closed at the socket's end, not when the write returned, at least
    // [`HELD_PAST_THE_END`] later: a row stamped then would carry the stall
    // in its `duration_s`.
    let ended_at = now[0]
        .get_datetime("ended_at")
        .copied()
        .expect("a closed row's end");
    let grace = bson::DateTime::from_millis(ended_by.timestamp_millis() + 1_000);
    assert!(
        ended_at <= grace,
        "the row's end is the socket's ({ended_by}), not the write's return: {ended_at}"
    );
}

/// #5052 — what the server's tenant read before the upgrade may take
/// (`is_member`, held to the handler's bound).
const TENANT_READ_WITHIN: Duration = roomler_ai_api::ws::handler::TENANT_READ_WITHIN;

/// What a refused dial's answer may take past the bound: the refusal's way
/// back, on a loaded test runner.
const REFUSAL_SLACK: Duration = Duration::from_secs(5);

/// How long a refused dial is watched for a seat or a row it should not
/// have taken.
const NOTHING_TAKEN_FOR: Duration = Duration::from_secs(1);

/// How a user's dial with its org in `tid=` is answered: 101 and no body, or
/// the refusal's status and body.
async fn tenant_dial(app: &TestApp, token: &str, tid: &str) -> (u16, Vec<u8>) {
    let token = token
        .replace('+', "%2B")
        .replace('/', "%2F")
        .replace('=', "%3D");
    match tokio_tungstenite::connect_async(format!("ws://{}/ws?token={token}&tid={tid}", app.addr))
        .await
    {
        Ok(_) => (101, Vec::new()),
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => (
            resp.status().as_u16(),
            resp.body().clone().unwrap_or_default(),
        ),
        Err(e) => panic!("the dial failed oddly: {e}"),
    }
}

/// #5052 — a dial that names its org (`tid=`) waits on one database read
/// before its upgrade is answered: the member count (`aggregate` on
/// `tenant_members`). A database that takes that read and never answers it
/// held the dial with no end: the browser's own handshake timeout, or the
/// page's wait for its open, was the only one. The read is held to
/// [`TENANT_READ_WITHIN`], and a read that cannot tell within it is refused
/// 503: never 403, which says the person is not a member, and never an
/// upgrade.
///
/// - Fail closed: the refusal takes no seat and writes no row.
/// - It says nothing of membership: a dial naming the person's own org and
///   one naming an org they are not in hear the same status and body.
/// - Released, the next dial opens.
#[tokio::test]
async fn a_dial_whose_tenant_read_is_held_is_refused_within_the_bound() {
    let Stalled { app, stall, rows } = spawn().await;
    let mine = app.seed_tenant("connectstall5").await;
    let theirs = app.seed_tenant("connectstall6").await;
    let token = &mine.member.access_token;
    let user = ObjectId::parse_str(&mine.member.id).expect("the member's id");

    stall.hold("aggregate", "tenant_members");
    let started = Instant::now();
    let within = TENANT_READ_WITHIN + REFUSAL_SLACK;
    let (own, foreign) = tokio::join!(
        timeout(within, tenant_dial(&app, token, &mine.tenant_id)),
        timeout(within, tenant_dial(&app, token, &theirs.tenant_id)),
    );
    let waited = started.elapsed();
    let (Ok(own), Ok(foreign)) = (own, foreign) else {
        panic!(
            "the dial waited past the bound: no answer within {within:?} of its tenant read being held"
        );
    };
    assert_eq!(
        own.0, 503,
        "a tenant read that cannot tell refuses the dial as unknown (503), not as not a member, nor with an upgrade"
    );
    assert_eq!(
        foreign, own,
        "the refusal says nothing of membership: the same status and body for an org the person is not in"
    );
    assert!(
        waited + Duration::from_secs(1) >= TENANT_READ_WITHIN,
        "the refusal came from the bound, after {waited:?}: the read was held, not failed"
    );
    assert!(
        stall.held() >= 2,
        "each dial's member count was sent and held"
    );

    let watched = Instant::now();
    while watched.elapsed() < NOTHING_TAKEN_FOR {
        assert_eq!(
            app.state.socket_budget.gauges(Role::Person).sockets,
            0,
            "a refused dial holds no seat"
        );
        assert!(
            rows_of(&rows, user).await.is_empty(),
            "a refused dial writes no row"
        );
        tokio::time::sleep(SAMPLE).await;
    }

    stall.release();
    let (status, _) = timeout(BOUND, tenant_dial(&app, token, &mine.tenant_id))
        .await
        .expect("a dial once the database answers is answered at once");
    assert_eq!(status, 101, "the member's dial opens once the read answers");
}

/// #5052 — the bound changes nothing while the database answers: a member's
/// dial that names their org opens, and one that names an org they are not a
/// member of is refused 403 at once.
#[tokio::test]
async fn the_tenant_read_decides_a_dial_as_before_while_it_answers() {
    // Bound, so the forwarder the server reaches its database through lives
    // to the cell's end: `..` would drop it with the statement.
    let Stalled {
        app, stall: _stall, ..
    } = spawn().await;
    let mine = app.seed_tenant("connectstall7").await;
    let theirs = app.seed_tenant("connectstall8").await;
    let token = &mine.member.access_token;

    let (status, _) = timeout(BOUND, tenant_dial(&app, token, &mine.tenant_id))
        .await
        .expect("the member's dial is answered");
    assert_eq!(status, 101, "a member's dial with their org opens");

    let (status, _) = timeout(BOUND, tenant_dial(&app, token, &theirs.tenant_id))
        .await
        .expect("a foreign org's dial is answered");
    assert_eq!(
        status, 403,
        "a dial that names an org its person is not a member of is refused 403"
    );
}
