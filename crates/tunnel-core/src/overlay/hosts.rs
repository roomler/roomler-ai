// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! FR-72 P6 — the last rung of the MagicDNS ladder.
//!
//! The preferred path is the OS split-DNS steer (`dns::configure_os`): dynamic,
//! whole-zone, nothing written to disk. On some managed hosts it cannot work at
//! all — a corporate DNS-enforcement layer intercepts the machine's own DNS
//! egress and refuses queries to any non-approved resolver, **including the
//! host's own overlay address**. Field-measured: the same resolver, at the same
//! moment, answers a peer correctly and refuses its own host with `REFUSED`
//! (RA=0, which our resolver never emits — `dns.rs` always sets RA=1).
//!
//! The hosts file is not on the DNS path at all, which is exactly why it
//! survives that. This module owns a **delimited block** in it, so the file's
//! other lines — a corporate VPN's, an operator's — are preserved byte for byte.
//!
//! ⚠️ **FQDNs only, never bare labels.** Writing `mars` into a corporate
//! machine's hosts file would shadow a real internal host; only
//! `mars.<magic domain>` is ever written.
//!
//! ⚠️ **A stale entry is the hazard**, not the write. Overlay addresses are
//! recycled, so a line left behind by a hard exit can silently send traffic to
//! a different machine — the same class of bug as pooling an overlay address
//! before its tombstone. The block is therefore cleared when the ladder climbs
//! back to DNS, cleared on runtime teardown, and cleared at runtime start
//! before anything else (the boot reconciler: whatever a previous process left
//! is not trusted, it is removed and re-derived).

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};

/// Markers delimiting the block this module owns. Anything between them is
/// ours to rewrite; anything outside is never touched.
const BEGIN: &str = "# BEGIN roomler magicdns (managed — edits here are overwritten)";
const END: &str = "# END roomler magicdns";

/// The ASCII before and after the dash of [`BEGIN`], which is how the line is
/// known: an editor that saves the file in another code page changes the dash,
/// and a block missed for that would leave its entries in the file.
const BEGIN_HEAD: &str = "# BEGIN roomler magicdns (managed ";
const BEGIN_TAIL: &str = " edits here are overwritten)";

/// Inside the block, where the file's last line had no line end: the one
/// before [`BEGIN`] is ours too, and goes with the block.
const NO_LAST_LINE_END: &str = "# the line above this block had no line end";

const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";

/// One name's addresses. `v6` is `None` when AAAA answers are switched off.
pub type Entry = (String, Ipv4Addr, Option<Ipv6Addr>);

/// The OS hosts file.
pub fn hosts_path() -> PathBuf {
    #[cfg(windows)]
    {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        PathBuf::from(root).join(r"System32\drivers\etc\hosts")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/etc/hosts")
    }
}

/// Render the managed block for `entries` (already sorted by the caller).
fn render(entries: &[Entry], nl: &str, no_last_line_end: bool) -> String {
    let mut out = format!("{BEGIN}{nl}");
    if no_last_line_end {
        out.push_str(&format!("{NO_LAST_LINE_END}{nl}"));
    }
    for (name, v4, v6) in entries {
        out.push_str(&format!("{v4} {name}{nl}"));
        if let Some(v6) = v6 {
            out.push_str(&format!("{v6} {name}{nl}"));
        }
    }
    out.push_str(&format!("{END}{nl}"));
    out
}

/// A hosts file taken apart: the bytes around our block, and what the block
/// said of itself.
#[derive(Default)]
struct Parts {
    before: Vec<u8>,
    after: Vec<u8>,
    /// The line end of our BEGIN line; `None` where there is no block.
    block_nl: Option<&'static str>,
    /// The block carries [`NO_LAST_LINE_END`].
    no_last_line_end: bool,
}

/// Take our block out of `original`. Every other line is copied as it is, its
/// own line end included. An unterminated block (a previous process killed
/// mid-write) is dropped to the end, which is the safe reading: a half-written
/// block must never be left behind as live entries. An END with no BEGIN is
/// ours as well, and only that line goes.
fn take_apart(original: &[u8]) -> Parts {
    let mut parts = Parts::default();
    // The mark is no part of the first line, which may be ours.
    let text = match original.strip_prefix(UTF8_BOM) {
        Some(text) => {
            parts.before.extend_from_slice(UTF8_BOM);
            text
        }
        None => original,
    };
    let (mut inside, mut blocks) = (false, 0);
    for line in text.split_inclusive(|b| *b == b'\n') {
        let words = line.trim_ascii();
        if words.starts_with(BEGIN_HEAD.as_bytes()) && words.ends_with(BEGIN_TAIL.as_bytes()) {
            inside = true;
            blocks += 1;
            if blocks == 1 {
                parts.block_nl = ["\r\n", "\n"]
                    .into_iter()
                    .find(|nl| line.ends_with(nl.as_bytes()));
            }
        } else if words == END.as_bytes() {
            inside = false;
        } else if inside {
            parts.no_last_line_end |= blocks == 1 && words == NO_LAST_LINE_END.as_bytes();
        } else if blocks == 0 {
            parts.before.extend_from_slice(line);
        } else {
            parts.after.extend_from_slice(line);
        }
    }
    parts
}

