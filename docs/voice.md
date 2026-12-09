# Walkie voice transport

> **P2P default:** normal client/APK builds now use direct peer voice; see
> [P2P architecture and acceptance](p2p-poc.md). Relay grants, relay-specific
> audience limits and five-minute relay revocation windows below apply only to
> explicitly selected legacy builds. Phone and cross-network acceptance is pending.

Walkie uses the actual [MoQ](https://moq.dev/) protocol over verified-TLS
WebTransport/QUIC, not a WebRTC substitute or a simulated call. The native
transport crate is separate from Slint and Android audio device code.

## API and wire format

`walkie_voice::spawn(VoiceConfig { relay_url, token, identity }, on_pcm, on_status)`
returns a cloneable `VoiceHandle`. `send_pcm(Vec<i16>)` takes **320 mono signed
16-bit samples at 16 kHz** (20 ms). Call only while the microphone toggle is enabled. Voice starts muted. Call
`shutdown()` when leaving the room, logging out, losing microphone permission,
or moving the application to background. Dropping every handle also stops it.

Playback callback is `(peer_identity, samples)`. It runs on a networking thread;
it must enqueue immediately, never wait for an audio device. The application
owns microphone permission, capture, playback, mixing and bounded jitter queues.
Status callbacks run off the UI thread too.

Each publisher has its own broadcast and one track named
`walkie.pcm-s16le.16000.mono.v1`. Each independent MoQ group contains exactly one
frame: 8-byte Unix millisecond timestamp, followed by 640 bytes of signed
little-endian PCM. The send slot holds only the latest frame. Maximum discovered
peers is 32. The receiver discards malformed/reordered frames and drains an initial
150 ms of frames to avoid a cached burst on join. It estimates each peer's clock
offset from minimum observed transit delay, then drops frames with more than
500 ms of additional delay. Independent device wall clocks need not match.
This is a lightweight jitter policy, not a full adaptive jitter buffer.

PCM is intentionally simple for the current transport: approximately 256 kbit/s per
active speaker before transport overhead. This is not Opus, browser Hang codec
compatibility, or an end-to-end encrypted protocol. TLS protects links; a trusted
self-hosted relay can access audio. Android attempts AcousticEchoCanceler when
supported; on-device effectiveness is unverified. Headphones are recommended.

## Self-hosting and private access

Pin upstream `moq-relay` **0.13.0**. Client dependencies are pinned `moq-net`
**0.1.18** and `moq-native` **0.18.0** (Quinn). These use the same MoQ protocol
generation. The newest 0.22 API is substantially different; upgrade all components
with interoperability testing rather than independently replacing pins.

The Walkie server grants a short-lived token at `POST /api/voice/join` only to
an authenticated approved family member. It returns `relay_url`, `token`,
`identity`, and `expires_at`. Configure the relay with the server's signing JWK;
**do not enable anonymous/public publish or subscribe**. The JWT uses upstream
`root`, `put`, `get`, and `exp` fields: namespace root scopes the family room,
`put: [identity]` limits the member's broadcast, and `get: [""]` permits discovery
and listening inside that room. An unguessable URL is not authorization.

Use a CA-trusted TLS certificate and expose the relay's QUIC UDP port. A normal
HTTP reverse proxy does not forward QUIC. Supply `https://relay.example/...`
including the room namespace to the client. This crate rejects plaintext,
embedded credentials, and query/fragment-bearing relay URLs, and never disables
certificate verification. Android uses bundled Mozilla roots if the optional
platform verifier JNI is not initialized. No token or authenticated URL is logged
or exposed in status messages. Do not put tokens in proxy access logs.

The grant lasts five minutes. Expiry/revocation behavior is enforced by the relay;
the application obtains a fresh grant and rejoins at 240 seconds, resetting mute.
Server membership revocation prevents further grants; existing access lasts no
longer than the already-issued grant. The transport does not reconnect indefinitely
with a revoked/expired token.

## Verification boundaries

Unit tests cover PCM wire roundtrip, stale/malformed-frame rejection, secure URL
validation, and delivery through real in-process MoQ broadcast/track primitives.
Opt-in integration tests exercise two clients through a real authenticated relay.
Use a dedicated test namespace and a trusted TLS certificate. Network and emulator
checks do **not** prove microphone/playback behavior on two physical devices;
validate that separately before release. See the [testing checklist](testing.md).

### Relay container

Build `docker build -f crates/walkie-voice/relay.Dockerfile -t walkie-relay:0.13.0 .`.
The repository includes `compose.voice.yaml`, an optional overlay that mounts the
same JWK into the API and relay. Set `WALKIE_MOQ_RELAY_URL` (for example
`https://relay.example:4443/family/voice`), `WALKIE_RELAY_BIND_IP` (LAN/VPN interface),
and optionally `WALKIE_RELAY_PORT` (default 4443). Then:

```sh
docker compose -f compose.yaml -f compose.voice.yaml up -d --build
```

Provision `tls/fullchain.pem`, `tls/privkey.pem`, and `secrets/relay.jwk` first;
see [server setup](server.md) for key generation. Mount TLS and JWK read-only,
readable by UID 10001. Keep containing host secret directories private; do not
commit credentials. Issue the certificate for the relay hostname before starting.
A domain-specific certificate directory mount preserves atomic certificate renewal;
never mount the entire reverse-proxy certificate store. The relay watches the
mounted directory for renewal changes. If using copied files, replace both files
on renewal and restart the relay; copying once is not a renewal solution.

An opt-in real-network test is available with `WALKIE_TEST_RELAY` and
`WALKIE_TEST_TOKEN`: `cargo test -p walkie-voice --test relay -- --ignored`.
Use a dedicated test namespace; its test token must authorize the broadcasts
`alice` and `bob`. The tests exchange PCM between two clients and reject an
invalid JWT. Never print test tokens into logs.

### File permissions for Compose

The API and relay run as different non-root users. The overlay adds a shared
supplementary host group to both. Set `WALKIE_SECRETS_GID=$(id -g)` in your shell
or `.env`, make `secrets/relay.jwk` and the TLS certificate/key group-readable
(`chmod 640`), and give their group traverse permission on the mounted TLS
directory (`chmod 750 tls`). Use `chgrp` to assign that same host group when
needed. Never make the private key world-readable. Secret and TLS paths are
excluded from git and Docker build contexts.

## Participants and speaking indicators

Voice rooms show circular initials avatars with server member names. Presence comes
from authenticated MoQ broadcast announcements, not the HTTP member list or a
join-grant request. The server grants an exact publish identity
`<member-id>-<16 random hex characters>`; clients resolve only that exact format
against the authenticated membership list. Separate devices appear separately.

An additional `walkie.presence.v1` track carries two bytes: version `1` followed
by `1` (muted) or `0` (unmuted). Its initial state is muted, and changes are
published even without audio. Old clients remain compatible; their mute state is
unknown, shown as “Connected”, never guessed as muted.

Speaking rings use PCM RMS activity above 350 (signed 16-bit scale), with a 400 ms
hold. This is sound activity, not speech recognition. A muted indicator suppresses
the ring. Participant state is in-memory only and cleared on departure, disconnect,
room change, sign-out, and grant rotation; generation checks reject stale callbacks.
Only people connected to the current room are shown, after joining it. Custom
photo uploads and a room preview before joining are not implemented.

## Experimental peer-to-peer transport

The opt-in [`p2p-poc` experiment](p2p-poc.md) exchanges the same audio/presence
tracks between two key-authenticated peers using iroh. It is a library/probe PoC,
not an Android option; the released app and default relay transport are unchanged.
