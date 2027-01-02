// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5053 — a TCP forwarder in front of the test MongoDB that holds the
//! commands a test names: the stand-in for a primary that answers its
//! heartbeats and takes a write, and never acknowledges it (a database under
//! memory pressure stalls its writes before it refuses them).
//!
//! - **pass**: every message flows both ways, as it is.
//! - **hold**: [`MongoStall::hold`] names a command and the collection it
//!   targets (`insert` on `ws_sessions`, `find` on `users`). A client message
//!   whose command document starts with that pair is read whole and not
//!   forwarded, and its connection forwards nothing more from the client
//!   until [`MongoStall::release`]. The socket stays open both ways, so the
//!   driver sees an operation in flight with no answer and no error. Every
//!   other connection, the driver's monitors among them, keeps passing: the
//!   server still answers its heartbeats, and the driver still selects it.
//!   [`MongoStall::hold_where`] names the read's filter too, for a collection that
//!   others read meanwhile. [`MongoStall::hold_next_where`] holds the first such
//!   command alone, for a read that two connections send word for word alike.
//!   [`MongoStall::hold_all`] holds every command on a collection, the reads that a test
//!   makes through the same server among them.
//! - **release**: every held message goes on to the server, late, and the
//!   connection passes again. What the server answers reaches the client if
//!   the client is still there.
//! - **lose**: [`MongoStall::lose_request`] and [`MongoStall::lose_answer`] end
//!   the connection of the next such command, once: before the command reaches
//!   the server, or once the server has carried it out, so that its answer
//!   never reaches the driver. Either way the driver sees a network error, and
//!   only the row says which of the two it was.
//! - **away**: [`MongoStall::go_away`] ends every connection, the monitors' too, and
//!   takes no new one until [`MongoStall::come_back`]: the driver finds no server, and
//!   each operation ends with that error once the driver has looked for as long as its
//!   URL says.
//!
//! The forwarder runs on a runtime of its own, on a thread of its own, so it
//! forwards while the test's thread is busy. A `TestApp`'s teardown does not
//! pass through it: it drops the database at the server's own address, so the
//! two may be dropped in either order (#5238).
//!
//! Dropping the forwarder stops its runtime, which closes its sockets.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bson::Document;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

/// `OP_MSG`, the opcode every command of a current driver travels in.
const OP_MSG: i32 = 2013;
/// The `OP_MSG` flag saying a CRC-32C checksum ends the message.
const CHECKSUM_PRESENT: u32 = 1;
/// The largest message a server accepts (`maxMessageSizeBytes`); a length
/// past it is not a MongoDB message.
const MAX_MESSAGE: usize = 48_000_000;

/// What is held: a command on a collection, and only with these fields in its filter.
struct Hold {
    command: String,
    collection: String,
    filter: Document,
}

impl Hold {
    fn takes(&self, sent: &Command) -> bool {
        self.command == sent.command
            && self.collection == sent.collection
            && (self.filter.is_empty() || sent.asks_for(&self.filter))
    }
}

/// What a connection loses, before it ends.
#[derive(Clone, Copy)]
enum Loss {
    /// The command: the server never reads it.
    Request,
    /// The answer: the server has carried the command out.
    Answer,
}

#[derive(Default)]
struct Shared {
    /// Every command is held.
    all: AtomicBool,
    /// How many of each command came by.
    sent: Mutex<HashMap<String, u64>>,
    /// What is held now.
    holds: Mutex<Vec<Hold>>,
    /// What is held next, each once.
    next: Mutex<Vec<Hold>>,
    /// What is lost next, each once.
    losses: Mutex<Vec<(Hold, Loss)>>,
    /// Messages held so far, released or not.
    held: AtomicU64,
    /// Messages held now, not yet released.
    waiting: AtomicU64,
}

impl Shared {
    fn holds(&self, sent: &Command) -> bool {
        if self.all.load(Ordering::SeqCst) {
            return true;
        }
        // A std mutex, held for the read only, never across an await.
        let holds = self.holds.lock().expect("holds");
        holds.iter().any(|hold| hold.takes(sent))
    }

    /// Whether `sent` is one that is held once, taken off the list: the next
    /// one like it passes.
    fn holds_once(&self, sent: &Command) -> bool {
        let mut next = self.next.lock().expect("next");
        let at = next.iter().position(|hold| hold.takes(sent));
        at.map(|at| next.remove(at)).is_some()
    }

