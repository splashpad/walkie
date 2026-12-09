# Self-hosting Walkie

Walkie is a small, invitation-only family server. Python 3.11+ and SQLite; no Python dependencies. Text chat is stored on your server, not end-to-end encrypted. The API supplies authenticated peer discovery; voice media flows directly between clients.

## Start locally

From the repository root:

```sh
export WALKIE_ADMIN_TOKEN="$(python3 -c 'import secrets; print(secrets.token_urlsafe(32))')"
export WALKIE_INVITE="$(python3 -c 'import secrets; print(secrets.token_urlsafe(24))')"
python3 server/walkie_server.py
```

Keep the admin token in a password manager. Share only the single-use invitation with the intended child; do not put tokens in issue reports, screenshots, source control, or URLs. The server deliberately does not print either secret. An invitation creates one member and is consumed atomically. A restart does not reactivate a used bootstrap invitation.

Configuration: `WALKIE_ADMIN_TOKEN` (required, minimum 32 characters), `WALKIE_INVITE` (optional for Python startup, minimum 16 characters), `WALKIE_DB` (default `walkie.sqlite3`), `WALKIE_HOST` (default `127.0.0.1`), `WALKIE_PORT` (default `8787`). Rotating the admin environment value and restarting invalidates the old admin token; member tokens persist. Protect the database and backups: tokens are SHA-256 hashed, but chat and names are plaintext.

## Docker Compose

With the two environment variables set as above:

```sh
docker compose up -d --build
curl http://127.0.0.1:8787/health
```

Compose publishes **only host loopback**, persists SQLite in `walkie-data`, and runs as a non-root user with a read-only container filesystem outside that volume. Do not change the published address to `0.0.0.0` as a shortcut for Internet access. Do not run `docker compose down -v` unless you intend to delete family data. Back up SQLite using its online backup API (or stop the service before copying the database and its journal files).

## Reach it from a phone

The provided native APK requires HTTPS, including for emulator testing. Plain loopback HTTP examples are for command-line API tests, not phone onboarding. Use a real hostname with a trusted certificate and private network connectivity for device testing.

For real devices over a network, use a TLS reverse proxy with a certificate trusted by Android and an HTTPS URL. A minimal Caddy host configuration is:

```caddyfile
walkie.example.com {
    request_body {
        max_size 16KB
    }
    reverse_proxy 127.0.0.1:8787
}
```

Replace the hostname with your own; configure DNS and certificate issuance. Prefer private VPN access with a trusted certificate for a family deployment. The Python HTTP service must stay behind that proxy; it is not an Internet-hardened HTTP server and does not supply TLS, request-rate limiting, or account recovery. Configure rate limits and connection limits at your chosen edge. No CORS is enabled because the native client does not require it. Do not disable certificate validation in the app.

## Parent management API

All requests with a body use `Content-Type: application/json`. All endpoints except health and join require `Authorization: Bearer TOKEN`. The admin token is accepted as the parent account (`id=parent`, `name=Parent`, `role=admin`). Example (avoids including the token literally in shell history):

```sh
curl -fsS http://127.0.0.1:8787/api/admin/invites \
  -H "Authorization: Bearer $WALKIE_ADMIN_TOKEN" \
  -H 'Content-Type: application/json' -d '{}'
```

The response contains a single-use four-word `invite` and Unix `expires_at`.
Phrases expire after 48 hours. Spaces, hyphens and capitalization are interchangeable
(for example, `Cloud Maple Otter Kite` and `cloud-maple-otter-kite`). Words are independently
selected with Python's cryptographic random generator from the bundled familiar-word list.
These are short-lived enrollment codes, not reusable account passwords. Only hashes are
stored. Existing random codes remain case-sensitive and retain their original validity.
The server limits joining to 30 attempts per minute across the instance, including behind
proxies; a 429 response includes `Retry-After: 60`. Keep invitations private.

The authenticated browser dashboard at `/admin/` manages channels, people, invitations,
and recent messages. Configure its separate password using [the admin guide](admin.md).
The native parent controls and bearer API remain available.

Other endpoints:

| Method / path | Body / result |
| --- | --- |
| GET `/health` | Unauthenticated `{ok,service,api_version}` |
| POST `/api/join` | `{invite,name}` → `{token,member:{id,name,role}}` |
| GET `/api/state` | `{self,channels,members,messages}`; last 100 messages oldest first, active members only |
| POST `/api/messages` | `{channel_id,body,client_id}` → `{id,channel_id,member_id,name,body,created_at}` |
| POST `/api/admin/invites` | `{}` → `{invite}` |
| POST `/api/admin/revoke` | `{member_id}` → `{ok:true}`; token immediately stops working |
| POST `/api/admin/delete-message` | `{message_id}` → `{ok:true}` |

Initial channels: `general`, `gaming` (text), `voice` (voice). Parents can create, rename,
order, archive and restore channels. Clients must consume `/api/state.channels`; only
active text channels accept messages. Voice channels do not accept text. Names: 1–32 characters; message bodies: 1–2000; `client_id`: 1–128. Whitespace-only strings are rejected; leading/trailing whitespace is trimmed. Message IDs are integers and `created_at` is Unix seconds. Persist a unique client ID for each outgoing message and reuse it on retries: the same member/client ID returns the original message, even after restarting. Reusing it with changed content returns HTTP 409. Errors are `{error:"..."}` with HTTP 400/401/403/404/409/410/413/415 as appropriate.

Revocation removes a member from the active member list but preserves their chat history for parent review. Deleting a message clears its body and hides it from history, while retaining an idempotency tombstone; resubmitting the same client ID returns HTTP 410 and cannot recreate it. Older SQLite pages and backups may still retain deleted content. Walkie has no child account recovery, attachments, discovery, direct messages, federation, or automatic retention policy. Parents manage server availability, backups, invitations, and membership.

## Verify

```sh
python3 -m unittest discover -s server -v
```

Tests exercise real loopback HTTP: authentication, single-use invitations, role checks, revocation, message validation, restart persistence, idempotency/conflict handling, moderation deletion, and bounded history.

## Peer voice signaling

Peer discovery is always enabled for authenticated members of active voice channels.
The server implements POST `/api/voice/p2p/join`, `/poll`, and `/leave`, with
30-second ephemeral leases and a four-session room limit. No media, relay signing
key, or media UDP listener is hosted by this service. `/api/voice/join` is removed.

A Cloudflare Tunnel can publish the HTTP service on port 8787 behind trusted HTTPS.
Only configure public exposure with the machine owner's explicit approval. Keep
bearer authentication and the parent dashboard's separate password enabled.
Cloudflare carries chat/signaling only; peer-to-peer QUIC requires reachable peer
addresses, and general cross-NAT connectivity is not yet verified. See [voice](voice.md).
