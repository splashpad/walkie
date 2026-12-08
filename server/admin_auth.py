"""Separate browser administrator credentials and bounded, revocable sessions."""
import hashlib
import hmac
import secrets
import threading
import time
from http.cookies import SimpleCookie, CookieError
from urllib.parse import urlsplit

COOKIE = '__Host-walkie_admin'
MAX_AGE = 8 * 60 * 60
IDLE_AGE = 30 * 60


class AuthError(Exception):
    def __init__(self, status, message):
        self.status, self.message = status, message


def password_hash(password):
    if len(password) < 12:
        raise ValueError('Use a password with at least 12 characters')
    salt = secrets.token_bytes(16)
    key = hashlib.scrypt(password.encode(), salt=salt, n=32768, r=8, p=1, maxmem=64*1024*1024)
    return 'scrypt$' + salt.hex() + '$' + key.hex()


class WebAuth:
    def __init__(self, encoded=None, origin=None):
        self.encoded, self.origin = encoded, origin
        self.sessions, self.attempts = {}, []
        self.lock = threading.RLock()
        if encoded:
            url = urlsplit(origin or '')
            if url.scheme != 'https' or not url.netloc or url.username or url.password or url.path or url.query or url.fragment:
                raise ValueError('WALKIE_PUBLIC_ORIGIN must be an exact HTTPS origin, without trailing slash')
            algorithm, salt, key = encoded.split('$')
            if algorithm != 'scrypt' or len(bytes.fromhex(salt)) != 16 or len(bytes.fromhex(key)) != 64:
                raise ValueError('Invalid WALKIE_WEB_PASSWORD_HASH')

    def require_origin(self, origin):
        if not self.encoded:
            raise AuthError(503, 'Web administration is not configured')
        if origin != self.origin:
            raise AuthError(403, 'Same-origin request required')

    def login(self, password, origin):
        self.require_origin(origin)
        with self.lock:
            now = time.monotonic()
            self.attempts = [t for t in self.attempts if t > now - 60]
            if len(self.attempts) >= 10:
                raise AuthError(429, 'Too many sign-in attempts. Wait one minute.')
            self.attempts.append(now)
            if not isinstance(password, str) or not 1 <= len(password) <= 256:
                raise AuthError(401, 'Incorrect password')
            _, salt, expected = self.encoded.split('$')
            actual = hashlib.scrypt(password.encode(), salt=bytes.fromhex(salt), n=32768, r=8, p=1, maxmem=64*1024*1024)
            if not hmac.compare_digest(actual, bytes.fromhex(expected)):
                raise AuthError(401, 'Incorrect password')
            self.sessions = {k: v for k, v in self.sessions.items() if v['expires'] > now and v['seen'] > now - IDLE_AGE}
            if len(self.sessions) >= 32:
                oldest = min(self.sessions, key=lambda k: self.sessions[k]['seen'])
                del self.sessions[oldest]
            token, csrf = secrets.token_urlsafe(32), secrets.token_urlsafe(32)
            self.sessions[hashlib.sha256(token.encode()).hexdigest()] = {'csrf': csrf, 'expires': now + MAX_AGE, 'seen': now}
            return token, csrf

    def session(self, cookie, csrf=None, origin=None, mutation=False, logout=False):
        with self.lock:
            jar = SimpleCookie()
            try:
                jar.load(cookie or '')
                token = jar[COOKIE].value
            except (KeyError, ValueError, CookieError):
                raise AuthError(401, 'Sign in to manage Walkie')
            key = hashlib.sha256(token.encode()).hexdigest()
            entry = self.sessions.get(key)
            now = time.monotonic()
            if not entry or entry['expires'] <= now or entry['seen'] <= now - IDLE_AGE:
                self.sessions.pop(key, None)
                raise AuthError(401, 'Your session expired. Sign in again.')
            if mutation:
                self.require_origin(origin)
                if not isinstance(csrf, str) or not hmac.compare_digest(entry['csrf'], csrf):
                    raise AuthError(403, 'Invalid request token; reload this page')
            entry['seen'] = now
            if logout:
                del self.sessions[key]
            return entry['csrf']


if __name__ == '__main__':
    import getpass
    print(password_hash(getpass.getpass('New web admin password: ')))
