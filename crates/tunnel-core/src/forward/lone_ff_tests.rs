// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5426: a lone `0xFF` byte of a program's is data over `webrtc-dc-v1`, not
//! the end of its stream. Real pairs of data channels on loopback, each end on
//! this release or on an older one ([`released`]).

use super::tests::{open_dc_pair, tcp_pair};
use super::*;
use crate::transport::webrtc_dc::TunnelPeer;
use std::time::Duration;

/// The lone byte.
const FF: &[u8] = HALF_CLOSE_MAGIC;
/// Between two writes that no read takes together, and that no wait of the pump
/// joins: the issue's own pause.
const APART: Duration = Duration::from_millis(300);
/// For anything that is to happen: far above what it takes, below a hang.
const BOUND: Duration = Duration::from_secs(10);

/// The data-channel ends as agent-v0.4.271 has them, copied from that tag with
/// their comments left out: the reader (`FlowDemux::install`), the sender
/// (`pump_tcp_to_dc`) and what writes to the local socket (`pump_dc_to_tcp`).
/// Every release from agent-v0.3.0-rc.44, the first with data channels, to that
/// one reads a frame by the same rule: a payload that is the marker's byte ends
/// the flow, whatever the message's type, and any other payload is data.
mod released {
    use super::*;

    pub(super) async fn install(
        dc: Arc<RTCDataChannel>,
        session: Option<Arc<SessionThroughput>>,
    ) -> FlowDemux {
        let flows: FlowMap = Arc::new(Mutex::new(HashMap::new()));
        let flows_for_handler = Arc::clone(&flows);
        dc.on_message(Box::new(move |msg: DataChannelMessage| {
            let flows = Arc::clone(&flows_for_handler);
            Box::pin(async move {
                let Some((flow_id, payload)) = mux::decode(&msg.data) else {
                    warn!(
                        len = msg.data.len(),
                        "tunnel DC message too short for flow_id prefix"
                    );
                    return;
                };
                if flow_id == KEEPALIVE_FLOW_ID {
                    trace!("tunnel DC idle keepalive received");
                    return;
                }
                if payload == HALF_CLOSE_MAGIC {
                    trace!(flow_id, "tunnel flow half-close marker received");
                    end_at_marker(&flows, flow_id).await;
                    return;
                }
                let entry = {
                    let map = flows.lock().await;
                    map.get(&flow_id).cloned()
                };
                let Some((tx, stats)) = entry else {
                    trace!(
                        flow_id,
                        len = payload.len(),
                        "tunnel DC message for unregistered flow — dropping"
                    );
                    return;
                };
                stats
                    .dc_recv_bytes
                    .fetch_add(payload.len() as u64, Ordering::Relaxed);
                stats.moved();
                if let Err(e) = tx.send(Bytes::copy_from_slice(payload)).await {
                    debug!(flow_id, %e, "tunnel flow mailbox closed; dropping payload");
                }
            })
        }));
        FlowDemux { dc, flows, session }
    }

