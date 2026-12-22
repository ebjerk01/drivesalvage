<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# The control API of the background service

The background service ([SERVICE.md](SERVICE.md)) answers on a Unix socket,
`$XDG_RUNTIME_DIR/drivesalvage/service.sock`, that only its owner can open
(the folder is 0700, the socket 0600). The desktop app, `drivesalvage
service call|status|watch` and your own scripts use it. There is no network
listener.

## Requests and responses

One JSON object per line, UTF-8, at most 64 KiB; one response line per
request; several requests may follow each other on one connection (it is
closed after 60 s without a request).

```json
{"cmd": "status", "api_version": 1, "id": 7}
{"api_version": 1, "id": 7, "ok": true, "result": {...}}
{"api_version": 1, "id": 7, "ok": false, "error": {"code": "not-found", "message": "..."}}
```

`api_version` is optional; a higher one than the service knows is refused
(`unsupported-version`). `id` (a number, or a string of at most 128 bytes)
is echoed. The version goes up only when a command or field changes meaning
or goes away; new commands and new fields keep it, so a client ignores
fields it does not know.

| Error code | Meaning |
|---|---|
| `bad-json` | not JSON, or not an object |
| `bad-request` | a field is missing, has the wrong type or a bad value |
| `too-large` | the line is longer than 64 KiB |
| `unknown-command` | no such `cmd` |
| `unsupported-version` | `api_version` is newer than the service's |
| `not-found` | no such drive (of the service), job, batch or disc |
| `busy` | not now (the drive is reading; the queue is full: 100 jobs) |
| `not-ready` | the service has no library |
| `failed` | tried and failed; the message says why |
| `too-many-clients` | 16 connections are open |

## Commands

| `cmd` | Fields | Result |
|---|---|---|
| `hello` | | `api_version`, `tool`, `version`, `commands` |
| `status` | | `library`, `preset`, `intake` (`on`/`paused`), `alerts`, `names`, `loader`, `idle_minutes`, `drives` (each: `path`, `state` = idle/waiting/working/stopping/attention/done, `disc`, `step`, `progress` [done, total, failed], `attention`, `last`, `discs`, `model`), `batch` (the running one: `job`, `batch`, `name`, `kind`, `started`, `drives`, `counts`, `stopping`, `limits`; or null), `queue`, `recent` (last 10 jobs), `last_batch` (its `batch_ended` line), `limits` |
| `start` | `job` (your id: the same id again returns the same job, `created: false`), `drives` (some of the service's; default all), `preset`, `name`, `retry` (only discs that need another pass), `disc` (only this disc id), `limits` (a partial preset for this batch, as `archive preset`'s JSON) | `job`, `created` |
| `stop` | `job` (only if this job; a queued one is cancelled), `clear_queue` | `stopping`, `cancelled` |
| `stop_drive` | `drive` | `drive`, `stopping` (the drive finishes its step and takes no new disc; the others go on) |
| `eject` | `drive` | `drive`, `ejected`, `how`; `busy` while the drive works on a disc |
| `pause` / `resume` | | `intake`, `changed` (intake: no new disc is started; the ones in hand finish) |
| `batches` | `limit` (50, at most 500) | the library's batch reports, newest first: `id`, `name`, `kind`, `title`, `started`, `ended`, `reason`, `discs`, `counts`, `summary`, `report_html` |
| `batch` | `batch` (an id) | the whole report, and `report_html` |
| `search` | `words` (a string or an array), `type` (photo, video, audio, document, other), `limit` (100) | catalogue hits: `id`, `name`, `folder`, `whole_disc`, `files_total`, `files` (the first 50) |
| `limits` | `limits` (a partial preset: `max_discs`, `max_failures`, `minutes`, `passes`, ...), or `clear: true` | `limits`: from the next disc on, for the running batch and later ones |
| `subscribe` | | see below |

Every state change is idempotent: stopping a stopped batch, pausing a paused
intake or starting a job id twice does nothing more, so a client may retry
after a lost connection.

## The event stream

`subscribe` answers with `{"ok": true, ...}` and then keeps the connection
for events, one JSON object per line:

* the batch's lines, as `archive run --progress jsonl` writes them
  ([ARCHIVE.md](ARCHIVE.md)): `batch_started`, `drive_found`, `waiting`,
  `disc`, `protection`, `decision`, `step`, `progress` (at most every 250 ms
  per drive), `disc_done`, `skipped`, `refused`, `disc_failed`, `ejected`,
  `eject_failed`, `names`, `loader`, `attention`, `drive_done`,
  `batch_ended`, each with `drive` (its device, or null) and `job`;
* the service's own: `{"type": "service", "event": E, "time": ...}` with E =
  `job_queued`, `job_started`, `job_ended` (with the job, its `state` done /
  stopped / failed / cancelled and `result`), `stop`, `drive_stop`,
  `intake`, `limits`;
* `{"type": "ping"}` every 15 s, so a client knows the service is there;
* `{"type": "dropped", "reason": "too slow"}` and the end of the stream if
  the client fell 1024 lines behind: read `status` and subscribe again.

`drivesalvage service watch` prints the stream.

## Later: HTTP and a web remote

The API is shaped so that an HTTP layer can map it one to one, without new
meaning: `POST /api/v1/<cmd>` with the request's fields as the JSON body
(`GET` for `hello`, `status`, `batches`, `batch`, `search`), the same
result or error objects (error codes as 400, 404, 409, 503), and the event
stream as server-sent events. No such layer exists yet; when it comes it
will be opt-in, off by default, and need a login.
