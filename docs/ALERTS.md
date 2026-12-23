<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Alerts (`alert`)

An archive batch or a library check can run for hours without anyone
watching. Alerts tell you when something needs you: a disc to look at, a
finished batch, a full disk, a jammed robot loader. They go to the desktop,
and, if you switch them on, to your phone (ntfy), to another program (a
webhook) or by e-mail.

```sh
drivesalvage alert test                 # a test alert to every way that is on
drivesalvage alert config               # the settings (never the secrets)
drivesalvage alert config set ntfy.topic my-disc-archive
drivesalvage alert config set ntfy.enabled on
drivesalvage alert test --sink ntfy     # try one way, also while it is off
```

In the desktop app: **Settings → Alerts**, with a switch per way, its
fields and **Send a Test Alert**.

Who sends them: `archive run --alert` (and `archive retry --alert`), every
batch of the desktop app's Disc library page (its own desktop notifications
stay; the alert settings add ntfy, webhook and e-mail), and every batch of
the background service ([SERVICE.md](SERVICE.md), `service config set alerts
on`, the default). The settings decide which events go where; with no way
switched on nothing is sent.

## Events

| Event | When | On by default |
|---|---|---|
| `disc-attention` | A disc needs a person: damaged, unreadable, or a library check found changed, missing or unreadable files | yes |
| `disc-archived` | A disc was archived without problems | no (one per disc is a lot) |
| `disc-archived-with-errors` | A disc was archived but has damage or is on the "needs another pass" list | yes |
| `protected-refused` | A disc was not archived because it is copy-protected or encrypted (nothing is ever decrypted) | yes |
| `drives-idle` | Every drive of a batch is waiting for a disc | yes |
| `batch-completed` | A batch ended, with its counts | yes |
| `storage-low` | The library's disk has less free space than `storage-min-gb` (20 GB) | yes |
| `loader-problem` | A robot loader jammed, its input is empty or a bin is full | yes |
| `backup-failed` | A file backup job failed, or could not read every file (`backup job run --alert`, see [FBACKUP.md](FBACKUP.md)) | yes |
| `backup-missed` | A scheduled file backup job has had no successful run for two of its periods (is the backup disk connected?) | yes |
| `test` | `alert test` and the app's test button | always |

In a batch, `disc-archived`, `disc-archived-with-errors`,
`protected-refused` and `disc-attention` come per disc as it ends;
`drives-idle` once every drive has waited for a disc for two minutes (or
half of `--wait`, if that is shorter), and again only after a disc came in;
`storage-low` is checked between discs and sent once until the space comes
back; `loader-problem` when the robot needs a person; `batch-completed` last,
with the counts. A way that fails is written to the batch log
(`alert-failed`) and never stops the batch.

`drivesalvage alert events` lists them; `alert config set events.NAME on|off`
switches one. `alert send EVENT TITLE [MESSAGE]` raises one from a script,
and `alert storage DIR --send` checks the free space.

## Ways (sinks)

| Sink | Default | What is sent |
|---|---|---|
| Desktop notification | on when a desktop session is running (`desktop auto`) | the alert, over the session D-Bus (`org.freedesktop.Notifications`); nothing leaves the computer |
| ntfy | off | the title, message, priority and a tag as JSON to `ntfy.server` (default `https://ntfy.sh`), topic `ntfy.topic`; an access token if you saved one |
| Webhook | off | the alert as JSON (event, title, message, disc, library, drive, time, tool, version) in an HTTP POST to `webhook.url`; a bearer token if you saved one |
| E-mail | off | a plain-text mail through your SMTP server |

The three network ways are the only alert code that opens a connection, and
only after you switched them on. HTTPS is checked against the system's
certificate authorities; there is no option to skip the check. Use a
private ntfy topic name (anyone who knows a topic on a public server can
read it), or your own ntfy server.

E-mail: `email.security` is `starttls` (port 587, the default: a plain
connection that must switch to TLS; the mail is not sent if the server does
not offer it), `tls` (port 465) or `none`, which is meant for a relay on the
same computer and never sends a password.

## Settings and secrets

The settings are in `~/.config/drivesalvage/alerts.json` (or under
`$XDG_CONFIG_HOME`). Passwords and tokens are kept apart, in
`alerts-secrets.json`, which is created readable only by you; drivesalvage
refuses to use it when others can read it. Secrets are read from standard
input, never from the command line, and are never shown or logged:

```sh
printf '%s' "$TOKEN" | drivesalvage alert config secret ntfy-token
drivesalvage alert config secret smtp-password   # type it, then Ctrl-D
```

Secret names: `smtp-password`, `ntfy-token`, `webhook-token`. An empty value
removes one. Error messages name the server, never a URL path, a token or
a password.

Keys for `alert config set`: `desktop on|off|auto`, `storage-min-gb N`,
`events.EVENT on|off`, `ntfy.enabled`, `ntfy.server`, `ntfy.topic`,
`webhook.enabled`, `webhook.url`, `email.enabled`, `email.server`,
`email.port`, `email.security`, `email.username`, `email.from`, `email.to`
(comma-separated). A way cannot be switched on before its fields check out.

## For programs

The senders are the `drivesalvage-notify` crate: `Target::load(dir)` reads
the settings and `send(&Alert)` sends to every way that is on, one
`Outcome` per way. It blocks (each way has a time limit) and needs no GTK
main loop, so a batch engine, a background service or a script can call it
from any thread. `alert send` and `alert test --json` are the same from
the shell.

## Testing

`cargo test -p drivesalvage-notify` runs every way against local servers on
the loopback interface: an HTTP server for ntfy and the webhook, an HTTPS one
with a test certificate authority, SMTP servers with STARTTLS, implicit TLS
and without encryption, and a private D-Bus daemon with a fake notification
server. Nothing is sent to the internet.
