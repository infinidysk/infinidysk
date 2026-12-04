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
