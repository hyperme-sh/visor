#!/usr/bin/env bash
# Build hypermesh and hm for packaging. Optional HYPERMESH_CLI_SRC overrides sources.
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
out_dir=${1:?output directory is required}
mkdir -p "$out_dir"

module=github.com/hyperme-sh/hypermesh-cli
tag=""

build_binary() {
  local relative=$1
  local output=$2
  if [[ -n "${HYPERMESH_CLI_SRC:-}" ]]; then
    if [[ ! -f "$HYPERMESH_CLI_SRC/go.mod" ]]; then
      echo "HYPERMESH_CLI_SRC must point to hypermesh-cli sources containing go.mod" >&2
      exit 1
    fi
    (cd "$HYPERMESH_CLI_SRC" && CGO_ENABLED=0 go build -mod=readonly -buildvcs=false -trimpath -o "$output" "./$relative")
  else
    local work_dir
    work_dir=$(mktemp -d)
    (
      cd "$work_dir"
      go mod init hypermesh-cli-bundle
      CGO_ENABLED=0 go get "${module}/${relative}@${tag}"
      CGO_ENABLED=0 go build -mod=readonly -buildvcs=false -trimpath -o "$output" "${module}/${relative}"
    )
    rm -rf "$work_dir"
  fi
}

if [[ -n "${HYPERMESH_CLI_SRC:-}" ]]; then
  :
else
  tag=$(first_party_release latest-tag hyperme-sh cli)
  printf '%s\n' "$tag" >"$out_dir/bundled-cli-release-tag.txt"
fi
build_binary cmd/hypermesh "$out_dir/hypermesh"
build_binary cmd/hm "$out_dir/hm"

if [[ ! -x "$out_dir/hypermesh" ]]; then
  echo "hypermesh CLI build did not produce $out_dir/hypermesh" >&2
  exit 1
fi
target_os=${GOOS:-$(go env GOHOSTOS)}
target_arch=${GOARCH:-$(go env GOHOSTARCH)}
if [[ "$target_os" == "$(go env GOHOSTOS)" && "$target_arch" == "$(go env GOHOSTARCH)" ]]; then
  "$out_dir/hypermesh" version >"$out_dir/bundled-cli-version.txt"
elif [[ -f "$out_dir/bundled-cli-release-tag.txt" ]]; then
  printf 'hypermesh %s\n' "$(cat "$out_dir/bundled-cli-release-tag.txt")" >"$out_dir/bundled-cli-version.txt"
else
  echo "cross-built hypermesh requires bundled-cli-release-tag.txt for metadata" >&2
  exit 1
fi