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
//! # Ok(())
//! # }
//! ```
//!
//! Only databases in rollback-journal mode are supported: `PRAGMA journal_mode = WAL` fails,
//! and the VFS refuses to open WAL files.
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

pub use error::Error;
pub use options::{Options, Verify};
pub use report::{CloseOutcome, close_outcome};
pub use vfs::{VFS_NAME, register, register_as};
