#!/bin/bash
# Stop the cluster's servers and wait for them. A job server writes its bots' state on SIGTERM.
me="$(id -un)"
for name in jobsrv datasrv codesrv; do pkill -TERM -u "$me" -x "$name"; done
for _ in $(seq 1 40); do
    pgrep -u "$me" -x 'jobsrv|datasrv|codesrv' >/dev/null || exit 0
    sleep 1
done
for name in jobsrv datasrv codesrv; do pkill -KILL -u "$me" -x "$name"; done
exit 0
