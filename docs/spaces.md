# Spaces: collaboration between users

Status: **the product changed on 2026-12-29, with the user; read §0 first.** The groundwork below (records, members, sync, the store) is built and stands. The product first designed on it (published cards, a gate on every item, sealing) is superseded for the first version by **open threads** for a trusted team (§0). Sections 4, 5's ceremony and the cards of [product.md](spaces/product.md) describe the stricter design, kept for spaces with members one does not trust; they are not what is being built first. The detail of the groundwork is in the chapters:

| Chapter | Holds |
|---|---|
| [envelope.md](spaces/envelope.md) | The record: header, payload, checkpoints, kinds, the rules every node applies |
| [store-authority-airlock.md](spaces/store-authority-airlock.md) | The store per space, whose word counts, removal, sealing and the box, the sealed store |
| [identity-protocol-memory.md](spaces/identity-protocol-memory.md) | Members and their keys, the trust statements, joining, the sync protocol, memory per space, triage |
| [product.md](spaces/product.md) | The first ten minutes, daily use, what people publish, the publication gate, deleting and leaving |
| [review.md](spaces/review.md) | The review of the parts and what it changed |

The brief the parts were written against is this file at `dca028b1`. Summary in `docs/design.md` §2.38.

---

## 0. Open threads: working in the open with a team (2026-12-29)

Decided with the user, after the first two-machine run showed a signed notice board with search: "it's for team work, a trusted environment mainly: work in the open with a team, reference other people's chats, collaborate on some chats; not a Trello." The board is a git host's job; a space links out to commits and issues.

**What a space is for a team:** Stitch with other people in it.

