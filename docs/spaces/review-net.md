# Review of the network layer

Opus, 2026-12-29, of `stitch-space-net` at `0665b558`, by reading all of it. The first four have a test in `crates/stitch-space-net/tests/review.rs`, each run and failing, ignored until it holds. The rest are from the code alone.

The base is right: its own endpoint and key, two protocols and no way to the personal node, both sides proven against the TLS exporter with the endpoints in what is signed, the invite's secret never sent, trust before content, no header kept unproven.

## Before a first demo

1. **A sync only pulls.** The one who dials gets what the other has, and hands on its own checkpoints but no headers or payloads. So a phone, or a laptop behind a NAT, never gets its posts out, and an always-on replica that is only dialed never fills. Both sides must pull over the one connection, whoever dialed.
2. **The third member's admission un-erases.** `handle_join` sets `solo_pins` only when the founder is alone. Another admission under the same roster head without them keeps nothing (READINGS 20), so what the founder erased alone is shown again, its bytes gone. Every admission under that head must carry the **same** pins as the first one, not fresh ones.
3. **A newcomer can only dial who invited them**, once a space has more than 64 statements (some fifteen people). `handshake_statements` takes the first 64 by hash; its comment says it covers the device's own admission and delegation. It must send those, with the roster entries they stand on, first.
4. **All missing statements go in one frame**, 4 MiB at most, and past it the sync fails, every time. That is under a thousand statements: a few hostile members (256 each) stop the space's removals from spreading, and a large honest team gets there too. In pages, removals and roster entries first. `LogSummary` (3.5 KB a log) and the join's 8 MiB frame have the same shape.

## Before anyone else's node can reach it

5. **The roster is given to whoever knows the space's ID while an invitation is open.** `Proof` carries every statement (names, all members' endpoints), and goes out before the joiner has shown they hold the secret. A removed member knows the ID. The joiner's proof of the secret (a MAC over the exporter) belongs in `Hello`.
6. **The refusal is the same, the time is not.** An unknown space is refused at once; a known one evaluates its whole roster first. That tells who is in a space, which the opaque refusal was for. Refuse at a fixed delay.
7. **One dial costs a whole evaluation**, before the dialer is known: every statement of the space verified again (a fresh `Cache` each time), with the store locked. Failures are counted per endpoint ID, which costs nothing to make. First look the device up in the roster as it stands and check the one proof; evaluate what was brought only for a device not known, with the store's cache, and few at a time over all endpoints.
8. **Five bad proofs end an invitation**, from anyone who knows the space's ID. With 5 fixed they need the secret first; until then this lets a removed member block every invitation.

## Later

9. One invitation at a time per space: a second replaces the first, without a word. A team invites several people at once.
10. The daily limit is per sync, not per day: `default_allowance` is a fresh 32 MiB on every pass. Whoever wires it in must keep the count.
11. No time limit on a join's frames before the proof, nor on how long the approver may take.
12. The verification words are shown to the inviter only; the joiner has nothing to compare them with.
13. A blob is read whole for each 256 KiB piece served. The store's streaming should end that.
