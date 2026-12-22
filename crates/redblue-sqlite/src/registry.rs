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
//!
//! For WAL files (ADR-005 section 3) the entry also keeps immutable readers and read-write
//! connections apart: across processes through the reader and writer bytes, and inside this
//! process, where one handle's locks never conflict with each other, through counts. Its seal
//! lock guards the trailer the same two ways: the seal byte across processes, counts inside.

use crate::file::{LOCK_RETRY, LOCK_TIMEOUT};
use crate::lock::{Acquire, COORD_BYTE, CoordLock, Held, READER_BYTE, SEAL_BYTE, WRITER_BYTE};
use crate::report::{CloseOutcome, OpenRefusal};
use redblue::{Inspection, Storage};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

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
    /// The reader byte, on the active handle: shared while `immutable > 0`, exclusive for a
    /// moment while a read-write connection opens.
    reader: Option<CoordLock>,
    /// The writer byte, on the read-write handle: held while `writers > 0`, exclusively once
    /// one of them asked for `single_writer`, else shared. Made on the read-only handle when
    /// there is no other, for probing only.
    writer: Option<CoordLock>,
    /// The immutable connections this process has open on the file.
    immutable: usize,
    /// The read-write connections this process has open on the file.
    writers: usize,
    /// The seal lock, which guards the trailer.
    seal: Arc<SealLock>,
    /// The outcome of the last close, once one closed.
    last_outcome: Option<CloseOutcome>,
    /// Why the last read-write open was refused, if it was.
    last_refusal: Option<OpenRefusal>,
}

impl Entry {
    /// The handle the lock is taken on: the read-write one when there is one.
    fn active(&mut self) -> Option<&mut CoordLock> {
        self.rw.as_mut().or(self.ro.as_mut())
    }

    /// The seal lock and the seal byte on the active handle, for a reader of the trailer.
    fn seal_for_reading(&self) -> (Arc<SealLock>, Option<CoordLock>) {
        let handle = self.rw.as_ref().or(self.ro.as_ref());
        (
            Arc::clone(&self.seal),
            handle.map(|handle| handle.on_byte(SEAL_BYTE)),
        )
    }
}

/// The seal lock of one file (ADR-005 implementation notes): guards the trailer. Shared while a
/// connection inspects or verifies the trailer, exclusive while one cuts it off. Across
/// processes it is the seal byte on the entry's coordination handle; inside this process,
/// where one handle's locks never conflict, it is counted here.
///
/// Taken without the entry's lock held, and after SQLite's own lock on the main file: a holder
/// of the seal lock never waits for the entry, so a holder of the entry may wait for the seal
/// lock.
pub(crate) struct SealLock {
    state: Mutex<SealState>,
    changed: Condvar,
    /// Whether a connection removed the seal since the file was last fully closed. Outside
    /// the entry, so cutting the trailer never needs the entry's lock.
    removed: AtomicBool,
}

struct SealState {
    /// The connections in this process inspecting or verifying the trailer.
    readers: usize,
    /// Whether a connection in this process is cutting the trailer off.
    writer: bool,
    /// The seal byte while this process holds it, shared for the readers or exclusive for the
    /// writer.
    byte: Option<CoordLock>,
}

impl SealLock {
    fn new() -> Self {
        Self {
            state: Mutex::new(SealState {
                readers: 0,
                writer: false,
                byte: None,
            }),
            changed: Condvar::new(),
            removed: AtomicBool::new(false),
        }
    }

