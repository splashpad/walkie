# Walkie

**Your people. Your place.** A small, native, invite-only hangout for family and friends.

Walkie for Android includes server-managed text and voice channels, four-word invites, live voice avatars/speaking indicators, and an authenticated parent web dashboard. Self-host chat, signaling and an authenticated voice relay on one HTTPS origin. No public signup, discovery feed or stranger DMs.

## Screenshots

<table align="center">
  <tr>
    <td align="center"><img src="docs/screenshots/onboarding.png" width="240" alt="Walkie sign-in with server, nickname and invite code"></td>
    <td align="center"><img src="docs/screenshots/chat.png" width="240" alt="Chat with swipeable channel tabs and no scrollbar"></td>
    <td align="center"><img src="docs/screenshots/voice.png" width="240" alt="Voice participants with initials avatars and mute state"></td>
  </tr>
</table>

Actual Android emulator captures, not mockups, from the latest app with hidden
channel scrollbars. Chat and voice use an isolated test server and synthetic content.
The people count is registered members, **not online presence**.

## Native, not a website in a window

Rust + Slint, inspired by [Flectar Mail's client architecture](https://github.com/flectar/mail). Android microphone/speaker access uses the platform APIs; live voice uses [Media over QUIC](https://moq.dev/). Chat history lives in SQLite on your own server, with an app-private local cache on the client.

- [Architecture and current limitations](docs/architecture.md)
- [Self-hosting](docs/server.md)
- [Secure parent web dashboard](docs/admin.md)
- [Peer voice](docs/voice.md)
- [Build an Android APK](docs/build.md)
- [Testing](docs/testing.md) and [release checklist](docs/releasing.md)

## Architecture

```mermaid
flowchart LR
    subgraph Android[Native Android app]
        UI[Slint interface] <--> Core[Rust state and API worker]
        Core <--> Cache[App-private session, history and pending send]
        Core --> Voice[Rust MoQ client]
        Audio[Android microphone and speaker] <--> Voice
    end
    Core <-->|HTTPS chat, membership and invitations| Proxy[HTTPS reverse proxy]
    Voice <-->|HTTPS signaling and relay grants| Proxy
    Proxy <-->|HTTP| Edge[Rust walkie-relay gateway]
    Edge <-->|Loopback API and relay authorization| API[Python API]
    API <--> DB[(SQLite)]
    Voice <-->|Preferred direct QUIC / MoQ| Other[Other approved clients]
    Voice <-->|Encrypted fallback over WSS| Proxy
    Other <-->|Encrypted fallback over WSS| Proxy
    Proxy <-->|WebSocket upgrade| Edge
    Edge <--> Relay[Embedded iroh relay]
```

| Component | Responsibility |
| --- | --- |
| Rust + Slint client | Native UI, background API work, session/cache files and durable retry IDs. No WebView. |
| Android platform bridge | Microphone permission, capture, speaker playback and audio mixing through JNI. |
| Rust walkie-relay gateway | Proxies HTTP to the loopback API, authenticates relay connections and disconnects revoked grants. |
| Python + SQLite API | Authoritative membership, invitations, channel validation, stored chat, moderation and peer discovery. No third-party Python dependencies. |
| Peer voice mesh | Up to four sessions per room. Dual-stack direct paths with automatic fallback through the self-hosted iroh relay. |
| HTTPS proxy / Cloudflare Tunnel | Carries API requests and encrypted relay traffic over WebSockets. |

**Text flow:** the app posts messages over HTTPS and polls state approximately every
two seconds. The server returns the latest 100 messages; the app caches them locally.
Pending sends keep their idempotency key across retries/restarts to avoid duplicate messages.

**Voice flow:** authenticated HTTPS discovery provides short-lived peer membership.
Each pair exchanges end-to-end encrypted MoQ audio over peer-authenticated QUIC.
In Walkie 1.3.2 for Android (code 13), join with the app open. The microphone
starts muted.
Switching apps or locking the screen keeps the room and your current mic setting.
Use the ongoing notification to return, mute, unmute or leave. If notifications
are disabled, reopen Walkie to use those controls. Swiping away the task ends voice.
Audio uses 16 kHz mono PCM in 20 ms frames. Membership renews without reconnecting or changing the microphone state.
The server supplies peer identities. The relay sees endpoint IDs, timing and
traffic volume while audio remains encrypted between peers.
Cross-network phone acceptance remains pending; see [P2P status](docs/voice.md).

### Who controls channels?

The **server is authoritative**. Channels are persisted in SQLite and returned by
`/api/state`; the app renders that list in a horizontally scrollable channel bar.

- Parents create text or voice channels, rename them, set display order, and archive or
  restore them at **`/admin/`**. Names can change without changing IDs or losing history.
- Connected apps pick up changes on their next state refresh. If the selected room is
  archived, the app switches to an available channel; an empty server shows a waiting screen.
- Switching channels stops any active voice capture. Each voice channel gets its own
  isolated peer roster. Archived channels cannot accept new messages or peer registrations.
- All approved members currently share all active channels. Per-channel permissions are
  not implemented.

### Parent web dashboard

Open `/admin/` on your server. Manage channels, member access, invitations, and recent
messages from a responsive browser UI. It uses a **separate parent password**, salted
scrypt hashing, Secure/HttpOnly/SameSite cookies, expiring sessions, CSRF protection,
exact-origin checks and login throttling. No admin credential is bundled in the app or
stored in browser localStorage. Configure the password and HTTPS origin using the
[parent administration guide](docs/admin.md); login fails closed if unconfigured.

<details>
<summary>See the web dashboard (isolated test data)</summary>

![Walkie parent dashboard with editable channels](docs/screenshots/admin.png)

</details>

## Quick server start

Generate independent random secrets and keep them outside git:

```sh
export WALKIE_ADMIN_TOKEN="$(python3 -c 'import secrets; print(secrets.token_urlsafe(32))')"
export WALKIE_INVITE="$(python3 -c 'import secrets; print(secrets.token_urlsafe(24))')"
docker compose up -d --build
```

Compose publishes the gateway on loopback. Set `WALKIE_PUBLIC_ORIGIN` to
your HTTPS origin before starting Compose for URL-bound V3 authentication.
Forward HTTPS and WebSocket upgrades under `/iroh/` to the same listener.
See [server setup](docs/server.md) for standalone Python and upgrade instructions.

## First login

Enter your HTTPS server, a nickname, and a single-use invite. The server owner can instead paste their admin token in the invite field to open the parent account. Parent controls live under the top-right menu. Never share the admin token with a child.

New parent-generated invitations use four familiar words. Spaces, hyphens and
capitalization are interchangeable; phrases are single-use and expire after 48 hours.
Existing random codes remain valid under their original rules. Enrollment is rate-limited.
The random `WALKIE_INVITE` above is the bootstrap invite; parent-generated codes
use the phrase format automatically, without requiring an APK update.

Walkie is not a replacement for parental judgment. **A live mic stays live when you switch apps or lock the phone.** Mute or leave before a private conversation. Use headphones while testing. Transport encryption is not end-to-end encryption against a compromised identity-discovery server.

## Development

```sh
python3 -m unittest discover -s server -v
cargo test -p walkie-voice
cargo test -p walkie-client
```

GPL-3.0-only. Third-party dependencies retain their own licenses. Android SDK/NDK are build prerequisites, not bundled source.
