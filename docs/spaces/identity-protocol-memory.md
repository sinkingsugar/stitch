# Identity, protocol, memory and triage

Status: **revised after round-1 review (`review.md`) and user decisions, 2026-12-28; not built.** Gemini's part of the design of spaces ([brief](../spaces.md)). It stands on [envelope.md](envelope.md) and pairs with [store-authority-airlock.md](store-authority-airlock.md) and [product.md](product.md). References to existing code were verified on branch `spaces`, 2026-12-28.

In short:

- **Member identity is per-space, key-bound, and dual-signed**, generalized from Peer identity v2 (`crates/stitch-net/src/trust/`). `MemberId` is derived from the member's initial `MemberBundle`, so no admin can hijack an identity by re-admitting it under another key. `member.key` is device-only (never synced via fleet secrets).
- **Two iroh endpoints (decided with the user):** the personal endpoint (`node.key`) is never published to any space; a dedicated **spaces endpoint** (`spaces-endpoint.key`), created lazily on the first space and rotatable on its own, serves only `stitch/space/1` and `stitch/space-join/1`. Neither handler can reach `NodeState::index`, personal blobs, or node RPCs.
- **Checkpoints sync first, headers newest-to-oldest, backlog apart from new entries:** zero unauthenticated bytes are buffered, unknown spaces give no membership oracle, and newcomers fetch pre-admission history without hitting daily rate limits.
- **Each space owns an isolated memory fold** (`<data>/spaces/<space>/memory/`) sharing the read-only local encoder, never syncing `memory` records across users, never leaking into personal ambient recall, and tracking exact input dependencies so `withdraw`, `erase`, `restore`, and removal pins reconcile synchronously before the next query.
- **Triage is pull-only and zero-spend by default:** deterministic rules (including advisory-only cumulative deletion flags), pure Otter filters (`effects == none`), and optional local embeddings. Cloud `decide` is off by default; nothing arriving from a peer ever starts a paid turn.

---

## 1. Member identity and the trust plane

### 1.1 Keys, endpoints, and scoping (Invariant 7, B1, B5)

Every identity artifact exposed to a space is freshly generated for that space alone—never derived from or shared with the fleet's `node.key`, `bundle.key`, `NodeId`, `FleetId`, or §2.31 `share.key`.

| Key / ID | Scope | Stored where | Visible to space? |
|---|---|---|---|
| `SpaceId` | One space: standard `stitch-sig` statement hash `blake3("stitch/space-authority/1" ‖ 0x00 ‖ genesis_body)` | `<data>/spaces/<space>/genesis.toml` (pinned) | Yes |
| `MemberBundle` | Member's dual keypair (Ed25519 + ML-DSA-65) for this space | `<data>/identity/spaces/<space>/member.key` (keychain / owner-only; **device-only**, see below) | Public half only |
| `MemberId` | Derived from the initial bundle: `blake3::derive_key("stitch space member 1", space ‖ initial_bundle.key_id())[..16]` (`mid-…`) | Derived / local member config | Yes (opaque, bound to initial bundle) |
| `LogId` | One publishing device's log in this space (16 random bytes) | `<data>/identity/spaces/<space>/log-id` | Yes (opaque) |
| `DeviceBundle` | Device's dual keypair (Ed25519 + ML-DSA-65) for this space alone | `<data>/identity/spaces/<space>/device.key` (device-only, never synced) | Public half only |
| `SpacesEndpoint` | Dedicated iroh endpoint key for all spaces on this device | `<data>/identity/spaces-endpoint.key` (device-only, created lazily at first space, rotatable independently) | Public `EndpointId` in `SpaceRoute` only |

