//! [`SealedBackend`]: redb's `FileBackend` with the trailer hidden (ADR-002 sections 2-4 and 7).

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io;
use std::ops::Bound;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use redb::backends::FileBackend;
use redb::{BackendError, StorageBackend};
use redblue::{Inspection, Status};

use crate::lock::{self, Acquire, CoordLock};
use crate::{Busy, CloseOutcome, CloseReport, Error, Options, Verify};

/// The magic number at the start of every redb file.
pub(crate) const REDB_MAGIC: [u8; 9] = [b'r', b'e', b'd', b'b', 0x1A, 0x0A, 0xA9, 0x0D, 0x0A];
/// Where redb keeps its god byte: right after the 9-byte magic number.
pub(crate) const GOD_BYTE_OFFSET: u64 = 9;
/// The god byte's bit for a database that needs repair.
pub(crate) const RECOVERY_REQUIRED: u8 = 0x02;

/// A redb storage backend for files that may carry a redblue seal.
///
/// Build it with [`read_only`](Self::read_only) for `Builder::open_read_only_with_backend`, or
/// with [`writable`](Self::writable) for `Builder::create_with_backend`. A read-only backend
/// shows redb the file without its trailer and never writes. A writable one removes the seal
/// before redb sees the file.
///
/// Every backend holds the coordination lock shared from construction until redb closes it,
/// so the trailer cannot change under it. On platforms without byte-range locks it locks the
/// whole file instead, as redb does: a reader shared, a writer exclusively until redb closes
/// it. Only where those are refused too does it go on uncoordinated.
///
/// When redb closes a writable backend, it seals the file again if it removed a seal, or if
/// [`Options::seal_on_close`] is on, provided redb shut down cleanly and no other redblue-redb
/// handle has the file open. Closing never waits. The [`CloseReport`] tells what happened.
/// A backend dropped without redb ever closing it, for example one never handed to a
/// `Builder`, closes itself on drop the same way.
pub struct SealedBackend {
    inner: FileBackend,
    coord: Mutex<CoordLock>,
    writable: bool,
    /// The file's length without its trailer, for a read-only backend on a sealed file;
    /// `None` passes lengths and reads straight through.
    logical_len: Option<u64>,
    /// The writable constructor removed a seal, which closing puts back.
    removed_seal: bool,
    /// Writable backends only: seal on close even if the file was not sealed when opened.
    seal_on_close: bool,
    /// Coordinated through whole-file locks, byte-range locks being unavailable: a reader's
    /// lock is on the coordination handle, a writer's on redb's.
    whole_file: bool,
    /// A writer coordinated through whole-file locks: a second handle on redb's open file
    /// description, to let go of the writer's lock once redb's `FileBackend` is closed.
    redb_description: Option<File>,
    report: CloseReport,
    /// `close` has run, by redb or on drop.
    closed: AtomicBool,
}

impl SealedBackend {
    /// Opens the file at `path` for `Builder::open_read_only_with_backend`.
    ///
    /// Fails with [`Error::Busy`] while a writer changes the file's trailer, unless
    /// `options.busy` is [`Busy::Wait`]. A missing file is an [`Error::Io`].
    pub fn read_only(
        path: impl AsRef<Path>,
        options: Options,
    ) -> Result<(SealedBackend, CloseReport), Error> {
        Self::open(path.as_ref(), &options, false)
    }

    /// Opens the file at `path` for `Builder::create_with_backend`, creating it if it is
    /// missing. A sealed file is unsealed here, before redb sees it; that needs every other
    /// redblue-redb handle on the file closed, so it fails with [`Error::Busy`] while one is
    /// open, unless `options.busy` is [`Busy::Wait`].
    ///
    /// A missing file is created here, before redb sees it, so if redb then fails to open
    /// it, an empty file is left behind.
    pub fn writable(
        path: impl AsRef<Path>,
        options: Options,
    ) -> Result<(SealedBackend, CloseReport), Error> {
        Self::open(path.as_ref(), &options, true)
    }