    /// What `sent`'s connection loses, taken off the list.
    fn loss(&self, sent: &Command) -> Option<Loss> {
        let mut losses = self.losses.lock().expect("losses");
        let at = losses.iter().position(|(which, _)| which.takes(sent))?;
        Some(losses.remove(at).1)
    }
}

/// The forwarder. Start it with [`MongoStall::start`], point a server at
/// [`MongoStall::url_for`], then name what to hold.
pub struct MongoStall {
    addr: SocketAddr,
    shared: Arc<Shared>,
    /// Bumped by every release; a held message waits for a bump.
    released: watch::Sender<u64>,
    away: watch::Sender<bool>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl MongoStall {
    /// Listen on a free loopback port and forward every connection to the
    /// MongoDB that `upstream_url` names (its first host).
    pub fn start(upstream_url: &str) -> Self {
        let upstream = host_port(upstream_url);
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind the Mongo forwarder");
        let addr = listener.local_addr().expect("the forwarder's address");
        listener
            .set_nonblocking(true)
            .expect("a non-blocking listener");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("mongo-stall")
            .enable_all()
            .build()
            .expect("the forwarder's runtime");
        let shared = Arc::new(Shared::default());
        let (released, _) = watch::channel(0u64);
        let (away, _) = watch::channel(false);
        runtime.spawn(accept_loop(
            listener,
            upstream,
            shared.clone(),
            released.clone(),
            away.clone(),
        ));
        Self {
            addr,
            shared,
            released,
            away,
            runtime: Some(runtime),
        }
    }

    /// The URL to give a server: `original` with its hosts replaced by the
    /// forwarder's address (credentials, path and options kept), and
    /// `directConnection=true`, so that the driver talks to the forwarder
    /// alone and never to a member the server names.
    pub fn url_for(&self, original: &str) -> String {
        let (scheme, rest) = original.split_once("://").unwrap_or(("mongodb", original));
        assert_eq!(scheme, "mongodb", "the forwarder takes a mongodb:// URL");
        let (authority, tail) = match rest.find(['/', '?']) {
            Some(at) => (&rest[..at], &rest[at..]),
            None => (rest, ""),
        };
        let userinfo = authority
            .rsplit_once('@')
            .map(|(u, _)| format!("{u}@"))
            .unwrap_or_default();
        let (path, query) = match tail.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (tail, None),
        };
        let path = if path.is_empty() { "/" } else { path };
        let query = match query {
            Some(q) if !q.is_empty() => format!("{q}&directConnection=true"),
            _ => "directConnection=true".to_string(),
        };
        format!("mongodb://{userinfo}{}{path}?{query}", self.addr)
    }

    /// Hold every message, from now on, whose command is `command` on
    /// `collection`: `hold("insert", "ws_sessions")`.
    pub fn hold(&self, command: &str, collection: &str) {
        self.hold_where(command, collection, Document::new());
    }

    /// Hold every command on a collection, from now on: a database that takes no query.
    /// The driver's monitors pass, so it is a primary to the driver all the while.
    pub fn hold_all(&self) {
        self.shared.all.store(true, Ordering::SeqCst);
    }

    /// [`hold`](Self::hold), of those alone whose filter has every field of `filter`
    /// with its value: `hold_where("find", "agents", doc! { "_id": id })` holds the
    /// reads of one row, and none that lists it among others.
    pub fn hold_where(&self, command: &str, collection: &str, filter: Document) {
        self.shared.holds.lock().expect("holds").push(Hold {
            command: command.to_string(),
            collection: collection.to_string(),
            filter,
        });
    }

    /// [`hold_where`](Self::hold_where), of the next such command alone: it waits for
    /// the release, and the ones after it pass.
    pub fn hold_next_where(&self, command: &str, collection: &str, filter: Document) {
        self.shared.next.lock().expect("next").push(Hold {
            command: command.to_string(),
            collection: collection.to_string(),
            filter,
        });
    }

    /// End the connection of the next `command` on `collection` before the
    /// server reads it.
    pub fn lose_request(&self, command: &str, collection: &str) {
        self.lose(command, collection, Loss::Request);
    }

    /// End the connection of the next `command` on `collection` once the
    /// server has carried it out, without its answer.
    pub fn lose_answer(&self, command: &str, collection: &str) {
        self.lose(command, collection, Loss::Answer);
    }

