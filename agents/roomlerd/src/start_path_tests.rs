// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3473 — a start asks no other Windows service on its way to the first dial.
//!
//! Such a call is answered within a millisecond on every computer a developer
//! has. On a loaded one it stands until the other service gets the processor: 5 s
//! for the service manager, 10 s for `netsh`, 65 s for the power service, and the
//! device is offline that long. So this reads the functions a start runs through
//! and looks for such calls outside what they give to a thread or a task.
//!
//! What it does not see: a call inside a function that is not in [`PATH`], one by
//! a name that is not in [`ASKS`], and what a crate of somebody else asks. A new
//! function that a start waits for belongs into [`PATH`].

const SERVICE: &str = include_str!("win_service/mod.rs");
const FIREWALL: &str = include_str!("win_service/firewall.rs");
const APP: &str = include_str!("app.rs");
const SLEEP: &str = include_str!("sleep_notice.rs");
const SIGNALING: &str = include_str!("signaling.rs");

/// The functions of a start, the service's before its worker's, each with a call
/// that has to be left of it: a scan that cut too much away would see nothing.
const PATH: [(&str, &str, &str); 8] = [
    (SERVICE, "fn service_main_inner(", "run_host("),
    (SERVICE, "fn run_host(", "run_startup_sequence("),
    (SERVICE, "fn run_startup_sequence<", "spawn_supervisor("),
    (
        FIREWALL,
        "fn prepare_before_first_spawn(",
        "hygiene_disabled(",
    ),
    (APP, "async fn daemon_main(", "run_cmd("),
    (APP, "async fn run_cmd(", "sleep_notice::start("),
    (SLEEP, "fn start(", "start_with("),
    (SIGNALING, "pub async fn run(", "connect_once("),
];

/// What asks another process, or runs one.
const ASKS: [&str; 17] = [
    "win_service::status(",
    "win_service::is_up(",
    "win_service::is_installed(",
    "service_present(",
    "ServiceManager::",
    "set_service_status(",
    "PowerRegister",
    "register(runtime)",
    "ensure_udp_in_allow_where_missing(",
    "remove_prompt_block_rules_for(",
    "WTSQuery",
    "WTSEnumerate",
    "LookupAccount",
    "LsaOpenPolicy",
    "CoCreateInstance",
    "system_command(",
    "Command::new(",
];

/// What stays on the path, and why.
const STAYS: [(&str, &str); 3] = [
    // The service manager has to hear that the service runs, and that it stopped.
    ("fn service_main_inner(", "set_service_status("),
    // A read of the registry; `netsh` runs only where the rule is missing, and the
    // worker's first bind wants it there (#1698). The wait for it has a bound.
    (
        "fn prepare_before_first_spawn(",
        "ensure_udp_in_allow_where_missing(",
    ),
    // A read of the registry; a program runs only where Windows' prompt left a
    // Block rule behind, and that has to go before the worker binds (#1698).
    (
        "fn prepare_before_first_spawn(",
        "remove_prompt_block_rules_for(",
    ),
];

/// Every function of `source` whose first line holds `head`, without its comments.
fn functions(source: &str, head: &str) -> Vec<String> {
    let lines: Vec<&str> = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect();
    let begins = |line: &str| line.contains(head) && !line.ends_with("{}");
    let each = lines.iter().enumerate().filter(|(_, line)| begins(line));
    each.map(|(at, line)| {
        let indent = &line[..line.len() - line.trim_start().len()];
        let last = format!("{indent}}}");
        let body = lines[at..].iter().take_while(|line| **line != last);
        body.copied().collect::<Vec<_>>().join("\n")
    })
    .collect()
}

/// `body` without what it gives away: the argument of every call that starts a
/// thread or a task.
fn waited_for(mut body: String) -> String {
    for call in ["spawn(", "spawn_blocking(", "start_with("] {
        let mut from = 0;
        while let Some(at) = body[from..].find(call) {
            let open = from + at + call.len();
            let mut depth = 1;
            let ends = body[open..].find(|c: char| {
                depth += i32::from(c == '(') - i32::from(c == ')');
                depth == 0
            });
            let end = ends.map_or(body.len(), |ends| open + ends);
            body.replace_range(open..end, "");
            from = open;
        }
    }
    body
}

fn asked(source: &str, head: &str) -> (String, Vec<&'static str>) {
    let left: String = functions(source, head)
        .into_iter()
        .map(waited_for)
        .collect();
    let found = ASKS.into_iter().filter(|ask| left.contains(ask)).collect();
    (left, found)
}

#[test]
fn a_start_asks_no_other_service_on_its_way_to_the_first_dial() {
    let mut found = Vec::new();
    for (source, head, stays) in PATH {
        let (left, asks) = asked(source, head);
        assert!(left.contains(stays), "{head} has no {stays}");
        found.extend(asks.into_iter().map(|ask| (head, ask)));
    }
    assert_eq!(
        found, STAYS,
        "a start waits for each of these, and on a loaded computer for a long time (#3473): \
         give it to a thread or a task of its own"
    );
}

#[test]
fn a_call_is_seen_on_the_path_and_not_beside_it() {
    let source = r#"
pub fn start() {
    // win_service::status() in a comment
    tokio::spawn(async move { one(win_service::status()).await });
    std::thread::Builder::new()
        .spawn(move || Command::new("x"))
        .unwrap();
    THE CALL
    after();
}

fn another() {
    win_service::status();
}
"#;
    let (left, asks) = asked(source, "fn start(");
    assert!(left.contains("after()") && asks.is_empty(), "{asks:?}");
    let back = source.replace("THE CALL", "let _ = win_service::status();");
    assert_eq!(asked(&back, "fn start(").1, ["win_service::status("]);
}