    fn open(
        path: &Path,
        options: &Options,
        writable: bool,
    ) -> Result<(SealedBackend, CloseReport), Error> {
        // redb's handle first, so a writable open has created the file before the coordination
        // handle opens it. That handle is a separate open, with its own locks, and needs
        // writing for an exclusive lock and for changing the trailer.
        let file = OpenOptions::new()
            .read(true)
            .write(writable)
            .create(writable)
            .truncate(false)
            .open(path)?;
        let mut coord = CoordLock::new(OpenOptions::new().read(true).write(writable).open(path)?);

        let acquired = match options.busy {
            Busy::Fail => coord.try_shared()?,
            Busy::Wait => coord.wait_shared()?,
        };
        let (coordinated, whole_file) = match acquired {
            Acquire::Acquired => (true, false),
            Acquire::Unsupported if lock::whole_file_fallback() => {
                // A writer locks redb's handle, not the coordination one: redb takes its own
                // exclusive lock on that same open file description, where it converts rather
                // than conflicts, so the lock is held from here until redb closes the file. A
                // reader holds it shared, beside redb's own shared lock.
                let target = if writable { &file } else { coord.file() };
                match lock::try_whole(target, writable, options.busy == Busy::Wait)? {
                    Acquire::Acquired => (true, true),
                    Acquire::Busy => return Err(Error::Busy),
                    Acquire::Unsupported => (false, false),
                }
            }
            Acquire::Unsupported => (false, false),
            Acquire::Busy => return Err(Error::Busy),
        };

        let mut found = check(coord.file(), options.verify)?;
        let mut removed_seal = false;
        if writable && matches!(found, Inspection::Sealed { .. }) {
            // The whole-file lock is already exclusive
            if coordinated && !whole_file {
                found = lock_exclusive(&mut coord, options, found)?;
            }
            if matches!(found, Inspection::Sealed { .. }) {
                redblue::unseal_file(coord.file())?;
                removed_seal = true;
            }
            coord.downgrade()?;
        }
        let logical_len = match found {
            Inspection::Sealed { content_len } if !writable => Some(content_len),
            _ => None,
        };

        let redb_description = if writable && whole_file {
            Some(file.try_clone()?)
        } else {
            None
        };
        let report = CloseReport::new(coordinated);
        let backend = SealedBackend {
            inner: FileBackend::new(file),
            coord: Mutex::new(coord),
            writable,
            logical_len,
            removed_seal,
            seal_on_close: writable && options.seal_on_close,
            whole_file,
            redb_description,
            report: report.clone(),
            closed: AtomicBool::new(false),
        };
        Ok((backend, report))
    }

    /// Syncs redb's writes, then decides whether closing should seal (ADR-002 section 5).
    /// Returns the plan, and the sync's result for redb. Sealing itself waits until redb's
    /// `FileBackend` is closed: see [`finish`](Self::finish).
    fn plan_close(&self, coord: &mut CoordLock) -> (Plan, Result<(), BackendError>) {
        if let Err(err) = self.inner.sync_data() {
            return (Plan::Done(backend_failed(&err)), Err(err));
        }
        let plan = self
            .plan_seal(coord)
            .unwrap_or_else(|err| Plan::Done(error_failed(err)));
        (plan, Ok(()))
    }

    /// Reads what the decision needs through redb's handle and, if sealing is due, takes the
    /// coordination lock exclusively, which keeps it until the seal is written.
    fn plan_seal(&self, coord: &mut CoordLock) -> Result<Plan, Error> {
        // Sealing on close only seals redb databases: redb may have refused the file
        if !self.removed_seal && self.seal_on_close && !self.has_redb_magic()? {
            return Ok(Plan::Done(CloseOutcome::NotRequested));
        }
        let god_byte = if self.removed_seal || self.seal_on_close {
            self.god_byte()?
        } else {
            None
        };
        match seal_decision(self.removed_seal, self.seal_on_close, god_byte) {
            Decision::NotRequested => return Ok(Plan::Done(CloseOutcome::NotRequested)),
            Decision::SkipUnclean => return Ok(Plan::Done(CloseOutcome::SkippedUncleanShutdown)),
            Decision::Seal => {}
        }
        // With whole-file locks, redb's handle holds the file exclusively until `finish` seals
        if self.whole_file {
            return Ok(Plan::Seal);
        }
        // Never wait here: redb still holds its own locks, and waiting could deadlock with them
        match coord.try_exclusive()? {
            Acquire::Busy => return Ok(Plan::Done(CloseOutcome::SkippedOtherHandlesOpen)),
            Acquire::Unsupported => self.report.set_uncoordinated(),
            Acquire::Acquired => {}
        }
        Ok(Plan::Seal)
    }

