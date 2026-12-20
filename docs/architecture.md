# Walkie architecture

Walkie is an independent implementation inspired by [Flectar Mail](https://github.com/flectar/mail)'s native architecture: a Rust application core, declarative Slint presentation, explicit Android platform integration, and local data available before a network refresh. No Flectar application source, UI, branding, patched dependencies, or email renderer is copied. Gradle's standard wrapper is included for reproducible packaging.

## Layers

- `crates/walkie-client`: Slint UI + background API worker. Android `NativeActivity` loads a Rust cdylib. Session and bounded chat cache are stored in app-private files; backup is disabled. Network calls do not run on the UI thread. Outgoing requests use idempotency keys, not optimistic pretend-success.
- `android/.../WalkieActivity.java`: native microphone/speaker, runtime permission, bounded per-peer PCM mixer, OS echo canceller where available. No WebView. Voice stops when the app is backgrounded.
- `crates/walkie-voice`: actual [MoQ](https://moq.dev/) publish/subscribe over peer-authenticated QUIC on IPv4 and IPv6. Short-lived peer membership; 16kHz mono PCM, 20ms groups. Uncompressed PCM is deliberately simple for the first interoperability milestone; Opus and background calling are follow-ups.
- `crates/walkie-relay` runs the HTTP/1 gateway and embedded iroh relay. It supervises Python in Docker and checks endpoint-bound credentials over loopback. Only this crate and host-side tests enable the iroh server feature.
- `server/`: independent self-hosted Python/SQLite service. Server-authoritative membership and persistent chat, single-use invitations, parent moderation, expiring peer discovery. The client caches only the latest 100 messages returned by the server. The database retains older history; pagination is not implemented.

## Behavior and limitations

### Server-managed channels and browser administration

The API persists channel IDs, names, immutable text/voice types, display order, and
archive state. `/api/state` supplies active channels; the client caches that list and
renders a scrollable channel bar. Rename/reorder operations do not change channel IDs.
Archiving hides channels and their messages from ordinary state without destroying history.
The selected channel falls back to the next available one; no channels produces an empty
state. Switching rooms or losing an active room stops the client's audio capture.

Each voice room has an isolated peer roster. All approved members share active
channels; per-channel ACLs are not implemented. Peers verify keys and room IDs
before exchanging media. The relay forwards encrypted packets without joining the MoQ session or mixing audio.

The `/admin/` browser UI uses a separate password and short-lived, server-tracked cookie
sessions. All mutations require Origin validation and a session CSRF token. It manages
channels, member revocation, invitation creation/revocation, and recent message removal.
See [admin security and setup](admin.md). The native bearer-token API remains separate;
browser cookies do not authenticate native endpoints.

### Other limits

The server stores chat in plaintext and binds member identities to ephemeral
endpoint keys. Voice is end-to-end encrypted between those authenticated peers.
There is no independent verification of the server's identity assignments.
Walkie has no background calling, push notifications, camera or DMs.

Direct IPv4/IPv6 paths can switch to the authenticated relay at `/iroh/`.
The HTTPS proxy or tunnel can see connection metadata and the relay sees endpoint
IDs, packet sizes and timing. Neither needs the peers' audio encryption keys.
The edge needs no public UDP port. Android coalesces default network changes
and wakes the native room controller to refresh routes and signaling.

Each two-second poll renews a 30-second lease. Transient signaling failures
suspend media until a valid roster arrives within the original lease. Invalid
snapshots or denied access terminate the room. See [voice](voice.md).

The APK contains no server admin token or child identity. Enter your own HTTPS
server address during onboarding. Physical-phone validation remains pending.
