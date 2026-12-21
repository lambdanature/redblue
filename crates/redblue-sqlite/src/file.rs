//! The shim's file object for main database files, and its I/O methods. A named main file is
//! checked on open, its trailer is hidden from SQLite, and the trailer comes off before the
//! first write (ADR-004 sections 2 and 3); everything else goes straight to the wrapped file.
//!
//! Layout as in SQLite's `ext/misc/cksumvfs.c`: SQLite allocates `szOsFile` bytes per file;
//! the [`ShimFile`] comes first and the wrapped VFS's own file object follows at
//! [`WRAPPED_OFFSET`]. `-wal` files are laid out the same way, with a
//! [`WalFile`](crate::wal::WalFile) first (see `wal.rs`). Other files are opened by the
//! wrapped VFS directly into the whole allocation and never see these methods.

use std::ffi::{CStr, c_int, c_void};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use libsqlite3_sys as ffi;
use redblue::{Inspection, Status, Storage};

use crate::inner::InnerFile;
use crate::lock::Acquire;
use crate::registry::{self, FileId, LastClose, Role};
use crate::{CloseOutcome, Options, Verify};

/// How long opening waits for SQLite's `SHARED` lock to check the seal, or for the reader byte,
/// and how often it tries.
pub(crate) const LOCK_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const LOCK_RETRY: Duration = Duration::from_millis(10);

/// The shim's part of a main database file. SQLite sees it as an `sqlite3_file`, so `base`
/// must come first.
#[repr(C)]
pub(crate) struct ShimFile {
    base: ffi::sqlite3_file,
    /// Set for named main files; nameless ones (temporary databases) are passed through.
    state: Option<Box<MainState>>,
}

/// What the shim keeps for a named main database file.
struct MainState {
    /// The file's entry in the registry.
    id: FileId,
    /// The path SQLite opened it by, to find its journal beside it.
    path: PathBuf,
    /// Whether the wrapped file was opened for writing.
    writable: bool,
    /// What the connection is to the registry; `Immutable` makes SQLite read the file as
    /// immutable (ADR-005 section 3).
    role: Role,
    /// Whether to seal the file on close even if no seal was removed.
    seal_on_close: bool,
    /// Whether this connection has seen the file without a seal. Until then, the file's end
    /// is inspected whenever its size matters: another connection may remove the seal while
    /// this one is idle. Nothing seals the file while this connection has it open.
    seen_unsealed: bool,
    /// Whether this connection turned on persistent WAL, so its `-wal` file stays after a
    /// clean close.
    persist_wal: bool,
}

/// Where the wrapped file object starts, after the larger of the shim's two file structs,
/// rounded up so it is aligned for any field the wrapped VFS may put in it.
const WRAPPED_OFFSET: usize = {
    let main = size_of::<ShimFile>();
    let wal = size_of::<crate::wal::WalFile>();
    if main > wal { main } else { wal }
}
.next_multiple_of(align_of::<u64>());

/// The `szOsFile` of a shim wrapping a VFS whose own is `root_size`.
pub(crate) fn os_file_size(root_size: c_int) -> usize {
    WRAPPED_OFFSET + usize::try_from(root_size).unwrap_or(0)
}

