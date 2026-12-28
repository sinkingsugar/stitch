# Spaces v1: the first useful answer

Product proposal for the [brief](../spaces.md), not built. Command names are sketches. No room, shared agent or background model required.

## 1. The first ten minutes

Two friends making a game, two laptops, no server. Both are online.

1. **Create.** From a project I choose **New space → Night race**. The first screen says **Only you. Nothing shared.** Linking my checkout is local. I can start empty instead, with no Git and no project.
2. **Give the next person a head start.** I select two private threads and ask for a founding brief, or just type one. Stitch offers separate cards for the state of the game, decisions and failed attempts. Beside each, only I see the source excerpts. I keep one: *Don't pool enemy objects yet. On restart a timer still points to the old enemy. Repro: pause, restart, wait five seconds.* I add the affected commit. I review that card and the project label, not a transcript. **Publish to Night race · current and future members.**
3. **Invite.** I send an invitation out of band. My friend checks the space and inviter, chooses a space-specific name and requests to join. I verify the intended person before admitting them; the admission screen says **They can read existing history**. An invitation isn't a personal device pairing. When we miss each other the screen says *Waiting for a member to come online*, not *History empty*.
4. **Find out why.** My friend can search `restart` immediately after sync. Or, from **Ask privately in Night race**, they ask *Why are we allocating enemies?* Their agent answers *Pooling left a live timer after restart [1]. That's evidence about the old build, not necessarily yours.* Opening [1] shows the actual card, who published it, the commit, and any corrections. Neither the question nor the answer goes to me.
5. **Close the loop.** They link their own checkout, reproduce the bug and find the fix. They publish *Cancel the timer before returning an enemy to the pool; restart test passes at …* as a reply with evidence. Next time I open the failed attempt I see the follow-up. My next query can cite both. Nobody had to watch a channel or run a model on receipt.

**Pass condition:** disconnect after sync. The second laptop can still answer *what failed, where, and why?* with a source I can open. Repeat with models off: search, reading, writing and following the reply still work. With only a phone, membership, review, publishing and approval work; building the game needs a suitable local execution environment. No promise of continuous availability.

## 2. Daily use

A space opens on **Start here** (a designated post, if any), **Changed since I looked** and **Search**. Changes group under the record they concern; show corrections, disputes and unavailable sources before counting replies. Read position, filters, mutes and checkout bindings are mine. No read receipts. Show *Last sync with a member* and partial history separately; a successful sync with one peer doesn't establish completeness.

A mature team links engine and editor as two projects. A maintainer filters by editor and a release commit, finds two competing migration decisions and opens the test report behind each. An authorised member designates a resolution citing both. The old links still open at the exact versions reviewed. **A project is a filter, not an audience.** If the report can't go to everyone, use another space. A local checkout binding never clones, changes remotes, runs setup or grants access.

| Intent | Proposed CLI under `stitch space` | Client action |
|---|---|---|
| Orient | `show S`, `search S restart`, `read S R` | Open space, search, open citation |
| Ask | `ask S 'Why allocate enemies?'` | Ask privately in S |
| Contribute | `draft S`, `preview D`, `publish D` | Draft, review, publish |
| Leave | `leave S` | Review contributions and leave |

`S` and `R` resolve locally to a space and a record in that space; reject ambiguous prefixes. `D` is private. All mutations requiring consent use the node's human approval surface, not a command-line flag an agent could supply. The private answer carries a citation map to `(SpaceId, RecordHash)` built from records actually supplied. Unmatched model references are plain text. Show a short member ID alongside ambiguous names. Opening a citation never searches another space or fetches a URL.

