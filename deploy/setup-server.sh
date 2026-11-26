#!/bin/sh
set -eu
umask 077

usage() {
    printf '%s\n' 'Usage: sh deploy/setup-server.sh --dns hostname' \
        '       sh deploy/setup-server.sh --ip address'
}

case ${1:-} in
    --help|-h) usage; exit 0 ;;
esac
if [ "$#" -ne 2 ]; then
    usage >&2
    exit 2
fi
case $1 in
    --dns) san_type=DNS; invalid='*[!A-Za-z0-9.-]*' ;;
    --ip) san_type=IP; invalid='*[!A-Fa-f0-9:.]*' ;;
    *) usage >&2; exit 2 ;;
esac
case $2 in
    ''|$invalid) printf '%s\n' 'Invalid certificate name or address.' >&2; exit 2 ;;
esac

config=${XDG_CONFIG_HOME:-"$HOME/.config"}/erhu
credentials=$config/credentials
if [ -e "$credentials" ] || [ -L "$credentials" ]; then
    printf 'Credentials already exist at %s\n' "$credentials" >&2
    exit 1
fi

mkdir -p -- "$config"
stage=$(mktemp -d "$config/.credentials.XXXXXX")
trap 'rm -rf -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM

if ! openssl req -x509 -newkey rsa:2048 -noenc -sha256 -days 365 \
    -subj '/CN=Erhu server' \
    -addext "subjectAltName=$san_type:$2" \
    -addext 'basicConstraints=critical,CA:FALSE' \
    -addext 'keyUsage=critical,digitalSignature' \
    -addext 'extendedKeyUsage=serverAuth' \
    -keyout "$stage/server-key.pem" -out "$stage/server-chain.pem" 2>"$stage/openssl.log"
then
    cat "$stage/openssl.log" >&2
    exit 1
fi
rm -- "$stage/openssl.log"
cp -- "$stage/server-chain.pem" "$stage/ca.pem"
openssl rand -hex 32 > "$stage/token"

mv -nT -- "$stage" "$credentials"
if [ -d "$stage" ]; then
    printf 'Credentials already exist at %s\n' "$credentials" >&2
    exit 1
fi
printf 'Created credentials in %s\n' "$credentials"
printf '%s\n' 'Copy ca.pem and token to trusted clients over a secure channel.'
