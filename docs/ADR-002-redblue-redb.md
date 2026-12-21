# ADR-002: redblue-redb: a sealing storage backend for redb

**Status:** Accepted
**Date:** 2026-12-05
**Deciders:** Michael Wildpaner ([@lambdanature](https://github.com/lambdanature))
**Issue:** [#1](https://github.com/lambdanature/redblue/issues/1)
**Builds on:** [ADR-001](ADR-001-redblue-core-design.md) (trailer format, `redblue` core library)

## Context

ADR-001 defined the LUE trailer and the `redblue` library that seals,
verifies and unseals any file. A sealed redb file cannot be used by redb
directly: redb checks that the file length matches its region layout. To
keep redb databases sealed while they are in use, redblue needs a redb
storage backend (`StorageBackend`) that hides the trailer from redb, removes
it before redb changes the file, and can put a fresh one back on close.

**First user: fileset** (part of [irsync](https://irsync.org/)). fileset
checksums a whole directory tree into a manifest, `PATH/.fileset.redb`,
which lives inside the tree and travels with it. `init` and `update` write
it (a single writer) and compact it before closing; `check` and `list` open
it read-only, possibly from read-only media. The seal protects the manifest
after it has been copied, moved or archived: a silently corrupted manifest
would mislead every later `check`. In fileset, readers never overlap with
the writer.

**Requirement beyond fileset:** other applications must be able to use
redblue-redb safely with readers and a writer open at the same time.

### What redb 5.0.1 does (checked in its source and pinned by tests)

- **Storage interface.** `StorageBackend` has `len`, `read`, `set_len`,
  `sync_data`, `write`, `close` and byte-range lock methods
  (`try_lock_range`, `try_lock_shared_range`, `lock_range`,
  `lock_shared_range`, `unlock_range`, `query_lock_range`). There is no open
  or mode callback. redb calls `close` exactly once and never touches the
  backend afterwards. `Builder::create_with_backend` opens for writing,
  `Builder::open_read_only_with_backend` for reading.
- **redb's own file backend is public:** `redb::backends::FileBackend::new(File)`.
- **Concurrency modes** (`ConcurrencyMode`, set on the `Builder`):
  - `ExclusiveWriter` (default): a writer locks the whole file and excludes
    every other process; read-only handles exclude writers.
  - `SingleWriter`: one writer; read-only handles in other processes stay
    open and follow its commits.
  - `MultiWriter`: several writers, one write transaction at a time.
  The last two need byte-range locks (Linux, Apple platforms, Windows).
- **Lock ranges.** redb locks the header (`0..DB_HEADER_SIZE`), bytes near
  offset 2^62 (`LOCK_BASE = 1 << 62`), and whole-file or open-ended ranges.
  None targets the end of the file. `LOCK_BASE + 896 .. LOCK_BASE + 1024` is
  reserved for storage backends (`BACKEND_LOCK_RANGE`). redb's own
  `FileBackend` uses byte `LOCK_BASE + 897` of it on Windows, and on Windows
  its lock methods refuse any range that overlaps `BACKEND_LOCK_RANGE`. On
  Linux and macOS redb's range locks belong to each open file
  (`F_OFD_SETLK`), so two handles in one process conflict like two
  processes.
- **Without range locks** (platforms other than Linux, Apple and Windows,
  or file systems that refuse them, such as some NFS and FUSE mounts), redb
  carries on without them in `ExclusiveWriter` mode and refuses the two
  shared modes.
- **A writable open always writes the header** immediately
  (`begin_writable`), and again on close, even if no transaction runs. In
  the shared modes this first write happens while redb holds its header
  lock exclusively; starting a read transaction takes that lock shared.
- **Header.** Bytes 0..9 are the magic number; byte 9 is the god byte, whose
  bit `0x02` (`RECOVERY_REQUIRED`) is set while the file needs repair.
- **Closing.** `Database::close()` and `ReadOnlyDatabase::close()` return a
  `Result`; dropping a database calls `close` and discards any error.
- **Stock redb and extra bytes at the end** (pinned by
  `crates/redblue-redb/tests/stock_redb_extra_bytes.rs`):

  | Case | Stock redb 5.0.1 |
  | --- | --- |
  | Read-only open in `ExclusiveWriter` mode, any extra bytes (a real seal included) | refuses: `RepairAborted` |
  | Read-only open in `SingleWriter`/`MultiWriter` mode | opens a sealed file, reads the data and leaves the file unchanged (the length is not checked) |
  | Writable open, extra bytes that are not whole pages (a 64-byte seal included) | refuses: `Corrupted("File length does not correspond to a valid region layout")`, file unchanged |
  | Writable open, extra bytes that are whole 4 KiB pages | opens, repairs, keeps the data and cuts the extra bytes off |

  Stock redb therefore cannot damage a sealed file, but in the shared modes a
  stock reader may open one.
- **redb 5.0.1 needs Rust 1.90.**

## Decision

### 1. Crate and dependencies

`crates/redblue-redb`, versioned separately from `redblue` (ADR-001), with
`rust-version = "1.90"`. Depends on `redblue` and `redb = "5"`. It supports
redb 5.x; a new redb major version means a new major version of this crate.

### 2. A backend that wraps redb's `FileBackend`

`redblue-redb` wraps `redb::backends::FileBackend`, which does the file I/O
and byte-range locking, and changes only what the trailer requires:

- **`len`** reports the logical length: the physical length minus the
  trailer while the file is sealed, the physical length otherwise.
- **`read`** serves the logical file only; a read past the logical end is an
  error, as for any file.
- **`write` and `set_len`** in a read-only backend: refused with an error.
  In a writable backend they pass straight through: the writable
  constructor has already removed any seal (section 3).
- **`sync_data` and the lock methods** pass straight through.
- **`close`** closes the inner backend, which releases redb's locks, then
  may seal (section 5).

When the file is not sealed, the backend is a pass-through: no length
adjustment and nothing to truncate.

### 3. Constructors

The storage interface does not tell a backend how redb is opening it, so
the application chooses, matching its redb call:

- **read-only:** for `open_read_only_with_backend`. Never writes, so the seal
  survives any number of opens, including on read-only media.
- **writable:** for `create_with_backend`. If the file is sealed, the
  constructor removes the seal (truncate to the logical length and sync)
  after taking the coordination lock exclusively, and remembers that it
  did. Removing it here, before redb takes any of its own locks, rather
  than on redb's first write, is what keeps waiting deadlock-free
  (section 7). It costs nothing in practice: a writable redb open writes
  the header immediately anyway, and the seal is put back on a clean close
  (section 5). A crash after the removal leaves an unsealed, unchanged
  file: the safe direction. If redb's open then fails, redb still calls
  `close`, which re-seals under the same rules.

Each constructor opens and checks the file before redb sees it, and returns
the backend together with a **close report** handle (section 6).

### 4. Checking the seal on open

Chosen at construction. Checking reads the whole file, but the default
still checks a sealed file: a writable open removes the seal and a clean
close writes a fresh one, so without the check a file that rotted while
sealed would be sealed again and the damage could no longer be detected.

| Setting | Sealed, valid | Sealed, corrupt | Damaged seal / unsupported version | Not sealed |
| --- | --- | --- | --- | --- |
| `Skip` | open | open | error | open |
| `IfSealed` (default) | open | error | error | open |
| `Require` | open | error | error | error |

A damaged seal or a seal from an unsupported version is always an error:
the backend cannot tell how long the trailer is, so it cannot present the
right logical file. Errors are returned by the constructor, before redb
sees the file.

### 5. Sealing on close

On `close`, the backend seals if it is supposed to and it safely can.

**Supposed to** (decided by the owner):
- **A sealed file stays sealed.** If the writable constructor removed a
  seal, `close` always seals again, whatever the seal-on-close setting.
  Opening a sealed file for writing and changing nothing therefore costs
  one re-hash on close and never loses the seal.
- **Seal on close** is a setting on the writable constructor, off by
  default (hashing reads the whole file on every close), that also seals
  files that were not sealed when opened. fileset turns it on.

**Safely can:**
1. redb shut down cleanly: `RECOVERY_REQUIRED` is clear in the god byte
   (byte 9 of the logical file);
2. the coordination lock can be taken exclusively right now (section 7).
   Sealing on close never waits, whatever the `Fail`/`Wait` setting.

Sealing uses `redblue::seal_file` on the same file, so a failed seal cuts
the file back (ADR-001). The backend reads the god byte and takes the
coordination lock while redb's locks are still held, then closes the inner
backend, then writes the trailer. It must close the inner backend first: on
Windows, byte-range locks are enforced, so while redb's handle holds them,
the backend's second handle cannot read or write the locked bytes (os
error 33). The exclusive coordination lock keeps every other redblue-redb
handle out until the seal is written; stock redb is not (section 9).

**Sealing a closed database by hand:** `redblue_redb::seal(path)` takes the
coordination lock exclusively, checks the god byte for a clean shutdown,
then calls `redblue::seal_file`. Unlike `redblue::seal`, it will not seal a
database that needs repair or is open in another redblue-redb handle.
`redblue::verify` and `redblue::unseal` work on redb files unchanged.

### 6. Close report

redb discards backend errors when a database is dropped, and a skipped
seal is not an error, so the constructor also returns a handle the
application can ask after the database is closed or dropped. It reports
one of:

- **sealed**;
- **not requested** (the file was not sealed when opened, and sealing on
  close is off);
- **skipped: no clean shutdown**;
- **skipped: other handles open** (with the `Fail` setting, section 7);
- **failed:** an I/O error; the file is left unsealed and unchanged.

Before `close` has run, the handle reports that the database is still open.

### 7. Coordinating handles that share a file

Every redblue-redb handle, read-only or writable, takes a **shared** lock on
the **coordination byte**, `LOCK_BASE + 1023` (the last byte of redb's
`BACKEND_LOCK_RANGE`, clear of the byte `FileBackend` uses), when it is
constructed and holds it until `close`. The lock is taken through the
backend's own handle to the file, not through `FileBackend`'s lock methods,
which refuse that range on Windows (our call). It reads the trailer only after
it holds that lock.
Changing the trailer (removing it in the writable constructor, sealing on close,
`redblue_redb::seal`) needs that byte **exclusively**, which is possible
only when no other redblue-redb handle has the file open. So a handle's
view of the trailer never changes while it is open.

**On platforms without range locks** (other than Linux, Apple and Windows,
such as FreeBSD), redb locks the whole file instead (`flock` on Unix): a
reader shared, a writer exclusively. Every handle there falls back to
whole-file locks too ([#33](https://github.com/lambdanature/redblue/issues/33)):

- A **read-only** handle locks the whole file shared through its own handle
  before it reads the trailer, and keeps that lock until `close`.
- A **writable** handle locks the whole file exclusively through the handle
  it passes to redb, before it reads or removes the trailer. redb later takes
  its own exclusive lock through that same open file, which converts the
  lock rather than conflicting with it, so the file is never left unlocked
  between the seal coming off and redb opening it.
- **Sealing on close** writes the trailer before redb's handle lets go of
  the file, while the exclusive lock still keeps every other handle out.
  Whole-file locks are advisory on Unix, so the backend's second handle can
  write beside them (unlike Windows, section 5). Then it closes redb's
  backend and lets go of its own lock.
- **`redblue_redb::seal`** locks the whole file exclusively, without waiting.

Busy and waiting follow the same `Fail`/`Wait` setting as above. The
fallback is Unix only: on Windows a whole-file lock is enforced on reads and
writes and would shut the backend's second handle out of the trailer.

Only there: redb falls back to whole-file locks nowhere else, and on the
Apple platforms a whole-file lock conflicts with redb's range locks, even on
redb's own open of the file. So on a file system that refuses range locks
on Linux, Apple or Windows, or where whole-file locks are refused too, a
handle carries on uncoordinated, mirroring redb: that is safe in
`ExclusiveWriter` mode, and redb itself refuses the shared modes there. The
close report and a query on the backend say that the handle is
uncoordinated. (Our call.)

**A read-only handle** that finds the coordination byte held exclusively
(a writer is removing the seal or sealing) follows the same `Fail`/`Wait`
setting as writers; `Fail` returns a distinct "busy" error. (Our call.)

What happens when the exclusive lock is not available is a setting on both
constructors, and it applies only there (decided by the owner):

- **`Fail` (default):** the constructor returns a "busy" error. For a
  writable constructor on a sealed file, the seal stays.
- **`Wait`:** the constructor blocks until the other handles have closed.
  It waits before redb has taken any of its own locks, so it cannot
  deadlock with redb's header lock. It can still wait indefinitely if a
  long-lived handle never closes; the documentation says so.

Sealing on close never waits: if other handles are open, it is skipped and
reported as "skipped: other handles open"; the file stays unsealed and the
application can seal it later with `redblue_redb::seal`.

This works in all three concurrency modes. Under `ExclusiveWriter` the
whole-file lock already keeps readers out while a writer is open, so the
"other handles open" cases arise only between opens.

### 8. Trailers that are whole pages

If the bytes after redb's data were a whole multiple of redb's page size
(4 KiB in redb 5), stock redb opening the file for writing would take them
for pages, "repair" the file and cut the seal off silently. Unaligned extra
bytes are refused instead, leaving the file unchanged.

This is redb's problem, so it is redblue-redb's to solve, not a rule of
the core format: the core may produce trailers of any length. Version 1
(64 bytes) is never a page multiple, so nothing is needed today. Before
redblue-redb seals with a trailer version whose length can be a page
multiple (such as a variable-length one, ADR-001), it must add padding of
its own so the extra bytes are never page-aligned, and present and remove
that padding together with the trailer.

### 9. Not supported

- Mixing stock redb and redblue-redb processes on the same file at the
  same time. Stock redb does not take the coordination lock: in the shared
  modes a stock reader may even open a sealed file, and a redblue-redb
  writer could then change the trailer under it. Documented, not detected.
- redb versions other than 5.x.

## Options Considered

### Decision A: how to build the backend

#### Option A1: wrap `redb::backends::FileBackend` (chosen)

| Dimension | Assessment |
| --- | --- |
| Complexity | Low: only trailer-related calls change |
| Correctness | Inherits redb's own, tested I/O and lock handling on every platform |
| Coupling | Follows redb's backend behaviour across 5.x releases |

**Pros:** little code; locking semantics identical to stock redb.
**Cons:** the trailer operations need their own handle to the same file
(for example a `try_clone`), and whatever `FileBackend` does internally must
not conflict with the coordination lock (see Action Items).

#### Option A2: implement file I/O and locking from scratch

| Dimension | Assessment |
| --- | --- |
| Complexity | High: per-platform range locks |
| Correctness | Risk of subtle divergence from redb's locking protocol |

Rejected.

### Decision B: coordinating readers and writers

#### Option B1: support only `ExclusiveWriter`; no locks of our own

| Dimension | Assessment |
| --- | --- |
| Complexity | Lowest |
| Safety | Unsafe in `SingleWriter`/`MultiWriter`: wrong lengths, silently |

Enough for fileset, not for other applications. Rejected.

#### Option B2: own lock in `BACKEND_LOCK_RANGE`, fail when busy (chosen as default)

| Dimension | Assessment |
| --- | --- |
| Complexity | Medium: one lock byte, two "busy" outcomes |
| Safety | Safe in all modes; never hangs |
| Cost to fileset | None: it never has readers open during a write |

#### Option B3: as B2, but wait when busy (available as the `Wait` setting)

| Dimension | Assessment |
| --- | --- |
| Complexity | Medium |
| Safety | Safe; can wait indefinitely while a long-lived handle stays open |

Offered as an opt-in for applications that prefer waiting to handling the
busy outcomes. It applies only in the constructors, before redb takes its
own locks; waiting at redb's first write or on close could deadlock with
redb's header lock in the shared modes.

### Decision E: when the seal comes off, and when it goes back

- **E1: remove it on redb's first write.** In practice the same moment as
  opening, since redb writes its header on every writable open. In the
  shared modes that write happens under redb's header lock, so waiting
  there can deadlock. Rejected.
- **E2: keep the old trailer during the session and replace it on close.**
  A crash leaves a stale seal, and `verify` then reports an interrupted file
  as "corrupt". Rejected.
- **E3: hold redb's header updates in memory.** redb relies on its
  "recovery required" flag reaching the disk. Rejected.
- **E4: remove it in the writable constructor, and always put it back on a
  clean close (chosen).** No deadlock, no stale seal, and a sealed file
  stays sealed; costs one re-hash when a sealed file is opened for writing.

### Decision C: reporting the outcome of sealing on close

- **C1: return errors from `close` only.** Lost when a database is dropped,
  and a skipped seal is not an error. Rejected.
- **C2: a close report handle returned by the constructor (chosen).** Works
  for both `close()` and drop, and distinguishes the skip reasons.
- **C3: a callback.** Equivalent, but harder to use from code that just
  wants to check afterwards.

### Decision D: manual sealing of redb files

- **D1: use `redblue::seal`.** Does not know redb: would seal a database that
  needs repair, or one open in another handle.
- **D2: `redblue_redb::seal` (chosen)** checks both first.

## Trade-off Analysis

- **Reuse over control.** Wrapping `FileBackend` ties the crate to redb's
  backend internals, but those are exactly what redb itself relies on;
  reimplementing them would be a larger risk than following them.
- **Early removal, guaranteed return.** Removing the seal when a writable
  handle is constructed, not on redb's first write, keeps waiting safe;
  always re-sealing on a clean close keeps "a sealed file stays sealed" at
  the cost of one re-hash.
- **Fail over wait by default.** Failing gives applications an error they
  must handle in rare cases; waiting can hang. A library should not hang
  by default; applications that know their readers are short-lived can
  opt in to waiting.
- **Seal on close off by default.** Hashing a large database on every close
  is a real cost; applications that archive (fileset) opt in.
- **Report handle over errors.** A separate handle is one more thing to
  keep, but it is the only reliable channel once redb drops a database.

## Consequences

**Easier:**
- Applications use sealed redb files transparently, read-only or writable,
  and archived databases stay sealed across copies and moves.
- Stock redb cannot damage a sealed file; tools that need stock redb
  unseal first (`redblue::unseal`).

**Harder:**
- A writable open of a sealed file fails while other redblue-redb handles
  are open (default setting); applications must handle that error.
- Opening a sealed file for writing, even without changes, re-hashes it on
  close; read-only opens avoid that.
- Applications must keep the close report handle to learn whether a close
  sealed the file.
- Future LUE versions must avoid lengths that are page multiples.

**To revisit:**
- A timeout for the `Wait` setting.
- redb 6, when it appears.
- Detecting stock redb processes on the same file (not possible today).

## Action Items

1. [x] Pin stock redb's behaviour with extra bytes (`stock_redb_extra_bytes.rs`).
1a. [x] Extend that pinning to read-only opens in `SingleWriter` and
       `MultiWriter` mode.
2. [x] Check that a second handle to the same file (for trailer
       operations) and the coordination lock work alongside `FileBackend`'s
       own locks on Linux, macOS and Windows, including two handles in the
       same process. Done on Linux and Windows: the Windows run found that
       sealing on close failed while redb's locks were held (section 5).
       Done on macOS too: all tests pass, including the lock tests.
3. [x] Implement the backend, constructors, verify settings, close report,
       coordination lock and `redblue_redb::seal`, test-first.
4. [x] Tests for each user journey in issue #1 that involves redb (write
       then seal; seal on close; read a sealed archive; reopen for writing;
       crash while writing), for opening a sealed file for writing without
       changes (sealed again on close), and for each busy case under `Fail`
       and `Wait`, including two `MultiWriter` writers on one sealed file.
       A crash is simulated by setting `RECOVERY_REQUIRED` by hand.
5. [x] Keep the page-size concern out of the core format: redblue-redb pads
   if a future trailer version needs it (section 8).
