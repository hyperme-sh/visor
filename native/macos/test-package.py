"""Development bundle content and launcher contracts; never opens the desktop."""
import hashlib
import json
import os
from pathlib import Path
import platform
import plistlib
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import tomllib
import unittest

APP = 'Hypermesh Visor Development.app/Contents'
PROGRAMS = [f'{APP}/MacOS/hypermesh-native-desktop', f'{APP}/MacOS/crashpad_handler',
            f'{APP}/MacOS/hypermesh-crash-retention', 'libexec/hypermesh',
            'libexec/hypermesh-desktop-mcp', 'libexec/hypermesh-acp',
            'libexec/conductor', 'libexec/hypermesh-visor']
MACH_O_CPU = {'arm64': 0x0100000c, 'x86_64': 0x01000007}


def manifest(root):
    rows = []
    for path in sorted(root.rglob('*')):
        if path.is_symlink():
            raise ValueError('Bundle symlinks are not supported')
        if path.is_file() and path != root/'checksums.sha256':
            rows.append(f'{hashlib.sha256(path.read_bytes()).hexdigest()}  ./{path.relative_to(root)}\n')
    return ''.join(rows)


def verify(root):
    if (root/'checksums.sha256').read_text() != manifest(root):
        raise ValueError('Bundle checksum mismatch')
    if not re.fullmatch(r'[a-f0-9]{40}\n', (root/'source-revision').read_text()):
        raise ValueError('Invalid source revision')
    verify_bundled_first_party(root)
    info = plistlib.loads((root/APP/'Info.plist').read_bytes())
    assert info['CFBundleIdentifier'] == 'sh.hyperme.visor.development'
    assert info['CFBundleVersion'] == '1'
    with (Path(__file__).resolve().parents[2]/'Cargo.toml').open('rb') as stream:
        assert info['CFBundleShortVersionString'] == tomllib.load(stream)['package']['version']
    assert info['LSMinimumSystemVersion']
    arch = platform.machine()
    for relative in PROGRAMS:
        path = root/relative
        with path.open('rb') as stream:
            magic, cpu = struct.unpack('<II', stream.read(8))
        if (magic, cpu) != (0xfeedfacf, MACH_O_CPU[arch]) or not os.access(path, os.X_OK):
            raise ValueError(f'Expected an executable native {arch} Mach-O program at {relative}')
    for name in ['hypermesh', 'hypermesh-desktop-mcp', 'hypermesh-acp', 'conductor', 'hypermesh-visor']:
        assert os.access(root/'bin'/name, os.X_OK)
    help_result = subprocess.run([str(root/'bin/conductor'), '--help'], check=True,
                                 capture_output=True, text=True, timeout=10)
    if not help_result.stdout.startswith('usage: conductor '):
        raise ValueError('Bundled Conductor launcher did not reach its CLI')
    assert (root/'README.md').is_file()
    for state in ('idle', 'automation', 'disconnected'):
        for frame in range(6 if state == 'disconnected' else 8):
            path = root/APP/'Resources/companion'/f'{state}_{frame}_128.png'
            if path.read_bytes()[:8] != b'\x89PNG\r\n\x1a\n':
                raise ValueError('Missing native companion frame')


def verify_bundled_first_party(root):
    cli_version = (root/'bundled-hypermesh-cli-version.txt').read_text()
    if not cli_version.startswith('hypermesh '):
        raise ValueError('Missing bundled Hypermesh CLI version output')
    conductor_tag = (root/'bundled-conductor-release-tag.txt').read_text().strip()
    if not re.fullmatch(r'v[0-9]+\.[0-9]+\.[0-9]+', conductor_tag):
        raise ValueError('Invalid bundled Conductor release tag')
    conductor_version = (root/'bundled-conductor-version.txt').read_text()
    if conductor_tag not in conductor_version:
        raise ValueError('Bundled Conductor version metadata mismatch')


