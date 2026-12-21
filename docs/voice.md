# Peer voice

Walkie uses a mesh of peer-authenticated MoQ/QUIC connections. Each pair can
use a direct IPv4 or IPv6 route or automatically fall back to the self-hosted
authenticated iroh relay. The selected path can change during a call.

## Architecture

```mermaid
flowchart LR
    A[Phone A] <-->|Direct QUIC| B[Phone B]
    A <-->|Encrypted packets over WebSocket| R[Walkie iroh relay]
    B <-->|Encrypted packets over WebSocket| R
    R -->|Loopback authorization| S[Walkie API]
    A <-->|HTTPS signaling| S
    B <-->|HTTPS signaling| S
```

Audio is end-to-end encrypted between peers. The API binds endpoint keys to
members and sees room membership and address candidates. The relay can see
endpoint IDs, traffic volume and timing. A TLS proxy or tunnel can see HTTP
headers and connection metadata. Protect credentials and disable request logging.
Peers trust the server's key assignments. No public discovery, captive portal
check or automatic router port mapping is enabled.

The client generates a key before requesting relay configuration. It sends
only the endpoint-bound relay credential as a Bearer header on the WebSocket.
The gateway verifies the proven key and token over loopback. Polls renew the
matching session beyond the initial 30 seconds. The gateway checks the active
set every two seconds and disconnects unauthorized endpoints.

Both the API and client check advertised relay URLs against configured values.
Clients advertise `iroh-relay-v1` to exchange relay-only offers. The server
keeps the `p2p-direct` wire identifier and hides peers without IP candidates
from 1.3.0 clients. Older servers returning 404 for relay configuration continue
to work in direct-only mode.

## Implemented boundaries

- One Android package `io.splashpad.walkie`, labeled **Walkie**.
- Existing pinned MoQ protocol; each connection publishes and subscribes directly.
  PCM is mono 16 kHz, 320 samples every 20 ms. No peer forwards others' media.
- Fresh ephemeral endpoint keys, TLS key verification, explicit allowed-peer
  registry, room preface, deterministic dialer selection and bounded timeouts.
- A single incoming dispatcher supports concurrent pairings. Unknown keys are
  rejected before room negotiation/media; cancelled pairs release authorization.
- Authenticated HTTPS join/poll/leave. Server presence is ephemeral, survives no
  restart, expires after 30 seconds, and is bounded to four sessions per room,
  two per member and 128 globally. Same-room snapshots only.
- Numeric address candidates only, maximum eight. Hostnames, unspecified,
  multicast/broadcast and zero-port candidates are rejected. Session IDs in
  rosters are generation identifiers, not credentials; ownership uses member auth.
- HTTP registration binds a claimed key to the authenticated member; possession
  is subsequently verified by QUIC peers, not proven by the HTTP request itself.
- Room sessions last while renewable membership is valid; no periodic reconnect
  or forced remute. Raw standalone probes retain a five-minute maximum lifetime.
  Roster removals terminate connections. Same-app joins wait for prior cleanup;
  an uncertain join/leave waits out the last possible lease to avoid capacity races.

PCM costs approximately 256 kbit/s per recipient per speaker before overhead;
mesh fan-out increases upload and battery costs. Opus is separate follow-up work.

## Build and test

Use a development machine, never the production host:

```sh
python3 -m unittest discover -s server -p 'test_*.py'
cargo test --locked --workspace
cargo build --locked -p walkie-voice --examples
python3 scripts/test-p2p-probe.py target/debug/examples/p2p_probe
python3 scripts/test-p2p-room.py
# Regression across the previous four/five-minute forced teardown boundaries:
WALKIE_PROBE_SECONDS=310 python3 scripts/test-p2p-room.py
bash scripts/build-android.sh
```

The Android build needs the documented SDK/NDK environment (or
`scripts/Dockerfile.android`). Output is `artifacts/walkie-arm64-debug.apk`.
Peer signaling is always available to authenticated members of voice channels.
No media relay URL, signing key, or P2P enablement flag is required.

The raw probe accepts only `direct`, and requires fresh trusted offer files:

```sh
# Two terminals; synthetic audio only, no microphone/speaker.
target/debug/examples/p2p_probe direct 127.0.0.1:0 /tmp/alice.json /tmp/bob.json test-room
target/debug/examples/p2p_probe direct 127.0.0.1:0 /tmp/bob.json /tmp/alice.json test-room
```

Public offers include network addresses; do not post them publicly. The offer key
is the authorization target. The probe requires at least 450 matching frames over
approximately ten seconds and reports the actual selected connection route.

## Evidence and promotion gates

The workspace tests exercise real V3 WebSocket admission, forced relay-only
bidirectional PCM, direct path selection with a relay, reconnect and eviction.
The two- and three-client probes exercise direct connections with synthetic PCM.

The controller polls every two seconds with a four-second timeout. A transient
failure revokes media immediately and retries within the existing lease. Only
a fresh authenticated snapshot restores audio. Invalid snapshots, authorization
errors and lease expiry end the room. Local network changes and new peer
candidates reset the three-attempt retry budget. A slower route can establish
a new latency baseline after sustained arrivals while replayed frames are dropped.

Before declaring production acceptance:

1. **Passed:** authenticated discovery/media with three synthetic peers.
2. Build/install the APK; test joining, microphone permission, mute,
   background/lock teardown and sustained microphone state on real phones.
3. Two phones: same Wi-Fi, different Wi-Fi, cellular/Wi-Fi, then a blocked direct
   path. Verify relayed audio in both directions and recovery after a network change.
4. Three physical phones and a sustained 30-minute call: every pair connected,
   simultaneous speakers, reconnects, latency, gaps, CPU and battery.
5. Revocation, room archive and signaling outage must fail closed within the
   documented lease boundary; no stale or cross-room media authorization.
6. **Control plane passed:** Cloudflare-hosted auth and join/poll/leave. Media
   between physical endpoints on separate networks remains unverified.
7. Record results and review before releasing to all users. Do not claim general NAT
   traversal, production readiness or physical-audio validation from loopback tests.
