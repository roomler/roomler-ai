// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5385 — the gate on how the daemon looks a name up.
//!
//! `getaddrinfo` cannot be ended, and `tokio::net::lookup_host`, a connect by name and
//! reqwest's own resolver all make that call on the runtime's blocking pool. A stop of
//! the daemon waits for that pool: 3 s, for a question that nobody reads the answer of.
//! `roomler_os_lookup` asks on threads that no stop waits for, with a bound on what is
//! left behind, and this test holds the daemon to it.
//!
//! It parses the source that the daemon ships ([`FOLDERS`]), as `request_gate` does,
//! and fails on
//!
//! - a call that looks a name up itself ([`LOOKS_UP`]), and
//! - a call that takes a name or an address and looks a name up ([`MAY_LOOK_UP`]),
//!   unless its place is in [`KNOWN`] with what it is given.
//!
//! ⚠️ It reads paths, not types. A UDP socket's `connect` or `send_to` with a name, and
//! a client that is made by `Default::default()`, are not seen. The vendored WebRTC
//! crates are not read: they ask for their STUN and TURN names on the pool (#5385 says
//! what that costs). The CLI's commands are not read either: they have no stop.

use proc_macro2::{TokenStream, TokenTree};
use syn::visit::{self, Visit};

use crate::request_gate::{shipped_files, test_only};

/// What the daemon ships and is written here, from the repository's root.
const FOLDERS: &[&str] = &[
    "agents/roomlerd/src",
    "crates/agent-core/src",
    "crates/localapi/src",
    "crates/tcp-turn-conn/src",
    "crates/tunnel-core/src",
];

/// Looks a name up on the thread or the pool that it is called on.
const LOOKS_UP: &[&[&str]] = &[&["lookup_host"], &["to_socket_addrs"]];

/// Looks a name up when it is given one.
const MAY_LOOK_UP: &[&[&str]] = &[
    &["TcpStream", "connect"],
    &["connect_async"],
    &["connect_async_with_config"],
    &["connect_async_tls_with_config"],
    &["Client", "new"],
    &["Client", "builder"],
    &["Client", "default"],
    &["ClientBuilder", "new"],
    &["reqwest", "get"],
];

/// The places that may: the file, the function, the call, and what it is given.
const KNOWN: &[(&str, &str, &str, &str)] = &[
    (
        "agents/roomlerd/src/http_client.rs",
        "builder",
        "Client::builder",
        "the resolver of roomler_node_core::http",
    ),
    (
        "agents/roomlerd/src/preflight.rs",
        "check_tcp",
        "TcpStream::connect",
        "addresses",
    ),
    (
        "agents/roomlerd/src/ssh.rs",
        "dial_first",
        "TcpStream::connect",
        "an address",
    ),
    (
        "agents/roomlerd/src/ssh.rs",
        "look_up",
        "to_socket_addrs",
        "a name, on a thread of its own: `a_stop_does_not_wait_for_a_forwards_lookup`",
    ),
    (
        "agents/roomlerd/src/tunnel/dialer.rs",
        "dial_dst",
        "TcpStream::connect",
        "addresses",
    ),
    (
        "agents/roomlerd/src/ws_connect.rs",
        "connect_by_address",
        "connect_async",
        "a URL with no host, which it refuses",
    ),
    (
        "agents/roomlerd/src/ws_connect.rs",
        "connect_by_address",
        "connect_async",
        "a URL whose host is an address",
    ),
    (
        "agents/roomlerd/src/ws_connect.rs",
        "first_to_connect",
        "TcpStream::connect",
        "an address",
    ),
    (
        "crates/agent-core/src/http.rs",
        "builder",
        "Client::builder",
        "this crate's resolver",
    ),
    (
        "crates/tunnel-core/src/transport/relay.rs",
        "allocate_turn_relay_tls",
        "TcpStream::connect",
        "an address",
    ),
];

/// A call the gate knows, outside test code: its file, its function (`-` outside one)
/// and its name.
type Site = (String, String, String);

