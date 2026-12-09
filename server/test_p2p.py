"""P2P rendezvous contract: isolation, bounded leases, and no media relay."""
import unittest
import tempfile
from pathlib import Path
from unittest.mock import patch

from walkie_server import ApiError, Store, digest
from test_server import ADMIN


class P2PSignalingTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.db_path = str(Path(temporary.name) / 'test.sqlite3')
        self.store = Store(self.db_path, ADMIN)
        self.clock = patch('walkie_server.time.time', return_value=1800000000)
        self.now = self.clock.start()
        self.addCleanup(self.clock.stop)
        self.addCleanup(self.store.db.close)
        self.serial = 0

    def call(self, action, body, token=ADMIN):
        try:
            return 200, self.store.dispatch('POST', '/api/voice/p2p/' + action, token, body)
        except ApiError as error:
            return error.status, {'error': error.message}

    def member(self, index):
        token = 'test-member-token-' + str(index)
        with self.store.db:
            self.store.db.execute('INSERT INTO members(id,name,role,token_hash) VALUES (?,?,?,?)',
                                  ('member-' + str(index), 'Member ' + str(index), 'member', digest(token)))
        return token

    def room(self, name='Other room'):
        return self.store.dispatch('POST', '/api/admin/channels/create', ADMIN,
                                   {'name': name, 'kind': 'voice'})['id']

    def join(self, token=ADMIN, room='voice', endpoint=None, addresses=None):
        self.serial += 1
        endpoint = endpoint if endpoint is not None else format(self.serial, '064x')
        return self.call('join', {'channel_id': room, 'endpoint_id': endpoint,
                                 'addresses': ['100.64.0.1:4444'] if addresses is None else addresses}, token)

    def joined(self, **kwargs):
        status, result = self.join(**kwargs)
        self.assertEqual(status, 200, result)
        return result

    def test_signaling_available_by_default_but_auth_required(self):
        default = Store(':memory:', ADMIN)
        self.addCleanup(default.db.close)
        for action in ('join', 'poll', 'leave'):
            with self.subTest(action=action):
                self.assertEqual(self.call(action, {}, token='')[0], 401)
                self.assertEqual(self.call(action, {}, token='invalid')[0], 401)
                with self.assertRaises(ApiError) as caught:
                    default.dispatch('POST', '/api/voice/p2p/' + action, ADMIN, {})
                self.assertEqual(caught.exception.status, 400)

        joined = default.dispatch('POST', '/api/voice/p2p/join', ADMIN, {'channel_id': 'voice', 'endpoint_id': 'a' * 64, 'addresses': ['127.0.0.1:4444']})
        self.assertEqual(joined['transport'], 'p2p-direct')

    def test_join_contract_and_cross_room_nondisclosure(self):
        first = self.joined()
        self.assertEqual(first['transport'], 'p2p-direct')
        self.assertEqual(first['room_id'], 'voice')
        self.assertEqual(first['lease_seconds'], 30)
        self.assertEqual(first['expires_at'], self.now.return_value + 30)
        self.assertRegex(first['session_id'], r'^[0-9a-f]{32}$')
        self.assertRegex(first['identity'], r'^parent-[0-9a-f]{16}$')
        self.assertEqual(first['peers'], [])
        kid = self.member(1)
        second = self.joined(token=kid)
        self.assertEqual(len(second['peers']), 1)
        peer = second['peers'][0]
        self.assertEqual(peer['member_id'], 'parent')
        self.assertEqual(peer['name'], 'Parent')
        self.assertEqual(peer['addresses'], ['100.64.0.1:4444'])
        self.assertEqual(peer['session_id'], first['session_id'])
        other = self.joined(token=self.member(2), room=self.room())
        self.assertEqual(other['peers'], [])
        polled = self.call('poll', {'session_id': first['session_id']})[1]
        self.assertEqual([p['member_id'] for p in polled['peers']], ['member-1'])
        self.assertNotIn(other['identity'], str(polled))

    def test_poll_refreshes_lease_and_publishes_address_change(self):
        first = self.joined()
        kid = self.member(1)
        second = self.joined(token=kid)
        self.now.return_value += 20
        status, refreshed = self.call('poll', {'session_id': first['session_id'],
                                               'addresses': ['[::1]:4445', '192.168.1.2:4567']})
        self.assertEqual(status, 200)
        self.assertEqual(refreshed['expires_at'], self.now.return_value + 30)
        status, peers = self.call('poll', {'session_id': second['session_id']}, kid)
        self.assertEqual(status, 200)
        self.assertEqual(set(peers['peers'][0]['addresses']), {'[::1]:4445', '192.168.1.2:4567'})
        self.now.return_value += 11
        self.assertEqual(self.call('poll', {'session_id': first['session_id']})[0], 200)

    def test_ownership_and_idempotent_leave(self):
        kid = self.member(1)
        first = self.joined(token=kid)
        for action in ('poll', 'leave'):
            self.assertEqual(self.call(action, {'session_id': first['session_id']})[0], 403)
        self.assertEqual(self.call('poll', {'session_id': first['session_id']}, kid)[0], 200)
        self.assertEqual(self.call('leave', {'session_id': first['session_id']}, kid)[0], 200)
        self.assertEqual(self.call('leave', {'session_id': first['session_id']}, kid)[0], 200)
        self.assertEqual(self.call('poll', {'session_id': first['session_id']}, kid)[0], 404)

    def test_expired_sessions_vanish_and_free_endpoint_and_member_capacity(self):
        first = self.joined(endpoint='a' * 64)
        self.joined()
        self.now.return_value += 31
        self.assertEqual(self.call('poll', {'session_id': first['session_id']})[0], 404)
        replacement = self.joined(endpoint='a' * 64)
        self.assertNotEqual(first['session_id'], replacement['session_id'])
        self.assertEqual(replacement['peers'], [])

    def test_revocation_and_archival_remove_presence(self):
        kid = self.member(1)
        first = self.joined()
        second = self.joined(token=kid)
        self.store.dispatch('POST', '/api/admin/revoke', ADMIN, {'member_id': 'member-1'})
        self.assertEqual(self.call('poll', {'session_id': second['session_id']}, kid)[0], 401)
        self.assertEqual(self.call('poll', {'session_id': first['session_id']})[1]['peers'], [])
        self.store.dispatch('POST', '/api/admin/channels/update', ADMIN, {'id': 'voice', 'archived': True})
        self.assertEqual(self.call('poll', {'session_id': first['session_id']})[0], 410)
        self.assertNotEqual(self.join()[0], 200)
        self.store.dispatch('POST', '/api/admin/channels/update', ADMIN, {'id': 'voice', 'archived': False})
        self.assertEqual(self.joined()['peers'], [])

    def test_idempotent_join_and_endpoint_ownership(self):
        first = self.joined(endpoint='a' * 64)
        repeated = self.joined(endpoint='a' * 64)
        self.assertEqual(repeated['session_id'], first['session_id'])
        self.assertEqual(repeated['identity'], first['identity'])
        self.assertEqual(self.join(token=self.member(1), endpoint='a' * 64)[0], 409)
        self.assertEqual(self.join(room=self.room(), endpoint='a' * 64)[0], 409)
        self.joined()
        self.assertEqual(self.joined(endpoint='a' * 64)['session_id'], first['session_id'])

    def test_room_and_global_member_caps(self):
        other = self.room()
        self.joined()
        self.joined(room=other)
        self.assertEqual(self.join()[0], 429)
        for index in range(3):
            self.joined(token=self.member(index))
        self.assertEqual(self.join(token=self.member(4))[0], 429)

    def test_total_cap_and_leave_release(self):
        first = None
        for index in range(128):
            if index % 4 == 0:
                room = self.room('Room ' + str(index))
            token = self.member(index)
            joined = self.joined(token=token, room=room)
            if first is None:
                first = (token, joined['session_id'])
        room = self.room('Extra')
        extra = self.member(128)
        self.assertEqual(self.join(token=extra, room=room)[0], 429)
        self.assertEqual(self.call('leave', {'session_id': first[1]}, first[0])[0], 200)
        self.joined(token=extra, room=room)

    def test_invalid_addresses_endpoints_and_channels(self):
        invalid_addresses = [[], ['example.com:443'], ['224.0.0.1:4444'], ['0.0.0.0:4444'],
                             ['255.255.255.255:4444'], ['127.0.0.1:0'], ['127.0.0.1:65536'],
                             ['[::]:4444'], ['[ff02::1]:4444'], ['::1:4444'], [42],
                             '127.0.0.1:4444', ['127.0.0.1:' + str(5000 + i) for i in range(9)]]
        for addresses in invalid_addresses:
            with self.subTest(addresses=addresses):
                self.assertEqual(self.join(addresses=addresses)[0], 400)
        for endpoint in ('A' * 64, 'g' * 64, 'a' * 63, 'a' * 65, '', 42):
            with self.subTest(endpoint=endpoint):
                self.assertEqual(self.join(endpoint=endpoint)[0], 400)
        for room in ('general', 'nonexistent'):
            self.assertEqual(self.join(room=room)[0], 400)
        valid = self.joined(addresses=['127.0.0.1:4444', '[::1]:4444', '192.168.0.1:4444', '100.64.0.1:4444'])
        self.assertEqual(self.call('poll', {'session_id': valid['session_id'], 'addresses': ['host:44']})[0], 400)
        self.assertEqual(self.call('poll', {'session_id': valid['session_id']})[0], 200)

    def test_restart_does_not_preserve_presence(self):
        first = self.joined()
        fresh = Store(self.db_path, ADMIN)
        self.addCleanup(fresh.db.close)
        with self.assertRaises(ApiError) as caught:
            fresh.dispatch('POST', '/api/voice/p2p/poll', ADMIN, {'session_id': first['session_id']})
        self.assertEqual(caught.exception.status, 404)


if __name__ == '__main__':
    unittest.main()
