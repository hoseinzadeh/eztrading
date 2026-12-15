#!/bin/bash
# Prepare a server for EZTrading. Run once, as root, from this folder:
#
#   sudo ./setup-server.sh --domain trade.example.com --deploy-key deploy_key.pub [--with-cluster]
#                          [--web auto|nginx|apache|cpanel|none] [--no-firewall]
#
# Works on Ubuntu 22.04/24.04 and on AlmaLinux, Rocky Linux or RHEL 8 and 9.
#
# Makes: the users `eztrading` (runs the programs) and `deploy` (what CI signs in as), a MySQL
# database, a master key, the systemd services and a website for the domain (not switched on
# until the first account exists: see eztrading-owner). Running it again keeps the secrets.
#
# It shares the machine with what already runs there:
#   * Web: with nothing on ports 80 and 443 it installs nginx. If nginx or Apache already serves
#     other sites, it adds one site for this domain and touches no other. On a cPanel server the
#     domain is a cPanel site and Studio goes into that site's Apache includes (--web cpanel);
#     AutoSSL gives it a certificate. With another panel (Plesk, DirectAdmin, ...) or anything else
#     on those ports, it makes no website (--web none) and says what to send to Studio.
#   * Database: if a MySQL or MariaDB server already runs and root can sign in to it (the `mysql`
#     command works with no password, or with /root/.my.cnf), it adds one database and one user,
#     both called eztrading. Otherwise it installs MySQL.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
DOMAIN=""; KEY=""; CLUSTER=0; WEB=auto; FIREWALL=1
PORT=8787
while [ $# -gt 0 ]; do
    case "$1" in
        --domain) DOMAIN="${2:?}"; shift 2 ;;
        --deploy-key) KEY="${2:?}"; shift 2 ;;
        --with-cluster) CLUSTER=1; shift ;;
        --web) WEB="${2:?}"; shift 2 ;;
        --no-firewall) FIREWALL=0; shift ;;
        *) echo "unknown option $1" >&2; exit 2 ;;
    esac
done
say() { echo "==> $*"; }
die() { echo "setup-server: $*" >&2; exit 1; }
[ "$(id -u)" = 0 ] || die "run it as root"
[[ "$DOMAIN" =~ ^[A-Za-z0-9.-]+\.[A-Za-z]{2,}$ ]] || die "--domain needs a host name that points at this server"
[ -f "$KEY" ] || die "--deploy-key needs the public key CI will sign in with"
case "$WEB" in auto|nginx|apache|cpanel|none) ;; *) die "--web is auto, nginx, apache, cpanel or none" ;; esac

# --- Which system ------------------------------------------------------------------------------
# shellcheck disable=SC1091
. /etc/os-release
case " ${ID:-} ${ID_LIKE:-} " in
    *" debian "*|*" ubuntu "*) OS=deb ;;
    *" rhel "*|*" centos "*|*" fedora "*)
        OS=el; EL="${VERSION_ID%%.*}"
        [ "$EL" -ge 8 ] 2>/dev/null || die "${PRETTY_NAME:-this system} is too old: version 8 or later is needed" ;;
    *) die "${PRETTY_NAME:-this system} is not supported: Ubuntu, Debian, AlmaLinux, Rocky or RHEL" ;;
esac
say "${PRETTY_NAME:-$ID}"

if [ "$OS" = deb ]; then
    export DEBIAN_FRONTEND=noninteractive
    apt_updated=0
    install_pkgs() { [ "$apt_updated" = 1 ] || { apt-get update -q; apt_updated=1; }; apt-get install -yq "$@"; }
    has_pkg() { dpkg -s "$1" >/dev/null 2>&1; }
else
    install_pkgs() { dnf install -y "$@"; }
    has_pkg() { rpm -q "$1" >/dev/null 2>&1; }
fi
selinux_on() { command -v getenforce >/dev/null && [ "$(getenforce)" != Disabled ]; }
listening() { ss -Hltn "( sport = :$1 )" 2>/dev/null | grep -q .; }
# The program that listens on a port, as ss names it ("nginx", "httpd", ...).
holder() { ss -Hltnp "( sport = :$1 )" 2>/dev/null | grep -o 'users:(("[^"]*"' | head -1 | cut -d'"' -f2 || true; }

base=(sudo curl ca-certificates openssl python3 tar)
[ "$OS" = el ] && selinux_on && base+=(policycoreutils-python-utils)
install_pkgs "${base[@]}"

