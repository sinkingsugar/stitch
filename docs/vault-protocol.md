# Vault prototype protocol v4 (draft, in review)

**Status:** specification only, for review before implementation (2026-12-05). The code still implements v3 ([vault-protocol-v3.md](vault-protocol-v3.md), archived). Local experimental format, not a production compatibility or security promise. No connection to a running Stitch store: `stitch-vault` handles bytes and returns an inert read-only recovery dataset; the hosted service (a Cloudflare Worker, Fragcolor's, not in this repository) is tested under Miniflare.

v4 makes the vault post-quantum: **hybrid sealing** (X25519 + ML-KEM-768, as X-Wing) for every envelope that carries a content root, and **dual signatures** (Ed25519 + ML-DSA-65, both required) on every membership statement, commit, checkpoint and request. It also makes epoch rotation scale, so a later compromise of a device, a kit or a root is handled by rotating, not by another format break.

## What changes from v3

- **Clean break.** v4 reads no v3 data and keeps no v3 code paths. A v3 vault's root envelopes were sealed to X25519 alone and sit on the service: treat them as harvested (a future quantum adversary opens them and every v3 chunk). v4 starts a **new vault**: a new kit (fresh seed, new 32-byte vault ID), fresh device keys, a fresh epoch-1 root; content is re-encrypted from the node's own store, never copied as v3 ciphertext. No v4 key is derived from v3 material. Once the v4 vault is complete, the v3 vault is deleted.
- **Keys.** Every signer (the kit's anchor, every device) has a dual signing key, Ed25519 + ML-DSA-65; every recipient (the kit, every device) an X-Wing sealing key. All derive from one 32-byte seed per kit or device. Keys are named by a 32-byte **key ID** (a hash of the dual public key); full public keys travel once, in the statement that introduces them.
- **Vault ID** = SHA256 of the genesis anchor's *dual* public key (32 bytes, was 16 bytes of Ed25519's).
- **Envelopes** carry one root (fixed size); earlier roots are reached through a per-epoch **history link** sealed under the newer root, so a rotation costs one envelope per member however many epochs exist (v3 resealed every root to every member).
- **Commits** name the membership state they were made against (`members`, `members_head`), as checkpoints already did, so the epoch a commit uses is checkable.
- **Encoding.** 32-byte identifiers and digests stay lowercase hex; bulky material (public keys, envelopes, signatures, links) is unpadded base64url.
- **Limits** rise for the larger keys and signatures (see *Limits and sizes*); `GET /members` is paged.
- `VERSION = 4`; every label says `v4`; kit text `sv4:`, device secret text `sd4:`; `EPOCH = 1` is gone (rotation is part of v4).

## Threat model, post-quantum

- **Harvest now, decrypt later:** anything sealed today may be stored by the service or an eavesdropper and opened by a future quantum computer. Content keys are symmetric (ChaCha20-Poly1305, HMAC-SHA256, HKDF-SHA256 with 256-bit keys: fine against Grover); the exposure was the **root envelopes** (X25519). v4 seals them with X-Wing: a break needs both X25519 and ML-KEM-768 broken.
- **Forge later:** the membership log and commit chains are long-lived and verified again at every recovery; a forged genesis, `add` or `anchor` statement years later would hand an attacker the vault. Every signature is dual and verification requires both: forging needs both Ed25519 and ML-DSA-65 broken (or a SHA-256 second preimage of the vault ID). Since the Ed25519 halves are public on the service, a future Ed25519 break alone must, and does, grant nothing.
- **Request authentication** is live (a captured request is spent once and expires in minutes), but a future Ed25519 break would let anyone derive a device's Ed25519 key from the public log; requests therefore carry dual signatures too (see *Service routes*).
- Unchanged from v3: a malicious service can withhold, roll back to a consistent prefix (caught by pins), choose the cross-device order, and see metadata.

## Primitives and encodings

| Use | Primitive | Crate (Rust) |
|---|---|---|
| Content: chunk/pack/manifest sealing, history links, envelopes' AEAD | ChaCha20-Poly1305 | ring |
| KDF, MAC, hashes | HKDF-SHA256, HMAC-SHA256, SHA-256 | ring |
| Signatures | Ed25519 (RFC 8032) **and** ML-DSA-65 (FIPS 204, pure, deterministic variant, empty context) | ring; `ml-dsa` 0.1.2 |
| Sealing KEM | X-Wing (draft-connolly-cfrg-xwing-kem-11: ML-KEM-768 + X25519, SHA3-256 combiner) | `x-wing` 0.1.1 (on `ml-kem` 0.3.x and `x25519-dalek` 3, both already in `Cargo.lock`) |

Sizes (bytes → characters as encoded): key ID, vault ID, hashes 32 → 64 hex; dual public signing key (`ed25519_pk 32 ‖ mldsa65_pk 1952`) 1984 → 2646 b64u; X-Wing public key (`mlkem768_ek 1184 ‖ x25519_pk 32`) 1216 → 1622 b64u; dual signature (`ed25519_sig 64 ‖ mldsa65_sig 3309`) 3373 → 4498 b64u; envelope 1172 → 1563 b64u; history link 48 → 64 b64u. Decoders accept exactly these lengths (base64url without padding, canonical: re-encoding gives the same text).

## Keys

Four kinds of secret, never mixed: the kit seed, device seeds, epoch roots, and per-envelope KEM randomness.

### Seeds and derived keys

A kit or a device is one 32-byte random seed. Its keys come from HKDF-SHA256 with a per-kind salt and one info per key:

```
PRK = HKDF-Extract(salt = "stitch vault kit v4"  (kit)  |  "stitch vault device v4"  (device), IKM = seed)
ed25519 seed   = HKDF-Expand(PRK, "ed25519 sign",   32)   → RFC 8032 private key (ring: Ed25519KeyPair::from_seed_unchecked)
ml-dsa-65 xi   = HKDF-Expand(PRK, "ml-dsa-65 sign", 32)   → FIPS 204 ML-DSA.KeyGen_internal(xi) (ml-dsa: SigningKey::<MlDsa65>::from_seed)
x-wing seal sk = HKDF-Expand(PRK, "x-wing seal",    32)   → X-Wing private key (x-wing: DecapsulationKey::new)
```

X-Wing derives its two halves from its 32-byte private key by the draft's own expansion: `SHAKE256(sk, 96)` = `d ‖ z` (64 bytes, ML-KEM-768.KeyGen_internal(d, z); ml-kem: `DecapsulationKey768::from_seed`) ‖ the X25519 private key (32). So each kit and device holds four keys (Ed25519, ML-DSA-65, ML-KEM-768, X25519) from one seed, every derivation deterministic and standard (FIPS 203/204 seed formats; the same seeds import into OpenSSL as PKCS#8 seed-only keys, which is how the vectors are cross-checked). The kit's keys are independent of the vault ID (which is derived from them).

- **Key ID** of a signer = `SHA256("stitch vault key v4\n" ‖ ed25519_pk ‖ mldsa65_pk)`, hex. Statements, commits, checkpoints and requests name signers and devices by key ID.
- **Vault ID** = `SHA256("stitch vault id v4\n" ‖ ed25519_pk ‖ mldsa65_pk)` of the **genesis kit's anchor** (its dual public key), hex, 32 bytes. The genesis statement carries that public key; a verifier accepts it only if it hashes to the vault ID and both of the genesis signatures verify under it. Forging a genesis for a known vault ID so needs a SHA-256 second preimage, or both signature schemes broken; an Ed25519 break or an ML-DSA break alone is not enough. 32 bytes, not 16: a 128-bit ID would leave a 2^64 quantum (Grover) second-preimage search.
- The **anchor** is the kit's dual signing key (it may sign membership); the kit's X-Wing key opens the kit's envelopes. A replacement kit (`anchor` statement) has its own seed; the vault ID keeps naming the genesis kit's anchor.

### Text forms

- **Kit:** `sv4:{vault}:{seed}:{checksum}`: vault ID (64 hex), seed (64 hex), checksum = the first 8 bytes of SHA256 of `sv4:{vault}:{seed}` (16 hex); 150 characters. The checksum catches transcription errors only. A genesis kit's vault ID is also derivable from its seed; a replacement kit's is not, which is why the text carries it (a kit whose seed does not derive its vault ID can only be a replacement, and is trusted only once an `anchor` statement in that vault's verified log names its key).
- **Device secret:** `sd4:{seed}:{checksum}` (64 hex, checksum as above over `sd4:{seed}`), for an owner-only key file. The chain head is not in it.
- Secrets live in zeroizing memory (`ml-dsa`, `ml-kem` and `x-wing` with their `zeroize` features), are never Debug/Serialize, logged or sent in the clear. Possession of a kit grants no service access by itself.

### Epoch roots

32 random bytes per epoch; content keys derive from the root: HKDF salt = vault ID (32 bytes), IKM = the root, info `stitch vault v4 {purpose}` (`dedup`, `aead`). Each epoch's root is committed in the statement that creates it: `commitment = SHA256("stitch vault root v4\n{vault}\n{epoch}\n" ‖ root)`; every holder checks every root it opens against it and never replaces a root it holds.

## Dual signatures

Every signed object has one canonical signing text `M` (below). Its signature is

```
signature = base64url( Ed25519.Sign(ed25519_sk, M) ‖ ML-DSA-65.Sign(mldsa_sk, M, ctx = "") )     (64 + 3309 bytes)
```

- ML-DSA-65 is FIPS 204 ML-DSA.Sign (pure, not HashML-DSA), **deterministic variant** (rnd = 0^32), empty context string: domain separation is the first line of every signing text (`stitch vault {member|commit|checkpoint|request} v4`), which no other use of these keys signs. Deterministic so that, like Ed25519, the same text always gives the same signature: retried publications are byte-identical, the service's replay table can key on content, and the vectors are known answers.
- **Verification** decodes exactly 3373 bytes, looks the signer's dual public key up by key ID (the membership state, or the statement that introduces it), and requires **both** RFC 8032 Ed25519 verification and FIPS 204 ML-DSA.Verify (empty context) over `M` to pass. There is no single-algorithm mode, no algorithm field and no negotiation: nothing to downgrade.
- Chain links hash the signing text, never the signature (`previous` = SHA256(M)), as in v3.
- Co-signatures (`cosignature`) are dual signatures by the co-signer over the same `M`.

## Envelopes (hybrid sealing)

An envelope seals one epoch root to one recipient's X-Wing public key `pk` (1216 bytes), inside a membership statement at position `seq`, addressed `to` = the recipient device's key ID, `kit` or `nextkit`.

```
(ss, ct) = X-Wing.Encaps(pk, eseed)                 eseed: 64 random bytes (32 for ML-KEM, 32 for the X25519 ephemeral);
                                                    the kit's envelopes derive it (below)
           ss = SHA3-256(ss_mlkem ‖ ss_x25519 ‖ ct_x25519 ‖ pk_x25519 ‖ "\.//^\")    (X-Wing's combiner)
           ct = ct_mlkem (1088) ‖ ct_x25519 (32)
PRK       = HKDF-Extract(salt = vault ID (32 bytes), IKM = ss ‖ ct ‖ pk)
key‖nonce = HKDF-Expand(PRK, info = "stitch vault envelope v4\n{vault}\n{to}\n{seq}\n", 44)      (32 + 12)
body      = ChaCha20-Poly1305(key, nonce, AAD = "stitch vault envelope v4\n{vault}\n{to}\n{seq}\n",
                              plaintext = epoch (u32 big-endian) ‖ root (32))
sealed    = base64url(ct ‖ body)                    1120 + 36 + 16 = 1172 bytes
```

- The combiner is X-Wing's (standard, with its security analysis: ML-KEM-768's ciphertext is not hashed because ML-KEM is ciphertext-binding). Our KDF still binds everything on top: the whole ciphertext (both halves) and the recipient's whole public key go into the extract, and vault, recipient and statement position into info and AAD. An envelope so opens only for the key it was sealed to, in the statement and slot it was sealed for.
- Each AEAD key is used once (fresh KEM output per envelope), so the derived nonce is safe; the kit's deterministic envelopes are identical exactly when their inputs are (same root, recipient, slot).
- Opening: X-Wing decapsulation never fails (implicit rejection); a wrong key or tampering fails the AEAD. The plaintext's epoch must be the statement's epoch, and the root must match that epoch's commitment.
- **Public key checks** where a sealing key is introduced (`genesis`, `add`, `anchor`; by verifiers and the service): exactly 1216 bytes; the ML-KEM-768 half passes FIPS 203's encapsulation-key check (`EncapsulationKey::new`); the X25519 half is not a low-order point (refuse if X25519 with it would be all zero). X-Wing itself tolerates non-contributory X25519; refusing such keys up front keeps v3's rule.
- **The kit's envelopes are deterministic**, so that devices can check the offline kit was really sealed what they got (as v3's `kit_envelope_problems`): `eseed = HKDF-Expand(HKDF-Extract(salt = vault ID, IKM = root), "stitch vault kit envelope v4\n{to}\n{seq}\n{epoch}\n", 64)`, `to` = `kit` or `nextkit`. Anyone holding the root can recompute it; they learn nothing they did not hold.
- Rust: `x_wing::EncapsulationKey::encapsulate_deterministic(&[u8; 64])` (public, doc-hidden unless the crate's `hazmat` feature; enable `hazmat` to depend on it knowingly). Random envelopes use the same call with 64 bytes from the OS (ring `SystemRandom`), not the crate's `getrandom` path, so there is one code path.

## Epochs and rotation

- **Epoch 1** is created by `genesis` (sealed to the kit). **Epoch e+1** by an `epoch` statement: a fresh random root, its `commitment`, a **history link**, and one envelope per holder: the kit, the next kit while a replacement is pending (`nextkit`), and **exactly** every current device (refused otherwise). The new epoch's root is the only root any envelope carries.
- **History link** (epoch e+1 ≥ 2): `link = ChaCha20-Poly1305(key = HKDF(salt = vault ID, IKM = root_{e+1}, info "stitch vault history v4\n{e+1}\n", 32), nonce = 0^12, AAD = "stitch vault history v4\n{vault}\n{e+1}\n", plaintext = root_e)`, 48 bytes. One key per epoch, used once. A holder of root e+1 opens root e, checks it against epoch e's commitment, and walks back to epoch 1. Links are deterministic, so any holder of both roots can check one (like the kit's envelopes).
- **A holder's keyring:** from the verified log, the newest envelope addressed to it that opens and matches its commitment gives root_E; links give every earlier epoch. `add` and `unfreeze` seal the current root; the device reads all history through the links, as v3's full keyring did. A revoked or frozen device holds only what it held: rotation cuts it off from new content.
- **When to rotate** (the membership state carries `rotation_due`, set by any of these since the last `epoch` statement): a revocation takes effect, a device is frozen, a kit replacement takes effect (the old kit held every root), or an admin suspects a root exposed. An admin client rotates as soon as it sees `rotation_due`; the node prompts when only the kit can. Rotation needs no format change, so device, kit and root compromises never force a v5; only a break of a primitive does.
- **Commits are bound to an epoch's membership state** (`members`, `members_head` in the commit): the commit's epoch must be the epoch of that state. The service accepts a commit only in the **current** epoch (409 otherwise: the writer reopens the keyring, re-seals its new packs and retries), so no content is written under a root a revoked device holds. Recovery checks the binding and, as far as it can without the service's honesty, the order: once a commit of epoch e is accepted, a later-cursor commit of an older epoch is rejected.
- Old content stays under old roots (rotation protects new content; it cannot un-expose what a compromised holder already read). Re-encrypting old chunks under a new epoch during checkpoint repacking is possible later without a format change (chunks and packs carry their epoch) and is not part of v4.

