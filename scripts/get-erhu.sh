#!/bin/sh
set -eu

install_release() {
    release=https://github.com/mjason/erhu-terminal/releases
    case ${1:-} in
        --help|-h) printf '%s\n' 'Usage: sh get-erhu.sh [--system]' 'Set ERHU_VERSION=vX.Y.Z to install a specific release.'; return ;;
        --system) ;;
        '') ;;
        *) printf 'Unknown argument: %s\n' "$1" >&2; return 2 ;;
    esac
    [ "$#" -le 1 ] || { printf '%s\n' 'Too many arguments' >&2; return 2; }
    arch=$(uname -m)
    case "$(uname -s)/$arch" in
        Linux/x86_64|Linux/aarch64) ;;
        *) printf 'Unsupported platform: %s/%s\n' "$(uname -s)" "$arch" >&2; return 1 ;;
    esac

    tag=${ERHU_VERSION:-}
    if [ -z "$tag" ]; then
        url=$(curl --proto '=https' --proto-redir '=https' -fsSLI -o /dev/null -w '%{url_effective}' "$release/latest")
        tag=${url##*/}
    fi
    case $tag in
        *[!a-zA-Z0-9.+-]*|'') printf 'Invalid release tag: %s\n' "$tag" >&2; return 1 ;;
        v[0-9]*) ;;
        *) printf 'Expected a version such as v0.1.1, got %s\n' "$tag" >&2; return 1 ;;
    esac
    name=erhu-$tag-linux-$arch
    stage=$(mktemp -d)
    trap 'rm -rf -- "$stage"' EXIT
    trap 'exit 1' HUP INT TERM
    (
        cd -- "$stage"
        for asset in "$name.tar.gz" "$name.tar.gz.sha256"; do
            curl --proto '=https' --proto-redir '=https' -fsSL --retry 3 -o "$asset" "$release/download/$tag/$asset"
        done
        read -r digest filename < "$name.tar.gz.sha256"
        [ "$filename" = "$name.tar.gz" ] || { printf '%s\n' 'Unexpected checksum filename' >&2; exit 1; }
        printf '%s  %s\n' "$digest" "$filename" | sha256sum --check --strict -
        tar -xzf "$name.tar.gz"
        "./$name/install.sh" "$@"
    )
}

install_release "$@"
