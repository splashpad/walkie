#!/usr/bin/env python3
"""Run the three-client P2P probe against an isolated, relay-free HTTP server."""
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
import threading
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'server'))
from walkie_server import Store, make_server  # noqa: E402


def main():
    probe = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(os.environ.get('CARGO_TARGET_DIR', str(ROOT / 'target'))) / 'debug/examples/p2p_room_probe'
    if not probe.is_file():
        raise RuntimeError('Build p2p_room_probe before running this script')
    sustain = int(os.environ.get('WALKIE_PROBE_SECONDS', '15'))
    if not 15 <= sustain <= 600:
        raise ValueError('WALKIE_PROBE_SECONDS must be 15..600')
    with tempfile.TemporaryDirectory(prefix='walkie-p2p-room-') as temporary:
        directory = Path(temporary)
        admin = secrets.token_urlsafe(48)
        store = Store(str(directory / 'test.sqlite3'), admin)
        server = make_server(store, host='127.0.0.1', port=0)
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        origin = 'http://127.0.0.1:' + str(server.server_port)

        def post(path, body, token=None):
            headers = {'Content-Type': 'application/json'}
            if token:
                headers['Authorization'] = 'Bearer ' + token
            request = urllib.request.Request(origin + path, data=json.dumps(body).encode(), headers=headers)
            try:
                response = urllib.request.urlopen(request, timeout=10)
            except urllib.error.HTTPError as error:
                response = error
            with response:
                return response.status, json.load(response)

        try:
            tokens = []
            for index in range(3):
                status, invitation = post('/api/admin/invites', {}, admin)
                if status != 200:
                    raise RuntimeError('Failed to create test invitation')
                status, member = post('/api/join', {'invite': invitation['invite'], 'name': 'Probe ' + str(index + 1)})
                if status != 200:
                    raise RuntimeError('Failed to join test member')
                tokens.append(member['token'])
            status, _ = post('/api/voice/join', {'channel_id': 'voice'}, tokens[0])
            if status != 404:
                raise RuntimeError('Removed media-relay endpoint must return 404')
            config = directory / 'probe.json'
            descriptor = os.open(config, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            with os.fdopen(descriptor, 'w') as stream:
                json.dump({'server': origin, 'channel_id': 'voice', 'tokens': tokens}, stream)
            subprocess.run([str(probe), str(config)], cwd=ROOT, timeout=sustain + 75, check=True)
            print('Isolated three-client P2P probe passed; media-relay endpoint absent (404).')
        finally:
            server.shutdown()
            server.server_close()
            worker.join(timeout=10)
            store.db.close()


if __name__ == '__main__':
    main()
