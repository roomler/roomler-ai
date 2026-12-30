// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! Platform user analytics (wave 2): who is connected, for how long,
//! from what browser, and from where.
//!
//! **Privacy shape, decided up front.** The raw client IP is used ONCE,
//! at connect time, to resolve a country — and then dropped. Nothing
//! here stores an address, and page paths are normalised (`/tenant/:id`)
//! so no room, message or tenant identifier ends up in an analytics
//! row. What remains is deliberately coarse: user, org, duration,
//! browser family, platform, country, page.
//!
//! Country resolution is OPTIONAL and pluggable — point
//! `ROOMLER__STATS__GEOIP_MMDB` at a MaxMind-format country database
//! (DB-IP, GeoLite2) and it resolves; leave it unset, or set it empty, and
//! every session records `unknown`. The server image names DB-IP's
//! CC BY 4.0 "IP to Country Lite" by default (#1896, `files/geoip/README.md`);
//! no dataset is vendored into the repo, and an absent database yields an
//! honest "we don't know" rather than a guess.

use std::net::IpAddr;

use bson::{DateTime, doc, oid::ObjectId};

/// Browser family + OS platform, the only two things we take from a
/// User-Agent. Hand-rolled: pulling a UA-parsing crate (and its
/// regex database) for two coarse labels is not a trade worth making,
/// and the match order below is the whole subtlety — every Chromium
/// browser also says "Chrome", and everything says "Mozilla".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UaInfo {
    pub browser: &'static str,
    pub platform: &'static str,
}

pub fn parse_ua(ua: &str) -> UaInfo {
    let u = ua.to_ascii_lowercase();
    // Order matters: the more specific brand must win over the engine
    // it embeds (Edge/Opera/Brave all carry "chrome").
    let browser = if u.contains("edg/") || u.contains("edga/") || u.contains("edgios/") {
        "Edge"
    } else if u.contains("opr/") || u.contains("opera") {
        "Opera"
    } else if u.contains("brave") {
        "Brave"
    } else if u.contains("vivaldi") {
        "Vivaldi"
    } else if u.contains("firefox") || u.contains("fxios") {
        "Firefox"
    } else if u.contains("chrome") || u.contains("crios") || u.contains("chromium") {
        "Chrome"
    } else if u.contains("safari") {
        // Only after every Chromium brand is excluded: they all claim
        // "safari" for legacy reasons.
        "Safari"
    } else if u.contains("electron") || u.contains("tauri") || u.contains("roomler") {
        "Desktop app"
    } else if u.is_empty() {
        "unknown"
    } else {
        "Other"
    };

    let platform = if u.contains("android") {
        "Android"
    } else if u.contains("iphone") || u.contains("ipad") || u.contains("ios") {
        "iOS"
    } else if u.contains("windows") {
        "Windows"
    } else if u.contains("mac os") || u.contains("macintosh") {
        "macOS"
    } else if u.contains("cros") {
        "ChromeOS"
    } else if u.contains("linux") || u.contains("x11") {
        "Linux"
    } else {
        "unknown"
    };

    UaInfo { browser, platform }
}

/// Country lookup backed by an optional MaxMind-format database.
///
/// Held as `Option`: with no database configured every call answers
/// `None`, which surfaces as `unknown` — never a fabricated country.
pub struct GeoIp {
    reader: Option<maxminddb::Reader<Vec<u8>>>,
}

impl GeoIp {
    /// Open the database named by `stats.geoip_mmdb`. A missing or
    /// unreadable file is logged and degrades to "no geo", because
    /// analytics must never keep the server from starting.
    ///
    /// An EMPTY value is an explicit "off", not a broken path. The image
    /// names a database by default (#1896), so an operator who wants no
    /// country lookup at all sets the variable to `""`. That must not log a
    /// warning on every boot.
    pub fn open(path: Option<&str>) -> Self {
        let path = path.map(str::trim).filter(|p| !p.is_empty());
        let reader = path.and_then(|p| match maxminddb::Reader::open_readfile(p) {
            Ok(r) => {
                // WHICH database and HOW OLD: a country database goes stale
                // month by month, and the dashboard's credit depends on whose
                // data it is. The image's CI smoke greps this line.
                tracing::info!(
                    path = %p,
                    database = %r.metadata.database_type,
                    built = %built_on(r.metadata.build_epoch),
                    "geoip database loaded"
                );
                Some(r)
            }
            Err(e) => {
                tracing::warn!(path = %p, %e, "geoip database unusable — countries will read 'unknown'");
                None
            }
        });
        Self { reader }
    }

