# Readings

Where the design of spaces (`docs/spaces.md` and its chapters) was ambiguous, contradicted itself, or stated a rule that cannot be computed as a pure function of the bytes held, this crate took the reading that lets less count, and listed it here for the documents' authors.

The lists of 2026-12-28 (1–22) and 2026-12-29 (23–44) were answered in the chapters; each entry says how it was settled. **Member key rotation was dropped from v1 on 2026-12-29** (envelope §7 rule 5: a member has one key in a space, for good), which made several entries moot; they say so. What is still open, or was found since, is at the end.

"Identity" is `docs/spaces/identity-protocol-memory.md`, "envelope" `docs/spaces/envelope.md`, "store" `docs/spaces/store-authority-airlock.md`, "product" `docs/spaces/product.md`.

## Settled

| # | The question | Settled as |
|---|---|---|
| 1 | A genesis cannot hold its own hash | **As built** (identity §1.2): `SpaceId::UNSET`, `MemberId::UNSET`, `founding { salt, name }`; the genesis is the founder's admission; the ID is `blake3(domain ‖ 0 ‖ body)` |
| 2 | What an act names was not in the header | **Changed** (envelope §2): `Header::target`. `withdraw`, `erase` and `restore` must have one and carry no payload; a contribution with one is refused. `view` takes no payloads |
| 3 | `roster` is one hash; admissions are not in the chain | **As built** (identity §1.3 step 6): one authority entry; "a member at R" is an admission under R or an ancestor; removals are judged by pins |
| 4 | `ReissuedMember`'s fields | **As built** (identity §1.2) |
| 5 | The domain of a rotation's second signature | **Moot**: no rotation in v1 |
| 6 | A recovery signed by "every admin", in two signature slots | **As built** (identity §1.4): only from one entry listing exactly two admins; otherwise a new space |
| 7 | A lapsed admission | **As built** (identity §1.3 step 4): `Member::active` is the protocol's; the view does not read it |
| 8 | Do a removal's pins outlive a re-admission? | **As built** (identity §1.3 step 5): no, they apply while the removal covers every candidate; a resolution replaces removals under strict ancestors |
| 9 | Two differing admissions at one head and seq | **As built** (identity §1.3 step 4): `Member::conflict`, inactive; records stand unless every candidate is removed |
| 10 | `can_act` taken and given again under one head | **As built** (identity §1.2): bounded by `demoted_pins` for heads not strictly after; back only under a later head; an admin dropped without pins keeps none |
| 11 | "A bundle active on the key chain at `authority`" | **Moot**: a member has one key; it signs their delegations, revocations and departure, and an admin is listed with it |
| 12 | A delegation "before any removal"; two delegations of one log | **Changed** (envelope §7 rule 5, identity §1.2): not judged by time; `seq` and `authority` are gone from `DeviceDelegation`; two devices both hold, and where they part it is a fork |
| 13 | Only headers under a checkpoint held are read | **As built** |
| 14 | A pin whose header is not held | **Changed** (envelope §7 rule 5, store §2.2): only a removal's hides (`Waiting::Pin`). For the member's own (a revocation, a departure, a rotation) contributions stand and the log's acts are `ActMark::Unplaced` until it is held |
| 15 | Removal before roster | **As built** |
| 16 | Fork marks on what stands | **As built** |
| 17 | Limits are on the statements | **As built** |
| 18 | `erase`/`restore`: an admin, or `can_act`? | **As built** (envelope §7 rule 7, identity §1.2): an admin; `can_act` is for `project`, `designate` and 100–127 |
| 19 | The sole-admin exception | **As built for `erase`** (the author must have withdrawn; the named head is enough). **Changed for `restore`** (envelope §7 rule 7): the author must be the only admin at the head named **and at every current head** |
| 20 | "The earliest non-founder admission(s)" | **As built** (identity §1.3 step 4): those under a head with no other under a strict ancestor, each on its own. See 27 for re-issues |
| 21 | Unknown kinds and other epochs | **As built** |
| 22 | An erasure cut off by a later pin | **As built** (spaces §8.3) |
| 23 | What "an empty payload" is | **Settled** (envelope §2): length 0 and a zero hash, `PayloadRef::EMPTY`; any other reference on the three acts is refused |
| 24 | A version not known cannot be placed | **As built** (envelope §7 rule 1): kept by its hash alone, within 4 KiB; what follows waits |
| 25 | Which rotation's pins bound a log | **Moot**: no rotation in v1 |
| 26 | An old key could un-hide | **Moot**: no rotation, so no old key. What the chapter now says instead: whoever holds the member's key can say all the member can, their revocations and departure included, and so bring back what was withdrawn; what must not come back is to be erased |
| 27 | A re-issue and `solo_pins` | **As built** |
| 28 | "Every current head" during a roster fork | **As built** (envelope §7 rule 7): of each side |
| 29 | A target on other kinds | **As built** (envelope §2): ignored on a kind of no class |
| 30 | Pins a writer states for a forked log | **As built**: `View::pins` |
| 31–34 | The old-key rules against identity §1.2–1.3, who can dispute a key, claimants, a rotation's pins against revocations | **Moot**: no rotation in v1. `View::own_pins` stays, for a departure |
| 35 | An admin's replaced bundle still signs as an admin | **Gone**: an authority entry is valid only if each admin is listed with the one key their ID derives from |
| 36 | A checkpoint per device of a log | **Built**: `trust::Log::signer` says which device of a log signed a checkpoint; the store keeps, for each device of a log, the checkpoints of its tips |
| 37 | A statement's hash cannot depend on its kind's signing domain | **As built** (identity §1.2): `derive_key("stitch space statement 1", kind ‖ body)`; `SpaceId` is that hash of the genesis (kind 1 and its body: the founder's bundle is in the body, who signed is not in the hash) |
| 38 | What an unknown version of a known kind is | **As built** |
| 39 | A statement this build cannot read cannot be checked | **Changed** (envelope §1, identity §1.2): the signer's key ID is beside the kind, outside the body; every kind signs `kind ‖ signer ‖ body` under `stitch/space-statement/1` (a second signature under `stitch/space-statement-endorsement/1`). One of a kind not known is carried when someone of the space signed it, counted against them, and refused otherwise |
| 40 | What a payload holds has no encoding | **As built** (product §3): `content::Post` |
| 41 | A capped log shows nothing new until its chain is whole | **Accepted as built** (store §1.3) |
| 42 | The bounds on statements that wait or cannot be read | **Changed** (store §1.3): every bound is its signer's. 256 statements for a plain member, 16,384 for one who is or was an admin; no bound on the whole. `Caps::pending_statements` and `newer_statements` are now per signer, within that |
| 43 | "Unavailable" is not the store's to know | **As built** |
| 44 | What is offered and kept of what a removal cut off | **Changed** (store §1.3): not offered, kept 30 days, then dropped (`Store::purge`), but see 48 |

Also changed with the chapters: a header of a version this build does not know **waits** (`Waiting::Version`) instead of being refused (envelope §7 rule 1); a **statement** of a kind, or of a version of a kind, this build does not know is carried with no effect and listed (`SpaceRoster::newer`), instead of making what holds it undecodable (envelope §1).

## Open, or found since

45. **One body, several signers** (identity §1.2: the hash is of the kind and the body; the signer is outside). So a statement by its hash can carry signatures of different signers. *Built:* signatures are kept and bounded per (statement, signer), four each, and a signature by someone who is not whom the kind needs is not kept at all: otherwise a member re-signing an admin's removal under their own name would fill the places of that statement and keep the admin's signature out. An authority entry several admins signed is valid by the least such key; an admission or a removal several admins signed counts once for each.
46. **Who enforces 256** (identity §1.3 step 1 puts the per-member bounds in `evaluate`). A pure function of a set cannot say which of a member's statements are "further"; and were it to refuse a set in which a plain member has more than 256, an admin with thousands who is then demoted would make the space unreadable. *Built:* `evaluate` refuses only a set in which one key signed more than 16,384 (`Limits::per_signer`); the store keeps the plain bound, at ingest, first come first kept, and nothing past it is even verified. "Admin" for the bound is anyone a roster head held lists as one (so a demoted admin keeps what they have and takes no more past 256... of what is new). `Limits::statements` and `bytes` are now a page's (HANDSHAKE), and unbounded for a node's own.
47. **What nobody of the space signed is not kept, so order matters for what is kept** (not for what a set means). A statement that arrives before the admission of its signer (or a re-issue batch before the entry naming it) is dropped and must be offered again; within one batch any order works. A reconciliation by hash offers it again by itself, since it is not held.
48. **What a removal cut off cannot all be withheld or dropped** (store §1.3, reading 44). A checkpoint signs a log's tip, and the pin is below it: the headers between are the only proof of the pinned entry, for a newcomer and for this node's own index when it is made again. *Built:* of what is cut off, payloads are never handed over and are dropped after 30 days with the blobs only they named; headers are handed over only as the links from a checkpoint down to an entry within the pins, and those are kept; a log of which nothing stays is not offered and is dropped whole, and its checkpoints are refused from then on. To withhold the links too, the remover (or anyone) would have to be able to vouch for the pinned tip, which only its device's signature does. The 30 days run from the first `purge` that finds the entries cut off: the store has no clock, and is not told when a removal arrived.
49. **The total can be passed** (store §1.3: when full, "the members who hold the most are stopped first, never one below an equal share"). Nothing held is thrown out to make room, so a member below an equal share is still taken when the total is full: what is kept can pass it, by less than as much again. An equal share is the total over the members the roster has, removed ones too.
50. **"Always taken" needs something to give way** (store §1.3, identity §1.3 step 1). A departure, and the delegation of a log a removal pins, displace another statement of that member (the greatest hash that is neither); two nodes may displace different ones. A member whose 256 are all departures and pinned delegations has no room left for one more.
51. **Names.** The chapter's `MemberAdmission.bundle` and `ReissuedMember.bundle` are `initial_bundle` here: the bytes are the same.

52. **Person or machine, and what an older build makes of a kind it does not know** (docs/spaces.md §6a). *Built:* `Admission` (and `ReissuedMember`) carry `kind: u8` (0 a person, 1 a node of the space) and `roles: u32` (bit 0 storage, bit 1 compute), as numbers so that a later kind or role decodes. **The kind is in the member's ID**: `MemberId` is derived from the space, the key and, for anything but a person, the kind, so "a machine is never an admin" needs no look at the admissions (an authority entry lists `(MemberId, KeyBundle)`, valid only when the ID is the one that bundle makes as a person), and one key is a different member as a person and as a machine. A machine's `can_act` is read as false; it never erases or restores, by any path; its admission is not one that ends the founder's time alone; its contributions and its withdrawals of them count. A kind this build does not know is a machine with no role (`MemberKind::Unknown`): no power, not synced content, no end of the founder's time alone; role bits not known are ignored. A later build that reads such a kind otherwise will show a space differently from this one, which `SpaceRoster::newer` does not say (the admission's own kind is known): a client should say it when a member's kind is `Unknown`. A machine's statements are bounded as a plain member's (256).

53. **What nobody reached has stays wanted** (envelope §7: "unavailable"). `Store::plan` names a payload again until it comes, whoever was asked: which peers were asked, and when to ask again, is the caller's. A peer may lack what it shows: it declined the bytes of what was withdrawn, and a restore came since.

54. **A bound on `seq`** (envelope §2: `seq: u64`; from review, 2026-12-29). *Built:* a header whose `seq` is past 2^62 (`envelope::MAX_SEQ`) is no header of this version: `Header::decode` refuses it (`HeaderError::Decode`, "seq past the bound"), so the view, the engine and the store refuse it alike, as malformed. A store keeps a seq as a signed 64-bit number, and no log has that many entries. Below the bound a seq is still only its header's word: `prev` and `seq` are exact (envelope §7 rule 1), so a header whose seq is not its predecessor's plus one is refused (`Refused::Link`) at the cost of one entry; nothing counts over the seqs between two entries (the engine pages over the rows it holds). For the envelope's author: say the bound in §2.

55. **Which checkpoints make another needless** (envelope §4: "a node keeps only a log's newest checkpoint"). *Built:* per device of a log, a checkpoint is dropped only when another of that device, held against its head's header (that log, that seq and roster), reaches its head by `prev` **within the log**; a checkpoint whose head is held and is not its header's is refused (and dropped when found), since it covers nothing in the view; one whose head is not held yet is kept, whatever it says. Files are named by the checkpoint's own hash (signature included).

56. **An act's own payload** (product: a designation or a project that says why). *Built:* `Store::draft_act_with` / `write_act_with` write a space's act with a target and a payload; a standing act's payload is wanted, planned and fetched as a contribution's (`Store::payload_of` reads it), and is not searched. `withdraw`, `erase` and `restore` carry none (envelope §2).

57. **What the directory is trusted for** (store §1.2: "not writable by a sandboxed shell", which does not hold on every platform yet; from review). *Built:* everything in the directory but the index authenticates itself when read, so whoever writes the files can delete, withhold and put back old copies (the payload of a record erased since, if they kept it), and cannot make anything count as signed by a key they lack. The signature checks remembered across openings are each keyed with a secret of the node's, given at opening and held outside the directory (`Local::secret`, `Store::open_with`); without one nothing is remembered and every opening verifies again (about 0.3 ms a signature). The index itself is the store's own judgement, kept: a node that cannot keep others from writing the directory gives it a place of its own (`Local::index`); inside the directory it is believed as it is (`Store::audit` holds it against the files). For the store chapter's author: say where the index and the secret live on a platform without masking.

58. **A marker instead of a scan** (store §1.2: "index.sqlite: derived"). *Built:* content files (payloads, blobs) are found again after a crash through a marker file, `dirty`, put before the first of them is written or scheduled to go and taken away only when the store is closed in order (the index forced to disk first): a commit is not forced by itself, so after a power failure the index may be a batch behind files that were. An opening that finds the marker looks at every payload and blob name (not at their bytes, but for those the index does not know). So a node that was killed pays that look once, in proportion to the number of files.

## Not computable, and how it stands

- **Any "before" or "since" between a log entry and a trust statement signed under the same roster head** (an admission, a `can_act` change, a revocation). Only pins order them; every rule that needs an order uses pins, and where none is stated nothing past the statement counts.
- **"Active on the wire"** is computable (`Member::active`) but is not a rule of the view, by decision.