/// The wrapped file object inside the shim's `file`.
///
/// # Safety
///
/// `file` must be a file object of the shim's `szOsFile` bytes.
pub(crate) unsafe fn wrapped(file: *mut ffi::sqlite3_file) -> *mut ffi::sqlite3_file {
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

/// The shim's part of `file`.
///
/// # Safety
///
/// `file` must hold a [`ShimFile`] written by [`open_main`] and not yet dropped, with no other
/// reference to it alive.
unsafe fn shim_mut<'a>(file: *mut ffi::sqlite3_file) -> &'a mut ShimFile {
    // SAFETY: the caller's guarantee
    unsafe { &mut *file.cast::<ShimFile>() }
}

/// The shim's part of `file`, for reading only.
///
/// # Safety
///
/// `file` must hold a [`ShimFile`] written by [`open_main`] and not yet dropped, with no
/// mutable reference to it alive.
unsafe fn shim_ref<'a>(file: *mut ffi::sqlite3_file) -> &'a ShimFile {
    // SAFETY: the caller's guarantee
    unsafe { &*file.cast::<ShimFile>() }
}

/// Opens main database file `name` with the root VFS into the wrapped part of `file`. A named
/// file is then registered and its seal checked as `options` say.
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
    options: &Options,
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
            state: None,
        });
    }
    // SAFETY: the caller's guarantees
    let sub = unsafe { wrapped(file) };
    // Whether the file opened for writing: a read-write open may fall back to read-only
    let mut opened_flags = flags;
    // SAFETY: root is a registered VFS; sub has room for the root's szOsFile bytes
    let rc = match unsafe { (*root).xOpen } {
        Some(open) => unsafe { open(root, name, sub, flags, &mut opened_flags) },
        None => return ffi::SQLITE_CANTOPEN,
    };
    if !out_flags.is_null() {
        // SAFETY: SQLite passes a valid out pointer or null
        unsafe { *out_flags = opened_flags };
    }
    // SAFETY: the root's xOpen set sub's pMethods, to null or to its methods
    let sub_open = !unsafe { (*sub).pMethods }.is_null();
    // SQLite closes a file whose open failed only if it has methods; give the shim's methods
    // whenever the wrapped file needs closing, so x_close passes the close on
    if rc == ffi::SQLITE_OK || sub_open {
        // SAFETY: shim was initialised above
        unsafe { (*shim).base.pMethods = &IO_METHODS };
    }
    if rc != ffi::SQLITE_OK || name.is_null() {
        return rc;
    }

    let writable = opened_flags & ffi::SQLITE_OPEN_READWRITE != 0;
    // SAFETY: SQLite passes a NUL-terminated full path name for a named file
    let name = unsafe { CStr::from_ptr(name) };
    // SAFETY: sub was opened above
    match unsafe { check_on_open(name, sub, writable, options) } {
        Ok(state) => {
            // SAFETY: shim was initialised above, and nothing else refers to it yet
            unsafe { (*shim).state = Some(Box::new(state)) };
            ffi::SQLITE_OK
        }
        Err(rc) => {
            // A failed open must leave no methods, so SQLite does not close the file again
            // SAFETY: sub was opened above and has methods
            if let Some(close) = unsafe { (*(*sub).pMethods).xClose } {
                // SAFETY: closing the open file once
                unsafe { close(sub) };
            }
            // SAFETY: shim was initialised above; nothing refers to it after this
            unsafe {
                (*shim).base.pMethods = ptr::null();
                ptr::drop_in_place(shim);
            }
            rc
        }
    }
}

/// The path of a main database file, from the name SQLite gives `xOpen`.
pub(crate) fn path_of(name: &CStr) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes())))
    }
    #[cfg(not(unix))]
    {
        // SQLite's names are UTF-8 on Windows
        name.to_str().ok().map(PathBuf::from)
    }
}

/// Registers the open main file `sub` and checks its seal as `options` say, holding SQLite's
/// `SHARED` lock so no SQLite writer changes it meanwhile. Fails with a SQLite result code,
/// having let go of the registration; `SQLITE_BUSY` if a writable connection waited too long
/// for immutable readers to close or was refused as a second writer
/// (ADR-007-redblue-sqlite-single-writer).
///
/// A read-only connection stays immutable if it could take the role and the file is sealed,
/// in WAL mode, and has no stale seal (ADR-005 sections 3 and 4).
///
/// # Safety
///
/// `sub` must be an open file object of the root VFS.
unsafe fn check_on_open(
    name: &CStr,
    sub: *mut ffi::sqlite3_file,
    writable: bool,
    options: &Options,
) -> Result<MainState, c_int> {
    let path = path_of(name).ok_or(ffi::SQLITE_CANTOPEN)?;
    let id = registry::acquire(&path, writable, options.single_writer).map_err(|err| match err
        .kind()
    {
        io::ErrorKind::WouldBlock => ffi::SQLITE_BUSY,
        _ => ffi::SQLITE_IOERR,
    })?;
    // SAFETY: the caller's guarantee
    let (role, checked) = match unsafe { take_role(sub, &id, &path, writable, options.verify) } {
        Ok(found) => found,
        Err((role, rc)) => {
            registry::release(&id, role, |_| CloseOutcome::NotRequested);
            return Err(rc);
        }
    };
    Ok(MainState {
        id,
        path,
        writable,
        role,
        seal_on_close: options.seal_on_close,
        seen_unsealed: !checked.sealed,
        persist_wal: false,
    })
}

