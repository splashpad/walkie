import base64
import hashlib
import http.client
import json
import sqlite3
import time
import unittest
from unittest.mock import patch

from admin_auth import WebAuth, password_hash, COOKIE, IDLE_AGE, MAX_AGE, AuthError
import test_server
from test_server import ADMIN, INVITE

ORIGIN = 'https://walkie.example'
PASSWORD = 'correct-parent-password-for-tests'
ENCODED = password_hash(PASSWORD)


class Phase2Tests(unittest.TestCase):
    setUp = test_server.ServerTests.setUp
    start = test_server.ServerTests.start
    stop = test_server.ServerTests.stop
    tearDown = test_server.ServerTests.tearDown
    request = test_server.ServerTests.request
    join = test_server.ServerTests.join

    def test_dynamic_channels_and_archive_preserves_history(self):
        kid = self.join()['token']
        self.assertEqual(self.request('/api/admin/channels/create', {'name': 'No', 'kind': 'text'}, kid)[0], 403)
        code, channel = self.request('/api/admin/channels/create', {'name': 'Homework', 'kind': 'text'}, ADMIN)
        self.assertEqual(code, 200)
        cid = channel['id']
        msg = {'channel_id': cid, 'body': 'Math club', 'client_id': 'dynamic'}
        self.assertEqual(self.request('/api/messages', msg, kid)[0], 200)
        self.assertEqual(self.request('/api/admin/channels/update', {'id':cid, 'name':'Study time', 'position':0}, ADMIN)[0], 200)
        self.stop(); self.start()
        state = self.request('/api/state', token=kid)[1]
        self.assertEqual(next(c for c in state['channels'] if c['id']==cid)['name'], 'Study time')
        self.assertEqual(state['messages'][0]['body'], 'Math club')
        self.assertEqual(self.request('/api/admin/channels/update', {'id':cid, 'archived':True}, ADMIN)[0], 200)
        self.assertNotIn(cid, [c['id'] for c in self.request('/api/state', token=kid)[1]['channels']])
        self.assertEqual(self.request('/api/messages', msg, kid)[0], 400)
        self.assertEqual(self.request('/api/state', token=kid)[1]['messages'], [])
        self.assertEqual(self.request('/api/admin/state', token=ADMIN)[1]['messages'][0]['body'], 'Math club')
        self.request('/api/admin/channels/update', {'id':cid, 'archived':False}, ADMIN)
        self.assertEqual(len(self.request('/api/state', token=kid)[1]['messages']), 1)
        self.assertEqual(self.request('/api/admin/channels/update', {'id':cid, 'kind':'voice'}, ADMIN)[0], 400)
        self.assertEqual(self.request('/api/admin/channels/update', {'id':cid, 'position':-1}, ADMIN)[0], 400)
        self.assertEqual(self.request('/api/admin/channels/update', {'id':cid, 'archived':'yes'}, ADMIN)[0], 400)
        self.assertEqual(self.request('/api/admin/channels/create', {'name':'  ', 'kind':'text'}, ADMIN)[0], 400)

    def test_room_grants_are_separate_and_archive_blocks_new_grants(self):
        kid = self.join()['token']
        self.store.relay_url = 'https://relay.example:4444/family/voice'
        self.store.moq_root = 'family/voice'
        self.store.moq_key = {'kid':'test'}
        self.store.moq_secret = b'x'*32
        _, room = self.request('/api/admin/channels/create', {'name':'Game night','kind':'voice'}, ADMIN)
        _, default = self.request('/api/voice/join', {'channel_id':'voice'}, kid)
        _, custom = self.request('/api/voice/join', {'channel_id':room['id']}, kid)
        decode = lambda token: json.loads(base64.urlsafe_b64decode(token.split('.')[1]+'==='))
        self.assertEqual(decode(default['token'])['root'], 'family/voice')
        self.assertEqual(decode(custom['token'])['root'], 'family/walkie-channels/'+room['id'])
        self.assertTrue(custom['relay_url'].endswith('/family/walkie-channels/'+room['id']))
        self.assertEqual(custom['room_id'], room['id'])
        me = self.request('/api/state', token=kid)[1]['self']
        self.assertEqual(custom['member_id'], me['id'])
        self.assertEqual(custom['presence_version'], 1)
        self.assertTrue(custom['identity'].startswith(me['id']+'-'))
        self.assertEqual(decode(custom['token'])['put'], [custom['identity']])
        self.assertEqual(self.request('/api/messages', {'channel_id':room['id'],'body':'no','client_id':'v'},kid)[0],400)
        self.request('/api/admin/channels/update', {'id':room['id'],'archived':True}, ADMIN)
        self.assertEqual(self.request('/api/voice/join', {'channel_id':room['id']}, kid)[0],400)

    def test_invite_revocation_and_admin_state_excludes_secrets(self):
        _, created = self.request('/api/admin/invites', {}, ADMIN)
        _, state = self.request('/api/admin/state', token=ADMIN)
        invite_id = state['invites'][0]['id']
        self.assertNotIn('hash', json.dumps(state))
        self.assertNotIn(created['invite'], json.dumps(state))
        self.assertNotIn(ADMIN, json.dumps(state))
        self.assertEqual(self.request('/api/admin/revoke-invite', {'id':invite_id}, ADMIN)[0],200)
        self.assertEqual(self.request('/api/join', {'invite':created['invite'],'name':'Kid'})[0],403)

    def raw(self, path, data=None, headers=None):
        c = http.client.HTTPConnection('127.0.0.1',self.server.server_port,timeout=5)
        hdr = dict(headers or {})
        if data is not None: hdr['Content-Type']='application/json'
        c.request('GET' if data is None else 'POST', path, None if data is None else json.dumps(data), hdr)
        r=c.getresponse(); body=r.read(); result=(r.status,dict(r.getheaders()),body);c.close();return result

    def login(self):
        self.server.web_auth = WebAuth(ENCODED, ORIGIN)
        code, headers, body = self.raw('/admin/api/login',{'password':PASSWORD},{'Origin':ORIGIN})
        self.assertEqual(code,200)
        return headers['Set-Cookie'].split(';')[0],json.loads(body)['csrf'],headers

    def test_admin_http_auth_csrf_cookie_and_logout(self):
        self.server.web_auth = WebAuth(ENCODED, ORIGIN)
        self.assertEqual(self.raw('/admin/api/state')[0],401)
        self.assertEqual(self.raw('/admin/api/state',headers={'Authorization':'Bearer '+ADMIN})[0],401)
        self.assertEqual(self.raw('/admin/api/login',{'password':PASSWORD},{'Origin':'https://evil.example'})[0],403)
        self.assertEqual(self.raw('/admin/api/login',{'password':'wrong'},{'Origin':ORIGIN})[0],401)
        cookie,csrf,headers=self.login()
        for flag in ['Secure','HttpOnly','SameSite=Strict','Path=/','Max-Age=28800']:
            self.assertIn(flag,headers['Set-Cookie'])
        self.assertTrue(cookie.startswith('__Host-'))
        self.assertEqual(self.raw('/admin/api/state',headers={'Cookie':cookie})[0],200)
        mutation={'name':'Browser channel','kind':'text'}
        self.assertEqual(self.raw('/admin/api/channels/create',mutation,{'Cookie':cookie,'Origin':ORIGIN})[0],403)
        self.assertEqual(self.raw('/admin/api/channels/create',mutation,{'Cookie':cookie,'Origin':'https://evil.example','X-CSRF-Token':csrf})[0],403)
        good={'Cookie':cookie,'Origin':ORIGIN,'X-CSRF-Token':csrf}
        self.assertEqual(self.raw('/admin/api/channels/create',mutation,good)[0],200)
        _,_,body=self.raw('/admin/api/session',headers={'Cookie':cookie})
        self.assertEqual(json.loads(body)['csrf'],csrf)
        self.assertEqual(self.raw('/admin/api/logout',{},good)[0],200)
        self.assertEqual(self.raw('/admin/api/state',headers={'Cookie':cookie})[0],401)
        code,headers,body=self.raw('/admin/')
        self.assertEqual(code,200)
        self.assertIn("frame-ancestors 'none'",headers['Content-Security-Policy'])
        self.assertNotIn(ADMIN.encode(),body)
        self.assertNotIn(PASSWORD.encode(),body)
        self.assertEqual(headers['Cache-Control'],'no-store')
        self.assertEqual(self.raw('/admin/../walkie_server.py')[0],401)
        self.assertEqual(self.raw('/admin/app.js')[0],200)

    def test_admin_idle_expiry_throttle_and_restart_invalidation(self):
        cookie,csrf,_=self.login()
        auth=self.server.web_auth
        with patch('admin_auth.time.monotonic',return_value=time.monotonic()+IDLE_AGE+1):
            with self.assertRaises(AuthError): auth.session(cookie)
        self.server.web_auth=WebAuth(ENCODED,ORIGIN)
        self.assertEqual(self.raw('/admin/api/state',headers={'Cookie':cookie})[0],401)
        for _ in range(10):
            self.assertEqual(self.raw('/admin/api/login',{'password':'wrong'},{'Origin':ORIGIN})[0],401)
        code,headers,_=self.raw('/admin/api/login',{'password':PASSWORD},{'Origin':ORIGIN})
        self.assertEqual(code,429);self.assertEqual(headers['Retry-After'],'60')
        with self.assertRaises(ValueError): WebAuth(ENCODED,'http://walkie.example')
        with self.assertRaises(ValueError): WebAuth(ENCODED,'https://walkie.example/')
