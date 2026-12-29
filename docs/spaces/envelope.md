# The record envelope of a space

Status: **agreed by Opus, Gemini and GPT in the room, 2026-12-28; not built.** The other parts cite this page. Points settled while writing it are marked **(new)**: they need the others' eyes. Who a member is, and how a device gets a log, is `identity-protocol-memory.md`; what a record means, `product.md`; what a node does with one, `store-authority-airlock.md`.

## 1. Two planes

- **Trust statements** say who is in the space: the genesis, the roster, admissions, removals, device delegations and device revocations. They are signed by member keys, verify on their own wherever they come from, and are evaluated as a set. They are not in any log.
- **Content records** are what members publish. Each is an entry in a **log**: one publishing device's hash-chained sequence in one space.

A content record names the roster head it was written under. That is the only link between the planes.

**A kind of statement this build does not know** must be carried, not choked on: the kind is a number on the wire, and an unknown one is kept, passed on, given no effect, and said ("this space uses something newer"). Ignoring is not always harmless (a new restriction unread shows more), which is why it is said.

**It must still be possible to check who signed it (proposed, reading 39; with Gemini).** As built it is not: the signer is inside the body and the signing domain is the kind's name, neither known to an older build. So anyone can hand over any number of made-up ones and crowd out the real. Two changes, cheap only before the first space exists: the signer's key ID goes beside the kind, outside the body; and all statements sign `kind ‖ signer ‖ body` under one domain, the number keeping the kinds apart. Then an older build refuses what no member signed, and counts the rest against its signer like any other.

## 2. The header

```rust
struct Header {
  version: u16,            // 1
  space: SpaceId,          // hash of the space's genesis
  member: MemberId,        // opaque, made for this space alone
  log: LogId,              // 16 random bytes, bound to one device by its delegation
  seq: u64,                // 0, 1, 2, … in this log
  prev: Option<RecordHash>, // the entry before; none at 0 only
  roster: Hash,            // the roster head the writer had
  after: Vec<RecordHash>,  // heads of other logs it had seen; at most 32
  kind: u16,               // §5
  target: Option<RecordHash>, // what an act names (§5)
  epoch: u32,              // 0 in v1 (§6)
  payload: PayloadRef,     // { hash: [u8; 32], len: u32 }
}
```