    /// Takes the lock shared, waiting for a connection cutting the trailer here or in another
    /// process. `byte` is the seal byte on a handle to the file, taken by the first reader in
    /// this process; `None`, or a filesystem without locks, leaves only the count.
    fn shared(self: &Arc<Self>, byte: Option<CoordLock>) -> io::Result<SealShared> {
        let mut state = lock(&self.state);
        while state.writer {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        // Waits for the byte with the state locked: the only ones it keeps waiting are other
        // readers here, which would wait for the byte too
        if state.readers == 0
            && let Some(mut byte) = byte
        {
            match byte.wait_shared()? {
                Acquire::Acquired => state.byte = Some(byte),
                Acquire::Unsupported => {}
                Acquire::Busy => unreachable!("waiting for a shared lock returned busy"),
            }
        }
        state.readers += 1;
        Ok(SealShared {
            seal: Arc::clone(self),
        })
    }

    /// Takes the lock exclusively, waiting for every reader and writer here and in other
    /// processes. `byte` is the seal byte on a read-write handle to the file; `None` where
    /// this process has none, since then only this process's own counts apply.
    fn exclusive(self: &Arc<Self>, byte: Option<CoordLock>) -> io::Result<SealExclusive> {
        let mut state = lock(&self.state);
        while state.writer || state.readers > 0 {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        if let Some(mut byte) = byte {
            match byte.wait_exclusive()? {
                Acquire::Acquired => state.byte = Some(byte),
                Acquire::Unsupported => {}
                Acquire::Busy => unreachable!("waiting for an exclusive lock returned busy"),
            }
        }
        state.writer = true;
        Ok(SealExclusive {
            seal: Arc::clone(self),
        })
    }

    /// Lets go of the byte if this was the last holder here, and wakes the waiting.
    fn leave(&self, writer: bool) {
        let mut state = lock(&self.state);
        if writer {
            state.writer = false;
        } else {
            state.readers = state.readers.saturating_sub(1);
        }
        if state.readers == 0
            && !state.writer
            && let Some(mut byte) = state.byte.take()
        {
            // Nothing to report to: a byte left locked only delays other processes, and the
            // next holder here takes it again on the same handle
            let _ = byte.release();
        }
        self.changed.notify_all();
    }
}

/// The seal lock held shared; let go when dropped.
pub(crate) struct SealShared {
    seal: Arc<SealLock>,
}

impl Drop for SealShared {
    fn drop(&mut self) {
        self.seal.leave(false);
    }
}

/// The seal lock held exclusively; let go when dropped.
struct SealExclusive {
    seal: Arc<SealLock>,
}

impl Drop for SealExclusive {
    fn drop(&mut self) {
        self.seal.leave(true);
    }
}

/// What a connection is to the registry, for [`release`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// A read-only connection that takes SQLite's own locks.
    ReadOnly,
    /// A read-only connection to a sealed WAL file that SQLite reads as immutable.
    Immutable,
    /// A connection that can write.
    ReadWrite,
}

/// The lock in `slot`, made anew on `on`'s open of the file for `byte` unless it is already
/// on that open or holds a lock.
fn lock_on<'a>(slot: &'a mut Option<CoordLock>, on: &CoordLock, byte: u64) -> &'a mut CoordLock {
    let keep = slot
        .as_ref()
        .is_some_and(|lock| lock.held() != Held::None || lock.same_open(on));
    if !keep {
        *slot = Some(on.on_byte(byte));
    }
    slot.as_mut().expect("set above")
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
            reader: None,
            writer: None,
            immutable: 0,
            writers: 0,
            seal: Arc::new(SealLock::new()),
            last_outcome: None,
            last_refusal: None,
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
///
/// A writable connection then takes the writer role (ADR-005 section 3): it waits until no
/// immutable reader has the file open, here or in another process, and holds the writer byte
/// until it closes: shared, or exclusively with `single_writer`
/// (ADR-007-redblue-sqlite-single-writer), so no other process can write meanwhile. `WouldBlock` after [`LOCK_TIMEOUT`], or at once when
/// `single_writer` finds another process writing, with nothing registered and the reason
/// kept for [`last_refusal`].
pub(crate) fn acquire(path: &Path, writable: bool, single_writer: bool) -> io::Result<FileId> {
    let id = FileId::of_path(path)?;
    let entry = entry(id);
    {
        let mut guard = lock(&entry);
        if writable {
            guard.last_refusal = None;
        }
        register(&mut guard, path, id, writable)?;
    }
    if !writable {
        return Ok(id);
    }
    let start = Instant::now();
    let deadline = start + LOCK_TIMEOUT;
    loop {
        let mut guard = lock(&entry);
        let entry = &mut *guard;
        let taken = if entry.immutable == 0 {
            take_writer(entry, single_writer)
        } else {
            Ok(Taken::Busy(OpenRefusal::ImmutableReader))
        };
        let refusal = match taken {
            Ok(Taken::Yes) => return Ok(id),
            Ok(Taken::Busy(OpenRefusal::OtherWriter))
                if single_writer && start.elapsed() >= SINGLE_WRITER_GRACE =>
            {
                OpenRefusal::OtherWriter
            }
            Ok(Taken::Busy(_)) if Instant::now() < deadline => {
                // Lets go of the entry while waiting, so the readers can close
                drop(guard);
                thread::sleep(LOCK_RETRY);
                continue;
            }
            Ok(Taken::Busy(refusal)) => refusal,
            Err(err) => {
                unregister(entry);
                return Err(err);
            }
        };
        unregister(entry);
        entry.last_refusal = Some(refusal);
        let message = match refusal {
            OpenRefusal::OtherWriter => "another process has the database file open for writing",
            OpenRefusal::ImmutableReader => "an immutable reader has the database file open",
        };
        return Err(io::Error::new(io::ErrorKind::WouldBlock, message));
    }
}

/// How long a single-writer open retries a busy writer byte before it refuses. On Windows an
/// immutable reader opening elsewhere probes the byte by taking it for an instant, which looks
/// like a writer; on Unix the probe takes nothing, so a busy byte is always a writer.
const SINGLE_WRITER_GRACE: Duration = if cfg!(windows) {
    Duration::from_millis(100)
} else {
    Duration::ZERO
};

/// What [`take_writer`] found.
enum Taken {
    /// The connection has the writer role.
    Yes,
    /// Another process is in the way, for the reason given.
    Busy(OpenRefusal),
}

