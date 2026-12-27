// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #3840 — a TCP forwarder in front of a real Redis that can be told to stop
//! answering without closing a socket: the stand-in for a Redis node lost
//! without a TCP reset (a dropped network path, a frozen machine).
//!
//! - **pass**: bytes flow both ways.
//! - **swallow**: every byte read from either side is dropped and every socket
//!   stays open. This process's kernel keeps acknowledging what the client
//!   sends, as the kernel of a frozen Redis does, so the client's TCP stack
//!   never reports an error. A connection that dropped a byte never forwards
//!   again: a live TCP connection loses no byte, so one that did stands for a
//!   node that is gone. A connection accepted while swallowing is swallowed the
//!   same way, from its first byte.
//! - **one delayed reply**: the answer to one certain request, named by bytes
//!   of it (a key, a channel), is held for the given time, a slow answer that
//!   still arrives.
//! - **any delayed reply**: the same for the next chunk Redis sends on any
//!   connection. A server's own heartbeats ask too, so it is for a test that
//!   means no certain answer.
//! - **refuse**, then **listen again**: a Redis process that went away and
//!   came back. Every connection is closed, and every new one refused on the
//!   same port, until it listens again.
//! - **stop reading**: what clients send is no longer read, and nothing is
//!   closed, so a client's writes fill its socket, then its own queue.
//!
//! Dropping the forwarder aborts every task it started, which closes its
//! sockets.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::task::JoinHandle;

#[derive(Default)]
struct Shared {
    swallow: AtomicBool,
    stop_reading: AtomicBool,
    delay_next_reply_ms: AtomicU64,
    wanted: Mutex<Option<Wanted>>,
    delayed: AtomicU64,
    accepted: AtomicU64,
    /// #3952 — accepted client connections the client has not closed yet.
    live: AtomicU64,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

/// The request whose answer is to wait: the first one with these bytes in it.
struct Wanted {
    bytes: Vec<u8>,
    delay: Duration,
}

/// What the two directions of one connection share.
#[derive(Default)]
struct Conn {
    /// A byte was dropped: it never forwards again.
    lost: AtomicBool,
    /// The wanted request went out on it: its next reply waits this long.
    delay_reply_ms: AtomicU64,
}

/// One accepted client connection that its client has not closed. It is held
/// by the connection's client-to-Redis pump, so a close by the client, or an
/// abort of the pump, gives it back.
struct LiveConn(Arc<Shared>);

impl LiveConn {
    fn new(shared: Arc<Shared>) -> Self {
        shared.live.fetch_add(1, Ordering::SeqCst);
        Self(shared)
    }
}

impl Drop for LiveConn {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Shared {
    fn keep(&self, task: JoinHandle<()>) {
        // A std mutex, held for the push only, never across an await.
        self.tasks.lock().expect("forwarder task list").push(task);
    }

    /// Does the wanted request end in `chunk`, the next bytes of one client?
    /// `before` holds what of it the client's chunks before this one may have
    /// begun. The first connection to complete it takes it.
    fn asked_for(&self, before: &mut Vec<u8>, chunk: &[u8]) -> Option<Duration> {
        let mut wanted = self.wanted.lock().expect("the wanted request");
        let Some(want) = wanted.as_ref() else {
            before.clear();
            return None;
        };
        before.extend_from_slice(chunk);
        if before.windows(want.bytes.len()).any(|w| w == want.bytes) {
            before.clear();
            return wanted.take().map(|want| want.delay);
        }
        let begun = before.len().min(want.bytes.len() - 1);
        before.drain(..before.len() - begun);
        None
    }
}

/// The forwarder. Start it with [`RedisBlackout::start`], point a server at
/// [`RedisBlackout::url_for`], then flip it.
pub struct RedisBlackout {
    addr: SocketAddr,
    upstream: String,
    shared: Arc<Shared>,
    /// The accept loop while listening; `None` while refusing.
    accept: Mutex<Option<JoinHandle<()>>>,
    /// The port while refusing: bound and not listening, so every connection
    /// attempt is refused and no other listener can take the port.
    held: Mutex<Option<TcpSocket>>,
}

/// The test Redis the integration lane uses: `ROOMLER__REDIS__URL`, else the
/// default `test_settings` names.
pub fn test_redis_url() -> String {
    std::env::var("ROOMLER__REDIS__URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string())
}

/// `host:port` of a `redis://[user:pass@]host:port[/db]` URL.
fn host_port(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split('/').next().unwrap_or(rest);
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{host_port}:6379")
    }
}

impl RedisBlackout {
    /// Listen on a free loopback port and forward every connection to the
    /// Redis that `upstream_url` names.
    pub async fn start(upstream_url: &str) -> Self {
        let upstream = host_port(upstream_url);
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the forwarder");
        let addr = listener.local_addr().expect("forwarder address");
        let shared = Arc::new(Shared::default());
        let accept = accept_loop(listener, upstream.clone(), shared.clone());
        Self {
            addr,
            upstream,
            shared,
            accept: Mutex::new(Some(accept)),
            held: Mutex::new(None),
        }
    }

