// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-171 — the address at which a server last answered outlives a restart.
//!
//! A start looks the server's name up, and the answer can take as long as whatever
//! keeps it: on a Windows computer whose processors are all taken, the system's own
//! name service gets no turn, and a DNS server can be silent on any system. Meanwhile
//! the server is mostly where it was. So the daemon keeps where its control connection
//! stood, and a start whose lookup has not come back within
//! [`crate::ws_connect::LAST_ADDRESS_AFTER`] dials that address beside the lookup.
//!
//! - **Kept is what a control connection stood on**: TLS by the server's name, then the
//!   websocket. Never what a lookup only said.
//! - **For a server that proves its name.** One reached without TLS, or named by its
//!   address, has nothing kept and nothing dialled ([`crate::ws_connect::proven_by_name`]).
//! - **A stand-in for the lookup, not a second one.** The lookup goes on beside it, each
//!   address is dialled once in a dial, and none once the name is known.
//! - **The file is a hint.** One that is missing, damaged, too large or of a later
//!   version is no answer and no error, and one that cannot be written costs the next
//!   start its hint. It lies beside `config.toml`, and is written as the restart record
//!   there is ([`crate::supervision::write_whole_in`]).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::{debug, info};

/// The file beside the config.
pub const FILE: &str = "server-addresses.json";
/// The version that this build writes, and the only one it reads.
const VERSION: u32 = 1;
/// The most that is read of the file. A full one has about 4 KB.
const AT_MOST_BYTES: u64 = 64 * 1024;
/// The addresses kept for one server: a laptop's office and home, IPv4 and IPv6.
const ADDRESSES_A_SERVER: usize = 4;
/// The servers kept, as many as a config's organizations are likely to have.
const SERVERS: usize = 8;
/// An address that is reached again is written again after this.
const WRITTEN_AGAIN_AFTER: Duration = Duration::from_secs(24 * 3600);
/// Names the file in the log lines.
const SITE: &str = "server addresses";

/// An address at which a control connection stood, and when that was last.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Reached {
    address: SocketAddr,
    at_unix: u64,
}

/// By server (`host:port`), the one reached last first.
type Servers = BTreeMap<String, Vec<Reached>>;

#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    servers: Servers,
}

/// The kept addresses of this daemon's servers. Every clone is the same one. The
/// default keeps nothing and has nothing: a process without a config of its own.
#[derive(Clone, Default)]
pub struct LastAddresses(Option<Arc<Store>>);

struct Store {
    path: PathBuf,
    /// The machine's `%ProgramData%`, where the file is in the machine folder.
    machine: Option<PathBuf>,
    servers: Mutex<Servers>,
    /// One write at a time, so the last one has the newest state.
    writing: Mutex<()>,
}

fn lock<T>(it: &Mutex<T>) -> MutexGuard<'_, T> {
    it.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_unix() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| d.as_secs())
}

impl LastAddresses {
    /// What the last runs kept beside `config_path`.
    pub fn beside(config_path: &Path) -> Self {
        let path = config_path.with_file_name(FILE);
        let machine = crate::supervision::machine_base_of(&path);
        Self::at(path, machine)
    }

    /// [`Self::beside`] for the file at `path`, below `machine` when that is the
    /// machine folder's base.
    fn at(path: PathBuf, machine: Option<PathBuf>) -> Self {
        let servers = read(machine.as_deref(), &path).unwrap_or_else(|why| {
            debug!(path = %path.display(), %why, "{SITE}: nothing kept from the last run");
            Servers::new()
        });
        Self(Some(Arc::new(Store {
            path,
            machine,
            servers: Mutex::new(servers),
            writing: Mutex::default(),
        })))
    }

    /// Where `server` was reached, the last address first, and how long ago that was.
    pub(crate) fn of(&self, server: &str) -> Vec<(SocketAddr, Duration)> {
        let Some(store) = &self.0 else {
            return Vec::new();
        };
        let now = now_unix();
        let ago = |r: &Reached| Duration::from_secs(now.saturating_sub(r.at_unix));
        let servers = lock(&store.servers);
        let kept = servers.get(server).into_iter().flatten();
        kept.map(|r| (r.address, ago(r))).collect()
    }