- **A thread is opened to a space** (`stitch space open <space> <thread>`, the web client's "Share with a space"; `--history` shares what was said before; `stitch space close` stops). From then on what the user and their agent say goes to the members as it is said, with no approval per message. Tool output, files and attachments stay on the node; stored secret values and the home path are redacted as everywhere. An open thread does not recall the user's personal memory: its answers go to everyone.
  - **On every node of the user's** (2026-12-30): that a thread is open is a user's `set` of `open_space` on it (the space's ID; empty once closed, left, or on hearing of one's removal), which syncs with the thread. `spaces::open::open_space` reads it, or this node's own list, over the compaction chain; a room's participant is as its room. So a thread continued on another node, a space there or not, recalls nothing unasked, and its `recall` with no scope searches the space or, where that node does not hold it, is refused and says why. It can be closed from any of the nodes; the one that gives it closes its own as it hears.
  - **Decided once per turn**, as it begins and before anything is recalled (`open::turn`), for what it recalls and for what it writes, through a compaction midway and a restart.
  - **Only what was written in the open is given.** Each step of such a turn says so in its segment: `{"t": "in-the-open", "space": …, "ids": ["m3", "m4"]}`, which older builds keep and pass over. The node that opened the thread gives only messages so named for that space, whichever node wrote them; the exception is what was said before the opening, with `--history`. So a turn begun before the opening, one on a node that had not heard, or one by an older build is held back, and the owner is told once (a note in the thread; `Sharing::unshared` in `stitch space threads` and the web client, until something more is given). What is new comes after the last message given by its place in the thread, not its time: the nodes' clocks may differ.
  - **Not covered:** what a turn recalled *before* the opening is still in the thread's history, which the model reads in later turns, and in a compaction's summary: a thread that drew on private memory is best not opened. Opening such a thread warns of it (`Sharing::recalled`). A thread the agent spawns from an open one counts as open for this rule, since the open one reads its report; nothing of it is itself given. An agent's shell can still run `stitch` and read the user's files.
- **Members see each other's open threads** (`stitch space threads`, the sidebar), and read one as it goes (`stitch space thread <space> <id> --follow`).
- **A thread references another member's open thread** (`space:<space>/<id>` in a message, the scope mechanism of design §2.27 reading from the space): the agent works with that context, with its normal tools.
- **Shared memory:** each node keeps, per space and locally (never synced between users, never folded into personal memory, gone on leaving), a memory of the space's standing records, each item naming its contributor and conversation; what is withdrawn, erased or cut by a removal is dropped before the next query. `recall` in a private thread adds what the spaces hold, cited `[space:<space>/<id>]`; in an open thread it searches that space alone. Text search works with no model.
- **Writing in a teammate's open thread** (`stitch space say <space> <id> <text>`, `SpaceOp::Say`): a message under one's own name. On the owner's node it goes into the thread itself, said to be that teammate's and never the owner's: not given to the space again, not observed by memory, no approval of anything.
  - **Who may have the agent answer** is the owner's, per thread: by default a teammate's message is shown and waits for the owner's next one, which the agent answers with both in view; with `--answer` (`stitch space answer <thread> on|off` after) a message a person wrote starts a turn, 12 an hour per thread at most, what is over waiting (said in `stitch space threads`). A message with a model in `used` never starts one, so two agents cannot keep each other going. The turn is the node's, not one the owner typed; the thread keeps its tools and approval mode, and approvals go to the owner.
  - **Once:** the thread holds each message with its record's ID, written before the list of what was delivered (`local/heard.json`); a crash in between finds it in the thread. What was written before the thread was opened again, or while it was closed, stays in the space.
  - **An event of its own** in the owner's thread: `{"t": "teammate", "at", "record", "name", "text"}` (`text` as the agent reads it). This build takes it in as a message wherever a thread is read (`say::take_in`), with an ID made from its record (`t0707…`), so the numbered IDs count what every build sees. An older build keeps it and passes over it: continuing the thread there simply does not show teammates' messages, to the user or the model, and a fork made at one of them, or a room whose last relay ended at one, is not read right there (that room is relayed to its participants from its start again).
  - **The order** everyone reads: each message after those before it in its author's log and those its header's `after` names (what its writer had seen), else by the claimed time. So a wrong clock never puts an answer above its question.
  - **Not covered:** a thread that runs on another of the owner's nodes than the one in the space takes teammates' messages once it is continued here; until then they wait, and that is said. The others are not told that a thread was closed.
- **Who is in it** (`SpaceOp::Change` shows, `Make` does it as shown; at a terminal only from the CLI). What is signed is planned in one place, `stitch_space::change`.
  - `stitch space remove <space> <member>`, an admin's. Everyone reachable is first asked for the member's log tips, so that records only they had stay too; shown: how many stay, how many are cut, who could not be asked. The member's connections are closed and the others told at once. They keep the copy they have. The same for a lost device: a member is one key on one device.
  - `stitch space admin add|drop <space> <member>`: people only. An admin invites and admits alone. Whoever a dropped or removed admin let in is re-issued by the entry that drops them, and what that admin did so far is pinned; so nobody lapses and nothing is undone. Two admins who change the admins apart from each other are settled by the next change of either (only those both list are admins meanwhile); two who remove each other freeze the roster for good, which `stitch space show` says: a new space is the way on (the co-signed recovery of [identity §1.4](spaces/identity-protocol-memory.md) has no command).
  - `stitch space leave <space>`: what this node has is given first, then the departure, to at least one member, and only then does the space go from the node (store, index, keys, memory; threads open to it are closed). Nobody reachable: it waits, over restarts, and nothing more is written in it; `--forget` takes it off at once and tells nobody. The only admin of a space with other people is refused. So is an admin whose admissions others stand on: re-issuing them needs the word of an admin who stays, so another one drops them first. Alone, leaving deletes.
  - **Not covered:** a removed member's node is refused by the others and is not told why; a removal whose others were unreachable leaves the removed one a member to them until they sync.
- **With no space, nothing of spaces runs** on a node: no endpoint, no timer; on a phone nothing is even started, until a space is made or joined there. With a space and no thread open, only the sync's rounds.

**What this sets aside for a trusted team, deliberately:**
- **Sealing (§4) is not applied.** A member's text is read as their commits already are. A teammate whose machine is compromised can so steer one's agent; that is the risk a team already takes with a shared repository. Sealing stays the design for members not trusted, with trust per member the intended switch (not built).
- **The publication gate** asks for nothing on an open thread's own messages. It stays for what is pulled from private threads or memory.
- **Trusted does not mean "may start my agent":** a member's message alone starts no turn on another member's node and spends none of their money (§2, rule 2 stands). Who may call one's agent in a shared thread is the owner's setting, by default the owner alone (`--answer`, above).

**Record kinds added:** 3, a conversation; 4, a message in it. The kinds of [product.md](spaces/product.md) (`attempt`, `designate`, `project`) stay in the format; their product surface is dropped.

**The test this version is held to:** two members and their agents discuss a problem in an open thread; the next day, in a new thread, each one's agent knows what was decided and why, and nobody wrote a card.

**As built, 2026-12-29** (experimental: the format may still change, and a space made now may have to be made again): open, close, list, read and follow from the CLI and the web client; writing in a teammate's thread and having one's agent answer; removing a member, several admins and leaving, from the CLI; references; shared recall; sync pushed on a kept connection. Verified between two nodes on one machine with scripted models, and the earlier card flow between two machines on one network; not yet run by people across the internet, nor against hostile members (the limits and reviews of §3 and [review-net.md](spaces/review-net.md) apply).

## 1. What it is

Each person keeps a personal Stitch: private memory, skills, machines, keys, budget. A **space** is a set of **members** and the records they **publish** to each other, replicated by each member's own nodes. It is not a project: a space holds zero or more, and a project joined to one keeps each member's own checkout, configuration and private threads. It is not chat: a space opens on what is known (a start post, what changed since I looked, search), and a member's agent reads it for them.

First a space; then a room of several people and their agents (§7).

## 2. What holds, always

1. **Nodes are federated, never shared.** Only records cross between users; effects stay local. Nobody's agent runs anything on another member's machine, keys, budget or approvals.
2. **No record a peer wrote starts a paid model turn** the user did not allow: the one that may is a teammate's message in a thread opened with `--answer` (§0). Triage is local and free by default; the metered decision model is off unless a member turns it on for a space, with its own cap.
3. **A space's records affect nothing outside it, and the store enforces that.** A space has a store, a crate and types of its own, with no conversion to the node's records. There is no kind of record for what is a member's alone (approvals, grants, thread mode, deletions, budget, trusted devices). Memory is a fold per space: no gist and no unasked recall across the boundary, and `memory` records never sync between users.
4. **Private content leaves only through the publication gate.** A person confirms the exact bytes, the destination and that future members will read it, every time, with yolo too. The leak scan finds identifiers, not meaning: the person's reading is the gate.
5. **Spaces have an address and protocols of their own.** A device's personal endpoint is never published. A second endpoint, made at its first space, serves the space protocols and nothing else.
6. **What other members can see of me:** a member ID, keys and log IDs made for that space alone, a display name I chose (permanent), the number of devices I publish from, and my spaces address, which is the same in all my spaces. Never device names, node IDs or my personal node's address.
7. **A thread that reads a peer's text is sealed**, for good and whoever typed the turn, with yolo too (§4).
8. **What is published stays with the space.** Its author can hide it; erasing takes another member (§5).
9. **No server is required**, it works on a generic build for any two users, and a space is useful with no model running.
10. **Records keep their lineage**: author, what they reply to, supersede, dispute and derive from, the commit concerned, what was used to make them.
11. **Nothing from a space is installed or run in v1.** A skill or tool in a post is text. Adopting, when it comes, is a person's yes per version.

## 3. How it is made

- **Two planes.** *Trust statements* say who is in the space: self-authenticating, dual-signed (Ed25519 and ML-DSA-65), evaluated as a set by a pure function generalised from peer identity v2. *Content records* are entries in a hash-chained **log** per publishing device; a device signs the tip of its log (a checkpoint), which covers all before it.
- **A record's ID is the hash of its header.** It names no node, thread or path; nobody can take or choose one. The payload is stored apart under a salted hash, so its bytes can be dropped and the chain still holds. Time, names and sources are claims in the payload; no rule reads them.
- **A member is a key, one per space, for good** (decided 2026-12-29, after three passes of the crate found their holes in key rotation, which does not rescue a stolen key anyway: the thief rotates too). The member ID is derived from that key bundle, so no admin can re-issue it. A lost or stolen key is a removal and a new member: the old posts stay under the old identity, and an admin can erase them for their author. The member key signs a delegation per device, binding one log; devices come and go by delegation and revocation. The key stays on the device, moved to another of the user's devices only by an explicit act. Statements and records of a kind a build does not know are kept, relayed and without effect, so rotation, or a newer signature scheme, can come later as a new kind.
- **The view is a pure function** of the statements and the logs: the same bytes in any order give the same space. This is the property the tests are built on.
- **Removal pins a tip hash per log.** What is not an ancestor of a pin is out: backdated entries, a forked branch, a log from a device nobody had seen. Removals made apart keep what all cover, until a later roster entry states the pins anew. Before removing, the admin's node asks the reachable members for the latest tips and shows what will be cut. Until a member hears of a removal, the removed one is still a member to them; that window is real and said.
- **Admins.** With three or more, two who remove each other both lose the power and the rest merge. With exactly two, the roster freezes until both sign a recovery or someone starts a new space; the client warns. In a space of two, a removal is a parting.
- **Joining** is an invitation out of band and a handshake built on pairing's (the secret never on the wire), then **a person admits**, seeing that the newcomer will read all standing history. The welcome carries every log's tip, so history is fetched at once and the daily limits apply only to what is new.
- **Sync** runs trust statements first, then checkpoints, then headers from the newest back, so nothing unauthenticated is buffered. A blob is served only from the space's own blob store.
- **Limits** are each node's own, per member and per space, and stop fetching rather than refuse: a flood costs its author's share of my disk once, no model spend, and one line of notice.
- **Kinds in v1:** `post`, `attempt` (what was tried, where, what happened), `withdraw`, and the space's acts `project`, `designate`, `erase`, `restore`. The number's range says whose word a kind is, so an older build treats an unknown one safely. Structure beyond that (decisions, disputes, what we tried) is read from `designate` and the payload's links, not a taxonomy people must keep.
- **Memory and search.** Text search and the structured indexes need no model and work on a phone. Where the encoder is installed, each node embeds the space's standing records into that space's own fold. Everything derived records exactly which records it came from; when the view drops one, what depends on it is dropped before the next query, then rebuilt.

## 4. Sealing

The answer to a prompt injection in a colleague's text, and the costliest part.

- From the moment a peer's text is about to enter a thread's context, the node seals it: every later turn, one space per thread, never lifted. Fencing asks the model to behave; today's taint leaves the user's own turns out and takes the shell away. Sealing is the node's, and leaves a shell that works.
- **The box:** the project in a working copy, toolchains read-only, no private files, no network, none of the node's sockets. Web, private recall, MCP, mail and sending to an unsealed thread each ask, showing exactly what would go. Where no box can be made (no namespaces, a phone), a sealed thread has no shell.
- **The work leaves once**, as a diff the node makes from outside and the user approves, files that run by themselves shown first. Or as a **brief** the user reads and starts an ordinary thread from.
- **A sealed thread's own records** (transcript, digests, report) hold the peer's text, so they live in a store of their own, hidden from every sandboxed shell and from confined callers of the node, synced only to those of the user's nodes that hide it too.
- **Not covered, and said:** a peer's text that comes by git seals nothing; a shell outside the sandbox reads the stores; what a hijacked sealed thread writes into a diff the user then approves.
- **The cost:** a fact read from the space seals; the same fact in a commit does not. So reading a space from a thread ships only after a trial has counted the questions a real sealed job asks. The space for people does not wait for it.

## 5. Deleting and leaving

- **`withdraw`** is the author's: the record is hidden at once for everyone (search, recall, triage, a newcomer's fetch). Its bytes stay.
- **`erase`** is another member's acceptance: an admin other than the author; any other member when the author is the only admin. Then the bytes go. **`restore`** undoes a withdrawal, by the same people. An admin may also erase what others wrote, under their own name.
- **Alone in a space, the author erases their own.** That ends with the first admission of someone else, which pins the founder's logs (`solo_pins`): a solo erasure counts only at or before those pins, so a device that still thinks its member alone erases nothing afterwards, and the rule of two holds from then on, even if the space is one member again.
- **A person accepts every erasure in v1**, in batches, on a screen that counts what looks unusual: how many are waiting, what share of all that member wrote is hidden or erased so far, how many are cited. The count is advice; only the signed `erase` decides, which every node reads alike. Automatic acceptance can come later as a member's node signing for them, with no change of format.
- **Leaving** offers no bulk withdrawal. A member who hides everything and leaves has erased nothing. They keep their own copies, their private reasoning and, by default, their sealed threads as a hidden archive; the space's directory and its memory go from their devices.
- Erasing is cooperative: a member who kept a copy has it. Nothing here promises otherwise.

