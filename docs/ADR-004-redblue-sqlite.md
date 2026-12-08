# ADR-004: redblue-sqlite: keeping SQLite files sealed

**Status:** Accepted
**Date:** 2026-12-05
**Deciders:** Michael Wildpaner ([@lambdanature](https://github.com/lambdanature))
**Issue:** [#12](https://github.com/lambdanature/redblue/issues/12)
**Builds on:** [ADR-001](ADR-001-redblue-core-design.md) (trailer format, `redblue` core library), [ADR-002](ADR-002-redblue-redb.md) (the same job for redb)

## Context

redblue-redb keeps redb files sealed while they are in use (ADR-002).
SQLite is far more widely used than redb, so the same for SQLite would
bring sealing to many more users. In Rust, SQLite is mostly used through
rusqlite.

### What stock SQLite does with a sealed file (spike, SQLite 3.46.1)

Tested on a 32 KiB database sealed with `redblue seal`
([findings on #12](https://github.com/lambdanature/redblue/issues/12#issuecomment-7431688834)):

- **Reads work.** Read-only and writable opens read the data, and
  `PRAGMA integrity_check` passes. SQLite trusts the page count in its
  header and ignores the 64 extra bytes. The seal stays valid.
- **Writes silently break the seal.** SQLite accepts writes to a sealed
  file. A small change rewrites pages in place and leaves the old trailer,
  so `redblue verify` reports **corrupt** although the data is fine. A
  write that grows the file overwrites the trailer, and `VACUUM`
  truncates it away: **not sealed**. Unlike redb, which refuses to write
  to a sealed file, SQLite gives no sign that anything is wrong.
- **WAL mode creates files even for reads.** A read-only open of a WAL
  database creates `-wal` and `-shm` files beside it, so it fails on
  read-only media unless the database is opened with `immutable=1`.
- **Leftovers tell a clean close from a crash.** After a crash in the
  middle of a transaction, a rollback-mode database leaves a non-empty
  `-journal` (a "hot journal", which SQLite replays on the next open),
  and a WAL database leaves a non-empty `-wal`. After a clean close,
  the journal is gone (mode `DELETE`), empty (`TRUNCATE`) or has a zeroed
  header (`PERSIST`), and the WAL file is gone.
- **The header says the mode.** Bytes 18 and 19 of the file are 1 for
  rollback journal and 2 for WAL.

### What SQLite and rusqlite offer

- **VFS.** SQLite does all file access through a VFS (virtual file
  system), a table of functions that can be replaced. A *shim* VFS wraps
  the default one and changes only what it needs, which is how SQLite's own
  extensions add encryption or checksums.
- **rusqlite** opens a connection with a named VFS through
  `Connection::open_with_flags_and_vfs`.
- **Crates for writing a VFS in Rust:** `sqlite-plugin` 0.11 (maintained,
  updated July 2026); `sqlite-vfs` 0.2 (not updated since 2022). Neither
  fits a shim (section 1).
- **A model to follow:** SQLite's own `ext/misc/cksumvfs.c` is a shim
  that wraps the default VFS to add page checksums, the closest existing
  relative of this work.

### The locking trap

On Linux and macOS, SQLite's default VFS locks with classic POSIX
byte-range locks. Those belong to the process, not the handle, and
closing *any* handle to the file releases *all* of the process's locks on
it. SQLite works around this for its own handles. redblue-redb opens a
second handle for its coordination lock and closes it on close; doing
that next to SQLite could silently drop SQLite's locks and let two
writers corrupt the database.

## Decision (proposed)

### 1. Crate

A new crate, `redblue-sqlite`, depending on `redblue` and
`libsqlite3-sys` (the low-level SQLite bindings rusqlite also uses).
rusqlite is only a dev-dependency for tests and examples, so users of
other SQLite wrappers can use the VFS too. (Crate name: our call.)

The shim is written directly against `libsqlite3-sys`, following
`cksumvfs.c`, not with `sqlite-plugin`. We checked `sqlite-plugin`
0.11's source:

- It is built for VFSs that own their storage (its example keeps files in
  memory). Wrapping the default VFS means holding the default VFS's file
  object and calling its functions through raw pointers, with types its
  private bindings don't expose, so we would need `libsqlite3-sys` anyway.
- Its file-control hook handles only `PRAGMA`s and answers "not found" to
  every other request, instead of passing it on to the wrapped file. A
  shim must pass them on, or settings like persistent WAL, size hints and
  chunk size silently stop working.
- It generates its bindings with `bindgen` at build time, which needs
  libclang on every machine that builds it, Windows included.

`libsqlite3-sys` is a `links = "sqlite3"` crate, and Cargo allows only
one version of it in a build. `redblue-sqlite` must therefore accept the
same `libsqlite3-sys` versions as current rusqlite releases, and follow
them as rusqlite moves on.

### 2. A shim VFS

`redblue_sqlite::register(options)` registers a VFS named `redblue` that
wraps the default VFS. Users open their database with it:

```rust
redblue_sqlite::register(redblue_sqlite::Options::default())?;
let conn = rusqlite::Connection::open_with_flags_and_vfs(
    "data.sqlite", OpenFlags::default(), "redblue")?;
```

The shim only steps in for the main database file
(`SQLITE_OPEN_MAIN_DB`). Journals, WAL and temporary files pass straight
through. For the main file:

- **Size:** reports the length without the trailer, so SQLite sees exactly
  the bytes it wrote.
- **First write:** before the first write, truncate or sync reaches the
  file, it cuts the trailer off. So does a size hint
  (`SQLITE_FCNTL_SIZE_HINT`), which grows the file when a chunk size is set.
  Afterwards the file is plain SQLite, so a crash leaves it unsealed, never
  with a stale seal.
- **Close:** reseals if it should and safely can (section 4).

All trailer reads and writes go through the wrapped file handle that
SQLite itself uses. The shim's own handle (section 6) is used only for
its lock, and is never closed while the process runs (the locking trap).

### 3. Checking the seal on open

The same `Verify` setting as redblue-redb: `IfSealed` (default) checks a
sealed file before SQLite sees it, `Skip` trusts it, `Require` refuses an
unsealed file.

### 4. Sealing on close

When the main file is closed, the shim reseals it if it removed a seal
when it opened (or `seal_on_close` is on), and only if:

- the close was clean: no hot journal and no non-empty `-wal` file
  beside it, and
- no other connection has the file open (section 6).

Sealing on close never waits. The outcome is reported like
redblue-redb's `CloseReport`.

### 5. First version: rollback journal only

The first version supports databases in rollback-journal mode (header
bytes 18 and 19 are 1). A writable open of a WAL database fails with a
clear error. Read-only opens of WAL databases work if the user opts into
`immutable`. WAL support is a later step (open question 1).

Superseded by [ADR-005](ADR-005-redblue-sqlite-wal.md): WAL mode is supported from redblue-sqlite 0.2.0.

### 6. Coordinating connections

The shim needs to know, at close, that no other connection, in this
process or another, has the file open. Like redblue-redb, it uses a
byte-range lock on one **coordination byte**, the same byte redblue-redb
uses (`(1 << 62) + 1023`), far from SQLite's own lock bytes at 1 GiB. So
the locking code can be shared with redblue-redb.

Because closing a handle would drop SQLite's POSIX locks (the locking
trap), the coordination handle is **opened once per file and kept open
for the life of the process**:

- **One handle per file per process,** in a process-wide table keyed by
  the file's identity (device and inode on Unix, volume serial and file
  ID on Windows), so two paths to the same file share it.
- **An in-process count** of open connections per file. The first
  connection takes the lock shared; the last one to close releases it.
  Unlocking does not close the handle, so SQLite's locks are untouched.
- **Sealing on close:** when the count drops to zero, the shim tries to
  take the lock exclusively, without waiting. If another process holds it
  shared, it skips sealing and reports that, like redblue-redb.
- **Locks are per handle, not per process:** open file description locks
  on Linux and macOS, `LockFileEx` on Windows, as in redblue-redb, so
  they don't mix with SQLite's own POSIX locks.
- **Without byte-range locks:** where the file system refuses them (some
  network file systems), the lock reports `Unsupported` and the VFS goes on
  uncoordinated. Risk: with several processes and `seal_on_close`, another
  process can reseal while this connection is idle after its own write, and
  its next in-place write then leaves a stale seal, which the next verified
  open refuses as corrupt.
- **Read-write first:** the coordination handle opens read-write when the
  file allows it, and read-only only as a fallback. So there is one handle
  in the common case. A writable connection on a file whose handle had to
  be read-only cannot take the exclusive lock and gets `SkippedReadOnly`.

**Cost:** one or two file handles per distinct database file, held until
the process exits, even after the database is closed. A database deleted
while the process runs keeps its disk space until the process exits, because
its lock handle stays open. Fine for
applications that use a few databases. A process that opens thousands of
different files would run into its open-file limit. (Our call; chosen by
the owner over using SQLite's own locks, which only show who is in a
transaction, and over counting connections in this process only, which
misses other processes.)

## Options Considered

### A. A shim VFS crate (proposed)

As above.

- **For:** keeps files sealed while in use, with no change to SQLite or
  its file format, just like redblue-redb.
- **Against:** `unsafe` FFI code; the locking trap; WAL is hard.

### B. Documentation and helpers only

Tell users to `redblue unseal` before writing and `redblue seal` after
closing, and maybe add a wrapper type that does both around a
`Connection`.

- **For:** no VFS, no FFI.
- **Against:** a forgotten unseal gives a false "corrupt" (spike); a crash
  between unseal and seal leaves the file unsealed; it can't tell whether
  other connections have the file open.

### C. A loadable SQLite extension

The same VFS, built as a loadable extension that any language could use.

- **For:** works from Python, the `sqlite3` shell and other languages.
- **Against:** packaging and distribution per platform; the Rust user
  gets nothing more than with A. Could be added on top of A later.

## Open questions

1. **WAL mode.** Sealing needs the WAL copied back into the main file
   (a checkpoint) and the WAL file gone. Readers in WAL mode also write
   the `-shm` file. Decided in [ADR-005](ADR-005-redblue-sqlite-wal.md).
2. **Windows.** SQLite's Windows VFS uses `LockFileEx`, whose locks are
   enforced (ADR-002's Windows run hit this). Going through the wrapped
   handle should avoid it; to be confirmed in CI.

## Consequences

- SQLite users get the same guarantee as redb users: a sealed file is
  never left with a stale seal by a write through the VFS.
- Writes through stock SQLite, without the VFS, still leave stale seals.
  The README must say so plainly.
- `redblue-sqlite` is mostly `unsafe` FFI code, and its releases are
  tied to rusqlite's `libsqlite3-sys` versions.
- A second integration shows which parts of redblue-redb (verify options,
  close report, locking) belong in a shared crate.

## Implementation notes

What changed from the decision above while building it:

- The core `redblue` crate gained a `Storage` trait and `*_storage`
  functions (0.2.1), so sealing goes through SQLite's own file object.
- The size is detected on each `xFileSize` until the connection has seen
  the file unsealed, not cached at open.
- Verifying on open holds SQLite's `SHARED` lock. Sealing on close holds
  `EXCLUSIVE`, which also keeps stock-SQLite writers out while hashing.
- `PRAGMA journal_mode=WAL` is refused in `xFileControl`. Switching first
  and failing later left the file unopenable. The refusal to open a `-wal`
  file stays as a backstop. Superseded by [ADR-005](ADR-005-redblue-sqlite-wal.md): WAL mode is supported from redblue-sqlite 0.2.0.
- Section 6's "Read-only first" bullet is replaced (see above): the
  coordination handle is read-write when possible.
- New outcomes `StillSealed` and `SkippedReadOnly`. `close_outcome(path)`
  replaces a report returned by a constructor. There is no manual
  `seal(path)` in this version.
- The lock code is copied from redblue-redb, to be shared later.
- A second connection opened on the same thread while the first holds
  SQLite's `PENDING` or `EXCLUSIVE` lock waits up to 5 s, then fails with
  `SQLITE_BUSY`.

## Action Items

1. [x] Spike: stock SQLite with a sealed file (#12).
2. [x] Coordinating connections: one handle per file, kept open for the
       life of the process (section 6).
2a. [x] `sqlite-plugin` or `libsqlite3-sys`: `libsqlite3-sys`, following
       `cksumvfs.c` (section 1).
3. [x] Pin stock SQLite's behaviour with tests, like
       `stock_redb_extra_bytes.rs`.
4. [x] Implement the shim for rollback-journal databases, test-first, with
       CI on Linux, macOS and Windows.
5. [x] WAL mode (open question 1). Done in ADR-005.
