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
//! survives that. This module owns a **delimited block** in it, one for each
//! organisation (#5247), so the file's other lines — a corporate VPN's, an
//! operator's — are preserved byte for byte.
//!
//! ⚠️ **FQDNs only, never bare labels.** Writing `mars` into a corporate
//! machine's hosts file would shadow a real internal host; only
//! `mars.<magic domain>` is ever written.
//!
//! ⚠️ **A stale entry is the hazard**, not the write. Overlay addresses are
//! recycled, so a line left behind by a hard exit can silently send traffic to
//! a different machine — the same class of bug as pooling an overlay address
//! before its tombstone. The block is therefore cleared when the ladder climbs
//! back to DNS, cleared on runtime teardown, cleared as the process ends
//! ([`at_exit`], #5247), and cleared at runtime start before anything else (the
//! boot reconciler: whatever a previous process left is not trusted, it is
//! removed and re-derived).

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

mod exit;
mod file;

pub use exit::{AtExit, at_exit};

/// How long a last pass is made again over a file that somebody else is at (Windows:
/// another program has it open), and how often. See [`last_pass`].
const AT_THE_END: Duration = Duration::from_millis(250);
const EVERY: Duration = Duration::from_millis(10);

/// Markers delimiting a block this module owns. Anything between them is
/// ours to rewrite; anything outside is never touched.
///
/// ⚠️ Both stay as they are, byte for byte: every earlier version looks for them
/// as whole lines. After a rollback it finds the blocks of all organisations by
/// them and clears them; a BEGIN it does not know would leave the entries in the
/// file, and an END it does not know would cost the lines below the block.
const BEGIN: &str = "# BEGIN roomler magicdns (managed — edits here are overwritten)";
const END: &str = "# END roomler magicdns";

/// The ASCII before and after the dash of [`BEGIN`], which is how the line is
/// known: an editor that saves the file in another code page changes the dash,
/// and a block missed for that would leave its entries in the file.
const BEGIN_HEAD: &str = "# BEGIN roomler magicdns (managed ";
const BEGIN_TAIL: &str = " edits here are overwritten)";

/// Right below [`BEGIN`]: which organisation's block it is, by the domain of its
/// names (#5247). A block without this line is an earlier version's.
const ORGANISATION: &str = "# organisation: ";

/// Inside the block, where the file's last line had no line end: the one
/// before [`BEGIN`] is ours too, and goes with the block. A block right below
/// another of ours says it as well when that one does: whichever of them is the
/// last to go gives the line back as it was.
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

