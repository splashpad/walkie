//! Direct peer-mesh MoQ/iroh transport. Room membership is enforced by signaling.
//! Exchange public offers through a trusted channel: an offer's key is the peer
//! you authorize, not merely a routing hint. No public discovery is enabled.
use super::*;
use moq_native::iroh::web_transport_iroh::{self, iroh};
use std::net::SocketAddr;
use tokio::time::{Instant, timeout};

pub use iroh::EndpointAddr as Offer;

/// No iroh relay, public discovery, or media fallback is enabled.
#[derive(Clone, Copy, Debug)]
pub enum NetworkMode {
    DirectOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Direct,
    Relayed,
    Unknown,
    Closed,
}

const MAX_PAIRINGS: usize = 4;
const MAX_HANDSHAKES: usize = 8;
type Inbox = tokio::sync::mpsc::Sender<ConnectionLease>;
type Registry = Arc<Mutex<HashMap<iroh::EndpointId, Option<Inbox>>>>;

// Owns a slot for the entire pair/call lifetime. Cancellation at any await
// removes authorization; queued connections close when their receiver drops.
struct Registration {
    registry: Registry,
    id: iroh::EndpointId,
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.registry.lock().unwrap().remove(&self.id);
    }
}

struct ConnectionLease(iroh::endpoint::Connection);
impl Drop for ConnectionLease {
    fn drop(&mut self) {
        self.0.close(0_u32.into(), b"pair released");
    }
}

pub struct Peer {
    endpoint: iroh::Endpoint,
    room: String,
    deadline: Option<Instant>,
    registry: Registry,
    dispatcher: tokio::task::JoinHandle<()>,
}

impl Peer {
    /// Fresh ephemeral key per peer/room. Lifetime is capped at five minutes.
    /// Bind a specific interface to restrict exposure (e.g. a tailnet address).
    pub async fn bind(
        bind: SocketAddr,
        room: &str,
        mode: NetworkMode,
        lifetime: Duration,
    ) -> Result<Self> {
        ensure!(
            !lifetime.is_zero() && lifetime <= Duration::from_secs(300),
            "invalid lifetime"
        );
        Self::bind_inner(bind, room, mode, Some(Instant::now() + lifetime)).await
    }

    // The room controller owns renewable authorization and closes this endpoint
    // on lease expiry, signaling failure or shutdown. Raw peers remain time-bound.
    pub(crate) async fn bind_room(bind: SocketAddr, room: &str) -> Result<Self> {
        Self::bind_inner(bind, room, NetworkMode::DirectOnly, None).await
    }

    async fn bind_inner(
        bind: SocketAddr,
        room: &str,
        mode: NetworkMode,
        deadline: Option<Instant>,
    ) -> Result<Self> {
        ensure!(
            !room.is_empty() && room.len() <= 64 && room.is_ascii(),
            "invalid room"
        );
        let transport = iroh::endpoint::QuicTransportConfig::builder()
            .max_concurrent_bidi_streams(32_u32.into())
            .max_concurrent_uni_streams(128_u32.into())
            .max_idle_timeout(Some(Duration::from_secs(10).try_into()?))
            .build();
        let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .clear_address_lookup()
            .clear_ip_transports()
            .bind_addr(bind)?
            .relay_mode(match mode {
                NetworkMode::DirectOnly => iroh::RelayMode::Disabled,
            })
            .alpns(vec![b"moq-lite-03".to_vec()])
            .transport_config(transport)
            .bind()
            .await?;
        let registry = Registry::default();
        let dispatcher = tokio::spawn(dispatch_incoming(
            endpoint.clone(),
            registry.clone(),
            deadline,
        ));
        Ok(Self {
            endpoint,
            room: room.into(),
            deadline,
            registry,
            dispatcher,
        })
    }

    /// Contains public key and routing addresses only, never a secret key.
    pub fn offer(&self) -> Offer {
        let mut offer = self.endpoint.addr();
        // Explicit loopback/interface binds are useful before address discovery.
        for addr in self.endpoint.bound_sockets() {
            if !addr.ip().is_unspecified() {
                offer = offer.with_ip_addr(addr);
            }
        }
        offer
    }

