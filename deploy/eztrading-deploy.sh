#!/bin/bash
# Install a release on this server without losing what running strategies know.
# Installed by setup-server.sh as /usr/local/sbin/eztrading-deploy and run as root:
#
#   eztrading-deploy <bundle.tar.gz> [--cluster] [--force]
#   eztrading-deploy --rollback
#
# 1. Unpacks the release beside the running one.
# 2. Copies the workspace and has the running and the new version replay every deployment from
#    the copy. If they disagree about any position, cash or process state, nothing is changed.
# 3. Backs up, switches the `current` link and restarts Studio; goes back if it doesn't answer.
#
# The cluster (bots) is left running unless --cluster is given. With it, job servers save each
# bot's state as they stop and the new ones carry on from it.
set -euo pipefail

ROOT="${EZT_ROOT:-/opt/eztrading}"
STATE="${EZT_STATE:-/var/lib/eztrading}"
USER_NAME="${EZT_USER:-eztrading}"
PORT="${EZT_PORT:-8787}"
SYSTEMCTL="${EZT_SYSTEMCTL:-systemctl}"
KEEP=5
WORKSPACE="$STATE/workspace"

say() { echo "==> $*"; }
die() { echo "eztrading-deploy: $*" >&2; exit 1; }
# Everything from a release runs as the service's user, never as root.
as_user() {
    if [ "$(id -un)" = "$USER_NAME" ]; then "$@"; else runuser -u "$USER_NAME" -- "$@"; fi
}
# Point a link somewhere else in one step.
point() { python3 -I -c 'import os,sys; t=sys.argv[2]+".new"; os.path.lexists(t) and os.remove(t); os.symlink(sys.argv[1],t); os.replace(t,sys.argv[2])' "$1" "$2"; }
target_of() { python3 -I -c 'import os,sys; print(os.path.realpath(sys.argv[1]) if os.path.lexists(sys.argv[1]) else "")' "$1"; }
answers() { curl -fsS -m 3 -H 'Host: localhost' "http://127.0.0.1:$PORT/api/auth/status" >/dev/null 2>&1; }
healthy() {
    for _ in $(seq 1 60); do
        # Still answering a few seconds later: not on its way down.
        answers && sleep 5 && answers && return 0
        sleep 1
    done
    return 1
}

[ "$(id -u)" = 0 ] || [ -n "${EZT_ROOT:-}" ] || die "run it as root (sudo)"
# One deploy at a time. The lock lies where only root writes: nothing root opens or removes may
# be in a folder the service's user controls.
if command -v flock >/dev/null; then exec 9>"$ROOT/deploy.lock"; flock -n 9 || die "another deploy is running"; fi

bundle=""; cluster=0; force=0; rollback=0
for a in "$@"; do
    case "$a" in
        --cluster) cluster=1 ;;
        --force) force=1 ;;
        --rollback) rollback=1 ;;
        -*) die "unknown option $a" ;;
        *) bundle="$a" ;;
    esac
done
old="$(target_of "$ROOT/current")"

if [ "$rollback" = 1 ]; then
    release="$(target_of "$ROOT/previous")"
    [ -d "$release" ] || die "there is no previous release"
else
    [ -f "$bundle" ] || die "usage: eztrading-deploy <bundle.tar.gz> [--cluster] [--force] | --rollback"
    release="$ROOT/releases/$(date -u +%Y%m%d-%H%M%S)"
    mkdir -p "$release"
    [ "$(id -u)" = 0 ] && chown "$USER_NAME" "$release"
    # Fed through stdin: the service's user need not be able to read where the bundle lies.
    as_user tar -xzf - -C "$release" --no-same-owner < "$bundle"
    [ -x "$release/bin/ezt-studio" ] || die "the bundle has no bin/ezt-studio"
    # From here on the service cannot change its own programs.
    [ "$(id -u)" = 0 ] && chown -R root:root "$release" && chmod -R go+rX,go-w "$release"
    say "release $(cat "$release/VERSION" 2>/dev/null) unpacked to $release"
fi

# The check: both versions replay the same copy of the workspace.
if [ -n "$old" ] && [ -d "$WORKSPACE" ]; then
    snap="$(as_user mktemp -d "$STATE/snapshot.XXXXXX")"
    trap 'as_user rm -rf "$snap"' EXIT
    as_user cp -Rp "$WORKSPACE/." "$snap/ws"
    say "replaying every deployment with the running version and the new one"
    report="$(mktemp -d)"
    trap 'rm -rf "$report"; as_user rm -rf "$snap"' EXIT
    if as_user "$old/bin/ezt-studio" --dir "$snap/ws" --replay-report > "$report/old.json" 2>/dev/null; then
        as_user "$release/bin/ezt-studio" --dir "$snap/ws" --replay-report > "$report/new.json" || die "the new version could not replay the deployments; nothing was changed"
        if ! diff -u "$report/old.json" "$report/new.json" > "$report/diff"; then
            head -60 "$report/diff"
            [ "$force" = 1 ] || die "the new version would restore different positions or states; nothing was changed (--force to go on)"
            say "going on because of --force"
        fi
        if grep -q '"brokerage": true' "$report/new.json"; then
            say "note: deployments that trade real money come back PAUSED; check the account, then resume them"
        fi
    else
        say "the running version can't report its deployments (first upgrade): not compared"
    fi
    as_user mkdir -p -m 700 "$STATE/backups"
    as_user tar -czf "$STATE/backups/workspace-$(date -u +%Y%m%d-%H%M%S).tar.gz" -C "$snap" ws
    as_user sh -c 'ls -1t "$1"/workspace-*.tar.gz | tail -n +8 | while read -r f; do rm -f "$f"; done' sh "$STATE/backups"
fi

say "switching to $release"
[ -n "$old" ] && [ "$old" != "$release" ] && point "$old" "$ROOT/previous"
point "$release" "$ROOT/current"
"$SYSTEMCTL" restart eztrading-studio
if ! healthy; then
    echo "eztrading-deploy: Studio did not answer" >&2
    if [ -n "$old" ] && [ "$old" != "$release" ]; then
        point "$old" "$ROOT/current"
        "$SYSTEMCTL" restart eztrading-studio
        healthy && die "went back to $old, which answers"
        die "went back to $old, but it doesn't answer either: see journalctl -u eztrading-studio"
    fi
    die "see journalctl -u eztrading-studio"
fi
say "Studio answers"

if [ "$cluster" = 1 ]; then
    say "restarting the cluster (bots save their state and carry on)"
    point "$release" "$ROOT/cluster-current"
    # The order server and the job servers must be the same version.
    "$SYSTEMCTL" is-enabled -q eztrading-orders 2>/dev/null && "$SYSTEMCTL" restart eztrading-orders
    "$SYSTEMCTL" restart eztrading-cluster
elif [ ! -e "$ROOT/cluster-current" ]; then
    point "$release" "$ROOT/cluster-current"
else
    say "the cluster keeps running $(cat "$ROOT/cluster-current/VERSION" 2>/dev/null) (use --cluster to upgrade it)"
fi

# Keep the latest releases, and whatever a link still points to.
used="$(target_of "$ROOT/current") $(target_of "$ROOT/previous") $(target_of "$ROOT/cluster-current")"
ls -1d "$ROOT"/releases/* 2>/dev/null | sort -r | tail -n +$((KEEP + 1)) | while read -r d; do
    case " $used " in *" $(target_of "$d") "*) ;; *) rm -rf "$d" ;; esac
done
say "done"
