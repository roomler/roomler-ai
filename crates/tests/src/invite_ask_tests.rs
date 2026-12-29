// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5442 — `POST /api/invite/{code}/ask`: a person whose invite can let nobody
//! in any more asks for a new one. Who may ask, who is told and what they read,
//! how often, and that asking gives nothing.

use crate::fixtures::{
    seed::{SeededTenant, SeededUser},
    test_app::TestApp,
};
use bson::{DateTime, Document, doc, oid::ObjectId};
use futures::future::join_all;
use roomler_ai_db::models::role::permissions;
use serde_json::{Value, json};

const HOUR_MS: i64 = 3600 * 1000;

fn oid(hex: &str) -> ObjectId {
    ObjectId::parse_str(hex).unwrap()
}

/// `method path` as `who`; the status and the body.
async fn call(
    app: &TestApp,
    method: &str,
    path: &str,
    who: &SeededUser,
    body: Option<Value>,
) -> (u16, Value) {
    let mut req = app
        .client
        .request(method.parse().unwrap(), app.url(path))
        .header("Authorization", format!("Bearer {}", who.access_token));
    if let Some(body) = body {
        req = req.json(&body);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

async fn person(app: &TestApp, tag: &str, display_name: &str) -> SeededUser {
    app.register_user(
        &format!("{tag}@outside.test"),
        &format!("outside_{tag}"),
        display_name,
        "Person123!",
        None,
        None,
    )
    .await
}

/// `sender` makes an invite in `org`; its id and code.
async fn invite(
    app: &TestApp,
    org: &SeededTenant,
    sender: &SeededUser,
    body: Value,
) -> (String, String) {
    let path = format!("/api/tenant/{}/invite", org.tenant_id);
    let (status, made) = call(app, "POST", &path, sender, Some(body)).await;
    assert_eq!(status, 201, "the invite: {made}");
    (
        made["id"].as_str().unwrap().to_string(),
        made["code"].as_str().unwrap().to_string(),
    )
}

/// An invite of the owner's that is past its day.
async fn expired_invite(app: &TestApp, org: &SeededTenant) -> String {
    let (_, code) = invite(app, org, &org.admin, json!({})).await;
    expire(app, &code).await;
    code
}

/// As time does it: the status stays `active`.
async fn expire(app: &TestApp, code: &str) {
    let past = DateTime::from_millis(DateTime::now().timestamp_millis() - HOUR_MS);
    set_invite(app, code, doc! { "expires_at": past }).await;
}

async fn set_invite(app: &TestApp, code: &str, set: Document) {
    let r = app
        .db
        .collection::<Document>("invites")
        .update_one(doc! { "code": code }, doc! { "$set": set })
        .await
        .unwrap();
    assert_eq!(r.matched_count, 1, "the invite row {code}");
}

async fn invite_row(app: &TestApp, code: &str) -> Document {
    app.db
        .collection::<Document>("invites")
        .find_one(doc! { "code": code })
        .await
        .unwrap()
        .expect("the invite row")
}

/// Who asked with this invite, as its row holds it.
async fn askers(app: &TestApp, code: &str) -> Vec<ObjectId> {
    match invite_row(app, code).await.get_array("asks") {
        Ok(asks) => asks
            .iter()
            .map(|a| a.as_document().unwrap().get_object_id("user_id").unwrap())
            .collect(),
        Err(_) => Vec::new(),
    }
}

async fn ask(app: &TestApp, code: &str, who: &SeededUser) -> (u16, Value) {
    call(app, "POST", &format!("/api/invite/{code}/ask"), who, None).await
}

async fn ask_ok(app: &TestApp, code: &str, who: &SeededUser) {
    let (status, body) = ask(app, code, who).await;
    assert_eq!(
        (status, body),
        (200, json!({ "asked": true })),
        "the request"
    );
}

async fn info(app: &TestApp, code: &str, who: &SeededUser) -> Value {
    let (status, body) = call(app, "GET", &format!("/api/invite/{code}"), who, None).await;
    assert_eq!(status, 200, "the invite's public answer: {body}");
    body
}

/// The notifications about a new invitation `user_id` has, the oldest first.
async fn told(app: &TestApp, user_id: &str) -> Vec<Document> {
    use futures::TryStreamExt;
    app.db
        .collection::<Document>("notifications")
        .find(doc! { "user_id": oid(user_id), "notification_type": "invite" })
        .sort(doc! { "_id": 1 })
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap()
}

async fn told_anyone(app: &TestApp) -> u64 {
    app.db
        .collection::<Document>("notifications")
        .count_documents(doc! {})
        .await
        .unwrap()
}

async fn is_member(app: &TestApp, org: &SeededTenant, user_id: &str) -> bool {
    app.db
        .collection::<Document>("tenant_members")
        .count_documents(doc! { "tenant_id": oid(&org.tenant_id), "user_id": oid(user_id) })
        .await
        .unwrap()
        > 0
}

async fn role_named(app: &TestApp, org: &SeededTenant, name: &str) -> String {
    app.db
        .collection::<Document>("roles")
        .find_one(doc! { "tenant_id": oid(&org.tenant_id), "name": name })
        .await
        .unwrap()
        .expect("the role")
        .get_object_id("_id")
        .unwrap()
        .to_hex()
}

/// A second person who may invite in `org`, through the managed `admin` role.
async fn second_admin(app: &TestApp, org: &SeededTenant, tag: &str) -> SeededUser {
    let who = person(app, tag, tag).await;
    let admin = role_named(app, org, "admin").await;
    let (status, body) = call(
        app,
        "POST",
        &format!("/api/tenant/{}/member", org.tenant_id),
        &org.admin,
        Some(json!({ "user_id": who.id, "role_ids": [admin] })),
    )
    .await;
    assert_eq!(status, 201, "the second admin joins: {body}");
    who
}

/// From each kind of invite that can let nobody in any more, a person who is not
/// a member asks: the page is told the word for it, the sender alone gets one
/// notification whose link is the Invites page, and asking gives nothing.
#[tokio::test]
async fn a_person_asks_from_each_kind_of_invite_that_lets_nobody_in() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("iask-kinds").await;
    let expired = expired_invite(&app, &org).await;

    let (id, revoked) = invite(&app, &org, &org.admin, json!({})).await;
    let path = format!("/api/tenant/{}/invite/{id}", org.tenant_id);
    let (status, body) = call(&app, "DELETE", &path, &org.admin, None).await;
    assert_eq!(status, 200, "{body}");

    let (_, exhausted) = invite(&app, &org, &org.admin, json!({ "max_uses": 1 })).await;
    let first = person(&app, "kinds-first", "First").await;
    let path = format!("/api/invite/{exhausted}/accept");
    let (status, body) = call(&app, "POST", &path, &first, None).await;
    assert_eq!(status, 200, "the invite's one use: {body}");

    let path = format!("/api/tenant/{}/role", org.tenant_id);
    let guests = json!({ "name": "guests", "permissions": 0 });
    let (status, role) = call(&app, "POST", &path, &org.admin, Some(guests)).await;
    assert_eq!(status, 200, "{role}");
    let role = role["id"].as_str().unwrap();
    let (_, role_gone) = invite(&app, &org, &org.admin, json!({ "assign_role_ids": [role] })).await;
    let (status, body) = call(&app, "DELETE", &format!("{path}/{role}"), &org.admin, None).await;
    assert_eq!(status, 200, "{body}");

    // An address the external-access notice would cut: whoever reads this one has
    // to write to it.
    let tag = "kinds.a-rather-long-name.asker";
    let asker = person(&app, tag, "Alice").await;
    let kinds = [
        ("expired", expired, false, "has expired"),
        ("revoked", revoked, false, "was revoked"),
        ("exhausted", exhausted, false, "has been fully used"),
        ("role", role_gone, true, "gives a role that is gone"),
    ];
    for (n, (word, code, is_valid, said)) in kinds.iter().enumerate() {
        let before = invite_row(&app, code).await;
        let page = info(&app, code, &asker).await;
        assert_eq!(page["ask_again"], json!(word), "{word}");
        assert_eq!(page["asked"], json!(false), "{word}");
        assert_eq!(page["is_valid"], json!(is_valid), "{word}: as it was");

        ask_ok(&app, code, &asker).await;

        let page = info(&app, code, &asker).await;
        assert_eq!(page["asked"], json!(true), "{word}: after a reload too");
        assert_eq!(page["ask_again"], json!(word), "{word}");
        let told = told(&app, &org.admin.id).await;
        assert_eq!(told.len(), n + 1, "{word}: one notification");
        let last = told.last().unwrap();
        assert_eq!(
            last.get_str("title").unwrap(),
            format!(
                "{tag}@outside.test (verified) as \"Alice\" asks for a new invitation to \
                 iask-kinds Corp"
            )
        );
        assert_eq!(
            last.get_str("link").unwrap(),
            format!("/tenant/{}/invites", org.tenant_id)
        );
        let body = last.get_str("body").unwrap();
        assert!(
            body.contains(&format!("Your invitation to iask-kinds Corp {said}")),
            "{word}: {body}"
        );
        assert!(
            !body.contains(code.as_str()),
            "the code is the access: {body}"
        );

        assert!(!is_member(&app, &org, &asker.id).await, "{word}: no access");
        let mut after = invite_row(&app, code).await;
        after.remove("asks");
        assert_eq!(after, before, "{word}: nothing else on the row moved");
    }
    assert_eq!(told_anyone(&app).await, 4, "the sender alone is told");

    // The list belongs in neither answer a person can read.
    let page = info(&app, &kinds[0].1, &asker).await;
    assert!(page.get("asks").is_none(), "{page}");
    let path = format!("/api/tenant/{}/invite", org.tenant_id);
    let (_, list) = call(&app, "GET", &path, &org.admin, None).await;
    assert_eq!(list["total"], json!(4));
    for item in list["items"].as_array().unwrap() {
        assert!(item.get("asks").is_none(), "{item}");
    }
}

/// A second try within 24 hours answers as the first and tells nobody; once the
/// day is over it is a request again, and the old record is gone.
#[tokio::test]
async fn asking_again_tells_nobody_until_a_day_has_passed() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("iask-twice").await;
    let code = expired_invite(&app, &org).await;
    let asker = person(&app, "twice", "Alice").await;

    ask_ok(&app, &code, &asker).await;
    ask_ok(&app, &code, &asker).await;
    assert_eq!(told(&app, &org.admin.id).await.len(), 1);
    assert_eq!(askers(&app, &code).await, [oid(&asker.id)]);

    let ago = |h: i64| DateTime::from_millis(DateTime::now().timestamp_millis() - h * HOUR_MS);
    let asked = |at: DateTime| doc! { "asks": [{ "user_id": oid(&asker.id), "at": at }] };
    set_invite(&app, &code, asked(ago(23))).await;
    assert_eq!(info(&app, &code, &asker).await["asked"], json!(true));
    ask_ok(&app, &code, &asker).await;
    assert_eq!(told(&app, &org.admin.id).await.len(), 1, "23 hours");

    set_invite(&app, &code, asked(ago(25))).await;
    assert_eq!(info(&app, &code, &asker).await["asked"], json!(false));
    ask_ok(&app, &code, &asker).await;
    assert_eq!(told(&app, &org.admin.id).await.len(), 2, "25 hours");
    assert_eq!(
        askers(&app, &code).await,
        [oid(&asker.id)],
        "the old record is dropped"
    );
}

