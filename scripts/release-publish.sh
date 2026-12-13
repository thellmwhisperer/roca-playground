#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
version="${1:-${VERSION:-}}"
if [ -z "$version" ]; then
  echo "usage: $0 <vX.Y.Z>" >&2
  exit 1
fi
(cd dist && sha256sum "roca-playground-${version}-"*.tar.gz > checksums.txt)
cat dist/checksums.txt
if gh release view "${version}" >/dev/null 2>&1; then
  gh release upload "${version}" dist/roca-playground-"${version}"-*.tar.gz --clobber
else
  gh release create "${version}" dist/roca-playground-"${version}"-*.tar.gz --title "${version}" --generate-notes
fi
gh release upload "${version}" dist/checksums.txt --clobber
