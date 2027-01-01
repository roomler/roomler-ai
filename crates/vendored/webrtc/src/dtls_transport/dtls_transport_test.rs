use ice::mdns::MulticastDnsMode;
use ice::network_type::NetworkType;
use regex::Regex;
use tokio::time::Duration;
use waitgroup::WaitGroup;

use super::*;
use crate::api::media_engine::MediaEngine;
use crate::api::APIBuilder;
use crate::data_channel::RTCDataChannel;
use crate::ice_transport::ice_candidate::RTCIceCandidate;
use crate::ice_transport::ice_gatherer::RTCIceGatherOptions;
use crate::peer_connection::configuration::RTCConfiguration;
use crate::peer_connection::peer_connection_state::RTCPeerConnectionState;
use crate::peer_connection::peer_connection_test::{
    close_pair_now, new_pair, signal_pair, until_connection_state,
};

//use log::LevelFilter;
//use std::io::Write;

/// Roomler patch (#5467): what this test binary logs as a warning or worse, so
/// that a test can tell a start that failed from one its peer's close ended.
struct Warnings(std::sync::Mutex<Vec<String>>);

static WARNINGS: Warnings = Warnings(std::sync::Mutex::new(vec![]));

impl log::Log for Warnings {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        self.0.lock().unwrap().push(record.args().to_string());
    }
    fn flush(&self) {}
}

impl Warnings {
    /// Keeps the lines from here on. The one logger serves every test of the
    /// binary, which run beside each other, so a test asks for its own words.
    fn keep() {
        if log::set_logger(&WARNINGS).is_ok() {
            log::set_max_level(log::LevelFilter::Warn);
        }
    }

    /// Whether `start_transports` said that DTLS failed to start with `err`.
    fn dtls_failed_with(err: &Error) -> bool {
        let line = format!("Failed to start manager dtls: {err}");
        WARNINGS.0.lock().unwrap().contains(&line)
    }
}

// An invalid fingerprint MUST cause PeerConnectionState to go to PeerConnectionStateFailed
#[tokio::test]
async fn test_invalid_fingerprint_causes_failed() -> Result<()> {
    /*env_logger::Builder::new()
    .format(|buf, record| {
        writeln!(
            buf,
            "{}:{} [{}] {} - {}",
            record.file().unwrap_or("unknown"),
            record.line().unwrap_or(0),
            record.level(),
            chrono::Local::now().format("%H:%M:%S.%6f"),
            record.args()
        )
    })
    .filter(None, LevelFilter::Trace)
    .init();*/

    Warnings::keep();
    let mut m = MediaEngine::default();
    m.register_default_codecs()?;
    let api = APIBuilder::new().with_media_engine(m).build();

    let (mut pc_offer, mut pc_answer) = new_pair(&api).await?;

    pc_answer.on_data_channel(Box::new(|_: Arc<RTCDataChannel>| {
        panic!("A DataChannel must not be created when Fingerprint verification fails");
    }));

    let (offer_chan_tx, mut offer_chan_rx) = mpsc::channel::<()>(1);

    let offer_chan_tx = Arc::new(offer_chan_tx);
    pc_offer.on_ice_candidate(Box::new(move |candidate: Option<RTCIceCandidate>| {
        let offer_chan_tx2 = Arc::clone(&offer_chan_tx);
        Box::pin(async move {
            if candidate.is_none() {
                let _ = offer_chan_tx2.send(()).await;
            }
        })
    }));

    let offer_connection_has_failed = WaitGroup::new();
    until_connection_state(
        &mut pc_offer,
        &offer_connection_has_failed,
        RTCPeerConnectionState::Failed,
    )
    .await;
    let answer_connection_has_failed = WaitGroup::new();
    until_connection_state(
        &mut pc_answer,
        &answer_connection_has_failed,
        RTCPeerConnectionState::Failed,
    )
    .await;

    let _ = pc_offer
        .create_data_channel("unusedDataChannel", None)
        .await?;

    let offer = pc_offer.create_offer(None).await?;
    pc_offer.set_local_description(offer).await?;

    let timeout = tokio::time::sleep(Duration::from_secs(1));
    tokio::pin!(timeout);

    tokio::select! {
        _ = offer_chan_rx.recv() =>{
            let mut offer = pc_offer.pending_local_description().await.unwrap();

            log::trace!("receiving pending local desc: {:?}", offer);

            // Replace with invalid fingerprint
            let re = Regex::new(r"sha-256 (.*?)\r").unwrap();
            offer.sdp = re.replace_all(offer.sdp.as_str(), "sha-256 AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA\r").to_string();

            pc_answer.set_remote_description(offer).await?;

            let mut answer = pc_answer.create_answer(None).await?;

            pc_answer.set_local_description(answer.clone()).await?;

            answer.sdp = re.replace_all(answer.sdp.as_str(), "sha-256 AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA\r").to_string();

            pc_offer.set_remote_description(answer).await?;
        }
        _ = timeout.as_mut() =>{
            panic!("timed out waiting to receive offer");
        }
    }

    log::trace!("offer_connection_has_failed wait begin");

    offer_connection_has_failed.wait().await;
    answer_connection_has_failed.wait().await;

    log::trace!("offer_connection_has_failed wait end");
    {
        let transport = pc_offer.sctp().transport();
        assert_eq!(transport.state(), RTCDtlsTransportState::Failed);
        assert!(transport.conn().await.is_none());
    }

    {
        let transport = pc_answer.sctp().transport();
        assert_eq!(transport.state(), RTCDtlsTransportState::Failed);
        assert!(transport.conn().await.is_none());
    }

    // Roomler patch (#5467): a start that fails says so, as it did. The line
    // follows the state.
    let said = within(Duration::from_secs(5), || {
        Warnings::dtls_failed_with(&Error::ErrNoMatchingCertificateFingerprint)
    })
    .await;
    assert!(said, "{:?}", WARNINGS.0.lock().unwrap());

    close_pair_now(&pc_offer, &pc_answer).await;

    Ok(())
}

