#!/bin/bash
# Build and check the ad-hoc signed native archive used by CI and GitHub Releases.
set -euo pipefail
cd "$(dirname "$0")/../.."
output=${1:?Usage: package-development.sh OUTPUT_DIRECTORY}
[[ ! -e "$output" ]] || { echo 'Output already exists' >&2; exit 1; }
arch=$(uname -m)
[[ $(uname -s) == Darwin && ( $arch == arm64 || $arch == x86_64 ) ]] || { echo 'Expected native Apple Silicon or Intel macOS' >&2; exit 1; }
export MACOSX_DEPLOYMENT_TARGET=${MACOSX_DEPLOYMENT_TARGET:-15.0}
revision=$(git rev-parse HEAD)
mkdir -p "$output"
archive="hypermesh-visor-macos-$arch.zip"
bundle="$output/${archive%.zip}"
mkdir -p "$bundle/bin" "$bundle/libexec"
bash native/macos/build-app.sh "$bundle/Hypermesh Visor Development.app"
cargo build --locked --bin hypermesh-desktop-mcp
cp target/debug/hypermesh-desktop-mcp "$bundle/libexec/"
cargo build --locked -p hypermesh-visor-client --bin hypermesh-acp
cp target/debug/hypermesh-acp "$bundle/libexec/"
# Resolve the destination before entering the vendored CLI source directory.
bundle=$(cd "$bundle" && pwd)
(cd third_party/hypermesh-cli && CGO_ENABLED=0 go build -mod=readonly -buildvcs=false -trimpath -o "$bundle/libexec/hypermesh" ./cmd/hypermesh)
# Match the verified Conductor source used by the Linux downloads.
conductor_revision=$(sed -n 's/^conductor_revision=//p' packaging/package.sh)
conductor_sha256=$(sed -n 's/^conductor_sha256=//p' packaging/package.sh)
[[ $conductor_revision =~ ^[a-f0-9]{40}$ && $conductor_sha256 =~ ^[a-f0-9]{64}$ ]] || { echo 'Invalid Conductor source pin' >&2; exit 1; }
source_dir=$(mktemp -d)
trap 'rm -rf "$source_dir"' EXIT
curl --proto '=https' --proto-redir '=https' --fail --silent --show-error --location "https://codeload.github.com/hyperme-sh/conductor/tar.gz/$conductor_revision" -o "$source_dir/source.tar.gz"
printf '%s  %s\n' "$conductor_sha256" "$source_dir/source.tar.gz" | shasum -a 256 -c -
tar -xzf "$source_dir/source.tar.gz" -C "$source_dir" --strip-components=1
(cd "$source_dir" && CGO_ENABLED=0 go build -mod=readonly -buildvcs=false -trimpath -o "$bundle/libexec/conductor" ./cmd/conductor)
printf '%s\n' "$conductor_revision" > "$bundle/conductor-source-revision"
printf '%s\n' "$conductor_sha256" > "$bundle/conductor-source-archive.sha256"
swiftc -O -target "$arch-apple-macos$MACOSX_DEPLOYMENT_TARGET" native/macos/Launcher.swift -o "$bundle/libexec/hypermesh-visor"
codesign --force --sign - --options runtime --identifier sh.hyperme.visor.launcher "$bundle/libexec/hypermesh-visor"
"$bundle/libexec/hypermesh-visor" --self-test
for program in hypermesh hypermesh-desktop-mcp hypermesh-acp conductor hypermesh-visor; do
  cp native/macos/launch-tool.sh "$bundle/bin/$program"
  chmod 755 "$bundle/bin/$program"
done
cp native/macos/DISTRIBUTION.md "$bundle/README.md"
printf '%s\n' "$revision" > "$bundle/source-revision"
python3 native/macos/test-package.py --manifest "$bundle"
python3 native/macos/test-package.py "$bundle"
ditto -c -k --sequesterRsrc --keepParent "$bundle" "$output/$archive"
(cd "$output" && shasum -a 256 "$archive" > "$archive.sha256")
