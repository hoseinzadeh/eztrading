# Running EZTrading on a server

One Linux server (Ubuntu 22.04/24.04, or AlmaLinux, Rocky Linux or RHEL 8 and 9): Studio behind
HTTPS with accounts for several people, MySQL or MariaDB, and optionally the cluster. GitHub builds
each release on the server's own system and installs it over SSH.

```
browser ── HTTPS ──► nginx ──► Studio (127.0.0.1:8787) ──► MySQL
                                  └──► srvman ──► datasrv, codesrv, jobsrv (--with-cluster)
```

## Set up, once

You need a server, a host name that points at it, and ports 80 and 443 open (nothing else but SSH).

1. On your computer, make the key CI signs in with: `ssh-keygen -t ed25519 -N '' -f deploy_key`.
2. Copy the `deploy/` folder and `deploy_key.pub` to the server and run:
   `sudo ./setup-server.sh --domain trade.example.com --deploy-key deploy_key.pub`
   (add `--with-cluster` for the cluster). It looks at what already runs there first: see
   [Sharing a server](#sharing-a-server).
3. In the GitHub repository, *Settings → Environments → New environment* `production`, with these
   secrets (and required reviewers, to approve each deploy by hand):

   | Secret | Value |
   |---|---|
   | `DEPLOY_HOST` | The server's host name or IP address (not one behind a proxy such as Cloudflare's) |
   | `DEPLOY_SSH_KEY` | The contents of `deploy_key` |
   | `DEPLOY_KNOWN_HOSTS` | The output of `ssh-keyscan -p <port> <host>`; compare it with the server's own key |

   And under *Settings → Secrets and variables → Actions → Variables*, only if they differ:

   | Variable | Value |
   |---|---|
   | `DEPLOY_BUILD_IMAGE` | The server's system as a container image: `almalinux:8` (the default), `almalinux:9`, `ubuntu:24.04`, ... |
   | `DEPLOY_SSH_PORT` | The server's SSH port, if not 22 |

4. Run *Actions → Deploy* (or push a tag such as `v1.0.0`).
5. On the server: `sudo eztrading-owner <your name>`. It asks for a password, then switches the
   website on with a certificate. The site is off until then, so nobody else can claim it.
6. Sign in, add a passkey, and add other people under the account button.

## Sharing a server

`setup-server.sh` adds to what runs on the server and changes nothing that is already there.

| Found on the server | What it does |
|---|---|
| Nothing on ports 80 and 443 | Installs nginx and certbot, and opens 80 and 443 in firewalld if it runs |
| nginx or Apache serving other sites | Adds one site for the domain (`conf.d/eztrading.conf`); certbot adds its certificate. A configuration the web server rejects is taken out again |
| cPanel | The domain becomes a cPanel site, and Studio goes into that site's Apache includes, the way cPanel supports. AutoSSL gives it a certificate. Nothing else of cPanel's is changed |
| Another panel (Plesk, DirectAdmin, ...) or another program on 80 and 443 | Makes no website (`--web none`). Point the domain at `http://127.0.0.1:8787` in that panel, keep the `Host` header and set `X-Forwarded-Proto` |
| A MySQL or MariaDB server that root can use (`mysql` works as root, or with `/root/.my.cnf`) | Adds a database and a user, both `eztrading`, that work only from this machine |
| No database server | Installs MySQL |

`--web nginx|apache|cpanel|none` overrides the choice. On RHEL-like systems with SELinux on, it
labels its files and lets the web server reach Studio's port (8787).

### With cPanel

1. In cPanel (the account that should own it), *Domains → Create A New Domain*: add the domain,
   for example `eztrading.nf2.me`. If cPanel runs the DNS for it, the address record is made for
   you; otherwise add an `A` record pointing at the server where the DNS is.
