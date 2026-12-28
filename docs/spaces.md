# Spaces: collaboration between users (brief for a design competition)

Status: **brief, not a design.** Written 2026-12-28 from a room of four models with the user. Decided there, with the user: the direction (below), and the order: **a space first, a room of several people and their agents second.** Nothing here is built. What is *fixed* is what every entry must hold to; what is *contested* is what entries compete on, and the options listed there are what the room raised, not answers. Pointer in `docs/design.md` §4, question 3.

---

## 1. Why, and what there is to build on

Stitch is one user's: every node holds only its user's records, and trust is "the user's own devices" (design §2.6). The one thing that crosses between users today is a thread shared as a file (§2.31): a copy, foreign and untrusted, tying nothing together afterwards.

The aim: each person keeps a personal Stitch (private memory, skills, machines, keys, budget) and also works with others in a common place with a common memory, where everyone's agents read what the others published. Not chat with bots in it: nobody should have to read everything, an agent reads the space and tells its user what concerns them. Later, the space is also where ways of working (skills, tools, instructions, workflows) are forked, compared on evidence and inherited: §7.

What exists and seems to fit (entries should check each against the code, not take this list on trust):

| Exists | Where | Use |
|---|---|---|
| Record sync per repository, union merge, blobs by hash | §2.6 | A space as a repository of records that members' nodes replicate |
| Peer identity v2: a pinned genesis, an ordered authority chain, signed admissions, signed revocations that win over replays, dual signatures | §2.6 | The machinery for a space's roster, with members instead of nodes |
| The share key, and a signed archive | §2.31 | The seed of an identity that is not the node's network identity |
| Redaction (`Vault::redact`) and the leak scan with a preview | §2.19, §2.31 | The egress half of a publication gate, for **identifiers only**: secret values, home paths, private addresses, hostnames, node names, emails. It does not read meaning ("another client's launch slipped to March" passes), so it is not an answer to trace 3 |
| Capability profiles, taint, fenced payloads | §2.3, docs/events.md | What a turn started by someone else's data may do |
| Digests, artefacts, scopes, scoped `recall`, `read_thread` | §2.25, §2.27 | Reading a space; each node embeds shared text itself (no shared vectors, no encoder compatibility between users) |
| Rooms | §2.27, rooms.md | The later milestone; today one host runs the round (one writer) |
| `decide`, local models, Otter filters | §2.29, §2.36, docs/events.md | Triage that costs nothing before a paid turn |
| Otter effect inference | §2.2, §2.17 | Knowing what a shared tool may do before anyone runs it |

What does not fit, and is the work:

- **The store has no boundary between repositories.** Every repository goes into one index, and the lookups that decide authority resolve by target alone, whatever repository the record came from: `Index::deleted_threads` (any `deletion` by the user, which `delete::honour` then purges from every root after a sync), `Index::current_user_value` (read-only mode, grants), and record IDs are one primary key (`INSERT OR IGNORE`: whoever is indexed first holds the ID). Were a space simply one more repository there, a forged record naming a private thread's ID would delete that thread on all of its owner's nodes. A protocol of its own does not help: the harm is after the sync. This holds for anything that ever syncs someone else's records, competition or not.
- **Memory is one fold.** A node folds the `memory` records of every repository into one graph, `sleep` turns quiet clusters into gists in the home workspace, and unasked recall draws on all of it (§2.9, `memory.rs`). With a space's records in that fold, a peer's text surfaces unasked in a private thread and private memories while drafting for a space (traces 1 and 3), a flood degrades the personal graph (trace 4), and a gist made of both cannot be taken apart (trace 6). `memory` records themselves carry personal feedback and assume one encoder.
- **Records name devices.** A thread's ID holds the name of the node it started on, and every record carries `author.node`: a "derived from" link to a private thread tells a device's name and that the thread exists (against §3.7, and in tension with §3.11).
- **`Author::user` is a claim written in a record**, and read-only mode, app grants, thread deletion and schedules hang on it. Identity v2 names per-record authorship signatures a non-goal. In a repository several users write, that reverses.
- **Union merge has no authority.** Among one user's devices any device may write anything; among users, each kind of record needs a rule for whose word counts.
- **A signature says who, not when.** A removed member can backdate.
- **Sandboxed shells read everywhere** (§2.3). A thread holding a peer's text and a shell can read what is private and put it where it will later leave.
- **A room has one writer.** Two people typing is the normal case of the second milestone.

## 2. Words

- **Member:** a person in a space, with their devices. Their devices are their own business.
- **Space:** a set of members and the records they share. **Not a project:** a space holds zero or more projects (a company, two friends and a game, one problem for a month). A project joined to a space keeps each member's own checkout, configuration, credentials and private threads.
- **Publish:** to put a deliberately made object into a space. Never access to the conversation that produced it.
- **Adopt:** to take something from a space (a skill, a tool, instructions) into one's own agent.

