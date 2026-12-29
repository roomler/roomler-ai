//! Roomler patch (#5459): the last flight of a handshake is sent again when the
//! other end repeats its own (RFC 6347 section 4.2.4). Two ends over an
//! in-memory link that loses, holds or copies the datagrams a cell names. The
//! server sends the last flight, its third datagram.

use std::collections::HashSet;
use std::sync::Mutex as StdMutex;

use tokio::task::JoinHandle;

use super::*;
use crate::crypto::Certificate;

const INTERVAL: Duration = Duration::from_millis(200);
const LIMIT: Duration = Duration::from_secs(10);

/// One end's side of the link.
struct Link {
    to_peer: mpsc::UnboundedSender<Vec<u8>>,
    from_peer: Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    /// Every datagram this end sent, lost ones too.
    sent: StdMutex<Vec<Vec<u8>>>,
    /// Which of them are lost, counted from 1.
    lose: HashSet<usize>,
    /// The one that waits and leaves behind the next one.
    late: Option<usize>,
    /// Every send fails from now on.
    broken: AtomicBool,
}

impl Link {
    fn sent(&self) -> usize {
        self.sent.lock().unwrap().len()
    }

    /// How often the last flight went out: a datagram that starts with a
    /// ChangeCipherSpec, which only the server's third does.
    fn last_flights(&self) -> usize {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|d| d[0] == 20)
            .count()
    }
}

#[async_trait]
impl Conn for Link {
    async fn connect(&self, _: SocketAddr) -> UtilResult<()> {
        Ok(())
    }
    async fn recv(&self, buf: &mut [u8]) -> UtilResult<usize> {
        match self.from_peer.lock().await.recv().await {
            Some(d) => {
                buf[..d.len()].copy_from_slice(&d);
                Ok(d.len())
            }
            None => std::future::pending().await,
        }
    }
    async fn recv_from(&self, _: &mut [u8]) -> UtilResult<(usize, SocketAddr)> {
        Err(util::Error::Other("not used".to_owned()))
    }
    async fn send(&self, buf: &[u8]) -> UtilResult<usize> {
        if self.broken.load(Ordering::SeqCst) {
            return Err(util::Error::Other("the link is broken".to_owned()));
        }
        let (nth, held) = {
            let mut sent = self.sent.lock().unwrap();
            sent.push(buf.to_vec());
            let nth = sent.len();
            let held = self
                .late
                .filter(|l| l + 1 == nth)
                .map(|l| sent[l - 1].clone());
            (nth, held)
        };
        if !self.lose.contains(&nth) && self.late != Some(nth) {
            let _ = self.to_peer.send(buf.to_vec());
        }
        if let Some(held) = held {
            let _ = self.to_peer.send(held);
        }
        Ok(buf.len())
    }
    async fn send_to(&self, _: &[u8], _: SocketAddr) -> UtilResult<usize> {
        Err(util::Error::Other("not used".to_owned()))
    }
    fn local_addr(&self) -> UtilResult<SocketAddr> {
        Err(util::Error::Other("not used".to_owned()))
    }
    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }
    async fn close(&self) -> UtilResult<()> {
        Ok(())
    }
    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

#[derive(Default)]
struct Plan {
    client_loses: Vec<usize>,
    server_loses: Vec<usize>,
    server_late: Option<usize>,
}

struct Ends {
    client_link: Arc<Link>,
    server_link: Arc<Link>,
    client: JoinHandle<Result<DTLSConn>>,
    server: JoinHandle<Result<DTLSConn>>,
}

fn dial(plan: Plan) -> Ends {
    let (to_server, at_server) = mpsc::unbounded_channel();
    let (to_client, at_client) = mpsc::unbounded_channel();
    let link = |to_peer, from_peer, lose: Vec<usize>, late| {
        Arc::new(Link {
            to_peer,
            from_peer: Mutex::new(from_peer),
            sent: StdMutex::new(vec![]),
            lose: lose.into_iter().collect(),
            late,
            broken: AtomicBool::new(false),
        })
    };
    let client_link = link(to_server, at_client, plan.client_loses, None);
    let server_link = link(to_client, at_server, plan.server_loses, plan.server_late);
    let end = |conn: Arc<Link>, is_client: bool| {
        tokio::spawn(async move {
            let config = Config {
                certificates: vec![Certificate::generate_self_signed(vec![
                    "localhost".to_owned()
                ])?],
                insecure_skip_verify: true,
                client_auth: ClientAuthType::RequireAnyClientCert,
                flight_interval: INTERVAL,
                ..Default::default()
            };
            DTLSConn::new(conn, config, is_client, None).await
        })
    };
    Ends {
        client: end(Arc::clone(&client_link), true),
        server: end(Arc::clone(&server_link), false),
        client_link,
        server_link,
    }
}

