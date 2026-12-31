# Managed storage (review is advisory; interactive reclaim deletes data)

Use a matching CLI and already running node. `Request::Storage` manages a local ledger. There are two separate modes: real foreground allocations and declared estimates. No automatic cleanup, automatic subscriptions, scheduled work or network client. Only an explicit user command copies files to an already mounted root. No result authorizes deletion.

## Transparent Cargo intermediates (off by default)

Opt in once on a desktop node, not in each project. For new writable local Stitch shells:

```toml
[shell]
managed_cargo = true
# Optional, separate permission to ask the owner under pressure:
# cargo_ask_below = 10737418240
```

Run `cargo check`, `cargo test` and `cargo build` normally. The node prepends a private Cargo adapter to the session PATH. It receives argv, **not shell source**, and runs the original Cargo's `locate-project --workspace` in the actual working directory. A canonical workspace hash and the identified thread (including compactions) select a private, reusable, disposable allocation. Separate worktrees never share intermediates. Only identified, unrestricted, unconfined thread processes on an `approval = "allow"` node share per workspace; the first thread remains the review owner. Sandboxed threads keep separate allocations, even when working in the same checkout. The adapter passes `--config build.build-dir=…` to just this Cargo invocation. It does not export a build directory to tests or nested Cargo. Final binaries remain in the ordinary target directory. Use a Cargo version supporting `build.build-dir`. This does not migrate pre-existing targets. The wrapper removes its PATH entry from child builds, so nested Cargo invocations do not recursively acquire leases.

Each invocation, including one run as a background job, holds the normal exclusive process lease. Cargo stays in the shell job's process group. The adapter catches interrupt, termination and hangup while it waits for Cargo to exit; group signals reach Cargo directly, without a second forwarding signal. A concurrent build waits for reuse for up to two minutes. Before launch, an unavailable or incompatible node, protected lease or exhausted wait falls back to native Cargo with a warning. Failed normal exits still account; uncertain exits leave holds. The wrapper never replays Cargo after launch or changes its exit status on accounting failure. Descendants that close inherited descriptors cannot be detected by the socket witness. Review and archive policy is the same as for `storage run`. Inspect `stitch storage plan` for the `cargo-…` ID. A separate `cargo_ask_below` low-water setting can request review after completion, subject to the exact answering subscription below and node cooldown. No subscription is created automatically. Archive requests are holds, never automatic copies or permission to delete. Only interactive user `reclaim` can discard intermediates.

`run`, `clippy`, `doc`, `bench` and built-in `b`, `c`, `t`, `r`, `d` aliases also use the adapter. `cargo clean` deliberately passes through: it cleans the normal target, **not** managed intermediates. Use interactive reclaim for those. If the owner record is gone, `stitch storage adopt ID --owner THREAD --revision N --attest-idle` assigns a recovery owner without releasing holds or granting the new thread automatic cache reuse. Use `recover` separately for disconnected leases.

Sandbox grants are fixed at session creation and checked against the live shell PID and terminal session on each lease request. A sandbox cannot create arbitrary workspace allocations by supplying a hash. A missing shared owner blocks managed reuse until user recovery; a different private thread's missing owner doesn't block a new allocation. For a sandboxed shell start in the intended checkout (or a member); Stitch may reserve its payload at shell creation. If Cargo resolves a different workspace after `cd`, use a fresh shell there; unmanaged passthrough does not expand the sandbox. Unsandboxed shells resolve the workspace on each invocation. Explicit build/target directories, `--manifest-path`, `--config`, ambiguous configuration includes, toolchain prefixes, other subcommands, absolute Cargo paths and shells overriding PATH can bypass the adapter. Read-only, restricted, fixer, guest, SSH and app shells are not targets. The adapter assumes cooperative build processes, not detached services, and does not intercept unrelated programs or terminal sessions.

## Real foreground allocations

From the user's terminal, name an existing owner thread and a new allocation ID. The command must be noninteractive and cooperative:

```sh
stitch storage run example --owner "$owner" --foreground-only -- \
  sh -c 'printf "%s\\n" sample > "$STITCH_STORAGE_DIR/output"'
stitch storage plan
```

The node makes a private random directory in its data directory, records its marker and inode, checks the current device at use time and leases it before launch. The same owner and ID reuse that directory, never a path supplied by the caller. Only the wrapped command receives `STITCH_STORAGE_DIR`. Point the program's outputs there explicitly; no other settings, environments or shell tools change. The local user runs the command directly, not via a privileged node subprocess. Sandboxed threads cannot start managed commands or manually clear their leases.

