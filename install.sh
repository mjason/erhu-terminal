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
codex_alias=$bin_dir/erhu-codex
if [ -e "$codex_alias" ] || [ -L "$codex_alias" ]; then
    if [ "$(readlink -- "$codex_alias" || true)" != erhu ]; then
        printf 'Existing command conflicts with %s\n' "$codex_alias" >&2
        exit 1
    fi
fi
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
ln -s erhu "$stage/erhu-codex"
mv -fT -- "$stage/erhu" "$destination"
mv -fT -- "$stage/erhu-codex" "$codex_alias"
printf 'Installed %s to %s\n' "$version" "$destination"
