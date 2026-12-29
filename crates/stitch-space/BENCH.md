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
