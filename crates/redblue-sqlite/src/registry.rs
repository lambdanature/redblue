//! The process-wide registry of coordination handles (ADR-004 section 6).
//!
//! Every database file opened through the VFS gets one entry, keyed by the file's identity so
//! two paths to the same file share it. The entry counts the connections this process has open
//! on the file and holds the coordination lock: shared while any is open, released when the
//! last one has closed.
//!
//! An entry's handles are never closed, and entries are never removed. On Unix, closing any
//! handle to a file drops all of the process's POSIX locks on it, SQLite's included (the
//! locking trap in ADR-004). Releasing the lock leaves the handle open.

use crate::lock::{Acquire, COORD_BYTE, CoordLock, Held};
use crate::report::CloseOutcome;
use redblue::{Inspection, Storage};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// A file's identity: device and inode on Unix, volume serial number and file index on
/// Windows. Stable while the file is open, which the registry's handles make sure of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct FileId {
    volume: u64,
    index: u64,
}

impl FileId {
    /// The identity of an open file.
    fn of_file(file: &File) -> io::Result<Self> {
        sys::file_id(file)
    }

    /// The identity of the file at `path`, without keeping it open. On Unix it is not opened
    /// at all: closing it again would drop SQLite's locks.
    pub(crate) fn of_path(path: &Path) -> io::Result<Self> {
        sys::path_id(path)
    }
}

/// One file's coordination state.
struct Entry {
    /// A read-only handle, opened when the first connection was read-only or the file could
    /// not be opened for writing.
    ro: Option<CoordLock>,
    /// A read-write handle, which an exclusive lock needs. Once open, the lock is taken on it.
    rw: Option<CoordLock>,
    /// The connections this process has open on the file.
    count: usize,
    /// Whether a connection removed the seal since the file was last fully closed.
    seal_removed: bool,
    last_outcome: CloseOutcome,
}

impl Entry {
    /// The handle the lock is taken on: the read-write one when there is one.
    fn active(&mut self) -> Option<&mut CoordLock> {
        self.rw.as_mut().or(self.ro.as_mut())
    }
}

type Table = HashMap<FileId, Arc<Mutex<Entry>>>;

static TABLE: Mutex<Option<Table>> = Mutex::new(None);

// A panic while holding a lock leaves the state as consistent as it was at the panic; keep going
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The entry for `id`, created when there is none. The table is locked only for the lookup.
fn entry(id: FileId) -> Arc<Mutex<Entry>> {
    let mut table = lock(&TABLE);
    let entry = table.get_or_insert_with(HashMap::new).entry(id);
    Arc::clone(entry.or_insert_with(|| {
        Arc::new(Mutex::new(Entry {
            ro: None,
            rw: None,
            count: 0,
            seal_removed: false,
            last_outcome: CloseOutcome::StillOpen,
        }))
    }))
}

fn existing(id: &FileId) -> Option<Arc<Mutex<Entry>>> {
    lock(&TABLE).as_ref()?.get(id).cloned()
}

/// Handles opened for a file that turned out to be another one than the entry's (the path was
/// replaced in between). Kept rather than closed, like every other handle.
static STRAYS: Mutex<Vec<File>> = Mutex::new(Vec::new());

/// Opens a handle on the file at `path`, which must still be the file `id` names.
fn open_handle(path: &Path, id: FileId, write: bool) -> io::Result<CoordLock> {
    let file = OpenOptions::new().read(true).write(write).open(path)?;
    match FileId::of_file(&file) {
        Ok(found) if found == id => Ok(CoordLock::new(Arc::new(file), COORD_BYTE)),
        found => {
            lock(&STRAYS).push(file);
            found?;
            Err(io::Error::other(
                "the database file was replaced while it was being opened",
            ))
        }
    }
}

fn is_read_only_refusal(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
    )
}

