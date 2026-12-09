//! Walkie's native MoQ voice transport. Audio devices belong to the application.
//! Each PCM frame is an independently decodable MoQ group, avoiding head-of-line
//! blocking between frames. No audio is captured by this crate.
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

/// Experimental direct peer transport, enabled only in the separate P2P build.
#[cfg(feature = "p2p-poc")]
pub mod p2p;
#[cfg(feature = "p2p-poc")]
pub mod p2p_room;

pub const SAMPLE_RATE: u32 = 16_000;
pub const FRAME_SAMPLES: usize = 320;
const TRACK: &str = "walkie.pcm-s16le.16000.mono.v1";
const PRESENCE_TRACK: &str = "walkie.presence.v1";
const MAX_PEERS: usize = 32;

#[derive(Clone)]
pub struct VoiceConfig {
    /// HTTPS WebTransport URL scoped to one room, supplied by the family server.
    pub relay_url: String,
    /// Short-lived relay JWT. Never log this or the authenticated URL.
    pub token: String,
    /// Unique broadcast identity authorized by the JWT's publish scope.
    pub identity: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoiceStatus {
    Connecting,
    Connected,
    PeerJoined(String),
    PeerLeft(String),
    PeerMuted(String, bool),
    Disconnected,
    Error(String),
}

type PcmCallback = Arc<dyn Fn(String, Vec<i16>) + Send + Sync>;
type StatusCallback = Arc<dyn Fn(VoiceStatus) + Send + Sync>;

/// A latest-frame slot, not an unbounded audio backlog. Clone for a capture thread.
#[derive(Clone)]
pub struct VoiceHandle {
    pcm: watch::Sender<Option<bytes::Bytes>>,
    stop: watch::Sender<bool>,
    muted: watch::Sender<bool>,
    activity: Arc<Mutex<Option<std::time::Instant>>>,
}
impl VoiceHandle {
    /// Exactly 20 ms mono signed PCM. Capture should call this only while PTT is held.
    /// A newer frame replaces an unsent older frame under congestion.
    pub fn send_pcm(&self, pcm: Vec<i16>) -> Result<()> {
        ensure!(pcm.len() == FRAME_SAMPLES, "expected 320 PCM samples");
        ensure!(!*self.stop.borrow(), "voice stopped");
        if is_speech(&pcm) {
            *self.activity.lock().unwrap() = Some(std::time::Instant::now());
        }
        self.pcm
            .send(Some(encode(&pcm)))
            .context("voice connection closed")
    }
    pub fn set_muted(&self, muted: bool) {
        self.muted.send_if_modified(|value| {
            if *value == muted {
                false
            } else {
                *value = muted;
                true
            }
        });
    }
    pub fn is_speaking(&self) -> bool {
        !*self.stop.borrow()
            && !*self.muted.borrow()
            && self
                .activity
                .lock()
                .unwrap()
                .is_some_and(|t| t.elapsed() < Duration::from_millis(400))
    }
    pub fn shutdown(&self) {
        self.stop.send_replace(true);
    }
}

/// Starts a dedicated bounded-memory transport runtime. Callbacks run off the UI
/// thread and must return quickly; playback should enqueue into a bounded mixer.
/// Dropping all handles also stops the runtime. Explicit shutdown stops all clones.
pub fn spawn(
    config: VoiceConfig,
    on_pcm: impl Fn(String, Vec<i16>) + Send + Sync + 'static,
    on_status: impl Fn(VoiceStatus) + Send + Sync + 'static,
) -> Result<VoiceHandle> {
    let url = authenticated_url(&config)?;
    let (muted_tx, muted_rx) = watch::channel(true);
    let (pcm_tx, pcm_rx) = watch::channel(None);
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let on_pcm: PcmCallback = Arc::new(on_pcm);
    let on_status: StatusCallback = Arc::new(on_status);
    std::thread::Builder::new().name("walkie-moq".into()).spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
            Ok(r) => r,
            Err(_) => { on_status(VoiceStatus::Error("Cannot start voice runtime".into())); return; }
        };
        runtime.block_on(async {
            on_status(VoiceStatus::Connecting);
            tokio::select! {
                result = run(config.identity, url, pcm_rx, muted_rx, on_pcm, on_status.clone()) => {
                    // Do not surface upstream errors, which can contain URLs/tokens.
                    if result.is_err() { on_status(VoiceStatus::Error("Voice connection failed; check relay, access and network".into())); }
                }
                _ = stop_rx.changed() => {}
            }
            on_status(VoiceStatus::Disconnected);
        });
    })?;
    Ok(VoiceHandle {
        pcm: pcm_tx,
        stop: stop_tx,
        muted: muted_tx,
        activity: Arc::new(Mutex::new(None)),
    })
}