async fn up(who: &str, end: JoinHandle<Result<DTLSConn>>) -> DTLSConn {
    tokio::time::timeout(LIMIT, end)
        .await
        .unwrap_or_else(|_| panic!("the {who} is not up after {LIMIT:?}"))
        .expect("the handshake's task")
        .unwrap_or_else(|e| panic!("the {who}: {e}"))
}

/// No record number goes out twice, the flight sent again included: the other
/// end would take the second for a replay.
fn each_record_has_its_own_number(link: &Link) {
    let mut seen = HashSet::new();
    for datagram in link.sent.lock().unwrap().iter() {
        let mut rest = &datagram[..];
        while !rest.is_empty() {
            // Its epoch and its number.
            assert!(
                seen.insert(rest[3..11].to_vec()),
                "{:?} twice",
                &rest[3..11]
            );
            let len = u16::from_be_bytes([rest[11], rest[12]]) as usize;
            rest = &rest[RECORD_LAYER_HEADER_SIZE + len..];
        }
    }
}

async fn carries(from: &DTLSConn, to: &DTLSConn, what: &[u8]) {
    from.write(what, Some(LIMIT)).await.expect("a write");
    let mut buf = [0u8; 64];
    let n = to.read(&mut buf, Some(LIMIT)).await.expect("a read");
    assert_eq!(&buf[..n], what);
}

#[tokio::test]
async fn test_the_last_flight_lost_once_goes_out_again() {
    let began = Instant::now();
    let ends = dial(Plan {
        server_loses: vec![3],
        ..Default::default()
    });
    let server = up("server", ends.server).await;
    let client = up("client", ends.client).await;
    assert!(began.elapsed() < INTERVAL * 5, "one repeat is enough");
    assert_eq!(ends.server_link.last_flights(), 2, "once, and once again");
    carries(&client, &server, b"ping").await;
    carries(&server, &client, b"pong").await;
}

#[tokio::test]
async fn test_the_last_flight_lost_several_times_goes_out_each_time() {
    let ends = dial(Plan {
        server_loses: vec![3, 4, 5, 6, 7],
        ..Default::default()
    });
    let server = up("server", ends.server).await;
    let client = up("client", ends.client).await;
    assert_eq!(ends.server_link.last_flights(), 6);
    carries(&client, &server, b"ping").await;
    carries(&server, &client, b"pong").await;
    each_record_has_its_own_number(&ends.server_link);
}

#[tokio::test]
async fn test_a_repeat_after_the_applications_data_has_begun_is_answered() {
    let ends = dial(Plan {
        server_loses: vec![3],
        ..Default::default()
    });
    let server = up("server", ends.server).await;
    for _ in 0..3 {
        server.write(b"early", Some(LIMIT)).await.expect("a write");
    }
    assert_eq!(ends.server_link.last_flights(), 1, "no repeat came yet");
    let client = up("client", ends.client).await;
    assert_eq!(ends.server_link.last_flights(), 2);
    carries(&client, &server, b"ping").await;
    // What was sent before the client was up may be lost, as on any datagram
    // link; what follows arrives.
    server.write(b"late", Some(LIMIT)).await.expect("a write");
    let mut buf = [0u8; 64];
    loop {
        let n = client.read(&mut buf, Some(LIMIT)).await.expect("a read");
        match &buf[..n] {
            b"early" => {}
            other => {
                assert_eq!(other, b"late");
                break;
            }
        }
    }
    each_record_has_its_own_number(&ends.server_link);
}

#[tokio::test]
async fn test_each_other_flight_lost_once_is_repeated() {
    for (client_loses, server_loses) in [
        (vec![1], vec![]),
        (vec![2], vec![]),
        (vec![3], vec![]),
        (vec![], vec![1]),
        (vec![], vec![2]),
    ] {
        let ends = dial(Plan {
            client_loses,
            server_loses,
            ..Default::default()
        });
        let server = up("server", ends.server).await;
        let client = up("client", ends.client).await;
        carries(&client, &server, b"ping").await;
        carries(&server, &client, b"pong").await;
    }
}

#[tokio::test]
async fn test_the_last_flight_is_not_sent_again_unasked() {
    let ends = dial(Plan::default());
    let _server = up("server", ends.server).await;
    let _client = up("client", ends.client).await;
    let (client_sent, server_sent) = (ends.client_link.sent(), ends.server_link.sent());
    tokio::time::sleep(INTERVAL * 5).await;
    assert_eq!(
        ends.server_link.sent(),
        server_sent,
        "nothing goes by a timer"
    );
    assert_eq!(ends.client_link.sent(), client_sent);
}