# --- The website ---------------------------------------------------------------------------------
panel=""
for p in /usr/local/cpanel:cPanel /usr/local/psa:Plesk /usr/local/directadmin:DirectAdmin \
         /usr/local/CyberCP:CyberPanel /usr/local/hestia:HestiaCP /usr/local/vesta:VestaCP /www/server/panel:aaPanel; do
    if [ -e "${p%%:*}" ]; then panel="${p#*:}"; break; fi
done
web_holder="$(holder 80)"; [ -n "$web_holder" ] || web_holder="$(holder 443)"
if [ "$WEB" = auto ]; then
    if [ "$panel" = cPanel ]; then WEB=cpanel
    elif [ -n "$panel" ]; then WEB=none
    else
        case "$web_holder" in
            ""|nginx) WEB=nginx ;;
            httpd|apache2) WEB=apache ;;
            *) WEB=none ;;
        esac
    fi
    say "website: $WEB${web_holder:+ ($web_holder already uses port 80 or 443)}${panel:+ ($panel is installed)}"
fi
if [ -n "$panel" ] && [ "$WEB" != none ] && [ "$WEB" != cpanel ]; then
    say "warning: $panel manages the web server here and may undo changes made outside it"
fi
WEB_OWNED=0; SITE_DST=""; SITE_SRC=""; certbot_plugin=""
case "$WEB" in
    nginx)
        case "$web_holder" in
            ""|nginx) ;;
            *) die "$web_holder already uses port 80 or 443; nginx can't share them (try --web none)" ;;
        esac
        if ! command -v nginx >/dev/null; then install_pkgs nginx; WEB_OWNED=1; fi
        # Both Ubuntu's and RHEL's nginx read conf.d.
        SITE_DST=/etc/nginx/conf.d/eztrading.conf; SITE_SRC="$HERE/nginx.conf"; certbot_plugin=nginx ;;
    apache)
        case "$web_holder" in
            httpd|apache2) ;;
            "") die "no Apache runs here; use --web nginx" ;;
            *) die "$web_holder uses port 80 or 443, not Apache (try --web none)" ;;
        esac
        if [ "$OS" = deb ]; then
            SITE_DST=/etc/apache2/sites-enabled/eztrading.conf
            a2enmod -q proxy proxy_http headers >/dev/null
        else
            SITE_DST=/etc/httpd/conf.d/eztrading.conf
            # certbot --apache needs mod_ssl; it is there already if Apache serves HTTPS.
            has_pkg mod_ssl || install_pkgs mod_ssl
        fi
        SITE_SRC="$HERE/apache.conf"; certbot_plugin=apache ;;
    cpanel)
        [ -x /scripts/rebuildhttpdconf ] || die "--web cpanel needs cPanel"
        # cPanel's Apache (EasyApache 4) needs its proxy modules.
        if ! /usr/sbin/httpd -M 2>/dev/null | grep -q proxy_http_module; then
            install_pkgs ea-apache24-mod_proxy ea-apache24-mod_proxy_http
        fi
        /usr/sbin/httpd -M 2>/dev/null | grep -q headers_module || install_pkgs ea-apache24-mod_headers
        SITE_SRC="$HERE/cpanel-apache.conf"
        cpuser="$(/scripts/whoowns "$DOMAIN" 2>/dev/null || true)"
        if [ -n "$cpuser" ]; then say "website: $DOMAIN belongs to the cPanel account $cpuser"
        else say "website: $DOMAIN is not a cPanel domain yet. Add it in cPanel before running eztrading-owner (see docs/deploy.md)"; fi ;;
esac
if [ -n "$certbot_plugin" ]; then
    if [ "$OS" = el ] && ! has_pkg "python3-certbot-$certbot_plugin"; then
        # On RHEL-like systems certbot comes from EPEL.
        has_pkg epel-release || install_pkgs epel-release \
            || install_pkgs "https://dl.fedoraproject.org/pub/epel/epel-release-latest-$EL.noarch.rpm"
    fi
    has_pkg "python3-certbot-$certbot_plugin" || install_pkgs certbot "python3-certbot-$certbot_plugin"
fi

# --- Users and folders ---------------------------------------------------------------------------
id eztrading >/dev/null 2>&1 || useradd --system --create-home --home-dir /var/lib/eztrading --shell /bin/bash eztrading
id deploy >/dev/null 2>&1 || useradd --create-home --shell /bin/bash deploy
install -d -m 755 /opt/eztrading /opt/eztrading/releases
install -d -m 700 -o eztrading -g eztrading /var/lib/eztrading/workspace
install -d -m 750 -o root -g eztrading /etc/eztrading
# The site waits here; eztrading-owner copies it into the web server's folder.
[ -z "$SITE_SRC" ] || sed "s/__DOMAIN__/$DOMAIN/g; s/__PORT__/$PORT/g" "$SITE_SRC" > /etc/eztrading/site.conf

