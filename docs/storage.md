# Storage review (dry run)

The local node owns an advisory ledger for cooperating projects. Use a matching CLI and already running node. The CLI sends `Request::Storage` and prints JSON. No build-system assumptions, paths, scanning, cleanup, automatic subscriptions, scheduled work or NAS traffic. No result authorizes deletion.

## Try it

Set `owner` to the full ID of a disposable test thread from `stitch threads --all`. Use a new opaque allocation ID (1–128 ASCII letters, digits, `-`, `_`) and a positive byte estimate. No unregister or reassignment yet.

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

The topic uses the **original** owner ID. The node selects exactly one active, exact-topic answering subscription, checks its thread against the owner through compactions and dispatches to that subscription alone. Wildcards are not targeted. This is a restriction on storage dispatch, not a private namespace: ordinary event publishers can still use the same topic. Standard [event](events.md) filters, limits and capability profiles apply, including possible persistent taint on untrusted delivery. IDs, sizes, timestamps and pressure are local metadata; don't put secrets in IDs.

Answer with `event_reply` on the delivered ask ID. The event schema accepts:

- `{"action":"release"}` → `would-release` for this idle generation only.
- `{"action":"retain","hours":24}` → protected for 1–168 whole hours; expiry means ask again, never release.
- `{"action":"archive"}` → preserve indefinitely. No verification mechanism exists. A valid archive hold survives a racing lease without changing its token.

## Contract and limits

- Plan reads a snapshot without creating or writing ledger files. Local user requests can manage allocations. Identified writable, unrestricted thread callers can register, lease and idle their own allocations only, subject to normal shell approval. Only user standing can ask. Fixers, embedded nodes and remote web requests are not served. No new sandbox file access. Tokens guard against stale transitions, not hostile local access.
- Acquire a lease before any use. A crash leaves it protected indefinitely. Explicitly attest idle only after **all** use stops. A new registration may go straight to idle without a token if already unused. Uninstrumented use is invisible.
- Normal review starts after 24 hours idle, oldest first. Positive simulated pressure ranks immediately by contribution capped at the shortfall, then idle age. Protected entries come last. Pressure never overrides lease, retention, archive, missing or unresolvable owner, unknown activity or future idle timestamp. Thread lifetime and message timestamps are not activity signals.
- The node serializes local `storage-v1.json` writes with a file lock, unique temporary file, file sync and atomic replacement. Stale `.next` files are ignored. Directory sync failure after commit is logged; durability across power loss is then uncertain. No sync between machines. A corrupt ledger fails closed.
- The node persists one review per allocation before publication (nonce, revision and 90-second deadline), releases the lock, waits and checks the responder and owner again through compactions. Reuse invalidates release and retain. Expired and superseded responses never apply. No background retries. A node crash or disk error can lose a reply; after expiry a new explicit review is required. Publication and lease changes are not a single transaction: a racing lease may make a wake unnecessary but prevents release. There is no verified allocation identity, liveness probe, lease breaker or archive receipt.
