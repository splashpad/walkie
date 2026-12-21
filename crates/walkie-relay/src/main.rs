use anyhow::{Context, Result, bail, ensure};
use iroh_base::RelayUrl;
use iroh_relay::server::RelayUrls;
use std::{env, process::Stdio, time::Duration};
use tokio::{
    io::AsyncReadExt,
    net::TcpListener,
    process::Command,
    signal::unix::{SignalKind, signal},
    time::timeout,
};
use walkie_relay::EdgeServer;

fn setting(key: &str) -> Option<String> {
    env::var(key).ok().filter(|s| !s.is_empty())
}
fn relay_url(value: &str) -> Result<RelayUrl> {
    Ok(format!("{}/", value.trim().trim_end_matches('/')).parse()?)
}

fn public_urls(
    origin: Option<&str>,
    aliases: Option<&str>,
    discovery: Option<&str>,
) -> Result<Option<RelayUrls>> {
    let own = origin
        .map(|s| relay_url(&format!("{}/iroh/", s.trim_end_matches('/'))))
        .transpose()?;
    let urls = match aliases.filter(|s| !s.trim().is_empty()) {
        Some(list) => list.split(',').map(relay_url).collect::<Result<Vec<_>>>()?,
        None => own.iter().cloned().collect(),
    };
    // Also check separately supervised deployments where Python may be absent.
    if let Some(raw) = discovery.map(str::trim).filter(|s| !s.is_empty()) {
        #[derive(serde::Deserialize)]
        struct Entry {
            url: String,
            use_auth: Option<bool>,
        }
        let entries: Vec<Entry> = if raw.starts_with('[') {
            serde_json::from_str(raw).context("invalid WALKIE_RELAY_URLS")?
        } else {
            raw.split(',')
                .map(|url| Entry {
                    url: url.into(),
                    use_auth: None,
                })
                .collect()
        };
        for entry in entries {
            let url = relay_url(&entry.url)?;
            if entry
                .use_auth
                .unwrap_or(urls.contains(&url) || own.as_ref() == Some(&url))
            {
                ensure!(
                    urls.contains(&url),
                    "authenticated relay URL must be in WALKIE_RELAY_PUBLIC_URLS or its default V3 allowlist"
                );
            } else {
                ensure!(
                    !urls.contains(&url),
                    "embedded relay URL requires use_auth=true"
                );
            }
        }
    }
    if urls.is_empty() {
        Ok(None)
    } else {
        Ok(Some(RelayUrls::new(urls)?))
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let shutdown = async {
        tokio::select! {_=term.recv()=>(),_ = interrupt.recv()=>()}
    };
    let host = setting("WALKIE_HOST").unwrap_or_else(|| "0.0.0.0".into());
    let port = setting("WALKIE_PORT")
        .unwrap_or_else(|| "8787".into())
        .parse::<u16>()?;
    let upstream_host = setting("WALKIE_UPSTREAM_HOST").unwrap_or_else(|| "127.0.0.1".into());
    let upstream_port = setting("WALKIE_UPSTREAM_PORT")
        .unwrap_or_else(|| "8788".into())
        .parse::<u16>()?;
    ensure!(upstream_port != 0, "WALKIE_UPSTREAM_PORT must be nonzero");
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
    let urls = public_urls(
        setting("WALKIE_PUBLIC_ORIGIN").as_deref(),
        setting("WALKIE_RELAY_PUBLIC_URLS").as_deref(),
        setting("WALKIE_RELAY_URLS").as_deref(),
    )?;
    let bind = async {
        let listener = TcpListener::bind((host.as_str(), port)).await?;
        EdgeServer::new(listener, upstream, &secret, urls)
    };
    if !spawn {
        return bind.await?.serve_until(shutdown).await;
    }
    ensure!(
        upstream_host == "127.0.0.1",
        "spawned Python must bind to 127.0.0.1"
    );
    let mut child = Command::new("python3")
        .arg(setting("WALKIE_PYTHON_SCRIPT").unwrap_or_else(|| "/app/walkie_server.py".into()))
        .env("WALKIE_INTERNAL_SECRET", &secret)
        .env("WALKIE_READY_PIPE", "1")
        .stdout(Stdio::piped())
        .env("WALKIE_HOST", upstream_host)
        .env("WALKIE_PORT", upstream_port.to_string())
        .env("WALKIE_EMBEDDED_RELAY", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        // Keep terminal SIGINT in the supervisor until the edge has drained.
        .process_group(0)
        .kill_on_drop(true)
        .spawn()?;
    // Only this child's stdout can signal that make_server successfully bound.
    let mut pipe = child.stdout.take().context("missing readiness pipe")?;
    let mut ready = [0; 6];
    tokio::pin!(shutdown);
    let result = tokio::select! {
        _ = &mut shutdown => Ok(()),
        read = timeout(Duration::from_secs(10), pipe.read_exact(&mut ready)) => {
            read.context("Python readiness timeout")?.context("Python exited before binding")?;
            ensure!(&ready == b"READY\n", "invalid Python readiness signal");
            let edge = bind.await?;
            tokio::select! {
                status = child.wait() => bail!("Python exited unexpectedly: {}", status?),
                result = edge.serve_until(shutdown) => result,
            }
        }
    };
    if let Some(pid) = child.id() {
        // SAFETY: this is our unreaped child and a valid Unix signal.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    if timeout(Duration::from_secs(5), child.wait()).await.is_err() {
        child.kill().await?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_replaces_default_and_requires_matching_discovery() {
        let origin = Some("https://family.example");
        let aliases = Some("https://z.example/iroh, https://a.example/");
        let urls = public_urls(origin, aliases, None).unwrap().unwrap();
        let first = relay_url("https://z.example/iroh/").unwrap();
        assert_eq!(urls.iter().next(), first.signature_canonical().as_deref());
        let explicit = r#"[{"url":"https://z.example/iroh/","use_auth":true}]"#;
        assert!(public_urls(origin, aliases, Some(explicit)).is_ok());
        assert!(public_urls(origin, None, Some(explicit)).is_err());
        assert!(public_urls(origin, aliases, Some("https://family.example/iroh/")).is_err());
        let unauth_embedded = r#"[{"url":"https://family.example/iroh/","use_auth":false}]"#;
        assert!(public_urls(origin, None, Some(unauth_embedded)).is_err());
        let unauth_alias = r#"[{"url":"https://z.example/iroh/","use_auth":false}]"#;
        assert!(public_urls(origin, aliases, Some(unauth_alias)).is_err());
        let unauth_external = r#"[{"url":"https://other.example/","use_auth":false}]"#;
        assert!(public_urls(origin, aliases, Some(unauth_external)).is_ok());
    }
}