    /// Whether the file starts with redb's magic number.
    fn has_redb_magic(&self) -> io::Result<bool> {
        if self.inner.len().map_err(into_io)? < REDB_MAGIC.len() as u64 {
            return Ok(false);
        }
        let mut magic = [0u8; REDB_MAGIC.len()];
        self.inner.read(0, &mut magic).map_err(into_io)?;
        Ok(magic == REDB_MAGIC)
    }

    /// Syncs, closes redb's `FileBackend`, seals if due and lets go of the coordination lock,
    /// recording the outcome in the report. Runs once: from redb's `close`, or else on drop.
    fn finish(&self) -> Result<(), BackendError> {
        let mut coord = self.coord.lock().unwrap_or_else(PoisonError::into_inner);
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let (plan, synced) = if self.writable {
            self.plan_close(&mut coord)
        } else {
            (Plan::Done(CloseOutcome::NotRequested), Ok(()))
        };
        // Close redb's handle before sealing: on Windows its byte-range locks are enforced and
        // would block the coordination handle's reads and writes (os error 33). The exclusive
        // coordination lock, taken while planning, keeps other redblue-redb handles out.
        // With whole-file locks, seal while redb's handle still holds the file exclusively,
        // which keeps every other handle out until the seal is written. Letting go first would
        // let a waiting handle in before the seal. Unix only, where those locks are advisory and
        // the coordination handle can write beside them.
        let plan = match plan {
            Plan::Seal if self.whole_file => Plan::Done(seal_outcome(coord.file())),
            plan => plan,
        };
        let closed = self.inner.close();
        let outcome = match (plan, &closed) {
            (Plan::Done(outcome), _) => outcome,
            (Plan::Seal, Err(err)) => backend_failed(err),
            (Plan::Seal, Ok(())) => seal_outcome(coord.file()),
        };
        // Our whole-file lock: a writer's, on redb's open file description, outlasts redb's
        // own if redb never took one; a reader's is on the coordination handle
        let unlocked = match &self.redb_description {
            Some(description) => lock::unlock_whole(description),
            None if self.whole_file => lock::unlock_whole(coord.file()),
            None => Ok(()),
        };
        let released = coord.release().and(unlocked);
        self.report.set_outcome(outcome);
        synced?;
        closed?;
        released.map_err(BackendError::Io)
    }

    /// redb's god byte, or `None` if the file is too short to have one.
    fn god_byte(&self) -> io::Result<Option<u8>> {
        if self.inner.len().map_err(into_io)? <= GOD_BYTE_OFFSET {
            return Ok(None);
        }
        let mut byte = [0u8; 1];
        self.inner
            .read(GOD_BYTE_OFFSET, &mut byte)
            .map_err(into_io)?;
        Ok(Some(byte[0]))
    }

    fn refuse_read_only(&self) -> Result<(), BackendError> {
        if self.writable {
            Ok(())
        } else {
            Err(BackendError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "read-only redblue backend",
            )))
        }
    }
}

/// Inspects the file's end and applies the verify setting: what the file holds, or why it
/// must not be opened.
fn check(file: &File, verify: Verify) -> Result<Inspection, Error> {
    let found = redblue::inspect_file(file)?;
    match found {
        Inspection::Sealed { .. } => {
            if verify != Verify::Skip {
                match redblue::verify_file(file)? {
                    Status::Valid => {}
                    Status::Corrupt => return Err(Error::Corrupt),
                    Status::DamagedSeal => return Err(Error::DamagedSeal),
                    Status::UnsupportedVersion => return Err(Error::UnsupportedVersion),
                    Status::NotSealed => return Err(Error::NotSealed),
                }
            }
        }
        Inspection::NotSealed => {
            if verify == Verify::Require {
                return Err(Error::NotSealed);
            }
        }
        Inspection::DamagedSeal => return Err(Error::DamagedSeal),
        Inspection::UnsupportedVersion => return Err(Error::UnsupportedVersion),
        other => {
            return Err(Error::Io(io::Error::other(format!(
                "unknown seal inspection: {other:?}"
            ))));
        }
    }
    Ok(found)
}

