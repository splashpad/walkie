#!/usr/bin/env python3
"""Walkie family server. Python 3.11+, no third-party dependencies."""
import hashlib
import hmac
import ipaddress
import json
import os
import re
import secrets
import signal
import sqlite3
import threading
import time
from pathlib import Path
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from invite_words import WORDS
from relay_config import configured_relays
from admin_auth import WebAuth, AuthError, COOKIE, MAX_AGE

INVITE_LIFETIME = 48 * 60 * 60


def phrase_digest(value):
    words = re.split(r'[\s-]+', value.strip().lower())
    if len(words) != 4 or any(word not in WORDS for word in words):
        return None
    return digest('phrase:' + '-'.join(words))


def digest(value):
    return hashlib.sha256(value.encode()).hexdigest()


class ApiError(Exception):
    def __init__(self, status, message):
        self.status, self.message = status, message


class Store:
    def __init__(self, path, admin_token, invite=None):
        if len(admin_token) < 32:
            raise ValueError('WALKIE_ADMIN_TOKEN must contain at least 32 characters')
        if invite is not None and len(invite) < 16:
            raise ValueError('WALKIE_INVITE must contain at least 16 characters')
        self.admin_hash = digest(admin_token)
        self.lock = threading.RLock()
        self.join_attempts = []
        self.relays = configured_relays()
        self.p2p_relay_grants = {}
        self.p2p_sessions = {}  # Ephemeral signaling only; never media or persisted offers.
        self.db = sqlite3.connect(path, check_same_thread=False)
        self.db.row_factory = sqlite3.Row
        self.db.executescript('''
        PRAGMA journal_mode=WAL;
        CREATE TABLE IF NOT EXISTS members(id TEXT PRIMARY KEY,name TEXT NOT NULL,role TEXT NOT NULL,token_hash TEXT UNIQUE,revoked INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS invites(hash TEXT PRIMARY KEY,used INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS messages(id INTEGER PRIMARY KEY AUTOINCREMENT,channel_id TEXT NOT NULL,member_id TEXT NOT NULL,body TEXT NOT NULL,created_at INTEGER NOT NULL,client_id TEXT NOT NULL,UNIQUE(member_id,client_id));
        INSERT OR IGNORE INTO members(id,name,role) VALUES ('parent','Parent','admin');
        CREATE TABLE IF NOT EXISTS channels(id TEXT PRIMARY KEY,name TEXT NOT NULL,kind TEXT NOT NULL CHECK(kind IN ('text','voice')),position INTEGER NOT NULL,archived INTEGER NOT NULL DEFAULT 0);
        INSERT OR IGNORE INTO channels(id,name,kind,position) VALUES ('general','General','text',0),('gaming','Gaming','text',1),('voice','Voice','voice',2);
        ''')
        columns = {row['name'] for row in self.db.execute('PRAGMA table_info(messages)')}
        if 'deleted' not in columns:
            self.db.execute('ALTER TABLE messages ADD COLUMN deleted INTEGER NOT NULL DEFAULT 0')
        invite_columns = {row['name'] for row in self.db.execute('PRAGMA table_info(invites)')}
        if 'expires_at' not in invite_columns:
            self.db.execute('ALTER TABLE invites ADD COLUMN expires_at INTEGER')
        if 'created_at' not in invite_columns:
            self.db.execute('ALTER TABLE invites ADD COLUMN created_at INTEGER')
        if 'revoked' not in invite_columns:
            self.db.execute('ALTER TABLE invites ADD COLUMN revoked INTEGER NOT NULL DEFAULT 0')
        if invite:
            self.db.execute('INSERT OR IGNORE INTO invites(hash) VALUES (?)', (digest(invite),))
        self.db.commit()

    def auth(self, token):
        if not token or len(token) > 512:
            raise ApiError(401, 'Authentication required')
        if hmac.compare_digest(digest(token), self.admin_hash):
            return {'id': 'parent', 'name': 'Parent', 'role': 'admin'}
        row = self.db.execute('SELECT id,name,role FROM members WHERE token_hash=? AND revoked=0', (digest(token),)).fetchone()
        if row is None:
            raise ApiError(401, 'Invalid or revoked token')
        return dict(row)

    def message(self, row):
        return {k: row[k] for k in ('id', 'channel_id', 'member_id', 'name', 'body', 'created_at')}

    def dispatch(self, method, path, token, data):
        with self.lock:
            if method == 'POST' and path == '/api/join':
                # Global bound works behind reverse proxies without trusting spoofed IP headers.
                now = time.monotonic()
                self.join_attempts = [t for t in self.join_attempts if t > now - 60]
                if len(self.join_attempts) >= 30:
                    raise ApiError(429, 'Too many join attempts. Please wait one minute.')
                self.join_attempts.append(now)
            with self.db:
                return self._dispatch(method, path, token, data)

    def dispatch_web(self, method, path, data):
        # Only Handler's cookie+CSRF-authenticated admin route calls this method.
        with self.lock, self.db:
            return self._dispatch(method, path, '', data, web_admin=True)

    def channels(self, include_archived=False):
        return [dict(r) for r in self.db.execute('SELECT id,name,kind,position,archived FROM channels ' + ('' if include_archived else 'WHERE archived=0 ') + 'ORDER BY position,id')]

    def p2p_evict(self, now):
        members = {r['id'] for r in self.db.execute('SELECT id FROM members WHERE revoked=0')}
        channels = {r['id'] for r in self.db.execute("SELECT id FROM channels WHERE kind='voice' AND archived=0")}
        self.p2p_sessions = {key: value for key, value in self.p2p_sessions.items()
                             if value['expires_at'] > now and value['member_id'] in members
                             and value['room_id'] in channels}

        # A null session_id denotes a pending grant. Once joined, only the
        # bound session controls lifetime, even when the credential is rotated.
        self.p2p_relay_grants = {
            key: grant for key, grant in self.p2p_relay_grants.items()
            if grant['member_id'] in members and grant['room_id'] in channels
            and (grant['session_id'] in self.p2p_sessions if grant['session_id'] is not None
                 else grant['pending_until'] > now)
        }

    def relay_config(self, endpoint, member, room, now, session):
        expires = session['expires_at'] if session else now + 30
        if any(r['use_auth'] for r in self.relays):
            previous = self.p2p_relay_grants.get(endpoint)
            if not session and previous:
                expires = previous['pending_until']
            elif not session:
                pending = [g for g in self.p2p_relay_grants.values() if g['session_id'] is None]
                if len(pending) >= 256 or sum(g['member_id'] == member for g in pending) >= 4:
                    raise ApiError(429, 'Too many pending relay grants')
            token = secrets.token_urlsafe(32)
            self.p2p_relay_grants[endpoint] = dict(
                token_hash=digest(token), generation=secrets.token_hex(16),
                member_id=member, room_id=room, pending_until=expires if not session else None,
                session_id=session['session_id'] if session else None)
        relays = [dict(url=r['url'], quic_port=r['quic_port'],
                       **({'auth_token': token} if r['use_auth'] else {})) for r in self.relays]
        return dict(relays=relays, expires_at=expires)

    def relay_internal(self, method, path, data):
        with self.lock:
            self.p2p_evict(int(time.time()))
            if (method, path) == ('GET', '/internal/relay-active'):
                return {'generations': {key: grant['generation']
                                        for key, grant in self.p2p_relay_grants.items()}}
            if (method, path) == ('POST', '/internal/relay-auth'):
                endpoint, token = data.get('endpoint_id'), data.get('token')
                grant = self.p2p_relay_grants.get(endpoint) if isinstance(endpoint, str) else None
                if grant and isinstance(token, str) and hmac.compare_digest(grant['token_hash'], digest(token)):
                    return {'allow': True, 'generation': grant['generation']}
                return {'allow': False}
            raise ApiError(404, 'Not found')

    def candidates(self, data, capabilities, previous=None):
        previous = previous or {}
        relay = data.get('relay_url', previous.get('relay_url'))
        if relay is not None and relay not in [r['url'] for r in self.relays]:
            raise ApiError(400, 'Unlisted relay URL')
        allow_empty = relay is not None and 'iroh-relay-v1' in capabilities
        addresses = p2p_addresses(data.get('addresses', previous.get('addresses')), allow_empty)
        return dict(relay_url=relay, addresses=addresses, capabilities=capabilities)

    def p2p_snapshot(self, session, now):
        self.p2p_evict(now)
        names = {r['id']: r['name'] for r in self.db.execute('SELECT id,name FROM members WHERE revoked=0')}
        peers = []
        if session['addresses'] or session['relay_url'] is not None:
            for peer in self.p2p_sessions.values():
                if not peer['addresses'] and peer['relay_url'] is None:
                    continue
                if ((not peer['addresses'] and 'iroh-relay-v1' not in session['capabilities'])
                        or (not session['addresses'] and 'iroh-relay-v1' not in peer['capabilities'])):
                    continue
                if peer['room_id'] == session['room_id'] and peer['session_id'] != session['session_id']:
                    peers.append({**{key: peer[key] for key in ('session_id', 'identity', 'member_id', 'endpoint_id', 'expires_at')},
                                  'name': names[peer['member_id']], 'relay_url': peer['relay_url'], 'addresses': list(peer['addresses'])})
        return {**{key: session[key] for key in ('session_id', 'identity', 'room_id', 'expires_at')},
                'transport': 'p2p-direct', 'lease_seconds': 30, 'peers': peers}

    def p2p_dispatch(self, path, member, data):
        # Called only under Store.lock, after normal bearer authentication. Registering an
        # endpoint key here is not proof of possession; peers must verify it in QUIC.
        if not isinstance(data, dict):
            raise ApiError(400, 'JSON object required')
        now = int(time.time())
        if path in ('/api/voice/p2p/join', '/api/voice/p2p/relay-config'):
            channel_id = string(data, 'channel_id', 32)
            endpoint_id = data.get('endpoint_id')
            if not isinstance(endpoint_id, str) or not re.fullmatch(r'[0-9a-f]{64}', endpoint_id):
                raise ApiError(400, 'endpoint_id must be 64 lowercase hexadecimal characters')
            channel = self.db.execute("SELECT id FROM channels WHERE id=? AND kind='voice' AND archived=0", (channel_id,)).fetchone()
            if not channel:
                raise ApiError(400, 'Unknown voice channel')
            self.p2p_evict(now)
            session = next((s for s in self.p2p_sessions.values() if s['endpoint_id'] == endpoint_id), None)
            for owner in (session, self.p2p_relay_grants.get(endpoint_id)):
                if owner and (owner['member_id'] != member['id'] or owner['room_id'] != channel_id):
                    raise ApiError(409, 'Endpoint already registered')
            if path.endswith('/relay-config'):
                return self.relay_config(endpoint_id, member['id'], channel_id, now, session)
            capabilities = data.get('capabilities', [])
            if not isinstance(capabilities, list) or not all(isinstance(c, str) for c in capabilities):
                raise ApiError(400, 'Invalid capabilities')
            candidates = self.candidates(data, capabilities)
            if session:
                session.update(**candidates, expires_at=now + 30)
                return self.p2p_snapshot(session, now)
            sessions = list(self.p2p_sessions.values())
            if len(sessions) >= 128:
                raise ApiError(429, 'P2P session limit reached')
            if sum(s['member_id'] == member['id'] for s in sessions) >= 2:
                raise ApiError(429, 'Member P2P session limit reached (2)')
            if sum(s['room_id'] == channel_id for s in sessions) >= 4:
                raise ApiError(429, 'Room P2P session limit reached (4)')
            session = {'session_id': secrets.token_hex(16), 'identity': member['id'] + '-' + secrets.token_hex(8),
                       'member_id': member['id'], 'endpoint_id': endpoint_id, **candidates,
                       'room_id': channel_id, 'expires_at': now + 30}
            self.p2p_sessions[session['session_id']] = session
            if grant := self.p2p_relay_grants.get(endpoint_id):
                grant.update(session_id=session['session_id'], pending_until=None)
            return self.p2p_snapshot(session, now)
        session_id = data.get('session_id')
        if not isinstance(session_id, str) or not re.fullmatch(r'[0-9a-f]{32}', session_id):
            raise ApiError(400, 'session_id must be 32 lowercase hexadecimal characters')
        session = self.p2p_sessions.get(session_id)
        if session and session['member_id'] != member['id']:
            raise ApiError(403, 'Session belongs to another member')
        if path == '/api/voice/p2p/leave':
            self.p2p_sessions.pop(session_id, None)
            if session:
                self.p2p_relay_grants.pop(session['endpoint_id'], None)
            self.p2p_evict(now)
            return {'ok': True}
        # Inspect the owned session before eviction so an archived room gives a useful
        # terminal response. Already evicted sessions, like unknown IDs, return 404.
        channel = self.db.execute('SELECT archived,kind FROM channels WHERE id=?', (session['room_id'],)).fetchone() if session else None
        self.p2p_evict(now)
        if session and channel and channel['archived']:
            raise ApiError(410, 'Voice channel was archived')
        if session_id not in self.p2p_sessions:
            raise ApiError(404, 'P2P session not found or expired')
        withdraw = data.get('withdraw', False)
        if type(withdraw) is not bool:
            raise ApiError(400, 'Invalid withdraw flag')
        if withdraw:
            if data.get('addresses') not in (None, []) or data.get('relay_url') is not None:
                raise ApiError(400, 'Route withdrawal cannot advertise candidates')
            session.update(relay_url=None, addresses=[])
            return self.p2p_snapshot(session, now)
        session.update(**self.candidates(data, session['capabilities'], session), expires_at=now + 30)
        return self.p2p_snapshot(session, now)

    def _dispatch(self, method, path, token, data, web_admin=False):
        if method == 'GET' and path == '/health':
            return {'ok': True, 'service': 'walkie', 'api_version': 1}
        if method == 'POST' and path == '/api/join':
            invite = string(data, 'invite', 512)
            name = string(data, 'name', 32)
            # Legacy random codes remain exact/case-sensitive. Only phrase hashes normalize.
            row = self.db.execute('SELECT hash FROM invites WHERE hash IN (?,?) AND used=0 AND revoked=0 AND (expires_at IS NULL OR expires_at>?) LIMIT 1',
                                  (digest(invite), phrase_digest(invite), int(time.time()))).fetchone()
            updated = self.db.execute('UPDATE invites SET used=1 WHERE hash=? AND used=0', (row['hash'] if row else '',))
            if updated.rowcount != 1:
                raise ApiError(403, 'Invalid or used invitation')
            member_id, new_token = secrets.token_hex(12), secrets.token_urlsafe(32)
            self.db.execute('INSERT INTO members(id,name,role,token_hash) VALUES (?,?,?,?)', (member_id, name, 'member', digest(new_token)))
            return {'token': new_token, 'member': {'id': member_id, 'name': name, 'role': 'member'}}
        member = {'id': 'parent', 'name': 'Parent', 'role': 'admin'} if web_admin else self.auth(token)
        if method == 'POST' and path in ('/api/voice/p2p/join', '/api/voice/p2p/poll', '/api/voice/p2p/leave', '/api/voice/p2p/relay-config'):
            return self.p2p_dispatch(path, member, data)
        if method == 'GET' and path == '/api/state':
            messages = self.db.execute('SELECT m.*,u.name FROM messages m JOIN members u ON u.id=m.member_id JOIN channels c ON c.id=m.channel_id WHERE m.deleted=0 AND c.archived=0 ORDER BY m.id DESC LIMIT 100').fetchall()
            members = self.db.execute('SELECT id,name,role FROM members WHERE revoked=0 ORDER BY rowid').fetchall()
            return {'self': member, 'channels': self.channels(), 'members': [dict(x) for x in members], 'messages': [self.message(x) for x in reversed(messages)]}
        if method == 'POST' and path == '/api/messages':
            channel, body, client_id = string(data, 'channel_id', 32), string(data, 'body', 2000), string(data, 'client_id', 128)
            if not self.db.execute("SELECT id FROM channels WHERE id=? AND kind='text' AND archived=0", (channel,)).fetchone():
                raise ApiError(400, 'Unknown text channel')
            row = self.db.execute('SELECT m.*,u.name FROM messages m JOIN members u ON u.id=m.member_id WHERE m.member_id=? AND m.client_id=?', (member['id'], client_id)).fetchone()
            if row:
                if row['deleted']:
                    raise ApiError(410, 'Message was removed by parent')
                if row['body'] != body or row['channel_id'] != channel:
                    raise ApiError(409, 'client_id already used for another message')
                return self.message(row)
            cursor = self.db.execute('INSERT INTO messages(channel_id,member_id,body,created_at,client_id) VALUES (?,?,?,?,?)', (channel, member['id'], body, int(time.time()), client_id))
            row = self.db.execute('SELECT m.*,u.name FROM messages m JOIN members u ON u.id=m.member_id WHERE m.id=?', (cursor.lastrowid,)).fetchone()
            return self.message(row)
        if path.startswith('/api/admin/'):
            if member['role'] != 'admin':
                raise ApiError(403, 'Parent access required')
            if method == 'GET' and path == '/api/admin/state':
                messages = self.db.execute('SELECT m.*,u.name FROM messages m JOIN members u ON u.id=m.member_id WHERE m.deleted=0 ORDER BY m.id DESC LIMIT 200').fetchall()
                invites = [dict(r) for r in self.db.execute('SELECT rowid AS id,used,revoked,expires_at,created_at FROM invites ORDER BY rowid DESC LIMIT 100')]
                return {'channels': self.channels(True), 'members': [dict(r) for r in self.db.execute('SELECT id,name,role,revoked FROM members ORDER BY rowid')],
                        'invites': invites, 'messages': [self.message(r) for r in reversed(messages)], 'voice_configured': True}
            if method == 'POST' and path == '/api/admin/channels/create':
                name = string(data, 'name', 32)
                kind = data.get('kind')
                if kind not in ('text', 'voice'):
                    raise ApiError(400, 'Choose text or voice')
                if self.db.execute('SELECT count(*) FROM channels').fetchone()[0] >= 100:
                    raise ApiError(400, 'Channel limit reached (100 including archived)')
                channel_id = 'c_' + secrets.token_hex(8)
                position = self.db.execute('SELECT coalesce(max(position),-1)+1 FROM channels').fetchone()[0]
                self.db.execute('INSERT INTO channels(id,name,kind,position) VALUES (?,?,?,?)', (channel_id, name, kind, position))
                return {'id': channel_id, 'name': name, 'kind': kind, 'position': position, 'archived': 0}
            if method == 'POST' and path == '/api/admin/channels/update':
                channel_id = string(data, 'id', 32)
                row = self.db.execute('SELECT * FROM channels WHERE id=?', (channel_id,)).fetchone()
                if not row:
                    raise ApiError(404, 'Channel not found')
                name = string(data, 'name', 32) if 'name' in data else row['name']
                position = data.get('position', row['position'])
                archived = data.get('archived', bool(row['archived']))
                if type(position) is not int or not 0 <= position <= 10000 or type(archived) is not bool:
                    raise ApiError(400, 'Invalid channel order or archive state')
                if 'kind' in data and data['kind'] != row['kind']:
                    raise ApiError(400, 'A channel cannot change between text and voice')
                if row['archived'] and not archived:
                    # A quick restore must never resurrect a previous call.
                    self.p2p_evict(int(time.time()))
                self.db.execute('UPDATE channels SET name=?,position=?,archived=? WHERE id=?', (name, position, int(archived), channel_id))
                return {'ok': True}
            if method == 'POST' and path == '/api/admin/revoke-invite':
                invite_id = data.get('id')
                if type(invite_id) is not int:
                    raise ApiError(400, 'Invalid invitation ID')
                if self.db.execute('UPDATE invites SET revoked=1 WHERE rowid=?', (invite_id,)).rowcount != 1:
                    raise ApiError(404, 'Invitation not found')
                return {'ok': True}
            if method == 'POST' and path == '/api/admin/invites':
                expires_at = int(time.time()) + INVITE_LIFETIME
                for _ in range(10):
                    invite = '-'.join(secrets.choice(WORDS) for _ in range(4))
                    inserted = self.db.execute('INSERT OR IGNORE INTO invites(hash,expires_at,created_at) VALUES (?,?,?)', (phrase_digest(invite), expires_at, int(time.time())))
                    if inserted.rowcount:
                        return {'invite': invite, 'expires_at': expires_at}
                raise ApiError(503, 'Could not create invitation; please retry')
            if method == 'POST' and path == '/api/admin/revoke':
                member_id = string(data, 'member_id', 128)
                if member_id == 'parent':
                    raise ApiError(400, 'Cannot revoke parent; rotate the admin token instead')
                changed = self.db.execute('UPDATE members SET revoked=1 WHERE id=?', (member_id,))
                if changed.rowcount != 1:
                    raise ApiError(404, 'Member not found')
                return {'ok': True}
            if method == 'POST' and path == '/api/admin/delete-message':
                message_id = data.get('message_id')
                if type(message_id) is not int:
                    raise ApiError(400, 'message_id must be an integer')
                self.db.execute("UPDATE messages SET deleted=1,body='' WHERE id=?", (message_id,))
                return {'ok': True}
        raise ApiError(404, 'Not found')


