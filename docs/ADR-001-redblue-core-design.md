# ADR-001: redblue core design: file sealing library and CLI

**Status:** Accepted
**Date:** 2026-12-04
**Deciders:** Michael Wildpaner ([@lambdanature](https://github.com/lambdanature))
**Issue:** [#1](https://github.com/lambdanature/redblue/issues/1)

This record covers the first deliverable of issue #1: the general-purpose
`redblue` library and the `redblue` command. The redb storage layer,
`redblue-redb`, is a later deliverable under the same issue and will get its
own ADR.

## Context

Archived files rot: bits flip, copies get cut short, media fail. Many file
formats check parts of themselves (redb, for example, checksums individual
structures as it reads them), but nothing checks a file as a whole. We want
a way to detect corruption in archived files using nothing but the file
itself, so an archive can still be checked years later with no catalog,
sidecar file or database at hand.

Issue #1 proposes sealing a file by appending a small trailer, the **LUE**
(Lock-Up Epilogue), that holds a BLAKE3 digest of every byte before it.
Three requirements follow from the goal:

1. **Embedded.** The digest lives inside the file. A digest stored anywhere
   else can be lost or separated from the data.
2. **Cryptographic.** Any change, in any number of bits and any pattern,
   must change the digest. BLAKE3 gives that; a non-cryptographic checksum
   does not promise it for every error pattern.
3. **Self-invalidating.** A stale digest must never be mistaken for a valid
   one.

**Threat model: corruption only.** This gives no tamper resistance: anyone
who can change the file can rewrite the digest. "Cryptographic" means
detection strength, not security.

Forces that shaped the decisions below:

- **The format is forever.** Once files are sealed and archived, the
  trailer layout and its identifiers cannot change without orphaning them.
  It must also leave room for future versions.
- **redb moves fast.** redb has released a new major version every 7 to 8
  months (3.0 in Aug 2025, 4.0 in Apr 2026, 5.0 in Nov 2026), and its types
  appear in any redb integration's public API.
- **The tool must survive damaged input.** Its job is to look at broken
  files. It must report errors, never crash, and never certify a wrong
  seal as valid.
- **Scripts are the main users of the CLI.** Backup jobs and scrubbers
  (jobs that re-check archived files on a schedule) act on exit codes, so
  those codes are a public contract.
- **Files are usually in the page cache** (owner's expectation), so reading
  them is cheap; robustness matters more than raw hashing speed.

## Decision

### 1. Crates

One Cargo workspace in this repo, with separately versioned crates:

| Crate | Path | What | Status |
| --- | --- | --- | --- |
| `redblue` | `crates/redblue` | Library: seal, verify, unseal any file | Built |
| `redblue-cli` | `crates/redblue-cli` | Installs the `redblue` command | Built |
| `redblue-redb` | `crates/redblue-redb` | redb `StorageBackend`, built on `redblue` | Next, own ADR |

`redblue` depends only on `blake3` and the standard library, knows nothing
about any storage system, and should rarely need a breaking release.
Integrations such as `redblue-redb` are built on it and follow the
versions of the system they integrate. All three names were free on
crates.io on 2026-12-04. Publishing is a separate decision for the owner.

### 2. Trailer format: LUE version 1

64 bytes at the end of the file:

| Offset in trailer | Size | Field |
| --- | --- | --- |
| 0 | 16 | `redblue-schema-uuid` (v1): `f42a1511-f45e-4172-ba68-335984a5cf44` |
| 16 | 32 | BLAKE3 digest of all preceding bytes of the file, schema UUID included |
| 48 | 16 | `redblue-fingerprint-uuid`: `a5a6b59f-bb54-460e-9d4c-950e49076d4c` |

- UUIDs are stored as their 16 raw bytes in RFC 4122 (big-endian) order.
- The UUID values are final from the first release.
- The digest covers the file's original content plus the schema UUID: every
  byte before the digest. Equivalently, the BLAKE3 hash of the file without
  its last 48 bytes equals the 32 bytes that precede the final 16, which any
  tool can check:

  ```sh
  head -c -48 FILE | b3sum --no-names            # computed digest
  tail -c 48 FILE | head -c 32 | xxd -p -c 32    # stored digest
  ```

### 3. Versioning

The version is implied by the UUIDs; there are no version or algorithm
fields.

- `redblue-fingerprint-uuid`, the last 16 bytes of the file, is the same in
  every version. It says "this is a redblue trailer".
- `redblue-schema-uuid` changes with each LUE version. It names the layout
  and hash algorithm; the value above is version 1's.
- **Trailer length is set per version:** either fixed by the version (version
  1: 64 bytes, BLAKE3 only) or, for a future version that needs it, given by
  a reverse varint (a length read backwards from its end) just before the
  fingerprint UUID.
- A reader keeps a table of the versions it knows (schema UUID and trailer
  length) and looks for each schema UUID at that version's offset.
- `seal` always writes the current version, today version 1.

### 4. Recognising a seal: five outcomes

Every check of a file's end lands in one of five outcomes, checked in this
order:

| Fingerprint UUID (last 16 bytes) | Schema UUID at a known version's offset | Outcome |
| --- | --- | --- |
| exact | exact; digest matches | **valid** |
| exact | exact; digest does not match | **corrupt**: the file changed |
| exact | not exact, but one known schema UUID matches at least 8 of its 16 bytes | **damaged seal**: not sealed, possibly a corrupt seal |
| exact | no known schema UUID close | **unsupported version**: sealed by a newer redblue |
| not exact | for some known version, at least 16 of the 32 UUID bytes match | **damaged seal** |
| anything else, including files shorter than every known trailer | | **not sealed** |

"Matching bytes" means: compare position by position and count equal
bytes; which bytes survive does not matter. A random file reaches 16
matches with negligible probability, and two different random schema UUIDs
share almost no bytes, so a future version's seal is not mistaken for a
damaged version 1 seal.

A file shorter than 64 bytes that ends in the fingerprint UUID matches the
"unsupported version" row (it may be a future, shorter trailer), so `seal`
refuses it. This is the implemented behaviour.

### 5. Library behaviour (`redblue`)

Public API: `seal`, `verify` and `unseal` on a path, and `seal_file`,
`verify_file` and `unseal_file` on an already-open `std::fs::File` (the form
`redblue-redb` will build on). `verify` returns a `Status` (`Valid`,
`Corrupt`, `DamagedSeal`, `UnsupportedVersion`, `NotSealed`); failures are
an `Error` (`AlreadySealed`, `NotSealed`, `DamagedSeal`,
`UnsupportedVersion`, `Io`). The constants `SCHEMA_UUID_V1`,
`FINGERPRINT_UUID` and `LUE_V1_LEN` are public.

- **Seal.** Valid or corrupt: `AlreadySealed`. Damaged seal: `DamagedSeal`,
  so a second trailer is never stacked on a broken one. Unsupported
  version: `UnsupportedVersion`. Not sealed: hash the content plus the
  schema UUID, append the 64-byte LUE with one write, and sync it to disk
  (`sync_all`). **If the write or the sync fails, the file is cut back to
  its original length**, so no fragment of a trailer is left for a later
  seal to cover.
- **Verify.** Returns one of the five outcomes and never changes the file.
  Only the valid/corrupt cases read the whole file. I/O failures are
  errors, not outcomes.
- **Unseal.** Valid or corrupt: truncate the trailer and sync, which gives
  back exactly the bytes that were sealed (for a corrupt file, the content
  as it is now). Damaged seal: `DamagedSeal`, because it is not certain the
  last 64 bytes are a trailer; the error tells the user how to cut them off
  by hand (`truncate -s -64 FILE`). Unsupported version:
  `UnsupportedVersion`, because this reader does not know the trailer's
  length. Not sealed: `NotSealed`. Unseal does not check the digest first;
  a caller who wants that calls verify.
- **Regular files only.** Directories, named pipes and devices are refused
  with an I/O error, checked before opening (opening a named pipe would
  block).
- **Locking.** The core takes no locks. Callers make sure nobody writes the
  file while it is sealed or unsealed. `redblue-redb` will use redb's own
  lock.
- **Crash while sealing.** A torn write that leaves the schema UUID but not
  the fingerprint UUID usually reaches 16 matching bytes and reports
  "damaged seal". A torn write that keeps both UUIDs but not the full digest
  reads as "corrupt". Both are the safe direction.
- **Hashing.** Plain buffered reads into a single-threaded BLAKE3 hasher.
  A file that shrinks while it is hashed gives an `UnexpectedEof` error,
  never a crash or a short digest.
- **API stability.** `Error` is `#[non_exhaustive]`, so new failure kinds
  are not breaking changes. `Status` is exhaustive: the five outcomes are
  part of the format's contract, and a sixth would need a major version.

### 6. CLI (`redblue-cli`, command `redblue`)

- `redblue seal FILE...`, `redblue verify FILE...`, `redblue unseal FILE...`.
  Each takes one or more files and processes all of them even if some
  fail, and even if stdout or stderr is closed.
- Output: one line per file on stdout, `<path>: <result>`, where the result
  is `valid`, `corrupt`, `not sealed (possibly corrupt seal)`, `unsupported
  version` or `not sealed` for verify, and `sealed` / `unsealed` for the
  others. Errors go to stderr as `redblue: <path>: <error>`. `--quiet` / `-q`
  prints nothing; only the exit code counts.
- Exit codes:

  | Code | `verify` | `seal`, `unseal` |
  | --- | --- | --- |
  | 0 | all files valid | every file succeeded |
  | 1 | at least one corrupt | |
  | 2 | at least one not sealed | |
  | 3 | a file could not be checked (I/O error) | at least one failed |
  | 4 | at least one damaged seal | |
  | 5 | at least one unsupported version | |
  | 64 | usage error (`EX_USAGE`) | usage error |

  With several files the most serious result wins, in the order 3, 1, 4,
  5, 2, 0. Error ranks first because it means a file could not be checked
  at all. The numbers are not in severity order so that 0 to 3 kept the
  meanings they had before codes 4 and 5 were added.
- Usage errors exit with 64 rather than the argument parser's default of 2,
  which would clash with "not sealed". `--help` and `--version` exit 0.
- A sealed file that was cut short has no recognisable trailer and reports
  "not sealed" (exit 2). `--help` and the README say so: for archives
  known to be sealed, a scrubber must treat any non-zero exit as a problem.

## Options Considered

### Decision A: crate layout

#### Option A1: one crate, `redblue`, with an off-by-default `redb` feature

| Dimension | Assessment |
| --- | --- |
| Complexity | Low: one crate to publish and document |
| Cost | Low |
| Stability | Poor: redblue's major version follows redb's (about every 7 to 8 months) |
| Familiarity | High: a common Rust pattern |

**Pros:** one name to find and install; users opt in with a feature flag.
**Cons:** breaking releases for file-only users whenever redb has one; every
future integration adds another feature and another reason for breaking
releases.

#### Option A2: separate crates `redblue`, `redblue-cli`, `redblue-redb` (chosen)

| Dimension | Assessment |
| --- | --- |
| Complexity | Medium: several crates in one workspace |
| Cost | Low |
| Stability | Good: the core is insulated from redb's release cadence |
| Familiarity | High |

**Pros:** the core can stay stable for years; each integration tracks its
own storage system; file-only users never pull in redb; the CLI's
dependencies (clap) stay out of the library.
**Cons:** more crates to publish; users add two dependencies for redb
support.

### Decision B: how the digest is computed

#### Option B1: plain buffered reads, one thread (chosen)

| Dimension | Assessment |
| --- | --- |
| Complexity | Low |
| Cost | Only the `blake3` dependency |
| Speed | A few GB/s on one core; usually faster than the storage |
| Robustness | High: a shrinking file gives an error |

**Pros:** portable, no `unsafe`, cannot crash on a file that changes under it.
**Cons:** leaves speed unused on fast storage with large files.

#### Option B2: memory-map the file and hash on all cores

| Dimension | Assessment |
| --- | --- |
| Complexity | Medium |
| Cost | `unsafe`, more dependencies (memmap2, rayon) |
| Speed | Several times faster on large files on fast storage |
| Robustness | Poor: the process crashes (SIGBUS) if the file is shortened while mapped |

**Pros:** fastest.
**Cons:** crashing on a damaged or shrinking file contradicts the purpose of
the tool.

#### Option B3: B1 by default, B2 behind an opt-in `parallel` feature

Deferred. It can be added later without changing the API or the format.

### Decision C: recognising a seal

#### Option C1: both UUIDs must match exactly, else "not sealed" (issue #1's original rule)

| Dimension | Assessment |
| --- | --- |
| Complexity | Low |
| Safety | Poor |

**Cons:** a flipped bit in a UUID makes `seal` stack a second trailer on the
broken one, which then verifies as valid while the broken bytes stay in
the content.

#### Option C2: the fingerprint UUID alone decides

| Dimension | Assessment |
| --- | --- |
| Complexity | Low |
| Safety | Good |

**Cons:** cannot tell "no seal" from "seal damaged", and cannot tell a
damaged seal from a newer version's seal.

#### Option C3: outcomes by how much of the trailer survives (chosen by the owner)

| Dimension | Assessment |
| --- | --- |
| Complexity | Medium: byte-matching thresholds |
| Safety | Good: never stacks trailers, never mistakes a newer seal for damage |

**Pros:** five distinct, actionable outcomes; damaged trailers and future
versions are both recognised.
**Cons:** more rules to explain and test; the thresholds (8 of 16, 16 of 32)
become part of the contract.

### Decision D: where the version lives

#### Option D1: schema UUID first, fingerprint UUID last (chosen)

The constant fingerprint sits at the very end; a reader finds it first,
then looks for each known schema UUID at that version's offset.

#### Option D2: swap them, so the last 16 bytes name the version

A reader would learn the version from the last 16 bytes and parse the rest
from there. Considered and reverted by the owner, keeping the constant
fingerprint at the very end of every redblue file.

#### Option D3: one fixed 64-byte layout for every version

Simplest, but caps every future digest at 32 bytes. Rejected in favour of
a per-version length, with a reverse varint when a version needs a
variable length.

### Decision E: scope of the first deliverable

#### Option E1: core library and CLI first, `redblue-redb` as a second PR under #1 (chosen)

Ships something usable quickly and does not block on redb questions that
are still open (what a stock redb writer does with a sealed file, which
byte ranges redb's locks touch).

#### Option E2: everything at once

Blocks on those open questions; a larger first change to review.

## Trade-off Analysis

- **Stability over convenience.** Separate crates cost an extra dependency
  for redb users, but they protect the core's promise: a format and an API
  that rarely change. Since the trailer must stay readable for as long as
  archives exist, that promise matters more than a one-line install.
- **Robustness over speed.** Single-threaded buffered hashing is slower on
  large files on fast storage, but a tool built to inspect damaged files
  must never crash on them. Files are usually in the page cache, and
  parallel hashing can be added later without touching the format.
- **Precision over simplicity in recognising seals.** Five outcomes and two
  byte-matching thresholds are more to explain than "sealed or not", but
  they close the one path to a wrong "valid" (stacked trailers) and make
  future versions safe to introduce.
- **Exit codes as a contract.** Keeping 0 to 3 stable and adding 4 and 5
  makes the numbers non-monotonic; the explicit ranking (3, 1, 4, 5, 2, 0)
  is documented in `--help` instead.

## Consequences

**Easier:**
- Checking any archived file from a script, with or without redblue
  installed.
- Adding storage-system integrations without disturbing the core.
- Introducing a new LUE version: old readers report "unsupported version"
  rather than "damaged" or "not sealed", and refuse to seal or unseal.

**Harder:**
- The trailer layout, UUID values, matching thresholds and exit codes are
  now public contracts; changing any of them is a breaking change.
- A cut-short sealed file is indistinguishable from a never-sealed one
  (both "not sealed"); scrubbers must know which files they expect to be
  sealed.
- Without a storage-system integration, nothing removes the seal when
  another program changes the file; users must unseal before editing.

**To revisit:**
- Parallel hashing behind an opt-in feature, if hashing speed becomes a
  bottleneck.
- Whether a file shorter than 64 bytes ending in the fingerprint UUID
  should be "unsupported version" (implemented) or "not sealed".
- `redblue-redb` design, in its own ADR: open questions from issue #1
  (stock redb writer behaviour, lock ranges, supported redb versions,
  where encryption fits).

## Action Items

1. [x] `redblue` library: trailer classification, verify, seal, unseal.
2. [x] `redblue` command with the exit codes above.
3. [x] Fixes from the final review: cut back a failed seal, survive a closed
       output pipe, refuse non-regular files, `#[non_exhaustive]` on `Error`.
4. [ ] Open a pull request for branch `1-self-sealing-trailer`, linked to #1.
5. [ ] README: install with `cargo install --path crates/redblue-cli` until
       the crate is published.
6. [ ] CI that also builds on the declared minimum Rust version (1.85).
7. [ ] Small cleanups: `blake3` listed twice in `crates/redblue/Cargo.toml`;
       a larger read buffer for hashing; check writability before hashing
       in `seal_file`.
8. [ ] ADR-002: `redblue-redb`.