async fn run_test(r: DTLSRole) -> Result<()> {
    let mut offer_s = SettingEngine::default();
    offer_s.set_answering_dtls_role(r)?;
    offer_s.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled);
    offer_s.set_network_types(vec![NetworkType::Udp4]);
    let mut offer_pc = APIBuilder::new()
        .with_setting_engine(offer_s)
        .build()
        .new_peer_connection(RTCConfiguration::default())
        .await?;

    let mut answer_s = SettingEngine::default();
    answer_s.set_answering_dtls_role(r)?;
    answer_s.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled);
    answer_s.set_network_types(vec![NetworkType::Udp4]);
    let mut answer_pc = APIBuilder::new()
        .with_setting_engine(answer_s)
        .build()
        .new_peer_connection(RTCConfiguration::default())
        .await?;

    signal_pair(&mut offer_pc, &mut answer_pc).await?;

    let wg = WaitGroup::new();
    until_connection_state(&mut answer_pc, &wg, RTCPeerConnectionState::Connected).await;
    wg.wait().await;

    close_pair_now(&offer_pc, &answer_pc).await;

    Ok(())
}

#[tokio::test]
async fn test_peer_connection_dtls_role_setting_engine_server() -> Result<()> {
    /*env_logger::Builder::new()
    .format(|buf, record| {
        writeln!(
            buf,
            "{}:{} [{}] {} - {}",
            record.file().unwrap_or("unknown"),
            record.line().unwrap_or(0),
            record.level(),
            chrono::Local::now().format("%H:%M:%S.%6f"),
            record.args()
        )
    })
    .filter(None, LevelFilter::Trace)
    .init();*/

    run_test(DTLSRole::Server).await
}

