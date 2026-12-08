import base64
import hashlib
import hmac
import json
import time
import os
import tempfile
import threading
import unittest
import urllib.error
import urllib.request

from walkie_server import Store, make_server, phrase_digest, INVITE_LIFETIME
from invite_words import WORDS

ADMIN = 'test-admin-token-with-at-least-32-characters'
INVITE = 'test-invite-single-use-1234'


class ServerTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.path = os.path.join(self.tmp.name, 'test.sqlite3')
        self.start()

    def start(self):
        self.store = Store(self.path, ADMIN, INVITE)
        self.server = make_server(self.store, port=0)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.url = 'http://127.0.0.1:%d' % self.server.server_port

    def stop(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()
        self.store.db.close()

    def tearDown(self):
        self.stop()
        self.tmp.cleanup()

    def request(self, path, data=None, token=None):
        headers = {'Content-Type': 'application/json'}
        if token:
            headers['Authorization'] = 'Bearer ' + token
        req = urllib.request.Request(self.url + path, data=None if data is None else json.dumps(data).encode(), headers=headers)
        try:
            response = urllib.request.urlopen(req, timeout=3)
        except urllib.error.HTTPError as e:
            response = e
        with response:
            return response.status, json.load(response)

    def join(self):
        code, joined = self.request('/api/join', {'invite': INVITE, 'name': 'Kid'})
        self.assertEqual(code, 200)
        return joined

    def test_auth_and_single_use_invite(self):
        self.assertEqual(self.request('/health')[0], 200)
        self.assertEqual(self.request('/api/state')[0], 401)
        self.assertEqual(self.request('/api/state', token='wrong')[0], 401)
        self.assertEqual(self.request('/api/join', {'invite': 'bad', 'name': 'Kid'})[0], 403)
        joined = self.join()
        self.assertEqual(self.request('/api/join', {'invite': INVITE, 'name': 'Other'})[0], 403)
        code, state = self.request('/api/state', token=joined['token'])
        self.assertEqual(code, 200)
        self.assertEqual(state['self'], joined['member'])
        self.assertEqual(len(state['channels']), 3)
        self.assertEqual(self.request('/api/admin/invites', {}, joined['token'])[0], 403)
        self.assertNotIn(joined['token'], str(self.store.db.execute('SELECT * FROM members').fetchall()))

    def test_revoke_and_parent_invites(self):
        joined = self.join()
        self.assertEqual(self.request('/api/admin/revoke', {'member_id': 'parent'}, ADMIN)[0], 400)
        self.assertEqual(self.request('/api/admin/revoke', {'member_id': joined['member']['id']}, ADMIN)[0], 200)
        self.assertEqual(self.request('/api/state', token=joined['token'])[0], 401)
        self.assertEqual(self.request('/api/messages', {'channel_id': 'general', 'body': 'no', 'client_id': 'x'}, joined['token'])[0], 401)
        _, result = self.request('/api/admin/invites', {}, ADMIN)
        self.assertEqual(self.request('/api/join', {'invite': result['invite'], 'name': 'Sibling'})[0], 200)

    def test_persistence_idempotency_and_conflict(self):
        joined = self.join()
        body = {'channel_id': 'general', 'body': 'Hello 👋', 'client_id': 'unique'}
        code, first = self.request('/api/messages', body, joined['token'])
        self.assertEqual(code, 200)
        self.assertEqual(self.request('/api/messages', body, joined['token'])[1], first)
        self.stop()
        self.start()
        self.assertEqual(self.request('/api/messages', body, joined['token'])[1], first)
        self.assertEqual(self.request('/api/join', {'invite': INVITE, 'name': 'Other'})[0], 403)
        code, state = self.request('/api/state', token=joined['token'])
        self.assertEqual(code, 200)
        self.assertEqual(state['messages'], [first])
        self.assertEqual(self.request('/api/messages', dict(body, body='Different'), joined['token'])[0], 409)
        self.assertEqual(self.request('/api/admin/delete-message', {'message_id': first['id']}, ADMIN)[0], 200)
        self.assertEqual(self.request('/api/state', token=ADMIN)[1]['messages'], [])
        self.assertEqual(self.request('/api/messages', body, joined['token'])[0], 410)

    def test_validation_and_bounded_history(self):
        self.assertEqual(self.request('/api/join', {'invite': INVITE, 'name': ' '})[0], 400)
        self.assertEqual(self.request('/api/join', {'invite': INVITE, 'name': 'x' * 33})[0], 400)
        joined = self.join()
        for channel, body in [('voice', 'hi'), ('unknown', 'hi'), ('general', ' '), ('general', 'x' * 2001)]:
            self.assertEqual(self.request('/api/messages', {'channel_id': channel, 'body': body, 'client_id': 'invalid'}, joined['token'])[0], 400)
        for index in range(105):
            self.assertEqual(self.request('/api/messages', {'channel_id': 'general', 'body': str(index), 'client_id': str(index)}, joined['token'])[0], 200)
        messages = self.request('/api/state', token=joined['token'])[1]['messages']
        self.assertEqual(len(messages), 100)
        self.assertEqual(messages[0]['body'], '5')
        self.assertEqual(messages[-1]['body'], '104')
        self.assertEqual(self.request('/api/messages', ['not', 'object'], ADMIN)[0], 400)

    def test_voice_grants_scoped_signed_and_revocation(self):
        joined = self.join()
        self.assertEqual(self.request('/api/voice/join', {'channel_id': 'voice'}, joined['token'])[0], 503)
        secret = b'moq-test-key-32-bytes-minimum-long'
        key = {'kty': 'oct', 'alg': 'HS256', 'kid': 'walkie', 'k': base64.urlsafe_b64encode(secret).rstrip(b'=').decode()}
        self.stop()
        self.store = Store(self.path, ADMIN, INVITE, 'https://relay.example/family/voice', key)
        self.server = make_server(self.store, port=0)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.url = 'http://127.0.0.1:%d' % self.server.server_port
        code, grant = self.request('/api/voice/join', {'channel_id': 'voice'}, joined['token'])
        self.assertEqual(code, 200)
        header, payload, signature = grant['token'].split('.')
        decode = lambda value: base64.urlsafe_b64decode(value + '=' * (-len(value) % 4))
        self.assertEqual(json.loads(decode(header)), {'alg': 'HS256', 'typ': 'JWT', 'kid': 'walkie'})
        claims = json.loads(decode(payload))
        self.assertEqual(claims['root'], 'family/voice')
        self.assertEqual(claims['put'], [grant['identity']])
        self.assertEqual(claims['get'], [''])
        self.assertEqual(claims['exp'] - claims['iat'], 300)
        self.assertLessEqual(abs(claims['iat'] - int(time.time())), 2)
        self.assertTrue(hmac.compare_digest(decode(signature), hmac.new(secret, (header + '.' + payload).encode(), hashlib.sha256).digest()))
        self.assertEqual(self.request('/api/voice/join', {'channel_id': 'other'}, joined['token'])[0], 400)
        self.request('/api/admin/revoke', {'member_id': joined['member']['id']}, ADMIN)
        self.assertEqual(self.request('/api/voice/join', {'channel_id': 'voice'}, joined['token'])[0], 401)

    def test_weak_credentials_rejected(self):
        with self.assertRaises(ValueError):
            Store(':memory:', 'short')
        with self.assertRaises(ValueError):
            Store(':memory:', ADMIN, 'short')

    def test_phrase_invites_normalize_and_remain_single_use(self):
        self.assertGreaterEqual(len(WORDS), 400)
        _, invite = self.request('/api/admin/invites', {}, ADMIN)
        words = invite['invite'].split('-')
        self.assertEqual(len(words), 4)
        self.assertTrue(all(word in WORDS for word in words))
        self.assertAlmostEqual(invite['expires_at'] - time.time(), INVITE_LIFETIME, delta=2)
        self.stop()
        self.start()
        human_input = '  ' + ' -  '.join(word.upper() for word in words) + '  '
        self.assertEqual(self.request('/api/join', {'invite': human_input, 'name': 'Sibling'})[0], 200)
        self.assertEqual(self.request('/api/join', {'invite': invite['invite'], 'name': 'Other'})[0], 403)
        self.assertEqual(self.request('/api/join', {'invite': INVITE.upper(), 'name': 'Other'})[0], 403)
        self.assertEqual(self.request('/api/join', {'invite': INVITE, 'name': 'Other'})[0], 200)

    def test_phrase_expiration(self):
        _, invite = self.request('/api/admin/invites', {}, ADMIN)
        with self.store.lock, self.store.db:
            self.store.db.execute('UPDATE invites SET expires_at=? WHERE hash=?', (int(time.time()) - 1, phrase_digest(invite['invite'])))
        self.assertEqual(self.request('/api/join', {'invite': invite['invite'], 'name': 'Kid'})[0], 403)
        self.assertEqual(self.store.db.execute('SELECT used FROM invites WHERE hash=?', (phrase_digest(invite['invite']),)).fetchone()[0], 0)

    def test_join_attempts_throttled_without_blocking_admin(self):
        for _ in range(30):
            self.assertEqual(self.request('/api/join', {'invite': 'wrong', 'name': 'Kid'})[0], 403)
        self.assertEqual(self.request('/api/join', {'invite': INVITE, 'name': 'Kid'})[0], 429)
        self.assertEqual(self.request('/api/state', token=ADMIN)[0], 200)
        self.assertEqual(self.request('/api/admin/invites', {}, ADMIN)[0], 200)
        self.store.join_attempts = [time.monotonic() - 61] * 30
        self.assertEqual(self.request('/api/join', {'invite': INVITE, 'name': 'Kid'})[0], 200)


if __name__ == '__main__':
    unittest.main()
