//! The shim's file object for main database files, and its I/O methods. For now every method
//! goes straight to the wrapped file; later the main-file logic of ADR-004 hooks in here.
//!
//! Layout as in SQLite's `ext/misc/cksumvfs.c`: SQLite allocates `szOsFile` bytes per file;
//! the [`ShimFile`] comes first and the wrapped VFS's own file object follows at
//! [`WRAPPED_OFFSET`]. Files other than main databases are opened by the wrapped VFS
//! directly into the whole allocation and never see these methods.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;

use libsqlite3_sys as ffi;

/// The shim's part of a main database file. SQLite sees it as an `sqlite3_file`, so `base`
/// must come first.
#[repr(C)]
pub(crate) struct ShimFile {
    base: ffi::sqlite3_file,
}

/// Where the wrapped file object starts, rounded up so it is aligned for any field the
/// wrapped VFS may put in it.
const WRAPPED_OFFSET: usize = size_of::<ShimFile>().next_multiple_of(align_of::<u64>());

/// The `szOsFile` of a shim wrapping a VFS whose own is `root_size`.
pub(crate) fn os_file_size(root_size: c_int) -> usize {
    WRAPPED_OFFSET + usize::try_from(root_size).unwrap_or(0)
}

/// The wrapped file object inside the shim's `file`.
///
/// # Safety
///
/// `file` must be a file object of the shim's `szOsFile` bytes.
unsafe fn wrapped(file: *mut ffi::sqlite3_file) -> *mut ffi::sqlite3_file {
    // SAFETY: os_file_size made the allocation WRAPPED_OFFSET bytes longer than the root's
    // file object, so the offset stays inside it
    unsafe { file.cast::<u8>().add(WRAPPED_OFFSET).cast() }
}

/// The shim's I/O methods, for main database files.
static IO_METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 3,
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
    xShmMap: Some(x_shm_map),
    xShmLock: Some(x_shm_lock),
    xShmBarrier: Some(x_shm_barrier),
    xShmUnmap: Some(x_shm_unmap),
    xFetch: Some(x_fetch),
    xUnfetch: Some(x_unfetch),
};

/// Opens main database file `name` with the root VFS into the wrapped part of `file`.
///
/// # Safety
///
/// `root` must be a registered VFS, `file` a file object of the shim's `szOsFile` bytes,
/// and the other arguments what SQLite passed to the shim's `xOpen`.
pub(crate) unsafe fn open_main(
    root: *mut ffi::sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    let shim = file.cast::<ShimFile>();
    // SAFETY: file is large enough for a ShimFile and aligned for it (SQLite aligns its
    // allocations to 8 bytes); it holds no ShimFile yet, so nothing is overwritten that needs
    // dropping
    unsafe {
        shim.write(ShimFile {
            base: ffi::sqlite3_file {
                pMethods: ptr::null(),
            },
        });
    }
    // SAFETY: the caller's guarantees
    let sub = unsafe { wrapped(file) };
    // SAFETY: root is a registered VFS; sub has room for the root's szOsFile bytes
    let rc = match unsafe { (*root).xOpen } {
        Some(open) => unsafe { open(root, name, sub, flags, out_flags) },
        None => return ffi::SQLITE_CANTOPEN,
    };
    // SAFETY: the root's xOpen set sub's pMethods, to null or to its methods
    let sub_open = !unsafe { (*sub).pMethods }.is_null();
    // SQLite closes a file whose open failed only if it has methods; give the shim's methods
    // whenever the wrapped file needs closing, so x_close passes the close on
    if rc == ffi::SQLITE_OK || sub_open {
        // SAFETY: shim was initialised above
        unsafe { (*shim).base.pMethods = &IO_METHODS };
    }
    rc
}

/// Calls the wrapped file's method `$method` if its methods' `iVersion` is at least `$version`
/// and it has one, else evaluates `$missing`.
macro_rules! delegate {
    ($file:expr, $version:expr, $method:ident, $missing:expr $(, $arg:expr)*) => {{
        // SAFETY: SQLite calls these methods only on files the shim opened, which are of the
        // shim's szOsFile bytes
        let sub = unsafe { wrapped($file) };
        // SAFETY: the shim's methods are only installed when the wrapped file has methods
        let methods = unsafe { &*(*sub).pMethods };
        if methods.iVersion < $version {
            $missing
        } else {
            match methods.$method {
                // SAFETY: the same arguments SQLite gave the shim, with the wrapped file
                Some(method) => unsafe { method(sub $(, $arg)*) },
                None => $missing,
            }
        }
    }};
}