/// Picks the role of a new connection to registered file `id` and checks its seal (see
/// [`check_on_open`]). Returns the role and what the check found, or, on failure, the role
/// to release the registration with and a SQLite result code.
///
/// # Safety
///
/// `sub` must be an open file object of the root VFS, holding no lock.
unsafe fn take_role(
    sub: *mut ffi::sqlite3_file,
    id: &FileId,
    path: &Path,
    writable: bool,
    verify: Verify,
) -> Result<(Role, Checked), (Role, c_int)> {
    let mut role = if writable {
        Role::ReadWrite
    } else {
        Role::ReadOnly
    };
    // A read-only connection asks for the immutable role first
    if role == Role::ReadOnly {
        match registry::try_immutable(id) {
            Ok(true) => role = Role::Immutable,
            Ok(false) => {}
            Err(_) => return Err((role, ffi::SQLITE_IOERR)),
        }
    }
    // SAFETY: the caller's guarantee
    let checked = unsafe { check_shared(sub, id, verify, path) }.map_err(|rc| (role, rc))?;
    // It keeps that role only if the file is sealed, in WAL mode and has no stale seal
    if role == Role::Immutable && !(checked.sealed && checked.wal && !wal_has_frames(path)) {
        role = Role::ReadOnly;
        registry::leave_immutable(id).map_err(|_| (role, ffi::SQLITE_IOERR))?;
    }
    Ok((role, checked))
}

/// What [`check_shared`] found.
struct Checked {
    /// Whether the file is sealed.
    sealed: bool,
    /// Whether the header says WAL mode: bytes 18 and 19 are 2.
    wal: bool,
}

/// Takes SQLite's `SHARED` lock on `sub`, then the seal lock of registered file `id` shared,
/// checks the seal and reads the journal mode from the header, and unlocks. In WAL mode
/// SQLite's lock alone does not keep the trailer still: the first write to a `-wal` file cuts
/// it off and a checkpoint writes the main file, both under `SHARED`.
///
/// # Safety
///
/// `sub` must be an open file object of the root VFS, holding no lock.
unsafe fn check_shared(
    sub: *mut ffi::sqlite3_file,
    id: &FileId,
    verify: Verify,
    path: &Path,
) -> Result<Checked, c_int> {
    // SAFETY: the caller's guarantee
    let methods = unsafe { &*(*sub).pMethods };
    let (Some(lock), Some(unlock)) = (methods.xLock, methods.xUnlock) else {
        return Err(ffi::SQLITE_IOERR_LOCK);
    };
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        // SAFETY: an open file
        match unsafe { lock(sub, ffi::SQLITE_LOCK_SHARED) } {
            ffi::SQLITE_OK => break,
            ffi::SQLITE_BUSY if Instant::now() < deadline => thread::sleep(LOCK_RETRY),
            rc => return Err(rc),
        }
    }
    // SAFETY: the caller's guarantee; sub stays open for the call
    let mut inner = unsafe { InnerFile::new(sub) };
    let result = registry::seal_shared(id)
        .map_err(|_| ffi::SQLITE_IOERR)
        .and_then(|_seal| {
            let sealed = check(&mut inner, verify, path)?;
            let wal = is_wal_header(&mut inner).map_err(|_| ffi::SQLITE_IOERR)?;
            Ok(Checked { sealed, wal })
        });
    // SAFETY: an open file that holds the SHARED lock taken above
    let rc = unsafe { unlock(sub, ffi::SQLITE_LOCK_NONE) };
    let checked = result?;
    if rc != ffi::SQLITE_OK {
        return Err(rc);
    }
    Ok(checked)
}

