//! Server-signaled mesh over peer-authenticated QUIC, direct or relayed.
use super::*;
use crate::p2p::{Call, NetworkMode, Offer, Peer, Route, iroh};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::atomic::{AtomicBool, Ordering},
};
use tokio::{
    task::{AbortHandle, JoinSet},
    time::Instant,
};

/// Reuse across joins from one app instance; independent clients use separate gates.
#[derive(Clone, Default)]
pub struct RoomLifecycle(Arc<tokio::sync::Mutex<Option<Instant>>>);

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
    relay_url: Option<String>,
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
    capabilities: [&'static str; 1],
    channel_id: &'a str,
    endpoint_id: String,
    #[serde(flatten)]
    routes: LocalRoutes,
}
#[derive(Serialize)]
struct Poll {
    session_id: String,
    #[serde(flatten)]
    routes: LocalRoutes,
}
#[derive(Serialize)]
struct PollWithdraw {
    session_id: String,
    withdraw: bool,
}

#[derive(Default)]
struct WithdrawalState {
    withdrawn: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum PollAction {
    Advertise,
    Withdraw,
    Skip,
}

impl WithdrawalState {
    fn next_action(&mut self, empty_routes: bool) -> PollAction {
        if empty_routes {
            if self.withdrawn {
                PollAction::Skip
            } else {
                PollAction::Withdraw
            }
        } else {
            // Reset before awaiting the response: if the server accepts recovered
            // routes and the response is lost, a subsequent route loss must withdraw.
            self.withdrawn = false;
            PollAction::Advertise
        }
    }

    fn finish_withdraw(&mut self, succeeded: bool) {
        if succeeded {
            self.withdrawn = true;
        }
    }
}

#[derive(Clone, PartialEq, Serialize)]
struct LocalRoutes {
    addresses: Vec<String>,
    relay_url: Option<String>,
}

impl LocalRoutes {
    fn current(peer: &Peer, allowed: &AllowedRelays) -> Self {
        // One snapshot, with only connected relays, for both route types.
        let offer = peer.offer();
        Self {
            addresses: addresses(&offer),
            relay_url: allowed.advertised(&offer),
        }
    }

    fn is_empty(&self) -> bool {
        self.addresses.is_empty() && self.relay_url.is_none()
    }
}

#[derive(Serialize)]
struct Leave<'a> {
    session_id: &'a str,
}
// Sample both clocks before sending the request. Tokio timers use monotonic
// time, which stops during suspend on Android and Linux.
fn boottime_now() -> Option<Duration> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let mut ts = std::mem::MaybeUninit::<libc::timespec>::uninit();
        // SAFETY: clock_gettime initializes the writable timespec only on success.
        let ts = unsafe {
            if libc::clock_gettime(libc::CLOCK_BOOTTIME, ts.as_mut_ptr()) != 0 {
                return None;
            }
            ts.assume_init()
        };
        Some(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        static ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        Some(ORIGIN.get_or_init(Instant::now).elapsed())
    }
}

#[derive(Clone, Copy)]
struct LeaseClock {
    instant: Instant,
    boot: Option<Duration>,
}

impl LeaseClock {
    fn now() -> Self {
        Self {
            instant: Instant::now(),
            boot: boottime_now(),
        }
    }

    fn deadline(self, seconds: u64) -> Lease {
        let ttl = Duration::from_secs(seconds);
        Lease {
            until: self.instant + ttl,
            boot_until: self.boot.map(|boot| boot + ttl),
        }
    }
}

#[derive(Clone, Copy)]
struct Lease {
    until: Instant,
    boot_until: Option<Duration>,
}
impl Lease {
    fn valid_at(self, now: LeaseClock) -> bool {
        now.instant < self.until
            && now
                .boot
                .zip(self.boot_until)
                .is_some_and(|(now, end)| now < end)
    }

    fn wake_at(self, now: LeaseClock) -> Instant {
        self.until.min(
            now.instant
                + self
                    .boot_until
                    .zip(now.boot)
                    .map_or(Duration::ZERO, |(end, now)| end.saturating_sub(now)),
        )
    }

    fn valid(self) -> bool {
        self.valid_at(LeaseClock::now())
    }
}

// A gate belongs to one uninterrupted authorization. Revocation and the
// synchronous MoQ write share the lock so a completed revoke fences all writes.
pub(crate) struct AuthGate {
    active: AtomicBool,
    lease: Mutex<Lease>,
    #[cfg(test)]
    clock: Option<LeaseClock>,
}

impl AuthGate {
    fn new(lease: Lease) -> Self {
        Self {
            active: AtomicBool::new(true),
            lease: Mutex::new(lease),
            #[cfg(test)]
            clock: None,
        }
    }

    fn revoke(&self) {
        let _guard = self.lease.lock().unwrap();
        self.active.store(false, Ordering::Release);
    }

    fn renew(&self, next: Lease) -> bool {
        let mut lease = self.lease.lock().unwrap();
        if !self.active.load(Ordering::Acquire) || !lease.valid() {
            self.active.store(false, Ordering::Release);
            return false;
        }
        *lease = next;
        true
    }

    pub(crate) fn authorized<T>(&self, write: impl FnOnce() -> T) -> Option<T> {
        let lease = self.lease.lock().unwrap();
        #[cfg(test)]
        let now = self.clock.unwrap_or_else(LeaseClock::now);
        #[cfg(not(test))]
        let now = LeaseClock::now();
        if !self.active.load(Ordering::Acquire) || !lease.valid_at(now) {
            self.active.store(false, Ordering::Release);
            return None;
        }
        Some(write())
    }