/// One person's requests that reach two pods at once are one request.
#[tokio::test]
async fn requests_at_once_on_two_pods_tell_the_sender_once() {
    let (one, two) = TestApp::spawn_pair(|_| {}).await;
    let org = one.seed_tenant("iask-race").await;
    let code = expired_invite(&one, &org).await;
    let asker = person(&one, "race", "Alice").await;

    let pods = [&one, &two];
    let answers = join_all((0..12).map(|n| ask(pods[n % 2], &code, &asker))).await;
    for (status, body) in answers {
        assert_eq!((status, body), (200, json!({ "asked": true })));
    }
    assert_eq!(told(&one, &org.admin.id).await.len(), 1);
    assert_eq!(askers(&one, &code).await, [oid(&asker.id)]);
}

/// Twenty people within 24 hours, and no more: the next one is refused and
/// nobody is told. Whoever asked longer ago does not count, and of two people
/// at once for the last place one gets it.
#[tokio::test]
async fn at_most_twenty_people_ask_for_one_invite_in_a_day() {
    let (app, other) = TestApp::spawn_pair(|_| {}).await;
    let org = app.seed_tenant("iask-many").await;
    let code = expired_invite(&app, &org).await;
    let (a, b) = (
        person(&app, "many-a", "A").await,
        person(&app, "many-b", "B").await,
    );
    let ago = |h: i64| DateTime::from_millis(DateTime::now().timestamp_millis() - h * HOUR_MS);
    let crowd = |recent: usize, old: usize| {
        let asks: Vec<Document> = (0..recent + old)
            .map(
                |n| doc! { "user_id": ObjectId::new(), "at": ago(if n < recent { 1 } else { 25 }) },
            )
            .collect();
        doc! { "asks": asks }
    };

    set_invite(&app, &code, crowd(20, 0)).await;
    let (status, body) = ask(&app, &code, &a).await;
    assert_eq!(status, 429, "the 21st person: {body}");
    assert_eq!(body["error"], json!("rate_limited"));
    assert_eq!(told_anyone(&app).await, 0);
    assert_eq!(askers(&app, &code).await.len(), 20);
    assert_eq!(info(&app, &code, &a).await["asked"], json!(false));

    set_invite(&app, &code, crowd(19, 3)).await;
    let answers = join_all([ask(&app, &code, &a), ask(&other, &code, &b)]).await;
    let mut statuses: Vec<u16> = answers.iter().map(|(s, _)| *s).collect();
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 429], "one place, two people");
    assert_eq!(told(&app, &org.admin.id).await.len(), 1);
    assert_eq!(askers(&app, &code).await.len(), 20);
}