#[derive(Default)]
struct Scan {
    file: String,
    /// It has a `use reqwest::…`.
    imports_reqwest: bool,
    function: Vec<String>,
    found: Vec<Site>,
}

impl Scan {
    /// Notes the path `segments` when its end is a call the gate knows.
    fn path(&mut self, segments: &[String]) {
        let ends = |call: &&&[&str]| {
            segments.len() >= call.len() && segments[segments.len() - call.len()..] == ***call
        };
        if let Some(call) = LOOKS_UP.iter().chain(MAY_LOOK_UP).find(ends) {
            // Another crate's `Client` (the TURN one) has nothing to do with it.
            let reqwests = match segments {
                [_, _] => self.imports_reqwest,
                _ => segments.iter().any(|s| s == "reqwest"),
            };
            if call[0].starts_with("Client") && !reqwests {
                return;
            }
            let function = self.function.last().cloned();
            let function = function.unwrap_or_else(|| "-".into());
            self.found
                .push((self.file.clone(), function, call.join("::")));
        }
    }

    /// The paths among a macro's tokens, which `syn` leaves unparsed.
    fn tokens(&mut self, tokens: TokenStream) {
        let mut path: Vec<String> = Vec::new();
        let mut colons = 0;
        for token in tokens {
            match token {
                TokenTree::Ident(ident) => {
                    if colons != 2 {
                        self.path(&std::mem::take(&mut path));
                    }
                    path.push(ident.to_string());
                    colons = 0;
                }
                TokenTree::Punct(p) if p.as_char() == ':' => colons += 1,
                other => {
                    self.path(&std::mem::take(&mut path));
                    colons = 0;
                    if let TokenTree::Group(group) = other {
                        self.tokens(group.stream());
                    }
                }
            }
        }
        self.path(&path);
    }
}

impl<'ast> Visit<'ast> for Scan {
    fn visit_item_mod(&mut self, i: &'ast syn::ItemMod) {
        if !test_only(&i.attrs) {
            visit::visit_item_mod(self, i);
        }
    }
    fn visit_item_fn(&mut self, i: &'ast syn::ItemFn) {
        if !test_only(&i.attrs) {
            self.function.push(i.sig.ident.to_string());
            visit::visit_item_fn(self, i);
            self.function.pop();
        }
    }
    fn visit_item_impl(&mut self, i: &'ast syn::ItemImpl) {
        if !test_only(&i.attrs) {
            visit::visit_item_impl(self, i);
        }
    }
    fn visit_impl_item_fn(&mut self, i: &'ast syn::ImplItemFn) {
        if !test_only(&i.attrs) {
            self.function.push(i.sig.ident.to_string());
            visit::visit_impl_item_fn(self, i);
            self.function.pop();
        }
    }
    fn visit_expr_path(&mut self, i: &'ast syn::ExprPath) {
        let segments = i.path.segments.iter().map(|s| s.ident.to_string());
        self.path(&segments.collect::<Vec<_>>());
        visit::visit_expr_path(self, i);
    }
    fn visit_expr_method_call(&mut self, i: &'ast syn::ExprMethodCall) {
        self.path(&[i.method.to_string()]);
        visit::visit_expr_method_call(self, i);
    }
    fn visit_macro(&mut self, i: &'ast syn::Macro) {
        self.tokens(i.tokens.clone());
        visit::visit_macro(self, i);
    }
}

/// Every call of `source` that the gate knows.
fn sites_in(file: &str, source: &str) -> Vec<Site> {
    let mut scan = Scan {
        file: file.into(),
        imports_reqwest: source.contains("use reqwest::"),
        ..Default::default()
    };
    scan.visit_file(&syn::parse_file(source).unwrap_or_else(|e| panic!("{file}: {e}")));
    scan.found
}