/// What `close` does about the seal, before it looks at the coordination lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Seal,
    NotRequested,
    SkipUnclean,
}

/// Whether `close` should seal (ADR-002 section 5): it is supposed to if the writable
/// constructor removed a seal or sealing on close is on, and it can only if redb shut down
/// cleanly. `god_byte` is byte 9 of the file, `None` if the file is shorter than that.
/// What closing does about the seal, decided while redb's handle can still read the file.
enum Plan {
    /// Nothing to write; the outcome is final.
    Done(CloseOutcome),
    /// Seal once redb's `FileBackend` is closed; the coordination lock is held exclusively.
    Seal,
}

/// Seals through the coordination handle, as a close outcome.
fn seal_outcome(file: &File) -> CloseOutcome {
    match redblue::seal_file(file) {
        Ok(_) => CloseOutcome::Sealed,
        Err(err) => error_failed(err.into()),
    }
}

/// A close-time I/O failure from redb's backend, as a close outcome.
fn backend_failed(err: &BackendError) -> CloseOutcome {
    match err {
        BackendError::Io(io_err) => failed(io_err.kind(), io_err),
        other => failed(io::ErrorKind::Other, other),
    }
}

/// A close-time failure from reading or sealing, as a close outcome.
fn error_failed(err: Error) -> CloseOutcome {
    match err {
        Error::Io(io_err) => failed(io_err.kind(), &io_err),
        other => failed(io::ErrorKind::Other, &other),
    }
}

fn seal_decision(removed_seal: bool, seal_on_close: bool, god_byte: Option<u8>) -> Decision {
    if !(removed_seal || seal_on_close) {
        return Decision::NotRequested;
    }
    match god_byte {
        Some(byte) if byte & RECOVERY_REQUIRED == 0 => Decision::Seal,
        _ => Decision::SkipUnclean,
    }
}

fn failed(kind: io::ErrorKind, err: &dyn fmt::Display) -> CloseOutcome {
    CloseOutcome::Failed {
        kind,
        message: err.to_string(),
    }
}

fn into_io(err: BackendError) -> io::Error {
    match err {
        BackendError::Io(err) => err,
        other => io::Error::other(other.to_string()),
    }
}

/// Turns the shared coordination lock into an exclusive one so the seal can come off, and
/// returns what the file holds then.
fn lock_exclusive(
    coord: &mut CoordLock,
    options: &Options,
    found: Inspection,
) -> Result<Inspection, Error> {
    match options.busy {
        Busy::Fail => match coord.try_exclusive()? {
            // Whatever is still held goes when the caller drops the lock
            Acquire::Busy => Err(Error::Busy),
            // Where the upgrade keeps the lock, nothing can have changed since the first look.
            // Elsewhere (Windows) it lets go and takes the lock again, and another writer may
            // have changed the trailer in between, so look again.
            Acquire::Acquired if CoordLock::upgrade_keeps_lock() => Ok(found),
            Acquire::Acquired => check(coord.file(), options.verify),
            Acquire::Unsupported => Ok(found),
        },
        Busy::Wait => {
            // Never wait for an upgrade while holding the shared lock: two handles doing that
            // would wait for each other forever. Let go, wait, then look again, since another
            // writer may have changed the trailer in between.
            coord.release()?;
            // Waiting never comes back Busy, and Unsupported just goes on uncoordinated, so
            // there is nothing to act on here
            let acquired = coord.wait_exclusive()?;
            debug_assert_ne!(acquired, Acquire::Busy);
            check(coord.file(), options.verify)
        }
    }
}