    /// The URL to give a server: `original` with its host and port replaced
    /// by the forwarder's (credentials and database index kept).
    pub fn url_for(&self, original: &str) -> String {
        let (scheme, rest) = original.split_once("://").unwrap_or(("redis", original));
        let (authority, path) = match rest.split_once('/') {
            Some((a, p)) => (a, format!("/{p}")),
            None => (rest, String::new()),
        };
        let userinfo = authority
            .rsplit_once('@')
            .map(|(u, _)| format!("{u}@"))
            .unwrap_or_default();
        format!("{scheme}://{userinfo}{}{path}", self.addr)
    }

    /// Stop answering: drop every byte in both directions, close nothing.
    pub fn swallow(&self) {
        self.shared.swallow.store(true, Ordering::SeqCst);
    }

    /// Answer again, on connections that never lost a byte and on new ones.
    pub fn pass(&self) {
        self.shared.swallow.store(false, Ordering::SeqCst);
    }

    /// Hold the next chunk Redis sends on any connection for `delay`, then
    /// deliver it. For a test that means no certain answer: one that does uses
    /// [`RedisBlackout::delay_reply_to`].
    pub fn delay_next_reply(&self, delay: Duration) {
        self.shared
            .delay_next_reply_ms
            .store(delay.as_millis() as u64, Ordering::SeqCst);
    }

    /// Hold the answer to the next request that has `what` in it, a key or a
    /// channel, for `delay`, then deliver it. The other connections go on. On the
    /// same connection every answer behind it waits too, as Redis answers in
    /// order; and where a request before it is still open, that one's answer is
    /// what waits first, and this one's behind it, for no less than `delay`.
    pub fn delay_reply_to(&self, what: impl AsRef<[u8]>, delay: Duration) {
        let bytes = what.as_ref().to_vec();
        assert!(!bytes.is_empty(), "name the request");
        *self.shared.wanted.lock().expect("the wanted request") = Some(Wanted { bytes, delay });
    }

    /// How many answers [`RedisBlackout::delay_reply_to`] has held and then
    /// delivered. A test asks, because a name that no request has any more
    /// would leave it without the wait it was written for.
    pub fn delayed(&self) -> u64 {
        self.shared.delayed.load(Ordering::SeqCst)
    }

    /// How many client connections the forwarder has accepted.
    pub fn accepted(&self) -> u64 {
        self.shared.accepted.load(Ordering::SeqCst)
    }

    /// #3952 — how many of the accepted client connections are still open
    /// from the client's side: a client that drops a connection, a deaf one
    /// included, gives its count back.
    pub fn live(&self) -> u64 {
        self.shared.live.load(Ordering::SeqCst)
    }

    /// Go away as a Redis process that stops does: close every connection
    /// (each client sees the close) and refuse every new one on the same port
    /// until [`RedisBlackout::listen_again`]. Returns once the port refuses.
    pub async fn refuse(&self) {
        let accept = self.accept.lock().expect("accept loop").take();
        if let Some(accept) = accept {
            accept.abort();
            // Wait until the task, and with it the listener, is gone.
            let _ = accept.await;
        }
        let tasks: Vec<_> = self
            .shared
            .tasks
            .lock()
            .expect("forwarder task list")
            .drain(..)
            .collect();
        for task in tasks {
            task.abort();
            let _ = task.await;
        }
        let socket = TcpSocket::new_v4().expect("a socket for the port");
        socket.set_reuseaddr(true).expect("SO_REUSEADDR");
        socket.bind(self.addr).expect("hold the forwarder's port");
        *self.held.lock().expect("held port") = Some(socket);
    }

    /// Listen again on the same port, as a Redis that restarted does.
    pub fn listen_again(&self) {
        let socket = self
            .held
            .lock()
            .expect("held port")
            .take()
            .expect("refuse() first");
        let listener = socket.listen(1024).expect("listen again on the port");
        let accept = accept_loop(listener, self.upstream.clone(), self.shared.clone());
        *self.accept.lock().expect("accept loop") = Some(accept);
    }

    /// Stop reading what clients send, on every connection, and close
    /// nothing.
    pub fn stop_reading(&self) {
        self.shared.stop_reading.store(true, Ordering::SeqCst);
    }
}

impl Drop for RedisBlackout {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.accept.lock()
            && let Some(accept) = slot.take()
        {
            accept.abort();
        }
        if let Ok(tasks) = self.shared.tasks.lock() {
            for t in tasks.iter() {
                t.abort();
            }
        }
    }
}

/// Accept connections and forward each to `upstream`.
fn accept_loop(listener: TcpListener, upstream: String, shared: Arc<Shared>) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                continue;
            };
            shared.accepted.fetch_add(1, Ordering::SeqCst);
            let Ok(server) = TcpStream::connect(&upstream).await else {
                // No upstream: close the client, as a refused Redis would.
                drop(client);
                continue;
            };
            let _ = client.set_nodelay(true);
            let _ = server.set_nodelay(true);
            let conn = Arc::new(Conn::default());
            let (client_rx, client_tx) = client.into_split();
            let (server_rx, server_tx) = server.into_split();
            let live = LiveConn::new(shared.clone());
            let up = tokio::spawn({
                let (shared, conn) = (shared.clone(), conn.clone());
                async move {
                    let _live = live;
                    pump(client_rx, server_tx, shared, conn, false).await;
                }
            });
            let down = tokio::spawn(pump(server_rx, client_tx, shared.clone(), conn, true));
            shared.keep(up);
            shared.keep(down);
        }
    })
}

