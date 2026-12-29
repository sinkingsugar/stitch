# The store on big spaces

```
cargo test -p stitch-space --release --test bench -- --ignored --nocapture
SPACE_BENCH=200000 cargo test -p stitch-space --release --test bench -- --ignored --nocapture
```

The benchmark (`tests/bench/`) makes a space of 50 members (3 admins), 200 logs and about 1,850 trust statements, with as many records as asked for (1k, 10k, 100k and 200k by default) in a mix a team would write: posts (two in five a reply), attempts, withdrawals, erasures, designations, restores; two members removed with pins, one departed, two devices revoked, three logs forked. It then measures, on a store opened afresh: opening; taking one new tip entry, and a hundred (ten logs, ten entries each, a checkpoint per log); a removal with pins; a text search; and the process's memory.

**Targets**, for 200,000 records: opening well under a second and not in proportion to the history; a hundred new tip entries in milliseconds, whatever the history; a membership change in proportion to that member's logs and the acts that depended on them; memory bounded (no header of the space held in RAM to answer a query).

## The baseline: the store as first built (046075bd)

Every change made the whole view again and rebuilt the whole index, and so did every opening. Measured 2026-12-29 on a 128-thread x86-64 Linux machine, NVMe, btrfs, release build:

| records | open | +1 entry | +100 entries | a removal | search | RSS | peak RSS | on disk |
|---|---|---|---|---|---|---|---|---|
| 1,000 | 624 ms | 128 ms | 1.0 s | 75 ms | 0.18 ms | 44 MiB | 44 MiB | 8 MiB |
| 10,000 | 798 ms | 650 ms | 4.7 s | 262 ms | 0.36 ms | 59 MiB | 59 MiB | 16 MiB |
| 100,000 | 2.9 s | 7.7 s | 54.6 s | 2.7 s | 2.6 ms | 295 MiB | 295 MiB | 101 MiB |
| 200,000 | 5.6 s | 22.0 s | 141.4 s | 5.7 s | 5.5 ms | 450 MiB | 542 MiB | 196 MiB |

"+1 entry" is a checkpoint, a header and its payload; "+100 entries" is here **without** their payloads, each of which cost a further 27 ms, 179 ms, 2.2 s and 5.7 s at the four sizes (a payload re-read every payload of the space). About 600 ms of every opening is the verification of the trust statements' signatures.

## After: the view kept (`engine`), the index kept, batches

Measured 2026-12-29 on the same machine (which other builds were loading at the time), release build, on the format with the signer beside the kind; about 1,950 trust statements. Every number is through the store's own calls, in batches as a sync session would make them.

| records | open | +1 entry | +100 entries | a removal | another admin | search | on disk | built | index made again |
|---|---|---|---|---|---|---|---|---|---|
| 1,000 | 55 ms | 20 ms | 88 ms | 54 ms | 39 ms | 0.16 ms | 11 MiB | 3.2 s | 0.8 s |
| 10,000 | 57 ms | 20 ms | 90 ms | 46 ms | 41 ms | 0.25 ms | 24 MiB | 5.9 s | 1.8 s |
| 100,000 | 56 ms | 29 ms | 128 ms | 165 ms | 71 ms | 2.2 ms | 154 MiB | 35 s | 13 s |
| 200,000 | 56 ms | 23 ms | 102 ms | 226 ms | 84 ms | 5.1 ms | 302 MiB | 62 s | 30 s |

- **Open** does not grow with the history: it reads the trust statements (about 2,000 files), evaluates the roster with no signature verified again, and compares each log's files with what the index knows of them by name and length.
- **+1 entry** and **+100 entries** (ten logs, ten entries each, with their checkpoints and payloads) do not grow with the history: one entry judged per entry, the acts along its target, one row of the search index. "+1 entry" is the first thing done after the opening and pays for it (statements prepared, pages read); a hundred entries are about a millisecond each. At 200k: 23 ms and 102 ms, against 22 s and 141 s (without payloads) before.
- **A removal** judges that member's logs whole: 4 logs, a fiftieth of the space (20, 200, 2,000 and 4,000 entries), and the acts that depended on what fell. 226 ms at 200k, against 5.7 s.
- **Another admin** is the fallback that judges every act of the space again (kinds 96–127: 14, 61, 623 and 1,200 of them), since what they are judged by changed: 84 ms at 200k, half of it the roster.
- **The index made again** from the files (none, another version, or one found ahead of the files): 30 s at 200k. Not paid at an ordinary opening, nor after a crash between the files and the index, which takes in what the index did not know.
- **Search** is SQLite's FTS5 over what stands and is shown, 20 results, a word one post in a hundred has.
- **Memory** was not measured cleanly here: the process that measures also built the space, and its allocator keeps that (209 MiB resident at 200k, 86 MiB at 100k, 58 MiB at 10k). What the store itself holds: the statements and the roster, a 32 MiB page cache, and what one batch touches.

### Joining

A new member's node takes the whole space from one that has it: the statements, the checkpoints, every header from each tip back in pages of 512 (one batch), then the payloads `plan` names, the newest first, a thousand a batch.