def p2p_addresses(values, allow_empty=False):
    """Numeric socket addresses only: no DNS, wildcards, scopes, or multicast."""
    if not isinstance(values, list) or not (0 if allow_empty else 1) <= len(values) <= 8:
        raise ApiError(400, 'Invalid number of P2P addresses')
    result = []
    for value in values:
        if not isinstance(value, str) or len(value) > 64:
            raise ApiError(400, 'Invalid P2P address')
        match = re.fullmatch(r'\[([0-9a-fA-F:.]+)\]:([0-9]{1,5})|([0-9.]+):([0-9]{1,5})', value)
        if not match:
            raise ApiError(400, 'Use numeric IP:port addresses (brackets for IPv6)')
        host, port = (match[1], match[2]) if match[1] else (match[3], match[4])
        try:
            address = ipaddress.ip_address(host)
        except ValueError:
            raise ApiError(400, 'Invalid P2P IP address')
        if (address.version == 6) != bool(match[1]):
            raise ApiError(400, 'Use brackets only for IPv6 addresses')
        if (getattr(address, 'ipv4_mapped', None) or address.is_link_local or address.is_multicast
                or address.is_unspecified or str(address) == '255.255.255.255' or not 1 <= int(port) <= 65535):
            raise ApiError(400, 'P2P address must be unicast with a nonzero port')
        canonical = f'[{address}]:{int(port)}' if address.version == 6 else f'{address}:{int(port)}'
        if canonical not in result:
            result.append(canonical)
    return result


