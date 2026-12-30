# Read-only light dashboard trial (§2.38)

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

## Checks

`cargo test --locked -p stitch-ffi --example light` checks request validation and grant creation. On macOS, with a test sidecar running, `swift tools/light-smoke.swift "$NEW_GRANT_FILE"` checks CryptoKit interoperability and replay rejection directly over loopback, not the tunnel or device. It prints no grant or dashboard fields.
