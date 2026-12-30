// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5125, #3346 — the releases this device leaves alone.
//!
//! A release whose install fails here, or that this device rolled back from in a
//! crash loop, used to be taken again at every check: an outage each time, for as
//! long as it was the newest. Now the device keeps a short list of such releases, one
//! [`Record`] each, and everything that installs the newest release asks it first
//! ([`held`]): the timer, a push that names no version, `roomlerd self-update` and
//! the root update helper.
//!
//! - An install that failed is a **count**: the release is held back from the
//!   second counted try on ([`TRIES`]). A rollback holds it at once.
//! - What happens with one release never touches the record of another. A release that
//!   is pulled makes an older one the newest again, and what this device knew of that
//!   one has to be there still.
//! - What counts is an installer that ran and failed ([`msi_try_counts`],
//!   [`PackageRefused`]). Another installer at work, a download, a signature, a
//!   prompt nobody answered or an end nobody saw is no verdict on the release.
//! - Only the newest release is ever offered, and a record matches ONE version by
//!   equality. So a newer release always installs, and a file that is missing,
//!   torn or unreadable holds nothing: no content of it can stop updates for good.
//! - A push that names exactly the held version does not ask. When its install goes
//!   through, or the held version is found running, its record goes, and those of
//!   older releases with it.
//!
//! It is not [`crate::held_files`] (#5122): there the release IS installed and one
//! file waits, which is no failure and counts nothing.
//!
//! **Where it lives.** With the account the updater runs as. A process that can
//! change the whole machine (SYSTEM, an administrator, root) reads and writes only a
//! record that such a process alone can write, so a person cannot hold a machine's
//! updates with a file of theirs. A person's own updater keeps its own record and
//! reads root's beside it; on Windows it only learns that it cannot read the machine's
//! ([`Store::machines_is_closed`]). Never in `config.toml`: the watcher of an update
//! and the root helper do not write a person's config.
//!
//! The whole of it: `docs/update-outcome.md` §10.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::updater::parse_version;
use roomler_node_core::machine_tree::NotRead;

/// How many counted failures hold a release back.
pub const TRIES: u32 = 2;

/// How many releases the file remembers. Each entry past the first matters only once
/// every release above it was pulled, so eight is far more than one device should ever
/// meet, and still a file a person reads at a glance.
pub const KEPT: usize = 8;

/// The file, in the folder of whoever keeps it.
pub const FILE: &str = "held-release.json";

/// Room for [`KEPT`] records with the longest reasons, whatever they are written with;
/// anything longer is not ours.
const MAX_BYTES: u64 = 32 * 1024;

/// Why a release is left alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// Its installer ran and failed here.
    InstallFailed,
    /// It ran here, crash-looped, and the device went back to an older one.
    RolledBack,
    /// The root update helper had installed it, and found an older one in its place:
    /// a person's daemon went back, or a person did. Root cannot tell which.
    PutBack,
    /// A word only a later daemon knows, which this device went back from. It holds, as
    /// the server and the page take it, and stays in the file as it is.
    #[serde(untagged)]
    Other(String),
}

impl Cause {
    /// The word on the wire (`HeldRelease::cause`).
    pub fn code(&self) -> &str {
        match self {
            Self::InstallFailed => "install_failed",
            Self::RolledBack => "rolled_back",
            Self::PutBack => "put_back",
            Self::Other(word) => word,
        }
    }

    /// Whether it is a word at all: a cause goes to the server as it is.
    fn is_a_word(&self) -> bool {
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c);
        let word = self.code();
        (1..=40).contains(&word.len()) && word.chars().all(plain)
    }
}

/// What the device remembers of one release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The release, as a plain version (`0.4.256`).
    pub version: String,
    pub cause: Cause,
    /// Its failed installs that counted.
    #[serde(default)]
    pub tries: u32,
    /// When the first of them was, or when the release was left.
    #[serde(default)]
    pub since_unix: u64,
    /// The last counted try, by its start: the same one is not counted again.
    #[serde(default)]
    pub last_try_unix: u64,
    /// The last failure, for a person who reads the file or the log.
    #[serde(default)]
    pub why: String,
}

/// The file: the releases it is about, newest first.
#[derive(Serialize)]
struct Written<'a> {
    releases: &'a [Record],
}

