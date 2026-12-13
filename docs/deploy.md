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

4. Run *Actions → Deploy* (or push a tag such as `v1.0.0`).
5. On the server: `sudo eztrading-owner <your name>`. It asks for a password, then switches the
   website on with a certificate. The site is off until then, so nobody else can claim it.
6. Sign in, add a passkey, and add other people under the account button.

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
