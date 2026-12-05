//! Registering the shim VFS, and the VFS methods, which all go to the wrapped VFS except
//! `xOpen` for main database files (ADR-004 section 2).

use std::ffi::{CString, c_char, c_int, c_void};
use std::io;
use std::ptr;
use std::sync::{Mutex, PoisonError};

use libsqlite3_sys as ffi;

use crate::file;
use crate::{Error, Options};

/// The name [`register`] registers the VFS under.
pub const VFS_NAME: &str = "redblue";

/// What a registered shim VFS keeps in its `pAppData`.
pub(crate) struct ShimVfs {
    /// The VFS it wraps: SQLite's default when it was registered.
    pub(crate) root: *mut ffi::sqlite3_vfs,
    /// The settings it was registered with.
    pub(crate) options: Options,
}

/// The names registered by this process, with their options.
static REGISTERED: Mutex<Vec<(String, Options)>> = Mutex::new(Vec::new());

/// Registers the redblue VFS under [`VFS_NAME`]; see [`register_as`].
pub fn register(options: Options) -> Result<(), Error> {
    register_as(VFS_NAME, options)
}

/// Registers the redblue VFS under `name`, wrapping SQLite's current default VFS. It is never
/// made the default itself: open databases with it by name.
///
/// Registering the same name again is `Ok` if the options are equal, and
/// [`Error::AlreadyRegistered`] if they differ or if another VFS has that name. A registered
/// VFS stays registered for the life of the process.
pub fn register_as(name: &str, options: Options) -> Result<(), Error> {
    if name.is_empty() {
        return Err(Error::InvalidName);
    }
    let c_name = CString::new(name).map_err(|_| Error::InvalidName)?;
    let mut registered = REGISTERED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, existing)) = registered.iter().find(|(n, _)| n == name) {
        return if *existing == options {
            Ok(())
        } else {
            Err(Error::AlreadyRegistered)
        };
    }

    // SAFETY: c_name is a NUL-terminated string that outlives the call
    if !unsafe { ffi::sqlite3_vfs_find(c_name.as_ptr()) }.is_null() {
        return Err(Error::AlreadyRegistered);
    }
    // SAFETY: a null name asks for the default VFS
    let root = unsafe { ffi::sqlite3_vfs_find(ptr::null()) };
    if root.is_null() {
        return Err(Error::NoDefaultVfs);
    }
    // SAFETY: SQLite returned a registered VFS, and registered VFSs are never freed while
    // registered; we only read it
    let vfs = unsafe { shim_vfs(&*root, c_name, options.clone()) }?;
    // SAFETY: vfs is leaked, so it lives as long as SQLite may use it
    let rc = unsafe { ffi::sqlite3_vfs_register(vfs, 0) };
    if rc != ffi::SQLITE_OK {
        return Err(Error::Io(io::Error::other(format!(
            "sqlite3_vfs_register failed with code {rc}"
        ))));
    }
    registered.push((name.to_owned(), options));
    Ok(())
}

