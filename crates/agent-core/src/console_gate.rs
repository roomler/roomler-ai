// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! No program that the daemon starts on Windows opens a window for its console.
//!
//! The service's worker has no console at all (#3473). A console program that
//! such a process starts gets a new console, with a window, on the screen of
//! whoever sits there, unless the start says otherwise. So every start of a
//! program in the daemon's Windows build says so itself (`CREATE_NO_WINDOW`, or
//! `DETACHED_PROCESS` where the program needs no console either), or it has a
//! row in [`NO_WINDOW_ANYWAY`] that says why no window opens.
//!
//! **What counts as a start**: what counts for [`crate::program_gate`], a start
//! inside a macro's tokens, and the shell's own calls.
//! **What counts as saying so**: a function with `n` commands of its own has `n`
//! calls of `creation_flags` at least, and names one of [`FLAGS`], their value or
//! one of [`FLAGS_OF`]. A command one of our functions hands out has its flag from
//! there, and that function is read like any other. The gate reads that they are
//! there, not which command gets which.
//!
//! The crates of the registry are `scripts/console-child-crates.cjs`'s.

use std::collections::BTreeSet;

use proc_macro2::{TokenStream, TokenTree};
use syn::visit::{self, Visit};

use crate::folder_gate::{Build, Graph, Sources, files_of, repo_root, segments};
use crate::machine_folder_gate::{product, self_type};
use crate::program_gate::{ROOTS, Row, SOURCES};

/// The sources read beside [`SOURCES`]: our fork of the network adapter's
/// library, which runs `netsh` for some of its calls.
const FORKS: &[&str] = &["crates/vendored/wintun-bindings/src/"];

const FLAGS: &[&str] = &["CREATE_NO_WINDOW", "DETACHED_PROCESS"];

/// The value of `CREATE_NO_WINDOW`, where a function writes it as a number.
const NO_WINDOW: u32 = 0x0800_0000;

/// Our own functions that give a start its flags: `(file, name)`. Each names one
/// of [`FLAGS`] itself.
const FLAGS_OF: &[(&str, &str)] = &[
    ("agents/roomlerd/src/updater.rs", "watcher_creation_flags"),
    (
        "agents/roomlerd/src/win_service/supervisor.rs",
        "worker_creation_flags",
    ),
    (
        "agents/roomlerd/src/win_service/supervisor.rs",
        "flags_for_a_worker",
    ),
];

/// A start without a flag that opens no window all the same: `(file, function,
/// why)`.
const NO_WINDOW_ANYWAY: &[Row] = &[
    (
        "agents/roomlerd/src/apps/windows.rs",
        "WindowsWm::launch",
        "a person asked for the program on that screen, so its window is what they asked for",
    ),
    (
        "agents/roomlerd/src/pty/windows.rs",
        "spawn_attached",
        "the shell is attached to the session's own pseudoconsole, which has no window",
    ),
    (
        "agents/roomlerd/src/pty/windows.rs",
        "spawn_attached_as_console_user",
        "the same, as the person at the console",
    ),
    (
        "agents/roomlerd/src/updater.rs",
        "spawn_elevated",
        "Windows starts the program for us with administrator rights, never in our console",
    ),
    (
        "agents/roomlerd/src/updater.rs",
        "spawn_installer_for_flavour_with_properties",
        "msiexec is no program of the console's",
    ),
    (
        "agents/roomlerd/src/version_sweep.rs",
        "uninstall_product",
        "msiexec is no program of the console's",
    ),
    (
        "agents/roomlerd/src/supervision.rs",
        "confirm_systemd",
        "systemctl: a systemd unit is found on Linux alone",
    ),
    (
        "agents/roomlerd/src/virtual_desktop.rs",
        "xorg_command",
        "Xorg: a virtual desktop is Linux's",
    ),
    (
        "agents/roomlerd/src/virtual_desktop.rs",
        "xvfb_command",
        "Xvfb: a virtual desktop is Linux's",
    ),
    (
        "crates/tunnel-core/src/overlay/tun.rs",
        "system::SystemTun::add_address_sync",
        "the program is Linux's and macOS's; Windows calls the system",
    ),
    (
        "crates/tunnel-core/src/overlay/tun.rs",
        "system::SystemTun::del_address_sync",
        "the program is Linux's and macOS's; Windows calls the system",
    ),
];

