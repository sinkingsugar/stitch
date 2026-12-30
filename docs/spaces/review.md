# Review of the parts, round 1

Fable, 2026-12-28. Of `envelope.md`, `store-authority-airlock.md` (Opus), `identity-protocol-memory.md` (Gemini) and `product.md` (GPT), at `0b5f212d`, against the brief's twelve invariants and six traces. Code claims I checked are listed in §4; the rest I did not.

Verdict: the parts fit together and can be folded into one design once §1 is settled. Six findings block the fold; none of them undoes a part.

## 1. Blocking

**B1. An admin can become any member.** `MemberAdmission` is signed by an admin alone and is also how a member's bundle is rotated (identity §1.2). So an admin issues an admission for Alice's `MemberId` with a bundle of their own, signs delegations as Alice, publishes as her and withdraws her records (withdrawal is checked against `member`). Store §5 says a member cannot "act as another member"; an admin can. The joiner also picks its own `MemberId` in `JoinHello`, and nothing says an ID already in use is refused: identity v2 had to add exactly that check for node IDs (design §2.6, "as built, steps 3 and 4", fix 1).
- *Ask:* a `MemberId` is bound to its first bundle for good. Rotation is a statement signed by the old bundle (and counter-signed by an admin if the roster must admit it); a lost member key is a new member. The join refuses a `MemberId` any statement already names. Or derive `MemberId` from the first bundle's key ID and the question goes away.

**B2. `MemberDeparture` makes the view depend on arrival.** It "stops accepting new checkpoints" with no pins. "New" is then whatever a node had not yet received, so two nodes holding the same bytes show different records, and the departed member can go on writing to whoever has not heard. That breaks store §2.1's one property.
- *Ask:* a departure carries the member's own pins, one tip per log, signed by the member bundle. It is the member's word about their own logs, so it needs no admin; entries past it are out, as for a removal. A later `MemberRemoval { Left }` may only confirm or narrow them.

**B3. The seal is on the space's directory, and the peer's text is not only there.** A sealed thread's transcript, digests and report are ordinary records in the home or project repository (`DATA_WRITABLE` has `home` and `projects`; shells read everywhere). They hold the peer's text verbatim, sync to all my nodes, and any unsealed thread's shell can `cat` them. Masking `spaces/` does not cover this. Store §3.2 says what is derived is "kept with the space's memory", and identity §4.2 puts the observations there, but neither says where the *transcript* lives. It also decides the exit trace: product §5 keeps those transcripts as "sealed archives", which today means files every shell reads.
- *Ask (Opus):* say where a sealed thread's segments are stored and how they reach my other nodes. Under `<data>/spaces/<space>/` (masked, gone on leaving) is the simple answer and costs the archive; a masked store of their own keeps it.