# Secrets are made once and kept. Losing the master key loses every saved API key.
secret() { [ -s "$1" ] || (umask 027; openssl rand -base64 "$2" > "$1"); chgrp eztrading "$1"; chmod 640 "$1"; }
secret /etc/eztrading/master.key 32
secret /etc/eztrading/db.password 24
DBPASS="$(cat /etc/eztrading/db.password)"

# --- The database --------------------------------------------------------------------------------
if command -v mysql >/dev/null && mysql --connect-timeout=5 -e 'SELECT 1' >/dev/null 2>&1; then
    say "database: the server already running here ($(mysql -N -e 'SELECT VERSION()'))"
elif listening 3306; then
    die "a MySQL or MariaDB server already runs here, but root can't sign in to it with the mysql command.
Put an admin user in /root/.my.cnf (lines: [client], user=..., password=...), chmod 600 it, and run this again."
else
    say "database: installing MySQL"
    install_pkgs mysql-server
    if [ "$OS" = deb ]; then systemctl enable --now mysql; else systemctl enable --now mysqld; fi
fi
mysql <<SQL
CREATE DATABASE IF NOT EXISTS eztrading CHARACTER SET utf8mb4;
CREATE USER IF NOT EXISTS 'eztrading'@'localhost' IDENTIFIED BY '$DBPASS';
CREATE USER IF NOT EXISTS 'eztrading'@'127.0.0.1' IDENTIFIED BY '$DBPASS';
GRANT ALL PRIVILEGES ON eztrading.* TO 'eztrading'@'localhost';
GRANT ALL PRIVILEGES ON eztrading.* TO 'eztrading'@'127.0.0.1';
SQL
# Studio connects over TCP to 127.0.0.1:3306.
MYSQL_PWD="$DBPASS" mysql --protocol=TCP -h 127.0.0.1 -P 3306 -u eztrading -e 'SELECT 1' eztrading >/dev/null 2>&1 \
    || say "warning: the eztrading user can't connect to 127.0.0.1:3306; Studio needs the database server to listen there"

args="--allow-host $DOMAIN"
[ "$CLUSTER" = 1 ] && args="$args --srvman 127.0.0.1:2022"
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
# How eztrading-owner switches the website on.
cat > /etc/eztrading/web.env <<ENV
EZT_WEB=$WEB
EZT_WEB_OWNED=$WEB_OWNED
EZT_SITE_DST=$SITE_DST
EZT_OS=$OS
ENV

# --- Programs, services and the deploy user ------------------------------------------------------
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
# sshd may let only some users sign in.
if sshd -T 2>/dev/null | grep -Eq '^(allowusers|allowgroups) ' && ! sshd -T 2>/dev/null | grep -Eq '^allowusers .*\bdeploy\b'; then
    say "warning: sshd lets only some users sign in (AllowUsers/AllowGroups): add deploy there, or CI can't connect"
fi

if [ "$OS" = el ] && selinux_on; then
    # Labels for what was written here, and the web server may talk to Studio's port.
    restorecon -R /home/deploy/.ssh /opt/eztrading /etc/eztrading /var/lib/eztrading
    if [ "$WEB" != none ]; then
        semanage port -a -t http_port_t -p tcp "$PORT" 2>/dev/null \
            || semanage port -m -t http_port_t -p tcp "$PORT" 2>/dev/null \
            || setsebool -P httpd_can_network_connect 1
    fi
fi

if [ "$FIREWALL" = 1 ] && [ "$WEB" != none ] && command -v firewall-cmd >/dev/null && systemctl is-active -q firewalld; then
    changed=0
    for s in http https; do
        firewall-cmd -q --query-service="$s" || { firewall-cmd -q --permanent --add-service="$s"; changed=1; }
    done
    if [ "$changed" = 1 ]; then firewall-cmd -q --reload; say "opened ports 80 and 443 in firewalld"; fi
fi
if [ "$WEB_OWNED" = 1 ]; then systemctl enable --now nginx; fi