    /// [`lose_request`](Self::lose_request), of the next one whose filter has every
    /// field of `filter`, as in [`hold_where`](Self::hold_where).
    pub fn lose_request_where(&self, command: &str, collection: &str, filter: Document) {
        self.lose_where(command, collection, filter, Loss::Request);
    }

    fn lose(&self, command: &str, collection: &str, loss: Loss) {
        self.lose_where(command, collection, Document::new(), loss);
    }

    fn lose_where(&self, command: &str, collection: &str, filter: Document, loss: Loss) {
        let which = Hold {
            command: command.to_string(),
            collection: collection.to_string(),
            filter,
        };
        let mut losses = self.shared.losses.lock().expect("losses");
        losses.push((which, loss));
    }

    /// Whether every loss asked for has been made.
    pub fn lost_all(&self) -> bool {
        self.shared.losses.lock().expect("losses").is_empty()
    }

    /// Forward every held message, late, and hold nothing more.
    pub fn release(&self) {
        self.shared.all.store(false, Ordering::SeqCst);
        self.shared.holds.lock().expect("holds").clear();
        self.shared.next.lock().expect("next").clear();
        self.released.send_modify(|n| *n += 1);
    }

    /// The database is away from now on, for every connection there is and every new one.
    pub fn go_away(&self) {
        self.away.send_replace(true);
    }

    pub fn come_back(&self) {
        self.away.send_replace(false);
    }

    /// How many messages have been held, released or not: proof that the
    /// command a test names was sent.
    pub fn held(&self) -> u64 {
        self.shared.held.load(Ordering::SeqCst)
    }

    /// How many messages of `command` the server has sent so far.
    pub fn sent(&self, command: &str) -> u64 {
        let sent = self.shared.sent.lock().expect("sent");
        sent.get(command).copied().unwrap_or(0)
    }

    /// How many held messages wait for a release now.
    pub fn waiting(&self) -> u64 {
        self.shared.waiting.load(Ordering::SeqCst)
    }
}