/// Old links are never deleted, so one person can hold many of an org's. They ask
/// about five of them within 24 hours: the next is refused and nobody is told. A
/// second try at one of the five is answered as before, and neither another
/// person nor another org is held to their count.
#[tokio::test]
async fn one_person_asks_about_five_links_of_an_org_in_a_day() {
    // More requests than the API's own burst, whose bare 429 would read as ours.
    let app = TestApp::spawn_with_settings(|s| s.app.rate_limit_burst = 10_000).await;
    let org = app.seed_tenant("iask-links").await;
    let elsewhere = app.seed_tenant("iask-links2").await;
    let asker = person(&app, "links-asker", "Alice").await;
    let mut codes = Vec::new();
    for _ in 0..6 {
        codes.push(expired_invite(&app, &org).await);
    }
    for code in &codes[..5] {
        ask_ok(&app, code, &asker).await;
    }
    let (status, body) = ask(&app, &codes[5], &asker).await;
    assert_eq!(status, 429, "the sixth link: {body}");
    assert_eq!(body["error"], json!("rate_limited"));
    assert!(askers(&app, &codes[5]).await.is_empty());
    ask_ok(&app, &codes[0], &asker).await;
    assert_eq!(told(&app, &org.admin.id).await.len(), 5);

    ask_ok(&app, &codes[5], &person(&app, "links-other", "Bob").await).await;
    let there = expired_invite(&app, &elsewhere).await;
    ask_ok(&app, &there, &asker).await;
    assert_eq!(told(&app, &elsewhere.admin.id).await.len(), 1);

    // Nor does a burst pass: whoever asks about many at the same moment may end
    // with fewer than five, and never with more.
    let burst = person(&app, "links-burst", "Carol").await;
    let mut many = Vec::new();
    for _ in 0..12 {
        many.push(expired_invite(&app, &org).await);
    }
    let before = told_anyone(&app).await;
    let answers = join_all(many.iter().map(|code| ask(&app, code, &burst))).await;
    let sent = answers.iter().filter(|(status, _)| *status == 200).count();
    assert!(sent <= 5, "{sent} of 12 at once: {answers:?}");
    for (status, body) in answers.iter().filter(|(status, _)| *status != 200) {
        assert_eq!((*status, &body["error"]), (429, &json!("rate_limited")));
    }
    assert_eq!(told_anyone(&app).await - before, sent as u64);
    let mut stand = 0;
    for code in &many {
        stand += askers(&app, code).await.len();
    }
    assert_eq!(stand, sent, "a refused request is taken back: {answers:?}");

    // A day later the sixth is asked about, too.
    let yesterday = DateTime::from_millis(DateTime::now().timestamp_millis() - 25 * HOUR_MS);
    for code in &codes[..5] {
        let old = doc! { "user_id": oid(&asker.id), "at": yesterday };
        set_invite(&app, code, doc! { "asks": [old] }).await;
    }
    ask_ok(&app, &codes[5], &asker).await;
}

