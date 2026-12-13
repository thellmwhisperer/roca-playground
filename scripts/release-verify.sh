#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
version="${1:-${VERSION:-}}"
if [ -z "$version" ]; then
  echo "usage: $0 <vX.Y.Z>" >&2
  exit 1
fi
raw=$(sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' plugin.json | head -n 1)
if [ "v${raw}" != "${version}" ]; then
  echo "plugin.json version v${raw} does not match tag ${version}" >&2
  exit 1
fi
