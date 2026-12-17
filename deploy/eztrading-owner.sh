#!/bin/bash
# Make the first account, then put the website online with a certificate. Run as root after the
# first deploy. Nobody else can claim the server first: the site is off until the account exists.
set -euo pipefail
name="${1:?usage: eztrading-owner <name>}"
[ "$(id -u)" = 0 ] || { echo "run it as root" >&2; exit 1; }
[ -x /opt/eztrading/current/bin/ezt-studio ] || { echo "deploy a release first" >&2; exit 1; }
# shellcheck disable=SC1091
set -a; . /etc/eztrading/studio.env; set +a
# Accounts are in the database named in studio.env (EZTRADING_DB_URL), or else in the workspace.
if ! runuser -u eztrading -- /opt/eztrading/current/bin/ezt-studio --dir /var/lib/eztrading/workspace --has-accounts; then
    read -rsp "Password for $name (8 characters or more): " password; echo
    read -rsp "Again: " again; echo
    [ "$password" = "$again" ] || { echo "they differ" >&2; exit 1; }
    printf '%s\n' "$password" | runuser -u eztrading -- /opt/eztrading/current/bin/ezt-studio --dir /var/lib/eztrading/workspace --create-owner "$name"
    systemctl restart eztrading-studio
else
    echo "An account already exists; only switching the website on."
fi
ln -sfn /etc/nginx/sites-available/eztrading /etc/nginx/sites-enabled/eztrading
rm -f /etc/nginx/sites-enabled/default
nginx -t
systemctl reload nginx
certbot --nginx -d "$EZT_DOMAIN" --redirect
echo "https://$EZT_DOMAIN is ready. Add other people under the account button."