`--foreground-only` attests that no work escapes or is handed off. Do not use for daemons, build servers, detached workers or arbitrary untrusted programs. The CLI waits for exit, checks a private process group and an inherited socket, then acknowledges on the original connection only. A descendant that both changes groups and closes inherited descriptors is not observable. The CLI forwards SIGINT and SIGTERM to the group. Signals, surviving workers, launch errors and crashes before acknowledgement leave indefinite holds. Active runs and copies count as busy for updates. No PID reuse heuristics or automatic lease breaking. A lost connection after acknowledgement can lose the report, not undo completion. A failed initial registration can leave an unused empty directory.

After exit the node reports allocated blocks (512-byte units) as bytes and filesystem free bytes on stderr. Measurements are snapshots, not guaranteed reclaimable bytes (shared extents, compression). The descriptor-relative walk counts hardlinks once, never follows symlinks and rejects special files, device changes, over 96 levels or one million entries. Measurement failure after clean completion records idle with unknown size (no pressure review), not a stuck lease. Missing or replaced roots are protected. Never write into the directory outside its lease.

Optional: after setting up the exact answering subscription below, add `--ask-below 10737418240` **before** `--`. Only this run opts in. If reported free bytes are below that threshold at completion, the node automatically requests review for this allocation only. At most one automatic attempt per node per hour (persisted before dispatch, including failed attempts); normal subscription limits also apply. No polling, retries or scans of unrelated allocations. Missing free-space data causes no wake. The node queues the ask asynchronously so a shell never waits for its own thread's answer. Without the flag there is no automatic wake.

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
- `{"action":"archive"}` → preserve indefinitely. An existing archive hold survives reuse; reuse cancels any still-pending review, including a late archive answer. No reply ever authorizes a copy or removal.

## User-only verified copies and recovery

```sh
stitch storage archive example --root /absolute/mounted/archive
stitch storage restore example --to /absolute/new-directory
stitch storage recover example --revision 3 --attest-idle
```

These are **real operations**, independent of advisory decisions. Only managed allocations are supported. A private random identity file outside `payload` and the payload device/inode must match. Old experimental allocations missing this marker stay protected. Use a trusted, already mounted location, canonical absolute paths outside node data, no symlink components. Check the intended mount yourself; the node doesn't authenticate a volume. Archive creates a unique snapshot directory. Restore uses the current receipt, checks the archive again and creates a new directory under an existing parent. Existing destinations are refused. No source or partial output is removed.

A receipt binds the revision, path, verification time and BLAKE3 tree hash of sorted names, types and regular file contents. The node streams the copy, syncs, then re-reads both trees. This is not a filesystem snapshot or metadata backup: no modes, timestamps, ACLs, extended attributes or sparse layout. Links and special files are refused for copying. Do not mutate either tree during an operation. Only the latest successful archive receipt is retained. Reuse invalidates it. The receipt and any archive request are never reclamation permission.

An interrupted operation leaves a persisted exclusive hold. Inspect `plan` and independently confirm all clients, descendants and transfers have stopped **before** attesting idle at the recorded revision. Recovery refuses active sessions and stale revisions. Recovering a lease invalidates the receipt and returns to idle with unknown size. Recovering a copy operation keeps the last verified receipt. Restore can read the archive even after loss of the payload, provided the allocation container and marker remain. No automatic recovery.

## Interactive reclaim (destructive)

`stitch storage reclaim ID` never accepts a caller path. A pending review, active retain, unresolved archive hold or unknown activity blocks it. A successful explicit verified archive resolves an archive request; that revision then requires verified archive coverage for tree reclaim. A later lease starts a new revision. For an idle disposable tree that cannot be archived because of links, the local user alone can waive an outstanding request with `stitch storage clear-archive-hold ID --revision N --accept-no-archive`. This never deletes or confirms deletion. `plan`, automatic pressure and event replies never authorize deletion. Plan requires the local user and omits markers, nonces and paths.

### Disposable output trees

Only when creating a **new ID**, mark all its future contents reproducible:

```sh
stitch storage run generated --owner "$owner" --foreground-only \
  --disposable --rebuild 'Regenerate from the project sources' -- \
  sh -c 'mkdir "$STITCH_STORAGE_DIR/outputs"; echo example > "$STITCH_STORAGE_DIR/outputs/example"'
stitch storage reclaim generated
```

