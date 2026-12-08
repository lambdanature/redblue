//! The shim's file object for `-wal` files (ADR-005 sections 1 and 2). In WAL mode a
//! transaction writes only the `-wal` file; the main file changes later, at a checkpoint. So
//! before the first write to a `-wal` file, the main file's seal comes off, through the
//! registry's read-write coordination handle. Recovery only reads the `-wal` file, so a
//! connection that only reads leaves the seal on. Everything else goes straight to the wrapped
//! file.
//!
//! Laid out like a main file (see `file.rs`): the [`WalFile`] first, the wrapped VFS's own
//! file object at the same offset after it.

use std::ffi::{CStr, c_int, c_void};
use std::ptr;

use libsqlite3_sys as ffi;

use crate::file::{delegate, path_of, wrapped};
use crate::registry::{self, FileId};

/// The shim's part of a `-wal` file. SQLite sees it as an `sqlite3_file`, so `base` must come
/// first.
#[repr(C)]
pub(crate) struct WalFile {
    base: ffi::sqlite3_file,
    /// The main database file's entry in the registry; `None` if SQLite named no main file.
    main: Option<FileId>,
    /// Whether the main file's seal was seen to, before this file's first write. Never reset:
    /// while this file is open, so is the main file in this process, and its coordination lock
    /// keeps other processes from sealing it again. This process seals it only at the last
    /// close, after SQLite has closed this file.
    checked: bool,
}

/// The shim's I/O methods for `-wal` files. SQLite uses no shared-memory or memory-map
/// methods on them, so version 1 is enough.
static IO_METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 1,
    xClose: Some(x_close),
    xRead: Some(x_read),
    xWrite: Some(x_write),
    xTruncate: Some(x_truncate),
    xSync: Some(x_sync),
    xFileSize: Some(x_file_size),
    xLock: Some(x_lock),
    xUnlock: Some(x_unlock),
    xCheckReservedLock: Some(x_check_reserved_lock),
    xFileControl: Some(x_file_control),
    xSectorSize: Some(x_sector_size),
    xDeviceCharacteristics: Some(x_device_characteristics),
    xShmMap: None,
    xShmLock: None,
    xShmBarrier: None,
    xShmUnmap: None,
    xFetch: None,
    xUnfetch: None,
};

/// Opens `-wal` file `name` with the root VFS into the wrapped part of `file`, remembering
/// the main database file it belongs to. That file is already open and registered; it is
/// looked up by path, never opened (the locking trap in ADR-004).
///
/// # Safety
///
/// `root` must be a registered VFS, `file` a file object of the shim's `szOsFile` bytes,
/// and the other arguments what SQLite passed to the shim's `xOpen` for a `-wal` file.
pub(crate) unsafe fn open_wal(
    root: *mut ffi::sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    let wal = file.cast::<WalFile>();
    // SAFETY: file is large enough for a WalFile and aligned for it (SQLite aligns its
    // allocations to 8 bytes); it holds nothing that needs dropping
    unsafe {
        wal.write(WalFile {
            base: ffi::sqlite3_file {
                pMethods: ptr::null(),
            },
            main: None,
            checked: false,
        });
    }
    // SAFETY: the caller's guarantee about name
    let main = match unsafe { main_file(name) } {
        Ok(main) => main,
        Err(rc) => return rc,
    };
    // SAFETY: wal was initialised above, and nothing else refers to it yet
    unsafe { (*wal).main = main };

    // SAFETY: the caller's guarantees
    let sub = unsafe { wrapped(file) };
    // SAFETY: root is a registered VFS; sub has room for the root's szOsFile bytes
    let rc = match unsafe { (*root).xOpen } {
        Some(open) => unsafe { open(root, name, sub, flags, out_flags) },
        None => return ffi::SQLITE_CANTOPEN,
    };
    // SQLite closes a file whose open failed only if it has methods; give the shim's methods
    // whenever the wrapped file needs closing, so x_close passes the close on
    // SAFETY: the root's xOpen set sub's pMethods, to null or to its methods
    if rc == ffi::SQLITE_OK || !unsafe { (*sub).pMethods }.is_null() {
        // SAFETY: wal was initialised above
        unsafe { (*wal).base.pMethods = &IO_METHODS };
    }
    rc
}