    pub fn enabled(&self) -> bool {
        self.reader.is_some()
    }

    /// The loaded database's own `database_type` (`DBIP-Country-Lite`,
    /// `GeoLite2-Country`, …), or `None` with no database. The dashboard
    /// keys its attribution on this, so a deployment that supplies its own
    /// database is never credited to someone else's.
    pub fn database(&self) -> Option<&str> {
        self.reader
            .as_ref()
            .map(|r| r.metadata.database_type.as_str())
    }

    /// ISO country code for an address, or `None` when unresolvable —
    /// an address the database doesn't cover is a normal outcome, not an
    /// error worth logging on every connection.
    pub fn country(&self, ip: IpAddr) -> Option<String> {
        let r = self.reader.as_ref()?;
        let looked: maxminddb::geoip2::Country = r.lookup(ip).ok()?;
        looked.country?.iso_code.map(str::to_string)
    }
}

/// The database's `build_epoch` as a calendar date, for the load log.
fn built_on(epoch: u64) -> String {
    let date = i64::try_from(epoch)
        .ok()
        .and_then(|s| s.checked_mul(1000))
        .and_then(|ms| DateTime::from_millis(ms).try_to_rfc3339_string().ok());
    match date {
        Some(d) => d.get(..10).unwrap_or(&d).to_string(),
        None => format!("epoch {epoch}"),
    }
}

/// Collapse a SPA path to its route shape: every id-looking segment
/// becomes `:id`, so analytics rows can be grouped by page without
/// carrying tenant/room/message identifiers around.
pub fn normalize_path(path: &str) -> String {
    let cleaned = path.split(['?', '#']).next().unwrap_or(path);
    let mut out = String::with_capacity(cleaned.len());
    for seg in cleaned.split('/') {
        if seg.is_empty() {
            continue;
        }
        out.push('/');
        if is_id_like(seg) {
            out.push_str(":id");
        } else {
            out.push_str(&seg.to_ascii_lowercase());
        }
    }
    if out.is_empty() { "/".to_string() } else { out }
}

fn is_id_like(seg: &str) -> bool {
    // 24-hex ObjectId, a UUID, or any long digit run.
    let hex24 = seg.len() == 24 && seg.chars().all(|c| c.is_ascii_hexdigit());
    let uuid = seg.len() == 36 && seg.matches('-').count() == 4;
    let numeric = seg.len() > 6 && seg.chars().all(|c| c.is_ascii_digit());
    hex24 || uuid || numeric
}

/// #5053 — a user socket's analytics row, written off the socket's path.
///
/// [`SessionRow::open`] builds the row at once, its `started_at` the socket's
/// start, and hands its write to a task of its own: the socket goes on to its
/// `connected` frame without waiting on the database. The guard stands for
/// the socket. Dropping it, at the socket's end, stamps that end and has the
/// task close the row with it ([`close_row`]), once the write has returned: a
/// row that lands after its socket ended is closed too, at the socket's end,
/// not at the write's return.
///
/// Until #5053 the socket's task awaited the write ahead of `connected`, with
/// no bound of its own. A database that took the write and never answered
/// held the first frame of every new socket on its pod, while each page
/// waited on its socket and dialled again into the same write.
///
/// ⚠️ The write has no bound here either, on purpose ([`spawn_row`] says
/// why). `spawn_row_never_gives_up_on_its_write` pins `spawn_row`'s side; a
/// bound put inside the insert `open` hands it is the server cell's to catch
/// (`crates/tests/src/socket_connect_tests.rs`), when shorter than its hold.
#[must_use = "dropping the guard closes the row: hold it for the socket's life"]
pub struct SessionRow {
    /// Sent, with the socket's end, when the guard drops: the task's signal
    /// to close the row. `None` with stats off: no row, no task.
    ends: Option<tokio::sync::oneshot::Sender<DateTime>>,
}