unsafe extern "C" fn x_close(file: *mut ffi::sqlite3_file) -> c_int {
    let rc = delegate!(file, 1, xClose, ffi::SQLITE_OK);
    // SAFETY: open_main wrote a ShimFile here, and SQLite closes a file once
    unsafe { ptr::drop_in_place(file.cast::<ShimFile>()) };
    rc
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
    // SAFETY: for SQLITE_FCNTL_PRAGMA, SQLite passes an array of three C strings
    if op == ffi::SQLITE_FCNTL_PRAGMA && unsafe { is_switch_to_wal(arg.cast()) } {
        return refuse_wal(arg.cast());
    }
    delegate!(file, 1, xFileControl, ffi::SQLITE_NOTFOUND, op, arg)
}

/// The message a refused switch to WAL mode fails with.
const WAL_REFUSED: &CStr = c"redblue-sqlite supports only rollback journal modes, not WAL";

/// Whether the pragma in `args` (an `SQLITE_FCNTL_PRAGMA` argument: result slot, name,
/// value or null) sets `journal_mode` to WAL. SQLite has already stripped the schema and
/// dequoted the value.
///
/// Refusing the pragma itself matters: once SQLite has switched, it has written WAL mode into
/// the header, and the shim's refusal to open the `-wal` file would come too late
/// (ADR-004 section 5).
///
/// # Safety
///
/// `args` must point to the three entries SQLite passes with `SQLITE_FCNTL_PRAGMA`.
unsafe fn is_switch_to_wal(args: *mut *mut c_char) -> bool {
    // SAFETY: the caller's guarantee; name is never null, value is null for a query
    let (name, value) = unsafe { (*args.add(1), *args.add(2)) };
    if name.is_null() || value.is_null() {
        return false;
    }
    // SAFETY: both are NUL-terminated strings owned by SQLite for the call
    let (name, value) = unsafe { (CStr::from_ptr(name), CStr::from_ptr(value)) };
    name.to_bytes().eq_ignore_ascii_case(b"journal_mode")
        && value.to_bytes().eq_ignore_ascii_case(b"wal")
}

/// Fails the pragma in `args` with [`WAL_REFUSED`], as `SQLITE_FCNTL_PRAGMA` documents: an
/// error code, and the message in the result slot, allocated by SQLite.
fn refuse_wal(args: *mut *mut c_char) -> c_int {
    // SAFETY: "%s" with one C string argument; SQLite frees the result with sqlite3_free
    let message = unsafe { ffi::sqlite3_mprintf(c"%s".as_ptr(), WAL_REFUSED.as_ptr()) };
    // SAFETY: args comes from SQLITE_FCNTL_PRAGMA, whose first entry is the result slot,
    // null on entry
    unsafe { *args = message };
    ffi::SQLITE_ERROR
}

unsafe extern "C" fn x_sector_size(file: *mut ffi::sqlite3_file) -> c_int {
    // 0 lets SQLite use its default sector size
    delegate!(file, 1, xSectorSize, 0)
}

unsafe extern "C" fn x_device_characteristics(file: *mut ffi::sqlite3_file) -> c_int {
    delegate!(file, 1, xDeviceCharacteristics, 0)
}

unsafe extern "C" fn x_shm_map(
    file: *mut ffi::sqlite3_file,
    region: c_int,
    size: c_int,
    extend: c_int,
    out: *mut *mut c_void,
) -> c_int {
    delegate!(
        file,
        2,
        xShmMap,
        ffi::SQLITE_IOERR_SHMMAP,
        region,
        size,
        extend,
        out
    )
}

unsafe extern "C" fn x_shm_lock(
    file: *mut ffi::sqlite3_file,
    offset: c_int,
    n: c_int,
    flags: c_int,
) -> c_int {
    delegate!(
        file,
        2,
        xShmLock,
        ffi::SQLITE_IOERR_SHMLOCK,
        offset,
        n,
        flags
    )
}

unsafe extern "C" fn x_shm_barrier(file: *mut ffi::sqlite3_file) {
    delegate!(file, 2, xShmBarrier, ())
}

unsafe extern "C" fn x_shm_unmap(file: *mut ffi::sqlite3_file, delete: c_int) -> c_int {
    delegate!(file, 2, xShmUnmap, ffi::SQLITE_OK, delete)
}

unsafe extern "C" fn x_fetch(
    file: *mut ffi::sqlite3_file,
    offset: ffi::sqlite3_int64,
    amount: c_int,
    out: *mut *mut c_void,
) -> c_int {
    delegate!(
        file,
        3,
        xFetch,
        {
            // No memory map: SQLite falls back to xRead
            // SAFETY: SQLite passes a valid out pointer
            unsafe { *out = ptr::null_mut() };
            ffi::SQLITE_OK
        },
        offset,
        amount,
        out
    )
}

unsafe extern "C" fn x_unfetch(
    file: *mut ffi::sqlite3_file,
    offset: ffi::sqlite3_int64,
    page: *mut c_void,
) -> c_int {
    delegate!(file, 3, xUnfetch, ffi::SQLITE_OK, offset, page)
}
