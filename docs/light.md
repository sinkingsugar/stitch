# Read-only light dashboard (§2.39)

## Node registration (W7)

A desktop Unix node can serve **one** independent light grant. Off by default. Choose an always-on node whose local view you trust. No laptop, inbound port, sidecar or remote-web session is involved. Use a gateway implementing the protocol below and a new export path in a private, unsynced directory:

```sh
stitch light provision --gateway https://example.org --out "$NEW_GRANT_FILE" --hours 168 --threads
# Later, on the same node:
stitch light revoke
```

Run these locally as the user owning the node data. The configured node name goes into the grant. Omit `--threads` for dashboard only. Lifetime is 1–8760 hours (default 24). Provisioning does not start the node. The running node picks up changes within a few seconds; an offline node picks them up at startup. Transfer the mode-0600 JSON privately and delete the export. It grants both read and responder authority. Deleting the export **does not revoke**. Revoke before reprovisioning, even after expiry; rotation changes both route and key. Revocation cannot recall data already sent or cached.

The local mode-0600 `light-v1` file in the data directory contains the two independent random secrets, settings and a bounded replay journal. Keep the directory private; exclude this file from backups and transfers. Never restore an old journal under the same key. Every authenticated pull consumes a UUID (16,384 total per grant, both scopes); the node syncs it to disk before reading. Revoke and issue a new grant if exhausted or damaged. Only dashboard samples and handles are volatile. A reconnect keeps them; a restart requires refreshing the dashboard for new handles. Keep both clocks accurate.

### Gateway contract

- Specify a canonical HTTPS origin, not a path, query, credentials or redirect. The node connects outbound over WSS `/_light/v1/connect`, `Authorization: Bearer <64 lowercase hex characters>` encoding 32 random registration bytes. The worker hashes the **decoded bytes** with SHA-256, uses the lowercase hex digest as the stable route and upgrades with 101. Do not log headers or bodies. This credential permits routing, not decryption.
- Client URL: `https://example.org/_light/v1/{route}/v1/dashboard`. Accept only binary POST bodies, no caching, redirects or retries. Rate-limit and bound outstanding requests. Forward a binary WebSocket message: 16 opaque correlation bytes then the encrypted pull below (≤1024 bytes). Match replies by this prefix within the socket; return the remaining ciphertext (≤131072 bytes) with HTTP 200, or an empty error for ID alone, timeout or disconnect. Drop unmatched replies. No unsolicited application messages. Use standard WebSocket ping/pong. The node retries failed connections with jitter and exponential backoff up to about a minute. Timing, sizes, route and availability are visible to the gateway; the grant key is not.
- Same JSON grant, AES-GCM, sample and handle semantics as the trials below. The node processes one request at a time per connection. Only the trial uses a local listener.

### Disposable integration

Start a compatible local worker on `127.0.0.1:8787` (for a Cloudflare Worker project, `wrangler dev --local --ip 127.0.0.1 --port 8787`). Only debug builds allow this HTTP/WS loopback exception. In a separate shell:

```sh
cargo build --locked -p stitch-cli
D=$(mktemp -d)
S=$PWD/target/debug/stitch
"$S" --data "$D" setup --name sample --local
"$S" --data "$D" light provision --gateway http://127.0.0.1:8787 --out "$D/grant.json" --threads --hours 1
"$S" --data "$D" node &
P=$!
# Once connected, on macOS:
swift tools/light-smoke.swift "$D/grant.json" --worker
"$S" --data "$D" light revoke
# Check that a new pull now fails. Stop only the disposable foreground process.
kill -INT "$P"
wait "$P"
```

Remove the disposable directory after testing. `cargo test --locked -p stitch-node --lib light::` includes a loopback WebSocket worker fixture with reconnect, service restart, replay and revocation tests; it needs no gateway account.

## Disposable listener trial (W5)

Unix only. No installation or pairing with a node. Use an existing trusted Stitch index and a private directory for a **new** grant file. The example uses SQLite's read-only WAL snapshot, not an immutable copy: leave the database and its WAL/shared memory together. It does not start a node, migrate the schema or write records.

```sh
cargo build --release --locked -p stitch-ffi --example light
target/release/examples/light "$INDEX_PATH" "$NODE_LABEL" https://example.org "$NEW_GRANT_FILE"
```

