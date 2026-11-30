"""Read and verify GitHub TEST records and versioned release assets."""
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

VERSION = re.compile(r'v?(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)')
SHA = re.compile(r'[0-9a-f]{40}')
ASSET = 'tested-release-manifest.json'
WEEKLY_ACTOR = 'infra-action-scheduler[bot]'


def run(*args):
    return subprocess.check_output(args, text=True).strip()


def api(repo, route, *, missing=False):
    result = subprocess.run(['gh', 'api', f'repos/{repo}/{route}'],
                            check=False, capture_output=True, text=True)
    if result.returncode:
        if missing and result.stderr.strip().endswith('(HTTP 404)'):
            return None
        raise RuntimeError(result.stderr.strip())
    return json.loads(result.stdout)


def release(repo, tag):
    return api(repo, f'releases/tags/{tag}', missing=True)


def version_tag(value):
    match = VERSION.fullmatch(value)
    if not match:
        raise ValueError('Expected a version in vX.Y.Z or X.Y.Z form')
    return 'v' + '.'.join(match.groups())


def git_commit(repo, tag):
    return api(repo, f'commits/refs/tags/{tag}')['sha']


def run_context():
    return {key.lower(): os.environ['GITHUB_' + key]
            for key in ('RUN_ID', 'RUN_ATTEMPT', 'SHA', 'REF')}


def write_manifest(path, **fields):
    path.write_text(json.dumps(dict(schema_version=1, **fields), indent=2) + '\n')


def sha256(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def release_assets(details):
    return {asset['name']: asset['digest'] for asset in details['assets']}


def publish_asset(repo, tag, path, details):
    existing = release_assets(details)
    if path.name in existing:
        if existing[path.name] != 'sha256:' + sha256(path):
            raise ValueError(f'Existing {tag} asset {path.name} has different bytes')
        return
    run('gh', 'release', 'upload', tag, str(path), '--repo', repo)


def publish_record(repo, source, path):
    tag = 'test-' + source
    details = release(repo, tag)
    if details is None:
        run('gh', 'release', 'create', tag, '--repo', repo, '--target', source,
            '--title', tag, '--notes', f'Qualified TEST publication of {source}.',
            '--prerelease', '--latest=false')
        details = release(repo, tag)
    if not details or details['draft'] or not details['prerelease'] or git_commit(repo, tag) != source:
        raise ValueError('Unexpected TEST record release identity')
    assets = release_assets(details)
    if assets.keys() - {ASSET}:
        raise ValueError('TEST record has unexpected assets')
    if assets.get(ASSET) != 'sha256:' + sha256(path):
        # The moving TEST image can be rebuilt on a new attempt of this commit.
        run('gh', 'release', 'upload', tag, str(path), '--repo', repo, '--clobber')


def download(repo, tag, asset, destination):
    run('gh', 'release', 'download', tag, '--repo', repo, '--pattern', asset,
        '--output', str(destination))


def verify_manifest(repo, path, source, workflow, expected_ref, events):
    data = json.loads(path.read_text())
    context = data.get('workflow', {})
    run_id, attempt = context.get('run_id', ''), context.get('run_attempt', '')
    if (data.get('schema_version') != 1 or data.get('source_sha') != source
            or not SHA.fullmatch(source) or context.get('ref') != expected_ref
            or not SHA.fullmatch(context.get('sha', ''))
            or not re.fullmatch(r'[1-9][0-9]*', run_id)
            or not re.fullmatch(r'[1-9][0-9]*', attempt)):
        raise ValueError('Manifest source or workflow identity mismatch')

    run_url = f'https://github.com/{repo}/actions/runs/{run_id}'
    invocation = f'{run_url}/attempts/{attempt}'
    attestations = json.loads(run(
        'gh', 'attestation', 'verify', str(path), '--repo', repo,
        '--signer-workflow', f'{repo}/.github/workflows/{workflow}',
        '--source-ref', expected_ref, '--source-digest', context['sha'],
        '--deny-self-hosted-runners', '--format', 'json',
    ))
    if not any(item['verificationResult']['signature']['certificate']
               .get('runInvocationURI', '').casefold() == invocation.casefold() for item in attestations):
        raise ValueError('Attestation does not belong to the recorded workflow run attempt')

    qualified = api(repo, f'actions/runs/{run_id}/attempts/{attempt}')
    if (qualified['path'].split('@', 1)[0] != f'.github/workflows/{workflow}'
            or qualified['head_sha'] != context['sha'] or qualified['event'] not in events
            or qualified['conclusion'] != 'success'):
        raise ValueError('Recorded TEST workflow attempt did not succeed')
    return data


def verified_record(repo, source, workflow, events):
    tag = 'test-' + source
    details = release(repo, tag)
    if not details or details['draft'] or not details['prerelease'] or git_commit(repo, tag) != source:
        raise ValueError(f'Missing durable TEST record {tag}')
    with tempfile.TemporaryDirectory() as temp:
        path = Path(temp) / ASSET
        download(repo, tag, ASSET, path)
        return verify_manifest(repo, path, source, workflow, 'refs/heads/main', events)


def promotion_notes(body, previous, version, source, *, digest=None):
    repo = os.environ['GITHUB_REPOSITORY']
    actor = os.environ['GITHUB_ACTOR']
    trigger = 'weekly' if actor == WEEKLY_ACTOR else actor
    run_url = f"https://github.com/{repo}/actions/runs/{os.environ['GITHUB_RUN_ID']}"
    time = datetime.now(timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')
    fields = {'pointer': 'prod', 'from': previous, 'to': version, 'source_sha': source,
              'test_record': 'test-' + source, 'trigger': trigger, 'run_url': run_url, 'time': time}
    if digest:
        fields['digest'] = digest
    block = '\n'.join(f'{key}: {value}' for key, value in fields.items())
    prefix = body.rstrip() + '\n\n' if body.strip() else ''
    return f'{prefix}```hypermesh-promotion\n{block}\n```\n'