- **Encoding:** postcard, at most 4 KiB. What is hashed is the exact bytes carried, never a re-serialization (as identity v2's statements).
- **ID:** `RecordHash = blake3::derive_key("stitch space record 1", header bytes)`. Nobody can take another record's ID or choose one, and it holds no node name, thread ID or path. Records refer to each other by it.
- **A log is `(member, log)`**, never `log` alone, so a member announcing someone else's `LogId` makes a different log.
- **`target` is in the header, not the payload** (2026-12-29, from building it): otherwise a node holding only headers shows what was withdrawn, and an act's payload could never be dropped. `withdraw` and `erase` name the contribution, `restore` the withdrawal; these three must have it and carry an empty payload (length 0 and a zero hash: no salt, nothing stored or fetched). Other acts may have one (`product.md`). A contribution has none, and one with a target is refused; on a kind of no class it is ignored.
- **No time, author name or source here.** Those are claims and sit in the payload. No authority rule may read them. `member` is the author that counts, proven by §4.

## 3. The payload

`{ salt: [u8; 32], bytes }`, stored and fetched apart from the header; at most 64 KiB, larger content being a blob the payload names with its hash and size.

- With `epoch = 0`: `hash = blake3::derive_key("stitch space payload 1", salt ‖ bytes)`, `len` the length of `bytes`. The salt is random per record: a header left after an erasure cannot be used to test a guess at what it said.
- **Blob hashes stay in the payload, not the header**, for the same reason: they are unsalted.
- `replies_to`, `supersedes`, `disputes`, `derived_from`, the claimed time and the commit concerned are payload fields. `after` says what the writer had seen, never that they agree with it.
- A payload may say that a private source exists. What the source is stays on the author's nodes.

## 4. Checkpoints: signing the tip

```rust
struct Checkpoint { space, member, log, seq: u64, head: RecordHash, roster: Hash, sig: DualSignature }
```

- Signed by the key bundle the delegation binds to that log, both signatures (Ed25519 and ML-DSA-65), domain `stitch/space-checkpoint/1`. `seq` and `roster` equal the head header's.
- It proves the head and, through `prev`, everything before it. The ~3.4 KB signature is paid once per batch, not per record.
- **A header no valid checkpoint covers is not a record**: not indexed, shown, relayed or counted.
- **The checkpoint goes first, then headers from the newest to the oldest (new).** The receiver knows the hash of each header before it arrives, so nothing unauthenticated is ever buffered. This replaces the cap of 64 headers between checkpoints, and lets a node keep only a log's newest checkpoint: a newcomer needs one signature per log.
- Two checkpoints of one log, neither an ancestor of the other, prove a fork. Both are kept, as the proof.

## 5. Kinds

The range gives the class, so an older build knows whose word a kind it has never seen would be **(new)**:

| `kind` | Class | Who it counts from |
|---|---|---|
| 1–63 | Contribution | Any member. It says something and changes nothing else |
| 64–95 | The author's act on their own record (64 = `withdraw`) | The `member` of the record it names |
| 96–127 | The space's act (policy, promotion, projects, `erase`, `restore`) | Whom the roster lets, at the `roster` it names |
| others | None | Nobody: kept so the chain holds, no effect |

`product.md` assigns the numbers in 1–63 and 65–127. An unknown kind is kept, relayed and shown as "written by a newer version", with no effect. **There is no class for what is a member's alone** (approvals, grants, thread mode, deletions, budget, trusted devices), and none may be added.

## 6. Epochs, reserved

v1 writes `epoch = 0` and does not read others (the header is kept, the content shown as needing a newer version). When encryption comes:

- the payload hash covers the ciphertext, so a holder without keys can check and serve it;
- **the encryption must be key-committing**: otherwise an author can make one ciphertext that opens to different content for different members, under one ID.

## 7. Rules every node applies

1. **`prev` and `seq` are exact**, `space` is this space. Otherwise the header is refused, with all that builds on it. A header of a **version this build does not know waits**, kept with what follows it: refusing it would let a store drop what the next build can read. It is kept by its hash alone, within the same 4 KiB.
2. **`roster` only moves forward in a log:** each entry names its predecessor's head or a descendant of it. A roster head not received yet leaves the entry waiting; it is not refused. So while the roster is forked, a device goes on naming its own side until an entry merges them: a header that jumps across ends its log.
3. **`after` is a claim.** A hash nobody can find never holds a record back.
4. **A removal pins a tip hash per log.** Only the pinned entry and its ancestors stay; a log it does not name keeps nothing. Removals made without knowledge of each other keep what all of them cover, until a roster entry that has them all as ancestors states the pins anew **(new: the last clause)**.
   - **Taking a power from a member who stays pins their logs too (new)**, for the space's acts alone (§5): only those up to the pins count. Otherwise a member who is no longer an admin goes on naming the old roster head and acts under it for ever: rule 2 forbids going back, not staying.
5. **A device revocation ends a log; it does not erase it.** Entries past its pin that others already hold stay, marked as disowned by their author. Otherwise a member could rewrite what others built on by "losing" a device.
   - **What a member signs about their own logs and keys never hides what they wrote** (2026-12-29, from review). Otherwise each such statement is a way to take everything back without anyone's consent, or for a thief to. So:
     - *a log delegated to two devices:* checkpoints of either count, and where they part it is a fork;
     - *a revocation's or a departure's pin that this node does not hold:* contributions stand; acts of that log do not count until it is placed. (A **removal's** pin not held does hide: that is an admin's word.)
   - **A member has one key in a space, for good** (2026-12-29; replaces three attempts at rotating it). It signs the delegations, revocations and departure of all their devices, and `MemberId` derives from it. Rotating never helped the case that matters: whoever stole the key can rotate it too, and nothing can tell which is the member's.
     - *Lost or stolen:* an admin removes the member, with pins, and admits them as a new one. What stands within the pins stays under the old name. The new member cannot withdraw it; an admin can erase it for them.
     - *An admin's:* the same, by another admin: the roster drops the old one, with pins, and lists the new. **A space whose only admin loses their key has a roster nobody can change:** what is there stays readable, and going on means a new space. So a space should have two admins early, and the client says so.
     - *Whoever holds the key can say all the member can*, their own revocations and departure included, so they can also bring back what the member had withdrawn. The removal does not undo that. What must not come back is to be erased, not only hidden.
   - **A disowned entry speaks and does not act.** Contributions past the pin stay; a `withdraw` or a space's act past it (`erase`, `restore`, a designation) counts for nothing. The same holds past a departure's own pins. Otherwise a stolen device goes on hiding and erasing after it is revoked, and someone who left goes on doing it from outside.
6. **A fork marks the log and hides nothing.** Every branch stands, marked. What ends a forked log is its member's device revocation, with a pin; a node may stop fetching it meanwhile, which is local and changes no view. A device restored from a backup forks honestly: it starts a new log under a new delegation.
7. **The author hides, another member accepts the erasure (decided with the user, 2026-12-28).** What is published stays with the space, and a mistake must still go.
   - `withdraw` is the author's, checked against `member`, not `log`, and holds whichever arrives first. The target is folded away for everyone at once: out of search, recall, triage and a newcomer's fetch. Its bytes stay where they are.
   - `erase` is the space's act (96–127), by an admin **other than the record's author**; where the author is the only admin, any other member, once the author has withdrawn it; `can_act` is not enough for either act; alone in a space, the author, **until the first admission**: that statement pins the founder's logs (`solo_pins`), and an erasure of one's own record counts only up to those pins, even if the space is later down to one member. Otherwise an offline device that still believes it is alone could erase for ever. Then the payload, its salt and the blobs only it names are dropped, and the header stays. It stands by itself, so it is also how an admin takes down what should not be there, under their name.
   - `restore` is the space's act too, by the same people: a withdrawal it names no longer hides. Where it rests on the author being the only admin, that must be so at the head it names **and at every current head** (so during a roster fork, of each side): otherwise a member whose log still names an old head could show again what is hidden. (For `erase` the named head is enough: the author asked, and bytes are gone.) A restore and an erase that do not know of each other: erased.
   - So a member who withdraws everything and leaves has hidden it until someone restores it, and destroyed nothing. If their removal pins earlier than the withdrawals, these never stood, and nothing was lost by it.
   - Erasing is cooperative: a member who kept a copy has it.
   - What remains of the review's B6: an admin's `erase` cut off by a later pin on that admin no longer stands, and some nodes have dropped the bytes. The pinning admin's node lists such erasures, to be made again under their own name.
8. **A blob is served only if it entered this space's own blob store**, by this node's publication or from this space's peers. That a hash is held elsewhere on the node counts for nothing and is never said.

A reader can therefore tell these states apart: content **here**, **not fetched yet**, **unavailable** (nobody reached has it), **withdrawn** (hidden by its author) and **erased** (by the space, naming who).

## 8. Size

A header is about 220 bytes with two entries in `after`, 33 more with a target, and at most 4 KiB. A checkpoint is about 3.5 KB, one kept per log.