    fn valid(&self) -> bool {
        self.authorized(|| ()).is_some()
    }
}

struct Authorization {
    endpoint: String,
    identity: String,
    gate: Arc<AuthGate>,
    generation: u64,
}
impl Drop for Authorization {
    fn drop(&mut self) {
        self.gate.revoke();
    }
}
type Roster = Arc<Mutex<HashMap<String, Authorization>>>;
struct Slot {
    generation: u64,
    remote: Remote,
    offer: Offer,
    call: Option<Call>,
    pending: Option<AbortHandle>,
    attempts: u8,
    retry_at: Instant,
}
impl Slot {
    fn reset(&mut self) {
        self.attempts = 0;
        self.retry_at = Instant::now();
    }
    fn connected(&mut self, call: Call, muted: bool) {
        self.attempts = 0; // Consecutive failures, not lifetime connections.
        if !call.apply_room_mute(muted) {
            return;
        }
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

struct DisconnectGuard(StatusCallback);

impl Drop for DisconnectGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            (self.0)(VoiceStatus::Error(
                "Voice stopped unexpectedly. Please rejoin.".into(),
            ));
        }
        (self.0)(VoiceStatus::Disconnected);
    }
}

fn run_worker(
    build: impl FnOnce() -> std::io::Result<tokio::runtime::Runtime>,
    disconnect: DisconnectGuard,
    room: impl Future<Output = Result<()>>,
) {
    let status = &disconnect.0;
    match build() {
        Ok(runtime) => {
            status(VoiceStatus::Connecting);
            if runtime.block_on(room).is_err() {
                // Never surface raw HTTP/QUIC errors (URLs and credentials).
                status(VoiceStatus::Error(
                    "Voice stopped. Check your connection and room access, then rejoin.".into(),
                ));
            }
        }
        Err(_) => status(VoiceStatus::Error("Cannot start voice runtime".into())),
    }
}