impl Drop for SealedBackend {
    /// Closes a backend redb never closed, so a seal the constructor removed goes back on.
    fn drop(&mut self) {
        // Errors cannot be returned from here; sealing failures are in the report
        let _ = self.finish();
    }
}

impl fmt::Debug for SealedBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let held = self
            .coord
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .held();
        f.debug_struct("SealedBackend")
            .field("inner", &self.inner)
            .field("writable", &self.writable)
            .field("logical_len", &self.logical_len)
            .field("removed_seal", &self.removed_seal)
            .field("seal_on_close", &self.seal_on_close)
            .field("whole_file", &self.whole_file)
            .field("coordination_lock", &held)
            .finish()
    }
}

impl StorageBackend for SealedBackend {
    fn len(&self) -> Result<u64, BackendError> {
        match self.logical_len {
            Some(len) => Ok(len),
            None => self.inner.len(),
        }
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        if let Some(len) = self.logical_len {
            let end = offset.checked_add(out.len() as u64);
            if end.is_none_or(|end| end > len) {
                return Err(BackendError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "read past the end of the sealed content",
                )));
            }
        }
        self.inner.read(offset, out)
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.refuse_read_only()?;
        self.inner.set_len(len)
    }

    fn sync_data(&self) -> Result<(), BackendError> {
        self.inner.sync_data()
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.refuse_read_only()?;
        self.inner.write(offset, data)
    }

    fn close(&self) -> Result<(), BackendError> {
        self.finish()
    }

    fn try_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.inner.try_lock_range(start, end)
    }

    fn try_lock_shared_range(
        &self,
        start: Bound<u64>,
        end: Bound<u64>,
    ) -> Result<bool, BackendError> {
        self.inner.try_lock_shared_range(start, end)
    }

    fn lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.inner.lock_range(start, end)
    }

    fn lock_shared_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.inner.lock_shared_range(start, end)
    }

    fn unlock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.inner.unlock_range(start, end)
    }

    fn query_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.inner.query_lock_range(start, end)
    }
}

#[cfg(test)]
mod decision_tests {
    use super::{Decision, seal_decision};

    #[test]
    fn seals_only_when_asked_and_clean() {
        for removed_seal in [false, true] {
            for seal_on_close in [false, true] {
                let wanted = removed_seal || seal_on_close;
                let clean = seal_decision(removed_seal, seal_on_close, Some(0));
                let unclean = seal_decision(removed_seal, seal_on_close, Some(0x02));
                if wanted {
                    assert_eq!(clean, Decision::Seal, "{removed_seal} {seal_on_close}");
                    assert_eq!(
                        unclean,
                        Decision::SkipUnclean,
                        "{removed_seal} {seal_on_close}"
                    );
                } else {
                    assert_eq!(
                        clean,
                        Decision::NotRequested,
                        "{removed_seal} {seal_on_close}"
                    );
                    assert_eq!(
                        unclean,
                        Decision::NotRequested,
                        "{removed_seal} {seal_on_close}"
                    );
                }
            }
        }
    }

    #[test]
    fn other_god_byte_bits_do_not_block_sealing() {
        assert_eq!(seal_decision(true, false, Some(0x01)), Decision::Seal);
        assert_eq!(
            seal_decision(true, false, Some(0xff)),
            Decision::SkipUnclean
        );
    }

    #[test]
    fn short_file_is_unclean_when_sealing_was_wanted() {
        assert_eq!(seal_decision(true, false, None), Decision::SkipUnclean);
        assert_eq!(seal_decision(false, true, None), Decision::SkipUnclean);
        assert_eq!(seal_decision(true, true, None), Decision::SkipUnclean);
        assert_eq!(seal_decision(false, false, None), Decision::NotRequested);
    }
}

