// Developer-only, finite synthetic voice peer. Load credentials from a protected env file.
use std::time::Duration;
use walkie_voice::{spawn, VoiceConfig, FRAME_SAMPLES};
fn main() {
    let handle = spawn(VoiceConfig {
        relay_url: std::env::var("WALKIE_FIXTURE_RELAY").unwrap(),
        token: std::env::var("WALKIE_FIXTURE_TOKEN").unwrap(),
        identity: std::env::var("WALKIE_FIXTURE_IDENTITY").unwrap(),
    }, |_,_| {}, |_| {}).unwrap();
    // 5s muted, then alternating speech/silence. Re-mute and leave at the end.
    std::thread::sleep(Duration::from_secs(5));
    handle.set_muted(false);
    for frame in 0..2000 {
        let samples = (0..FRAME_SAMPLES).map(|i| {
            if (frame / 250) % 2 == 0 { ((i as f32 * 0.17).sin() * 1800.0) as i16 } else { 0 }
        }).collect();
        let _ = handle.send_pcm(samples);
        std::thread::sleep(Duration::from_millis(20));
    }
    handle.set_muted(true);
    std::thread::sleep(Duration::from_secs(5));
    handle.shutdown();
    std::thread::sleep(Duration::from_secs(1));
}
