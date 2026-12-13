CARGO ?= cargo
PYTHON ?= python3

.PHONY: build test lint inventory check package

build:
	$(CARGO) build --release --locked
	@mkdir -p bin
	cp target/release/roca-playground bin/roca-playground

test:
	$(CARGO) test --locked

lint:
	$(CARGO) fmt --check
	$(CARGO) clippy --all-targets --locked -- -D warnings

inventory:
	$(PYTHON) -B scripts/test-inventory.py

check: lint test inventory build

package: build
	@mkdir -p dist/package
	cp plugin.json bin/roca-playground dist/package/
	cd dist/package && (command -v sha256sum >/dev/null 2>&1 && sha256sum plugin.json roca-playground || shasum -a 256 plugin.json roca-playground) > checksums.txt
