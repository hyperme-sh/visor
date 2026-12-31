"""Native credential-store contract for disposable macOS CI."""
import contextlib
import json
import os
from pathlib import Path
import re
import secrets
import shlex
import shutil
import subprocess
import sys
import tempfile
import unittest


def security(*args):
    return subprocess.check_output(['/usr/bin/security', *args], text=True, stderr=subprocess.PIPE, timeout=15).strip()


@contextlib.contextmanager
def isolated_keychain(path, command=security):
    original_default = shlex.split(command('default-keychain', '-d', 'user'))
    original_search = shlex.split(command('list-keychains', '-d', 'user'))
    if len(original_default) != 1 or not original_search:
        raise RuntimeError('Cannot save original keychain configuration')
    password = secrets.token_urlsafe(32)
    command('create-keychain', '-p', password, str(path))
    try:
        command('unlock-keychain', '-p', password, str(path))
        command('set-keychain-settings', '-lut', '600', str(path))
        command('list-keychains', '-d', 'user', '-s', str(path))
        command('default-keychain', '-d', 'user', '-s', str(path))
        if shlex.split(command('default-keychain', '-d', 'user')) != [str(path)]:
            raise RuntimeError('Temporary keychain is not the default')
        if shlex.split(command('list-keychains', '-d', 'user')) != [str(path)]:
            raise RuntimeError('Keychain search is not isolated')
        yield
    finally:
        # Attempt every restoration even when an earlier operation fails.
        errors = []
        for args in [('default-keychain', '-d', 'user', '-s', *original_default),
                     ('list-keychains', '-d', 'user', '-s', *original_search),
                     ('delete-keychain', str(path))]:
            try:
                command(*args)
            except Exception as error:
                errors.append(error)
        if errors:
            raise RuntimeError('Temporary keychain cleanup failed') from errors[0]


def runner_refusal(platform, env):
    if platform != 'darwin' or env.get('GITHUB_ACTIONS') != 'true':
        return 'requires a macOS GitHub Actions job'
    if env.get('RUNNER_ENVIRONMENT') == 'github-hosted':
        return None

    # Bind the self-hosted exception to the private main-branch dispatch.
    workflow_ref = f"{env.get('GITHUB_REPOSITORY', '')}/.github/workflows/visor-apple-ci.yml@refs/heads/main"
    required = {
        'RUNNER_ENVIRONMENT': 'self-hosted',
        'RUNNER_ARCH': 'ARM64',
        'GITHUB_REPOSITORY_ID': '1170063982',
        'GITHUB_WORKFLOW_REF': workflow_ref,
        'GITHUB_EVENT_NAME': 'workflow_dispatch',
    }
    for name, value in required.items():
        if env.get(name) != value:
            return f'expected private Apple silicon workflow metadata in {name}'
    runner_name = env.get('RUNNER_NAME', '')
    if not re.fullmatch(r'infra-apple-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}', runner_name):
        return 'expected a disposable runner name'

    # Inspect only the server-provided runner settings. A standing registration
    # lacks the explicit one-job flag even if other workflow metadata matches.
    temp = Path(env.get('RUNNER_TEMP', ''))
    if not temp.is_absolute():
        return 'expected an absolute runner temp directory'
    try:
        temp = temp.resolve(strict=True)
        if temp.name != '_temp' or temp.parent.name != '_work':
            return 'expected the runner temp directory under its work directory'
        runner_dir = temp.parents[1]
        if not re.fullmatch(r'infra-apple-runner\.[A-Za-z0-9]{8}', runner_dir.name):
            return 'expected a disposable runner directory'
        settings = runner_dir / '.runner'
        if settings.is_symlink() or not settings.is_file():
            return 'expected a local runner settings file'
        config = json.loads(settings.read_text(encoding='utf-8-sig'))
    except (OSError, RuntimeError, ValueError):
        return 'could not read runner settings'
    if not isinstance(config, dict):
        return 'expected runner settings to be a JSON object'
    # JIT settings can use PascalCase keys and a string-valued Ephemeral flag.
    # Locally written runner settings use camelCase keys and a JSON boolean.
    fields = {name.casefold(): value for name, value in config.items()}
    if len(fields) != len(config):
        return 'runner settings contain conflicting fields'
    ephemeral = fields.get('ephemeral')
    if ephemeral is not True and not (isinstance(ephemeral, str) and ephemeral.casefold() == 'true'):
        return 'runner settings did not declare a one-job registration'
    if fields.get('agentname') != runner_name or fields.get('workfolder') != '_work':
        return 'runner settings did not match the job runner'
    return None


