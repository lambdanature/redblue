use std::fmt;
use std::io;

/// Why sealing, unsealing or checking a file failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The file already has a version 1 seal (valid or not).
    AlreadySealed,
    /// The file has no seal.
    NotSealed,
    /// The file ends in what looks like a damaged seal.
    DamagedSeal,
    /// The file was sealed by a newer version of redblue.
    UnsupportedVersion,
    /// Reading or writing the file failed.
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::AlreadySealed => f.write_str("already sealed"),
            Error::NotSealed => f.write_str("not sealed"),
            Error::DamagedSeal => f.write_str(
                "damaged seal; if the last 64 bytes are a broken trailer, remove them by hand (truncate -s -64 FILE)",
            ),
            Error::UnsupportedVersion => {
                f.write_str("sealed by a newer, unsupported version of redblue")
            }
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
