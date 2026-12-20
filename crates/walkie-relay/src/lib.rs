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
    collections::{HashMap, HashSet},
    convert::Infallible,
    fmt,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Notify, OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use url::Url;

const DEADLINE: Duration = Duration::from_secs(10);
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
}
#[derive(Deserialize)]
struct Active {
    endpoint_ids: HashSet<String>,
}

struct Auth {
    upstream: Upstream,
    capacity: Arc<Semaphore>,
    connected: Mutex<HashMap<(EndpointId, ConnectionId), OwnedSemaphorePermit>>,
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
        let id = req.endpoint_id();
        let data = serde_json::json!({"endpoint_id":id.to_string(),"token":token});
        if let Ok(Admission { allow: true }) = self
            .upstream
            .internal("/internal/relay-auth", Some(data))
            .await
            && let Ok(permit) = self.capacity.clone().try_acquire_owned()
        {
            self.connected
                .lock()
                .unwrap()
                .insert((id, req.connection_id()), permit);
            return Access::Allow;
        }
        deny
    }
    fn on_disconnect(&self, id: EndpointId, conn: ConnectionId) {
        self.connected.lock().unwrap().remove(&(id, conn));
    }
}

struct Edge {
    auth: Arc<Auth>,
    relay: RelayService,
    requests: Semaphore,
}
impl Edge {
    async fn sweep(&self) {
        let ids: HashSet<_> = self
            .auth
            .connected
            .lock()
            .unwrap()
            .keys()
            .map(|(id, _)| *id)
            .collect();
        if ids.is_empty() {
            return;
        }
        let active = self
            .auth
            .upstream
            .internal::<Active>("/internal/relay-active", None)
            .await;
        for id in ids {
            if !active
                .as_ref()
                .is_ok_and(|a| a.endpoint_ids.contains(&id.to_string()))
            {
                // on_disconnect releases the exact permit. A not-yet-registered
                // admission stays tracked and is checked again next sweep.
                self.relay.clients().disconnect(id, None);
            }
        }
    }

    async fn dispatch(
        &self,
        mut req: Request<Incoming>,
        permit: Arc<OwnedSemaphorePermit>,
    ) -> Response<BytesBody> {
        match (req.method(), req.uri().path()) {
            (&Method::GET, "/iroh/ping") => empty(Status::OK),
            (&Method::GET, "/iroh/generate_204" | "/generate_204") => empty(Status::NO_CONTENT),
            (&Method::GET, "/iroh/relay") => {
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
                // Hyper releases the HTTP connection on upgrade. Retain its
                // permit through authentication until on_connect takes over.
                req.extensions_mut().insert(permit);
                RelayServiceWithNotify::with_timeout(
                    self.relay.clone(),
                    Arc::new(Notify::new()),
                    Duration::from_secs(30),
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
        let auth = Arc::new(Auth {
            upstream: Upstream {
                addr,
                secret: secret.parse()?,
            },
            capacity: Arc::new(Semaphore::new(512)),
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
            }),
        })
    }
    pub fn relay(&self) -> &RelayService {
        &self.edge.relay
    }
    pub async fn healthy(&self) -> bool {
        let req = Request::get("/health")
            .body(Full::new(Bytes::new()))
            .unwrap();
        self.edge
            .auth
            .upstream
            .send(req)
            .await
            .is_ok_and(|r| r.status() == Status::OK)
    }
    pub async fn serve(self) -> Result<()> {
        let edge = self.edge;
        let sweeper = async {
            let mut ticks = tokio::time::interval(Duration::from_secs(2));
            loop {
                ticks.tick().await;
                edge.sweep().await;
            }
        };
        let accept = async {
            loop {
                let permit = Arc::new(edge.auth.capacity.clone().acquire_owned().await?);
                let (stream, _) = self.listener.accept().await?;
                let edge = edge.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(MaybeTlsStream::Plain(stream));
                    let service = service_fn(move |req| {
                        let (edge, permit) = (edge.clone(), permit.clone());
                        async move { Ok::<_, Infallible>(edge.dispatch(req, permit).await) }
                    });
                    let _ = http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(DEADLINE)
                        .serve_connection(io, service)
                        .with_upgrades()
                        .await;
                });
            }
        };
        tokio::select! {result=accept=>result,_=sweeper=>unreachable!()}
    }
}
