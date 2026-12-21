//! The coordination lock (ADR-002 section 7): one byte in redb's \`BACKEND_LOCK_RANGE\`, locked
//! shared by every redblue-redb handle on a file and exclusively by the one changing its trailer.
//!
//! The lock is taken on a separate open of the file, so it has its own open file description
//! (its own handle on Windows) and never touches \`FileBackend\`'s locks. The platform calls
//! mirror redb 5.0.1's \`range_lock.rs\`: open file description locks through \`fcntl\` on Linux
//! and the Apple platforms, \`LockFileEx\` on Windows. Elsewhere, and wherever the file system
//! refuses byte-range locks, the lock reports \`Unsupported\`.
//!
//! On platforms without byte-range locks the caller falls back to whole-file locks
//! ([`try_whole`]), as redb does: `flock` on Unix. Otherwise, or where those are refused too,
//! it goes on uncoordinated.

use std::fs::File;
use std::io;

/// The last byte of redb's \`BACKEND_LOCK_RANGE\` (\`LOCK_BASE + 896 .. LOCK_BASE + 1024\`), clear
/// of the byte \`FileBackend\` uses for its Windows queries (\`LOCK_BASE + 897\`).
#[cfg(any(target_os = "linux", target_vendor = "apple", windows))]
pub(crate) const COORD_BYTE: u64 = (1 << 62) + 1023;

/// The outcome of asking for the coordination lock.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Acquire {
    Acquired,
    /// Another open of the file holds a conflicting lock.
    Busy,
    /// This platform or file system has no byte-range locks, or refused them.
    Unsupported,
}

/// What a [`CoordLock`] holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Held {
    None,
    Shared,
    Exclusive,
}

/// The coordination lock on one open of the file.
///
/// On Linux and the Apple platforms an exclusive lock needs the file open for writing. Dropping
/// the lock closes the file, which releases whatever it holds.
pub(crate) struct CoordLock {
    file: File,
    state: Held,
}

