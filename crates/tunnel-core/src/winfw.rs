// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Windows Defender Firewall rules for THIS binary — the ONE definition of
//! the inbound-UDP allow rule, and the cleanup of the Block rules a Windows
//! Security prompt writes when it beats us to the first bind (#1698).
//!
//! Two consumers, one rule:
//!
//! * `overlay::tun::SystemTun::up` — every TUN bring-up, on a detached
//!   thread: the self-heal that keeps the recorded program path current
//!   across upgrades (P9, field-hit 2026-07-28: a fresh install had no rule,
//!   so unsolicited WG dials — LAN direct, srflx punch — died at the Public
//!   profile's default-deny).
//! * `roomlerd`'s SCM service host (`win_service`), LocalSystem, which
//!   installs the same rule BEFORE it spawns the worker the first time.
//!
//! Why the host must do it (#1698, measured on a 0.4.104 attended guest): on
//! an ATTENDED perMachine install the worker runs in the signed-in user's
//! session, and a session process that binds off-loopback UDP with no rule
//! for its path gets the interactive "Allow access?" prompt. The prompt
//! writes per-profile **Block** rules for the exe the moment it appears, and
//! in Defender an explicit Block beats an Allow — so the overlay's own rule,
//! added a few hundred ms later by the detached hygiene thread, lost on every
//! Public-profile network until someone clicked Allow. P9's premise ("a
//! Windows *service* never gets the prompt") holds for a SYSTEM worker only.
//!
//! The pure parts — the rule's shape and argument lists, the store parser,
//! the cleanup predicate, the PowerShell literal — compile on every platform
//! so the Linux CI lane runs their tests; only the effectful functions
//! (`netsh`, the registry read, `powershell`) are `#[cfg(windows)]`.

use std::path::Path;

/// Display-name prefix of every binary's rule; the exe stem follows in
/// parentheses so `roomlerd` and the `roomler` tunnel client never fight over
/// one rule. The measured guest and the field notes both name this spelling.
pub const RULE_NAME_PREFIX: &str = "Roomler UDP-In";

/// P9 — is the Windows net-hygiene pass disabled? Only an explicit
/// `0`/`false`/`no`/`off` disables (`ROOMLERD_TUN_HYGIENE`); unset / anything
/// else keeps the default ON. Pure so the parse is testable. Honoured by the
/// overlay's per-bring-up pass AND by the service host's pre-spawn prep — one
/// kill switch for both halves of the same rule.
pub fn hygiene_disabled(v: Option<&str>) -> bool {
    matches!(
        v.map(|s| s.trim().to_ascii_lowercase()),
        Some(t) if t == "0" || t == "false" || t == "no" || t == "off"
    )
}

/// The ONE definition of the inbound-UDP allow rule for a binary: its display
/// name and the program path it records. Both consumers build their `netsh`
/// invocations from here, so the rule cannot drift between them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UdpInAllowRule {
    /// `Roomler UDP-In (<exe stem>)`.
    pub name: String,
    /// The full path of the binary, as `netsh … program=` records it.
    pub program: String,
}

impl UdpInAllowRule {
    /// The rule for `exe`. A path with no stem (never the case for a real
    /// binary) falls back to the `roomler` stem rather than an empty one.
    pub fn for_exe(exe: &Path) -> Self {
        let text = exe.to_string_lossy();
        let stem = windows_file_stem(&text).unwrap_or("roomler");
        Self {
            name: format!("{RULE_NAME_PREFIX} ({stem})"),
            program: text.into_owned(),
        }
    }
}

/// The file stem of a Windows path, from the text rather than
/// `Path::file_stem`: on a non-Windows host `Path` treats `\` as an ordinary
/// character, and the pure half of this module runs — and is tested — on the
/// Linux CI lane. The rule's name must come out the same everywhere. Either
/// separator is accepted; a leading dot is part of the name, not an extension.
fn windows_file_stem(path: &str) -> Option<&str> {
    let file = path.rsplit(['\\', '/']).next()?.trim();
    if file.is_empty() {
        return None;
    }
    let stem = match file.rfind('.') {
        Some(0) | None => file,
        Some(i) => &file[..i],
    };
    (!stem.is_empty()).then_some(stem)
}

impl UdpInAllowRule {
    /// The rule for the running binary; `None` only if the OS cannot say
    /// what that is.
    pub fn for_current_exe() -> Option<Self> {
        std::env::current_exe().ok().map(|p| Self::for_exe(&p))
    }

    /// `netsh advfirewall firewall delete rule name=<name>`: every rule of our
    /// name goes, the right one too. Only for what
    /// [`Self::netsh_delete_other_args`] cannot tell from ours ([`calls_due`]).
    pub fn netsh_delete_args(&self) -> Vec<String> {
        vec![
            "advfirewall".into(),
            "firewall".into(),
            "delete".into(),
            "rule".into(),
            format!("name={}", self.name),
        ]
    }

    /// [`Self::netsh_delete_args`] with `program=<program>`: a rule of our name for
    /// another program, as a moved install leaves one.
    pub fn netsh_delete_other_args(&self, program: &str) -> Vec<String> {
        let mut args = self.netsh_delete_args();
        args.push(format!("program={program}"));
        args
    }

    /// `netsh advfirewall firewall add rule name=<name> dir=in action=allow
    /// protocol=udp program=<exe>` — all profiles, every port: the WG socket,
    /// the disco/STUN probes and the WebRTC candidates all bind ephemeral
    /// UDP ports on the physical adapters.
    pub fn netsh_add_args(&self) -> Vec<String> {
        vec![
            "advfirewall".into(),
            "firewall".into(),
            "add".into(),
            "rule".into(),
            format!("name={}", self.name),
            "dir=in".into(),
            "action=allow".into(),
            "protocol=udp".into(),
            format!("program={}", self.program),
        ]
    }
}

/// `Dir=` of a stored rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    In,
    Out,
}

/// `Action=` of a stored rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Allow,
    Block,
}

/// One rule as the local persistent store holds it —
/// `HKLM\SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\FirewallRules`.
/// The value NAME is the rule's unique id (PowerShell's `Name`, distinct from
/// its `DisplayName`); the value DATA is the `v2.NN|Key=Value|…|` string the
/// [MS-FASP] rule grammar defines. Only the keys the two decisions here need
/// are lifted into fields; `keys` keeps every key seen so the strict
/// "exactly ours" check can refuse a rule carrying clauses it does not know.
///
/// The store is read, never written: the firewall service owns writes, and a
/// value deleted behind its back is not a rule removed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StoredRule {
    pub id: String,
    /// `Name=` — the display name.
    pub display_name: Option<String>,
    pub direction: Option<Direction>,
    pub action: Option<Action>,
    /// `App=` — the program path, verbatim (may carry `%VAR%` forms).
    pub program: Option<String>,
    /// `Protocol=` — IANA number (6 TCP, 17 UDP).
    pub protocol: Option<u32>,
    /// `Active=`.
    pub active: Option<bool>,
    /// Every `Profile=` token; empty means all profiles.
    pub profiles: Vec<String>,
    /// Every key the string carried, in order.
    pub keys: Vec<String>,
}

/// Parse one store value. `None` when the data is not a rule string at all
/// (no leading `vN.N` version token) — never a guess. Unknown tokens are
/// skipped (the format is additive across Windows releases) and an
/// unrecognised enum value stays `None`, so a rule this code cannot classify
/// can never satisfy a predicate that keys on that field.
pub fn parse_stored_rule(id: &str, value: &str) -> Option<StoredRule> {
    let mut tokens = value.split('|');
    let version = tokens.next()?.trim();
    let is_version = version.len() >= 2
        && version.starts_with('v')
        && version[1..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit());
    if !is_version {
        return None;
    }
    let mut r = StoredRule {
        id: id.to_string(),
        ..Default::default()
    };
    for tok in tokens {
        let Some((k, v)) = tok.split_once('=') else {
            continue;
        };
        r.keys.push(k.to_string());
        let lower = v.trim().to_ascii_lowercase();
        match k.to_ascii_lowercase().as_str() {
            "name" if r.display_name.is_none() => r.display_name = Some(v.to_string()),
            "dir" if r.direction.is_none() => {
                r.direction = match lower.as_str() {
                    "in" => Some(Direction::In),
                    "out" => Some(Direction::Out),
                    _ => None,
                }
            }
            "action" if r.action.is_none() => {
                r.action = match lower.as_str() {
                    "allow" => Some(Action::Allow),
                    "block" => Some(Action::Block),
                    _ => None,
                }
            }
            "app" if r.program.is_none() => r.program = Some(v.to_string()),
            "protocol" if r.protocol.is_none() => r.protocol = lower.parse().ok(),
            "active" if r.active.is_none() => {
                r.active = match lower.as_str() {
                    "true" => Some(true),
                    "false" => Some(false),
                    _ => None,
                }
            }
            "profile" => r.profiles.push(v.to_string()),
            _ => {}
        }
    }
    Some(r)
}

/// Normalise a program path for equality: trim, strip one pair of quotes,
/// expand `%VAR%` (case-insensitive lookup, unknown left as-is), `/`→`\`,
/// drop a `\\?\` prefix, lower-case (NTFS is case-insensitive). Never touches
/// the disk: a stale rule for a path that no longer exists must still compare.
pub fn normalize_program_path(raw: &str) -> String {
    normalize_program_path_with(raw, |k| {
        std::env::var_os(k).map(|v| v.to_string_lossy().into_owned())
    })
}

/// [`normalize_program_path`] with an injected `%VAR%` lookup (tests; the
/// production lookup is the process environment, which on Windows is itself
/// case-insensitive).
pub fn normalize_program_path_with(raw: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut s = raw.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        s = &s[1..s.len() - 1];
    }
    let expanded = expand_env(s, &lookup);
    let slashed = expanded.replace('/', "\\");
    let unprefixed = slashed.strip_prefix("\\\\?\\").unwrap_or(&slashed);
    unprefixed.to_lowercase()
}

