#!/bin/bash
# Build the release bundle on the same system as the server, so that its programs find the same
# system libraries there (glibc, OpenSSL 1.1 on RHEL 8, OpenSSL 3 on Ubuntu 24.04).
#
#   deploy/build-release.sh [--install-deps | --deps-only] [eztrading.tar.gz]
#
# GitHub runs it in a container of the server's system (see .github/workflows/deploy.yml). By hand:
#   docker run --rm -v "$PWD":/src -w /src almalinux:8 deploy/build-release.sh --install-deps
# --install-deps installs compilers and Rust first: only use it in a throwaway container.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
deps=0; build=1; OUT=eztrading.tar.gz
for a in "$@"; do
    case "$a" in
        --install-deps) deps=1 ;;
        --deps-only) deps=1; build=0 ;;
        -*) echo "unknown option $a" >&2; exit 2 ;;
        *) OUT="$a" ;;
    esac
done
# shellcheck disable=SC1091
. /etc/os-release
case " ${ID:-} ${ID_LIKE:-} " in
    *" rhel "*|*" centos "*|*" fedora "*) OS=el; EL="${VERSION_ID%%.*}" ;;
    *" debian "*|*" ubuntu "*) OS=deb ;;
    *) echo "unsupported system: ${PRETTY_NAME:-unknown}" >&2; exit 1 ;;
esac

if [ "$deps" = 1 ]; then
    if [ "$OS" = el ]; then
        dnf install -y git gcc make perl openssl-devel pkgconf-pkg-config findutils tar gzip
        # The C++ runtime is C++20, newer than RHEL 8's own compiler.
        if [ "$EL" -lt 10 ]; then dnf install -y "gcc-toolset-13-gcc-c++"; else dnf install -y gcc-c++; fi
    else
        export DEBIAN_FRONTEND=noninteractive
        apt-get update -q
        apt-get install -yq git curl ca-certificates build-essential pkg-config libssl-dev clang
    fi
    if ! command -v cargo >/dev/null && [ ! -x "$HOME/.cargo/bin/cargo" ]; then
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
    fi
    # Later steps of a GitHub job find cargo too.
    [ -n "${GITHUB_PATH:-}" ] && echo "$HOME/.cargo/bin" >> "$GITHUB_PATH"
fi
[ "$build" = 1 ] || exit 0

[ -x "$HOME/.cargo/bin/cargo" ] && PATH="$HOME/.cargo/bin:$PATH"
if [ -d /opt/rh/gcc-toolset-13/root/usr/bin ]; then
    PATH="/opt/rh/gcc-toolset-13/root/usr/bin:$PATH"
    # Link the scheduler with the compiler that built it.
    export CLANG=g++
fi
export PATH
git config --global --add safe.directory "$ROOT" 2>/dev/null || true
cd "$ROOT"
cargo build --release --workspace
deploy/bundle.sh target/release "$OUT"
# The release must start here, on the server's own system: every library is found, and Studio
# answers.
check="$(mktemp -d)"; trap 'kill "${pid:-0}" 2>/dev/null || true; rm -rf "$check"' EXIT
tar -xzf "$OUT" -C "$check"
missing="$(find "$check/bin" "$check/package" -type f \( -perm -u+x -o -name '*.so' \) -exec ldd {} \; 2>/dev/null | grep 'not found' || true)"
[ -z "$missing" ] || { echo "missing libraries on this system:" >&2; echo "$missing" >&2; exit 1; }
mkdir "$check/ws"
"$check/bin/ezt-studio" --dir "$check/ws" --port 8799 --stdlib "$check/package/libs" > "$check/studio.log" 2>&1 &
pid=$!
ok=0
for _ in $(seq 1 30); do
    if curl -fsS -m 2 -H 'Host: localhost' http://127.0.0.1:8799/api/auth/status >/dev/null 2>&1; then ok=1; break; fi
    sleep 1
done
[ "$ok" = 1 ] || { cat "$check/studio.log" >&2; echo "the release did not start here" >&2; exit 1; }
echo "the release starts and answers here"
# What the server must have: the newest glibc version that any program needs.
need="$(objdump -T target/release/ezt-studio 2>/dev/null | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -1 || true)"
echo "built on ${PRETTY_NAME:-$ID}${need:+; needs $need or later}"