/// Takes the writer role if no other process has an immutable reader open: the reader byte
/// exclusively for a moment, then the writer byte, shared or with `single_writer`
/// exclusively. `Busy` with the reason if another process is in the way. Without a
/// read-write handle this process cannot write the file, and without byte-range locks
/// nothing can be told, so then only the count applies.
///
/// Inside this process later writers share the byte as the first one took it, except that one
/// with `single_writer` makes a shared byte exclusive. It then stays so until the last writer
/// here closes. Where that lets go of the byte for a moment (Windows), no other process can
/// take it in between: every opener takes the reader byte first, which is held here meanwhile.
fn take_writer(entry: &mut Entry, single_writer: bool) -> io::Result<Taken> {
    let exclusive = entry.writer.as_ref().map(CoordLock::held) == Some(Held::Exclusive);
    if (entry.writers == 0 || (single_writer && !exclusive))
        && let Some(rw) = entry.rw.as_ref()
    {
        let reader = lock_on(&mut entry.reader, rw, READER_BYTE);
        if reader.try_exclusive()? == Acquire::Busy {
            // Taken exclusively for a moment by a writer opening elsewhere too, but then held
            // for long only by immutable readers
            return Ok(Taken::Busy(OpenRefusal::ImmutableReader));
        }
        let writer = lock_on(&mut entry.writer, rw, WRITER_BYTE);
        let taken = if single_writer {
            writer.try_exclusive()
        } else {
            writer.try_shared()
        };
        if let Err(err) = entry.reader.as_mut().map_or(Ok(()), CoordLock::release) {
            // The writer byte held with no writer counted would keep immutable readers
            // elsewhere out until this process exits. Writers already here keep it shared
            if let (Ok(Acquire::Acquired), Some(writer)) = (&taken, entry.writer.as_mut()) {
                let _ = if entry.writers == 0 {
                    writer.release()
                } else {
                    writer.downgrade()
                };
            }
            return Err(err);
        }
        // Busy while another process writes with `single_writer` (or, with it, at all), and
        // for the instant a reader elsewhere probes the byte (Windows)
        if taken? == Acquire::Busy {
            return Ok(Taken::Busy(OpenRefusal::OtherWriter));
        }
    }
    entry.writers += 1;
    Ok(Taken::Yes)
}

/// Opens the handles if needed, takes the coordination lock, and counts the connection.
fn register(entry: &mut Entry, path: &Path, id: FileId, writable: bool) -> io::Result<()> {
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
    Ok(())
}

/// Undoes [`register`] for a connection that did not open: lets go of the coordination lock
/// if it was the only one. Leaves the stored outcome alone, since nothing closed.
fn unregister(entry: &mut Entry) {
    entry.count = entry.count.saturating_sub(1);
    if entry.count == 0 {
        // Nothing to report to. A coordination lock left behind delays the seal of other
        // processes; a reader or writer byte left behind keeps their writers or immutable
        // readers out until the next connection here lets it go or this process exits
        let handles = [
            &mut entry.rw,
            &mut entry.ro,
            &mut entry.reader,
            &mut entry.writer,
        ];
        for handle in handles.into_iter().flatten() {
            let _ = handle.release();
        }
    }
}

/// Takes the immutable role for a read-only connection to registered file `id`: `Ok(true)`
/// if no read-write connection has the file open, here or in another process. Holds the
/// reader byte shared until [`leave_immutable`] or [`release`]. `Ok(false)` where
/// byte-range locks are unsupported, since then writers elsewhere cannot be told.
pub(crate) fn try_immutable(id: &FileId) -> io::Result<bool> {
    let entry = existing(id).ok_or_else(not_registered)?;
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        let mut guard = lock(&entry);
        let entry = &mut *guard;
        if entry.writers > 0 {
            return Ok(false);
        }
        let active = entry.rw.as_ref().or(entry.ro.as_ref());
        let active = active.ok_or_else(not_registered)?;
        // Busy only while a read-write connection elsewhere is opening
        match lock_on(&mut entry.reader, active, READER_BYTE).try_shared()? {
            Acquire::Acquired => {}
            Acquire::Unsupported => return Ok(false),
            Acquire::Busy if Instant::now() < deadline => {
                drop(guard);
                thread::sleep(LOCK_RETRY);
                continue;
            }
            Acquire::Busy => return Ok(false),
        }
        // No writer here, so this process holds nothing on the writer byte, and the probe
        // sees only other processes
        let probe = lock_on(&mut entry.writer, active, WRITER_BYTE).held_elsewhere();
        if let Ok(Some(false)) = probe {
            entry.immutable += 1;
            return Ok(true);
        }
        if entry.immutable == 0
            && let Some(reader) = entry.reader.as_mut()
        {
            reader.release()?;
        }
        return probe.map(|_| false);
    }
}

/// Undoes [`try_immutable`] for a connection that does not stay immutable.
pub(crate) fn leave_immutable(id: &FileId) -> io::Result<()> {
    let entry = existing(id).ok_or_else(not_registered)?;
    leave_role(&mut lock(&entry), Role::Immutable)
}

/// Counts a connection of `role` out, and lets go of the reader byte when the last immutable
/// connection leaves and of the writer byte when the last read-write one does.
fn leave_role(entry: &mut Entry, role: Role) -> io::Result<()> {
    let (count, lock) = match role {
        Role::ReadOnly => return Ok(()),
        Role::Immutable => (&mut entry.immutable, entry.reader.as_mut()),
        Role::ReadWrite => (&mut entry.writers, entry.writer.as_mut()),
    };
    debug_assert!(*count > 0, "more {role:?} releases than acquires");
    *count = count.saturating_sub(1);
    match lock {
        Some(lock) if *count == 0 => lock.release(),
        _ => Ok(()),
    }
}

/// Removes the seal of registered file `id` if it still has one, through `via`: inspects
/// its end and, if sealed, cuts the trailer off, syncs, and records that the last close should
/// seal the file again.
///
/// Runs with the seal lock held exclusively, not the entry's lock. The main file's hook and
/// the `-wal` file's hook both come through here, so no inspection that saw the seal can cut
/// the file after another connection, here or in another process, already removed it and
/// SQLite wrote past the old end; and nobody inspects or verifies the trailer meanwhile.
pub(crate) fn remove_seal(id: &FileId, via: &mut dyn Storage) -> io::Result<()> {
    let entry = existing(id).ok_or_else(not_registered)?;
    let (seal, byte) = {
        let entry = lock(&entry);
        let byte = entry.rw.as_ref().map(|rw| rw.on_byte(SEAL_BYTE));
        (Arc::clone(&entry.seal), byte)
    };
    cut_seal_exclusive(&seal, byte, via)
}