/// One direction of one connection. `reply` marks the Redis-to-client side,
/// the one a delayed reply applies to.
async fn pump(
    mut from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
    shared: Arc<Shared>,
    conn: Arc<Conn>,
    reply: bool,
) {
    let mut buf = vec![0u8; 16 * 1024];
    let mut before = Vec::new();
    loop {
        while !reply && shared.stop_reading.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => {
                // The peer closed: pass the close on, unless this connection
                // stands for a node that is gone (a gone node says nothing).
                if !conn.lost.load(Ordering::SeqCst) {
                    let _ = to.shutdown().await;
                }
                return;
            }
            Ok(n) => n,
        };
        if reply {
            let any = shared.delay_next_reply_ms.swap(0, Ordering::SeqCst);
            let this = conn.delay_reply_ms.swap(0, Ordering::SeqCst);
            if any.max(this) > 0 {
                tokio::time::sleep(Duration::from_millis(any.max(this))).await;
            }
            if this > 0 {
                shared.delayed.fetch_add(1, Ordering::SeqCst);
            }
        } else if let Some(delay) = shared.asked_for(&mut before, &buf[..n]) {
            // Before the bytes go on, or the answer could be here first.
            conn.delay_reply_ms
                .store(delay.as_millis() as u64, Ordering::SeqCst);
        }
        if shared.swallow.load(Ordering::SeqCst) || conn.lost.load(Ordering::SeqCst) {
            conn.lost.store(true, Ordering::SeqCst);
            continue;
        }
        if to.write_all(&buf[..n]).await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{RedisBlackout, host_port, test_redis_url};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const HELD: Duration = Duration::from_millis(700);

    /// A GET of `key` as it goes over the wire.
    fn get(key: &str) -> String {
        format!("*2\r\n$3\r\nGET\r\n${}\r\n{key}\r\n", key.len())
    }

    /// Send `parts` one after another, and wait for `answers` keys that are not
    /// there. How long that took from the last part on.
    async fn ask(fwd: &RedisBlackout, parts: &[&str], answers: usize) -> Duration {
        let mut conn = tokio::net::TcpStream::connect(fwd.addr).await.unwrap();
        conn.set_nodelay(true).unwrap();
        let mut sent = Instant::now();
        for (n, part) in parts.iter().enumerate() {
            if n > 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            sent = Instant::now();
            conn.write_all(part.as_bytes()).await.unwrap();
        }
        let mut got = vec![0u8; answers * "$-1\r\n".len()];
        conn.read_exact(&mut got).await.unwrap();
        assert_eq!(got, "$-1\r\n".repeat(answers).as_bytes());
        sent.elapsed()
    }

    /// The request is found where one read of it ends inside the key, where
    /// several go out at once, and where it is not the first with a part of
    /// the key. One without the key is not held, and neither is a second one
    /// with it.
    #[tokio::test]
    async fn the_named_request_is_found_however_it_is_sent() {
        let fwd = RedisBlackout::start(&test_redis_url()).await;
        let key = format!("roomler:test:named:{}", uuid::Uuid::new_v4().simple());
        let (whole, other) = (get(&key), get("roomler:test:named:another"));
        let middle = whole.len() - 12;
        let last = whole.len() - "\r\n".len();
        let both = format!("{other}{whole}{other}");
        for (parts, answers) in [
            (vec![whole.as_str()], 1),
            (vec![&whole[..middle], &whole[middle..]], 1),
            (vec![&whole[..last], &whole[last..]], 1),
            (
                vec![&whole[..middle], &whole[middle..last], &whole[last..]],
                1,
            ),
            (vec![both.as_str()], 3),
            (vec![other.as_str(), whole.as_str()], 2),
        ] {
            let before = fwd.delayed();
            fwd.delay_reply_to(&key, HELD);
            let took = ask(&fwd, &[&other], 1).await;
            assert!(took < HELD, "another key took {took:?}");
            assert_eq!(fwd.delayed(), before);
            let took = ask(&fwd, &parts, answers).await;
            assert!(took >= HELD, "{parts:?} took {took:?}");
            assert_eq!(fwd.delayed(), before + 1, "{parts:?}");
            let took = ask(&fwd, &[&whole], 1).await;
            assert!(took < HELD, "the next one took {took:?}");
        }
    }

    #[test]
    fn host_port_reads_every_url_shape_the_lane_uses() {
        assert_eq!(host_port("redis://localhost:6394"), "localhost:6394");
        assert_eq!(host_port("redis://127.0.0.1:6379/0"), "127.0.0.1:6379");
        assert_eq!(
            host_port("redis://:secret@10.0.0.5:6380/2"),
            "10.0.0.5:6380"
        );
        assert_eq!(host_port("redis://redis"), "redis:6379");
    }
}