    pub(super) async fn pump_tcp_to_dc(
        mut read_half: tokio::net::tcp::OwnedReadHalf,
        dc: Arc<RTCDataChannel>,
        flow_id: u32,
        resume: Arc<Notify>,
        on_local_eof: HalfCloseSink,
        stats: Arc<FlowStats>,
    ) -> CloseReason {
        let mut buf = vec![0u8; CHUNK_BYTES - mux::FLOW_ID_HEADER_BYTES];
        loop {
            let mut paused_wakeups: u64 = 0;
            loop {
                let buffered = dc.buffered_amount().await;
                if buffered <= HIGH_WATER_MARK_BYTES {
                    if paused_wakeups > 0 {
                        info!(
                            flow_id,
                            buffered,
                            wakeups = paused_wakeups,
                            "tunnel pump resumed — buffered drained below HIGH_WATER"
                        );
                    }
                    break;
                }
                if paused_wakeups == 0 {
                    info!(
                        flow_id,
                        buffered,
                        high_water = HIGH_WATER_MARK_BYTES,
                        "tunnel pump paused — buffered above HIGH_WATER, awaiting bufferedAmountLow"
                    );
                } else if paused_wakeups.is_multiple_of(8) {
                    info!(
                        flow_id,
                        buffered,
                        wakeups = paused_wakeups,
                        "tunnel pump STILL paused — bufferedAmountLow has not fired \
                         (possible sender wedge)"
                    );
                }
                paused_wakeups += 1;
                tokio::select! {
                    _ = resume.notified() => {}
                    _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {
                    }
                }
            }

            let n = match read_half.read(&mut buf).await {
                Ok(0) => {
                    let marker = mux::encode(flow_id, HALF_CLOSE_MAGIC);
                    if let Err(e) = dc.send(&Bytes::from(marker)).await {
                        debug!(flow_id, %e, "tunnel pump half-close marker send failed");
                    }
                    (on_local_eof)(flow_id);
                    return CloseReason::Eof;
                }
                Ok(n) => n,
                Err(e) => {
                    debug!(flow_id, %e, "tunnel pump TCP read error");
                    let marker = mux::encode(flow_id, HALF_CLOSE_MAGIC);
                    let _ = dc.send(&Bytes::from(marker)).await;
                    (on_local_eof)(flow_id);
                    return CloseReason::IoError;
                }
            };
            stats.tcp_read_bytes.fetch_add(n as u64, Ordering::Relaxed);
            stats.moved();
            stats.add_session_out(n as u64);

            let framed = mux::encode(flow_id, &buf[..n]);
            let framed_len = framed.len();
            if let Err(e) = dc.send(&Bytes::from(framed)).await {
                debug!(flow_id, %e, "tunnel pump DC send error");
                return CloseReason::IoError;
            }
            stats
                .dc_send_bytes
                .fetch_add(framed_len as u64, Ordering::Relaxed);
        }
    }

    pub(super) async fn pump_dc_to_tcp(
        local: &mut UntilEnd,
        from_dc: &mut mpsc::Receiver<Bytes>,
        flow_id: u32,
        stats: Arc<FlowStats>,
    ) -> CloseReason {
        loop {
            let chunk = match from_dc.recv().await {
                Some(c) => c,
                None if !stats.peer_ended.load(Ordering::SeqCst) => {
                    debug!(flow_id, "tunnel pump: the flow was let go before its end");
                    return CloseReason::ServerTerminated;
                }
                None => {
                    if let Err(e) = local.finish().await {
                        debug!(flow_id, %e, "tunnel pump TCP shutdown after EOF failed");
                    }
                    return CloseReason::Eof;
                }
            };
            stats
                .mailbox_depth
                .store(from_dc.len() as u64, Ordering::Relaxed);
            let chunk_len = chunk.len();
            if let Err(e) = local.write_all(&chunk).await {
                debug!(flow_id, %e, "tunnel pump TCP write error");
                return CloseReason::IoError;
            }
            stats
                .tcp_write_bytes
                .fetch_add(chunk_len as u64, Ordering::Relaxed);
            stats.add_session_in(chunk_len as u64);
        }
    }
}

/// What an end of the session runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Release {
    This,
    Older,
}
use Release::{Older, This};

/// A session between a client and an exit, whose flows ride channel 0.
struct Session {
    peers: [TunnelPeer; 2],
    ends: [(Release, FlowDemux); 2],
    flows: u32,
}

impl Session {
    async fn open([client, exit]: [Release; 2]) -> Self {
        let (offerer, answerer) = open_dc_pair().await;
        let ends = [
            (client, Self::demux(client, &offerer).await),
            (exit, Self::demux(exit, &answerer).await),
        ];
        Session {
            peers: [offerer, answerer],
            ends,
            flows: 0,
        }
    }

    async fn demux(release: Release, peer: &TunnelPeer) -> FlowDemux {
        let dc = peer.dc(0).unwrap();
        match release {
            This => FlowDemux::install(dc, None).await,
            Older => released::install(dc, None).await,
        }
    }