class LauncherContracts(unittest.TestCase):
    def test_bundled_first_party_metadata_is_required(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            with self.assertRaises(FileNotFoundError):
                verify_bundled_first_party(root)
            (root/'bundled-hypermesh-cli-version.txt').write_text('hypermesh v0.1.3\n')
            (root/'bundled-conductor-release-tag.txt').write_text('v0.1.0\n')
            (root/'bundled-conductor-version.txt').write_text('conductor v0.1.0\n')
            verify_bundled_first_party(root)

    def test_native_mascot_source_frames_exist(self):
        assets = Path(__file__).resolve().parents[2]/'companion/assets/states'
        for state, count in [('idle', 8), ('automation', 8), ('disconnected', 6)]:
            for frame in range(count):
                self.assertEqual((assets/f'{state}_{frame}_128.png').read_bytes()[:8], b'\x89PNG\r\n\x1a\n')

    def test_paths_arguments_and_runtime_selection(self):
        with tempfile.TemporaryDirectory(prefix="visor's bundle ") as directory:
            root = Path(directory)
            (root/'bin').mkdir()
            (root/'libexec').mkdir()
            for name in ['hypermesh', 'hypermesh-desktop-mcp', 'hypermesh-acp', 'conductor', 'hypermesh-visor']:
                launch = root/'bin'/name
                shutil.copyfile(Path(__file__).with_name('launch-tool.sh'), launch)
                launch.chmod(0o755)
                program = root/'libexec'/name
                program.write_text('#!' + sys.executable + '\nimport os,json,sys\nprint(json.dumps([sys.argv[1:],os.environ["HYPERMESH_RUNTIME_DIR"]]))\n')
                program.chmod(0o755)
                for override in [None, str(root/'custom socket')]:
                    env = dict(os.environ, HOME=str(root/'home'))
                    env.pop('HYPERMESH_RUNTIME_DIR', None)
                    if override is not None:
                        env['HYPERMESH_RUNTIME_DIR'] = override
                    args = ['literal;$(no)', 'spaces and quotes\'"', '']
                    result = subprocess.run([str(launch), *args], env=env, check=True, capture_output=True, text=True)
                    self.assertEqual(json.loads(result.stdout), [args, override or str(root/'home/.local/state/hypermesh/native-run')])

    def test_side_by_side_upgrade_and_removal_preserve_user_state(self):
        with tempfile.TemporaryDirectory(prefix="visor upgrade ") as directory:
            root = Path(directory)
            home = root/'home'
            config = home/'.config/hypermesh/config.toml'
            config.parent.mkdir(parents=True)
            config.write_text('tenant_id = "fixture"\n')
            before = config.read_bytes()
            bundles = [root/'previous', root/'replacement']
            for bundle in bundles:
                (bundle/'bin').mkdir(parents=True)
                (bundle/'libexec').mkdir()
                for name in ['hypermesh', 'hypermesh-desktop-mcp', 'hypermesh-acp', 'conductor', 'hypermesh-visor']:
                    launcher = bundle/'bin'/name
                    shutil.copyfile(Path(__file__).with_name('launch-tool.sh'), launcher)
                    launcher.chmod(0o755)
                    program = bundle/'libexec'/name
                    program.write_text('#!' + sys.executable + '\nimport json,os\nprint(json.dumps([__file__,os.environ["HYPERMESH_RUNTIME_DIR"]]))\n')
                    program.chmod(0o755)
            env = dict(os.environ, HOME=str(home))
            env.pop('HYPERMESH_RUNTIME_DIR', None)
            for bundle in bundles:
                for name in ['hypermesh', 'hypermesh-desktop-mcp', 'hypermesh-acp', 'conductor', 'hypermesh-visor']:
                    result = subprocess.run([str(bundle/'bin'/name)], check=True, capture_output=True, text=True, env=env)
                    self.assertEqual(json.loads(result.stdout), [str(bundle/'libexec'/name), str(home/'.local/state/hypermesh/native-run')])
                self.assertEqual(config.read_bytes(), before)
                # The replacement launcher must continue to resolve its own files
                # after the old extracted distribution has been removed.
                shutil.rmtree(bundle)
            self.assertEqual(config.read_bytes(), before)

    def test_manifest_detects_tampering_and_refuses_links(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root/'payload with spaces').write_bytes(b'original')
            (root/'nested').mkdir()
            (root/'nested/checksums.sha256').write_text('also covered')
            original = manifest(root)
            self.assertIn('./nested/checksums.sha256', original)
            (root/'checksums.sha256').write_text(original)
            self.assertEqual(manifest(root), original)
            (root/'payload with spaces').write_bytes(b'changed')
            self.assertNotEqual(manifest(root), original)
            (root/'link').symlink_to(root/'payload with spaces')
            with self.assertRaises(ValueError):
                manifest(root)


if __name__ == '__main__':
    if sys.argv[1:] == ['--self-test']:
        unittest.main(argv=[sys.argv[0]])
    elif len(sys.argv) == 3 and sys.argv[1] == '--manifest':
        root = Path(sys.argv[2])
        (root/'checksums.sha256').write_text(manifest(root))
    elif len(sys.argv) == 2:
        verify(Path(sys.argv[1]))
        print('Native bundle content contracts passed')
    else:
        raise SystemExit('Use --self-test, --manifest DIRECTORY or DIRECTORY')
