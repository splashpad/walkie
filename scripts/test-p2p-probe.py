#!/usr/bin/env python3
"""Run two real peer processes on loopback with all iroh relays disabled."""
import os
import sys
import pathlib
import subprocess
import tempfile

root = pathlib.Path(__file__).resolve().parents[1]
binary = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else pathlib.Path(os.environ.get('CARGO_TARGET_DIR', str(root / 'target'))) / 'debug/examples/p2p_probe'
with tempfile.TemporaryDirectory(prefix='walkie-p2p-') as directory:
    root = pathlib.Path(directory)
    processes = []
    try:
        for own, other in [('alice', 'bob'), ('bob', 'alice')]:
            command = [str(binary), 'direct', '127.0.0.1:0',
                       str(root / f'{own}.json'), str(root / f'{other}.json'), 'synthetic-test']
            processes.append((own, subprocess.Popen(command, stdout=subprocess.PIPE,
                                                    stderr=subprocess.STDOUT, text=True)))
        for name, process in processes:
            output = process.communicate(timeout=30)[0]
            if process.returncode or 'last path: Direct' not in output:
                raise RuntimeError(f'{name} failed (exit {process.returncode}):\n{output}')
            for line in output.splitlines():
                if line.startswith(('Selected', 'Received')):
                    print(f'{name}: {line}')
        print('PASS: two processes exchanged synthetic PCM over direct QUIC')
    finally:
        for _, process in processes:
            if process.poll() is None:
                process.kill()
                process.wait()
