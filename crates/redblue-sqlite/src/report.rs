//! What closing a database file did.

use std::io;
use std::path::Path;

/// What the last close of a database file did, as reported by [`close_outcome`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CloseOutcome {
    /// Other connections in this process still have the file open, or none has closed it yet.
    StillOpen,
    /// The file was sealed.
    Sealed,
    /// The file was sealed when opened and nothing removed the seal, so it is still valid.
    StillSealed,
    /// Nothing asked for a seal: the file was not sealed when opened and sealing on close is
    /// off.
    NotRequested,
    /// SQLite did not shut down cleanly (a hot journal is left beside the file), so the file
    /// was left unsealed.
    SkippedUncleanShutdown,
    /// The closing connection turned on persistent WAL (`SQLITE_FCNTL_PERSIST_WAL`), so the
    /// `-wal` file stays beside the database with data the seal could not cover, and the file
    /// was left unsealed. A `-wal` kept by a connection in another process cannot be told
    /// from a crash and reports [`SkippedUncleanShutdown`](Self::SkippedUncleanShutdown).
    SkippedPersistentWal,
    /// Connections in other processes had the file open, so the file was left unsealed. Seal
    /// it later with `redblue seal` once they have closed.
    SkippedOtherHandlesOpen,
    /// The last connection was read-only, so it could not write the seal and the file was left
    /// unsealed.
    SkippedReadOnly,
    /// Sealing failed; the file is left unsealed.
    Failed {
        /// The kind of the I/O error.
        kind: io::ErrorKind,
        /// What went wrong.
        message: String,
    },
}

/// The outcome of the last close of the file at `path` in this process, or
/// [`CloseOutcome::StillOpen`] while it is open and no connection to it has closed yet.
///
/// `None` when no connection in this process has opened the file through the redblue VFS, or
/// the file cannot be found. Two paths to the same file give the same answer.
///
/// It may block while a connection in this process is opening the file and waits for another
/// process that is sealing it, or while the last close in this process is sealing it.
pub fn close_outcome(path: impl AsRef<Path>) -> Option<CloseOutcome> {
    crate::registry::last_outcome(path.as_ref())
}

/// Why the VFS refused a read-write open with `SQLITE_BUSY`, as reported by
/// [`open_refusal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OpenRefusal {
    /// Another process has the file open for writing, and this open or that process uses
    /// [`Options::single_writer`](crate::Options::single_writer). A single-writer open is
    /// refused at once; one without the option waits 5 seconds first.
    OtherWriter,
    /// An immutable reader had the file open for longer than the open waits (5 seconds).
    ImmutableReader,
}

/// Why the last read-write open of the file at `path` in this process was refused by the
/// VFS, for telling a `SQLITE_BUSY` from the open apart.
///
/// `None` when that open was not refused by the VFS (a `SQLITE_BUSY` from SQLite's own locks
/// reads as `None`), when no connection in this process opened the file for writing through
/// the redblue VFS, or when the file cannot be found. Each read-write open clears it first, so
/// ask right after the open fails. Two paths to the same file give the same answer.
pub fn open_refusal(path: impl AsRef<Path>) -> Option<OpenRefusal> {
    crate::registry::last_refusal(path.as_ref())
}