/// What one function's body starts, and what it says about a console.
#[derive(Default)]
struct Body {
    /// `Command::new`.
    commands: usize,
    /// `CreateProcess…`, and the shell's calls.
    calls: usize,
    /// A start in a macro's tokens, which nothing here reads.
    in_a_macro: bool,
    creation_flags: usize,
    names_a_flag: bool,
}

impl Body {
    fn starts(&self) -> bool {
        self.commands + self.calls > 0 || self.in_a_macro
    }

    fn says_so(&self) -> bool {
        !self.in_a_macro && self.creation_flags >= self.commands && self.names_a_flag
    }
}

/// `path` starts a program by a call of the system's.
fn system_call(last: &str) -> bool {
    last.starts_with("CreateProcess") || last.starts_with("ShellExecute") || last == "WinExec"
}

/// A start among a macro's tokens. A string that names one is none.
fn starts_in(tokens: TokenStream) -> bool {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    let is = |i: usize, what: &str| tokens.get(i).is_some_and(|t| t.to_string() == what);
    tokens.iter().enumerate().any(|(i, token)| match token {
        TokenTree::Group(group) => starts_in(group.stream()),
        TokenTree::Ident(name) => {
            system_call(&name.to_string())
                || (name == "Command" && is(i + 1, ":") && is(i + 2, ":") && is(i + 3, "new"))
        }
        _ => false,
    })
}

impl<'ast> Visit<'ast> for Body {
    fn visit_expr_path(&mut self, i: &'ast syn::ExprPath) {
        let path = segments(&i.path);
        match path.as_slice() {
            [.., of, new] if of == "Command" && new == "new" => self.commands += 1,
            [.., last] if system_call(last) => self.calls += 1,
            [.., last]
                if FLAGS.contains(&last.as_str()) || FLAGS_OF.iter().any(|f| f.1 == last) =>
            {
                self.names_a_flag = true;
            }
            _ => {}
        }
    }
    fn visit_expr_method_call(&mut self, i: &'ast syn::ExprMethodCall) {
        if product(&i.attrs) {
            if i.method == "creation_flags" {
                self.creation_flags += 1;
            }
            visit::visit_expr_method_call(self, i);
        }
    }
    fn visit_expr_call(&mut self, i: &'ast syn::ExprCall) {
        if product(&i.attrs) {
            visit::visit_expr_call(self, i);
        }
    }
    fn visit_lit_int(&mut self, i: &'ast syn::LitInt) {
        if i.base10_parse::<u32>().is_ok_and(|n| n == NO_WINDOW) {
            self.names_a_flag = true;
        }
    }
    fn visit_macro(&mut self, i: &'ast syn::Macro) {
        self.in_a_macro |= starts_in(i.tokens.clone());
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
    /// A function inside this one is read on its own.
    fn visit_item_fn(&mut self, _: &'ast syn::ItemFn) {}
}

/// A function that starts a program: its file, its name with the modules and the
/// `impl` it is in, and whether it says that no window opens.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Start {
    file: String,
    function: String,
    says_so: bool,
}

struct Functions<'a> {
    file: &'a str,
    scope: Vec<String>,
    found: BTreeSet<Start>,
    /// The functions of [`FLAGS_OF`] in this file that name one of [`FLAGS`].
    flags_of: BTreeSet<String>,
}