fn authenticated_url(config: &VoiceConfig) -> Result<url::Url> {
    let mut url = url::Url::parse(&config.relay_url).context("invalid relay URL")?;
    ensure!(
        url.scheme() == "https" && url.host_str().is_some(),
        "relay requires HTTPS with verified TLS"
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "relay URL must not contain credentials, query or fragment"
    );
    ensure!(!config.token.is_empty(), "private relay token required");
    ensure!(
        !config.identity.is_empty()
            && config.identity.len() <= 128
            && config
                .identity
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid voice identity"
    );
    url.query_pairs_mut().append_pair("jwt", &config.token);
    Ok(url)
}

async fn run(
    identity: String,
    url: url::Url,
    mut pcm: watch::Receiver<Option<bytes::Bytes>>,
    mut muted: watch::Receiver<bool>,
    on_pcm: PcmCallback,
    status: StatusCallback,
) -> Result<()> {
    let outgoing = moq_net::Origin::random().produce();
    let incoming = moq_net::Origin::random().produce();
    let mut announced = incoming.consume();
    let mut broadcast = outgoing
        .create_broadcast(identity.as_str())
        .context("duplicate identity")?;
    let mut track = broadcast.create_track(moq_net::Track::new(TRACK))?;
    let mut presence = broadcast.create_track(moq_net::Track::new(PRESENCE_TRACK))?;
    presence.write_frame(bytes::Bytes::from(vec![1, u8::from(*muted.borrow())]))?;
    // Defaults verify system roots (bundled Mozilla roots on Android without JNI).
    // Never enable http:// fingerprint-fetch or disable_verify.
    let client = moq_native::ClientConfig::default()
        .init()?
        .with_publish(outgoing.consume())
        .with_consume(incoming);
    let session = tokio::time::timeout(Duration::from_secs(15), client.connect(url)).await??;
    status(VoiceStatus::Connected);
    let mut peers = HashMap::<String, tokio::task::AbortHandle>::new();
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            result = session.closed() => { result?; break; }
            result = muted.changed() => {
                if result.is_err() { break; }
                let value = *muted.borrow_and_update();
                presence.write_frame(bytes::Bytes::from(vec![1, u8::from(value)]))?;
            }
            result = pcm.changed() => {
                if result.is_err() { break; }
                let samples = pcm.borrow_and_update().clone();
                if let Some(samples) = samples { track.write_frame(samples)?; }
            }
            item = announced.announced() => {
                let Some((path, remote)) = item else { break; };
                let name = path.to_string();
                if name == identity { continue; }
                if let Some(previous) = peers.remove(&name) { previous.abort(); status(VoiceStatus::PeerLeft(name.clone())); }
                if let Some(remote) = remote {
                    if peers.len() >= MAX_PEERS { continue; }
                    status(VoiceStatus::PeerJoined(name.clone()));
                    let receiver = remote.subscribe_track(&moq_net::Track::new(TRACK))?;
                    let callback = on_pcm.clone();
                    let peer = name.clone();
                    let metadata = remote.subscribe_track(&moq_net::Track::new(PRESENCE_TRACK))?;
                    let peer_status = status.clone();
                    let task = tasks.spawn(async move {
                        tokio::join!(receive(peer.clone(), receiver, callback), receive_presence(peer, metadata, peer_status))
                    });
                    peers.insert(name.clone(), task);

                }
            }
            _ = tasks.join_next(), if !tasks.is_empty() => {}
        }
    }
    Ok(())
}