impl Drop for SessionRow {
    fn drop(&mut self) {
        if let Some(ends) = self.ends.take() {
            // The task is gone only with the runtime: nobody to tell then.
            let _ = ends.send(DateTime::now());
        }
    }
}

impl SessionRow {
    /// Start the socket's row: built now, written by a task of its own, and
    /// closed by that task once the write has returned and the guard is
    /// gone. With `stats.enabled` off there is no row.
    pub fn open(
        state: &crate::Core,
        user_id: ObjectId,
        tenant_id: Option<ObjectId>,
        ua: &str,
        ip: Option<IpAddr>,
    ) -> Self {
        if !state.settings.stats.enabled {
            return Self { ends: None };
        }
        let info = parse_ua(ua);
        // The IP is resolved and DROPPED here — it is never written.
        let country = ip
            .and_then(|ip| state.geoip.country(ip))
            .unwrap_or_else(|| "unknown".to_string());
        let id = ObjectId::new();
        let doc = doc! {
            "_id": id,
            "user_id": user_id,
            "tenant_id": tenant_id,
            "started_at": DateTime::now(),
            "ended_at": bson::Bson::Null,
            "browser": info.browser,
            "platform": info.platform,
            "country": country,
            "pod": state.pod.pod_id.clone(),
            // #5059 — the process: a pod id is a node's address, which the
            // next process on it takes over.
            "epoch": state.pod.epoch.clone(),
        };
        let rows = state.db.collection::<bson::Document>(WS_SESSIONS);
        let insert = rows.clone();
        spawn_row(
            async move {
                if let Err(e) = insert.insert_one(doc).await {
                    // Closed all the same: an insert whose answer was lost
                    // may have landed, and a close that finds no row is a
                    // no-op.
                    tracing::debug!(%e, "ws session open persist failed");
                }
            },
            move |ended_at| async move { close_row(&rows, id, ended_at).await },
        )
    }
}

/// #5053 — the row's task: its `write`, then the guard's drop, then its
/// `close` with the socket's end that the drop stamped. What `open` hands it
/// is the database's part; the order, and the absence of a bound, are this
/// function's, so a cell can hold both to the letter.
///
/// ⚠️ No bound on the write, on purpose:
/// - A give-up stops the client waiting, not the server: an insert it has
///   taken lands later, after the close found nothing to close, and stays
///   open. The analytics reads an open row as connected until now
///   (`$ifNull: [$ended_at, $$NOW]`, `crates/api/src/routes/stats.rs`).
/// - What the wait holds is one parked task for each socket opened during
///   the stall, the ended ones included, and, only while a primary has taken
///   the write and not answered, one of the pool's connections
///   (`max_pool_size`, the driver's 10 unless configured). With no primary
///   at all the write waits in server selection, which holds no connection
///   and ends in an error at its own bound.
/// - ⚠️ The limit: in a stall of writes alone (a majority write concern with
///   no `wtimeout` while replication stalls), ten parked writes hold the
///   whole pool, and the pod's other operations on the primary, reads
///   included, wait in its checkout behind them until the stall ends. A
///   give-up would free its connection and bring back the row that lands
///   open; the bound that frees it and keeps the row closable is the
///   server's, a `wtimeout` on the row's write concern (a follow-up).
fn spawn_row<W, C, F>(write: W, close: C) -> SessionRow
where
    W: std::future::Future<Output = ()> + Send + 'static,
    C: FnOnce(DateTime) -> F + Send + 'static,
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let (ends, ended) = tokio::sync::oneshot::channel::<DateTime>();
    tokio::spawn(async move {
        write.await;
        // The guard drops at the socket's end, or dropped while the write was
        // out: either way the end it stamped is the row's. A guard gone
        // without a send cannot be (its `Drop` sends); now stands in.
        let ended_at = ended.await.unwrap_or_else(|_| DateTime::now());
        close(ended_at).await;
    });
    SessionRow { ends: Some(ends) }
}