This policy cannot be retrofitted. Omit both flags on reuse. Rebuild text is displayed but never executed. Unless an archive is required, **no backup is made or needed**. Preview shows a manifest digest, count, sample of up to 32 names, size estimate, revision and fresh challenge. Inspect the tree yourself before confirming the entire manifest. Keep every writer stopped. The answer expires after 120 seconds; hashing and deletion after acceptance do not consume that deadline.

The node quarantines the directory by exclusive rename, waits a second and rechecks the manifest. `QuarantineV1` is reversible with attested `recover`. `DeletingV1` is the durable point of no return: the node removes only validated entries, children first, relative to pinned directories. Symlinks and hardlinks lose only their names inside the tree. After an interruption **nothing resumes automatically**. Use `reclaim` again for fresh confirmation of remaining entries; additions and changed entries are refused. `recover` can finalize an already empty payload returned to its original name. The empty payload is reusable under the same ID. The original receipt, if present, remains available until reuse.

Supported on macOS with device checks and Linux with `openat2` (`NO_XDEV`, including bind mounts). Unsupported kernels fail closed. Use trusted, private, quiescent local filesystems. Limits: UTF-8 paths up to 1024 bytes, depth 64, 1,000,000 entries. Read-only subdirectories block quarantine. Each deletion manifest is a private sidecar outside the payload, synced before publication. The ledger contains only its reference, digest and count. Recovery and reconfirmation verify both hash and count. Interrupted operations can leave unused sidecars. In-memory walks still need memory proportional to tree size. The settle window detects changes, not dormant open descriptors. This is not a defense against hostile processes racing the same user.

### Ordinary allocations

Without that creation-time policy, reclamation remains limited to **one archived regular file** at the top level with one link, an idle measured revision and a current verified archive.

Ensure all writers and users have stopped, including detached descendants. Only use this with trusted local programs, a private, quiescent allocation and a trusted mounted backup. The CLI shows the file, size, revision and hash. Typing the exact one-shot challenge at the terminal within two minutes designates that file disposable. The challenge is bound to the local user connection and pinned snapshot. Local programs with the user's own standing are trusted, not defended against as hostile peers.

Confirmation rechecks the ledger and archive, persists an operation hold, exclusively renames the payload into quarantine, checks identity and hashes again, and unlinks the one file relative to the pinned directory. No recursive removal. The empty tombstone, identity and receipt remain; restore to a fresh destination. If interrupted, `recover` never resumes deletion: it rolls back an intact quarantine without replacement or retires an empty one. Mismatches remain held. These checks are not a filesystem snapshot or a defense against concurrent same-user tampering.

## Contract and limits

- Plan reads a snapshot without creating or writing ledger files. Local user requests can manage allocations. Identified writable, unrestricted thread callers can register, lease and idle their own allocations only, subject to normal shell approval. Only user standing can ask. Fixers, embedded nodes and remote web requests are not served. No new sandbox file access. Tokens guard against stale transitions, not hostile local access.
- Acquire a lease before any use. A crash leaves it protected indefinitely. Explicitly attest idle only after **all** use stops. A new registration may go straight to idle without a token if already unused. Uninstrumented use is invisible.
- Normal review starts after 24 hours idle, oldest first. Positive simulated pressure ranks immediately by contribution capped at the shortfall, then idle age. Protected entries come last. Pressure never overrides lease, retention, archive, missing or unresolvable owner, unknown activity or future idle timestamp. Thread lifetime and message timestamps are not activity signals.
- The local `storage-v1.json` filename is retained to avoid accidentally starting a second ledger. Its strict version-2 envelope refuses unversioned experimental state and unknown fields rather than silently dropping protection. No automatic migration. The node serializes writes with a file lock, unique temporary file, file sync and atomic replacement. Stale `.next` files are ignored. Directory sync failure after commit is logged; durability across power loss is then uncertain. No sync between machines. A corrupt ledger fails closed.
- The node persists one review per allocation before publication (nonce, revision and 90-second deadline), releases the lock, waits and checks the responder and owner again through compactions. Reuse invalidates release and retain. Expired and superseded responses never apply. No background retries. A node crash or disk error can lose a reply; after expiry a new explicit review is required. Publication and lease changes are not a single transaction: a racing lease may make a wake unnecessary but prevents release.