/// Simple RMS activity gate (~-40 dBFS), not speech recognition. No audio is stored.
pub fn is_speech(samples: &[i16]) -> bool {
    !samples.is_empty()
        && samples
            .iter()
            .map(|&v| i64::from(v) * i64::from(v))
            .sum::<i64>()
            / samples.len() as i64
            > 350 * 350
}
async fn receive_presence(
    peer: String,
    mut track: moq_net::TrackConsumer,
    callback: StatusCallback,
) -> Result<()> {
    while let Some(frame) = track.read_frame().await? {
        if frame.len() == 2 && frame[0] == 1 && frame[1] <= 1 {
            callback(VoiceStatus::PeerMuted(peer.clone(), frame[1] == 1));
        }
    }
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn encode(samples: &[i16]) -> bytes::Bytes {
    let mut wire = Vec::with_capacity(8 + FRAME_SAMPLES * 2);
    wire.extend_from_slice(&now_ms().to_le_bytes());
    for sample in samples {
        wire.extend_from_slice(&sample.to_le_bytes());
    }
    wire.into()
}
fn decode(wire: &[u8]) -> Option<Vec<i16>> {
    if wire.len() != 8 + FRAME_SAMPLES * 2 {
        return None;
    }
    Some(
        wire[8..]
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect(),
    )
}

/// Compare transit delay within one peer's clock domain, not two devices' wall
/// clocks. Android/emulator clocks can legitimately differ by a second or more.
/// A short initial drain excludes the relay's burst of cached groups on join.
#[derive(Default)]
struct PeerClock {
    minimum_age: Option<i128>,
    last_timestamp: Option<u64>,
}
impl PeerClock {
    fn accept(&mut self, wire: &[u8], local_ms: u64, elapsed_ms: u128) -> bool {
        if wire.len() != 8 + FRAME_SAMPLES * 2 {
            return false;
        }
        let timestamp = u64::from_le_bytes(wire[..8].try_into().unwrap());
        if self.last_timestamp.is_some_and(|last| timestamp <= last) {
            return false;
        }
        self.last_timestamp = Some(timestamp);
        let age = i128::from(local_ms) - i128::from(timestamp);
        let minimum = self.minimum_age.get_or_insert(age);
        *minimum = (*minimum).min(age);
        elapsed_ms >= 150 && age - *minimum <= 500
    }
}
async fn receive(
    peer: String,
    mut track: moq_net::TrackConsumer,
    callback: PcmCallback,
) -> Result<()> {
    let mut started = None;
    let mut clock = PeerClock::default();
    loop {
        let Some(wire) = track.read_frame().await? else {
            bail!("peer ended");
        };
        let started = started.get_or_insert_with(std::time::Instant::now);
        if clock.accept(&wire, now_ms(), started.elapsed().as_millis())
            && let Some(samples) = decode(&wire)
        {
            callback(peer.clone(), samples);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn activity_gate_excludes_silence_and_low_noise() {
        assert!(!is_speech(&[]));
        assert!(!is_speech(&[0; 320]));
        assert!(!is_speech(&[50; 320]));
        assert!(is_speech(&[1000; 320]));
        assert!(is_speech(&[i16::MIN; 320]));
    }
    #[test]
    fn rejects_insecure_or_ambiguous_urls() {
        for url in [
            "http://localhost:4443/room",
            "https://x/room?jwt=oops",
            "https://user:pass@x/room",
        ] {
            assert!(
                authenticated_url(&VoiceConfig {
                    relay_url: url.into(),
                    token: "secret".into(),
                    identity: "alice".into()
                })
                .is_err()
            );
        }
    }
    #[test]
    fn pcm_roundtrip_and_malformed_drop() {
        let samples: Vec<i16> = (0..FRAME_SAMPLES).map(|n| n as i16 - 160).collect();
        let frame = encode(&samples);
        assert_eq!(decode(&frame), Some(samples));
        assert!(decode(&frame[..30]).is_none());
    }
    #[test]
    fn peer_clock_accepts_skew_but_rejects_backlog_and_replay() {
        fn frame(timestamp: u64) -> Vec<u8> {
            let mut frame = vec![0; 648];
            frame[..8].copy_from_slice(&timestamp.to_le_bytes());
            frame
        }
        for skew in [-10_000i64, 950, 10_000] {
            let mut clock = PeerClock::default();
            let local = |sender: u64| (sender as i64 + skew) as u64;
            assert!(!clock.accept(&frame(20_000), local(20_000), 0));
            assert!(!clock.accept(&frame(20_020), local(20_020), 20));
            assert!(clock.accept(&frame(20_200), local(20_200), 200));
            assert!(!clock.accept(&frame(20_220), local(20_220) + 501, 721));
            assert!(clock.accept(&frame(20_740), local(20_740), 740));
            assert!(!clock.accept(&frame(20_740), local(20_740), 741));
        }
    }
    #[tokio::test]
    async fn moq_group_roundtrip() {
        let mut broadcast = moq_net::Broadcast::new().produce();
        let mut producer = broadcast.create_track(moq_net::Track::new(TRACK)).unwrap();
        let mut consumer = broadcast
            .consume()
            .subscribe_track(&moq_net::Track::new(TRACK))
            .unwrap();
        producer
            .write_frame(encode(&vec![123; FRAME_SAMPLES]))
            .unwrap();
        let frame = consumer.read_frame().await.unwrap().unwrap();
        assert_eq!(decode(&frame), Some(vec![123; FRAME_SAMPLES]));
    }
}