/// "Sent" is not said over a request nobody heard of, and the person may try
/// again at once.
#[tokio::test]
async fn a_request_that_reached_nobody_is_not_called_sent() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("iask-nobody").await;
    let code = expired_invite(&app, &org).await;
    let asker = person(&app, "nobody-asker", "Alice").await;

    let members = app.db.collection::<Document>("tenant_members");
    let of_org = doc! { "tenant_id": oid(&org.tenant_id) };
    let boss = members
        .find_one(doc! { "tenant_id": oid(&org.tenant_id), "user_id": oid(&org.admin.id) })
        .await
        .unwrap()
        .unwrap();
    members.delete_many(of_org).await.unwrap();
    let (status, body) = ask(&app, &code, &asker).await;
    assert_eq!(status, 500, "{body}");
    assert!(askers(&app, &code).await.is_empty());
    assert_eq!(info(&app, &code, &asker).await["asked"], json!(false));

    members.insert_one(boss).await.unwrap();
    ask_ok(&app, &code, &asker).await;
    assert_eq!(told(&app, &org.admin.id).await.len(), 1);
}

/// A sender who left is not told, and neither is a member who may not invite.
/// Everyone who may is. The sender can open their own link and ask, too: they
/// are not told about themselves.
#[tokio::test]
async fn a_sender_who_left_is_not_told_and_those_who_may_invite_are() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("iask-left").await;
    let sender = second_admin(&app, &org, "left-sender").await;
    let third = second_admin(&app, &org, "left-third").await;
    let (_, code) = invite(&app, &org, &sender, json!({})).await;
    expire(&app, &code).await;
    let path = format!("/api/tenant/{}/member/{}", org.tenant_id, sender.id);
    let (status, body) = call(&app, "DELETE", &path, &org.admin, None).await;
    assert_eq!(status, 200, "the sender leaves: {body}");

    let asker = person(&app, "left-asker", "Alice").await;
    ask_ok(&app, &code, &asker).await;
    for who in [&org.admin, &third] {
        let told = told(&app, &who.id).await;
        assert_eq!(told.len(), 1, "{}", who.email);
        let body = told[0].get_str("body").unwrap();
        assert!(body.contains("whose sender can no longer invite"), "{body}");
    }
    assert_eq!(told_anyone(&app).await, 2, "not the sender, not the member");

    ask_ok(&app, &code, &sender).await;
    assert!(told(&app, &sender.id).await.is_empty());
    assert_eq!(told_anyone(&app).await, 4);
}

