//! Synthetic PCM probe; no microphone or speaker access, no production login.
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::Write,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use walkie_voice::{
    FRAME_SAMPLES,
    p2p::{NetworkMode, Offer, Peer, Route},
};

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    ensure!(
        args.len() == 6,
        "usage: p2p_probe <direct|internet> <bind-ip:port> <my-new-offer.json> <trusted-peer-offer.json> <room>"
    );
    let mode = match args[1].as_str() {
        "direct" => NetworkMode::DirectOnly,
        "internet" => NetworkMode::Internet,
        _ => anyhow::bail!("expected direct or internet"),
    };
    let bind: SocketAddr = args[2].parse()?;
    let peer = Peer::bind(bind, &args[5], mode, Duration::from_secs(300)).await?;
    if matches!(mode, NetworkMode::Internet) {
        peer.online().await?;
    }
    // Never overwrite an old offer: explicitly remove stale public offers first.
    let temporary = format!("{}.{}.tmp", args[3], std::process::id());
    let mut offer_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    offer_file.write_all(&serde_json::to_vec_pretty(&peer.offer())?)?;
    drop(offer_file);
    fs::hard_link(&temporary, &args[3])?;
    fs::remove_file(temporary)?;
    println!(
        "Public offer written. Exchange it with your intended peer through a trusted channel."
    );
    println!(
        "This probe authorizes the key in the supplied peer file; do not use an untrusted offer."
    );
    let remote: Offer = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            match fs::read(&args[4]) {
                Ok(data) => return serde_json::from_slice(&data).context("invalid peer offer"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    tokio::time::sleep(Duration::from_millis(200)).await
                }
                Err(e) => return Err(e.into()),
            }
        }
    })
    .await??;
    let count = Arc::new(AtomicUsize::new(0));
    let received = count.clone();
    let call = peer
        .pair(
            remote,
            move |_, pcm| {
                if pcm == vec![1000; FRAME_SAMPLES] {
                    received.fetch_add(1, Ordering::Relaxed);
                }
            },
            |event| println!("{event:?}"),
        )
        .await?;
    call.handle.set_muted(false);
    let mut ticks = tokio::time::interval(Duration::from_millis(20));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut route = Route::Unknown;
    let started = std::time::Instant::now();
    for _ in 0..500 {
        ticks.tick().await;
        let current = call.route();
        if current == Route::Closed {
            // The other process may finish its window a few ticks before us.
            // Only accept departure after a sustained, near-complete exchange.
            ensure!(
                started.elapsed() >= Duration::from_secs(9) && count.load(Ordering::Relaxed) >= 450,
                "peer departed too early"
            );
            break;
        }
        if current != route {
            println!("Selected transport path: {current:?}");
            route = current;
        }
        if let Err(error) = call.handle.send_pcm(vec![1000; FRAME_SAMPLES]) {
            if started.elapsed() >= Duration::from_secs(9) && count.load(Ordering::Relaxed) >= 450 {
                break;
            }
            return Err(error);
        }
    }
    let total = count.load(Ordering::Relaxed);
    println!("Received {total} matching synthetic PCM frames; last path: {route:?}");
    drop(call);
    peer.close().await;
    ensure!(total >= 450, "insufficient bidirectional media received");
    // A relayed result is valid connectivity evidence, never direct-path proof.
    Ok(())
}
