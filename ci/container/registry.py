"""Registry helpers for Visor container publication."""
from __future__ import annotations

import atexit
import json
import re
import subprocess
import sys
from typing import Callable

DIGEST = re.compile(r'sha256:[0-9a-f]{64}')
NOT_FOUND = re.compile(r'(manifest unknown|not found|name unknown)', re.IGNORECASE)


class RegistryError(RuntimeError):
    """Registry inspection failed for a reason other than a missing tag."""


class TagCleanup:
    """Remove local Docker tags even when publication fails mid-flight."""

    def __init__(self, command: Callable[..., str] | None = None):
        self._command = command or _docker
        self._tags: list[str] = []
        atexit.register(self.cleanup)

    def register(self, *tags: str) -> None:
        for tag in tags:
            if tag and tag not in self._tags:
                self._tags.append(tag)

    def cleanup(self) -> None:
        for tag in list(self._tags):
            try:
                self._command('image', 'rm', '-f', tag)
            except subprocess.CalledProcessError:
                # Best-effort cleanup; publication already failed or finished.
                pass
        self._tags.clear()


def _docker(*args: str) -> str:
    try:
        return subprocess.check_output(['docker', *args], text=True, stderr=subprocess.PIPE)
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or error.stdout or '').strip()
        raise RegistryError(detail or f'docker {" ".join(args)} failed') from error


def local_image_id(image: str, command: Callable[..., str] | None = None) -> str:
    command = command or _docker
    image_id = command('image', 'inspect', '--format', '{{.Id}}', image).strip()
    if not DIGEST.fullmatch(image_id):
        raise ValueError('Local image ID is not a config digest')
    return image_id


def imagetools_raw(reference: str, command: Callable[..., str] | None = None) -> dict:
    command = command or _docker
    try:
        payload = command('buildx', 'imagetools', 'inspect', '--raw', reference)
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or error.stdout or '')
        if NOT_FOUND.search(detail):
            raise FileNotFoundError(reference) from error
        raise RegistryError(detail.strip() or f'imagetools inspect failed for {reference}') from error
    try:
        value = json.loads(payload)
    except json.JSONDecodeError as error:
        raise RegistryError(f'Malformed OCI descriptor for {reference}') from error
    if not isinstance(value, dict):
        raise RegistryError(f'Expected a JSON object for {reference}')
    return value


def remote_config_digest(reference: str, command: Callable[..., str] | None = None) -> str:
    descriptor = imagetools_raw(reference, command)
    if descriptor.get('schemaVersion') != 2:
        raise RegistryError(f'Unexpected schema for {reference}')
    config = descriptor.get('config')
    if not isinstance(config, dict):
        raise RegistryError(f'Missing config for {reference}')
    digest = config.get('digest', '')
    if not DIGEST.fullmatch(digest):
        raise RegistryError(f'Missing config digest for {reference}')
    return digest


def manifest_list_digest(descriptor: dict, expected: dict[str, str]) -> str:
    if (descriptor.get('schemaVersion') != 2
            or descriptor.get('mediaType') not in ('application/vnd.oci.image.index.v1+json',
                                                    'application/vnd.docker.distribution.manifest.list.v2+json')
            or not DIGEST.fullmatch(descriptor.get('digest', ''))):
        raise ValueError('Invalid registry image index')
    manifests = descriptor.get('manifests', [])
    actual: dict[str, str] = {}
    arches = frozenset(expected)
    for entry in manifests:
        platform = entry.get('platform', {})
        arch = platform.get('architecture')
        if platform.get('os') != 'linux' or arch not in arches or arch in actual:
            raise ValueError('Unexpected registry image platform')
        digest = entry.get('digest', '')
        if not DIGEST.fullmatch(digest):
            raise ValueError('Invalid platform digest in index')
        actual[arch] = digest
    if actual != expected:
        raise ValueError('Registry image index does not match native builds')
    return descriptor['digest']


def inspect_index_manifest(reference: str, command: Callable[..., str] | None = None) -> dict:
    command = command or _docker
    try:
        descriptor = json.loads(
            command('buildx', 'imagetools', 'inspect', '--format', '{{json .Manifest}}', reference))
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or error.stdout or '')
        if NOT_FOUND.search(detail):
            raise FileNotFoundError(reference) from error
        raise RegistryError(detail.strip() or f'imagetools inspect failed for {reference}') from error
    if not descriptor.get('manifests'):
        raise RegistryError(f'Expected a multi-arch index at {reference}')
    return descriptor


def lookup_immutable_index(repository: str, revision: str,
                           command: Callable[..., str] | None = None) -> dict | None:
    reference = f'{repository}:sha-{revision}'
    try:
        return inspect_index_manifest(reference, command)
    except FileNotFoundError:
        return None


def index_platform_digests(descriptor: dict, arches: tuple[str, ...] = ('amd64', 'arm64')) -> dict[str, str]:
    manifests = descriptor.get('manifests', [])
    actual: dict[str, str] = {}
    for entry in manifests:
        platform = entry.get('platform', {})
        arch = platform.get('architecture')
        if platform.get('os') != 'linux' or arch not in arches or arch in actual:
            continue
        digest = entry.get('digest', '')
        if DIGEST.fullmatch(digest):
            actual[arch] = digest
    if frozenset(actual) != frozenset(arches):
        raise ValueError('Immutable index is missing expected platforms')
    return actual


def preflight_immutable_index(repository: str, revision: str, expected_digest: str,
                              command: Callable[..., str] | None = None) -> None:
    reference = f'{repository}:sha-{revision}'
    descriptor = inspect_index_manifest(reference, command)
    digest = descriptor.get('digest', '')
    if not DIGEST.fullmatch(digest) or digest != expected_digest:
        raise ValueError(f'Immutable tag {reference} is missing or has the wrong digest')


def print_docker_failure(error: subprocess.CalledProcessError) -> None:
    for stream in (error.stdout, error.stderr):
        if isinstance(stream, bytes):
            stream = stream.decode('utf-8', errors='replace')
        for line in (stream or '')[-8192:].splitlines():
            print('docker: ' + ''.join(c for c in line if c.isprintable()), file=sys.stderr)