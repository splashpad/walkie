//! HTTP/1 edge for Walkie's loopback API and authenticated iroh WebSockets.
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use http::{HeaderMap, Method, Request, Response, StatusCode as Status, Uri, header::*};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    body::{Body, Incoming},
    server::conn::http1,
    service::{Service, service_fn},
};
use hyper_util::rt::{TokioIo, TokioTimer};
use iroh_base::EndpointId;
use iroh_relay::{
    http::ProtocolVersion,
    server::{
        Access, AccessControl, ClientRateLimit, ClientRequest, ConnectionId, RelayService,
        RelayUrls,
        http_server::{BytesBody, RelayServiceWithNotify},
        streams::MaybeTlsStream,
    },
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    convert::Infallible,
    fmt,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Notify, Semaphore},
    task::JoinSet,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use url::Url;

const DEADLINE: Duration = Duration::from_secs(10);
const HTTP_CONNECTIONS: usize = 512;
const RELAY_CONNECTIONS: usize = 512;
const HANDSHAKES: usize = 128;
const PER_ENDPOINT: usize = 2;
const LIMIT: usize = 16384;
const SECRET: &str = "x-walkie-internal-secret";

fn strip(headers: &mut HeaderMap) {
    let names: Vec<_> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|n| n.trim().parse::<HeaderName>().ok())
        .collect();
    for name in names {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "trailers",
        "transfer-encoding",
        "upgrade",
        "proxy-connection",
        SECRET,
    ] {
        headers.remove(name);
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let (scheme, token) = values.next()?.to_str().ok()?.split_once(' ')?;
    (values.next().is_none()
        && scheme.eq_ignore_ascii_case("Bearer")
        && (1..=512).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(token)
}

fn empty(status: Status) -> Response<BytesBody> {
    Response::builder()
        .status(status)
        .header(CACHE_CONTROL, "no-store")
        .body(Box::new(Full::new(Bytes::new())) as BytesBody)
        .unwrap()
}

struct Upstream {
    addr: SocketAddr,
    secret: HeaderValue,
}
impl Upstream {
    async fn send(&self, mut req: Request<Full<Bytes>>) -> Result<Response<Bytes>> {
        req.headers_mut()
            .insert(HOST, self.addr.to_string().parse()?);
        let stream = TcpStream::connect(self.addr).await?;
        let (mut sender, conn) =
            hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let (mut parts, body) = sender.send_request(req).await?.into_parts();
        strip(&mut parts.headers);
        let bytes = body.collect().await?.to_bytes();
        Ok(Response::from_parts(parts, bytes))
    }

    async fn internal<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        data: Option<serde_json::Value>,
    ) -> Result<T> {
        let mut req = Request::builder()
            .uri(path)
            .header(SECRET, self.secret.clone());
        let body = if let Some(data) = data {
            req = req
                .method(Method::POST)
                .header(CONTENT_TYPE, "application/json");
            Bytes::from(serde_json::to_vec(&data)?)
        } else {
            Bytes::new()
        };
        let response = timeout(
            Duration::from_secs(2),
            self.send(req.body(Full::new(body))?),
        )
        .await??;
        ensure!(response.status() == Status::OK, "internal API unavailable");
        Ok(serde_json::from_slice(response.body())?)
    }
}

#[derive(Deserialize)]
struct Admission {
    allow: bool,
    generation: Option<String>,
}
#[derive(Deserialize)]
struct Active {
    generations: HashMap<String, String>,
}

struct Auth {
    upstream: Upstream,
    admissions: Semaphore,
    shutdown: CancellationToken,
    connected: Mutex<HashMap<(EndpointId, ConnectionId), String>>,
}
impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Walkie access control")
    }
}
impl AccessControl for Auth {
    async fn on_connect(&self, req: &ClientRequest) -> Access {
        let deny = Access::Deny { reason: None };
        if req.uri().query().is_some_and(|q| !q.is_empty()) {
            return deny;
        }
        let Some(token) = bearer(req.headers()) else {
            return deny;
        };
        // Each internal call opens its own loopback socket. Only admissions
        // compete for these slots, so sweeps never queue behind them.
        let Ok(_admission) = self.admissions.try_acquire() else {
            return deny;
        };
        let id = req.endpoint_id();
        let data = serde_json::json!({"endpoint_id":id.to_string(),"token":token});
        let admitted = tokio::select! {
            _ = self.shutdown.cancelled() => return deny,
            result = self.upstream.internal("/internal/relay-auth", Some(data)) => result,
        };
        let Ok(Admission {
            allow: true,
            generation: Some(generation),
        }) = admitted
        else {
            return deny;
        };
        let mut connected = self.connected.lock().unwrap();
        if self.shutdown.is_cancelled()
            || self.admissions.is_closed()
            || connected.len() >= RELAY_CONNECTIONS
            || connected
                .keys()
                .filter(|(endpoint, _)| *endpoint == id)
                .count()
                >= PER_ENDPOINT
        {
            return deny;
        }
        connected.insert((id, req.connection_id()), generation);
        Access::Allow
    }
    fn on_disconnect(&self, id: EndpointId, conn: ConnectionId) {
        self.connected.lock().unwrap().remove(&(id, conn));
    }
}

