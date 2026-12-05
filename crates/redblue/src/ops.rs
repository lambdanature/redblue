//! verify, seal and unseal, on open files and on paths.

use std::fs::File;
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::format::{FINGERPRINT_UUID, LUE_V1_LEN, MAX_LUE_LEN, SCHEMA_UUID_V1, Tail, classify};
use crate::hash::{hash_prefix, hash_prefix_into};
use crate::{Error, Status};

fn not_regular() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "not a regular file")
}

/// Fails for anything but a regular file, before opening it: opening a named
/// pipe would block.
fn check_regular(path: &Path) -> io::Result<()> {
    if std::fs::metadata(path)?.is_file() {
        Ok(())
    } else {
        Err(not_regular())
    }
}

/// Somewhere a seal can be read and written: a file, or anything else that
/// holds bytes at offsets. All offsets are from the start.
// `len` takes `&mut self` (SQLite file objects need it), so an `is_empty` makes no sense.
#[allow(clippy::len_without_is_empty)]
pub trait Storage {
    /// The length in bytes.
    fn len(&mut self) -> io::Result<u64>;
    /// Fills `buf` from `offset`, or fails (`UnexpectedEof` if short).
    fn read_exact_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()>;
    /// Writes all of `buf` at `offset`, growing the storage if needed.
    fn write_all_at(&mut self, buf: &[u8], offset: u64) -> io::Result<()>;
    /// Cuts or extends the storage to `len` bytes.
    fn set_len(&mut self, len: u64) -> io::Result<()>;
    /// Makes everything written so far durable.
    fn sync(&mut self) -> io::Result<()>;
}

impl Storage for &File {
    fn len(&mut self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }
    fn read_exact_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.seek(SeekFrom::Start(offset))?;
        self.read_exact(buf)
    }
    fn write_all_at(&mut self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.seek(SeekFrom::Start(offset))?;
        self.write_all(buf)
    }
    fn set_len(&mut self, len: u64) -> io::Result<()> {
        File::set_len(self, len)
    }
    fn sync(&mut self) -> io::Result<()> {
        self.sync_all()
    }
}

/// Fails unless the open file is a regular file.
fn check_file(file: &File) -> io::Result<()> {
    if file.metadata()?.is_file() {
        Ok(())
    } else {
        Err(not_regular())
    }
}

/// The storage's length and its last `min(len, MAX_LUE_LEN)` bytes.
fn read_tail<S: Storage + ?Sized>(s: &mut S) -> io::Result<(u64, Vec<u8>)> {
    let len = s.len()?;
    let k = len.min(MAX_LUE_LEN as u64);
    let mut tail = vec![0u8; k as usize];
    s.read_exact_at(&mut tail, len - k)?;
    Ok((len, tail))
}

/// Checks the seal of a storage. Does not change it.
pub fn verify_storage<S: Storage + ?Sized>(s: &mut S) -> Result<Status, Error> {
    let (len, tail) = read_tail(s)?;
    Ok(match classify(&tail) {
        Tail::Sealed(_) => {
            let k = tail.len();
            let digest = hash_prefix(s, len - 48)?;
            if digest[..] == tail[k - 48..k - 16] {
                Status::Valid
            } else {
                Status::Corrupt
            }
        }
        Tail::DamagedSeal => Status::DamagedSeal,
        Tail::UnsupportedVersion => Status::UnsupportedVersion,
        Tail::NotSealed => Status::NotSealed,
    })
}

/// Checks the seal of an open file. Does not change the file.
pub fn verify_file(file: &File) -> Result<Status, Error> {
    check_file(file)?;
    verify_storage(&mut &*file)
}

/// What the end of a file holds, found without hashing anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Inspection {
    /// A trailer of a known version is there. Its digest is not checked, so
    /// the file may still be corrupt. `content_len` is the file's length
    /// without the trailer.
    Sealed { content_len: u64 },
    /// The trailer is partly there: probably a seal that was itself damaged.
    DamagedSeal,
    /// Sealed by a newer version of redblue that this one cannot read.
    UnsupportedVersion,
    /// No seal.
    NotSealed,
}