## 3. Fixed: what every entry holds to

1. **Nodes are federated, never shared.** A member's node stays theirs; a space is replicated by each member's nodes.
2. **Only records cross between users; effects stay local.** Nobody's agent runs anything on another member's machine, with another member's keys, budget or approvals.
3. **No record a peer wrote starts a paid model turn.** Records sync silently; what spends is the member's own decision or their own local triage. Inference is pulled, never pushed.
4. **A space's records affect nothing outside that space, and the store enforces it**, not the protocol or the prompt. What is the user's alone is never read from a space: approvals, grants, thread mode, deletions, budget, trust of devices. Memory too: a space's text is observed by each member's own node into memory kept apart per space (no gist across the boundary, no unasked recall across it), and `memory` records do not sync between users.
5. **Private content leaves only through a publication gate** the member sees, built on §2.31's redaction and leak scan. A thread working in a space recalls that space by default; private memory enters by promotion, as a copy.
6. **Space sync is a protocol of its own**, apart from `stitch/node/*`: it carries that space's reconciliation and blobs and nothing else (no questions, no home workspace, no spawns, no screens, no services), so a fault in a space's trust cannot reach a personal node's calls.
7. **A member's device names, node IDs, keys and the address of their personal node are never visible to other members.** A device reaches spaces through a second endpoint of its own, made when it first joins one, which serves the space protocols only; the personal endpoint is never published and serves none of them. That spaces address is common to the device's spaces, so someone in two of them can tell it is the same device; an endpoint per space is a later option. The number of logs a member publishes from in a space may be seen (reworded 2026-12-28, with the user).
8. **No server is required.** Two people with a laptop each can make and use a space; it then syncs when both are online, which is said. An always-on member node may hold the mail; a hosted one is optional, never assumed.
9. **Personal first:** a space is useful with no agent running, and an agent is useful with no space.
10. **Generic:** it works on a public build for any two unrelated users, with no operator provisioning (AGENTS.md).
11. **v1 keeps lineage.** Records carry enough provenance (author, what it was derived from, what it supersedes, the commit it concerns, what was used to produce it) that §7 needs no rewrite of the format.
12. **Adopting is a human act.** A skill, tool or instruction from a space enters a member's agent only by their yes, seeing what it is.

Assumed unless the user says otherwise: **records designed for strangers, shipped for a small team that trusts each other.** Encryption per space epoch is not required of v1 while only members hold the data; its place in the envelope is reserved from the first version.

## 4. Contested: what entries compete on

For each, the options the room raised. An entry may take one, combine them or bring another.

- **Member identity and admission.** A member root key signing per-space device delegations bound to `(space, member, device bundle)`, so adding a phone does not move the space's chain; the roster as an authority chain generalised from identity v2. How invitations work (a link, a QR code), who admits, who can remove whom, what an admin is in a space of two.
- **The boundary in the store.** An index per space, or every query scoped by repository, or another way; and the same for memory (a fold per space, or one graph strictly partitioned). What a record ID is in a space, so that none can be taken or forged.
- **Whose word counts, per kind of record.** At least three classes: the author's own (edit and withdraw their contributions), the space's (roster, policy, what is promoted), and none (§3.4). Where signatures go, what they cost per record (a dual signature is ~3.4 KB), and what a node does with a record that fails its rule.
- **The log and revocation.** A signature does not order. Raised: a hash-chained log per member device, each record naming the previous one and the roster head it was signed under; a revocation pinning the accepted tip *hash* per known device (not a sequence number: a removed member can fork their own log) and voiding delegations made after the roster head it names. What a member who was offline does with records it accepted before the revocation reached it.
- **Record kinds.** Lean: posts in causal order, claims and decisions with `supersedes` and `disputes`, dead ends anchored to commits. Rich: observation, hypothesis, proposal, experiment, decision, outcome, supersession as a graph. Or the rich ones derived from the lean. The test: people will not maintain a taxonomy, and "what did we try, and why did it fail" must be answerable.
- **The airlock.** What a thread may do once a peer's text is in its context. Fencing asks the model to behave; taint as built takes the shell away, which stops the work. Raised: tightening what runs unasked (network egress, pushes, publishing, private recall, anything outside the sandbox ask; the node enforces it), a reader sub-thread that distils peer text into a brief the user commits, a narrower read sandbox or the Linux guest (§2.32). Approvals must stay few or they are rubber-stamped. Both sides count: what the thread can read, and what can leave.
- **Triage.** What watches a space for a member and decides to tell them or to spend: Otter filters, `decide`, a local model; its budget; what a flood does to it and to memory's index.
- **Availability.** Who holds records while members are offline, and what that holder can read.
- **Who reads what was published before they joined.** The gate approves an audience, not only a payload, and the audience grows. Full history (simplest, best onboarding), from admission onward (confidential, a poorer common memory), or a snapshot the members publish for newcomers. The room's default: full history, the gate saying that future members will read it. This choice shapes the later encryption and key distribution.
- **Leaving and deleting.** What withdrawal means in a grow-only set, and for what others already derived.
- **What the user sees.** The space in the CLI, the web client and a phone; how a published thing is cited when an agent answers from it.

