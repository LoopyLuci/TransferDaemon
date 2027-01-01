# Changelog

## Unreleased

- Core sync from Transferd (LoopyLuci/Transferd#14): `overlay.peer_remove` unpairs a node, and `overlay.peers` says
  whether each node is paired. Fixed: a timed save of the overlay state could undo a change made at the same moment.
- Core sync from Transferd (LoopyLuci/Transferd#13): a restarted node is reachable through a relay again. Forwarded
  datagrams have their own sequence counter, and `relayd` accepts a proof for the challenge it has just replaced.
- **Security:** `transferd-webrtc` moves to webrtc 0.21 (the sans-IO `rtc` stack), and the Ed25519 and X25519 crates to 3.0, which clears RUSTSEC-2026-0620 (curve25519-dalek) and the old webrtc-dtls dependency chain. Calls keep the same signalling JSON and audio payload layout. A local bandwidth cap is now the track's maximum bitrate; the `b=AS:` line is added to the SDP sent to the peer only, because the new stack rejects an edited local description. `RtcCallSession` gained `new_outgoing_on` and `new_incoming_on` to choose the local UDP address.
- **Security:** upgrade the gRPC stack to tonic 0.12 and the control hub to axum 0.7, removing the vulnerable h2 0.3
  dependency. The generated `transferd-api` client now uses prost 0.13 and tonic 0.12.
- **Repository:** the protocol core now lives in the [Transferd](https://github.com/LoopyLuci/Transferd) repository,
  and its files are carried here byte for byte (`core.manifest`, synced with `scripts/sync-core.sh`). The Rust
  workspace moved from `transferdaemon/` to the repository root. The core's conformance tests moved to
  `crates/transferd-conformance`; the daemon's fuzz targets moved to `fuzz-app/`. The `core-sync` workflow fails if
  the two copies drift.
- **Fix:** `run_tests.ps1` and `test_e2e_two_instance.ps1` looked for the workspace one folder above the repository.
- **Fix:** `transferd-overlay` no longer calls the deprecated `AtomicU64::fetch_update`.

- **Fix:** a peer that restarts and reconnects to a session still open on this side is heard. Its control frames
  were numbered from the start again, so they matched numbers the old process had used and were acknowledged but
  dropped. Each session now starts its frame numbers at a random point. Its stream ids start at a random point too, so
  a restarted peer's first stream is not taken for resends of the old process's data. This makes the first share
  listing after an Android app restart work without restarting the desktop daemon.
- **Fix:** a daemon from this line keeps the identity, contacts and overlay node id of a machine that ran the
  October 2.3 daemon. That daemon sealed `user_data.phrase` and `overlay/node.key` in the `TDK2` format (a header
  naming the protector, then a TPM- or DPAPI-sealed blob; DPAPI with app entropy), which this line could not open,
  so it started with no identity. The `TDK2` reader and writer (`crates/transferd/src/key_protect.rs`) now back the
  phrase cache. `TDK2` files are read as they are; `TDP1` and plain caches are read and rewritten as `TDK2`. A
  sealed key is never rewritten with a weaker protector.

### ADB: Android devices over USB and Wi-Fi, from the window

See [docs/ADB.md](docs/ADB.md).

- **ADB page.** Lists devices over USB and the network, turns ADB over Wi-Fi on (with a port setting, default 5555) and
  off (back to USB only), connects and disconnects, and shows a status and a security note. Turning it on is only
  reported as done after a command has run over the network.
- **Settings** in `adb.json`: reconnect known devices automatically (on by default), and turn Wi-Fi ADB back on over USB
  after a reboot (off by default; Android 9 and older forget it on restart).
- **`transferd-adb`** crate and the `adbctl` command line, sharing one code path with the window. adb is found by itself
  (settings path, `TRANSFERD_ADB`, beside the app, the Android SDK, `PATH`, winget, Homebrew).

## 2.4.0 — 2026-11-08

### Manage the daemon, watch what happens, and update from inside the window

- **Daemon page.** Start, stop, restart, read and change `config.json`, and read the logs without leaving the window.
- **Terminal page.** Type `/help` for the commands. `/status`, `/start`, `/stop`, `/restart`, `/config`, `/activity`,
  `/update`, `/open` and the rest work the same in the window, in `transferd-cli term`, and over the control hub.
- **Activity page.** Every error, warning, hub call and connection is recorded, redacted where it names a secret, and
  kept in a rotating log (`activity.jsonl`). It can be filtered by level and category.
- **Updates.** Manual by default. The optional modes download the new release in the background, and on Windows also
  install it silently. Settings shows the installed version and the latest release side by side, and can save the
  Android APK to the device (save and copy-link; sending it to a contact is not in this release).
- **Control hub.** New `activity.*` operations, and `UpdateService` gained the update state, policy, download, APK and
  save calls. The existing calls are unchanged.

### Fixes

- The recovery phrase screen centres its word grid and fits narrow windows.
- The launcher, the window and the daemon no longer open a console window.

## 2.3.0 — 2026-10-10

### The overlay: a private network between your devices

See [docs/OVERLAY_GUIDE.md](docs/OVERLAY_GUIDE.md).

- **`transferd-overlay`**, inside the daemon. Paired devices expose and reach TCP services on each other through one
  encrypted session per peer, over every route that works: LAN, Tailscale, direct, or a relay.
- **Pairing that means pairing.** One invite pairs both ways; a session alone is not a pairing.
- **Mesh DNS.** Peers' services get host names, resolved by a resolver that checks DNSSEC upstream.
- **Reliable over bad links.** Streams are multiplexed, flow controlled and sequenced; data lost on one route is resent
  on another; a route cut mid-stream does not break the application's connection. Half-close works.
- **UDP hole punching** through cone NATs beside the relay: candidates are exchanged over the session and probes are
  authenticated (protocol v3).
- **Congestion control per route:** RTO from RFC 6298 (SRTT/RTTVAR), an AIMD window with slow start, pacing over the
  round trip, and SACK-style gap reports. On an emulated 2 MB/s, 40 ms link a stream uses 75-85% of it with about 1%
  resent. Older peers still parse the new ACK and route-report fields.
- **Throughput** on one machine: 125-144 MB/s direct, 85-96 MB/s relayed.

### Control from anywhere: the control hub, `transferd-cli`, MCP, and the GUI and TUI driven from outside

See [docs/CONTROL.md](docs/CONTROL.md).

- **The control hub.** A new crate, `transferd-control`, runs inside `transferd`. It offers every operation over
  local HTTP (`/v1/call/{op}`) and MCP (`/mcp`), and writes `control.json` so tools find it.
  - The operations are the daemon's 47 gRPC calls, each with a JSON Schema read from `transferd.proto`, plus
    `daemon.*`, `gui.*`, `tui.*` and `relay.*`.
  - Every route but health needs the token, requests from web pages are refused, and changes are audited.
- **`transferd-cli`.** A new command-line client for all of it: contacts by name, send and send-file, messages,
  transfers, groups, settings, relays, gui/tui actions, `daemon start|stop`, and `mcp` (a stdio MCP server).
- **The window can be driven from outside.** Widgets are read from egui's AccessKit tree, and real pointer and
  keyboard input is injected. Also: screenshots, and window commands (focus, resize, close...).
- **The terminal UI can be driven from outside,** including a new `--headless` mode (drawn in memory).
- **Relays from the hub.** Start and stop local `relayd`, `relayd-ws` and `dhtd`, and probe any relay.

### Delivery and transfers

- **The outbox.** A message or file sent while the peer was unreachable used to stay "pending" forever. The retry
  loop re-created the session but nothing put the message back on the wire. Now it goes out once a session exists,
  even after a restart. File paths are kept in the encrypted settings, so the store format is unchanged.
- **Contact addresses.** `AddContactRequest.address`, `ContactReply.address` and a new `SetContactAddress` RPC. The
  window's Address field used to be ignored, so direct-address contacts could not be reached.
- **Transfers:**
  - the sender's progress now counts dispatched chunks and completes on the receiver's ack; the receiver shows
    progress too;
  - transfers are named after the contact;
  - pause and resume work for a transfer that has not started (they used to be stubs);
  - cancel stops a waiting file and marks it failed.

### Desktop daemon

- **Auto-unlock.** After a restart the daemon unlocks its store with an OS-protected phrase cache: DPAPI on Windows,
  0600 elsewhere. Before, a desktop daemon lost its identity and contacts until a UI restored them.
  `TRANSFERD_AUTO_UNLOCK=off` turns it off.
- **One data folder.** `TRANSFERD_DATA_DIR` now moves the store, telemetry and downloads too, not only the token, so a
  second or portable daemon no longer shares the first one's data.
- **Connection names.** Connections show adapter names ("Ethernet") rather than GUIDs, and an unknown link speed is 0
  rather than 18446744073709551615.

### Window fixes

- The chat no longer freezes while a peer is being reached: sending and the typing indicator ran on the UI thread.
- Arrows, check marks and the send glyph render; they were empty boxes. The platform's symbol font is now a fallback.
- The message box no longer pushes the send button off the window.
- Debug builds no longer crash on the accent color (`gamma_multiply` above 1) or on scrolling to the newest message
  (`f32::MAX` offset).

### LIVE: the FULL transport matrix is proven (3 devices + relays)

The pending-session retry closed the last gap: the sender now re-establishes a
session every 2s for any contact with outbound messages stuck in "pending"
(transport tick retry loop, mirrored in the tests' pump). A relay map-gap can
no longer strand a message forever. All live legs deliver:

- desktop to Kindle, Tailscale direct lane: delivered
- desktop to Xiaomi, Tailscale direct lane: delivered
- desktop to Kindle, local relayd-ws over the tailnet: delivered
- desktop to Xiaomi, public Cloudflare Worker: delivered (Worker tail:
  Register both sides, Forward dst=yes, delivery + ack)
- desktop to desktop, public Cloudflare Worker: delivered

### LIVE: mobile relay-path delivery proven (desktop → relay → Kindle over the tailnet)

`relayd-ws` is now a real standalone binary (`crates/relayd/src/bin/relayd-ws.rs` —
the self-hosted twin of the Cloudflare Worker relay, `RELAYD_WS_BIND` /
`RELAYD_WS_*` limits). Running it on the desktop + pointing the Kindle at
`ws://100.64.0.10:18081` over the Tailscale mesh, the first mobile relay
delivery happened:

- Kindle daemon: `[relay] inbound listeners registered on 1 relays` →
  `responder session token=3015.. root=d1a2..` → `inbound chunk (2108 bytes)`.
- `desktop_sends_to_kindle_over_local_tailnet_ws_relay` passes (0.51s) with the
  message **"delivered"** — the honest assertion.

This closes the last unproven transport leg: a **mobile daemon** registering on
a WS relay + receiving. It also validated the three mobile fixes (relay
listener at startup, identity auto-restore, bounded WS connect) end-to-end.

One Windows gotcha captured for the guide: Hyper-V/WinNAT reserves the
7981–8180 TCP range (`netsh interface ipv4 show excludedportrange`) — binding a
relay there fails with WSAEACCES (10013). Use a port outside it.

### Mobile daemon: inbound relay registration + identity auto-restore

Three real gaps found while chasing the live desktop→Kindle relay E2E (the
Kindle never showed up in the Worker's routing map — `dst=NO`):

- **Mobile daemon never started its inbound relay listener**: `daemon_thread.rs`
  started the transport listener + tick + gRPC but, unlike the desktop binary,
  omitted `relay_hub::spawn_inbound_relay_listener`. A relay-configured mobile
  daemon therefore never registered its token → contacts could never reach it
  via the relay. Now spawned at startup (defers until an identity exists; the
  gRPC create/restore path re-triggers it).
- **Identity did not survive app restarts**: `with_store` persisted state but
  nothing ever restored the identity on boot (the store is phrase-encrypted and
  the mobile had no cached phrase). Added `DaemonState::with_store_and_phrase` +
  `phrase_path`: `set_phrase` now writes a phrase cache next to the store, and
  the mobile daemon auto-restores from it at boot. Verified live: the Kindle
  logs `identity restored from cached phrase` after a restart.
- **Unbounded WS connect hung registration forever**: `connect_and_register`
  called `tokio_tungstenite::connect_async` with no timeout, so a blocked/hung
  TLS handshake (Fire OS suspending outbound Cloudflare TLS) left
  `RelayHub::start` stuck and the daemon silently unregistered. The connect is
  now bounded (30s) and surfaces `relay WS connect timed out` as a proper error.
- Diagnostic: `spawn_inbound_relay_listener` now logs when no relays are
  configured/unresolvable (was a silent return).

### Honest relay tests

- `desktop_sends_to_real_kindle_over_public_worker` no longer `return`s
  (passes) when the relay handshake fails — it panics with the error. Relay +
  direct-lane tests require **"delivered"**, not "sent".

### Cloudflare Worker DO-map fixes (live ground truth)

Diagnosed live with `wrangler tail` (HARBOR logs): the desktop↔desktop path is
healthy (Register ×2, Forward both ways, `dst=yes`), and a desktop→Kindle
forward showed `dst=NO` — the Kindle's socket was never in the Worker's
routing map. The root causes were staleness + destructive rebuild:

- **Expiry pruning (new)**: entries whose 90s TTL lapsed are now pruned. Mobile
  sockets routinely drop WITHOUT a close frame (silent network loss), so a dead
  entry previously lingered forever and silently swallowed every forward to
  that token → "pending" forever.
- **Message-derived mapping (new)**: Register/Keepalive (which carry the
  sender's OWN token) now re-assert that socket as the live owner — the map
  self-heals on the next keepalive after a hibernation wake, with no reliance
  on `_meta` persistence. Forward carries the DESTINATION's token, so it never
  remaps the sender onto it.
- **Non-destructive rebuild**: `rebuildClients` no longer deletes `reg:`
  markers it cannot correlate (a missing `_meta` is not a reason to destroy a
  registration); it only drops entries whose socket is actually closed.
- **TokenNotFound error to the sender** when the destination is gone/lapsed, so
  the ATE fails the lane over to another relay instead of silently dropping.
- HARBOR logs on Keepalive/Close/Prune for visibility.

### Honest relay tests

The live relay/direct-lane tests now require **"delivered"** (destination
received), not "sent" (relay merely acked the forward). The old `sent`
assertion masked the Kindle failure — the Worker never had the Kindle's token
in its map, yet the test passed on the sender-side ack. Now:
`desktop_sends_to_real_kindle_over_public_worker`,
`desktop_sends_to_xiaomi_over_public_worker`, and both tailnet direct-lane
tests fail unless the message reaches the device.

### Polished scaling controls + larger defaults

- **Preset quick-picks** for both UI scaling and Text size: a segmented row of
  5 options (Compact / Normal / Comfortable / Large / Extra, and Small /
  Normal / Comfortable / Large / Extra) with the active preset highlighted.
- **Slider + manual input side by side**: each control pairs the slider with an
  editable `DragValue` (type a precise value, ±0.01), so there are three ways
  to set it — preset, slider, or direct entry.
- **Bigger defaults**: fresh installs now ship at `ui_scale = 1.1` and
  `font_scale = 1.1` (combined ≈ 1.21× the platform density), so the app reads
  comfortably out of the box. Ranges widened to 0.8–1.5 for both. Existing
  installs keep their persisted values.
- Each control has a "Default" reset (back to 1.1) and hover tooltips showing
  the exact multiplier.

### Appearance settings — theme, accent color, UI scaling, text size

- **Theme**: OLED / Dark / Light / High Contrast (was already present).
- **Accent color** (new): 8 presets (blue, green, orange, purple, red, teal,
  pink, amber) — swatch picker in Settings. The accent re-themes buttons,
  active tabs, outbound bubbles, focus borders and selection globally.
- **UI scaling** (new): 0.8–1.4 slider — zooms the whole interface (layouts,
  spacing, touch targets) on top of the platform density.
- **Text size** (new): 0.85–1.4 slider — scales text further without changing
  layout density.
- Both sliders have a "Reset" (100%) button; every control has hover help.
- **Persistence**: all four preferences are saved to the local DB
  (`appearance.*`) and restored on next launch (legacy `theme` key still read).
- **Scaling model**: `pixels_per_point = base_density × ui_scale × font_scale`.
  On Android the base is the device density (so Display-size changes still
  re-track); on desktop it is the OS-DPI value captured on first frame. The
  multiplier model means every element — including explicitly-sized text —
  scales globally on any screen.
- Refactor: `UiPreferences` is the single appearance struct; `DesignTokens`
  derives palette (with accent override), scaled typography and theme from it.

### High-quality responsive UI (Android + Desktop)

- **Scrollable bottom nav bar (phone)**: each tab is a fixed comfortable width;
  tabs that don't fit are reached by side-scrolling (touch drag, mouse drag, or
  shift+wheel). No more squeezing 7 tabs into whatever width is available.
- **Auto-reveal**: when the active tab changes, the strip scrolls the tab into
  view (centers it) — one-shot, so manual side-scrolling is never overridden.
- **Left nav rail (tablet/desktop)**: at widths >= 600pt the bottom strip
  becomes a vertical navigation rail on the left edge — the standard desktop
  pattern — so the app scales from a phone up to a maximized desktop window.
- **Polish**: active tab renders as an accent pill with inverse text + subtle
  border stroke; consistent touch targets.

## v2.2.0 - 2026-09-27

### WS relay resilience (from the on-device E2E)

- **Self-healing WS client**: `RelayWsClient` is now a connection manager —
  reconnects + re-registers with backoff on a dropped socket, feeds a stable
  inbound channel, and re-registers every 45s so registrations survive relay
  hibernation. A dead relay link no longer lapses a registration forever.
- **Worker hibernation recovery**: the DO rebuilds its token→socket map from
  `state.getWebSockets()` on every message (token persisted on `_meta`), so
  forwards route again after a free-tier hibernation wake.
- **Authority-based relay matching**: `ensure_contact_session` matches relays
  by hostname:port (not resolved IP), fixing DNS round-robin breaking sessions
  on DNS-named relays (Cloudflare Worker).
- `mobile_identity` example (create/fetch an on-device identity via adb
  forward) + an ignored desktop→real-Kindle E2E test. 250 tests, clippy clean.

### Data-transfer limits (presets + custom) at every layer

- **Limits model** (`relayd::limits`): `Preset` quick-picks (1 MB → 5 GB +
  Unbounded), `MaxBytes { preset | custom }`, content types
  (message/photo/video/voice/file/call, MIME-classified), `TransferLimits`
  (per-type caps + daily/weekly/monthly budgets). One serde/bincode-stable
  model shared by users and relay nodes.
- **Relay nodes enforce**: `relayd`, `relayd-ws` and the Cloudflare Worker
  refuse over-size blobs (`MAX_BLOB_BYTES`) and per-token bandwidth budgets
  (`MAX_MB_PER_DAY/WEEK/MONTH`) via a rolling `BandwidthTracker` — an
  over-budget FORWARD is refused before the relay commits bandwidth.
- **Peers enforce**: `PeerEndpoint.limits` + `Contact.limits` advertise what a
  peer accepts; the sender refuses text/files over the peer's advertised caps
  (`failed_precondition`); the receiver drops inbound transfers over its own
  caps.
- **Config**: daemon env keys (`TRANSFERD_MAX_MSG/PHOTO/VIDEO/VOICE/FILE_BYTES`,
  `TRANSFERD_CALL_KBPS`, `TRANSFERD_MAX_MB_PER_DAY/WEEK/MONTH`; presets like
  `"5mb"` or byte counts) — the same keys work in the mobile `daemon.config`.
- 14 new tests: presets, bandwidth windows + rollover, relay forward refusal,
  daemon sender/receiver enforcement. **247 tests green**, clippy clean.

## v2.1.0 - 2026-09-26

### Autonomous nodes + resilient transport

- **Live Internet E2E**: the free-tier Cloudflare Worker relay is deployed at
  `transferd-relay.limpidluci.workers.dev`; two daemons deliver a message
  across the public Internet through it (ignored test
  `text_delivers_between_two_daemons_over_public_cloudflare_worker`). The live
  E2E caught three Worker bugs (WebSocket hibernation forbids `ws.accept()`;
  tag bytes swapped vs `relayd::protocol`; the `>=32` guard dropped the bare
  Challenge ask) and forced daemon-side `wss://` relays, DNS hostname relay
  addresses (SNI-correct TLS connect + hostname publish/discover), a 30s
  challenge timeout (DO cold start), and rustls TLS support.

- **Multi-relay protocol + auto-routing**: a peer publishes a LIST of relay
  endpoints (`PeerEndpoint.relays`); `TRANSFERD_RELAY_ADDR` is comma-separated;
  a session builds one lane per shared relay and the ATE fails over when a
  relay dies (proven both directions by `text_round_trips_over_two_relays_with_failover`).
  The handshake routes through the first relay that responds.
- **WebSocket relay (`relayd-ws`)**: the same blind, PoW-authenticated relay
  over WebSocket frames (same wire format) — traverses any NAT/firewall.
- **WS relay client lane**: `TRANSFERD_RELAY_ADDR` accepts `ws://` entries,
  `RelayWsClient`/`RelayWsLane` carry the daemon's traffic over `relayd-ws` or
  the Cloudflare Worker, endpoints publish `ws://` addresses, and sessions build
  a WS lane per shared WS relay (proven end-to-end by
  `text_delivers_between_two_daemons_over_ws_relay`).
- **Tailscale / direct-lane P2P**: the daemon detects LAN + Tailscale
  (100.64/10) addresses, binds its peer transport reachably via
  `TRANSFERD_BIND_ADDR`, and publishes `tcp://` direct endpoints to the DHT.
  Discovery PREFERS the direct address over any relay, so peers sharing a
  tailnet/LAN connect directly — no relay involved (proven by
  `peer_discovers_direct_address_and_connects_without_a_relay`).
- **Ops matrix**: `relayd-ws` added to the Docker image + compose stack,
  NGINX reverse-proxy configs (UDP relay, UDP DHT, TLS'd WebSocket relay,
  HTTP/2 gRPC), Android node-mode doc (`docs/ANDROID_NODE.md`) and router
  (OpenWrt) cross-compile guide (`docs/OPENWRT.md`).
- **Cloudflare free-tier Worker** (`deploy/cloudflare-worker/`): the relay as a
  Durable Object on Cloudflare's edge, zero servers, byte-level bincode
  compatible with the Rust client. PoW delegated to Cloudflare edge protections;
  self-hosted relays keep full BLAKE3 PoW.
- **System design** (`docs/NODE_SYSTEM.md`): node roles (relay/relay-ws/
  bootstrap/peer/ingress), the ranked-lanes transport model, the deployment
  matrix (VPS/Docker/Cloudflare/Android/router/metal), Tailscale/NGINX
  integration plan, and the security/evolution model.

## v2.0.1 - 2026-09-26

### Hosted relay + Internet-routability

- **`DhtNode::start_with_advertised` + `TRANSFERD_DHT_ADVERTISE`**: a DHT node bound to `0.0.0.0` (as a public bootstrap must be) can now advertise its externally-reachable address, fixing the #22 wildcard problem for public operation. New test `advertised_address_is_used_for_routing`.
- **`dhtd`** (transferd-relay): standalone DHT bootstrap binary for a VPS.
- **Deployment package** (`deploy/relayd.Dockerfile`, `docker-compose.yml`, `docs/DEPLOYMENT.md`): runs `relayd` + `dhtd` publicly. NAT rationale documented (45 s keepalive inside the 90 s relay TTL; reply-to-src; bootstrap-centric discovery), client config for desktop env + mobile `daemon.config`, and the security model (PoW difficulty, per-IP token bucket, TTL pruning).

## v2.0.0 - 2026-09-26

### On-device relay E2E (desktop <-> Kindle over the LAN relay)

- **Bidirectional relay sessions fixed**: `RelayHub` now keeps BOTH roles per peer (keyed by `(peer_token, we_initiated)`), so a peer that initiates to us AND that we initiate to no longer overwrites the first session. Proven by a new `text_round_trips_between_two_daemons_over_relay` test AND a live desktop↔Kindle **bidirectional conversation** over the LAN relay on the Fire (each side sent and received).
- **Post-quantum ratchet**: the double ratchet's DH steps now ALSO perform an ML-KEM-768 encapsulation, mixing `kem_ss` into the root alongside the X25519 DH output. An attacker holding all classical secrets can't derive post-ratchet keys (verified by `kem_mix_blocks_classical_only_future_secrecy`). First message publishes both X25519 + ML-KEM keys; DH-step messages carry the 1088-byte KEM ciphertext.
- **Mobile daemon.config**: the Android daemon reads `TRANSFERD_RELAY_ADDR` / `TRANSFERD_DHT_*` from `<files>/TransferDaemon/daemon.config` (Android cannot take env vars), so a device can be pointed at a relay without a rebuild.
- **Inbound dedup bug fixed**: `store_inbound_text` dedup'd by `msg_id` alone, but the per-daemon "d-N" id counter makes ids collide across peers - silently dropping real inbound messages. Now dedups on `(sender_pk, msg_id)`.
- **Verified on real hardware**: a desktop daemon discovers the Kindle via the DHT, completes the authenticated hybrid relay handshake, and delivers a ratcheted message over the LAN relay - applied on-device and surfaced as a system notification.
- **Cross-host UDP fixes**: DHT replies now go to the datagram's actual source (not the peer's advertised address); a `127.0.0.1`-bound UDP socket cannot route to the LAN, so cross-host DHT nodes must bind explicit LAN IPs; `adb forward/reverse` is TCP-only so a UDP relay/DHT needs a shared LAN subnet.
- **relayd crash fixed**: a transient `WSAECONNRESET` (10054) on Windows - an ICMP echo from a just-closed client socket - used to kill the relay's recv loop; it now logs and continues with a 10ms backoff.
- **Transport tick moved into the library**: the 50ms flush/dispatch tick was only in the desktop binary, so the mobile daemon could receive but never send (messages stuck "pending"). Now `transferd::transport::spawn_transport_tick(state)` is called by the binary, the mobile daemon, and any embedder.

### Protocol v2 - authenticated, post-quantum, forward-secret

- **Authenticated hybrid handshake on the wire** (direct TCP + relay): X25519 + ML-KEM-768 key exchange bound to the Ed25519 + ML-DSA-87 hybrid identity via BLAKE3-transcript signatures - a man-in-the-middle cannot substitute key material without the victim's signing key. Replaces the original X25519-only scheme.
- **Ciphersuite registry with sunset dates** - new KEMs can be added and old ones retired without breaking existing clients.
- **Peer-identity enforcement + trust-on-first-use**: session establishment verifies the peer's authenticated identity against the contact; a changed identity on later sessions is refused. Both peers derive a Signal-style **safety number** shown in the chat header for out-of-band verification.
- **Per-message forward secrecy (double ratchet)**: every message is encrypted under a fresh key from a BLAKE3 KDF chain, with periodic X25519 DH ratchet steps - a recorded wire survives even a mid-session key compromise.

### Chat experience

- Live **typing indicators**, distinct **read-receipt** state, **replies + emoji reactions**, auto-saved **drafts**, an **app-lock PIN** gate, and **media previews** (image thumbnails in chat).

### Mobile (Android)

- **System notifications** for incoming messages (verified live on a Kindle Fire via a real inbound message), **share-intent** ("share to TransferDaemon" from any app), **SAF file picker** with persistable URI permissions, and the on-device **direct TCP transport listener**.
- Verified end-to-end on a Kindle Fire: identity creation, authenticated handshake, ratcheted delivery, and notification posting.

### Operations & engineering

- **Local on-device CI/CD pipeline** (`build_pipeline.ps1`): preflight -> static checks -> full tests + deterministic wire fuzz -> desktop EXEs -> 3-ABI Android APK (gradle + apksigner) -> **deploy + smoke on a connected device**, with per-stage timing and a JSON report.
- **Fuzz-in-CI** (2M-iteration adversarial sweep over every untrusted parser), transport **benchmarks**, and a **manual, opt-in auto-updater** (no background phone-home).
- **Connections tab** with real ATE lane metrics (RTT, bandwidth, policy control).

---
## v1.0.1 — 2026-05-15

### Telemetry UI + Android compatibility

**Telemetry**
- `TelemetryService` gRPC streaming with `SystemHealth` event push
- `TelemetryPage` (egui): live sparkline, CPU/memory cards, scrollable event log
- `TelemetryPage` (TUI): same metrics in a ratatui panel
- `daemon_addr` now wired into `TransferDaemonApp::state` on Android so `TelemetryPage` auto-connects its gRPC stream on first tab open

**Android**
- `minSdk` lowered from 24 → 22; `PermissionsActivity` guards runtime-permission calls behind `Build.VERSION.SDK_INT >= 23` so the app installs and runs on Android 5.1.1 (API 22) devices (e.g. Amazon Kindle Fire KFSUWI)
- Keyboard backspace fix: `Selection.setSelection(s, SENTINEL.length())` after `s.replace()` in `afterTextChanged` ensures the cursor is positioned after the sentinel char so `deleteSurroundingText(1,0)` finds a character to delete
- Typing latency fix: `EGUI_CTX` global + `notify_repaint()` called from JNI keyboard delivery functions wakes the egui render loop immediately; 100ms repaint scheduled while keyboard is open
- DPI/blurry-text fix: `query_device_density()` JNI helper queries `DisplayMetrics.densityDpi` from the Java Activity jobject (`app.activity_as_ptr()` in android-activity 0.5); sets `cc.egui_ctx.set_pixels_per_point(densityDpi / 160.0)` at startup; correctly overrides Amazon Fire OS's compatibility override that sets `DisplayMetrics.density = 1.0` while leaving `densityDpi = 240` on hdpi hardware (e.g. Kindle Fire: `pixels_per_point 1.00 → 1.50`)
- Verified on Kindle Fire KFSUWI (API 22, arm64-v8a): JNI loads, keyboard helper registers, daemon starts on 127.0.0.1:50051, gRPC connects, `TransferDaemonApp` constructs, SQLite DB opens — process stable at ~51 MB RSS, no crash

---

## v1.0.0 — 2026-05-14

### Initial production release

**Core data plane**
- DMI zero-copy ring buffer with mirrored hugepages and 128-byte `VBusDmiDescriptor`
- AES-256-GCM + BLAKE3 fused SIMD encryption via `DmiEncryptor`
- Hybrid post-quantum handshake: X25519 + ML-KEM-768 → `SessionKey`

**Transport**
- ECF-RG ATE multi-path scheduler with lane health monitoring
- `TransportLane` trait: `RelayLane` (UDP), `TcpLane` (binary-framed AES-GCM), `DmiLane`, `SwarmLane` (stub)
- `WireChunk` shared wire type; `ProtocolPlugin` + `PluginRegistry`

**Relay**
- Blind relay daemon (`relayd`) with BLAKE3 proof-of-work
- Forwarding table with TTL, ephemeral session tokens, no plaintext at relay

**gRPC daemon**
- Six tonic services: `AccountService`, `FriendService`, `MessageService`, `TransferService`, `SettingsService`, `CallService`
- `DaemonState` in-memory store; `add_all_services()` wires all services to a tonic server
- `CallService` with server-streaming `StreamCallEvents` via `tokio::sync::broadcast`

**Desktop UI**
- egui/eframe immediate-mode GPU UI, OLED dark theme, 420×740 window
- Pages: Home, Contacts, Chat (with call overlay), Transfers, Settings
- `DaemonApi` trait; `GrpcDaemon` for live daemon, `MockDaemon` for offline development
- Call overlay: Outgoing / Incoming / Active states with mute and hang-up controls

**Calls**
- `SimulatedCallSession`: full state machine (Idle → Outgoing/Incoming → Active → Ended)
- `MediaCapture` trait: `MockMediaCapture` (440 Hz sine + color-bar video), `SilentCapture`
- `CallManager` for single active call lifecycle
- ICE candidate pre-seeding and JSON roundtrip

**Mobile**
- `transferd-mobile` cdylib with C-ABI `start_daemon()` / `start_ui()`
- Platform dispatch: Android/iOS stubs, desktop no-op

**Launcher & Installer**
- `probe_daemon`, `wait_for_daemon`, `find_binary`, `spawn_daemon`
- Binary search: sibling directory → platform install prefix → PATH
- `install.sh` (Linux), `install_mac.sh` (macOS), `install.ps1` (Windows)
- Autostart: systemd user service / launchd agent / Windows scheduled task

**Terminal TUI**
- `transferd-tui` crate: full ratatui 0.27 + crossterm 0.27 terminal UI
- Onboarding flow (Welcome → EnterName → ShowPhrase → ConfirmPhrase), BIP-39 + Ed25519
- Tabs: Chats (split pane, message history, send input), Contacts, Transfers (Gauge progress bars), Settings
- Live call overlay — corner widget for audio calls, right-half overlay for video
- Modals: AddContact (QR / hex key), SendFile, ConfirmDelete, ShowQr, RevealPhrase
- `GrpcDaemon` (live) / `MockDaemon` (offline fallback) — same `DaemonApi` trait as egui UI
- 250 ms tick for transfer and video refresh; 50 ms crossterm event poll

**Terminal video calling**
- `transferd-tui-video` crate: `VideoCallOverlay` widget with four adaptive rendering backends
- **Kitty graphics protocol** — APC escape sequences, chunked base64 RGBA, image ID reuse
- **Sixel protocol** — DCS band encoding, 216-color cube palette, RLE compression
- **Half-block Unicode** — `▀` with per-cell Rgb fg/bg mapped to camera pixel pairs (default fallback)
- **ASCII art** — luminance-mapped characters for basic terminals
- Runtime capability detection from `TERM` / `TERM_PROGRAM` / `COLORTERM`; override via `TRANSFERD_VIDEO_BACKEND`
- `DesktopMediaCapture` (feature `desktop-capture`): real webcam via **nokhwa** (MSMF/v4l2/AVFoundation) and real microphone via **cpal** (WASAPI/ALSA/CoreAudio); graceful hardware-absent fallback to silence / no-video

**WebRTC end-to-end test harness**
- `GrpcSignaling` module in `transferd-webrtc` (feature `grpc-signaling`): thin gRPC wrapper for `StartCall`, `AcceptCall`, `SendIceCandidate`, `EndCall`, `StreamCallEvents`
- `tests/webrtc_e2e.rs`: full gRPC signaling flow — invite → accept → ICE exchange → video frame delivery, using `SimulatedCallSession` + `MockMediaCapture` loopback
- Fixed broadcast-timing invariant: both subscribers must call `StreamCallEvents` before `StartCall`
- Fixed `daemon_restore_identity_twelve_words` test: replaced hardcoded invalid BIP-39 phrase with dynamically generated one

**Packaging**
- `installer/windows/TransferDaemon.wxs` — WiX 4 MSI; embeds all four binaries, creates Start Menu entry + desktop shortcut, supports `MajorUpgrade`
- `installer/windows/build.ps1` — automated build + MSI pipeline; `installer\windows\build.ps1` produces `dist/TransferDaemon-1.0.0.msi` (5.7 MB)
- `installer/linux/build-deb.sh` — `dpkg-deb` package with FHS layout, `.desktop` file
- `installer/linux/build-rpm.sh` — `rpmbuild` spec-file pipeline
- `installer/macos/build-dmg.sh` — `.app` bundle, `Info.plist`, drag-to-Applications DMG; optional `codesign` + `xcrun notarytool` hooks
- `installer/macos/entitlements.plist` — hardened runtime entitlements for camera, mic, network, and file access

**Test suite: 120+ tests, 0 failures**
