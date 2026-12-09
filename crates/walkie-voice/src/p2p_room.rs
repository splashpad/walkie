//! Server-signaled direct mesh. HTTPS carries membership only;
//! audio uses authenticated peer QUIC, with no media relay or fallback.
use super::*;
use crate::p2p::{Call, Offer, Peer, Route};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, net::SocketAddr};
use tokio::{
    task::{AbortHandle, JoinSet},
    time::Instant,
};

/// Reuse across joins from one app instance; independent clients use separate gates.
#[derive(Clone, Default)]
pub struct RoomLifecycle(Arc<tokio::sync::Mutex<()>>);

pub struct RoomConfig {
    pub lifecycle: RoomLifecycle,
    pub server: String,
    pub token: String,
    pub channel_id: String,
}

#[derive(Clone, Deserialize)]
struct Remote {
    session_id: String,
    identity: String,
    endpoint_id: String,
    addresses: Vec<String>,
    expires_at: u64,
}
#[derive(Deserialize)]
struct Snapshot {
    transport: String,
    session_id: String,
    identity: String,
    room_id: String,
    expires_at: u64,
    lease_seconds: u64,
    peers: Vec<Remote>,
}
#[derive(Serialize)]
struct Join<'a> {
    channel_id: &'a str,
    endpoint_id: String,
    addresses: Vec<String>,
}
#[derive(Serialize)]
struct Poll<'a> {
    session_id: &'a str,
    addresses: Vec<String>,
}
#[derive(Serialize)]
struct Leave<'a> {
    session_id: &'a str,
}
struct Authorization {
    endpoint: String,
    identity: String,
    until: Instant,
    generation: u64,
}
type Roster = Arc<Mutex<HashMap<String, Authorization>>>;
struct Slot {
    generation: u64,
    remote: Remote,
    call: Option<Call>,
    pending: Option<AbortHandle>,
    attempts: u8,
    retry_at: Instant,
}
impl Slot {
    fn connected(&mut self, call: Call, muted: bool) {
        self.attempts = 0; // Consecutive failures, not lifetime connections.
        call.handle.set_muted(muted);
        self.call = Some(call);
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(task) = self.pending.take() {
            task.abort();
        }
    }
}

pub fn spawn(
    config: RoomConfig,
    on_pcm: impl Fn(String, Vec<i16>) + Send + Sync + 'static,
    on_status: impl Fn(VoiceStatus) + Send + Sync + 'static,
) -> Result<VoiceHandle> {
    let base = server_url(&config)?;
    let (pcm_tx, pcm_rx) = watch::channel(None);
    let (muted_tx, muted_rx) = watch::channel(true);
    let (stop_tx, stop_rx) = watch::channel(false);
    let pcm: PcmCallback = Arc::new(on_pcm);
    let status: StatusCallback = Arc::new(on_status);
    std::thread::Builder::new().name("walkie-p2p-room".into()).spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
            Ok(runtime) => runtime,
            Err(_) => { status(VoiceStatus::Error("Cannot start direct voice runtime".into())); return; }
        };
        runtime.block_on(async move {
            status(VoiceStatus::Connecting);
            if run(config, base, pcm_rx, muted_rx, stop_rx, pcm, status.clone()).await.is_err() {
                // Never surface raw HTTP/QUIC errors (URLs and credentials).
                status(VoiceStatus::Error("Direct voice stopped: signaling, authorization, or network failed; rejoin to retry".into()));
            }
            status(VoiceStatus::Disconnected);
        });
    })?;
    Ok(VoiceHandle {
        pcm: pcm_tx,
        muted: muted_tx,
        stop: stop_tx,
        activity: Arc::new(Mutex::new(None)),
    })
}