/// The records in `bytes`, or `None` for anything that is not a whole file of them. An
/// entry that is not a record of a version holds nothing, and costs the others nothing.
/// A newer daemon's extra field is ignored; a new `cause` of its is kept ([`Cause::Other`]).
pub fn parse(bytes: &[u8]) -> Option<Vec<Record>> {
    #[derive(Deserialize)]
    struct File {
        releases: Vec<serde_json::Value>,
    }
    let file: File = serde_json::from_slice(bytes).ok()?;
    let entries = file.releases.len();
    let mut records: Vec<Record> = file
        .releases
        .into_iter()
        .filter_map(|entry| serde_json::from_value(entry).ok())
        .filter(|record: &Record| {
            parse_version(&record.version).is_some() && record.cause.is_a_word()
        })
        .collect();
    if records.len() < entries {
        say_once(&format!(
            "held release: {} of the record's {entries} entries say nothing and hold nothing back",
            entries - records.len()
        ));
    }
    records.truncate(KEPT);
    Some(records)
}

/// `records` with `record` in the place of what they had of its release, newest first.
/// Where that is more than [`KEPT`], the oldest of the others goes: never the one that
/// was just written, or a release that is offered again would not be counted.
fn with(mut records: Vec<Record>, record: Record) -> Vec<Record> {
    let release = |r: &Record| parse_version(&r.version);
    records.retain(|r| release(r) != release(&record));
    records.sort_by_key(|r| std::cmp::Reverse(release(r)));
    records.truncate(KEPT - 1);
    let at = records.partition_point(|r| release(r) > release(&record));
    records.insert(at, record);
    records
}

/// The record of `version` among `records`.
fn of<'a>(records: &'a [Record], version: &str) -> Option<&'a Record> {
    let version = parse_version(version)?;
    records
        .iter()
        .find(|r| parse_version(&r.version) == Some(version))
}

impl Record {
    /// Whether it holds the release back, or only counts so far.
    pub fn holds(&self) -> bool {
        match self.cause {
            Cause::RolledBack | Cause::PutBack | Cause::Other(_) => true,
            Cause::InstallFailed => self.tries >= TRIES,
        }
    }

    /// What a log line, the last install's record and `self-update` say, the way out on
    /// this device included. It is said on a device that does not update itself too, so it
    /// promises no install.
    pub fn sentence(&self) -> String {
        let what = match &self.cause {
            Cause::RolledBack => {
                "it crash-looped here and this device rolled itself back".to_string()
            }
            Cause::InstallFailed => {
                format!("its install failed {} times on this device", self.tries)
            }
            Cause::PutBack => "an older release was put back on this device after it".to_string(),
            Cause::Other(word) => {
                format!(
                    "a newer roomlerd left it alone here, and this one does not know why ({word})"
                )
            }
        };
        format!(
            "{} is held back: {what}. A newer release is not held back; to try this one all the \
             same, run `{RETRY}` on this device",
            self.version
        )
    }
}

/// What a person at the device runs to have a held release tried again. It works
/// whoever installs there: a root helper is asked, another updater installs itself.
pub const RETRY: &str = "roomlerd self-update --retry-held";

/// `tag` as a plain version (`agent-v0.4.256` is `0.4.256`).
fn plain(tag: &str) -> &str {
    tag.trim()
        .trim_start_matches("agent-")
        .trim_start_matches('v')
}

/// The record that holds `newest` back on a device that runs `running`, if one
/// does. Only the same version, only while it holds, and only above the running one.
pub fn held<'a>(records: &'a [Record], newest: &str, running: &str) -> Option<&'a Record> {
    let newest = parse_version(newest)?;
    if newest <= parse_version(running)? {
        return None;
    }
    records
        .iter()
        .find(|r| r.holds() && parse_version(&r.version) == Some(newest))
}

/// The record a device that runs `running` tells the server about: the newest release
/// it holds back and could still be offered. Of two about the same release the first:
/// an account's own says more than the machine's beside it.
pub fn to_tell<'a>(records: &'a [Record], running: &str) -> Option<&'a Record> {
    records
        .iter()
        .rev()
        .filter(|r| held(std::slice::from_ref(r), &r.version, running).is_some())
        .max_by_key(|r| parse_version(&r.version))
}

/// One failed install that counts.
#[derive(Debug, Clone, Copy)]
pub struct Failure<'a> {
    pub version: &'a str,
    /// The version that was running when it was tried.
    pub running: &'a str,
    /// When the try started: what tells it from the next one.
    pub started_unix: u64,
    pub why: &'a str,
}