/// Registers a connection opening the file at `path` and returns the file's identity, for
/// [`remove_seal`] and [`release`].
///
/// The first connection in this process takes the coordination lock shared, waiting for a
/// closing connection elsewhere that is sealing the file. Where byte-range locks are not
/// supported it goes on uncoordinated. A writable connection gets a read-write handle unless
/// the file cannot be opened for writing.
pub(crate) fn acquire(path: &Path, writable: bool) -> io::Result<FileId> {
    let id = FileId::of_path(path)?;
    let entry = entry(id);
    let mut entry = lock(&entry);

    if entry.rw.is_none() && (writable || entry.ro.is_none()) {
        match open_handle(path, id, true) {
            Ok(rw) => entry.rw = Some(rw),
            Err(err) if is_read_only_refusal(&err) => {
                if entry.ro.is_none() {
                    entry.ro = Some(open_handle(path, id, false)?);
                }
            }
            Err(err) => return Err(err),
        }
    }

    // Takes the lock on the read-write handle when there is one; a read-only handle that held
    // it lets go after, so the byte stays locked throughout
    let entry = &mut *entry;
    let first = entry.count == 0;
    let active = entry.active().expect("a handle was opened above");
    if first || active.held() == Held::None {
        match active.wait_shared()? {
            Acquire::Acquired | Acquire::Unsupported => {}
            // Waiting never comes back busy
            Acquire::Busy => unreachable!("waiting for a shared lock returned busy"),
        }
        if !first && let (Some(ro), Some(_)) = (entry.ro.as_mut(), entry.rw.as_ref()) {
            ro.release()?;
        }
    }
    entry.count += 1;
    Ok(id)
}

/// Removes the seal of registered file `id` if it still has one, through `via`: inspects
/// its end and, if sealed, cuts the trailer off, syncs, and records that the last close should
/// seal the file again.
///
/// Runs with the file's entry locked. The main file's hook and the `-wal` file's hook both
/// come through here, so in one process an inspection that saw the seal cannot cut the file
/// after another hook already removed it and SQLite wrote past the old end.
pub(crate) fn remove_seal(id: &FileId, via: &mut dyn Storage) -> io::Result<()> {
    let entry = existing(id).ok_or_else(not_registered)?;
    let mut entry = lock(&entry);
    if cut_seal(via)? {
        entry.seal_removed = true;
    }
    Ok(())
}

/// [`remove_seal`] through the entry's read-write coordination handle, for a connection that
/// writes the file without going through its own handle (the `-wal` file's hook).
/// `PermissionDenied` if the file could not be opened for writing.
pub(crate) fn remove_seal_via_handle(id: &FileId) -> io::Result<()> {
    let entry = existing(id).ok_or_else(not_registered)?;
    let mut entry = lock(&entry);
    let entry = &mut *entry;
    let Some(rw) = entry.rw.as_ref() else {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the database file has no read-write coordination handle",
        ));
    };
    if cut_seal(&mut rw.file())? {
        entry.seal_removed = true;
    }
    Ok(())
}

/// Cuts the trailer off `via` and syncs if it is sealed; `Ok(true)` if it was.
fn cut_seal(via: &mut dyn Storage) -> io::Result<bool> {
    let inspection = redblue::inspect_storage(via).map_err(|err| match err {
        redblue::Error::Io(err) => err,
        err => io::Error::other(err),
    })?;
    let Inspection::Sealed { content_len } = inspection else {
        return Ok(false);
    };
    via.set_len(content_len)?;
    via.sync()?;
    Ok(true)
}

fn not_registered() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "the database file is not registered",
    )
}

/// What the last connection to close a file may do before the lock is let go.
pub(crate) struct LastClose<'a> {
    /// Whether a connection removed the seal since the file was last fully closed.
    pub(crate) seal_removed: bool,
    /// Whether the lock is on a read-only handle: the file could not be opened for writing.
    /// An exclusive lock on it fails on Unix and works on Windows.
    pub(crate) read_only: bool,
    lock: Option<&'a mut CoordLock>,
}

impl LastClose<'_> {
    /// Tries to take the coordination lock exclusively, without waiting: `Busy` while another
    /// process has the file open.
    pub(crate) fn try_exclusive(&mut self) -> io::Result<Acquire> {
        match self.lock.as_deref_mut() {
            Some(lock) => lock.try_exclusive(),
            None => Ok(Acquire::Unsupported),
        }
    }
}

