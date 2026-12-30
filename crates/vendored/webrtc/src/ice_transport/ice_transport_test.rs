use portable_atomic::AtomicU32;
use tokio::sync::watch;
use tokio::time::Duration;
use waitgroup::WaitGroup;

use super::*;
use crate::api::media_engine::MediaEngine;
use crate::api::APIBuilder;
use crate::dtls_transport::dtls_transport_state::RTCDtlsTransportState;
use crate::error::Result;
use crate::ice_transport::ice_connection_state::RTCIceConnectionState;
use crate::peer_connection::peer_connection_state::RTCPeerConnectionState;
use crate::peer_connection::peer_connection_test::{
    close_pair_now, new_pair, signal_pair, until_connection_state,
};
use crate::peer_connection::RTCPeerConnection;

#[tokio::test]
async fn test_ice_transport_on_selected_candidate_pair_change() -> Result<()> {
    let mut m = MediaEngine::default();
    m.register_default_codecs()?;
    let api = APIBuilder::new().with_media_engine(m).build();

    let (mut pc_offer, mut pc_answer) = new_pair(&api).await?;

    let (ice_complete_tx, mut ice_complete_rx) = mpsc::channel::<()>(1);
    let ice_complete_tx = Arc::new(Mutex::new(Some(ice_complete_tx)));
    pc_answer.on_ice_connection_state_change(Box::new(move |ice_state: RTCIceConnectionState| {
        let ice_complete_tx2 = Arc::clone(&ice_complete_tx);
        Box::pin(async move {
            if ice_state == RTCIceConnectionState::Connected {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let mut done = ice_complete_tx2.lock().await;
                done.take();
            }
        })
    }));

    let sender_called_candidate_change = Arc::new(AtomicU32::new(0));
    let sender_called_candidate_change2 = Arc::clone(&sender_called_candidate_change);
    pc_offer
        .sctp()
        .transport()
        .ice_transport()
        .on_selected_candidate_pair_change(Box::new(move |_: RTCIceCandidatePair| {
            sender_called_candidate_change2.store(1, Ordering::SeqCst);
            Box::pin(async {})
        }));

    signal_pair(&mut pc_offer, &mut pc_answer).await?;

    let _ = ice_complete_rx.recv().await;
    assert_eq!(
        sender_called_candidate_change.load(Ordering::SeqCst),
        1,
        "Sender ICETransport OnSelectedCandidateChange was never called"
    );

    close_pair_now(&pc_offer, &pc_answer).await;

    Ok(())
}

#[tokio::test]
async fn test_ice_transport_get_selected_candidate_pair() -> Result<()> {
    let mut m = MediaEngine::default();
    m.register_default_codecs()?;
    let api = APIBuilder::new().with_media_engine(m).build();

    let (mut offerer, mut answerer) = new_pair(&api).await?;

    let peer_connection_connected = WaitGroup::new();
    until_connection_state(
        &mut offerer,
        &peer_connection_connected,
        RTCPeerConnectionState::Connected,
    )
    .await;
    until_connection_state(
        &mut answerer,
        &peer_connection_connected,
        RTCPeerConnectionState::Connected,
    )
    .await;

    let offerer_selected_pair = offerer
        .sctp()
        .transport()
        .ice_transport()
        .get_selected_candidate_pair()
        .await;
    assert!(offerer_selected_pair.is_none());

    let answerer_selected_pair = answerer
        .sctp()
        .transport()
        .ice_transport()
        .get_selected_candidate_pair()
        .await;
    assert!(answerer_selected_pair.is_none());

    signal_pair(&mut offerer, &mut answerer).await?;

    peer_connection_connected.wait().await;

    let offerer_selected_pair = offerer
        .sctp()
        .transport()
        .ice_transport()
        .get_selected_candidate_pair()
        .await;
    assert!(offerer_selected_pair.is_some());

    let answerer_selected_pair = answerer
        .sctp()
        .transport()
        .ice_transport()
        .get_selected_candidate_pair()
        .await;
    assert!(answerer_selected_pair.is_some());

    close_pair_now(&offerer, &answerer).await;

    Ok(())
}