/// The records after `failure`, or `None` where it changes nothing: a release that is
/// not newer than the running one (a rollback's own installer), or a try that is
/// counted already.
pub fn after_failure(before: &[Record], failure: &Failure<'_>) -> Option<Vec<Record>> {
    if parse_version(failure.version)? <= parse_version(failure.running)? {
        return None;
    }
    let same = of(before, failure.version);
    if same.is_some_and(|b| b.tries > 0 && b.last_try_unix == failure.started_unix) {
        return None;
    }
    let record = Record {
        version: plain(failure.version).to_string(),
        cause: same.map_or(Cause::InstallFailed, |b| b.cause.clone()),
        tries: same.map_or(0, |b| b.tries).saturating_add(1),
        since_unix: same.map_or(failure.started_unix, |b| b.since_unix),
        last_try_unix: failure.started_unix,
        why: short(failure.why),
    };
    Some(with(before.to_vec(), record))
}

/// The records once this device left `left` for an older release, which `cause` says how
/// it came to. It holds at once.
pub fn after_leaving(
    before: &[Record],
    left: &str,
    cause: Cause,
    why: &str,
    now: u64,
) -> Option<Vec<Record>> {
    parse_version(left)?;
    let same = of(before, left);
    let record = Record {
        version: plain(left).to_string(),
        cause,
        tries: same.map_or(0, |b| b.tries),
        since_unix: now,
        last_try_unix: same.map_or(0, |b| b.last_try_unix),
        why: short(why),
    };
    Some(with(before.to_vec(), record))
}

/// Whether `record` is over once `version` is installed or runs: it is about that
/// release or an older one.
pub fn over(record: &Record, version: &str) -> bool {
    match (parse_version(&record.version), parse_version(version)) {
        (Some(of), Some(version)) => version >= of,
        _ => false,
    }
}

/// `records` beside the release that is installed here while its file waits
/// ([`crate::held_files::Waiting`], #5132): the ones that are over with it say nothing
/// more. That release did not fail in the end, and an older one is passed.
pub fn beside(
    mut records: Vec<Record>,
    waiting: Option<&crate::held_files::Waiting>,
) -> Vec<Record> {
    if let Some(waiting) = waiting {
        records.retain(|record| !over(record, &waiting.installed));
    }
    records
}

/// A reason of any length, as the record keeps it.
fn short(why: &str) -> String {
    why.chars().take(400).collect()
}

/// The exit code of an MSI run that failed and was rolled back
/// (`ERROR_INSTALL_FAILURE`). The one code that is a verdict on the release: the
/// others say that nothing ran (another installer, a refused or cancelled prompt, a
/// file that is no package), or that it went in.
pub const MSI_ROLLED_BACK: i32 = 1603;

/// Whether an MSI try counts, from how its watcher saw it end: `exit_code` where it
/// read one, or `wedged_twice` where the run and its one retry each used up their
/// time and were ended.
pub fn msi_try_counts(exit_code: Option<i32>, wedged_twice: bool) -> bool {
    wedged_twice || exit_code == Some(MSI_ROLLED_BACK)
}

/// A package manager that ran as root and would not put the package in: what counts
/// on Linux and macOS. It is the error of such an install, and the only one there
/// that counts.
#[derive(Debug)]
pub struct PackageRefused(pub String);

impl std::fmt::Display for PackageRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PackageRefused {}

/// Take the end of an install that is over when its spawn returns (Linux, the root
/// update helper) into the record: [`PackageRefused`] counts, a success clears, and
/// any other error says nothing about the release.
#[cfg(any(unix, test))]
pub(crate) fn package_install_ended<T>(
    store: &Store,
    version: &str,
    started_unix: u64,
    ended: &anyhow::Result<T>,
) {
    match ended {
        Ok(_) => store.done_with(version, "installed"),
        Err(e) if e.is::<PackageRefused>() => store.failed(&Failure {
            version,
            running: env!("CARGO_PKG_VERSION"),
            started_unix,
            why: &format!("{e:#}"),
        }),
        Err(_) => {}
    }
}

/// Take a watcher's verdict on an MSI into the record. `went_through`: the installer
/// put the release in, a held file or not.
pub(crate) fn watched_install_ended(
    store: &Store,
    version: &str,
    started_unix: u64,
    counts: bool,
    went_through: bool,
    why: &str,
) {
    if counts {
        store.failed(&Failure {
            version,
            running: env!("CARGO_PKG_VERSION"),
            started_unix,
            why,
        });
    } else if went_through {
        store.done_with(version, "installed");
    }
}