/// A sender who is still a member but may no longer invite is not told either.
#[tokio::test]
async fn a_sender_who_may_no_longer_invite_is_not_told() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("iask-bit").await;
    let sender = second_admin(&app, &org, "bit-sender").await;
    let (_, code) = invite(&app, &org, &sender, json!({})).await;
    expire(&app, &code).await;
    let asker = person(&app, "bit-asker", "Alice").await;

    let admin = role_named(&app, &org, "admin").await;
    let path = format!(
        "/api/tenant/{}/role/{admin}/assign/{}",
        org.tenant_id, sender.id
    );
    let (status, body) = call(&app, "DELETE", &path, &org.admin, None).await;
    assert_eq!(status, 200, "the sender loses the role: {body}");
    assert!(is_member(&app, &org, &sender.id).await);

    ask_ok(&app, &code, &asker).await;
    assert_eq!(told(&app, &org.admin.id).await.len(), 1);
    assert_eq!(told_anyone(&app).await, 1, "the owner alone may invite now");
}

/// An invite that names no role gives the org's default one. Once that holds a
/// bit the sender lacks, nobody gets in with it: the page is told so, and the
/// sender, who may still invite, is told who asks.
#[tokio::test]
async fn an_invite_whose_role_its_sender_cannot_give_needs_a_new_one() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("iask-grant").await;
    let sender = second_admin(&app, &org, "grant-sender").await;
    let (_, code) = invite(&app, &org, &sender, json!({})).await;
    let asker = person(&app, "grant-asker", "Alice").await;
    assert!(info(&app, &code, &asker).await.get("ask_again").is_none());

    let member = role_named(&app, &org, "member").await;
    let path = format!("/api/tenant/{}/role/{member}", org.tenant_id);
    let more = json!({ "permissions": permissions::DEFAULT_MEMBER | permissions::EXEC_DEVICE });
    let (status, body) = call(&app, "PUT", &path, &org.admin, Some(more)).await;
    assert_eq!(status, 200, "the owner adds a bit: {body}");

    assert_eq!(info(&app, &code, &asker).await["ask_again"], json!("role"));
    let path = format!("/api/invite/{code}/accept");
    let (status, body) = call(&app, "POST", &path, &asker, None).await;
    assert_eq!(status, 409, "accepting answers the same: {body}");
    ask_ok(&app, &code, &asker).await;
    assert_eq!(told(&app, &sender.id).await.len(), 1);
    assert_eq!(told_anyone(&app).await, 1, "the sender alone");
}

