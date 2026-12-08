//! Explicit opt-in real-network interoperability test. Requires a TLS-trusted
//! private test relay and a token authorizing `alice`/`bob` in its namespace.
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use walkie_voice::{FRAME_SAMPLES, VoiceConfig, VoiceStatus, spawn};

#[test]
#[ignore = "requires WALKIE_TEST_RELAY and WALKIE_TEST_TOKEN"]
fn two_peers_exchange_pcm_over_authenticated_quic() {
    let relay_url = std::env::var("WALKIE_TEST_RELAY").unwrap();
    let token = std::env::var("WALKIE_TEST_TOKEN").unwrap();
    let (tx, rx) = mpsc::sync_channel(8);
    let ready = Arc::new(AtomicBool::new(false));
    let ready_callback = ready.clone();
    let bob = spawn(
        VoiceConfig {
            relay_url: relay_url.clone(),
            token: token.clone(),
            identity: "bob".into(),
        },
        move |peer, samples| {
            let _ = tx.try_send((peer, samples));
        },
        move |status| {
            if status == VoiceStatus::Connected {
                ready_callback.store(true, Ordering::SeqCst);
            }
        },
    )
    .unwrap();
    let alice = spawn(
        VoiceConfig {
            relay_url,
            token,
            identity: "alice".into(),
        },
        |_, _| {},
        |_| {},
    )
    .unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    let mut success = false;
    while Instant::now() < until {
        if ready.load(Ordering::SeqCst) {
            let _ = alice.send_pcm(vec![321; FRAME_SAMPLES]);
        }
        if let Ok((peer, samples)) = rx.recv_timeout(Duration::from_millis(20)) {
            assert_eq!(peer, "alice");
            assert_eq!(samples, vec![321; FRAME_SAMPLES]);
            success = true;
            break;
        }
    }
    alice.shutdown();
    bob.shutdown();
    assert!(success, "no PCM received through authenticated relay");
}

#[test]
#[ignore = "requires WALKIE_TEST_RELAY"]
fn relay_rejects_invalid_credentials() {
    let (tx, rx) = mpsc::channel();
    let handle = spawn(
        VoiceConfig {
            relay_url: std::env::var("WALKIE_TEST_RELAY").unwrap(),
            token: "invalid.jwt.signature".into(),
            identity: "intruder".into(),
        },
        |_, _| {},
        move |status| {
            let _ = tx.send(status);
        },
    )
    .unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    let mut rejected = false;
    while Instant::now() < until {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(VoiceStatus::Connected) => panic!("invalid credential admitted"),
            Ok(VoiceStatus::Error(_)) => {
                rejected = true;
                break;
            }
            _ => {}
        }
    }
    handle.shutdown();
    assert!(rejected, "invalid credential was not rejected");
}

#[test]
#[ignore = "requires WALKIE_TEST_TOKEN and WALKIE_TEST_OTHER_RELAY"]
fn room_token_cannot_connect_to_another_namespace() {
    let (tx, rx) = mpsc::channel();
    let handle = spawn(
        VoiceConfig {
            relay_url: std::env::var("WALKIE_TEST_OTHER_RELAY").unwrap(),
            token: std::env::var("WALKIE_TEST_TOKEN").unwrap(),
            identity: "alice".into(),
        },
        |_, _| {},
        move |status| {
            let _ = tx.send(status);
        },
    )
    .unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    let mut rejected = false;
    while Instant::now() < until {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(VoiceStatus::Connected) => panic!("room-scoped credential admitted to another room"),
            Ok(VoiceStatus::Error(_)) => {
                rejected = true;
                break;
            }
            _ => {}
        }
    }
    handle.shutdown();
    assert!(rejected, "cross-room credential was not rejected");
}

#[test]
#[ignore = "requires WALKIE_TEST_RELAY and WALKIE_TEST_TOKEN"]
fn presence_mute_unmute_and_departure_without_audio() {
    let relay = std::env::var("WALKIE_TEST_RELAY").unwrap();
    let token = std::env::var("WALKIE_TEST_TOKEN").unwrap();
    let (tx, rx) = mpsc::channel();
    let bob = spawn(
        VoiceConfig {
            relay_url: relay.clone(),
            token: token.clone(),
            identity: "bob".into(),
        },
        |_, _| {},
        move |event| {
            let _ = tx.send(event);
        },
    )
    .unwrap();
    let alice = spawn(
        VoiceConfig {
            relay_url: relay,
            token,
            identity: "alice".into(),
        },
        |_, _| {},
        |_| {},
    )
    .unwrap();
    let wait = |expected: VoiceStatus| {
        let until = Instant::now() + Duration::from_secs(15);
        while Instant::now() < until {
            if let Ok(event) = rx.recv_timeout(Duration::from_millis(100)) {
                if event == expected {
                    return;
                }
            }
        }
        panic!("missing event: {expected:?}");
    };
    wait(VoiceStatus::PeerJoined("alice".into()));
    wait(VoiceStatus::PeerMuted("alice".into(), true));
    alice.set_muted(false);
    wait(VoiceStatus::PeerMuted("alice".into(), false));
    alice.set_muted(true);
    wait(VoiceStatus::PeerMuted("alice".into(), true));
    alice.shutdown();
    wait(VoiceStatus::PeerLeft("alice".into()));
    bob.shutdown();
}
