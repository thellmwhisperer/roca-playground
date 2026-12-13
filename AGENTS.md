# AGENTS.md

Contributor and agent guidelines for `roca-playground` (standalone Rust crate).

## Commands

- Format check and lint: `make lint` (`cargo fmt --check` and `cargo clippy --all-targets --locked -- -D warnings`)
- Run standalone test suite: `make test` (`cargo test --locked`)
- Verify frozen Go test inventory: `make inventory` (`python3 -B scripts/test-inventory.py`)
- Full gate (lint, tests, inventory, release binary): `make check`
- Package executable plugin into `dist/package/`: `make package`
- Package platform release tarball into `dist/`: `./scripts/dist.sh [platform]`

## Contracts

1. **Zero real model calls in tests.** All tests must stay hermetic: synthetic temp homes, bundled SQLite, loopback fake HTTP servers, and fake local CLI scripts. Never call live network endpoints or touch `~/.roca`.
2. **Release artifact compatibility.** Release tarballs must keep the exact naming and contents expected by `roca plugin install/update`:
   - `roca-playground-v<version>-darwin-arm64.tar.gz`
   - `roca-playground-v<version>-linux-arm64.tar.gz`
   - `roca-playground-v<version>-linux-x64.tar.gz`
   - `roca-playground-v<version>-windows-x64.tar.gz`
   - `checksums.txt`
   Each archive contains `plugin.json`, `roca-playground` (or `roca-playground.exe`), and `checksums.txt`.
3. **Frozen test inventory.** `tests/port/inventory.tsv` pins all 199 Go test declarations from commit `b732ef5`. Never drop or ignore a ported test without an explicit reason in `inventory.tsv` and `scripts/test-inventory.py`.
4. **Public repository hygiene.** Keep commits, tests, fixtures, and docs free of personal paths, usernames, real emails, private data, or non-loopback IP addresses.