/// Builds and leaks the VFS struct that wraps `root`. Methods `root` lacks stay missing,
/// so SQLite sees the same capabilities as with `root` itself.
///
/// # Safety
///
/// `root` must be a registered VFS that stays valid for the life of the process.
unsafe fn shim_vfs(
    root: &ffi::sqlite3_vfs,
    name: CString,
    options: Options,
) -> Result<*mut ffi::sqlite3_vfs, Error> {
    let os_file = c_int::try_from(file::os_file_size(root.szOsFile)).map_err(|_| {
        Error::Io(io::Error::other(
            "the default VFS's file object is too large",
        ))
    })?;
    // Fields past iVersion 1 exist only if the root says so: reading them otherwise would read
    // past the end of its struct
    let v2 = root.iVersion >= 2;
    let v3 = root.iVersion >= 3;
    let app = Box::leak(Box::new(ShimVfs {
        root: ptr::from_ref(root).cast_mut(),
        options,
    }));
    let vfs = ffi::sqlite3_vfs {
        iVersion: root.iVersion.min(3),
        szOsFile: os_file,
        mxPathname: root.mxPathname,
        pNext: ptr::null_mut(),
        zName: name.into_raw(),
        pAppData: ptr::from_mut(app).cast(),
        xOpen: root.xOpen.and(Some(x_open)),
        xDelete: root.xDelete.and(Some(x_delete)),
        xAccess: root.xAccess.and(Some(x_access)),
        xFullPathname: root.xFullPathname.and(Some(x_full_pathname)),
        xDlOpen: root.xDlOpen.and(Some(x_dl_open)),
        xDlError: root.xDlError.and(Some(x_dl_error)),
        xDlSym: root.xDlSym.and(Some(x_dl_sym)),
        xDlClose: root.xDlClose.and(Some(x_dl_close)),
        xRandomness: root.xRandomness.and(Some(x_randomness)),
        xSleep: root.xSleep.and(Some(x_sleep)),
        xCurrentTime: root.xCurrentTime.and(Some(x_current_time)),
        xGetLastError: root.xGetLastError.and(Some(x_get_last_error)),
        xCurrentTimeInt64: if v2 {
            root.xCurrentTimeInt64.and(Some(x_current_time_int64))
        } else {
            None
        },
        xSetSystemCall: if v3 {
            root.xSetSystemCall.and(Some(x_set_system_call))
        } else {
            None
        },
        xGetSystemCall: if v3 {
            root.xGetSystemCall.and(Some(x_get_system_call))
        } else {
            None
        },
        xNextSystemCall: if v3 {
            root.xNextSystemCall.and(Some(x_next_system_call))
        } else {
            None
        },
    };
    Ok(Box::leak(Box::new(vfs)))
}

/// The shim's data for `vfs`.
///
/// # Safety
///
/// `vfs` must be a VFS built by [`shim_vfs`].
unsafe fn shim<'a>(vfs: *mut ffi::sqlite3_vfs) -> &'a ShimVfs {
    // SAFETY: shim_vfs set pAppData to a leaked ShimVfs, which is never freed
    unsafe { &*(*vfs).pAppData.cast::<ShimVfs>() }
}

/// The VFS that `vfs` wraps.
///
/// # Safety
///
/// `vfs` must be a VFS built by [`shim_vfs`].
unsafe fn root(vfs: *mut ffi::sqlite3_vfs) -> *mut ffi::sqlite3_vfs {
    // SAFETY: the caller's guarantee
    unsafe { shim(vfs).root }
}

/// Calls the root VFS's method `$method` with the root in place of the shim. The shim only
/// has the methods the root has, so the root's is there whenever SQLite calls the shim's.
macro_rules! delegate {
    ($vfs:expr, $method:ident, $missing:expr $(, $arg:expr)*) => {{
        // SAFETY: SQLite calls the shim's methods with the shim's own VFS
        let root = unsafe { root($vfs) };
        // SAFETY: root is a registered VFS that outlives the shim; reading the method is
        // within its iVersion, as shim_vfs installed this method only then
        match unsafe { (*root).$method } {
            // SAFETY: the same arguments SQLite gave the shim, with the root as VFS
            Some(method) => unsafe { method(root $(, $arg)*) },
            None => $missing,
        }
    }};
}

/// Opens a file: main database files through the shim (WAL files are refused), all other
/// files straight through the root VFS.
unsafe extern "C" fn x_open(
    vfs: *mut ffi::sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    if flags & ffi::SQLITE_OPEN_WAL != 0 {
        // Rollback journal only (ADR-004 section 5). The main file already refuses the switch
        // to WAL (file.rs); this catches any way around it. SQLite expects no methods after a
        // failed open, so it does not close the file
        // SAFETY: SQLite passes a file object of szOsFile bytes
        unsafe { (*file).pMethods = ptr::null() };
        return ffi::SQLITE_CANTOPEN;
    }
    if flags & ffi::SQLITE_OPEN_MAIN_DB == 0 {
        // The file object is entirely the root's
        return delegate!(
            vfs,
            xOpen,
            ffi::SQLITE_CANTOPEN,
            name,
            file,
            flags,
            out_flags
        );
    }
    // SAFETY: SQLite calls xOpen with the shim's own VFS
    let verify = unsafe { shim(vfs) }.options.verify;
    // SAFETY: SQLite calls xOpen with the shim's VFS and a file object of szOsFile bytes,
    // which os_file_size made room for the shim's part and the root's
    unsafe { file::open_main(root(vfs), name, file, flags, out_flags, verify) }
}