    /// Both endpoints call this with the OTHER endpoint's trusted offer.
    /// Key ordering selects one dialer, avoiding duplicate simultaneous sessions.
    /// Only that exact cryptographically authenticated key is admitted. An
    /// unknown peer never receives a MoQ origin or any media.
    pub async fn pair(
        &self,
        remote: Offer,
        on_pcm: impl Fn(String, Vec<i16>) + Send + Sync + 'static,
        on_status: impl Fn(VoiceStatus) + Send + Sync + 'static,
    ) -> Result<Call> {
        ensure!(remote.id != self.endpoint.id(), "cannot pair with self");
        ensure!(
            self.deadline
                .is_none_or(|deadline| Instant::now() < deadline),
            "pairing expired"
        );
        let on_pcm: PcmCallback = Arc::new(on_pcm);
        let status: StatusCallback = Arc::new(on_status);
        status(VoiceStatus::Connecting);
        let expected = remote.id;
        let dialer = self.endpoint.id().as_bytes() < expected.as_bytes();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        {
            let mut registry = self.registry.lock().unwrap();
            ensure!(
                !registry.contains_key(&expected),
                "peer already paired or pending"
            );
            ensure!(registry.len() < MAX_PAIRINGS, "peer limit reached");
            registry.insert(expected, if dialer { None } else { Some(tx) });
        }
        let registration = Registration {
            registry: self.registry.clone(),
            id: expected,
        };
        let lease = timeout(Duration::from_secs(15), async {
            loop {
                let candidate = if dialer {
                    self.endpoint
                        .connect(remote.clone(), b"moq-lite-03")
                        .await
                        .map(ConnectionLease)
                        .map_err(anyhow::Error::from)
                } else {
                    rx.recv().await.context("endpoint closed")
                };
                if let Ok(lease) = candidate {
                    ensure!(lease.0.remote_id() == expected, "peer identity mismatch");
                    let checked = timeout(
                        Duration::from_secs(3),
                        room_check(&lease.0, &self.room, dialer),
                    )
                    .await
                    .context("pairing timeout")
                    .and_then(|value| value);
                    match checked {
                        Ok(()) => return Ok::<_, anyhow::Error>(lease),
                        // An authorized roster can reach the dialer before the
                        // listener polls. Keep authorization strict, but retry
                        // early connection closure within the same pairing window.
                        Err(error) if lease.0.close_reason().is_none() => return Err(error),
                        Err(_) => {}
                    }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await??;
        let connection = lease.0.clone();
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            connection.close(1_u32.into(), b"pairing expired");
            bail!("pairing expired");
        }
        let outgoing = moq_net::Origin::random().produce();
        let incoming = moq_net::Origin::random().produce();
        let announced = incoming.consume();
        let own_id = self.endpoint.id().to_string();
        let mut broadcast = outgoing
            .create_broadcast(own_id.as_str())
            .context("duplicate identity")?;
        let track = broadcast.create_track(moq_net::Track::new(TRACK))?;
        let presence = broadcast.create_track(moq_net::Track::new(PRESENCE_TRACK))?;
        let wire = web_transport_iroh::Session::raw(connection.clone());
        let setup = async {
            if dialer {
                moq_net::Client::new()
                    .with_publish(outgoing.consume())
                    .with_consume(incoming)
                    .connect(wire)
                    .await
            } else {
                moq_net::Server::new()
                    .with_publish(outgoing.consume())
                    .with_consume(incoming)
                    .accept(wire)
                    .await
            }
        };
        let session = match timeout(Duration::from_secs(3), setup).await {
            Ok(Ok(session)) => session,
            _ => {
                connection.close(1_u32.into(), b"setup failed");
                bail!("MoQ setup failed");
            }
        };
        let (pcm_tx, pcm_rx) = watch::channel(None);
        let (muted_tx, muted_rx) = watch::channel(true);
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let handle = VoiceHandle {
            pcm: pcm_tx,
            muted: muted_tx,
            stop: stop_tx,
            activity: Arc::new(Mutex::new(None)),
        };
        let terminal_stop = handle.stop.clone();
        let task_conn = connection.clone();
        let deadline = self.deadline;
        let peer = expected.to_string();
        let task = tokio::spawn(async move {
            // Retain the local broadcast for the whole call. Never re-publish a
            // remote origin: each connection is peer-to-peer, not a mini-relay.
            let _broadcast = broadcast;
            status(VoiceStatus::Connected);
            tokio::select! {
                result = media(session, announced, track, presence, pcm_rx, muted_rx, peer.clone(), on_pcm, status.clone()) => {
                    if result.is_err() { status(VoiceStatus::Error("P2P media connection ended".into())); }
                }
                _ = stop_rx.changed() => {}
                _ = expiry(deadline) => {}
            }
            terminal_stop.send_replace(true);
            task_conn.close(0_u32.into(), b"call ended");
            status(VoiceStatus::PeerLeft(peer));
            status(VoiceStatus::Disconnected);
        });
        Ok(Call {
            handle,
            connection,
            task,
            _registration: registration,
            _lease: lease,
        })
    }

    pub async fn close(&self) {
        self.dispatcher.abort();
        self.registry.lock().unwrap().clear();
        self.endpoint.close().await;
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        self.dispatcher.abort();
        self.registry.lock().unwrap().clear();
        // Endpoint's final owner closes the socket; dispatcher cancellation
        // drops its clone and aborts all pending handshake tasks.
    }
}

async fn expiry(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

async fn dispatch_incoming(
    endpoint: iroh::Endpoint,
    registry: Registry,
    deadline: Option<Instant>,
) {
    let mut handshakes = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = expiry(deadline) => break,
            _ = handshakes.join_next(), if !handshakes.is_empty() => {},
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break; };
                if handshakes.len() >= MAX_HANDSHAKES {
                    incoming.refuse();
                    continue;
                }
                let registry = registry.clone();
                handshakes.spawn(async move {
                    // TLS identity is only available after handshake. Never
                    // expose room or MoQ/media to an unregistered identity.
                    let Ok(Ok(connection)) = timeout(Duration::from_secs(2), async { incoming.await }).await else { return; };
                    let lease = ConnectionLease(connection);
                    let sender = registry.lock().unwrap().get(&lease.0.remote_id()).and_then(Clone::clone);
                    if let Some(sender) = sender {
                        // Single-item inbox, nonblocking: duplicates are closed.
                        let _ = sender.try_send(lease);
                    }
                });
            }
        }
    }
    registry.lock().unwrap().clear();
}

