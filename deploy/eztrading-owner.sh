#!/bin/bash
# Make the first account, then put the website online with a certificate. Run as root after the
# first deploy. Nobody else can claim the server first: the site is off until the account exists.
set -euo pipefail
name="${1:?usage: eztrading-owner <name>}"
[ "$(id -u)" = 0 ] || { echo "run it as root" >&2; exit 1; }
[ -x /opt/eztrading/current/bin/ezt-studio ] || { echo "deploy a release first" >&2; exit 1; }
# shellcheck disable=SC1091
. /etc/eztrading/studio.env
# Written by setup-server.sh. Servers set up before it existed used nginx on Ubuntu.
EZT_WEB=nginx; EZT_WEB_OWNED=1; EZT_SITE_DST=/etc/nginx/sites-enabled/eztrading; EZT_OS=deb
# shellcheck disable=SC1091
[ -f /etc/eztrading/web.env ] && . /etc/eztrading/web.env
site_src=/etc/eztrading/site.conf
[ -f "$site_src" ] || site_src=/etc/nginx/sites-available/eztrading

if [ ! -s /var/lib/eztrading/workspace/.auth/users.json ]; then
    read -rsp "Password for $name (8 characters or more): " password; echo
    read -rsp "Again: " again; echo
    [ "$password" = "$again" ] || { echo "they differ" >&2; exit 1; }
    printf '%s\n' "$password" | runuser -u eztrading -- /opt/eztrading/current/bin/ezt-studio --dir /var/lib/eztrading/workspace --create-owner "$name"
    systemctl restart eztrading-studio
else
    echo "An account already exists; only switching the website on."
fi

case "$EZT_WEB" in
    nginx)
        install -m 644 "$site_src" "$EZT_SITE_DST"
        # The stock welcome page goes only where this setup installed nginx itself.
        [ "$EZT_WEB_OWNED" = 1 ] && rm -f /etc/nginx/sites-enabled/default
        command -v restorecon >/dev/null && restorecon "$EZT_SITE_DST"
        # Another site's mistake must not take the web server down: check before reloading.
        nginx -t || { rm -f "$EZT_SITE_DST"; echo "nginx rejected the configuration; the site was taken out again" >&2; exit 1; }
        systemctl reload nginx
        certbot --nginx -d "$EZT_DOMAIN" --redirect ;;
    apache)
        install -m 644 "$site_src" "$EZT_SITE_DST"
        command -v restorecon >/dev/null && restorecon "$EZT_SITE_DST"
        if [ "$EZT_OS" = deb ]; then ctl=apache2ctl; svc=apache2; else ctl=apachectl; svc=httpd; fi
        "$ctl" -t || { rm -f "$EZT_SITE_DST"; echo "Apache rejected the configuration; the site was taken out again" >&2; exit 1; }
        systemctl reload "$svc"
        certbot --apache -d "$EZT_DOMAIN" --redirect ;;
    cpanel)
        user="$(/scripts/whoowns "$EZT_DOMAIN" 2>/dev/null || true)"
        if [ -z "$user" ]; then
            echo "$EZT_DOMAIN is not a cPanel domain yet. In cPanel, Domains -> Create A New Domain, add" >&2
            echo "$EZT_DOMAIN (its folder doesn't matter), then run this again." >&2
            exit 1
        fi
        dirs=()
        for kind in std ssl; do
            d="/etc/apache2/conf.d/userdata/$kind/2_4/$user/$EZT_DOMAIN"
            install -d -m 755 "$d"
            install -m 644 "$site_src" "$d/eztrading.conf"
            dirs+=("$d/eztrading.conf")
        done
        /scripts/rebuildhttpdconf >/dev/null
        if ! /usr/sbin/apachectl -t; then
            rm -f "${dirs[@]}"; /scripts/rebuildhttpdconf >/dev/null
            echo "Apache rejected the configuration; the site was taken out again" >&2; exit 1
        fi
        /scripts/ensure_vhost_includes --user="$user" >/dev/null
        /scripts/restartsrv_httpd >/dev/null
        # A new domain gets its certificate from AutoSSL; ask for it now rather than overnight.
        /usr/local/cpanel/bin/autossl_check --user="$user" >/dev/null 2>&1 || true
        echo "If https://$EZT_DOMAIN shows a certificate warning, wait a few minutes for AutoSSL"
        echo "(cPanel -> SSL/TLS Status shows it)." ;;
    none)
        echo "This server has no website of EZTrading's own. Point $EZT_DOMAIN at http://127.0.0.1:8787"
        echo "(see \"Sharing a server\" in docs/deploy.md), then open https://$EZT_DOMAIN."
        exit 0 ;;
esac
echo "https://$EZT_DOMAIN is ready. Add other people under the account button."
