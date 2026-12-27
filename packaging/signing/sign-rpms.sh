#!/bin/bash
# Signs RPMs with the key in $RPM_SIGNING_KEY (an armored OpenPGP secret key, without passphrase),
# then checks them against the public key that the users import, next to this script.
set -euo pipefail

public=${RPM_PUBLIC_KEY:-$(dirname "$0")/RPM-GPG-KEY-qemu-dbus-webrtc}
[ $# -gt 0 ] || { echo "usage: $0 <package.rpm>..." >&2; exit 2; }
[ -n "${RPM_SIGNING_KEY:-}" ] || { echo "RPM_SIGNING_KEY is not set" >&2; exit 1; }
[ -s "$public" ] || { echo "no public key: $public" >&2; exit 1; }

work=$(mktemp -d)
export GNUPGHOME=$work/gnupg
trap 'gpgconf --kill all || true; rm -rf "$work"' EXIT
mkdir -m 0700 "$GNUPGHOME"
gpg --batch --quiet --import <<<"$RPM_SIGNING_KEY"
unset RPM_SIGNING_KEY
fingerprint=$(gpg --batch --with-colons --list-secret-keys | awk -F: '$1 == "fpr" {print $10; exit}')

rpmsign --define "_gpg_name $fingerprint" --addsign "$@"

# A key database of its own: the published key alone must be enough. An unsigned package passes
# --checksig with "digests OK".
rpmkeys --dbpath "$work/rpmdb" --import "$public"
for package in "$@"; do
    result=$(rpmkeys --dbpath "$work/rpmdb" --checksig "$package") || { echo "$result" >&2; exit 1; }
    echo "$result"
    [[ $result == *"digests signatures OK" ]] || { echo "not signed: $package" >&2; exit 1; }
done
