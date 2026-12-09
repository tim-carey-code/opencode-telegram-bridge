#!/usr/bin/env bash
# Package a release build: package.sh <version> <target-label> [binary]
# Writes dist/opencode-telegram-<version>-<label>.tar.gz and a matching .sha256 (checksum of the tarball).
set -euo pipefail
version="${1:?version, for example 0.2.0}"
label="${2:?target label, for example x86_64-linux}"
bin="${3:-target/release/opencode-telegram}"
name="opencode-telegram-${version}-${label}"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/$name" dist
install -m755 "$bin" "$stage/$name/opencode-telegram"
cp LICENSE README.md "$stage/$name/"
cp -r contrib examples "$stage/$name/"
rm -rf "$stage/$name/contrib/release"
tar -C "$stage" -czf "dist/$name.tar.gz" "$name"
(cd dist && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
echo "dist/$name.tar.gz"
