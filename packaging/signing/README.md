# Signing the releases

`release.yml` signs the RPMs with [sign-rpms.sh](sign-rpms.sh), in a job apart from the build, so
that the build scripts of the dependencies never run next to the key.

| Where | What |
|---|---|
| `RPM-GPG-KEY-qemu-dbus-webrtc`, here | The public key, which the users import |
| The secret `RPM_SIGNING_KEY` of the GitHub environment `release` | The secret key, armored, without a passphrase |
| Offline, encrypted | A backup of the secret key, and its revocation certificate |

A release fails if the secret is missing, or if its signatures do not match the public key here.

## Making the key

On a trusted machine, outside the repository:

```
export GNUPGHOME=$(mktemp -d)
gpg --batch --passphrase '' --quick-generate-key 'qemu-dbus-webrtc releases <opensource@ameleo.fr>' rsa4096 sign 3y
gpg --armor --export > RPM-GPG-KEY-qemu-dbus-webrtc
gpg --armor --export-secret-keys | gh secret set RPM_SIGNING_KEY --env release --repo ameleo/qemu-dbus-webrtc
```

Commit the public key here. Back up `$GNUPGHOME` offline (its `openpgp-revocs.d` holds the
revocation certificate), then delete it.

The environment `release` must only accept the tags `v*` (Settings, Environments, Deployment
branches and tags): otherwise a workflow on any branch can read the key.

## Renewing it

Before it expires, extend it from the backup (`gpg --quick-set-expire <fingerprint> 3y`), and
publish the public key again. If the secret key leaks, revoke it, make another, and say so in the
release notes: the users must import the new one.
