# roca-playground

Optional human answering for [La Roca](https://github.com/thellmwhisperer/la-roca).
The executable owns `playground`, `explore`, model selection, local agent CLI
transports, Ollama, SQL repair and result interpretation. Core `exec` and
`query` remain zero-inference reads.

```sh
roca plugin install thellmwhisperer/roca-playground
roca playground "what decisions were made about the format"
roca playground --full "what decisions were made about the format"
roca explore --deep "format"
```

The existing `[models]` configuration and `roca model`, `roca models`, and
`roca login` commands continue through this plugin. Core doctor probes providers
only while the executable is installed. The plugin is an executable-only
schema-1 package under La Roca's `docs/plugins.md` contract.

Build, lint, verify the frozen test inventory, and run the standalone test suite
with Rust 1.93.1 or newer (no Go toolchain or paired core checkout required):

```sh
make check
make package
roca plugin install ./dist/package
```

All unit and acceptance tests run via `cargo test --locked` using synthetic
homes, bundled SQLite, fake local CLI scripts, and local loopback HTTP servers.
`scripts/test-inventory.py` enforces that every active test from the original Go
suite (`tests/port/inventory.tsv`) remains registered and unignored in `cargo test`.

To build a release tarball for the current platform (`dist/roca-playground-v<version>-<platform>.tar.gz`
with `plugin.json`, `roca-playground`, and `checksums.txt`):

```sh
./scripts/dist.sh
```

The plugin supports an opt-in delegation transport: pass `--transport` as its
first argument, for example `roca-playground --transport playground "question"`.
Stdout remains the live command output; stderr carries one JSON envelope with
`stderr` diagnostics, an optional `query` with rows and columns removed, and
`cleaned_sql` when nonempty. Failures retain a nonzero exit status; errors before
a query result is recorded omit `query`. Core owns durable auditing; the plugin
does not append a second call record. Calls without `--transport` keep their
ordinary streams.