impl Drop for MongoStall {
    fn drop(&mut self) {
        // Not a plain drop: a runtime dropped inside the test's own runtime
        // panics. This one stops its tasks, and with them their sockets.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// `host:port` of the first host of a `mongodb://[user:pass@]host[:port][,…][/db][?opts]`
/// URL.
fn host_port(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split(['/', '?']).next().unwrap_or(rest);
    let hosts = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let first = hosts.split(',').next().unwrap_or(hosts);
    if first.contains(':') {
        first.to_string()
    } else {
        format!("{first}:27017")
    }
}

/// Accept connections and forward each to `upstream`.
async fn accept_loop(
    listener: std::net::TcpListener,
    upstream: String,
    shared: Arc<Shared>,
    released: watch::Sender<u64>,
    away: watch::Sender<bool>,
) {
    let listener = TcpListener::from_std(listener).expect("the forwarder's listener");
    loop {
        let Ok((client, _)) = listener.accept().await else {
            continue;
        };
        if *away.borrow() {
            continue;
        }
        let Ok(server) = TcpStream::connect(&upstream).await else {
            // No upstream: close the client, as a refused server would.
            drop(client);
            continue;
        };
        let _ = client.set_nodelay(true);
        let _ = server.set_nodelay(true);
        let (client_rx, client_tx) = client.into_split();
        let (server_rx, server_tx) = server.into_split();
        let answer_lost = Arc::new(AtomicBool::new(false));
        let up = up(
            client_rx,
            server_tx,
            shared.clone(),
            released.subscribe(),
            answer_lost.clone(),
        );
        tokio::spawn(unless(away.subscribe(), up));
        let down = down(server_rx, client_tx, answer_lost);
        tokio::spawn(unless(away.subscribe(), down));
    }
}

/// One side of a connection, until it ends or the database goes away.
async fn unless(mut away: watch::Receiver<bool>, side: impl Future<Output = ()>) {
    tokio::select! {
        () = side => {}
        _ = away.wait_for(|away| *away) => {}
    }
}

/// The client-to-server side of one connection: whole messages, each looked
/// at before it goes on.
async fn up(
    mut from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
    shared: Arc<Shared>,
    mut released: watch::Receiver<u64>,
    answer_lost: Arc<AtomicBool>,
) {
    loop {
        let mut message = vec![0u8; 16];
        if from.read_exact(&mut message).await.is_err() {
            let _ = to.shutdown().await;
            return;
        }
        let length = i32::from_le_bytes(message[..4].try_into().expect("four bytes"));
        let Ok(length) = usize::try_from(length) else {
            return;
        };
        if !(16..=MAX_MESSAGE).contains(&length) {
            return;
        }
        message.resize(length, 0);
        if from.read_exact(&mut message[16..]).await.is_err() {
            let _ = to.shutdown().await;
            return;
        }
        let sent = command_of(&message);
        if let Some(sent) = &sent {
            {
                let mut counts = shared.sent.lock().expect("sent");
                *counts.entry(sent.command.clone()).or_default() += 1;
            }
            // Marked seen first, so a release from here on is not missed.
            released.borrow_and_update();
            let once = shared.holds_once(sent);
            if once || shared.holds(sent) {
                shared.held.fetch_add(1, Ordering::SeqCst);
                shared.waiting.fetch_add(1, Ordering::SeqCst);
                if once && released.changed().await.is_err() {
                    return;
                }
                while shared.holds(sent) {
                    if released.changed().await.is_err() {
                        return;
                    }
                }
                shared.waiting.fetch_sub(1, Ordering::SeqCst);
            }
        }
        match sent.and_then(|sent| shared.loss(&sent)) {
            // The server's side closes with `to`, and the client's after it.
            Some(Loss::Request) => return,
            // Before the command goes on: the next bytes back are its answer.
            Some(Loss::Answer) => answer_lost.store(true, Ordering::SeqCst),
            None => {}
        }
        if to.write_all(&message).await.is_err() {
            return;
        }
    }
}

/// The server-to-client side of one connection: bytes, as they come, up to
/// an answer that is lost.
async fn down(mut from: OwnedReadHalf, mut to: OwnedWriteHalf, answer_lost: Arc<AtomicBool>) {
    let mut bytes = vec![0u8; 16 * 1024];
    while let Ok(n) = from.read(&mut bytes).await {
        if n == 0 || answer_lost.load(Ordering::SeqCst) || to.write_all(&bytes[..n]).await.is_err()
        {
            break;
        }
    }
    let _ = to.shutdown().await;
}

/// The command a client message carries, and the collection it targets: the
/// first element of an `OP_MSG`'s body, when that element is a string
/// (`{insert: "ws_sessions", …}` → `insert` on `ws_sessions`).
struct Command {
    command: String,
    collection: String,
    /// The body, as it came: read only for a hold that names a filter.
    body: Vec<u8>,
}

impl Command {
    /// Whether its filter has every field of `wanted`, with that value.
    fn asks_for(&self, wanted: &Document) -> bool {
        let body = bson::from_slice::<Document>(&self.body).unwrap_or_default();
        let filter = body.get_document("filter").ok();
        filter.is_some_and(|filter| wanted.iter().all(|(k, v)| filter.get(k) == Some(v)))
    }
}

/// The [`Command`] of a client message. `None` for any other message: a legacy
/// opcode, a body that starts otherwise.
fn command_of(message: &[u8]) -> Option<Command> {
    let int = |at: usize| -> Option<i32> {
        Some(i32::from_le_bytes(
            message.get(at..at + 4)?.try_into().ok()?,
        ))
    };
    if int(12)? != OP_MSG {
        return None;
    }
    let flags = int(16)? as u32;
    let end = if flags & CHECKSUM_PRESENT != 0 {
        message.len().checked_sub(4)?
    } else {
        message.len()
    };
    let mut at = 20;
    while at < end {
        let kind = *message.get(at)?;
        at += 1;
        let size = usize::try_from(int(at)?).ok()?;
        match kind {
            // The body: one document, the command.
            0 => {
                let body = message.get(at..at + size)?;
                let (command, collection) = first_string(body)?;
                return Some(Command {
                    command,
                    collection,
                    body: body.to_vec(),
                });
            }
            // A document sequence (an insert's documents): skipped whole.
            1 => at += size,
            _ => return None,
        }
    }
    None
}

/// The key and the value of a BSON document's first element, when that
/// element is a string.
fn first_string(document: &[u8]) -> Option<(String, String)> {
    const STRING: u8 = 0x02;
    if *document.get(4)? != STRING {
        return None;
    }
    let key_end = 5 + document.get(5..)?.iter().position(|b| *b == 0)?;
    let key = std::str::from_utf8(document.get(5..key_end)?).ok()?;
    let len_at = key_end + 1;
    let len = i32::from_le_bytes(document.get(len_at..len_at + 4)?.try_into().ok()?);
    // The length counts the string's closing NUL.
    let len = usize::try_from(len).ok()?.checked_sub(1)?;
    let value = std::str::from_utf8(document.get(len_at + 4..len_at + 4 + len)?).ok()?;
    Some((key.to_string(), value.to_string()))
}

#[cfg(test)]
mod tests {
    use super::{CHECKSUM_PRESENT, Hold, OP_MSG, command_of, host_port};

    /// An `OP_MSG` as a driver frames one: the header, the flags, a document
    /// sequence named `documents` when given, and the command body.
    fn op_msg(body: &bson::Document, documents: &[bson::Document], flags: u32) -> Vec<u8> {
        let mut sections = Vec::new();
        if !documents.is_empty() {
            let mut sequence = b"documents\0".to_vec();
            for d in documents {
                sequence.extend(bson::to_vec(d).expect("a document"));
            }
            sections.push(1u8);
            sections.extend(((sequence.len() + 4) as i32).to_le_bytes());
            sections.extend(sequence);
        }
        sections.push(0u8);
        sections.extend(bson::to_vec(body).expect("the body"));
        let checksum = if flags & CHECKSUM_PRESENT != 0 { 4 } else { 0 };
        let length = 16 + 4 + sections.len() + checksum;
        let mut message = Vec::new();
        message.extend((length as i32).to_le_bytes());
        message.extend(7i32.to_le_bytes());
        message.extend(0i32.to_le_bytes());
        message.extend(OP_MSG.to_le_bytes());
        message.extend(flags.to_le_bytes());
        message.extend(sections);
        message.extend(vec![0u8; checksum]);
        message
    }

    #[test]
    fn reads_the_command_and_its_collection_past_a_document_sequence() {
        let read = |message: &[u8]| command_of(message).map(|c| (c.command, c.collection));
        let insert = bson::doc! { "insert": "ws_sessions", "ordered": true, "$db": "t" };
        let row = bson::doc! { "_id": 1, "ended_at": bson::Bson::Null };
        assert_eq!(
            read(&op_msg(&insert, &[row], 0)),
            Some(("insert".into(), "ws_sessions".into()))
        );
        let find = bson::doc! { "find": "users", "filter": { "_id": 1 }, "limit": 1 };
        assert_eq!(
            read(&op_msg(&find, &[], CHECKSUM_PRESENT)),
            Some(("find".into(), "users".into()))
        );
        // A command whose first element is no string (a heartbeat).
        let hello = bson::doc! { "hello": 1, "$db": "admin" };
        assert_eq!(read(&op_msg(&hello, &[], 0)), None);
        // A legacy opcode, and a message cut short.
        let mut legacy = op_msg(&find, &[], 0);
        legacy[12..16].copy_from_slice(&2004i32.to_le_bytes());
        assert_eq!(read(&legacy), None);
        let cut = op_msg(&find, &[], 0);
        assert_eq!(read(&cut[..cut.len() - 8]), None);
    }

    /// A hold with a filter takes the read of that row, whatever else the read asks, and
    /// neither the one of another row nor one that lists the row among others.
    #[test]
    fn a_hold_can_name_the_row_that_is_read() {
        let hold = Hold {
            command: "find".into(),
            collection: "agents".into(),
            filter: bson::doc! { "_id": 7 },
        };
        let takes = |filter: bson::Document| {
            let find = bson::doc! { "find": "agents", "filter": filter, "$db": "t" };
            hold.takes(&command_of(&op_msg(&find, &[], 0)).expect("a command"))
        };
        assert!(takes(bson::doc! { "_id": 7 }));
        assert!(takes(bson::doc! { "_id": 7, "deleted_at": null }));
        assert!(!takes(bson::doc! { "_id": 8 }));
        assert!(!takes(bson::doc! { "_id": { "$in": [7, 8] } }));
        assert!(!takes(bson::doc! {}));
        let unfiltered = bson::doc! { "find": "agents", "$db": "t" };
        assert!(!hold.takes(&command_of(&op_msg(&unfiltered, &[], 0)).expect("a command")));
    }

    #[test]
    fn host_port_reads_the_first_host_of_every_url_shape() {
        assert_eq!(host_port("mongodb://localhost:27019"), "localhost:27019");
        assert_eq!(
            host_port("mongodb://u:p@127.0.0.1:27019/?authSource=admin"),
            "127.0.0.1:27019"
        );
        assert_eq!(host_port("mongodb://db?x=1"), "db:27017");
        assert_eq!(host_port("mongodb://a:1,b:2/db"), "a:1");
    }
}