/// Close a WS session row at `ended_at`, the socket's end, stamping its
/// duration. Only an open row, or one another pod ended for this one
/// ([`end_rows_of_gone_pods`]): the pod that held the socket knows its end
/// best. A second close moves nothing.
async fn close_row(rows: &mongodb::Collection<bson::Document>, id: ObjectId, ended_at: DateTime) {
    let update = vec![
        doc! { "$set": {
            "ended_at": bson::Bson::DateTime(ended_at),
            "duration_s": { "$divide": [
                { "$subtract": [ bson::Bson::DateTime(ended_at), "$started_at" ] },
                1000,
            ]},
        }},
        doc! { "$unset": "end_source" },
    ];
    let open = doc! {
        "_id": id,
        "$or": [ { "ended_at": bson::Bson::Null }, { "end_source": POD_GONE } ],
    };
    if let Err(e) = rows.update_one(open, update).await {
        tracing::debug!(%e, "ws session close persist failed");
    }
}

pub const WS_SESSIONS: &str = "ws_sessions";
pub const PAGE_VIEWS: &str = "page_views";

/// `end_source` of a row another pod ended, because the process that held the
/// socket is gone.
pub const POD_GONE: &str = "pod_gone";

/// How often each pod looks for the rows of one that is gone.
const SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// The core's own jobs, which the host runs beside its modules': the rows of
/// pods that are gone, at this pod's boot and then each minute. On every pod:
/// each write is a compare on the row being open.
pub fn jobs(core: &crate::Core) -> Vec<crate::job::Job> {
    let run = |core: crate::Core| async move {
        let ended = end_rows_of_gone_pods(&core).await?;
        if ended > 0 {
            tracing::info!(ended, "socket rows of pods that are gone: ended");
        }
        Ok(())
    };
    let (boot, tick) = (core.clone(), core.clone());
    vec![
        crate::job::Job::at_startup("gone-pod-socket-rows", false, move || run(boot.clone())),
        crate::job::Job::every(
            "gone-pod-socket-rows-sweep",
            SWEEP_EVERY,
            false,
            move || run(tick.clone()),
        ),
    ]
}