fn server_url(config: &RoomConfig) -> Result<url::Url> {
    let mut url = url::Url::parse(&config.server).context("invalid signaling URL")?;
    let loopback = url.host_str().is_some_and(|host| {
        host.trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    });
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "signaling requires HTTPS (numeric loopback HTTP allowed for probes)"
    );
    ensure!(
        url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "invalid signaling URL"
    );
    ensure!(
        !config.token.is_empty() && config.token.len() <= 512,
        "member token required"
    );
    ensure!(
        !config.channel_id.is_empty() && config.channel_id.len() <= 32,
        "channel required"
    );
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(url)
}

async fn request<T: Serialize>(
    client: &reqwest::Client,
    base: &url::Url,
    token: &str,
    route: &str,
    body: &T,
) -> Result<Snapshot> {
    let mut response = client
        .post(base.join(route)?)
        .bearer_auth(token)
        .json(body)
        .send()
        .await?
        .error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= 16384,
            "oversized signaling response"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn addresses(peer: &Peer) -> Vec<String> {
    peer.offer()
        .ip_addrs()
        .filter(|a| !a.ip().is_unspecified() && !a.ip().is_multicast())
        .take(8)
        .map(ToString::to_string)
        .collect()
}
fn hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn identity(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
fn offer(remote: &Remote) -> Result<Offer> {
    ensure!(
        hex(&remote.endpoint_id, 64) && hex(&remote.session_id, 32) && identity(&remote.identity),
        "invalid peer identity"
    );
    ensure!(
        !remote.addresses.is_empty() && remote.addresses.len() <= 8,
        "invalid peer addresses"
    );
    let mut offer = Offer::new(remote.endpoint_id.parse()?);
    for value in &remote.addresses {
        ensure!(value.len() <= 64, "invalid peer address");
        let addr: SocketAddr = value.parse()?;
        ensure!(
            addr.port() != 0 && !addr.ip().is_unspecified() && !addr.ip().is_multicast(),
            "invalid peer address"
        );
        offer = offer.with_ip_addr(addr);
    }
    Ok(offer)
}

fn apply_snapshot(
    snapshot: Snapshot,
    own: &str,
    channel: &str,
    started: Instant,
    roster: &Roster,
    slots: &mut HashMap<String, Slot>,
    status: &StatusCallback,
) -> Result<Instant> {
    ensure!(
        snapshot.transport == "p2p-direct"
            && snapshot.room_id == channel
            && snapshot.session_id == own
            && identity(&snapshot.identity),
        "unexpected signaling session"
    );
    ensure!(
        snapshot.lease_seconds == 30 && snapshot.expires_at >= 30 && snapshot.peers.len() <= 3,
        "invalid signaling lease or room size"
    );
    let mut next = HashMap::new();
    let mut endpoints = HashSet::new();
    let mut identities = HashSet::new();
    for remote in &snapshot.peers {
        offer(remote)?;
        ensure!(
            remote.session_id != own
                && endpoints.insert(remote.endpoint_id.clone())
                && identities.insert(remote.identity.clone())
                && !next.contains_key(&remote.session_id),
            "duplicate signaling peer"
        );
        let ttl = remote
            .expires_at
            .saturating_sub(snapshot.expires_at - 30)
            .min(30);
        let until = started + Duration::from_secs(ttl);
        if until <= Instant::now() {
            continue;
        }
        static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let generation = roster
            .lock()
            .unwrap()
            .get(&remote.session_id)
            .filter(|auth| {
                auth.endpoint == remote.endpoint_id
                    && auth.identity == remote.identity
                    && auth.until > Instant::now()
            })
            .map(|auth| auth.generation)
            .unwrap_or_else(|| GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        next.insert(
            remote.session_id.clone(),
            Authorization {
                endpoint: remote.endpoint_id.clone(),
                identity: remote.identity.clone(),
                until,
                generation,
            },
        );
    }
    // Atomic authorization replacement precedes dropping transports. Callbacks
    // hold this same lock, so an already-removed peer cannot deliver new PCM.
    *roster.lock().unwrap() = next;
    slots.retain(|id, slot| {
        let keep = roster.lock().unwrap().get(id).is_some_and(|auth| {
            auth.generation == slot.generation
                && auth.endpoint == slot.remote.endpoint_id
                && auth.identity == slot.remote.identity
        });
        if !keep {
            status(VoiceStatus::PeerLeft(slot.remote.identity.clone()));
        }
        keep
    });
    for remote in snapshot.peers {
        if !roster.lock().unwrap().contains_key(&remote.session_id) {
            continue;
        }
        let slot = slots
            .entry(remote.session_id.clone())
            .or_insert_with(|| Slot {
                generation: roster
                    .lock()
                    .unwrap()
                    .get(&remote.session_id)
                    .unwrap()
                    .generation,
                remote: remote.clone(),
                call: None,
                pending: None,
                attempts: 0,
                retry_at: Instant::now(),
            });
        slot.remote = remote;
    }
    Ok(started + Duration::from_secs(30))
}

fn schedule(
    peer: &Arc<Peer>,
    roster: &Roster,
    slots: &mut HashMap<String, Slot>,
    tasks: &mut JoinSet<(String, u64, Result<Call>)>,
    pcm: &PcmCallback,
    status: &StatusCallback,
) -> Result<()> {
    for (id, slot) in slots.iter_mut() {
        if slot
            .call
            .as_ref()
            .is_some_and(|call| call.route() == Route::Closed || *call.handle.stop.borrow())
        {
            slot.call = None;
            slot.retry_at = Instant::now() + Duration::from_secs(2);
        }
        if slot.call.is_some()
            || slot.pending.is_some()
            || slot.attempts >= 3
            || Instant::now() < slot.retry_at
        {
            continue;
        }
        let remote_offer = offer(&slot.remote)?;
        slot.attempts += 1;
        let expected = slot.generation;
        let (peer, id, roster, pcm, status) = (
            peer.clone(),
            id.clone(),
            roster.clone(),
            pcm.clone(),
            status.clone(),
        );
        slot.pending = Some(tasks.spawn(async move {
            let (pcm_roster, pcm_id) = (roster.clone(), id.clone());
            let status_id = id.clone();
            let result = peer
                .pair(
                    remote_offer,
                    move |_, samples| {
                        let guard = pcm_roster.lock().unwrap();
                        if let Some(auth) = guard.get(&pcm_id).filter(|auth| {
                            auth.generation == expected && auth.until > Instant::now()
                        }) {
                            pcm(auth.identity.clone(), samples);
                        }
                    },
                    move |event| {
                        let guard = roster.lock().unwrap();
                        if let Some(auth) = guard.get(&status_id).filter(|auth| {
                            auth.generation == expected && auth.until > Instant::now()
                        }) {
                            match event {
                                VoiceStatus::PeerJoined(_) => {
                                    status(VoiceStatus::PeerJoined(auth.identity.clone()))
                                }
                                VoiceStatus::PeerLeft(_) => {
                                    status(VoiceStatus::PeerLeft(auth.identity.clone()))
                                }
                                VoiceStatus::PeerMuted(_, muted) => {
                                    status(VoiceStatus::PeerMuted(auth.identity.clone(), muted))
                                }
                                _ => {} // Pair lifecycle must never disconnect the whole room UI.
                            }
                        }
                    },
                )
                .await;
            (id, expected, result)
        }));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run(
    config: RoomConfig,
    base: url::Url,
    mut pcm: watch::Receiver<Option<bytes::Bytes>>,
    mut muted: watch::Receiver<bool>,
    mut stop: watch::Receiver<bool>,
    callback: PcmCallback,
    status: StatusCallback,
) -> Result<()> {
    if *stop.borrow() {
        return Ok(());
    }
    let lifecycle = config.lifecycle.clone();
    let _handoff = tokio::select! {
        _ = stop.changed() => return Ok(()),
        guard = lifecycle.0.lock() => guard,
    };
    if *stop.borrow() {
        return Ok(());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let peer = tokio::select! {
        _ = stop.changed() => return Ok(()),
        result = Peer::bind_room("0.0.0.0:0".parse()?, &config.channel_id) => Arc::new(result?),
    };
    let roster = Roster::default();
    let mut slots = HashMap::<String, Slot>::new();
    let mut pairs = JoinSet::new();
    let mut polls = JoinSet::new();
    let mut session = String::new();
    let mut release_after = Instant::now();
    let result: Result<()> = async {
        // Interface discovery is asynchronous; do not register an empty offer.
        let discovery = Instant::now() + Duration::from_secs(4);
        while addresses(&peer).is_empty() {
            ensure!(Instant::now() < discovery, "no direct interface available");
            tokio::select! { _ = stop.changed() => return Ok(()), _ = tokio::time::sleep(Duration::from_millis(50)) => {} }
        }
        let started = Instant::now();
        let join_body = Join { channel_id: &config.channel_id, endpoint_id: peer.offer().id.to_string(), addresses: addresses(&peer) };
        release_after = started + Duration::from_secs(34);
        let joined = tokio::select! {
            _ = stop.changed() => return Ok(()),
            result = request(&client, &base, &config.token, "api/voice/p2p/join", &join_body) => result?,
        };
        ensure!(hex(&joined.session_id, 32), "invalid session id");
        session = joined.session_id.clone();
        let mut lease = apply_snapshot(joined, &session, &config.channel_id, started, &roster, &mut slots, &status)?;
        status(VoiceStatus::Connected);
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            schedule(&peer, &roster, &mut slots, &mut pairs, &callback, &status)?;
            let next_expiry = roster.lock().unwrap().values().map(|auth| auth.until).min().unwrap_or(lease).min(lease);
            tokio::select! {
                _ = stop.changed() => break,
                _ = tokio::time::sleep_until(next_expiry) => {
                    ensure!(Instant::now() < lease, "signaling lease expired");
                    roster.lock().unwrap().retain(|_, auth| auth.until > Instant::now());
                    slots.retain(|id, slot| {
                        let keep = roster.lock().unwrap().contains_key(id);
                        if !keep { status(VoiceStatus::PeerLeft(slot.remote.identity.clone())); }
                        keep
                    });
                },
                _ = tick.tick(), if polls.is_empty() => {
                    let (client, base, token, id, advertised) = (client.clone(), base.clone(), config.token.clone(), session.clone(), addresses(&peer));
                    release_after = Instant::now() + Duration::from_secs(34);
                    polls.spawn(async move {
                        let started = Instant::now();
                        (started, request(&client, &base, &token, "api/voice/p2p/poll", &Poll { session_id: &id, addresses: advertised }).await)
                    });
                },
                Some(result) = polls.join_next(), if !polls.is_empty() => {
                    let (started, snapshot) = result?;
                    // Fail closed on the first network/auth error, not stale audio
                    // for the rest of a lease. Leaving/rejoining retries explicitly.
                    lease = apply_snapshot(snapshot?, &session, &config.channel_id, started, &roster, &mut slots, &status)?;
                },
                Some(result) = pairs.join_next(), if !pairs.is_empty() => {
                    if let Ok((id, expected, result)) = result
                        && let Some(slot) = slots.get_mut(&id).filter(|slot| slot.generation == expected) {
                            slot.pending = None;
                            match result {
                                Ok(call) => { slot.connected(call, *muted.borrow()); },
                                Err(_) => {
                                    slot.retry_at = Instant::now() + Duration::from_secs(2);
                                    if slot.attempts >= 3 { status(VoiceStatus::Error("Direct peer unreachable after three attempts; check network reachability and rejoin".into())); }
                                }
                            }
                    }
                },
                changed = muted.changed() => {
                    if changed.is_err() { break; }
                    let value = *muted.borrow_and_update();
                    pcm.borrow_and_update();
                    for slot in slots.values() { if let Some(call) = &slot.call { call.handle.set_muted(value); } }
                },
                changed = pcm.changed() => {
                    if changed.is_err() { break; }
                    let frame = pcm.borrow_and_update().clone();
                    if !*muted.borrow() && let Some(frame) = frame {
                        let guard = roster.lock().unwrap();
                        for (id, slot) in &slots {
                            if guard.get(id).is_some_and(|auth| auth.until > Instant::now()) && let Some(call) = &slot.call {
                                let _ = call.handle.pcm.send(Some(frame.clone()));
                            }
                        }
                    }
                },
            }
        }
        Ok(())
    }.await;
    roster.lock().unwrap().clear();
    slots.clear();
    pairs.abort_all();
    polls.abort_all();
    while pairs.join_next().await.is_some() {}
    while polls.join_next().await.is_some() {}
    peer.close().await;
    let mut released = false;
    if !session.is_empty() {
        released = client
            .post(base.join("api/voice/p2p/leave")?)
            .bearer_auth(&config.token)
            .json(&Leave {
                session_id: &session,
            })
            .send()
            .await
            .is_ok_and(|response| response.status().is_success());
    }
    if !released {
        // A lost join/leave response can leave a server slot alive. Keep the
        // per-app handoff gate until its last possible lease has expired.
        tokio::time::sleep_until(release_after).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_queued_rejoin_never_starts_network_work() {
        let lifecycle = RoomLifecycle::default();
        let previous_cleanup = lifecycle.0.lock().await;
        let (events, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let handle = spawn(
            RoomConfig {
                lifecycle: lifecycle.clone(),
                server: "http://127.0.0.1:9".into(),
                token: "test-token".into(),
                channel_id: "voice".into(),
            },
            |_, _| {},
            move |event| {
                let _ = events.send(event);
            },
        )
        .unwrap();
        assert_eq!(receiver.recv().await.unwrap(), VoiceStatus::Connecting);
        handle.shutdown();
        let event = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event, VoiceStatus::Disconnected); // No failed HTTP attempt.
        drop(previous_cleanup);
    }

    #[tokio::test]
    async fn successful_reconnections_do_not_exhaust_retry_budget() {
        let a = Arc::new(
            Peer::bind_room("127.0.0.1:0".parse().unwrap(), "voice")
                .await
                .unwrap(),
        );
        let b = Peer::bind_room("127.0.0.1:0".parse().unwrap(), "voice")
            .await
            .unwrap();
        let roster = Roster::default();
        let mut slots = HashMap::new();
        let mut tasks = JoinSet::new();
        let callback: PcmCallback = Arc::new(|_, _| {});
        let status: StatusCallback = Arc::new(|_| {});
        let mut state = snapshot();
        state.peers[0].endpoint_id = b.offer().id.to_string();
        state.peers[0].addresses = addresses(&b);
        let own = state.session_id.clone();
        apply_snapshot(
            state,
            &own,
            "voice",
            Instant::now(),
            &roster,
            &mut slots,
            &status,
        )
        .unwrap();
        for _ in 0..5 {
            schedule(&a, &roster, &mut slots, &mut tasks, &callback, &status).unwrap();
            assert!(!tasks.is_empty(), "healthy reconnect exhausted attempts");
            let (outcome, incoming) =
                tokio::join!(tasks.join_next(), b.pair(a.offer(), |_, _| {}, |_| {}));
            let (id, _, call) = outcome.unwrap().unwrap();
            let slot = slots.get_mut(&id).unwrap();
            slot.pending = None;
            slot.connected(call.unwrap(), false);
            assert!(!slot.call.as_ref().unwrap().handle.muted.borrow().clone());
            drop(incoming.unwrap());
            slot.call = None;
        }
        a.close().await;
        b.close().await;
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            transport: "p2p-direct".into(),
            session_id: "a".repeat(32),
            identity: "parent-123".into(),
            room_id: "voice".into(),
            expires_at: 1030,
            lease_seconds: 30,
            peers: vec![Remote {
                session_id: "b".repeat(32),
                identity: "member-456".into(),
                endpoint_id: "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
                    .into(),
                addresses: vec!["127.0.0.1:12345".into()],
                expires_at: 1030,
            }],
        }
    }

    #[test]
    fn signaling_url_requires_tls_except_numeric_loopback() {
        let mut config = RoomConfig {
            lifecycle: RoomLifecycle::default(),
            server: String::new(),
            token: "private".into(),
            channel_id: "voice".into(),
        };
        for server in [
            "https://family.example",
            "https://family.example/base",
            "http://127.0.0.1:8787",
            "http://[::1]:8787",
        ] {
            config.server = server.into();
            assert!(server_url(&config).is_ok(), "{server}");
        }
        for server in [
            "http://family.example",
            "http://localhost:8787",
            "http://100.64.0.1",
            "https://user:password@family.example",
            "https://family.example?token=private",
            "https://family.example/#fragment",
            "file:///tmp/x",
        ] {
            config.server = server.into();
            assert!(server_url(&config).is_err(), "{server}");
        }
    }

    #[test]
    fn refresh_preserves_generation_but_removal_and_rejoin_invalidates_callbacks() {
        let roster = Roster::default();
        let mut slots = HashMap::new();
        let events = Arc::new(Mutex::new(Vec::new()));
        let capture = events.clone();
        let status: StatusCallback = Arc::new(move |event| capture.lock().unwrap().push(event));
        let own = "a".repeat(32);
        let remote = "b".repeat(32);
        let started = Instant::now();
        apply_snapshot(
            snapshot(),
            &own,
            "voice",
            started,
            &roster,
            &mut slots,
            &status,
        )
        .unwrap();
        let first = roster.lock().unwrap()[&remote].generation;
        assert_eq!(slots[&remote].generation, first);
        apply_snapshot(
            snapshot(),
            &own,
            "voice",
            started,
            &roster,
            &mut slots,
            &status,
        )
        .unwrap();
        assert_eq!(roster.lock().unwrap()[&remote].generation, first);
        let mut departed = snapshot();
        departed.peers.clear();
        apply_snapshot(
            departed, &own, "voice", started, &roster, &mut slots, &status,
        )
        .unwrap();
        assert!(roster.lock().unwrap().is_empty());
        assert!(slots.is_empty());
        assert_eq!(
            *events.lock().unwrap(),
            vec![VoiceStatus::PeerLeft("member-456".into())]
        );
        apply_snapshot(
            snapshot(),
            &own,
            "voice",
            started,
            &roster,
            &mut slots,
            &status,
        )
        .unwrap();
        assert_ne!(roster.lock().unwrap()[&remote].generation, first);
    }

    #[test]
    fn peer_lease_is_conservative_and_invalid_snapshots_do_not_authorize() {
        let roster = Roster::default();
        let mut slots = HashMap::new();
        let status: StatusCallback = Arc::new(|_| {});
        let own = "a".repeat(32);
        let started = Instant::now();
        let mut expired = snapshot();
        expired.peers[0].expires_at = 1000;
        apply_snapshot(
            expired, &own, "voice", started, &roster, &mut slots, &status,
        )
        .unwrap();
        assert!(roster.lock().unwrap().is_empty());
        let mut short = snapshot();
        short.peers[0].expires_at = 1005;
        apply_snapshot(short, &own, "voice", started, &roster, &mut slots, &status).unwrap();
        assert_eq!(
            roster.lock().unwrap()[&"b".repeat(32)].until,
            started + Duration::from_secs(5)
        );
        let mut excessive = snapshot();
        excessive.lease_seconds = 3600;
        assert!(
            apply_snapshot(
                excessive, &own, "voice", started, &roster, &mut slots, &status
            )
            .is_err()
        );
        let mut wrong_room = snapshot();
        wrong_room.room_id = "other".into();
        assert!(
            apply_snapshot(
                wrong_room, &own, "voice", started, &roster, &mut slots, &status
            )
            .is_err()
        );
        let mut duplicate = snapshot();
        duplicate.peers.push(duplicate.peers[0].clone());
        assert!(
            apply_snapshot(
                duplicate, &own, "voice", started, &roster, &mut slots, &status
            )
            .is_err()
        );
    }
}
