//! A SQLite VFS that keeps SQLite files sealed with a redblue trailer.
//!
//! A sealed file ends in a 64-byte redblue trailer that holds a BLAKE3 digest of every byte
//! before it (see the `redblue` crate). Stock SQLite reads a sealed file fine, but its writes
//! silently leave a stale seal behind or cut it off. The redblue VFS is a shim: it wraps
//! SQLite's default VFS and steps in only for main database files. See ADR-004 for the design.
//!
//! Register it once, then open databases with it by name:
//!
//! ```
//! use rusqlite::{Connection, OpenFlags};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let dir = tempfile::tempdir()?;
//! # let path = dir.path().join("data.sqlite");
//! redblue_sqlite::register(redblue_sqlite::Options::default())?;
//! let conn = Connection::open_with_flags_and_vfs(
//!     &path,
//!     OpenFlags::default(),
//!     redblue_sqlite::VFS_NAME,
//! )?;
//! conn.execute_batch("CREATE TABLE t (v TEXT); INSERT INTO t VALUES ('a')")?;
//! drop(conn);
//! assert_eq!(
//!     redblue_sqlite::close_outcome(&path),
//!     Some(redblue_sqlite::CloseOutcome::NotRequested),
//! );
//! # Ok(())
//! # }
//! ```
//!
//! When the last connection in this process closes a database, the VFS seals it again if a
//! connection removed its seal (or [`Options::seal_on_close`] is on), SQLite shut down cleanly,
//! the connection could write, and no connection in another process has the file open.
//! [`close_outcome`] tells what that close did.
//!
//! Opening waits for SQLite's `SHARED` lock to check the seal, for up to 5 seconds, then
//! fails with `SQLITE_BUSY`. So opening a second connection on the same thread while the first
//! holds SQLite's `PENDING` or `EXCLUSIVE` lock (while it commits a write, or in an
//! exclusive transaction) waits the full 5 seconds and then fails.
//!
//! With [`Options::single_writer`] only one process at a time can have a file open for
//! writing: another process's read-write open fails at once with `SQLITE_BUSY`, and
//! [`open_refusal`] tells that apart from other reasons.
//!
//! WAL mode works too: a write to the `-wal` file removes the seal first, as a write to the
//! database file does in rollback-journal mode (ADR-005). A read-only connection to a sealed
//! WAL file opens immutable (no `-wal` or `-shm`, so it works on read-only media), and
//! read-write opens wait up to 5 seconds while such connections are open. A file with a
//! persistent `-wal` is never sealed on close; [`close_outcome`] reports
//! [`CloseOutcome::SkippedPersistentWal`] when the closing connection kept it.
//!
//! The VFS depends only on `libsqlite3-sys`, so it works with any SQLite wrapper built on it,
//! not only rusqlite.

mod error;
mod file;
mod inner;
#[allow(dead_code)] // copied whole from redblue-redb, which uses every method
mod lock;
mod options;
mod registry;
mod report;
mod vfs;
mod wal;

pub use error::Error;
pub use options::{Options, Verify};
pub use report::{CloseOutcome, OpenRefusal, close_outcome, open_refusal};
pub use vfs::{VFS_NAME, register, register_as};