/// Whether an exit of `dpkg -i` run as root is a verdict on the package. 1 is a
/// package that could not be processed; 2 is dpkg's own trouble (its lock is taken,
/// its database is unreadable), and an `apt-get` or `pkexec` code does not say which.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn dpkg_refused(euid: u32, program: &str, code: Option<i32>) -> bool {
    euid == 0 && program == "dpkg" && code == Some(1)
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Do `act`, and again after the pauses of the record beside this one
/// (`last-install.json`, #4302): a scanner that has a file open for a moment refuses its
/// rename, and a file that is just being replaced refuses a reader. Once without them, a
/// failed install would go uncounted, and a held release would be taken as not held.
fn with_pauses<T, E>(mut act: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    let [first, rest @ ..] = crate::post_install::RECORD_RENAME_PAUSES;
    std::thread::sleep(first);
    let mut done = act();
    for pause in rest {
        if done.is_ok() {
            break;
        }
        #[cfg(test)]
        tests::refused();
        std::thread::sleep(pause);
        done = act();
    }
    done
}

/// Whether a read failed because another program has the file open and does not share it.
/// Windows says so of a file that program shares with nobody, one that it was asked to let
/// go of and has not, and a range it has locked. Elsewhere an open file refuses nobody.
fn in_use(not: &NotRead) -> bool {
    not.held
}

/// How long a failed install or a rollback goes on trying while the record is in use: both
/// are told once. Everything else (what is held, whether a record is over) is looked at
/// again anyway and has the pauses of [`with_pauses`] alone.
const PATIENCE: Duration = Duration::from_millis(2500);

/// Do `act` again while it is `refused` for a moment, and until `until` has passed.
fn go_on<T, E>(
    until: Instant,
    refused: fn(&E) -> bool,
    mut act: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    loop {
        match act() {
            Err(e) if refused(&e) && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(100));
            }
            done => return done,
        }
    }
}

/// [`in_use`] for a write: Windows answers ERROR_ACCESS_DENIED to a rename over a file that
/// somebody has open.
fn in_use_for_a_write(e: &std::io::Error) -> bool {
    in_use(&NotRead::of("", e)) || (cfg!(windows) && e.to_string().ends_with("(os error 5)"))
}

/// The record's folder in the machine folder. Nothing else is kept in it.
#[cfg(windows)]
const MACHINE_FOLDER: &str = "updates";

/// Where one file of records is kept.
#[derive(Debug, Clone)]
enum Place {
    /// The data folder of the account this process runs as.
    Own(PathBuf),
    /// The machine folder, below the machine's `%ProgramData%`: an administrator's.
    #[cfg(windows)]
    Machine {
        program_data: PathBuf,
        folder: PathBuf,
    },
    /// Root's folder (`uid` is 0; a test's is its own).
    #[cfg(unix)]
    Root { folder: PathBuf, uid: u32 },
}

impl Place {
    /// The records here. `Err`: whether there are any cannot be said, because the file is
    /// not for this process to read, or not one it may believe.
    fn read(&self) -> Result<Vec<Record>, NotRead> {
        let Some(bytes) = with_pauses(|| self.read_file(FILE))? else {
            return Ok(Vec::new());
        };
        Ok(parse(&bytes).unwrap_or_else(|| {
            say_once(&format!(
                "held release: the record in {self:?} is not a whole one; nothing is held back"
            ));
            Vec::new()
        }))
    }

    /// The records here, or none.
    fn records(&self) -> Vec<Record> {
        self.read().unwrap_or_else(not_read)
    }

    /// Keep `records`, or no file where there are none.
    fn write(&self, records: &[Record]) -> std::io::Result<()> {
        if records.is_empty() {
            return self.remove(FILE).map(drop);
        }
        let written = Written { releases: records };
        let bytes = serde_json::to_vec_pretty(&written).map_err(std::io::Error::other)?;
        self.write_file(FILE, &bytes)
    }

    /// The whole of the file `name`; `Ok(None)` where it is not there.
    fn read_file(&self, name: &str) -> Result<Option<Vec<u8>>, NotRead> {
        match self {
            Self::Own(folder) => read_plain(&folder.join(name)),
            #[cfg(windows)]
            Self::Machine {
                program_data,
                folder,
            } => read_machines(program_data, folder, name),
            #[cfg(unix)]
            Self::Root { folder, uid } => read_roots(folder, name, *uid),
        }
    }

