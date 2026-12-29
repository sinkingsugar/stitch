# Readings

Where the design of spaces (`docs/spaces.md` and its chapters) was ambiguous, contradicted itself, or stated a rule that cannot be computed as a pure function of the bytes held, this crate took the reading that lets less count, and listed it here for the documents' authors.

The lists of 2026-12-28 (1–22) and 2026-12-29 (23–36) were answered in the chapters; each entry says how it was settled. **Member key rotation was dropped from v1 on 2026-12-29** (envelope §7 rule 5: a member has one key in a space, for good), which made several entries moot; they say so. What is still open, or was found since, is at the end.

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

Also changed with the chapters: a header of a version this build does not know **waits** (`Waiting::Version`) instead of being refused (envelope §7 rule 1); a **statement** of a kind, or of a version of a kind, this build does not know is carried with no effect and listed (`SpaceRoster::newer`), instead of making what holds it undecodable (envelope §1).

## Open, or found since

37. **A statement's hash cannot depend on its kind's signing domain** (identity §1.2: `blake3(domain ‖ 0x00 ‖ body)`). A build that does not know a kind does not know its domain, and would name the statement differently from one that does; reconciling statements by hash between the two would never settle. *Chosen:* `blake3::derive_key("stitch space statement 1", kind as two little-endian bytes ‖ body)`: by the number on the wire. Signatures stay under each kind's own domain. `SpaceId` is this hash of the genesis.
38. **What "an unknown version of a known kind" is.** Every body starts with `version: u32`; one whose first field is not 1 is carried and listed like an unknown kind, whatever follows. A body of version 1 that does not decode is malformed (`rejected`).
39. **A statement this build cannot read cannot be checked either** (envelope §1: "kept within a small bound"): not its space, not its signer. Any member's node can hand over any number of them. The view gives them no effect; the bound on how many are kept is the store's (`Store::ingest`), and past it they are dropped, which a later build may regret. The chapter's warning stands: an unread restriction shows more.

## Not computable, and how it stands

- **Any "before" or "since" between a log entry and a trust statement signed under the same roster head** (an admission, a `can_act` change, a revocation). Only pins order them; every rule that needs an order uses pins, and where none is stated nothing past the statement counts.
- **"Active on the wire"** is computable (`Member::active`) but is not a rule of the view, by decision.