/// Looks at the end of a storage only and reports what is there. Cheap:
/// reads at most one trailer's worth of bytes and never hashes. Use
/// [`verify_storage`] to check the digest. Does not change the storage.
pub fn inspect_storage<S: Storage + ?Sized>(s: &mut S) -> Result<Inspection, Error> {
    let (len, tail) = read_tail(s)?;
    Ok(match classify(&tail) {
        Tail::Sealed(v) => Inspection::Sealed {
            content_len: len - v.len as u64,
        },
        Tail::DamagedSeal => Inspection::DamagedSeal,
        Tail::UnsupportedVersion => Inspection::UnsupportedVersion,
        Tail::NotSealed => Inspection::NotSealed,
    })
}

/// Looks at the end of an open file only and reports what is there. Cheap:
/// reads at most one trailer's worth of bytes and never hashes. Use
/// [`verify_file`] to check the digest. Does not change the file.
pub fn inspect_file(file: &File) -> Result<Inspection, Error> {
    check_file(file)?;
    inspect_storage(&mut &*file)
}

/// Checks the seal of the file at `path`. Opens it read-only.
pub fn verify(path: impl AsRef<Path>) -> Result<Status, Error> {
    let path = path.as_ref();
    check_regular(path)?;
    verify_file(&File::open(path)?)
}

fn open_rw(path: &Path) -> io::Result<File> {
    check_regular(path)?;
    OpenOptions::new().read(true).write(true).open(path)
}

/// Seals a storage: appends a version 1 LUE and syncs it. A failed write cuts
/// the storage back to its old length.
pub fn seal_storage<S: Storage + ?Sized>(s: &mut S) -> Result<(), Error> {
    let (len, tail) = read_tail(s)?;
    match classify(&tail) {
        Tail::Sealed(_) => return Err(Error::AlreadySealed),
        Tail::DamagedSeal => return Err(Error::DamagedSeal),
        Tail::UnsupportedVersion => return Err(Error::UnsupportedVersion),
        Tail::NotSealed => {}
    }
    let mut hasher = blake3::Hasher::new();
    hash_prefix_into(s, len, &mut hasher)?;
    hasher.update(&SCHEMA_UUID_V1);
    let mut lue = [0u8; LUE_V1_LEN as usize];
    lue[..16].copy_from_slice(&SCHEMA_UUID_V1);
    lue[16..48].copy_from_slice(hasher.finalize().as_bytes());
    lue[48..].copy_from_slice(&FINGERPRINT_UUID);
    let written = s.write_all_at(&lue, len).and_then(|()| s.sync());
    if let Err(e) = written {
        // Never leave part of a trailer behind: a later seal would cover it.
        let _ = s.set_len(len);
        return Err(e.into());
    }
    Ok(())
}

/// Seals an open file: appends a version 1 LUE and syncs it to disk. The
/// file must be open for reading and writing.
pub fn seal_file(file: &File) -> Result<(), Error> {
    check_file(file)?;
    seal_storage(&mut &*file)
}

/// Seals the file at `path`.
pub fn seal(path: impl AsRef<Path>) -> Result<(), Error> {
    seal_file(&open_rw(path.as_ref())?)
}

/// Unseals a storage: removes its version 1 LUE and syncs. Does not check
/// the digest first; call [`verify_storage`] for that.
pub fn unseal_storage<S: Storage + ?Sized>(s: &mut S) -> Result<(), Error> {
    let (len, tail) = read_tail(s)?;
    match classify(&tail) {
        Tail::Sealed(v) => {
            s.set_len(len - v.len as u64)?;
            s.sync()?;
            Ok(())
        }
        Tail::DamagedSeal => Err(Error::DamagedSeal),
        Tail::UnsupportedVersion => Err(Error::UnsupportedVersion),
        Tail::NotSealed => Err(Error::NotSealed),
    }
}

/// Unseals an open file: removes its version 1 LUE and syncs. Does not check
/// the digest first; call [`verify_file`] for that.
pub fn unseal_file(file: &File) -> Result<(), Error> {
    check_file(file)?;
    unseal_storage(&mut &*file)
}

/// Unseals the file at `path`.
pub fn unseal(path: impl AsRef<Path>) -> Result<(), Error> {
    unseal_file(&open_rw(path.as_ref())?)
}