    fn write_file(&self, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        match self {
            Self::Own(folder) => {
                std::fs::create_dir_all(folder)?;
                replace_plain(folder, name, bytes, None)
            }
            #[cfg(windows)]
            Self::Machine {
                program_data,
                folder,
            } => {
                use roomler_node_core::machine_tree::{HeldPath, Seal};
                // The record and its folder are for administrators to read. The two folders
                // above hold more than this, so one that is not there yet is made as the
                // service's logs make it.
                let above = folder.parent().unwrap_or(folder);
                HeldPath::machine_owned(program_data, above, Seal::Readable)
                    .and_then(|above| above.sealed_dir(MACHINE_FOLDER, Seal::Private))
                    .and_then(|held| with_pauses(|| held.write_file(name, bytes, Seal::Private)))
                    .map_err(std::io::Error::from)
            }
            #[cfg(unix)]
            Self::Root { folder, .. } => {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o755)
                    .create(folder)?;
                replace_plain(folder, name, bytes, Some(0o644))
            }
        }
    }

    /// Take the file away. `Ok(false)`: there was none.
    fn remove(&self, name: &str) -> std::io::Result<bool> {
        let by_path = |path: PathBuf| {
            with_pauses(|| match std::fs::remove_file(&path) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e),
            })
        };
        match self {
            Self::Own(folder) => by_path(folder.join(name)),
            #[cfg(windows)]
            Self::Machine {
                program_data,
                folder,
            } => {
                use roomler_node_core::machine_tree::HeldPath;
                HeldPath::machine_owned_if_there(program_data, folder)
                    .and_then(|held| {
                        held.map_or(Ok(false), |held| with_pauses(|| held.remove_file(name)))
                    })
                    .map_err(std::io::Error::from)
            }
            #[cfg(unix)]
            Self::Root { folder, .. } => by_path(folder.join(name)),
        }
    }
}

/// No records, where they could not be read.
fn not_read(why: NotRead) -> Vec<Record> {
    say_once(&format!(
        "held release: a record is not read, so it holds nothing back: {why}"
    ));
    Vec::new()
}

/// Say `what` in the log, once in this process: the records are read every half
/// minute (`health_words`).
fn say_once(what: &str) {
    static SAID: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.insert(what.to_string()) {
        tracing::warn!("{what}");
    }
}

/// The whole of a plain file, where it is short enough to be ours.
fn read_plain(path: &Path) -> Result<Option<Vec<u8>>, NotRead> {
    use std::io::Read as _;
    let refused = |e: std::io::Error| NotRead::of(path.display(), &e);
    // Asked for once: this can be a runtime's thread, and who has time asks again.
    #[cfg(windows)]
    let opened = {
        use roomler_node_core::no_wait::{Deadline, open_to_read};
        open_to_read(path, Deadline::one_ask())
    };
    #[cfg(not(windows))]
    let opened = std::fs::File::open(path);
    let file = match opened {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(refused(e)),
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(refused)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(format!("{} is too long to be a record", path.display()).into());
    }
    Ok(Some(bytes))
}

/// A fresh file in `folder`, renamed over `name`: a reader sees the old one or the new
/// one, never half of either. `mode`: its Unix mode, whatever the umask.
fn replace_plain(
    folder: &Path,
    name: &str,
    bytes: &[u8],
    mode: Option<u32>,
) -> std::io::Result<()> {
    use std::io::Write as _;
    let fresh = folder.join(format!(".{name}.{}", std::process::id()));
    // What a killed process left under this name; never written through.
    let _ = std::fs::remove_file(&fresh);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&fresh)
        .and_then(|mut file| {
            #[cfg(unix)]
            if let Some(mode) = mode {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(mode))?;
            }
            #[cfg(not(unix))]
            let _ = mode;
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| with_pauses(|| std::fs::rename(&fresh, folder.join(name))));
    if written.is_err() {
        let _ = std::fs::remove_file(&fresh);
    }
    written
}

/// The machine's file: below a folder, and in a file, that only SYSTEM or an
/// administrator can write.
#[cfg(windows)]
fn read_machines(
    program_data: &Path,
    folder: &Path,
    name: &str,
) -> Result<Option<Vec<u8>>, NotRead> {
    use roomler_node_core::{machine_tree::PrivateFolder, no_wait::Deadline};
    let Some(there) = PrivateFolder::open_under(program_data, folder)? else {
        return Ok(None);
    };
    // Asked for once, as in `read_plain`.
    let once = Deadline::one_ask();
    let file = there.read_until(name, "the held release's record", MAX_BYTES, once)?;
    Ok(file.map(|f| f.text.into_bytes()))
}