/// Only the other end can ask: a copy of its flight, or one written without the
/// connection's keys, draws nothing.
#[tokio::test]
async fn test_only_the_other_end_draws_the_last_flight_again() {
    let ends = dial(Plan::default());
    let _server = up("server", ends.server).await;
    let _client = up("client", ends.client).await;
    let flight = ends.client_link.sent.lock().unwrap()[2].clone();
    let server_sent = ends.server_link.sent();

    let to_server = &ends.client_link.to_peer;
    to_server.send(flight.clone()).unwrap();
    // The same handshake records under new record numbers: every record of the
    // flight that is not encrypted, up to the ChangeCipherSpec.
    let (mut at, mut unkeyed) = (0, vec![]);
    while flight[at] == 22 && flight[at + 4] == 0 {
        let end = at
            + RECORD_LAYER_HEADER_SIZE
            + u16::from_be_bytes([flight[at + 11], flight[at + 12]]) as usize;
        let mut record = flight[at..end].to_vec();
        record[9] = 1;
        unkeyed.extend(record);
        at = end;
    }
    assert!(!unkeyed.is_empty());
    to_server.send(unkeyed).unwrap();

    tokio::time::sleep(INTERVAL * 3).await;
    assert_eq!(ends.server_link.sent(), server_sent);
}

#[tokio::test]
async fn test_the_last_flight_is_kept_for_its_time_and_no_longer() {
    let ends = dial(Plan {
        server_loses: (3..1000).collect(),
        ..Default::default()
    });
    let server = up("server", ends.server).await;
    tokio::time::sleep(INTERVAL * 5).await;
    let answered = ends.server_link.last_flights() - 1;
    let asked = ends.client_link.sent() - 3;
    assert!(answered >= 2, "the repeats are answered: {answered}");
    assert!(answered <= asked, "{answered} answers to {asked} repeats");

    let long_ago = Instant::now().checked_sub(LAST_FLIGHT_KEPT + INTERVAL);
    server
        .last_flight
        .lock()
        .await
        .as_mut()
        .expect("the flight is kept")
        .first_sent = long_ago.expect("a clock that began earlier");
    let (sent, asked) = (ends.server_link.sent(), ends.client_link.sent());
    tokio::time::sleep(INTERVAL * 5).await;
    assert!(ends.client_link.sent() > asked, "the client still repeats");
    assert_eq!(
        ends.server_link.sent(),
        sent,
        "and is not answered any more"
    );
    assert!(server.last_flight.lock().await.is_none(), "nothing is kept");
    ends.client.abort();
}

#[tokio::test]
async fn test_a_close_lets_go_of_the_last_flight() {
    let ends = dial(Plan {
        server_loses: (3..1000).collect(),
        ..Default::default()
    });
    let server = up("server", ends.server).await;
    assert!(server.last_flight.lock().await.is_some());
    server.close().await.expect("a close");
    assert!(server.last_flight.lock().await.is_none());

    // Both of its tasks end, and with them the last holds of the link.
    drop(server);
    let link = Arc::downgrade(&ends.server_link);
    drop(ends.server_link);
    let freed = tokio::time::timeout(LIMIT, async {
        while link.strong_count() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(freed.is_ok(), "{} holds left", link.strong_count());
    ends.client.abort();
}

#[tokio::test]
async fn test_a_close_on_a_broken_link_lets_go_of_the_last_flight_too() {
    let ends = dial(Plan::default());
    let server = up("server", ends.server).await;
    let _client = up("client", ends.client).await;
    assert!(server.last_flight.lock().await.is_some());
    ends.server_link.broken.store(true, Ordering::SeqCst);
    assert!(server.close().await.is_err(), "its goodbye cannot go out");
    assert!(server.last_flight.lock().await.is_none());
}

/// The last flight is only late, not lost: the client asks, gets it twice, and
/// takes no harm from the second. A client without this patch does the same,
/// since nothing on its side has changed.
#[tokio::test]
async fn test_a_client_that_is_up_passes_over_a_second_last_flight() {
    let ends = dial(Plan {
        server_late: Some(3),
        ..Default::default()
    });
    let server = up("server", ends.server).await;
    let client = up("client", ends.client).await;
    assert_eq!(ends.server_link.last_flights(), 2);
    for _ in 0..3 {
        carries(&client, &server, b"ping").await;
        carries(&server, &client, b"pong").await;
    }
}