/// `%NAME%` → value; an unknown name (or a lone `%`) is left verbatim.
fn expand_env(s: &str, lookup: &impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) if end > 0 => {
                let name = &after[..end];
                match lookup(name) {
                    Some(v) => out.push_str(&v),
                    None => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The store-id prefixes the Windows Security notification prompt gives the
/// rules it writes: `TCP Query User{<GUID>}<path>` and
/// `UDP Query User{<GUID>}<path>` (the field guest in #1698 carried exactly
/// these). Rules from `netsh`, `wf.msc`, `New-NetFirewallRule` or a GPO get a
/// `{GUID}` or the caller's own string, never this shape.
pub const PROMPT_ID_PREFIXES: [&str; 2] = ["TCP Query User{", "UDP Query User{"];

/// Does this store id carry the prompt's signature? Case-sensitive: it is an
/// internal id the firewall service writes, not a display string.
pub fn is_prompt_written_id(id: &str) -> bool {
    PROMPT_ID_PREFIXES.iter().any(|p| id.starts_with(p))
}

/// The cleanup's whole decision — four conditions, all required: the rule is
/// **inbound**, its action is **Block**, its recorded program is **exactly**
/// `our_exe`, and its store id is one **the Windows Security prompt wrote**
/// ([`is_prompt_written_id`]). Nothing else.
///
/// * The id condition is what keeps this from being tampering. A Block an
///   administrator placed deliberately — `netsh … add rule name="Block
///   roomler" dir=in action=block program=<our exe>`, `wf.msc`,
///   `New-NetFirewallRule` — has a `{GUID}` or the caller's own id and is
///   left exactly where it is, at every start. The device owner's local
///   setting is a floor (compare `consent::strictest_of`); only the prompt's
///   own leftovers are ours to clear.
/// * Display name is deliberately NOT part of it. A prompt-written rule is
///   named after the exe's FileDescription ("Roomler Daemon"), and any other
///   program can carry that name.
/// * Allow rules are never selected, whatever their id, name or program —
///   including the prompt's own Allow pair when someone clicked Allow.
/// * A rule for any other path — including a same-named binary in another
///   directory — is never selected.
/// * A rule missing any of the fields is left alone: what cannot be
///   classified is not ours to remove.
pub fn prompt_block_rules_for_program<'a>(
    rules: &'a [StoredRule],
    our_exe: &str,
) -> Vec<&'a StoredRule> {
    prompt_block_rules_for_program_with(rules, our_exe, |k| {
        std::env::var_os(k).map(|v| v.to_string_lossy().into_owned())
    })
}

/// [`prompt_block_rules_for_program`] with an injected `%VAR%` lookup.
pub fn prompt_block_rules_for_program_with<'a>(
    rules: &'a [StoredRule],
    our_exe: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Vec<&'a StoredRule> {
    let ours = normalize_program_path_with(our_exe, &lookup);
    rules
        .iter()
        .filter(|r| {
            is_prompt_written_id(&r.id)
                && r.direction == Some(Direction::In)
                && r.action == Some(Action::Block)
                && r.program
                    .as_deref()
                    .is_some_and(|p| normalize_program_path_with(p, &lookup) == ours)
        })
        .collect()
}

/// One `netsh` of [`calls_due`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    /// Our rule is added.
    Add,
    /// The rules of our name for this other program go. Whenever it takes effect, ours
    /// stays.
    DeleteOther(String),
    /// Every rule of our name goes, the right one too. So an [`Call::Add`] follows, and
    /// only once this one has ended.
    DeleteAll,
}

/// What is left to do until exactly `rule` stands, in this order. Nothing where it does:
/// present, Allow, In, UDP, our program, Active, all profiles, no clause `netsh` did not
/// write ([`UdpInAllowRule::netsh_add_args`]), and no other rule of its name.
///
/// #5584 — a `netsh` that nobody waits for any more goes on by itself, and on a busy
/// computer it takes effect a minute later. So a missing rule is added with no delete
/// before it, and one for another program is taken out by that program: neither can take
/// out a rule that was made meanwhile. That holds beside a second writer too, which is
/// another process (the service, and its worker's overlay).
///
/// The same rule twice is no fault: two writers that each found none leave it so, and it
/// lets in what it lets in once.
///
/// `store`: `None` where it cannot be read. That says nothing of the rule, so it is
/// written anew.
pub fn calls_due(store: Option<&[StoredRule]>, rule: &UdpInAllowRule) -> Vec<Call> {
    calls_due_with(store, rule, |k| {
        std::env::var_os(k).map(|v| v.to_string_lossy().into_owned())
    })
}

/// [`calls_due`] with an injected `%VAR%` lookup.
pub fn calls_due_with(
    store: Option<&[StoredRule]>,
    rule: &UdpInAllowRule,
    lookup: impl Fn(&str) -> Option<String>,
) -> Vec<Call> {
    let anew = vec![Call::DeleteAll, Call::Add];
    let Some(store) = store else {
        return anew;
    };
    let program = |p: &str| normalize_program_path_with(p, &lookup);
    let ours = program(&rule.program);
    let (mut stands, mut others) = (false, Vec::new());
    for r in store {
        if r.display_name.as_deref() != Some(rule.name.as_str()) {
            continue;
        }
        match r.program.as_deref() {
            Some(theirs) if program(theirs) != ours => {
                let other = Call::DeleteOther(theirs.to_string());
                if !others.contains(&other) {
                    others.push(other);
                }
            }
            Some(_) if is_as_added(r) => stands = true,
            // Ours, and somebody changed it, or a rule for every program.
            _ => return anew,
        }
    }
    if !stands {
        others.insert(0, Call::Add);
    }
    others
}

/// Whether a stored rule is, but for its name and its program, what
/// [`UdpInAllowRule::netsh_add_args`] writes.
fn is_as_added(r: &StoredRule) -> bool {
    // The keys `netsh … add rule` writes for our argument list, plus the
    // optional ones a harmless edit adds. A key outside this set is a
    // clause (port, address, interface, security) that narrows the rule.
    const EXPECTED_KEYS: [&str; 9] = [
        "action",
        "active",
        "dir",
        "protocol",
        "app",
        "name",
        "desc",
        "embedctxt",
        "profile",
    ];
    let narrowed = |k: &String| !EXPECTED_KEYS.contains(&k.to_ascii_lowercase().as_str());
    let all_profiles = r.profiles.is_empty() || {
        let mut p: Vec<String> = r.profiles.iter().map(|s| s.to_ascii_lowercase()).collect();
        p.sort();
        p.dedup();
        p == ["domain", "private", "public"]
    };
    !r.keys.iter().any(narrowed)
        && r.action == Some(Action::Allow)
        && r.direction == Some(Direction::In)
        && r.protocol == Some(17)
        && r.active == Some(true)
        && all_profiles
}

/// `Remove-NetFirewallRule -PolicyStore PersistentStore -Name @(<ids…>)
/// -ErrorAction Stop` — by the store's unique id, never by display name.
/// `-Name` accepts wildcards, so each id is escaped for the wildcard grammar
/// (backtick) as well as for the single-quoted string (`''` for `'`).
/// PowerShell rather than `netsh delete`: netsh selects by name+dir+program
/// and cannot filter on action, so it would take an Allow rule of the same
/// name and program along with the Blocks.
pub fn powershell_remove_args(ids: &[&str]) -> Vec<String> {
    let list = ids
        .iter()
        .map(|id| format!("'{}'", ps_wildcard_literal(id)))
        .collect::<Vec<_>>()
        .join(",");
    vec![
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-Command".into(),
        format!(
            "Remove-NetFirewallRule -PolicyStore PersistentStore -Name @({list}) -ErrorAction Stop"
        ),
    ]
}