/// [`remove_seal`] through the entry's read-write coordination handle, for a connection that
/// writes the file without going through its own handle (the `-wal` file's hook).
/// `PermissionDenied` if the file could not be opened for writing.
pub(crate) fn remove_seal_via_handle(id: &FileId) -> io::Result<()> {
    let entry = existing(id).ok_or_else(not_registered)?;
    let (seal, rw) = {
        let entry = lock(&entry);
        let Some(rw) = entry.rw.as_ref() else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the database file has no read-write coordination handle",
            ));
        };
        (Arc::clone(&entry.seal), rw.on_byte(SEAL_BYTE))
    };
    // Another lock on the same open: `rw` stays here for its file, the copy goes to the seal
    let byte = rw.on_byte(SEAL_BYTE);
    cut_seal_exclusive(&seal, Some(byte), &mut rw.file())
}

/// Takes `seal` exclusively (with `byte` across processes), cuts the trailer off `via` if it
/// is sealed, and records the removal.
fn cut_seal_exclusive(
    seal: &Arc<SealLock>,
    byte: Option<CoordLock>,
    via: &mut dyn Storage,
) -> io::Result<()> {
    let _exclusive = seal.exclusive(byte)?;
    if cut_seal(via)? {
        seal.removed.store(true, Ordering::SeqCst);
    }
    Ok(())
}

/// Takes the seal lock of registered file `id` shared, for inspecting or verifying its
/// trailer: waits while a connection here or in another process cuts it off. Take it after
/// SQLite's own lock on the file, never while holding the file's entry.
pub(crate) fn seal_shared(id: &FileId) -> io::Result<SealShared> {
    let entry = existing(id).ok_or_else(not_registered)?;
    let (seal, byte) = lock(&entry).seal_for_reading();
    seal.shared(byte)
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
    seal: Arc<SealLock>,
}

impl LastClose<'_> {
    /// Takes the seal lock shared, waiting while another process cuts the trailer off. Safe
    /// with the entry locked: no holder of the seal lock waits for the entry, and no
    /// connection in this process is left to hold it.
    pub(crate) fn seal_shared(&self) -> io::Result<SealShared> {
        let byte = self.lock.as_deref().map(|lock| lock.on_byte(SEAL_BYTE));
        self.seal.shared(byte)
    }

    /// Tries to take the coordination lock exclusively, without waiting: `Busy` while another
    /// process has the file open.
    pub(crate) fn try_exclusive(&mut self) -> io::Result<Acquire> {
        match self.lock.as_deref_mut() {
            Some(lock) => lock.try_exclusive(),
            None => Ok(Acquire::Unsupported),
        }
    }
}