if [ "$CLUSTER" = 1 ]; then
    if [ "$OS" = deb ]; then
        install_pkgs g++ clang make openssh-server; sshsvc=ssh
    else
        # Strategies are C++20: the system compiler of RHEL 8 is too old.
        install_pkgs gcc-toolset-13-gcc-c++ make openssh-server openssh-clients; sshsvc=sshd
    fi
    install -m 644 "$HERE/eztrading-cluster.service" /etc/systemd/system/
    install -m 755 "$HERE/eztrading-cluster-stop.sh" /usr/local/sbin/eztrading-cluster-stop
    # srvman starts the other servers over SSH, here on the same machine.
    home=/var/lib/eztrading
    install -d -m 700 -o eztrading -g eztrading "$home/.ssh" "$home/cluster"
    [ -f "$home/.ssh/id_ed25519" ] || runuser -u eztrading -- ssh-keygen -q -t ed25519 -N '' -f "$home/.ssh/id_ed25519"
    install -m 600 -o eztrading -g eztrading "$home/.ssh/id_ed25519.pub" "$home/.ssh/authorized_keys"
    if [ "$OS" = el ]; then
        # The servers that srvman starts over SSH build strategies with the newer compiler.
        touch "$home/.bashrc"; chown eztrading:eztrading "$home/.bashrc"
        grep -q gcc-toolset-13 "$home/.bashrc" || cat >> "$home/.bashrc" <<'RC'
# EZTrading: strategies are C++20, so build them with gcc-toolset-13 (which also links them).
PATH=/opt/rh/gcc-toolset-13/root/usr/bin:$PATH
export CLANG=g++
RC
        if selinux_on; then restorecon -R "$home"; fi
    fi
    systemctl enable --now "$sshsvc"
    ssh-keyscan -t ed25519 127.0.0.1 > "$home/.ssh/known_hosts" 2>/dev/null
    chown eztrading:eztrading "$home/.ssh/known_hosts"
    # srvman's own HTTPS certificate (local only).
    [ -f /etc/eztrading/srvman.pem ] || openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj /CN=localhost \
        -keyout /etc/eztrading/srvman.key -out /etc/eztrading/srvman.pem 2>/dev/null
    chgrp eztrading /etc/eztrading/srvman.key /etc/eztrading/srvman.pem
    chmod 640 /etc/eztrading/srvman.key
    [ -f /etc/eztrading/system.toml ] || install -m 640 -g eztrading "$HERE/system.server.toml" /etc/eztrading/system.toml
    grep -q '^ordersrv *=' /etc/eztrading/system.toml || echo "note: add 'ordersrv' and 'order_token_file' to each job server in /etc/eztrading/system.toml (see $HERE/system.server.toml)"
    grep -q '^studio_token_file *=' /etc/eztrading/system.toml || echo "note: add 'studio_token_file' under [system] in /etc/eztrading/system.toml to keep users' data providers on the cluster (see $HERE/system.server.toml)"
    # The order server: the only program that sees brokerage credentials. It starts with no
    # accounts; what is added here is kept when this is run again.
    secret /etc/eztrading/order.token 32
    [ -f /etc/eztrading/accounts.json ] || install -m 640 -g eztrading "$HERE/accounts.server.json" /etc/eztrading/accounts.json
    [ -f /etc/eztrading/orders.env ] || (umask 077; printf '# Brokerage credentials named in accounts.json, one NAME=value a line.\n' > /etc/eztrading/orders.env)
    install -m 644 "$HERE/eztrading-orders.service" /etc/systemd/system/
    if [ "$OS" = el ] && selinux_on; then restorecon -R /etc/eztrading; fi
fi

if [ "$OS" = el ] && selinux_on; then restorecon /etc/systemd/system/eztrading-*.service /usr/local/sbin/eztrading-*; fi
systemctl daemon-reload
systemctl enable eztrading-studio
if [ "$CLUSTER" = 1 ]; then systemctl enable eztrading-orders; fi
cat <<DONE

Ready. Next:
  1. Deploy a release from GitHub (Actions -> Deploy), or copy a bundle here and run
       sudo eztrading-deploy eztrading.tar.gz
  2. Make the first account and switch the website on:
       sudo eztrading-owner <your name>
DONE
if [ "$WEB" = none ]; then
    cat <<DONE

  No website was set up here${panel:+ ($panel manages this server)}. Studio answers only on
  http://127.0.0.1:$PORT. Make $DOMAIN a site that passes every request there, keeps the Host
  header and sets X-Forwarded-Proto: see "Sharing a server" in docs/deploy.md.
DONE
fi
if [ "$CLUSTER" = 1 ]; then
    cat <<DONE
  3. For the cluster: edit /etc/eztrading/system.toml (symbols), put the price provider's API key
     in /etc/eztrading/provider.key, then: sudo systemctl enable --now eztrading-orders eztrading-cluster
  4. For real orders: add the account to /etc/eztrading/accounts.json and its credentials to
     /etc/eztrading/orders.env, then: sudo systemctl restart eztrading-orders (see docs/orders.md)
DONE
fi
