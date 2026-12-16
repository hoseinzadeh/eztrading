#!/bin/bash
# Stand-in for ssh when every cluster server runs on this machine. Installed by setup-server.sh
# --with-cluster as /usr/local/bin/eztrading-local-shell and named by `ssh` in system.toml.
#
# srvman calls it the way it calls ssh:  [options] user@host command...
# It runs the command here, as the same user, in that user's home folder, with bash. So the
# servers it starts stay inside eztrading-cluster.service and its memory and CPU limits, and no
# SSH key that can log in to this machine is needed. For servers on other machines, use ssh.
set -euo pipefail
die() { echo "eztrading-local-shell: $*" >&2; exit 255; }

# ssh options srvman may pass (ssh_options in system.toml) mean nothing here.
while [ $# -gt 0 ] && [ "${1#-}" != "$1" ]; do
    case "$1" in
        -[bcDEeFIiJLlmOopQRSWw]) shift 2 ;;
        *) shift ;;
    esac
done
[ $# -ge 2 ] || die "usage: eztrading-local-shell [options] user@host command"
target="$1"; shift
if [ "${target#*@}" != "$target" ]; then user="${target%@*}"; host="${target##*@}"; else user="$(id -un)"; host="$target"; fi
[ "$user" = "$(id -un)" ] || die "runs commands as $(id -un) only, not as $user"
case "$host" in
    127.0.0.1|localhost|::1|"[::1]") ;;
    *) die "$host is not this machine: use ssh for servers on other machines" ;;
esac
cd ~
# Like ssh: the words of the command are joined with spaces and run by the user's shell.
exec /bin/bash -c "$*"