| records | a join | until the newest 1,000 are searched | header bytes | peak RSS | after a flooder was removed | its header bytes |
|---|---|---|---|---|---|---|
| 1,000 | 2.3 s | 2.3 s | 0.2 MiB | 49 MiB | 2.3 s | 0.2 MiB |
| 10,000 | 4.1 s | 2.9 s | 1.7 MiB | 58 MiB | 4.4 s (+2,500 entries) | 2.1 MiB |
| 100,000 | 30 s | 9.2 s | 17.2 MiB | 198 MiB | 34 s (+25,000) | 21.2 MiB |
| 200,000 | 67 s | 15.5 s | 33.3 MiB | 322 MiB | 91 s (+50,000) | 41.4 MiB |

- About 2 s of every join is the verification of the trust statements' signatures, once.
- The headers of 200,000 records are 33 MiB (about 175 bytes each), taken and judged in 15 s; the rest is the payloads, one file each.
- **Peak memory grows with the join** because all the headers are one batch here, held until its end. A node should join in batches of a log or of some thousands of headers: nothing in the store asks for one batch.
- **After a flooder was removed** (a member who added a quarter again to the space in one log, removed with the pins of before): the newcomer is still handed the flood's headers, 8 MiB of them at 200k, because they are the only proof of the pinned entry below them (READINGS.md 48); none of its payloads. They are judged (refused, past the pins) and kept.

### The roster at the bound of one admin

```
cargo test -p stitch-space --release --test flood -- --ignored --nocapture
```

One admin's 16,384 statements (the bound of a signer), evaluated with every signature already remembered, on the same machine (2026-12-29, loaded):

| shape | before | after |
|---|---|---|
| a chain of roster heads, each on the one before | 2.7 s | 0.65 s |
| a ladder of them, each on the two before | 3.0 s | 0.65 s |
| revocations under one head | 0.22 s | 0.22 s |

- Before, every authority entry made a pass over the history before it (quadratic). Now an entry whose parents are one line (always so with one parent) takes its admins from the last of them. A history of true merges (each entry on two heads neither of which is the other's ancestor) still costs a pass each.
- What is left of the 0.65 s is in proportion to the entries: a bit set of ancestors per entry (33 MiB at this size, which a copy of the roster also copies: 7 ms), and the 0.22 s every 16,384 statements cost (decoding, and the hash each remembered signature check is found by).
- A route no longer evaluates anything (READINGS.md 60).

### After the review (2026-12-29, late)

The same benchmark after the review's changes (keyset pages, two more indexes on the headers, files deleted after the commit, the marker, acts judged by what decides them, pinned logs judged from a seq), opened with a secret (`Local::secret`: without one every opening verifies the 1,944 statements again, about 0.6 s). **The machine was not quiet** (other builds; load average between 3 and 300 during these runs, system time above user time), so wall times here are upper bounds, and single samples:

| 200,000 records | open | +1 entry | +100 entries | a removal | another admin | search | a join | a join after a flood | built | index made again |
|---|---|---|---|---|---|---|---|---|---|---|
| before (above) | 56 ms | 23 ms | 102 ms | 226 ms | 84 ms | 5.1 ms | 67 s | 91 s | 62 s | 30 s |
| after | 226 ms | 64 ms | 234 ms | 277 ms | 173 ms | 75 ms | 88 s | 117 s | 78 s | 25 s |

- At 50,000 records, old and new code run one after the other under the same load: the whole run took 65 s of user CPU before and 35 s after (system time the same), while its wall times were the other way (+100 entries 126 ms before, 238 ms after). So the work done went down and the waiting went up; which part of the waiting is the review's (two more indexes on the headers, a marker file a batch, each act's row read in both passes) and which the machine's is **not settled: to be measured again on a quiet machine**.
- An opening measured again right after another, files in the cache: 69 ms.
- A removal now judges that member's logs from their bases (4 logs whole) as before; the flooder's removal (50,000 entries cut): 2.4 s.

**Memory, each in a process that did nothing else** (`memory_of_an_opening_and_what_it_takes`, `memory_of_a_join_in_batches`, on a space kept with `SPACE_BENCH_KEEP=1`):

| at 200,000 records | resident | peak |
|---|---|---|
| opened, then +1 and +100 entries | 26 MiB | 26 MiB |
| a join in batches of 5,000 headers (198,110 headers, 183,487 payloads), with the store it takes from open in the same process (26 MiB of it) | 107 MiB | 113 MiB (105 MiB when the headers were in) |

The join in one batch of all headers peaked at 262 MiB in the benchmark's own process (322 MiB before).

### Where it still judges whole

- A log that pins bound (its member removed or departed, its device revoked) is judged whole when its basis in the roster changes, or when an entry a pin names arrives or changes its place; otherwise from the seq touched, like any other (since the review).
- A change of the roster judges whole the logs whose basis changed, and, when what the space's acts are judged by changed (heads, admins, admissions, demotions, the founder's pins), every standing act of the space.
- In the order test's histories (72 histories, 432 deliveries, 6,442 batches, small logs full of pins and roster changes): 6,707 logs judged whole against 1,851 from a seq, and every act of the space judged again after 805 batches. In the 200k space above: 14 logs whole of 214 judged while building, and every act of the space twice.
- `Store::view()` makes the whole `View` (every header read), and `Store::audit()` makes the view again from the files: both in proportion to the space, neither on any path above.
