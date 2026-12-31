#!/usr/bin/env bash
# Local acceptance only. Fail on the first unmet requirement or failing command.
set -euo pipefail
cd "$(dirname "$0")"
mode="${1:-personal}"
if [[ $# -gt 1 || ( "$mode" != personal && "$mode" != full ) ]]; then
  echo "usage: $0 [personal|full]" >&2; exit 2
fi
if [[ "$mode" == full && ! -x "${PG_BINDIR:-/nonexistent}/initdb" ]]; then
  echo "full requires PG_BINDIR with PostgreSQL client/server tools and pgvector; no database was selected." >&2; exit 2
fi
# Keep the caller's compiler cache; never read a real agent profile or connect
# to credentials from the caller's environment. Tests supply their own fixtures.
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/yq-verify.XXXXXXXX")"
trap 'rm -rf -- "$tmp"' EXIT
export HOME="$tmp" USERPROFILE="$tmp" XDG_CONFIG_HOME="$tmp/config" XDG_DATA_HOME="$tmp/data"
unset DATABASE_URL YQ_TEST_DATABASE_URL YQ_LLM_API_KEY YQ_LLM_MODEL YQ_LLM_BASE_URL YQ_LOCAL_DB
cargo test --locked -p yq-local
python3 scripts/test-backup-local.py
if [[ "$mode" == full ]]; then
  cargo test --locked --workspace
  env -u YQ_CASE -u YQ_IDLE_BASELINE -u YQ_IDLE_LOCAL bash scripts/test-slim-postgres.sh
  for suite in legacy extended; do
    env -u YQ_IDLE_BASELINE -u YQ_IDLE_LOCAL YQ_CASE="$suite" bash scripts/test-slim-postgres.sh
  done
fi
printf '%s acceptance passed.\n' "$mode"