Supply the canonical HTTPS origin of your own tunnel (lowercase, no credentials, path or query). Forward only `POST /v1/dashboard` to `http://127.0.0.1:39761` using HTTP/1.1. Limit traffic at the tunnel; don't cache, log bodies, redirect or retry. The process binds only that loopback address. It makes no tunnel or outbound connection. The tunnel sees timing and lengths and can deny service.

Transfer the mode-0600 JSON file (`url` including path, `key` standard base64, `expires` Unix seconds, `node` label) privately. Anyone with it can read potentially sensitive titles and impersonate the responder. Never paste it into logs or a URL. Stop the process to revoke; deleting the file alone doesn't revoke copies. Remove the file after transfer and close the tunnel after testing. Each start creates a fresh key valid for four hours.

Send raw AES-256-GCM combined bytes (fresh random 12-byte nonce, ciphertext, 16-byte tag) in both directions. Authenticate UTF-8 `stitch.light.v1.request` on pulls and `stitch.light.v1.response` on replies. Plaintext is UTF-8 JSON:

- Pull: `{"id":"12345678-1234-4234-8234-123456789abc","at":1800000000}`. Use a fresh UUID per attempt and integer Unix seconds within 90 seconds of server time.
- HTTP 200: `{"id":"12345678-1234-4234-8234-123456789abc","at":1800000001,"node":"sample","cards":[{"lane":"recent","title":"Example","subtitle":"Thread","at":1799999999}]}`. Verify authentication, exact outstanding ID, node, expiry and freshness. Other statuses and timeouts are failures.

The answer time isn't a sync watermark. Cards use the local dashboard ranking (attention, active, recent), without live running hints or place paths. At most 42 cards; title and subtitle each at most 120 Unicode scalars. One snapshot at a time, 16 connections, six seconds per connection, 1 KiB encrypted pull, 16,384 unique authenticated IDs per grant. A timed-out read can finish in the background; no more reads start until it finishes. Work per snapshot depends on the trusted index size.

## Optional thread reads (W6)

Append `--threads` as the final argument to opt in **with a new grant**. This binds only `127.0.0.1:39762` instead of 39761; point a separate HTTPS origin at that listener. The grant adds `"threads":true`. It authorizes sensitive conversation text, not just titles. Trust the indexed record roots as well as the database. Without this flag the dashboard-only protocol and port are unchanged. No writes, alternate routes or fallback to another service.

Same endpoint, encryption, AAD, UUID and expiry rules. W6 dashboards add `sampledAt` (Unix seconds when sampling began), and each card adds `pinned` (boolean) and optionally `thread` (opaque string). The process may reuse the completed dashboard for five seconds. `at` is still the time this request was answered; show the sample time separately. Neither proves freshness on the owner. Dashboard and tail each have one independent worker; concurrent dashboard requests can share a sample. Replay protection spans both kinds of pull.

Add `"thread":"<handle>"` to a fresh pull to request that card’s tail. A successful response has `id`, `at`, `node`, the same `thread`, and `messages` instead of `cards`, for example `[{"role":"user","text":"Hello"},{"role":"assistant","text":"Hi"}]`. Verify the handle as well as the ordinary reply fields. Handles are random per process/grant, limited to 128 most recently offered threads and ten minutes since last offered on a generated dashboard. Refresh the dashboard if a handle is unavailable. Never send record IDs. A tail rechecks visibility against the index even while the dashboard is cached.

Only the selected thread’s sealed linear history, newest 24 segments and 8 MiB maximum, is read. Index metadata work depends on thread size. No open journal, inherited transcript, provider-native content, tool events, attachments or context parts. Ambiguous branches, rewinds, missing data and over-budget reads can be unavailable. At most ten ordinary user and assistant text messages, chronological, each clipped to 1200 Unicode scalars. An empty list is valid. Text itself can still contain secrets.

## Checks

`cargo test --locked -p stitch-node --lib light::` checks request validation, grant creation, concurrent pulls, cache reuse, replay and tail restrictions on synthetic records. On macOS, with a dashboard-only (W5) test sidecar running, `swift tools/light-smoke.swift "$NEW_GRANT_FILE"` checks CryptoKit interoperability and replay rejection directly over loopback, not the tunnel or device. It prints no grant or dashboard fields.