## Object format (unchanged from v3 but for labels and the 32-byte vault ID)

Designed against the measured mix of a real Stitch store (one node's, 2026-10-27, stats only, nothing read or copied): 19,476 files, 1.62 GB; records p50 610 B / p99 21 KB, transcript segments p50 13 KB / p99 193 KB, blobs p50 4.8 KB / p99 3 MB, max 14 MB; only 55 files of 4 MiB or more, but 21% of the bytes. Scaled to 100 GB that is ~1.2M items.

- **Items** (a record, transcript segment, blob or file, `kind` informational) are cut into **chunks** by FastCDC (v2020; min 1 MiB, average 4 MiB, max 16 MiB). Items up to 1 MiB are one chunk. An edit re-uploads only the chunks around it.
- **Chunk ID** = HMAC(dedup key, `chunk` ‖ NUL ‖ SHA256(plaintext)): vault- and epoch-keyed, kind-free; nothing is comparable across vaults or epochs.
- **Sealed chunk** = 12-byte random nonce ‖ ChaCha20-Poly1305(frame), key = HMAC(aead key, `stitch vault chunk key v4\n{epoch}\n{id}\n`), AAD `stitch vault chunk v4\n{vault}\n{epoch}\n{id}\n`. Frame = data ‖ 0x80 ‖ zeros to the **Padmé** length of len+1. Opening checks AEAD, padding and the keyed ID.
- **Pack** = sealed chunks back to back, zero filler, then the sealed **index** (`{version: 4, chunks: [{id, offset, length}]}`, key `stitch vault pack index key v4\n{epoch}\n{pack}\n`, AAD `stitch vault pack index v4\n{vault}\n{epoch}\n{pack}\n`). The whole object is padded to a Padmé length. A pack closes when the next chunk would pass **16 MiB**; objects are at most 40 MiB. Pack IDs are random. All chunks of a pack are of the pack's epoch.
- **Manifest**: encrypted JSON `{version: 4, entries: [{name, item}]}`, `item` = `{kind, size, chunks: [chunk IDs]}` or `null` (a tombstone), stored as a chunk in one of its commit's packs. Items name chunk IDs, never locations.
- A writer keeps the set of chunk IDs already in the vault (per epoch) and packs only new chunks.

Pack size, upload and ranged-read reasoning are as in v3 ([vault-protocol-v3.md](vault-protocol-v3.md), *Object format*).

## Membership

A hash-chained log of statements; one signed-text shape for all:

```
stitch vault member v4\n{vault}\n{seq}\n{previous}\n{action}\n{signer}\n{device}\n{role}\n{through}\n{epoch}\n{anchor}\n{at}\n{target}\n{cosigner}\n{commitment}\n{link}\n{public}\n{seal}\n
{to}\t{sealed}\n   (one line per envelope, sorted by `to`)
```

- `signer`, `device`, `anchor`, `cosigner`: key IDs (64 hex) or empty; `previous`, `commitment`: 64 hex or empty (`previous` of seq 1 is 64 zeros); `link`: 64 b64u or empty; `public`: the dual public signing key (2646 b64u) of the identity the statement introduces, else empty; `seal`: its X-Wing public key (1622 b64u), else empty; `sealed`: 1563 b64u. JSON adds `signature` and `cosignature` (dual, 4498 b64u, or empty without a co-signer).
- `genesis` (seq 1): `signer` = `anchor` = key ID of `public`, and the vault ID = `SHA256("stitch vault id v4\n" ‖ public)`; `seal` the kit's X-Wing key; `epoch` 1, `commitment`; one envelope, to `kit` (deterministic).
- `add`: `device` = key ID of `public`, `role` (`admin`, `writer`, `reader`), `seal`; one envelope to the device with the current root. Admission rules as v3: an admin added by an admin device alone is admitted as a writer and promoted at `at + 7 d` (cancellable); at once when the kit signs or co-signs, or two admins co-sign under `approvals2`.
- `revoke`: `device`, `through` (its last valid commit sequence). Sets `rotation_due` when it takes effect.
- `epoch`: `epoch` = e+1, `commitment`, `link`, envelopes to `kit`, `nextkit` (while a replacement is pending) and exactly every current device. Clears `rotation_due`.
- `anchor`: kit replacement: `anchor` = key ID of `public` (the new kit's dual key), `seal` its X-Wing key, one deterministic envelope to `kit` with the current root. Delayed. When it takes effect, the old kit stops signing and `rotation_due` is set.
- `settings`, `delete`, `cancel`, `freeze` (sets `rotation_due`), `unfreeze` (one envelope to the device with the current root): as v3.

**Who may sign:** the current anchor (the kit) or a current admin device, with a valid dual signature (and a valid dual co-signature by a distinct admin or the kit when `cosigner` is set). **Who posts:** an admin device with its own credential; the service checks both signatures, the chain, the transition and the public-key checks, applies revocations to credentials, and never authors a statement. The local bootstrap token (`ADMIN_TOKEN`, `LOCAL_PROTOTYPE` only) posts a vault's genesis and admits its first admin.

**Delayed destructive actions, pending list, freeze, times** (±5 minutes of the service clock, not before the previous statement), **`GET /members`'s `{members, pending, deleted}`**, and the kit's recovery after rotation: as in v3, with the changes above (the kit opens its newest envelope and walks the links). `kit_envelope_problems` becomes **key problems**: a device recomputes every kit and `nextkit` envelope and every history link whose roots it holds, and reports statements where they differ.

**What this protects:** commits by keys never admitted, statements by non-admins, and content after a rotation are rejected or unreadable for revoked devices; a forged statement needs both signature schemes broken. A revoked device and a colluding service can still present a forked log from before the revocation; callers pin `minimum_members`.

## Commits and device chains

```
stitch vault commit v4\n{vault}\n{epoch}\n{device}\n{sequence}\n{previous}\n{manifest}\n{members}\n{members_head}\n
{pack}\t{digest}\t{size}\t{index_offset}\t{index_length}\t{epoch}\n   (one line per new pack, sorted by ID, 1..=1024)
uses\t{pack}\n   (existing packs the manifest's items reuse chunks from, sorted, 0..=1024)
```

As v3, plus: `device` is the signer's key ID; `members` is the membership length the writer verified and `members_head` that statement's hash; the commit's epoch (and each new pack's) must be the epoch at `members`, the device must be a current writer there, and `members` never decreases along a device's chain. The service additionally requires `members_head` to match its log and the epoch to be the current one. Commit JSON is at most **512 KiB**. A device publishes its commits in order; retrying is idempotent (byte-identical, the signature being deterministic); its head is local durable state.

Names, item placement rules (`uses`, checkpoint packs), cross-device order by global cursor, and what the service never sees: as v3.

## Checkpoints, retention and GC

```
stitch vault checkpoint v4\n{vault}\n{cursor}\n{manifest}\n{manifest_epoch}\n{signer}\n{members}\n{members_head}\n
{pack}\t{digest}\t{size}\t{index_offset}\t{index_length}\t{epoch}\n   (every pack the state needs, sorted, up to 100,000)
```

Dual-signed by the anchor or a current admin (judged at `members`). Routes, `settings`, the GC switch and fault injection as v3; the GC rule, retention and repacking are documented with the hosted service. There is no per-item erase.

## Service routes

**Authentication:** signed requests only in production (`SIGNED_AUTH`):

```
x-vault-auth: {key ID}:{unix ms}:{dual signature}
M = "stitch vault request v4\n{vault}\n{METHOD}\n{path?query}\n{unix ms}\n{x-content-sha256 or empty}\n"
```

Accepted within ±5 minutes and **once**: the service spends `{key ID}:{unix ms}:{SHA256(M)}` in a nonce table kept for twice the window (clients make their times strictly increase). The key is authorized by its standing in the membership log (role, not revoked or frozen); the anchor may read and post membership statements. The header is ~4.6 KB.

*Why dual here too:* the service holds every device's Ed25519 public key; after an Ed25519 break, Ed25519-only request auth would let anyone act as any device toward the service (read all ciphertext, fill the quota, revoke credentials with an admin's key, trigger GC). It could not forge content or membership (those need ML-DSA too), so the risk is availability and metadata, not confidentiality; the cost is one ML-DSA-65 verification and ~4.5 KB per request. Recommended: dual; see the open questions for a token alternative.