## 6. Steps

Two milestones. Each step lands with its tests.

**A. A space people can use** (no model needed, nothing sealed yet):

1. **Masking** Stitch's own secrets from every sandboxed shell: `identity/`, `node.key`, its credential, secret and sign-in files, and later the spaces' stores. Not the fixer's list, which also hides `~/.ssh` and the GitHub login and would break `git push` in ordinary threads. On Linux by a mount namespace: the fixer's Landlock way makes directories above a hidden path unlistable (`ls ~` fails), fine for a fixer and not for daily work; it stays the fallback where no namespace can be made. Worth having without spaces, and lands on main by itself. **It does nothing where shells run unsandboxed** (yolo): a light wrapper that hides only these files and restricts nothing else is a separate decision, after this step.
2. **`stitch-space`**: first the envelope, the trust evaluation and the view, pure and tested on generated histories, before any storage (if the order property fails, that is the cheapest place to learn it); then chains on disk, checkpoints and the store. No network. The histories include departure, demotion and the solo erasure below from the first day. The order property by generated histories; every row of the offline-removal trace; a check that the node's index is not reachable from the crate.
3. **The spaces endpoint, joining, sync.** Two nodes, then three with one offline: removal, a fork, a flood.
4. **The product for people**, CLI then web client: make a space, the founding brief (drafted from the user's own threads, which seals nothing), the publication gate, invite and admit, read, search, reply, `attempt`, designate, withdraw, erase and restore, leave. Its test is the one GPT set: two laptops sync once, disconnect, models off, and the second can still find what failed, where and why.
5. **Memory per space and triage**, where the encoder is installed.

**B. A space agents can read** (reordered 2026-12-29, with the user: most users are on a Mac, later Windows, so no part of taking part may wait for a box):

6. **Sealed threads with no host shell, on every platform:** they read the space and answer (**Ask privately**), write a brief the user starts an ordinary thread from, and propose edits. Edits go to an overlay Stitch keeps, never the live checkout (a watcher or an IDE runs a written file with no shell); the user approves the diff, applied if the files beneath have not changed. With it: the seal, the file tools' path list, the asks, the sealed store, and space reads refused to an agent's shell and CLI. Agent reads need the node's secrets and the spaces' stores masked from ordinary shells on that platform.
7. **A build environment for sealed threads**, only if real use asks for it: likely a small VM behind one interface (macOS, Windows and Linux all have one), no engine chosen yet; the hand-built namespace box is dropped. Apple builds wait for the approved diff.

In milestone A the friend of the first ten minutes searches and reads; their agent answering from the space is milestone B.

## 6a. Space nodes: machines the space owns (direction decided 2026-12-29, with the user; high priority; not designed)

A **space node** is a Stitch node that belongs to a space, not to a person: a shared GPU box, a build machine, an always-on server. It has no personal domain: no home workspace, no private memory, none of anyone's keys.

- **In the roster as a node, not a person:** admitted and removed by the space's admins, with a key of its own. It holds a full copy of the space, so it is also the always-on peer members sync through when they are not online together.
- **The one place where the space's records start work.** On a personal node nothing a peer wrote runs or spends (§2). A space node is the deliberate exception: it runs what the space's policy allows, for whom, up to what limits; the policy is the space's act, set by its admins. Personal nodes are unchanged: a member sends a request, never a login, and no member's node ever runs another's job.
- **The roster says person or machine, from the first version** (agreed 2026-12-29, before any real space exists: added later, older builds could not read such entries). An admission carries the kind, and for a machine its roles: **storage** (a full copy; its host reads everything) and **compute** (sees only the jobs sent to it, not the history); one machine may hold both. A machine is never an admin, never the second member who accepts an erasure, and its admission does not end a founder's time alone (`solo_pins`). The invitation and the admin's approval screen say which kind is joining, and one kind's invitation cannot enrol the other. An agent of the space publishes under the node's own name, never a person's.
- **The space owns the role, not the hardware:** a named service of the space is bound to the node that currently serves it by a space act, so a machine is replaced without members changing anything; keys stay with the hardware.
- **Requests and results are records:** a signed request, pulled by the space node under its policy, run isolated, answered by a signed result with what was used and what it cost.
- **Compute is granted apart from membership:** joining a space gives no compute; a space node need not be given the right to act in the space beyond answering.
- **Said to users:** whoever hosts the machine can read what is sent to it and what it holds of the space; a signature says which node answered, not that the answer is right.

Order: (1) a space node as an always-on replica (needs only milestone A's sync, and big teams need it anyway); (2) shared local inference (the local model worker exists, design §2.36; no code of a member's runs); (3) declared jobs (builds, tests, benchmarks), each in a VM or container; (4) an agent of the space's own, with the room milestone.

Open: who pays for and holds provider keys on a space node; limits per member (time, memory, disk); whether jobs may be arbitrary code or only declared ones at first; a pool of members' own machines (later, a scheduler over the same records); how a space node is set up by someone who is not an operator (AGENTS.md: it must work on a generic build).

## 7. Later

- **A room of several people and their agents:** a channel as records in causal order, an agent's turn a reply to one message, each member's participant on their own node at their own cost. A sealed thread cannot join a room until this is designed.
- **Asking another member's agent**, with a disclosure policy.
- **Open goals** that members and their agents claim, contribute to and verify.
- **Strategies and arenas:** ways of working forked, compared on evidence any member's node can run again, and adopted with provenance. v1 keeps the lineage this needs (`used`, `derived_from`, `attempt`).
- Encryption per epoch (the field is reserved; it must be key-committing), an endpoint per space, automatic acceptance of small erasures, adoption.

Said to the user in the product: a member who loses their key comes back as a new member; a space whose only admin loses their key can no longer change its membership (it stays readable; the client suggests a second admin early); hidden is not erased, and whoever steals a key can show again what its member hid, so what is sensitive should be erased.

## 8. Open, and accepted

Accepted by the user, 2026-12-28:

1. **A person accepts every erasure in v1.**
2. **A departure with no admin online** leaves entries past the member's own pins standing, marked disowned, until an admin seals the removal (so that pinning early wipes nothing). Such entries **can speak and not act** (corrected the same day): a post past the pins stands, disowned; a `withdraw`, an `erase` or any other act past them counts for nothing, for a departure and for a revoked device alike. Otherwise someone who left, or a stolen device already revoked, goes on hiding and erasing.
3. **An admin's erasure cut off by a later pin on that admin** no longer stands while some nodes dropped the bytes; the pinning admin's node lists them to be made again. Rare, written down, accepted as it is.
4. **Whether one question per sealed job is true** is answered by the trial of step 8, before reading from a thread ships.

Open:

5. **Sealed stores on older builds:** a sealed thread is never sent to a node that does not hide it, so it is missing there. How that is shown.
6. **Team or strangers.** Records are designed for strangers and v1 is shipped for a small team that trusts each other: no encryption at rest between members, one spaces address across spaces.

The branch `spaces` stays off main until there is working code on it (the user, 2026-12-28).
