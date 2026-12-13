# Email and SMS in TransferDaemon

TransferDaemon can read and send email and text messages (SMS) through a **Mailstack** server, the self-hosted mail and
SMS platform (the Email-SMS repository). The server is yours: your own mail server, and your own phones as the SMS
gateways. TransferDaemon is the client. It reaches the server over the **overlay** (see OVERLAY.md), so the server needs
no open port, no router rule and no VPN.

```
 app window            daemon (transferd)                         server machine
 Mail / SMS tabs ──►  mail.* operations (control hub)             mailstack  127.0.0.1:8480
                       │  transferd-mail service                     ▲
                       │  offline queue, sync, notices               │ overlay service "mailstack"
                       ▼                                             │ (access: paired nodes only)
                 overlay node ══ end-to-end encrypted, relay or direct ══ overlay node
                                                                      ▲
                                      phones (SMS gateway app, long-poll to the server)
```

## What each side offers

**Mailstack server (HTTP, loopback or behind the overlay).** About 55 operations at `POST /api/v1/ops/{name}` with
scoped API tokens (`mail:read`, `mail:send`, `mail:search`, `mail:manage`, `sms:read`, `sms:send`, `admin`), SSE events,
a safe attachment download, and the SMS gateway protocol under `/gw/v1` (one-use enrolment, long-poll, leased jobs,
delivery reports, idempotent inbound). SMTP and IMAP exist for other clients; this integration uses only HTTP.

**TransferDaemon daemon.** A control hub with operations, an overlay node, sealed key files, an activity log, and a GUI
(egui) that reaches the daemon through the hub.

**The integration adds:**
* the crate `transferd-mail` (client, offline queue, sync, notices, settings);
* `mail.*` operations on the control hub (`crates/transferd/src/mailsms.rs` plugs them in next to `overlay.*`), so
  `transferd-cli`, MCP clients and scripts get email and SMS too;
* two pages in the GUI: **Mail** (inbox, reader with the conversation, compose, outbox queue, settings) and **SMS**
  (conversations, messages with delivery state, compose with a segment counter);
* on the server: a pairing code (`pair.code` and `POST /api/v1/pair`), `client_id` de-duplication on sends, and a cheap
  `sync.state` fingerprint.

## How the app reaches the server

1. On the server machine, `mailstack` listens on loopback only (`127.0.0.1:8480`).
2. The server machine's TransferDaemon exposes it: `transferd-cli overlay expose mailstack 127.0.0.1:8480`. The default
   access list is the paired nodes. Nothing else can open the service, and an open from anyone else is refused before
   it touches the socket.
3. The app's machine pairs with it (an overlay invite, as for any service) and calls it `server`.
4. The app's settings name the node (`server`) and the service (`mailstack`). For each call the daemon asks the overlay
   for a stable local endpoint (`overlay.connect`) and speaks plain HTTP to that **loopback** address; the overlay
   carries it end to end encrypted over a direct path or a relay. Nothing on the server's network faces the internet.

There is also a **direct** mode: an address on this same computer (`127.0.0.1:8480`), for a server that runs here or an
SSH tunnel that ends here. It accepts loopback addresses only, because the token travels in plain HTTP; a server on
another machine is reached through the overlay.

## Pairing and the token

The app holds a Mailstack API token with the client scopes (everything a mail and SMS client needs, never `admin`).

* **Pairing code (default).** On the server, the account makes a one-use code (`pair.code`, valid 15 minutes, only its
  hash is stored). In the app (Mail, Settings) the user enters it; the app calls `POST /api/v1/pair` and receives the
  token, shown once. Wrong codes count toward the server's login throttle.
* **Pasted token.** A token made on the server with `tokens.create` can be pasted instead. It is checked against the
  server first; a wrong one never replaces a working one.
* **Storage.** The token is sealed with the same protection as the daemon's node key (TPM or DPAPI on Windows, an
  owner-only file elsewhere, optionally under `TRANSFERD_KEY_PASSPHRASE`). It is never in settings, logs, the queue or
  any reply to the window.
* **Unpair** forgets the token here and asks the server to revoke it.
* **Single sign-on (PEVV ID).** A switch exists in the settings and is off. Sign-in with an identity provider is not
  built into this client yet; pairing codes and tokens are the way in.

## Operations (control hub)

The names and arguments match the server's own, and the other Mailstack clients' (`mail.sms_thread` takes `id`, `mail.send` takes `text`, `mail.notify` takes `channel`, `to`, `body`), so a script or agent drives them alike:

