#!/bin/sh
# Replaces the vendored Scalar API reference with another npm release.
# Usage: ./update.sh <version>, for example ./update.sh 1.87.0
set -eu
version=${1:?usage: ./update.sh <version>}
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"

npm pack --ignore-scripts --silent "@scalar/api-reference@$version" >/dev/null
tgz="scalar-api-reference-$version.tgz"
want=$(npm view "@scalar/api-reference@$version" dist.integrity)
got="sha512-$(openssl dgst -sha512 -binary "$tgz" | base64 | tr -d '\n')"
if [ "$want" != "$got" ]; then
    echo "integrity mismatch: the registry says $want, the download is $got" >&2
    exit 1
fi

tar -xzf "$tgz" package/dist/browser/standalone.js package/LICENSE package/THIRD_PARTY_NOTICES
gzip -9 -n -c package/dist/browser/standalone.js >"$here/scalar.js.gz"
cp package/LICENSE "$here/SCALAR_LICENSE"
cp package/THIRD_PARTY_NOTICES "$here/THIRD_PARTY_NOTICES"
sha=$(shasum -a 256 package/dist/browser/standalone.js | cut -d ' ' -f 1)

# The version query makes browsers fetch the new file despite the year-long cache.
sed -i.bak "s|scalar\.js?v=[^\"]*\"|scalar.js?v=$version\"|" "$here/index.html"
sed -i.bak \
    -e "s#^| Version | .* |\$#| Version | $version |#" \
    -e "s#^| npm integrity | .* |\$#| npm integrity | \`$want\` |#" \
    -e "s#^| SHA-256 of \`standalone.js\` | .* |\$#| SHA-256 of \`standalone.js\` | \`$sha\` |#" \
    "$here/README.md"
rm -f "$here/index.html.bak" "$here/README.md.bak"
echo "Scalar $version is in place. Open /api/v1/docs and check it before committing."