def string(data, key, maximum):
    value = data.get(key)
    if not isinstance(value, str) or not value.strip() or len(value) > maximum:
        raise ApiError(400, f'{key} must be nonblank text, at most {maximum} characters')
    return value.strip()


class Handler(BaseHTTPRequestHandler):
    server_version = 'Walkie'

    def setup(self):
        super().setup()
        self.connection.settimeout(10)

    def log_message(self, format, *args):
        pass  # Never log tokens, invitation codes, bodies, or request paths.

    def do_GET(self):
        assets = {'/admin': ('index.html', 'text/html'), '/admin/': ('index.html', 'text/html'),
                  '/admin/app.js': ('app.js', 'text/javascript'), '/admin/style.css': ('style.css', 'text/css')}
        if self.path == '/':
            self.respond(303, b'', 'text/plain', {'Location': '/admin/'})
            return
        if self.path in assets:
            filename, mime = assets[self.path]
            self.respond(200, (Path(__file__).parent / 'web' / filename).read_bytes(), mime)
            return
        self.handle_api('GET')

    def do_POST(self):
        self.handle_api('POST')

    def handle_api(self, method):
        status = 200
        headers = {}
        try:
            data = {}
            internal = self.path.startswith('/internal/')
            if internal:
                secret = os.getenv('WALKIE_INTERNAL_SECRET', '')
                provided = self.headers.get('X-Walkie-Internal-Secret', '')
                if (not secret or not ipaddress.ip_address(self.client_address[0]).is_loopback
                        or not hmac.compare_digest(provided.encode(), secret.encode())):
                    raise ApiError(404, 'Not found')
            if self.headers.get('Transfer-Encoding'):
                raise ApiError(400, 'Transfer-Encoding not supported')
            if method == 'POST':
                try:
                    length = int(self.headers.get('Content-Length', '0'))
                except ValueError:
                    raise ApiError(400, 'Invalid Content-Length')
                if not 0 < length <= 16384:
                    raise ApiError(413, 'JSON body required, maximum 16384 bytes')
                if self.headers.get_content_type() != 'application/json':
                    raise ApiError(415, 'Use application/json')
                try:
                    data = json.loads(self.rfile.read(length))
                except (ValueError, UnicodeError):
                    raise ApiError(400, 'Invalid JSON')
                if not isinstance(data, dict):
                    raise ApiError(400, 'JSON object required')
            authorization = self.headers.get('Authorization', '')
            token = authorization[7:] if authorization.startswith('Bearer ') else ''
            if internal:
                result = self.server.store.relay_internal(method, self.path, data)
            elif self.path.startswith('/admin/api/'):
                auth = self.server.web_auth
                if self.path == '/admin/api/login' and method == 'POST':
                    cookie, csrf = auth.login(data.get('password'), self.headers.get('Origin'))
                    headers['Set-Cookie'] = f'{COOKIE}={cookie}; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age={MAX_AGE}'
                    result = {'csrf': csrf}
                else:
                    csrf = auth.session(self.headers.get('Cookie'), self.headers.get('X-CSRF-Token'), self.headers.get('Origin'),
                                        mutation=method != 'GET', logout=self.path == '/admin/api/logout' and method == 'POST')
                    if self.path == '/admin/api/session' and method == 'GET':
                        result = {'csrf': csrf}
                    elif self.path == '/admin/api/logout' and method == 'POST':
                        headers['Set-Cookie'] = f'{COOKIE}=; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=0'
                        result = {'ok': True}
                    else:
                        result = self.server.store.dispatch_web(method, self.path.replace('/admin/api/', '/api/admin/', 1), data)
            else:
                result = self.server.store.dispatch(method, self.path, token, data)
        except (ApiError, AuthError) as e:
            status, result = e.status, {'error': e.message}
        except (TimeoutError, ConnectionError):
            return
        except Exception:
            status, result = 500, {'error': 'Internal server error'}
        payload = json.dumps(result, ensure_ascii=False).encode()
        if status == 429:
            headers['Retry-After'] = '60'
        self.respond(status, payload, 'application/json', headers)

    def respond(self, status, payload, mime, headers=None):
        self.send_response(status)
        self.send_header('Content-Type', mime + '; charset=utf-8')
        self.send_header('Content-Length', str(len(payload)))
        self.send_header('Cache-Control', 'no-store')
        self.send_header('Referrer-Policy', 'no-referrer')
        self.send_header('X-Frame-Options', 'DENY')
        self.send_header('Content-Security-Policy', "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'")
        for name, value in (headers or {}).items():
            self.send_header(name, value)
        self.send_header('X-Content-Type-Options', 'nosniff')
        self.send_header('Connection', 'close')
        self.end_headers()
        try:
            self.wfile.write(payload)
        except (ConnectionError, TimeoutError):
            pass
        self.close_connection = True


def make_server(store, host='127.0.0.1', port=8787, web_auth=None):
    server = ThreadingHTTPServer((host, port), Handler)
    server.store = store
    server.web_auth = web_auth or WebAuth()
    return server


def main():
    path = os.environ.get('WALKIE_DB', 'walkie.sqlite3')
    store = Store(path, os.environ.get('WALKIE_ADMIN_TOKEN', ''), os.environ.get('WALKIE_INVITE'))
    web_auth = WebAuth(os.environ.get('WALKIE_WEB_PASSWORD_HASH'), os.environ.get('WALKIE_PUBLIC_ORIGIN'))
    server = make_server(store, os.environ.get('WALKIE_HOST', '127.0.0.1'), int(os.environ.get('WALKIE_PORT', '8787')), web_auth)
    # server_close joins request threads before the database closes.
    server.daemon_threads = False
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    try:
        if os.environ.get('WALKIE_READY_PIPE') == '1':
            print('READY', flush=True)
        else:
            print('Walkie family API started; credentials and request logging disabled.', flush=True)
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
        store.db.close()


if __name__ == '__main__':
    main()
