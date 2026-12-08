# ADR-005: WAL mode in redblue-sqlite

**Status:** Accepted
**Date:** 2026-12-05
**Deciders:** Michael Wildpaner
**Issue:** [#12](https://github.com/lambdanature/redblue/issues/12)
**Builds on:** [ADR-004](ADR-004-redblue-sqlite.md) (open question 1)

## Context

`redblue-sqlite` 0.1.0 keeps rollback-journal databases sealed and refuses
`PRAGMA journal_mode=WAL`. Many applications run SQLite in WAL mode
(write-ahead log: new data goes to a `-wal` file first and is copied into
the main file later, by a *checkpoint*). This ADR adds WAL mode.

### What stock SQLite does (spike, SQLite 3.46.1)

| Situation | What happens |
| --- | --- |
| Last connection closes cleanly | SQLite checkpoints the WAL into the main file, then deletes `-wal` and `-shm`. The main file holds everything. |
| Another connection still open | `-wal` and `-shm` stay. |
| Stock write to a sealed WAL file | The new data sits in `-wal`; the main file is untouched and `redblue verify` still says **valid**, although the seal no longer covers the database. The checkpoint at close overwrites the trailer. |
| Crash after a commit | Committed data stays in `-wal` and is replayed on the next open. |
| Read-only directory | `mode=ro` fails: SQLite has to create `-shm`. Only `immutable=1` works. |

A second spike went through the shim VFS: reporting
`SQLITE_IOCAP_IMMUTABLE` from `xDeviceCharacteristics` for a read-only
connection to a sealed WAL database in a read-only directory reads the data,
creates no files and leaves the seal valid. Without it the open fails with
`SQLITE_CANTOPEN`. SQLite treats such a file like `immutable=1`: no locks,
no `-wal`, no `-shm`.

### What changes compared with rollback mode

- **Writes miss the main file.** A WAL write transaction writes only the
  `-wal` file. The main file is written later, by a checkpoint. Removing the
  trailer before the first main-file write (ADR-004 section 3) is too late:
  the seal would look valid while the database has already changed.
- **Reading writes files.** Every WAL reader maps `-shm` and opens `-wal`,
  creating them if needed. On read-only media that fails.
- **Recovery takes the write lock.** The first connection to open a WAL
  database rebuilds `-shm` and holds SQLite's WAL write lock while doing it,
  even if it only reads. The write lock alone does not mean "someone writes".

## Decision

### 1. Allow WAL mode

Drop the refusal in `xFileControl` and in `xOpen`. `-wal` files are opened
through the shim (wrapped, see section 2). `-shm` already passes through: the
shim forwards `xShmMap`, `xShmLock`, `xShmBarrier` and `xShmUnmap` to the
default VFS. No new option: WAL works when the application turns it on.

### 2. Remove the trailer before the first WAL write

The shim wraps each `-wal` file. Before its first `xWrite`, it makes sure
the main file is unsealed: if the trailer is still there, it truncates the
main file to its real length through the coordination handle (ADR-004
section 6) and syncs, under the seal lock (see Implementation notes), then
lets the write through. It finds the main file
with `sqlite3_filename_database()` on the name SQLite passed to `xOpen`.

The main-file hooks from ADR-004 stay. They cover checkpoints and the header
write that switches the journal mode.

Recovery only reads `-wal` and writes `-shm`, so it does not trigger this.
A read-write connection that only reads leaves the file sealed.

### 3. Sealed reads without `-shm` (option A)

A **read-only** connection to a **sealed** database whose header says WAL
(bytes 18 and 19 are 2) opens in *immutable* mode: once the seal is
verified, the shim reports `SQLITE_IOCAP_IMMUTABLE` for that file. SQLite
then reads the main file directly, with no locks, `-wal` or `-shm`. Sealed
WAL archives open on read-only media without URI options.

Immutable means nobody else may change the file while it is open. Two more
lock bytes on the coordination handle, next to the coordination byte, keep
writers out:

- **Reader byte** `(1<<62)+1022`: every immutable connection holds it shared.
- **Writer byte** `(1<<62)+1021`: every read-write connection holds it
  shared.

Opening:

- **Read-write connection:** take the reader byte exclusively (retry for 5 s,
  then `SQLITE_BUSY`, like verifying on open), take the writer byte shared,
  release the reader byte.
- **Read-only connection to a sealed WAL file:** take the reader byte shared.
  If no writer holds the writer byte, open immutable and keep the reader byte
  until close. Otherwise release it and open normally.

So a read-write connection cannot open while immutable readers are open, and
a reader never goes immutable while a read-write connection exists. Inside
one process the locks don't conflict (one handle per file), so the registry
counts immutable readers and read-write connections per file.

The reader tests the writer byte without taking it (`F_OFD_GETLK` on Unix),
because its coordination handle may be read-only. If the filesystem refuses
locks, a read-only connection opens normally, not immutable.

Rollback-mode files keep today's behaviour: their read-only connections take
SQLite's own locks, which already keep writers out.

### 4. A stale seal in front of a `-wal`

A sealed file next to a **non-empty** `-wal` (left by a stock writer or a
crash) has a seal that no longer covers the database. On open it counts as
not sealed: `Verify::Require` fails as for an unsealed file, and
`Verify::IfSealed` opens it normally, with the trailer still hidden and
removed before the first write. An empty `-wal` (a stock read-only
connection leaves one) does not count.

### 5. Sealing on close

The order from ADR-004 stays. For WAL files the `-wal` check moves under
SQLite's `EXCLUSIVE` lock (step 7): a `-wal` left by another open
connection then reports `SkippedOtherHandlesOpen`, and only a `-wal` left
with nobody holding the file reports `SkippedUncleanShutdown`. By the time
the shim's `xClose` runs on a clean last close, SQLite has already
checkpointed and deleted `-wal`.

Immutable connections never write. Their close releases the reader byte and
reports `StillSealed`.

## Options Considered

### A. Immutable for sealed read-only connections (chosen)

**Pros:** sealed WAL archives open read-only anywhere, with no files created
and no URI tricks. WAL stays on for applications that rely on it.
**Cons:** read-write connections wait while immutable readers are open, even
if they would only read. Two more lock bytes and per-file counts.

### B. Switch the file to rollback mode when sealing

Set header bytes 18 and 19 to 1 before hashing. Simplest; archives open
anywhere. But it silently turns WAL off for applications that set it once
and rely on it staying on. Rejected.

### C. Document `immutable=1`

No code for reads, but every reader of an archive must know to add the URI
option, and nothing keeps writers out. Rejected.

### Where the writer check sits

Checking for immutable readers when a write starts, instead of at open,
would let read-write connections that only read run alongside them. SQLite
offers no clean place for it: the WAL write lock is also taken by recovery
(a `SQLITE_BUSY` there makes readers retry and fail with `SQLITE_PROTOCOL`),
and `SQLITE_BUSY` from `xWrite` is not a documented retry point. Checking at
open is coarser but predictable, and matches redblue-redb.

## Consequences

- WAL databases opened through the VFS stay sealed when idle and reseal on
  a clean last close, like rollback databases.
- A read-only connection to a sealed WAL file sees a snapshot and holds off
  read-write connections until it closes. Applications that keep a read-only
  and a read-write connection open together (common in WAL setups) must not
  seal, or must accept that the read-write open waits.
- `PRAGMA journal_mode` on an immutable connection reports `delete`, not
  `wal` (seen in the spike).
- Stock SQLite still ignores all of this: a stock writer leaves a stale seal,
  now caught on open by section 4.
- Applications with persistent WAL (`SQLITE_FCNTL_PERSIST_WAL`) keep a
  non-empty `-wal` after close, so their files are never sealed on close.
  The closing connection reports `SkippedPersistentWal` if it turned
  persistent WAL on itself (issue #19); a `-wal` kept by another process
  looks like a crash and reports `SkippedUncleanShutdown`.

## Open questions

1. **Locks on read-only or network filesystems.** Read-only connections
   need the reader byte. Where the filesystem refuses locks, they fall back
   to normal opens and fail on read-only media. To be checked on real
   read-only mounts.
2. **Windows.** `LockFileEx` on a read-only handle and the test of the
   writer byte without taking it need checking in CI. Two readers that probe
   the writer byte at the same moment may see each other's momentary probe
   and fall back to normal WAL reads. That is safe, but they miss
   immutability.

## Implementation notes

- `held_elsewhere` (the probe of a lock byte) may only be called on a lock
  that holds nothing. On Windows an exclusive `LockFileEx` probe conflicts
  with the handle's own lock and would give a false "held".
- The reader and writer locks share the coordination handle's private
  `Arc<File>`, so `CoordLock` gained `on_byte` and `same_open`.
- The stale-seal test also runs `wal_checkpoint` and `integrity_check`,
  which cover the checkpoint path while the file is still sealed.
- After a crash in WAL mode the crashed process has already removed the
  seal, so a default VFS reports `NotRequested` on the next clean close. Only
  `seal_on_close` reseals it, as in rollback mode (ADR-004).
- The old tests that checked WAL is refused were replaced by `tests/wal.rs`.
- A **seal lock** guards the trailer: the seal byte `(1<<62)+1020` on the
  coordination handle across processes, and a per-file reader/writer count
  inside one process (one handle's locks don't conflict). Checking the seal
  on open and the size check of a connection that has not yet seen the file
  unsealed hold it shared; cutting the trailer off (inspect, truncate, sync)
  holds it exclusively. Rollback mode needed none of this, because SQLite's
  `SHARED` lock kept writers out. WAL removes that guarantee: the first
  `-wal` write cuts the trailer through the coordination handle, and a
  checkpoint writes the main file, both while others hold `SHARED`. Without
  the seal lock a check in progress read past the new end, and two processes
  could both see the seal and cut the file in turn, the second one cutting
  off pages the first had already checkpointed. The seal lock is taken after
  SQLite's own lock, and nobody holding it waits for the registry entry.

## Action Items

1. [x] Spike: stock SQLite in WAL mode (close, crash, read-only directory).
2. [x] Spike: `SQLITE_IOCAP_IMMUTABLE` through the shim on a read-only
       directory.
3. [x] Allow WAL; wrap `-wal` files and unseal before their first write.
4. [x] Stale seal next to a non-empty `-wal` (section 4).
5. [x] Reader and writer bytes, and immutable read-only connections.
6. [x] Close path for WAL files (section 5).
7. [x] README and ADR-004 updates; then release `redblue-sqlite` 0.2.0.
