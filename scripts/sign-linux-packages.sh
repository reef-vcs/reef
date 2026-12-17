#!/usr/bin/env bash
# Signs the release's Linux packages and checksums (R3.41, d3): each .rpm gets an RPM header
# signature from rpmsign, each .deb a detached ASCII-armored .asc, SHA256SUMS is rewritten to
# include the packages and signed as SHA256SUMS.asc, and everything verifies against the public
# key written to <dist>/reef-release.asc. Prints the signing key's fingerprint and nothing secret.
#
#   scripts/sign-linux-packages.sh <dist>
#
# With RELEASE_KEY=true (a publish, or a release_key workflow_dispatch), all three of
# LINUX_SIGNING_KEY, LINUX_SIGNING_PASSPHRASE and LINUX_SIGNING_KEY_ID are required before anything
# is signed; the key is imported from stdin and its fingerprint must equal LINUX_SIGNING_KEY_ID and
# the committed packaging/linux/reef-release.asc, whose contents are copied to
# <dist>/reef-release.asc. Without it (pull requests and ordinary dry runs), a throwaway RSA 4096
# key is generated and exported to <dist>/reef-release.asc; nothing it signs is ever published.
#
# Never run with `set -x`: the key and passphrase live in the environment.

set -euo pipefail

dist_arg=${1:?usage: $0 <dist>}
dist=$(cd "$dist_arg" && pwd)
root=$(cd "$(dirname "$0")/.." && pwd)
public_key="$root/packaging/linux/reef-release.asc"

release_key=${RELEASE_KEY:-false}
case "$release_key" in
    true | 1) release_key=true ;;
    false | 0) release_key=false ;;
    *)
        echo "error: RELEASE_KEY must be true or false, not '$release_key'" >&2
        exit 1
        ;;
