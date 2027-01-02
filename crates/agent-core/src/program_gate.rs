// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! A program is started with its file kept open.
//!
//! Our program never waits for another program that has a file open. So a
//! function of the daemon's Windows build, or of its launcher's (`roomlerdw`),
//! that starts a program, ours or not, keeps its file open across the start
//! (`no_wait::keep`, `no_wait::spawn_kept`), or has a row in
//! [`WITHOUT_KEEP`] that says why it need not.
//!
//! **What counts as a start**: `Command::new` (the standard library's and
//! tokio's), `ShellExecuteExW` and any `CreateProcess…`, called or passed as a
//! value, and one of our own functions that hands out a command ([`HANDS_OUT`]).
//! **What counts as keeping**: a call of one of [`KEEPS`] or of
//! [`HAND_ON`] in the same function. The
//! gate reads that both are there, not that they name one file, nor their
//! order.

use std::collections::BTreeSet;

use syn::visit::{self, Visit};

use crate::folder_gate::{Build, Graph, Sources, files_of, repo_root, segments};
use crate::machine_folder_gate::{product, self_type};

/// The daemon, and what it links of ours.
const ROOTS: &[&str] = &["roomlerd", "roomlerdw"];

/// The sources read.
const SOURCES: &[&str] = &[
    "agents/roomlerd/src/",
    "agents/roomlerdw/src/",
    "crates/agent-core/src/",
    "crates/no-wait/src/",
    "crates/tunnel-core/src/",
];

/// Our own functions that hand out a program's command: `(file, name)`. Whoever
/// calls one starts that program, whatever file it is in. The function itself has
/// a row in [`WITHOUT_KEEP`].
const HANDS_OUT: &[(&str, &str)] = &[
    ("agents/roomlerd/src/encode/caps.rs", "child_command"),
    ("crates/tunnel-core/src/overlay/nat.rs", "hidden_command"),
    ("crates/tunnel-core/src/start.rs", "system_command"),
];

/// The calls that keep a program's file open, or start it so.
const KEEPS: &[&str] = &[
    "keep",
    "keep_program",
    "keep_program_of",
    "output_kept",
    "spawn_kept",
];

/// Our own functions that hand on what [`KEEPS`] gave, or start with it:
/// `(file, name)`. A call of one keeps too, whatever file it is in, for the gate
/// checks that each calls one of [`KEEPS`] itself.
const HAND_ON: &[(&str, &str)] = &[
    ("agents/roomlerd/src/encode/caps.rs", "kept_for_the_start"),
    ("agents/roomlerd/src/exec.rs", "start_kept"),
    ("agents/roomlerd/src/pty/windows.rs", "keep_the_shell"),
    ("agents/roomlerdw/src/main.rs", "keep_the_daemon"),
    (
        "agents/roomlerd/src/recording/launch.rs",
        "kept_for_the_start",
    ),
    (
        "agents/roomlerd/src/win_service/start_again.rs",
        "ended_within",
    ),
    (
        "agents/roomlerd/src/win_service/supervisor.rs",
        "keep_to_start",
    ),
    (
        "agents/roomlerd/src/win_service/supervisor.rs",
        "keep_named_in",
    ),
    ("crates/tunnel-core/src/overlay/dns.rs", "run_change"),
    ("crates/tunnel-core/src/start.rs", "output_ended_within"),
    ("crates/tunnel-core/src/start.rs", "output_kept_within"),
];