`mail.status`, `mail.mailboxes`, `mail.list`, `mail.get`, `mail.search`, `mail.send`, `mail.sms_threads`,
`mail.sms_thread`, `mail.sms_send`, `mail.notify`, plus `mail.thread`, `mail.mark`, `mail.move`, `mail.delete`,
`mail.outbox`, `mail.undo_send`, `mail.attachment`, `mail.conversations`, `mail.contacts`, `mail.sms_search`,
`mail.sms_segments`, `mail.sms_gateways`, `mail.account`, and the app's own: `mail.settings_get`, `mail.settings_set`,
`mail.pair`, `mail.set_token`, `mail.unpair`, `mail.queue`, `mail.queue_retry`, `mail.queue_discard`, `mail.flush`,
`mail.sync`, `mail.notices`. Nothing administrative (`admin.*`, token management) is reachable.

## Offline queue

Mail and texts are sent through `mail.send` and `mail.sms_send`. Each send gets a `client_id`.

* If the server answers, the result is returned (`queued: false`).
* If it cannot be reached (peer away, relay down, timeout, 502-504) and the **offline queue** setting is on, the send is
  written to `queue.json` (atomically) and returned as `queued: true`. A restart keeps it.
* The background loop, and `mail.flush`, retry the queue oldest first, stopping at the first unreachable send.
* If the server **refuses** a send (bad address, scope, cap), that is returned to the user and is **not** queued; an
  item that was queued and is then refused is kept as `failed` with the server's reason, to retry or discard.
* A send whose answer was lost is safe to repeat: the server remembers the `client_id` (7 days) and returns the first
  result instead of sending again.
* Limits: 500 items, 64 MB.

## Sync and notifications

Every `poll_secs` (default 30) the daemon asks `sync.state` (a few counters). Only when the fingerprint changed does it
fetch what is new. The first sync after a start records where things stand, so opening the app never announces the
whole inbox. New mail and new texts become **notices** (at most five named one by one, then a summary). The window polls
`mail.notices` whichever page is open and shows a toast and a desktop notification. Each of sync and notification has its
own switch for mail and for SMS.

## Safety rules for what the server sends

* Mail is shown as **plain text**. HTML is turned into text by the daemon (scripts, styles and comments dropped; a link
  shows its text, not its target); raw HTML never reaches the window.
* No image or other remote content is ever fetched, so no tracking pixel fires. Nothing in a message is clickable.
* An attachment is downloaded to the app's folder under a sanitised name (no path parts, no reserved device names, no
  hidden files), within the size limit, never overwriting, and is **never opened or run** by the app.
* The server token is only ever sent to the server's loopback endpoint.

## Settings (all in Mail, Settings; each has a control)

`enabled` (off by default), `mode` (overlay or this computer), `node`, `service`, `direct_addr`, `sync_mail`, `sync_sms`,
`notify_mail`, `notify_sms`, `poll_secs` (5 to 600), `offline_queue`, `max_download_mb` (1 to 100), `pevv_sign_in`
(reserved). They are changed with `mail.settings_set` too; unknown keys and bad values are refused, never ignored.

## The Android app as an SMS gateway (design, next step)

The Mailstack gateway protocol is plain HTTP: enrol once with a one-use code (`POST /gw/v1/enroll`), say which SIM lines
exist (`hello`), long-poll for jobs (`poll`), report `sent`/`delivered`/`failed`, and post inbound texts with an
idempotency key. The TransferDaemon Android app can be that phone with the same protocol:

* the phone's daemon reaches the server over the overlay exactly as above (a gateway token instead of a client token);
* a foreground service holds the long poll; `SmsManager` sends, delivery intents report back, a receiver posts inbound;
* the user turns it on in Settings (a per-device opt-in; it needs the SMS permissions and the default-SMS-app role for
  inbound), and can turn it off at once.

It is **not built here**: it needs the Android permissions, a foreground service and a device to test on. The server side
and the protocol are done and tested with a simulated phone; the existing Mailstack gateway app already speaks it.

## Tests

* `crates/transferd-mail`: unit tests (HTTP framing, settings, queue, text safety, SMS counter) and `tests/service.rs`
  (pairing, offline queue and restart, lost-answer de-duplication, refusals, sync and notices, attachments, the
  background loop) against a stand-in server on a real socket.
* `tests/e2e_mailstack.rs`: a real `mailstack` process and two real overlay nodes: pairing with a code, mail both ways,
  search, a text delivered by the server's simulated phone, the queue across a server restart (delivered once), and
  revocation. Set `MAILSTACK_BIN` to a built server to run it.
* GUI: the parsing, validation and notice logic of the pages is unit-tested; drawing is not.
