#!/bin/bash
# Prepare a fresh Ubuntu 24.04 server for EZTrading. Run once, as root, from this folder:
#
#   sudo ./setup-server.sh --domain trade.example.com --deploy-key deploy_key.pub [--with-cluster]
#
# Makes: the users `eztrading` (runs the programs) and `deploy` (what CI signs in as), a MySQL
# database, a master key, the systemd services and an nginx site for the domain (not switched on
# until the first account exists: see eztrading-owner). Running it again keeps the secrets, the
# options added by hand to EZT_STUDIO_ARGS, the nginx site once certbot has added HTTPS to it, and
# the cluster's system.toml; so a server set up without the cluster can get it by running this
# again with --with-cluster.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
DOMAIN=""; KEY=""; CLUSTER=0
while [ $# -gt 0 ]; do
    case "$1" in
        --domain) DOMAIN="${2:?}"; shift 2 ;;
        --deploy-key) KEY="${2:?}"; shift 2 ;;
        --with-cluster) CLUSTER=1; shift ;;
        *) echo "unknown option $1" >&2; exit 2 ;;
    esac
done
[ "$(id -u)" = 0 ] || { echo "run it as root" >&2; exit 1; }
[[ "$DOMAIN" =~ ^[A-Za-z0-9.-]+\.[A-Za-z]{2,}$ ]] || { echo "--domain needs a host name that points at this server" >&2; exit 2; }
[ -f "$KEY" ] || { echo "--deploy-key needs the public key CI will sign in with" >&2; exit 2; }

export DEBIAN_FRONTEND=noninteractive
apt-get update -q
packages=(sudo curl ca-certificates openssl python3 mysql-server nginx certbot python3-certbot-nginx libsqlite3-0)
[ "$CLUSTER" = 1 ] && packages+=(g++ clang make openssh-server)
apt-get install -yq "${packages[@]}"

id eztrading >/dev/null 2>&1 || useradd --system --create-home --home-dir /var/lib/eztrading --shell /bin/bash eztrading
id deploy >/dev/null 2>&1 || useradd --create-home --shell /bin/bash deploy
install -d -m 755 /opt/eztrading /opt/eztrading/releases
install -d -m 700 -o eztrading -g eztrading /var/lib/eztrading/workspace
install -d -m 750 -o root -g eztrading /etc/eztrading

# Secrets are made once and kept. Losing the master key loses every saved API key.
secret() { [ -s "$1" ] || (umask 027; openssl rand -base64 "$2" > "$1"); chgrp eztrading "$1"; chmod 640 "$1"; }
secret /etc/eztrading/master.key 32
secret /etc/eztrading/db.password 24
DBPASS="$(cat /etc/eztrading/db.password)"

systemctl enable --now mysql nginx
mysql <<SQL
CREATE DATABASE IF NOT EXISTS eztrading CHARACTER SET utf8mb4;
CREATE USER IF NOT EXISTS 'eztrading'@'localhost' IDENTIFIED BY '$DBPASS';
CREATE USER IF NOT EXISTS 'eztrading'@'127.0.0.1' IDENTIFIED BY '$DBPASS';
GRANT ALL PRIVILEGES ON eztrading.* TO 'eztrading'@'localhost';
GRANT ALL PRIVILEGES ON eztrading.* TO 'eztrading'@'127.0.0.1';
SQL

args="--allow-host $DOMAIN"
[ "$CLUSTER" = 1 ] && args="$args --srvman 127.0.0.1:2022"
# Keep options added by hand (such as --allow-live); this script sets --allow-host and --srvman.
if [ -f /etc/eztrading/studio.env ]; then
    set -f
    # shellcheck disable=SC2207
    old=($(sed -n 's/^EZT_STUDIO_ARGS="\(.*\)"$/\1/p' /etc/eztrading/studio.env))
    set +f
    i=0
    while [ "$i" -lt "${#old[@]}" ]; do
        case "${old[$i]}" in
            --allow-host|--srvman) i=$((i + 2)) ;;
            *) args="$args ${old[$i]}"; i=$((i + 1)) ;;
        esac
    done
fi
# What Studio sends so that the cluster accepts changes to users' records.
[ "$CLUSTER" = 1 ] && secret /etc/eztrading/studio.token 32
(umask 077; cat > /etc/eztrading/studio.env <<ENV
EZTRADING_DB_URL=mysql://eztrading@127.0.0.1:3306/eztrading?init_schema=true
EZTRADING_DB_PASSWORD=$DBPASS
EZTRADING_MASTER_KEY=$(cat /etc/eztrading/master.key)
EZT_DOMAIN=$DOMAIN
EZT_STUDIO_ARGS="$args"
ENV
[ "$CLUSTER" = 0 ] || echo "EZT_CLUSTER_TOKEN=$(cat /etc/eztrading/studio.token)" >> /etc/eztrading/studio.env
)

install -m 755 "$HERE/eztrading-deploy.sh" /usr/local/sbin/eztrading-deploy
install -m 755 "$HERE/eztrading-owner.sh" /usr/local/sbin/eztrading-owner
install -m 644 "$HERE/eztrading-studio.service" /etc/systemd/system/
echo 'deploy ALL=(root) NOPASSWD: /usr/local/sbin/eztrading-deploy' > /etc/sudoers.d/eztrading-deploy
chmod 440 /etc/sudoers.d/eztrading-deploy
visudo -cf /etc/sudoers.d/eztrading-deploy
install -d -m 700 -o deploy -g deploy /home/deploy/.ssh
grep -qxFf "$KEY" /home/deploy/.ssh/authorized_keys 2>/dev/null || cat "$KEY" >> /home/deploy/.ssh/authorized_keys
chown deploy:deploy /home/deploy/.ssh/authorized_keys
chmod 600 /home/deploy/.ssh/authorized_keys