/// A function that starts nothing on Windows, or whose caller keeps the file:
/// `(file, function, why)`.
type Row = (&'static str, &'static str, &'static str);

const WITHOUT_KEEP: &[Row] = &[
    (
        "agents/roomlerd/src/encode/caps.rs",
        "child::child_command",
        "it only builds the command; `child::run_command` starts it and keeps the file",
    ),
    (
        "agents/roomlerd/src/encode/caps.rs",
        "child::run_child",
        "`child::run_command` starts the command and keeps the file",
    ),
    (
        "agents/roomlerd/src/encode/caps/cross.rs",
        "run",
        "`child::run_command` starts the command and keeps the file",
    ),
    (
        "agents/roomlerd/src/encode/caps/shared.rs",
        "run",
        "`child::run_command` starts the command and keeps the file",
    ),
    (
        "agents/roomlerd/src/supervision.rs",
        "confirm_systemd",
        "systemctl, on Linux; built for Windows and never called there",
    ),
    (
        "agents/roomlerd/src/virtual_desktop.rs",
        "xorg_command",
        "an X server, on Linux; built for Windows and never called there",
    ),
    (
        "agents/roomlerd/src/virtual_desktop.rs",
        "xvfb_command",
        "an X server, on Linux; built for Windows and never called there",
    ),
    (
        "crates/tunnel-core/src/overlay/nat.rs",
        "hidden_command",
        "it only builds the command; its callers start it and keep the file",
    ),
    (
        "crates/tunnel-core/src/overlay/nat.rs",
        "turn_forwarding_on",
        "`stop::run_by_line` starts the command and keeps the file",
    ),
    (
        "crates/tunnel-core/src/overlay/tun.rs",
        "system::SystemTun::add_address_sync",
        "ip and ifconfig, on Linux and macOS; Windows is asked through its own calls",
    ),
    (
        "crates/tunnel-core/src/overlay/tun.rs",
        "system::SystemTun::del_address_sync",
        "ip and ifconfig, on Linux and macOS; Windows is asked through its own calls",
    ),
    (
        "crates/tunnel-core/src/start.rs",
        "system_command",
        "it only builds the command; its callers start it and keep the file",
    ),
];

/// A function that starts a program: its file, its name with the modules and
/// the `impl` it is in, and whether it keeps the program's file open.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Start {
    file: String,
    function: String,
    kept: bool,
}

/// What one function's body does. `hand_on`: the names of [`HAND_ON`].
struct Body<'a> {
    hand_on: &'a [&'a str],
    starts: bool,
    keeps: bool,
}

impl<'ast> Visit<'ast> for Body<'_> {
    fn visit_expr_path(&mut self, i: &'ast syn::ExprPath) {
        let path = segments(&i.path);
        match path.as_slice() {
            [.., of, new] if of == "Command" && new == "new" => self.starts = true,
            [.., last] if last.starts_with("CreateProcess") => self.starts = true,
            [.., last] if last == "ShellExecuteExW" => self.starts = true,
            [.., last] if HANDS_OUT.iter().any(|h| h.1 == last) => self.starts = true,
            [.., last]
                if KEEPS.contains(&last.as_str()) || self.hand_on.contains(&last.as_str()) =>
            {
                self.keeps = true;
            }
            _ => {}
        }
    }
    fn visit_expr_block(&mut self, i: &'ast syn::ExprBlock) {
        if product(&i.attrs) {
            visit::visit_expr_block(self, i);
        }
    }
    fn visit_local(&mut self, i: &'ast syn::Local) {
        if product(&i.attrs) {
            visit::visit_local(self, i);
        }
    }
    fn visit_arm(&mut self, i: &'ast syn::Arm) {
        if product(&i.attrs) {
            visit::visit_arm(self, i);
        }
    }
    fn visit_expr_if(&mut self, i: &'ast syn::ExprIf) {
        if product(&i.attrs) {
            visit::visit_expr_if(self, i);
        }
    }
    fn visit_expr_return(&mut self, i: &'ast syn::ExprReturn) {
        if product(&i.attrs) {
            visit::visit_expr_return(self, i);
        }
    }
}

struct Functions<'a> {
    file: &'a str,
    hand_on: Vec<&'a str>,
    scope: Vec<String>,
    found: BTreeSet<Start>,
    /// The functions of this file with a name of [`HAND_ON`] that call one of
    /// [`KEEPS`].
    keep_themselves: BTreeSet<String>,
}

impl Functions<'_> {
    fn function(&mut self, attrs: &[syn::Attribute], name: &syn::Ident, block: &syn::Block) {
        if !product(attrs) {
            return;
        }
        let of = |hand_on| {
            let mut body = Body {
                hand_on,
                starts: false,
                keeps: false,
            };
            body.visit_block(block);
            body
        };
        let named = name.to_string();
        if self.hand_on.contains(&named.as_str()) && of(&[]).keeps {
            self.keep_themselves.insert(named);
        }
        let body = of(&self.hand_on);
        if body.starts {
            let mut function = self.scope.clone();
            function.push(name.to_string());
            self.found.insert(Start {
                file: self.file.to_owned(),
                function: function.join("::"),
                kept: body.keeps,
            });
        }
    }

    fn within(&mut self, name: String, attrs: &[syn::Attribute], f: impl FnOnce(&mut Self)) {
        if product(attrs) {
            self.scope.push(name);
            f(self);
            self.scope.pop();
        }
    }
}

