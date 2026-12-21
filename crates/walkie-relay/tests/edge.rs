mod common;
use common::{ADMIN, Family};
use futures_util::{SinkExt, StreamExt};
use iroh_base::{RelayUrl, SecretKey};
use iroh_dns::dns::DnsResolver;
use iroh_relay::{
    client::{Client as RelayClient, ClientBuilder, ConnectError},
    http::ProtocolVersion,
    protos::{
        handshake,
        relay::{ClientToRelayMsg, RelayToClientMsg},
    },
    tls::{CaTlsConfig, default_provider},
};
use reqwest::Client;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use walkie_relay::EdgeServer;

#[tokio::test]
async fn probes_and_boundary() {
    let family = Family::start().await;
    let client = Client::new();
    for (path, expected) in [
        ("/health", 200),
        ("/api/state", 200),
        ("/admin/", 200),
        ("/iroh/ping", 200),
        ("/iroh/generate_204", 204),
        ("/generate_204", 204),
        ("/iroh/other", 404),
        ("/internal/relay-active", 404),
        ("//internal/relay-active", 404),
        ("/iroh/relay?token=x", 401),
        ("/iroh/relay?q=x", 401),
    ] {
        let response = client
            .get(format!("{}{path}", family.origin))
            .bearer_auth(ADMIN)
            .header("x-walkie-internal-secret", "test-secret")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{path}");
        assert_eq!(response.headers()["cache-control"], "no-store");
    }
    for auth in [None, Some("Basic xyz"), Some("Bearer bad token")] {
        let mut req = client.get(format!("{}/iroh/relay", family.origin));
        if let Some(value) = auth {
            req = req.header("authorization", value);
        }
        assert_eq!(req.send().await.unwrap().status(), 401);
    }
    for (n, expected) in [(16384, 400), (16385, 413)] {
        let response = client
            .post(format!("{}/api/join", family.origin))
            .header("content-type", "application/json")
            .body("x".repeat(n))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
}

async fn connect(key: SecretKey, grant: &serde_json::Value) -> Result<RelayClient, ConnectError> {
    let url: RelayUrl = grant["url"].as_str().unwrap().parse().unwrap();
    let client = ClientBuilder::new(url, key, DnsResolver::new())
        .auth_token(grant["auth_token"].as_str().unwrap())
        .min_protocol_version(ProtocolVersion::V3)
        .tls_client_config(
            CaTlsConfig::default()
                .client_config(default_provider())
                .unwrap(),
        );
    timeout(Duration::from_secs(5), client.connect())
        .await
        .expect("relay handshake timed out")
}

fn assert_denied(result: Result<RelayClient, ConnectError>) {
    assert!(
        matches!(
            result,
            Err(ConnectError::Handshake {
                source: handshake::Error::ServerDeniedAuth { .. },
                ..
            })
        ),
        "expected server auth denial, got {result:?}"
    );
}

#[tokio::test]
async fn auth_requires_token_and_proven_endpoint() {
    let family = Family::start().await;
    let key = SecretKey::generate();
    let grant = family.grant(key.public().to_string()).await;
    let mut invalid = grant.clone();
    invalid["auth_token"] = "invalid".into();
    assert_denied(connect(key, &invalid).await);
    assert_denied(connect(SecretKey::generate(), &grant).await);
}

#[tokio::test]
async fn sweep_disconnects_only_the_superseded_grant() {
    let family = Family::start().await;
    let key = SecretKey::generate();
    let original = family.grant(key.public().to_string()).await;
    let mut old = connect(key.clone(), &original).await.unwrap();
    let replacement = family.grant(key.public().to_string()).await;
    let mut new = connect(key.clone(), &replacement).await.unwrap();
    timeout(Duration::from_secs(6), async {
        // A duplicate endpoint health notification is not a disconnect.
        while let Some(Ok(_)) = old.next().await {}
        new.send(ClientToRelayMsg::Ping([42; 8])).await.unwrap();
        loop {
            if let RelayToClientMsg::Pong(payload) = new.next().await.unwrap().unwrap() {
                assert_eq!(payload, [42; 8]);
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_denied(connect(key.clone(), &original).await);
    assert!(family.relay.clients().disconnect(key.public(), None));
}

#[tokio::test]
async fn concurrent_handoffs_are_capped_and_health_stays_available() {
    let family = Family::start().await;
    let key = SecretKey::generate();
    let grant = family.grant(key.public().to_string()).await;
    let _first = connect(key.clone(), &grant).await.unwrap();
    let (a, b) = tokio::join!(connect(key.clone(), &grant), connect(key, &grant));
    let (_second, rejected) = if let Ok(second) = a {
        (second, b)
    } else {
        (b.unwrap(), a)
    };
    assert_denied(rejected);
    let health = timeout(
        Duration::from_secs(2),
        reqwest::get(format!("{}/health", family.origin)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(health.status(), 200);
}

async fn raw(family: &Family, request: &[u8]) -> u16 {
    timeout(Duration::from_secs(13), async {
        let mut stream = TcpStream::connect(family.origin.strip_prefix("http://").unwrap())
            .await
            .unwrap();
        stream.write_all(request).await.unwrap();
        let mut prefix = [0; 12];
        stream.read_exact(&mut prefix).await.unwrap();
        std::str::from_utf8(&prefix[9..]).unwrap().parse().unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn raw_framing_and_connection_headers() {
    let family = Family::start().await;
    let head = format!(
        "POST /api/voice/p2p/relay-config HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {ADMIN}\r\nContent-Type: application/json\r\n"
    );
    let body = format!(
        r#"{{"channel_id":"voice","endpoint_id":"{}"}}"#,
        "a".repeat(64)
    );
    for (n, expected) in [(16384, 200), (16385, 413)] {
        let request =
            format!("{head}Transfer-Encoding: chunked\r\n\r\n{n:x}\r\n{body:n$}\r\n0\r\n\r\n");
        assert_eq!(raw(&family, request.as_bytes()).await, expected);
    }
    // Hyper discards Content-Length when Transfer-Encoding is present.
    // Python must receive just the decoded body with a recomputed length.
    let chunked = format!(
        "{head}Content-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
        body.len()
    );
    assert_eq!(raw(&family, chunked.as_bytes()).await, 200);
    let conflict = format!("{head}Content-Length: 2\r\nContent-Length: 3\r\n\r\n{{}} ");
    assert_eq!(raw(&family, conflict.as_bytes()).await, 400);
    let repeated = format!(
        "GET /api/state HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {ADMIN}\r\nConnection: keep-alive\r\nConnection: Authorization, close\r\n\r\n"
    );
    assert_eq!(raw(&family, repeated.as_bytes()).await, 401);
    let invalid = b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nConnection: bad\xff\r\n\r\n";
    assert_eq!(raw(&family, invalid).await, 400);
}

#[tokio::test]
async fn slow_body_times_out() {
    let family = Family::start().await;
    assert_eq!(
        raw(
            &family,
            b"POST /api/join HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{"
        )
        .await,
        408
    );
}

#[tokio::test]
async fn shutdown_drains_the_in_flight_proxy_request() {
    let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let public = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/health", public.local_addr().unwrap());
    let upstream = format!("http://{}", api.local_addr().unwrap())
        .parse()
        .unwrap();
    let edge = EdgeServer::new(public, upstream, "secret", None).unwrap();
    let stop = tokio_util::sync::CancellationToken::new();
    let task = tokio::spawn(edge.serve_until(stop.clone().cancelled_owned()));
    timeout(Duration::from_secs(6), async {
        let client = tokio::spawn(reqwest::get(url));
        let (mut stream, _) = api.accept().await.unwrap();
        let mut headers = vec![];
        while !headers.ends_with(b"\r\n\r\n") {
            headers.push(stream.read_u8().await.unwrap());
        }
        stop.cancel();
        tokio::task::yield_now().await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
        assert_eq!(client.await.unwrap().unwrap().text().await.unwrap(), "ok");
        task.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn proxy_preserves_credentials_cookies_security_headers_and_large_responses() {
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::{Request, Response, body::Incoming, service::service_fn};
    let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", api.local_addr().unwrap())
        .parse()
        .unwrap();
    let public = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/admin/api/test", public.local_addr().unwrap());
    tokio::spawn(
        EdgeServer::new(public, upstream, "secret", None)
            .unwrap()
            .serve(),
    );
    let task = tokio::spawn(async move {
        let (stream, _) = api.accept().await.unwrap();
        hyper::server::conn::http1::Builder::new()
            .serve_connection(
                hyper_util::rt::TokioIo::new(stream),
                service_fn(|req: Request<Incoming>| async move {
                    assert_eq!(req.uri(), "/admin/api/test");
                    for (header, value) in [
                        ("authorization", "Bearer abc"),
                        ("cookie", "id=1"),
                        ("x-csrf-token", "csrf"),
                        ("origin", "https://example.org"),
                        ("content-type", "application/json"),
                        ("content-length", "2"),
                    ] {
                        assert_eq!(req.headers()[header], value);
                    }
                    assert!(!req.headers().contains_key("x-remove"));
                    assert_eq!(req.collect().await.unwrap().to_bytes(), "{}");
                    Ok::<_, std::convert::Infallible>(
                        Response::builder()
                            .header("set-cookie", "a=1")
                            .header("set-cookie", "b=2")
                            .header("content-security-policy", "default-src 'none'")
                            .header("connection", "x-remove")
                            .header("x-remove", "foo")
                            .body(Full::new(Bytes::from(vec![1; 65536])))
                            .unwrap(),
                    )
                }),
            )
            .await
            .unwrap();
    });
    let response = Client::new()
        .post(url)
        .bearer_auth("abc")
        .header("cookie", "id=1")
        .header("x-csrf-token", "csrf")
        .header("origin", "https://example.org")
        .header("connection", "x-remove, close")
        .header("x-remove", "foo")
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers().get_all("set-cookie").iter().count(), 2);
    assert_eq!(
        response.headers()["content-security-policy"],
        "default-src 'none'"
    );
    assert!(!response.headers().contains_key("x-remove"));
    assert_eq!(response.bytes().await.unwrap().len(), 65536);
    task.await.unwrap();
}

#[tokio::test]
async fn occupied_python_port_never_receives_a_readiness_probe() {
    let unrelated = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = tokio::process::Command::new(env!("CARGO_BIN_EXE_walkie-relay"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("WALKIE_HOST", "127.0.0.1")
        .env("WALKIE_PORT", "0")
        .env(
            "WALKIE_UPSTREAM_PORT",
            unrelated.local_addr().unwrap().port().to_string(),
        )
        .env("WALKIE_SPAWN_PYTHON", "1")
        .env(
            "WALKIE_PYTHON_SCRIPT",
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../server/walkie_server.py"),
        )
        .env("WALKIE_DB", ":memory:")
        .env("WALKIE_ADMIN_TOKEN", ADMIN)
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::select! {
        _ = unrelated.accept() => panic!("contacted an unrelated loopback service"),
        output = gateway.wait_with_output() => {
            let output = output.unwrap();
            assert!(!output.status.success());
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(error.contains("Address already in use") && error.contains("before binding"), "{error}");
        }
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("gateway failed to exit"),
    }
}

#[tokio::test]
async fn shutdown_during_relay_authentication_completes_and_denies_client() {
    let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let public = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = public.local_addr().unwrap();
    let relay_url: RelayUrl = format!("http://{addr}/iroh/").parse().unwrap();
    let upstream = format!("http://{}", api.local_addr().unwrap())
        .parse()
        .unwrap();
    let urls = iroh_relay::server::RelayUrls::new([relay_url.clone()]).unwrap();
    let edge = EdgeServer::new(public, upstream, "secret", Some(urls)).unwrap();
    let stop = tokio_util::sync::CancellationToken::new();
    let server = tokio::spawn(edge.serve_until(stop.clone().cancelled_owned()));

    let key = SecretKey::generate();
    let grant = serde_json::json!({
        "url": relay_url.to_string(),
        "auth_token": "valid-token",
    });
    let connect_task = tokio::spawn(async move { connect(key, &grant).await });

    timeout(Duration::from_secs(6), async {
        // Upstream receives `/internal/relay-auth` while handshake is in flight.
        let stream = loop {
            let (mut stream, _) = api.accept().await.unwrap();
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                headers.push(stream.read_u8().await.unwrap());
            }
            let head = String::from_utf8(headers).unwrap();
            if head.starts_with("POST /internal/relay-auth HTTP/1.1") {
                break stream;
            }
        };
        // Trigger shutdown BEFORE upstream answers.
        stop.cancel();
        server.await.unwrap().unwrap();
        assert_denied(connect_task.await.unwrap());
        drop(stream);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn upstream_port_zero_is_rejected() {
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_walkie-relay"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("WALKIE_HOST", "127.0.0.1")
        .env("WALKIE_PORT", "0")
        .env("WALKIE_UPSTREAM_PORT", "0")
        .env("WALKIE_SPAWN_PYTHON", "1")
        .env(
            "WALKIE_PYTHON_SCRIPT",
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../server/walkie_server.py"),
        )
        .env("WALKIE_DB", ":memory:")
        .env("WALKIE_ADMIN_TOKEN", ADMIN)
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("WALKIE_UPSTREAM_PORT must be nonzero"),
        "{stderr}"
    );
}