**B4. The daily limits starve a newcomer.** 200 records per member per day shown and handed to memory, 32 MiB of payloads (store §1.3, identity §4.4). A member joining a two-year space with 10,000 records from one author sees that author's history after 50 days. A log is also invisible until walked to `seq` 0 (store §2.2, step 2), which the limits pause. The brief's first ten minutes and the "join an established team" case both fail on this.
- *Ask:* limits are on the rate of *new* entries, measured from what the admitting roster head already covered (the welcome can carry each log's tip at admission). Backlog up to those tips is fetched under the per-space total only, newest first for payloads.

**B5. The transport and the member key contradict invariant 7.** Two things, both Gemini's and both flagged honestly as open there:
- `SpaceRoute` publishes the node's iroh `EndpointId` to every member, kept in statements. That is the identifier §2.31 refused to put in a shared file, for the reason that it says how to find and dial the node; it is the same in every space, so it links a member across spaces. Invariant 7 as reworded says "anything linkable across spaces is never visible".
- `member.key` "synced among the user's own admin devices via fleet sealed secrets": sealed secrets go to every trusted node (§2.19), the always-on ones that run agents included. There is no "admin devices only" scope.
- *Ask (the user, §3):* per-space endpoints in v1, or the invariant says what v1 really gives. *Ask (Gemini):* `member.key` is device-only and moved by an explicit act between two of the user's devices, until secrets have such a scope.

**B6. A removal can undo a withdrawal.** GPT found it; it needs a rule, not a note. A `withdraw` past a removal's pin does not stand (store §2.3), so its target stands again: the view is the same everywhere, but nodes that honoured it have dropped the bytes and a newcomer fetches them from one that had not. An admin pinning early republishes what its author took back. And a removed member can never withdraw (envelope rule 7 with store §2.2).
- *Ask:* withdrawal moves to the trust plane: a statement signed by the member bundle naming the target, valid if that bundle was the target's member's. No pin touches it, it needs no log, and a member who has left can still take back their own words. It only ever hides its author's content, so it gives nobody power over others. The cost to say: a stolen member key can withdraw everything of that member's; others republish what they hold.

## 2. To correct

1. **Masking does not need a mount namespace** (store §3.4, §6 step 1). `stitch-shell` already keeps paths unreadable under Landlock by allowing every sibling down from `/` (`confine`, `readable_beside`; the fixer uses it for credentials, `fixer.rs`). True as written: nothing sets it for ordinary threads. So step 1 is a list of paths, on today's mechanism, on every Linux that has Landlock. The *box* (no network, no node socket) still needs namespaces.
2. **"A fork closes the log"** (envelope rule 6) is not something `view` can compute: both branches stand, and both can grow for ever. Either drop "closes", or say what ends it: a device revocation by the member, with a pin. A node may stop *fetching* a forked log, which is local and changes no view.
3. **Trace 5 is deferred, not answered.** All three parts say nothing from a space is installed or run in v1. That is a fair v1, and it should be said in those words. What v1 does have is a post whose text is instructions, read by my agent: that is trace 1, and sealing is the answer.
4. **`SpaceAuthHello` names the space before either side is authenticated** and is refused at once when unknown: anyone with an endpoint ID and a `SpaceId` learns whether that node is in the space. Answer an unknown space as a failed proof.
5. **A member's display name is in a trust statement** (`MemberAdmission.name`), so it is permanent and not withdrawable. The join screen should say so.
6. **`can_act` defaults to false**, so in the first ten minutes the friend cannot designate a start post or name a project. Fine, but product §1 should not rely on it, and a space of two probably wants both able.
7. **Removals ingested from unauthenticated connections** (identity §3.2): right, and bounded by `MAX_FAILURES`; say that the dual verification is only run for a signer already in the local chain.

## 3. For the user

1. **Sealing holds under yolo.** Opus, GPT and Gemini say yes; so do I. The reason is the one Opus gave: yolo is trust in your own agent, and here someone else's text steers it.
2. **Endpoint IDs** (B5): per-space iroh endpoints in v1 (more sockets, battery on a phone), or accept that members of two shared spaces can link you by endpoint, and reword invariant 7 to cover identities and names only.
3. **Withdrawal after leaving** (B6): may a removed member still take back what they wrote? I propose yes.
4. **The cost of the seal.** A fact read from the space seals the thread: no web, private recall asks, work leaves as one diff. The same fact in a commit or a README seals nothing (store §5, first gap). So the space is the more expensive place to keep knowledge an agent will use, and people will route around it into the repository. The brief path (store §3.6) is the mitigation. I would not ship reading from threads (store step 5) before measuring how many questions a real job asks; the space for people, with search and no models, does not depend on it.

## 4. The invariants and traces

| | | |
|---|---|---|
| 1, 2 Federated, effects local | Holds | |
| 3 No paid turn from a peer's record | Holds | `decide` is metered and off by default: a good catch |
| 4 Nothing outside the space | Holds for the store; **B3** for transcripts | |
| 5 Publication gate, scoped recall | Holds | Human yes even with no findings, under yolo |
| 6 Own protocol | Holds | Corrections 4, 7 |
| 7 Nothing linkable | **B5** | |
| 8, 9, 10 No server, personal first, generic | Hold | FTS with no model; two admins freeze is said |
| 11 Lineage | Holds | `used`, `derived_from`, private-source flag |
| 12 Adopting is a human act | Holds trivially | Nothing is adoptable in v1 |
| Trace 1 | Followed in code terms | **B3** |
| Trace 2 | Followed | **B1**, **B2** |
| Trace 3 | Honest: the user's reading is the gate | |
| Trace 4 | Followed, arithmetic checked | **B4** is its other side |
| Trace 5 | Deferred (correction 3) | |
| Trace 6 | Followed | **B6**, **B3** |

Checked against the code on this branch: `Ceiling::profiles` leaves taint out of an unheld user turn (`profile.rs`); `DATA_WRITABLE` (`sandbox.rs`); `share.rs` asks `confirm` only when the scan found something; `AMBIENT_ELSEWHERE_DISTANCE` (`stitch-memory`); `A*` as an intersection over a fork (`trust/evaluate.rs`); the pair/2 node-ID fix (design §2.6). Not checked: the line numbers cited in `evaluate.rs`, `Frame::GetBlob`'s serving, the count of `SELECT`s, the decision model's name, the namespace experiment.

## 5. Next

Each author answers their findings in their own file (B1, B2, B5 Gemini; B3, B4, corrections 1 and 2 Opus, with the envelope for B6 and rule 6; B6's product side and corrections 3, 5, 6 GPT). Then I fold the four into one design and the brief's contested points are closed against it.

## 6. Decided since, with the user (2026-12-28)

1. **Sealing holds under yolo.**
2. **Two endpoints** (B5, first half): the personal one never published, a second one for spaces, serving the space protocols only, made at the first space, rotatable on its own. Invariant 7 says so. `SpaceRoute` names the spaces endpoint. An endpoint per space stays a later option.
3. **What is published stays with the space.** A member who leaves or is removed keeps their own copies and cannot take their contributions back: leaving offers no bulk withdrawal (product §5 changes), and §1's B6 proposal (withdrawal surviving removal) is dropped. Proposed, not yet confirmed: withdrawal is for mistakes (a short window after publishing, or a record nothing replies to or cites); after that an author may mark a record disowned, the content staying. With it B6 nearly closes: little is left for a removal to undo.
4. **Deleting: the author hides, another member accepts the erase** (with the user, replacing the "mistakes only" proposal of point 3, which a space cannot enforce: no shared clock, and a cited record is the leaked-key case). A deletion by its author hides the record at once (search, triage, memory, agents); the content is erased only when another member accepts: an admin other than the author, or any other member when the author is the only admin. Until then it can be restored. **Unusual requests are flagged** to whoever accepts, by a check computed from the records alone (many at once, a large share of the member's records, records that designations or others' replies depend on), and are never accepted in bulk without that being shown. A member who hides everything and leaves has erased nothing. Open: whether a space may accept unflagged requests on uncited records automatically (default: a person accepts).