- **Masking:** All key files live under `<data>/identity/`, masked from every sandboxed shell as a precondition of spaces ([store §5](store-authority-airlock.md#5-the-worst-a-legitimate-member-can-do)).
- **Two endpoints (decided with the user, B5):**
  - The **personal endpoint (`node.key`)** is never published in any invite ticket or `SpaceRoute`, and serves only `stitch/node/*`, `stitch/pair/*`, `stitch/screen/*`, `stitch/svc/*`, `stitch/transfer/*`, and `stitch/migrate/*`.
  - The **spaces endpoint (`spaces-endpoint.key`)** is created lazily the first time the user creates or joins a space (zero overhead for users with no spaces). Its iroh `Router` registers **only** `stitch/space/1` and `stitch/space-join/1`—personal protocols do not exist on that address.
  - Rotating `spaces-endpoint.key` publishes fresh `SpaceRoute`s in remaining spaces without touching or re-pairing the personal fleet.
  - On phones, the spaces endpoint is brought up only while syncing or joining a space.
  - **Privacy scope (reworded Invariant 7):** The personal endpoint is never visible; cryptographic identities (`MemberId`, `LogId`, bundles) are per-space; `SpacesEndpoint` is shared across spaces on that device (so a peer in two spaces can correlate the device at the transport layer; optional per-space endpoints remain possible later without format changes because `SpaceRoute` already names an endpoint per log).
- **`member.key` is strictly device-only (B5):** `member.key` is **never** synced via §2.19 fleet sealed secrets (which reach every trusted node, always-on agent nodes included). On a single-device or phone-only user, that device holds both `member.key` and `device.key`. To authorize a second personal admin device (e.g. laptop ↔ phone), the user performs an explicit device-to-device copy over `stitch/node/2` that refuses any target not listed in the fleet's own Identity v2 `Roster::admins`. Non-admin personal devices participating in a space receive only a `DeviceDelegation` signed by an admin device and hold only their own `device.key`.

### 1.2 Trust statements

Reuses `stitch-sig`'s `Signed { kind, body, sig: DualSignature, endorsement: Option<DualSignature> }` envelope (extracted from `crates/stitch-net/src/trust/`, postcard bytes hashed without re-serialization as `blake3(domain ‖ 0x00 ‖ body)`, `MAX_STATEMENT = 256 KiB`, `Limits::LOCAL` / `Limits::HANDSHAKE` overflow refusal). All statements live in `<data>/spaces/<space>/statements/` by hash, completely separate from content logs ([envelope §1](envelope.md#1-two-planes)).

| Kind / domain | Signer | Fields (all carry `version: 1`, `space: SpaceId`) | Purpose |
|---|---|---|---|
| `SpaceAuthority` (`stitch/space-authority/1`) | Admin in `A*` of `parents` (endorsement `stitch/space-authority-endorsement/1` when self-removing/rotating, or 2-admin recovery co-sign §1.4) | `parents: Vec<Hash>`, `admins: Vec<(MemberId, KeyBundle)>`, `founding: Option<{ salt: [u8; 32], name: String }>`, `visibility: FullHistory`, `reissued: Option<Hash>`, `demoted_pins: Vec<(MemberId, Vec<(LogId, RecordHash)>)>`, `pin_resolutions: Vec<(MemberId, Vec<(LogId, RecordHash)>)>`, `endorser: Option<KeyId>`, `issued_at`, `signer` | **Genesis** (`parents = []`, `founding: Some`, `space = SpaceId::UNSET`, one admin with `MemberId::UNSET` to break genesis circularity — Reading 1; founder's `MemberId` is derived from `SpaceId` and that bundle, and the genesis itself is the founder's admission at `seq = 0` with `can_act = true`) and every admin change. `demoted_pins` pins logs of demoted admins for space acts ([envelope §7.4](envelope.md#7-rules-every-node-applies)); dropping an admin without `demoted_pins` leaves none of their acts under earlier heads counting (Reading 10). `pin_resolutions` restates pins for removals signed under strict ancestors when merging concurrent removals (Reading 8). |
| `ReissuedBatch` (`stitch/space-reissued/1`) | Covered by `SpaceAuthority.reissued` hash | `items: Vec<ReissuedMember>` where `ReissuedMember { member, name, initial_bundle, seq, can_act, source }` (Reading 4; no pins) | Carries forward standing `MemberAdmission`s signed by a removed/rotated admin, identical to `stitch-net`'s `ReissuedBatch` + `Source` carry-forward. |
| `MemberAdmission` (`stitch/space-admission/1`) | Admin of `authority` | `member`, `name`, `initial_bundle: KeyBundle`, `seq: u64`, `authority: Hash`, `can_act: bool`, `demoted_pins: Vec<(LogId, RecordHash)>`, `solo_pins: Vec<(LogId, RecordHash)>`, `issued_at`, `signer` | Admits a member or updates `can_act` (**`project` 96, `designate` 97, and future kinds 100–127 only**; `erase` and `restore` are admin-only — Reading 18). **Key binding (B1):** `member` MUST equal `derive_member_id(space, initial_bundle)`; `MemberAdmission` can **never** change a member's key. Lowering `can_act: true -> false` pins their logs for space acts naming heads not strictly after `authority`, and re-granting `can_act` requires a later authority head (Reading 10). On the earliest non-founder admission(s), `solo_pins` pins the founder's own logs so solo self-erasure/restore counts only at or before those pins, even if the space later shrinks back to one member ([envelope §7.7](envelope.md#7-rules-every-node-applies), Reading 20). `name` is permanent in the trust plane (disclosed at join). |
| `MemberKeyRotation` (`stitch/space-key-rotation/1`) | **Both** `prev_key` (sig) and `new_bundle` (endorsement, domain `stitch/space-key-rotation-endorsement/1` — Reading 5) | `member`, `prev_key: KeyId`, `new_bundle: KeyBundle`, `rotation_seq: u64`, `pins: Vec<(LogId, RecordHash)>`, `authority: Hash`, `issued_at` (no separate `signer` field; `prev_key` is it) | **Member-authorized key rotation (B1, envelope §7 rule 5):** only the holder of `prev_key` can rotate `MemberBundle`; no admin can forge a rotation or act as another member. **Nothing a member signs about their own keys can hide what they wrote:** a `DeviceDelegation` signed by any bundle a valid rotation reached stays valid for `view` (even across a double rotation); entries on logs delegated only by a superseded bundle past `pins` (or on logs not in `pins`), or delegated past a split from a double rotation, stand marked *disowned* (speak, do not act). If a `pins` hash is not held, contributions stand and acts do not count until placed. On the wire (`stitch/space/1`), active connections require a delegation signed by the chain's unique **current** bundle—so rotating cuts off a stolen old key immediately and a double rotation suspends active access until an admin removes or re-enrolls the member. If `member.key` is lost with no backup admin device, an admin removes the lost `MemberId` and admits them as a **new `MemberId`**. If the member is an admin, a matching `SpaceAuthority` updates their listed bundle. |
| `MemberRemoval` (`stitch/space-removal/1`) | Admin of `authority` | `member`, `through_seq: u64`, `authority: Hash`, `pins: Vec<(LogId, RecordHash)>`, `reason: Left \| Removed \| Compromised`, `issued_at`, `signer` | Ends membership and pins each known log's accepted tip hash. Any log not in `pins` keeps 0 records ([store §2.2](store-authority-airlock.md#22-whether-a-logs-entry-stands)); an unheld removal pin leaves entries waiting/hidden. |
| `MemberDeparture` (`stitch/space-departure/1`) | Any bundle a valid rotation reached | `member`, `through_seq: u64`, `authority: Hash`, `pins: Vec<(LogId, RecordHash)>`, `issued_at`, `signer` | Voluntary self-exit when no admin is online (B2). Carries the member's own tip hash per log. **Order-independent & anti-wipe:** ends `member`'s active access (peers disconnect and stop fetching); past `pins` (or on logs not in `pins`), contributions stay standing marked *disowned*, while acts (kinds 64–127) count for nothing ([envelope §7.5](envelope.md#7-rules-every-node-applies)). If a departure pin is not held, contributions stand and acts of that log do not count until placed. A later admin `MemberRemoval { reason: Left, pins }` confirms or narrows the final pins. |
| `DeviceDelegation` (`stitch/space-delegation/1`) | `member`'s `MemberBundle` | `member`, `log: LogId`, `device_bundle: KeyBundle`, `issued_at`, `signer` | Binds `(member, log)` to `device_bundle` (no unused `seq`/`authority` — Reading 12). Per [envelope §7 rule 5](envelope.md#7-rules-every-node-applies), if a member delegates the same `log` to two different `device_bundle`s, **both hold** for `view`: checkpoints of either count, and where they part it is a fork (so delegating a second device can never wipe the log). No device name, `NodeId`, or `EndpointId`. |
| `DeviceRevocation` (`stitch/space-device-revocation/1`) | Any bundle a valid rotation reached | `member`, `log: LogId`, `pin: Option<RecordHash>`, `authority: Hash`, `reason: Lost \| Compromised \| Retired`, `issued_at`, `signer` | Ends a single publishing device's log; entries past `pin` stay visible marked *disowned* (speak, do not act — [envelope §7.5](envelope.md#7-rules-every-node-applies)). If `pin` is not held, contributions stand and acts of that log do not count until placed. Accepted from any bundle a valid rotation reached so a rotation never brings back a revoked device. |
| `SpaceRoute` (`stitch/space-route/1`) | That log's `device_bundle` | `member`, `log: LogId`, `endpoint: [u8; 32]`, `seq: u64` | Dial hint for that device's **spaces endpoint** on `stitch/space/1`. Grants nothing; shared only with authenticated space peers. |

### 1.3 Pure roster evaluation (`space_trust::evaluate`)

Directly generalizes `crates/stitch-net/src/trust/evaluate.rs` as a pure, order-independent function:

```rust
evaluate(genesis_pin: SpaceId, statements: &[Signed]) -> Result<SpaceRoster, Overflow>
```

1. **Bounds first:** Check `Limits::LOCAL` / `Limits::HANDSHAKE` whole; overflow fails closed (`Err(Overflow)`), never truncating statements (a dropped removal is a grant).
2. **Authority chain & `A*`:** Genesis is valid by `genesis_pin`. An entry is valid when its parents are valid, its signer is in `A*` of its parent subgraph (or 2-admin recovery co-sign §1.4), every admin's listed bundle belongs to that member's own valid key tree (Reading 11), any required endorsement verifies, and re-issues are attributed to an admin listed in the entry. With multiple heads (a fork), `A*` is the **intersection** of admins across all unsettled entries and the latest settled ancestors: *what any branch removed is removed*.
3. **Key binding & rotation tree (B1, envelope §7 rule 5):** Any non-genesis `MemberAdmission` whose `member != derive_member_id(space, initial_bundle)` is rejected as malformed. A member's key tree starts at `initial_bundle` and advances through valid `MemberKeyRotation` statements (`rotation_seq = 1, 2, …`, dual-signed by `prev_key` and `new_bundle`). If a bundle is rotated twice to different keys (a split), the member is inactive on the wire (`Member::conflict`), and every bundle a valid rotation reached stays valid in `view` with entries delegated from the split onward marked *disowned* (speak, do not act)—never hiding what the member wrote.
4. **Protocol access vs. standing view (Readings 7, 9, 10, 18, 19, 20):**
   - **`Member::active` (protocol gate — whom `stitch/space/1` connects to and serves):** Requires a unique non-blocked candidate admission whose signer is in `A*`, not covered by a `MemberRemoval` or `MemberDeparture`, and no key-tree split or admission conflict. Conflicting admissions at one head and `seq` set `Member::conflict` (inactive on the wire), while `view` lets their records stand unless every candidate is covered by a removal (Reading 9).
   - **Lapsed admissions (Reading 7):** `view` does not read `Member::active`; records of a member whose admitting admin was dropped without re-issuing or removing them keep standing. Admin-removal UX therefore lists every member admitted by the dropped admin so the remaining admin either re-issues them in `ReissuedBatch` or signs a `MemberRemoval` with pins.
   - **Powers at head `R`:** `SpaceActs` for `project` (96), `designate` (97), and future 100–127 hold when the member is an admin of `R` or has a standing admission under `R` (or an ancestor) with `can_act == true`, bounded by any `demoted_pins` (Readings 10, 18). `erase` (98) and `restore` (99) require an **admin** of `R` other than the target's author (Reading 18), with two narrow rules from [envelope §7.7](envelope.md#7-rules-every-node-applies):
     - *Sole admin:* where the author is the only admin of `R`, any other member may sign `erase` **only when a standing `withdraw` by the author counts** (accepting the author's request, never erasing unasked — Reading 19), and may sign `restore` **only when the author is the sole admin at `R` AND at every current authority head** (preventing a stale-head restore after another admin has been added).
     - *Solo founder (`solo_pins`):* founder self-erasure/restore counts only while no non-founder admission exists, or at/before the `solo_pins` of the earliest non-founder admission(s) (admissions of anyone other than the founder under a head with no other such admission under a strict ancestor, intersected per log; carry-forward `ReissuedMember`s whose `source` points to an already-pinned admission do not erase `solo_pins` — Reading 20). The founder must also be an admin at `R` within any demotion pins.
5. **Effective removals, departures, and delegations (Readings 8, 11, 12, envelope §7 rule 5):**
   - **Re-admission lifts prior removals/departures (Reading 8):** A `MemberRemoval`'s pins (or `MemberDeparture`'s disown pins) apply **only while the removal/departure covers every candidate admission of the member**. A later valid re-issue or re-admission out of its reach lifts them—otherwise an already-removed admin could pin any member permanently with a backdated removal.
   - **Concurrent removals:** Intersect per log until a valid `SpaceAuthority` having all of their `authority` heads as **strict ancestors** states `pin_resolutions` (an empty pin list keeps nothing; removals signed under the merge entry itself or sibling branches still bind).
   - **Delegations, forks, and unheld pins (envelope §7 rule 5):** For `view`, every `DeviceDelegation` signed by any bundle a valid rotation reached holds—including two delegations of the same `(member, log)` to different `device_bundle`s (checkpoints of either count, and where they part it is a fork). For a member's *own* pins (`DeviceRevocation`, `MemberDeparture`, `MemberKeyRotation`), if the pinned header is not held, contributions stand and acts of that log do not count until placed; only an admin's unheld `MemberRemoval` pin hides entries. For `stitch/space/1` active connections, the peer's `DeviceDelegation` MUST be signed by `member`'s unique **current** bundle (no split). Restrictive statements (`DeviceRevocation`, `MemberDeparture`) count from any bundle a valid rotation reached so a rotation never undoes a revocation.
6. **History check (`member_at(R)`, Reading 3):** `roster` in a header names one authority entry `R`. "A member at `R`" means a well-formed admission under `R` or an ancestor of `R`. Removals are judged by pins rather than at `R`.

### 1.4 Mutual admin removal

Suppose Admin A publishes `H_A` removing Admin B (plus `MemberRemoval(B)` under `H_A`), while concurrently offline Admin B publishes `H_B` removing Admin A (plus `MemberRemoval(A)` under `H_B`). Both `H_A` and `H_B` are valid children of their common ancestor `S`.

| Admin set at `S` | Resulting `A*` | Effect during the fork | Resolution |
|---|---|---|---|
| **≥ 3 admins** (`{A, B, C, …}`) | `{C, …}` (non-empty) | Both A and B lose adminship (`A*`) and active protocol access (each is covered by the other's well-formed removal under `H_A`/`H_B`, as `evaluate.rs:945–1005` behaves). Neither can hijack the space or issue new space acts. | Any remaining admin `C ∈ A*` publishes a merge `SpaceAuthority` `H_M` (`parents = [H_A, H_B]`), choosing the surviving admin set, re-issuing the kept member's admission at `H_M` (which lifts the hostile removal's pins automatically under Reading 8, since the re-issue is outside `H_B`'s reach), and setting `pin_resolutions` only if finalizing the removed member's pins across concurrent removals. |
| **Exactly 2 admins** (`{A, B}`, with or without non-admin C) | `∅` (empty) | **Roster freezes.** Nobody has `Member::active` on the wire (sync of new changes pauses); existing standing content up to pins remains readable locally (`view` does not drop lapsed admissions, Reading 7); clients display *"Admin split — roster frozen"*. | Two honest exits: **(a) Accidental split:** because a `Signed` statement has two signature slots (`sig` + `endorsement`, Reading 6), a recovery merge `SpaceAuthority` (`parents = [H_A, H_B]`) is accepted when `A* == ∅` *iff* the last settled entry is a single entry listing **exactly two admins** and both sign it. **(b) Hostile split (or 3+ admin fork that empties `A*`):** any member forks into a new space (new `SpaceGenesis`), carrying forward the records they choose with `continued_from: SpaceId`. |

**UX rule:** Warn whenever a space with 3+ members has **exactly 2 admins** (recommend 1 admin or ≥ 3 admins). In a 2-person space, mutual removal is simply a parting ([store §2.4](store-authority-airlock.md#24-removal-for-the-member-who-was-offline)).

### 1.5 Pre-removal tip gathering

Before signing a `MemberRemoval` for B, Admin A's node runs a bounded pre-removal sweep over `stitch/space/1`:

1. Send `SpaceFrame::Tips { member: B }` in parallel to every currently reachable member (5-second timeout; in a voluntary departure, include B so B's final tips are captured).
2. Each peer replies with `MemberTips(Vec<Checkpoint>)`—only checkpoints it already verified for B.
3. For each returned checkpoint that verifies against a valid `DeviceDelegation` of B, A fetches any missing headers down to A's existing tip (subject to A's per-member limits so a colluding peer cannot flood A).
   - **Monotonic & safe:** A peer cannot forge B's checkpoint (signed by B's `DeviceBundle`), and returning an *older* tip is ignored because A only advances along ancestry.
   - **If a fork is discovered:** A's UI displays both branches and asks A to pick which branch tip to pin (or pin their common ancestor).
4. A's confirmation screen shows the exact pins per log, lists any unreachable members (whose unseen records from B may be cut), and lists any `erase` acts by B that the pin would cut off ([envelope §7.7](envelope.md#7-rules-every-node-applies)). A confirms, signs `MemberRemoval`, and pushes it immediately to all reachable peers.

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
  endpoints: Vec<EndpointHint>,      // inviter's SPACES endpoint ID + optional SocketAddrs
  secret: [u8; 32],                  // 256-bit one-time secret; never crosses the wire
}
```

- Single-use, 24-hour default expiry (configurable), withdrawn after `MAX_ATTEMPTS = 5` failed proofs (matching `pair2.rs`).
- Carries only the inviter's **spaces endpoint** (never `node.key`), no `NodeId`, no `FleetId`, and no personal device name.

### 2.2 Handshake (`SPACE_JOIN_ALPN_1 = b"stitch/space-join/1"`)

Built directly on `pair2.rs`'s PQ-safe, MITM-resistant structure:

1. **Transport:** Served exclusively on the **spaces endpoint**. Requires `X25519MLKEM768` (`auth::require_hybrid`), no 0-RTT, 30-second handshake budget (extended while waiting for human approval on the inviter's screen, or parked as a pending request). Exporter `E = EXPORTER-stitch-space-join-1` (ALPN as context); `k = HKDF-SHA-256(secret, "stitch/space-join/1")`.
2. **Joiner `JoinHello`** (≤ 8 KiB): freshly generated `MemberBundle` (public) and chosen space-local display name. Both sides derive `member = derive_member_id(space, joiner_bundle)` (B1); the inviter immediately rejects if any existing trust statement of `space` already names `member`.
3. **Inviter proves first (`JoinProof`):** sends `SpaceGenesis` + authority chain proving `inviter ∈ A*`, `tag_I = HMAC(k, "inviter" ‖ T)`, and `inviter`'s `MemberBundle` dual signature over transcript `T` (`ALPN ‖ E ‖ space ‖ both roles ‖ both bundles ‖ both endpoints`).
   - Joiner verifies `blake3(genesis) == ticket.space`, evaluates `inviter ∈ A*`, verifies `tag_I` and signature, and shows the user: *"Join `<space_name>` invited by `<inviter_name>`? All members can read existing history; your chosen display name is permanent in this space's roster; your spaces endpoint is shared with space peers."*
4. **Joiner commits (`JoinRequest`):** `tag_J = HMAC(k, "joiner" ‖ T)` + joiner's `MemberBundle` dual signature over `T` + joiner's first `DeviceDelegation` (for this device's space-local `LogId` and `DeviceBundle`) + `SpaceRoute` (naming the joiner's spaces endpoint).
5. **Human admission gate on inviter:** Inviter's node verifies `tag_J` and signatures, consumes the invite's attempt slot, and presents an approval prompt showing:
   - Joiner's chosen name, opaque short `MemberId`, and an optional 6-word SAS (`blake3("stitch-space-sas-1" ‖ E ‖ joiner_key_id)`) for voice/chat verification.
   - Mandatory notice: ***"Admitting them lets them read all standing history of `<space_name>`."*** ([product §1](product.md#1-the-first-ten-minutes)).
   - Permission toggle for `can_act` (`false` by default for teams; offered explicitly and pre-checked when admitting a second person into a 2-member space so both friends can name projects and designate a start post).
   - Never auto-approved by yolo or an agent.
6. **Welcome (`JoinWelcome`, updated for B4):** On inviter's yes, inviter signs `MemberAdmission` (`seq = 1`), ingests the joiner's `DeviceDelegation` and `SpaceRoute`, and sends `JoinWelcome` carrying:
   - All standing trust statements of the space (so the newcomer immediately learns every member's `SpaceRoute` and can sync even if the inviter goes offline next).
   - **`backlog_tips: Vec<(MemberId, LogId, u64, RecordHash)>`**: the inviter's current standing tip for every log at admission (B4). The joiner stores these locally as its **backlog watermark**—used only to pace initial fetch without daily rate caps ([store §1.3](store-authority-airlock.md#13-limits-so-that-a-member-cannot-fill-a-disk)), never affecting `view()`.
   - Joiner pins `SpaceGenesis` locally and immediately opens `stitch/space/1` to pull history.

**Offline inviter:** If the inviter's laptop is asleep, the joiner's client shows *"Waiting for `<inviter_name>` to come online"* and retries with backoff. If the inviter has an always-on fleet node, that node can answer steps 1–4 (using a read-only copy of the trust statements and invite hash), park the verified `JoinRequest` in the inviter's personal approval queue, and deliver `JoinWelcome` once the inviter's admin device signs the admission—still requiring zero external servers.

---

## 3. The space sync protocol (`stitch/space/1`)

### 3.1 Hard endpoint, ALPN, and runtime isolation (Invariant 6, B5)

Registered exclusively on the **spaces endpoint's** `Router::builder(spaces_endpoint)`—never on the personal endpoint:

- `SPACE_ALPN_1 = b"stitch/space/1"` → `SpaceHandler { spaces: Arc<SpaceManager> }`
- `SPACE_JOIN_ALPN_1 = b"stitch/space-join/1"` → `SpaceJoinHandler { spaces: Arc<SpaceManager> }`

`SpaceManager` holds **only** per-space `stitch-space` stores and space identity keys—zero reference to `NodeState::index`, `NodeState::roots()`, personal `BlobStore`, sealed thread stores, providers, shells, or screens. A bug in `stitch/space/1` cannot touch a personal record, blob, or RPC because those handles do not exist in the handler.

### 3.2 Connection authentication (no space-membership oracle, bounded unauth checks)

Every `stitch/space/1` connection runs a mutual, exporter-bound handshake modeled on `crates/stitch-net/src/auth.rs` before any sync stream is accepted:

- **Hybrid PQ TLS required:** `REQUIRED_GROUP = X25519MLKEM768`, no 0-RTT, `HANDSHAKE_TIME = 10s`, `MAX_FAILURES = 20`/min per endpoint.
- **Exporter:** `EXPORTER-stitch-space-1`, domain `stitch/space-auth/1`.
- **Per-space connection:** One kept connection per `(SpaceId, peer_member, peer_log)`. Two spaces never share an authenticated connection.
- **Dialer proves first (fixes review Correction 4 — no membership oracle):**
  1. **Initiator sends `SpaceAuthInit`:** `{ version: 1, space: SpaceId, member: MemberId, log: LogId, device_key: KeyId, trust_heads: Vec<Hash> }`, followed by its paged trust-statement delta (`MAX_PAGES = 32`, `Limits::HANDSHAKE` = 64 statements / 128 KiB per page) and its `SpaceAuthProof` (dual signature by `device_bundle` over `E ‖ space ‖ initiator tuple ‖ endpoints ‖ "initiator"`).
  2. **Responder validates before revealing anything:**
     - If `space` is unknown to the responder, OR the initiator's chain/proof fails validation, the responder answers with the **exact same opaque `Refused` frame (no reason string)** and closes the stream. An outsider probing `(spaces_endpoint, SpaceId)` cannot tell whether the node belongs to `SpaceId`.
     - **Bounded removal ingestion on failed auth (Correction 7):** If `space` *is* known locally and the dialer sent `SpaceAuthority` or `MemberRemoval` statements, the responder runs dual-signature verification **only** on statements whose `signer` `KeyId` is **already an admin in the responder's local authority chain** (and within `Limits::HANDSHAKE` and `MAX_FAILURES = 20`/min). Valid removals are ingested even when the connection is then refused—so a revoked peer cannot hide its own removal, and an attacker cannot burn ML-DSA CPU with unknown keys.
  3. **Responder proves (`SpaceAuthReply`):** Only once the initiator is authenticated—`Member::active == true` and `log` bound by a `DeviceDelegation` signed by `member`'s **current** bundle (Reading 11)—does the responder send its own `(member, log, device_key)`, missing trust statements, and `SpaceAuthProof` bound to `E` and both tuples. Initiator verifies and opens sync streams.
- **Immediate cut-off:** Whenever `space_trust::evaluate` removes a member, records a `MemberDeparture`, revokes a `DeviceDelegation`, or rotates a `MemberBundle` without re-delegating a log, `SpaceManager` immediately closes all kept `stitch/space/1` connections for that `(space, member)` or `(space, member, log)`.

### 3.3 Sync frames (trust first, then checkpoints, then reverse headers)

Frames use big-endian `u32` length + postcard (`MAX_FRAME = 4 MiB` for control/headers/payload batches; raw streaming for blobs). Each sync runs on its own bidirectional stream:

| Stream / step | Frames | Verification & anti-flood invariant |
|---|---|---|
| **1. Trust plane** | `TrustSummary { xor_fp, count }` ↔ `TrustDiff` / `TrustStatements` | Range reconciliation over statement hashes (same algorithm as §2.6). Runs *first* so removals, departures, and key rotations converge before any content is fetched. |
| **2. Log tips** | `LogSummary(Vec<LogTip>)` ↔ `LogSummary(Vec<LogTip>)` | Each `LogTip` carries `{ member, log, checkpoints: Vec<Checkpoint> }` (1 normally, 2 if forked). Sync with nothing new is 1 round trip (trust summary + log summary). |
| **3. Reverse headers** | `GetHeaders { member, log, from: RecordHash, stop: Option<RecordHash>, limit: u32 }` → `Headers(Vec<Vec<u8>>)` | Receiver verifies `Checkpoint` signature *first* against `DeviceDelegation.device_bundle`. Headers arrive **newest-to-oldest** following `prev` ([envelope §4](envelope.md#4-checkpoints-signing-the-tip)). Each header's exact hash is known before it arrives; any hash mismatch, `seq` mismatch, size > 4 KiB, `after.len() > 32`, or backward `roster` aborts the stream immediately with **zero unauthenticated bytes buffered or stored**. |
| **4. Payloads** | `GetPayloads(Vec<RecordHash>)` → `Payloads(Vec<(RecordHash, [u8; 32], Vec<u8>)>)` | Because act headers carry `target` directly ([envelope §2](envelope.md#2-the-header)), the receiver skips targets already hidden by `withdraw` or dropped by `erase` from headers alone (and never needs payloads for `withdraw`/`erase`/`restore`, which are empty), checks `payload.len <= 64 KiB`, and enforces **backlog vs. new budgets (B4):** backlog (at or before `backlog_tips`) fetches newest-first round-robin across members under the per-space total (4 GiB default); new records past `backlog_tips` follow the daily allowance (32 MiB/member/day, accruing up to 60 days while offline, [store §1.3](store-authority-airlock.md#13-limits-so-that-a-member-cannot-fill-a-disk)). Verified on receipt against `blake3("stitch space payload 1" ‖ salt ‖ bytes)`. |
| **5. Space blobs** | `GetSpaceBlobAt { hash: [u8; 32], offset: u64 }` → `SpaceBlob { hash, size: Option<u64> }` + raw bytes | Resumable (matching §2.6 v3 `GetBlobAt`). Server answers *only* from `<data>/spaces/<space>/blobs/` ([envelope §7.8](envelope.md#7-rules-every-node-applies)); a hash existing elsewhere on the node returns `size: None`. Receiver never auto-fetches blobs > 1 MiB. |
| **6. Pre-removal tips** | `Tips { member: MemberId }` → `MemberTips(Vec<Checkpoint>)` | Used by §1.5 before signing `MemberRemoval`. Returns verified checkpoints held for `member`. |

- **Push & retry:** When a member publishes a record or trust statement locally, `SpaceManager` coalesces for 1 s and pushes `TrustSummary` / `LogSummary` to all reachable peers in that space (never back to the peer a change arrived from). Failed pushes retry with exponential backoff (5 s → 1 m → 5 m periodic reconciliation, plus immediate retry when a peer reconnects—same schedule as §2.6).
- **Own-fleet replication:** A user's own devices in the space sync space records strictly over `stitch/space/1` using their own `DeviceDelegation`s (never `stitch/node/2`), so there is one verification path ([store §1.2](store-authority-airlock.md#12-a-store-per-space)). Sealed threads sync separately across personal devices that mask `<data>/sealed/<space>/` ([store §3.7](store-authority-airlock.md#37-where-a-sealed-thread-is-kept)). Local private metadata about the space (membership list, read positions, mutes, checkout bindings, private-source maps) syncs over `stitch/node/2` as ordinary home-workspace records.
- **Availability without servers (Invariant 8 & phone-only):**
  - **Two laptops:** Direct P2P via iroh hole-punching/relay when both are online; UI shows *"Last sync with `<member>`"* and *"Waiting for a member to come online"* ([product §1](product.md#1-the-first-ten-minutes)).
  - **Any member with an always-on desktop/server:** Automatically acts as a full store-and-forward peer for the space with zero extra deployment.
  - **Phone-only member:** Brings up the spaces endpoint while foregrounded or woken by the OS; uses tighter mobile auto-fetch defaults (e.g. 8 MiB/member/day new payloads, 256 KiB unasked blobs on cellular, full manual fetch on tap). If *every* member is phone-only with no always-on node, they sync only when two phones are open together—stated honestly in the UI.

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

- **No `memory` records sync between users.** Each member's node embeds standing, non-hidden space records locally with its own read-only `Encoder` (`EmbeddingGemma 2`, shared in RAM with personal `Memory`—zero duplicate model footprint). Two members can run different builds, different encoders, or no encoder at all.
- **Works with zero models (Invariant 9 & phones):** `<data>/spaces/<space>/index.sqlite` maintains an FTS5 index plus structured indexes (`kind`, `project`, `commit`, `member`, `replies_to`, `supersedes`, `disputes`, `designate`). Search, reading, citations, and *What we tried* work offline with memory uninstalled or disabled. `SpaceMemory` adds semantic `recall` when `Memory::available()` is true.
- **Hard recall boundaries:**
  - Private threads **never** query any `SpaceMemory` and **never** receive ambient recall from spaces.
  - A space-scoped thread (`Ask privately in S`, [product §2](product.md#2-daily-use)) is sealed to space `S` alone ([store §3.2](store-authority-airlock.md#32-sealing)), queries **only** `SpaceMemory(S)` + `S/index.sqlite`, and **never** receives ambient recall from personal `Memory` or any other space. Pulling personal memory requires explicit human approval ([store §3.3](store-authority-airlock.md#33-what-a-sealed-thread-can-do)).
  - **Sealed-thread storage & observations (aligned with Opus B3, [store §3.7](store-authority-airlock.md#37-where-a-sealed-thread-is-kept)):** Sealed threads' transcripts and digests live in `<data>/sealed/<space>/`, while their episodic observations live strictly inside `<data>/spaces/<space>/memory/` (local-only, never published to `S`, never folded into personal `Memory`).
  - **Space sleep & gists:** Periodic consolidation runs per space and stores gists strictly inside `<data>/spaces/<space>/memory/embeddings.sqlite`, never in the home workspace.

### 4.3 Exact provenance and invalidate-before-rebuild (Trace 2, Trace 6, hide/erase/restore)

Every derived artifact in `SpaceMemory(S)` records the exact set of `RecordHash`es that produced it:

- **Episode:** `inputs = [record_hash]`
- **Engram gist:** `inputs = [h_1, …, h_k]` (all cluster fragments, ≤ `GIST_MAX_FRAGMENTS = 12`)
- **Local summary / digest cache:** `inputs = [h_1, …, h_m]` (every record supplied to the context, not only cited ones, per [product §5](product.md#5-leaving-after-six-months))

**Synchronous reconciliation gate:** `SpaceMemory` stores `applied_view_epoch: u64`. Whenever `stitch-space`'s `view()` changes (arrival, `withdraw`, `erase`, `restore`, removal pin change, or fork), `view_epoch` increments. Before serving *any* `recall` or semantic search on `S`:

1. Let `visible_hashes` be the standing, non-hidden, non-erased records in `view()`. Compute `dropped = indexed_hashes \ visible_hashes` and `added = visible_hashes \ indexed_hashes`.
2. **If `dropped` is non-empty (`withdraw`, `erase`, or removal pin cut):**
   - Synchronously remove all episodes in `dropped` and every gist or cached summary whose `inputs ∩ dropped != ∅` before returning any result.
   - Roll `Folding` back to the newest checkpoint in `checkpoints/` prior to the earliest dropped fact (reusing `stitch-memory/src/folding.rs`'s chained-digest checkpoints) and replay remaining `visible_hashes` from cached embeddings in `embeddings.sqlite` (no re-encoding of unchanged records; milliseconds).
   - **On `erase` (or removal cut):** also purge the dropped record's cached embedding vector from `embeddings.sqlite`. (On `withdraw` without `erase`, the vector is dropped from `Folding` and search immediately; if a later `restore` brings the record back into `visible_hashes`, it is re-indexed cleanly from the preserved payload.)
   - Fail-safe: if provenance metadata for a gist or partition is ever missing or inconsistent, drop `SpaceMemory(S)` and rebuild cleanly from `visible_hashes` before answering ([product §5](product.md#5-leaving-after-six-months)).
3. **If `added` is non-empty (new posts or `restore`):** Queue background embedding subject to §4.4 quotas; queries already see new visible records immediately via FTS5.
4. **On Exit (Trace 6):** Removing `<data>/spaces/<space>/` atomically deletes the entire space store, FTS index, `SpaceMemory` fold, embeddings, and space gists. Zero residue remains in personal `Memory` or home-workspace gists. Sealed threads in `<data>/sealed/<space>/` are kept by default as a masked, read-only archive out of personal ambient recall, or deleted if the user chooses ([store §3.7](store-authority-airlock.md#37-where-a-sealed-thread-is-kept)).

### 4.4 Backlog vs. new scheduling for memory (B4 & Trace 4)

Aligned with [store §1.3](store-authority-airlock.md#13-limits-so-that-a-member-cannot-fill-a-disk):

- **Backlog (at or before `backlog_tips`):** Embedded in the background, **newest payloads first**, round-robin across members, with no 200/day stall—so a newcomer joining a mature space gets semantic recall of recent history within minutes while FTS5 answers immediately.
- **New entries (past `backlog_tips`):** Capped at **200 visible records per member per day** (accruing up to 60 days while offline); excess records wait, counted, and remain searchable via FTS5 once fetched.
- **Fairness & preemption:** Space embedding drains round-robin across members so one member's burst never delays another's post. Personal `Memory` always preempts space embedding (`Memory::foreground` in `crates/stitch-node/src/memory.rs`), and mobile memory-headroom checks (`HEAL_IMAGE_HEADROOM` pattern) pause space embedding under OS memory pressure without affecting FTS5 search.

---

## 5. Local triage (Invariant 3: pull, never push)

Stitch's `decide` service (`crates/stitch-node/src/decide/mod.rs`) calls a metered cloud model (`gemini-decision-2`, counted in `decide-day`). Therefore **`decide` must NOT run automatically on arriving peer records by default**, or a peer could drive cloud API spend and unconsented data egress.

Triage runs **only on new entries** (never announcing pre-admission backlog as news, B4), is strictly local-first, and can **never** start an agent turn or trigger tools:

| Tier | Mechanism | Default | Spend / cloud | Output |
|---|---|---|---|---|
| **0 · Deterministic** | Built-in structural rules + optional user-written pure Otter filter (`otter_check` enforces `effects == none`, bounded by `events.rs` quotas: `FILTERS = 4`, short timeout, ≤ 200 new records/member/day) | **On** | $0 / none (works on phones) | Groups and prioritizes *Changed since I looked*: trust/roster events & forks first; pending `withdraw` requests with **advisory cumulative deletion flags** (pending count, cumulative share of all the member's contributions hidden/erased to date, how many pending targets are cited by designations or other members' replies—advice only, never deciding view state, [store §2.3](store-authority-airlock.md#23-whose-word-counts)); `designate`/`erase`/`restore` affecting read/cited items; `disputes`/`supersedes` on my posts; `replies_to` me; `attempt`s anchored to commits in my local checkout's git history (local read-only check) |
| **1 · Local vectors** | Cosine similarity against user's local watched topics / active project descriptions using `Encoder` (`SEARCH_CENTERED_DISTANCE = 0.60`, `stitch-memory/src/lib.rs`) | **On** when `Encoder` is installed | $0 / none | Highlights semantically relevant changes in *Changed since I looked* |
| **2a · Local model** | `local/<name>` (`crates/stitch-node/src/local.rs`, `Priority::Background`, never preempting user turns) | **Off** (opt-in per space) | $0 / none | Optional local digest/ranking of *Changed since I looked*; marked peer-derived (sealed) |
| **2b · Cloud `decide`** | `decide` profile `space-triage`, batched (up to 40 records/call, peer text framed as JSON data with opaque `i1..i40` keys as `decide/triage.rs`) with a strict separate daily cap (e.g. `$0.05/day`) | **Off** (opt-in per space) | Bounded cap / cloud (user consented) | Relevance scoring for *Changed since I looked* only |

- **No push-triggered turns:** None of Tiers 0–2 can spawn a thread, send a message, run a tool with effects, or call a chat model. Acting on a surfaced item is always initiated by the user (opening a fresh sealed thread or *Ask privately in S*).
- **Notification collapse (Trace 4):** At most one grouped local notification per space per cooldown window (default 15 minutes), never one per post. A member hitting the 200-record/day cap collapses into a single status line with Mute / Remove actions.

---

## 6. Trace checks for this part

- **Trace 1 (Taint):** Neither `stitch/space/1`, `SpaceMemory`, nor Tiers 0–1 triage ever run a model turn or shell. Triage Otter filters are statically rejected unless `otter_check` proves `effects == none`. Tier 2b (if opted in) frames peer text identically to `decide/triage.rs` (opaque keys, closed-set outputs only, no tool path).
- **Trace 2 (Offline revocation):** On `stitch/space/1`, trust statements sync *before* content logs, and valid `MemberRemoval`s signed by known local admins are ingested even on refused handshakes. Once C receives A's `MemberRemoval(B)`: (a) C drops any active connection from B immediately; (b) `space_trust::evaluate` removes B and invalidates any unseen `DeviceDelegation` not in `pins`; (c) `SpaceMemory::reconcile` synchronously drops B's post-pin episodes and invalidates all dependent gists before the next query. `MemberId` key-binding (B1) stops any admin from impersonating another member; pinned `MemberDeparture` (B2) preserves order independence without allowing self-erasure; §1.4 resolves mutual admin removal cleanly (`A*` for ≥ 3 admins, freeze + co-signed recovery or space fork for 2 admins).
- **Trace 3 (Leak):** Personal `node.key` is never published; spaces use a separate rotatable `spaces-endpoint.key` (B5). `member.key` is device-only and never enters fleet sealed secrets. Member/device keys and `MemberId`/`LogId` carry zero fleet or device names. `stitch/space/1` gives no space-membership oracle to unauthenticated dialers. Personal `Memory` and `SpaceMemory` never cross-query or share gists. `GetSpaceBlobAt` serves strictly from `<data>/spaces/<space>/blobs/`.
- **Trace 4 (Cost bomb):**
  - *Wire & disk:* Checkpoint-first, reverse-order verified header sync buffers zero unauthenticated bytes; headers > 4 KiB or `after > 32` fail immediately; new payloads stop at 32 MiB/member/day (backlog paced under the 4 GiB space total); blobs > 1 MiB never auto-fetch; failed-auth statement checks verify only known local admin keys.
  - *Memory:* New records capped at 200/member/day (backlog indexed newest-first in background), round-robin fair across members, preempted by personal `Memory`.
  - *Triage & spend:* $0 cloud spend under default settings; Otter filters bounded by `FILTERS = 4` and 200 new/day; notifications collapse to one per cooldown window.
- **Trace 5 (Poisoned gene):** **Deferred in v1** (review Correction 3): nothing from a space is installed, adopted, or executed as a skill, instruction, or Otter tool in v1. A post containing hostile instructions read by an agent is Trace 1 (handled by sealing). User-written local triage filters must pass `otter_check` with `effects == none`; future adoption (§7) will require explicit human approval per version showing code, instructions, and inferred effects.
- **Trace 6 (Exit):** Published work stays with the space; leaving offers no bulk withdrawal (decided with the user). Voluntary departure gathers tips via `Tips` and records `MemberRemoval { reason: Left }` (or `MemberDeparture { pins }` if no admin is online, ending access without self-erasure). Any author `withdraw` hides immediately in `SpaceMemory` and search; actual erasure happens only on another member's signed `erase` (flagged if cumulative deletions are unusual). Departing member's devices close all `stitch/space/1` connections and delete `<data>/spaces/<space>/`—erasing the space's entire Engram fold, embeddings, and gists with zero residue in personal `Memory`, while keeping `<data>/sealed/<space>/` by default as a masked archive.

---

## 7. Implementation steps

1. **Generalize `stitch-net/src/trust/` (or extract shared primitives into `stitch-space-trust`):** dual-signed `Signed`, `Limits`, `Overflow`, and authority-chain `A*` evaluation, then implement `space_trust::evaluate` with key-derived `MemberId`, `MemberKeyRotation`, `demoted_pins`, `pin_resolutions`, pinned `MemberDeparture`, `DeviceDelegation`, `DeviceRevocation`, and mutual-removal (`A* == ∅` freeze + co-signed recovery). Property-tested for order independence, admin-impersonation rejection (B1), departure order-independence (B2), and mutual removal.
2. **Dedicated spaces endpoint & `stitch/space-join/1`:** Lazy `spaces-endpoint.key` with isolated `Router` (personal ALPNs absent), `SpaceInvite` tickets (`STITCHSPACE1…`), PQ exporter-bound handshake, permanent display-name & full-history disclosures, mandatory human approval, and `JoinWelcome` carrying `backlog_tips`.
3. **`stitch/space/1`:** `SpaceManager`, dialer-first PQ exporter-bound mutual auth (opaque `Refused`, no membership oracle, known-admin-only unauth removal check), trust-first sync, checkpoint-first reverse-header sync, backlog vs. new budgets, `Tips` pre-removal sweep, and immediate connection teardown on removal/departure/revocation. Tested with a two-node offline-revocation, newcomer-backlog, and flood harness.
4. **`SpaceMemory`:** Isolated per-space `Folding` + `embeddings.sqlite` sharing read-only `Encoder`, FTS5 fallback with zero models, exact `inputs` dependency tracking, synchronous invalidate-before-rebuild on `withdraw`/`erase`/`restore`/removal, backlog newest-first + new-record flood caps, and atomic directory delete on exit.
5. **Local triage:** Tier 0 structural rules (including advisory cumulative deletion flags) + pure Otter filter (`effects == none`), Tier 1 local vector highlights, notification collapse, and strictly opt-in Tier 2a/2b.

---

## 8. Open

1. **Per-space iroh endpoints (later):** v1 uses one shared `spaces-endpoint.key` for all spaces (decided with the user). High-privacy spaces can opt into a dedicated iroh endpoint in a later version without changing `SpaceRoute`.
2. **Mutual-removal UX for 2-admin spaces:** Confirm whether v1 allows creating a 2-admin space with a warning, or nudges directly from 1 admin to 3 when adding admins in a 3+ member space.
3. **Human-accepted vs. opt-in automatic `erase`:** v1 defaults to human acceptance (with batch approval); whether to add an opt-in member-node auto-signer for small unflagged requests later remains open per [store §2.3](store-authority-airlock.md#23-whose-word-counts).