/// The registry entry of the main database file a `-wal` file named `name` belongs to:
/// `None` for a nameless one, `SQLITE_CANTOPEN` if it cannot be found.
///
/// # Safety
///
/// `name` must be null or a name SQLite passed to `xOpen` for a `-wal` file.
unsafe fn main_file(name: ffi::sqlite3_filename) -> Result<Option<FileId>, c_int> {
    if name.is_null() {
        return Ok(None);
    }
    // SAFETY: SQLite gives a -wal file a name it can map to its main database's name
    let db = unsafe { ffi::sqlite3_filename_database(name) };
    if db.is_null() {
        return Ok(None);
    }
    // SAFETY: a NUL-terminated string SQLite keeps while the main file is open
    let db = unsafe { CStr::from_ptr(db) };
    if db.is_empty() {
        return Ok(None);
    }
    let path = path_of(db).ok_or(ffi::SQLITE_CANTOPEN)?;
    FileId::of_path(&path)
        .map(Some)
        .map_err(|_| ffi::SQLITE_CANTOPEN)
}

/// The shim's part of `file`.
///
/// # Safety
///
/// `file` must hold a [`WalFile`] written by [`open_wal`], with no other reference to it
/// alive.
unsafe fn wal_mut<'a>(file: *mut ffi::sqlite3_file) -> &'a mut WalFile {
    // SAFETY: the caller's guarantee
    unsafe { &mut *file.cast::<WalFile>() }
}

unsafe extern "C" fn x_close(file: *mut ffi::sqlite3_file) -> c_int {
    delegate!(file, 1, xClose, ffi::SQLITE_OK)
}

unsafe extern "C" fn x_read(
    file: *mut ffi::sqlite3_file,
    buf: *mut c_void,
    amount: c_int,
    offset: ffi::sqlite3_int64,
) -> c_int {
    delegate!(file, 1, xRead, ffi::SQLITE_IOERR_READ, buf, amount, offset)
}

unsafe extern "C" fn x_write(
    file: *mut ffi::sqlite3_file,
    buf: *const c_void,
    amount: c_int,
    offset: ffi::sqlite3_int64,
) -> c_int {
    // SAFETY: SQLite calls xWrite on a file the shim opened, one call at a time
    let wal = unsafe { wal_mut(file) };
    if !wal.checked {
        if let Some(main) = &wal.main
            && registry::remove_seal_via_handle(main).is_err()
        {
            return ffi::SQLITE_IOERR_WRITE;
        }
        wal.checked = true;
    }
    delegate!(
        file,
        1,
        xWrite,
        ffi::SQLITE_IOERR_WRITE,
        buf,
        amount,
        offset
    )
}

unsafe extern "C" fn x_truncate(file: *mut ffi::sqlite3_file, size: ffi::sqlite3_int64) -> c_int {
    delegate!(file, 1, xTruncate, ffi::SQLITE_IOERR_TRUNCATE, size)
}

unsafe extern "C" fn x_sync(file: *mut ffi::sqlite3_file, flags: c_int) -> c_int {
    delegate!(file, 1, xSync, ffi::SQLITE_IOERR_FSYNC, flags)
}

unsafe extern "C" fn x_file_size(
    file: *mut ffi::sqlite3_file,
    size: *mut ffi::sqlite3_int64,
) -> c_int {
    delegate!(file, 1, xFileSize, ffi::SQLITE_IOERR_FSTAT, size)
}

unsafe extern "C" fn x_lock(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    delegate!(file, 1, xLock, ffi::SQLITE_IOERR_LOCK, level)
}

unsafe extern "C" fn x_unlock(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    delegate!(file, 1, xUnlock, ffi::SQLITE_IOERR_UNLOCK, level)
}

unsafe extern "C" fn x_check_reserved_lock(file: *mut ffi::sqlite3_file, out: *mut c_int) -> c_int {
    delegate!(
        file,
        1,
        xCheckReservedLock,
        ffi::SQLITE_IOERR_CHECKRESERVEDLOCK,
        out
    )
}

unsafe extern "C" fn x_file_control(
    file: *mut ffi::sqlite3_file,
    op: c_int,
    arg: *mut c_void,
) -> c_int {
    delegate!(file, 1, xFileControl, ffi::SQLITE_NOTFOUND, op, arg)
}

unsafe extern "C" fn x_sector_size(file: *mut ffi::sqlite3_file) -> c_int {
    // 0 lets SQLite use its default sector size
    delegate!(file, 1, xSectorSize, 0)
}

unsafe extern "C" fn x_device_characteristics(file: *mut ffi::sqlite3_file) -> c_int {
    delegate!(file, 1, xDeviceCharacteristics, 0)
}
