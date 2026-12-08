# Parent web administration

Open `/admin/` on your HTTPS server. The browser panel is a single-owner administration
surface: create, rename, order, archive and restore text/voice channels; create/revoke
single-use invitations; revoke member access; inspect/remove the latest 200 messages.
All current approved members share the active channels; there are no per-channel ACLs.
Archived channel IDs and history are retained. Channel types are immutable.

## Configure a separate parent password

Do not reuse an invitation or distribute the API admin token to browsers. Generate a
password hash interactively (the password is hidden, not passed on the command line):

```sh
python3 server/admin_auth.py
```

Save the returned hash in the server's private environment configuration and set the
**exact** external origin (no trailing slash). With Docker Compose `.env`, single-quote
the hash to preserve its literal `$` separators:

```dotenv
WALKIE_WEB_PASSWORD_HASH='scrypt$YOUR_SALT_HEX$YOUR_HASH_HEX'
WALKIE_PUBLIC_ORIGIN=https://walkie.example.com
```

The web password is distinct from `WALKIE_ADMIN_TOKEN`, which remains available to the
native parent app and API tools. If no web password is configured, web login fails closed.
Deploy behind trusted HTTPS; no browser HTTP fallback is provided. Open
`https://walkie.example.com/admin/`, replacing the hostname with your own. A private
network or VPN is recommended for a family deployment.

## Session and request protections

- Salted scrypt password hash (`N=32768`, `r=8`, `p=1`), constant-time comparison.
- Random 256-bit sessions, stored only as hashes in server memory; at most 32 active.
- `__Host-` cookie with Secure, HttpOnly, SameSite=Strict, Path=/, no Domain attribute.
- 30-minute idle and eight-hour absolute expiration. Logout invalidates the session;
  restarting the API invalidates all browser sessions.
- Login and all mutations require the configured Origin; authenticated mutations also
  require a session-specific CSRF token. Cookies cannot authenticate the native API.
- Ten login attempts per minute across the server. No trusting forwarded IP headers.
- No passwords, bearer tokens or sessions in browser localStorage, query strings or logs.
- Same-origin external JS/CSS, restrictive CSP, no inline scripts, frame embedding denied,
  no-store responses, and text-only rendering for user content.

This is password authentication, not MFA or SSO.
To rotate the password, replace its hash and recreate/restart the API. Store it in a
password manager. Recovery is through the self-hosted configuration, not email reset.

## Compatibility and voice boundaries

Existing member sessions, invitations and message IDs survive the additive SQLite
migration. Use a current client for custom channel discovery. The default voice room retains its legacy namespace.
Additional voice rooms receive separate sibling namespaces and scoped five-minute JWTs.
Archiving or revoking blocks new grants immediately; existing grants last up to five minutes.

Before upgrades, use SQLite's backup API, including WAL state—not just a copy of the main
`.sqlite3` file. Build on a development machine and deploy image-only on the runtime host.
