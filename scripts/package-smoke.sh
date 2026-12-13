#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
make package
./dist/package/roca-playground --help >/dev/null
test -s dist/package/checksums.txt