/// Keep this owner alive while using cloned audio handles. Dropping it stops
/// media, including when the app leaves/backgrounds or a test fails.
pub struct Call {
    pub handle: VoiceHandle,
    connection: iroh::endpoint::Connection,
    task: tokio::task::JoinHandle<()>,
    _registration: Registration,
    _lease: ConnectionLease,
}
impl Call {
    /// Reports the CURRENT selected path, not whether a direct path merely exists.
    /// Direct over a Tailscale IP may itself ride DERP; this cannot detect that.
    pub fn route(&self) -> Route {
        if self.connection.close_reason().is_some() {
            return Route::Closed;
        }
        let paths = self.connection.paths();
        match paths.iter().find(|p| p.is_selected()) {
            Some(p) if p.is_ip() => Route::Direct,
            Some(p) if p.is_relay() => Route::Relayed,
            _ => Route::Unknown,
        }
    }
}
impl Drop for Call {
    fn drop(&mut self) {
        self.handle.shutdown();
        self.connection.close(0_u32.into(), b"call ended");
        self.task.abort();
    }
}

async fn room_check(conn: &iroh::endpoint::Connection, room: &str, dialer: bool) -> Result<()> {
    let (mut send, mut recv) = if dialer {
        conn.open_bi().await?
    } else {
        conn.accept_bi().await?
    };
    // Sending first is necessary: open_bi does not put a stream on the wire.
    send.write_all(room.as_bytes()).await?;
    send.finish()?;
    let remote = recv.read_to_end(64).await?;
    ensure!(remote == room.as_bytes(), "room mismatch");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn media(
    session: moq_net::Session,
    mut announced: moq_net::OriginConsumer,
    mut track: moq_net::TrackProducer,
    mut presence: moq_net::TrackProducer,
    mut pcm: watch::Receiver<Option<bytes::Bytes>>,
    mut muted: watch::Receiver<bool>,
    peer: String,
    on_pcm: PcmCallback,
    status: StatusCallback,
) -> Result<()> {
    presence.write_frame(bytes::Bytes::from_static(&[1, 1]))?;
    let mut receivers = tokio::task::JoinSet::new();
    let mut seen = false;
    loop {
        tokio::select! {
            result = session.closed() => { result?; break; }
            result = muted.changed() => {
                if result.is_err() { break; }
                let value = *muted.borrow_and_update();
                // Never leak a pre-mute sample when subsequently unmuting.
                pcm.borrow_and_update();
                presence.write_frame(bytes::Bytes::from(vec![1, u8::from(value)]))?;
            }
            result = pcm.changed() => {
                if result.is_err() { break; }
                let frame = pcm.borrow_and_update().clone();
                if !*muted.borrow() && let Some(frame) = frame { track.write_frame(frame)?; }
            }
            item = announced.announced() => {
                let Some((path, broadcast)) = item else { break; };
                // The authenticated TLS key, not a claimed broadcast name,
                // determines the identity used by the application's mixer.
                ensure!(path.to_string() == peer, "unbound broadcast identity");
                let Some(broadcast) = broadcast else { break; };
                ensure!(!seen, "duplicate peer broadcast");
                seen = true;
                status(VoiceStatus::PeerJoined(peer.clone()));
                let samples = broadcast.subscribe_track(&moq_net::Track::new(TRACK))?;
                let metadata = broadcast.subscribe_track(&moq_net::Track::new(PRESENCE_TRACK))?;
                let (id, callback, state) = (peer.clone(), on_pcm.clone(), status.clone());
                receivers.spawn(async move {
                    tokio::try_join!(receive(id.clone(), samples, callback), receive_presence(id, metadata, state))?;
                    Ok::<_, anyhow::Error>(())
                });
            }
            _ = receivers.join_next(), if !receivers.is_empty() => { break; }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn peer(room: &str) -> Peer {
        Peer::bind(
            "127.0.0.1:0".parse().unwrap(),
            room,
            NetworkMode::DirectOnly,
            Duration::from_secs(30),
        )
        .await
        .unwrap()
    }

    async fn frames(call: &Call, count: usize) {
        for _ in 0..count {
            call.handle.send_pcm(vec![1234; FRAME_SAMPLES]).unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn dialer_retries_until_listener_registers_without_admitting_unknown_keys() {
        let (a, b) = (peer("delayed").await, peer("delayed").await);
        let (dialer, listener) = if a.offer().id.as_bytes() < b.offer().id.as_bytes() {
            (&a, &b)
        } else {
            (&b, &a)
        };
        let (outgoing, incoming) =
            tokio::try_join!(dialer.pair(listener.offer(), |_, _| {}, |_| {}), async {
                tokio::time::sleep(Duration::from_millis(750)).await;
                listener.pair(dialer.offer(), |_, _| {}, |_| {}).await
            })
            .unwrap();
        assert_eq!(outgoing.route(), Route::Direct);
        assert_eq!(incoming.route(), Route::Direct);
        drop((outgoing, incoming));
        a.close().await;
        b.close().await;
    }

    #[tokio::test]
    async fn real_quic_bidirectional_pcm_mute_and_shutdown() {
        let (a, b) = (peer("family").await, peer("family").await);
        let a_id = a.offer().id.to_string();
        let b_id = b.offer().id.to_string();
        let a_count = Arc::new(AtomicUsize::new(0));
        let b_count = Arc::new(AtomicUsize::new(0));
        let (ac, bc) = (a_count.clone(), b_count.clone());
        let (status_tx, mut status_rx) = tokio::sync::mpsc::unbounded_channel();
        let (a_call, b_call) = tokio::try_join!(
            a.pair(
                b.offer(),
                move |id, pcm| {
                    assert_eq!(id, b_id);
                    assert_eq!(pcm, vec![1234; FRAME_SAMPLES]);
                    ac.fetch_add(1, Ordering::SeqCst);
                },
                |_| {}
            ),
            b.pair(
                a.offer(),
                move |id, pcm| {
                    assert_eq!(id, a_id);
                    assert_eq!(pcm, vec![1234; FRAME_SAMPLES]);
                    bc.fetch_add(1, Ordering::SeqCst);
                },
                move |event| {
                    let _ = status_tx.send(event);
                }
            ),
        )
        .unwrap();
        // Transport itself enforces initial mute even if capture misbehaves.
        frames(&a_call, 20).await;
        assert_eq!(b_count.load(Ordering::SeqCst), 0);
        a_call.handle.set_muted(false);
        b_call.handle.set_muted(false);
        tokio::join!(frames(&a_call, 35), frames(&b_call, 35));
        assert!(a_count.load(Ordering::SeqCst) >= 5);
        assert!(b_count.load(Ordering::SeqCst) >= 5);
        assert_eq!(a_call.route(), Route::Direct);
        assert_eq!(b_call.route(), Route::Direct);
        timeout(Duration::from_secs(3), async {
            loop {
                let event = status_rx.recv().await.expect("status stream closed");
                if event == VoiceStatus::PeerMuted(a.offer().id.to_string(), false) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        a_call.handle.set_muted(true);
        timeout(Duration::from_secs(3), async {
            loop {
                let event = status_rx.recv().await.expect("status stream closed");
                if event == VoiceStatus::PeerMuted(a.offer().id.to_string(), true) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        // Drain any already-in-flight frame before checking the stable counter.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let before = b_count.load(Ordering::SeqCst);
        frames(&a_call, 15).await;
        assert_eq!(b_count.load(Ordering::SeqCst), before);
        drop(a_call);
        timeout(Duration::from_secs(3), async {
            while b_call.route() != Route::Closed {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        drop(b_call);
        a.close().await;
        b.close().await;
    }

    #[tokio::test]
    async fn three_peer_mesh_concurrent_pairing_and_independent_leave() {
        let (a, b, c) = (peer("mesh").await, peer("mesh").await, peer("mesh").await);
        let counts: Vec<_> = (0..6).map(|_| Arc::new(AtomicUsize::new(0))).collect();
        let callback = |index: usize, expected: String| {
            let count = counts[index].clone();
            move |id: String, pcm: Vec<i16>| {
                assert_eq!(id, expected);
                assert_eq!(pcm, vec![1234; FRAME_SAMPLES]);
                count.fetch_add(1, Ordering::SeqCst);
            }
        };
        // All three links negotiate simultaneously: two incoming accepts on
        // the highest-key endpoint used to race and reject each other's keys.
        let (ab, ac, ba, bc, ca, cb) = tokio::try_join!(
            a.pair(b.offer(), callback(0, b.offer().id.to_string()), |_| {}),
            a.pair(c.offer(), callback(1, c.offer().id.to_string()), |_| {}),
            b.pair(a.offer(), callback(2, a.offer().id.to_string()), |_| {}),
            b.pair(c.offer(), callback(3, c.offer().id.to_string()), |_| {}),
            c.pair(a.offer(), callback(4, a.offer().id.to_string()), |_| {}),
            c.pair(b.offer(), callback(5, b.offer().id.to_string()), |_| {}),
        )
        .unwrap();
        for call in [&ab, &ac, &ba, &bc, &ca, &cb] {
            call.handle.set_muted(false);
            assert_eq!(call.route(), Route::Direct);
        }
        tokio::join!(
            frames(&ab, 35),
            frames(&ac, 35),
            frames(&ba, 35),
            frames(&bc, 35),
            frames(&ca, 35),
            frames(&cb, 35)
        );
        for count in &counts {
            assert!(count.load(Ordering::SeqCst) >= 5);
        }
        drop(ab);
        drop(ac);
        a.close().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let before_bc = counts[3].load(Ordering::SeqCst);
        let before_cb = counts[5].load(Ordering::SeqCst);
        tokio::join!(frames(&bc, 20), frames(&cb, 20));
        assert!(counts[3].load(Ordering::SeqCst) >= before_bc + 5);
        assert!(counts[5].load(Ordering::SeqCst) >= before_cb + 5);
        assert_eq!(bc.route(), Route::Direct);
        assert_eq!(cb.route(), Route::Direct);
        drop((ba, bc, ca, cb));
        b.close().await;
        c.close().await;
    }

    #[tokio::test]
    async fn cancelled_pair_removes_authorization_and_allows_retry() {
        let (a, b) = (peer("cancel").await, peer("cancel").await);
        let (listener, dialer) = if a.offer().id.as_bytes() > b.offer().id.as_bytes() {
            (&a, &b)
        } else {
            (&b, &a)
        };
        assert!(
            timeout(
                Duration::from_millis(25),
                listener.pair(dialer.offer(), |_, _| {}, |_| {})
            )
            .await
            .is_err()
        );
        assert!(listener.registry.lock().unwrap().is_empty());
        let (left, right) = tokio::try_join!(
            listener.pair(dialer.offer(), |_, _| {}, |_| {}),
            dialer.pair(listener.offer(), |_, _| {}, |_| {})
        )
        .unwrap();
        drop((left, right));
        assert!(listener.registry.lock().unwrap().is_empty());
        assert!(dialer.registry.lock().unwrap().is_empty());
        a.close().await;
        b.close().await;
    }

    #[tokio::test]
    async fn wrong_room_is_rejected_before_media() {
        let (a, b) = (peer("one").await, peer("two").await);
        let (left, right) = tokio::join!(
            a.pair(b.offer(), |_, _| panic!("unauthorized PCM"), |_| {}),
            b.pair(a.offer(), |_, _| panic!("unauthorized PCM"), |_| {}),
        );
        assert!(left.is_err() && right.is_err());
        a.close().await;
        b.close().await;
    }

    #[tokio::test]
    async fn unapproved_tls_key_is_rejected_then_approved_peer_connects() {
        let (a, b) = (peer("family").await, peer("family").await);
        let (dialer, listener) = if a.offer().id.as_bytes() < b.offer().id.as_bytes() {
            (&a, &b)
        } else {
            (&b, &a)
        };
        let rogue = peer("family").await;
        let accepted = listener.pair(dialer.offer(), |_, _| {}, |_| {});
        let attempt = async {
            let conn = rogue
                .endpoint
                .connect(listener.offer(), b"moq-lite-03")
                .await
                .unwrap();
            timeout(Duration::from_secs(3), conn.closed())
                .await
                .unwrap();
            dialer.pair(listener.offer(), |_, _| {}, |_| {}).await
        };
        let (listener_call, dialer_call) = tokio::try_join!(accepted, attempt).unwrap();
        assert_eq!(listener_call.route(), Route::Direct);
        drop(listener_call);
        drop(dialer_call);
        a.close().await;
        b.close().await;
        rogue.close().await;
    }

    #[tokio::test]
    async fn expiry_closes_existing_call_and_rejects_repair() {
        let a = Peer::bind(
            "127.0.0.1:0".parse().unwrap(),
            "room",
            NetworkMode::DirectOnly,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        let b = peer("room").await;
        let (left, right) = tokio::try_join!(
            a.pair(b.offer(), |_, _| {}, |_| {}),
            b.pair(a.offer(), |_, _| {}, |_| {}),
        )
        .unwrap();
        timeout(Duration::from_secs(4), async {
            while left.route() != Route::Closed || right.route() != Route::Closed {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert!(left.handle.send_pcm(vec![0; FRAME_SAMPLES]).is_err());
        assert!(!left.handle.is_speaking());
        assert!(a.pair(b.offer(), |_, _| {}, |_| {}).await.is_err());
        drop(left);
        drop(right);
        a.close().await;
        b.close().await;
    }
}
