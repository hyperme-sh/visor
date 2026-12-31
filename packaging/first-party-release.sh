#!/usr/bin/env bash
# Resolve and fetch Hyperme first-party GitHub release sources at build time.
set -euo pipefail

usage() {
  echo "usage: first-party-release.sh latest-tag OWNER REPO" >&2
  echo "       first-party-release.sh fetch-source OWNER REPO TAG DEST" >&2
  echo "       first-party-release.sh go-version MODULE_VERSION" >&2
  exit 1
}

latest_tag() {
  local owner=${1:?OWNER is required}
  local repo=${2:?REPO is required}
  python3 - "$owner" "$repo" <<'PY'
import re
import subprocess
import sys

owner, repo = sys.argv[1:3]
url = f"https://github.com/{owner}/{repo}.git"
try:
    lines = subprocess.check_output(
        ["git", "ls-remote", "--tags", url],
        text=True,
        stderr=subprocess.PIPE,
        timeout=120,
    ).splitlines()
except subprocess.CalledProcessError as err:
    sys.exit(f"git tag lookup for {owner}/{repo} failed: {err.stderr.strip() or err}")
best = None
for line in lines:
    _, ref = line.split("\t", 1)
    if not ref.startswith("refs/tags/v") or ref.endswith("^{}"):
        continue
    name = ref.removeprefix("refs/tags/")
    match = re.fullmatch(r"v(\d+)\.(\d+)\.(\d+)", name)
    if match:
        key = tuple(int(part) for part in match.groups())
        if best is None or key > best[0]:
            best = (key, name)
if not best:
    sys.exit(f"no semver release tag found for {owner}/{repo}")
print(best[1])
PY
}

fetch_source() {
  local owner=${1:?OWNER is required}
  local repo=${2:?REPO is required}
  local tag=${3:?TAG is required}
  local dest=${4:?DEST is required}
  if [[ ! "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "TAG must be a semver release tag like v1.2.3" >&2
    exit 1
  fi
  mkdir -p "$dest"
  local archive
  archive=$(mktemp)
  trap 'rm -f "$archive"' RETURN
  curl --proto '=https' --proto-redir '=https' --fail --silent --show-error --location \
    -o "$archive" "https://codeload.github.com/${owner}/${repo}/tar.gz/refs/tags/${tag}"
  tar --extract --gzip --file="$archive" --directory="$dest" --strip-components=1
}

go_version() {
  local module_version=${1:?MODULE_VERSION is required}
  if [[ -z "${GOTOOLCHAIN:-}" ]]; then
    export GOTOOLCHAIN=auto
  fi
  go mod download -json "$module_version" | python3 -c 'import json,sys; print(json.load(sys.stdin)["GoVersion"])'
}

cmd=${1:-}
shift || usage
case "$cmd" in
  latest-tag)
    [[ $# -eq 2 ]] || usage
    latest_tag "$1" "$2"
    ;;
  fetch-source)
    [[ $# -eq 4 ]] || usage
    fetch_source "$1" "$2" "$3" "$4"
    ;;
  go-version)
    [[ $# -eq 1 ]] || usage
    go_version "$1"
    ;;
  *)
    usage
    ;;
esac