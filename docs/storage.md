# Storage review (CLI dry run)

This is an advisory ledger for cooperating projects, not a filesystem scanner. A project declares an opaque, node-local ID (ASCII letters, digits, `-`, `_`, up to 128 characters), a positive size estimate in bytes and a full listed thread ID. No paths, build-system assumptions, process inspection, cleanup, scheduled work, NAS traffic or automatic subscriptions. Only the ledger and normal Stitch event/thread metadata change. Nothing here authorizes deletion.

## Try it

Use a matching CLI and node. Set `owner` to the full ID of a disposable test thread from `stitch threads --all`. Use a new allocation ID for each example; there is no unregister or reassignment yet.

```sh
stitch storage register demo-cache --owner "$owner" --bytes 1048576
stitch storage plan                         # unknown-activity: protected
stitch storage lease demo-cache              # exclusive; note returned token
stitch storage plan --pressure-bytes 500000  # still leased
# Only after all users stop; substitute the token from lease:
stitch storage idle demo-cache --token 2 --bytes 1200000
stitch storage plan --pressure-bytes 500000  # ask-owner; no event sent
```

Only if you want to wake the thread, spend its budget and allow it to answer:

```sh
stitch event subscribe "storage/review/$owner" --thread "$owner" --answers --max-per-hour 2
stitch storage ask demo-cache --pressure-bytes 500000
stitch storage plan --pressure-bytes 500000
# When finished: stitch event unsubscribe <subscription-id>
```

This uses ordinary [events](events.md), including capability profiles and possible persistent taint on untrusted delivery. Prefer a disposable owner. The topic and payload (ID, estimate, idle timestamp and simulated pressure) are visible locally; don't put secrets in IDs. The CLI checks the running node's subscription snapshot before sending: exactly one matching, active, exact-topic answering subscription for that owner, no wildcard overlaps. This is a preflight, **not atomic routing**: don't change subscriptions during a review. A concurrent change can wake another subscriber; multiple matches or a wrong responder invalidate the reply. No background retries. Only `ask` publishes, for one eligible ID, with a 90-second deadline. Timeout, invalid response, missing owner or lack of a matching node preserves data.

Answer with `event_reply` on the delivered ask ID:

- `{"action":"release"}` → `would-release`, for this idle generation only.
- `{"action":"retain","hours":24}` → protected for 1–168 whole hours; expiry means ask again, never release.
- `{"action":"archive"}` → preserve indefinitely. No verification mechanism exists yet. Even a racing new lease keeps this hold; a stale release or retain cannot apply.

## Contract and limits

- Before any use, acquire the single lease and keep its generation token. After **all** use stops, explicitly attest idle. A new registration can also go straight to idle without a token if already unused. Crashed users leave leases protected indefinitely. Tokens prevent stale transitions, not hostile local access. Uninstrumented use is invisible; this is not safe for actual reclamation.
- Normal review starts after 24 hours idle, oldest first. A supplied positive shortfall simulates immediate pressure: rank by bytes contributing toward it (capped at the shortfall), then idle age. Protected entries come last. Pressure never overrides lease, retention, archive, missing listed owner (including compaction), unknown activity or future idle timestamp. Thread lifetime and message timestamps are not activity signals.
- Local `storage-v1.json` in the CLI data directory, serialized with a separate file lock and atomic replacement. No sync or store migration. A corrupt ledger fails closed; an interrupted write may leave `storage-v1.next` blocking subsequent writes. The lock is not held over an event wait. A reply is recorded only by the waiting CLI, not recoverable if interrupted. Decisions are advisory snapshots, not reservations. Future work would require directed atomic delivery, durable coordination, verified allocation identity and archive verification before any destructive operation could be considered.
