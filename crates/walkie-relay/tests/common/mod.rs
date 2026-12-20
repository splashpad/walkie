//! Isolated real Walkie API and V3 gateway. Both listeners use ephemeral ports.
use iroh_relay::server::{RelayService, RelayUrls};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
};
use tokio::net::TcpListener;
use walkie_relay::EdgeServer;

pub const ADMIN: &str = "test-admin-token-with-at-least-32-characters";
pub struct Family {
    pub origin: String,
    pub member_token: String,
    pub relay: RelayService,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
    python: Child,
}
impl Drop for Family {
    fn drop(&mut self) {
        self.task.abort();
        let _ = self.python.kill();
        let _ = self.python.wait();
    }
}
impl Family {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let mut python = Command::new("python3")
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../server"))
            .env("WALKIE_PUBLIC_ORIGIN", &origin)
            .env("WALKIE_HOST", "127.0.0.1")
            .env("WALKIE_EMBEDDED_RELAY", "1")
            .env("WALKIE_INTERNAL_SECRET", "test-secret")
            .env_remove("WALKIE_RELAY_URLS")
            .env_remove("WALKIE_RELAY_PUBLIC_URLS")
            .env("WALKIE_ADMIN_TOKEN", ADMIN)
            .args([
                "-Bc",
                r#"
from walkie_server import ApiError, Store, make_server
import os

class TestStore(Store):
    fault = 0

    def dispatch(self, method, path, token, data):
        if path == '/api/voice/p2p/test-poll-fault':
            self.fault = data['status']
            return {}
        if path == '/api/voice/p2p/poll' and self.fault:
            raise ApiError(self.fault, 'test poll failure')
        return super().dispatch(method, path, token, data)

server = make_server(TestStore(':memory:', os.environ['WALKIE_ADMIN_TOKEN']), port=0)
print(server.server_port, flush=True)
server.serve_forever()
"#,
            ])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut port = String::new();
        BufReader::new(python.stdout.take().unwrap())
            .read_line(&mut port)
            .unwrap();
        let upstream = format!("http://127.0.0.1:{}", port.trim()).parse().unwrap();
        let urls = RelayUrls::new([format!("{origin}/iroh/").parse().unwrap()]).unwrap();
        let edge = EdgeServer::new(listener, upstream, "test-secret", Some(urls)).unwrap();
        Self {
            origin,
            member_token: ADMIN.into(),
            relay: edge.relay().clone(),
            task: tokio::spawn(edge.serve()),
            python,
        }
    }
    pub async fn post(&self, action: &str, data: Value) -> Value {
        self.api(&format!("voice/p2p/{action}"), &self.member_token, data)
            .await
    }
    pub async fn api(&self, action: &str, token: &str, data: Value) -> Value {
        reqwest::Client::new()
            .post(format!("{}/api/{action}", self.origin))
            .bearer_auth(token)
            .json(&data)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }
    pub async fn grant(&self, id: String) -> Value {
        self.post(
            "relay-config",
            json!({"channel_id":"voice","endpoint_id":id}),
        )
        .await["relays"][0]
            .clone()
    }
}
