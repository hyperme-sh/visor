"""Contracts for admitting a durable record from a successful signed run."""
import json
from pathlib import Path
import re
import tempfile
import unittest
from unittest.mock import patch

import release_record as record

REPO = 'hyperme-sh/client'
SOURCE = 'a' * 40
CONTEXT = {'run_id': '31', 'run_attempt': '2', 'sha': SOURCE, 'ref': 'refs/heads/main'}
RUN = f'https://github.com/{REPO}/actions/runs/31/attempts/2'


class SignatureTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.path = Path(temp.name) / record.ASSET
        record.write_manifest(self.path, source_sha=SOURCE, workflow=CONTEXT)
        self.qualified = {'path': '.github/workflows/release.yml', 'head_sha': SOURCE,
                          'event': 'push', 'conclusion': 'success'}

    def verify(self, invocation=RUN):
        attestation = {'verificationResult': {'signature': {
            'certificate': {'runInvocationURI': invocation}}}}
        with (patch.object(record, 'run', return_value=json.dumps([attestation])) as gh,
              patch.object(record, 'api', return_value=self.qualified) as api):
            result = record.verify_manifest(REPO, self.path, SOURCE, 'release.yml',
                                            'refs/heads/main', {'push'})
        self.assertIn(f'{REPO}/.github/workflows/release.yml', gh.call_args.args)
        self.assertIn(SOURCE, gh.call_args.args)
        api.assert_called_once_with(REPO, 'actions/runs/31/attempts/2')
        return result

    def test_accepts_exact_successful_run_attempt(self):
        self.assertEqual(self.verify()['source_sha'], SOURCE)

    def test_rejects_attestation_from_a_different_attempt(self):
        with self.assertRaisesRegex(ValueError, 'run attempt'):
            self.verify(RUN.removesuffix('2') + '1')

    def test_rejects_unsuccessful_run(self):
        self.qualified['conclusion'] = 'failure'
        with self.assertRaisesRegex(ValueError, 'did not succeed'):
            self.verify()

    def test_rejects_other_source_before_contacting_github(self):
        with patch.object(record, 'run') as gh, self.assertRaisesRegex(ValueError, 'source'):
            record.verify_manifest(REPO, self.path, 'b' * 40, 'release.yml',
                                   'refs/heads/main', {'push'})
        gh.assert_not_called()

    def test_version_rejects_non_version_ref(self):
        self.assertEqual(record.version_tag('1.2.3'), 'v1.2.3')
        for version in ('main', 'refs/tags/v1.2.3', 'v1.02.3', 'v1.2.3-rc1'):
            with self.subTest(version=version), self.assertRaises(ValueError):
                record.version_tag(version)


class VisorPromotionWorkflowTests(unittest.TestCase):
    def test_promotion_authenticates_to_ghcr_with_read_access_before_verification(self):
        workflow = Path(__file__).resolve().parents[2] / '.github/workflows/promote.yml'
        job = re.search(r'(?ms)^  promote:\n(.*?)(?=^  \S|\Z)', workflow.read_text())
        self.assertIsNotNone(job, 'Expected a promote job')
        self.assertRegex(job[1], r'(?m)^    permissions:\n(?:^      [^\n]*\n)*?^      packages: read$')

        command = '          python3 ci/release/publish.py promote "$VERSION"'
        steps = re.split(r'^      - ', job[1], flags=re.MULTILINE)
        step, = (step for step in steps if command in step.splitlines())
        lines = step.splitlines()
        self.assertIn('        shell: bash', lines)
        self.assertIn('          GH_TOKEN: ${{ github.token }}', lines)
        self.assertIn('          GHCR_USER: ${{ github.actor }}', lines)
        self.assertIn(
            "          printf '%s' \"$GH_TOKEN\" | docker login ghcr.io "
            '--username "$GHCR_USER" --password-stdin\n' + command,
            step,
        )


class VisorPromotionTests(unittest.TestCase):
    def setUp(self):
        self.details = {'draft': False, 'prerelease': True, 'body': 'Release notes.'}
        self.tag = 'v0.3.2'
        self.digest = 'sha256:' + '1' * 64
        self.tested = {'workflow': CONTEXT, 'digest': self.digest, 'image': {
            'source_revision': SOURCE,
            'source_tag': f'ghcr.io/hyperme-sh/hypermesh-visor:sha-{SOURCE}',
            'registry_digest': self.digest,
        }}

    def test_uses_the_source_index_and_refuses_a_retargeted_image(self):
        import publish

        with patch.object(publish, 'run', return_value=json.dumps({'digest': 'changed'})) as docker:
            with self.assertRaisesRegex(ValueError, 'no longer matches'):
                publish.verify_image(self.tested, SOURCE)
        self.assertTrue(docker.call_args.args[-1].endswith(':sha-' + SOURCE))

    def test_rejects_mismatched_tag_before_docker_inspection(self):
        import publish

        image = dict(self.tested['image'], source_tag='ghcr.io/hyperme-sh/hypermesh-visor:latest')
        with patch.object(publish, 'run') as docker:
            with self.assertRaisesRegex(ValueError, 'Unexpected Visor container'):
                publish.verify_image(dict(self.tested, image=image), SOURCE)
        docker.assert_not_called()

    def test_accepts_historical_test_source_tags(self):
        import publish

        historical = dict(self.tested)
        historical['image'] = dict(self.tested['image'])
        historical['image']['source_tag'] = f'ghcr.io/hyperme-sh/hypermesh-visor:test-{SOURCE}'
        with patch.object(publish, 'run', return_value=json.dumps({'digest': self.digest})) as docker:
            publish.verify_image(historical, SOURCE)
        self.assertTrue(docker.call_args.args[-1].endswith(':test-' + SOURCE))

    def test_refuses_unverified_native_packages_before_editing_latest(self):
        import publish

        with (patch.object(publish, 'release', return_value=self.details),
              patch.object(publish, 'git_commit', return_value=SOURCE),
              patch.object(publish, 'verified_record', return_value=self.tested),
              patch.object(publish, 'verify_image'),
              patch.object(publish, 'verify_native', side_effect=ValueError('native download mismatch')),
              patch.object(publish, 'run') as gh,
              self.assertRaisesRegex(ValueError, 'native download mismatch')):
            publish.promote(REPO, self.tag)
        gh.assert_not_called()

    def test_re_marks_latest_and_appends_notes_in_one_edit(self):
        import publish

        def check_edit(*args):
            self.assertEqual(args[:5], ('gh', 'release', 'edit', self.tag, '--repo'))
            self.assertIn('--latest', args)
            self.assertIn('--prerelease=false', args)
            notes = Path(args[-1]).read_text()
            self.assertTrue(notes.startswith(self.details['body']))
            self.assertIn('pointer: prod\nfrom: 0.3.1\nto: 0.3.2', notes)
            self.assertIn('trigger: weekly', notes)

        with (patch.object(publish, 'release', return_value=self.details),
              patch.object(publish, 'git_commit', return_value=SOURCE),
              patch.object(publish, 'verified_record', return_value=self.tested),
              patch.object(publish, 'verify_image'), patch.object(publish, 'verify_native'),
              patch.object(publish, 'api', return_value={'tag_name': 'v0.3.1'}),
              patch.dict('os.environ', {
                  'GITHUB_REPOSITORY': REPO, 'GITHUB_RUN_ID': '31',
                  'GITHUB_ACTOR': 'infra-action-scheduler[bot]'}),
              patch.object(publish, 'run', side_effect=check_edit) as gh):
            publish.promote(REPO, self.tag)
        gh.assert_called_once()