    /// A control connection to `server` stands on `address`. Written behind the
    /// caller where that is news.
    pub(crate) fn reached(&self, server: &str, address: SocketAddr) {
        let Some(store) = &self.0 else {
            return;
        };
        if note(&mut lock(&store.servers), server, address, now_unix()) {
            let store = Arc::clone(store);
            // On a thread of its own, for a slow disk holds neither the connection
            // nor a stop.
            let write = move || store.write();
            let thread = std::thread::Builder::new().name("last-address".into());
            if let Err(e) = thread.spawn(write) {
                info!(%e, "{SITE}: not written");
            }
        }
    }
}

impl Store {
    fn write(&self) {
        let _one = lock(&self.writing);
        let file = File {
            version: VERSION,
            servers: lock(&self.servers).clone(),
        };
        let written = serde_json::to_vec(&file)
            .map_err(|e| e.to_string())
            .and_then(|body| {
                let durable = crate::supervision::Durable::Bytes;
                let machine = self.machine.as_deref();
                crate::supervision::write_whole_in(machine, &self.path, &body, SITE, durable)
            });
        if let Err(e) = written {
            info!(%e, "{SITE}: not written; the next start has the lookup alone");
        }
    }
}

/// Puts `address` first among `server`'s. Whether the file is to be written: it was not
/// the first, or was reached last a day ago.
fn note(servers: &mut Servers, server: &str, address: SocketAddr, now: u64) -> bool {
    let address = SocketAddr::new(address.ip().to_canonical(), address.port());
    let kept = servers.entry(server.to_string()).or_default();
    if let Some(first) = kept.first()
        && first.address == address
        && now.abs_diff(first.at_unix) < WRITTEN_AGAIN_AFTER.as_secs()
    {
        return false;
    }
    kept.retain(|r| r.address != address);
    let at_unix = now;
    kept.insert(0, Reached { address, at_unix });
    kept.truncate(ADDRESSES_A_SERVER);
    while servers.len() > SERVERS {
        let last = |kept: &Vec<Reached>| kept.first().map_or(0, |r| r.at_unix);
        let oldest = servers
            .iter()
            .filter(|(name, _)| *name != server)
            .min_by_key(|(_, kept)| last(kept))
            .map(|(name, _)| name.clone());
        if let Some(name) = oldest {
            servers.remove(&name);
        }
    }
    true
}

/// The file's content, or why there is none.
fn read(machine: Option<&Path>, path: &Path) -> Result<Servers, String> {
    let bytes = bytes_of(machine, path)?.ok_or("no file")?;
    let file: File = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if file.version != VERSION {
        return Err(format!(
            "version {}, this build reads {VERSION}",
            file.version
        ));
    }
    Ok(file.servers)
}

