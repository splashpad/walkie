# Direct peer-to-peer voice

Direct peer voice is the only architecture. There are no transport feature flags,
alternate app IDs, relay service, or media-relay fallback. Physical-phone
acceptance remains a separate release gate.

## Architecture

```mermaid
flowchart LR
    A[Phone A] <-->|MoQ over authenticated QUIC| B[Phone B]
    A <-->|HTTPS membership and discovery| S[Walkie API behind Cloudflare Tunnel]
    B <-->|HTTPS membership and discovery| S
```

The server manages invites, channels, membership and expiring peer discovery.
**No media passes through the Walkie server or Cloudflare Tunnel.** There is no
Walkie or iroh media-relay fallback. An unreachable peer fails visibly.
Existing members keep polling for membership/revocation; the control plane is
not a media intermediary. Cloudflare-compatible HTTPS signaling is implemented;
authenticated join/poll/leave through a deployed Cloudflare Tunnel has also passed.
This validates the control plane, not off-tailnet media.

The initial phone test setup uses Tailscale for reachable peer addresses. A direct
iroh connection over Tailscale can still use DERP underneath: this does **not**
prove independent public-internet NAT traversal. Removing Tailscale requires a
separate direct-only NAT traversal investigation, and some restrictive networks
may not permit direct connectivity at all.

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
cargo test --locked -p walkie-voice --lib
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

On Omarchy, the direct transport suite passes 16 tests, including concurrent
three-peer mesh, independent departure, cancelled pairing/retry, unknown-key and
wrong-room rejection, mute, expiry and teardown. The server suite passes 25 tests,
including peer authorization/lease/capacity cases. Initial two-process probes
received 490 frames each. The authenticated three-client HTTPS test received
1,490 matching frames per client in 15 seconds, verified initial mute, and kept
the remaining pair exchanging 199 frames each over four seconds after a departure.
These are automated/synthetic tests, not phone audio.

Room signaling polls every two seconds with a four-second request timeout.
The first HTTP/auth failure tears down the room (fail closed); roster removal
revokes callbacks before dropping transports. A crashed process may retain a
server presence slot until its 30-second lease expires. The client permits three
connection attempts per peer session, then requires a user rejoin.

Before declaring production acceptance:

1. **Passed:** authenticated discovery/media with three synthetic peers.
2. Build/install the APK; test joining, microphone permission, mute,
   background/lock teardown and sustained microphone state on real phones.
3. Two phones: same Wi-Fi, different Wi-Fi, cellular/Wi-Fi, then a blocked direct
   path. The last case must fail clearly, not silently route media via the server.
4. Three physical phones and a sustained 30-minute call: every pair connected,
   simultaneous speakers, reconnects, latency, gaps, CPU and battery.
5. Revocation, room archive and signaling outage must fail closed within the
   documented lease boundary; no stale or cross-room media authorization.
6. **Control plane passed:** Cloudflare-hosted auth and join/poll/leave. Media
   between physical endpoints on separate networks remains unverified.
7. Record results and review before releasing to all users. Do not claim general NAT
   traversal, production readiness or physical-audio validation from loopback tests.