Routes are those of v3 (`/members` (now paged), `/devices`, `/objects`, `/commits`, `/checkpoints`, `/gc`, the test-only `/clock`), with the v4 checks above:

- `POST /members`: verifies both signatures (and co-signatures), chain, transition, public-key checks; statement JSON ≤ 512 KiB (409/413 otherwise).
- `GET /members?after=N&through=H`: pages up to 8 MiB, `{head, members, pending, deleted}`; the first page pins `head`, later pages ask for exactly that prefix (as `/commits`).
- `POST /commits`: as v3, plus `members`/`members_head` against its log and the current epoch (409).
- `PUT /objects/{id}`, `GET /objects/{id}` (ranged), quota and repack room, device enrollment and credential revocation, the concurrency and crash-consistency design (reservations, create-only R2 puts, leases, fault injection): unchanged from v3 ([vault-protocol-v3.md](vault-protocol-v3.md), *Service routes* and *Service concurrency and crash consistency*).

## Recovery

As v3 (verify the membership log, read commits through a cursor, check each commit's signature, signer standing and chain, index and manifest reads, staged inert output, `rejected`/`incomplete`/`missing`, limits), with:

- dual verification of every statement, commit and checkpoint;
- the keyring from the newest opening envelope plus the history links, every root checked against its commitment;
- each commit's epoch checked against its `members` state, and the epoch order rule (*Epochs and rotation*);
- `MAX_LOG_BYTES` and paging for the larger log.

What a malicious service can still do is unchanged (older prefix unless pinned, withholding unpinned devices' newest commits, cross-device order, metadata).

## Limits and sizes

Measured with the encodings above (JSON, compact):

| Object | v3 | v4 |
|---|---|---|
| `genesis` | ~1 KB | ~11 KB |
| `add` (co-signed) | ~0.8 KB (~1 KB) | ~11 KB (~15.5 KB) |
| `freeze`, `cancel` | ≤ 2 KiB | ~5 KB (cap 8 KiB) |
| `epoch`, 3 / 10 / 64 / 258 envelopes | grows with members × epochs | ~10 / ~22 / ~111 / ~431 KB, any number of epochs |
| commit, 1 pack | ~0.7 KB | ~5.2 KB |
| commit, 1024 packs + 1024 `uses` | ~297 KiB (over v3's own 256 KiB cap) | ~296 KiB |
| request auth header | ~0.2 KB | ~4.6 KB |

New limits:

- `MAX_COMMIT` = **512 KiB** (v3's 256 KiB could not hold its own maximum; this leaves headroom). `GET /commits` pages stay 100 entries; the client bounds a page at 100 × `MAX_COMMIT`.
- `MAX_STATEMENT` = **512 KiB** (a rotation to 256 devices plus both kits is ~431 KB); `MAX_MEMBERS` stays 256.
- Membership budget (service): ordinary statements 1024 and **32 MiB** (was 6 MiB); cancel and freeze ≤ **8 KiB** each and kit-signed statements (**32 MiB**) remain possible after it is spent; 3072 statements in all. Client: `MAX_LOG` 3072, `MAX_LOG_BYTES` = **80 MiB** (was 24 MiB), read in pages.
- Envelope `sealed` exactly 1563 characters (v3 allowed up to 8192 hex, which the all-roots plaintext would outgrow after ~37 epochs with X-Wing ciphertexts).
- Unchanged: packs 40 MiB, 1024 packs and 1024 `uses` per commit, 100,000 packs per checkpoint, names 1..=1024 bytes, recovery `Limits`.

## Known-answer vectors

`crates/stitch-vault/fixtures/crypto-v4.json` replaces `crypto-v3.json`, generated by a Node script kept next to it (`crypto-v4.mjs`, `node:crypto` only), so the independent implementation is OpenSSL's and the repository can regenerate and re-check it. Verified on this machine with Node 26.13.1 / OpenSSL 4.1 against `ml-kem` 0.3.3, `ml-dsa` 0.1.2 and `x-wing` 0.1.1: ML-DSA-65 public key from ξ, ML-KEM-768 encapsulation key from `d ‖ z`, X-Wing public key from its 32-byte key (SHAKE256 expansion, then PKCS#8 seed imports), Node decapsulating a Rust ML-KEM ciphertext, Node recomputing the X-Wing shared secret from ML-KEM decapsulation + X25519 + SHA3-256, and Node verifying Rust ML-DSA-65 signatures (empty context, and with a context) all agree.

- **Computed by Node, checked by Rust:** kit and device HKDF outputs; Ed25519, ML-DSA-65 and X-Wing public keys from the seeds (PKCS#8 seed-only imports); key IDs and the vault ID; kit text and checksum; epoch subkeys, chunk ID, chunk key, Padmé frame and AEAD (as v3); the root commitment; a history link; a request signing text.
- **Produced by Rust, checked both ways:** a kit envelope (deterministic: Rust must reproduce it byte for byte; Node decapsulates it with `crypto.decapsulate` + X25519 + SHA3-256 and opens it); dual signatures over a fixed statement and commit (deterministic: Rust reproduces both halves; Node verifies both). Node cannot make them itself: `node:crypto` has no derandomized ML-KEM encapsulation and signs ML-DSA hedged only.
- The primitives' own known answers (FIPS 203/204 and Wycheproof in `ml-kem` and `ml-dsa`, the X-Wing draft's vectors in `x-wing`) are those crates' tests; ours pin the composition.

## Dependencies

- `ml-kem` 0.3.3 (in `Cargo.lock` already, through the SSH stack; 0.3.4 is out): `DecapsulationKey768::from_seed(Seed /* 64 bytes d‖z */)` is FIPS 203 KeyGen_internal; `to_seed()` round-trips; `EncapsulationKey::new` performs the encapsulation-key check; `encapsulate_deterministic(&m)` is Encaps_internal (public, doc-hidden unless `hazmat`).
- `ml-dsa` 0.1.2 (new; RustCrypto, pure Rust, MSRV 1.87): `SigningKey::<MlDsa65>::from_seed(&xi)` is FIPS 204 KeyGen_internal; `signature::Signer::sign` on `SigningKey` is the deterministic variant with an empty context, the one this spec uses (a context string needs the doc-hidden `expanded_key()`); `VerifyingKey::encode/decode`, `verify_with_context`. Enable `zeroize`; drop the default `pkcs8`/`getrandom` features.
- `x-wing` 0.1.1 (new; RustCrypto, matches the draft's wire format since -06, unchanged through -11): `DecapsulationKey::new(&[u8; 32])`, `encapsulation_key().to_bytes()` (1216), `encapsulate_deterministic(&[u8; 64])`, `decapsulate`. Enable `zeroize` and `hazmat`.
- `fips204` 0.5.0 (`KG::keygen_from_seed(&xi)`, `try_sign_with_seed`) is the alternative ML-DSA crate; one RustCrypto stack (ml-kem, x-wing, ml-dsa share `hybrid-array`, `sha3`, `shake`, `module-lattice`) is preferred.
- All pure Rust and `no_std`-capable: nothing new to build for the Apple targets, but `just check-apple` must pass when the code lands.

## Open questions for review

1. **X-Wing vs an explicit combiner.** This spec uses X-Wing's combiner (a standard, analysed, with vectors and a maintained crate) and binds the whole `ct ‖ pk` in our HKDF on top. The alternative is our own `HKDF(ss_mlkem ‖ ss_x25519 ‖ ct_mlkem ‖ eph_x25519 ‖ recipient_pk)` from `ml-kem` and `x25519-dalek` directly (no `x-wing` dependency, but a bespoke construction to review). Recommendation: X-Wing.
2. **Deterministic vs hedged ML-DSA.** Deterministic keeps byte-identical retries, content-keyed replay tables and reproducible vectors; FIPS 204 prefers hedged signing against fault and side-channel attacks on signing devices. Hedged would need the doc-hidden `expanded_key().sign_randomized` (with a context string available then) and signature-independent idempotence everywhere (already true for chains).
3. **Encoding.** base64url for bulky fields saves a quarter of the bytes over hex; hex everywhere is simpler and matches v3. Either way the signing text is ASCII without tabs or newlines in fields.
4. **Request auth cost.** Dual-signed requests (recommended) cost ~4.6 KB and an ML-DSA verification per request; a recovery making thousands of ranged reads adds megabytes of headers. Alternative: a dual-signed request obtains a short-lived (minutes) service-MACed session token, used for reads only; mutations stay per-request dual-signed.
5. **The service's ML-DSA-65 and ML-KEM key checks.** The Worker must verify ML-DSA-65 (statements, commits, checkpoints, requests) and validate ML-KEM-768 keys; whether its runtime's WebCrypto offers them or it needs a vetted pure-JS/WASM implementation is to be settled with the service.
6. **Strict current-epoch commits.** Refusing commits from the previous epoch makes a writer mid-upload during a rotation re-seal and re-upload its packs. A short grace (accept the previous epoch for a few minutes, never from a device revoked or frozen since) trades a little exposure for less churn.
7. **History links vs full-keyring envelopes.** Links make rotation O(members) and envelopes fixed-size; a new device can still read all history (as v3). Should a new device instead start at its own epoch (a future per-device history policy)? Links allow that later by withholding nothing but the walk; the format does not change.
8. **Kit text.** 150 hex characters is long to transcribe; a grouped base32 (Crockford) form with a stronger checksum would be friendlier. Format-only; decide before freezing.
9. **Membership log growth.** 3072 statements and 80 MiB are lifetime caps; rotations with many devices use the budget fast. A signed membership checkpoint (a compacted state, dual-signed by the kit or two admins) would bound it; not in v4 unless the room wants it.
10. **Re-encrypting history after a compromise** (repacking old chunks under the newest epoch) is left out (see *Epochs and rotation*); confirm it can wait.

## Required before production

External crypto and security review of v4 and frozen test vectors; an account layer; independently authenticated administration and recovery; production measurement of checkpoint and GC cost (now with larger metadata); independent service disaster recovery; the real node sync adapter and UI; account, billing and distribution policy.
