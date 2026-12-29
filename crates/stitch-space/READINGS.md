# Readings

Where the design of spaces (`docs/spaces.md` and its chapters) was ambiguous, contradicted itself, or stated a rule that cannot be computed as a pure function of the bytes held, this crate took the reading that lets less count, and listed it here for the documents' authors.

The first list (1–22, 2026-12-28) was answered in the chapters on 2026-12-29; each entry now says how it was settled. What is still open, or was found since, is at the end.

"Identity" is `docs/spaces/identity-protocol-memory.md`, "envelope" `docs/spaces/envelope.md`, "store" `docs/spaces/store-authority-airlock.md`, "product" `docs/spaces/product.md`.

## Settled

| # | The question | Settled as |
|---|---|---|
| 1 | A genesis cannot hold its own hash | **As built** (identity §1.2): `SpaceId::UNSET`, `MemberId::UNSET`, `founding { salt, name }`; the genesis is the founder's admission; the ID is `blake3(domain ‖ 0 ‖ body)` |
| 2 | What an act names was not in the header | **Changed** (envelope §2): `Header::target`. `withdraw`, `erase` and `restore` must have one and carry no payload; a contribution with one is refused. `view` takes no payloads |
| 3 | `roster` is one hash; admissions are not in the chain | **As built** (identity §1.3 step 6): one authority entry; "a member at R" is an admission under R or an ancestor; removals are judged by pins |
| 4 | `ReissuedMember`'s fields | **As built** (identity §1.2) |
| 5 | The domain of a rotation's second signature | **As built** (identity §1.2): `stitch/space-key-rotation-endorsement/1` |
| 6 | A recovery signed by "every admin", in two signature slots | **As built** (identity §1.4): only from one entry listing exactly two admins; otherwise a new space |
| 7 | A lapsed admission | **As built** (identity §1.3 step 4): `Member::active` is the protocol's; the view does not read it |
| 8 | Do a removal's pins outlive a re-admission? | **As built** (identity §1.3 step 5): no, they apply while the removal covers every candidate; a resolution replaces removals under strict ancestors |
| 9 | Two differing admissions at one head and seq | **As built** (identity §1.3 step 4): `Member::conflict`, inactive; records stand unless every candidate is removed |
| 10 | `can_act` taken and given again under one head | **As built** (identity §1.2): bounded by `demoted_pins` for heads not strictly after; back only under a later head; an admin dropped without pins keeps none |
| 11 | "A bundle active on the key chain at `authority`" | **Changed** (envelope §7 rule 5, identity §1.2–1.3): for the view a delegation holds from **any** bundle a valid rotation reached; `MemberKeyRotation` carries `pins`, past which a log the new bundle does not delegate again is disowned; a split leaves everything standing, the member inactive. The current bundle matters to the protocol only: `Member::key`, `Member::active`, `Log::current` |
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

Also changed with the chapters: a header of a version this build does not know **waits** (`Waiting::Version`) instead of being refused (envelope §7 rule 1).

## Open, or found since

23. **What "an empty payload" is on the wire** (envelope §2: the three acts "carry an empty payload"). A `PayloadRef` is a salted hash and a length; an empty payload still has a salt, or none. *Chosen:* any reference of length 0 is read as none; the writer writes `PayloadRef::EMPTY` (a zero hash). Nothing is stored or fetched for it.
24. **A version not known cannot be placed** (envelope §7 rule 1: it waits "with what follows it"). Its log and seq are in bytes this build cannot read, so it is kept by its hash alone; what follows it waits as after a missing entry (`Waiting::Gap`). A header over 4 KiB is refused whatever its version: that limit is what lets a node take a header before knowing it.
25. **Which rotation's pins bound a log** (identity §1.2: "logs delegated only by a superseded bundle"). *Chosen:* a rotation from P to N bounds a log when P delegated it and no bundle at or under N did. So over K0 → K1 → K2, a log only K0 delegated is bounded by the first rotation's pins alone, and the second need not restate them.
26. **"Disowned from the split on" is not a place in a log** (envelope §7 rule 5, identity §1.3 step 3). Nothing orders an entry against a rotation. *Chosen:* a log that only bundles past a split delegate is disowned whole; a log the split bundle (or one before it) delegated is bounded by the pins of each of the two rotations, unless delegated again under that one. **Consequence, for the authors:** nothing is hidden, but whoever holds a bundle the member rotated away from can make the member's acts stop counting: by rotating it again with no pins, or with no split at all by a `DeviceRevocation` without a pin or a `MemberDeparture`, both of which count "from any bundle a valid rotation reached". Withdrawals on those logs then no longer hide, and erasures by them no longer count (bytes already dropped). The rule "what a member signs never hides" holds; "never un-hides" does not. Bounding what a superseded bundle may still restrict (only logs it delegated itself, only up to its rotation's pins) would close most of it.
27. **A re-issue and `solo_pins`** (identity §1.3 step 4: carry-forwards "whose `source` points to an already-pinned admission do not erase `solo_pins`"). *Built:* a re-issue of anyone but the founder counts as an admission with no pins; when the admission it carries forward is held, that one is under an earlier head and the re-issue is not among the earliest, as the chapter says. When it is **not held**, the re-issue is the earliest known and the founder's solo erasures do not count until it arrives. Skipping re-issues outright would let them count unbounded meanwhile.
28. **"Every current head" while the roster is forked** (envelope §7 rule 7, of a restore). Read literally: the author must be the only admin listed by each head, so during any fork that adds an admin on one side, no plain member's restore counts.
29. **A target on kinds the chapter does not speak of** (envelope §2). Kinds outside 1–127 may carry one or not; the view ignores it. Acts in 65–95 and 100–127 may too, with no effect in this version.
30. **Pins a writer states for a forked log** (identity §1.5 step 3 leaves it to the admin). `View::pins` gives the last entry before the branches part, and leaves a log forked from its first entry out (it then keeps nothing).

## Not computable, and how it stands

- **Any "before" or "since" between a log entry and a trust statement signed under the same roster head** (an admission, a `can_act` change, a rotation, a revocation). Only pins order them; every rule above that needs an order uses pins, and where none is stated nothing past the statement counts.
- **"From the split on"** (26).
- **"Active on the wire"** is computable (`Member::active`, `Log::current`) but is not a rule of the view, by decision.
