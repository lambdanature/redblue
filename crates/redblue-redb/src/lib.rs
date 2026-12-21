//! A redb storage backend that keeps redb files sealed with a redblue trailer.
//!
//! A sealed file ends in a 64-byte redblue trailer that holds a BLAKE3 digest of every byte
//! before it (see the `redblue` crate). Stock redb refuses such a file, except for read-only
//! opens in its `SingleWriter` and `MultiWriter` modes. [`SealedBackend`] wraps redb's own
//! `FileBackend` and sits between redb and the file:
//!
//! - [`SealedBackend::read_only`], for `Builder::open_read_only_with_backend`, shows redb
//!   the file without its trailer and never writes, so the seal stays in place.
//! - [`SealedBackend::writable`], for `Builder::create_with_backend`, removes the seal
//!   before redb sees the file, and puts a fresh one back when redb closes cleanly.
//! - [`seal`] seals a closed database by hand.
//!
//! Both constructors return the backend and a [`CloseReport`]. See ADR-002 for the design.
//!
//! # Write, then seal
//!
//! [`seal`] refuses a database that needs repair or that another redblue-redb handle has open;
//! `redblue::seal` would seal either.
//!
//! ```
//! use redb::{Builder, TableDefinition};
//! use redblue_redb::{Options, SealedBackend};
//!
//! const TABLE: TableDefinition<&str, u64> = TableDefinition::new("files");
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let dir = tempfile::tempdir()?;
//! # let path = dir.path().join("data.redb");
//! let (backend, _report) = SealedBackend::writable(&path, Options::default())?;
//! let db = Builder::new().create_with_backend(backend)?;
//! let txn = db.begin_write()?;
//! txn.open_table(TABLE)?.insert("a.txt", 42)?;
//! txn.commit()?;
//! db.close()?;
//!
//! redblue_redb::seal(&path)?;
//! assert_eq!(redblue::verify(&path)?, redblue::Status::Valid);
//! # Ok(())
//! # }
//! ```
//!
//! # Seal on close
//!
//! With [`Options::seal_on_close`], a writable backend seals the file whenever redb closes it
//! cleanly, even if it was not sealed when opened. Hashing reads the whole file on every
//! close, so it is off by default. A file that was sealed when opened is sealed again on
//! close either way.
//!
//! Closing never fails because of the seal, and dropping a database discards redb's errors,
//! so the [`CloseReport`] tells what closing did: [`CloseOutcome::Sealed`], or why the file
//! was left unsealed. It stays valid after the database is closed or dropped.
//!
//! ```
//! use redb::{Builder, TableDefinition};
//! use redblue_redb::{CloseOutcome, Options, SealedBackend};
//!
//! const TABLE: TableDefinition<&str, u64> = TableDefinition::new("files");
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let dir = tempfile::tempdir()?;
//! # let path = dir.path().join("data.redb");
//! let mut options = Options::default();
//! options.seal_on_close = true;
//! let (backend, report) = SealedBackend::writable(&path, options)?;
//! let db = Builder::new().create_with_backend(backend)?;
//! let txn = db.begin_write()?;
//! txn.open_table(TABLE)?.insert("a.txt", 42)?;
//! txn.commit()?;
//! assert_eq!(report.outcome(), CloseOutcome::StillOpen);
//! drop(db);
//!
//! // With other redblue-redb handles open, this would be SkippedOtherHandlesOpen: seal
//! // later with redblue_redb::seal
//! assert_eq!(report.outcome(), CloseOutcome::Sealed);
//! assert_eq!(redblue::verify(&path)?, redblue::Status::Valid);
//! # Ok(())
//! # }
//! ```
//!
//! # Read a sealed archive
//!
//! [`Verify::Require`] checks the digest before redb sees the file, and refuses a file that
//! is not sealed. Checking reads the whole file. The default, [`Verify::IfSealed`], checks a
//! sealed file but also opens an unsealed one; [`Verify::Skip`] does not check at all.
//! The file is left unchanged.
//!
//! ```
//! use redb::{Builder, ReadableDatabase, ReadableTable, TableDefinition};
//! use redblue_redb::{Options, SealedBackend, Verify};
//!
//! const TABLE: TableDefinition<&str, u64> = TableDefinition::new("files");
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let dir = tempfile::tempdir()?;
//! # let path = dir.path().join("data.redb");
//! # let db = redb::Database::create(&path)?;
//! # let txn = db.begin_write()?;
//! # txn.open_table(TABLE)?.insert("a.txt", 42)?;
//! # txn.commit()?;
//! # drop(db);
//! # redblue_redb::seal(&path)?;
//! let mut options = Options::default();
//! options.verify = Verify::Require;
//! let (backend, _report) = SealedBackend::read_only(&path, options)?;
//! let db = Builder::new().open_read_only_with_backend(backend)?;
//! let size = db.begin_read()?.open_table(TABLE)?.get("a.txt")?.map(|v| v.value());
//! assert_eq!(size, Some(42));
//! # drop(db);
//! # assert_eq!(redblue::verify(&path)?, redblue::Status::Valid);
//! # Ok(())
//! # }
//! ```
//!
//! # Reopen a sealed database for writing
//!
//! The writable constructor removes the seal before redb sees the file, and closing seals it
//! again with a new digest, provided redb shut down cleanly and no other redblue-redb handle
//! has the file open. A crash in between leaves the file unsealed, never with a stale seal.
//!
//! By default ([`Verify::IfSealed`]) the constructor checks the seal before removing it and
//! returns [`Error::Corrupt`] if the content has rotted, so damage is never sealed again
//! under a fresh digest. With [`Verify::Skip`] the seal comes off unchecked, which saves
//! reading the whole file but re-seals any damage on close.
//!
//! ```
//! use redb::{Builder, TableDefinition};
//! use redblue_redb::{CloseOutcome, Options, SealedBackend};
//!
//! const TABLE: TableDefinition<&str, u64> = TableDefinition::new("files");
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let dir = tempfile::tempdir()?;
//! # let path = dir.path().join("data.redb");
//! # drop(redb::Database::create(&path)?);
//! # redblue_redb::seal(&path)?;
//! let (backend, report) = SealedBackend::writable(&path, Options::default())?;
//! assert_eq!(redblue::verify(&path)?, redblue::Status::NotSealed);
//! let db = Builder::new().create_with_backend(backend)?;
//! let txn = db.begin_write()?;
//! txn.open_table(TABLE)?.insert("b.txt", 7)?;
//! txn.commit()?;
//! db.close()?;
//!
//! assert_eq!(report.outcome(), CloseOutcome::Sealed);
//! assert_eq!(redblue::verify(&path)?, redblue::Status::Valid);
//! # Ok(())
//! # }
//! ```
//!
//! # Several handles on one file
//!
//! Every redblue-redb handle holds a shared lock on one byte of the file (the coordination
//! lock) while it is open. Changing the trailer needs that lock exclusively, so a handle's
//! view of the trailer never changes under it. This works in all three redb concurrency
//! modes.
//!
//! Two cases conflict with other handles: a writable backend on a sealed file needs every
//! other handle closed, and any backend has to stay clear while a writer removes or adds a
//! seal. [`Options::busy`] chooses what the constructors do then:
//!
//! - [`Busy::Fail`] (default) returns [`Error::Busy`]. A sealed file stays sealed.
//! - [`Busy::Wait`] blocks until the other handles have closed. It waits before redb takes
//!   any locks of its own, so it cannot deadlock with them, but it waits indefinitely if
//!   another handle never closes. There is no timeout.
//!
//! Only the constructors wait. Closing never does: when other handles are open, it leaves the
//! file unsealed and reports [`CloseOutcome::SkippedOtherHandlesOpen`]. [`seal`] never waits
//! either and returns [`Error::Busy`].
//!
//! On Unix platforms without byte-range locks (other than Linux and the Apple platforms, such
//! as FreeBSD), handles lock the whole file instead, as redb does there: a reader shared, a
//! writer exclusively from construction until it has sealed on close. A writer and a reader
//! then exclude each other as above. Where locks are refused (file systems without them, or
//! whole-file locks refused too), handles go on uncoordinated, as redb does;
//! [`CloseReport::coordinated`] says so. That is safe in redb's default `ExclusiveWriter`
//! mode, and redb refuses the shared modes there.
//!
//! # Not supported
//!
//! - Mixing stock redb and redblue-redb processes on one file is not supported. Stock redb
//!   does not take the coordination lock, so a redblue-redb writer could change the trailer
//!   under it. To use a sealed file with stock redb, remove the seal first with
//!   `redblue::unseal`.
//! - redb versions other than 5.x.