impl Functions<'_> {
    fn function(&mut self, attrs: &[syn::Attribute], name: &syn::Ident, block: &syn::Block) {
        if !product(attrs) {
            return;
        }
        let mut body = Body::default();
        body.visit_block(block);
        let named = name.to_string();
        if body.names_a_flag && FLAGS_OF.contains(&(self.file, named.as_str())) {
            self.flags_of.insert(named.clone());
        }
        self.scope.push(named);
        if body.starts() {
            self.found.insert(Start {
                file: self.file.to_owned(),
                function: self.scope.join("::"),
                says_so: body.says_so(),
            });
        }
        // The functions inside it.
        for statement in &block.stmts {
            if let syn::Stmt::Item(syn::Item::Fn(inner)) = statement {
                self.visit_item_fn(inner);
            }
        }
        self.scope.pop();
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

/// The starts of a file, and those of [`FLAGS_OF`] in it that name a flag.
fn read(file: &str, parsed: &syn::File) -> (BTreeSet<Start>, BTreeSet<String>) {
    let mut functions = Functions {
        file,
        scope: Vec::new(),
        found: BTreeSet::new(),
        flags_of: BTreeSet::new(),
    };
    if product(&parsed.attrs) {
        functions.visit_file(parsed);
    }
    (functions.found, functions.flags_of)
}

/// What is wrong with `found` under `rows`: a start that says nothing and has no
/// row, and a row that names no such start.
fn wrong(found: &BTreeSet<Start>, rows: &[Row]) -> Vec<String> {
    let silent = || found.iter().filter(|s| !s.says_so);
    let mut lines: Vec<String> = silent()
        .filter(|s| !rows.iter().any(|r| r.0 == s.file && r.1 == s.function))
        .map(|s| format!("{}: {} may open a console window", s.file, s.function))
        .collect();
    lines.extend(
        rows.iter()
            .filter(|r| !silent().any(|s| s.file == r.0 && s.function == r.1))
            .map(|r| format!("{}: {}: its row is stale, take it out", r.0, r.1)),
    );
    lines
}

#[test]
fn no_start_of_a_program_opens_a_console_window() {
    let root = repo_root();
    let graph = Graph::read_from(&root, ROOTS);
    let mut sources = Sources::default();
    let files = files_of(&mut sources, &root, &graph, Build::Windows, ROOTS);
    let mut found = BTreeSet::new();
    let mut flags_of = FLAGS_OF.to_vec();
    for (name, parsed) in &files {
        if SOURCES.iter().any(|s| name.starts_with(s)) {
            let (starts, named) = read(name, parsed);
            found.extend(starts);
            flags_of.retain(|f| f.0 != name.as_str() || !named.contains(f.1));
        }
    }
    assert!(flags_of.is_empty(), "these name no flag: {flags_of:?}");
    // The fork is no crate of ours, so its files are read by their folder.
    let mut forked = 0;
    for folder in FORKS {
        for entry in std::fs::read_dir(root.join(folder)).expect("the fork is there") {
            let path = entry.expect("its file").path();
            if path.extension().is_some_and(|e| e == "rs") {
                let source = std::fs::read_to_string(&path).expect("its source");
                let parsed = syn::parse_file(&source).expect("it parses");
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                found.extend(read(&format!("{folder}{name}"), &parsed).0);
                forked += 1;
            }
        }
    }
    assert!(forked >= FORKS.len(), "no file of a fork was read");
    for start in &found {
        let row = |r: &&Row| r.0 == start.file && r.1 == start.function;
        let why = match NO_WINDOW_ANYWAY.iter().find(row) {
            _ if start.says_so => "says it opens no window",
            Some(row) => row.2,
            None => "MAY OPEN A WINDOW",
        };
        println!("{}: {}: {why}", start.file, start.function);
    }
    let mut lines = wrong(&found, NO_WINDOW_ANYWAY);
    // The scan reaches the starts this was written for.
    for (file, function) in [
        ("agents/roomlerd/src/encode/caps.rs", "child::child_command"),
        ("agents/roomlerd/src/recording/launch.rs", "win::spawn_as"),
        (
            "agents/roomlerd/src/win_service/supervisor.rs",
            "spawn_in_session",
        ),
        (
            "agents/roomlerd/src/system_context/winlogon_token.rs",
            "spawn_system_in_session",
        ),
        ("agents/roomlerdw/src/main.rs", "Launcher::spawn"),
        ("agents/roomlerd/src/service.rs", "windows::schtasks"),
        ("crates/tunnel-core/src/start.rs", "system_command"),
        ("crates/vendored/wintun-bindings/src/util.rs", "run_command"),
    ] {
        let says_so = |s: &Start| s.file == file && s.function == function && s.says_so;
        if !found.iter().any(says_so) {
            lines.push(format!("{file}: {function} is not among those that say so"));
        }
    }
    assert!(
        lines.is_empty(),
        "the service's worker has no console, so a console program it starts opens a window on \
         the person's screen unless the start says CREATE_NO_WINDOW. A start that opens none for \
         another reason has a row in NO_WINDOW_ANYWAY that says why:\n{}",
        lines.join("\n")
    );
}

#[test]
fn the_gate_sees_each_start_and_each_flag() {
    let of = |source: &str| {
        let parsed = syn::parse_file(source).unwrap_or_else(|e| panic!("{source}: {e}"));
        read("m.rs", &parsed).0
    };
    for silent in [
        "fn f() { std::process::Command::new(exe).spawn(); }",
        "fn f() { let c = tokio::process::Command::new(exe); }",
        "fn f() { let make = Command::new; }",
        "fn f() { unsafe { CreateProcessAsUserW(a, 0) }; }",
        "fn f() { unsafe { ShellExecuteW(a) }; }",
        "fn f() { unsafe { WinExec(a, 0) }; }",
        "#[cfg(windows)] fn f() { Command::new(exe); }",
        "fn f() { tokio::select! { _ = Command::new(exe).status() => {} } }",
        // A flag on one of two, one that is no such flag, and one with no command.
        "fn f() { Command::new(a).creation_flags(CREATE_NO_WINDOW); Command::new(b); }",
        "fn f() { Command::new(exe).creation_flags(CREATE_NEW_CONSOLE); }",
        "fn f() { let _ = CREATE_NO_WINDOW; Command::new(exe); }",
    ] {
        assert_eq!(wrong(&of(silent), &[]).len(), 1, "{silent}");
        assert!(
            wrong(&of(silent), &[("m.rs", "f", "why")]).is_empty(),
            "{silent}"
        );
    }
    for fine in [
        "fn f() { Command::new(exe).creation_flags(CREATE_NO_WINDOW).spawn(); }",
        "fn f() { cmd.creation_flags(0x0800_0000); Command::new(exe); }",
        "fn f() { let mut flags = 0x0800_0000; Command::new(exe).creation_flags(flags); }",
        "fn f() { unsafe { CreateProcessW(a, DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP) }; }",
        "fn f() { unsafe { CreateProcessAsUserW(a, worker_creation_flags()) }; }",
        "fn f() { crate::start::system_command(\"netsh\").output(); }",
        "fn f() { let c = 1; }",
        "fn f() { unsafe { CreateProcessW(a, CREATE_NO_WINDOW) }; warn!(\"CreateProcessW: {e}\"); }",
        "#[cfg(target_os = \"linux\")] fn f() { Command::new(exe); }",
        "fn f() { #[cfg(unix)] { Command::new(exe); } }",
        "fn f() -> Command { #[cfg(windows)] { let c = Command::new(a); \
            c.creation_flags(CREATE_NO_WINDOW); c } #[cfg(not(windows))] Command::new(a) }",
        "#[cfg(test)] mod tests { fn f() { Command::new(exe); } }",
    ] {
        assert!(wrong(&of(fine), &[]).is_empty(), "{fine}");
        assert_eq!(
            wrong(&of(fine), &[("m.rs", "f", "why")]).len(),
            1,
            "stale: {fine}"
        );
    }
    let inner = of(
        "impl A { fn f() { Command::new(x); } } mod b { fn f() { fn g() { \
                    Command::new(x); } } }",
    );
    let names: Vec<&str> = inner.iter().map(|s| s.function.as_str()).collect();
    assert_eq!(names, ["A::f", "b::f::g"]);
}
