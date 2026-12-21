# redblue

Self-sealing files.

redblue is a general file sealing library. It seals a file by adding a
64-byte trailer to its end. The trailer holds a BLAKE3 digest of every byte
before it. Later, anyone can check that the file is still exactly what was
sealed, using nothing but the file.

On top of that, redblue offers crates for specific storage systems. They
keep the seal in step with the files the storage system writes. The first
ones are for [redb](https://github.com/cberner/redb) and
[SQLite](https://www.sqlite.org/).

The trailer is called the **LUE**, short for *Lock-Up Epilogue*. A sealed
redb file is a redb plus a LUE.

> **Status:** early. The `redblue` library, the `redblue` command, the
> `redblue-redb` backend and the `redblue-sqlite` VFS work and are on
> crates.io. The API may still change before 1.0.
> Design: [#1](https://github.com/lambdanature/redblue/issues/1).

## Why

Archived files rot: bits flip, copies get cut short, disks fail. Many
formats check parts of themselves, but nothing checks the file as a whole.
redblue adds one end-to-end check over every byte, and keeps it inside the
file so it can't get lost.

A seal is:

- **Embedded.** The digest lives in the file, not in a sidecar file or a
  catalog that can go missing.
- **Cryptographic.** BLAKE3 catches any change, in any number of bits.
- **Self-invalidating.** A storage system integration removes the seal
  before the first write lands, so an old digest is never mistaken for a
  current one.

**It detects corruption, not tampering.** Anyone who can change the file can
also rewrite the digest.

## Crates

| Crate | For | What it does |
| --- | --- | --- |
| `redblue` | Any file | `seal`, `verify` and `unseal` on a path or an open file |
| `redblue-cli` | The shell | The `redblue` command, see below |
| `redblue-redb` | redb databases | A redb `StorageBackend` that hides the seal from redb, removes it when opened for writing and can reseal on close |
| `redblue-sqlite` | SQLite databases | A SQLite VFS (virtual file system) that hides the seal from SQLite, removes it before the first write and reseals on a clean last close. Works in rollback and WAL mode |

The core crate knows nothing about any storage system. Integrations are
built on it, so users who only need file sealing don't pull in redb or any
other dependency.

```sh
cargo add redblue          # the library
cargo add redblue-redb     # the redb backend
cargo add redblue-sqlite   # the SQLite VFS
cargo install redblue-cli  # the redblue command
```

## Sealing any file

```rust
redblue::seal("backup.tar")?;      // hash, append the LUE, fsync

match redblue::verify("backup.tar")? {
    Status::Valid     => redblue::unseal("backup.tar")?,  // back to the original bytes
    Status::Corrupt   => { /* fetch another copy */ }
    Status::DamagedSeal => { /* trailer itself damaged */ }
    Status::UnsupportedVersion => { /* sealed by a newer redblue */ }
    Status::NotSealed => { /* never sealed, or changed since */ }
}
```

- **Seal:** hash the file plus the schema UUID, append the LUE, fsync.
- **Verify:** one of five outcomes:
  - **valid:** both UUIDs and the digest match.
  - **corrupt:** both UUIDs match, the digest doesn't. The file changed.
  - **damaged seal:** the UUIDs don't both match, but enough of their
    bytes do. Probably a seal that was itself damaged.
  - **unsupported version:** the fingerprint UUID matches, the schema UUID
    is one this redblue doesn't know. Sealed by a newer redblue.
  - **not sealed:** anything else.
- **Unseal:** cut off the last 64 bytes.
- **Inspect:** `redblue::inspect_file(&file)` reads only the end of the file
  and says whether it is sealed, and how long the content is, without
  hashing. A sealed result does not mean the digest is valid.

Without an integration, nothing removes the seal when another program
changes the file, so unseal before you edit. Programs that read a sealed
file also see 64 extra bytes at the end; some formats tolerate that,
others don't.

## Command line

```sh
redblue seal FILE...
redblue verify FILE...
redblue unseal FILE...
```

`redblue verify` prints one line per file and exits with the most serious
result:

| Exit | Meaning |
| --- | --- |
| 0 | All files valid |
| 1 | At least one corrupt |
| 4 | At least one damaged seal |
| 5 | At least one unsupported version |
| 2 | At least one not sealed |
| 3 | A file could not be checked (I/O error) |
| 64 | Usage error |

Error ranks above corrupt, then damaged seal, unsupported version and not
sealed. A sealed
file that was cut short has no trailer left and reports "not sealed", so
for archives you know are sealed, treat any non-zero exit as a problem.

The CLI is installed with `cargo install redblue-cli`.

## Trailer format

64 bytes at the end of the file:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 16 | `redblue-schema-uuid` (v1) `f42a1511-f45e-4172-ba68-335984a5cf44` |
| 16 | 32 | BLAKE3 digest of all preceding bytes, schema UUID included |
| 48 | 16 | `redblue-fingerprint-uuid` `a5a6b59f-bb54-460e-9d4c-950e49076d4c` |

The last 16 bytes, `redblue-fingerprint-uuid`, mark a redblue trailer and
are the same in every version. The first 16, `redblue-schema-uuid`, name
the version of the trailer format, including its hash algorithm and its
length; the one above is version 1, which is always 64 bytes. A future
version may instead store its length as a reverse varint just before the
fingerprint UUID. There are no separate version fields. UUIDs are stored
as their 16 raw bytes.

### Check a seal without redblue

The BLAKE3 hash of the file without its last 48 bytes must equal the
32 bytes just before the final 16. With GNU coreutils and `b3sum`:

```sh
head -c -48 data.redb | b3sum --no-names            # computed digest
tail -c 48 data.redb | head -c 32 | xxd -p -c 32    # stored digest
```

## redb integration

The `redblue-redb` crate sits between redb and the file as a `StorageBackend`,
passed to `Builder::create_with_backend`. redb never sees the trailer.
There is no fork of redb and no change to its file format.

- **Reading:** the backend reports the file's length without the trailer,
  so redb sees exactly the bytes it wrote. A read-only backend never writes,
  so the seal stays in place.
- **Writing:** a writable backend cuts off the trailer when it is created,
  before redb sees the file. If the process crashes after that, the file is
  left unsealed, never with an old seal.
- **Sealing:** either an explicit call, or automatically on close. A file
  that was sealed when opened is always sealed again on close; other files
  only when turned on. It only seals after a clean shutdown, and only when
  no other redblue-redb handle has the file open: every handle holds a
  shared lock on one byte of the file, and sealing needs it exclusively.
- **Verifying on open:** by default a sealed file is checked before it
  opens, so a writable open never re-seals content that rotted while
  sealed. You can also skip the check, which saves reading the whole file,
  or require a valid seal.

```rust
use redblue_redb::{CloseOutcome, Options, SealedBackend, Verify};

// Write, then seal explicitly.
let (backend, _report) = SealedBackend::writable("data.redb", Options::default())?;
let db = redb::Builder::new().create_with_backend(backend)?;
// ... write transactions ...
db.close()?;
redblue_redb::seal("data.redb")?;   // refuses a database that needs repair or is open

// Or seal automatically on every clean close.
let mut options = Options::default();
options.seal_on_close = true;
let (backend, report) = SealedBackend::writable("data.redb", options)?;
let db = redb::Builder::new().create_with_backend(backend)?;
// ... write transactions ...
drop(db);
assert_eq!(report.outcome(), CloseOutcome::Sealed);   // or why it was skipped

// Read an archive, requiring a valid seal.
let mut options = Options::default();
options.verify = Verify::Require;
let (backend, _report) = SealedBackend::read_only("data.redb", options)?;
let db = redb::Builder::new().open_read_only_with_backend(backend)?;
```

Plain redb refuses to open a sealed file for writing, and refuses
read-only opens in its default `ExclusiveWriter` mode, because the extra
bytes don't fit its file layout. (Read-only opens in `SingleWriter` or
`MultiWriter` mode do work, but nothing then stops a redblue-redb writer
from changing the trailer underneath.) Open it through the backend, or
unseal it first:

```rust
redblue::unseal("data.redb")?;                 // returns the exact file redb wrote
let db = redb::Database::open("data.redb")?;
```

## SQLite integration

The `redblue-sqlite` crate registers a SQLite VFS named `redblue`. It wraps
SQLite's default VFS and only steps in for the main database file, so there
is no change to SQLite or its file format. It works with any wrapper built
on `libsqlite3-sys`, such as rusqlite.

- **Reading:** SQLite sees the file without the trailer, exactly as it wrote it.
- **Writing:** the trailer is cut off before the first write, so a crash
  leaves the file unsealed, never with an old seal.
- **Verifying on open:** a sealed file is checked by default; you can skip
  the check or require a valid seal, as with redb.
- **One writer at a time (optional):** with `single_writer` on, only one
  process can have the file open for writing. Another process's read-write
  open fails at once with `SQLITE_BUSY`, and `open_refusal(path)` says
  `OtherWriter`. Connections inside one process, and read-only connections,
  are not affected.
- **Sealing on close:** when the last connection in the process closes
  cleanly, the file is sealed again if a connection in this
  process removed its seal (or if `seal_on_close` is on). If another process
  still has the file open at that moment, it stays unsealed until it is sealed
  later (`seal_on_close`, or `redblue seal` on the closed file). It is left unsealed after a crash (hot journal), when
  another process has the file open, or when the connection was read-only.
  `close_outcome(path)` says which.

```rust
use rusqlite::{Connection, OpenFlags};

redblue_sqlite::register(redblue_sqlite::Options::default())?;
let conn = Connection::open_with_flags_and_vfs(
    "data.sqlite", OpenFlags::default(), "redblue")?;
// ... use the database ...
drop(conn);
let outcome = redblue_sqlite::close_outcome("data.sqlite");   // Some(CloseOutcome::Sealed), ...
```

Limits:

- **WAL mode works.** The seal is removed before the first write to the
  `-wal` file. A sealed file next to a non-empty `-wal` counts as not sealed
  (the seal is stale).
- **Read-only opens of sealed WAL files are immutable.** SQLite reads the main
  file directly and creates no `-wal` or `-shm`, so they work on read-only
  media. `PRAGMA journal_mode` reports `delete` on such a connection.
- **Read-write opens can wait.** While a read-only connection to a sealed WAL
  file is open (in this or another process), a read-write open waits up to
  5 seconds, then fails with `SQLITE_BUSY`.
- **Persistent WAL never seals.** With `SQLITE_FCNTL_PERSIST_WAL` the `-wal`
  file stays after close, so the file is not sealed on close. `close_outcome`
  reports `SkippedPersistentWal`, or `SkippedUncleanShutdown` when another
  process kept the `-wal`.
- **Stock SQLite leaves stale seals.** A write through plain SQLite, without
  the VFS, keeps the old trailer or cuts it off. `verify` then says corrupt
  or not sealed although the data is fine. `Verify::Require` then refuses to
  open the file (`SQLITE_CANTOPEN`).
- **Connections outside the VFS are not seen.** Only connections opened
  through `redblue` count when deciding whether the file is in use.
- **One file handle per database file** stays open until the process exits.
  SQLite's locks would be lost if it were closed. A process that opens
  thousands of different databases can run out of file handles.

## Not in scope

- Security or tamper resistance.
- Forking or changing the formats of the storage systems we integrate with.
- Mandatory verification on open.

## Releasing

Each crate is released on its own, from `main`:

1. Bump the crate's version in its `Cargo.toml` and merge that to `main`.
2. Tag the merged commit as `<crate>-v<version>`, such as
   `redblue-sqlite-v0.2.1`, and push the tag.
3. Approve the "Publish" run in GitHub Actions. It checks the tag, runs the
   crate's tests and publishes it to crates.io.

A crate that needs a new version of another goes after it: push the tags in
that order and approve each run once the one before it has finished. See
[ADR-006](docs/ADR-006-publish-from-ci.md).

## Author

Michael Wildpaner ([@lambdanature](https://github.com/lambdanature))

## License

[MIT](https://github.com/lambdanature/redblue/blob/main/LICENSE)