unsafe extern "C" fn x_delete(
    vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    sync_dir: c_int,
) -> c_int {
    delegate!(vfs, xDelete, ffi::SQLITE_IOERR_DELETE, name, sync_dir)
}

unsafe extern "C" fn x_access(
    vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    flags: c_int,
    out: *mut c_int,
) -> c_int {
    delegate!(vfs, xAccess, ffi::SQLITE_IOERR_ACCESS, name, flags, out)
}

unsafe extern "C" fn x_full_pathname(
    vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    n_out: c_int,
    out: *mut c_char,
) -> c_int {
    delegate!(vfs, xFullPathname, ffi::SQLITE_CANTOPEN, name, n_out, out)
}

unsafe extern "C" fn x_dl_open(vfs: *mut ffi::sqlite3_vfs, name: *const c_char) -> *mut c_void {
    delegate!(vfs, xDlOpen, ptr::null_mut(), name)
}

unsafe extern "C" fn x_dl_error(vfs: *mut ffi::sqlite3_vfs, n: c_int, out: *mut c_char) {
    delegate!(vfs, xDlError, (), n, out)
}

/// The symbol type `xDlSym` returns.
type DlSym = Option<unsafe extern "C" fn(*mut ffi::sqlite3_vfs, *mut c_void, *const c_char)>;

unsafe extern "C" fn x_dl_sym(
    vfs: *mut ffi::sqlite3_vfs,
    handle: *mut c_void,
    symbol: *const c_char,
) -> DlSym {
    delegate!(vfs, xDlSym, None, handle, symbol)
}

unsafe extern "C" fn x_dl_close(vfs: *mut ffi::sqlite3_vfs, handle: *mut c_void) {
    delegate!(vfs, xDlClose, (), handle)
}

unsafe extern "C" fn x_randomness(vfs: *mut ffi::sqlite3_vfs, n: c_int, out: *mut c_char) -> c_int {
    delegate!(vfs, xRandomness, 0, n, out)
}

unsafe extern "C" fn x_sleep(vfs: *mut ffi::sqlite3_vfs, micros: c_int) -> c_int {
    delegate!(vfs, xSleep, 0, micros)
}

unsafe extern "C" fn x_current_time(vfs: *mut ffi::sqlite3_vfs, out: *mut f64) -> c_int {
    delegate!(vfs, xCurrentTime, ffi::SQLITE_ERROR, out)
}

unsafe extern "C" fn x_get_last_error(
    vfs: *mut ffi::sqlite3_vfs,
    n: c_int,
    out: *mut c_char,
) -> c_int {
    delegate!(vfs, xGetLastError, 0, n, out)
}

unsafe extern "C" fn x_current_time_int64(
    vfs: *mut ffi::sqlite3_vfs,
    out: *mut ffi::sqlite3_int64,
) -> c_int {
    delegate!(vfs, xCurrentTimeInt64, ffi::SQLITE_ERROR, out)
}

unsafe extern "C" fn x_set_system_call(
    vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    call: ffi::sqlite3_syscall_ptr,
) -> c_int {
    delegate!(vfs, xSetSystemCall, ffi::SQLITE_NOTFOUND, name, call)
}

unsafe extern "C" fn x_get_system_call(
    vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
) -> ffi::sqlite3_syscall_ptr {
    delegate!(vfs, xGetSystemCall, None, name)
}

unsafe extern "C" fn x_next_system_call(
    vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
) -> *const c_char {
    delegate!(vfs, xNextSystemCall, ptr::null(), name)
}
