#!/bin/sh
set -eu
cd "$(dirname "$0")/.."

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$@"
  else
    shasum -a 256 "$@"
  fi
}

version="${VERSION:-}"
if [ -z "$version" ]; then
  raw_version=$(sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' plugin.json | head -n 1)
  version="v${raw_version}"
fi

platform="${1:-}"
if [ -z "$platform" ]; then
  os=$(uname -s | tr '[:upper:]' '[:lower:]')
  arch=$(uname -m)
  case "$os" in
    darwin) os=darwin ;;
    linux) os=linux ;;
    mingw*|msys*|cygwin*) os=windows ;;
  esac
  case "$arch" in
    x86_64|amd64) arch=x64 ;;
    aarch64|arm64) arch=arm64 ;;
  esac
  platform="${os}-${arch}"
fi

binary=roca-playground
case "$platform" in
  windows-*) binary=roca-playground.exe ;;
esac

cargo build --release --locked
mkdir -p dist
package="dist/package-${platform}"
rm -rf "$package"
mkdir -p "$package"
cp "target/release/${binary}" "${package}/${binary}"
cp plugin.json "${package}/plugin.json"
(cd "$package" && sha256_file plugin.json "$binary" > checksums.txt)

archive="dist/roca-playground-${version}-${platform}.tar.gz"
tar -czf "$archive" -C "$package" plugin.json "$binary" checksums.txt
(cd dist && sha256_file "roca-playground-${version}-"*.tar.gz > checksums.txt)