/// Whether the database header says WAL mode: bytes 18 and 19 (write and read version) are 2.
/// A file too short for a header is not in WAL mode.
fn is_wal_header(file: &mut InnerFile) -> io::Result<bool> {
    if file.len()? < 20 {
        return Ok(false);
    }
    let mut versions = [0; 2];
    file.read_exact_at(&mut versions, 18)?;
    Ok(versions == [2, 2])
}

/// Inspects the file's end and applies `verify`, as redblue-redb does: whether the file is
/// sealed, or the result code it must not be opened with. A seal next to a non-empty `-wal`
/// file is stale, since a stock SQLite wrote to the `-wal` after the seal was made: its
/// digest no longer matches what SQLite will read. It is refused under [`Verify::Require`]
/// and otherwise opened unchecked, with the trailer still hidden (ADR-005 section 4).
fn check(file: &mut InnerFile, verify: Verify, path: &Path) -> Result<bool, c_int> {
    let io = |_| ffi::SQLITE_IOERR;
    match redblue::inspect_storage(file).map_err(io)? {
        Inspection::Sealed { .. } if wal_has_frames(path) => {
            if verify == Verify::Require {
                Err(ffi::SQLITE_CANTOPEN)
            } else {
                Ok(true)
            }
        }
        Inspection::Sealed { .. } => {
            if verify != Verify::Skip {
                match redblue::verify_storage(file).map_err(io)? {
                    Status::Valid => {}
                    Status::Corrupt | Status::DamagedSeal => return Err(ffi::SQLITE_CORRUPT),
                    Status::UnsupportedVersion | Status::NotSealed => {
                        return Err(ffi::SQLITE_CANTOPEN);
                    }
                }
            }
            Ok(true)
        }
        Inspection::NotSealed if verify == Verify::Require => Err(ffi::SQLITE_CANTOPEN),
        Inspection::NotSealed => Ok(false),
        Inspection::DamagedSeal => Err(ffi::SQLITE_CORRUPT),
        Inspection::UnsupportedVersion => Err(ffi::SQLITE_CANTOPEN),
        // A kind of seal this version does not know of: refuse it, as redblue-redb does
        _ => Err(ffi::SQLITE_IOERR),
    }
}

/// Before the first write, truncate or sync through this connection: removes the seal if the
/// file still has one, so SQLite neither leaves a stale one behind nor writes over it, under
/// the seal lock. In rollback mode SQLite holds its `EXCLUSIVE` lock here; a WAL checkpoint
/// writes under `SHARED`, so the seal lock keeps other connections' checks off the trailer.
/// `SQLITE_OK`, or `failed` if inspecting or removing the seal failed.
///
/// # Safety
///
/// `file` must be a file the shim opened, and SQLite must not be using it elsewhere.
unsafe fn remove_seal_before_write(file: *mut ffi::sqlite3_file, failed: c_int) -> c_int {
    // SAFETY: the caller's guarantee
    let shim = unsafe { shim_mut(file) };
    let Some(state) = shim.state.as_deref_mut() else {
        return ffi::SQLITE_OK;
    };
    if state.seen_unsealed {
        return ffi::SQLITE_OK;
    }
    // SAFETY: the shim's methods are installed only while the wrapped file is open
    let mut inner = unsafe { InnerFile::new(wrapped(file)) };
    if registry::remove_seal(&state.id, &mut inner).is_err() {
        return failed;
    }
    state.seen_unsealed = true;
    ffi::SQLITE_OK
}

