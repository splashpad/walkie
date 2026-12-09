# Walkie architecture

> **P2P default:** normal client/APK builds now use direct peer voice; see
> [P2P architecture and acceptance](p2p-poc.md). Relay grants, relay-specific
> audience limits and five-minute relay revocation windows below apply only to
> explicitly selected legacy builds. Phone and cross-network acceptance is pending.

Walkie is an independent implementation inspired by [Flectar Mail](https://github.com/flectar/mail)'s native architecture: a Rust application core, declarative Slint presentation, explicit Android platform integration, and local data available before a network refresh. No Flectar application source, UI, branding, patched dependencies, or email renderer is copied. Gradle's standard wrapper is included for reproducible packaging.

## Layers

- `crates/walkie-client`: Slint UI + background API worker. Android `NativeActivity` loads a Rust cdylib. Session and bounded chat cache are stored in app-private files; backup is disabled. Network calls do not run on the UI thread. Outgoing requests use idempotency keys, not optimistic pretend-success.
- `android/.../WalkieActivity.java`: native microphone/speaker, runtime permission, bounded per-peer PCM mixer, OS echo canceller where available. No WebView. Voice stops when the app is backgrounded.
- `crates/walkie-voice`: actual [MoQ](https://moq.dev/) publish/subscribe over TLS-verified QUIC/WebTransport. Short-lived room-scoped JWTs; 16kHz mono PCM, 20ms groups. Uncompressed PCM is deliberately simple for the first interoperability milestone; Opus and background calling are follow-ups.
- `server/`: independent self-hosted Python/SQLite service. Server-authoritative membership and persistent chat, single-use invitations, parent moderation, scoped voice grant issuance. The client caches only the latest 100 messages returned by the server. The database retains older history; pagination is not implemented.
- `moq-relay` pinned to the version verified with the client (see voice docs): authenticated live transport. This is not the message database and is not an anonymous public relay.

## Behavior and limitations

### Server-managed channels and browser administration

The API persists channel IDs, names, immutable text/voice types, display order, and
archive state. `/api/state` supplies active channels; the client caches that list and
renders a scrollable channel bar. Rename/reorder operations do not change channel IDs.
Archiving hides channels and their messages from ordinary state without destroying history.
The selected channel falls back to the next available one; no channels produces an empty
state. Switching rooms or losing an active room stops the client's audio capture.

The default voice room keeps its original namespace for compatibility. New rooms use
separate sibling namespaces with room-scoped five-minute JWTs; a default-room grant
cannot access them. All approved members share active channels; per-channel ACLs are
not implemented. Old APKs retain their fixed tabs until upgraded.

The `/admin/` browser UI uses a separate password and short-lived, server-tracked cookie
sessions. All mutations require Origin validation and a session CSRF token. It manages
channels, member revocation, invitation creation/revocation, and recent message removal.
See [admin security and setup](admin.md). The native bearer-token API remains separate;
browser cookies do not authenticate native endpoints.

### Other limits

No end-to-end encryption against the server operator, no attachment scanning, no App Store release, no background voice service, no push notifications, no camera/screenshare, no DMs, no online-presence indicator (the count is members, not online users). General, Gaming and Voice are seeded defaults, not fixed limits. Reactions, full message search and device recovery are future work. Voice uses the configured family namespace and short-lived grants; member revocation prevents new grants immediately, while existing voice grants can last up to five minutes.

Text transport is HTTPS. Voice needs a separately reachable UDP port with a trusted TLS certificate; plain Caddy HTTP reverse proxying does not supply QUIC relay transport. The distributed APK contains no server admin token, signing key or child identity. No server is preselected: enter your own HTTPS server address during onboarding.
