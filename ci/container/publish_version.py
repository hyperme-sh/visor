"""Publish an explicit vX.Y.Z container tag for an existing immutable build."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tomllib

from registry import DIGEST, RegistryError, imagetools_raw, print_docker_failure

VERSION = re.compile(r'^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$')
REVISION = re.compile(r'^[0-9a-f]{40}$')


def run(*args):
    try:
        return subprocess.check_output(['docker', *args], text=True, timeout=300,
                                       stderr=subprocess.PIPE)
    except subprocess.CalledProcessError as error:
        print_docker_failure(error)
        raise


def package_version_tag(root: Path | None = None) -> str:
    workspace = root or Path(os.environ.get('GITHUB_WORKSPACE', Path.cwd()))
    with (workspace / 'Cargo.toml').open('rb') as stream:
        version = tomllib.load(stream)['package']['version']
    if not re.fullmatch(r'(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)', version):
        raise ValueError('Cargo.toml version must be vX.Y.Z form')
    return f'v{version}'


def existing_version_digest(repository: str, version: str, command) -> str | None:
    reference = f'{repository}:{version}'
    try:
        descriptor = json.loads(
            command('buildx', 'imagetools', 'inspect', '--format', '{{json .Manifest}}', reference))
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or error.stdout or '')
        if re.search(r'(manifest unknown|not found|name unknown)', detail, re.IGNORECASE):
            return None
        raise
    digest = descriptor.get('digest', '')
    if not DIGEST.fullmatch(digest):
        raise ValueError(f'Existing version tag {reference} has no index digest')
    return digest


def publish(repository: str, version: str, revision: str, command=run,
            *, cargo_tag: str | None = None) -> None:
    if not VERSION.fullmatch(version):
        raise ValueError('Expected a vX.Y.Z version tag')
    if not REVISION.fullmatch(revision):
        raise ValueError('Expected a complete source revision')
    if not re.fullmatch(r'ghcr\.io/[a-z0-9][a-z0-9-]*/[a-z0-9][a-z0-9._-]*', repository):
        raise ValueError('Expected a GitHub container repository')
    if cargo_tag is not None and version != cargo_tag:
        raise ValueError('Git tag does not match the Cargo.toml version at this revision')
    source = f'{repository}:sha-{revision}'
    try:
        imagetools_raw(source, command)
    except FileNotFoundError as error:
        raise ValueError(f'Missing immutable build {source}') from error
    except RegistryError as error:
        raise ValueError(str(error)) from error
    descriptor = json.loads(command('buildx', 'imagetools', 'inspect', '--format', '{{json .Manifest}}', source))
    digest = descriptor.get('digest', '')
    if not DIGEST.fullmatch(digest):
        raise ValueError('Immutable tag is not a registry index')
    bound = existing_version_digest(repository, version, command)
    if bound is not None:
        if bound == digest:
            return
        raise ValueError(f'Refusing to rebind existing version tag {version}')
    command('buildx', 'imagetools', 'create', '--tag', f'{repository}:{version}', f'{repository}@{digest}')
    current = json.loads(command('buildx', 'imagetools', 'inspect', '--format', '{{json .Manifest}}',
                                  f'{repository}:{version}'))
    if current.get('digest') != digest:
        raise ValueError('Version tag digest mismatch')


def main():
    if not os.environ.get('GITHUB_REF', '').startswith('refs/tags/v'):
        raise SystemExit('Version container tags require a vX.Y.Z git tag push')
    repository, version = sys.argv[1:]
    revision = os.environ['GITHUB_SHA']
    publish(repository, version, revision, cargo_tag=package_version_tag())
    print(f'Published {repository}:{version} for {revision}')


if __name__ == '__main__':
    main()