/// #5059 — end the rows of sockets whose process is gone
/// ([`crate::cluster::process`]). A pod's exit closes no row: until this, each
/// roll left every live socket's row open, and the analytics read an open row
/// as connected until now.
///
/// A row ends at its process's last sign of life, never at the sweep's clock,
/// and never before it began. A row that names no process on record (a server
/// from before #5059 wrote it) is ended only when it began before the process
/// now on its pod, or when nobody runs that pod. Nothing says when its socket
/// ended, so it ends where it began: it stays a visit, and adds no time.
/// Either way `end_source` says who ended it.
///
/// Returns how many rows this pod ended. Two pods at once end a row once.
pub async fn end_rows_of_gone_pods(core: &crate::Core) -> anyhow::Result<u64> {
    use crate::cluster::process::{Life, OnPod, lives, on_pod};
    use futures::TryStreamExt;

    if !core.settings.stats.enabled {
        return Ok(0);
    }
    let rows = core.db.collection::<bson::Document>(WS_SESSIONS);
    let open: Vec<bson::Document> = rows
        .aggregate(vec![
            doc! { "$match": { "ended_at": bson::Bson::Null } },
            doc! { "$group": { "_id": { "pod": "$pod", "epoch": "$epoch" } } },
        ])
        .await?
        .try_collect()
        .await?;
    let holders: Vec<(String, Option<String>)> = open
        .iter()
        .filter_map(|group| {
            let of = group.get_document("_id").ok()?;
            let epoch = of.get_str("epoch").ok().map(str::to_string);
            Some((of.get_str("pod").ok()?.to_string(), epoch))
        })
        .collect();
    let known = lives(
        core,
        holders.iter().filter_map(|(_, e)| e.clone()).collect(),
    )
    .await?;

    let mut ended = 0;
    for (pod, epoch) in holders {
        let mut of = doc! { "ended_at": bson::Bson::Null, "pod": &pod, "epoch": epoch.clone() };
        let last_seen = match epoch.and_then(|epoch| known.get(&epoch).copied()) {
            Some(Life::Gone { last_seen, .. }) => Some(last_seen),
            Some(Life::Running | Life::Unknown) => continue,
            None => {
                match on_pod(core, &pod).await? {
                    OnPod::Since(began) => {
                        of.insert("started_at", doc! { "$lt": began });
                    }
                    OnPod::Nobody => {}
                    OnPod::Unknown => continue,
                }
                None
            }
        };
        let mut no_earlier_than = vec![bson::Bson::from("$started_at")];
        no_earlier_than.extend(last_seen.map(bson::Bson::DateTime));
        let update = vec![
            doc! { "$set": { "ended_at": { "$max": no_earlier_than } } },
            doc! { "$set": {
                "duration_s": { "$divide": [
                    { "$subtract": [ "$ended_at", "$started_at" ] },
                    1000,
                ]},
                "end_source": POD_GONE,
            }},
        ];
        ended += rows.update_many(of, update).await?.modified_count;
    }
    Ok(ended)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ua_brand_beats_the_engine_it_embeds() {
        // Every Chromium browser also says "Chrome", and all of them say
        // "Safari" — the specific brand has to win.
        let edge = parse_ua(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
             Chrome/126.0.0.0 Safari/537.36 Edg/126.0.0.0",
        );
        assert_eq!(edge.browser, "Edge");
        assert_eq!(edge.platform, "Windows");

        let chrome = parse_ua(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) \
             Chrome/126.0.0.0 Safari/537.36",
        );
        assert_eq!(chrome.browser, "Chrome");
        assert_eq!(chrome.platform, "Linux");

        let safari = parse_ua(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 \
             (KHTML, like Gecko) Version/17.4 Safari/605.1.15",
        );
        assert_eq!(safari.browser, "Safari");
        assert_eq!(safari.platform, "macOS");

        let ff = parse_ua("Mozilla/5.0 (Windows NT 10.0; rv:127.0) Gecko/20100101 Firefox/127.0");
        assert_eq!(ff.browser, "Firefox");

        let ios = parse_ua(
            "Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X) AppleWebKit/605.1.15 \
             (KHTML, like Gecko) CriOS/126.0 Mobile/15E148 Safari/604.1",
        );
        assert_eq!(ios.browser, "Chrome");
        assert_eq!(ios.platform, "iOS");
    }

    #[test]
    fn unknown_ua_is_labelled_not_guessed() {
        assert_eq!(parse_ua("").browser, "unknown");
        assert_eq!(parse_ua("").platform, "unknown");
        assert_eq!(parse_ua("curl/8.4.0").browser, "Other");
    }

    #[test]
    fn paths_lose_every_identifier() {
        assert_eq!(
            normalize_path("/tenant/69a1dbbad2000f26adc875ce/room/69a1dbc8d2000f26adc875d5"),
            "/tenant/:id/room/:id"
        );
        assert_eq!(
            normalize_path("/tenant/69a1dbbad2000f26adc875ce"),
            "/tenant/:id"
        );
        assert_eq!(normalize_path("/observability"), "/observability");
        assert_eq!(normalize_path("/"), "/");
        // Query strings and fragments carry ids too — dropped whole.
        assert_eq!(normalize_path("/rooms?tab=all#x"), "/rooms");
        // UUIDs and long digit runs are ids as well.
        assert_eq!(
            normalize_path("/x/123e4567-e89b-12d3-a456-426614174000"),
            "/x/:id"
        );
        assert_eq!(normalize_path("/invite/1234567890"), "/invite/:id");
        // Short numerics are NOT ids — they're usually route params like
        // a page number, and collapsing them would erase real routes.
        assert_eq!(normalize_path("/page/42"), "/page/42");
    }

    #[test]
    fn geoip_without_a_database_answers_unknown_not_a_guess() {
        let g = GeoIp::open(None);
        assert!(!g.enabled());
        assert_eq!(g.country("8.8.8.8".parse().unwrap()), None);
        // No database ⇒ nobody to credit on the dashboard.
        assert_eq!(g.database(), None);
        // A configured-but-missing file degrades the same way.
        let g = GeoIp::open(Some("/nonexistent/GeoLite2-Country.mmdb"));
        assert!(!g.enabled());
        // An empty value is how an operator turns off the image's default
        // database (#1896): off, not a path to try.
        for off in ["", "   "] {
            let g = GeoIp::open(Some(off));
            assert!(!g.enabled());
            assert_eq!(g.database(), None);
        }
    }

    /// A two-record MaxMind DB (format 2.0), built byte by byte: one IPv4
    /// search-tree node sends 0.0.0.0/1 to `{country: {iso_code: "US"}}` and
    /// 128.0.0.0/1 to `{country: {iso_code: "DE"}}`. Small enough to read in
    /// full, and real enough that the reader the server uses opens it and
    /// decodes the same record shape DB-IP and GeoLite2 ship.
    fn tiny_country_mmdb(database_type: &str) -> Vec<u8> {
        // Data-section encodings (sizes stay < 29, so one control byte).
        fn text(out: &mut Vec<u8>, v: &str) {
            out.push(0x40 | v.len() as u8); // utf8_string
            out.extend_from_slice(v.as_bytes());
        }
        fn map(out: &mut Vec<u8>, entries: u8) {
            out.push(0xE0 | entries);
        }
        fn uint16(out: &mut Vec<u8>, v: u16) {
            out.push(0xA2);
            out.extend_from_slice(&v.to_be_bytes());
        }
        fn uint32(out: &mut Vec<u8>, v: u32) {
            out.push(0xC4);
            out.extend_from_slice(&v.to_be_bytes());
        }
        fn uint64(out: &mut Vec<u8>, v: u64) {
            out.extend_from_slice(&[0x08, 9 - 7]); // extended type 9, 8 bytes
            out.extend_from_slice(&v.to_be_bytes());
        }
        fn country(code: &str) -> Vec<u8> {
            let mut d = Vec::new();
            map(&mut d, 1);
            text(&mut d, "country");
            map(&mut d, 1);
            text(&mut d, "iso_code");
            text(&mut d, code);
            d
        }

        let (us, de) = (country("US"), country("DE"));
        let node_count: u32 = 1;
        // A record above `node_count` points into the data section, at
        // `record - node_count - 16` (the 16 is the zeroed separator).
        let to_us = node_count + 16;
        let to_de = to_us + us.len() as u32;
        let mut db = Vec::new();
        db.extend_from_slice(&to_us.to_be_bytes()[1..]); // 24-bit records
        db.extend_from_slice(&to_de.to_be_bytes()[1..]);
        db.extend_from_slice(&[0; 16]);
        db.extend_from_slice(&us);
        db.extend_from_slice(&de);
        db.extend_from_slice(b"\xab\xcd\xefMaxMind.com");
        map(&mut db, 9);
        text(&mut db, "binary_format_major_version");
        uint16(&mut db, 2);
        text(&mut db, "binary_format_minor_version");
        uint16(&mut db, 0);
        text(&mut db, "build_epoch");
        uint64(&mut db, 1_790_812_800); // 2026-10-01T00:00:00Z
        text(&mut db, "database_type");
        text(&mut db, database_type);
        text(&mut db, "description");
        map(&mut db, 1);
        text(&mut db, "en");
        text(&mut db, "test fixture");
        text(&mut db, "ip_version");
        uint16(&mut db, 4);
        text(&mut db, "languages");
        db.extend_from_slice(&[0x01, 11 - 7]); // extended type 11 (array), 1 entry
        text(&mut db, "en");
        text(&mut db, "node_count");
        uint32(&mut db, node_count);
        text(&mut db, "record_size");
        uint16(&mut db, 24);
        db
    }

    #[test]
    fn geoip_resolves_countries_and_names_its_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dbip-country-lite.mmdb");
        std::fs::write(&path, tiny_country_mmdb("DBIP-Country-Lite")).unwrap();

        let g = GeoIp::open(path.to_str());
        assert!(g.enabled(), "a valid database must load");
        // What the dashboard credits: the database's own type, not a guess
        // from the file name.
        assert_eq!(g.database(), Some("DBIP-Country-Lite"));
        // `country.iso_code` is the field the analytics stores. A reader that
        // looked anywhere else (`registered_country`, which DB-IP's Lite
        // database does not carry) would answer `None` for every address,
        // with `geoip: true` on the dashboard.
        assert_eq!(g.country("8.8.8.8".parse().unwrap()).as_deref(), Some("US"));
        assert_eq!(
            g.country("193.0.6.139".parse().unwrap()).as_deref(),
            Some("DE")
        );
    }

    #[test]
    fn geoip_build_date_reads_as_a_date() {
        assert_eq!(built_on(1_790_812_800), "2026-10-01");
        assert_eq!(built_on(0), "1970-01-01");
        // Out of `DateTime`'s range: still logged, never a panic.
        assert_eq!(built_on(u64::MAX), format!("epoch {}", u64::MAX));
    }

    // ── #5053: the row's task ────────────────────────────────────────────────

    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// What a cell sees of a row's task, in order.
    #[derive(Debug, PartialEq)]
    enum Step {
        /// The write returned.
        Written,
        /// The close ran, with the end it stamps.
        Closed(DateTime),
    }

    type Steps = Arc<Mutex<Vec<Step>>>;

    /// A row whose write returns when the cell sends on `release`.
    fn held_row() -> (SessionRow, tokio::sync::oneshot::Sender<()>, Steps) {
        let steps: Steps = Arc::default();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let (written, closed) = (steps.clone(), steps.clone());
        let row = spawn_row(
            async move {
                let _ = released.await;
                written.lock().unwrap().push(Step::Written);
            },
            move |ended_at| async move {
                closed.lock().unwrap().push(Step::Closed(ended_at));
            },
        );
        (row, release, steps)
    }

    /// Lets the row's task run what it can: the cells' runtime has one thread.
    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    /// The guard dropped at `[before, after]`: the socket's end.
    fn drop_timed(row: SessionRow) -> (DateTime, DateTime) {
        let before = DateTime::now();
        drop(row);
        (before, DateTime::now())
    }

    /// The write held a day past the socket's end, on a paused clock: no
    /// close until it returns, then the close at once. A give-up on the write
    /// at any bound up to the day, or a close that does not wait for the
    /// write, closes while the write is out and fails here; either lets an
    /// insert the server took land after its close, open for good.
    #[tokio::test(start_paused = true)]
    async fn spawn_row_never_gives_up_on_its_write() {
        let (row, release, steps) = held_row();
        settle().await;
        drop(row);
        settle().await;
        tokio::time::advance(Duration::from_secs(24 * 60 * 60)).await;
        settle().await;
        assert!(
            steps.lock().unwrap().is_empty(),
            "a day past the socket's end the write is still out: nothing closed"
        );

        release.send(()).unwrap();
        settle().await;
        let steps = steps.lock().unwrap();
        assert!(
            matches!(steps[..], [Step::Written, Step::Closed(_)]),
            "the close follows the write's return: {steps:?}"
        );
    }

    /// A socket that ends while its write is out: the row is closed at the
    /// socket's end, not when the write returned. The write here returns 50 ms
    /// of wall clock after the end; a close stamped when it runs would read
    /// that late, and every such row's `duration_s` would carry the stall.
    #[tokio::test(start_paused = true)]
    async fn a_row_is_closed_at_its_sockets_end_not_at_its_writes_return() {
        let (row, release, steps) = held_row();
        settle().await;
        let (before, after) = drop_timed(row);
        std::thread::sleep(Duration::from_millis(50));
        release.send(()).unwrap();
        settle().await;

        let steps = steps.lock().unwrap();
        let [Step::Written, Step::Closed(ended_at)] = steps[..] else {
            panic!("written, then closed: {steps:?}");
        };
        assert!(
            before <= ended_at && ended_at <= after,
            "closed at the socket's end [{before}, {after}], not later: {ended_at}"
        );
    }

    /// A healthy socket: its write returns at once, and its row is closed at
    /// the guard's drop, never before it, with the drop's time.
    #[tokio::test(start_paused = true)]
    async fn a_written_row_is_closed_at_its_guards_drop_and_not_before() {
        let (row, release, steps) = held_row();
        release.send(()).unwrap();
        settle().await;
        tokio::time::advance(Duration::from_secs(24 * 60 * 60)).await;
        settle().await;
        assert_eq!(
            *steps.lock().unwrap(),
            [Step::Written],
            "a live socket's row stays open"
        );

        let (before, after) = drop_timed(row);
        settle().await;
        let steps = steps.lock().unwrap();
        let [Step::Written, Step::Closed(ended_at)] = steps[..] else {
            panic!("written, then closed: {steps:?}");
        };
        assert!(
            before <= ended_at && ended_at <= after,
            "closed at the drop [{before}, {after}]: {ended_at}"
        );
    }
}