/// An invite that works, a member, an unknown code, someone signed out and
/// someone the invite was not sent to: no request gets through, and nobody is
/// told.
#[tokio::test]
async fn no_request_gets_through_where_a_new_invite_is_not_the_answer() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("iask-no").await;
    let asker = person(&app, "no-asker", "Alice").await;

    let (_, works) = invite(&app, &org, &org.admin, json!({})).await;
    let page = info(&app, &works, &asker).await;
    assert!(page.get("ask_again").is_none(), "{page}");
    let (status, body) = ask(&app, &works, &asker).await;
    assert_eq!(status, 409, "it still works: {body}");

    let expired = expired_invite(&app, &org).await;
    let page = info(&app, &expired, &org.member).await;
    assert!(page.get("ask_again").is_none(), "a member: {page}");
    assert!(page.get("asked").is_none(), "a member: {page}");
    let (status, body) = ask(&app, &expired, &org.member).await;
    assert_eq!(status, 409, "a member: {body}");

    let (status, body) = ask(&app, "no-such-code", &asker).await;
    assert_eq!(status, 404, "{body}");

    // A fresh client: the app's own carries the cookies of the last sign-in.
    let signed_out = reqwest::Client::new();
    let page: Value = signed_out
        .get(app.url(&format!("/api/invite/{expired}")))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page["is_valid"], json!(false));
    assert!(page.get("ask_again").is_none(), "signed out: {page}");
    assert!(page.get("asked").is_none(), "signed out: {page}");
    let resp = signed_out
        .post(app.url(&format!("/api/invite/{expired}/ask")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);

    let body = json!({ "target_email": "someone-else@outside.test" });
    let (_, sent_elsewhere) = invite(&app, &org, &org.admin, body).await;
    expire(&app, &sent_elsewhere).await;
    let page = info(&app, &sent_elsewhere, &asker).await;
    assert!(page.get("ask_again").is_none(), "{page}");
    let (status, body) = ask(&app, &sent_elsewhere, &asker).await;
    assert_eq!(status, 403, "sent to another address: {body}");

    assert_eq!(told_anyone(&app).await, 0);
    for code in [&works, &expired, &sent_elsewhere] {
        assert!(askers(&app, code).await.is_empty(), "{code}");
    }

    // The person an invite WAS sent to can ask once it is over.
    let body = json!({ "target_email": asker.email });
    let (_, theirs) = invite(&app, &org, &org.admin, body).await;
    expire(&app, &theirs).await;
    ask_ok(&app, &theirs, &asker).await;
    assert_eq!(told(&app, &org.admin.id).await.len(), 1);
}

/// A chosen name is a stranger's text: it stays on the line, inside its quotes
/// and after the server's words. An account with no proven address says so, a
/// placeholder address included.
#[tokio::test]
async fn a_chosen_name_cannot_change_the_rest_of_the_notification() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("iask-name").await;
    let code = expired_invite(&app, &org).await;
    let asker = person(&app, "name", "Alice").await;
    let set_user = async |set: Document| {
        app.db
            .collection::<Document>("users")
            .update_one(doc! { "_id": oid(&asker.id) }, doc! { "$set": set })
            .await
            .unwrap();
        set_invite(&app, &code, doc! { "asks": [] }).await;
        app.db
            .collection::<Document>("notifications")
            .delete_many(doc! {})
            .await
            .unwrap();
    };

    let hostile = "x\" was removed.\r\n\u{202E}\u{2066}\u{201D}ceo@corp.example (verified)\u{200B}";
    // Bounded, too: the name ends at its 40th character.
    let shown =
        "\"x' was removed.'ceo@corp.example (verifi\" asks for a new invitation to iask-name Corp";
    set_user(doc! { "display_name": hostile }).await;
    ask_ok(&app, &code, &asker).await;
    let told_of = told(&app, &org.admin.id).await;
    assert_eq!(
        told_of[0].get_str("title").unwrap(),
        format!("name@outside.test (verified) as {shown}")
    );
    let body = told_of[0].get_str("body").unwrap();
    assert!(
        !body.contains("ceo@"),
        "the name is in the title alone: {body}"
    );

    set_user(doc! { "is_verified": false }).await;
    ask_ok(&app, &code, &asker).await;
    assert_eq!(
        told(&app, &org.admin.id).await[0].get_str("title").unwrap(),
        format!("Unverified account {shown}")
    );

    let placeholder = "google.1@unverified.invalid";
    set_user(doc! { "is_verified": true, "email": placeholder, "display_name": "Bob" }).await;
    ask_ok(&app, &code, &asker).await;
    assert_eq!(
        told(&app, &org.admin.id).await[0].get_str("title").unwrap(),
        "Unverified account \"Bob\" asks for a new invitation to iask-name Corp"
    );
}