    /// A flow of its own: the app's socket at the client, the target's at the exit.
    async fn flow(&mut self) -> [TcpStream; 2] {
        self.flows += 1;
        let flow_id = self.flows;
        // Both ends hold the flow before either sends.
        let mut held = Vec::new();
        for (release, demux) in &self.ends {
            held.push((*release, demux.dc(), demux.register(flow_id).await));
        }
        let mut programs = Vec::new();
        for (release, dc, (from_dc, stats)) in held {
            let (program, daemon) = tcp_pair().await;
            program.set_nodelay(true).unwrap();
            tokio::spawn(run_end(release, daemon, dc, flow_id, from_dc, stats));
            programs.push(program);
        }
        programs.try_into().unwrap()
    }

    async fn close(self) {
        for peer in self.peers {
            peer.close().await;
        }
    }
}

/// One end of a flow, on its release's code.
async fn run_end(
    release: Release,
    tcp: TcpStream,
    dc: Arc<RTCDataChannel>,
    flow_id: u32,
    mut from_dc: mpsc::Receiver<Bytes>,
    stats: Arc<FlowStats>,
) {
    let noop: HalfCloseSink = Arc::new(|_fid: u32| {});
    if release == This {
        let cancel = FlowCanceller::new().handle();
        run_flow(tcp, dc, flow_id, from_dc, noop, stats, cancel).await;
        return;
    }
    let (read_half, write_half) = tcp.into_split();
    let mut local = UntilEnd::new(write_half, flow_id);
    let resume = Arc::new(Notify::new());
    let out = released::pump_tcp_to_dc(read_half, dc, flow_id, resume, noop, Arc::clone(&stats));
    tokio::join!(
        out,
        released::pump_dc_to_tcp(&mut local, &mut from_dc, flow_id, stats)
    );
}

/// The two ways from a `from` end to a `to` end, each as its name, what the
/// client and the exit then run, and which of a flow's programs writes and which
/// one reads.
fn each_way(from: Release, to: Release) -> [(&'static str, [Release; 2], [usize; 2]); 2] {
    [
        ("app to target", [from, to], [0, 1]),
        ("target to app", [to, from], [1, 0]),
    ]
}

/// A new flow of `session`: the program that writes and the one that reads.
async fn writer_and_reader(session: &mut Session, way: [usize; 2]) -> (TcpStream, TcpStream) {
    let mut programs = session.flow().await.map(Some);
    (
        programs[way[0]].take().unwrap(),
        programs[way[1]].take().unwrap(),
    )
}

/// What the reading program reads up to its end, while the other writes `parts`
/// [`APART`] from each other and then, `before_the_end` later, ends its stream.
async fn carried(
    session: &mut Session,
    way: [usize; 2],
    parts: &[&[u8]],
    before_the_end: Duration,
) -> Vec<u8> {
    let (mut writer, mut reader) = writer_and_reader(session, way).await;
    let write = async {
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                tokio::time::sleep(APART).await;
            }
            writer.write_all(part).await.unwrap();
        }
        tokio::time::sleep(before_the_end).await;
        writer.shutdown().await.unwrap();
    };
    let mut read = Vec::new();
    tokio::time::timeout(BOUND, async {
        tokio::join!(write, async {
            reader.read_to_end(&mut read).await.expect("a normal end");
        });
    })
    .await
    .expect("the reading program came to its end");
    read
}

/// The issue's cell: the byte arrives as data, and so does everything after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_lone_ff_and_everything_after_it_arrive() {
    // Both ways before either is judged.
    let mut read = Vec::new();
    for (which, releases, way) in each_way(This, This) {
        let mut session = Session::open(releases).await;
        let bytes = carried(&mut session, way, &[b"one", FF, b"two"], Duration::ZERO).await;
        read.push((which, bytes.escape_ascii().to_string()));
        session.close().await;
    }
    let whole = b"one\xfftwo".escape_ascii().to_string();
    let both = [("app to target", whole.clone()), ("target to app", whole)];
    assert_eq!(read, both);
}