/// What the last connection in this process to close a file does with the seal
/// (ADR-004 section 4): reseals the file if this process removed its seal, or
/// `seal_on_close` asks for one, and the close was clean, this connection can write and
/// nothing else has the file open. Waits only for the seal lock, while another process cuts
/// the trailer off; never for the other locks.
///
/// # Safety
///
/// `sub` must be the open wrapped file of the closing connection, holding no SQLite lock.
unsafe fn seal_on_last_close(
    sub: *mut ffi::sqlite3_file,
    state: &MainState,
    last: &mut LastClose<'_>,
) -> CloseOutcome {
    // SAFETY: the caller's guarantee
    let mut inner = unsafe { InnerFile::new(sub) };
    // Another process may be cutting the trailer off
    let inspection = match last.seal_shared() {
        Ok(_seal) => redblue::inspect_storage(&mut inner),
        Err(err) => Err(err.into()),
    };
    match inspection {
        Ok(Inspection::Sealed { .. }) => return CloseOutcome::StillSealed,
        Ok(_) => {}
        Err(err) => return failed(err),
    }
    if !last.seal_removed && !state.seal_on_close {
        return CloseOutcome::NotRequested;
    }
    match is_sqlite_database(&mut inner) {
        Ok(true) => {}
        Ok(false) => return CloseOutcome::NotRequested,
        Err(err) => return failed(err.into()),
    }
    // Only a hot rollback journal is checked before any lock: a `-wal` file may belong to
    // another open connection, which is reported as such below. The WAL is checked under
    // SQLite's EXCLUSIVE lock, in `seal_exclusive`.
    if hot_journal(&state.path) {
        return CloseOutcome::SkippedUncleanShutdown;
    }
    // A read-only coordination handle means this process could not open the file for writing
    // either, so its seal could not be trusted to stick: treated like a read-only connection
    // on every platform (an exclusive lock on it fails on Unix and works on Windows)
    if !state.writable || last.read_only {
        return CloseOutcome::SkippedReadOnly;
    }
    match last.try_exclusive() {
        Ok(Acquire::Acquired | Acquire::Unsupported) => {}
        Ok(Acquire::Busy) => return CloseOutcome::SkippedOtherHandlesOpen,
        Err(err) => {
            return CloseOutcome::Failed {
                kind: err.kind(),
                message: format!("could not take the coordination lock: {err}"),
            };
        }
    }
    // SAFETY: the caller's guarantee
    unsafe { seal_exclusive(sub, &state.path, state.persist_wal) }
}

/// Seals `sub` holding SQLite's `EXCLUSIVE` lock, so no SQLite connection elsewhere reads or
/// writes it meanwhile, then unlocks. Never waits for the lock. Checks again, under the lock,
/// for a crash left behind by another process (`path` is the database's path).
///
/// # Safety
///
/// `sub` must be an open wrapped file holding no SQLite lock.
unsafe fn seal_exclusive(
    sub: *mut ffi::sqlite3_file,
    path: &Path,
    persist_wal: bool,
) -> CloseOutcome {
    // SAFETY: the caller's guarantee
    let methods = unsafe { &*(*sub).pMethods };
    let (Some(lock), Some(unlock)) = (methods.xLock, methods.xUnlock) else {
        return CloseOutcome::Failed {
            kind: io::ErrorKind::Unsupported,
            message: "the wrapped file has no xLock or xUnlock".to_owned(),
        };
    };
    let mut outcome = None;
    for level in [ffi::SQLITE_LOCK_SHARED, ffi::SQLITE_LOCK_EXCLUSIVE] {
        // SAFETY: an open file; SQLite allows going from no lock to SHARED, and from SHARED
        // to EXCLUSIVE
        let rc = unsafe { lock(sub, level) };
        if rc & 0xff == ffi::SQLITE_BUSY {
            outcome = Some(CloseOutcome::SkippedOtherHandlesOpen);
        } else if rc != ffi::SQLITE_OK {
            outcome = Some(CloseOutcome::Failed {
                kind: io::ErrorKind::Other,
                message: format!("SQLite xLock failed with code {rc}"),
            });
        }
        if outcome.is_some() {
            break;
        }
    }
    let outcome = outcome.unwrap_or_else(|| {
        // The caller checked for a hot journal or WAL before it had any lock, so a stock-SQLite
        // writer in another process could have started a transaction and crashed since. With
        // EXCLUSIVE held nobody can start one, so look again: sealing now would leave a seal
        // next to a hot journal.
        if unclean_shutdown(path) {
            // This connection's own `-wal`, kept on purpose, unless a rollback journal is hot
            if persist_wal && !hot_journal(path) {
                return CloseOutcome::SkippedPersistentWal;
            }
            return CloseOutcome::SkippedUncleanShutdown;
        }
        // SAFETY: the caller's guarantee; sub stays open for the call
        match redblue::seal_storage(&mut unsafe { InnerFile::new(sub) }) {
            Ok(()) => CloseOutcome::Sealed,
            Err(err) => failed(err),
        }
    });
    // An unlock that fails changes nothing for the outcome: the wrapped xClose that follows
    // lets go of the file's locks anyway
    // SAFETY: an open file; unlocking to NONE is allowed from any level
    unsafe { unlock(sub, ffi::SQLITE_LOCK_NONE) };
    outcome
}