def main():
    refusal = runner_refusal(sys.platform, os.environ)
    if refusal:
        raise SystemExit(f'Keychain contract refused: {refusal}')
    repo = Path(__file__).resolve().parents[2]
    with tempfile.TemporaryDirectory(prefix='visor-keychain-') as directory:
        root = Path(directory).resolve()
        source = root/'cli'
        shutil.copytree(repo/'third_party/hypermesh-cli', source)
        contract = source/'cmd/visor-keychain-contract'
        contract.mkdir()
        shutil.copyfile(Path(__file__).with_name('keychain-contract.go'), contract/'main.go')
        binary = root/'keychain-contract'
        subprocess.run(['go', 'build', '-mod=readonly', '-buildvcs=false', '-o', str(binary), './cmd/visor-keychain-contract'],
                       cwd=source, check=True, env=dict(os.environ, CGO_ENABLED='0', GOWORK='off'))
        with isolated_keychain(root/'contract.keychain-db'):
            subprocess.run([str(binary)], check=True, timeout=30,
                           env=dict(os.environ, VISOR_ISOLATED_KEYCHAIN_CONTRACT='1'))


class RunnerContracts(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name) / 'infra-apple-runner.abcd1234'
        temp = root / '_work' / '_temp'
        temp.mkdir(parents=True)
        self.settings = root / '.runner'
        self.env = {
            'GITHUB_ACTIONS': 'true',
            'RUNNER_ENVIRONMENT': 'self-hosted',
            'RUNNER_ARCH': 'ARM64',
            'RUNNER_NAME': 'infra-apple-241a35e7-fd66-4e73-b155-dfe95c2d98d1',
            'RUNNER_TEMP': str(temp),
            'GITHUB_REPOSITORY': 'example/infra',
            'GITHUB_REPOSITORY_ID': '1170063982',
            'GITHUB_WORKFLOW_REF': 'example/infra/.github/workflows/visor-apple-ci.yml@refs/heads/main',
            'GITHUB_EVENT_NAME': 'workflow_dispatch',
        }
        self.config = {'agentName': self.env['RUNNER_NAME'], 'workFolder': '_work', 'ephemeral': True}
        self.settings.write_text(json.dumps(self.config), encoding='utf-8')

    def test_accepts_disposable_mac_and_preserves_hosted_path(self):
        self.assertIsNone(runner_refusal('darwin', self.env))
        self.assertIsNone(runner_refusal('darwin', {
            'GITHUB_ACTIONS': 'true', 'RUNNER_ENVIRONMENT': 'github-hosted',
        }))

    def test_reads_server_settings_casing_without_accepting_conflicts(self):
        server_config = {name[0].upper() + name[1:]: value for name, value in self.config.items()}
        server_config['Ephemeral'] = 'True'
        self.settings.write_text(json.dumps(server_config), encoding='utf-8')
        self.assertIsNone(runner_refusal('darwin', self.env))
        self.settings.write_text(json.dumps(dict(server_config, ephemeral=False)), encoding='utf-8')
        self.assertIsNotNone(runner_refusal('darwin', self.env))

    def test_rejects_other_workflows_and_standing_runner(self):
        for name, value in {
            'GITHUB_ACTIONS': 'false',
            'RUNNER_ENVIRONMENT': '',
            'RUNNER_ARCH': 'X64',
            'RUNNER_NAME': 'macmini-ci-fyberlabs',
            'RUNNER_TEMP': '_work/_temp',
            'GITHUB_REPOSITORY_ID': '1',
            'GITHUB_WORKFLOW_REF': 'example/infra/.github/workflows/visor-apple-ci.yml@refs/heads/topic',
            'GITHUB_EVENT_NAME': 'pull_request',
        }.items():
            with self.subTest(name=name):
                self.assertIsNotNone(runner_refusal('darwin', dict(self.env, **{name: value})))
        self.assertIsNotNone(runner_refusal('linux', self.env))
        self.assertIsNotNone(runner_refusal('darwin', {}))

    def test_requires_matching_ephemeral_registration(self):
        for changes in ({'ephemeral': False}, {'ephemeral': 'false'}, {'ephemeral': '1'}, {'ephemeral': None},
                        {'agentName': 'macmini-ci-fyberlabs'}, {'workFolder': 'elsewhere'}):
            with self.subTest(changes=changes):
                self.settings.write_text(json.dumps(dict(self.config, **changes)), encoding='utf-8')
                self.assertIsNotNone(runner_refusal('darwin', self.env))
        standing_config = dict(self.config)
        del standing_config['ephemeral']
        self.settings.write_text(json.dumps(standing_config), encoding='utf-8')
        self.assertIsNotNone(runner_refusal('darwin', self.env))
        self.settings.write_text('invalid JSON', encoding='utf-8')
        self.assertIsNotNone(runner_refusal('darwin', self.env))
        self.settings.unlink()
        self.assertIsNotNone(runner_refusal('darwin', self.env))

    def test_rejects_redirected_settings(self):
        elsewhere = self.settings.with_name('other-settings')
        self.settings.rename(elsewhere)
        self.settings.symlink_to(elsewhere)
        self.assertIsNotNone(runner_refusal('darwin', self.env))