/// The byte is the last one, or the only one, with the end right behind it or
/// some time later. The end is still heard: the reading program came to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_lone_ff_right_before_the_end_arrives() {
    let streams: [(&[&[u8]], Duration); 4] = [
        (&[b"one", FF], Duration::ZERO),
        (&[FF, FF, FF], Duration::ZERO),
        (&[FF], Duration::ZERO),
        (&[FF], APART),
    ];
    for (which, releases, way) in each_way(This, This) {
        let mut session = Session::open(releases).await;
        for (parts, before_the_end) in streams {
            let read = carried(&mut session, way, parts, before_the_end).await;
            assert_eq!(
                read,
                parts.concat(),
                "{which}, the end {before_the_end:?} behind the last byte"
            );
        }
        session.close().await;
    }
}

/// A program that sends the byte and then waits for its answer gets one: the
/// byte does not wait for another that never comes.
#[tokio::test(flavor = "multi_thread")]
async fn a_lone_ff_reaches_a_program_whose_other_end_waits_for_the_answer() {
    async fn passes(from: &mut TcpStream, to: &mut TcpStream, byte: &[u8]) -> Vec<u8> {
        from.write_all(byte).await.unwrap();
        let mut read = [0u8; 8];
        let n = tokio::time::timeout(BOUND, to.read(&mut read))
            .await
            .expect("the byte arrives while its program waits")
            .unwrap();
        read[..n].to_vec()
    }
    for (which, releases, way) in each_way(This, This) {
        let mut session = Session::open(releases).await;
        let (mut asks, mut answers) = writer_and_reader(&mut session, way).await;
        for byte in [FF, FF, b"x"] {
            let asked = passes(&mut asks, &mut answers, byte).await;
            assert_eq!(asked, byte, "{which}: the question");
            let answered = passes(&mut answers, &mut asks, byte).await;
            assert_eq!(answered, byte, "{which}: the answer");
        }
        session.close().await;
    }
}

/// An end of this release and an older one hear each other's end of stream
/// behind every byte, both ways in one flow, and so do two of a kind.
#[tokio::test(flavor = "multi_thread")]
async fn each_release_hears_the_others_end_of_stream() {
    async fn whole(from: &mut TcpStream, to: &mut TcpStream, bytes: &[u8]) -> bool {
        let mut read = Vec::new();
        let write = async {
            from.write_all(bytes).await.unwrap();
            from.shutdown().await.unwrap();
        };
        tokio::time::timeout(BOUND, async {
            tokio::join!(write, async {
                to.read_to_end(&mut read).await.expect("a normal end");
            });
        })
        .await
        .expect("the reading program came to its end");
        read == bytes
    }
    // No 0xFF in it: an older end may read any byte of a stream alone.
    let up: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let down: Vec<u8> = up.iter().rev().copied().collect();
    for (client, exit) in [(This, Older), (Older, This), (This, This), (Older, Older)] {
        let mut session = Session::open([client, exit]).await;
        let [mut app, mut target] = session.flow().await;
        let up = whole(&mut app, &mut target, &up).await;
        assert!(up, "client {client:?}, exit {exit:?}: to the target");
        let down = whole(&mut target, &mut app, &down).await;
        assert!(down, "client {client:?}, exit {exit:?}: to the app");
        session.close().await;
    }
}

/// What docs/tunnels.md says an older end still does: a lone `0xFF` with nothing
/// right behind it ends the stream there, whichever end is the older one. One
/// that shares its chunk with another byte is data, to every release.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_end_still_takes_a_lone_ff_for_the_end() {
    for (from, to) in [(This, Older), (Older, This)] {
        for (which, releases, way) in each_way(from, to) {
            let mut session = Session::open(releases).await;
            let lone = carried(&mut session, way, &[b"one", FF, b"two"], Duration::ZERO).await;
            assert_eq!(lone, b"one", "{from:?} to {to:?}, {which}");
            let parts: [&[u8]; 2] = [b"\xfftwo", b"\xff\xff"];
            let shared = carried(&mut session, way, &parts, Duration::ZERO).await;
            assert_eq!(shared, parts.concat(), "{from:?} to {to:?}, {which}");
            session.close().await;
        }
    }
}