struct Edge {
    auth: Arc<Auth>,
    relay: RelayService,
    requests: Semaphore,
    handshakes: Arc<Semaphore>,
    drain: CancellationToken,
}
impl Edge {
    async fn sweep(&self) {
        // Snapshot exact connections before the request. A later admission
        // must never be judged against this response.
        let connections = self.auth.connected.lock().unwrap().clone();
        if connections.is_empty() {
            return;
        }
        let active = self
            .auth
            .upstream
            .internal::<Active>("/internal/relay-active", None)
            .await;
        for ((id, connection), generation) in connections {
            if !active
                .as_ref()
                .is_ok_and(|a| a.generations.get(&id.to_string()) == Some(&generation))
            {
                self.relay.clients().disconnect(id, Some(connection));
            }
        }
    }

    async fn dispatch(&self, mut req: Request<Incoming>) -> Response<BytesBody> {
        if req
            .headers()
            .get_all(CONNECTION)
            .iter()
            .any(|v| v.to_str().is_err())
        {
            return empty(Status::BAD_REQUEST);
        }
        match (req.method(), req.uri().path()) {
            (&Method::GET, "/iroh/ping") => empty(Status::OK),
            (&Method::GET, "/iroh/generate_204" | "/generate_204") => empty(Status::NO_CONTENT),
            (&Method::GET, "/iroh/relay") => {
                if self.drain.is_cancelled() {
                    return empty(Status::SERVICE_UNAVAILABLE);
                }
                if req.uri().query().is_some_and(|q| !q.is_empty())
                    || bearer(req.headers()).is_none()
                {
                    return empty(Status::UNAUTHORIZED);
                }
                if req
                    .headers()
                    .get(UPGRADE)
                    .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"))
                {
                    req.headers_mut()
                        .insert(UPGRADE, HeaderValue::from_static("websocket"));
                }
                *req.uri_mut() = Uri::from_static("/relay");
                // Request parts live through iroh's handshake until client registration completes.
                let Ok(permit) = self.handshakes.clone().try_acquire_owned() else {
                    return empty(Status::SERVICE_UNAVAILABLE);
                };
                req.extensions_mut().insert(Arc::new(permit));
                RelayServiceWithNotify::with_timeout(
                    self.relay.clone(),
                    Arc::new(Notify::new()),
                    DEADLINE,
                )
                .call(req)
                .await
                .unwrap_or_else(|_| empty(Status::BAD_REQUEST))
            }
            (_, path)
                if path.starts_with("/iroh/")
                    || path.starts_with("/internal/")
                    || path.starts_with("//")
                    || matches!(path, "/iroh" | "/internal") =>
            {
                empty(Status::NOT_FOUND)
            }
            _ => self.proxy(req).await,
        }
    }
    async fn proxy(&self, req: Request<Incoming>) -> Response<BytesBody> {
        let Ok(_slot) = self.requests.try_acquire() else {
            return empty(Status::SERVICE_UNAVAILABLE);
        };
        let (mut parts, body) = req.into_parts();
        if body.size_hint().lower() > LIMIT as u64 {
            return empty(Status::PAYLOAD_TOO_LARGE);
        }
        let bytes = match timeout(DEADLINE, Limited::new(body, LIMIT).collect()).await {
            Ok(Ok(body)) => body.to_bytes(),
            Ok(Err(_)) => return empty(Status::PAYLOAD_TOO_LARGE),
            Err(_) => return empty(Status::REQUEST_TIMEOUT),
        };
        strip(&mut parts.headers);
        parts.headers.remove(CONTENT_LENGTH);
        if !bytes.is_empty() {
            parts.headers.insert(CONTENT_LENGTH, bytes.len().into());
        }
        let Some(path) = parts.uri.path_and_query() else {
            return empty(Status::BAD_REQUEST);
        };
        parts.uri = Uri::from(path.clone());
        parts.version = http::Version::HTTP_11;
        let req = Request::from_parts(parts, Full::new(bytes));
        match timeout(DEADLINE, self.auth.upstream.send(req)).await {
            Ok(Ok(resp)) => resp.map(|bytes| Box::new(Full::new(bytes)) as BytesBody),
            _ => empty(Status::BAD_GATEWAY),
        }
    }
}