#[cfg(all(test, any(target_os = "linux", target_vendor = "apple", windows)))]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::thread;
    use std::time::{Duration, Instant};

    fn scratch() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plain");
        std::fs::write(&path, b"not sealed").unwrap();
        (dir, path)
    }

    /// A writer's coordination lock, held exclusively: read and write, as an exclusive lock
    /// needs on Linux and the Apple platforms.
    fn exclusive_holder(path: &Path) -> CoordLock {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        let mut lock = CoordLock::new(file);
        assert_eq!(lock.try_exclusive().unwrap(), Acquire::Acquired);
        lock
    }

    #[test]
    fn read_only_while_exclusive_held_is_busy() {
        let (_dir, path) = scratch();
        let _writer = exclusive_holder(&path);
        let result = SealedBackend::read_only(&path, Options::default());
        assert!(matches!(result, Err(Error::Busy)), "{result:?}");
    }

    #[test]
    fn read_only_wait_proceeds_after_exclusive_released() {
        let (_dir, path) = scratch();
        let mut writer = exclusive_holder(&path);
        let start = Instant::now();
        let holder = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            writer.release().unwrap();
        });
        let options = Options {
            busy: Busy::Wait,
            ..Options::default()
        };
        let result = SealedBackend::read_only(&path, options);
        assert!(result.is_ok(), "{result:?}");
        assert!(start.elapsed() >= Duration::from_millis(150));
        holder.join().unwrap();
    }

    // Linux and the Apple platforms only: there the other handle's upgrade keeps its shared lock
    // throughout, so the waiting constructor cannot get in first. On Windows the upgrade lets go
    // and takes the lock again, the constructor may win that race and unseal the file itself,
    // and the test could no longer tell which handle removed the seal.
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    #[test]
    fn writable_wait_looks_again_after_waiting() {
        let (_dir, path) = scratch();
        redblue::seal(&path).unwrap();
        let unsealed_len = b"not sealed".len() as u64;
        // Another writer, holding the lock shared, that unseals the file while this one waits
        let mut other = exclusive_holder(&path);
        other.downgrade().unwrap();
        let unsealer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            // The waiting constructor lets go of its shared lock before it waits
            while other.try_exclusive().unwrap() != Acquire::Acquired {
                thread::sleep(Duration::from_millis(10));
            }
            redblue::unseal_file(other.file()).unwrap();
            other.release().unwrap();
        });
        let options = Options {
            busy: Busy::Wait,
            ..Options::default()
        };
        let (backend, _report) = SealedBackend::writable(&path, options).unwrap();
        unsealer.join().unwrap();
        assert!(!backend.removed_seal);
        assert_eq!(backend.len().unwrap(), unsealed_len);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), unsealed_len);
    }
}

// The whole-file fallback, run on any Unix by turning byte-range locks off for the test's own
// thread. redb itself keeps its byte-range locks here, so the other side of each conflict is
// either another backend or a plain `flock`, standing in for redb's own whole-file lock.
#[cfg(all(test, unix))]
mod whole_file_tests {
    use super::*;
    use crate::lock::turn_off_range_locks;
    use redb::{Builder, ReadableDatabase, ReadableTable, TableDefinition};
    use redblue::Status;
    use std::path::PathBuf;
    use std::thread;
    use std::time::{Duration, Instant};

    const TABLE: TableDefinition<u64, u64> = TableDefinition::new("t");