#[test]
fn the_daemon_looks_no_name_up_on_the_runtimes_pool() {
    let mut found: Vec<Site> = FOLDERS
        .iter()
        .flat_map(|folder| shipped_files(folder))
        .flat_map(|(file, text)| sites_in(&file, &text))
        .collect();
    let mut gone = Vec::new();
    for (file, function, call, given) in KNOWN {
        let known = (file.to_string(), function.to_string(), call.to_string());
        match found.iter().position(|site| *site == known) {
            Some(at) => drop(found.swap_remove(at)),
            None => gone.push((known, given)),
        }
    }
    assert!(
        found.is_empty(),
        "a name may be looked up on the runtime's blocking pool, for which a stop of the \
         daemon waits 3 s (#5385). Ask through roomler_os_lookup (lookup_own, lookup_given) and \
         connect to what it says; build an HTTP client with crate::http_client::builder. Where \
         the call is given an address, name its place in KNOWN: {found:#?}"
    );
    assert!(
        gone.is_empty(),
        "KNOWN names places that are gone: {gone:#?}"
    );
}

/// The gate sees a call in each of the shapes it can take, and leaves test code and
/// other calls alone.
#[test]
fn the_gate_sees_each_shape_of_a_lookup() {
    let calls = |source: &str| -> Vec<String> {
        let found = sites_in("planted.rs", source);
        found
            .into_iter()
            .map(|(_, at, call)| format!("{call} in {at}"))
            .collect()
    };
    for (source, seen) in [
        (
            "async fn f() { tokio::net::lookup_host(N).await; }",
            "lookup_host in f",
        ),
        (
            "#[cfg(any(test, unix))] fn f() { lookup_host(N); }",
            "lookup_host in f",
        ),
        (
            "#[cfg(all(unix, not(test)))] fn f() { lookup_host(N); }",
            "lookup_host in f",
        ),
        (
            "use tokio::net::lookup_host; async fn f() { timeout(T, lookup_host(N)).await; }",
            "lookup_host in f",
        ),
        (
            "fn f() { (H, 80).to_socket_addrs(); }",
            "to_socket_addrs in f",
        ),
        (
            "fn f() { std::net::ToSocketAddrs::to_socket_addrs(&(H, 80)); }",
            "to_socket_addrs in f",
        ),
        (
            "async fn f() { tokio::net::TcpStream::connect((H, 80)).await; }",
            "TcpStream::connect in f",
        ),
        (
            "fn f() { names.map(TcpStream::connect); }",
            "TcpStream::connect in f",
        ),
        (
            "async fn f() { tokio::select! { s = TcpStream::connect(n) => {} } }",
            "TcpStream::connect in f",
        ),
        (
            "async fn f() { tokio::join!(a(), async { net::lookup_host(n).await }); }",
            "lookup_host in f",
        ),
        (
            "impl S { async fn g(&self) { connect_async(R).await; } }",
            "connect_async in g",
        ),
        (
            "async fn f() { connect_async_tls_with_config(R, None, false, None).await; }",
            "connect_async_tls_with_config in f",
        ),
        (
            "fn f() { reqwest::Client::builder(); }",
            "Client::builder in f",
        ),
        (
            "use reqwest::Client; fn f() { Client::new(); }",
            "Client::new in f",
        ),
    ] {
        assert_eq!(calls(source), [seen], "{source}");
    }
    for source in [
        "#[cfg(test)] mod tests { fn f() { lookup_host(N); } }",
        "#[cfg(test)] fn f() { lookup_host(N); }",
        "#[cfg(all(test, any(windows, unix)))] mod tests { fn f() { lookup_host(N); } }",
        "fn f() { roomler_os_lookup::lookup_own(N); }",
        "use turn::client::Client; fn f() { Client::new(C); }",
        "fn f() { TcpListener::bind(A); socket.connect(A); turn::client::Client::new(C); }",
        "fn f() { TcpStream::connect_timeout(&A, T); }",
    ] {
        assert_eq!(calls(source), Vec::<String>::new(), "{source}");
    }
}