/// The file `original` becomes with `entries` as its managed block; an empty
/// slice removes the block. Every byte outside the block stays as it is: other
/// code pages, mixed line ends, a missing last line end. The block is brought
/// up to date where it stands, and a new one goes to the end.
///
/// An error for a file our entries would spoil.
fn with_block(original: &[u8], entries: &[Entry]) -> io::Result<Vec<u8>> {
    refuse_utf16(original)?;
    let Parts {
        before: mut next,
        after,
        block_nl,
        mut no_last_line_end,
    } = take_apart(original);

    // A new block takes the file's own line ends rather than the platform's: a
    // Windows hosts file is CRLF, but an operator's editor may have left LF.
    let nl = block_nl.unwrap_or(if original.windows(2).any(|w| w == b"\r\n") {
        "\r\n"
    } else {
        "\n"
    });

    if !entries.is_empty() {
        if !(next.is_empty() || next == UTF8_BOM || next.ends_with(b"\n")) {
            next.extend_from_slice(nl.as_bytes());
            no_last_line_end = true;
        }
        next.extend_from_slice(render(entries, nl, no_last_line_end).as_bytes());
    } else if no_last_line_end && after.is_empty() && next.ends_with(nl.as_bytes()) {
        // Give the last line back without the line end we put there. With a
        // line below the block it stays, to keep the two apart.
        next.truncate(next.len() - nl.len());
    }
    next.extend_from_slice(&after);
    Ok(next)
}

/// Our entries are ASCII. In a file whose byte-order mark says UTF-16 they would
/// be garbage to the editor that saved it, and spoil the rest.
fn refuse_utf16(original: &[u8]) -> io::Result<()> {
    let unit: fn(u8) -> [u8; 2] = match original {
        [0xff, 0xfe, ..] => |b| [b, 0],
        [0xfe, 0xff, ..] => |b| [0, b],
        _ => return Ok(()),
    };
    let begin: Vec<u8> = BEGIN_HEAD.bytes().flat_map(unit).collect();
    let left = if original.windows(begin.len()).any(|w| w == begin) {
        " (our managed block is still in it)"
    } else {
        ""
    };
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("it is UTF-16 text{left}: save it as UTF-8 without a byte-order mark"),
    ))
}

/// Bring the managed block of the hosts file at `path` in step with `entries`;
/// an empty slice removes it.
///
/// Returns `Ok(true)` when the file was actually rewritten — the caller uses
/// that to keep a periodic reconcile from touching a system file every tick.
///
/// ⚠️ Only a file that is not there counts as empty (it is always present on
/// Windows, and effectively always on Unix). Any other read that fails writes
/// nothing: taken as empty, the file came back without its other lines (#5242).
fn write_block(path: &Path, entries: &[Entry]) -> io::Result<bool> {
    let because = |what: &str, e: io::Error| io::Error::new(e.kind(), format!("{what}: {e}"));
    let original = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(because("it could not be read, so nothing was written", e)),
    };
    let next = with_block(&original, entries)?;
    if next == original {
        return Ok(false);
    }
    write_atomic(path, &next).map_err(|e| because("it could not be written", e))?;
    Ok(true)
}

/// Write via a sibling temp file + rename, so a crash mid-write cannot leave
/// the system's hosts file truncated.
///
/// ⚠️ Falls back to a direct write when the rename fails: on Windows an AV or
/// backup agent can hold a transient handle on `etc\hosts`, and refusing to
/// write at all would mean the fallback silently stops working on exactly the
/// managed hosts it exists for. The direct write is the lesser risk — the file
/// is small and written in one call.
fn write_atomic(path: &Path, content: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("roomler-tmp");
    match std::fs::write(&tmp, content).and_then(|()| std::fs::rename(&tmp, path)) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            tracing::debug!(%e, "magicdns hosts: atomic replace failed, writing in place");
            std::fs::write(path, content)
        }
    }
}

