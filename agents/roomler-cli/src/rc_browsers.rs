// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #2092 (FR-100) — `roomler rc browsers`: the browsers this device has met,
//! taking one off the list, letting in one it refused, and starting the list
//! over.
//!
//! The daemon keeps the lists and decides who may ask
//! (`tunnel_core::localapi::browsers`). This prints its answer. A change that
//! did not reach every list it was meant for ends with an error, so a script
//! that resets a device does not read half a reset as a whole one.

use anyhow::{Result, anyhow, bail};
use tunnel_core::localapi::{
    self, BrowsersAsk, RefusedBrowser, TrustedBrowser, TrustedBrowsersInfo,
};

use crate::localclient::daemon_err;

/// `roomler rc browsers [list] [--json]`.
pub async fn list(json: bool) -> Result<()> {
    let (info, note) = ask(BrowsersAsk::List).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&info)?);
        return Ok(());
    }
    for line in list_lines(&info) {
        println!("{line}");
    }
    say_the_rest(&info, note);
    Ok(())
}

/// `roomler rc browsers remove <key>`.
pub async fn remove(key: &str) -> Result<()> {
    let key = key.trim();
    let (info, note) = ask(BrowsersAsk::Remove { key }).await?;
    let gone = info.removed.unwrap_or(0) > 0;
    if gone && info.problems.is_empty() {
        println!(
            "the browser is off the list. A session it has open goes on; {}",
            when_it_is_back(&info.policy)
        );
    }
    say_the_rest(&info, note);
    if !info.problems.is_empty() {
        bail!("not every list was changed");
    }
    if !gone {
        bail!(
            "no browser with this key is on the list. The key is taken whole: \
             `roomler rc browsers` prints it"
        );
    }
    Ok(())
}

/// `roomler rc browsers trust <key>`.
pub async fn trust(key: &str) -> Result<()> {
    let key = key.trim();
    let (info, note) = ask(BrowsersAsk::Trust { key }).await?;
    let new = info.added.unwrap_or(0) > 0;
    if new && info.problems.is_empty() {
        println!("the browser is on the list; it can open a session here now");
    }
    say_the_rest(&info, note);
    if !info.problems.is_empty() {
        bail!("not every list was changed");
    }
    if !new {
        bail!(
            "this device refused no browser with this key since its service started. The key is \
             taken whole: `roomler rc browsers` prints it. If the browser is not there, connect \
             from it once more"
        );
    }
    Ok(())
}

/// `roomler rc browsers reset`.
pub async fn reset() -> Result<()> {
    let (info, note) = ask(BrowsersAsk::Reset).await?;
    if let Some(line) = reset_line(&info) {
        println!("{line}");
    }
    say_the_rest(&info, note);
    if !emptied(&info) {
        bail!("not every list was emptied");
    }
    Ok(())
}

/// Did the reset reach every list?
fn emptied(info: &TrustedBrowsersInfo) -> bool {
    info.problems.is_empty() && info.browsers.is_empty()
}

/// The daemon's answer, and the note a Mac's root adds ([`other_half`]).
async fn ask(ask: BrowsersAsk<'_>) -> Result<(TrustedBrowsersInfo, Option<&'static str>)> {
    let mut client = localapi::connect().await.map_err(daemon_err)?;
    let info = client.trusted_browsers(ask).await.map_err(explained)?;
    let note = other_half(&mut client).await;
    Ok((info, note))
}

/// A refusal in the daemon's words, and a daemon older than the verbs said as
/// that.
fn explained(e: std::io::Error) -> anyhow::Error {
    let raw = e.to_string();
    if localapi::is_unknown_verb(&raw) {
        return anyhow!(
            "this device's service is older than this command: update it (`roomler status` shows \
             its version)"
        );
    }
    anyhow!("{}", raw.strip_prefix("localapi error: ").unwrap_or(&raw))
}

/// A Mac with two rows runs a second service for the person signed in, with a
/// list of its own. Asked as that person, both answer. Asked as root, only
/// the system's does, and this says so.
pub(crate) async fn other_half(client: &mut localapi::Client) -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    if localapi::process_is_root() {
        let worker = client.status().await.ok()?.gui_worker;
        if !worker.is_some_and(|w| w.one_row) {
            return Some(
                "note: this is the system service's list. A Roomler service of the person signed \
                 in on this Mac keeps one of its own: run the same command as that person, \
                 without sudo, to reach both.",
            );
        }
    }
    let _ = client;
    None
}