impl<'ast> Visit<'ast> for Functions<'_> {
    fn visit_item_fn(&mut self, i: &'ast syn::ItemFn) {
        self.function(&i.attrs, &i.sig.ident, &i.block);
    }
    fn visit_impl_item_fn(&mut self, i: &'ast syn::ImplItemFn) {
        self.function(&i.attrs, &i.sig.ident, &i.block);
    }
    fn visit_item_mod(&mut self, i: &'ast syn::ItemMod) {
        self.within(i.ident.to_string(), &i.attrs, |f| {
            visit::visit_item_mod(f, i)
        });
    }
    fn visit_item_impl(&mut self, i: &'ast syn::ItemImpl) {
        self.within(self_type(&i.self_ty), &i.attrs, |f| {
            visit::visit_item_impl(f, i)
        });
    }
}

/// The starts of a file, and those of its `hand_on` that call [`KEEPS`].
fn read(
    file: &str,
    parsed: &syn::File,
    hand_on: &[(&str, &str)],
) -> (BTreeSet<Start>, BTreeSet<String>) {
    let mut functions = Functions {
        file,
        hand_on: hand_on.iter().map(|h| h.1).collect(),
        scope: Vec::new(),
        found: BTreeSet::new(),
        keep_themselves: BTreeSet::new(),
    };
    if product(&parsed.attrs) {
        functions.visit_file(parsed);
    }
    (functions.found, functions.keep_themselves)
}

/// What is wrong with `found` under `rows`: a start without a keep that no row
/// names, and a row that names no such start.
fn wrong(found: &BTreeSet<Start>, rows: &[Row]) -> Vec<String> {
    let bare = |file: &str, function: &str| {
        found
            .iter()
            .any(|s| !s.kept && s.file == file && s.function == function)
    };
    let mut lines: Vec<String> = found
        .iter()
        .filter(|s| !s.kept)
        .filter(|s| !rows.iter().any(|r| r.0 == s.file && r.1 == s.function))
        .map(|s| {
            format!(
                "{}: {} starts a program and keeps nothing",
                s.file, s.function
            )
        })
        .collect();
    lines.extend(
        rows.iter()
            .filter(|r| !bare(r.0, r.1))
            .map(|r| format!("{}: {}: its row is stale, take it out", r.0, r.1)),
    );
    lines
}

#[test]
fn a_program_is_started_with_its_file_kept_open() {
    let root = repo_root();
    let graph = Graph::read_from(&root, ROOTS);
    let mut sources = Sources::default();
    let files = files_of(&mut sources, &root, &graph, Build::Windows, ROOTS);
    let mut found = BTreeSet::new();
    let mut hand_on = HAND_ON.to_vec();
    for (name, parsed) in &files {
        if SOURCES.iter().any(|s| name.starts_with(s)) {
            let (starts, keep_themselves) = read(name, parsed, HAND_ON);
            found.extend(starts);
            hand_on.retain(|h| h.0 != name.as_str() || !keep_themselves.contains(h.1));
        }
    }
    assert!(
        hand_on.is_empty(),
        "these keep nothing to hand on: {hand_on:?}"
    );
    // The scan reaches the starts this was written for.
    for (file, function) in [
        ("agents/roomlerd/src/recording/launch.rs", "spawn_inherit"),
        ("agents/roomlerd/src/recording/launch.rs", "win::spawn_as"),
        ("agents/roomlerd/src/updater.rs", "spawn_watcher"),
        ("agents/roomlerd/src/updater.rs", "spawn_elevated"),
        (
            "agents/roomlerd/src/win_service/supervisor.rs",
            "spawn_in_session",
        ),
        ("agents/roomlerdw/src/main.rs", "Launcher::spawn"),
        ("agents/roomlerd/src/exec.rs", "ExecEngine::spawn_and_wait"),
        ("agents/roomlerd/src/ssh.rs", "sshd::serve_sftp"),
        ("agents/roomlerd/src/pty/windows.rs", "spawn_attached"),
        ("agents/roomlerd/src/service.rs", "windows::schtasks"),
        ("crates/tunnel-core/src/overlay/dns.rs", "run_blocking"),
        ("crates/tunnel-core/src/overlay/nat/stop.rs", "revert"),
        (
            "crates/tunnel-core/src/overlay/nat/undo.rs",
            "run::powershell",
        ),
        ("crates/tunnel-core/src/winfw.rs", "win::run_bounded"),
    ] {
        assert!(
            found
                .iter()
                .any(|s| s.file == file && s.function == function && s.kept),
            "{file}: {function} is not among the starts that keep their file"
        );
    }
    let lines = wrong(&found, WITHOUT_KEEP);
    assert!(
        lines.is_empty(),
        "a program is started only with its file kept open (no_wait::spawn_kept, or no_wait::keep \
         across the start): our program never waits for another that has a file open. A start \
         that needs none has a row in WITHOUT_KEEP that says why:\n{}",
        lines.join("\n")
    );
}

