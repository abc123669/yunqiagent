# Development

Install the pinned Rust toolchain from `rust-toolchain.toml`. Default builds compile the SQLite personal entry; service builds must select `-p yq-cli` / `-p yq-worker`. The optional WASM tests use the toolchain selected by CI.

The executable specification is [scripts/quality.sh](scripts/quality.sh) and the [CI workflows](.github/workflows).

```sh
bash scripts/quality.sh
python3 scripts/migration_history.py <published-base-commit>
PG_BINDIR=/path/to/postgresql/bin bash verify_phase1.sh full
python3 scripts/mutation_local.py --jobs 3 --timeout 300
```

Migrations already published are immutable; append new versions. Keep the personal dependency boundary and CLI contract tests green. Add regressions to actual affected entry points; never use live user credentials, real external Agents, or a production database for automatic tests.

Package changes require their own checked build and recorded source revision. Native and optional-feature CI jobs supplement Linux tests; passing a mock response is not proof that an external provider or managed host is operational.
