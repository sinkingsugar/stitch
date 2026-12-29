# Readings

Where the design of spaces (`docs/spaces.md` and its chapters) was ambiguous, contradicted itself, or stated a rule that cannot be computed as a pure function of the bytes held, this crate took the reading that lets less count, and listed it here for the documents' authors.

The lists of 2026-12-28 (1–22) and 2026-12-29 (23–30) were answered in the chapters; each entry says how it was settled. What is still open, or was found since, is at the end.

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
| 11 | "A bundle active on the key chain at `authority`" | **Changed** (envelope §7 rule 5), and tightened by 26: for the view a delegation binds from **any** bundle a valid rotation reached, a replaced one's up to its rotation's `pins`; a disputed key leaves everything standing, the member inactive. The current bundle matters to the protocol only: `Member::key`, `Member::active`, `Log::current` |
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
| 25 | Which rotation's pins bound a log | **Accepted, then restated by 26**: the rotation that replaced the bundle that delegated the device |
| 26 | An old key could un-hide | **Changed** (envelope §7 rule 5): a key rotated away has had its last word. Its revocations are not read; its departure is none; its delegations bind a device up to its rotation's pins and no further, even on a log the new key delegates too (ownership is through a device: `trust::Hold`). A key that ends twice (two successors, or a successor and a departure) is disputed: the member inactive, and past the pins of what ended it entries are disowned, **withdrawals still counting** (`Marks::disputed`) |
| 27 | A re-issue and `solo_pins` | **As built** |
| 28 | "Every current head" during a roster fork | **As built** (envelope §7 rule 7): of each side |
| 29 | A target on other kinds | **As built** (envelope §2): ignored on a kind of no class |
| 30 | Pins a writer states for a forked log | **As built**: `View::pins` |

Also changed with the chapters: a header of a version this build does not know **waits** (`Waiting::Version`) instead of being refused (envelope §7 rule 1).

## Open, or found since

31. **Identity §1.2–1.3 still says the old rule.** `DeviceRevocation` and `MemberDeparture` "accepted from any bundle a valid rotation reached", a delegation by any such bundle "stays valid for `view`" without bound, and entries "delegated past a split" plainly disowned. Envelope §7 rule 5 governs here: revocations and a departure are read from the current bundle alone, a replaced bundle's delegation holds up to its rotation's pins, and under a disputed key withdrawals still count.
32. **Who can dispute a key** (envelope §7 rule 5: "a rotation and a departure"). Any bundle the member ever replaced can: a departure signed by it now makes it a key that ended twice, the chain stops there, and every later bundle becomes a claimant. So whoever holds any old bundle can make the member inactive and stop their space's acts past that old rotation's pins: erasures made since no longer count (bytes some nodes dropped), designations too. Nothing hidden is shown; that is what the chapter chose, and "a member key that may be stolen is not rotated" is its answer. *Built as written.* A departure counts for this whether or not the roster head it names is held (waiting for it would make the dispute appear late, not differently).
33. **Under a disputed key**, the disputed bundle's own delegations and its claimants' hold the whole log (bounded by the dispute's pins, not by a rotation's); revocations and departures by the disputed bundle or by a claimant are not read. A removal by an admin is the only way out, as the chapter says.
34. **A rotation's pins replace its old key's revocations** (envelope §7 rule 5: "the rotation carries them"). If the pins reach past what a revocation had disowned, the revoked device's entries are owned again. The view cannot check it (the revocation is not read any more); the writer must not do it: `View::own_pins` stops at the first disowned entry, and is what `Signer::rotation` and `departure` are to be given.
35. **An admin's replaced bundle still signs as an admin** under every roster head that lists it (identity §1.2: "a matching `SpaceAuthority` updates their listed bundle"). "No further say" is a rule of the member's own logs and keys; the authority chain reads the bundle a head lists, whatever the key chain says since. An admin who rotates must publish that entry, and until then the old bundle admits and removes.
36. **A store must keep a checkpoint per device of a log, not the newest of the log** (envelope §4 says one is kept per log; rule 5 now makes ownership "through a device"). If only a checkpoint by a replaced key's device is held over entries the member's own device wrote, those entries are disowned in that node's view until the member's device's checkpoint arrives. Nothing is hidden and it converges; it matters for what the store keeps and what `LogSummary` carries.

## Not computable, and how it stands

- **Any "before" or "since" between a log entry and a trust statement signed under the same roster head** (an admission, a `can_act` change, a rotation, a revocation). Only pins order them; every rule above that needs an order uses pins, and where none is stated nothing past the statement counts.
- **Which of two successors of a key is the member's.** Not decided: the key is disputed (26).
- **"Active on the wire"** is computable (`Member::active`, `Log::current`) but is not a rule of the view, by decision.