/// What one tick does to the hosts file, decided apart from the file.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    /// Leave the file alone.
    Hold,
    /// Write the block, or bring it in step with the netmap.
    Write,
    /// Remove the block, if there is one.
    Clear(&'static str),
}

/// #1363 — the ladder's decision for one tick. Each NEW reading (by its
/// `seq`) moves the rung once; between readings a wanted block is only kept
/// in step with the netmap, so a peer that joined or changed address is never
/// missing from it. Any answer is the DNS rung, this node's resolver or not:
/// names resolve, which is all the rung is for (the status is stricter).
fn step(enabled: bool, wanted: bool, seen: &mut u64, reading: &super::dns_probe::Reading) -> Step {
    if !enabled {
        return Step::Clear("switch off");
    }
    if reading.seq == 0 || reading.seq == *seen {
        return if wanted { Step::Write } else { Step::Hold };
    }
    *seen = reading.seq;
    if reading.outcome.dns_resolves() {
        // Never ratchet: DNS works, so give the file back.
        Step::Clear("the OS DNS path reaches the resolver again")
    } else {
        Step::Write
    }
}

/// What the hosts file holds of ours, by the last pass over it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ours {
    /// The last pass left no block in it.
    Gone,
    /// The last pass left our block in it, in step with the netmap.
    There,
    /// The last pass failed, so a block may be in it or not. Nothing is
    /// claimed for it, and the next tick tries again.
    Unknown,
}

/// The MagicDNS resolution ladder: prefer the OS DNS steer, fall back to the
/// hosts file, and **climb back** as soon as DNS works again.
///
/// The rung is chosen by measurement, never assumed — the same rule the carrier
/// cascade follows. The measurement is [`dns::PROBE_LABEL`], a name only an
/// overlay resolver answers, resolved through the OS: it succeeds exactly when
/// the OS DNS path reaches one.
///
/// #1363 — the lookup is no longer the ladder's own: one probe task
/// ([`super::dns_probe::OsProbe`]) makes it once a minute, off the runtime
/// loop, and the status reads the same reading. The ladder acts on each new
/// reading once ([`step`]).
///
/// #5242 — the rung the readings chose and what the file holds are two facts:
/// a pass over the file can fail, and then the one is not the other.
///
/// [`dns::PROBE_LABEL`]: super::dns::PROBE_LABEL
pub struct Ladder {
    path: PathBuf,
    enabled: bool,
    magic_domain: String,
    /// The rung: do the readings want our block in the file?
    wanted: bool,
    /// Is it there?
    ours: Ours,
    /// Why the passes since the last good one failed, each reason once: what
    /// the log has said already.
    said: Vec<String>,
    /// The last probe reading acted on ([`super::dns_probe::Reading::seq`]).
    seen: u64,
}

impl Ladder {
    /// `enabled` is the kill switch (`ROOMLERD_MAGICDNS_HOSTS`).
    ///
    /// ⚠️ Construction CLEARS any existing block — the boot reconciler. A block
    /// left by a previous process describes a netmap we have not verified, and
    /// overlay addresses are recycled, so it is removed and re-derived rather
    /// than trusted. Where that fails, each tick tries it again, the switch off
    /// included.
    pub fn new(magic_domain: String, enabled: bool) -> Self {
        Self::at(hosts_path(), magic_domain, enabled)
    }

    /// [`Self::new`] for the hosts file at `path` (tests).
    fn at(path: PathBuf, magic_domain: String, enabled: bool) -> Self {
        let mut ladder = Self {
            path,
            enabled,
            magic_domain,
            wanted: false,
            ours: Ours::Unknown,
            said: Vec::new(),
            seen: 0,
        };
        ladder.clear("left by a previous run");
        ladder
    }

    /// The kill switch, as constructed: the runtime runs the probe for the
    /// ladder while it is on, whatever else the host's state.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Is the hosts-file block serving the names right now? (#1363: the
    /// status's `names served from the hosts file`.) Only where the last pass
    /// over the file left our block in it.
    pub fn is_active(&self) -> bool {
        self.ours == Ours::There
    }

    /// Called from the runtime's periodic tick with the probe's latest
    /// reading. Never waits on the network: the lookup is the probe task's.
    pub fn tick(
        &mut self,
        reading: &super::dns_probe::Reading,
        names: &super::dns::NameMap,
        answer_aaaa: bool,
    ) {
        match step(self.enabled, self.wanted, &mut self.seen, reading) {
            // The rung is DNS, and a clear that failed is still owed.
            Step::Hold if self.ours == Ours::Unknown => self.clear("an earlier try failed"),
            Step::Hold => {}
            Step::Clear(why) => self.clear(why),
            Step::Write => {
                if !self.wanted {
                    tracing::warn!(
                        domain = %self.magic_domain,
                        "magicdns: the OS DNS path does not reach our resolver — \
                         falling back to hosts-file entries"
                    );
                }
                self.wanted = true;
                self.write(names, answer_aaaa);
            }
        }
    }