/// `Failed` with what went wrong in `err`.
fn failed(err: redblue::Error) -> CloseOutcome {
    let kind = match &err {
        redblue::Error::Io(e) => e.kind(),
        _ => io::ErrorKind::Other,
    };
    CloseOutcome::Failed {
        kind,
        message: format!("could not seal the database: {err}"),
    }
}

/// Whether `file` starts with SQLite's header string. An empty file is not a database yet.
fn is_sqlite_database(file: &mut InnerFile) -> io::Result<bool> {
    const HEADER: &[u8; 16] = b"SQLite format 3\0";
    if file.len()? < HEADER.len() as u64 {
        return Ok(false);
    }
    let mut head = [0; HEADER.len()];
    file.read_exact_at(&mut head, 0)?;
    Ok(&head == HEADER)
}

/// The first bytes of a rollback journal that holds a transaction to roll back.
const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

/// Whether SQLite left the file mid-transaction: a hot rollback journal or a non-empty `-wal`
/// file beside it. Only meaningful under SQLite's EXCLUSIVE lock, as a `-wal` file is
/// normal while another connection has the database open.
fn unclean_shutdown(path: &Path) -> bool {
    hot_journal(path) || wal_has_frames(path)
}

/// Whether a hot rollback journal sits beside `path`. When that cannot be told, it is taken
/// as hot, so the file stays unsealed. These are other files than the database, so opening
/// and closing them does not touch SQLite's locks on it (the locking trap in ADR-004).
fn hot_journal(path: &Path) -> bool {
    let beside = |suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    let mut head = [0; JOURNAL_MAGIC.len()];
    match File::open(beside("-journal")).and_then(|mut f| f.read_exact(&mut head)) {
        Ok(()) => head == JOURNAL_MAGIC,
        Err(err) => !matches!(
            err.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof
        ),
    }
}

/// Whether the `-wal` file beside `path` is non-empty. When that cannot be told (an error
/// other than not found), it counts as non-empty.
fn wal_has_frames(path: &Path) -> bool {
    let mut name = path.as_os_str().to_owned();
    name.push("-wal");
    match std::fs::metadata(PathBuf::from(name)) {
        Ok(meta) => meta.len() > 0,
        Err(err) => err.kind() != io::ErrorKind::NotFound,
    }
}