fn say_the_rest(info: &TrustedBrowsersInfo, note: Option<&str>) {
    for problem in &info.problems {
        eprintln!("⚠️ {problem}");
    }
    for note in &info.notes {
        eprintln!("note: {note}");
    }
    if let Some(note) = note {
        eprintln!("{note}");
    }
}

/// What the reset did. One that missed a list says what it took off elsewhere,
/// if anything, and never that the list is empty.
fn reset_line(info: &TrustedBrowsersInfo) -> Option<String> {
    let taken = match info.removed {
        None | Some(0) => None,
        Some(1) => Some("1 browser was taken off".to_string()),
        Some(n) => Some(format!("{n} browsers were taken off")),
    };
    if !emptied(info) {
        return taken;
    }
    let state = match (taken, info.removed) {
        (Some(taken), _) => format!("the list is empty: {taken}"),
        (None, Some(_)) => "the list was empty already".to_string(),
        (None, None) => "the list is empty".to_string(),
    };
    Some(format!("{state}. {}", policy_line(&info.policy)))
}

/// What the device does with a browser it has not met, by its `peer_auth`.
fn policy_line(policy: &str) -> String {
    match policy {
        "audit" => "Every browser can open a session here, and each new one is noted".into(),
        "off" => "This device does not check browsers (peer_auth is off)".into(),
        "enforce" => "Only the browsers on this list can open a session here".into(),
        other => format!("peer_auth is {other}"),
    }
}

fn when_it_is_back(policy: &str) -> &'static str {
    match policy {
        "enforce" => "this device refuses its next one",
        _ => "this device meets it anew at its next one",
    }
}

fn list_lines(info: &TrustedBrowsersInfo) -> Vec<String> {
    let mut lines = vec![policy_line(&info.policy)];
    if info.browsers.is_empty() {
        // A list that was not read is not an empty one.
        let none = if info.problems.is_empty() {
            "no browser is on the list"
        } else {
            "no browser to show"
        };
        lines.push(none.into());
    }
    for b in &info.browsers {
        lines.push(String::new());
        lines.push(title(&b.person, &b.user_id, &b.browser, &b.org));
        lines.push(format!("  {}", dates(b)));
        lines.extend(key_lines(&b.fingerprint, &b.key));
    }
    if !info.refused.is_empty() {
        lines.push(String::new());
        lines.push(
            "Refused since the service started. `roomler rc browsers trust <key>` lets one in: \
             compare its fingerprint with the one its own page shows first"
                .into(),
        );
    }
    for b in &info.refused {
        lines.push(String::new());
        lines.push(title(&b.person, &b.user_id, &b.browser, &b.org));
        lines.push(format!("  {}", refused_at(b)));
        lines.extend(key_lines(&b.fingerprint, &b.key));
    }
    lines
}

fn key_lines(fingerprint: &str, key: &str) -> Vec<String> {
    let mut lines = Vec::new();
    if !fingerprint.is_empty() {
        lines.push(format!("  fingerprint  {fingerprint}"));
    }
    lines.push(format!("  key          {key}"));
    lines
}

/// Whose browser, and what it says it is. A name the device never had is its
/// person's id.
fn title(
    person: &Option<String>,
    user_id: &str,
    browser: &Option<String>,
    org: &Option<String>,
) -> String {
    let who = person.as_deref().unwrap_or(user_id);
    let what = browser.as_deref().unwrap_or("a browser");
    match org {
        Some(org) => format!("{who}: {what} [{org}]"),
        None => format!("{who}: {what}"),
    }
}

/// `refused 2026-12-30 22:10 UTC`: to the minute, to tell the try just made.
fn refused_at(b: &RefusedBrowser) -> String {
    match (b.at.get(..10), b.at.get(11..16)) {
        (Some(day), Some(minute)) => format!("refused {day} {minute} UTC"),
        _ => "refused".into(),
    }
}