    fn write(&mut self, names: &super::dns::NameMap, answer_aaaa: bool) {
        // `try_read` on purpose: the map is written by the netmap path, and a
        // periodic reconcile must never block it. A skipped tick costs at most
        // one interval.
        let Ok(map) = names.try_read() else { return };
        let mut entries: Vec<Entry> = map
            .iter()
            .map(|(label, v4)| {
                let name = format!("{label}.{}", self.magic_domain);
                let v6 = answer_aaaa.then(|| super::router::derive_overlay_v6(*v4));
                (name, *v4, v6)
            })
            .collect();
        drop(map);
        // Deterministic order, so an unchanged netmap never rewrites the file.
        entries.sort();
        if self.pass(&entries) {
            tracing::info!(
                count = entries.len(),
                "magicdns hosts: wrote the managed block"
            );
        }
    }

    /// Take our block out of the file, unless the last pass left none in it.
    fn clear(&mut self, why: &str) {
        self.wanted = false;
        if self.ours != Ours::Gone && self.pass(&[]) {
            tracing::info!(%why, "magicdns hosts: removed the managed block");
        }
    }

    /// One pass over the file: bring the block in step with `entries`, and
    /// keep what that says of the file. True when the file was rewritten.
    ///
    /// A pass runs on every tick while the block is wanted, or its clear is
    /// owed, so a reason it fails for is said once until a pass works again.
    fn pass(&mut self, entries: &[Entry]) -> bool {
        match write_block(&self.path, entries) {
            Ok(rewritten) => {
                self.ours = if entries.is_empty() {
                    Ours::Gone
                } else {
                    Ours::There
                };
                if !self.said.is_empty() {
                    self.said.clear();
                    tracing::info!("magicdns hosts: the hosts file can be used again");
                }
                rewritten
            }
            Err(e) => {
                self.ours = Ours::Unknown;
                let reason = e.to_string();
                if !self.said.contains(&reason) {
                    tracing::warn!(
                        path = %self.path.display(),
                        %reason,
                        "magicdns hosts: the hosts file cannot be used, it is tried again"
                    );
                    self.said.push(reason);
                }
                false
            }
        }
    }