/// Root's file: a plain file of root's that nobody else can change, in a folder of
/// the same kind. Only root can swap a name in there, so a look by name holds for the
/// read that follows.
#[cfg(unix)]
fn read_roots(folder: &Path, name: &str, uid: u32) -> Result<Option<Vec<u8>>, NotRead> {
    use std::os::unix::fs::MetadataExt;
    let its = |m: &std::fs::Metadata| m.uid() == uid && m.mode() & 0o022 == 0;
    let look = |path: &Path| match std::fs::symlink_metadata(path) {
        Ok(there) => Ok(Some(there)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    };
    let path = folder.join(name);
    let (Some(there), Some(file)) = (look(folder)?, look(&path)?) else {
        return Ok(None);
    };
    if there.is_dir() && its(&there) && file.is_file() && its(&file) {
        read_plain(&path)
    } else {
        Err(format!("{} is not root's alone to change", path.display()).into())
    }
}

/// The records this process goes by: the one it keeps, and the machine's beside it
/// where that is another.
#[derive(Debug, Clone)]
pub struct Store {
    keeps: Option<Place>,
    also: Option<Place>,
}

/// Root's folder for the daemon's own state (`overlay::host_ledger` keeps its there).
#[cfg(target_os = "linux")]
const ROOT_FOLDER: &str = "/var/lib/roomler";
#[cfg(target_os = "macos")]
pub(crate) const ROOT_FOLDER: &str = "/var/db/roomler";

/// #3808 — root's word in a file of its own beside the record, which every account may
/// read and only root can change: the last install on a Mac.
#[cfg(unix)]
pub(crate) fn write_for_every_account(
    folder: &Path,
    name: &str,
    bytes: &[u8],
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let place = Place::Root {
        folder: folder.to_path_buf(),
        uid: 0,
    };
    place.write_file(name, bytes)?;
    // The folder as well: made by a process with a tight umask (`sudo` keeps the
    // person's), it would shut every account out of a file that all may read.
    std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o755))
}

impl Store {
    /// The records of this process's own install.
    pub fn here() -> Self {
        #[cfg(test)]
        if let Some(store) = Self::for_test() {
            return store;
        }
        #[cfg(windows)]
        let per_machine = crate::updater::current_install_flavour()
            == crate::updater::WindowsInstallFlavour::PerMachine;
        #[cfg(not(windows))]
        let per_machine = true;
        Self::of(per_machine)
    }

    /// The records of an install for the whole machine, or of one person's: for the
    /// watcher of an update, whose own path does not say which it is.
    pub fn of(per_machine: bool) -> Self {
        let own = || crate::appdirs::project_dirs().map(|d| Place::Own(d.data_local_dir().into()));
        #[cfg(windows)]
        {
            if !per_machine {
                return Self {
                    keeps: own(),
                    also: None,
                };
            }
            let machine = Place::Machine {
                program_data: crate::appdirs::machine_program_data(),
                folder: crate::appdirs::machine_global_dir().join(MACHINE_FOLDER),
            };
            Self::by_right(crate::win_identity::process_is_elevated(), machine, own)
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let _ = per_machine;
            let root = Place::Root {
                folder: ROOT_FOLDER.into(),
                uid: 0,
            };
            // SAFETY: `geteuid` takes no arguments and cannot fail.
            Self::by_right(unsafe { libc::geteuid() } == 0, root, own)
        }
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        {
            let _ = per_machine;
            Self {
                keeps: own(),
                also: None,
            }
        }
    }

    /// The store [`Self::here`] answers on this thread, if a test set one.
    #[cfg(test)]
    pub(crate) fn for_test() -> Option<Self> {
        STORE_HERE.with(|s| s.borrow().clone())
    }

    #[cfg(test)]
    pub(crate) fn set_for_test(store: Option<Self>) {
        STORE_HERE.with(|s| *s.borrow_mut() = store);
    }

    /// An account's records in `folder`, beside the machine's, which that account cannot
    /// read.
    #[cfg(test)]
    pub(crate) fn beside_a_closed_one(folder: &Path) -> Self {
        let closed = folder.join("machine");
        // A folder in the record's place: no account reads that as a file.
        std::fs::create_dir_all(closed.join(FILE)).expect("a folder");
        Self {
            keeps: Some(Place::Own(folder.to_path_buf())),
            also: Some(Place::Own(closed)),
        }
    }

    /// One account's records, in `folder`.
    #[cfg(test)]
    pub(crate) fn at(folder: &Path) -> Self {
        Self {
            keeps: Some(Place::Own(folder.to_path_buf())),
            also: None,
        }
    }