/// Roomler patch (#5458): waits until `met` holds, and says whether it did.
async fn within(limit: Duration, met: impl Fn() -> bool) -> bool {
    tokio::time::timeout(limit, async {
        while !met() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok()
}

/// Roomler patch (#5458): DTLS starts once ICE has connected, though the
/// agent's task has not stored the transport's state yet. That task is stood
/// still where the fault needs it: it has taken `Checking` and stored nothing.
/// Then it goes on, and its states land in their order.
async fn dtls_starts_while_the_state_is_late(the_offerer_is_late: bool) -> Result<()> {
    let mut m = MediaEngine::default();
    m.register_default_codecs()?;
    let api = APIBuilder::new().with_media_engine(m).build();
    let (offerer, answerer) = new_pair(&api).await?;
    offerer.create_data_channel("a channel", None).await?;

    // Descriptions without a candidate: ICE starts at both ends, and waits.
    let mut offerer_gathered = offerer.gathering_complete_promise().await;
    let mut answerer_gathered = answerer.gathering_complete_promise().await;
    let offer = offerer.create_offer(None).await?;
    offerer.set_local_description(offer.clone()).await?;
    answerer.set_remote_description(offer).await?;
    let answer = answerer.create_answer(None).await?;
    answerer.set_local_description(answer.clone()).await?;
    offerer.set_remote_description(answer).await?;
    let _ = offerer_gathered.recv().await;
    let _ = answerer_gathered.recv().await;

    let ice_of = |pc: &RTCPeerConnection| Arc::clone(&pc.sctp().transport().ice_transport);
    let (offerer_ice, answerer_ice) = (ice_of(&offerer), ice_of(&answerer));
    assert!(
        within(Duration::from_secs(10), || {
            offerer_ice.state() == RTCIceTransportState::Checking
                && answerer_ice.state() == RTCIceTransportState::Checking
        })
        .await,
        "ICE waits for candidates at both ends"
    );

    let (late_pc, late_ice) = if the_offerer_is_late {
        (&offerer, &offerer_ice)
    } else {
        (&answerer, &answerer_ice)
    };
    let (go_on, gone_on) = watch::channel(false);
    {
        let state = Arc::clone(&late_ice.state);
        let handler = Arc::clone(&late_ice.on_connection_state_change_handler);
        let agent = late_ice.gatherer.get_agent().await.expect("an ICE agent");
        agent.on_connection_state_change(Box::new(move |s: ConnectionState| {
            let (state, handler) = (Arc::clone(&state), Arc::clone(&handler));
            let mut gone_on = gone_on.clone();
            Box::pin(async move {
                if !*gone_on.borrow() {
                    let _ = gone_on.wait_for(|go| *go).await;
                    state.store(RTCIceTransportState::Checking as u8, Ordering::SeqCst);
                }
                let s = RTCIceTransportState::from(s);
                state.store(s as u8, Ordering::SeqCst);
                if let Some(handler) = &*handler.load() {
                    let mut f = handler.lock().await;
                    f(s).await;
                }
            })
        }));
        late_ice.set_state(RTCIceTransportState::New);
    }

    for c in offerer_ice.local_candidates().await {
        answerer.add_ice_candidate(c.to_json()?).await?;
    }
    for c in answerer_ice.local_candidates().await {
        offerer.add_ice_candidate(c.to_json()?).await?;
    }

    let late_dtls = late_pc.sctp().transport();
    let up = within(Duration::from_secs(10), || {
        late_dtls.state() == RTCDtlsTransportState::Connected
    })
    .await;
    assert!(
        up,
        "DTLS comes up though the ICE state is late: dtls {}, ice {}",
        late_dtls.state(),
        late_ice.state()
    );
    assert_eq!(
        late_ice.state(),
        RTCIceTransportState::Checking,
        "the agent's task has stored nothing yet"
    );

    go_on.send_replace(true);
    let connected = within(Duration::from_secs(10), || {
        late_ice.state() == RTCIceTransportState::Connected
            && offerer.connection_state() == RTCPeerConnectionState::Connected
            && answerer.connection_state() == RTCPeerConnectionState::Connected
    })
    .await;
    assert!(
        connected,
        "the late states land in their order: ice {}, offerer {}, answerer {}",
        late_ice.state(),
        offerer.connection_state(),
        answerer.connection_state()
    );

    close_pair_now(&offerer, &answerer).await;
    Ok(())
}

#[tokio::test]
async fn test_dtls_starts_while_the_offerers_ice_state_is_late() -> Result<()> {
    dtls_starts_while_the_state_is_late(true).await
}

#[tokio::test]
async fn test_dtls_starts_while_the_answerers_ice_state_is_late() -> Result<()> {
    dtls_starts_while_the_state_is_late(false).await
}
