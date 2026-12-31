#!/usr/bin/env bash
# Populate vendor/s3rch-forum-ui from the latest FyberLabs/s3r.ch semver release.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
tag=$("$root/packaging/first-party-release.sh" latest-tag FyberLabs s3r.ch)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git clone --depth 1 --branch "$tag" https://github.com/FyberLabs/s3r.ch.git "$work"
python3 "$(dirname "$0")/sync-forum-ui.py" "$work"