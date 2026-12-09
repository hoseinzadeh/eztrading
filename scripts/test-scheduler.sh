#!/bin/bash
# Builds the C++ scheduler with its latency test and runs it.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CXX="${CXX:-g++}"
tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
"$CXX" -std=c++20 -O2 -pthread -I"$ROOT/package/inc" \
    "$ROOT/package/common/scheduler.cpp" "$ROOT/package/tests/scheduler_latency.cpp" -o "$tmp/scheduler_latency"
"$tmp/scheduler_latency"