/// Registers a connection of `role` closing the file: counts it out of its role (see
/// [`leave_immutable`]). The last one calls `on_last`, which decides the outcome, then lets
/// go of the lock (keeping the handles open) and forgets the removed seal. The outcome is
/// stored for [`close_outcome`](crate::close_outcome) and returned.
///
/// `on_last` runs with the file's entry locked, so connections opening the file wait for it;
/// it must not call back into the registry for the same file.
pub(crate) fn release(
    id: &FileId,
    role: Role,
    on_last: impl FnOnce(&mut LastClose<'_>) -> CloseOutcome,
) -> CloseOutcome {
    let Some(entry) = existing(id) else {
        debug_assert!(false, "release without acquire");
        return CloseOutcome::StillOpen;
    };
    let mut entry = lock(&entry);
    let entry = &mut *entry;
    let left = leave_role(entry, role);
    debug_assert!(entry.count > 0, "more releases than acquires");
    entry.count = entry.count.saturating_sub(1);
    if entry.count > 0 {
        return CloseOutcome::StillOpen;
    }

    let seal_removed = entry.seal.removed.load(Ordering::SeqCst);
    let read_only = entry.rw.is_none();
    let seal = Arc::clone(&entry.seal);
    let mut outcome = {
        let mut last = LastClose {
            seal_removed,
            read_only,
            lock: entry.active(),
            seal,
        };
        on_last(&mut last)
    };
    if let Err(err) = left
        && !matches!(outcome, CloseOutcome::Failed { .. })
    {
        outcome = CloseOutcome::Failed {
            kind: err.kind(),
            message: format!("could not release the reader or writer byte: {err}"),
        };
    }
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
    entry.seal.removed.store(false, Ordering::SeqCst);
    entry.last_outcome = Some(outcome.clone());
    outcome
}

/// `StillOpen` while connections have the file at `path` open, else the outcome stored by
/// the last close; `None` if no connection opened it.
pub(crate) fn last_outcome(path: &Path) -> Option<CloseOutcome> {
    let id = FileId::of_path(path).ok()?;
    let entry = existing(&id)?;
    let entry = lock(&entry);
    if entry.count > 0 {
        return Some(CloseOutcome::StillOpen);
    }
    entry.last_outcome.clone()
}

/// Why the last read-write open of the file at `path` was refused; `None` if it was not, or
/// no connection opened the file.
pub(crate) fn last_refusal(path: &Path) -> Option<OpenRefusal> {
    let id = FileId::of_path(path).ok()?;
    let entry = existing(&id)?;
    lock(&entry).last_refusal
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
    use super::{
        FileId, Role, SealLock, acquire, existing, last_refusal, leave_immutable, release,
        remove_seal, remove_seal_via_handle, try_immutable,
    };
    use crate::lock::{Acquire, COORD_BYTE, CoordLock, Held, READER_BYTE, SEAL_BYTE, WRITER_BYTE};
    use crate::report::{CloseOutcome, OpenRefusal, close_outcome};
    use std::fs::{File, OpenOptions};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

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
    fn release_not_last(id: &FileId, role: Role) -> CloseOutcome {
        release(id, role, |_| panic!("not the last connection"))
    }

    #[cfg(unix)]
    #[test]
    fn same_file_two_paths_share_entry() {
        let (dir, path) = scratch();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let a = acquire(&path, true, false).unwrap();
        let b = acquire(&link, true, false).unwrap();
        assert_eq!(a, b);
        assert_eq!(count(&a), 2);
        assert_eq!(
            release_not_last(&b, Role::ReadWrite),
            CloseOutcome::StillOpen
        );
        assert_eq!(close_outcome(&link), Some(CloseOutcome::StillOpen));
        assert_eq!(
            release(&a, Role::ReadWrite, |_| CloseOutcome::Sealed),
            CloseOutcome::Sealed
        );
        assert_eq!(close_outcome(&path), Some(CloseOutcome::Sealed));
        assert_eq!(close_outcome(&link), Some(CloseOutcome::Sealed));
    }

    #[test]
    fn count_reaches_last_only_after_all_release() {
        let (_dir, path) = scratch();
        let ids: Vec<_> = [true, false, true]
            .into_iter()
            .map(|writable| acquire(&path, writable, false).unwrap())
            .collect();
        assert_eq!(count(&ids[0]), 3);
        assert_eq!(
            release_not_last(&ids[0], Role::ReadWrite),
            CloseOutcome::StillOpen
        );
        assert_eq!(
            release_not_last(&ids[1], Role::ReadOnly),
            CloseOutcome::StillOpen
        );
        assert_eq!(close_outcome(&path), Some(CloseOutcome::StillOpen));
        let mut called = false;
        let outcome = release(&ids[2], Role::ReadWrite, |_| {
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
        let a = acquire(&path, true, false).unwrap();
        let b = acquire(&path, true, false).unwrap();
        remove_seal_via_handle(&b).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"content");
        release_not_last(&b, Role::ReadWrite);
        release(&a, Role::ReadWrite, |last| {
            assert!(last.seal_removed);
            CloseOutcome::Sealed
        });
        let c = acquire(&path, true, false).unwrap();
        release(&c, Role::ReadWrite, |last| {
            assert!(!last.seal_removed);
            CloseOutcome::StillSealed
        });
    }

    #[test]
    fn remove_seal_of_unsealed_file_changes_nothing() {
        let (_dir, path) = scratch();
        std::fs::write(&path, b"content").unwrap();
        let id = acquire(&path, true, false).unwrap();
        let file = File::open(&path).unwrap();
        remove_seal(&id, &mut &file).unwrap();
        // Closing another open of the file keeps the registry's locks, which are open file
        // description locks; SQLite's own POSIX locks would not survive it (the lock module)
        drop(file);
        {
            let entry = existing(&id).unwrap();
            assert_eq!(
                entry.lock().unwrap().rw.as_ref().unwrap().held(),
                Held::Shared
            );
        }
        remove_seal_via_handle(&id).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"content");
        release(&id, Role::ReadWrite, |last| {
            assert!(!last.seal_removed);
            CloseOutcome::NotRequested
        });
    }

    #[test]
    fn last_close_try_exclusive_busy_when_other_handle_shares() {
        let (_dir, path) = scratch();
        let id = acquire(&path, true, false).unwrap();
        let open = || {
            let file = OpenOptions::new().read(true).write(true).open(&path);
            CoordLock::new(Arc::new(file.unwrap()), COORD_BYTE)
        };
        let mut other = open();
        assert_eq!(other.try_shared().unwrap(), Acquire::Acquired);
        let outcome = release(&id, Role::ReadWrite, |last| {
            assert_eq!(last.try_exclusive().unwrap(), Acquire::Busy);
            CloseOutcome::SkippedOtherHandlesOpen
        });
        assert_eq!(outcome, CloseOutcome::SkippedOtherHandlesOpen);
        // The last close let go of the lock, so the other handle is alone now
        assert_eq!(other.try_exclusive().unwrap(), Acquire::Acquired);
        other.release().unwrap();

        // And with nobody else, the last close gets it exclusively
        let id = acquire(&path, true, false).unwrap();
        release(&id, Role::ReadWrite, |last| {
            assert_eq!(last.try_exclusive().unwrap(), Acquire::Acquired);
            CloseOutcome::Sealed
        });
        assert_eq!(open().try_exclusive().unwrap(), Acquire::Acquired);
    }

    #[test]
    fn read_only_connection_gets_read_write_handle_when_possible() {
        let (_dir, path) = scratch();
        let id = acquire(&path, false, false).unwrap();
        {
            let entry = existing(&id).unwrap();
            let entry = entry.lock().unwrap();
            assert!(entry.ro.is_none());
            assert_eq!(entry.rw.as_ref().unwrap().held(), Held::Shared);
        }
        release(&id, Role::ReadOnly, |_| CloseOutcome::NotRequested);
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
        let ro = acquire(&path, false, false).unwrap();
        mode(0o644).unwrap();
        let rw = acquire(&path, true, false).unwrap();
        let entry = existing(&rw).unwrap();
        {
            let entry = entry.lock().unwrap();
            assert_eq!(entry.rw.as_ref().unwrap().held(), Held::Shared);
            assert_eq!(entry.ro.as_ref().unwrap().held(), Held::None);
        }
        release_not_last(&ro, Role::ReadOnly);
        release(&rw, Role::ReadWrite, |_| CloseOutcome::NotRequested);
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
        let id = acquire(&path, true, false).unwrap();
        let open = handles_on(&path);
        assert_eq!(open, 1);
        release(&id, Role::ReadWrite, |_| CloseOutcome::NotRequested);
        assert_eq!(handles_on(&path), open);
        // Opening again reuses the kept handle
        let id = acquire(&path, true, false).unwrap();
        assert_eq!(handles_on(&path), open);
        release(&id, Role::ReadWrite, |_| CloseOutcome::NotRequested);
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
        let id = acquire(&path, true, false).unwrap();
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
        let again = acquire(&path, true, false).unwrap();
        assert_eq!(count(&id), 2);
        release_not_last(&again, Role::ReadWrite);
        release(&id, Role::ReadWrite, |last| {
            assert!(last.read_only);
            CloseOutcome::SkippedReadOnly
        });
        assert_eq!(close_outcome(&path), Some(CloseOutcome::SkippedReadOnly));
    }

    fn roles(id: &FileId) -> (usize, usize, Option<Held>, Option<Held>) {
        let entry = existing(id).unwrap();
        let entry = entry.lock().unwrap();
        let held = |lock: &Option<CoordLock>| lock.as_ref().map(CoordLock::held);
        (
            entry.immutable,
            entry.writers,
            held(&entry.reader),
            held(&entry.writer),
        )
    }

    #[test]
    fn immutable_and_writer_roles_exclude_each_other() {
        let (_dir, path) = scratch();
        let rw = acquire(&path, true, false).unwrap();
        assert_eq!(roles(&rw), (0, 1, Some(Held::None), Some(Held::Shared)));
        let ro = acquire(&path, false, false).unwrap();
        assert!(!try_immutable(&ro).unwrap());
        release_not_last(&ro, Role::ReadOnly);
        release(&rw, Role::ReadWrite, |_| CloseOutcome::NotRequested);
        assert_eq!(roles(&rw), (0, 0, Some(Held::None), Some(Held::None)));

        let ro = acquire(&path, false, false).unwrap();
        assert!(try_immutable(&ro).unwrap());
        assert!(try_immutable(&ro).unwrap());
        assert_eq!(roles(&ro), (2, 0, Some(Held::Shared), Some(Held::None)));
        leave_immutable(&ro).unwrap();
        assert_eq!(roles(&ro), (1, 0, Some(Held::Shared), Some(Held::None)));
        release(&ro, Role::Immutable, |_| CloseOutcome::StillSealed);
        assert_eq!(roles(&ro), (0, 0, Some(Held::None), Some(Held::None)));
    }

    #[test]
    fn writer_gives_up_on_immutable_reader_and_unregisters() {
        let (_dir, path) = scratch();
        let ro = acquire(&path, false, false).unwrap();
        assert!(try_immutable(&ro).unwrap());
        let err = acquire(&path, true, false).expect_err("the writer got in");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(last_refusal(&path), Some(OpenRefusal::ImmutableReader));
        assert_eq!(count(&ro), 1);
        assert_eq!(roles(&ro), (1, 0, Some(Held::Shared), Some(Held::None)));
        release(&ro, Role::Immutable, |_| CloseOutcome::StillSealed);
        let rw = acquire(&path, true, false).unwrap();
        release(&rw, Role::ReadWrite, |_| CloseOutcome::NotRequested);
    }

    #[test]
    fn single_writer_holds_the_writer_byte_exclusively() {
        let (_dir, path) = scratch();
        let a = acquire(&path, true, true).unwrap();
        assert_eq!(roles(&a), (0, 1, Some(Held::None), Some(Held::Exclusive)));
        // Another open of the file, as another process would have, cannot share it
        let mut other = CoordLock::new(
            Arc::new(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .unwrap(),
            ),
            WRITER_BYTE,
        );
        assert_eq!(other.try_shared().unwrap(), Acquire::Busy);
        // A second connection in this process shares the role
        let b = acquire(&path, true, true).unwrap();
        assert_eq!(roles(&b), (0, 2, Some(Held::None), Some(Held::Exclusive)));
        release_not_last(&b, Role::ReadWrite);
        release(&a, Role::ReadWrite, |_| CloseOutcome::NotRequested);
        assert_eq!(roles(&a), (0, 0, Some(Held::None), Some(Held::None)));
        assert_eq!(other.try_shared().unwrap(), Acquire::Acquired);
    }

    #[test]
    fn single_writer_joining_a_plain_writer_takes_the_byte_exclusively() {
        let (_dir, path) = scratch();
        let plain = acquire(&path, true, false).unwrap();
        assert_eq!(roles(&plain), (0, 1, Some(Held::None), Some(Held::Shared)));
        let single = acquire(&path, true, true).unwrap();
        assert_eq!(
            roles(&single),
            (0, 2, Some(Held::None), Some(Held::Exclusive))
        );
        let file = OpenOptions::new().read(true).write(true).open(&path);
        let mut other = CoordLock::new(Arc::new(file.unwrap()), WRITER_BYTE);
        assert_eq!(other.try_shared().unwrap(), Acquire::Busy);
        // It stays exclusive until the last writer here closes
        release_not_last(&single, Role::ReadWrite);
        assert_eq!(other.try_shared().unwrap(), Acquire::Busy);
        release(&plain, Role::ReadWrite, |_| CloseOutcome::NotRequested);
        assert_eq!(other.try_shared().unwrap(), Acquire::Acquired);
    }

    #[test]
    fn refused_single_writer_leaves_the_plain_writer_its_shared_byte() {
        let (_dir, path) = scratch();
        let plain = acquire(&path, true, false).unwrap();
        let _writer = held_elsewhere_shared(&path, WRITER_BYTE);
        let start = Instant::now();
        let err = acquire(&path, true, true).expect_err("the writer got in");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(last_refusal(&path), Some(OpenRefusal::OtherWriter));
        assert_eq!(count(&plain), 1);
        assert_eq!(roles(&plain), (0, 1, Some(Held::None), Some(Held::Shared)));
        release(&plain, Role::ReadWrite, |_| CloseOutcome::NotRequested);
    }

    #[test]
    fn single_writer_upgrades_only_while_no_other_process_is_opening() {
        let (_dir, path) = scratch();
        let plain = acquire(&path, true, false).unwrap();
        // Another process opening the file holds the reader byte for a moment
        let mut opening = held_elsewhere_shared(&path, READER_BYTE);
        let upgrade = {
            let path = path.clone();
            thread::spawn(move || acquire(&path, true, true).unwrap())
        };
        thread::sleep(Duration::from_millis(200));
        assert_eq!(roles(&plain), (0, 1, Some(Held::None), Some(Held::Shared)));
        opening.release().unwrap();
        let single = upgrade.join().unwrap();
        assert_eq!(
            roles(&single),
            (0, 2, Some(Held::None), Some(Held::Exclusive))
        );
        release_not_last(&single, Role::ReadWrite);
        release(&plain, Role::ReadWrite, |_| CloseOutcome::NotRequested);
    }

    #[test]
    fn failed_reader_unlock_gives_the_plain_writer_its_shared_byte_back() {
        let (_dir, path) = scratch();
        let plain = acquire(&path, true, false).unwrap();
        crate::lock::fail_unlock(Some(READER_BYTE));
        let err = acquire(&path, true, true).expect_err("the open succeeded");
        crate::lock::fail_unlock(None);
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert_eq!(count(&plain), 1);
        let (_, writers, _, writer) = roles(&plain);
        assert_eq!((writers, writer), (1, Some(Held::Shared)));
        // The next single writer clears the stuck reader byte
        let single = acquire(&path, true, true).unwrap();
        assert_eq!(
            roles(&single),
            (0, 2, Some(Held::None), Some(Held::Exclusive))
        );
        release_not_last(&single, Role::ReadWrite);
        release(&plain, Role::ReadWrite, |_| CloseOutcome::NotRequested);
    }

    #[test]
    fn single_writer_is_refused_at_once_by_a_writer_elsewhere() {
        let (_dir, path) = scratch();
        let _writer = held_elsewhere_shared(&path, WRITER_BYTE);
        let start = Instant::now();
        let err = acquire(&path, true, true).expect_err("the writer got in");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(last_refusal(&path), Some(OpenRefusal::OtherWriter));
        let id = FileId::of_path(&path).unwrap();
        assert_eq!(count(&id), 0);
        assert_eq!(roles(&id), (0, 0, Some(Held::None), Some(Held::None)));
        assert_eq!(close_outcome(&path), None);
    }

    #[test]
    fn plain_writer_waits_for_a_single_writer_elsewhere_and_names_it() {
        let (_dir, path) = scratch();
        let file = OpenOptions::new().read(true).write(true).open(&path);
        let mut single = CoordLock::new(Arc::new(file.unwrap()), WRITER_BYTE);
        assert_eq!(single.try_exclusive().unwrap(), Acquire::Acquired);
        let err = acquire(&path, true, false).expect_err("the writer got in");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert!(err.to_string().contains("open for writing"), "{err}");
        assert_eq!(last_refusal(&path), Some(OpenRefusal::OtherWriter));
        // The next read-write open clears it
        single.release().unwrap();
        let rw = acquire(&path, true, false).unwrap();
        assert_eq!(last_refusal(&path), None);
        release(&rw, Role::ReadWrite, |_| CloseOutcome::NotRequested);
    }

    #[test]
    fn single_writer_does_not_affect_readers() {
        let (_dir, path) = scratch();
        let rw = acquire(&path, true, true).unwrap();
        let ro = acquire(&path, false, true).unwrap();
        assert!(!try_immutable(&ro).unwrap());
        release_not_last(&ro, Role::ReadOnly);
        release(&rw, Role::ReadWrite, |_| CloseOutcome::NotRequested);
    }

    fn seal_byte(path: &std::path::Path) -> CoordLock {
        let file = OpenOptions::new().read(true).write(true).open(path);
        CoordLock::new(Arc::new(file.unwrap()), SEAL_BYTE)
    }

    /// Runs `take` on another thread and reports how long it waited, while `held` stays held
    /// for 200 ms.
    fn waits_for<H: Send + 'static>(held: H, take: impl FnOnce() + Send + 'static) -> Duration {
        let start = Instant::now();
        let taker = thread::spawn(move || {
            take();
            start.elapsed()
        });
        thread::sleep(Duration::from_millis(200));
        drop(held);
        taker.join().unwrap()
    }

    #[test]
    fn seal_byte_keeps_a_cut_out_while_another_process_reads() {
        let (_dir, path) = scratch();
        // Two seal locks with their own opens of the file stand for two processes
        let (here, there) = (Arc::new(SealLock::new()), Arc::new(SealLock::new()));
        let reading = here.shared(Some(seal_byte(&path))).unwrap();
        let byte = seal_byte(&path);
        let waited = waits_for(reading, move || {
            drop(there.exclusive(Some(byte)).unwrap());
        });
        assert!(waited >= Duration::from_millis(150), "{waited:?}");
    }

    #[test]
    fn seal_byte_keeps_reads_out_while_another_process_cuts() {
        let (_dir, path) = scratch();
        let (here, there) = (Arc::new(SealLock::new()), Arc::new(SealLock::new()));
        let cutting = here.exclusive(Some(seal_byte(&path))).unwrap();
        let byte = seal_byte(&path);
        let waited = waits_for(cutting, move || {
            drop(there.shared(Some(byte)).unwrap());
        });
        assert!(waited >= Duration::from_millis(150), "{waited:?}");
    }

    #[test]
    fn seal_lock_keeps_a_cut_out_while_this_process_reads() {
        let (_dir, path) = scratch();
        let file = seal_byte(&path);
        let seal = Arc::new(SealLock::new());
        // Two readers on one handle: the byte stays held until both let go
        let first = seal.shared(Some(file.on_byte(SEAL_BYTE))).unwrap();
        let second = seal.shared(Some(file.on_byte(SEAL_BYTE))).unwrap();
        drop(first);
        assert_eq!(seal_byte(&path).try_exclusive().unwrap(), Acquire::Busy);
        let (cutter, byte) = (Arc::clone(&seal), file.on_byte(SEAL_BYTE));
        let waited = waits_for(second, move || {
            drop(cutter.exclusive(Some(byte)).unwrap());
        });
        assert!(waited >= Duration::from_millis(150), "{waited:?}");
        // All let go: another process can cut
        assert_eq!(seal_byte(&path).try_exclusive().unwrap(), Acquire::Acquired);
    }

    #[test]
    fn close_outcome_for_unknown_path_is_none() {
        let (dir, path) = scratch();
        assert_eq!(close_outcome(&path), None);
        assert_eq!(close_outcome(dir.path().join("missing")), None);
    }

    /// Holds `byte` shared through a separate open of the file, as another process would.
    fn held_elsewhere_shared(path: &std::path::Path, byte: u64) -> CoordLock {
        let file = OpenOptions::new().read(true).write(true).open(path);
        let mut lock = CoordLock::new(Arc::new(file.unwrap()), byte);
        assert_eq!(lock.try_shared().unwrap(), Acquire::Acquired);
        lock
    }

    #[test]
    fn timed_out_writer_leaves_no_outcome() {
        let (_dir, path) = scratch();
        let _reader = held_elsewhere_shared(&path, READER_BYTE);
        let err = acquire(&path, true, false).expect_err("the writer got in");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(close_outcome(&path), None);
    }

    #[test]
    fn timed_out_writer_keeps_the_earlier_outcome() {
        let (_dir, path) = scratch();
        let rw = acquire(&path, true, false).unwrap();
        release(&rw, Role::ReadWrite, |_| CloseOutcome::NotRequested);
        let _reader = held_elsewhere_shared(&path, READER_BYTE);
        acquire(&path, true, false).expect_err("the writer got in");
        assert_eq!(close_outcome(&path), Some(CloseOutcome::NotRequested));
    }

    #[test]
    fn failed_reader_unlock_lets_the_writer_byte_go() {
        let (_dir, path) = scratch();
        crate::lock::fail_unlock(Some(READER_BYTE));
        let err = acquire(&path, true, false).expect_err("the open succeeded");
        crate::lock::fail_unlock(None);
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        let id = FileId::of_path(&path).unwrap();
        assert_eq!(count(&id), 0);
        let (_, writers, _, writer) = roles(&id);
        assert_eq!((writers, writer), (0, Some(Held::None)));
        // Once unlocking works again, the next writer clears the stuck reader byte
        let rw = acquire(&path, true, false).unwrap();
        assert_eq!(roles(&rw), (0, 1, Some(Held::None), Some(Held::Shared)));
        release(&rw, Role::ReadWrite, |_| CloseOutcome::NotRequested);
    }

    #[test]
    fn failed_writer_unlock_is_reported_and_recovers() {
        let (_dir, path) = scratch();
        let rw = acquire(&path, true, false).unwrap();
        crate::lock::fail_unlock(Some(WRITER_BYTE));
        let outcome = release(&rw, Role::ReadWrite, |_| CloseOutcome::NotRequested);
        crate::lock::fail_unlock(None);
        assert!(
            matches!(&outcome, CloseOutcome::Failed { message, .. } if message.contains("writer byte")),
            "{outcome:?}"
        );
        let rw = acquire(&path, true, false).unwrap();
        release(&rw, Role::ReadWrite, |_| CloseOutcome::NotRequested);
        assert_eq!(roles(&rw), (0, 0, Some(Held::None), Some(Held::None)));
    }
}
