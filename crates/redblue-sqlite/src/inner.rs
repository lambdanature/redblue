//! The wrapped SQLite file object as redblue [`Storage`], so the seal is read, checked and
//! removed through SQLite's own file handle and never a second one (ADR-004 section 2).

use std::ffi::{c_int, c_void};
use std::io;

use libsqlite3_sys as ffi;
use redblue::Storage;

/// The most bytes one call to the wrapped file reads or writes.
const MAX_CHUNK: usize = 1 << 30;

/// A wrapped (root VFS) file object, open.
pub(crate) struct InnerFile(*mut ffi::sqlite3_file);

impl InnerFile {
    /// # Safety
    ///
    /// `file` must be an open file object of the root VFS, with methods, that stays open while
    /// the `InnerFile` is used.
    pub(crate) unsafe fn new(file: *mut ffi::sqlite3_file) -> Self {
        InnerFile(file)
    }

    fn methods(&self) -> &ffi::sqlite3_io_methods {
        // SAFETY: new's caller guarantees an open file with methods
        unsafe { &*(*self.0).pMethods }
    }
}

/// An I/O error for SQLite result code `rc` from `what`.
fn error(what: &str, rc: c_int) -> io::Error {
    io::Error::other(format!("SQLite {what} failed with code {rc}"))
}

fn missing(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("the wrapped file has no {what}"),
    )
}

fn offset(offset: u64) -> io::Result<ffi::sqlite3_int64> {
    ffi::sqlite3_int64::try_from(offset)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset too large"))
}

impl Storage for InnerFile {
    /// The raw size, trailer included: what the wrapped file's `xFileSize` says.
    fn len(&mut self) -> io::Result<u64> {
        let size_fn = self
            .methods()
            .xFileSize
            .ok_or_else(|| missing("xFileSize"))?;
        let mut size: ffi::sqlite3_int64 = 0;
        // SAFETY: an open file and a valid out pointer
        let rc = unsafe { size_fn(self.0, &mut size) };
        if rc != ffi::SQLITE_OK {
            return Err(error("xFileSize", rc));
        }
        u64::try_from(size).map_err(|_| io::Error::other("negative file size"))
    }

    fn read_exact_at(&mut self, buf: &mut [u8], at: u64) -> io::Result<()> {
        let read = self.methods().xRead.ok_or_else(|| missing("xRead"))?;
        let mut at = at;
        for chunk in buf.chunks_mut(MAX_CHUNK) {
            let amount = c_int::try_from(chunk.len()).expect("chunks fit a c_int");
            // SAFETY: an open file, and chunk is valid for amount bytes of writing
            let rc = unsafe {
                read(
                    self.0,
                    chunk.as_mut_ptr().cast::<c_void>(),
                    amount,
                    offset(at)?,
                )
            };
            match rc {
                ffi::SQLITE_OK => {}
                ffi::SQLITE_IOERR_SHORT_READ => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the file ended before the read did",
                    ));
                }
                rc => return Err(error("xRead", rc)),
            }
            at += chunk.len() as u64;
        }
        Ok(())
    }

    fn write_all_at(&mut self, buf: &[u8], at: u64) -> io::Result<()> {
        let write = self.methods().xWrite.ok_or_else(|| missing("xWrite"))?;
        let mut at = at;
        for chunk in buf.chunks(MAX_CHUNK) {
            let amount = c_int::try_from(chunk.len()).expect("chunks fit a c_int");
            // SAFETY: an open file, and chunk is valid for amount bytes of reading
            let rc = unsafe { write(self.0, chunk.as_ptr().cast::<c_void>(), amount, offset(at)?) };
            if rc != ffi::SQLITE_OK {
                return Err(error("xWrite", rc));
            }
            at += chunk.len() as u64;
        }
        Ok(())
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        let truncate = self
            .methods()
            .xTruncate
            .ok_or_else(|| missing("xTruncate"))?;
        // SAFETY: an open file
        let rc = unsafe { truncate(self.0, offset(len)?) };
        if rc != ffi::SQLITE_OK {
            return Err(error("xTruncate", rc));
        }
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        let sync = self.methods().xSync.ok_or_else(|| missing("xSync"))?;
        // SAFETY: an open file
        let rc = unsafe { sync(self.0, ffi::SQLITE_SYNC_NORMAL) };
        if rc != ffi::SQLITE_OK {
            return Err(error("xSync", rc));
        }
        Ok(())
    }
}
