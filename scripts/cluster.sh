#!/bin/bash
# Start or stop a local cluster (srvman starts datasrv, codesrv and jobsrv over SSH).
#   scripts/cluster.sh up [SECONDS_TO_WAIT]   (default 15)
#   scripts/cluster.sh down
# EZT_HOME sets the folder for srvman's log (default ~/.eztrading); EZT_SYSTEM_CONFIG the
# system.toml to use (default system.toml in the repository root). Server logs go to the
# `log_dir` of system.toml on each machine.
# Needs a built workspace (cargo build --workspace), system.toml in the repository root, a database (see
# docs/database.md), `ssh localhost` working without a password, and a market-data provider set up
# for the data server (system.toml `provider` and `import`, or a record added in Studio). To run
# without a real API, set the provider's *_URL variables to a local stand-in under [env] in
# system.toml (see docs/cluster.md).
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
case "${1:-up}" in
  down)
    pkill -x srvman; pkill -x datasrv; pkill -x jobsrv; pkill -x codesrv
    ;;
  up)
    "$0" down; sleep 1
    LOGS="${EZT_HOME:-$HOME/.eztrading}"
    mkdir -p "$LOGS"; rm -f "$LOGS/"*.{out,err,pid} 2>/dev/null
    cd "$ROOT" && (nohup ./target/debug/srvman > "$LOGS/srvman.log" 2>&1 &)
    sleep "${2:-15}"
    echo "srvman log: $LOGS/srvman.log; server logs: <name>.out in each server's log_dir (default ~/.eztrading)"
    ps -eo pid,comm | grep -E "srvman|datasrv|jobsrv|codesrv"
    ;;
  *) echo "usage: $0 up|down"; exit 2 ;;
esac