pub fn spawn(
    config: RoomConfig,
    on_pcm: impl Fn(String, Vec<i16>) + Send + Sync + 'static,
    on_status: impl Fn(VoiceStatus) + Send + Sync + 'static,
) -> Result<VoiceHandle> {
    let base = server_url(&config)?;
    let network_change = Arc::<tokio::sync::Notify>::default();
    let changes = network_change.clone();
    let (pcm_tx, pcm_rx) = watch::channel(None);
    let (muted_tx, muted_rx) = watch::channel(true);
    let (stop_tx, stop_rx) = watch::channel(false);
    let pcm: PcmCallback = Arc::new(on_pcm);
    let status: StatusCallback = Arc::new(on_status);
    std::thread::Builder::new()
        .name("walkie-p2p-room".into())
        .spawn(move || {
            let disconnect = DisconnectGuard(status.clone());
            run_worker(
                || {
                    tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(2)
                        .enable_all()
                        .build()
                },
                disconnect,
                run(
                    config, base, pcm_rx, muted_rx, stop_rx, changes, pcm, status,
                ),
            );
        })?;
    Ok(VoiceHandle {
        network_change,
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

async fn request<R: serde::de::DeserializeOwned, T: Serialize>(
    client: &reqwest::Client,
    base: &url::Url,
    token: &str,
    route: &str,
    body: &T,
) -> Result<R> {
    let mut response = client
        .post(base.join(route)?)
        .bearer_auth(token)
        .json(body)
        .send()
        .await?
        .error_for_status()?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "unexpected HTTP status"
    );
    let mut bytes = Vec::new();
    // reqwest 0.12 can label a truncated TCP body as Decode. Only a
    // complete body reaches serde_json, so read failures are transport I/O.
    while let Some(chunk) = response.chunk().await.map_err(std::io::Error::other)? {
        ensure!(
            bytes.len() + chunk.len() <= 16384,
            "oversized signaling response"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

#[derive(Deserialize)]
struct RelayList {
    relays: Vec<RelayEntry>,
}
#[derive(Deserialize)]
struct RelayEntry {
    url: String,
    quic_port: Option<u16>,
    auth_token: Option<String>,
}

#[derive(Default)]
struct AllowedRelays {
    urls: HashSet<String>,
    relative: Option<String>,
}
impl AllowedRelays {
    fn advertised(&self, offer: &Offer) -> Option<String> {
        let url = offer
            .relay_urls()
            .map(ToString::to_string)
            .find(|url| self.urls.contains(url))?;
        if self.relative.as_ref() == Some(&url) {
            Some("/iroh/".into())
        } else {
            Some(url)
        }
    }
}
fn relay_mode(base: &url::Url, config: RelayList) -> Result<(NetworkMode, AllowedRelays)> {
    let mut allowed = AllowedRelays::default();
    ensure!(config.relays.len() <= 4, "too many relays");
    let mut entries = Vec::new();
    let mut require_v3 = false;
    for entry in config.relays {
        let relative = entry.url == "/iroh/";
        let url = if relative {
            base.join("/iroh/")?
        } else {
            url::Url::parse(&entry.url)?
        };
        let loopback = |u: &url::Url| {
            u.host_str().is_some_and(|s| {
                s.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
            })
        };
        ensure!(
            entry.url.len() <= 256
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && entry.quic_port != Some(0)
                && (url.scheme() == "https"
                    || (url.scheme() == "http" && loopback(base) && loopback(&url))),
            "invalid relay configuration"
        );
        let mut relay = iroh::RelayConfig::new(
            url.into(),
            entry.quic_port.map(iroh_relay::RelayQuicConfig::new),
        );
        let canonical = relay.url.to_string();
        ensure!(allowed.urls.insert(canonical.clone()), "duplicate relay");
        if relative {
            allowed.relative = Some(canonical);
        }
        if let Some(token) = entry.auth_token {
            ensure!(
                !token.is_empty() && token.len() <= 512,
                "invalid relay credential"
            );
            relay = relay.with_auth_token(token);
            // An origin-less embedded server cannot sign a configured URL.
            require_v3 |= !relative;
        }
        entries.push(relay);
    }
    let mode = if entries.is_empty() {
        NetworkMode::DirectOnly
    } else {
        NetworkMode::RelayAssisted {
            relay_map: entries.into_iter().collect(),
            require_v3,
        }
    };
    Ok((mode, allowed))
}

fn valid_addr(addr: &SocketAddr) -> bool {
    use std::net::IpAddr;
    addr.port() != 0
        && !addr.ip().is_unspecified()
        && !addr.ip().is_multicast()
        && match addr.ip() {
            IpAddr::V4(ip) => !ip.is_link_local() && !ip.is_broadcast(),
            IpAddr::V6(ip) => !ip.is_unicast_link_local() && ip.to_ipv4_mapped().is_none(),
        }
}
fn addresses(offer: &Offer) -> Vec<String> {
    use std::net::IpAddr;
    let mut list: Vec<_> = offer.ip_addrs().copied().filter(valid_addr).collect();
    if offer.relay_urls().next().is_some() || list.iter().any(|a| !a.ip().is_loopback()) {
        list.retain(|a| !a.ip().is_loopback());
    }
    list.sort_by_key(|a| {
        let private = match a.ip() {
            IpAddr::V4(ip) => ip.is_private() || matches!(ip.octets(), [100, 64..=127, _, _]),
            IpAddr::V6(ip) => ip.is_unique_local(),
        };
        (private, *a)
    });
    list.dedup();
    list.iter().take(8).map(ToString::to_string).collect()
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
fn offer(remote: &Remote, allowed: &AllowedRelays) -> Result<Offer> {
    ensure!(
        hex(&remote.endpoint_id, 64) && hex(&remote.session_id, 32) && identity(&remote.identity),
        "invalid peer identity"
    );
    ensure!(
        (!remote.addresses.is_empty() || remote.relay_url.is_some()) && remote.addresses.len() <= 8,
        "invalid peer addresses"
    );
    let mut offer = Offer::new(remote.endpoint_id.parse()?);
    if let Some(url) = &remote.relay_url {
        let url = if url == "/iroh/" {
            allowed
                .relative
                .as_ref()
                .context("unknown relative relay")?
        } else {
            url
        };
        ensure!(allowed.urls.contains(url), "unlisted peer relay");
        offer = offer.with_relay_url(url.parse()?);
    }
    for value in &remote.addresses {
        ensure!(value.len() <= 64, "invalid peer address");
        let addr: SocketAddr = value.parse()?;
        ensure!(valid_addr(&addr), "invalid peer address");
        offer = offer.with_ip_addr(addr);
    }
    Ok(offer)
}

#[allow(clippy::too_many_arguments)]
fn apply_snapshot(
    allowed: &AllowedRelays,
    snapshot: Snapshot,
    own: &str,
    channel: &str,
    started: LeaseClock,
    roster: &Roster,
    slots: &mut HashMap<String, Slot>,
    status: &StatusCallback,
) -> Result<Lease> {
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
    let lease = started.deadline(30);
    ensure!(lease.valid(), "stale signaling snapshot");
    let mut next = HashMap::new();
    let mut offers = HashMap::new();
    let mut endpoints = HashSet::new();
    let mut identities = HashSet::new();
    static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let next_generation = || GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    for remote in &snapshot.peers {
        let previous = offers.insert(remote.session_id.clone(), offer(remote, allowed)?);
        ensure!(
            remote.session_id != own
                && endpoints.insert(remote.endpoint_id.clone())
                && identities.insert(remote.identity.clone())
                && previous.is_none(),
            "duplicate signaling peer"
        );
        let ttl = remote
            .expires_at
            .saturating_sub(snapshot.expires_at - 30)
            .min(30);
        let peer_lease = started.deadline(ttl);
        if !peer_lease.valid() {
            continue;
        }
        next.insert(remote.session_id.clone(), peer_lease);
    }
    // Validate the entire snapshot before renewing any live gate. Dropping
    // removed entries revokes even calls still queued in the pair JoinSet.
    {
        let mut guard = roster.lock().unwrap();
        guard.retain(|id, _| next.contains_key(id));
        for remote in &snapshot.peers {
            let Some(&lease) = next.get(&remote.session_id) else {
                continue;
            };
            if guard.get(&remote.session_id).is_some_and(|auth| {
                auth.endpoint == remote.endpoint_id
                    && auth.identity == remote.identity
                    && auth.gate.renew(lease)
            }) {
                continue;
            }
            guard.insert(
                remote.session_id.clone(),
                Authorization {
                    endpoint: remote.endpoint_id.clone(),
                    identity: remote.identity.clone(),
                    gate: Arc::new(AuthGate::new(lease)),
                    generation: next_generation(),
                },
            );
        }
    }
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
        let candidate = offers
            .remove(&remote.session_id)
            .context("missing peer offer")?;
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
                offer: candidate.clone(),
                call: None,
                pending: None,
                attempts: 0,
                retry_at: Instant::now(),
            });
        if slot.offer != candidate {
            if let Some(task) = &slot.pending {
                // Invalidate even a successful result already queued in the
                // JoinSet. Keep the handle until join confirms deregistration.
                slot.generation = next_generation();
                let mut guard = roster.lock().unwrap();
                let auth = guard.get_mut(&remote.session_id).unwrap();
                auth.gate.revoke();
                auth.gate = Arc::new(AuthGate::new(next[&remote.session_id]));
                auth.generation = slot.generation;
                task.abort();
            }
            slot.reset();
            slot.offer = candidate;
        }
        slot.remote = remote;
    }
    Ok(lease)
}

fn schedule(
    peer: &Arc<Peer>,
    roster: &Roster,
    slots: &mut HashMap<String, Slot>,
    tasks: &mut JoinSet<PairResult>,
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
        let remote_offer = slot.offer.clone();
        slot.attempts += 1;
        let expected = slot.generation;
        let (peer, id, roster, pcm, status) = (
            peer.clone(),
            id.clone(),
            roster.clone(),
            pcm.clone(),
            status.clone(),
        );
        let gate = roster.lock().unwrap()[&id].gate.clone();
        slot.pending = Some(tasks.spawn(async move {
            let (pcm_roster, pcm_id) = (roster.clone(), id.clone());
            let status_id = id.clone();
            let result = peer
                .pair_authorized(
                    remote_offer,
                    Some(gate),
                    move |_, samples| {
                        let guard = pcm_roster.lock().unwrap();
                        if let Some(auth) = guard
                            .get(&pcm_id)
                            .filter(|auth| auth.generation == expected && auth.gate.valid())
                        {
                            pcm(auth.identity.clone(), samples);
                        }
                    },
                    move |event| {
                        let guard = roster.lock().unwrap();
                        if let Some(auth) = guard
                            .get(&status_id)
                            .filter(|auth| auth.generation == expected && auth.gate.valid())
                        {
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

type PairResult = (String, u64, Result<Call>);

fn finish_pair(
    slots: &mut HashMap<String, Slot>,
    result: Result<(tokio::task::Id, PairResult), tokio::task::JoinError>,
    muted: bool,
    status: &StatusCallback,
) {
    let task_id = match &result {
        Ok((id, _)) => *id,
        Err(error) => error.id(),
    };
    for slot in slots.values_mut() {
        if slot
            .pending
            .as_ref()
            .is_some_and(|task| task.id() == task_id)
        {
            slot.pending = None;
        }
    }
    if let Ok((_, (id, expected, result))) = result
        && let Some(slot) = slots
            .get_mut(&id)
            .filter(|slot| slot.generation == expected)
    {
        match result {
            Ok(call) => {
                slot.connected(call, muted);
            }
            Err(_) => {
                log::warn!("voice pairing failed on attempt {}", slot.attempts);
                slot.retry_at = Instant::now() + Duration::from_secs(2);
                if slot.attempts >= 3 {
                    status(VoiceStatus::Error("Voice peer unreachable after three attempts. Check connectivity or rejoin.".into()));
                }
            }
        }
    }
}

fn suspend(roster: &Roster, slots: &mut HashMap<String, Slot>, status: &StatusCallback) {
    // Revoke callbacks before cancelling pending pairs and dropping live calls.
    roster.lock().unwrap().clear();
    for (_, slot) in slots.drain() {
        status(VoiceStatus::PeerLeft(slot.remote.identity.clone()));
    }
}

fn interrupt_media(
    roster: &Roster,
    slots: &mut HashMap<String, Slot>,
    status: &StatusCallback,
    interrupted: &mut bool,
) {
    suspend(roster, slots, status);
    if !*interrupted {
        *interrupted = true;
        status(VoiceStatus::Error(
            "Voice interrupted. Reconnecting…".into(),
        ));
    }
}

fn transient(error: &anyhow::Error) -> bool {
    error.is::<std::io::Error>()
        || error.downcast_ref::<reqwest::Error>().is_some_and(|e| {
            e.is_timeout()
                || e.is_connect()
                || e.is_body()
                || (e.is_request() && e.status().is_none())
                || e.status().is_some_and(|s| s.is_server_error())
        })
}

#[allow(clippy::too_many_arguments)]
async fn run(
    config: RoomConfig,
    base: url::Url,
    mut pcm: watch::Receiver<Option<bytes::Bytes>>,
    mut muted: watch::Receiver<bool>,
    mut stop: watch::Receiver<bool>,
    network_change: Arc<tokio::sync::Notify>,
    callback: PcmCallback,
    status: StatusCallback,
) -> Result<()> {
    if *stop.borrow() {
        return Ok(());
    }
    let lifecycle = config.lifecycle.clone();
    let mut handoff = tokio::select! {
        _ = stop.changed() => return Ok(()),
        guard = lifecycle.0.lock() => guard,
    };
    if *stop.borrow() {
        return Ok(());
    }
    if let Some(deadline) = *handoff {
        tokio::select! {
            _ = stop.changed() => return Ok(()),
            _ = tokio::time::sleep_until(deadline) => *handoff = None,
        }
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let key = iroh::SecretKey::generate();
    let endpoint_id = key.public().to_string();
    let body = serde_json::json!({"channel_id":config.channel_id,"endpoint_id":endpoint_id});
    let response = tokio::select! {
        _ = stop.changed() => return Ok(()),
        result = request::<RelayList, _>(
            &client, &base, &config.token, "api/voice/p2p/relay-config", &body
        ) => result,
    };
    let (mode, allowed) = match response {
        Err(e)
            if e.downcast_ref::<reqwest::Error>().and_then(|e| e.status())
                == Some(reqwest::StatusCode::NOT_FOUND) =>
        {
            (NetworkMode::DirectOnly, AllowedRelays::default())
        }
        other => relay_mode(&base, other?)?,
    };
    let assisted = matches!(mode, NetworkMode::RelayAssisted { .. });
    let peer = tokio::select! {
        _ = stop.changed() => return Ok(()),
        result = Peer::bind_room(key, &config.channel_id, mode) => Arc::new(result?),
    };
    let roster = Roster::default();
    let mut slots = HashMap::<String, Slot>::new();
    let mut pairs = JoinSet::new();
    let mut polls = JoinSet::new();
    let mut session = String::new();
    let mut release_after = Instant::now();
    let result: Result<()> = async {
        let discovery = Instant::now() + Duration::from_secs(if assisted { 10 } else { 4 });
        if assisted {
            tokio::select! {
                _ = stop.changed() => return Ok(()),
                online = peer.wait_online(Duration::from_secs(5)) => {
                    if !online {
                        log::warn!("relay startup pending: {}", peer.home_relay_status_summary());
                    }
                }
            }
        }
        let mut local = LocalRoutes::current(&peer, &allowed);
        while local.is_empty() {
            ensure!(Instant::now() < discovery, "no voice routes available");
            tokio::select! {
                _ = stop.changed() => return Ok(()),
                _ = tokio::time::sleep(Duration::from_millis(50)) => {
                    local = LocalRoutes::current(&peer, &allowed);
                }
            }
        }
        let started = LeaseClock::now();
        log::info!("joining voice with {} IP candidates, {}", local.addresses.len(), peer.home_relay_status_summary());
        let join_body = Join {
            channel_id: &config.channel_id,
            endpoint_id,
            routes: local.clone(),
            capabilities: ["iroh-relay-v1"],
        };
        release_after = started.instant + Duration::from_secs(34);
        let joined: Snapshot = tokio::select! {
            _ = stop.changed() => return Ok(()),
            result = request(&client, &base, &config.token, "api/voice/p2p/join", &join_body) => result?,
        };
        ensure!(hex(&joined.session_id, 32), "invalid session id");
        session = joined.session_id.clone();
        let mut lease = apply_snapshot(&allowed, joined, &session, &config.channel_id, started, &roster, &mut slots, &status)?;
        pcm.borrow_and_update();
        let mut interrupted = false;
        let mut withdrawal = WithdrawalState::default();
        status(VoiceStatus::Connected);
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let now = LeaseClock::now();
            ensure!(lease.valid_at(now), "signaling lease expired");
            let mut next_expiry = lease.wake_at(now);
            {
                let mut guard = roster.lock().unwrap();
                guard.retain(|_, auth| {
                    let lease = *auth.gate.lease.lock().unwrap();
                    if !auth.gate.active.load(Ordering::Acquire) || !lease.valid_at(now) { return false; }
                    next_expiry = next_expiry.min(lease.wake_at(now));
                    true
                });
            }
            slots.retain(|id, slot| {
                let keep = roster.lock().unwrap().contains_key(id);
                if !keep { status(VoiceStatus::PeerLeft(slot.remote.identity.clone())); }
                keep
            });
            schedule(&peer, &roster, &mut slots, &mut pairs, &callback, &status)?;
            tokio::select! {
                _ = stop.changed() => break,
                _ = tokio::time::sleep_until(next_expiry) => continue,
                _ = network_change.notified() => {
                    tokio::select! {
                        _ = stop.changed() => break,
                        _ = peer.network_change() => {}
                    }
                    for slot in slots.values_mut() { slot.reset(); }
                    tick.reset_immediately();
                },
                _ = tick.tick(), if polls.is_empty() => {
                    ensure!(lease.valid(), "signaling lease expired");
                    let current = LocalRoutes::current(&peer, &allowed);
                    if current != local {
                        for slot in slots.values_mut() { slot.reset(); }
                        log::info!("voice routes changed: {} IP candidates, {}",
                            current.addresses.len(), peer.home_relay_status_summary());
                        local = current;
                    }
                    match withdrawal.next_action(local.is_empty()) {
                        PollAction::Skip => {
                            interrupt_media(&roster, &mut slots, &status, &mut interrupted);
                            pairs.abort_all();
                            pcm.borrow_and_update();
                            continue;
                        }
                        PollAction::Withdraw => {
                            // Clear stale relay/address offers on the server without
                            // extending the lease until a usable route returns.
                            interrupt_media(&roster, &mut slots, &status, &mut interrupted);
                            pairs.abort_all();
                            pcm.borrow_and_update();
                            let (client, base, token) = (client.clone(), base.clone(), config.token.clone());
                            let body = PollWithdraw { session_id: session.clone(), withdraw: true };
                            polls.spawn(async move {
                                let started = LeaseClock::now();
                                let response = request::<Snapshot, _>(
                                    &client, &base, &token, "api/voice/p2p/poll", &body
                                ).await;
                                (started, true, response)
                            });
                            continue;
                        }
                        PollAction::Advertise => {}
                    }
                    let (client, base, token) = (client.clone(), base.clone(), config.token.clone());
                    let body = Poll { session_id: session.clone(), routes: local.clone() };
                    release_after = Instant::now() + Duration::from_secs(34);
                    polls.spawn(async move {
                        let started = LeaseClock::now();
                        let response = request::<Snapshot, _>(
                            &client, &base, &token, "api/voice/p2p/poll", &body
                        ).await;
                        (started, false, response)
                    });
                },
                Some(result) = polls.join_next(), if !polls.is_empty() => {
                    let (started, is_withdraw, snapshot) = result?;
                    ensure!(lease.valid(), "signaling lease expired");
                    match snapshot {
                        Ok(_) if is_withdraw => withdrawal.finish_withdraw(true),
                        Ok(snapshot) => {
                            lease = apply_snapshot(
                                &allowed, snapshot, &session, &config.channel_id, started,
                                &roster, &mut slots, &status
                            )?;
                            if interrupted {
                                interrupted = false;
                                pcm.borrow_and_update();
                                status(VoiceStatus::Connected);
                            }
                        }
                        Err(error) if transient(&error) => {
                            if is_withdraw {
                                withdrawal.finish_withdraw(false);
                            }
                            log::warn!("voice signaling unavailable, suspending media");
                            interrupt_media(&roster, &mut slots, &status, &mut interrupted);
                            pairs.abort_all();
                            pcm.borrow_and_update();
                        }
                        Err(error) => return Err(error),
                    }
                },
                Some(result) = pairs.join_next_with_id(), if !pairs.is_empty() => {
                    // Release the watch read guard before callbacks take client locks.
                    let value = *muted.borrow();
                    pcm.borrow_and_update();
                    finish_pair(&mut slots, result, value, &status);
                },
                changed = muted.changed() => {
                    ensure!(lease.valid(), "signaling lease expired");
                    if changed.is_err() { break; }
                    let value = *muted.borrow_and_update();
                    pcm.borrow_and_update();
                    let guard = roster.lock().unwrap();
                    for (id, slot) in &slots {
                        if guard.get(id).is_some_and(|auth| auth.gate.valid()) && let Some(call) = &slot.call {
                            call.handle.set_muted(value);
                        }
                    }
                },
                changed = pcm.changed() => {
                    ensure!(lease.valid(), "signaling lease expired");
                    if changed.is_err() { break; }
                    let frame = pcm.borrow_and_update().clone();
                    let transmitting = !*muted.borrow();
                    if transmitting && let Some(frame) = frame {
                        let guard = roster.lock().unwrap();
                        for (id, slot) in &slots {
                            if guard.get(id).is_some_and(|auth| auth.gate.valid()) && let Some(call) = &slot.call {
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
        // Defer the next join instead of delaying the current UI teardown.
        *handoff = Some(release_after);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_exit_before_runtime_still_disconnects_once() {
        let (tx, rx) = std::sync::mpsc::channel();
        let status: StatusCallback = Arc::new(move |s| tx.send(s).unwrap());
        run_worker(
            || Err(std::io::Error::other("test")),
            DisconnectGuard(status),
            async { panic!("room must not run after runtime startup failure") },
        );
        assert_eq!(
            rx.into_iter().collect::<Vec<_>>(),
            vec![
                VoiceStatus::Error("Cannot start voice runtime".into()),
                VoiceStatus::Disconnected
            ]
        );
    }

    #[test]
    fn runtime_setup_panic_still_disconnects_once() {
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            run_worker(
                || panic!("setup failed"),
                DisconnectGuard(Arc::new(move |s| tx.send(s).unwrap())),
                async { Ok(()) },
            );
        });
        assert!(thread.join().is_err());
        assert!(matches!(
            rx.into_iter().collect::<Vec<_>>().as_slice(),
            [VoiceStatus::Error(_), VoiceStatus::Disconnected]
        ));
    }

    #[tokio::test]
    async fn queued_pcm_is_discarded_when_suspend_expires_lease() {
        let start = LeaseClock::now();
        let mut gate = AuthGate::new(start.deadline(5));
        let (tx, mut pcm) = watch::channel(None);
        let mut track = moq_net::Track::new(TRACK).produce();
        let mut receiver = track.consume();
        assert!(gate.valid());
        tx.send(Some(encode(&[123; FRAME_SAMPLES]))).unwrap();
        // Simulate suspend while the publisher's latest-frame slot is full.
        gate.clock = Some(LeaseClock {
            boot: start.boot.map(|v| v + Duration::from_secs(6)),
            ..start
        });
        let frame = pcm.borrow_and_update().clone().unwrap();
        assert!(crate::p2p::publish(Some(&gate), &mut track, frame).is_err());
        assert!(!gate.active.load(Ordering::Acquire));
        track.finish().unwrap();
        assert_eq!(receiver.read_frame().await.unwrap(), None);
    }

    #[test]
    fn suspend_expires_peer_then_room_without_monotonic_progress() {
        let start = LeaseClock::now();
        assert!(boottime_now() >= start.boot);
        let peer = start.deadline(5);
        let room = start.deadline(30);
        let failed = LeaseClock {
            boot: None,
            ..start
        };
        assert!(!peer.valid_at(failed));
        assert!(!failed.deadline(5).valid_at(start));
        let mut wake = start;
        *wake.boot.as_mut().unwrap() += Duration::from_secs(5);
        assert!(!peer.valid_at(wake));
        assert!(room.valid_at(wake));
        assert_eq!(room.wake_at(wake), start.instant + Duration::from_secs(25));
        *wake.boot.as_mut().unwrap() += Duration::from_secs(26);
        assert!(!room.valid_at(wake));
        assert!(!room.valid_at(LeaseClock {
            instant: room.until,
            ..start
        }));
    }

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
    async fn interrupted_body_is_transient_but_complete_invalid_bodies_are_terminal() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let client = reqwest::Client::new();
        for (length, body, retry) in [
            (50, "{".into(), true),
            (1, "{".into(), false),
            (2, "{}".into(), false),
            (16385, " ".repeat(16385), false),
        ] {
            let server = async {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n{}") {
                    request.push(stream.read_u8().await.unwrap());
                }
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            };
            let payload = serde_json::json!({});
            let (_, result) = tokio::join!(
                server,
                request::<Snapshot, _>(&client, &base, "token", "poll", &payload)
            );
            let Err(error) = result else {
                panic!("accepted invalid snapshot")
            };
            assert_eq!(transient(&error), retry, "{error:?}");
        }
    }

    #[tokio::test]
    async fn changed_offer_replaces_stalled_pair_and_preserves_live_call() {
        let a = Peer::bind_room_direct("127.0.0.1:0".parse().unwrap(), "voice")
            .await
            .unwrap();
        let b = Peer::bind_room_direct("127.0.0.1:0".parse().unwrap(), "voice")
            .await
            .unwrap();
        let (a, b) = if a.offer().id.as_bytes() < b.offer().id.as_bytes() {
            (Arc::new(a), b)
        } else {
            (Arc::new(b), a)
        };
        let roster = Roster::default();
        let mut slots = HashMap::new();
        let mut tasks = JoinSet::new();
        let callback: PcmCallback = Arc::new(|_, _| {});
        let status: StatusCallback = Arc::new(|_| {});
        let id = "b".repeat(32);
        let apply = |addresses, slots: &mut HashMap<String, Slot>| {
            let mut state = snapshot();
            state.peers[0].endpoint_id = b.offer().id.to_string();
            state.peers[0].addresses = addresses;
            let own = state.session_id.clone();
            apply_snapshot(
                &AllowedRelays::default(),
                state,
                &own,
                "voice",
                LeaseClock::now(),
                &roster,
                slots,
                &status,
            )
            .unwrap();
        };
        let stalled = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let obsolete = vec![stalled.local_addr().unwrap().to_string()];
        apply(obsolete.clone(), &mut slots);
        schedule(&a, &roster, &mut slots, &mut tasks, &callback, &status).unwrap();
        let old = slots[&id].generation;
        // An actual QUIC packet confirms the first attempt has registered.
        tokio::time::timeout(Duration::from_secs(3), stalled.recv(&mut [0; 1500]))
            .await
            .unwrap()
            .unwrap();
        apply(addresses(&b.offer()), &mut slots);
        assert_ne!(slots[&id].generation, old);
        let incoming = tokio::time::timeout(Duration::from_secs(6), async {
            let cancelled = tasks.join_next_with_id().await.unwrap();
            assert!(matches!(&cancelled, Err(e) if e.is_cancelled()));
            finish_pair(&mut slots, cancelled, false, &status);
            schedule(&a, &roster, &mut slots, &mut tasks, &callback, &status).unwrap();
            let (result, incoming) = tokio::join!(
                tasks.join_next_with_id(),
                b.pair(a.offer(), |_, _| {}, |_| {})
            );
            finish_pair(&mut slots, result.unwrap(), false, &status);
            incoming.unwrap()
        })
        .await
        .unwrap();
        let generation = slots[&id].generation;
        apply(obsolete, &mut slots);
        assert_eq!(slots[&id].generation, generation);
        assert_ne!(slots[&id].call.as_ref().unwrap().route(), Route::Closed);
        drop((slots, incoming));
        a.close().await;
        b.close().await;
    }

    #[tokio::test]
    async fn successful_reconnections_do_not_exhaust_retry_budget() {
        let a = Arc::new(
            Peer::bind_room_direct("127.0.0.1:0".parse().unwrap(), "voice")
                .await
                .unwrap(),
        );
        let b = Peer::bind_room_direct("127.0.0.1:0".parse().unwrap(), "voice")
            .await
            .unwrap();
        let roster = Roster::default();
        let mut slots = HashMap::new();
        let mut tasks = JoinSet::new();
        let callback: PcmCallback = Arc::new(|_, _| {});
        let status: StatusCallback = Arc::new(|_| {});
        let mut state = snapshot();
        state.peers[0].endpoint_id = b.offer().id.to_string();
        state.peers[0].addresses = addresses(&b.offer());
        let own = state.session_id.clone();
        apply_snapshot(
            &AllowedRelays::default(),
            state,
            &own,
            "voice",
            LeaseClock::now(),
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
            assert!(!*slot.call.as_ref().unwrap().handle.muted.borrow());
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
                relay_url: None,
                addresses: vec!["127.0.0.1:12345".into()],
                expires_at: 1030,
            }],
        }
    }

    #[test]
    fn peer_relays_must_be_configured_and_relative_paths_stay_on_origin() {
        let base = url::Url::parse("https://family.example/subpath/").unwrap();
        let config = |url: &str| RelayList {
            relays: vec![RelayEntry {
                url: url.to_owned(),
                quic_port: None,
                auth_token: Some("secret".into()),
            }],
        };
        for invalid in [
            "http://127.0.0.1/",
            "//evil.example/iroh/",
            "https://user@evil.example",
            "https://evil.example/?token=x",
            "/other/",
        ] {
            assert!(relay_mode(&base, config(invalid)).is_err());
        }
        let (_, allowed) = relay_mode(&base, config("/iroh/")).unwrap();
        let mut remote = snapshot().peers.remove(0);
        remote.relay_url = Some("https://evil.example/iroh/".into());
        assert!(offer(&remote, &allowed).is_err());
        remote.addresses.clear();
        assert!(offer(&remote, &allowed).is_err());
        remote.relay_url = Some("/iroh/".into());
        let candidate = offer(&remote, &allowed).unwrap();
        assert_eq!(
            candidate.relay_urls().next().unwrap().as_str(),
            "https://family.example/iroh/"
        );
        assert_eq!(candidate.ip_addrs().count(), 0);
        assert!(offer(&remote, &AllowedRelays::default()).is_err());
    }

    #[test]
    fn changed_offers_reset_retries_and_suspension_invalidates_generations() {
        let roster = Roster::default();
        let mut slots = HashMap::new();
        let status: StatusCallback = Arc::new(|_| {});
        let own = "a".repeat(32);
        let id = "b".repeat(32);
        let apply = |state, slots: &mut HashMap<String, Slot>| {
            apply_snapshot(
                &AllowedRelays::default(),
                state,
                &own,
                "voice",
                LeaseClock::now(),
                &roster,
                slots,
                &status,
            )
            .unwrap()
        };
        apply(snapshot(), &mut slots);
        let original = slots[&id].generation;
        slots.get_mut(&id).unwrap().attempts = 3;
        apply(snapshot(), &mut slots);
        assert_eq!(slots[&id].attempts, 3);
        let mut moved = snapshot();
        moved.peers[0].addresses = vec!["[::1]:5555".into()];
        apply(moved, &mut slots);
        assert_eq!(slots[&id].attempts, 0);
        let suspended_gate = roster.lock().unwrap()[&id].gate.clone();
        suspend(&roster, &mut slots, &status);
        assert!(!suspended_gate.valid());
        assert!(slots.is_empty() && roster.lock().unwrap().is_empty());
        apply(snapshot(), &mut slots);
        assert_ne!(slots[&id].generation, original);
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
        let started = LeaseClock::now();
        apply_snapshot(
            &AllowedRelays::default(),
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
        let original_gate = roster.lock().unwrap()[&remote].gate.clone();
        assert_eq!(slots[&remote].generation, first);
        apply_snapshot(
            &AllowedRelays::default(),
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
        assert!(original_gate.valid());
        let mut departed = snapshot();
        departed.peers.clear();
        apply_snapshot(
            &AllowedRelays::default(),
            departed,
            &own,
            "voice",
            started,
            &roster,
            &mut slots,
            &status,
        )
        .unwrap();
        assert!(!original_gate.valid());
        assert!(roster.lock().unwrap().is_empty());
        assert!(slots.is_empty());
        assert_eq!(
            *events.lock().unwrap(),
            vec![VoiceStatus::PeerLeft("member-456".into())]
        );
        apply_snapshot(
            &AllowedRelays::default(),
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
        let started = LeaseClock::now();
        let mut expired = snapshot();
        expired.peers[0].expires_at = 1000;
        apply_snapshot(
            &AllowedRelays::default(),
            expired,
            &own,
            "voice",
            started,
            &roster,
            &mut slots,
            &status,
        )
        .unwrap();
        assert!(roster.lock().unwrap().is_empty());
        let mut short = snapshot();
        short.peers[0].expires_at = 1005;
        apply_snapshot(
            &AllowedRelays::default(),
            short,
            &own,
            "voice",
            started,
            &roster,
            &mut slots,
            &status,
        )
        .unwrap();
        assert_eq!(
            roster.lock().unwrap()[&"b".repeat(32)]
                .gate
                .lease
                .lock()
                .unwrap()
                .until,
            started.instant + Duration::from_secs(5)
        );
        let mut excessive = snapshot();
        excessive.lease_seconds = 3600;
        assert!(
            apply_snapshot(
                &AllowedRelays::default(),
                excessive,
                &own,
                "voice",
                started,
                &roster,
                &mut slots,
                &status
            )
            .is_err()
        );
        let mut wrong_room = snapshot();
        wrong_room.room_id = "other".into();
        assert!(
            apply_snapshot(
                &AllowedRelays::default(),
                wrong_room,
                &own,
                "voice",
                started,
                &roster,
                &mut slots,
                &status
            )
            .is_err()
        );
        let mut duplicate = snapshot();
        duplicate.peers.push(duplicate.peers[0].clone());
        assert!(
            apply_snapshot(
                &AllowedRelays::default(),
                duplicate,
                &own,
                "voice",
                started,
                &roster,
                &mut slots,
                &status
            )
            .is_err()
        );
    }

    #[test]
    fn withdrawal_rearms_before_recovery_response_even_if_response_is_lost() {
        let mut state = WithdrawalState::default();
        assert_eq!(state.next_action(true), PollAction::Withdraw);
        state.finish_withdraw(false);
        assert_eq!(state.next_action(true), PollAction::Withdraw);
        state.finish_withdraw(true);
        assert_eq!(state.next_action(true), PollAction::Skip);
        // Recovery poll starts, then its response is lost before arrival.
        assert_eq!(state.next_action(false), PollAction::Advertise);
        // Losing routes again must still withdraw the server-accepted offer.
        assert_eq!(state.next_action(true), PollAction::Withdraw);
    }
}