/// Render the managed block of the organisation with this `domain` for
/// `entries` (already sorted by the caller).
fn render(domain: &str, entries: &[Entry], nl: &str, no_last_line_end: bool) -> String {
    let mut out = format!("{BEGIN}{nl}{ORGANISATION}{domain}{nl}");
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

/// A part of a hosts file: a block of ours, or the lines of others between two.
#[derive(Default)]
struct Piece {
    bytes: Vec<u8>,
    ours: Option<Block>,
}

/// What a block says of itself.
#[derive(Default)]
struct Block {
    /// The domain in its [`ORGANISATION`] line. `None` for a block of an earlier
    /// version, and for an END with no BEGIN.
    domain: Option<Vec<u8>>,
    /// The line end of its BEGIN line.
    nl: Option<&'static str>,
    /// It carries [`NO_LAST_LINE_END`].
    no_last_line_end: bool,
    /// It has its END.
    ended: bool,
}

/// Take `original` apart, every line as it is, its own line end included.
///
/// An unterminated block (a previous process killed mid-write) goes on to the
/// next BEGIN of ours, or to the end of the file. That is the safe reading: a
/// half-written block must never be left behind as live entries, and the block
/// below it may be another organisation's. An END with no BEGIN is ours as well,
/// and only that line.
fn take_apart(original: &[u8]) -> Vec<Piece> {
    let mut pieces: Vec<Piece> = Vec::new();
    // The mark is no part of the first line, which may be ours.
    let text = match original.strip_prefix(UTF8_BOM) {
        Some(text) => {
            pieces.push(Piece {
                bytes: UTF8_BOM.to_vec(),
                ours: None,
            });
            text
        }
        None => original,
    };
    let (mut inside, mut below_begin) = (false, false);
    for line in text.split_inclusive(|b| *b == b'\n') {
        let words = line.trim_ascii();
        let begins =
            words.starts_with(BEGIN_HEAD.as_bytes()) && words.ends_with(BEGIN_TAIL.as_bytes());
        let ends = words == END.as_bytes();
        let ours = begins || ends || inside;
        // Lines of others go on in one piece; one of ours starts at its BEGIN.
        let goes_on = !ours || (inside && !begins);
        let mut piece = pieces
            .pop_if(|last| goes_on && last.ours.is_some() == ours)
            .unwrap_or_else(|| Piece {
                bytes: Vec::new(),
                ours: ours.then(Block::default),
            });
        piece.bytes.extend_from_slice(line);
        if let Some(block) = &mut piece.ours {
            if begins {
                block.nl = ["\r\n", "\n"]
                    .into_iter()
                    .find(|nl| line.ends_with(nl.as_bytes()));
            } else if ends {
                block.ended = true;
            } else if below_begin && words.starts_with(ORGANISATION.as_bytes()) {
                block.domain = Some(words[ORGANISATION.len()..].to_vec());
            } else if words == NO_LAST_LINE_END.as_bytes() {
                block.no_last_line_end = true;
            }
        }
        pieces.push(piece);
        inside = ours && !ends;
        below_begin = begins;
    }
    pieces
}

/// Take the block at `at` out of `pieces`. With nothing below it, the last line
/// of others right above it is given back without the line end we put there. With
/// a line below the line end stays, to keep the two apart; with a block of ours
/// above, that one still needs it.
fn take_out(pieces: &mut Vec<Piece>, at: usize) {
    let gone = pieces.remove(at).ours.unwrap_or_default();
    if gone.no_last_line_end
        && at == pieces.len()
        && let Some(nl) = gone.nl
        && let Some(above) = pieces.last_mut().filter(|p| p.ours.is_none())
        && above.bytes.ends_with(nl.as_bytes())
    {
        above.bytes.truncate(above.bytes.len() - nl.len());
    }
}

/// The file `original` becomes with `entries` as the managed block of the
/// organisation with this `domain`; an empty slice removes that block. Every
/// byte outside our blocks stays as it is: other code pages, mixed line ends, a
/// missing last line end. The block is brought up to date where it stands, and a
/// new one goes to the end.
///
/// #5247 — another organisation's block stays as it is while that one `lives`: a
/// ladder of this process wants it there. Any other block of ours goes too. It is
/// an earlier version's, a dead run's, or in an old copy of the file that someone
/// saved, and nobody else would come for it: that organisation may be gone from this
/// device, and one on DNS does not look at the file again.
///
/// A block that stays and has lost its END gets one. Without it, a line of others
/// below the next block would be right below the open one once that next block goes,
/// and be dropped with it.
///
/// An error for a file our entries would spoil.
fn with_block(
    original: &[u8],
    domain: &str,
    lives: impl Fn(&[u8]) -> bool,
    entries: &[Entry],
) -> io::Result<Vec<u8>> {
    refuse_utf16(original)?;
    let mut pieces = take_apart(original);
    // Ours take the file's own line ends rather than the platform's: a Windows hosts
    // file is CRLF, but an operator's editor may have left LF.
    let file_nl = if original.windows(2).any(|w| w == b"\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let (mut mine, mut at) = (None, 0);
    while let Some(piece) = pieces.get_mut(at) {
        let stays = match piece.ours.as_ref().map(|block| block.domain.as_deref()) {
            None => true,
            Some(None) => false,
            Some(Some(d)) if d == domain.as_bytes() => {
                let first = mine.is_none() && !entries.is_empty();
                if first {
                    mine = Some(at);
                }
                first
            }
            Some(Some(d)) => lives(d),
        };
        if !stays {
            take_out(&mut pieces, at);
            continue;
        }
        if let Some(block) = piece.ours.as_mut().filter(|block| !block.ended) {
            let nl = block.nl.unwrap_or(file_nl);
            if !piece.bytes.ends_with(b"\n") {
                piece.bytes.extend_from_slice(nl.as_bytes());
            }
            piece
                .bytes
                .extend_from_slice(format!("{END}{nl}").as_bytes());
            block.ended = true;
        }
        at += 1;
    }

    if !entries.is_empty() {
        let at = mine.unwrap_or_else(|| {
            let mut block = Block::default();
            if let Some(above) = pieces.last_mut() {
                let open = above.bytes != UTF8_BOM && !above.bytes.ends_with(b"\n");
                match &above.ours {
                    Some(ours) => {
                        block.nl = ours.nl;
                        block.no_last_line_end = ours.no_last_line_end;
                    }
                    None => block.no_last_line_end = open,
                }
                if open {
                    let nl = block.nl.unwrap_or(file_nl);
                    above.bytes.extend_from_slice(nl.as_bytes());
                }
            }
            pieces.push(Piece {
                bytes: Vec::new(),
                ours: Some(block),
            });
            pieces.len() - 1
        });
        let piece = &mut pieces[at];
        let (nl, no_last_line_end) = match &piece.ours {
            Some(block) => (block.nl.unwrap_or(file_nl), block.no_last_line_end),
            None => (file_nl, false),
        };
        piece.bytes = render(domain, entries, nl, no_last_line_end).into_bytes();
    }
    Ok(pieces.into_iter().flat_map(|p| p.bytes).collect())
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

/// The ladders of this process.
///
/// #5247 — each organisation has a runtime of its own, so two ladders use one
/// file at the same time. A pass holds this lock from its read to its write:
/// without it, the slower one puts the file back as it was before the other's.
/// The list tells a pass which blocks are wanted ([`with_block`]).
static LADDERS: Mutex<Vec<Listed>> = Mutex::new(Vec::new());

/// A ladder on the list.
struct Listed {
    /// Its own: two ladders can be there with one file and one domain, while an
    /// organisation's overlay starts anew.
    id: u64,
    path: PathBuf,
    domain: String,
    /// It wants its block in the file: its last pass was for one, whether or not that
    /// worked. A block of a ladder on DNS is nobody's, for that one does not look at
    /// the file again. Changed by each pass, under the lock that it holds
    /// ([`write_block`]), and by nothing else: a ladder that has made no pass since the
    /// rung changed has nothing in the file to keep.
    wants: bool,
}

fn ladders() -> MutexGuard<'static, Vec<Listed>> {
    LADDERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Bring the managed block of the organisation with this `domain`, in the hosts
/// file at `path`, in step with `entries`; an empty slice removes it. For the
/// ladder with this `id`.
///
/// Returns how the file was rewritten, and `None` where it was in step already — a
/// periodic reconcile must not touch a system file every tick. A read that fails
/// writes nothing.
fn write_block(
    id: u64,
    path: &Path,
    domain: &str,
    entries: &[Entry],
) -> io::Result<Option<file::Way>> {
    let mut ladders = ladders();
    if let Some(own) = ladders.iter_mut().find(|l| l.id == id) {
        own.wants = !entries.is_empty();
    }
    let lives = |d: &[u8]| {
        let mut wanted = ladders.iter().filter(|l| l.wants && l.path == path);
        wanted.any(|l| l.domain.as_bytes() == d)
    };
    let because = |what: &str, e: io::Error| {
        let kind = match file::somebody_is_there(&e) {
            true => io::ErrorKind::ResourceBusy,
            false => e.kind(),
        };
        io::Error::new(kind, format!("{what}: {e}"))
    };
    let original =
        file::read(path).map_err(|e| because("it could not be read, so nothing was written", e))?;
    let next = with_block(&original, domain, lives, entries)?;
    let ours = take_apart(&next).iter().any(|piece| piece.ours.is_some());
    if next == original {
        exit::holds(path, ours);
        return Ok(None);
    }
    if !exit::may_write(path, ours) {
        return Ok(None);
    }
    let way =
        file::write(path, &original, &next).map_err(|e| because("it could not be written", e))?;
    exit::holds(path, ours);
    Ok(Some(way))
}

/// Take every block of ours out of the hosts file at `path`: the process ends, and no
/// organisation wants one any more. For [`exit`], which holds [`LADDERS`].
fn take_out_all(path: &Path) -> io::Result<()> {
    let once = || {
        let original = file::read(path)?;
        let next = with_block(&original, "", |_| false, &[])?;
        if next != original {
            file::write(path, &original, &next)?;
        }
        Ok(())
    };
    let mut done = Ok(());
    last_pass(|| {
        done = once();
        done.as_ref().is_err_and(file::somebody_is_there)
    });
    if done.is_ok() {
        exit::holds(path, false);
    }
    done
}

/// Make a `pass` that no tick comes after, and make it again while it says that
/// somebody else is at the file: on Windows, [`EVERY`] so often for at most
/// [`AT_THE_END`] after the first, whose wait for its turn does not count. Elsewhere
/// nobody can keep us from the file, so one is all.
fn last_pass(mut pass: impl FnMut() -> bool) {
    let mut again = pass() && cfg!(windows);
    let began = Instant::now();
    while again && began.elapsed() < AT_THE_END {
        std::thread::sleep(EVERY);
        again = pass();
    }
}

/// A name a hosts file takes: letters, digits, `-` and `_`, in parts of 1 to 63
/// bytes, 253 in all. Every program on the device must be able to read the file.
fn is_a_name(name: &str) -> bool {
    let good = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    name.len() <= 253
        && name
            .split('.')
            .all(|part| (1..=63).contains(&part.len()) && part.bytes().all(good))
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
    /// Which one it is on the list ([`Listed`]).
    id: u64,
    path: PathBuf,
    enabled: bool,
    magic_domain: String,
    /// The rung: do the readings want our block in the file?
    wanted: bool,
    /// Is it there?
    ours: Ours,
    /// The last pass failed because somebody else was at the file.
    somebody_is_there: bool,
    /// Why the passes since the last good one failed, each reason once: what
    /// the log has said already.
    said: Vec<String>,
    /// The names of the netmap that are no names for a hosts file, as the log has
    /// said them.
    left_out: Vec<String>,
    /// The last write went into the file in place, and the log has said why.
    in_place: bool,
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
    /// included. The block of an organisation whose ladder in this process wants it
    /// is that one's, and stays (#5247).
    pub fn new(magic_domain: String, enabled: bool) -> Self {
        Self::at(hosts_path(), magic_domain, enabled)
    }

    /// [`Self::new`] for the hosts file at `path` (tests).
    fn at(path: PathBuf, magic_domain: String, enabled: bool) -> Self {
        let id = {
            let mut all = ladders();
            let id = all.iter().map(|l| l.id + 1).max().unwrap_or(1);
            all.push(Listed {
                id,
                path: path.clone(),
                domain: magic_domain.clone(),
                wants: false,
            });
            id
        };
        let mut ladder = Self {
            id,
            path,
            enabled,
            magic_domain,
            wanted: false,
            ours: Ours::Unknown,
            somebody_is_there: false,
            said: Vec::new(),
            left_out: Vec::new(),
            in_place: false,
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

    /// ⚠️ Here every name is checked, and nowhere after. A domain that is none fails
    /// each name with it, so there are no entries: no block, and none claimed or
    /// wanted.
    fn write(&mut self, names: &super::dns::NameMap, answer_aaaa: bool) {
        // `try_read` on purpose: the map is written by the netmap path, and a
        // periodic reconcile must never block it. A skipped tick costs at most
        // one interval.
        let Ok(map) = names.try_read() else { return };
        let all = map.iter().map(|(label, v4)| {
            let name = format!("{label}.{}", self.magic_domain);
            let v6 = answer_aaaa.then(|| super::router::derive_overlay_v6(*v4));
            (name, *v4, v6)
        });
        let (mut entries, left_out): (Vec<Entry>, Vec<Entry>) =
            all.partition(|(name, ..)| is_a_name(name));
        drop(map);
        // Deterministic order, so an unchanged netmap never rewrites the file.
        entries.sort();
        let mut left_out: Vec<String> = left_out.into_iter().map(|(name, ..)| name).collect();
        left_out.sort();
        if left_out != self.left_out {
            if let Some(first) = left_out.first() {
                tracing::warn!(
                    domain = ?self.magic_domain,
                    count = left_out.len(),
                    ?first,
                    "magicdns hosts: names that a hosts file does not take are left out"
                );
            }
            self.left_out = left_out;
        }
        if self.pass(&entries) {
            tracing::info!(
                domain = %self.magic_domain,
                count = entries.len(),
                "magicdns hosts: wrote the managed block"
            );
        }
    }

    /// Take our block out of the file, unless the last pass left none in it.
    fn clear(&mut self, why: &str) {
        self.wanted = false;
        if self.ours != Ours::Gone && self.pass(&[]) {
            tracing::info!(
                domain = %self.magic_domain,
                %why,
                "magicdns hosts: removed the managed block"
            );
        }
    }

    /// One pass over the file: bring the block in step with `entries`, and
    /// keep what that says of the file. True when the file was rewritten.
    ///
    /// A pass runs on every tick while the block is wanted, or its clear is
    /// owed, so a reason it fails for is said once until a pass works again.
    fn pass(&mut self, entries: &[Entry]) -> bool {
        let done = write_block(self.id, &self.path, &self.magic_domain, entries);
        self.somebody_is_there = done.as_ref().is_err_and(file::somebody_is_there);
        match done {
            Ok(way) => {
                self.ours = if entries.is_empty() {
                    Ours::Gone
                } else {
                    Ours::There
                };
                if !self.said.is_empty() {
                    self.said.clear();
                    tracing::info!("magicdns hosts: the hosts file can be used again");
                }
                if let Some(file::Way::InPlace(why)) = &way
                    && !self.in_place
                {
                    tracing::info!(
                        path = %self.path.display(),
                        %why,
                        "magicdns hosts: no new file can take its place, it is written in place"
                    );
                }
                if let Some(way) = &way {
                    self.in_place = matches!(way, file::Way::InPlace(_));
                }
                way.is_some()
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

    /// Runtime teardown, in a daemon that runs on. The end of the daemon itself
    /// drops the runtime's task and never comes here: that is [`at_exit`]'s. ⚠️ One
    /// of the two on every path: a block that outlives the daemon points names at
    /// addresses nothing is serving, and a recycled overlay address makes that
    /// actively wrong rather than merely dead.
    ///
    /// Each try is with [`LADDERS`] free before it.
    pub fn shutdown(&mut self) {
        last_pass(|| {
            self.clear("runtime shutting down");
            self.somebody_is_there
        });
    }
}

/// A block this ladder could not clear is a dead run's from here on, and the
/// next pass of another one takes it out, or the end of the process ([`at_exit`]).
impl Drop for Ladder {
    fn drop(&mut self) {
        ladders().retain(|l| l.id != self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod at_exit;
    #[cfg(windows)]
    mod in_use;
    mod on_disk;

    /// The organisation of the cells with one, in the shape the code takes now.
    const MINE: &str = "myorg.example";

    fn render(entries: &[Entry], nl: &str, no_last_line_end: bool) -> String {
        super::render(MINE, entries, nl, no_last_line_end)
    }

    fn with_block(original: &[u8], entries: &[Entry]) -> io::Result<Vec<u8>> {
        super::with_block(original, MINE, |_| true, entries)
    }

    fn write_block(path: &Path, entries: &[Entry]) -> io::Result<bool> {
        super::write_block(0, path, MINE, entries).map(|way| way.is_some())
    }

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

    /// #5247 — the names are checked before they are written: letters, digits, `-` and
    /// `_`, in parts of 1 to 63 bytes, 253 in all. One that does not pass is left out,
    /// the others are written, and the log says it once for each change.
    #[test]
    fn a_name_that_does_not_pass_the_check_is_left_out_and_said_once() {
        let (lines, _guard) = super::super::said::Lines::start();
        let (longest, too_long) = ("a".repeat(63), "b".repeat(64));
        let s = Scratch::with(b"::1 localhost\n");
        let mut l = ladder(&s, true);
        let mut all = vec![
            ("alpha", [100, 64, 0, 14]),
            ("B-2_c", [100, 64, 0, 15]),
            (longest.as_str(), [100, 64, 0, 16]),
            ("", [100, 64, 0, 17]),
            ("my device", [100, 64, 0, 18]),
            ("my\tdevice", [100, 64, 0, 19]),
            ("device#1", [100, 64, 0, 20]),
            ("b\u{fc}ro", [100, 64, 0, 21]),
            ("a..b", [100, 64, 0, 22]),
            (too_long.as_str(), [100, 64, 0, 23]),
        ];
        for seq in [1, 1, 2, 3] {
            l.tick(&unanswered(seq), &names(&all), false);
            assert!(l.is_active());
        }
        let entry = |ip: u8, name: &str| {
            (
                format!("{name}.{MINE}"),
                Ipv4Addr::from([100, 64, 0, ip]),
                None,
            )
        };
        let mut good: Vec<Entry> =
            vec![entry(14, "alpha"), entry(15, "B-2_c"), entry(16, &longest)];
        good.sort();
        let block = render(&good, "\n", false);
        assert_eq!(
            String::from_utf8(s.get()).unwrap(),
            format!("::1 localhost\n{block}")
        );
        assert_eq!(lines.with("left out").len(), 1, "{:?}", warned(&lines));

        // Another one comes: said again, once. All of them go: nothing to say.
        all.push(("your device", [100, 64, 0, 24]));
        for left in [11, 11, 3, 3] {
            l.tick(&unanswered(3), &names(&all[..left]), false);
        }
        assert_eq!(lines.with("left out").len(), 2, "{:?}", warned(&lines));
        assert_eq!(
            String::from_utf8(s.get()).unwrap(),
            format!("::1 localhost\n{block}")
        );
    }

    /// An organisation whose domain does not pass has no name that does: it gets no
    /// block, and the status claims none.
    #[test]
    fn a_domain_that_does_not_pass_the_check_gets_no_block() {
        let far_too_long = ["a".repeat(60).as_str(); 5].join(".");
        for domain in [
            "",
            "my org.example",
            "org..example",
            ".example",
            "b\u{fc}ro.example",
            far_too_long.as_str(),
        ] {
            let (lines, _guard) = super::super::said::Lines::start();
            let s = Scratch::with(b"::1 localhost\n");
            let (mut l, map) = on_the_rung(&s, domain);
            assert_eq!(s.get(), b"::1 localhost\n", "{domain:?}");
            assert!(!l.is_active(), "{domain:?}");
            l.tick(&unanswered(2), &map, false);
            assert_eq!(lines.with("left out").len(), 1, "{domain:?}");

            // Another organisation's names are none of its business.
            let (other, _) = on_the_rung(&s, "two.example");
            l.tick(&unanswered(3), &map, false);
            assert!(other.is_active() && has(&s.get(), " alpha.two.example\n"));
        }
    }

    /// A block as every version before #5247 wrote it, with no organisation.
    fn earlier(entry: &str) -> String {
        format!("{BEGIN}\n2001:db8::9 {entry}\n{END}\n")
    }

    fn count(bytes: &[u8], text: &str) -> usize {
        let at = bytes.windows(text.len());
        at.filter(|w| *w == text.as_bytes()).count()
    }

    /// A ladder of the organisation with this domain, on the hosts rung with
    /// one device, and the map of its names.
    fn on_the_rung(s: &Scratch, domain: &str) -> (Ladder, super::super::dns::NameMap) {
        let names = names(&[("alpha", [100, 64, 0, 14])]);
        let mut l = Ladder::at(s.hosts(), domain.into(), true);
        l.tick(&unanswered(1), &names, false);
        (l, names)
    }

    /// #5247 — each organisation keeps a block of its own: a tick of the one
    /// leaves the other's names in the file, and once both are there no tick
    /// writes anything. Each says of itself what the file holds.
    #[test]
    fn two_organisations_keep_a_block_each() {
        let s = Scratch::with(b"::1 localhost\n");
        let (mut a, a_names) = on_the_rung(&s, "one.example");
        let (mut b, b_names) = on_the_rung(&s, "two.example");
        let both = s.get();
        assert!(has(&both, " alpha.one.example\n"));
        assert!(has(&both, " alpha.two.example\n"));
        assert_eq!(count(&both, BEGIN), 2);
        assert!(both.starts_with(b"::1 localhost\n"));

        for _ in 0..3 {
            a.tick(&unanswered(1), &a_names, false);
            assert_eq!(s.get(), both, "nothing to do for the first");
            b.tick(&unanswered(1), &b_names, false);
            assert_eq!(s.get(), both, "nothing to do for the second");
            assert!(a.is_active() && b.is_active());
        }

        // An update of the one's names is in its own block.
        let more = names(&[("alpha", [100, 64, 0, 14]), ("beta", [100, 64, 0, 15])]);
        a.tick(&unanswered(1), &more, false);
        assert!(has(&s.get(), " beta.one.example\n"));
        assert!(has(&s.get(), " alpha.two.example\n"));
        a.tick(&unanswered(1), &a_names, false);
        assert_eq!(s.get(), both);
    }

    /// #5247 — an organisation that starts, stops or climbs back to DNS takes
    /// its own block out and nothing of the other's.
    #[test]
    fn an_organisation_that_starts_stops_or_climbs_back_leaves_the_others_block() {
        let s = Scratch::with(b"::1 localhost");
        let (mut a, _) = on_the_rung(&s, "one.example");
        let alone = s.get();

        // It starts: the clear of its construction.
        let mut b = Ladder::at(s.hosts(), "two.example".into(), true);
        assert_eq!(s.get(), alone, "the start of the second");
        let b_names = names(&[("alpha", [100, 64, 0, 14])]);
        b.tick(&unanswered(1), &b_names, false);
        assert_ne!(s.get(), alone);

        b.tick(&answered(2), &b_names, false);
        assert_eq!(s.get(), alone, "the climb back of the second");

        b.tick(&unanswered(3), &b_names, false);
        b.shutdown();
        assert_eq!(s.get(), alone, "the stop of the second");

        // With the switch off as well.
        drop(Ladder::at(s.hosts(), "two.example".into(), false));
        assert_eq!(s.get(), alone, "a start with the switch off");

        a.shutdown();
        assert_eq!(s.get(), b"::1 localhost");
    }

    /// A domain that is the start or the end of another one is another one.
    #[test]
    fn a_domain_inside_another_is_not_taken_for_it() {
        let domains = ["org.example", "myorg.example", "org.example.net", "org"];
        for leaves in domains {
            let s = Scratch::with(b"::1 localhost\n");
            let mut all: Vec<_> = domains.map(|d| on_the_rung(&s, d)).into();
            for d in domains {
                assert_eq!(count(&s.get(), &format!(" alpha.{d}\n")), 1, "{d}");
            }
            for (l, _) in &mut all {
                if l.magic_domain == leaves {
                    l.shutdown();
                }
            }
            for d in domains {
                let there = usize::from(d != leaves);
                assert_eq!(
                    count(&s.get(), &format!(" alpha.{d}\n")),
                    there,
                    "{leaves} left, {d}"
                );
            }
        }
    }

    /// A block of an earlier version names no organisation. Whichever ladder
    /// comes first takes it out, and no block that names one is taken for it.
    #[test]
    fn an_earlier_versions_block_is_cleared_by_whichever_ladder_comes_first() {
        let s = Scratch::with(format!("::1 localhost\n{}", earlier("old.one.example")).as_bytes());
        drop(Ladder::at(s.hosts(), "two.example".into(), false));
        assert_eq!(s.get(), b"::1 localhost\n");

        // Below a living organisation's block, and above it.
        let (_a, _) = on_the_rung(&s, "one.example");
        let alone = s.get();
        let old = earlier("old.one.example");
        for file in [
            [alone.as_slice(), old.as_bytes()].concat(),
            [old.as_bytes(), alone.as_slice()].concat(),
        ] {
            s.put(&file);
            drop(Ladder::at(s.hosts(), "two.example".into(), false));
            assert_eq!(s.get(), alone);
        }
    }

    /// A run that was killed leaves its blocks, and an organisation may have
    /// left the device since. The first ladder of the next run takes out every
    /// block that no ladder of this process keeps, as it always did.
    #[test]
    fn a_dead_runs_block_goes_whichever_organisation_it_was_of() {
        let s = Scratch::with(b"::1 localhost");
        for d in ["one.example", "gone.example"] {
            drop(on_the_rung(&s, d));
        }
        let (_a, _) = on_the_rung(&s, "one.example");
        assert!(has(&s.get(), " alpha.one.example\n"));
        assert!(!has(&s.get(), "gone.example"), "nobody else comes for it");

        // One that could not clear its own at its stop is gone as well.
        let (mut b, _) = on_the_rung(&s, "two.example");
        let both = s.get();
        s.unreadable();
        b.shutdown();
        drop(b);
        s.readable_again(&both);
        drop(Ladder::at(s.hosts(), "three.example".into(), false));
        assert!(!has(&s.get(), "two.example"));
        assert!(has(&s.get(), " alpha.one.example\n"));
    }

    /// A block without its END ends at the next BEGIN of ours at the latest:
    /// what is below that is another organisation's.
    #[test]
    fn a_block_without_its_end_does_not_take_the_next_one_with_it() {
        let s = Scratch::with(b"::1 localhost\n");
        let (mut a, a_names) = on_the_rung(&s, "one.example");
        let (mut b, _) = on_the_rung(&s, "two.example");
        let both = String::from_utf8(s.get()).unwrap();
        // The first END is the first organisation's.
        s.put(both.replacen(&format!("{END}\n"), "", 1).as_bytes());

        a.tick(&unanswered(1), &a_names, false);
        assert_eq!(s.get(), both.as_bytes(), "the first has its END again");

        s.put(both.replacen(&format!("{END}\n"), "", 1).as_bytes());
        a.shutdown();
        assert!(!has(&s.get(), "one.example"));
        assert!(has(&s.get(), " alpha.two.example\n"));
        b.shutdown();
        assert_eq!(s.get(), b"::1 localhost\n");
    }

    /// A block that stays gets its END back in the pass of any ladder. Without it, a
    /// line below the next block would stand right below the open one once that next
    /// block has gone, and go with it.
    #[test]
    fn a_line_below_the_block_after_one_without_its_end_stays() {
        for nl in ["\n", "\r\n"] {
            let original = format!("::1 localhost{nl}");
            let s = Scratch::with(original.as_bytes());
            let (mut a, a_names) = on_the_rung(&s, "one.example");
            let (mut b, _) = on_the_rung(&s, "two.example");
            let both = String::from_utf8(s.get()).unwrap();
            let open = both.replacen(&format!("{END}{nl}"), "", 1);
            let own = format!("2001:db8::5 fileserver{nl}");
            s.put(format!("{open}{own}").as_bytes());

            b.shutdown();
            assert_eq!(count(&s.get(), END), 1, "the first has its END again");
            a.tick(&unanswered(1), &a_names, false);
            assert!(has(&s.get(), "2001:db8::5 fileserver"));
            a.shutdown();
            assert_eq!(s.get(), format!("{original}{own}").as_bytes());
        }

        // Where the file ends in the open block, with no line end.
        let s = Scratch::with(b"::1 localhost\n");
        let (_a, _) = on_the_rung(&s, "one.example");
        let whole = s.get();
        s.put(whole.strip_suffix(format!("\n{END}\n").as_bytes()).unwrap());
        drop(Ladder::at(s.hosts(), "two.example".into(), false));
        assert_eq!(s.get(), whole);
    }

    /// Someone had the file open in an editor and saves it after the climb back: the
    /// organisation is on DNS and does not look at the file again. The next pass of
    /// another one takes the stale entries out, and only a block that is wanted stays.
    #[test]
    fn an_old_copy_saved_after_the_climb_back_loses_its_entries() {
        let s = Scratch::with(b"::1 localhost\n");
        let (mut a, a_names) = on_the_rung(&s, "one.example");
        let (mut b, b_names) = on_the_rung(&s, "two.example");
        let open_in_the_editor = s.get();
        a.tick(&answered(2), &a_names, false);
        let alone = s.get();
        assert!(!has(&alone, "one.example"));

        s.put(&open_in_the_editor);
        a.tick(&answered(3), &a_names, false);
        b.tick(&unanswered(3), &b_names, false);
        assert_eq!(s.get(), alone);

        // Back on the rung its block is somebody's again, also where it is an old copy.
        a.tick(&unanswered(4), &a_names, false);
        let both = s.get();
        b.tick(&unanswered(4), &b_names, false);
        assert_eq!(s.get(), both);
        assert!(has(&both, " alpha.one.example\n"));
        // A clear that failed is still owed, and another one's pass may do it.
        s.unreadable();
        a.tick(&answered(5), &a_names, false);
        s.readable_again(&both);
        b.tick(&unanswered(5), &b_names, false);
        assert_eq!(s.get(), alone);
        // A write that failed is still wanted, and the block that is there stays.
        s.unreadable();
        a.tick(&unanswered(6), &a_names, false);
        assert!(!a.is_active());
        s.readable_again(&both);
        b.tick(&unanswered(6), &b_names, false);
        assert_eq!(s.get(), both);
    }

    /// Two ladders with one domain: an organisation's overlay starts anew before the
    /// old one is gone. The one that leaves takes only its own word back.
    #[test]
    fn a_second_ladder_of_one_domain_that_goes_leaves_the_first_ones_block_wanted() {
        for the_newer_goes in [true, false] {
            let s = Scratch::with(b"::1 localhost\n");
            let (mut older, names) = on_the_rung(&s, "one.example");
            let mut newer = Ladder::at(s.hosts(), "one.example".into(), true);
            let (mut stays, goes) = if the_newer_goes {
                older.tick(&unanswered(2), &names, false);
                (older, newer)
            } else {
                older.tick(&answered(2), &names, false);
                newer.tick(&unanswered(2), &names, false);
                (newer, older)
            };
            assert!(stays.is_active() && !goes.is_active());
            drop(goes);
            let file = s.get();
            assert!(has(&file, " alpha.one.example\n"));
            let (mut other, _) = on_the_rung(&s, "two.example");
            other.shutdown();
            assert_eq!(s.get(), file, "{the_newer_goes}");
            stays.shutdown();
            assert_eq!(s.get(), b"::1 localhost\n");
        }
    }

    /// The end of the file pasted once more: one block for the organisation, where the
    /// first one stands, and none once it goes.
    #[test]
    fn an_organisations_second_block_goes() {
        let block = |n: u8| render(&[e("alpha.myorg.example", [100, 64, 0, n])], "\n", false);
        let own = "2001:db8::5 fileserver\n";
        let twice = format!("::1 localhost\n{}{own}{}", block(14), block(15));
        let one = with_block(
            twice.as_bytes(),
            &[e("alpha.myorg.example", [100, 64, 0, 16])],
        )
        .unwrap();
        let first = format!("::1 localhost\n{}{own}", block(16));
        assert_eq!(String::from_utf8(one).unwrap(), first);
        let none = with_block(twice.as_bytes(), &[]).unwrap();
        assert_eq!(none, format!("::1 localhost\n{own}").as_bytes());
    }

    /// Only the line right below BEGIN names the organisation. One further down is
    /// something someone pasted there: an earlier version's block goes all the same,
    /// and one that has its line keeps its own organisation.
    #[test]
    fn an_organisation_line_further_down_names_nobody() {
        let stray = format!("{ORGANISATION}two.example\n{END}\n");
        let old = earlier("old.one.example").replace(&format!("{END}\n"), &stray);
        let file = format!("::1 localhost\n{old}");
        let next = with_block(file.as_bytes(), &[]).unwrap();
        assert_eq!(next, b"::1 localhost\n", "an earlier version's");

        let mine = render(&[e("alpha.myorg.example", [100, 64, 0, 14])], "\n", false)
            .replace(&format!("{END}\n"), &stray);
        let next = with_block(mine.as_bytes(), &[]).unwrap();
        assert_eq!(next, b"", "still this organisation's");
    }

    /// People edit the file at random between the passes of three organisations that
    /// come and go: a line of their own comes, a BEGIN or an END goes, the file's end is
    /// pasted once more, the last line end goes. No pass loses or changes a line of
    /// others but for one line end, a second pass changes nothing, and the organisation
    /// has one block or none.
    #[test]
    fn no_pass_takes_a_line_of_others_whatever_people_do_to_the_file() {
        const DOMAINS: [&str; 3] = ["one.example", "two.example", "three.example"];
        let begins = |l: &[u8]| l.starts_with(BEGIN.as_bytes());
        let ends = |l: &[u8]| l.starts_with(END.as_bytes());
        let lines = |f: &[u8]| -> Vec<Vec<u8>> {
            f.split_inclusive(|b| *b == b'\n')
                .map(<[u8]>::to_vec)
                .collect()
        };
        // By a reading of the test's own: ours is what is between a BEGIN and its END,
        // or the next BEGIN.
        let of_others = |f: &[u8]| {
            let (mut inside, mut others) = (false, Vec::new());
            for l in lines(f) {
                inside = begins(&l) || (inside && !ends(&l));
                if !inside && !ends(&l) {
                    others.push(l);
                }
            }
            others
        };
        let bare = |all: &[Vec<u8>]| -> Vec<Vec<u8>> {
            all.iter().map(|l| l.trim_ascii_end().to_vec()).collect()
        };

        for seed in 1..=1_000u64 {
            // Xorshift: the same edits in every run.
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut below = |n: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 11) as usize % n
            };
            let nl = ["\n", "\r\n"][below(2)];
            let mut file = format!("::1 localhost{nl}2001:db8::5 fileserver").into_bytes();
            let mut wanted = [false; 3];
            for step in 0..14 {
                let mut l = lines(&file);
                match below(8) {
                    0 => {
                        if let Some(last) = l.last_mut().filter(|l| !l.ends_with(b"\n")) {
                            last.extend_from_slice(nl.as_bytes());
                        }
                        let at = below(l.len() + 1);
                        l.insert(at, format!("2001:db8::{step} own{nl}").into_bytes());
                    }
                    1 => {
                        let marks: Vec<usize> = (0..l.len())
                            .filter(|i| begins(&l[*i]) || ends(&l[*i]))
                            .collect();
                        if !marks.is_empty() {
                            l.remove(marks[below(marks.len())]);
                        }
                    }
                    2 => {
                        if let Some(last) = l.last_mut() {
                            last.truncate(last.trim_ascii_end().len());
                        }
                    }
                    3 if l.len() < 60 && l.last().is_some_and(|l| l.ends_with(b"\n")) => {
                        l.extend_from_within(below(l.len())..);
                    }
                    _ => {
                        let org = below(3);
                        let version = below(3) as u8;
                        wanted[org] = version > 0;
                        let entries = [e(&format!("v.{}", DOMAINS[org]), [100, 64, 0, version])];
                        let entries = &entries[..usize::from(version > 0)];
                        let lives = |d: &[u8]| {
                            let mut all = DOMAINS.iter().zip(wanted);
                            all.any(|(o, wanted)| wanted && o.as_bytes() == d)
                        };
                        let pass =
                            |f: &[u8]| super::with_block(f, DOMAINS[org], lives, entries).unwrap();
                        let next = pass(&file);
                        let (was, is) = (of_others(&file), of_others(&next));
                        let shown = || {
                            let (a, b) = (file.escape_ascii(), next.escape_ascii());
                            format!("seed {seed}, step {step}\n{a}\n{b}")
                        };
                        assert_eq!(bare(&was), bare(&is), "{}", shown());
                        let changed = was.iter().zip(&is).filter(|(a, b)| a != b).count();
                        assert!(changed <= 1, "{}", shown());
                        assert_eq!(pass(&next), next, "again: {}", shown());
                        let named = format!("{ORGANISATION}{}", DOMAINS[org]);
                        let blocks = lines(&next)
                            .windows(2)
                            .filter(|w| begins(&w[0]) && w[1].trim_ascii_end() == named.as_bytes())
                            .count();
                        assert_eq!(blocks, usize::from(version > 0), "{}", shown());
                        l = lines(&next);
                    }
                }
                file = l.concat();
            }
        }
    }

    /// A line that someone puts between two blocks, or below them, stays, and
    /// what is around it as well.
    #[test]
    fn a_line_between_two_blocks_stays() {
        for (line, left) in [
            (
                &b"2001:db8::5 fileserver\n"[..],
                &b"::1 localhost\n2001:db8::5 fileserver\n"[..],
            ),
            (
                b"2001:db8::5 fileserver",
                b"::1 localhost\n2001:db8::5 fileserver",
            ),
        ] {
            for first_goes_first in [true, false] {
                let s = Scratch::with(b"::1 localhost");
                let (mut a, _) = on_the_rung(&s, "one.example");
                s.put(&[&s.get(), line].concat());
                let (mut b, _) = on_the_rung(&s, "two.example");
                assert!(has(&s.get(), " alpha.one.example\n"));
                assert!(has(&s.get(), "\n2001:db8::5 fileserver\n"));
                if first_goes_first {
                    a.shutdown();
                    b.shutdown();
                } else {
                    b.shutdown();
                    a.shutdown();
                }
                assert_eq!(
                    s.get().escape_ascii().to_string(),
                    left.escape_ascii().to_string()
                );
            }
        }
    }

    /// Three organisations come, change and go in every order, up to six steps
    /// long. At each step the file starts with every byte it had, holds one
    /// block for each that is there and none for another, and is the file it
    /// was once all are gone, whichever is the last.
    #[test]
    fn every_order_of_coming_and_going_keeps_every_byte() {
        const DOMAINS: [&str; 3] = ["one.example", "two.example", "three.example"];

        fn pass(file: &[u8], org: usize, version: u8) -> Vec<u8> {
            let entries = match version {
                0 => Vec::new(),
                v => vec![e(&format!("v{v}.{}", DOMAINS[org]), [100, 64, 0, 14])],
            };
            super::with_block(file, DOMAINS[org], |_| true, &entries).unwrap()
        }

        fn walk(original: &[u8], file: &[u8], there: [u8; 3], left: u32) {
            let shown = |b: &[u8]| b.escape_ascii().to_string();
            assert!(file.starts_with(original), "{there:?}: {}", shown(file));
            for (org, version) in there.iter().enumerate() {
                assert_eq!(
                    count(file, &format!(".{}", DOMAINS[org])),
                    usize::from(*version != 0),
                    "{there:?}: {}",
                    shown(file)
                );
                assert_eq!(pass(file, org, *version), file, "in step: {there:?}");
            }
            for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2]] {
                let end = order.iter().fold(file.to_vec(), |f, org| pass(&f, *org, 0));
                assert_eq!(shown(&end), shown(original), "{there:?}, then {order:?}");
            }
            if left == 0 {
                return;
            }
            for org in 0..3 {
                // Not there: it comes. There: it changes once, then it goes.
                let version = (there[org] + 1) % 3;
                let mut next = there;
                next[org] = version;
                walk(original, &pass(file, org, version), next, left - 1);
            }
        }

        for original in [
            &b""[..],
            b"\n",
            b"::1 localhost\n",
            b"::1 localhost",
            b"::1 localhost\r\n",
            b"::1 localhost\r\n2001:db8::5 fileserver",
            b"::1 localhost\r",
            b"::1 localhost\r\n2001:db8::5 fileserver\n\n",
            b"\xef\xbb\xbf",
            b"\xef\xbb\xbf# B\xfcro",
        ] {
            walk(original, original, [0; 3], 6);
        }
    }

    /// The two lines every earlier version looks for, whole, are around every
    /// organisation's block: after a rollback it clears them all.
    #[test]
    fn an_earlier_version_clears_the_block_of_every_organisation() {
        // `strip_block` as every agent up to 0.4.260 has it.
        fn strip_block(content: &str) -> String {
            let mut out: Vec<&str> = Vec::new();
            let mut inside = false;
            for line in content.lines() {
                let t = line.trim();
                if t == "# BEGIN roomler magicdns (managed — edits here are overwritten)" {
                    inside = true;
                    continue;
                }
                if t == "# END roomler magicdns" {
                    inside = false;
                    continue;
                }
                if !inside {
                    out.push(line);
                }
            }
            out.join("\n")
        }

        let s = Scratch::with(b"::1 localhost");
        let (_a, _) = on_the_rung(&s, "one.example");
        let (_b, _) = on_the_rung(&s, "two.example");
        let file = [&s.get(), &b"2001:db8::5 fileserver\n"[..]].concat();
        assert_eq!(
            strip_block(std::str::from_utf8(&file).unwrap()),
            "::1 localhost\n2001:db8::5 fileserver"
        );
    }

    /// Two runtimes of one process write the file at the same moment, over and
    /// over: neither puts it back as it was before the other's write.
    #[test]
    fn two_ladders_at_once_lose_nothing_of_each_other() {
        let original = b"# B\xfcro\n2001:db8::5 fileserver";
        let s = Scratch::with(original);
        let turn = std::sync::Barrier::new(2);
        let run = |domain: &str| {
            let names = names(&[("alpha", [100, 64, 0, 14])]);
            let mut l = Ladder::at(s.hosts(), domain.into(), true);
            let mut lost = 0;
            for n in 0..50 {
                turn.wait();
                l.tick(&unanswered(2 * n + 1), &names, false);
                turn.wait();
                let there = count(&s.get(), &format!(" alpha.{domain}\n"));
                lost += usize::from(there != 1 || !l.is_active());
                turn.wait();
                l.tick(&answered(2 * n + 2), &names, false);
                turn.wait();
                lost += count(&s.get(), &format!(" alpha.{domain}\n"));
            }
            lost
        };
        let lost = std::thread::scope(|t| {
            let other = t.spawn(|| run("one.example"));
            (run("two.example"), other.join().unwrap())
        });
        assert_eq!(lost, (0, 0));
        assert_eq!(s.get(), original);
    }
}
