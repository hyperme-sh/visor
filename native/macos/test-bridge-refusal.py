#!/usr/bin/env python3
"""No CLI argument or environment switch grants desktop automation authority."""
import json
import os
import subprocess
import sys

executable = os.path.realpath(sys.argv[1])
if not (os.path.isfile(executable) and os.access(executable, os.X_OK)):
    raise SystemExit('helper under test is not an executable file')
cases = [['--bridge'], ['--unknown'], ['--permissions', '--bridge']]
# A normal app launch opens the visible UI; the standalone helper has no UI default.
if '.app/Contents/MacOS/' not in executable:
    cases.insert(0, [])
for arguments in cases:
    for override in ('0', '1'):
        result = subprocess.run([executable, *arguments],
            input='\n'.join(json.dumps(request) for request in [
                {'action': 'view'}, {'action': 'keyboard', 'strokes': [{'keysym': 97, 'down': True}]},
                {'action': 'pointer', 'steps': [{'kind': 'button', 'button': 0, 'down': True}]}
            ]) + '\n', text=True, capture_output=True, timeout=5, check=False,
            env=dict(os.environ, HYPERMESH_NATIVE_BRIDGE=override))
        assert result.returncode == 1, (arguments, result.returncode)
        assert json.loads(result.stdout) == {'error': 'Native automation disabled pending authenticated daemon integration.'}
print('PASS unauthenticated bridge refused for capture, keyboard and pointer requests')