/// Registers a connection closing the file. The last one calls `on_last`, which decides the
/// outcome, then lets go of the lock (keeping the handles open) and forgets the removed seal.
/// The outcome is stored for [`close_outcome`](crate::close_outcome) and returned.
///
/// `on_last` runs with the file's entry locked, so connections opening the file wait for it;
/// it must not call back into the registry for the same file.
pub(crate) fn release(
    id: &FileId,
    on_last: impl FnOnce(&mut LastClose<'_>) -> CloseOutcome,
) -> CloseOutcome {
    let Some(entry) = existing(id) else {
        debug_assert!(false, "release without acquire");
        return CloseOutcome::StillOpen;
    };
    let mut entry = lock(&entry);
    let entry = &mut *entry;
    debug_assert!(entry.count > 0, "more releases than acquires");
    entry.count = entry.count.saturating_sub(1);
    if entry.count > 0 {
        entry.last_outcome = CloseOutcome::StillOpen;
        return CloseOutcome::StillOpen;
    }

    let seal_removed = entry.seal_removed;
    let read_only = entry.rw.is_none();
    let mut outcome = {
        let mut last = LastClose {
            seal_removed,
            read_only,
            lock: entry.active(),
        };
        on_last(&mut last)
    };
    for handle in [entry.rw.as_mut(), entry.ro.as_mut()].into_iter().flatten() {
        if let Err(err) = handle.release()
            && !matches!(outcome, CloseOutcome::Failed { .. })
        {
            outcome = CloseOutcome::Failed {
                kind: err.kind(),
                message: format!("could not release the coordination lock: {err}"),
            };
        }
    }
    entry.seal_removed = false;
    entry.last_outcome = outcome.clone();
    outcome
}

/// The outcome stored for the file at `path`; `None` if it never had an entry.
pub(crate) fn last_outcome(path: &Path) -> Option<CloseOutcome> {
    let id = FileId::of_path(path).ok()?;
    let entry = existing(&id)?;
    Some(lock(&entry).last_outcome.clone())
}

#[cfg(unix)]
mod sys {
    use super::FileId;
    use std::fs::{self, File, Metadata};
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    fn id(meta: &Metadata) -> FileId {
        FileId {
            volume: meta.dev(),
            index: meta.ino(),
        }
    }

    pub(super) fn file_id(file: &File) -> io::Result<FileId> {
        file.metadata().map(|meta| id(&meta))
    }

    pub(super) fn path_id(path: &Path) -> io::Result<FileId> {
        fs::metadata(path).map(|meta| id(&meta))
    }
}

// std's volume_serial_number and file_index are unstable, so ask the kernel directly
#[cfg(windows)]
mod sys {
    use super::FileId;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    type Handle = *mut core::ffi::c_void;
    type Dword = u32;
    type Bool = i32;

    const FILE_READ_ATTRIBUTES: Dword = 0x0080;
    const FILE_SHARE_READ: Dword = 0x0001;
    const FILE_SHARE_WRITE: Dword = 0x0002;
    const FILE_SHARE_DELETE: Dword = 0x0004;

    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: Dword,
        high: Dword,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ByHandleFileInformation {
        file_attributes: Dword,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: Dword,
        file_size_high: Dword,
        file_size_low: Dword,
        number_of_links: Dword,
        file_index_high: Dword,
        file_index_low: Dword,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            file: Handle,
            information: *mut ByHandleFileInformation,
        ) -> Bool;
    }

    pub(super) fn file_id(file: &File) -> io::Result<FileId> {
        let mut info = ByHandleFileInformation::default();
        // SAFETY: the handle is open for as long as `file` is borrowed, and `info` is a valid
        // BY_HANDLE_FILE_INFORMATION for the call to fill in
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(FileId {
            volume: u64::from(info.volume_serial_number),
            index: u64::from(info.file_index_high) << 32 | u64::from(info.file_index_low),
        })
    }

    // Closing a handle on Windows releases only that handle's locks, so a short-lived open is
    // safe here. It asks for attributes only and shares everything, so it never conflicts.
    pub(super) fn path_id(path: &Path) -> io::Result<FileId> {
        let file = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(path)?;
        file_id(&file)
    }
}

#[cfg(not(any(unix, windows)))]
mod sys {
    use super::FileId;
    use std::fs::File;
    use std::io;
    use std::path::Path;