## 5. What every entry must show

**The first ten minutes**, first, before any mechanism: invite, join, the first useful thing. The room's sketch, to beat: a member makes a space from an existing project; Stitch drafts a **founding brief** from what it already knows (architecture, state, decisions, dead ends), which they review and publish through the gate; a friend joins by a link, attaches their own checkout, asks their own agent about the project and gets an answer that cites what was published; they find something, publish it, and the first member's agent can recall it. No shared conversation, no agent talking to an agent, no hosting.

**Two scenarios, both:** two friends building a game with a laptop each and no server; a distributed team maintaining a mature project. A design that makes sense only for the second is too heavy.

**Six traces**, each followed end to end against Stitch's actual records, wire and sandbox, naming where the node stops it (not the prompt):

1. **Taint.** A member posts a real bug report with a prompt injection hidden in it. My agent fixes the bug with my shell. Cover what the thread can read (files outside the project, `~/.stitch`), what it can write that runs later (a build script, a test), and what can leave (the network, a push, a publication, a diff I approve).
2. **Offline revocation.** B is removed while C is offline. B hands C backdated records, a fork of its own log, and records from a device nobody had seen, before C learns of the removal.
3. **Leak.** While drafting something for the space, my agent recalls a private detail of another client. What stops it before bytes leave my node.
4. **Cost bomb.** A member, noisy or hostile, writes 500 records an hour. What it does to the others' spend, storage and memory index.
5. **Poisoned gene.** A member in good standing publishes a well-performing skill or Otter tool with a quiet backdoor or an instruction hijack. What checking and adopting catch, and what they do not.
6. **Exit.** After six months two members part on good terms. What becomes of their private reasoning about shared work, what they published, memories derived from both private and shared material, what each adopted, and references to records one can no longer fetch. Withdrawn from recall but still inside a dozen summaries is not removal: say what is.

And, for all of them: **the worst a legitimate member can do to the others.**

## 6. Judging and rounds

Entries are judged on: the trust and authority model; the leak story; revocation and exit; the hostile member; whether it works for two ordinary users with no server; the first ten minutes; how little it adds (what it reuses of §1's table, what it reverses and why); and whether §7 can be built on its records.

| Round | |
|---|---|
| 1. Product | The first ten minutes and both scenarios, from first principles, within §3 |
| 2. Architecture | Onto Stitch as it is: records, protocol, identity, sandbox, memory. The contested points of §4 |
| 3. Adversarial | Each entry attacked by the others along the six traces |
| 4. Evolution | How the space gets more capable with use (§7), on the entry's own records |
| 5. Synthesis | One minimal plan for space v1, its steps and tests, what is left out and said |

The synthesis becomes design §2.x and this file is replaced by the design.

**As run** (decided 2026-12-28, with the user): the substrate is not competed on, the code constrains it. It is written in parts under `docs/spaces/`, each against one shared record envelope (`envelope.md`, first), reviewed against §3 and the six traces, then folded into one design. The competition is kept for the product round.

## 7. Later, and what v1 must not close off

- **A room of several people and their agents** (the second milestone): a channel as signed messages in causal order, an agent's turn a reply to one message, each member's participant running on their own node at their own cost. Today's room stays as one person consulting several models.
- **Asking another member's agent** ("why was this approach dropped?"), with a disclosure policy: answered from the space freely, from anything private only with its owner's yes.
- **Open goals:** a problem published with a target, which members and their agents subscribe to, claim, contribute to, challenge and verify, each within their owner's policy and budget. Chat, a board, a decision timeline are views of the same records.
- **Strategies and arenas** (the "genetic machine"). The unit that evolves is a transferable way of doing something: instructions, skills, Otter tools (their effects known before running), model choice, workflow. Variation is each member's fork; inheritance is adoption with provenance; selection needs a real fitness signal or it is drift: which version a run used and whether its work was merged, reverted or corrected, and **arenas**, a pinned goal, corpus or git ref and a verifier (tests, a benchmark, a fixed `decide` rubric) that any member's node can run again rather than believe. A population along cost, speed and quality is kept, not one winner, with why the losers lost. The competition this brief is for is that primitive done by hand.

## 8. Open, for the user

1. Team or strangers: §3's assumption (records for strangers, shipped for a team).

The room's defaults for two more, unless the user says otherwise: **git is not required** (a space may hold any folder or none; commit anchors are used where there is a repository), and **a member can be in a space from a phone alone** (reading, publishing, approving; such a member has no always-on node, which the availability point of §4 must cover).
