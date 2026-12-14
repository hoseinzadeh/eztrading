#!/bin/bash
# Pack a built workspace into the file eztrading-deploy installs.
#   deploy/bundle.sh target/release eztrading.tar.gz
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${1:?usage: bundle.sh <build folder> <output.tar.gz>}"
OUT="${2:?usage: bundle.sh <build folder> <output.tar.gz>}"
stage="$(mktemp -d)"; trap 'rm -rf "$stage"' EXIT

mkdir -p "$stage/bin"
for b in ezt-studio compile srvman datasrv codesrv jobsrv ezt-db cli ordersrv; do
    cp "$BIN/$b" "$stage/bin/"
done
# The C++ runtime is compiled on the server, once per strategy; only the sources travel.
cp -R "$ROOT/package" "$ROOT/pack.sh" "$ROOT/examples" "$stage/"
find "$stage/package" -type f \( -name '*.o' -o -name '*.so' -o -name '*.dylib' \) -delete
# The job server's scheduler is the one library built here.
(cd "$stage/package" && make scheduler SCHEDULER=common/scheduler.cpp >/dev/null)
find "$stage/package" -type f -name '*.o' -delete
git -C "$ROOT" rev-parse --short HEAD 2>/dev/null > "$stage/VERSION" || echo unknown > "$stage/VERSION"
tar -czf "$OUT" -C "$stage" .
echo "$OUT ($(cat "$stage/VERSION"))"
