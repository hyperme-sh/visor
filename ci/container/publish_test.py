"""Publish already-built native archives to GHCR."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

from image_manifest import validate
from registry import (
    TagCleanup,
    local_image_id,
    manifest_list_digest,
    preflight_immutable_index,
    print_docker_failure,
    remote_config_digest,
)

ARCHES = ('amd64', 'arm64')
DIGEST = r'sha256:[0-9a-f]{64}'


def run(*args):
    try:
        return subprocess.check_output(['docker', *args], text=True, timeout=900,
                                       stderr=subprocess.PIPE)
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
        if isinstance(error, subprocess.CalledProcessError):
            print_docker_failure(error)
        raise


def push_platform(command, tag, arch, sleep=time.sleep):
    for attempt in range(3):
        try:
            command('image', 'push', '--platform', f'linux/{arch}', tag)
            return
        except subprocess.CalledProcessError as error:
            if attempt == 2 or 'unknown blob' not in (error.stderr or '').splitlines():
                raise
            print('Retrying the same platform push after unknown blob', file=sys.stderr)
            sleep((5, 15)[attempt])


def prepare(root, revision):
    if not re.fullmatch(r'[0-9a-f]{40}', revision):
        raise ValueError('A complete source revision is required')
    prepared = []
    for arch in ARCHES:
        folder = root/f'visor-container-{arch}'
        manifest = json.loads((folder/'manifest.json').read_text())
        archive = folder/f'visor-container-{arch}.tar.gz'
        record = manifest.get('archive', {})
        if (manifest.get('schema_version') != 1 or manifest.get('source_revision') != revision
                or manifest.get('platform') != f'linux/{arch}'
                or not re.fullmatch(DIGEST, manifest.get('image_id', ''))
                or record.get('name') != archive.name or archive.is_symlink()
                or record.get('bytes') != archive.stat().st_size):
            raise ValueError('Native archive identity mismatch')
        with archive.open('rb') as stream:
            digest = hashlib.file_digest(stream, 'sha256').hexdigest()
        if digest != record.get('sha256'):
            raise ValueError('Native archive checksum mismatch')
        prepared.append((arch, archive, manifest))
    return prepared


def immutable_tag(repository, revision):
    return f'{repository}:sha-{revision}'


def is_main_tip(revision):
    event = os.environ.get('GITHUB_EVENT_NAME')
    ref = os.environ.get('GITHUB_REF')
    if event != 'push' or ref != 'refs/heads/main':
        return False
    head = os.environ.get('MAIN_HEAD_SHA', '').strip()
    if not head:
        head = run('rev-parse', 'origin/main').strip()
    return revision == head


def publish(root, repository, revision, command=run, cleanup: TagCleanup | None = None):
    if not re.fullmatch(r'ghcr\.io/[a-z0-9][a-z0-9-]*/[a-z0-9][a-z0-9._-]*', repository):
        raise ValueError('Expected a GitHub container repository')
    prepared = prepare(root, revision)
    cleanup = cleanup or TagCleanup(command)
    images = {}
    for arch, archive, manifest in prepared:
        command('image', 'load', '--input', str(archive))
        image_id = manifest['image_id']
        loaded_id = local_image_id(image_id, command)
        loaded = json.loads(command('image', 'inspect', image_id))
        if len(loaded) != 1 or validate(loaded[0], arch, revision)['image_id'] != loaded_id:
            raise ValueError('Loaded image does not match its archive manifest')
        tag = f'{immutable_tag(repository, revision)}-{arch}'
        cleanup.register(tag, image_id)
        command('image', 'tag', image_id, tag)
        push_platform(command, tag, arch)
        if remote_config_digest(tag, command) != loaded_id:
            raise ValueError('Registry image configuration does not match the tested build')
        remote = json.loads(command('buildx', 'imagetools', 'inspect', '--format', '{{json .Manifest}}', tag))
        digest = remote.get('digest', '')
        if not re.fullmatch(DIGEST, digest) or remote.get('manifests'):
            raise ValueError('Expected a single-platform registry image')
        images[arch] = dict(manifest, registry_digest=digest)
    expected = {arch: images[arch]['registry_digest'] for arch in ARCHES}
    source_tag = immutable_tag(repository, revision)
    command('buildx', 'imagetools', 'create', '--tag', source_tag,
            *(f'{repository}@{expected[arch]}' for arch in ARCHES))
    descriptor = json.loads(command('buildx', 'imagetools', 'inspect', '--format', '{{json .Manifest}}', source_tag))
    digest = manifest_list_digest(descriptor, expected)
    updated_latest = False
    if is_main_tip(revision):
        preflight_immutable_index(repository, revision, digest, command)
        command('buildx', 'imagetools', 'create', '--tag', f'{repository}:latest', f'{repository}@{digest}')
        current = json.loads(command('buildx', 'imagetools', 'inspect', '--format', '{{json .Manifest}}',
                                     f'{repository}:latest'))
        if manifest_list_digest(current, expected) != digest:
            raise ValueError(':latest digest mismatch')
        updated_latest = True
    return {
        'schema_version': 1,
        'source_revision': revision,
        'repository': repository,
        'immutable_tag': source_tag,
        'source_tag': source_tag,
        'registry_digest': digest,
        'latest': updated_latest,
        'images': images,
    }


def main():
    if os.environ.get('GITHUB_EVENT_NAME') != 'push' or os.environ.get('GITHUB_REF') != 'refs/heads/main':
        raise SystemExit('Container publication requires a main push workflow')
    root, repository, revision, output = sys.argv[1:]
    result = publish(Path(root), repository, revision)
    Path(output).write_text(json.dumps(result, indent=2) + '\n')
    print('Published immutable index ' + result['registry_digest'])


if __name__ == '__main__':
    main()