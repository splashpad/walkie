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

/// Direct peer transport: the only voice transport.
pub mod p2p;
pub mod p2p_room;

pub const SAMPLE_RATE: u32 = 16_000;
pub const FRAME_SAMPLES: usize = 320;
const TRACK: &str = "walkie.pcm-s16le.16000.mono.v1";
const PRESENCE_TRACK: &str = "walkie.presence.v1";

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
/// A short initial drain excludes buffered groups on join.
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