/// At most [`AT_MOST_BYTES`] of the file, never through a link, and without a wait for
/// another program that has it open.
fn bytes_of(machine: Option<&Path>, path: &Path) -> Result<Option<Vec<u8>>, String> {
    #[cfg(windows)]
    if let Some(base) = machine
        && roomler_node_core::machine_tree::held_switch_on(SITE)
    {
        use roomler_node_core::machine_tree::HeldPath;
        let folder = path.parent().ok_or("no folder")?;
        let held = HeldPath::machine_owned_if_there(base, folder).map_err(|e| e.to_string())?;
        let Some(held) = held else {
            return Ok(None);
        };
        return held
            .read_file(FILE, AT_MOST_BYTES)
            .map_err(|e| e.to_string());
    }
    #[cfg(not(windows))]
    let _ = machine;
    let itself = match std::fs::symlink_metadata(path) {
        Ok(itself) => itself,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if !itself.is_file() || itself.len() > AT_MOST_BYTES {
        return Err(format!("{} bytes, or no plain file", itself.len()));
    }
    #[cfg(windows)]
    let bytes = {
        use roomler_node_core::no_wait::{Deadline, read};
        read(path, Deadline::for_a_start())
    };
    #[cfg(not(windows))]
    let bytes = std::fs::read(path);
    bytes.map(Some).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVER: &str = "server.example:443";
    const DAY: u64 = 24 * 3600;

    /// One of the addresses that are kept for documents.
    fn at(last: u8) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, last], 443))
    }

    /// The next process: nothing in memory, only the file beside the config.
    fn started_in(dir: &Path) -> LastAddresses {
        LastAddresses::beside(&dir.join("config.toml"))
    }

    fn dials(addresses: &LastAddresses, server: &str) -> Vec<SocketAddr> {
        addresses.of(server).into_iter().map(|(at, _)| at).collect()
    }

    /// [`LastAddresses::reached`], with its write done.
    fn reached(addresses: &LastAddresses, server: &str, address: SocketAddr) {
        let store = addresses.0.as_ref().unwrap();
        note(&mut lock(&store.servers), server, address, now_unix());
        store.write();
    }

    /// The address outlives the process that reached it, and the one reached last is
    /// dialled first. Another server's, or the same host's at another port, is not
    /// this one's.
    #[test]
    fn the_next_start_knows_where_the_server_answered() {
        let dir = tempfile::tempdir().unwrap();
        let first = started_in(dir.path());
        assert_eq!(dials(&first, SERVER), []);
        reached(&first, SERVER, at(1));
        reached(&first, SERVER, at(2));
        reached(&first, "other.example:443", at(9));

        let next = started_in(dir.path());
        assert_eq!(dials(&next, SERVER), [at(2), at(1)]);
        assert_eq!(dials(&next, "server.example:8443"), []);
        assert_eq!(dials(&next, "other.example:443"), [at(9)]);
        // And no other file is left beside it.
        let files = std::fs::read_dir(dir.path()).unwrap();
        let names: Vec<_> = files.map(|f| f.unwrap().file_name()).collect();
        assert_eq!(names, [FILE]);
    }

    /// The write goes on behind the caller, and comes to an end.
    #[test]
    fn an_address_that_is_reached_is_written_behind_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        started_in(dir.path()).reached(SERVER, at(1));
        let since = std::time::Instant::now();
        while dials(&started_in(dir.path()), SERVER) != [at(1)] {
            assert!(since.elapsed() < Duration::from_secs(20), "never written");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The file is written when it would say something new: not for each connection.
    #[test]
    fn the_file_is_written_for_news_and_once_a_day() {
        let mut servers = Servers::new();
        let now = 1_800_000_000;
        assert!(note(&mut servers, SERVER, at(1), now));
        assert!(!note(&mut servers, SERVER, at(1), now + DAY - 1));
        assert!(note(&mut servers, SERVER, at(1), now + DAY));
        assert!(note(&mut servers, SERVER, at(2), now + DAY));
        assert!(note(&mut servers, SERVER, at(1), now + DAY), "the last one");
        // A clock that was wrong for a while does not hold the time for good.
        assert!(note(&mut servers, SERVER, at(1), now - 30 * DAY));
        // An IPv4 address that a dual-stack socket reports as IPv6 is the same one.
        let SocketAddr::V4(v4) = at(1) else {
            unreachable!()
        };
        let mapped = SocketAddr::from((v4.ip().to_ipv6_mapped(), 443));
        assert!(!note(&mut servers, SERVER, mapped, now - 30 * DAY));
        let kept: Vec<_> = servers[SERVER].iter().map(|r| r.address).collect();
        assert_eq!(kept, [at(1), at(2)]);
    }

    /// The file has a bound: the addresses of a server, and the servers. What goes is
    /// what was reached longest ago.
    #[test]
    fn what_is_kept_has_a_bound() {
        let mut servers = Servers::new();
        for last in 1..=9 {
            note(&mut servers, SERVER, at(last), u64::from(last));
        }
        let kept: Vec<_> = servers[SERVER].iter().map(|r| r.address).collect();
        assert_eq!(kept, [at(9), at(8), at(7), at(6)]);
        for n in 1..=9u64 {
            note(&mut servers, &format!("s{n}.example:443"), at(1), 100 + n);
        }
        let names: Vec<_> = servers.keys().map(String::as_str).collect();
        let wanted: Vec<_> = (2..=9).map(|n| format!("s{n}.example:443")).collect();
        assert_eq!(names, wanted);
    }

    /// A file that cannot be used is no answer and no error, and the next address that
    /// is reached makes it a good one again.
    #[test]
    fn a_file_that_cannot_be_used_is_no_answer() {
        let dir = tempfile::tempdir().unwrap();
        reached(&started_in(dir.path()), SERVER, at(1));
        let path = dir.path().join(FILE);
        let good = std::fs::read_to_string(&path).unwrap();
        assert!(good.contains(r#""version":1"#), "{good}");

        let too_large = format!("{good}{}", " ".repeat(AT_MOST_BYTES as usize));
        for bad in [
            "",
            "{not json",
            &good[..good.len() / 2],
            &good.replace(r#""version":1"#, r#""version":2"#),
            &good.replace("192.0.2.1:443", "server.example"),
            &too_large,
        ] {
            std::fs::write(&path, bad).unwrap();
            let started = started_in(dir.path());
            assert_eq!(dials(&started, SERVER), [], "{:.80}", bad);
            reached(&started, SERVER, at(2));
            assert_eq!(dials(&started_in(dir.path()), SERVER), [at(2)]);
        }
        // Nor is a folder of that name, and then nothing can be written.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let started = started_in(dir.path());
        assert_eq!(dials(&started, SERVER), []);
        reached(&started, SERVER, at(2));
    }

    /// A link at the file's name is not followed: neither read through, nor written
    /// through. The write puts the file in its place.
    #[cfg(unix)]
    #[test]
    fn a_link_at_the_files_name_is_not_followed() {
        let (dir, away) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        reached(&started_in(away.path()), SERVER, at(1));
        let there = away.path().join(FILE);
        let was = std::fs::read(&there).unwrap();
        std::os::unix::fs::symlink(&there, dir.path().join(FILE)).unwrap();

        let started = started_in(dir.path());
        assert_eq!(dials(&started, SERVER), []);
        reached(&started, SERVER, at(2));
        assert_eq!(std::fs::read(&there).unwrap(), was);
        assert_eq!(dials(&started_in(dir.path()), SERVER), [at(2)]);
    }

    /// In the machine folder the file is written and read below the folder that the
    /// walk holds: with a junction in the folder's place nothing is read or written
    /// where it leads. The file is SYSTEM's and the administrators' alone.
    #[cfg(windows)]
    #[test]
    fn in_the_machine_folder_the_file_is_sealed_and_never_behind_a_link() {
        use roomler_node_core::machine_tree::test_support::*;
        if !elevated_or_skip("the server addresses beside a junction") {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let pd = program_data(root.path());
        let parent = pd.join("roomler");
        std::fs::create_dir(&parent).unwrap();
        assert!(icacls(&parent, &["/setowner", "*S-1-5-32-544"]));
        let folder = parent.join("roomler");
        let started = || LastAddresses::at(folder.join(FILE), Some(pd.clone()));

        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        reached(&started_in(&elsewhere), SERVER, at(1));
        let was = std::fs::read(elsewhere.join(FILE)).unwrap();
        junction(&folder, &elsewhere);
        assert_eq!(dials(&started(), SERVER), []);
        reached(&started(), SERVER, at(2));
        assert_eq!(std::fs::read(elsewhere.join(FILE)).unwrap(), was);

        std::fs::remove_dir(&folder).unwrap();
        std::fs::create_dir(&folder).unwrap();
        assert!(icacls(&folder, &["/setowner", "*S-1-5-32-544"]));
        reached(&started(), SERVER, at(2));
        assert_eq!(dials(&started(), SERVER), [at(2)]);
        let got = sddl(&folder.join(FILE));
        let mut entries = aces(&got);
        entries.sort();
        assert!(
            owner(&got) == "BA" && protected(&got) && entries == ["A;;FA;;;BA", "A;;FA;;;SY"],
            "{got}"
        );
    }
}
