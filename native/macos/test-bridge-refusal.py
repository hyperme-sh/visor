#!/usr/bin/env python3
"""Verify the packaged macOS helper refuses unauthenticated automation."""
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
import unittest


def packaged_executable(runner_temp, arch, supplied):
    root = Path(runner_temp)
    if not root.is_absolute() or arch not in {'arm64', 'x86_64'}:
        raise ValueError('expected a native macOS package under the CI runner temp directory')
    executable = (root.resolve(strict=True) / 'visor-distribution' / f'hypermesh-visor-macos-{arch}'
                  / 'Hypermesh Visor Development.app/Contents/MacOS/hypermesh-native-desktop')
    if (executable.resolve(strict=True) != executable or supplied.resolve(strict=True) != executable
            or not executable.is_file() or not os.access(executable, os.X_OK)):
        raise ValueError('expected the executable built by the native desktop package step')
    return executable


def main():
    supplied, = sys.argv[1:]
    try:
        executable = packaged_executable(os.environ.get('RUNNER_TEMP', ''), platform.machine(), Path(supplied))
    except (OSError, ValueError) as error:
        raise SystemExit(str(error)) from None
    for arguments in (['--bridge'], ['--unknown'], ['--permissions', '--bridge']):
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


class PackagedExecutableTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        self.executable = (self.root / 'visor-distribution/hypermesh-visor-macos-arm64'
                           / 'Hypermesh Visor Development.app/Contents/MacOS/hypermesh-native-desktop')
        self.executable.parent.mkdir(parents=True)
        self.executable.touch(mode=0o700)
        self.other = self.root / 'other'
        self.other.touch(mode=0o700)

    def test_accepts_packaged_executable(self):
        self.assertEqual(packaged_executable(self.root, 'arm64', self.executable), self.executable)

    def test_refuses_different_executable(self):
        with self.assertRaises(ValueError):
            packaged_executable(self.root, 'arm64', self.other)

    def test_refuses_redirected_package_path(self):
        self.executable.unlink()
        self.executable.symlink_to(self.other)
        with self.assertRaises(ValueError):
            packaged_executable(self.root, 'arm64', self.executable)


if __name__ == '__main__':
    if sys.argv[1:] == ['--self-test']:
        unittest.main(argv=[sys.argv[0]])
    else:
        main()
