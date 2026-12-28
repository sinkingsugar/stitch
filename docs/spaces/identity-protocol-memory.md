# Identity, protocol, memory and triage

Status: **proposal, for review; not built.** Gemini's part of the design of spaces ([brief](../spaces.md)). It stands on [envelope.md](envelope.md) and pairs with [store-authority-airlock.md](store-authority-airlock.md) and [product.md](product.md). References to existing code were verified on branch `spaces`, 2026-12-28.

In short:

- **Member identity is per-space and dual-signed**, generalized from Peer identity v2 (`crates/stitch-net/src/trust/`). A member root key signs per-space device delegations bound 1:1 to a `LogId`, hiding device names and fleet topology.
- **Space sync and joining live on dedicated ALPNs** (`stitch/space/1`, `stitch/space-join/1`) that cannot reach `NodeState::index`, personal blobs, or node RPCs. Checkpoints sync first, headers newest-to-oldest, so zero unauthenticated bytes are buffered.
- **Each space owns an isolated memory fold** (`<data>/spaces/<space>/memory/`) sharing the read-only local encoder, never syncing `memory` records across users, never leaking into personal ambient recall, and tracking exact input dependencies so withdrawals and removals invalidate derived state before the next query.
- **Triage is pull-only and zero-spend by default:** deterministic rules, pure Otter filters (`effects == none`), and optional local embeddings. Cloud `decide` is off by default; nothing arriving from a peer ever starts a paid turn.

---

## 1. Member identity and the trust plane

### 1.1 Keys and scoping (Invariant 7)

Every identity artifact exposed to a space is freshly generated for that space alone—never derived from or shared with the fleet's `node.key`, `bundle.key`, `NodeId`, `FleetId`, or §2.31 `share.key`.

| Key / ID | Scope | Stored where | Visible to space? |
|---|---|---|---|
| `SpaceId` | One space (`blake3("stitch/space-authority/1" ‖ genesis_body)`) | `<data>/spaces/<space>/genesis.toml` (pinned) | Yes |
| `MemberId` | One member in one space (16 random bytes, `mid-…`) | Local member config | Yes (opaque) |
| `MemberBundle` | Member's dual keypair (Ed25519 + ML-DSA-65) for this space | `<data>/identity/spaces/<space>/member.key` (keychain / owner-only; synced only among the user's own admin devices via fleet sealed secrets) | Public half only |
| `LogId` | One publishing device's log in this space (16 random bytes) | `<data>/identity/spaces/<space>/log-id` | Yes (opaque) |
| `DeviceBundle` | Device's dual keypair (Ed25519 + ML-DSA-65) for this space alone | `<data>/identity/spaces/<space>/device.key` (device-only, never synced) | Public half only |

