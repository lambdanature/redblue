//! Why registering the redblue VFS failed.

use std::fmt;
use std::io;

/// Why registering the redblue VFS with SQLite failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// A VFS of that name is already registered: another VFS, or this one with different
    /// [`Options`](crate::Options).
    AlreadyRegistered,
    /// The name is empty or contains a NUL byte.
    InvalidName,
    /// SQLite has no default VFS to wrap.
    NoDefaultVfs,
    /// SQLite refused the registration, or reading, writing or locking a file failed.
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::AlreadyRegistered => {
                f.write_str("a VFS of that name is already registered with other options")
            }
            Error::InvalidName => f.write_str("VFS names must not be empty or contain NUL"),
            Error::NoDefaultVfs => f.write_str("SQLite has no default VFS to wrap"),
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