esac
if [[ "$release_key" == true ]]; then
    missing=()
    [[ -z "${LINUX_SIGNING_KEY:-}" ]] && missing+=(LINUX_SIGNING_KEY)
    [[ -z "${LINUX_SIGNING_PASSPHRASE:-}" ]] && missing+=(LINUX_SIGNING_PASSPHRASE)
    [[ -z "${LINUX_SIGNING_KEY_ID:-}" ]] && missing+=(LINUX_SIGNING_KEY_ID)
    if [[ ${#missing[@]} -gt 0 ]]; then
        echo "error: RELEASE_KEY=true requires ${missing[*]}; refusing to sign with a throwaway key" >&2
        exit 1
    fi
fi

: "${RUNNER_TEMP:?RUNNER_TEMP must be set to a scratch directory}"
GNUPGHOME=$(mktemp -d "$RUNNER_TEMP/gnupg.XXXXXX")
export GNUPGHOME
chmod 700 "$GNUPGHOME"
scratch=$(mktemp -d "$RUNNER_TEMP/sign-verify.XXXXXX")
chmod 700 "$scratch"
trap 'gpgconf --kill all >/dev/null 2>&1 || true; rm -rf "$GNUPGHOME" "$scratch"' EXIT

secret_fpr() {
    gpg --batch --with-colons --list-secret-keys --with-fingerprint |
        awk -F: '$1 == "fpr" { print $10; exit }'
}

key_fpr() {
    gpg --batch --with-colons --show-keys --with-fingerprint "$1" |
        awk -F: '$1 == "fpr" { print $10; exit }'
}

if [[ -n "${LINUX_SIGNING_KEY:-}" ]]; then
    printf '%s\n' "$LINUX_SIGNING_KEY" | gpg --batch --quiet --import
    fpr=${LINUX_SIGNING_KEY_ID:?LINUX_SIGNING_KEY_ID must be set with LINUX_SIGNING_KEY}
    (umask 077 && printf '%s' "${LINUX_SIGNING_PASSPHRASE:-}" >"$GNUPGHOME/passphrase")
    unset LINUX_SIGNING_KEY LINUX_SIGNING_PASSPHRASE LINUX_SIGNING_KEY_ID
    if [[ ! "$fpr" =~ ^[0-9A-Fa-f]{40}$ ]]; then
        echo "error: LINUX_SIGNING_KEY_ID must be a full 40-hex-digit fingerprint" >&2
        exit 1
    fi
    imported=$(secret_fpr)
    if [[ "$imported" != "$fpr" ]]; then
        echo "error: imported secret key fingerprint $imported does not match LINUX_SIGNING_KEY_ID $fpr" >&2
        exit 1
    fi
    if [[ ! -f "$public_key" ]]; then
        echo "error: $public_key is missing; commit the release public key before signing a release" >&2
        exit 1
    fi
    committed=$(key_fpr "$public_key")
    if [[ "$committed" != "$fpr" ]]; then
        echo "error: $public_key fingerprint $committed does not match LINUX_SIGNING_KEY_ID $fpr" >&2
        exit 1
    fi
    cp "$public_key" "$dist/reef-release.asc"
else
    gpg --batch --passphrase '' --quick-generate-key \
        'Reef dry run, not a release key <dry-run@invalid>' rsa4096 sign 1d
    (umask 077 && : >"$GNUPGHOME/passphrase")
    fpr=$(secret_fpr)
    gpg --batch --armor --export "$fpr" >"$dist/reef-release.asc"
fi
printf 'signing key %s\n' "$fpr"

shopt -s nullglob
debs=("$dist"/*.deb)
rpms=("$dist"/*.rpm)
if [[ ${#debs[@]} -eq 0 || ${#rpms[@]} -eq 0 ]]; then
    echo "error: $dist must hold at least one .deb and one .rpm" >&2
    exit 1
fi

for rpm in "${rpms[@]}"; do
    rpmsign --addsign \
        --define "_gpg_name $fpr" \
        --define "_gpg_path $GNUPGHOME" \
        --define "_gpg_digest_algo sha256" \
        --define "_gpg_sign_cmd_extra_args --batch --pinentry-mode loopback --passphrase-file $GNUPGHOME/passphrase" \
        "$rpm"
done

sign_detached() {
    gpg --batch --yes --pinentry-mode loopback --passphrase-file "$GNUPGHOME/passphrase" \
        --local-user "$fpr" --armor --detach-sign --output "$1.asc" "$1"
}

for deb in "${debs[@]}"; do
    sign_detached "$deb"
done

(
    cd "$dist"
    sha256sum ./*.tar.gz ./*.mcpb ./*.dmg ./*.deb ./*.rpm ./*-schema.json ./*-api.binpb |
        sed 's| \./| |' >SHA256SUMS
)
sign_detached "$dist/SHA256SUMS"

# Verify against <dist>/reef-release.asc alone, in a fresh keyring and rpm database.
gpgv_home="$scratch/gpgv"
mkdir -m 700 "$gpgv_home"
gpg --batch --homedir "$gpgv_home" --dearmor <"$dist/reef-release.asc" >"$scratch/reef.gpg"
for asc in "$dist"/*.deb.asc "$dist/SHA256SUMS.asc"; do
    gpgv --homedir "$gpgv_home" --keyring "$scratch/reef.gpg" "$asc" "${asc%.asc}"
done
rpmdb="$scratch/rpmdb"
mkdir -m 700 "$rpmdb"
rpmkeys --dbpath "$rpmdb" --import "$dist/reef-release.asc"
for rpm in "${rpms[@]}"; do
    out=$(rpmkeys --dbpath "$rpmdb" -K "$rpm" 2>&1) || {
        echo "$out" >&2
        echo "error: $rpm did not verify against $dist/reef-release.asc" >&2
        exit 1
    }
    echo "$out"
    if ! grep -Fq "signatures OK" <<<"$out"; then
        echo "error: $rpm did not report signatures OK against $dist/reef-release.asc" >&2
        exit 1
    fi
done
