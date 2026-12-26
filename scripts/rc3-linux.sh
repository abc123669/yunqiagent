#!/bin/sh
# Run in the extracted source root on a Linux x86_64 build host with rustup.
set -eu
test -f Cargo.lock
test "$(uname -s)" = Linux
test "$(uname -m)" = x86_64
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
export CARGO_INCREMENTAL=0
rustup toolchain install 1.90.0 --profile minimal
rustc +1.90.0 -Vv
cargo +1.90.0 build --locked --release -p yq-cli
bin="${CARGO_TARGET_DIR:-target}/release/yunqiagent"
"$bin" --version
sha256sum "$bin"
