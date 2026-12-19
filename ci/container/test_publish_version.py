import json
import unittest
from unittest import mock

from publish_version import main, publish

REPOSITORY = 'ghcr.io/hyperme-sh/hypermesh-visor'
REVISION = 'a' * 40
INDEX_DIGEST = 'sha256:' + 'e' * 64
INDEX = {
    'schemaVersion': 2,
    'mediaType': 'application/vnd.oci.image.index.v1+json',
    'digest': INDEX_DIGEST,
    'manifests': [
        {'digest': 'sha256:' + 'c' * 64, 'platform': {'os': 'linux', 'architecture': 'amd64'}},
        {'digest': 'sha256:' + 'd' * 64, 'platform': {'os': 'linux', 'architecture': 'arm64'}},
    ],
}


class VersionTagTests(unittest.TestCase):
    def command(self, calls):
        def call(*args):
            calls.append(args)
            if args[:3] == ('buildx', 'imagetools', 'inspect'):
                if '--raw' in args:
                    return json.dumps({'schemaVersion': 2, 'config': {'digest': INDEX_DIGEST}})
                return json.dumps(INDEX)
            return ''
        return call

    def test_publish_version_tags_existing_immutable_index(self):
        calls = []
        publish(REPOSITORY, 'v0.3.2', REVISION, self.command(calls))
        expected = ('buildx', 'imagetools', 'create', '--tag', REPOSITORY + ':v0.3.2', REPOSITORY + '@' + INDEX_DIGEST)
        self.assertIn(expected, calls)
        self.assertFalse(any(':latest' in str(call) for call in calls))

    def test_main_requires_git_tag_push(self):
        with mock.patch.dict('os.environ', {'GITHUB_REF': 'refs/heads/main', 'GITHUB_SHA': REVISION}), \
                mock.patch('publish_version.publish') as operation:
            with self.assertRaisesRegex(SystemExit, 'git tag push'):
                main()
            operation.assert_not_called()


if __name__ == '__main__':
    unittest.main()