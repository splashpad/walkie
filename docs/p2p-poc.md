# Peer-to-peer MoQ proof of concept

**Experimental transport branch, not an Android feature or a production rollout.**
The released app continues to use its private relay over Tailscale. This opt-in
library and synthetic-audio probe answer a narrower question: can two Walkie
endpoints exchange the existing PCM and mute tracks directly over authenticated
QUIC without a MoQ media relay?

## What is implemented

- `walkie-voice --features p2p-poc`: an optional iroh backend using the existing
  pinned `moq-net 0.1.18` / `moq-native 0.18.0` protocol generation. The resolved
  iroh version is locked in `Cargo.lock`; production dependencies are not upgraded.
- Both endpoints publish and subscribe on one bidirectional peer connection.
  PCM remains mono 16 kHz, 320 samples per 20 ms, with the existing frame timestamp,
  clock-skew handling and mute-presence track. No media is forwarded for others.
- Fresh ephemeral endpoint keys. Each side explicitly authorizes the key in the
  other side's offer. iroh verifies key possession in the QUIC/TLS handshake;
  unknown keys are rejected **before** exposing a MoQ origin.
- Room matching before MoQ setup, deterministic dialer selection, bounded pairing
  deadlines, mute enforcement at the sender, five-minute maximum lifetime, and
  immediate transport teardown when the call owner is dropped.
- Actual selected-path reporting (`Direct`, `Relayed`, `Unknown`, `Closed`).
  Merely having a direct candidate does not count as using one.

```mermaid
flowchart LR
    A[Peer A: capture / PCM] <-->|MoQ over authenticated QUIC| B[Peer B: PCM / playback]
    A -. optional encrypted fallback .-> R[iroh relay]
    R -. optional encrypted fallback .-> B
    O[Trusted offer exchange: public keys + addresses] -.-> A
    O -.-> B
```

This is **real MoQ**, not raw UDP packets dressed up as MoQ. The bounded room
preface before the MoQ session is specific to this PoC; an arbitrary MoQ client or
the existing Walkie relay cannot connect to this listener.

## Network modes

| Mode | Behavior | What it proves |
| --- | --- | --- |
| `direct` | No iroh relay, no public address lookup/publication. Exchange explicit IP candidates. | Direct endpoint transport on loopback, LAN or a reachable tailnet. |
| `internet` | Explicitly enables n0's default rendezvous/relay service and NAT traversal; no public DNS address publication. Offers include relay routing information. | Connectivity may start or remain relayed. Inspect the selected path; never call a relayed result direct. |

A `Direct` path to a Tailscale address still might ride **Tailscale DERP**. This
probe only observes the iroh layer; it cannot prove the underlay has no relay.
Internet mode contacts third-party n0 infrastructure and exposes normal connection
metadata to it, but iroh's relay forwards encrypted peer traffic. It is not the
existing MoQ relay and cannot terminate the peer TLS session. Zero relay use is
not promised across arbitrary cellular networks, CGNAT or restrictive firewalls.

## Run a two-process probe

Build/test on a development machine, not the production server:

```sh
cargo test --locked -p walkie-voice --features p2p-poc
cargo build --locked -p walkie-voice --features p2p-poc --example p2p_probe
```

Two terminals on one machine (use fresh filenames; old offers are not overwritten):

```sh
# Terminal A
./target/debug/examples/p2p_probe direct 127.0.0.1:0 /tmp/alice.json /tmp/bob.json test-room
# Terminal B
./target/debug/examples/p2p_probe direct 127.0.0.1:0 /tmp/bob.json /tmp/alice.json test-room
```

For separate machines, bind to each machine's reachable LAN/tailnet IP instead of
loopback and exchange the generated public offer files through a **trusted**
channel. The process waits up to 120 seconds for its peer file. Transfer to a
temporary name then rename into place so the reader cannot see partial JSON.
Each process sends ten seconds of synthetic PCM and exits nonzero unless at least
450 matching frames return. A peer finishing slightly earlier is accepted only
after at least nine seconds and 450 received frames; early disconnects fail. It never captures a microphone or plays a speaker.

For a NAT experiment **without Tailscale**, use `internet 0.0.0.0:0`, exchange
fresh offers and read the path changes printed by the probe. Do not upload offers
to public issues: they contain endpoint identifiers and network addresses. Offer
files contain no private keys, but accepting an offer is the authorization step.
A successful probe over a relay is a valid connectivity result, not P2P proof.

