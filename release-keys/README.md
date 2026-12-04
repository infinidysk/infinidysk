# Release keys

Every `*.pub` file in this folder is a [minisign](https://jedisct1.github.io/minisign/) public key that signs infinidysk release archives.

- The release workflow signs each `infinidysk-<tag>-linux-<arch>.tar.gz` and uploads the signature beside it as `<archive>.minisig`.
- infinidysk embeds every key in this folder at build time. An in-app update installs an archive only when one of these keys signed it.
- A build with no key here never updates itself.

Check a download by hand:

```sh
minisign -Vm infinidysk-<tag>-linux-<arch>.tar.gz -p <key>.pub
```

Only public keys belong here. A private key never enters the repository.

## Changing the keys

A key in this folder can sign an update for every install that runs the release archive. Only the maintainer adds or removes a key here.

The release workflow checks each signature against every key in this folder. Exactly one key must accept it. After a change to a key or to the signing secret, run the **Release signing check** workflow. It signs a throwaway file and runs the same check, and it requires that the secret is the key of `ci.pub`, so a wrong secret shows before a release.

That check uses the keys of the commit being released. An install trusts the keys of the release it runs, not these. So a new key takes two releases:

1. Add the new `.pub` file. Keep signing with a key the installs already trust, and release.
2. Sign with the new key only in a later release. Remove the old `.pub` file in that release or later.

An install older than step 1 then cannot check the update and stays on its version. Its user updates once by hand.

If the CI key leaks, remove `ci.pub` and sign with `backup.key` (`RELEASE_SIGNING=offline`). Every install already trusts that key.
