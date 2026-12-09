//! Three authenticated room clients, synthetic PCM only; no audio devices.
//! Usage: p2p_room_probe <private-config.json>
//! Config: {"server":"https://...","channel_id":"...","tokens":["...","...","..."]}
//! Never prints config, endpoint identities, tokens, or upstream error strings.
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use walkie_voice::{
    FRAME_SAMPLES, VoiceHandle, VoiceStatus,
    p2p_room::{self, RoomConfig},
};

#[derive(Deserialize)]
struct Config {
    server: String,
    channel_id: String,
    tokens: [String; 3],
}

#[derive(Default)]
struct Observed {
    joined: HashSet<String>,
    frames: HashMap<String, (i16, usize)>,
    invalid: usize,
    errors: usize,
}
impl Observed {
    fn total(&self) -> usize {
        self.frames.values().map(|(_, n)| n).sum()
    }
    fn validated_peers(&self) -> bool {
        self.joined.len() == 2
            && self.frames.len() == 2
            && self.frames.keys().all(|peer| self.joined.contains(peer))
            && self.frames.values().all(|(_, count)| *count >= 10)
            && self
                .frames
                .values()
                .map(|(sample, _)| sample)
                .collect::<HashSet<_>>()
                .len()
                == 2
    }
}

struct Clients(Vec<VoiceHandle>);
impl Drop for Clients {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.shutdown();
        }
    }
}

// Always drive capture, including while muted: this checks transport gating,
// not merely that the probe elected not to send anything.
fn tick(clients: &Clients, count: usize) -> Result<()> {
    for (index, handle) in clients.0.iter().take(count).enumerate() {
        handle
            .send_pcm(vec![((index + 1) * 1000) as i16; FRAME_SAMPLES])
            .map_err(|_| anyhow::anyhow!("client {} stopped sending", index + 1))?;
    }
    std::thread::sleep(Duration::from_millis(20));
    Ok(())
}

fn healthy(states: &[Arc<Mutex<Observed>>], count: usize) -> Result<()> {
    for (index, state) in states.iter().take(count).enumerate() {
        let state = state.lock().unwrap();
        ensure!(
            state.errors == 0,
            "client {} reported transport failure",
            index + 1
        );
        ensure!(
            state.invalid == 0,
            "client {} received invalid or echoed PCM",
            index + 1
        );
    }
    Ok(())
}

