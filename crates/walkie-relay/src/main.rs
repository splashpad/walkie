use anyhow::{Context, Result, bail, ensure};
use iroh_base::RelayUrl;
use iroh_relay::server::RelayUrls;
use std::{env, time::Duration};
use tokio::{
    net::TcpListener,
    process::Command,
    signal::unix::{SignalKind, signal},
    time::{sleep, timeout},
};
use walkie_relay::EdgeServer;

fn setting(key: &str) -> Option<String> {
    env::var(key).ok().filter(|s| !s.is_empty())
}
fn public_urls() -> Result<Option<RelayUrls>> {
    let Some(list) = setting("WALKIE_RELAY_PUBLIC_URLS").or_else(|| {
        setting("WALKIE_PUBLIC_ORIGIN").map(|s| format!("{}/iroh/", s.trim_end_matches('/')))
    }) else {
        return Ok(None);
    };
    let urls = list
        .split(',')
        .map(|s| s.trim().parse::<RelayUrl>())
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(RelayUrls::new(urls)?))
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let shutdown = async {
        tokio::select! {_=term.recv()=>libc::SIGTERM,_=interrupt.recv()=>libc::SIGINT}
    };
    let host = setting("WALKIE_HOST").unwrap_or_else(|| "0.0.0.0".into());
    let port = setting("WALKIE_PORT")
        .unwrap_or_else(|| "8787".into())
        .parse::<u16>()?;
    let upstream_host = setting("WALKIE_UPSTREAM_HOST").unwrap_or_else(|| "127.0.0.1".into());
    let upstream_port = setting("WALKIE_UPSTREAM_PORT")
        .unwrap_or_else(|| "8788".into())
        .parse::<u16>()?;
    let upstream = format!("http://{upstream_host}:{upstream_port}").parse()?;
    let spawn = setting("WALKIE_SPAWN_PYTHON").as_deref() == Some("1");
    let secret = match setting("WALKIE_INTERNAL_SECRET") {
        Some(s) => s,
        None if spawn => {
            let mut bytes = [0u8; 32];
            getrandom::fill(&mut bytes)
                .map_err(|_| anyhow::anyhow!("random source unavailable"))?;
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        }
        None => bail!("set WALKIE_INTERNAL_SECRET on both processes"),
    };
    let listener = TcpListener::bind((host.as_str(), port)).await?;
    let edge = EdgeServer::new(listener, upstream, &secret, public_urls()?)?;
    if !spawn {
        return tokio::select! {result=edge.serve()=>result,_=shutdown=>Ok(())};
    }
    ensure!(
        upstream_host == "127.0.0.1",
        "spawned Python must bind to 127.0.0.1"
    );
    let mut child = Command::new("python")
        .arg(setting("WALKIE_PYTHON_SCRIPT").unwrap_or_else(|| "/app/walkie_server.py".into()))
        .env("WALKIE_INTERNAL_SECRET", secret)
        .env("WALKIE_HOST", upstream_host)
        .env("WALKIE_PORT", upstream_port.to_string())
        .env("WALKIE_EMBEDDED_RELAY", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .kill_on_drop(true)
        .spawn()?;
    let serve = async move {
        timeout(Duration::from_secs(10), async {
            while !edge.healthy().await {
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("Python readiness timeout")?;
        edge.serve().await
    };
    let (sig, result) = tokio::select! {
        status=child.wait()=>bail!("Python exited unexpectedly: {}",status?),
        result=serve=>(libc::SIGTERM,result),
        sig=shutdown=>(sig,Ok(())),
    };
    if let Some(pid) = child.id() {
        // SAFETY: this is our unreaped child and a valid Unix signal.
        unsafe {
            libc::kill(pid as libc::pid_t, sig);
        }
    }
    if timeout(Duration::from_secs(5), child.wait()).await.is_err() {
        child.kill().await?;
    }
    result
}
