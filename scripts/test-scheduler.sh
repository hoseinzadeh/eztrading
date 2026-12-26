#!/bin/bash
# Builds the C++ scheduler with its tests and runs them.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CXX="${CXX:-g++}"
tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
"$CXX" -std=c++20 -O2 -pthread -DSCHEDULER_INTERFACE -I"$ROOT/package/inc" \
    "$ROOT/package/tests/plugin_contents.cpp" -o "$tmp/plugin_contents" -ldl
"$tmp/plugin_contents"
"$CXX" -std=c++20 -O2 -pthread -I"$ROOT/package/inc" \
    "$ROOT/package/common/scheduler.cpp" "$ROOT/package/tests/scheduler_latency.cpp" -o "$tmp/scheduler_latency"
"$tmp/scheduler_latency"
