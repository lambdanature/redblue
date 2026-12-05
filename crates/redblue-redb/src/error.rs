//! Why a redblue-redb operation failed.

use std::fmt;
use std::io;

/// Why opening or sealing a redb file with redblue-redb failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Another redblue-redb handle has the file open in a way that conflicts: in a constructor
    /// whose [`Busy`](crate::Busy) setting is `Fail`, or in [`seal`](crate::seal).
    Busy,
    /// The file has no seal, and the [`Verify`](crate::Verify) setting is `Require`.
    NotSealed,
    /// The file is sealed, but its digest does not match: it changed after sealing.
    Corrupt,
    /// The file ends in what looks like a damaged seal.
    DamagedSeal,
    /// The file was sealed by a newer version of redblue.
    UnsupportedVersion,
    /// [`seal`](crate::seal): the file is already sealed.
    AlreadySealed,
    /// [`seal`](crate::seal): redb has to repair the database before it can be sealed.
    NeedsRepair,
    /// [`seal`](crate::seal): the file is not a redb database.
    NotRedb,
    /// Reading, writing or locking the file failed.
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Busy => f.write_str("another redblue-redb handle has the file open"),
            Error::NotSealed => f.write_str("not sealed"),
            Error::Corrupt => f.write_str("the file changed after it was sealed"),
            Error::DamagedSeal => f.write_str("damaged seal"),
            Error::UnsupportedVersion => {
                f.write_str("sealed by a newer, unsupported version of redblue")
            }
            Error::AlreadySealed => f.write_str("already sealed"),
            Error::NeedsRepair => f.write_str("the database needs repair; open it with redb first"),
            Error::NotRedb => f.write_str("not a redb database"),
            Error::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<redblue::Error> for Error {
    fn from(e: redblue::Error) -> Self {
        match e {
            redblue::Error::AlreadySealed => Error::AlreadySealed,
            redblue::Error::NotSealed => Error::NotSealed,
            redblue::Error::DamagedSeal => Error::DamagedSeal,
            redblue::Error::UnsupportedVersion => Error::UnsupportedVersion,
            redblue::Error::Io(e) => Error::Io(e),
            other => Error::Io(io::Error::other(other.to_string())),
        }
    }
}