// Tests turn byte-range locks off for their own thread, to run the whole-file fallback on
// platforms that have them
#[cfg(test)]
thread_local! {
    static RANGE_LOCKS_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Makes the coordination lock report `Unsupported` on this thread from now on.
#[cfg(test)]
pub(crate) fn turn_off_range_locks() {
    RANGE_LOCKS_OFF.set(true);
}

#[cfg(test)]
fn range_locks_off() -> bool {
    RANGE_LOCKS_OFF.get()
}

#[cfg(not(test))]
fn range_locks_off() -> bool {
    false
}

/// Whether to fall back to whole-file locks when the coordination lock is `Unsupported`:
/// only on platforms without byte-range locks, the only place redb 5 falls back to them too
/// (its range locks report `ErrorKind::Unsupported` nowhere else). On Linux and the Apple
/// platforms a file system that refuses byte-range locks leaves redb on its range locks, and
/// on the Apple platforms a whole-file lock would conflict with those, even on redb's own
/// open of the file.
pub(crate) fn whole_file_fallback() -> bool {
    !cfg!(any(target_os = "linux", target_vendor = "apple", windows)) || range_locks_off()
}

impl CoordLock {
    /// Takes a separate open of the file: never redb's own handle, nor a clone of it.
    pub(crate) fn new(file: File) -> Self {
        Self {
            file,
            state: Held::None,
        }
    }

    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    /// Whether upgrading from shared to exclusive keeps the lock throughout. Where it does
    /// not (Windows), another handle can get in between, so the caller must look at the file
    /// again after an upgrade.
    pub(crate) fn upgrade_keeps_lock() -> bool {
        sys::CONVERTS_IN_PLACE
    }

    pub(crate) fn held(&self) -> Held {
        self.state
    }

    /// Takes the lock shared without waiting. Held exclusively, it is downgraded.
    pub(crate) fn try_shared(&mut self) -> io::Result<Acquire> {
        if range_locks_off() {
            return Ok(Acquire::Unsupported);
        }
        match self.state {
            Held::Shared => Ok(Acquire::Acquired),
            Held::Exclusive => self.downgrade().map(|()| Acquire::Acquired),
            Held::None => self.take(sys::try_lock(&self.file, false), Held::Shared),
        }
    }

    /// Takes the lock shared, waiting for an exclusive holder to let go. Held exclusively, it
    /// is downgraded.
    pub(crate) fn wait_shared(&mut self) -> io::Result<Acquire> {
        if range_locks_off() {
            return Ok(Acquire::Unsupported);
        }
        match self.state {
            Held::Shared => Ok(Acquire::Acquired),
            Held::Exclusive => self.downgrade().map(|()| Acquire::Acquired),
            Held::None => {
                let locked = sys::lock(&self.file, false).map(|()| true);
                self.take(locked, Held::Shared)
            }
        }
    }

    /// Takes the lock exclusively without waiting. Held shared, it is upgraded; when that is
    /// busy, the shared lock is kept on Linux and the Apple platforms. On Windows it is let go
    /// and taken again, which fails if another handle took the byte exclusively in between:
    /// after `Busy`, check [`held`](Self::held) to learn whether the shared lock is still held.
    pub(crate) fn try_exclusive(&mut self) -> io::Result<Acquire> {
        if range_locks_off() {
            return Ok(Acquire::Unsupported);
        }
        match self.state {
            Held::Exclusive => Ok(Acquire::Acquired),
            Held::None => self.take(sys::try_lock(&self.file, true), Held::Exclusive),
            Held::Shared if sys::CONVERTS_IN_PLACE => {
                // fcntl replaces the shared lock with the exclusive one in a single step, and
                // leaves the shared lock in place when the exclusive one is refused
                self.take(sys::try_lock(&self.file, true), Held::Exclusive)
            }
            Held::Shared => {
                // LockFileEx cannot convert a lock: the shared one is released first and taken
                // again when the exclusive one is busy
                sys::unlock(&self.file)?;
                self.state = Held::None;
                match self.take(sys::try_lock(&self.file, true), Held::Exclusive)? {
                    Acquire::Busy => {
                        // Lost only if a writer took the byte in the gap; then nothing is held
                        self.take(sys::try_lock(&self.file, false), Held::Shared)?;
                        Ok(Acquire::Busy)
                    }
                    other => Ok(other),
                }
            }
        }
    }

    /// Takes the lock exclusively, waiting for every other holder to let go. Held shared, it is
    /// upgraded; two handles upgrading this way wait for each other forever, so only call this
    /// without a lock held.
    pub(crate) fn wait_exclusive(&mut self) -> io::Result<Acquire> {
        if range_locks_off() {
            return Ok(Acquire::Unsupported);
        }
        match self.state {
            Held::Exclusive => Ok(Acquire::Acquired),
            Held::Shared if !sys::CONVERTS_IN_PLACE => {
                sys::unlock(&self.file)?;
                self.state = Held::None;
                let locked = sys::lock(&self.file, true).map(|()| true);
                self.take(locked, Held::Exclusive)
            }
            Held::None | Held::Shared => {
                let locked = sys::lock(&self.file, true).map(|()| true);
                self.take(locked, Held::Exclusive)
            }
        }
    }

    /// Turns an exclusive lock into a shared one without letting go of the byte in between.
    /// Without an exclusive lock, does nothing.
    pub(crate) fn downgrade(&mut self) -> io::Result<()> {
        if self.state == Held::Exclusive {
            sys::downgrade(&self.file)?;
            self.state = Held::Shared;
        }
        Ok(())
    }

    /// Lets go of the lock. Without one, does nothing.
    pub(crate) fn release(&mut self) -> io::Result<()> {
        if self.state != Held::None {
            sys::unlock(&self.file)?;
            self.state = Held::None;
        }
        Ok(())
    }

    /// Records the outcome of a lock call: \`Ok(true)\` acquired, \`Ok(false)\` busy.
    fn take(&mut self, locked: io::Result<bool>, held: Held) -> io::Result<Acquire> {
        match locked {
            Ok(true) => {
                self.state = held;
                Ok(Acquire::Acquired)
            }
            Ok(false) => Ok(Acquire::Busy),
            Err(err) if sys::is_unsupported(&err) => Ok(Acquire::Unsupported),
            Err(err) => Err(err),
        }
    }
}

/// Locks the whole file: the fallback where byte-range locks are `Unsupported`, mirroring
/// redb 5's `lock_whole_file`, which takes std's `File::try_lock` (`flock` on Unix) on its
/// own handle in that case: shared for a reader, exclusively for a writer.
///
/// The lock belongs to the open file description, so another open of the file conflicts with
/// it, but a lock taken again through the same description (redb's, on the handle given to
/// it) converts instead. Unix only: on Windows a whole-file lock is enforced on reads and
/// writes, and would shut the coordination handle out of the trailer.
#[cfg(unix)]
pub(crate) fn try_whole(file: &File, exclusive: bool, wait: bool) -> io::Result<Acquire> {
    use std::fs::TryLockError;

    let result = match (exclusive, wait) {
        (true, true) => file.lock().map_err(TryLockError::Error),
        (true, false) => file.try_lock(),
        (false, true) => file.lock_shared().map_err(TryLockError::Error),
        (false, false) => file.try_lock_shared(),
    };
    match result {
        Ok(()) => Ok(Acquire::Acquired),
        Err(TryLockError::WouldBlock) => Ok(Acquire::Busy),
        Err(TryLockError::Error(err)) if whole_unsupported(&err) => Ok(Acquire::Unsupported),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// Refused whole-file locks: a file system without `flock`, or a full lock table.
#[cfg(unix)]
fn whole_unsupported(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::Unsupported
        || matches!(err.raw_os_error(), Some(code) if code == libc::ENOLCK
            || code == libc::ENOTSUP
            || code == libc::EOPNOTSUPP
            || code == libc::ENOSYS
            || code == libc::EINVAL)
}

#[cfg(not(unix))]
pub(crate) fn try_whole(_file: &File, _exclusive: bool, _wait: bool) -> io::Result<Acquire> {
    Ok(Acquire::Unsupported)
}

/// Lets go of a lock taken with [`try_whole`]. Without one, does nothing.
#[cfg(unix)]
pub(crate) fn unlock_whole(file: &File) -> io::Result<()> {
    file.unlock()
}

#[cfg(not(unix))]
pub(crate) fn unlock_whole(_file: &File) -> io::Result<()> {
    Ok(())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
mod sys {
    use super::COORD_BYTE;
    use std::fs::File;
    use std::io;
    use std::os::unix::io::AsRawFd;

    #[cfg(any(
        all(target_os = "linux", not(target_env = "gnu")),
        target_vendor = "apple"
    ))]
    use libc::flock as Flock;
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    use libc::flock64 as Flock;

    /// A shared fcntl lock becomes exclusive, or the other way round, in a single call.
    pub(super) const CONVERTS_IN_PLACE: bool = true;

    /// Refused or unavailable byte-range locks: EINVAL is how the Apple platforms report a file
    /// system without them, and Linux a kernel without open file description locks; ENOLCK is
    /// a full lock table or a failed remote locking protocol.
    pub(super) fn is_unsupported(err: &io::Error) -> bool {
        err.kind() == io::ErrorKind::Unsupported
            || matches!(err.raw_os_error(), Some(code) if code == libc::EINVAL
                || code == libc::ENOLCK
                || code == libc::ENOTSUP
                || code == libc::EOPNOTSUPP
                || code == libc::ENOSYS)
    }

    // The lock-type constants are c_int on Linux and already c_short on the Apple platforms
    #[cfg(target_os = "linux")]
    fn lock_type(kind: libc::c_int) -> libc::c_short {
        kind.try_into().unwrap()
    }

    #[cfg(target_vendor = "apple")]
    fn lock_type(kind: libc::c_short) -> libc::c_short {
        kind
    }

    fn flock_struct(kind: libc::c_short) -> Flock {
        // SAFETY: struct flock is plain old data, for which all zeroes is a valid value. Zeroed
        // rather than written field by field because its layout differs between Linux and the
        // Apple platforms; this also leaves l_pid at 0, as open file description locks require.
        let mut lock: Flock = unsafe { std::mem::zeroed() };
        lock.l_type = kind;
        lock.l_whence = libc::SEEK_SET.try_into().unwrap();
        lock.l_start = COORD_BYTE.try_into().unwrap();
        lock.l_len = 1;
        lock
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn fcntl_lock(file: &File, command: libc::c_int, lock: &mut Flock) -> libc::c_long {
        // GNU's off_t can be 32 bits. Use the kernel's large-file ABI directly, as redb does:
        // glibc's fcntl translates through off_t, and its fcntl64 symbol needs glibc 2.28.
        #[cfg(any(
            target_pointer_width = "64",
            target_arch = "x86_64",
            target_arch = "riscv32"
        ))]
        use libc::SYS_fcntl as SYSCALL;
        #[cfg(not(any(
            target_pointer_width = "64",
            target_arch = "x86_64",
            target_arch = "riscv32"
        )))]
        use libc::SYS_fcntl64 as SYSCALL;

        // SAFETY: the descriptor is open for as long as \`file\` is borrowed, and \`lock\` is a
        // valid flock64, the type the large-file fcntl commands read and write
        unsafe { libc::syscall(SYSCALL, file.as_raw_fd(), command, &raw mut *lock) }
    }

    #[cfg(any(
        all(target_os = "linux", not(target_env = "gnu")),
        target_vendor = "apple"
    ))]
    fn fcntl_lock(file: &File, command: libc::c_int, lock: &mut Flock) -> libc::c_int {
        // SAFETY: the descriptor is open for as long as \`file\` is borrowed, and \`lock\` is a
        // valid struct flock, the type the lock commands read and write
        unsafe { libc::fcntl(file.as_raw_fd(), command, &raw mut *lock) }
    }

    // Retried on EINTR: a signal handler ran, which is not a failure to take the lock
    fn fcntl_retrying(file: &File, command: libc::c_int, kind: libc::c_short) -> io::Result<()> {
        let mut lock = flock_struct(kind);
        loop {
            if fcntl_lock(file, command, &mut lock) == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    fn kind(exclusive: bool) -> libc::c_short {
        lock_type(if exclusive {
            libc::F_WRLCK
        } else {
            libc::F_RDLCK
        })
    }

    /// \`Ok(false)\` when another open file description holds a conflicting lock.
    pub(super) fn try_lock(file: &File, exclusive: bool) -> io::Result<bool> {
        match fcntl_retrying(file, libc::F_OFD_SETLK, kind(exclusive)) {
            Ok(()) => Ok(true),
            Err(err) => match err.raw_os_error() {
                Some(libc::EAGAIN | libc::EACCES) => Ok(false),
                _ => Err(err),
            },
        }
    }

    pub(super) fn lock(file: &File, exclusive: bool) -> io::Result<()> {
        fcntl_retrying(file, libc::F_OFD_SETLKW, kind(exclusive))
    }

    /// Replaces the exclusive lock with a shared one; a holder's conversion never conflicts.
    pub(super) fn downgrade(file: &File) -> io::Result<()> {
        fcntl_retrying(file, libc::F_OFD_SETLK, kind(false))
    }

    pub(super) fn unlock(file: &File) -> io::Result<()> {
        fcntl_retrying(file, libc::F_OFD_SETLK, lock_type(libc::F_UNLCK))
    }
}

// LockFileEx region locks are per handle, like open file description locks, but they do not
// convert: a shared lock is taken beside an exclusive one rather than replacing it, and each
// unlock releases one of them, the exclusive one first.
#[cfg(windows)]
mod sys {
    use super::COORD_BYTE;
    use std::fs::File;
    use std::io;
    use std::os::windows::io::AsRawHandle;

    type Handle = *mut core::ffi::c_void;
    type Dword = u32;
    type Bool = i32;

    const LOCKFILE_FAIL_IMMEDIATELY: Dword = 0x0000_0001;
    const LOCKFILE_EXCLUSIVE_LOCK: Dword = 0x0000_0002;
    const ERROR_INVALID_FUNCTION: i32 = 1;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    const ERROR_NOT_SUPPORTED: i32 = 50;
    const ERROR_IO_PENDING: i32 = 997;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: Dword,
        offset_high: Dword,
        event: Handle,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LockFileEx(
            file: Handle,
            flags: Dword,
            reserved: Dword,
            bytes_low: Dword,
            bytes_high: Dword,
            overlapped: *mut Overlapped,
        ) -> Bool;
        fn UnlockFileEx(
            file: Handle,
            reserved: Dword,
            bytes_low: Dword,
            bytes_high: Dword,
            overlapped: *mut Overlapped,
        ) -> Bool;
        fn CreateEventW(
            attributes: *mut core::ffi::c_void,
            manual_reset: Bool,
            initial_state: Bool,
            name: *const u16,
        ) -> Handle;
        fn GetOverlappedResult(
            file: Handle,
            overlapped: *mut Overlapped,
            transferred: *mut Dword,
            wait: Bool,
        ) -> Bool;
        fn CloseHandle(handle: Handle) -> Bool;
    }

    /// Windows takes a shared lock beside the exclusive one instead of converting it.
    pub(super) const CONVERTS_IN_PLACE: bool = false;

    pub(super) fn is_unsupported(err: &io::Error) -> bool {
        err.kind() == io::ErrorKind::Unsupported
            || matches!(
                err.raw_os_error(),
                Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED)
            )
    }

    fn overlapped(event: Handle) -> Overlapped {
        Overlapped {
            internal: 0,
            internal_high: 0,
            offset: (COORD_BYTE & u64::from(Dword::MAX)) as Dword,
            offset_high: (COORD_BYTE >> 32) as Dword,
            event,
        }
    }

    fn flags(exclusive: bool) -> Dword {
        if exclusive {
            LOCKFILE_EXCLUSIVE_LOCK
        } else {
            0
        }
    }

    /// \`Ok(false)\` when another handle holds a conflicting lock.
    pub(super) fn try_lock(file: &File, exclusive: bool) -> io::Result<bool> {
        // LOCKFILE_FAIL_IMMEDIATELY is answered rather than queued, so nothing completes into
        // the overlapped structure after the call returns and it can live on the stack
        let mut overlapped = overlapped(core::ptr::null_mut());
        // SAFETY: the handle is open for as long as \`file\` is borrowed, and the overlapped
        // structure outlives the call, which does not keep it
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle(),
                flags(exclusive) | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                1,
                0,
                &raw mut overlapped,
            )
        };
        if ok != 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION) {
            Ok(false)
        } else {
            Err(err)
        }
    }

    // A handle opened for asynchronous I/O answers ERROR_IO_PENDING and completes the request
    // later; waiting on the event settles it before the overlapped structure leaves the stack
    pub(super) fn lock(file: &File, exclusive: bool) -> io::Result<()> {
        let handle = file.as_raw_handle();
        // SAFETY: an unnamed auto-reset event with default security; checked for null below
        let event = unsafe { CreateEventW(core::ptr::null_mut(), 0, 0, core::ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut overlapped = overlapped(event);
        // SAFETY: the handle is open for as long as \`file\` is borrowed; the overlapped
        // structure and its event outlive the request, which is settled before they are dropped
        let result = unsafe {
            if LockFileEx(handle, flags(exclusive), 0, 1, 0, &raw mut overlapped) != 0 {
                Ok(())
            } else {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_IO_PENDING) {
                    let mut transferred: Dword = 0;
                    if GetOverlappedResult(handle, &raw mut overlapped, &raw mut transferred, 1)
                        != 0
                    {
                        Ok(())
                    } else {
                        Err(io::Error::last_os_error())
                    }
                } else {
                    Err(err)
                }
            }
        };
        // SAFETY: the event was created above and nothing refers to it any more
        unsafe { CloseHandle(event) };
        result
    }

    /// Takes the shared lock beside the exclusive one, then releases the exclusive one, so the
    /// byte is held throughout.
    pub(super) fn downgrade(file: &File) -> io::Result<()> {
        // A handle's own exclusive lock does not conflict with its shared one
        if !try_lock(file, false)? {
            return Err(io::Error::other(
                "could not take the shared coordination lock",
            ));
        }
        // The first unlock of a range held both ways releases the exclusive lock
        unlock(file)
    }

    pub(super) fn unlock(file: &File) -> io::Result<()> {
        let mut overlapped = overlapped(core::ptr::null_mut());
        // SAFETY: the handle is open for as long as \`file\` is borrowed; unlocking is answered
        // at once, so the overlapped structure outlives its use
        let ok = unsafe { UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &raw mut overlapped) };
        if ok != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple", windows)))]
mod sys {
    use std::fs::File;
    use std::io;

    pub(super) const CONVERTS_IN_PLACE: bool = true;

    fn unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "byte-range locks are not supported on this platform",
        )
    }

    pub(super) fn is_unsupported(err: &io::Error) -> bool {
        err.kind() == io::ErrorKind::Unsupported
    }

    pub(super) fn try_lock(_file: &File, _exclusive: bool) -> io::Result<bool> {
        Err(unsupported())
    }

    pub(super) fn lock(_file: &File, _exclusive: bool) -> io::Result<()> {
        Err(unsupported())
    }

    pub(super) fn downgrade(_file: &File) -> io::Result<()> {
        Err(unsupported())
    }

    pub(super) fn unlock(_file: &File) -> io::Result<()> {
        Err(unsupported())
    }
}