    fn sealed() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sealed");
        std::fs::write(&path, b"not sealed").unwrap();
        redblue::seal(&path).unwrap();
        (dir, path)
    }

    fn wait() -> Options {
        Options {
            busy: Busy::Wait,
            ..Options::default()
        }
    }

    #[test]
    fn writable_with_reader_open_is_busy_and_keeps_the_seal() {
        turn_off_range_locks();
        let (_dir, path) = sealed();
        let before = std::fs::read(&path).unwrap();
        let (_reader, report) = SealedBackend::read_only(&path, Options::default()).unwrap();
        assert!(report.coordinated());
        let result = SealedBackend::writable(&path, Options::default());
        assert!(matches!(result, Err(Error::Busy)), "{result:?}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn writable_with_redb_reader_lock_is_busy() {
        turn_off_range_locks();
        let (_dir, path) = sealed();
        // A redb reader's own whole-file lock, on its own handle
        let redb_reader = File::open(&path).unwrap();
        redb_reader.try_lock_shared().unwrap();
        let result = SealedBackend::writable(&path, Options::default());
        assert!(matches!(result, Err(Error::Busy)), "{result:?}");
        assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    }

    #[test]
    fn read_only_while_writer_open_is_busy() {
        turn_off_range_locks();
        let (_dir, path) = sealed();
        let (writer, report) = SealedBackend::writable(&path, Options::default()).unwrap();
        assert!(report.coordinated());
        assert!(writer.removed_seal);
        let result = SealedBackend::read_only(&path, Options::default());
        assert!(matches!(result, Err(Error::Busy)), "{result:?}");
        drop(writer);
        assert_eq!(report.outcome(), CloseOutcome::Sealed);
        assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
        assert!(SealedBackend::read_only(&path, Options::default()).is_ok());
    }

    #[test]
    fn writable_wait_proceeds_after_reader_closes() {
        turn_off_range_locks();
        let (_dir, path) = sealed();
        let (reader, _report) = SealedBackend::read_only(&path, Options::default()).unwrap();
        let start = Instant::now();
        let holder = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            drop(reader);
        });
        let (writer, _report) = SealedBackend::writable(&path, wait()).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(150));
        holder.join().unwrap();
        assert!(writer.removed_seal);
    }

    #[test]
    fn read_only_wait_proceeds_after_writer_closes() {
        turn_off_range_locks();
        let (_dir, path) = sealed();
        let (writer, report) = SealedBackend::writable(&path, Options::default()).unwrap();
        let start = Instant::now();
        let holder = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            drop(writer);
        });
        let (reader, _) = SealedBackend::read_only(&path, wait()).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(150));
        holder.join().unwrap();
        assert_eq!(report.outcome(), CloseOutcome::Sealed);
        // It waited for the seal to go back on, so it sees it
        assert!(reader.logical_len.is_some());
    }

    #[test]
    fn writer_seals_before_letting_go() {
        turn_off_range_locks();
        let (_dir, path) = sealed();
        let (writer, report) = SealedBackend::writable(&path, Options::default()).unwrap();
        writer.close().unwrap();
        assert_eq!(report.outcome(), CloseOutcome::Sealed);
        // Let go once closed, though redb never took a lock of its own here
        let other = File::open(&path).unwrap();
        other.try_lock().unwrap();
    }

    // Not on the Apple platforms: redb keeps its byte-range locks there, which conflict with a
    // whole-file lock even on redb's own open of the file. Where the fallback runs for real,
    // redb takes a whole-file lock too.
    #[cfg(not(target_vendor = "apple"))]
    #[test]
    fn redb_round_trip_seals_on_close() {
        turn_off_range_locks();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.redb");
        let options = Options {
            seal_on_close: true,
            ..Options::default()
        };
        let (backend, report) = SealedBackend::writable(&path, options.clone()).unwrap();
        let db = Builder::new().create_with_backend(backend).unwrap();
        let tx = db.begin_write().unwrap();
        tx.open_table(TABLE).unwrap().insert(1, 2).unwrap();
        tx.commit().unwrap();
        db.close().unwrap();
        assert!(report.coordinated());
        assert_eq!(report.outcome(), CloseOutcome::Sealed);
        assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);

        // Open for writing again: the seal comes off and goes back on
        let (backend, report) = SealedBackend::writable(&path, options).unwrap();
        let db = Builder::new().create_with_backend(backend).unwrap();
        db.close().unwrap();
        assert_eq!(report.outcome(), CloseOutcome::Sealed);

        let (backend, _report) = SealedBackend::read_only(&path, Options::default()).unwrap();
        let db = Builder::new().open_read_only_with_backend(backend).unwrap();
        let value = db
            .begin_read()
            .unwrap()
            .open_table(TABLE)
            .unwrap()
            .get(1)
            .unwrap()
            .unwrap()
            .value();
        assert_eq!(value, 2);
    }

    #[test]
    fn seal_by_hand_with_reader_open_is_busy() {
        turn_off_range_locks();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.redb");
        drop(redb::Database::create(&path).unwrap());
        let reader = File::open(&path).unwrap();
        reader.try_lock_shared().unwrap();
        assert!(matches!(crate::seal(&path), Err(Error::Busy)));
        drop(reader);
        crate::seal(&path).unwrap();
        assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    }
}
