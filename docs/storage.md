# Managed storage (reclamation is a dry run)

Use a matching CLI and already running node. `Request::Storage` manages a local ledger. There are two separate modes: real foreground allocations and declared estimates. No cleanup, automatic subscriptions, scheduled work or NAS traffic. No result authorizes deletion.

## Real foreground allocations

From the user's terminal, name an existing owner thread and a new allocation ID. The command must be noninteractive and cooperative:

```sh
stitch storage run example --owner "$owner" --foreground-only -- \
  sh -c 'printf "%s\\n" sample > "$STITCH_STORAGE_DIR/output"'
stitch storage plan
```

The node makes a private random directory in its data directory, records its device and inode and leases it before launch. The same owner and ID reuse that directory, never a path supplied by the caller. Only the wrapped command receives `STITCH_STORAGE_DIR`. Point the program's outputs there explicitly; no other settings, environments or shell tools change. The local user runs the command directly, not via a privileged node subprocess. Sandboxed threads cannot start managed commands or manually clear their leases.

`--foreground-only` attests that no work escapes or is handed off. Do not use for daemons, build servers, detached workers or arbitrary untrusted programs. The CLI waits for exit, checks a private process group and an inherited socket, then acknowledges on the original connection only. A descendant that both changes groups and closes inherited descriptors is not observable. Signals, surviving workers, launch errors, CLI or node crashes before acknowledgement and failed measurements leave indefinite holds. No PID reuse heuristics or automatic lease breaking. A lost connection after acknowledgement can lose the report, not undo completion. A failed initial registration can leave an unused empty directory.

After exit the node reports allocated blocks (512-byte units) as bytes and filesystem free bytes on stderr. Measurements are snapshots, not guaranteed reclaimable bytes (shared extents, compression). The bounded, descriptor-relative walk rejects links, special files, device changes, over 96 levels or one million entries. Missing or replaced roots are protected. Never write into the directory outside its lease.

Optional: after setting up the exact answering subscription below, add `--ask-below 10737418240` **before** `--`. Only this run opts in. If reported free bytes are below that threshold at completion, the node automatically requests review for this allocation only. At most one automatic attempt per node per hour (persisted before dispatch, including failed attempts); normal subscription limits also apply. No polling, retries or scans of unrelated allocations. Missing free-space data causes no wake. The command can wait up to the review deadline. Without the flag there is no automatic wake.

## Declared estimates (no directories)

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