pub struct EdgeServer {
    listener: TcpListener,
    edge: Arc<Edge>,
}
impl EdgeServer {
    pub fn new(
        listener: TcpListener,
        upstream: Url,
        secret: &str,
        urls: Option<RelayUrls>,
    ) -> Result<Self> {
        let addr = upstream
            .socket_addrs(|| None)?
            .into_iter()
            .next()
            .context("missing upstream")?;
        ensure!(
            upstream.scheme() == "http" && addr.ip().is_loopback() && !secret.is_empty(),
            "loopback HTTP and secret required"
        );
        let drain = CancellationToken::new();
        let auth = Arc::new(Auth {
            upstream: Upstream {
                addr,
                secret: secret.parse()?,
            },
            admissions: Semaphore::new(8),
            shutdown: drain.clone(),
            connected: Mutex::default(),
        });
        let mut limit = ClientRateLimit::new(262_144.try_into()?);
        limit.max_burst_bytes = Some(524_288.try_into()?);
        let mut builder = RelayService::builder()
            .access(auth.clone())
            .client_rx_ratelimit(limit);
        if let Some(urls) = urls {
            builder = builder
                .relay_urls(urls)
                .min_protocol_version(ProtocolVersion::V3);
        }
        Ok(Self {
            listener,
            edge: Arc::new(Edge {
                auth,
                relay: builder.build()?,
                requests: Semaphore::new(128),
                handshakes: Arc::new(Semaphore::new(HANDSHAKES)),
                drain,
            }),
        })
    }
    pub fn relay(&self) -> &RelayService {
        &self.edge.relay
    }
    pub async fn serve(self) -> Result<()> {
        self.serve_until(std::future::pending()).await
    }

    pub async fn serve_until(self, shutdown: impl Future<Output = ()>) -> Result<()> {
        let Self { listener, edge } = self;
        let mut tasks = JoinSet::new();
        let drain = edge.drain.clone();
        let sweeper = async {
            let mut ticks = tokio::time::interval(Duration::from_secs(2));
            loop {
                ticks.tick().await;
                edge.sweep().await;
            }
        };
        tokio::pin!(shutdown, sweeper);
        let result = loop {
            tokio::select! {
                _ = &mut shutdown => break Ok(()),
                _ = &mut sweeper => unreachable!(),
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
                accepted = listener.accept(), if tasks.len() < HTTP_CONNECTIONS => {
                    let (stream, _) = match accepted {
                        Ok(stream) => stream,
                        Err(error) => break Err(error.into()),
                    };
                    let edge = edge.clone();
                    let drain = drain.clone();
                    tasks.spawn(async move {
                        let io = TokioIo::new(MaybeTlsStream::Plain(stream));
                        let service = service_fn(move |req| {
                            let edge = edge.clone();
                            async move { Ok::<_, Infallible>(edge.dispatch(req).await) }
                        });
                        let connection = http1::Builder::new()
                            .timer(TokioTimer::new())
                            .header_read_timeout(DEADLINE)
                            .serve_connection(io, service)
                            .with_upgrades();
                        tokio::pin!(connection);
                        tokio::select! {
                            _ = &mut connection => {},
                            _ = drain.cancelled() => {
                                connection.as_mut().graceful_shutdown();
                                let _ = connection.await;
                            }
                        }
                    });
                }
            }
        };
        drop(listener);
        edge.auth.admissions.close();
        drain.cancel();
        if timeout(Duration::from_secs(4), async {
            while tasks.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            tasks.shutdown().await;
        }
        // Wait for upgraded handshakes to finish denial or client registration
        // before shutting down the relay client registry.
        let _ = timeout(
            Duration::from_secs(2),
            edge.handshakes.acquire_many(HANDSHAKES as u32),
        )
        .await;
        edge.relay.clients().shutdown().await;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn saturated_relay_and_auth_still_allow_sweeps_and_http() {
        let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let public = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let health = format!("http://{}/health", public.local_addr().unwrap());
        let upstream = format!("http://{}", api.local_addr().unwrap())
            .parse()
            .unwrap();
        let server = EdgeServer::new(public, upstream, "secret", None).unwrap();
        let auth = server.edge.auth.clone();
        let _busy = auth
            .admissions
            .try_acquire_many(auth.admissions.available_permits() as u32)
            .unwrap();
        let request = || {
            let (parts, _) = Request::get("/relay")
                .header(AUTHORIZATION, "Bearer test")
                .body(())
                .unwrap()
                .into_parts();
            ClientRequest::new(
                iroh_base::SecretKey::generate().public(),
                ProtocolVersion::V3,
                parts,
            )
        };
        assert!(matches!(
            auth.on_connect(&request()).await,
            Access::Deny { .. }
        ));
        for _ in 0..RELAY_CONNECTIONS {
            let req = request();
            auth.connected
                .lock()
                .unwrap()
                .insert((req.endpoint_id(), req.connection_id()), "active".into());
        }
        let task = tokio::spawn(server.serve());
        timeout(Duration::from_secs(2), async {
            let mut paths = Vec::new();
            let health = tokio::spawn(reqwest::get(health));
            for _ in 0..2 {
                let (mut stream, _) = api.accept().await.unwrap();
                let mut headers = Vec::new();
                while !headers.ends_with(b"\r\n\r\n") {
                    headers.push(stream.read_u8().await.unwrap());
                }
                paths.push(
                    String::from_utf8(headers)
                        .unwrap()
                        .lines()
                        .next()
                        .unwrap()
                        .to_owned(),
                );
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 18\r\n\r\n{\"generations\":{}}")
                    .await
                    .unwrap();
            }
            paths.sort();
            assert_eq!(
                paths,
                [
                    "GET /health HTTP/1.1",
                    "GET /internal/relay-active HTTP/1.1"
                ]
            );
            assert_eq!(health.await.unwrap().unwrap().status(), Status::OK);
        })
        .await
        .unwrap();
        task.abort();
    }
}
