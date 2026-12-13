#!/bin/sh
# Starts Strategy Studio for paper trading only: no deployment can reach a real-money account.
# The master key that encrypts saved tokens is read from the macOS keychain (see
# docs/paper-trading.md); nothing secret is kept in this file. Extra arguments go to Studio,
# for example --import examples/brokers/tradier.json the first time.
set -eu
cd "$(dirname "$0")/.."
if [ -z "${EZTRADING_MASTER_KEY:-}" ] && command -v security >/dev/null 2>&1; then
  EZTRADING_MASTER_KEY="$(security find-generic-password -s eztrading -w 2>/dev/null || true)"
  export EZTRADING_MASTER_KEY
fi
if [ -z "${EZTRADING_MASTER_KEY:-}" ]; then
  echo "No master key: add one to the keychain first (docs/paper-trading.md, step 1)." >&2
  exit 1
fi
if [ ! -x target/release/ezt-studio ]; then
  cargo build --release -p studio
fi
exec target/release/ezt-studio --paper-only "$@"
