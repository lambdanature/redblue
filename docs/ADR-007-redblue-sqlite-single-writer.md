# ADR-007: One writer at a time in redblue-sqlite

**Status:** Accepted
**Date:** 2026-12-21
**Deciders:** Michael Wildpaner
**Issue:** [#36](https://github.com/lambdanature/redblue/issues/36)
**Builds on:** [ADR-004](ADR-004-redblue-sqlite.md) (section 6),
[ADR-005](ADR-005-redblue-sqlite-wal.md) (section 3)

## Context

`redblue-sqlite` lets any number of connections write a file at once, as
SQLite does. A second writer only learns about the first when SQLite returns
`SQLITE_BUSY` in the middle of its work. `redblue-redb` instead refuses a
second writer when it opens the file, through redb's own lock.

irsync's fileset updates a SQLite manifest in many short write transactions.
Two overlapping `fileset update`s on one manifest write in turns, or one
stops partway with "database is locked" (in a trial, one of the two failed in
14 of 40 rounds). The caller wants the second update refused up front.

The caller cannot lock the database file itself: on Unix, closing any handle
to a file drops all of the process's POSIX locks on it, SQLite's included
(ADR-004, the locking trap). A lock file next to the database would work, but
leaves one more file behind.

The VFS already has what it needs. Every read-write connection holds the
**writer byte** (ADR-005 section 3) shared on the file's coordination handle,
and the registry counts read-write connections per file and lets the byte go
with the last of them.

## Decision

### 1. `Options::single_writer`

A new option, off by default. With it on, a read-write connection takes the
writer byte **exclusively**, without waiting, instead of shared. So only one
process at a time can have the file open for writing through the redblue VFS.

- **Inside one process** the registry has one entry per file, so several
  read-write connections there share the byte and are all allowed, as now.
- **Read-only and immutable connections** are not affected. An immutable
  reader elsewhere already sees the exclusive byte as a writer.
- **Without byte-range locks** (FreeBSD and others) the byte reports
  `Unsupported` and the connection goes on uncoordinated, as the
  coordination lock does. Callers there get today's behaviour.

### 2. Refused at once

When another process holds the writer byte, the open fails right away with
`SQLITE_BUSY`, without the 5-second wait other opens use.

On Windows, an immutable reader opening elsewhere probes the writer byte by
taking it for an instant, which looks the same as a writer. There the open
retries for a short grace period (100 ms) before it refuses. On Unix the
probe takes nothing, so a busy byte always means a writer.

### 3. Telling the refusal apart: `open_refusal`

The open still fails with plain `SQLITE_BUSY`. A new function
`open_refusal(path)` says why the last read-write open of that file in this
process was refused:

- `OpenRefusal::OtherWriter`: another process has the file open for writing.
- `OpenRefusal::ImmutableReader`: an immutable reader had it open past the
  5-second wait (ADR-005 section 3).

It is `None` when the last read-write open was not refused by the VFS, so a
`SQLITE_BUSY` from SQLite's own locks reads as `None`. Each read-write
open clears it first. It works like `close_outcome`: keyed by the file, so
two paths to the same file give the same answer.

### 4. Mixed processes

A process without the option that opens the file for writing while a
single-writer process has it waits the usual 5 seconds and then fails with
`SQLITE_BUSY`; `open_refusal` says `OtherWriter`. Its error message no
longer blames an immutable reader. The other way round, a single-writer open
is refused while a process without the option is writing.

Inside one process, a single-writer connection that joins read-write
connections opened without the option makes their shared byte exclusive. If
another process holds the byte too, the open is refused as in section 2 and
the connections already open keep their shared byte. Once exclusive, the byte
stays so until the last read-write connection in the process closes, also if
the single-writer one closes first.

(Changed 2026-12-22, [#40](https://github.com/lambdanature/redblue/issues/40):
at first the byte stayed shared in this case, so other processes could still
write.)

## Options Considered

### Error code

- **A. Plain `SQLITE_BUSY`, told apart only by coming at once.** Timing is
  not something a caller should have to test.
- **B. A redblue extended code on `SQLITE_BUSY`.** SQLite passes extended
  codes from `xOpen` through to `sqlite3_extended_errcode`, but a future
  SQLite release could take the same number.
- **C. Plain `SQLITE_BUSY` plus `open_refusal` (chosen).** Safe with any
  SQLite and easy to read in caller code.

### Waiting

Waiting for the other writer to finish would bring back the problem the
option is for: two updates that run in turns. The caller can retry itself.

### Upgrading a shared byte inside one process

At first left out: the case needs two VFS registrations for one file, and
Windows can only upgrade by letting go of the lock for a moment. Added with
#40, because that moment turned out to be safe. Every connection that takes or
probes the writer byte takes the reader byte first (ADR-005 section 3), and
the upgrade holds the reader byte exclusively until it is done, so no other
process can get in between.

When the single-writer connection closes before the others, the byte could go
back to shared. That would need a second count, and a connection without the
option that joins a single-writer one already keeps the byte exclusive to the
end. So both orders behave the same.

## Consequences

- Callers like irsync's fileset get redb's behaviour from SQLite: the second
  writer is refused at open, and nothing writes in turns.
- A long-lived read-write connection now keeps every other process from
  writing, even while it is idle. That is the point of the option, and why it
  is off by default.
- `Options` and the public API grow by one field, one function and one
  enum, all additive.
