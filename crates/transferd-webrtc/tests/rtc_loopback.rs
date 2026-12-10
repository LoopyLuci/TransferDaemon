//! Two real `RtcCallSession`s talking over the loopback interface: SDP exchange, trickled ICE,
//! DTLS-SRTP, and audio from one side arriving as samples on the other.
#![cfg(feature = "real-webrtc")]

use std::sync::Arc;
use std::time::Duration;

use tokio::time::timeout;
use transferd_webrtc::{CallState, MockMediaCapture, RtcCallSession};

const LOOPBACK: &str = "127.0.0.1:0";

async fn connected_pair(max_kbps: Option<u64>) -> (RtcCallSession, RtcCallSession) {
    let mut alice = RtcCallSession::new_outgoing_on(
        "conv-1".into(),
        false,
        Arc::new(MockMediaCapture::default()),
        max_kbps,
        LOOPBACK,
    )
    .await
    .expect("alice offer");
    let mut bob = RtcCallSession::new_incoming_on(
        alice.call_id.clone(),
        "conv-1".into(),
        false,
        alice.local_sdp_json().to_string(),
        Arc::new(MockMediaCapture::with_freq(880.0)),
        max_kbps,
        LOOPBACK,
    )
    .await
    .expect("bob answer");
    alice
        .set_remote_answer(bob.local_sdp_json())
        .await
        .expect("alice takes the answer");

    // Trickle ICE both ways until Bob hears audio; the caller below stops pumping.
    let _ = (&mut alice, &mut bob);
    (alice, bob)
}

/// Move any queued ICE candidates across, without blocking.
async fn pump_ice(from: &mut RtcCallSession, to: &RtcCallSession) {
    while let Ok(c) = from.ice_rx.try_recv() {
        to.add_remote_ice(c).await;
    }
}

#[tokio::test]
async fn audio_flows_between_two_real_sessions() {
    let (mut alice, mut bob) = connected_pair(None).await;
    alice.activate().await;
    bob.activate().await;

    let heard = timeout(Duration::from_secs(20), async {
        loop {
            pump_ice(&mut alice, &bob).await;
            pump_ice(&mut bob, &alice).await;
            if let Ok(Some(samples)) =
                timeout(Duration::from_millis(100), bob.remote_audio_rx.recv()).await
            {
                return samples;
            }
        }
    })
    .await
    .expect("Bob received audio from Alice");
    assert!(!heard.is_empty());
    // Alice sends a 440 Hz sine at amplitude 0.5, so the samples are bounded by it.
    assert!(heard.iter().all(|s| s.abs() <= 0.51));
    assert!(heard.iter().any(|s| s.abs() > 0.01), "not silence");

    alice.hang_up().await;
    bob.hang_up().await;
    assert!(matches!(alice.current_state().await, CallState::Ended));
    assert!(matches!(bob.current_state().await, CallState::Ended));
}

#[tokio::test]
async fn bandwidth_cap_reaches_both_sdps() {
    let (alice, bob) = connected_pair(Some(777)).await;
    assert!(alice.local_sdp_json().contains("b=AS:777"));
    assert!(bob.local_sdp_json().contains("b=AS:777"));
    alice.hang_up().await;
    bob.hang_up().await;
}

#[tokio::test]
async fn outgoing_call_starts_in_outgoing_state_and_garbage_answer_is_rejected() {
    let alice = RtcCallSession::new_outgoing_on(
        "conv-2".into(),
        false,
        Arc::new(MockMediaCapture::default()),
        None,
        LOOPBACK,
    )
    .await
    .unwrap();
    assert!(matches!(
        alice.current_state().await,
        CallState::Outgoing { .. }
    ));
    assert!(alice.set_remote_answer("not json").await.is_err());
    alice.hang_up().await;
}