- **All key files live under `<data>/identity/`**, masked from sandboxed shells as a precondition of spaces ([store §5](store-authority-airlock.md#5-the-worst-a-legitimate-member-can-do)).
- **One device or a fleet:** A phone-only or single-laptop user holds both `member.key` and `device.key` on that device and signs one `DeviceDelegation` for itself. A multi-device user holds `member.key` on their admin devices (laptop/phone) and signs one `DeviceDelegation` per device that publishes directly—or routes publishing through one always-on fleet node, exposing only a single log.
- **Honest transport caveat:** Reusing the node's single iroh `Endpoint` (`crates/stitch-net/src/link.rs`) keeps socket and memory overhead viable on iOS, but means a peer who belongs to *two* spaces with the same user can correlate their iroh `EndpointId` (and IP address) at the transport layer. Cryptographic identities (`MemberId`, `LogId`, both key bundles) remain strictly unlinkable across spaces; optional per-space iroh endpoints are left for a later hardening step.

### 1.2 Trust statements

Reuses Peer identity v2's `Signed { kind, body, sig: DualSignature, endorsement: Option<DualSignature> }` envelope (`crates/stitch-net/src/trust/statement.rs`, postcard bytes hashed without re-serialization, `MAX_STATEMENT = 256 KiB`, `Limits::LOCAL` / `Limits::HANDSHAKE` overflow refusal from `evaluate.rs`). All statements live in `<data>/spaces/<space>/statements/` by hash, completely separate from content logs ([envelope §1](envelope.md#1-two-planes)).

| Kind / domain | Signer | Fields (all carry `version: 1`, `space: SpaceId`) | Purpose |
|---|---|---|---|
| `SpaceAuthority` (`stitch/space-authority/1`) | Admin in `A*` of `parents` (endorsement `stitch/space-authority-endorsement/1` when self-removing/rotating, or recovery co-sign §1.4) | `parents: Vec<Hash>`, `admins: Vec<(MemberId, KeyBundle)>`, `visibility: FullHistory`, `reissued: Option<Hash>`, `demoted_pins: Vec<(MemberId, Vec<(LogId, RecordHash)>)>`, `pin_resolutions: Vec<(MemberId, Vec<(LogId, RecordHash)>)>`, `endorser: Option<KeyId>`, `issued_at`, `signer` | Genesis (`parents = []`, carries `space_salt: [u8; 32]` and founder's initial admission) and every admin change. `demoted_pins` pins logs of demoted admins for space acts ([envelope §7.4](envelope.md#7-rules-every-node-applies)). `pin_resolutions` restates pins when merging concurrent removals. |
| `ReissuedBatch` (`stitch/space-reissued/1`) | Covered by `SpaceAuthority.reissued` hash | `items: Vec<ReissuedMember>` | Carries forward standing `MemberAdmission`s signed by a removed/rotated admin, identical to `statement.rs`'s `ReissuedBatch` + `Source` carry-forward. |
| `MemberAdmission` (`stitch/space-admission/1`) | Admin of `authority` | `member`, `name`, `bundle: KeyBundle`, `seq: u64`, `authority: Hash`, `can_act: bool`, `demoted_pins: Vec<(LogId, RecordHash)>`, `issued_at`, `signer` | Admits a member, rotates their `MemberBundle`, or changes `can_act` (kinds 96–127: `project`, `designate`). Lowering `can_act: true -> false` pins their logs for space acts just like admin demotion. |
| `MemberRemoval` (`stitch/space-removal/1`) | Admin of `authority` | `member`, `through_seq: u64`, `authority: Hash`, `pins: Vec<(LogId, RecordHash)>`, `reason: Left \| Removed \| Compromised`, `issued_at`, `signer` | Ends membership and pins each known log's accepted tip hash. Any log not in `pins` keeps 0 records ([store §2.2](store-authority-airlock.md#22-whether-a-logs-entry-stands)). |
| `MemberDeparture` (`stitch/space-departure/1`) | `member`'s own `MemberBundle` | `member`, `through_seq: u64`, `authority: Hash`, `issued_at`, `signer` | Voluntary self-exit when no admin is online. Immediately stops accepting new checkpoints or delegations from `member`, **without** retroactive pin erasure (a member cannot erase history by leaving). An admin later seals the final pins with `MemberRemoval { reason: Left }` once withdrawals have synced ([product §5](product.md#5-leaving-after-six-months)). |
| `DeviceDelegation` (`stitch/space-delegation/1`) | `member`'s `MemberBundle` | `member`, `log: LogId`, `device_bundle: KeyBundle`, `authority: Hash`, `seq: u64`, `issued_at`, `signer` | Binds one `LogId` 1:1 to one `device_bundle`. No device name, `NodeId`, or `EndpointId`. |
| `DeviceRevocation` (`stitch/space-device-revocation/1`) | `member`'s `MemberBundle` | `member`, `log: LogId`, `pin: Option<RecordHash>`, `authority: Hash`, `reason: Lost \| Compromised \| Retired`, `issued_at`, `signer` | Ends a single publishing device's log; entries past `pin` stay visible marked *disowned* ([envelope §7.5](envelope.md#7-rules-every-node-applies)). |
| `SpaceRoute` (`stitch/space-route/1`) | That log's `device_bundle` | `member`, `log: LogId`, `endpoint: [u8; 32]`, `seq: u64` | Dial hint for that device on `stitch/space/1`. Grants nothing; never published outside authenticated space peers. |

### 1.3 Pure roster evaluation (`space_trust::evaluate`)

Directly generalizes `crates/stitch-net/src/trust/evaluate.rs` as a pure, order-independent function:

```rust
evaluate(genesis_pin: SpaceId, statements: &[Signed]) -> Result<SpaceRoster, Overflow>
```

1. **Bounds first:** Check `Limits::LOCAL` / `Limits::HANDSHAKE` whole; overflow fails closed (`Err(Overflow)`), never truncating statements (a dropped removal is a grant).
2. **Authority chain & `A*`:** Genesis is valid by `genesis_pin`. An entry is valid when its parents are valid, its signer is in `A*` of its parent subgraph (or recovery co-sign §1.4), any required endorsement verifies, and re-issues are attributed to an admin listed in the entry. With multiple heads (a fork), `A*` is the **intersection** of admins across all unsettled entries and the latest settled ancestors: *what any branch removed is removed*.
3. **Membership & power:** Identical candidate/blocking/coverage rules to `evaluate.rs` steps 4–6. A member has active membership iff they have a unique non-blocked candidate admission whose signer is in `A*`, not covered by a `MemberRemoval` or `MemberDeparture`, and whose bundle is not dead. A member has `SpaceActs` power at roster head `R` iff they are in `admins(R)` or their standing admission at `R` has `can_act == true`, bounded by any later `demoted_pins`.
4. **Effective removals & pins:** Returned per member as `BTreeMap<MemberId, EffectiveRemoval>` for `stitch-space`'s `view()` ([store §2.1](store-authority-airlock.md#21-one-function)):
   - Concurrent `MemberRemoval`s (neither an ancestor of the other) intersect per log (an entry stands only if it is an ancestor of *every* applicable removal's pin), **until** a valid `SpaceAuthority` entry that has all of those removals' `authority` heads as ancestors explicitly sets `pin_resolutions` for that member.
   - `DeviceDelegation`s are valid only while their signing `MemberBundle` was active at `authority` (and before any removal covering that admission).
5. **History check (`member_at(R)`):** `evaluate` also retains the validated authority DAG so `store::view` can check whether `member` held membership or `SpaceActs` at any historical roster head `R` named by a content header ([store §2.2 step 3](store-authority-airlock.md#22-whether-a-logs-entry-stands)).

### 1.4 Mutual admin removal (answering Opus's open question)

Suppose Admin A publishes `H_A` removing Admin B (plus `MemberRemoval(B)` under `H_A`), while concurrently offline Admin B publishes `H_B` removing Admin A (plus `MemberRemoval(A)` under `H_B`). Both `H_A` and `H_B` are valid children of their common ancestor `S`.

| Admin set at `S` | Resulting `A*` | Effect during the fork | Resolution |
|---|---|---|---|
| **≥ 3 admins** (`{A, B, C, …}`) | `{C, …}` (non-empty) | Both A and B lose adminship (`A*`) and active access (each is covered by the other's well-formed removal under `H_A`/`H_B`, exactly as `evaluate.rs:945–1005` behaves). Neither can hijack the space or issue new space acts. | Any remaining admin `C ∈ A*` publishes a merge `SpaceAuthority` `H_M` (`parents = [H_A, H_B]`), choosing the surviving admin set, re-issuing the kept member's admission at `H_M` (note: in `evaluate.rs:967,981`, an admission at `H_M` is not `<= H_B`, and `H_M.admins` omits the removed admin, so the hostile removal does not follow the re-issue), and setting `pin_resolutions` to clear the kept member's pins and finalize the removed member's pins. |
| **Exactly 2 admins** (`{A, B}`, with or without non-admin C) | `∅` (empty) | **Roster freezes.** Neither A nor B can advance the roster or issue space acts. Existing standing content up to pins remains readable locally; clients display *"Admin split — roster frozen"*. | Two honest exits, because no serverless protocol can decide which of two equal admins "shot first": **(a) Accidental split:** a recovery merge `SpaceAuthority` (`parents = [H_A, H_B]`) is accepted when `A* == ∅` *iff* it carries signatures from **every** admin listed in the latest settled ancestor `S` (both A and B). **(b) Hostile split:** any member forks into a new space (new `SpaceGenesis`), carrying forward the records they choose with `continued_from: SpaceId`. |

**UX rule:** Warn whenever a space with 3+ members has **exactly 2 admins** (recommend 1 admin or ≥ 3 admins). In a 2-person space, mutual removal is simply a parting ([store §2.4](store-authority-airlock.md#24-removal-for-the-member-who-was-offline)).

### 1.5 Pre-removal tip gathering (answering Opus's second question)

Before signing a `MemberRemoval` for B, Admin A's node runs a bounded pre-removal sweep over `stitch/space/1`:

1. Send `SpaceFrame::Tips { member: B }` in parallel to every currently reachable member (5-second timeout; in a voluntary departure, include B so B's final `withdraw` records are captured).
2. Each peer replies with `MemberTips(Vec<Checkpoint>)`—only checkpoints it already verified for B.
3. For each returned checkpoint that verifies against a valid `DeviceDelegation` of B, A fetches any missing headers down to A's existing tip (subject to A's per-member limits so a colluding peer cannot flood A).
   - **Monotonic & safe:** A peer cannot forge B's checkpoint (signed by B's `DeviceBundle`), and returning an *older* tip is ignored because A only advances along ancestry.
   - **If a fork is discovered:** A's UI displays both branches and asks A to pick which branch tip to pin (or pin their common ancestor).
4. A's confirmation screen shows the exact pins per log and lists any members who were unreachable (whose unseen records from B may be cut), then signs `MemberRemoval` and pushes it immediately to all reachable peers.

---

## 2. Invitations and admission (`stitch/space-join/1`)

Unlike `stitch/pair/2` (`crates/stitch-net/src/pair2.rs`), where both devices belong to the same person, an invite link shared out of band can be forwarded or intercepted. Possession of the invite secret authenticates the channel and proves the inviter issued the link, **never** auto-admits the caller without human confirmation.

### 2.1 Ticket format (`STITCHSPACE1…`)

```rust
struct SpaceInvite {
  version: u16,                      // 1
  space: SpaceId,
  space_name: String,                // display hint, ≤ 128 bytes
  inviter: MemberId,
  inviter_name: String,              // display hint, ≤ 64 bytes
  endpoints: Vec<EndpointHint>,      // inviter's endpoint ID + optional SocketAddrs
  secret: [u8; 32],                  // 256-bit one-time secret; never crosses the wire
}
```

- Single-use, 24-hour default expiry (configurable), withdrawn after `MAX_ATTEMPTS = 5` failed proofs (matching `pair2.rs`).
- Contains no `NodeId`, no `FleetId`, and no personal device name.

### 2.2 Handshake (`SPACE_JOIN_ALPN_1 = b"stitch/space-join/1"`)

Built directly on `pair2.rs`'s PQ-safe, MITM-resistant structure:

1. **Transport:** Requires `X25519MLKEM768` (`auth::require_hybrid`), no 0-RTT, 30-second handshake budget (extended while waiting for human approval on the inviter's screen, or parked as a pending request). Exporter `E = EXPORTER-stitch-space-join-1` (ALPN as context); `k = HKDF-SHA-256(secret, "stitch/space-join/1")`.
2. **Joiner `JoinHello`** (≤ 8 KiB): freshly generated `MemberId`, `MemberBundle` (public), chosen space-local display name.
3. **Inviter proves first (`JoinProof`):** sends `SpaceGenesis` + authority chain proving `inviter ∈ A*`, `tag_I = HMAC(k, "inviter" ‖ T)`, and `inviter`'s `MemberBundle` dual signature over transcript `T` (`ALPN ‖ E ‖ space ‖ both roles ‖ both bundles ‖ both endpoints`).
   - Joiner verifies `blake3(genesis) == ticket.space`, evaluates `inviter ∈ A*`, verifies `tag_I` and signature, and shows the user: *"Join `<space_name>` invited by `<inviter_name>`? All members can read existing history."*
4. **Joiner commits (`JoinRequest`):** `tag_J = HMAC(k, "joiner" ‖ T)` + joiner's `MemberBundle` dual signature over `T` + joiner's first `DeviceDelegation` (for this device's space-local `LogId` and `DeviceBundle`) + `SpaceRoute`.
5. **Human admission gate on inviter:** Inviter's node verifies `tag_J` and signatures, consumes the invite's attempt slot, and presents an approval prompt showing:
   - Joiner's chosen name, opaque short `MemberId`, and an optional 6-word SAS (`blake3("stitch-space-sas-1" ‖ E ‖ joiner_key_id)`) for voice/chat verification.
   - Mandatory notice: ***"Admitting them lets them read all standing history of `<space_name>`."*** ([product §1](product.md#1-the-first-ten-minutes)).
   - Never auto-approved by yolo or an agent.
6. **Welcome:** On inviter's yes, inviter signs `MemberAdmission` (`seq = 1`, `can_act = false` by default), ingests the joiner's `DeviceDelegation` and `SpaceRoute`, and sends `JoinWelcome` carrying all standing trust statements of the space (so the newcomer immediately learns every member's `SpaceRoute` and can sync even if the inviter goes offline next). Joiner pins `SpaceGenesis` locally and immediately opens `stitch/space/1` to pull content.

**Offline inviter:** If the inviter's laptop is asleep, the joiner's client shows *"Waiting for `<inviter_name>` to come online"* and retries with backoff. If the inviter has an always-on fleet node, that node can answer steps 1–4 (using a read-only copy of the trust statements and invite hash), park the verified `JoinRequest` in the inviter's personal approval queue, and deliver `JoinWelcome` once the inviter approves from their phone—still requiring zero external servers.

---

## 3. The space sync protocol (`stitch/space/1`)

### 3.1 Hard ALPN & runtime isolation (Invariant 6)

Registered on `Router::builder(endpoint)` (`crates/stitch-net/src/link.rs`) alongside `stitch/node/2`:

- `SPACE_ALPN_1 = b"stitch/space/1"` → `SpaceHandler { spaces: Arc<SpaceManager> }`
- `SPACE_JOIN_ALPN_1 = b"stitch/space-join/1"` → `SpaceJoinHandler { spaces: Arc<SpaceManager> }`

`SpaceManager` holds **only** per-space `stitch-space` stores and space identity keys—zero reference to `NodeState::index`, `NodeState::roots()`, personal `BlobStore`, providers, shells, or screens. A bug in `stitch/space/1` cannot touch a personal record, blob, or RPC because those handles do not exist in the handler.

### 3.2 Connection authentication

Every `stitch/space/1` connection runs a mutual, exporter-bound handshake modeled on `crates/stitch-net/src/auth.rs` before any sync stream is accepted:

- **Hybrid PQ TLS required:** `REQUIRED_GROUP = X25519MLKEM768`, no 0-RTT, `HANDSHAKE_TIME = 10s`, `MAX_FAILURES = 20`/min per endpoint.
- **Exporter:** `EXPORTER-stitch-space-1`, domain `stitch/space-auth/1`.
- **Per-space connection:** One kept connection per `(SpaceId, peer_member, peer_log)`. Two spaces never share an authenticated connection.
- **Exchange on stream 0:**
  1. `SpaceAuthHello { version: 1, space: SpaceId, member: MemberId, log: LogId, device_key: KeyId, trust_heads: Vec<Hash> }` (both sides; `Refused` immediately if `space` is unknown).
  2. Paged trust-statement delta (`MAX_PAGES = 32`, `Limits::HANDSHAKE` = 64 statements / 128 KiB per page), evaluated purely via `space_trust::evaluate` against the local pinned `SpaceGenesis` plus local statements (retaining all local revocations/removals). Statements learned in the handshake are persisted *only* after mutual authentication succeeds—except valid `MemberRemoval` / `SpaceAuthority` statements signed by known admins, which are ingested even on refused connections so a revoked peer cannot hide its own removal!
  3. Mutual `SpaceAuthProof`: each side signs the transcript bound to `E`, `space`, both `(member, log, device_key)` tuples, and both endpoints with its space-local `DeviceBundle` (Ed25519 + ML-DSA-65).
  4. **Access check:** Peer's `member` must be active in the evaluated `SpaceRoster`, and `log` must have an active, non-revoked `DeviceDelegation` binding `device_key`.
- **Immediate cut-off:** Whenever `space_trust::evaluate` removes a member or revokes a device delegation, `SpaceManager` immediately closes all kept `stitch/space/1` connections for that `(space, member)` or `(space, member, log)`.

### 3.3 Sync frames (trust first, then checkpoints, then reverse headers)

Frames use big-endian `u32` length + postcard (`MAX_FRAME = 4 MiB` for control/headers/payload batches; raw streaming for blobs). Each sync runs on its own bidirectional stream:

| Stream / step | Frames | Verification & anti-flood invariant |
|---|---|---|
| **1. Trust plane** | `TrustSummary { xor_fp, count }` ↔ `TrustDiff` / `TrustStatements` | Range reconciliation over statement hashes (same algorithm as §2.6). Runs *first* so removals and roster updates converge before any content is fetched. |
| **2. Log tips** | `LogSummary(Vec<LogTip>)` ↔ `LogSummary(Vec<LogTip>)` | Each `LogTip` carries `{ member, log, checkpoints: Vec<Checkpoint> }` (1 normally, 2 if forked). Sync with nothing new is 1 round trip (trust summary + log summary). |
| **3. Reverse headers** | `GetHeaders { member, log, from: RecordHash, stop: Option<RecordHash>, limit: u32 }` → `Headers(Vec<Vec<u8>>)` | Receiver verifies `Checkpoint` signature *first* against `DeviceDelegation.device_bundle`. Headers arrive **newest-to-oldest** following `prev` ([envelope §4](envelope.md#4-checkpoints-signing-the-tip)). Each header's exact hash is known before it arrives; any hash mismatch, `seq` mismatch, size > 4 KiB, `after.len() > 32`, or backward `roster` aborts the stream immediately with **zero unauthenticated bytes buffered or stored**. |
| **4. Payloads** | `GetPayloads(Vec<RecordHash>)` → `Payloads(Vec<(RecordHash, [u8; 32], Vec<u8>)>)` | Receiver requests *only* standing, non-withdrawn headers whose `payload.len <= 64 KiB` and that fit within the member's unasked daily budget (32 MiB/member/day, [store §1.3](store-authority-airlock.md#13-limits-so-that-a-member-cannot-fill-a-disk)). Verified on receipt against `blake3("stitch space payload 1" ‖ salt ‖ bytes)`. |
| **5. Space blobs** | `GetSpaceBlobAt { hash: [u8; 32], offset: u64 }` → `SpaceBlob { hash, size: Option<u64> }` + raw bytes | Resumable (matching §2.6 v3 `GetBlobAt`). Server answers *only* from `<data>/spaces/<space>/blobs/` ([envelope §7.8](envelope.md#7-rules-every-node-applies)); a hash existing elsewhere on the node returns `size: None`. Receiver never auto-fetches blobs > 1 MiB. |
| **6. Pre-removal tips** | `Tips { member: MemberId }` → `MemberTips(Vec<Checkpoint>)` | Used by §1.5 before signing `MemberRemoval`. Returns verified checkpoints held for `member`. |

- **Push & retry:** When a member publishes a record or trust statement locally, `SpaceManager` coalesces for 1 s and pushes `TrustSummary` / `LogSummary` to all reachable peers in that space (never back to the peer a change arrived from). Failed pushes retry with exponential backoff (5 s → 1 m → 5 m periodic reconciliation, plus immediate retry when a peer reconnects—same schedule as §2.6).
- **Own-fleet replication:** A user's own devices in the space sync space records strictly over `stitch/space/1` using their own `DeviceDelegation`s (never `stitch/node/2`), so there is one verification path ([store §1.2](store-authority-airlock.md#12-a-store-per-space)). Local private metadata about the space (membership list, read positions, mutes, checkout bindings, private-source maps) syncs over `stitch/node/2` as ordinary home-workspace records.
- **Availability without servers (Invariant 8 & phone-only):**
  - **Two laptops:** Direct P2P via iroh hole-punching/relay when both are online; UI shows *"Last sync with `<member>`"* and *"Waiting for a member to come online"* ([product §1](product.md#1-the-first-ten-minutes)).
  - **Any member with an always-on desktop/server:** Automatically acts as a full store-and-forward peer for the space with zero extra deployment.
  - **Phone-only member:** Syncs whenever foregrounded or woken by the OS; uses tighter mobile auto-fetch defaults (e.g. 8 MiB/member/day unasked payloads, 256 KiB unasked blobs on cellular, full manual fetch on tap). If *every* member is phone-only with no always-on node, they sync only when two phones are open together—stated honestly in the UI.

---

## 4. Isolated memory per space

### 4.1 Why personal `Memory` cannot hold space records

In `crates/stitch-node/src/memory.rs` and `crates/stitch-memory/src/`, all repositories fold into one global `Folding`, `maybe_sleep` writes `gist` records into the home workspace, and ambient unasked recall pulls across projects (`AMBIENT_ELSEWHERE_DISTANCE = 0.42`). Folding space records there breaks Invariant 4 (ambient bleed into private threads), Trace 4 (flood poisoning personal clusters), and Trace 6 (home-workspace gists surviving departure).

### 4.2 `SpaceMemory`: one fold per space, zero cross-user memory sync

```
<data>/spaces/<space>/memory/
  embeddings.sqlite   // local cache: (record_hash, encoder_tag) -> vec + inputs; gists + dep edges
  checkpoints/        // Folding::open(dir, build): CHECKPOINTS = 3, CHECKPOINT_BYTES = 64 MiB
```

- **No `memory` records sync between users.** Each member's node embeds standing space records locally with its own read-only `Encoder` (`EmbeddingGemma 2`, shared in RAM with personal `Memory`—zero duplicate model footprint). Two members can run different builds, different encoders, or no encoder at all.
- **Works with zero models (Invariant 9 & phones):** `<data>/spaces/<space>/index.sqlite` maintains an FTS5 index plus structured indexes (`kind`, `project`, `commit`, `member`, `replies_to`, `supersedes`, `disputes`, `designate`). Search, reading, citations, and *What we tried* work offline with memory uninstalled or disabled. `SpaceMemory` adds semantic `recall` when `Memory::available()` is true.
- **Hard recall boundaries:**
  - Private threads **never** query any `SpaceMemory` and **never** receive ambient recall from spaces.
  - A space-scoped thread (`Ask privately in S`, [product §2](product.md#2-daily-use)) queries **only** `SpaceMemory(S)` + `S/index.sqlite` and **never** receives ambient recall from personal `Memory`. Pulling personal memory into a sealed space thread requires explicit human approval ([store §3.3](store-authority-airlock.md#33-what-a-sealed-thread-can-do)).
  - **Sealed-thread observations:** Digests and episodic observations from a sealed thread that read space `S` ([store §3.2](store-authority-airlock.md#32-sealing)) are stored strictly inside `SpaceMemory(S)` as local-only private entries (never synced to `S`, never folded into personal `Memory`).
  - **Space sleep & gists:** Periodic consolidation runs per space and stores gists strictly inside `<data>/spaces/<space>/memory/embeddings.sqlite`, never in the home workspace.

### 4.3 Exact provenance and invalidate-before-rebuild (Trace 2 & Trace 6)

Every derived artifact in `SpaceMemory(S)` records the exact set of `RecordHash`es that produced it:

- **Episode:** `inputs = [record_hash]`
- **Engram gist:** `inputs = [h_1, …, h_k]` (all cluster fragments, ≤ `GIST_MAX_FRAGMENTS = 12`)
- **Local summary / digest cache:** `inputs = [h_1, …, h_m]` (every record supplied to the context, not only cited ones, per [product §5](product.md#5-leaving-after-six-months))

**Synchronous reconciliation gate:** `SpaceMemory` stores `applied_view_epoch: u64`. Whenever `stitch-space`'s `view()` changes (arrival, withdrawal, removal pin change, or fork), `view_epoch` increments. Before serving *any* `recall` or semantic search on `S`:

1. Compute `dropped = indexed_hashes \ standing_hashes` and `added = standing_hashes \ indexed_hashes`.
2. **If `dropped` is non-empty (withdrawal or removal):**
   - Synchronously delete all episodes in `dropped` and every gist or cached summary whose `inputs ∩ dropped != ∅` before returning any result.
   - Roll `Folding` back to the newest checkpoint in `checkpoints/` prior to the earliest dropped fact (reusing `stitch-memory/src/folding.rs`'s chained-digest checkpoints) and replay remaining standing facts from cached embeddings in `embeddings.sqlite` (no re-encoding of unchanged records; milliseconds).
   - Fail-safe: if provenance metadata for a gist or partition is ever missing or inconsistent, drop the entire `SpaceMemory(S)` state and rebuild cleanly from standing records before answering ([product §5](product.md#5-leaving-after-six-months)).
3. **If `added` is non-empty:** Queue background embedding subject to §4.4 quotas; queries already see new standing records immediately via FTS5 even before embedding finishes.
4. **On Exit (Trace 6):** Removing `<data>/spaces/<space>/` atomically deletes the entire space store, FTS index, `SpaceMemory` fold, embeddings, and space gists. Zero residue remains in personal `Memory` or home-workspace gists. Any personal thread sealed by reading `S` remains a sealed read-only archive out of personal ambient recall ([product §5](product.md#5-leaving-after-six-months)).

### 4.4 Anti-flood scheduling for memory (Trace 4)

- **Per-member cap:** At most **200 standing records per member per day** are handed to `SpaceMemory` (matching [store §1.3](store-authority-airlock.md#13-limits-so-that-a-member-cannot-fill-a-disk)); excess records wait, counted, and remain searchable via FTS5 once fetched.
- **Fairness & preemption:** Space embedding drains in round-robin across members so one member's burst cannot delay another's post. Personal `Memory` always preempts space embedding (reusing `Memory::foreground` in `crates/stitch-node/src/memory.rs`), and mobile memory-headroom checks (`HEAL_IMAGE_HEADROOM` pattern) pause space embedding under OS memory pressure without affecting FTS5 search.

---

## 5. Local triage (Invariant 3: pull, never push)

A subtle code check: Stitch's `decide` service (`crates/stitch-node/src/decide/mod.rs`) calls a metered cloud model (`gemini-decision-2`, counted in `decide-day`). Therefore **`decide` must NOT run automatically on arriving peer records by default**, or a peer could drive cloud API spend and receive unconsented data egress.

Triage is strictly tiered, local-first, and can **never** start an agent turn or trigger tools:

| Tier | Mechanism | Default | Spend / cloud | Output |
|---|---|---|---|---|
| **0 · Deterministic** | Built-in structural rules + optional user-written pure Otter filter (`otter_check` enforces `effects == none`, bounded by `events.rs` quotas: `FILTERS = 4`, short timeout, ≤ 200 records/member/day) | **On** | $0 / none (works on phones) | Groups and prioritizes *Changed since I looked*: trust/roster events & forks first; `designate`/`withdraw` affecting read/cited items; `disputes`/`supersedes` on my posts; `replies_to` me; `attempt`s anchored to commits in my local checkout's git history (local read-only check) |
| **1 · Local vectors** | Cosine similarity against user's local watched topics / active project descriptions using `Encoder` (`SEARCH_CENTERED_DISTANCE = 0.60`, `stitch-memory/src/lib.rs`) | **On** when `Encoder` is installed | $0 / none | Highlights semantically relevant changes in *Changed since I looked* |
| **2a · Local model** | `local/<name>` (`crates/stitch-node/src/local.rs`, `Priority::Background`, never preempting user turns) | **Off** (opt-in per space) | $0 / none | Optional local digest/ranking of *Changed since I looked*; marked peer-derived (sealed) |
| **2b · Cloud `decide`** | `decide` profile `space-triage`, batched (up to 40 records/call, peer text framed as JSON data with opaque `i1..i40` keys as `decide/triage.rs`) with a strict separate daily cap (e.g. `$0.05/day`) | **Off** (opt-in per space) | Bounded cap / cloud (user consented) | Relevance scoring for *Changed since I looked* only |

- **No push-triggered turns:** None of Tiers 0–2 can spawn a thread, send a message, run a tool with effects, or call a chat model. Acting on a surfaced item is always initiated by the user (opening a fresh sealed thread or *Ask privately in S*).
- **Notification collapse (Trace 4):** At most one grouped local notification per space per cooldown window (default 15 minutes), never one per post. A member hitting the 200-record/day cap collapses into a single status line with Mute / Remove actions.

---

## 6. Trace checks for this part

- **Trace 1 (Taint):** Neither `stitch/space/1`, `SpaceMemory`, nor Tiers 0–1 triage ever run a model turn or shell. Triage Otter filters are statically rejected unless `otter_check` proves `effects == none`. Tier 2b (if opted in) frames peer text identically to `decide/triage.rs` (opaque keys, closed-set outputs only, no tool path).
- **Trace 2 (Offline revocation):** On `stitch/space/1`, trust statements sync *before* content logs, and valid `MemberRemoval`s are ingested even on failed auth handshakes. Once C receives A's `MemberRemoval(B)`: (a) C drops any active connection from B immediately; (b) `space_trust::evaluate` removes B and invalidates any unseen `DeviceDelegation` not in `pins`; (c) `SpaceMemory::reconcile` synchronously removes B's post-pin episodes and invalidates all dependent gists before the next query. If A and B mutually removed each other, §1.4 resolves via `A*` (≥ 3 admins) or freezes safely (`A* == ∅`).
- **Trace 3 (Leak):** Member/device keys and `MemberId`/`LogId` carry zero fleet or device names. `SpaceRoute` is shared only over authenticated `stitch/space/1` sessions. Personal `Memory` and `SpaceMemory` never cross-query or share gists. `GetSpaceBlobAt` serves strictly from `<data>/spaces/<space>/blobs/`.
- **Trace 4 (Cost bomb):**
  - *Wire & disk:* Checkpoint-first, reverse-order verified header sync buffers zero unauthenticated bytes; headers > 4 KiB or `after > 32` fail immediately; payloads stop at 32 MiB/member/day; blobs > 1 MiB never auto-fetch.
  - *Memory:* Capped at 200 records/member/day, round-robin fair across members, preempted by personal `Memory`.
  - *Triage & spend:* $0 cloud spend under default settings; Otter filters bounded by `FILTERS = 4` and 200/day; notifications collapse to one per cooldown window.
- **Trace 5 (Poisoned gene):** Nothing in `stitch/space/1`, `SpaceMemory`, or triage executes or installs a skill, instruction, or Otter tool from a space record. Even a user-written triage filter must pass `otter_check` with `effects == none`, and adopting any peer-authored Otter tool later (future §7) requires explicit human approval showing its exact code and inferred effects.
- **Trace 6 (Exit):** Voluntary departure publishes withdrawals first, gathers final tips via `Tips`, and records `MemberRemoval { reason: Left }` (or `MemberDeparture` if no admin is reachable). Remaining members' `SpaceMemory::reconcile` synchronously drops withdrawn episodes and invalidates dependent gists before rebuilding from cached standing vectors. Departing member's devices close all `stitch/space/1` connections, revoke their own local delegations if desired, and delete `<data>/spaces/<space>/`—erasing the space's entire Engram fold, embeddings, and gists with zero residue in personal `Memory`.

---

## 7. Implementation steps

1. **Generalize `stitch-net/src/trust/` (or extract shared primitives into `stitch-space-trust`):** dual-signed `Signed`, `Limits`, `Overflow`, and authority-chain `A*` evaluation, then implement `space_trust::evaluate` with `demoted_pins`, `pin_resolutions`, `MemberDeparture`, `DeviceDelegation`, `DeviceRevocation`, and mutual-removal (`A* == ∅` freeze + co-signed recovery). Property-tested for order independence and mutual-removal scenarios.
2. **`stitch/space-join/1`:** `SpaceInvite` tickets (`STITCHSPACE1…`), PQ exporter-bound handshake, mandatory human approval screen with full-history notice, and offline pending-join support for fleet-backed inviters.
3. **`stitch/space/1`:** `SpaceManager`, isolated ALPN handler, PQ exporter-bound mutual auth, trust-first sync, checkpoint-first reverse-header sync, payload/blob quotas, `Tips` pre-removal sweep, and immediate connection teardown on removal/revocation. Tested with a two-node offline-revocation and flood harness.
4. **`SpaceMemory`:** isolated per-space `Folding` + `embeddings.sqlite` sharing read-only `Encoder`, FTS5 fallback with zero models, exact `inputs` dependency tracking, synchronous invalidate-before-rebuild on withdrawal/removal, round-robin flood caps, and atomic directory delete on exit.
5. **Local triage:** Tier 0 structural rules + pure Otter filter (`effects == none`), Tier 1 local vector highlights, notification collapse, and strictly opt-in Tier 2a/2b.

---

## 8. Open

1. **Per-space iroh endpoints:** v1 reuses the node's iroh `Endpoint` (honest transport-layer correlation caveat in §1.1). Whether high-privacy spaces should pay the socket/battery cost of a dedicated `Endpoint` per space is deferred to v2.
2. **Fleet sync of `member.key`:** Needs to specify whether `member.key` is sealed to the user's admin devices via existing `DeviceKey` (`statement.rs:180`, X25519) in the home workspace, or explicitly exported/imported when adding a second admin device to a space.
3. **Mutual-removal UX for 2-admin spaces:** Confirm whether v1 should allow creating a 2-admin space with a warning, or nudge directly from 1 admin to 3 when adding admins in a 3+ member space.