/// Calls the wrapped file's method `$method` if its methods' `iVersion` is at least `$version`
/// and it has one, else evaluates `$missing`. For main and `-wal` files alike.
macro_rules! delegate {
    ($file:expr, $version:expr, $method:ident, $missing:expr $(, $arg:expr)*) => {{
        // SAFETY: SQLite calls these methods only on files the shim opened, which are of the
        // shim's szOsFile bytes
        let sub = unsafe { $crate::file::wrapped($file) };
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

pub(crate) use delegate;

unsafe extern "C" fn x_close(file: *mut ffi::sqlite3_file) -> c_int {
    // SAFETY: SQLite closes a file once, with no other call on it running
    if let Some(state) = unsafe { shim_mut(file) }.state.take() {
        // SAFETY: the shim's methods are installed only while the wrapped file is open, and it
        // stays open until the wrapped xClose below
        let sub = unsafe { wrapped(file) };
        registry::release(&state.id, state.role, |last| {
            // SAFETY: sub is open, and SQLite makes no other call on it while closing
            unsafe { seal_on_last_close(sub, &state, last) }
        });
    }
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
    // SAFETY: SQLite calls xWrite on a file the shim opened, one call at a time
    let rc = unsafe { remove_seal_before_write(file, ffi::SQLITE_IOERR_WRITE) };
    if rc != ffi::SQLITE_OK {
        return rc;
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
    // SAFETY: SQLite calls xTruncate on a file the shim opened, one call at a time
    let rc = unsafe { remove_seal_before_write(file, ffi::SQLITE_IOERR_TRUNCATE) };
    if rc != ffi::SQLITE_OK {
        return rc;
    }
    delegate!(file, 1, xTruncate, ffi::SQLITE_IOERR_TRUNCATE, size)
}

unsafe extern "C" fn x_sync(file: *mut ffi::sqlite3_file, flags: c_int) -> c_int {
    // SAFETY: SQLite calls xSync on a file the shim opened, one call at a time
    let rc = unsafe { remove_seal_before_write(file, ffi::SQLITE_IOERR_FSYNC) };
    if rc != ffi::SQLITE_OK {
        return rc;
    }
    delegate!(file, 1, xSync, ffi::SQLITE_IOERR_FSYNC, flags)
}

unsafe extern "C" fn x_file_size(
    file: *mut ffi::sqlite3_file,
    size: *mut ffi::sqlite3_int64,
) -> c_int {
    // SAFETY: SQLite calls xFileSize on a file the shim opened, one call at a time
    let shim = unsafe { shim_mut(file) };
    if let Some(state) = shim.state.as_deref_mut()
        && !state.seen_unsealed
    {
        // SAFETY: the shim's methods are installed only while the wrapped file is open
        let mut inner = unsafe { InnerFile::new(wrapped(file)) };
        // Another connection's first write to the `-wal` file may be cutting the trailer off
        let Ok(_seal) = registry::seal_shared(&state.id) else {
            return ffi::SQLITE_IOERR_FSTAT;
        };
        match redblue::inspect_storage(&mut inner) {
            // The size without the trailer, so SQLite never sees it
            Ok(Inspection::Sealed { content_len }) => {
                let Ok(content_len) = ffi::sqlite3_int64::try_from(content_len) else {
                    return ffi::SQLITE_IOERR_FSTAT;
                };
                // SAFETY: SQLite passes a valid out pointer
                unsafe { *size = content_len };
                return ffi::SQLITE_OK;
            }
            Ok(_) => state.seen_unsealed = true,
            Err(_) => return ffi::SQLITE_IOERR_FSTAT,
        }
    }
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
    // With a chunk size set, the default VFS grows the file on a size hint, before any
    // xWrite. The trailer would then sit inside the file, where it no longer counts as a seal,
    // so the seal must come off first (the pager sends the hint before writing pages)
    if op == ffi::SQLITE_FCNTL_SIZE_HINT {
        // SAFETY: SQLite calls xFileControl on a file the shim opened, one call at a time
        let rc = unsafe { remove_seal_before_write(file, ffi::SQLITE_IOERR_WRITE) };
        if rc != ffi::SQLITE_OK {
            return rc;
        }
    }
    let rc = delegate!(file, 1, xFileControl, ffi::SQLITE_NOTFOUND, op, arg);
    if op == ffi::SQLITE_FCNTL_PERSIST_WAL && rc == ffi::SQLITE_OK {
        // SAFETY: SQLITE_FCNTL_PERSIST_WAL takes an int, which holds the setting after the
        // call whether it set or queried it
        let on = unsafe { *arg.cast::<c_int>() };
        // SAFETY: SQLite calls xFileControl on a file the shim opened, one call at a time
        if on >= 0
            && let Some(state) = unsafe { shim_mut(file) }.state.as_deref_mut()
        {
            state.persist_wal = on != 0;
        }
    }
    rc
}

unsafe extern "C" fn x_sector_size(file: *mut ffi::sqlite3_file) -> c_int {
    // 0 lets SQLite use its default sector size
    delegate!(file, 1, xSectorSize, 0)
}

unsafe extern "C" fn x_device_characteristics(file: *mut ffi::sqlite3_file) -> c_int {
    let characteristics = delegate!(file, 1, xDeviceCharacteristics, 0);
    // SAFETY: SQLite calls xDeviceCharacteristics on a file the shim opened, one call at a time
    let shim = unsafe { shim_ref(file) };
    match shim.state.as_deref() {
        // No locks, -wal or -shm: the reader byte keeps writers out (ADR-005 section 3)
        Some(state) if state.role == Role::Immutable => {
            characteristics | ffi::SQLITE_IOCAP_IMMUTABLE
        }
        _ => characteristics,
    }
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
