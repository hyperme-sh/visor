"""Publish and promote Visor's signed TEST record and native downloads."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from release_record import (
    ASSET, api, download, git_commit, promotion_notes, publish_asset, publish_record, release,
    release_assets, run, run_context, sha256, verified_record, verify_manifest,
    version_tag, write_manifest,
)

NATIVE_MANIFEST = 'native-release-manifest.json'
CONTAINER = 'ghcr.io/hyperme-sh/hypermesh-visor'


def record_container(source, metadata, output):
    data = json.loads(metadata.read_text())
    if data['source_revision'] != source:
        raise ValueError('Container publication is for a different revision')
    write_manifest(output, source_sha=source, image=data, digest=data['registry_digest'],
                   workflow=run_context())


def record_native(source, tag, directory):
    assets = {path.name: 'sha256:' + sha256(path) for path in sorted(directory.iterdir())
              if path.is_file() and path.name != NATIVE_MANIFEST}
    if 'checksums.txt' not in assets:
        raise ValueError('Expected the qualified native downloads and checksums')
    write_manifest(directory / NATIVE_MANIFEST, source_sha=source, tag=version_tag(tag),
                   assets=assets, workflow=run_context())


def native_release(repo, tag):
    details = release(repo, tag)
    if details:
        return details
    # The public tag endpoint omits drafts. The authenticated CLI can resolve them.
    try:
        release_id = subprocess.check_output(
            ['gh', 'release', 'view', tag, '--repo', repo, '--json', 'databaseId', '--jq', '.databaseId'],
            text=True, stderr=subprocess.PIPE,
        ).strip()
    except subprocess.CalledProcessError as error:
        if error.stderr.strip().lower() != 'release not found':
            raise
        return None
    return api(repo, f'releases/{release_id}')


def publish_native(repo, tag, directory, notes):
    tag = version_tag(tag)
    details = native_release(repo, tag)
    if details and not details['draft']:
        print(f'Preserving existing published release {tag}')
        return
    if not details:
        run('gh', 'release', 'create', tag, '--repo', repo, '--verify-tag',
            '--draft', '--prerelease', '--latest=false', '--generate-notes',
            '--notes-file', str(notes))
        details = native_release(repo, tag)
    if not details or not details['draft'] or not details['prerelease']:
        raise ValueError('Expected a draft TEST prerelease')

    manifest = directory / NATIVE_MANIFEST
    assets = json.loads(manifest.read_text())['assets']
    existing = release_assets(details)
    if existing.keys() - assets.keys() - {NATIVE_MANIFEST}:
        raise ValueError('Draft contains assets outside the native manifest')
    for name, digest in assets.items():
        path = directory / name
        if 'sha256:' + sha256(path) != digest:
            raise ValueError(f'Native download {name} changed after signing')
        publish_asset(repo, tag, path, details)
    if existing.get(NATIVE_MANIFEST) != 'sha256:' + sha256(manifest):
        # A failed attempt can leave a draft manifest for the same assets.
        run('gh', 'release', 'upload', tag, str(manifest), '--repo', repo, '--clobber')
    run('gh', 'release', 'edit', tag, '--repo', repo, '--draft=false', '--prerelease', '--latest=false')



def container_image_ref(image, source):
    ref = image.get('source_tag') or image.get('immutable_tag')
    if image['source_revision'] != source:
        raise ValueError('Unexpected Visor container image reference')
    for tag in ('sha', 'test'):
        expected = f'{CONTAINER}:{tag}-{source}'
        if ref == expected:
            return expected
    raise ValueError('Unexpected Visor container image reference')


def verify_image(tested, source):
    image = tested['image']
    ref = container_image_ref(image, source)
    descriptor = json.loads(run('docker', 'buildx', 'imagetools', 'inspect',
                                '--format', '{{json .Manifest}}', ref))
    if descriptor['digest'] != image['registry_digest'] or descriptor['digest'] != tested['digest']:
        raise ValueError('Visor container image no longer matches the signed manifest')


def verify_native(repo, tag, source, details):
    with tempfile.TemporaryDirectory() as temp:
        path = Path(temp) / NATIVE_MANIFEST
        download(repo, tag, NATIVE_MANIFEST, path)
        native = verify_manifest(repo, path, source, 'release.yml', f'refs/tags/{tag}', {'push'})
        if native['tag'] != tag or native['workflow']['sha'] != source:
            raise ValueError('Native manifest belongs to a different tag')
        assets = release_assets(details)
        if assets.pop(NATIVE_MANIFEST, None) != 'sha256:' + sha256(path) or assets != native['assets']:
            raise ValueError('Published native downloads differ from the signed manifest')


def promote(repo, version):
    tag = version_tag(version)
    details = release(repo, tag)
    if not details or details['draft']:
        raise ValueError(f'{tag} has no published native release')
    source = git_commit(repo, tag)
    tested = verified_record(repo, source, 'container.yml', {'push'})
    if tested['workflow']['sha'] != source:
        raise ValueError('TEST workflow did not run at the selected revision')
    verify_image(tested, source)
    verify_native(repo, tag, source, details)

    latest = api(repo, 'releases/latest', missing=True)
    if latest and latest['tag_name'] == tag:
        print(f'{tag} is already latest')
        return
    previous = version_tag(latest['tag_name'])[1:] if latest else '0.0.0'
    body = promotion_notes(details['body'] or '', previous, tag[1:], source)
    with tempfile.TemporaryDirectory() as temp:
        path = Path(temp) / 'notes.md'
        path.write_text(body)
        # GitHub updates the latest mark and the notes in the same request.
        run('gh', 'release', 'edit', tag, '--repo', repo, '--prerelease=false',
            '--latest', '--notes-file', str(path))


if __name__ == '__main__':
    action, *args = sys.argv[1:]
    repo = os.environ['GITHUB_REPOSITORY']
    source = os.environ['GITHUB_SHA']
    if action == 'container-manifest':
        record_container(source, Path(args[0]), Path(args[1]))
    elif action == 'publish-test-record':
        publish_record(repo, source, Path(args[0]) / ASSET)
    elif action == 'native-manifest':
        record_native(source, args[0], Path(args[1]))
    elif action == 'publish-native':
        publish_native(repo, args[0], Path(args[1]), Path(args[2]))
    elif action == 'promote':
        promote(repo, args[0])
    else:
        raise SystemExit('Unknown release operation')