#[cfg(all(test, any(target_os = "linux", target_vendor = "apple", windows)))]
mod tests {
    use super::{Acquire, CoordLock, Held};
    use std::fs::{File, OpenOptions};
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant};

    // Read and write: on Linux and the Apple platforms an exclusive fcntl lock needs a
    // descriptor open for writing
    fn open(path: &Path) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap()
    }

    /// Two separate opens of one file, so two open file descriptions (handles on Windows)
    fn two(path: &Path) -> (CoordLock, CoordLock) {
        (CoordLock::new(open(path)), CoordLock::new(open(path)))
    }

    fn scratch() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coord");
        File::create(&path).unwrap();
        (dir, path)
    }

    #[test]
    fn shared_and_shared_coexist() {
        let (_dir, path) = scratch();
        let (mut a, mut b) = two(&path);
        assert_eq!(a.try_shared().unwrap(), Acquire::Acquired);
        assert_eq!(b.try_shared().unwrap(), Acquire::Acquired);
    }

    #[test]
    fn shared_blocks_exclusive() {
        let (_dir, path) = scratch();
        let (mut a, mut b) = two(&path);
        assert_eq!(a.try_shared().unwrap(), Acquire::Acquired);
        assert_eq!(b.try_exclusive().unwrap(), Acquire::Busy);
    }

    #[test]
    fn exclusive_blocks_shared() {
        let (_dir, path) = scratch();
        let (mut a, mut b) = two(&path);
        assert_eq!(a.try_exclusive().unwrap(), Acquire::Acquired);
        assert_eq!(b.try_shared().unwrap(), Acquire::Busy);
    }

    #[test]
    fn upgrade_alone_succeeds() {
        let (_dir, path) = scratch();
        let (mut a, mut b) = two(&path);
        assert_eq!(a.try_shared().unwrap(), Acquire::Acquired);
        assert_eq!(a.try_exclusive().unwrap(), Acquire::Acquired);
        assert_eq!(b.try_shared().unwrap(), Acquire::Busy);
    }

    #[test]
    fn upgrade_with_other_shared_is_busy_and_keeps_shared() {
        let (_dir, path) = scratch();
        let (mut a, mut b) = two(&path);
        assert_eq!(a.try_shared().unwrap(), Acquire::Acquired);
        assert_eq!(b.try_shared().unwrap(), Acquire::Acquired);
        assert_eq!(a.try_exclusive().unwrap(), Acquire::Busy);
        // a still holds its shared lock: b cannot upgrade either
        assert_eq!(b.try_exclusive().unwrap(), Acquire::Busy);
        b.release().unwrap();
        assert_eq!(a.try_exclusive().unwrap(), Acquire::Acquired);
    }

    #[test]
    fn downgrade_lets_others_share() {
        let (_dir, path) = scratch();
        let (mut a, mut b) = two(&path);
        assert_eq!(a.try_exclusive().unwrap(), Acquire::Acquired);
        a.downgrade().unwrap();
        assert_eq!(b.try_shared().unwrap(), Acquire::Acquired);
        // a kept a shared lock through the downgrade
        b.release().unwrap();
        assert_eq!(b.try_exclusive().unwrap(), Acquire::Busy);
    }

    #[test]
    fn held_tracks_each_transition() {
        let (_dir, path) = scratch();
        let (mut a, mut b) = two(&path);
        assert_eq!(a.held(), Held::None);
        assert_eq!(a.try_shared().unwrap(), Acquire::Acquired);
        assert_eq!(a.held(), Held::Shared);
        assert_eq!(b.try_shared().unwrap(), Acquire::Acquired);
        // A busy upgrade keeps the shared lock
        assert_eq!(a.try_exclusive().unwrap(), Acquire::Busy);
        assert_eq!(a.held(), Held::Shared);
        b.release().unwrap();
        assert_eq!(b.held(), Held::None);
        assert_eq!(a.try_exclusive().unwrap(), Acquire::Acquired);
        assert_eq!(a.held(), Held::Exclusive);
        // Busy leaves a handle holding nothing as it was
        assert_eq!(b.try_shared().unwrap(), Acquire::Busy);
        assert_eq!(b.held(), Held::None);
        a.downgrade().unwrap();
        assert_eq!(a.held(), Held::Shared);
        assert_eq!(a.wait_exclusive().unwrap(), Acquire::Acquired);
        assert_eq!(a.held(), Held::Exclusive);
        assert_eq!(a.wait_shared().unwrap(), Acquire::Acquired);
        assert_eq!(a.held(), Held::Shared);
        a.release().unwrap();
        assert_eq!(a.held(), Held::None);
    }

    #[test]
    fn release_frees() {
        let (_dir, path) = scratch();
        let (mut a, mut b) = two(&path);
        assert_eq!(a.try_exclusive().unwrap(), Acquire::Acquired);
        a.release().unwrap();
        assert_eq!(b.try_exclusive().unwrap(), Acquire::Acquired);
    }

    #[test]
    fn wait_exclusive_returns_after_release() {
        let (_dir, path) = scratch();
        let (mut a, mut b) = two(&path);
        assert_eq!(a.try_shared().unwrap(), Acquire::Acquired);
        let start = Instant::now();
        let holder = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            drop(a);
        });
        assert_eq!(b.wait_exclusive().unwrap(), Acquire::Acquired);
        assert!(start.elapsed() >= Duration::from_millis(150));
        holder.join().unwrap();
    }

    #[test]
    fn wait_shared_returns_after_release() {
        let (_dir, path) = scratch();
        let (mut a, mut b) = two(&path);
        assert_eq!(a.try_exclusive().unwrap(), Acquire::Acquired);
        let start = Instant::now();
        let holder = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            a.release().unwrap();
            a
        });
        assert_eq!(b.wait_shared().unwrap(), Acquire::Acquired);
        assert!(start.elapsed() >= Duration::from_millis(150));
        let mut a = holder.join().unwrap();
        assert_eq!(a.try_shared().unwrap(), Acquire::Acquired);
    }

    #[test]
    fn coexists_with_redb_file_backend() {
        use redb::{ReadableDatabase, ReadableTable, TableDefinition};
        const TABLE: TableDefinition<u64, u64> = TableDefinition::new("t");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.redb");
        // ExclusiveWriter, redb's default: FileBackend takes its own locks on its own handle
        let db = redb::Database::create(&path).unwrap();
        let mut a = CoordLock::new(open(&path));
        assert_eq!(a.try_exclusive().unwrap(), Acquire::Acquired);

        let txn = db.begin_write().unwrap();
        txn.open_table(TABLE).unwrap().insert(1, 2).unwrap();
        txn.commit().unwrap();
        let read = db.begin_read().unwrap();
        let value = read
            .open_table(TABLE)
            .unwrap()
            .get(1)
            .unwrap()
            .unwrap()
            .value();
        assert_eq!(value, 2);

        a.downgrade().unwrap();
        a.release().unwrap();
    }
}