## Authorization boundary and next steps

The PoC's manually approved peer-key pair is **not** Walkie's family-membership
system. Room strings are labels, not passwords. Do not connect real children or
production rooms through this harness. There is no server discovery API, Android
setting, APK, deployment, automatic relay fallback to Walkie's current relay, or
multi-party room mesh in this PR.

Before app integration:

1. Add authenticated, expiring rendezvous grants binding room + member + session
   + endpoint public key. Validate membership and room state at both peers; handle
   revocation and key rotation, not just expiry. Never trust a claimed display name.
2. Hook the transport into Android audio/lifecycle handling. Verify microphone
   permission, mute, background teardown and session refresh on physical phones.
3. Bound multi-peer fan-out, reconnects, jitter buffers and abusive authorized
   publishers. Current PCM costs ~256 kbit/s per recipient per speaker; a mesh
   multiplies upload and battery cost. Opus is a separate follow-up.
4. Exercise two real networks, cellular/Wi-Fi transitions and denied UDP; measure
   time-to-direct, sustained selected route, loss/latency and fallback behavior.
5. Decide how to operate rendezvous/relay infrastructure. No router port forwarding
   or public production endpoint is added by this PoC.

## Verification scope

Automated tests use real encrypted QUIC sockets with iroh relays disabled. They
exercise bidirectional PCM, initial and subsequent mute, key rejection with a
subsequent valid connection, cross-room rejection, expiry and call teardown.
The separate two-process probe exercises the runnable offer-file workflow.
Loopback results do **not** prove cross-household NAT traversal, physical audio,
Android background behavior or battery performance.

References: [MoQ transport](https://doc.moq.dev/concept/transport),
[iroh endpoint documentation](https://docs.rs/iroh/1.6.0/iroh/endpoint/index.html).
Upstream describes its iroh MoQ integration as experimental; this PoC does not
turn that into a production-readiness claim.

### Initial proof (2026-12-08)

On Linux with Rust 1.98.1: all nine feature-enabled voice tests passed; the five
existing voice tests also passed with the feature disabled. Four pre-existing
live-relay tests remained explicitly skipped (no production credentials used).
Two independent probe processes each received **490 matching PCM frames** over
10 seconds and reported **Direct**, with iroh relay support disabled. This is
loopback proof only; internet/NAT and physical-phone tests are still pending.

## Gates before making this the default architecture

Omarchy can run transport tests, emulators and builds. Two processes on Omarchy
share a network and cannot establish cross-household reliability. Keep the
released Tailscale/relay path while progressing through these gates:

1. **Transport baseline:** green native CI, explicit direct/relayed metrics,
   repeatable connect/disconnect, and failure when media stops early. Inject loss,
   delay and reconnects in a development-only network namespace; do not change the
   development host's global networking or production networking.
2. **Usable experimental APK:** authenticated server rendezvous binds the invited
   member and voice room to an ephemeral endpoint key. Provide an explicit P2P
   mode and route diagnostics; retain the working relay mode. Use a separate test
   install/data directory and test server so the stable family app is untouched.
   Build/sign on the development host. No migration or deployment is implied by
   this checklist.
3. **Physical two-phone matrix:** same Wi-Fi, different Wi-Fi networks, Wi-Fi vs
   cellular, then restrictive UDP requiring fallback. Record selected media path,
   join time, received frame rate, loss/jitter, perceived delay and reconnect time.
   A tailnet run proves reachability, not internet NAT traversal: separately test
   without tailnet media candidates before claiming independence from Tailscale.
4. **Lifecycle and security:** mute/unmute, leave/rejoin, screen lock/background,
   Wi-Fi/cellular handoff, expiry/renewal, revocation and archived rooms. Verify
   capture actually stops when required and neither revoked nor cross-room peers
   can obtain fresh grants or retain access beyond the documented revocation bound.
5. **Real family-size calls:** at least three phones, simultaneous speakers and a
   sustained 30-minute session. Measure CPU/battery, upload fan-out and audio gaps;
   confirm every peer pair's route. Two-peer success alone does not validate mesh.
6. **Promotion:** review the recorded results and remaining limits with the owner,
   then opt in a small group with a rollback switch. Make P2P the default only
   after the phone and network gates pass; retain authenticated fallback for
   networks that cannot sustain a direct connection.

The API remains the control plane for invites, membership, rooms and peer
coordination. Media becomes direct-first with encrypted fallback where necessary;
"P2P" is not a promise that no relay service will ever be needed.
