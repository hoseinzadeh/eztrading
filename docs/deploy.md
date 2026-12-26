# Running EZTrading on a server

One Ubuntu 24.04 server: Studio behind HTTPS with accounts for several people, MySQL, and
optionally the cluster. GitHub builds each release and installs it over SSH.

```
browser ── HTTPS ──► nginx ──► Studio (127.0.0.1:8787) ──► MySQL
                                  └──► srvman ──► datasrv, codesrv, jobsrv (--with-cluster)
```

## Set up, once

You need a server, a host name that points at it, and ports 80 and 443 open (nothing else but SSH).

1. On your computer, make the key CI signs in with: `ssh-keygen -t ed25519 -N '' -f deploy_key`.
2. Copy the `deploy/` folder and `deploy_key.pub` to the server and run:
   `sudo ./setup-server.sh --domain trade.example.com --deploy-key deploy_key.pub`
   (add `--with-cluster` for the cluster).
3. In the GitHub repository, *Settings → Environments → New environment* `production`, with these
   secrets (and required reviewers, to approve each deploy by hand):

   | Secret | Value |
   |---|---|
   | `DEPLOY_HOST` | The server's host name |
   | `DEPLOY_SSH_KEY` | The contents of `deploy_key` |
   | `DEPLOY_KNOWN_HOSTS` | The output of `ssh-keyscan trade.example.com`; compare it with the server's own key |

4. Run *Actions → Deploy*. After that, every merge to `main` deploys by itself, and so does a tag
   such as `v1.0.0`.
5. On the server: `sudo eztrading-owner <your name>`. It asks for a password, then switches the
   website on with a certificate. The site is off until then, so nobody else can claim it.
6. Sign in, add a passkey, and add other people under the account button. For sign-up approval
   emails and "Forgot your password?", add an email channel under Notifications and name it in
   *Settings > Accounts* (see [studio.md](studio.md#forgot-password)).

**Back up `/etc/eztrading/master.key` somewhere else.** Without it, saved API keys can't be read.

## Add the cluster

Studio alone runs strategies too (up to 10 running and 50 deployments). The cluster adds **bots**:
strategies compiled to native code that run all the time in job servers, keep their state across
restarts and deploys, and can be moved to more machines later. To add it to a server that was set
up without it:

1. On the server, in an up-to-date copy of the repository, run setup again with the cluster:
   `sudo ./setup-server.sh --domain trade.example.com --deploy-key deploy_key.pub --with-cluster`.
   It keeps the secrets, the database, options added by hand to `EZT_STUDIO_ARGS`, and the nginx
   site once certbot has added HTTPS to it. It adds the order server, the cluster's
   `/etc/eztrading/system.toml`, the token Studio and the cluster share, and points Studio at the
   cluster. It enables the cluster but doesn't start it.
2. Deploy with *cluster* ticked (`gh workflow run deploy.yml --ref main -f cluster=true`). That
   starts the cluster on the release Studio runs.
3. In Studio, *Settings → Market data*, choose *Providers on: Cluster*, save the provider's API key, then
   *Use for bots* with the symbols the bots may trade, and `sudo systemctl restart eztrading-cluster`.
4. Check: `systemctl status eztrading-cluster` and Studio's *Cluster* tab, which lists the data,
   code and job servers.

On one server, srvman starts the other servers with `eztrading-local-shell` instead of ssh, so they
run inside `eztrading-cluster.service`, which limits them:

| Limit | Setting | Meaning |
|---|---|---|
| Memory | `MemoryHigh=40%`, `MemoryMax=50%` of the server's memory | Past 40% the cluster is slowed; at 50% its largest process (often a strategy being compiled) is stopped, and srvman starts a stopped server again |
| CPU | `CPUWeight=50` | When the CPU is busy, Studio, nginx and the database get twice the cluster's share |
| Bot threads | `cap` in `/etc/eztrading/system.toml` | Set to half the cores. Bots mostly wait for prices, so a few threads run many bots |

Change the first two with `sudo systemctl edit eztrading-cluster`, the last in `system.toml`, then
restart the cluster. On a server with 4 GB, the cluster may use up to 2 GB and the rest stays for
Studio and MySQL. Compiling a strategy is the largest use, about 400 MB while it runs.

## What a deploy does

`eztrading-deploy` unpacks the release beside the running one and then:

1. copies the workspace, and has the running and the new version each replay every deployment from
   the copy. **If any position, cash amount or process state differs, nothing changes.**
2. backs the copy up (the last 7 are kept in `/var/lib/eztrading/backups`);
3. switches the `current` link, restarts Studio and checks that it answers. If not, it goes back to
   the release before. `sudo eztrading-deploy --rollback` does that by hand.

The cluster is left alone unless you tick *cluster* (`--cluster`), which also starts it the first
time. For automatic deploys (a merge to `main` or a tag), set the Actions variable `DEPLOY_CLUSTER`
to `true` to upgrade the cluster each time; without it they leave the cluster alone.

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

Under *Settings → Notifications*, each person adds their own channels: email (Resend, SendGrid), SMS
(Twilio), phone push (ntfy, Pushover), Slack, or any webhook, then presses **Test**. They are told
about their own deployments only. Alerts of a few seconds go out as one message, with a limit per
hour. The services are the presets in `examples/notifiers/`; secrets are encrypted with the master
key. There is no SMTP, and cluster bots don't send notifications.

## Security

* Only ports 80, 443 and SSH should be reachable. Studio and the cluster listen on the server only.
* Accounts keep the work of people who trust each other apart; they are **not** a sandbox against a
  hostile user ([studio.md](studio.md#accounts-and-sign-in)).
* Anyone who can push to `main`, push a tag or run the workflow can run code on the server: protect
  `main` and the `production` environment.
* Real-money trading stays off unless you add `--allow-live` to `EZT_STUDIO_ARGS` in
  `/etc/eztrading/studio.env`.

## Looking after it

```
systemctl status eztrading-studio        journalctl -u eztrading-studio -f
systemctl status eztrading-cluster       /var/lib/eztrading/cluster/logs/
```