fn run() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    ensure!(
        args.len() == 2,
        "usage: p2p_room_probe <private-config.json>"
    );
    let contents =
        std::fs::read(&args[1]).map_err(|_| anyhow::anyhow!("cannot read private config"))?;
    let config: Config =
        serde_json::from_slice(&contents).map_err(|_| anyhow::anyhow!("invalid private config"))?;
    let server = url::Url::parse(&config.server)?;
    let local = server.host_str().is_some_and(|host| {
        host.trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    });
    ensure!(
        server.scheme() == "https" || (server.scheme() == "http" && local),
        "HTTPS signaling required outside numeric loopback"
    );
    ensure!(
        config.tokens.iter().all(|token| !token.is_empty()),
        "three nonempty tokens required"
    );
    let states: Vec<_> = (0..3)
        .map(|_| Arc::new(Mutex::new(Observed::default())))
        .collect();
    let mut clients = Clients(Vec::new());
    let ready_deadline = Instant::now() + Duration::from_secs(30);
    for (index, state) in states.iter().enumerate() {
        let pcm_state = state.clone();
        let status_state = state.clone();
        let own_sample = ((index + 1) * 1000) as i16;
        let handle = p2p_room::spawn(
            RoomConfig {
                lifecycle: Default::default(),
                server: config.server.clone(),
                token: config.tokens[index].clone(),
                channel_id: config.channel_id.clone(),
            },
            move |peer, pcm| {
                let mut state = pcm_state.lock().unwrap();
                let sample = pcm.first().copied().unwrap_or(0);
                if pcm.len() != FRAME_SAMPLES
                    || ![1000, 2000, 3000].contains(&sample)
                    || sample == own_sample
                    || pcm.iter().any(|value| *value != sample)
                {
                    state.invalid += 1;
                    return;
                }
                let entry = state.frames.entry(peer).or_insert((sample, 0));
                if entry.0 != sample {
                    state.invalid += 1;
                } else {
                    entry.1 += 1;
                }
            },
            move |status| {
                let mut state = status_state.lock().unwrap();
                match status {
                    VoiceStatus::PeerJoined(peer) => {
                        state.joined.insert(peer);
                    }
                    VoiceStatus::PeerLeft(peer) => {
                        state.joined.remove(&peer);
                    }
                    VoiceStatus::Error(_) => {
                        state.errors += 1;
                    }
                    _ => {}
                }
            },
        )
        .map_err(|_| anyhow::anyhow!("client {} failed to start", index + 1))?;
        clients.0.push(handle);
    }
    while !states
        .iter()
        .all(|state| state.lock().unwrap().joined.len() == 2)
    {
        ensure!(
            Instant::now() < ready_deadline,
            "three-client mesh join timed out"
        );
        healthy(&states, 3)?;
        tick(&clients, 3)?;
    }
    println!("All three clients joined two remote peers.");
    let muted_until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < muted_until {
        tick(&clients, 3)?;
        healthy(&states, 3)?;
        ensure!(
            states
                .iter()
                .all(|state| state.lock().unwrap().total() == 0),
            "PCM leaked while initially muted"
        );
    }
    println!("Initial mute verified for two seconds with capture active.");
    for handle in &clients.0 {
        handle.set_muted(false);
    }
    while !states
        .iter()
        .all(|state| state.lock().unwrap().validated_peers())
    {
        ensure!(
            Instant::now() < ready_deadline,
            "mesh media readiness timed out"
        );
        healthy(&states, 3)?;
        tick(&clients, 3)?;
    }
    let baseline: Vec<_> = states
        .iter()
        .map(|state| state.lock().unwrap().total())
        .collect();
    let sustain: u64 = std::env::var("WALKIE_PROBE_SECONDS")
        .unwrap_or_else(|_| "15".into())
        .parse()?;
    ensure!(
        (15..=600).contains(&sustain),
        "sustain must be 15..600 seconds"
    );
    let sustain_until = Instant::now() + Duration::from_secs(sustain);
    let mut checkpoint = Instant::now();
    let mut previous = baseline.clone();
    while Instant::now() < sustain_until {
        tick(&clients, 3)?;
        healthy(&states, 3)?;
        if checkpoint.elapsed() >= Duration::from_secs(5) {
            for (index, state) in states.iter().enumerate() {
                let total = state.lock().unwrap().total();
                ensure!(
                    total >= previous[index] + 100,
                    "client {} stalled or remuted",
                    index + 1
                );
                previous[index] = total;
            }
            checkpoint = Instant::now();
        }
    }
    for (index, state) in states.iter().enumerate() {
        let state = state.lock().unwrap();
        let received = state.total() - baseline[index];
        ensure!(
            state.validated_peers() && received >= 500,
            "client {} failed sustained mesh media",
            index + 1
        );
        println!(
            "Client {}: {} matching frames in {} seconds from two distinct peers.",
            index + 1,
            received,
            sustain
        );
    }
    clients.0[2].shutdown();
    // Allow already-in-flight frames to drain before measuring the surviving link.
    let drain_until = Instant::now() + Duration::from_millis(200);
    while Instant::now() < drain_until {
        tick(&clients, 2)?;
    }
    let surviving_baseline: Vec<_> = states
        .iter()
        .take(2)
        .enumerate()
        .map(|(index, state)| {
            let other_sample = if index == 0 { 2000 } else { 1000 };
            state
                .lock()
                .unwrap()
                .frames
                .values()
                .filter(|(sample, _)| *sample == other_sample)
                .map(|(_, n)| n)
                .sum::<usize>()
        })
        .collect();
    let leave_until = Instant::now() + Duration::from_secs(4);
    while Instant::now() < leave_until {
        tick(&clients, 2)?;
        healthy(&states, 2)?;
    }
    for (index, state) in states.iter().take(2).enumerate() {
        let state = state.lock().unwrap();
        let other_sample = if index == 0 { 2000 } else { 1000 };
        let received = state
            .frames
            .values()
            .filter(|(sample, _)| *sample == other_sample)
            .map(|(_, n)| n)
            .sum::<usize>()
            - surviving_baseline[index];
        ensure!(
            state.joined.len() == 1 && received >= 100,
            "client {} failed independent-leave continuity",
            index + 1
        );
        println!(
            "Client {}: {} surviving-peer frames in four seconds after client 3 left.",
            index + 1,
            received
        );
    }
    println!(
        "PASS: authenticated signaling, three-peer PCM mesh, mute, sustain, and independent leave."
    );
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        // Every error above is locally constructed; callback/provider details
        // and credential-bearing URLs are deliberately discarded.
        eprintln!("FAIL: {error}");
        std::process::exit(1);
    }
}
