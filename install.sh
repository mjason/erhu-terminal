#!/bin/sh
set -eu

usage() {
    printf '%s\n' 'Usage: sh install.sh [--system] [ERHU_BINARY]' \
        'Default destination: ~/.local/bin/erhu' \
        'With --system: /usr/local/bin/erhu (run with sudo)'
}

bin_dir=$HOME/.local/bin
case ${1:-} in
    --help|-h) usage; exit 0 ;;
    --system) bin_dir=/usr/local/bin; shift ;;
esac
if [ "$#" -gt 1 ]; then
    usage >&2
    exit 2
fi

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
binary=${1:-"$script_dir/erhu"}
if [ "$#" -eq 0 ] && [ ! -f "$binary" ]; then
    binary=$script_dir/target/release/erhu
fi
if [ ! -f "$binary" ]; then
    printf 'Erhu binary not found: %s\n' "$binary" >&2
    exit 1
fi

mkdir -p -- "$bin_dir"
destination=$bin_dir/erhu
stage=$(mktemp -d "$bin_dir/.erhu-install.XXXXXX")
trap 'rm -rf -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM

install -m 0755 -- "$binary" "$stage/erhu"
version=$("$stage/erhu" --version)
case $version in
    'erhu '[0-9]*) ;;
    *) printf 'Unexpected version output: %s\n' "$version" >&2; exit 1 ;;
esac

if [ -e "$destination" ]; then
    install -m 0755 -- "$destination" "$stage/previous"
    mv -fT -- "$stage/previous" "$destination.previous"
fi
mv -fT -- "$stage/erhu" "$destination"
if [ "$(readlink -- "$bin_dir/erhu-codex" 2>/dev/null || true)" = erhu ]; then
    rm -- "$bin_dir/erhu-codex"
fi
printf 'Installed %s to %s\n' "$version" "$destination"
