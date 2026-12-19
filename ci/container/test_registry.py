import json
import subprocess
import unittest
import unittest.mock

from registry import (
    RegistryError,
    imagetools_raw,
    local_image_id,
    lookup_immutable_index,
    manifest_list_digest,
    remote_config_digest,
)


OCI_IMAGE = {
    'schemaVersion': 2,
    'mediaType': 'application/vnd.oci.image.manifest.v1+json',
    'config': {'digest': 'sha256:' + 'a' * 64},
    'layers': [],
}


class RegistryHelperTests(unittest.TestCase):
    def test_local_image_id_uses_docker_inspect_id(self):
        command = unittest.mock.Mock(return_value='sha256:' + 'b' * 64 + '\n')
        self.assertEqual(local_image_id('fixture:local', command), 'sha256:' + 'b' * 64)
        command.assert_called_once_with('image', 'inspect', '--format', '{{.Id}}', 'fixture:local')

    def test_remote_config_digest_parses_raw_oci_json(self):
        command = unittest.mock.Mock(return_value=json.dumps(OCI_IMAGE))
        self.assertEqual(remote_config_digest('ghcr.io/example/app:sha-deadbeef', command),
                         OCI_IMAGE['config']['digest'])
        command.assert_called_once_with('buildx', 'imagetools', 'inspect', '--raw',
                                        'ghcr.io/example/app:sha-deadbeef')

    def test_remote_config_digest_fails_closed_on_malformed_payload(self):
        command = unittest.mock.Mock(return_value='not-json')
        with self.assertRaises(RegistryError):
            remote_config_digest('ghcr.io/example/app:tag', command)

    def test_imagetools_raw_maps_not_found_separately(self):
        error = subprocess.CalledProcessError(1, ['docker'], stderr='manifest unknown')
        command = unittest.mock.Mock(side_effect=error)
        with self.assertRaises(FileNotFoundError):
            imagetools_raw('ghcr.io/example/missing:latest', command)

    def test_imagetools_raw_surfaces_auth_errors(self):
        error = subprocess.CalledProcessError(1, ['docker'], stderr='unauthorized')
        command = unittest.mock.Mock(side_effect=error)
        with self.assertRaises(RegistryError):
            imagetools_raw('ghcr.io/example/private:latest', command)

    def test_lookup_immutable_index_returns_none_when_missing(self):
        error = subprocess.CalledProcessError(1, ['docker'], stderr='manifest unknown')
        command = unittest.mock.Mock(side_effect=error)
        self.assertIsNone(lookup_immutable_index('ghcr.io/example/app', 'a' * 40, command))

    def test_lookup_immutable_index_fails_closed_on_auth_errors(self):
        error = subprocess.CalledProcessError(1, ['docker'], stderr='unauthorized')
        command = unittest.mock.Mock(side_effect=error)
        with self.assertRaises(RegistryError):
            lookup_immutable_index('ghcr.io/example/app', 'a' * 40, command)

    def test_manifest_list_digest_requires_linux_platforms(self):
        index = {
            'schemaVersion': 2,
            'mediaType': 'application/vnd.oci.image.index.v1+json',
            'digest': 'sha256:' + 'e' * 64,
            'manifests': [
                {'digest': 'sha256:' + 'c' * 64, 'platform': {'os': 'linux', 'architecture': 'amd64'}},
                {'digest': 'sha256:' + 'd' * 64, 'platform': {'os': 'linux', 'architecture': 'arm64'}},
            ],
        }
        expected = {'amd64': 'sha256:' + 'c' * 64, 'arm64': 'sha256:' + 'd' * 64}
        self.assertEqual(manifest_list_digest(index, expected), index['digest'])


if __name__ == '__main__':
    unittest.main()