class CleanupContracts(unittest.TestCase):
    def exercise(self, fail_operation=None, body_fails=False):
        calls = []
        default, search = ['/original keychain'], ['/original keychain', '/other']
        def command(*args):
            nonlocal default, search
            calls.append(args)
            if args[0] == fail_operation:
                raise RuntimeError('fixture failure')
            if args[0] in ('default-keychain', 'list-keychains'):
                if '-s' in args:
                    if args[0] == 'default-keychain': default = list(args[4:])
                    else: search = list(args[4:])
                    return ''
                return ' '.join(shlex.quote(p) for p in (default if args[0] == 'default-keychain' else search))
            return ''
        try:
            with isolated_keychain(Path('/temporary keychain'), command):
                self.assertEqual(default, ['/temporary keychain'])
                self.assertEqual(search, ['/temporary keychain'])
                if body_fails: raise ValueError('body failed')
        except (RuntimeError, ValueError):
            if not (fail_operation or body_fails): raise
        self.assertEqual(default, ['/original keychain'])
        self.assertEqual(search, ['/original keychain', '/other'])
        self.assertEqual(calls[-1], ('delete-keychain', '/temporary keychain'))

    def test_restores_after_success_and_contract_failure(self):
        self.exercise()
        self.exercise(body_fails=True)

    def test_restores_after_setup_failure(self):
        self.exercise(fail_operation='unlock-keychain')

    def test_cleanup_attempts_all_steps_when_default_restore_fails(self):
        calls = []
        current = '/original'
        def command(*args):
            nonlocal current
            calls.append(args)
            if args == ('default-keychain', '-d', 'user', '-s', '/original'):
                raise RuntimeError('restore failure')
            if args[0] in ('default-keychain', 'list-keychains'):
                if '-s' in args:
                    current = args[4]
                    return ''
                return shlex.quote(current)
            return ''
        with self.assertRaisesRegex(RuntimeError, 'cleanup failed'):
            with isolated_keychain(Path('/temporary'), command):
                pass
        self.assertEqual(calls[-2:], [('list-keychains', '-d', 'user', '-s', '/original'),
                                     ('delete-keychain', '/temporary')])


if __name__ == '__main__':
    if sys.argv[1:] == ['--self-test']:
        unittest.main(argv=[sys.argv[0]])
    raise SystemExit(
        'The hyperme-sh/cli release no longer ships internal/session keyring storage; '
        'run --self-test for runner cleanup contracts only.'
    )