fn dates(b: &TrustedBrowser) -> String {
    let day = |t: &str| t.get(..10).unwrap_or(t).to_string();
    match &b.last_used {
        Some(last) => format!("last used {}, first seen {}", day(last), day(&b.first_seen)),
        None => format!("first seen {}", day(&b.first_seen)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> TrustedBrowser {
        TrustedBrowser {
            key: "BASE64".into(),
            fingerprint: "3f2a 9c01".into(),
            org: Some("acme".into()),
            user_id: "66f0c0ffee00000000000a01".into(),
            person: Some("Ana".into()),
            browser: Some("Chrome on Windows".into()),
            first_seen: "2026-11-02T08:00:00.5Z".into(),
            last_used: Some("2026-12-30T08:00:00Z".into()),
        }
    }

    /// The list says whose browser each one is, when it was used, and prints
    /// the whole key, which is what `remove` takes. An entry from before the
    /// names and the last use were kept has the person's id and its first day.
    #[test]
    fn the_list_prints_what_remove_takes() {
        let bare = TrustedBrowser {
            org: None,
            person: None,
            browser: None,
            last_used: None,
            fingerprint: String::new(),
            ..row()
        };
        let info = TrustedBrowsersInfo {
            policy: "audit".into(),
            browsers: vec![row(), bare],
            ..Default::default()
        };
        assert_eq!(
            list_lines(&info),
            [
                "Every browser can open a session here, and each new one is noted",
                "",
                "Ana: Chrome on Windows [acme]",
                "  last used 2026-12-30, first seen 2026-11-02",
                "  fingerprint  3f2a 9c01",
                "  key          BASE64",
                "",
                "66f0c0ffee00000000000a01: a browser",
                "  first seen 2026-11-02",
                "  key          BASE64",
            ]
        );
        let empty = TrustedBrowsersInfo {
            policy: "off".into(),
            ..Default::default()
        };
        assert_eq!(list_lines(&empty)[1], "no browser is on the list");
        let unread = TrustedBrowsersInfo {
            problems: vec!["The list of browsers could not be read".into()],
            ..empty
        };
        assert_eq!(list_lines(&unread)[1], "no browser to show");
    }

    /// A refused browser is printed after the list, with the minute of its
    /// last try and the whole key, which is what `trust` takes.
    #[test]
    fn the_list_prints_what_trust_takes() {
        let info = TrustedBrowsersInfo {
            policy: "enforce".into(),
            refused: vec![RefusedBrowser {
                key: "OTHER".into(),
                fingerprint: "77de 0b4e".into(),
                user_id: "66f0c0ffee00000000000a01".into(),
                person: Some("Ana".into()),
                at: "2026-12-30T22:10:41.123Z".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let lines = list_lines(&info);
        assert!(lines[0].starts_with("Only the browsers on this list"));
        assert_eq!(lines[1], "no browser is on the list");
        assert!(lines[3].contains("rc browsers trust <key>"), "{lines:?}");
        assert_eq!(
            lines[5..],
            [
                "Ana: a browser",
                "  refused 2026-12-30 22:10 UTC",
                "  fingerprint  77de 0b4e",
                "  key          OTHER",
            ]
        );
    }

    /// What the reset did, by how many went; an unread list was started over
    /// and says no number.
    #[test]
    fn the_reset_says_what_it_took_off() {
        for (removed, said) in [
            (Some(0), "the list was empty already. "),
            (Some(1), "the list is empty: 1 browser was taken off. "),
            (Some(3), "the list is empty: 3 browsers were taken off. "),
            (None, "the list is empty. "),
        ] {
            let info = TrustedBrowsersInfo {
                policy: "audit".into(),
                removed,
                ..Default::default()
            };
            let line = reset_line(&info).unwrap_or_default();
            assert!(line.starts_with(said), "{removed:?}: {line}");
        }
    }

    /// A reset that missed a list never says that the list is, or was, empty:
    /// a file that could not be written, a Mac's other service that did not
    /// answer, or a browser that is still there.
    #[test]
    fn a_reset_that_missed_a_list_never_says_empty() {
        let missed = TrustedBrowsersInfo {
            problems: vec!["The list of browsers was not changed: disk full".into()],
            ..Default::default()
        };
        let left = TrustedBrowsersInfo {
            browsers: vec![row()],
            ..Default::default()
        };
        for info in [missed, left] {
            for (removed, said) in [
                (None, None),
                (Some(0), None),
                (Some(1), Some("1 browser was taken off")),
                (Some(3), Some("3 browsers were taken off")),
            ] {
                let info = TrustedBrowsersInfo {
                    removed,
                    ..info.clone()
                };
                assert!(!emptied(&info));
                assert_eq!(reset_line(&info).as_deref(), said, "{removed:?}");
            }
        }
    }

    /// The daemon's refusal is printed as it said it; a daemon that does not
    /// know the verb is said to be older.
    #[test]
    fn a_refusal_keeps_the_daemons_words() {
        let refused = std::io::Error::other("localapi error: Nothing was read or changed");
        assert_eq!(
            explained(refused).to_string(),
            "Nothing was read or changed"
        );
        let older = std::io::Error::other(
            "localapi error: bad request: unknown variant `trusted_browsers`, expected one of",
        );
        assert!(explained(older).to_string().contains("older"));
    }
}