    /// Who may change the machine keeps the machine's record and reads no other.
    #[cfg(any(windows, unix))]
    fn by_right(may_change_it: bool, machine: Place, own: impl FnOnce() -> Option<Place>) -> Self {
        if may_change_it {
            Self {
                keeps: Some(machine),
                also: None,
            }
        } else {
            Self {
                keeps: own(),
                also: Some(machine),
            }
        }
    }

    /// Every record this process goes by.
    pub fn records(&self) -> Vec<Record> {
        [&self.keeps, &self.also]
            .into_iter()
            .flatten()
            .flat_map(Place::records)
            .collect()
    }

    /// Whether the machine keeps records beside this account's that this account may not
    /// read: what they hold back is then not known here. On Windows the file and its folder
    /// are for SYSTEM and administrators to read, so a signed-in person may not. Not where
    /// another program has the record open for the moment.
    pub fn machines_is_closed(&self) -> bool {
        self.also
            .as_ref()
            .is_some_and(|place| place.read().is_err_and(|why| !in_use(&why)))
    }

    /// Whether another program has one of these records open: what they hold back is then
    /// not known, and a moment later it is.
    pub fn is_in_use(&self) -> bool {
        [&self.keeps, &self.also]
            .into_iter()
            .flatten()
            .any(|place| place.read().is_err_and(|why| in_use(&why)))
    }

    /// The records this process keeps, to be written anew. A file that is read and is not a
    /// record is replaced, or it would switch all this off. `None` where the file is in use:
    /// what it holds back is not known then, and a write could still get through and drop
    /// it. The log says what was `not_done`. It goes on trying `until` then.
    fn kept(&self, until: Instant, not_done: impl std::fmt::Display) -> Option<Vec<Record>> {
        let Some(place) = &self.keeps else {
            return Some(Vec::new());
        };
        match go_on(until, in_use, || place.read()) {
            Ok(records) => Some(records),
            Err(why) if in_use(&why) => {
                tracing::warn!(error = %why, "held release: another program has the record open, so it is left as it is: {not_done}");
                None
            }
            Err(why) => Some(not_read(why)),
        }
    }

    /// Write `records`, and say what became of the one of `version`. It goes on trying
    /// `until` then.
    fn keep(&self, until: Instant, records: &[Record], version: &str) {
        let Some(record) = of(records, version) else {
            return;
        };
        let Some(place) = &self.keeps else {
            tracing::warn!(version = %record.version, "held release: no folder to keep its record in");
            return;
        };
        match go_on(until, in_use_for_a_write, || place.write(records)) {
            Ok(()) if record.holds() => {
                tracing::warn!(version = %record.version, cause = record.cause.code(), tries = record.tries, why = %record.why, "{}", record.sentence());
            }
            Ok(()) => {
                tracing::warn!(version = %record.version, tries = record.tries, of = TRIES, why = %record.why, "the install of this release failed; after {TRIES} failures it is held back");
            }
            Err(e) => {
                tracing::warn!(error = %e, version = %record.version, "held release: its record could not be written; nothing is held back");
            }
        }
    }

    /// Count one failed install. It can take [`PATIENCE`]: not for a runtime's thread.
    pub fn failed(&self, failure: &Failure<'_>) {
        let until = Instant::now() + PATIENCE;
        let not_done = format!("the failed install of {} is not counted", failure.version);
        if let Some(before) = self.kept(until, not_done)
            && let Some(records) = after_failure(&before, failure)
        {
            self.keep(until, &records, failure.version);
        }
    }

    /// This device is about to leave `left` for an older release: a crash loop. It can take
    /// [`PATIENCE`]: not for a runtime's thread.
    pub fn rolled_back(&self, left: &str, why: &str) {
        self.leaves(left, Cause::RolledBack, why);
    }

    fn leaves(&self, left: &str, cause: Cause, why: &str) {
        let until = Instant::now() + PATIENCE;
        let not_done = format!("that this device left {left} is not kept");
        if let Some(before) = self.kept(until, not_done)
            && let Some(records) = after_leaving(&before, left, cause, why, now_unix())
        {
            self.keep(until, &records, left);
        }
    }

    /// The rollback from `left` did not start, so this device never left it. Its own
    /// record goes and no other: nothing was installed that would end those.
    pub fn did_not_leave(&self, left: &str) {
        self.clear(
            |record| parse_version(&record.version) == parse_version(left),
            "its rollback did not start",
        );
    }

