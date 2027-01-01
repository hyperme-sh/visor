#!/usr/bin/env bash
# Build conductor from the latest hyperme-sh/conductor release. Optional CONDUCTOR_SRC overrides.
set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
first_party_release() {
  if [[ -x "$script_dir/first-party-release.sh" ]]; then
    "$script_dir/first-party-release.sh" "$@"
  elif [[ -x "$script_dir/../packaging/first-party-release.sh" ]]; then
    "$script_dir/../packaging/first-party-release.sh" "$@"
  else
    echo "first-party-release.sh is required" >&2
    exit 1
  fi
}
out_bin=${1:?output binary path is required}
mkdir -p "$(dirname "$out_bin")"

tag=""
src_dir=""
license=""

if [[ -n "${CONDUCTOR_SRC:-}" ]]; then
  if [[ ! -f "$CONDUCTOR_SRC/go.mod" ]]; then
    echo "CONDUCTOR_SRC must point to conductor sources containing go.mod" >&2
    exit 1
  fi
  src_dir=$(cd "$CONDUCTOR_SRC" && pwd)
else
  tag=$(first_party_release latest-tag hyperme-sh conductor)
  src_dir=$(mktemp -d)
  trap 'rm -rf -- "$src_dir"' EXIT
  first_party_release fetch-source hyperme-sh conductor "$tag" "$src_dir"
fi

export CONDUCTOR_LICENSE="$src_dir/LICENSE"
(
  cd "$src_dir"
  CGO_ENABLED=0 go build -buildvcs=false -mod=readonly -trimpath -o "$out_bin" ./cmd/conductor
)

meta_dir=$(dirname "$out_bin")
cp "$src_dir/LICENSE" "$meta_dir/conductor-LICENSE"
if [[ -n "$tag" ]]; then
  printf '%s\n' "$tag" >"$meta_dir/bundled-conductor-release-tag.txt"
  printf 'conductor %s\n' "$tag" >"$meta_dir/bundled-conductor-version.txt"
fi