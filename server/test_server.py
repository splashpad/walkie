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

    def test_internal_auth_is_private_and_endpoint_bound(self):
        from unittest.mock import patch
        def internal(path, data=None, secret='internal'):
            req = urllib.request.Request(self.url + '/internal/' + path,
                                         data=json.dumps(data).encode() if data else None,
                                         headers={'Content-Type': 'application/json',
                                                  'X-Walkie-Internal-Secret': secret})
            try:
                with urllib.request.urlopen(req, timeout=3) as r:
                    return json.load(r)
            except urllib.error.HTTPError as e:
                e.close()
                return e.code

        with patch.dict(os.environ, WALKIE_INTERNAL_SECRET=''):
            self.assertEqual(internal('relay-active'), 404)
        with patch.dict(os.environ, WALKIE_INTERNAL_SECRET='internal'):
            self.assertEqual(internal('relay-active', secret='wrong'), 404)
            self.assertEqual(internal('relay-auth', {'bad': True}, 'wrong'), 404)
            self.store.relays = [dict(url='/iroh/', quic_port=None, use_auth=True)]
            endpoint = 'a'*64
            code, result = self.request('/api/voice/p2p/relay-config',
                                        dict(channel_id='voice', endpoint_id=endpoint), ADMIN)
            self.assertEqual(code, 200)
            token = result['relays'][0]['auth_token']
            generation = internal('relay-active')['generations'][endpoint]
            self.assertRegex(generation, r'^[0-9a-f]{32}$')
            for key, value, allowed in [(endpoint, token, True), ('b'*64, token, False), (endpoint, 'bad', False)]:
                expected = dict(allow=True, generation=generation) if allowed else dict(allow=False)
                self.assertEqual(internal('relay-auth', dict(endpoint_id=key, token=value)), expected)

    def test_configured_relays(self):
        from unittest.mock import patch
        from relay_config import configured_relays
        with patch.dict(os.environ, WALKIE_EMBEDDED_RELAY='1', WALKIE_PUBLIC_ORIGIN='',
                        WALKIE_RELAY_URLS='', WALKIE_RELAY_PUBLIC_URLS=''):
            self.assertEqual(configured_relays()[0]['url'], '/iroh/')
            os.environ['WALKIE_PUBLIC_ORIGIN'] = 'https://Family.example:443'
            self.assertEqual(configured_relays()[0]['url'], 'https://family.example/iroh/')
            os.environ['WALKIE_RELAY_URLS'] = 'https://family.example/iroh,https://other.example'
            self.assertEqual([r['use_auth'] for r in configured_relays()], [True, False])
            for invalid in ['https://a.example?x=1', 'https://u@a.example', 'https://a.example#x',
                            'http://example.org', 'https://'+'a'*249, 'https://a,'*5,
                            '[{"url":"https://other.example","use_auth":true}]',
                            '[{"url":"https://family.example/iroh/","use_auth":false}]',
                            '[{"url":"https://other.example","quic_port":0}]']:
                os.environ['WALKIE_RELAY_URLS'] = invalid
                with self.assertRaises(ValueError, msg=invalid):
                    configured_relays()
            os.environ['WALKIE_RELAY_URLS'] = '[{"url":"https://other.example","use_auth":false}]'
            self.assertEqual(configured_relays(), [dict(url='https://other.example/', use_auth=False, quic_port=None)])

    def test_public_relay_override_controls_v3_discovery(self):
        from unittest.mock import patch
        from relay_config import configured_relays
        with patch.dict(os.environ, WALKIE_EMBEDDED_RELAY='1', WALKIE_PUBLIC_ORIGIN='https://family.example',
                        WALKIE_RELAY_URLS='', WALKIE_RELAY_PUBLIC_URLS='https://Z.example/iroh, https://a.example'):
            self.assertEqual(configured_relays(), [dict(url='https://z.example/iroh/', use_auth=True, quic_port=None)])
            for raw in ('https://family.example/iroh/', '[{"url":"https://family.example/iroh/","use_auth":true}]'):
                os.environ['WALKIE_RELAY_URLS'] = raw
                with self.assertRaisesRegex(ValueError, 'WALKIE_RELAY_PUBLIC_URLS'):
                    configured_relays()
            os.environ['WALKIE_RELAY_URLS'] = '[{"url":"https://z.example/iroh/","use_auth":false}]'
            with self.assertRaisesRegex(ValueError, 'use_auth=true'):
                configured_relays()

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

    def test_relay_grant_endpoint_removed(self):
        joined = self.join()
        self.assertEqual(self.request('/api/voice/join', {'channel_id': 'voice'}, joined['token'])[0], 404)
        self.assertTrue(self.request('/api/admin/state', token=ADMIN)[1]['voice_configured'])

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
