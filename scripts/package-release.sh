#!/bin/sh
set -eu

if [ "$(uname -s)" != Linux ]; then
    printf '%s\n' 'Release packaging currently supports Linux.' >&2
    exit 1
fi
architecture=$(uname -m)
case $architecture in
    x86_64|aarch64) ;;
    *) printf 'Unsupported release architecture: %s\n' "$architecture" >&2; exit 1 ;;
esac

repo=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
binary=${1:-"$repo/target/release/erhu"}
output=${2:-"$repo/target/dist"}
version=$("$binary" --version)
case $version in
    'erhu '*) version=${version#erhu } ;;
    *) printf 'Unexpected version output: %s\n' "$version" >&2; exit 1 ;;
esac
case $version in
    ''|*[!0-9A-Za-z.+-]*) printf 'Invalid release version: %s\n' "$version" >&2; exit 1 ;;
esac
name=erhu-v$version-linux-$architecture

mkdir -p -- "$output"
stage=$(mktemp -d "$output/.erhu-package.XXXXXX")
trap 'rm -rf -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM

mkdir -p -- "$stage/$name/deploy" "$stage/$name/licenses"
install -m 0755 -- "$binary" "$stage/$name/erhu"
install -m 0755 -- "$repo/install.sh" "$stage/$name/"
install -m 0755 -- "$repo/deploy/setup-server.sh" "$stage/$name/deploy/"
install -m 0644 -- "$repo/deploy/erhu.service" "$stage/$name/deploy/"
install -m 0644 -- "$repo/docs/deployment.md" "$repo/LICENSE" "$stage/$name/"
install -m 0644 -- "$repo/deploy/licenses/zellij.LICENSE" \
    "$repo/crates/erhu/assets/vendor/zjstatus.LICENSE" "$stage/$name/licenses/"

tar -czf "$stage/$name.tar.gz" -C "$stage" "$name"
(
    cd -- "$stage"
    sha256sum "$name.tar.gz" > "$name.tar.gz.sha256"
)
mv -f -- "$stage/$name.tar.gz" "$stage/$name.tar.gz.sha256" "$output/"
printf '%s\n' "$output/$name.tar.gz" "$output/$name.tar.gz.sha256"