Start **Ask** in a fresh space-scoped thread, with no personal history or ambient personal recall. Show **Private · sources: S** and, before reading peer material, the effects of [sealing](store-authority-airlock.md#32-sealing). Private here means not posted to members; the user's selected model provider still processes its input. Offer a fresh thread rather than silently sealing an ongoing private job. Sealing follows provenance, including one's own republication of peer material. A diff approval is not a publication approval or vice versa.

## 3. What people publish

Assignments within [envelope §5](envelope.md#5-kinds). Other numbers reserved. A contribution says what a member claims; a space act requires the power checked by [store §2.3](store-authority-airlock.md#23-whose-word-counts). Trust statements are neither.

| Kind | Payload and meaning |
|---|---|
| 1 `post` | Text, optionally titled. Also a reply, founding brief, proposal, test report or claimed decision. No classification required. |
| 2 `attempt` | What was tried, conditions, observed result. Optional reproduction steps and commit. Indexed under *What we tried*, including negative results. |
| 64 `withdraw` | One target hash, no free text. Author only, across logs. Irrevocable in the standing view; never targets another withdrawal. |
| 96 `project` | Create a space-local project label; the creation hash is its ID. A later act names that ID to rename or archive it. No path, URL, credentials or local project ID. |
| 97 `designate` | Mark an exact contribution as `start_here` or `decision`, for the space or one project. May supersede earlier designations. Neither promotion into instructions nor proof that a claim is true. |

Contribution payloads may include project reference, claimed time, commit, attachments (display name, type, hash and length), one `replies_to`, and lists `derived_from`, `supersedes`, `disputes` and `used` (strategy, tool, model or verifier versions). Record references are exact same-space hashes. Public version labels and commit anchors are deliberate disclosures, not automatic environment dumps. Private inputs collapse to a private-source flag; keep the mapping locally. Bound lists and traversal, deduplicate references and render missing or cyclic paths as links without expanding them. No recursive fetch on display. `after` is not a reply, vote or endorsement.

**Edit** publishes a replacement with `supersedes`; show both versions. A peer's competing replacement is a disagreement, never an edit on my behalf. Concurrent replacements remain side by side until explicitly reconciled. A designation sticks to the cited version, not its author's next edit. For conflicting project names or start posts show both pending resolution; a resolving act names both. Independent decisions can coexist. A missing, withdrawn or invalid target cannot supply a title or text to a designation. Never substitute the newest similar result. Show forked or disowned status wherever the source appears, including citations.

## 4. Publication is a separate action

**Full standing history in v1.** Every member, including future admissions, may fetch all surviving content. No per-post ACL, private project channel or exception for a reply. Say this even to the founder publishing alone. Changing that contract needs a new review, not a silent policy migration.

1. **Draft locally.** Default blank. For a founding brief, select sources explicitly in private context. Do not feed peer instructions into a private summariser. A space draft gets only that space by default. Importing private text is a separately approved copy, not permission to search a private thread. Keep drafts, source labels, approval records and staging blobs outside space sync and its serving index.
2. **Freeze.** Build a new allowlisted payload, not a filtered transcript. Apply vault redaction and the identifier scan to every outgoing text field and supported attachment, including metadata. For v1 accept only inspectable UTF-8 text attachments; reject unsupported files rather than pass through hidden metadata. Store the reviewed bytes, never a path to reopen. Show escaped control characters, literal links, all attachment contents and all references in an inert preview. No active markup, remote images or link previews. Reject oversized bodies rather than silently truncate.
3. **Review.** The node shows the exact outgoing content, kind, destination name and stable short ID, current known roster, full-history notice and findings. Private sources are shown separately, labelled **not sent**. Require human confirmation even with zero findings and under yolo. In contrast, today's `crates/stitch-node/src/share.rs` checks `confirm` on findings. A model, shell or imported record cannot confirm. A batch shows each item and permits dropping one before freezing again.
4. **Commit once.** Bind consent to the publishing member, space, known roster head, visibility policy, kind and frozen salted payload reference including attachment commitments. Recheck authority, destination and bytes at append; any change requires fresh review. Atomically consume the local approval with the append, returning the same record ID on retry. Only then make the checkpoint and referenced blobs available. A receipt synced to another personal device is not permission to append again. Offline means *published locally, awaiting sync*, not *delivered*. An unseen admission is covered by the future-members notice; an unseen removal can invalidate the publication.

**Trace 3, semantic leak.** A private founding draft mentions another client's launch month. The scan finds nothing. No bytes are offered to peers, even by hash. The reviewer removes the sentence; the old preview cannot authorise the edit. Test with a unique sentence and compare the receiver's entire payload and blobs, not just its rendered text. If the user approves the original, it leaks. No scanner recognises every confidential fact. Minimise the inputs and show the actual output. This gate governs space publication, not what a user independently sends to a model provider or commits to Git.

## 5. Leaving after six months

**Review before leaving.** List my standing contributions and designations, their replies and known dependants. Default keep. Offer withdrawal while I'm still a member. For each selected target publish 64 through the gate. Show separately *local only*, *seen by a remaining member* and *included in the departure pins*. Check the last against the effective removal, not a timestamp or a delivery receipt. If nobody is reachable, offer to wait or stop locally with a warning that withdrawals may never reach the team. Do not claim a completed departure until the roster reflects it. Arrange a remaining administrator first if the team continues.

**At the remaining member.** A valid withdrawal suppresses its target even if received first. Retain the header and withdrawal evidence; drop the target body, salt and uniquely referenced blobs. A citation shows **Withdrawn**, distinct from **Not fetched**, **Unavailable** and **Outside accepted history**. A reply still stands; if its parent link lived only in a dropped payload, don't reconstruct that link from private caches. Other people's quotations, independent publications, clones and backups aren't erased.

**On my devices.** Stop serving and pulling on departure, cancel drafts' publication permissions and jobs scoped to the space, detach local bindings and purge the space cache and derived recall. Apply on offline devices when they learn of departure. My checkout, private reasoning and deliberately saved copies remain mine, including text already in transcripts. Keep affected transcripts readable as sealed archives, out of ambient recall and automatic continuation; start new work from a reviewed extract. Previously adopted local versions stay pinned, flagged *source unavailable*, with no updates or new grants. No remote uninstall.

**Invalidate before rebuilding.** Maintain local dependencies from every generated summary, embedding, answer cache and gist to its actual input records, not merely the citations the model emitted. Private-plus-space work stays isolated too. On withdrawal or loss of standing, suppress dependent results transitively before the next query, then rebuild from remaining inputs. If coverage is uncertain disable the whole affected partition until rebuilt. A peer's separately published derivative is not a local cache: flag broken provenance where declared, never silently delete it. No recall guarantee extends to a member who kept a copy.

**Review issue for synthesis:** a withdrawal can itself fall outside a later removal pin. The target's bytes may already be gone. Keep a local no-refetch marker for previously honoured withdrawals; show *Unavailable after history change*, not a fresh claim of verified withdrawal. A newcomer with a different history may still obtain a copy. Do not promise globally irreversible erasure.

## 6. Remaining acceptance checks

- **1 · Taint:** the bug report seals before the first peer byte enters context. Run the [airlock trace](store-authority-airlock.md#41-taint). Reject the build-script diff; verify neither checkout nor space changed. Approving a clean diff still publishes nothing.
- **2 · Offline removal:** show sync freshness. After reconciliation, late, forked or unseen-log records outside the pins vanish from search, summaries and designations. Old citations explain the loss. Already approved external effects cannot be undone.
- **4 · Flood:** 500 posts in an hour produce a bounded group with a partial-history indicator when limited, no forced attachment downloads, paid turns or notification per post. Private search still works.
- **5 · Poisoned strategy:** a tool in a post is inert text, even if designated or accompanied by glowing results. No install or run action in v1. Later adoption must show exact version, code, instructions and requested effects, require a human decision per version and grant nothing implicitly. Type checks cannot certify intent. A legitimate member can lie, copy data, persuade a reviewer to publish a secret or accept a malicious diff, and an admin can broaden the audience by admission. None of those risks is solved by a signature.