    fn unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "file identities are not supported on this platform",
        )
    }

    pub(super) fn file_id(_file: &File) -> io::Result<FileId> {
        Err(unsupported())
    }

    pub(super) fn path_id(_path: &Path) -> io::Result<FileId> {
        Err(unsupported())
    }
}

#[cfg(all(test, any(target_os = "linux", target_vendor = "apple", windows)))]
mod tests {
    use super::{FileId, acquire, existing, release, remove_seal, remove_seal_via_handle};
    use crate::lock::{Acquire, COORD_BYTE, CoordLock, Held};
    use crate::report::{CloseOutcome, close_outcome};
    use std::fs::{File, OpenOptions};
    use std::path::PathBuf;
    use std::sync::Arc;

    fn scratch() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        File::create(&path).unwrap();
        (dir, path)
    }

    fn count(id: &FileId) -> usize {
        existing(id).map_or(0, |entry| entry.lock().unwrap().count)
    }

    /// Releases, failing the test if this was the last connection.
    fn release_not_last(id: &FileId) -> CloseOutcome {
        release(id, |_| panic!("not the last connection"))
    }

    #[cfg(unix)]
    #[test]
    fn same_file_two_paths_share_entry() {
        let (dir, path) = scratch();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let a = acquire(&path, true).unwrap();
        let b = acquire(&link, true).unwrap();
        assert_eq!(a, b);
        assert_eq!(count(&a), 2);
        assert_eq!(release_not_last(&b), CloseOutcome::StillOpen);
        assert_eq!(close_outcome(&link), Some(CloseOutcome::StillOpen));
        assert_eq!(release(&a, |_| CloseOutcome::Sealed), CloseOutcome::Sealed);
        assert_eq!(close_outcome(&path), Some(CloseOutcome::Sealed));
        assert_eq!(close_outcome(&link), Some(CloseOutcome::Sealed));
    }

    #[test]
    fn count_reaches_last_only_after_all_release() {
        let (_dir, path) = scratch();
        let ids: Vec<_> = [true, false, true]
            .into_iter()
            .map(|writable| acquire(&path, writable).unwrap())
            .collect();
        assert_eq!(count(&ids[0]), 3);
        assert_eq!(release_not_last(&ids[0]), CloseOutcome::StillOpen);
        assert_eq!(release_not_last(&ids[1]), CloseOutcome::StillOpen);
        assert_eq!(close_outcome(&path), Some(CloseOutcome::StillOpen));
        let mut called = false;
        let outcome = release(&ids[2], |_| {
            called = true;
            CloseOutcome::NotRequested
        });
        assert!(called);
        assert_eq!(outcome, CloseOutcome::NotRequested);
        assert_eq!(count(&ids[2]), 0);
        assert_eq!(close_outcome(&path), Some(CloseOutcome::NotRequested));
    }

    #[test]
    fn seal_removed_is_reported_on_last_and_then_cleared() {
        let (_dir, path) = scratch();
        std::fs::write(&path, b"content").unwrap();
        redblue::seal(&path).unwrap();
        let a = acquire(&path, true).unwrap();
        let b = acquire(&path, true).unwrap();
        remove_seal_via_handle(&b).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"content");
        release_not_last(&b);
        release(&a, |last| {
            assert!(last.seal_removed);
            CloseOutcome::Sealed
        });
        let c = acquire(&path, true).unwrap();
        release(&c, |last| {
            assert!(!last.seal_removed);
            CloseOutcome::StillSealed
        });
    }

    #[test]
    fn remove_seal_of_unsealed_file_changes_nothing() {
        let (_dir, path) = scratch();
        std::fs::write(&path, b"content").unwrap();
        let id = acquire(&path, true).unwrap();
        let file = File::open(&path).unwrap();
        remove_seal(&id, &mut &file).unwrap();
        remove_seal_via_handle(&id).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"content");
        release(&id, |last| {
            assert!(!last.seal_removed);
            CloseOutcome::NotRequested
        });
    }

    #[test]
    fn last_close_try_exclusive_busy_when_other_handle_shares() {
        let (_dir, path) = scratch();
        let id = acquire(&path, true).unwrap();
        let open = || {
            let file = OpenOptions::new().read(true).write(true).open(&path);
            CoordLock::new(Arc::new(file.unwrap()), COORD_BYTE)
        };
        let mut other = open();
        assert_eq!(other.try_shared().unwrap(), Acquire::Acquired);
        let outcome = release(&id, |last| {
            assert_eq!(last.try_exclusive().unwrap(), Acquire::Busy);
            CloseOutcome::SkippedOtherHandlesOpen
        });
        assert_eq!(outcome, CloseOutcome::SkippedOtherHandlesOpen);
        // The last close let go of the lock, so the other handle is alone now
        assert_eq!(other.try_exclusive().unwrap(), Acquire::Acquired);
        other.release().unwrap();

        // And with nobody else, the last close gets it exclusively
        let id = acquire(&path, true).unwrap();
        release(&id, |last| {
            assert_eq!(last.try_exclusive().unwrap(), Acquire::Acquired);
            CloseOutcome::Sealed
        });
        assert_eq!(open().try_exclusive().unwrap(), Acquire::Acquired);
    }

    #[test]
    fn read_only_connection_gets_read_write_handle_when_possible() {
        let (_dir, path) = scratch();
        let id = acquire(&path, false).unwrap();
        {
            let entry = existing(&id).unwrap();
            let entry = entry.lock().unwrap();
            assert!(entry.ro.is_none());
            assert_eq!(entry.rw.as_ref().unwrap().held(), Held::Shared);
        }
        release(&id, |_| CloseOutcome::NotRequested);
    }

    #[cfg(unix)]
    #[test]
    fn writable_after_read_only_moves_the_lock_to_a_read_write_handle() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, path) = scratch();
        let mode = |mode| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode));
        mode(0o444).unwrap();
        if OpenOptions::new().write(true).open(&path).is_ok() {
            return; // running as root: nothing is read-only
        }
        let ro = acquire(&path, false).unwrap();
        mode(0o644).unwrap();
        let rw = acquire(&path, true).unwrap();
        let entry = existing(&rw).unwrap();
        {
            let entry = entry.lock().unwrap();
            assert_eq!(entry.rw.as_ref().unwrap().held(), Held::Shared);
            assert_eq!(entry.ro.as_ref().unwrap().held(), Held::None);
        }
        release_not_last(&ro);
        release(&rw, |_| CloseOutcome::NotRequested);
        let entry = entry.lock().unwrap();
        assert_eq!(entry.rw.as_ref().unwrap().held(), Held::None);
    }

    #[cfg(target_os = "linux")]
    fn handles_on(path: &std::path::Path) -> usize {
        let target = path.canonicalize().unwrap();
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
            .filter(|link| *link == target)
            .count()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn handles_are_never_closed() {
        let (_dir, path) = scratch();
        let id = acquire(&path, true).unwrap();
        let open = handles_on(&path);
        assert_eq!(open, 1);
        release(&id, |_| CloseOutcome::NotRequested);
        assert_eq!(handles_on(&path), open);
        // Opening again reuses the kept handle
        let id = acquire(&path, true).unwrap();
        assert_eq!(handles_on(&path), open);
        release(&id, |_| CloseOutcome::NotRequested);
        assert_eq!(handles_on(&path), open);
    }

    #[cfg(unix)]
    #[test]
    fn read_only_file_falls_back_to_read_only_handle() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, path) = scratch();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        if OpenOptions::new().write(true).open(&path).is_ok() {
            return; // running as root: nothing is read-only
        }
        let id = acquire(&path, true).unwrap();
        assert_eq!(
            remove_seal_via_handle(&id).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        {
            let entry = existing(&id).unwrap();
            let entry = entry.lock().unwrap();
            assert!(entry.rw.is_none());
            assert_eq!(entry.ro.as_ref().unwrap().held(), Held::Shared);
        }
        let again = acquire(&path, true).unwrap();
        assert_eq!(count(&id), 2);
        release_not_last(&again);
        release(&id, |last| {
            assert!(last.read_only);
            CloseOutcome::SkippedReadOnly
        });
        assert_eq!(close_outcome(&path), Some(CloseOutcome::SkippedReadOnly));
    }

    #[test]
    fn close_outcome_for_unknown_path_is_none() {
        let (dir, path) = scratch();
        assert_eq!(close_outcome(&path), None);
        assert_eq!(close_outcome(dir.path().join("missing")), None);
    }
}