    /// This device runs `version`: a record of it, or of an older release, is over.
    /// Not while an installer is at work: an update that fails starts the new release's
    /// service for a moment before its rollback, and this would forget the failures so
    /// far at every try. What an installer at work leaves is looked at again after a
    /// clean run.
    pub fn found_running(&self, version: &str) {
        self.found_running_when(version, || settled(version));
    }

    /// [`Self::found_running`], with the look at what is installed handed in.
    fn found_running_when(&self, version: &str, settled: impl FnOnce() -> bool) {
        if self
            .kept(Instant::now(), NOT_CLEARED)
            .is_some_and(|kept| kept.iter().any(|record| over(record, version)))
            && settled()
        {
            self.done_with(version, "running");
        }
    }

    /// The root update helper put `version` in.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn helper_installed(&self, version: &str) {
        if let Some(place) = &self.keeps
            && let Err(e) = place.write_file(HELPER_FILE, plain(version).as_bytes())
        {
            tracing::warn!(error = %e, %version, "could not note what the update helper installed");
        }
    }

    /// The root update helper starts, and the release installed now is `installed`. An
    /// older one than it put in itself means that somebody put that one back: a
    /// person's daemon that rolled back with `pkexec` or `sudo`, whose own record root
    /// must not go by, or the person. Root alone can do either, and root alone wrote
    /// what it installed, so this is root's own word on it.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn helper_starts(&self, installed: &str) {
        let Some(place) = &self.keeps else { return };
        self.done_with(installed, "installed");
        let noted = place
            .read_file(HELPER_FILE)
            .ok()
            .flatten()
            .and_then(|bytes| String::from_utf8(bytes).ok());
        let Some(noted) = noted else { return };
        if crate::updater::is_newer(&noted, installed) {
            self.leaves(
                &noted,
                Cause::PutBack,
                &format!("{installed} was put back after it"),
            );
            let _ = place.remove(HELPER_FILE);
        }
    }

    /// `version` was installed, or is running: a record of it, or of an older release, is
    /// over. One of a newer release stays.
    pub fn done_with(&self, version: &str, how: &str) {
        self.clear(|record| over(record, version), how);
    }

    fn clear(&self, gone: impl Fn(&Record) -> bool, how: &str) {
        let Some(place) = &self.keeps else { return };
        let Some(kept) = self.kept(Instant::now(), NOT_CLEARED) else {
            return;
        };
        let (gone, stay): (Vec<_>, Vec<_>) = kept.into_iter().partition(gone);
        if gone.is_empty() {
            return;
        }
        let versions: Vec<&str> = gone.iter().map(|r| r.version.as_str()).collect();
        let version = versions.join(", ");
        match place.write(&stay) {
            Ok(()) => {
                tracing::info!(%version, how, "held release: its record is cleared");
            }
            Err(e) => {
                tracing::warn!(error = %e, %version, "held release: its record could not be removed");
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static STORE_HERE: std::cell::RefCell<Option<Store>> = const { std::cell::RefCell::new(None) };
}

/// What [`Store::kept`] says for a caller that would end a record.
const NOT_CLEARED: &str = "no record is cleared";

/// What the root update helper last installed, beside its record.
#[cfg(any(target_os = "linux", test))]
const HELPER_FILE: &str = "update-helper-installed";

/// Whether the release that runs is the one that is installed, with no installer at
/// work that could still take it back.
fn settled(running: &str) -> bool {
    #[cfg(windows)]
    {
        use crate::updater::WindowsInstallFlavour as Runs;
        let per_machine = crate::updater::current_install_flavour() == Runs::PerMachine;
        product_settled(crate::daemon_error::windows_installer_running(), || {
            crate::held_files::is_installed(running, per_machine)
        })
    }
    #[cfg(not(windows))]
    {
        let _ = running;
        watcher_settled(&crate::post_install::last_install_status(), now_unix())
    }
}

/// [`settled`] on Windows: no Windows Installer at work, and the installed product is the
/// release that runs. The program can be a new one whose install is being taken back.
#[cfg(any(windows, test))]
fn product_settled(installer_at_work: bool, runs_the_product: impl FnOnce() -> bool) -> bool {
    !installer_at_work && runs_the_product()
}

/// [`settled`] elsewhere: no install whose watcher can still say how it ended.
#[cfg(any(not(windows), test))]
fn watcher_settled(last: &tunnel_core::localapi::LastInstallStatus, now_unix: u64) -> bool {
    !last.in_progress() || last.never_reported(now_unix)
}

#[cfg(test)]
#[path = "held_release_tests.rs"]
mod tests;