site=/etc/nginx/sites-available/eztrading
if [ -f "$site" ] && grep -q 'managed by Certbot' "$site"; then
    echo "Keeping $site: certbot added HTTPS to it."
else
    sed "s/__DOMAIN__/$DOMAIN/g" "$HERE/nginx.conf" > "$site"
fi

if [ "$CLUSTER" = 1 ]; then
    install -m 644 "$HERE/eztrading-cluster.service" /etc/systemd/system/
    install -m 755 "$HERE/eztrading-cluster-stop.sh" /usr/local/sbin/eztrading-cluster-stop
    # srvman starts the other servers with this stand-in for ssh: they run on this machine,
    # inside eztrading-cluster.service and its limits, and no ssh key is needed.
    install -m 755 "$HERE/eztrading-local-shell.sh" /usr/local/bin/eztrading-local-shell
    home=/var/lib/eztrading
    install -d -m 700 -o eztrading -g eztrading "$home/cluster"
    if [ -f /etc/eztrading/system.toml ] && ! grep -q '^ssh *= *"/usr/local/bin/eztrading-local-shell"' /etc/eztrading/system.toml; then
        # A system.toml from before: srvman starts the servers over real ssh, here on this machine.
        install -d -m 700 -o eztrading -g eztrading "$home/.ssh"
        [ -f "$home/.ssh/id_ed25519" ] || runuser -u eztrading -- ssh-keygen -q -t ed25519 -N '' -f "$home/.ssh/id_ed25519"
        install -m 600 -o eztrading -g eztrading "$home/.ssh/id_ed25519.pub" "$home/.ssh/authorized_keys"
        systemctl enable --now ssh
        ssh-keyscan -t ed25519 127.0.0.1 > "$home/.ssh/known_hosts" 2>/dev/null
        chown eztrading:eztrading "$home/.ssh/known_hosts"
        echo "note: /etc/eztrading/system.toml starts the servers over ssh, outside the cluster's memory and CPU limits; add ssh = \"/usr/local/bin/eztrading-local-shell\" under [system] (see $HERE/system.server.toml)"
    fi
    # srvman's own HTTPS certificate (local only).
    [ -f /etc/eztrading/srvman.pem ] || openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj /CN=localhost \
        -keyout /etc/eztrading/srvman.key -out /etc/eztrading/srvman.pem 2>/dev/null
    chgrp eztrading /etc/eztrading/srvman.key /etc/eztrading/srvman.pem
    chmod 640 /etc/eztrading/srvman.key
    if [ ! -f /etc/eztrading/system.toml ]; then
        install -m 640 -g eztrading "$HERE/system.server.toml" /etc/eztrading/system.toml
        # Half the cores run bots; the rest are left to Studio, nginx and the database.
        cap=$(( $(nproc) / 2 )); [ "$cap" -ge 1 ] || cap=1
        sed -i "s/^cap = .*/cap = $cap/" /etc/eztrading/system.toml
    fi
    grep -q '^ordersrv *=' /etc/eztrading/system.toml || echo "note: add 'ordersrv' and 'order_token_file' to each job server in /etc/eztrading/system.toml (see $HERE/system.server.toml)"
    grep -q '^studio_token_file *=' /etc/eztrading/system.toml || echo "note: add 'studio_token_file' under [system] in /etc/eztrading/system.toml to keep users' data providers on the cluster (see $HERE/system.server.toml)"
    # The order server: the only program that sees brokerage credentials. It starts with no
    # accounts; what is added here is kept when this is run again.
    secret /etc/eztrading/order.token 32
    [ -f /etc/eztrading/accounts.json ] || install -m 640 -g eztrading "$HERE/accounts.server.json" /etc/eztrading/accounts.json
    [ -f /etc/eztrading/orders.env ] || (umask 077; printf '# Brokerage credentials named in accounts.json, one NAME=value a line.\n' > /etc/eztrading/orders.env)
    install -m 644 "$HERE/eztrading-orders.service" /etc/systemd/system/
fi

systemctl daemon-reload
systemctl enable eztrading-studio
# Started by the first deploy with the cluster ticked, so they run the release Studio runs.
[ "$CLUSTER" = 1 ] && systemctl enable eztrading-orders eztrading-cluster
cat <<DONE

Ready. Next:
  1. Deploy a release from GitHub (Actions -> Deploy), or copy a bundle here and run
       sudo eztrading-deploy eztrading.tar.gz
  2. Make the first account and switch the website on:
       sudo eztrading-owner <your name>
DONE
if [ "$CLUSTER" = 1 ]; then
    cat <<DONE
  3. Start the cluster: deploy from GitHub with "cluster" ticked
       (gh workflow run deploy.yml --ref main -f cluster=true)
  4. In Studio: Settings > Market data > Providers on: Cluster. Save the provider's API key, then
     "Use for bots" with the symbols to stream, then: sudo systemctl restart eztrading-cluster
  5. For real orders: add the account to /etc/eztrading/accounts.json and its credentials to
     /etc/eztrading/orders.env, then: sudo systemctl restart eztrading-orders (see docs/orders.md)
DONE
fi
