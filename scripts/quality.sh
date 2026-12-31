#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

python3 -B scripts/test_quality.py
python3 -B scripts/test_structure.py
python3 -B scripts/test-measure-build.py
cargo fmt --all --check
lints=(-D warnings -D unsafe_op_in_unsafe_fn -D clippy::undocumented_unsafe_blocks
       -D clippy::dbg_macro -D clippy::todo -D clippy::unimplemented)
cargo clippy --locked --workspace --all-targets -- "${lints[@]}"
cargo clippy --locked -p yq-local --all-targets -- "${lints[@]}"
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps
bash verify_phase1.sh personal
cargo test --locked --workspace
cargo build --locked -p yq-local --bin yunqiagent-local
target=$(cargo metadata --locked --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
python3 scripts/check-cli-surface.py --check "$target/debug"
python3 scripts/measure-personal-recall.py "$target/debug/yunqiagent-local" --filler 64 | python3 scripts/check_resource_contracts.py "$target/debug"
cargo build --locked -p yq-cli --bin yunqiagent --features sqlite
python3 scripts/check-local-bridge.py "$target/debug"
