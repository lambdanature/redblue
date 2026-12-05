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

/// The file's length and its last `min(len, MAX_LUE_LEN)` bytes.
pub(crate) fn read_tail(file: &File) -> io::Result<(u64, Vec<u8>)> {
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(not_regular());
    }
    let len = meta.len();
    let k = len.min(MAX_LUE_LEN as u64);
    let mut f = file;
    f.seek(SeekFrom::Start(len - k))?;
    let mut tail = vec![0u8; k as usize];
    f.read_exact(&mut tail)?;
    Ok((len, tail))
}

/// Checks the seal of an open file. Does not change the file.
pub fn verify_file(file: &File) -> Result<Status, Error> {
    let (len, tail) = read_tail(file)?;
    Ok(match classify(&tail) {
        Tail::Sealed(_) => {
            let k = tail.len();
            let digest = hash_prefix(file, len - 48)?;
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

/// Looks at the end of an open file only and reports what is there. Cheap:
/// reads at most one trailer's worth of bytes and never hashes. Use
/// [`verify_file`] to check the digest. Does not change the file.
pub fn inspect_file(file: &File) -> Result<Inspection, Error> {
    let (len, tail) = read_tail(file)?;
    Ok(match classify(&tail) {
        Tail::Sealed(v) => Inspection::Sealed {
            content_len: len - v.len as u64,
        },
        Tail::DamagedSeal => Inspection::DamagedSeal,
        Tail::UnsupportedVersion => Inspection::UnsupportedVersion,
        Tail::NotSealed => Inspection::NotSealed,
    })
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

/// Seals an open file: appends a version 1 LUE and syncs it to disk. The
/// file must be open for reading and writing.
pub fn seal_file(file: &File) -> Result<(), Error> {
    let (len, tail) = read_tail(file)?;
    match classify(&tail) {
        Tail::Sealed(_) => return Err(Error::AlreadySealed),
        Tail::DamagedSeal => return Err(Error::DamagedSeal),
        Tail::UnsupportedVersion => return Err(Error::UnsupportedVersion),
        Tail::NotSealed => {}
    }
    let mut hasher = blake3::Hasher::new();
    hash_prefix_into(file, len, &mut hasher)?;
    hasher.update(&SCHEMA_UUID_V1);
    let mut lue = [0u8; LUE_V1_LEN as usize];
    lue[..16].copy_from_slice(&SCHEMA_UUID_V1);
    lue[16..48].copy_from_slice(hasher.finalize().as_bytes());
    lue[48..].copy_from_slice(&FINGERPRINT_UUID);
    let mut f = file;
    let written = f
        .seek(SeekFrom::Start(len))
        .and_then(|_| f.write_all(&lue))
        .and_then(|()| file.sync_all());
    if let Err(e) = written {
        // Never leave part of a trailer behind: a later seal would cover it.
        let _ = file.set_len(len);
        return Err(e.into());
    }
    Ok(())
}

/// Seals the file at `path`.
pub fn seal(path: impl AsRef<Path>) -> Result<(), Error> {
    seal_file(&open_rw(path.as_ref())?)
}

/// Unseals an open file: removes its version 1 LUE and syncs. Does not check
/// the digest first; call [`verify_file`] for that.
pub fn unseal_file(file: &File) -> Result<(), Error> {
    let (len, tail) = read_tail(file)?;
    match classify(&tail) {
        Tail::Sealed(v) => {
            file.set_len(len - v.len as u64)?;
            file.sync_all()?;
            Ok(())
        }
        Tail::DamagedSeal => Err(Error::DamagedSeal),
        Tail::UnsupportedVersion => Err(Error::UnsupportedVersion),
        Tail::NotSealed => Err(Error::NotSealed),
    }
}

/// Unseals the file at `path`.
pub fn unseal(path: impl AsRef<Path>) -> Result<(), Error> {
    unseal_file(&open_rw(path.as_ref())?)
}