/// A string literal that survives both a PowerShell single-quoted string and
/// the wildcard grammar `-Name` applies to it, so the id matches itself and
/// nothing else.
fn ps_wildcard_literal(id: &str) -> String {
    let mut out = String::with_capacity(id.len() + 8);
    for c in id.chars() {
        match c {
            '\'' => out.push_str("''"),
            '`' | '*' | '?' | '[' | ']' => {
                out.push('`');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(windows)]
pub use win::*;

/// The effectful half: `netsh`, the registry read, `powershell`. Every
/// spawn is hidden (`CREATE_NO_WINDOW`) and bounded — the service host runs
/// these on its start path, and a firewall service that does not answer
/// must cost a deadline, not the daemon.
#[cfg(windows)]
mod win {
    use super::*;
    use std::process::Output;
    use std::sync::{Condvar, Mutex, MutexGuard};
    use std::time::Duration;

    use crate::start::Again;

    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_EXPAND_SZ, REG_SZ, RegCloseKey, RegEnumValueW,
        RegOpenKeyExW,
    };

    /// The local persistent store (under `HKLM`). GPO-delivered rules live
    /// elsewhere (`SOFTWARE\Policies\…`) and are deliberately not read: we
    /// could not remove them, and must not try.
    pub const FIREWALL_RULES_SUBKEY: &str =
        r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\FirewallRules";

    /// Why a bounded spawn produced no `Output`.
    #[derive(Debug)]
    pub enum RunError {
        /// The program could not be started (or the helper thread could not).
        Spawn(std::io::Error),
        /// Nobody waits any longer. The child is not ended, so its effect still
        /// lands, late; callers log it as such.
        TimedOut,
    }

    impl std::fmt::Display for RunError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                RunError::Spawn(e) => write!(f, "spawn failed: {e}"),
                RunError::TimedOut => f.write_str("timed out"),
            }
        }
    }

    /// How much of a call's time is left once it has stopped asking for its program:
    /// the answer that it was not started comes before the call's own end.
    const NOT_STARTED_IS_HEARD: Duration = Duration::from_millis(500);

    /// Run `program args…` hidden, with a deadline. `Command::output` has
    /// none, so it runs on a helper thread and the deadline sits on the
    /// channel. `program` is one of the system's ([`crate::start`]), and it is asked
    /// for as long as the call lasts.
    pub fn run_bounded(
        program: &str,
        args: &[String],
        timeout: Duration,
    ) -> Result<Output, RunError> {
        let mut cmd = crate::start::system_command(program);
        cmd.args(args);
        let asks = timeout.saturating_sub(NOT_STARTED_IS_HEARD);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("roomler-winfw".into())
            .spawn(move || {
                let _ = tx.send(crate::start::output_kept_within(&mut cmd, asks));
            })
            .map_err(RunError::Spawn)?;
        match rx.recv_timeout(timeout) {
            Ok(Ok(o)) => Ok(o),
            Ok(Err(e)) => Err(RunError::Spawn(e)),
            Err(_) => Err(RunError::TimedOut),
        }
    }

    /// stderr if any, else stdout — lossy, trimmed, capped for a log line.
    fn output_text(o: &Output) -> String {
        let raw = if o.stderr.is_empty() {
            &o.stdout
        } else {
            &o.stderr
        };
        let s = String::from_utf8_lossy(raw);
        let s = s.trim();
        if s.len() <= 300 {
            return s.to_string();
        }
        let mut cut = 300;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}…", &s[..cut])
    }

    /// What [`ensure_udp_in_allow_where_missing`] achieved while its caller waited.
    #[derive(Debug)]
    pub enum EnsureOutcome {
        /// `netsh add` returned success — the rule exists with our path.
        Installed,
        /// `netsh` ran and refused (unelevated, or a firewall service
        /// that will not take local rules).
        Refused { status: Option<i32>, stderr: String },
        /// `netsh` could not be run, or has not answered yet. The rule is made as soon
        /// as it can be.
        Failed(RunError),
        /// This process is at it already, for another caller.
        UnderWay,
    }

    /// Who asks for the rule, and so how far [`until_it_stands`] goes for it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum AskedBy {
        /// The service, once a start. It is SYSTEM and has every right, so a refusal is a
        /// firewall service that is not there yet, and it is tried again. It also looks
        /// [twice more](LOOKS_AGAIN) whether the rule still stands.
        Service,
        /// A worker or a client, for each adapter that comes up. It may have no rights,
        /// and then the next answer is the same one.
        Overlay,
    }

    /// How long a `netsh` may take before it is ended. Far above any load that was
    /// measured: a late one is progress, and this is for one that never comes back and
    /// would be the last for the life of this process.
    const NETSH_ENDS: Duration = Duration::from_secs(10 * 60);

    /// The waits before the later looks, so about 1 and 10 minutes after the rule stood.
    /// A delete that nobody waits for can still take it out: of a service that ended
    /// between its delete and its add, or of a version before #5584 at the update.
    const LOOKS_AGAIN: [Duration; 2] = [Duration::from_secs(60), Duration::from_secs(9 * 60)];

    /// What the one thread of [`ensure_udp_in_allow_where_missing`] does.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Does {
        /// There is none.
        Nothing,
        /// It looks, or a `netsh` of its runs.
        Work,
        /// It waits for its next try or look.
        Wait,
    }

    static THREAD: (Mutex<Does>, Condvar) = (Mutex::new(Does::Nothing), Condvar::new());

    fn thread_does() -> MutexGuard<'static, Does> {
        THREAD.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A caller comes. `true`: there was no thread, and this caller starts it. One that
    /// waits goes on at once, for one try; while one works, that try is this caller's too.
    fn starts_the_thread() -> bool {
        let mut does = thread_does();
        let was = std::mem::replace(&mut *does, Does::Work);
        if was == Does::Wait {
            THREAD.1.notify_all();
        }
        was == Does::Nothing
    }

    /// The thread waits for `long`, or until a caller comes ([`starts_the_thread`]).
    fn wait_or_a_caller(long: Duration) {
        let mut does = thread_does();
        *does = Does::Wait;
        let long = crate::start::a_wait(long);
        let waited = THREAD
            .1
            .wait_timeout_while(does, long, |does| *does == Does::Wait);
        *waited.unwrap_or_else(|e| e.into_inner()).0 = Does::Work;
    }

    /// See to it that exactly our rule stands ([`calls_due`]), and wait `waits` for it at
    /// most. `None`: it stands, and nobody has to wait.
    ///
    /// What is to do is done on a thread of its own, one a process: our rule is the only
    /// one. It runs one `netsh` at a time and waits for the end of each, however long a
    /// busy computer takes (#5584). Two beside each other could land in any order, and
    /// the delete of one try took out the rule of the next. Only the caller stops
    /// waiting. One that comes while the thread waits for its next try has it try at once.
    pub fn ensure_udp_in_allow_where_missing(
        rule: &UdpInAllowRule,
        waits: Duration,
        by: AskedBy,
    ) -> Option<EnsureOutcome> {
        let due = calls_due(read_local_store().ok().as_deref(), rule);
        // A rule of ours that stands beside an old one is as good as alone.
        let missing = due.contains(&Call::Add);
        if due.is_empty() && by == AskedBy::Overlay {
            return None;
        }
        if !starts_the_thread() {
            return missing.then_some(EnsureOutcome::UnderWay);
        }
        // It holds nothing: what the thread says is taken by this caller, or the thread is
        // told that nobody takes it, also where this caller has just stopped listening.
        let (says, heard) = std::sync::mpsc::sync_channel(0);
        let (ours, asks) = (rule.clone(), waits.saturating_sub(NOT_STARTED_IS_HEARD));
        let begun = crate::start::later("roomler-winfw", move |_| {
            until_it_stands(&ours, asks, by, wait_or_a_caller, |made| {
                // Where nobody waits any more, this is who says it.
                if let Err(unheard) = says.send(made) {
                    let (rule, made) = (&ours.name, unheard.0);
                    tracing::info!(%rule, ?made, "firewall: the inbound-UDP rule, behind the start");
                }
            });
            *thread_does() = Does::Nothing;
        });
        if !begun {
            *thread_does() = Does::Nothing;
            let no_thread = std::io::Error::other("no thread for it");
            return missing.then_some(EnsureOutcome::Failed(RunError::Spawn(no_thread)));
        }
        if !missing {
            return None;
        }
        let made = heard.recv_timeout(waits);
        Some(made.unwrap_or(EnsureOutcome::Failed(RunError::TimedOut)))
    }

    /// [`make`] until exactly our rule stands. The next try comes after twice as long each
    /// time ([`Again`]): soon where a busy computer had its `netsh` in use. For the service
    /// there is no end to that, so once in some days where `netsh` never runs. A worker,
    /// whose adapters come and go, waits [`Again::MOST`] at most. `says` hears of each add
    /// that worked and of each try that did not.
    fn until_it_stands(
        rule: &UdpInAllowRule,
        asks: Duration,
        by: AskedBy,
        waits: impl Fn(Duration),
        says: impl Fn(EnsureOutcome),
    ) {
        let mut again = Again::default();
        let (mut looks, most) = match by {
            AskedBy::Service => (LOOKS_AGAIN.iter(), Duration::MAX),
            AskedBy::Overlay => ([].iter(), Again::MOST),
        };
        loop {
            let wait = match make(rule, asks, &says) {
                // No reset of either wait: where something takes the rule out each time,
                // it is made three times a start and not for ever.
                Ok(Stands::AsRead) => looks.next().copied(),
                Ok(Stands::Unread) => None,
                Err(EnsureOutcome::Refused { status, stderr }) if by == AskedBy::Overlay => {
                    return says(EnsureOutcome::Refused { status, stderr });
                }
                Err(not_made) => {
                    says(not_made);
                    Some(again.not_started(std::time::Instant::now(), most))
                }
            };
            let Some(wait) = wait else {
                return;
            };
            waits(wait);
        }
    }

    /// How [`make`] knows that the rule stands.
    enum Stands {
        /// The store was read, and what was due in it is done.
        AsRead,
        /// The store cannot be read: `netsh` said so, and a later look would say nothing.
        Unread,
    }

    /// One look at the store, and each call that it asks for ([`calls_due`]), the next one
    /// when the one before has ended. What was not done is an error and the end of this
    /// try: the next one reads what is still due, so a delete that was refused is tried
    /// again alone, and never with a second add.
    fn make(
        rule: &UdpInAllowRule,
        asks: Duration,
        says: &impl Fn(EnsureOutcome),
    ) -> Result<Stands, EnsureOutcome> {
        let store = read_local_store().ok();
        for call in calls_due(store.as_deref(), rule) {
            let mut netsh = crate::start::system_command("netsh");
            netsh.args(match &call {
                Call::Add => rule.netsh_add_args(),
                Call::DeleteOther(program) => rule.netsh_delete_other_args(program),
                Call::DeleteAll => rule.netsh_delete_args(),
            });
            let ended = crate::start::output_ended_within(&mut netsh, asks, NETSH_ENDS).map_err(
                |e| match e.kind() {
                    std::io::ErrorKind::TimedOut => EnsureOutcome::Failed(RunError::TimedOut),
                    _ => EnsureOutcome::Failed(RunError::Spawn(e)),
                },
            )?;
            // `netsh` also refuses a delete that finds nothing. Nobody knows whether there
            // was something where the store cannot be read.
            let finds_nothing = store.is_none() && call == Call::DeleteAll;
            if !ended.status.success() && !finds_nothing {
                return Err(EnsureOutcome::Refused {
                    status: ended.status.code(),
                    stderr: output_text(&ended),
                });
            }
            if call == Call::Add {
                says(EnsureOutcome::Installed);
            }
        }
        Ok(match store {
            Some(_) => Stands::AsRead,
            None => Stands::Unread,
        })
    }

    /// What a stand-in for the firewall is asked for its rules by, instead of `netsh`.
    #[cfg(test)]
    const THE_STORE: &str = "the store of the firewall";

    /// The rules of such a stand-in: on each line an id, a tab and the stored text.
    #[cfg(test)]
    fn rules_of(store: &str) -> Vec<StoredRule> {
        let lines = store.lines().filter_map(|line| line.split_once('\t'));
        lines
            .filter_map(|(id, value)| parse_stored_rule(id, value))
            .collect()
    }

    /// Stand-ins alone: `netsh` never runs, and no rule of this machine changes. The
    /// firewall is the test's own, and its `netsh` takes effect on it as the real one
    /// does: when it gets to it, and not when its caller stops waiting.
    #[cfg(test)]
    mod the_rule_stands {
        use super::*;
        use crate::start::{STAND_IN, StandIn, WAITS};
        use std::cell::RefCell;
        use std::collections::VecDeque;
        use std::process::Command;
        use std::sync::Arc;

        const OURS: &str = r"C:\x\roomlerd.exe";
        const OLD: &str = r"D:\before\roomlerd.exe";
        /// What a start waits, here.
        const BOUND: Duration = Duration::from_millis(50);

        /// One of these tests at a time lets the thread of the process run.
        static ONE: Mutex<()> = Mutex::new(());

        fn one() -> MutexGuard<'static, ()> {
            let one = ONE.lock().unwrap_or_else(|e| e.into_inner());
            at_rest();
            one
        }

        fn at_rest() {
            comes_to(Does::Nothing);
        }

        /// Until the thread does `what`.
        fn comes_to(what: Does) {
            let from = std::time::Instant::now();
            while *thread_does() != what {
                assert!(from.elapsed() < Duration::from_secs(10), "not yet {what:?}");
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        /// What comes of a `netsh`. One that nothing is said of runs.
        #[derive(Clone, Copy, PartialEq)]
        enum Goes {
            /// It never ends, and was ended at the bound.
            NeverEnds,
            /// Another program has its file.
            NotStarted,
            /// It takes effect only when the load has ended.
            Late,
            Refused,
            Runs,
        }

        #[derive(Default)]
        struct Rules {
            /// The text of each, as the registry has it.
            stored: Vec<String>,
            unreadable: bool,
            goes: VecDeque<Goes>,
            load_is_over: bool,
            /// How many have begun, and what has taken effect, in that order.
            begun: usize,
            ran: Vec<&'static str>,
        }

        #[derive(Clone, Default)]
        struct Firewall(Arc<(Mutex<Rules>, Condvar)>);

        fn output(code: u32, text: String) -> Output {
            use std::os::windows::process::ExitStatusExt as _;
            Output {
                status: std::process::ExitStatus::from_raw(code),
                stdout: text.into_bytes(),
                stderr: Vec::new(),
            }
        }

        fn rule() -> UdpInAllowRule {
            UdpInAllowRule::for_exe(Path::new(OURS))
        }

        /// A rule of our name as the store holds it, `with` a clause of somebody else's.
        fn stored(program: &str, with: &str) -> String {
            let name = rule().name;
            format!(
                "v2.33|Action=Allow|Active=TRUE|Dir=In|Protocol=17|{with}App={program}|Name={name}|"
            )
        }

        impl Firewall {
            fn with(stored: &[String], goes: &[Goes]) -> Self {
                let firewall = Self::default();
                let mut now = firewall.now();
                now.stored = stored.to_vec();
                now.goes = goes.iter().copied().collect();
                drop(now);
                firewall
            }

            fn now(&self) -> MutexGuard<'_, Rules> {
                self.0.0.lock().unwrap()
            }

            /// Until `is` says so, for `at_most`. Returns whether it did.
            fn comes(&self, at_most: Duration, is: impl Fn(&Rules) -> bool) -> bool {
                let (now, changed) = (self.now(), &self.0.1);
                let waited = changed.wait_timeout_while(now, at_most, |now| !is(now));
                !waited.unwrap().1.timed_out()
            }

            fn load_ends(&self) {
                self.now().load_is_over = true;
                self.0.1.notify_all();
                at_rest();
            }

            fn netsh(&self) -> StandIn {
                let firewall = self.clone();
                Arc::new(move |command: &Command| {
                    let mut now = firewall.now();
                    if command.get_program() == THE_STORE {
                        if now.unreadable {
                            return Err(std::io::ErrorKind::PermissionDenied.into());
                        }
                        let lines = now.stored.iter().map(|rule| format!("{{id}}\t{rule}\n"));
                        return Ok(output(0, lines.collect()));
                    }
                    now.begun += 1;
                    firewall.0.1.notify_all();
                    match now.goes.pop_front().unwrap_or(Goes::Runs) {
                        Goes::NeverEnds => return Err(std::io::ErrorKind::TimedOut.into()),
                        Goes::NotStarted => return Err(roomler_no_wait::Held.into()),
                        Goes::Refused => return Ok(output(1, "no rights".into())),
                        Goes::Late => {
                            let busy = |now: &mut Rules| !now.load_is_over;
                            now = firewall.0.1.wait_while(now, busy).unwrap();
                        }
                        Goes::Runs => {}
                    }
                    let args = command.get_args().map(|a| a.to_string_lossy().into_owned());
                    let args: Vec<String> = args.collect();
                    let value = |key: &str| args.iter().find_map(|a| a.strip_prefix(key));
                    assert_eq!(value("name="), Some(rule().name.as_str()));
                    let (program, before) = (value("program="), now.stored.len());
                    let code = if args.iter().any(|a| a == "add") {
                        now.stored.push(stored(program.expect("a program"), ""));
                        now.ran.push("add");
                        0
                    } else {
                        let of = program.map(|p| format!("|App={p}|"));
                        now.stored
                            .retain(|rule| of.as_ref().is_some_and(|of| !rule.contains(of)));
                        now.ran.push("delete");
                        u32::from(now.stored.len() == before)
                    };
                    firewall.0.1.notify_all();
                    Ok(output(code, String::new()))
                })
            }

            /// A start, and how long it waited.
            fn start(&self) -> (Option<EnsureOutcome>, Duration) {
                let from = std::time::Instant::now();
                let made = self.asked(AskedBy::Service, Duration::from_millis(1), BOUND);
                (made, from.elapsed())
            }

            /// A caller that waits for `bound`. Each wait of the thread is `each`.
            fn asked(&self, by: AskedBy, each: Duration, bound: Duration) -> Option<EnsureOutcome> {
                WAITS.sync_scope(each, || {
                    STAND_IN.sync_scope(self.netsh(), || {
                        ensure_udp_in_allow_where_missing(&rule(), bound, by)
                    })
                })
            }

            /// The thread's own work on this thread: how long it waited each time, in
            /// seconds, and whether what it said was that the rule is made. `meanwhile`
            /// happens in each wait, which it is given.
            fn tries(
                &self,
                by: AskedBy,
                meanwhile: impl Fn(&mut Rules, u64),
            ) -> (Vec<u64>, Vec<bool>) {
                let (waits, said) = (RefCell::new(Vec::new()), RefCell::new(Vec::new()));
                let waited = |wait: Duration| {
                    waits.borrow_mut().push(wait.as_secs());
                    meanwhile(&mut self.now(), wait.as_secs());
                };
                let says = |made| {
                    let installed = matches!(made, EnsureOutcome::Installed);
                    said.borrow_mut().push(installed);
                };
                STAND_IN.sync_scope(self.netsh(), || {
                    until_it_stands(&rule(), BOUND, by, waited, says)
                });
                (waits.into_inner(), said.into_inner())
            }
        }

        /// #5584 — the first `netsh` of a start takes effect only when the load ends. The
        /// start goes on without it, nothing runs beside it, and at the end exactly our
        /// rule stands.
        #[test]
        fn a_netsh_that_comes_late_takes_no_rule_out() {
            let _one = one();
            for (before, in_all) in [
                (vec![], vec!["add"]),
                (vec![stored(OLD, "")], vec!["add", "delete"]),
                (vec![stored(OURS, "LPort=7|")], vec!["delete", "add"]),
            ] {
                let firewall = Firewall::with(&before, &[Goes::Late]);
                let (made, waited) = firewall.start();
                let timed_out = matches!(made, Some(EnsureOutcome::Failed(RunError::TimedOut)));
                assert!(timed_out, "{before:?}: {made:?}");
                assert!(waited < Duration::from_secs(5), "{before:?}: {waited:?}");
                let beside = firewall.comes(Duration::from_millis(200), |now| now.begun > 1);
                assert!(!beside, "{before:?}: another one runs beside it");
                firewall.load_ends();
                let now = firewall.now();
                assert_eq!(now.stored, [stored(OURS, "")], "{before:?}");
                assert_eq!(now.ran, in_all, "{before:?}");
            }
        }

        /// The service and its worker's overlay are two processes, and each can find no
        /// rule. Then there are two that are the same, and that is no fault to mend: a
        /// delete for it would be the one that comes late.
        #[test]
        fn a_second_writer_beside_a_late_one_does_no_harm() {
            let _one = one();
            let firewall = Firewall::with(&[], &[Goes::Late]);
            firewall.start();
            firewall.now().stored.push(stored(OURS, ""));
            firewall.load_ends();
            assert_eq!(firewall.now().stored.len(), 2);
            assert!(firewall.start().0.is_none());
            assert_eq!(firewall.now().begun, 1, "nothing ran for it");
        }

        /// #3473 — a start takes no rule out that stands as it should, and waits for
        /// nothing where it stands. An old one beside it goes meanwhile.
        #[test]
        fn a_start_waits_for_no_rule_that_stands() {
            let _one = one();
            for (beside, runs) in [(None, 0), (Some(OURS), 0), (Some(OLD), 1)] {
                let beside = beside.map(|program| stored(program, ""));
                let mut rules = vec![stored(OURS, "")];
                rules.extend(beside);
                let firewall = Firewall::with(&rules, &[Goes::Late]);
                assert!(firewall.start().0.is_none(), "{rules:?}");
                let all_ours = |now: &Rules| now.stored.iter().all(|r| *r == stored(OURS, ""));
                assert_eq!(all_ours(&firewall.now()), runs == 0, "it was waited for");
                firewall.load_ends();
                assert!(all_ours(&firewall.now()) && !firewall.now().stored.is_empty());
                assert_eq!(firewall.now().begun, runs, "{rules:?}");
            }
        }

        /// Two adapters that come up at once are two callers in one process.
        #[test]
        fn a_process_has_one_netsh_at_a_time() {
            let _one = one();
            let firewall = Firewall::with(&[], &[Goes::Late]);
            firewall.start();
            let (second, _) = firewall.start();
            assert!(
                matches!(second, Some(EnsureOutcome::UnderWay)),
                "{second:?}"
            );
            assert_eq!(firewall.now().begun, 1);
            firewall.load_ends();
            assert!(firewall.start().0.is_none());
            // The thread has ended, so the next fault is mended.
            firewall.now().stored.clear();
            firewall.start();
            firewall.load_ends();
            assert_eq!(firewall.now().stored, [stored(OURS, "")]);
        }

        /// The waits of `tries` that failed: never a fixed beat.
        fn pace(tries: u32) -> Vec<u64> {
            (0..tries).map(|n| 5 << n).collect()
        }

        /// The later looks of the service.
        const LATER: [u64; 2] = [60, 540];

        /// What was not made is tried again, less often each time. That is so behind a
        /// `netsh` that never ends too.
        #[test]
        fn a_rule_that_was_not_made_is_tried_again_less_often_each_time() {
            use Goes::{NeverEnds, NotStarted, Refused, Runs};
            let (add, both) = (vec!["add"], vec!["delete", "add"]);
            let narrowed = || vec![stored(OURS, "LPort=7|")];
            for (before, goes, failed, ran) in [
                (vec![], vec![Runs], 0, &add),
                (vec![], vec![NotStarted; 3], 3, &add),
                (vec![], vec![Refused; 12], 12, &add),
                (vec![], vec![NeverEnds; 4], 4, &add),
                // The delete ran, and the add behind it did not: it alone is made then.
                (narrowed(), vec![Runs, NotStarted], 1, &both),
                // No second rule beside one whose delete was not made.
                (narrowed(), vec![NotStarted], 1, &both),
                (narrowed(), vec![Refused; 3], 3, &both),
            ] {
                let firewall = Firewall::with(&before, &goes);
                let (waited, said) = firewall.tries(AskedBy::Service, |_, _| {});
                assert_eq!(
                    waited,
                    [pace(failed), LATER.to_vec()].concat(),
                    "{before:?}"
                );
                assert_eq!(said, [vec![false; failed as usize], vec![true]].concat());
                assert_eq!(firewall.now().ran, *ran, "{before:?}");
                assert_eq!(firewall.now().stored, [stored(OURS, "")], "{before:?}");
            }
            // Somebody else made it meanwhile.
            let firewall = Firewall::with(&[], &[NotStarted]);
            firewall.tries(AskedBy::Service, |now, wait| {
                if wait == 5 {
                    now.stored.push(stored(OURS, ""));
                }
            });
            assert!(firewall.now().ran.is_empty());
        }

        /// A worker's tries never come further apart than some minutes.
        #[test]
        fn a_workers_next_try_is_never_days_away() {
            let firewall = Firewall::with(&[], &[Goes::NotStarted; 12]);
            let (waited, _) = firewall.tries(AskedBy::Overlay, |_, _| {});
            let at_most = |wait: u64| wait.min(300);
            let wanted: Vec<u64> = pace(12).into_iter().map(at_most).collect();
            assert_eq!(waited, wanted);
            assert_eq!(firewall.now().stored, [stored(OURS, "")]);
        }

        /// The next adapter comes up while the thread waits for its next try, here for an
        /// hour: it tries at once, and for two callers with one `netsh`.
        #[test]
        fn a_new_caller_ends_the_wait_for_one_try() {
            let _one = one();
            let firewall = Firewall::with(&[], &[Goes::NotStarted, Goes::Late]);
            let hour = Duration::from_secs(60 * 60);
            let asks = || firewall.asked(AskedBy::Overlay, hour, Duration::from_secs(20));
            let first = asks();
            let not_run = matches!(first, Some(EnsureOutcome::Failed(RunError::Spawn(_))));
            assert!(not_run, "{first:?}");
            comes_to(Does::Wait);
            for caller in ["second", "third"] {
                let made = asks();
                assert!(matches!(made, Some(EnsureOutcome::UnderWay)), "{made:?}");
                let tried = firewall.comes(Duration::from_secs(5), |now| now.begun == 2);
                assert!(tried, "no try for the {caller}");
            }
            let beside = firewall.comes(Duration::from_millis(200), |now| now.begun > 2);
            assert!(!beside, "another one runs beside it");
            firewall.load_ends();
            assert_eq!(firewall.now().stored, [stored(OURS, "")]);
            assert_eq!(firewall.now().begun, 2);
        }

        /// A caller takes one answer and goes. What comes right behind it, here that the old
        /// rule's delete was refused, is in the log each time.
        #[test]
        fn what_no_caller_hears_is_in_the_log() {
            let _one = one();
            let log = roomler_log_capture::Captured::default();
            let subscriber = roomler_log_capture::fmt(log.clone()).finish();
            let _scope = roomler_log_capture::set_default(subscriber);
            for round in 1..=50 {
                let firewall = Firewall::with(&[stored(OLD, "")], &[Goes::Runs, Goes::Refused]);
                let long = Duration::from_secs(20);
                let made = firewall.asked(AskedBy::Overlay, Duration::from_millis(1), long);
                assert!(matches!(made, Some(EnsureOutcome::Installed)), "{made:?}");
                at_rest();
                let told = log.text().matches("Refused").count();
                assert_eq!(told, round, "the refusal is told nowhere");
            }
        }

        /// A worker may have no rights, and it asks again at its next adapter.
        #[test]
        fn a_refusal_ends_it_where_the_rights_may_be_missing() {
            let goes = [Goes::NotStarted, Goes::Refused];
            let firewall = Firewall::with(&[], &goes);
            let (waited, said) = firewall.tries(AskedBy::Overlay, |_, _| {});
            assert_eq!((waited, said), (pace(1), vec![false, false]));
            assert_eq!(firewall.now().begun, 2);
        }

        /// That ours stands and that the old one is gone are two questions: while the old
        /// one stays, its delete is tried again, and there is no second add.
        #[test]
        fn an_old_rule_that_stays_brings_no_second_add() {
            let goes = [vec![Goes::Runs], vec![Goes::Refused; 10]].concat();
            let firewall = Firewall::with(&[stored(OLD, "")], &goes);
            let (waited, said) = firewall.tries(AskedBy::Service, |now, _| {
                let ours = now.stored.iter().filter(|r| **r == stored(OURS, ""));
                assert_eq!(ours.count(), 1);
            });
            assert_eq!(waited, [pace(10), LATER.to_vec()].concat());
            assert_eq!(said, [vec![true], vec![false; 10]].concat());
            assert_eq!(firewall.now().ran, ["add", "delete"]);
            assert_eq!(firewall.now().stored, [stored(OURS, "")]);
        }

        /// A delete that nobody waits for takes the rule out after it stood: of a service
        /// that ended between its two calls, or of the version before an update.
        #[test]
        fn a_rule_that_goes_after_it_stood_is_made_again() {
            let took_out = |at: &'static [u64]| {
                move |now: &mut Rules, wait: u64| {
                    if at.contains(&wait) {
                        now.stored.clear();
                    }
                }
            };
            let right = [stored(OURS, "")];
            for (at, ran) in [
                // Right at each look: nothing runs and nothing is written.
                (&[][..], 0),
                (&[60][..], 1),
                (&[540][..], 1),
                // Something takes it out each time: that is not fought for ever.
                (&[60, 540][..], 2),
            ] {
                let firewall = Firewall::with(&right, &[]);
                let (waited, _) = firewall.tries(AskedBy::Service, took_out(at));
                assert_eq!(waited, LATER, "{at:?}");
                assert_eq!(firewall.now().ran, vec!["add"; ran], "{at:?}");
                assert_eq!(firewall.now().begun, ran, "{at:?}");
                assert_eq!(firewall.now().stored, right, "{at:?}");
            }
        }

        /// A store that cannot be read says nothing of the rule, so it is written anew,
        /// once: a later look would only take it out again.
        #[test]
        fn a_store_that_cannot_be_read_is_written_once() {
            let firewall = Firewall::with(&[stored(OURS, "")], &[]);
            firewall.now().unreadable = true;
            let (waited, said) = firewall.tries(AskedBy::Service, |_, _| {});
            assert_eq!((waited, said), (vec![], vec![true]));
            assert_eq!(firewall.now().ran, ["delete", "add"]);
            assert_eq!(firewall.now().stored, [stored(OURS, "")]);
            // Nor does a delete that found nothing keep the add back.
            let firewall = Firewall::with(&[], &[]);
            firewall.now().unreadable = true;
            firewall.tries(AskedBy::Service, |_, _| {});
            assert_eq!(firewall.now().stored, [stored(OURS, "")]);
        }
    }

    /// RAII wrapper so the HKEY is closed on every exit path.
    struct OpenKey(HKEY);
    impl Drop for OpenKey {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the handle came from RegOpenKeyExW and is closed once.
                unsafe { RegCloseKey(self.0) };
            }
        }
    }

    /// Read every rule in the local persistent store. Read-only; values
    /// that are not rule strings are skipped.
    pub fn read_local_store() -> std::io::Result<Vec<StoredRule>> {
        #[cfg(test)]
        if let Some(store) = crate::start::stand_in(&std::process::Command::new(THE_STORE)) {
            return store.map(|o| rules_of(&String::from_utf8_lossy(&o.stdout)));
        }
        let wpath: Vec<u16> = FIREWALL_RULES_SUBKEY
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut raw: HKEY = std::ptr::null_mut();
        // SAFETY: wpath is NUL-terminated and outlives the call; `raw` is a
        // valid out-pointer.
        let rc =
            unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, wpath.as_ptr(), 0, KEY_READ, &mut raw) };
        if rc != ERROR_SUCCESS || raw.is_null() {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
        let key = OpenKey(raw);

        let mut out = Vec::new();
        // A value name is at most 16 383 chars; rule strings are a few
        // hundred bytes, grown on ERROR_MORE_DATA.
        let mut name_buf = vec![0u16; 16_384];
        let mut data_buf = vec![0u8; 8 * 1024];
        let mut index = 0u32;
        loop {
            let mut name_len = name_buf.len() as u32;
            let mut data_len = data_buf.len() as u32;
            let mut value_type = 0u32;
            // SAFETY: every pointer is to a live buffer of the length passed
            // beside it (chars for the name, bytes for the data), per the
            // RegEnumValueW contract; lpReserved is null as required.
            let rc = unsafe {
                RegEnumValueW(
                    key.0,
                    index,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    std::ptr::null_mut(),
                    &mut value_type,
                    data_buf.as_mut_ptr(),
                    &mut data_len,
                )
            };
            if rc == ERROR_NO_MORE_ITEMS {
                break;
            }
            if rc == ERROR_MORE_DATA {
                // `data_len` now holds the required size. Grow and retry the
                // same index; a value nothing reasonable could hold is skipped.
                let need = (data_len as usize).max(data_buf.len() * 2);
                if need > 4 * 1024 * 1024 {
                    index += 1;
                    continue;
                }
                data_buf.resize(need, 0);
                continue;
            }
            if rc != ERROR_SUCCESS {
                return Err(std::io::Error::from_raw_os_error(rc as i32));
            }
            index += 1;
            if value_type != REG_SZ && value_type != REG_EXPAND_SZ {
                continue;
            }
            let id = String::from_utf16_lossy(&name_buf[..name_len as usize]);
            let wide: Vec<u16> = data_buf[..data_len as usize]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&w| w != 0)
                .collect();
            let value = String::from_utf16_lossy(&wide);
            if let Some(rule) = parse_stored_rule(&id, &value) {
                out.push(rule);
            }
        }
        Ok(out)
    }

    /// What [`remove_prompt_block_rules_for`] achieved.
    #[derive(Debug)]
    pub enum CleanupOutcome {
        /// The store holds no prompt-written inbound Block rule for this path.
        NothingToRemove,
        /// PowerShell returned success for these ids; `remaining` is how
        /// many matching rules a re-read of the store still saw (`None` if
        /// the re-read failed).
        Removed {
            ids: Vec<String>,
            remaining: Option<usize>,
        },
        /// PowerShell ran and refused.
        RemoveFailed {
            ids: Vec<String>,
            status: Option<i32>,
            stderr: String,
        },
        /// PowerShell could not be run, or did not answer within the deadline.
        Failed { ids: Vec<String>, error: RunError },
        /// The store could not be read — nothing was attempted.
        StoreUnreadable(std::io::Error),
    }

    /// Remove every **prompt-written** inbound Block rule whose program is
    /// exactly `exe` ([`prompt_block_rules_for_program`] is the whole
    /// decision — a deliberate Block is never selected), by store id, through
    /// the firewall service. One bounded PowerShell spawn, and only when there
    /// is something to remove — the steady state costs a registry read.
    pub fn remove_prompt_block_rules_for(exe: &Path, timeout: Duration) -> CleanupOutcome {
        let store = match read_local_store() {
            Ok(s) => s,
            Err(e) => return CleanupOutcome::StoreUnreadable(e),
        };
        let exe_str = exe.to_string_lossy();
        let ids: Vec<String> = prompt_block_rules_for_program(&store, &exe_str)
            .into_iter()
            .map(|r| r.id.clone())
            .collect();
        if ids.is_empty() {
            return CleanupOutcome::NothingToRemove;
        }
        let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        match run_bounded("powershell", &powershell_remove_args(&id_refs), timeout) {
            Ok(o) if o.status.success() => {
                let remaining = read_local_store()
                    .ok()
                    .map(|s| prompt_block_rules_for_program(&s, &exe_str).len());
                CleanupOutcome::Removed { ids, remaining }
            }
            Ok(o) => CleanupOutcome::RemoveFailed {
                ids,
                status: o.status.code(),
                stderr: output_text(&o),
            },
            Err(error) => CleanupOutcome::Failed { ids, error },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// The value strings the local store holds, verbatim in shape
    /// ([MS-FASP] rule-string grammar: a `vMAJOR.MINOR` token, then
    /// `Key=Value` tokens, `|`-separated, trailing `|`). Ids are the value
    /// NAMES — what PowerShell calls `Name`, distinct from the display name.
    const OUR_EXE: &str = r"C:\Program Files\Roomler\roomlerd.exe";

    /// The two Block rules a fresh 0.4.104 attended guest held while its
    /// prompt was up (#1712 review, field-read): ids and program spelled
    /// exactly as the store had them — the prompt lower-cases the path in
    /// both the id and `App=`.
    fn prompt_block(proto: u32) -> StoredRule {
        let (tag, guid) = if proto == 6 {
            ("TCP", "C7351DFF-C214-482C-83AB-2C48537B62E8")
        } else {
            ("UDP", "9A4DA9F2-F9BF-4137-913A-0165EF107A8F")
        };
        let id = format!("{tag} Query User{{{guid}}}C:\\program files\\roomler\\roomlerd.exe");
        let value = format!(
            "v2.33|Action=Block|Active=TRUE|Dir=In|Protocol={proto}|Profile=Public|App=C:\\program files\\roomler\\roomlerd.exe|Name=Roomler Daemon|Desc=Roomler Daemon|Defer=User|"
        );
        parse_stored_rule(&id, &value).expect("fixture parses")
    }

    /// Our own rule as netsh wrote it on the same guest: a `{GUID}` id, the
    /// display name, no `Profile=` token (= all profiles).
    fn our_allow() -> StoredRule {
        parse_stored_rule(
            "{F5EF881B-E1FF-4064-8704-30B2B9E8FDC4}",
            &format!(
                "v2.33|Action=Allow|Active=TRUE|Dir=In|Protocol=17|App={OUR_EXE}|Name=Roomler UDP-In (roomlerd)|Desc=|EmbedCtxt=|"
            ),
        )
        .expect("fixture parses")
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    // ── the rule ────────────────────────────────────────────────────────

    #[test]
    fn rule_name_carries_the_exe_stem_and_the_program_is_the_full_path() {
        let r = UdpInAllowRule::for_exe(Path::new(OUR_EXE));
        assert_eq!(r.name, "Roomler UDP-In (roomlerd)");
        assert_eq!(r.program, OUR_EXE);
        // The tunnel client gets its own rule — the two never fight.
        let c = UdpInAllowRule::for_exe(Path::new(r"C:\Tools\roomler.exe"));
        assert_eq!(c.name, "Roomler UDP-In (roomler)");
    }

    /// The rule's stem comes from the text of the path, so the Ubuntu CI lane
    /// — where `Path::file_stem` would read `C:\…\roomlerd` as one component
    /// — names the rule exactly as a Windows host does. (The first CI run of
    /// #1712 caught precisely that.)
    #[test]
    fn rule_stem_is_derived_from_the_text_so_a_windows_path_reads_the_same_everywhere() {
        assert_eq!(
            windows_file_stem(r"C:\Program Files\Roomler\roomlerd.exe"),
            Some("roomlerd")
        );
        assert_eq!(windows_file_stem("C:/Tools/roomler.exe"), Some("roomler"));
        assert_eq!(windows_file_stem("roomlerd.exe"), Some("roomlerd"));
        assert_eq!(windows_file_stem(r"C:\x\noext"), Some("noext"));
        assert_eq!(windows_file_stem(r"C:\x\.hidden"), Some(".hidden"));
        assert_eq!(windows_file_stem(r"C:\x\a.b.exe"), Some("a.b"));
        assert_eq!(windows_file_stem(r"C:\x\"), None);
        assert_eq!(windows_file_stem(""), None);
        assert_eq!(
            UdpInAllowRule::for_exe(Path::new(r"C:\x\")).name,
            "Roomler UDP-In (roomler)"
        );
    }

    /// The exact netsh argument lists `overlay::tun` has shipped since P9 —
    /// the extraction must not change one token, because the field notes and
    /// the measured guest both name this rule shape.
    #[test]
    fn netsh_argument_lists_are_the_historical_ones() {
        let r = UdpInAllowRule::for_exe(Path::new(OUR_EXE));
        assert_eq!(
            r.netsh_delete_args(),
            [
                "advfirewall",
                "firewall",
                "delete",
                "rule",
                "name=Roomler UDP-In (roomlerd)"
            ]
        );
        assert_eq!(
            r.netsh_add_args(),
            [
                "advfirewall",
                "firewall",
                "add",
                "rule",
                "name=Roomler UDP-In (roomlerd)",
                "dir=in",
                "action=allow",
                "protocol=udp",
                &format!("program={OUR_EXE}"),
            ]
        );
    }

    // ── the store parser ─────────────────────────────────────────────────

    #[test]
    fn store_parser_reads_a_prompt_written_block_rule() {
        let r = prompt_block(17);
        assert!(r.id.starts_with("UDP Query User{"));
        assert_eq!(r.display_name.as_deref(), Some("Roomler Daemon"));
        assert_eq!(r.direction, Some(Direction::In));
        assert_eq!(r.action, Some(Action::Block));
        assert_eq!(r.protocol, Some(17));
        assert_eq!(r.active, Some(true));
        assert_eq!(r.profiles, ["Public"]);
        assert_eq!(
            r.program.as_deref(),
            Some(r"C:\program files\roomler\roomlerd.exe")
        );
        // Every key, in order — the strict "is this exactly ours" check reads it.
        assert_eq!(
            r.keys,
            [
                "Action", "Active", "Dir", "Protocol", "Profile", "App", "Name", "Desc", "Defer"
            ]
        );
    }

    #[test]
    fn store_parser_tolerates_unknown_tokens_and_rejects_non_rule_values() {
        // Additive format: a newer Windows adds tokens we have never seen.
        let r = parse_stored_rule(
            "{x}",
            "v2.40|Action=Allow|Dir=Out|Platform=2:6:2|LUAuth=whatever=with=equals|App=%SystemRoot%\\x.exe|",
        )
        .expect("parses");
        assert_eq!(r.direction, Some(Direction::Out));
        assert_eq!(r.action, Some(Action::Allow));
        assert_eq!(r.program.as_deref(), Some("%SystemRoot%\\x.exe"));
        assert_eq!(r.protocol, None);
        // Not a rule string at all (no version token) → None, never a guess.
        assert!(parse_stored_rule("{x}", "Action=Block|Dir=In|").is_none());
        assert!(parse_stored_rule("{x}", "").is_none());
        // Unrecognised enum values stay None rather than defaulting.
        let odd = parse_stored_rule("{x}", "v2.33|Action=Bypass|Dir=Sideways|Active=maybe|")
            .expect("parses");
        assert_eq!(odd.action, None);
        assert_eq!(odd.direction, None);
        assert_eq!(odd.active, None);
    }

    // ── path normalisation ───────────────────────────────────────────────

    #[test]
    fn program_paths_compare_case_insensitively_after_normalisation() {
        let lookup = |k: &str| match k.to_ascii_lowercase().as_str() {
            "programfiles" => Some(r"C:\Program Files".to_string()),
            _ => None,
        };
        let want = normalize_program_path_with(OUR_EXE, lookup);
        for raw in [
            r"C:\program files\roomler\roomlerd.exe",
            r#""C:\Program Files\Roomler\roomlerd.exe""#,
            r"  C:\Program Files\Roomler\roomlerd.exe  ",
            r"C:/Program Files/Roomler/roomlerd.exe",
            r"\\?\C:\Program Files\Roomler\roomlerd.exe",
            r"%ProgramFiles%\Roomler\roomlerd.exe",
            r"%PROGRAMFILES%\Roomler\roomlerd.exe",
        ] {
            assert_eq!(normalize_program_path_with(raw, lookup), want, "{raw:?}");
        }
        // An unknown %VAR% is left alone (and therefore never equal to ours).
        assert_ne!(
            normalize_program_path_with(r"%NoSuchVar%\Roomler\roomlerd.exe", lookup),
            want
        );
        // A different directory is a different program, whatever the file name.
        assert_ne!(
            normalize_program_path_with(r"C:\Users\x\Downloads\roomlerd.exe", lookup),
            want
        );
    }

    // ── the cleanup predicate ────────────────────────────────────────────

    /// The prompt's id signature, and only that: case-sensitive, both
    /// protocols, nothing that merely mentions the words.
    #[test]
    fn prompt_written_ids_are_recognised_by_their_exact_prefix() {
        for id in [
            "TCP Query User{C7351DFF-C214-482C-83AB-2C48537B62E8}C:\\program files\\roomler\\roomlerd.exe",
            "UDP Query User{9A4DA9F2-F9BF-4137-913A-0165EF107A8F}C:\\program files\\roomler\\roomlerd.exe",
            "TCP Query User{",
        ] {
            assert!(is_prompt_written_id(id), "{id:?}");
        }
        for id in [
            "{8C1F3A5B-2D4E-4F60-9A7B-1C2D3E4F5A6B}", // netsh / wf.msc
            "Block roomler",                          // New-NetFirewallRule -Name
            "tcp query user{1}x",                     // wrong case
            "TCP Query User 1",                       // no brace
            " TCP Query User{1}",                     // not a prefix
            "ICMP Query User{1}",
            "",
        ] {
            assert!(!is_prompt_written_id(id), "{id:?}");
        }
    }

    /// The whole decision, against a store that holds everything the
    /// predicate must NOT touch next to the rules it must. Every row that is
    /// a Block for our exact path but NOT prompt-written is the tampering
    /// case the id condition exists for.
    #[test]
    fn cleanup_selects_only_prompt_written_inbound_blocks_for_our_exact_path() {
        let other_exe_same_name = parse_stored_rule(
            "TCP Query User{1}C:\\users\\x\\downloads\\roomlerd.exe",
            "v2.33|Action=Block|Active=TRUE|Dir=In|Protocol=6|App=C:\\users\\x\\downloads\\roomlerd.exe|Name=Roomler Daemon|",
        )
        .unwrap();
        let other_program_our_display_name = parse_stored_rule(
            "{2}",
            "v2.33|Action=Block|Active=TRUE|Dir=In|Protocol=17|App=C:\\other\\thing.exe|Name=Roomler Daemon|",
        )
        .unwrap();
        let outbound_block_ours = parse_stored_rule(
            "UDP Query User{3}C:\\program files\\roomler\\roomlerd.exe",
            &format!("v2.33|Action=Block|Active=TRUE|Dir=Out|Protocol=17|App={OUR_EXE}|Name=x|"),
        )
        .unwrap();
        let block_without_program = parse_stored_rule(
            "UDP Query User{4}",
            "v2.33|Action=Block|Active=TRUE|Dir=In|Protocol=17|LPort=5000|Name=Roomler Daemon|",
        )
        .unwrap();
        let block_missing_action = parse_stored_rule(
            "UDP Query User{5}C:\\program files\\roomler\\roomlerd.exe",
            &format!("v2.33|Active=TRUE|Dir=In|Protocol=17|App={OUR_EXE}|Name=x|"),
        )
        .unwrap();
        // The prompt's own Allow pair — someone clicked Allow. Never touched.
        let prompt_allow_ours_udp = parse_stored_rule(
            "UDP Query User{6}C:\\program files\\roomler\\roomlerd.exe",
            "v2.33|Action=Allow|Active=TRUE|Dir=In|Protocol=17|Profile=Private|App=C:\\program files\\roomler\\roomlerd.exe|Name=Roomler Daemon|",
        )
        .unwrap();
        let prompt_allow_ours_tcp = parse_stored_rule(
            "TCP Query User{6}C:\\program files\\roomler\\roomlerd.exe",
            "v2.33|Action=Allow|Active=TRUE|Dir=In|Protocol=6|Profile=Private|App=C:\\program files\\roomler\\roomlerd.exe|Name=Roomler Daemon|",
        )
        .unwrap();
        // A prompt-written Block an admin later disabled: still the prompt's.
        let disabled_prompt_block_ours = parse_stored_rule(
            "UDP Query User{7}C:\\program files\\roomler\\roomlerd.exe",
            "v2.33|Action=Block|Active=FALSE|Dir=In|Protocol=17|Profile=Public|App=C:\\program files\\roomler\\roomlerd.exe|Name=Roomler Daemon|",
        )
        .unwrap();
        // Synthetic: a prompt-shaped id whose path uses the %VAR% spelling,
        // to lock normalisation under the full predicate.
        let env_form_prompt_block_ours = parse_stored_rule(
            "TCP Query User{8}C:\\program files\\roomler\\roomlerd.exe",
            "v2.33|Action=Block|Active=TRUE|Dir=In|Protocol=6|App=%ProgramFiles%\\Roomler\\roomlerd.exe|Name=Roomler Daemon|",
        )
        .unwrap();
        // DELIBERATE Blocks for our exact program — an administrator's
        // decision, in every id shape the tools produce. Never selected.
        let deliberate_block_netsh = parse_stored_rule(
            "{8C1F3A5B-2D4E-4F60-9A7B-1C2D3E4F5A6B}",
            &format!("v2.33|Action=Block|Active=TRUE|Dir=In|App={OUR_EXE}|Name=Block roomler|"),
        )
        .unwrap();
        let deliberate_block_powershell = parse_stored_rule(
            "Block roomler",
            &format!(
                "v2.33|Action=Block|Active=TRUE|Dir=In|Protocol=17|App={OUR_EXE}|Name=Block roomler|Desc=security team|"
            ),
        )
        .unwrap();
        let deliberate_block_lowercase_lookalike = parse_stored_rule(
            "udp query user{9}c:\\program files\\roomler\\roomlerd.exe",
            &format!("v2.33|Action=Block|Active=TRUE|Dir=In|Protocol=17|App={OUR_EXE}|Name=Roomler Daemon|"),
        )
        .unwrap();

        let store = vec![
            our_allow(),
            prompt_block(6),
            other_exe_same_name,
            deliberate_block_netsh,
            prompt_block(17),
            other_program_our_display_name,
            outbound_block_ours,
            block_without_program,
            deliberate_block_powershell,
            block_missing_action,
            prompt_allow_ours_udp,
            prompt_allow_ours_tcp,
            disabled_prompt_block_ours,
            env_form_prompt_block_ours,
            deliberate_block_lowercase_lookalike,
        ];
        let lookup = |k: &str| {
            (k.eq_ignore_ascii_case("ProgramFiles")).then(|| r"C:\Program Files".to_string())
        };
        let picked: Vec<&str> = prompt_block_rules_for_program_with(&store, OUR_EXE, lookup)
            .into_iter()
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(
            picked,
            [
                "TCP Query User{C7351DFF-C214-482C-83AB-2C48537B62E8}C:\\program files\\roomler\\roomlerd.exe",
                "UDP Query User{9A4DA9F2-F9BF-4137-913A-0165EF107A8F}C:\\program files\\roomler\\roomlerd.exe",
                // A disabled prompt Block for our path is still the prompt's.
                "UDP Query User{7}C:\\program files\\roomler\\roomlerd.exe",
                // An env-var spelling of our path IS our path.
                "TCP Query User{8}C:\\program files\\roomler\\roomlerd.exe",
            ]
        );
        // And with nothing of the prompt's in the store, nothing is picked.
        let picked = prompt_block_rules_for_program_with(&store[..1], OUR_EXE, lookup);
        assert!(picked.is_empty());
    }

    /// The store of a fresh 0.4.104 attended guest, read in the field while
    /// its prompt was up (#1712 review): exactly three rules named
    /// `roomlerd.exe`. Both decisions this module makes, against that store
    /// verbatim — the cleanup takes the prompt's two Blocks and nothing else,
    /// and the self-heal sees our netsh-written Allow as current.
    #[test]
    fn field_guest_store_from_1698_drives_both_decisions() {
        let store = [
            parse_stored_rule(
                "TCP Query User{C7351DFF-C214-482C-83AB-2C48537B62E8}C:\\program files\\roomler\\roomlerd.exe",
                "v2.33|Action=Block|Active=TRUE|Dir=In|Protocol=6|Profile=Public|App=C:\\program files\\roomler\\roomlerd.exe|Name=Roomler Daemon|Desc=Roomler Daemon|Defer=User|",
            )
            .unwrap(),
            parse_stored_rule(
                "UDP Query User{9A4DA9F2-F9BF-4137-913A-0165EF107A8F}C:\\program files\\roomler\\roomlerd.exe",
                "v2.33|Action=Block|Active=TRUE|Dir=In|Protocol=17|Profile=Public|App=C:\\program files\\roomler\\roomlerd.exe|Name=Roomler Daemon|Desc=Roomler Daemon|Defer=User|",
            )
            .unwrap(),
            parse_stored_rule(
                "{F5EF881B-E1FF-4064-8704-30B2B9E8FDC4}",
                &format!(
                    "v2.33|Action=Allow|Active=TRUE|Dir=In|Protocol=17|App={OUR_EXE}|Name=Roomler UDP-In (roomlerd)|"
                ),
            )
            .unwrap(),
        ];
        // The id signature separates the prompt's rules from ours.
        assert!(is_prompt_written_id(&store[0].id));
        assert!(is_prompt_written_id(&store[1].id));
        assert!(!is_prompt_written_id(&store[2].id));
        // The cleanup: the prompt's two Blocks, by id, nothing else — even
        // though their `App=` is lower-cased and ours is not.
        let picked: Vec<&str> = prompt_block_rules_for_program_with(&store, OUR_EXE, no_env)
            .into_iter()
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(
            picked,
            [
                "TCP Query User{C7351DFF-C214-482C-83AB-2C48537B62E8}C:\\program files\\roomler\\roomlerd.exe",
                "UDP Query User{9A4DA9F2-F9BF-4137-913A-0165EF107A8F}C:\\program files\\roomler\\roomlerd.exe",
            ]
        );
        // The self-heal: our Allow is present once, unrestricted, current.
        let rule = UdpInAllowRule::for_exe(Path::new(OUR_EXE));
        assert_eq!(calls_due_with(Some(&store), &rule, no_env), []);
        // And after the cleanup has run (the two Blocks gone), still current,
        // and nothing left to remove.
        assert_eq!(calls_due_with(Some(&store[2..]), &rule, no_env), []);
        assert!(prompt_block_rules_for_program_with(&store[2..], OUR_EXE, no_env).is_empty());
    }

    // ── the PowerShell removal ───────────────────────────────────────────

    #[test]
    fn removal_targets_the_store_id_and_escapes_the_powershell_literal() {
        let ids = [
            "UDP Query User{5B2C}C:\\program files\\roomler\\roomlerd.exe",
            // Everything PowerShell would otherwise interpret: the string
            // quote, and the four wildcard characters plus their escape.
            "odd 'name' [1] *?`x",
        ];
        let args = powershell_remove_args(&ids);
        assert_eq!(&args[..3], ["-NoProfile", "-NonInteractive", "-Command"]);
        assert_eq!(args.len(), 4);
        let cmd = &args[3];
        assert!(cmd.starts_with("Remove-NetFirewallRule "), "{cmd}");
        assert!(cmd.contains("-PolicyStore PersistentStore"), "{cmd}");
        assert!(cmd.contains("-ErrorAction Stop"), "{cmd}");
        // By id (`-Name`), never by display name.
        assert!(!cmd.contains("DisplayName"), "{cmd}");
        assert!(
            cmd.contains(
                "-Name @('UDP Query User{5B2C}C:\\program files\\roomler\\roomlerd.exe','odd ''name'' `[1`] `*`?``x')"
            ),
            "{cmd}"
        );
    }

    // ── what is left to do ──────────────────────────────────────────────

    /// Each store and the calls it asks for. Only what no other call can take out costs a
    /// delete of every rule of our name (#5584).
    #[test]
    fn what_is_due_is_read_from_the_store() {
        use Call::{Add, DeleteAll, DeleteOther};
        let rule = UdpInAllowRule::for_exe(Path::new(OUR_EXE));
        let stored = |fields: &str| {
            let text = format!("v2.33|{fields}|Name=Roomler UDP-In (roomlerd)|");
            parse_stored_rule("{a}", &text).expect("fixture parses")
        };
        // As `netsh` wrote it, with `from` changed to `to`.
        let edited = |from: &str, to: &str| {
            let ours = format!("Action=Allow|Active=TRUE|Dir=In|Protocol=17|App={OUR_EXE}");
            assert!(ours.contains(from), "{from}");
            stored(&ours.replace(from, to))
        };
        let (old, older) = (r"D:\old\roomlerd.exe", r"%ProgramFiles%\Older\roomlerd.exe");
        let at = |program: &str| edited(OUR_EXE, program);
        let other = |program: &str| DeleteOther(program.to_string());
        let anew = [DeleteAll, Add];
        let env = |k: &str| {
            k.eq_ignore_ascii_case("ProgramFiles")
                .then(|| r"C:\Program Files".to_string())
        };
        let due = |store: &[StoredRule]| calls_due_with(Some(store), &rule, env);

        // It stands: once, for every profile by name, in another spelling, and twice.
        let profiles = "Protocol=17|Profile=Domain|Profile=Private|Profile=Public";
        assert_eq!(due(&[our_allow(), prompt_block(6)]), []);
        assert_eq!(due(&[edited("Protocol=17", profiles)]), []);
        assert_eq!(due(&[at(r"%ProgramFiles%\roomler\ROOMLERD.exe")]), []);
        assert_eq!(due(&[our_allow(), our_allow()]), []);

        // There is none, so there is nothing to delete.
        assert_eq!(due(&[]), [Add]);
        assert_eq!(due(&[prompt_block(6), prompt_block(17)]), [Add]);

        // One for a former folder goes by that folder, as the store spells it.
        assert_eq!(due(&[at(old)]), [Add, other(old)]);
        assert_eq!(due(&[our_allow(), at(old)]), [other(old)]);
        let both = [Add, other(old), other(older)];
        assert_eq!(due(&[at(old), at(older), at(old)]), both);

        // Ours, and no longer as it was written.
        for changed in [
            edited("Active=TRUE", "Active=FALSE"),
            edited("Protocol=17", "Protocol=17|Profile=Private"),
            edited("Protocol=17", "Protocol=17|LPort=41641"),
            edited("Protocol=17", "Protocol=6"),
            stored("Action=Allow|Active=TRUE|Dir=In|Protocol=17"),
        ] {
            assert_eq!(due(std::slice::from_ref(&changed)), anew, "{changed:?}");
            assert_eq!(due(&[our_allow(), at(old), changed]), anew);
        }
        assert_eq!(calls_due_with(None, &rule, env), anew);
    }

    /// Read-only smoke against the LIVE store of the Windows box running the
    /// tests: the registry walk and the parser against real data, and the
    /// verdicts the two production callers would reach for `roomlerd.exe`
    /// there. Adds nothing, removes nothing. Ignored because it reads machine
    /// state; run by hand with `--ignored --nocapture` on a Windows dev box.
    #[cfg(windows)]
    #[test]
    #[ignore = "reads the live firewall rule store; run by hand on a Windows box"]
    fn live_store_smoke_read_only() {
        let store = read_local_store().expect("the local store is readable");
        let inbound_blocks_with_program = store
            .iter()
            .filter(|r| {
                r.direction == Some(Direction::In)
                    && r.action == Some(Action::Block)
                    && r.program.is_some()
            })
            .count();
        println!(
            "store: {} rules; {} inbound Block rules carry a program",
            store.len(),
            inbound_blocks_with_program
        );
        for exe in [
            r"C:\Program Files\Roomler\roomlerd.exe",
            r"C:\Program Files\Roomler\roomler.exe",
        ] {
            let rule = UdpInAllowRule::for_exe(Path::new(exe));
            let named: Vec<_> = store
                .iter()
                .filter(|r| r.display_name.as_deref() == Some(rule.name.as_str()))
                .collect();
            println!(
                "{}: {} rule(s) named {:?}; due={:?}; prompt-written inbound Block rules for this path: {:?}",
                exe,
                named.len(),
                rule.name,
                calls_due(Some(&store), &rule),
                prompt_block_rules_for_program(&store, exe)
                    .iter()
                    .map(|r| (&r.id, &r.display_name, r.protocol))
                    .collect::<Vec<_>>()
            );
            for r in named {
                println!("  {:?}", r);
            }
        }
        // Every parsed rule has an id and a version-led string parsed into
        // at least one key; the store is never empty on a Windows box.
        assert!(!store.is_empty());
        assert!(store.iter().all(|r| !r.id.is_empty() && !r.keys.is_empty()));
    }

    /// P9 — the net-hygiene kill-switch parse (moved here from
    /// `overlay::tun`, where it ran only on Windows): only an explicit falsy
    /// value disables; unset / anything else keeps the default ON.
    #[test]
    fn hygiene_kill_switch_parse() {
        assert!(!hygiene_disabled(None));
        assert!(!hygiene_disabled(Some("1")));
        assert!(!hygiene_disabled(Some("weird")));
        assert!(hygiene_disabled(Some("0")));
        assert!(hygiene_disabled(Some(" FALSE ")));
        assert!(hygiene_disabled(Some("no")));
        assert!(hygiene_disabled(Some("off")));
    }
}