    /// Runtime teardown. ⚠️ Must run on every exit path: a block that outlives
    /// the daemon points names at addresses nothing is serving, and a recycled
    /// overlay address makes that actively wrong rather than merely dead.
    pub fn shutdown(&mut self) {
        self.clear("runtime shutting down");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(name: &str, v4: [u8; 4]) -> Entry {
        (name.into(), Ipv4Addr::from(v4), None)
    }

    /// #1363 — the ladder reads the shared probe's readings and decides as it
    /// did when the lookup was its own: each new reading moves the rung once,
    /// any answer is the DNS rung (this node's resolver or another), and an
    /// active block follows the netmap between readings.
    #[test]
    fn the_ladder_moves_once_a_reading_and_takes_any_answer_as_dns() {
        use super::super::dns_probe::{Outcome, Reading};
        let r = |seq, outcome| Reading {
            seq,
            outcome,
            at: None,
            reason: None,
            next_at: None,
        };
        let other = std::net::IpAddr::V4(Ipv4Addr::new(100, 65, 4, 2));
        let mut seen = 0;

        // Nothing measured yet: nothing to do.
        assert_eq!(
            step(true, false, &mut seen, &Reading::default()),
            Step::Hold
        );
        // Unanswered: the hosts rung.
        assert_eq!(
            step(true, false, &mut seen, &r(1, Outcome::Unanswered)),
            Step::Write
        );
        assert_eq!(seen, 1);
        // The same reading again moves nothing; the active block only follows
        // the netmap.
        assert_eq!(
            step(true, true, &mut seen, &r(1, Outcome::Unanswered)),
            Step::Write
        );
        assert_eq!(
            step(true, false, &mut seen, &r(1, Outcome::Unanswered)),
            Step::Hold
        );
        // Another node's resolver answering is DNS working: climb back.
        assert_eq!(
            step(
                true,
                true,
                &mut seen,
                &r(2, Outcome::AnsweredElsewhere(other))
            ),
            Step::Clear("the OS DNS path reaches the resolver again")
        );
        assert_eq!(
            step(true, true, &mut seen, &r(3, Outcome::Answered)),
            Step::Clear("the OS DNS path reaches the resolver again")
        );
        // The switch off clears, whatever the reading.
        assert_eq!(
            step(false, true, &mut seen, &r(4, Outcome::Unanswered)),
            Step::Clear("switch off")
        );
        assert_eq!(seen, 3, "a switched-off ladder takes no reading");
    }

    #[test]
    fn foreign_lines_survive_and_the_block_round_trips() {
        let foreign = b"::1 localhost\n2001:db8::5 fileserver\n";
        let with = with_block(foreign, &[e("alpha.myorg.example", [100, 64, 0, 14])]).unwrap();
        // Stripping ours leaves theirs untouched, byte for byte.
        assert_eq!(with_block(&with, &[]).unwrap(), foreign);
    }

    #[test]
    fn an_unterminated_block_is_dropped_not_kept() {
        // A process killed mid-write leaves BEGIN with no END. Those lines must
        // NOT survive as live entries: a stale overlay address silently routes
        // to whatever machine holds it now.
        let ours = render(&one(), "\n", false);
        let cut = ours.strip_suffix(&format!("{END}\n")).unwrap();
        let broken = format!("::1 localhost\n{cut}");
        assert_eq!(
            with_block(broken.as_bytes(), &[]).unwrap(),
            b"::1 localhost\n",
            "a half-written block must be discarded, not adopted, and foreign lines survive"
        );
    }

    /// An END whose BEGIN is gone is our line and goes alone, wherever it is.
    #[test]
    fn an_end_with_no_begin_takes_no_other_line_with_it() {
        let file = format!("::1 localhost\r\n{END}\r\n2001:db8::5 fileserver");
        assert_eq!(
            with_block(file.as_bytes(), &[]).unwrap(),
            b"::1 localhost\r\n2001:db8::5 fileserver"
        );
    }

    #[test]
    fn only_fqdns_are_rendered() {
        // ⚠️ A bare label would shadow a real corporate host of the same name.
        let out = render(&[e("alpha.myorg.example", [100, 64, 0, 14])], "\n", false);
        for line in out.lines().filter(|l| !l.starts_with('#')) {
            let name = line.split_whitespace().nth(1).unwrap();
            assert!(name.contains('.'), "{name} is not an FQDN");
        }
    }

    #[test]
    fn v6_is_emitted_beside_v4_when_present() {
        let entries: Vec<Entry> = vec![(
            "mars.myorg.example".into(),
            Ipv4Addr::new(100, 65, 4, 14),
            Some("fd72:6f6f:6d6c::6441:40e".parse().unwrap()),
        )];
        let out = render(&entries, "\n", false);
        assert!(out.contains("100.65.4.14 mars.myorg.example"));
        assert!(out.contains("fd72:6f6f:6d6c::6441:40e mars.myorg.example"));
    }

    /// A folder of the test's own with a `hosts` path in it, gone when it
    /// drops. No test here touches the machine's own hosts file.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU32, Ordering};
            static NTH: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "roomler-5242-{}-{}",
                std::process::id(),
                NTH.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        /// With `bytes` as its hosts file.
        fn with(bytes: &[u8]) -> Self {
            let s = Self::new();
            s.put(bytes);
            s
        }

        fn hosts(&self) -> PathBuf {
            self.0.join("hosts")
        }

        fn put(&self, bytes: &[u8]) {
            std::fs::write(self.hosts(), bytes).unwrap();
        }

        fn get(&self) -> Vec<u8> {
            std::fs::read(self.hosts()).unwrap()
        }

        /// A folder at the hosts path: on every OS a read of it fails, and not
        /// with "not found".
        fn unreadable(&self) {
            let _ = std::fs::remove_file(self.hosts());
            std::fs::create_dir(self.hosts()).unwrap();
        }

        fn readable_again(&self, bytes: &[u8]) {
            std::fs::remove_dir(self.hosts()).unwrap();
            self.put(bytes);
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn has(bytes: &[u8], text: &str) -> bool {
        bytes.windows(text.len()).any(|w| w == text.as_bytes())
    }

    /// What an earlier run left behind.
    fn old() -> Vec<Entry> {
        vec![e("old.myorg.example", [100, 64, 0, 9])]
    }

    fn one() -> Vec<Entry> {
        vec![e("alpha.myorg.example", [100, 64, 0, 14])]
    }

    fn two() -> Vec<Entry> {
        vec![
            e("alpha.myorg.example", [100, 64, 0, 14]),
            e("beta.myorg.example", [100, 64, 0, 15]),
        ]
    }

    /// The block is written into `original`, brought up to date and cleared:
    /// every byte that was there is there at each step, in its place, and the
    /// end is `original` again. A step with nothing to do writes nothing.
    #[track_caller]
    fn round_trip(original: &[u8]) {
        let s = Scratch::with(original);
        let path = s.hosts();
        let shown = |b: &[u8]| b.escape_ascii().to_string();

        assert!(!write_block(&path, &[]).unwrap(), "no block, nothing to do");
        assert_eq!(shown(&s.get()), shown(original), "a clear with no block");

        assert!(write_block(&path, &one()).unwrap());
        let written = s.get();
        assert!(has(&written, " alpha.myorg.example"));
        assert_eq!(
            shown(&written[..original.len().min(written.len())]),
            shown(original),
            "the write"
        );
        assert!(written.ends_with(b"\n"), "a line added later is a line");
        assert!(!write_block(&path, &one()).unwrap(), "already in step");

        assert!(write_block(&path, &two()).unwrap());
        let updated = s.get();
        assert!(has(&updated, " beta.myorg.example"));
        assert_eq!(
            shown(&updated[..original.len().min(updated.len())]),
            shown(original),
            "the update"
        );
        assert_eq!(
            updated
                .windows(END.len())
                .filter(|w| *w == END.as_bytes())
                .count(),
            1,
            "one block"
        );

        assert!(write_block(&path, &[]).unwrap());
        assert_eq!(shown(&s.get()), shown(original), "the clear");
        assert!(!write_block(&path, &[]).unwrap(), "already clear");
    }

    /// #5242 — one comment in a Windows code page is enough to make a file no
    /// UTF-8, and its lines were lost with the write.
    #[test]
    fn a_file_in_a_windows_code_page_keeps_every_byte() {
        round_trip(b"# B\xfcro\r\n::1 localhost\r\n2001:db8::5 fileserver\r\n");
    }

    #[test]
    fn mixed_line_ends_stay_mixed() {
        round_trip(b"::1 localhost\r\n2001:db8::5 fileserver\n\n2001:db8::6 printer\r\n");
        round_trip(b"::1 localhost\n2001:db8::5 fileserver\r\n2001:db8::6 printer\n");
        round_trip(b"::1 localhost\r\r\n2001:db8::5 fileserver\r\n");
    }

    #[test]
    fn a_missing_last_line_end_stays_missing() {
        round_trip(b"::1 localhost\n2001:db8::5 fileserver");
        round_trip(b"::1 localhost\r\n2001:db8::5 fileserver");
        round_trip(b"2001:db8::5 fileserver");
        round_trip(b"::1 localhost\r\n2001:db8::5 fileserver\r");
        round_trip(b"2001:db8::5 fileserver\r");
    }

    #[test]
    fn empty_lines_at_the_end_stay() {
        round_trip(b"::1 localhost\n\n\n");
        round_trip(b"::1 localhost\r\n\r\n");
        round_trip(b"\n");
    }

    #[test]
    fn a_byte_order_mark_stays_in_its_place() {
        round_trip(b"\xef\xbb\xbf# hosts\r\n::1 localhost\r\n2001:db8::5 fileserver");
        round_trip(b"\xef\xbb\xbf::1 localhost\r\n");
        round_trip(b"\xef\xbb\xbf");
    }

    /// Our BEGIN line right behind the mark is still our BEGIN line: missed, it
    /// left the block's entries in the file for good.
    #[test]
    fn a_block_right_behind_a_byte_order_mark_is_found() {
        let ours = render(&old(), "\r\n", false);
        let file = [b"\xef\xbb\xbf", ours.as_bytes(), b"2001:db8::5 fileserver"].concat();

        let s = Scratch::with(&file);
        assert!(write_block(&s.hosts(), &one()).unwrap());
        assert!(!has(&s.get(), "old.myorg.example"), "the old entry is gone");
        assert!(write_block(&s.hosts(), &[]).unwrap());
        assert_eq!(s.get(), b"\xef\xbb\xbf2001:db8::5 fileserver");
    }

    /// An editor that saves the file in another code page changes the dash in
    /// our BEGIN line. The block is ours all the same, and it is cleared.
    #[test]
    fn a_block_whose_dash_was_saved_in_another_code_page_is_found() {
        let ours = render(&old(), "\n", false);
        let (head, rest) = ours.split_once('—').unwrap();
        for dash in [&b"\x97"[..], b"?", "â€”".as_bytes()] {
            let s =
                Scratch::with(&[b"# B\xfcro\n", head.as_bytes(), dash, rest.as_bytes()].concat());
            assert!(write_block(&s.hosts(), &[]).unwrap());
            assert_eq!(s.get(), b"# B\xfcro\n");
        }
    }

    /// The block stays where it is, so a line someone adds below it costs no
    /// write, and the line is still there when the block goes.
    #[test]
    fn lines_added_below_the_block_stay_below_it() {
        for original in [&b"::1 localhost\n"[..], b"::1 localhost"] {
            let s = Scratch::with(original);
            assert!(write_block(&s.hosts(), &one()).unwrap());
            let mut file = s.get();
            file.extend_from_slice(b"2001:db8::5 fileserver");
            s.put(&file);

            assert!(!write_block(&s.hosts(), &one()).unwrap(), "in step");
            assert_eq!(s.get(), file);
            assert!(write_block(&s.hosts(), &two()).unwrap());
            assert!(s.get().ends_with(b"\n2001:db8::5 fileserver"));
            assert!(write_block(&s.hosts(), &[]).unwrap());
            assert_eq!(s.get(), b"::1 localhost\n2001:db8::5 fileserver");
        }
    }

    /// Only "there is no such file" is an empty one. A clear does not make it.
    #[test]
    fn a_file_that_is_absent_is_empty() {
        let s = Scratch::new();
        assert!(!write_block(&s.hosts(), &[]).unwrap());
        assert!(!s.hosts().exists());
        assert!(write_block(&s.hosts(), &one()).unwrap());
        assert!(s.get().starts_with(BEGIN.as_bytes()));
        assert!(write_block(&s.hosts(), &[]).unwrap());
        assert_eq!(s.get(), b"");
    }

    /// #5242 — any other read that fails comes back as an error, from a write
    /// and from a clear, and nothing is written.
    #[test]
    fn a_read_that_fails_writes_nothing_and_is_an_error() {
        let s = Scratch::new();
        s.unreadable();
        for entries in [one(), Vec::new()] {
            let err = write_block(&s.hosts(), &entries).expect_err("a folder cannot be read");
            assert_ne!(err.kind(), io::ErrorKind::NotFound);
            assert!(err.to_string().contains("could not be read"), "{err}");
        }
        let left: Vec<_> = std::fs::read_dir(&s.0).unwrap().collect();
        assert_eq!(left.len(), 1, "only the folder itself: {left:?}");
    }

    /// Our lines are ASCII and would spoil a UTF-16 file, so it is left as it
    /// is, and the error says what the person can do.
    #[test]
    fn a_utf_16_file_is_left_alone_and_the_error_names_it() {
        let ours = render(&old(), "\r\n", false);
        for (mark, le) in [([0xff, 0xfe], true), ([0xfe, 0xff], false)] {
            for (text, with_ours) in [("::1 localhost\r\n", false), (ours.as_str(), true)] {
                let mut file = mark.to_vec();
                for u in text.encode_utf16() {
                    file.extend(if le { u.to_le_bytes() } else { u.to_be_bytes() });
                }
                let s = Scratch::with(&file);
                for entries in [one(), Vec::new()] {
                    let err = write_block(&s.hosts(), &entries).expect_err("UTF-16");
                    let said = err.to_string();
                    assert!(said.contains("UTF-16"), "{said}");
                    assert!(said.contains("save it as UTF-8 without"), "{said}");
                    assert_eq!(
                        said.contains("our managed block is still in it"),
                        with_ours,
                        "{said}"
                    );
                    assert_eq!(s.get(), file);
                }
            }
        }
    }

    fn unanswered(seq: u64) -> super::super::dns_probe::Reading {
        reading(seq, super::super::dns_probe::Outcome::Unanswered)
    }

    fn answered(seq: u64) -> super::super::dns_probe::Reading {
        reading(seq, super::super::dns_probe::Outcome::Answered)
    }

    fn reading(
        seq: u64,
        outcome: super::super::dns_probe::Outcome,
    ) -> super::super::dns_probe::Reading {
        super::super::dns_probe::Reading {
            seq,
            outcome,
            at: None,
            reason: None,
            next_at: None,
        }
    }

    fn names(all: &[(&str, [u8; 4])]) -> super::super::dns::NameMap {
        let map = all
            .iter()
            .map(|(n, v4)| (n.to_string(), Ipv4Addr::from(*v4)))
            .collect();
        std::sync::Arc::new(tokio::sync::RwLock::new(map))
    }

    fn ladder(s: &Scratch, enabled: bool) -> Ladder {
        Ladder::at(s.hosts(), "myorg.example".into(), enabled)
    }

    fn warned(lines: &super::super::said::Lines) -> Vec<String> {
        let all = lines.with("magicdns hosts");
        let warned = all.iter().filter(|s| s.level == tracing::Level::WARN);
        warned.map(|s| s.text.clone()).collect()
    }

    /// #5242 — while the file cannot be read, the status does not claim the
    /// hosts rung, the log says so once, and every tick tries again: the first
    /// read that works writes the block, on the same reading.
    #[test]
    fn a_file_that_cannot_be_read_is_said_once_and_tried_again() {
        let (lines, _guard) = super::super::said::Lines::start();
        let names = names(&[("alpha", [100, 64, 0, 14])]);
        let s = Scratch::new();
        s.unreadable();

        let mut l = ladder(&s, true);
        for seq in [1, 1, 1, 2, 2] {
            l.tick(&unanswered(seq), &names, false);
            assert!(!l.is_active(), "nothing of ours is in the file");
        }
        assert_eq!(warned(&lines).len(), 1, "{:?}", warned(&lines));

        s.readable_again(b"# B\xfcro\r\n2001:db8::5 fileserver");
        l.tick(&unanswered(2), &names, false);
        assert!(l.is_active());
        assert!(has(&s.get(), " alpha.myorg.example"));
        assert_eq!(lines.with("can be used again").len(), 1);

        l.tick(&answered(3), &names, false);
        assert!(!l.is_active());
        assert_eq!(s.get(), b"# B\xfcro\r\n2001:db8::5 fileserver");
        assert_eq!(warned(&lines).len(), 1, "{:?}", warned(&lines));
    }

    /// The file stops being readable under a block of ours: no claim until a
    /// read works, and the teardown still takes the block out.
    #[test]
    fn a_block_the_ladder_can_no_longer_read_is_not_claimed() {
        let names = names(&[("alpha", [100, 64, 0, 14])]);
        let s = Scratch::with(b"::1 localhost\n");
        let mut l = ladder(&s, true);
        l.tick(&unanswered(1), &names, false);
        assert!(l.is_active());
        let with_ours = s.get();

        s.unreadable();
        l.tick(&unanswered(1), &names, false);
        assert!(!l.is_active());

        s.readable_again(&with_ours);
        l.shutdown();
        assert_eq!(s.get(), b"::1 localhost\n");
    }

    /// The boot's clear failed: with the rung switched off nothing else would
    /// ever look at the file again, and a dead run's entries would stay.
    #[test]
    fn a_boot_clear_that_failed_is_tried_again_with_the_switch_off() {
        let (lines, _guard) = super::super::said::Lines::start();
        let names = names(&[("alpha", [100, 64, 0, 14])]);
        let left = format!("2001:db8::5 a\n{}", render(&old(), "\n", false));
        let s = Scratch::new();
        s.unreadable();

        let mut l = ladder(&s, false);
        let idle = super::super::dns_probe::Reading::default();
        l.tick(&idle, &names, false);
        l.tick(&idle, &names, false);
        assert_eq!(warned(&lines).len(), 1, "{:?}", warned(&lines));

        s.readable_again(left.as_bytes());
        l.tick(&idle, &names, false);
        assert_eq!(s.get(), b"2001:db8::5 a\n");
        assert!(!l.is_active());
    }

    /// DNS is back and the clear fails: it is tried again on the same reading.
    #[test]
    fn a_clear_that_failed_on_the_climb_back_is_tried_again() {
        let names = names(&[("alpha", [100, 64, 0, 14])]);
        let s = Scratch::with(b"::1 localhost\n");
        let mut l = ladder(&s, true);
        l.tick(&unanswered(1), &names, false);
        let with_ours = s.get();

        s.unreadable();
        l.tick(&answered(2), &names, false);
        assert!(!l.is_active());

        s.readable_again(&with_ours);
        l.tick(&answered(2), &names, false);
        assert_eq!(s.get(), b"::1 localhost\n");
        assert!(!l.is_active());
    }

    /// The status's claim is a block in the file, not a wish for one: a map the
    /// netmap path is writing, or one with no names, leaves nothing to claim.
    #[test]
    fn a_tick_that_writes_no_block_claims_none() {
        let s = Scratch::with(b"::1 localhost\n");
        let map = names(&[("alpha", [100, 64, 0, 14])]);
        let mut l = ladder(&s, true);
        {
            let _writer = map.try_write().unwrap();
            l.tick(&unanswered(1), &map, false);
            assert!(!l.is_active(), "the map was being written");
        }
        l.tick(&unanswered(1), &map, false);
        assert!(l.is_active(), "the next tick writes it");

        l.tick(&unanswered(1), &names(&[]), false);
        assert!(!l.is_active(), "no names, no block");
        assert_eq!(s.get(), b"::1 localhost\n");
    }
}