mod backend;
mod error;
mod lock;
mod options;
mod report;

use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

pub use backend::SealedBackend;
pub use error::Error;
pub use options::{Busy, Options, Verify};
pub use report::{CloseOutcome, CloseReport};

use backend::{GOD_BYTE_OFFSET, RECOVERY_REQUIRED, REDB_MAGIC};
use lock::{Acquire, CoordLock};

/// Seals the closed redb database at `path` (ADR-002 section 5).
///
/// Unlike `redblue::seal`, it refuses a file that is not a redb database
/// ([`Error::NotRedb`]), a database that needs repair ([`Error::NeedsRepair`]: open it with
/// redb first), and a file that another redblue-redb handle has open ([`Error::Busy`]; it
/// never waits). A sealed file is [`Error::AlreadySealed`]. On platforms without byte-range
/// locks it locks the whole file instead; where locks are refused it seals uncoordinated, as
/// the backends do.
pub fn seal(path: impl AsRef<Path>) -> Result<(), Error> {
    // Read and write: an exclusive lock needs a handle open for writing on Linux and the Apple
    // platforms
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut coord = CoordLock::new(file);
    let acquired = match coord.try_exclusive()? {
        // As the backends do; held until the file is closed on return
        Acquire::Unsupported if lock::whole_file_fallback() => {
            lock::try_whole(coord.file(), true, false)?
        }
        acquired => acquired,
    };
    if acquired == Acquire::Busy {
        return Err(Error::Busy);
    }

    let mut header = [0u8; GOD_BYTE_OFFSET as usize + 1];
    let mut file = coord.file();
    file.seek(SeekFrom::Start(0))?;
    match file.read_exact(&mut header) {
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Err(Error::NotRedb),
        read => read?,
    }
    if header[..REDB_MAGIC.len()] != REDB_MAGIC {
        return Err(Error::NotRedb);
    }
    if header[GOD_BYTE_OFFSET as usize] & RECOVERY_REQUIRED != 0 {
        return Err(Error::NeedsRepair);
    }

    redblue::seal_file(coord.file())?;
    Ok(())
}