#[tokio::test]
async fn test_peer_connection_dtls_role_setting_engine_client() -> Result<()> {
    /*env_logger::Builder::new()
    .format(|buf, record| {
        writeln!(
            buf,
            "{}:{} [{}] {} - {}",
            record.file().unwrap_or("unknown"),
            record.line().unwrap_or(0),
            record.level(),
            chrono::Local::now().format("%H:%M:%S.%6f"),
            record.args()
        )
    })
    .filter(None, LevelFilter::Trace)
    .init();*/

    run_test(DTLSRole::Client).await
}

/// Roomler patch (#5467): waits until `met` holds, and says whether it did.
async fn within(limit: Duration, met: impl Fn() -> bool) -> bool {
    tokio::time::timeout(limit, async {
        while !met() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok()
}

/// Every state `dtls` fires from here on, in its order.
fn fired_by(dtls: &RTCDtlsTransport) -> Arc<std::sync::Mutex<Vec<RTCDtlsTransportState>>> {
    let fired = Arc::new(std::sync::Mutex::new(vec![]));
    let told = Arc::clone(&fired);
    dtls.on_state_change(Box::new(move |s| {
        told.lock().unwrap().push(s);
        Box::pin(async {})
    }));
    fired
}

fn in_use(ports: &[std::net::SocketAddr]) -> usize {
    ports
        .iter()
        .filter(|p| std::net::UdpSocket::bind(p).is_err())
        .count()
}

/// Roomler patch (#5467): peers that close in a handshake that never ends:
/// ICE is up, and each end is a DTLS server that waits for the other's first
/// packet. A pair is closed in that state, four times over, and every port the
/// pairs gathered on can be bound again.
#[tokio::test]
async fn test_peers_closed_in_the_handshake_free_their_ports() -> Result<()> {
    Warnings::keep();
    let mut ports = vec![];
    for attempt in 1..=4 {
        let mut s = SettingEngine::default();
        s.set_answering_dtls_role(DTLSRole::Server)?;
        let api = APIBuilder::new().with_setting_engine(s).build();
        let (offerer, answerer) = new_pair(&api).await?;
        offerer.create_data_channel("a channel", None).await?;

        let mut gathered = offerer.gathering_complete_promise().await;
        let offer = offerer.create_offer(None).await?;
        offerer.set_local_description(offer).await?;
        let _ = gathered.recv().await;
        let offer = offerer.local_description().await.expect("an offer");
        answerer.set_remote_description(offer).await?;
        let mut gathered = answerer.gathering_complete_promise().await;
        let answer = answerer.create_answer(None).await?;
        answerer.set_local_description(answer).await?;
        let _ = gathered.recv().await;

        // The answer says that the answerer is the server, and the offerer
        // takes the other role: turned around, both are servers.
        let mut answer = answerer.local_description().await.expect("an answer");
        assert!(answer.sdp.contains("a=setup:passive"), "{}", answer.sdp);
        answer.sdp = answer.sdp.replace("a=setup:passive", "a=setup:active");
        offerer.set_remote_description(answer).await?;

        let ends = [offerer.dtls_transport(), answerer.dtls_transport()];
        let fired = [fired_by(&ends[0]), fired_by(&ends[1])];
        let waits = within(Duration::from_secs(10), || {
            ends.iter()
                .all(|e| e.state() == RTCDtlsTransportState::Connecting)
        })
        .await;
        assert!(
            waits,
            "attempt {attempt}: ICE is up and both ends are in the handshake: {:?}, {:?}",
            fired[0].lock().unwrap(),
            fired[1].lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        for end in &ends {
            assert_eq!(end.role().await, DTLSRole::Server);
            for c in end.ice_transport().local_candidates().await {
                ports.push(std::net::SocketAddr::new(
                    c.address.parse().expect("an address"),
                    c.port,
                ));
            }
        }

        close_pair_now(&offerer, &answerer).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        for (end, fired) in ends.iter().zip(&fired) {
            assert_eq!(end.state(), RTCDtlsTransportState::Closed);
            let fired = fired.lock().unwrap().clone();
            assert_eq!(
                fired.last(),
                Some(&RTCDtlsTransportState::Closed),
                "nothing is fired after the stop's Closed (attempt {attempt}): {fired:?}"
            );
        }
    }
    assert!(ports.len() >= 8, "{ports:?}");
    let free = within(Duration::from_secs(5), || in_use(&ports) == 0).await;
    assert!(
        free,
        "5 s after the last of four closes in the handshake, {} of {} ports are still in use",
        in_use(&ports),
        ports.len()
    );
    assert!(
        !Warnings::dtls_failed_with(&Error::ErrConnectionClosed),
        "a peer's own close is no failure to start"
    );
    Ok(())
}

/// Roomler patch (#5467): one end of a pair without a peer connection, so
/// that a test calls `start` and `stop` itself, each where it wants it.
struct End {
    ice: Arc<RTCIceTransport>,
    dtls: Arc<RTCDtlsTransport>,
    ports: Vec<std::net::SocketAddr>,
}

impl End {
    /// Starts DTLS against `far`, in `role`, on a task of its own.
    fn start(&self, far: &End, role: DTLSRole) -> tokio::task::JoinHandle<Result<()>> {
        let dtls = Arc::clone(&self.dtls);
        let mut far = far.dtls.get_local_parameters().unwrap();
        far.role = match role {
            DTLSRole::Server => DTLSRole::Client,
            _ => DTLSRole::Server,
        };
        tokio::spawn(async move { dtls.start(far).await })
    }

    async fn close(&self) {
        let _ = self.dtls.stop().await;
        let _ = self.ice.stop().await;
    }
}

/// Two ends whose ICE has connected and whose DTLS has not started.
async fn two_ends() -> Result<[End; 2]> {
    let api = APIBuilder::new().build();
    let mut ends = vec![];
    let mut signals = vec![];
    for _ in 0..2 {
        let gatherer = Arc::new(api.new_ice_gatherer(RTCIceGatherOptions::default())?);
        let (done_tx, mut done_rx) = mpsc::channel::<()>(1);
        gatherer.on_local_candidate(Box::new(move |c: Option<RTCIceCandidate>| {
            let done_tx = done_tx.clone();
            Box::pin(async move {
                if c.is_none() {
                    let _ = done_tx.send(()).await;
                }
            })
        }));
        gatherer.gather().await?;
        let _ = done_rx.recv().await;
        let candidates = gatherer.get_local_candidates().await?;
        let mut ports = vec![];
        for c in &candidates {
            ports.push(std::net::SocketAddr::new(
                c.address.parse().expect("an address"),
                c.port,
            ));
        }
        signals.push((candidates, gatherer.get_local_parameters().await?));
        let ice = Arc::new(api.new_ice_transport(gatherer));
        let dtls = Arc::new(api.new_dtls_transport(Arc::clone(&ice), vec![])?);
        ends.push(End { ice, dtls, ports });
    }
    ends[0].ice.set_remote_candidates(&signals[1].0).await?;
    ends[1].ice.set_remote_candidates(&signals[0].0).await?;
    tokio::try_join!(
        ends[0]
            .ice
            .start(&signals[1].1, Some(RTCIceRole::Controlling)),
        ends[1]
            .ice
            .start(&signals[0].1, Some(RTCIceRole::Controlled)),
    )?;
    Ok(ends.try_into().ok().expect("two"))
}

/// Closes and drops both ends, and says how many of their ports are still in
/// use 5 s later.
async fn ports_kept(ends: [End; 2]) -> usize {
    let mut ports = vec![];
    for end in ends {
        end.close().await;
        ports.extend(end.ports);
    }
    within(Duration::from_secs(5), || in_use(&ports) == 0).await;
    in_use(&ports)
}

/// Polls `f` once, and says whether it stands.
async fn stands(mut f: Pin<&mut (impl Future + ?Sized)>) -> bool {
    std::future::poll_fn(|cx| std::task::Poll::Ready(f.as_mut().poll(cx).is_pending())).await
}

/// How long a `start` that has seen the stop may take to return.
const SEEN: Duration = Duration::from_secs(5);

/// Roomler patch (#5467): a stop ends the handshake it comes in, in either
/// role: the far end's DTLS never starts, so the server hears nothing and the
/// client gets no answer. Four times over, and every port is free again.
#[tokio::test]
async fn test_a_stop_ends_the_handshake() -> Result<()> {
    for role in [DTLSRole::Server, DTLSRole::Client] {
        let mut ports = vec![];
        for attempt in 1..=4 {
            let [near, far] = two_ends().await?;
            let fired = fired_by(&near.dtls);
            let started = near.start(&far, role);
            let begun = within(Duration::from_secs(10), || {
                near.dtls.state() == RTCDtlsTransportState::Connecting
            })
            .await;
            assert!(begun, "as the {role}, attempt {attempt}");
            tokio::time::sleep(Duration::from_millis(200)).await;

            near.dtls.stop().await?;
            let started = tokio::time::timeout(SEEN, started).await;
            assert!(
                matches!(started, Ok(Ok(Err(_)))),
                "as the {role}, attempt {attempt}: the stop ends start: {started:?}"
            );
            assert_eq!(
                *fired.lock().unwrap(),
                [
                    RTCDtlsTransportState::Connecting,
                    RTCDtlsTransportState::Closed
                ],
                "as the {role}, attempt {attempt}"
            );
            for end in [near, far] {
                end.close().await;
                ports.extend(end.ports);
            }
        }
        within(Duration::from_secs(5), || in_use(&ports) == 0).await;
        assert_eq!(in_use(&ports), 0, "of {} ports, as the {role}", ports.len());
    }
    Ok(())
}

/// Roomler patch (#5467): a stop that came first is seen by `start`: one that
/// has ended, and one that has only begun (its value is set, and it stands at
/// its first step, the SRTP session's slot, which the test holds).
#[tokio::test]
async fn test_start_sees_a_stop_that_came_before_it() -> Result<()> {
    for role in [DTLSRole::Server, DTLSRole::Client] {
        for the_stop_has_ended in [true, false] {
            let [near, far] = two_ends().await?;
            let fired = fired_by(&near.dtls);
            let held = near.dtls.srtp_session.lock().await;
            let mut stop = Box::pin(near.dtls.stop());
            assert!(
                stands(stop.as_mut()).await,
                "the stop has begun, and stands at the held slot"
            );
            let mut held = Some(held);
            if the_stop_has_ended {
                held.take();
                stop.as_mut().await?;
            }

            // The far end answers, so nothing but the stop ends this start.
            let theirs = far.start(&near, other(role));
            let started = tokio::time::timeout(SEEN, near.start(&far, role)).await;
            let case = format!("as the {role}, the stop ended: {the_stop_has_ended}");
            let Ok(started) = started else {
                panic!("{case}: start went on, to {:?}", near.dtls.state())
            };
            assert!(started.unwrap().is_err(), "{case}");
            assert!(near.dtls.conn().await.is_none(), "{case}");

            if held.take().is_some() {
                assert!(fired.lock().unwrap().is_empty(), "{case}");
                stop.as_mut().await?;
            }
            drop((stop, held));
            assert_eq!(near.dtls.state(), RTCDtlsTransportState::Closed, "{case}");
            assert_eq!(
                *fired.lock().unwrap(),
                [RTCDtlsTransportState::Closed],
                "{case}"
            );
            far.close().await;
            let _ = theirs.await;
            assert_eq!(ports_kept([near, far]).await, 0, "{case}");
        }
    }
    Ok(())
}

fn other(role: DTLSRole) -> DTLSRole {
    match role {
        DTLSRole::Server => DTLSRole::Client,
        _ => DTLSRole::Server,
    }
}

/// Roomler patch (#5467): the stop comes as the handshake ends. `start` is
/// stood still where the handshake is over and its connection not stored yet,
/// at the far certificate's slot, which the test holds. The connection is then
/// closed (the far end is told), and neither it nor Connected is stored.
#[tokio::test]
async fn test_a_handshake_that_ends_as_the_stop_comes_is_closed() -> Result<()> {
    for role in [DTLSRole::Server, DTLSRole::Client] {
        for the_stop_has_ended in [true, false] {
            let [near, far] = two_ends().await?;
            let case = format!("as the {role}, the stop ended: {the_stop_has_ended}");
            let fired = fired_by(&near.dtls);
            let certificate = near.dtls.remote_certificate.lock().await;
            let theirs = far.start(&near, other(role));
            let started = near.start(&far, role);
            // Written by `start` once the handshake is over.
            let over = within(Duration::from_secs(10), || {
                near.dtls
                    .srtp_protection_profile
                    .try_lock()
                    .is_ok_and(|p| *p as u8 != ProtectionProfile::default() as u8)
            })
            .await;
            assert!(over, "{case}: the handshake ends");
            theirs.await.unwrap()?;

            let mut held = Some(near.dtls.srtp_session.lock().await);
            let mut stop = Box::pin(near.dtls.stop());
            assert!(stands(stop.as_mut()).await, "{case}");
            if the_stop_has_ended {
                held.take();
                stop.as_mut().await?;
            }
            drop(certificate);
            let started = tokio::time::timeout(SEEN, started).await;
            let Ok(started) = started else {
                panic!("{case}: start went on, to {:?}", near.dtls.state())
            };
            assert!(
                near.dtls.conn().await.is_none(),
                "{case}: no connection is stored over the stop"
            );
            assert!(started.unwrap().is_err(), "{case}: start says it was ended");
            if held.take().is_some() {
                stop.as_mut().await?;
            }
            drop((stop, held));
            assert_eq!(
                *fired.lock().unwrap(),
                [
                    RTCDtlsTransportState::Connecting,
                    RTCDtlsTransportState::Closed
                ],
                "{case}"
            );

            let theirs = far.dtls.conn().await.expect("the far end's connection");
            let told = tokio::time::timeout(SEEN, theirs.read(&mut [0u8; 64], None)).await;
            assert!(
                matches!(told, Ok(Err(_)) | Ok(Ok(0))),
                "{case}: the far end is told that the connection closed: {told:?}"
            );
            drop(theirs); // It holds the far end's port.
            assert_eq!(ports_kept([near, far]).await, 0, "{case}");
        }
    }
    Ok(())
}

/// Roomler patch (#5467): the stop comes when the connection is stored and
/// the SRTP sessions are not. `start` is stood still between the two, at the
/// profile's slot. The stop finds no session to close, so none may be stored
/// after it: whoever accepts on one would wait for good.
#[tokio::test]
async fn test_no_srtp_session_is_stored_over_a_stop() -> Result<()> {
    let [near, far] = two_ends().await?;
    let fired = fired_by(&near.dtls);
    let certificate = near.dtls.remote_certificate.lock().await;
    let theirs = far.start(&near, DTLSRole::Client);
    let started = near.start(&far, DTLSRole::Server);
    let over = within(Duration::from_secs(10), || {
        near.dtls
            .srtp_protection_profile
            .try_lock()
            .is_ok_and(|p| *p as u8 != ProtectionProfile::default() as u8)
    })
    .await;
    assert!(over, "the handshake ends");
    let profile = near.dtls.srtp_protection_profile.lock().await;
    drop(certificate);
    let connected = within(Duration::from_secs(10), || {
        fired.lock().unwrap().last() == Some(&RTCDtlsTransportState::Connected)
    })
    .await;
    assert!(connected, "the connection is stored");
    theirs.await.unwrap()?;

    near.dtls.stop().await?;
    drop(profile);
    let started = tokio::time::timeout(SEEN, started)
        .await
        .expect("start ends");
    assert!(near.dtls.get_srtp_session().await.is_none(), "SRTP");
    assert!(near.dtls.get_srtcp_session().await.is_none(), "SRTCP");
    assert!(started.unwrap().is_err(), "start says it was ended");
    assert_eq!(near.dtls.state(), RTCDtlsTransportState::Closed);
    assert_eq!(ports_kept([near, far]).await, 0);
    Ok(())
}