2. Run `setup-server.sh` as above (it finds cPanel by itself), deploy, then `eztrading-owner`.
   It puts Studio in `/etc/apache2/conf.d/userdata/{std,ssl}/2_4/<user>/<domain>/eztrading.conf`,
   rebuilds Apache's configuration and asks AutoSSL for the certificate.

cPanel's nginx sits in front of Apache: Studio's answers tell it not to cache them, so no one sees
another person's pages.

### Building for the server's system

The programs use the system's OpenSSL and C library, so a release built on Ubuntu 24.04 doesn't
run on AlmaLinux 8, and one built on AlmaLinux 8 doesn't run on Ubuntu 24.04. The workflow builds
in a container of the server's system (`DEPLOY_BUILD_IMAGE`). To build a release by hand:

```
docker run --rm -v "$PWD":/src -w /src almalinux:8 deploy/build-release.sh --install-deps
```

On RHEL 8 the C++ runtime (C++20) is built with gcc-toolset-13, which `--with-cluster` installs.

**Back up `/etc/eztrading/master.key` somewhere else.** Without it, saved API keys can't be read.

## What a deploy does

`eztrading-deploy` unpacks the release beside the running one and then:

1. copies the workspace, and has the running and the new version each replay every deployment from
   the copy. **If any position, cash amount or process state differs, nothing changes.**
2. backs the copy up (the last 7 are kept in `/var/lib/eztrading/backups`);
3. switches the `current` link, restarts Studio and checks that it answers. If not, it goes back to
   the release before. `sudo eztrading-deploy --rollback` does that by hand.

The cluster is left alone unless you tick *cluster* (`--cluster`).

## What "without interrupting" means

| Running | On a deploy | What is kept | What is lost |
|---|---|---|---|
| Studio deployments | Studio restarts, a few seconds | Positions, cash, process states (rebuilt from the log) | Prices that arrived while it was down (live-quote feeds) |
| ... trading real money | the same | the same | They come back **paused**: check the account and resume |
| Cluster bots, cluster not upgraded | Not touched | Everything | Nothing |
| Cluster bots, `--cluster` | Job servers save state and restart | Variables, states, cash, positions, price history (the latest 2000 bars) | Prices while down |

For cluster bots:

* A bot keeps its state only if its strategy was compiled with this version or later. Older bots
  start fresh; deploy them once from Studio.
* A bot keeps running the code it was compiled with until you deploy it again, and **deploying it
  again replaces the bot, state included**.
* State is saved by the names of variables and states
  ([what is kept](sml-language.md#what-a-restarted-bot-keeps); `transient` ones are not). A process
  started with `launch` from inside a state is not started again.
* A trade or a change of process state is written before the wake ends. After a crash, up to about
  a second of other variable changes and a minute of price history can be missing.
* If a new Studio changes how it talks to the servers, upgrade the cluster in the same deploy.

## Notifications

Under *Live → Notifications*, each person adds their own channels: email (Resend, SendGrid), SMS
(Twilio), phone push (ntfy, Pushover), Slack, or any webhook, then presses **Test**. They are told
about their own deployments only. Alerts of a few seconds go out as one message, with a limit per
hour. The services are the presets in `examples/notifiers/`; secrets are encrypted with the master
key. There is no SMTP, and cluster bots don't send notifications.

## Security

* Only ports 80, 443 and SSH should be reachable. Studio and the cluster listen on the server only.
* Accounts keep the work of people who trust each other apart; they are **not** a sandbox against a
  hostile user ([studio.md](studio.md#accounts-and-sign-in)).
* Anyone who can push a tag or run the workflow can run code on the server: protect the
  `production` environment.
* Real-money trading stays off unless you add `--allow-live` to `EZT_STUDIO_ARGS` in
  `/etc/eztrading/studio.env`.

## Looking after it

```
systemctl status eztrading-studio        journalctl -u eztrading-studio -f
systemctl status eztrading-cluster       /var/lib/eztrading/cluster/logs/
```
