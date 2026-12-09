# Walkie architecture

Walkie is an independent implementation inspired by [Flectar Mail](https://github.com/flectar/mail)'s native architecture: a Rust application core, declarative Slint presentation, explicit Android platform integration, and local data available before a network refresh. No Flectar application source, UI, branding, patched dependencies, or email renderer is copied. Gradle's standard wrapper is included for reproducible packaging.

## Layers

- `crates/walkie-client`: Slint UI + background API worker. Android `NativeActivity` loads a Rust cdylib. Session and bounded chat cache are stored in app-private files; backup is disabled. Network calls do not run on the UI thread. Outgoing requests use idempotency keys, not optimistic pretend-success.
- `android/.../WalkieActivity.java`: native microphone/speaker, runtime permission, bounded per-peer PCM mixer, OS echo canceller where available. No WebView. Voice stops when the app is backgrounded.
- `crates/walkie-voice`: actual [MoQ](https://moq.dev/) publish/subscribe over authenticated direct QUIC. Short-lived peer membership; 16kHz mono PCM, 20ms groups. Uncompressed PCM is deliberately simple for the first interoperability milestone; Opus and background calling are follow-ups.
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
before exchanging media. There is no media server or alternate relay architecture.

The `/admin/` browser UI uses a separate password and short-lived, server-tracked cookie
sessions. All mutations require Origin validation and a session CSRF token. It manages
channels, member revocation, invitation creation/revocation, and recent message removal.
See [admin security and setup](admin.md). The native bearer-token API remains separate;
browser cookies do not authenticate native endpoints.

### Other limits

No end-to-end encryption against the server operator, no attachment scanning, no App Store release, no background voice service, no push notifications, no camera/screenshare, no DMs, no online-presence indicator (the count is members, not online users). General, Gaming and Voice are seeded defaults, not fixed limits. Reactions, full message search and device recovery are future work. Voice uses authenticated ephemeral peer rosters. Revocation is checked on every
poll (two-second interval, four-second HTTP timeout); failure closes the room.
Crashed clients can retain a presence slot until the 30-second lease expires.

Chat and peer signaling use HTTPS, including through Cloudflare Tunnel. Media
uses authenticated QUIC directly between clients and never passes through that
tunnel. No server media UDP port or media signing key is needed. Peers must be
reachable; direct connectivity across arbitrary NATs is not established by HTTPS
success. The server is trusted to bind peer keys to members, so this is not an
independently verified end-to-end identity system. See [voice](voice.md).

The APK contains no server admin token or child identity. Enter your own HTTPS
server address during onboarding. Physical-phone validation remains pending.