#[test]
fn the_gate_sees_each_start() {
    let of = |source: &str| {
        let parsed = syn::parse_file(source).unwrap_or_else(|e| panic!("{source}: {e}"));
        read("m.rs", &parsed, &[("m.rs", "kept")]).0
    };
    for bare in [
        "fn f() { std::process::Command::new(exe).spawn(); }",
        "fn f() { let c = tokio::process::Command::new(exe); }",
        "fn f() { let make = Command::new; }",
        "fn f() { unsafe { CreateProcessAsUserW(a) }; }",
        "fn f() { unsafe { ShellExecuteExW(&mut a) }; }",
        "#[cfg(windows)] fn f() { Command::new(exe); }",
        "fn f() { #[cfg(windows)] { Command::new(exe); } }",
        "fn f() { let _k = kept_by_another(exe)?; Command::new(exe).spawn(); }",
        "fn f() { crate::start::system_command(\"netsh\").output(); }",
    ] {
        assert_eq!(wrong(&of(bare), &[]).len(), 1, "{bare}");
        assert!(
            wrong(&of(bare), &[("m.rs", "f", "why")]).is_empty(),
            "{bare}"
        );
    }
    for fine in [
        "fn f() { let _k = no_wait::keep(exe, Use::Start, until)?; Command::new(exe).spawn(); }",
        "fn f() { let _k = keep_program_of(line, until)?; unsafe { CreateProcessW(a) }; }",
        "fn f() { let _k = kept(exe)?; Command::new(exe).spawn(); }",
        "fn f() { no_wait::output_kept(&mut Command::new(tool), until) }",
        "fn f() { output_kept(&mut system_command(\"netsh\")) }",
        "fn f() { let c = 1; }",
        "#[cfg(target_os = \"linux\")] fn f() { Command::new(exe); }",
        "fn f() { #[cfg(unix)] { Command::new(exe); } }",
        "#[cfg(test)] mod tests { fn f() { Command::new(exe); } }",
    ] {
        assert!(wrong(&of(fine), &[]).is_empty(), "{fine}");
        assert_eq!(
            wrong(&of(fine), &[("m.rs", "f", "why")]).len(),
            1,
            "stale: {fine}"
        );
    }
    let inner = of("impl A { fn f() { Command::new(x); } } mod b { fn f() { Command::new(x); } }");
    let names: Vec<&str> = inner.iter().map(|s| s.function.as_str()).collect();
    assert_eq!(names, ["A::f", "b::f"]);
    // One that hands on a keep has to call it itself.
    let hands_on = |source: &str| {
        let parsed = syn::parse_file(source).unwrap_or_else(|e| panic!("{source}: {e}"));
        read("m.rs", &parsed, &[("m.rs", "kept")])
            .1
            .contains("kept")
    };
    assert!(hands_on("fn kept() { keep(exe, until) }"));
    assert!(!hands_on("fn kept() { kept(); open(exe) }"));
}
