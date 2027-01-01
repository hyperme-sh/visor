#!/bin/bash
# Build and check the ad-hoc signed native archive used by CI and GitHub Releases.
set -euo pipefail
cd "$(dirname "$0")/../.."
root=$PWD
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
bundle=$(cd "$bundle" && pwd)
cli_stage="$bundle/.build/cli"
conductor_stage="$bundle/.build/conductor"
mkdir -p "$cli_stage" "$conductor_stage"
bash "$root/packaging/build-hypermesh-cli.sh" "$cli_stage"
cp "$cli_stage/hypermesh" "$bundle/libexec/hypermesh"
cp "$cli_stage/bundled-cli-version.txt" "$bundle/bundled-hypermesh-cli-version.txt"
bash "$root/packaging/build-conductor.sh" "$conductor_stage/conductor"
cp "$conductor_stage/conductor" "$bundle/libexec/conductor"
cp "$conductor_stage/bundled-conductor-release-tag.txt" "$bundle/bundled-conductor-release-tag.txt"
cp "$conductor_stage/bundled-conductor-version.txt" "$bundle/bundled-conductor-version.txt"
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