/// How the pump reads its local stream: only a lone `0xFF` waits, and never
/// longer than [`LONE_FF_WAIT`]. On tokio's own clock, stood still.
mod reading {
    use super::*;
    use std::io::ErrorKind;
    use tokio::io::DuplexStream;
    use tokio::time::Instant;

    /// A chunk as [`read_chunk`] gives it, and how long it took.
    async fn chunk(
        local: &mut (impl AsyncRead + Unpin),
        after: &mut Option<std::io::Result<usize>>,
    ) -> (std::io::Result<Vec<u8>>, Duration) {
        let mut buf = [0u8; 64];
        let began = Instant::now();
        let read = read_chunk(local, &mut buf, after).await;
        (read.map(|n| buf[..n].to_vec()), began.elapsed())
    }

    /// The local stream of a program that writes `parts`, each after its pause,
    /// and then ends it.
    fn program(parts: &'static [(u64, &'static [u8])]) -> DuplexStream {
        let (mut program, local) = tokio::io::duplex(1024);
        tokio::spawn(async move {
            for (pause_ms, part) in parts {
                tokio::time::sleep(Duration::from_millis(*pause_ms)).await;
                program.write_all(part).await.unwrap();
            }
        });
        local
    }

    /// To an older end the byte is then data, for it is not alone.
    #[tokio::test(start_paused = true)]
    async fn a_lone_ff_goes_with_the_byte_right_behind_it() {
        let mut local = program(&[(0, FF), (5, b"two")]);
        let mut after = None;
        let (read, _) = chunk(&mut local, &mut after).await;
        assert_eq!(read.unwrap(), b"\xfftwo");
        assert_eq!(chunk(&mut local, &mut after).await.0.unwrap(), b"");
    }

    #[tokio::test(start_paused = true)]
    async fn a_lone_ff_waits_no_longer_than_its_limit() {
        let mut local = program(&[(0, FF), (1_000, b"two")]);
        let mut after = None;
        let (read, took) = chunk(&mut local, &mut after).await;
        assert_eq!(read.unwrap(), FF);
        // tokio's clock counts whole milliseconds, and rounds a limit up.
        let limit = LONE_FF_WAIT..=LONE_FF_WAIT + Duration::from_millis(1);
        assert!(limit.contains(&took), "it waited {took:?}");
        assert_eq!(chunk(&mut local, &mut after).await.0.unwrap(), b"two");
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_right_behind_a_lone_ff_comes_after_it() {
        let mut local = program(&[(0, FF)]);
        let mut after = None;
        let (read, took) = chunk(&mut local, &mut after).await;
        assert_eq!(read.unwrap(), FF);
        assert_eq!(took, Duration::ZERO, "nothing more can come");
        assert_eq!(chunk(&mut local, &mut after).await.0.unwrap(), b"");
    }

    /// The error is the program's reset. The read after it finds an end, so an
    /// error the wait took and lost would make a normal end of it.
    #[tokio::test(start_paused = true)]
    async fn an_error_right_behind_a_lone_ff_comes_after_it() {
        let mut local = tokio_test::io::Builder::new()
            .read(FF)
            .read_error(ErrorKind::ConnectionReset.into())
            .build();
        let mut after = None;
        assert_eq!(chunk(&mut local, &mut after).await.0.unwrap(), FF);
        let (read, _) = chunk(&mut local, &mut after).await;
        assert_eq!(read.unwrap_err().kind(), ErrorKind::ConnectionReset);
    }

    #[tokio::test(start_paused = true)]
    async fn no_other_chunk_waits() {
        for part in [&b"\x00"[..], b"\xfe", b"\xff\xff", b"\xff\x00", b"one"] {
            let (mut program, mut local) = tokio::io::duplex(1024);
            program.write_all(part).await.unwrap();
            let (read, took) = chunk(&mut local, &mut None).await;
            assert_eq!(read.unwrap(), part);
            assert_eq!(took, Duration::ZERO, "{part:?}");
        }
    }
}
