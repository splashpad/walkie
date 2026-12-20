mod common;
use common::{ADMIN, Family};
use iroh_base::{RelayUrl, SecretKey};
use iroh_dns::dns::DnsResolver;
use iroh_relay::{
    client::ClientBuilder,
    http::ProtocolVersion,
    tls::{CaTlsConfig, default_provider},
};
use reqwest::Client;
use std::time::Duration;
use tokio::{net::TcpListener, time::timeout};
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

#[tokio::test]
async fn auth_requires_token_and_proven_endpoint() {
    let family = Family::start().await;
    let key = SecretKey::generate();
    let grant = family.grant(key.public().to_string()).await;
    let url: RelayUrl = grant["url"].as_str().unwrap().parse().unwrap();
    let token = grant["auth_token"].as_str().unwrap();
    let connect = |key, token: &str| {
        ClientBuilder::new(url.clone(), key, DnsResolver::new())
            .auth_token(token)
            .min_protocol_version(ProtocolVersion::V3)
            .tls_client_config(
                CaTlsConfig::default()
                    .client_config(default_provider())
                    .unwrap(),
            )
    };
    assert!(connect(key.clone(), "invalid").connect().await.is_err());
    assert!(
        connect(SecretKey::generate(), token)
            .connect()
            .await
            .is_err()
    );
    let _client = timeout(
        Duration::from_secs(5),
        connect(key.clone(), token).connect(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(family.relay.clients().disconnect(key.public(), None));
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
