//! The coordination lock (ADR-004 section 6): one byte far beyond SQLite's own lock bytes,
//! locked shared by every connection that has a file open through the redblue VFS and
//! exclusively by the one sealing it.
//!
//! Copied from redblue-redb; keep in sync until shared (ADR-004 consequences).
//!
//! The lock is taken on a separate open of the file, so it has its own open file description
//! (its own handle on Windows) and never touches SQLite's locks. Open file description locks
//! through `fcntl` on Linux and the Apple platforms, `LockFileEx` on Windows. Elsewhere, and
//! wherever the file system refuses byte-range locks, the lock reports `Unsupported` and the
//! caller goes on uncoordinated.
//!
//! Unlike in redblue-redb, the handle must never be closed: on Unix, closing any handle to a
//! file drops all of the process's POSIX locks on it, SQLite's included. The registry keeps
//! every `CoordLock` until the process exits.

use std::fs::File;
use std::io;
use std::sync::Arc;

/// The last byte of redb's \`BACKEND_LOCK_RANGE\` (\`LOCK_BASE + 896 .. LOCK_BASE + 1024\`), clear
/// of the byte \`FileBackend\` uses for its Windows queries (\`LOCK_BASE + 897\`).
#[cfg(any(target_os = "linux", target_vendor = "apple", windows))]
pub(crate) const COORD_BYTE: u64 = (1 << 62) + 1023;

/// The byte WAL readers hold shared, next to `COORD_BYTE` in redb's backend lock range.
#[cfg(any(target_os = "linux", target_vendor = "apple", windows))]
pub(crate) const READER_BYTE: u64 = (1 << 62) + 1022;

/// The byte the WAL writer holds, next to `READER_BYTE`.
#[cfg(any(target_os = "linux", target_vendor = "apple", windows))]
pub(crate) const WRITER_BYTE: u64 = (1 << 62) + 1021;

/// The byte that guards the trailer (the seal lock, ADR-005 implementation notes): held shared
/// while the trailer is inspected or verified, exclusively while it is cut off. Next to
/// `WRITER_BYTE`.
#[cfg(any(target_os = "linux", target_vendor = "apple", windows))]
pub(crate) const SEAL_BYTE: u64 = (1 << 62) + 1020;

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

/// A lock on one byte of one open of the file.
///
/// On Linux and the Apple platforms an exclusive lock needs the file open for writing. The
/// handle must never be closed while the process runs: on Unix, closing any handle to a file
/// drops all of the process's POSIX locks on it, including SQLite's. So do not drop the last
/// reference to the shared `Arc<File>`; the registry keeps its locks for the life of the
/// process.
pub(crate) struct CoordLock {
    file: Arc<File>,
    byte: u64,
    state: Held,
}

impl CoordLock {
    /// Takes a separate open of the file: never SQLite's own handle, nor a clone of it. The
    /// caller must keep it open (see the type's docs) and never close it. Several locks on
    /// different bytes can share one open.
    pub(crate) fn new(file: Arc<File>, byte: u64) -> Self {
        Self {
            file,
            byte,
            state: Held::None,
        }
    }

    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    /// A lock on `byte` of the same open of the file, holding nothing yet.
    pub(crate) fn on_byte(&self, byte: u64) -> Self {
        Self::new(Arc::clone(&self.file), byte)
    }

    /// Whether `other` is on the same open of the file.
    pub(crate) fn same_open(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.file, &other.file)
    }

    /// Whether another open file description (another handle on Windows) holds the byte in
    /// any mode. `None` where locks are unsupported.
    ///
    /// Call it only on a lock that holds nothing. On Unix the probe takes nothing and works on
    /// a file open read-only. On Windows it takes the byte exclusively for an instant, which
    /// conflicts with this handle's own locks too, so it would report them as held elsewhere.
    pub(crate) fn held_elsewhere(&self) -> io::Result<Option<bool>> {
        debug_assert_eq!(
            self.state,
            Held::None,
            "probe only from a lock that holds nothing"
        );
        match sys::held_elsewhere(&self.file, self.byte) {
            Ok(held) => Ok(Some(held)),
            Err(err) if sys::is_unsupported(&err) => Ok(None),
            Err(err) => Err(err),
        }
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
        match self.state {
            Held::Shared => Ok(Acquire::Acquired),
            Held::Exclusive => self.downgrade().map(|()| Acquire::Acquired),
            Held::None => self.take(sys::try_lock(&self.file, self.byte, false), Held::Shared),
        }
    }

    /// Takes the lock shared, waiting for an exclusive holder to let go. Held exclusively, it
    /// is downgraded.
    pub(crate) fn wait_shared(&mut self) -> io::Result<Acquire> {
        match self.state {
            Held::Shared => Ok(Acquire::Acquired),
            Held::Exclusive => self.downgrade().map(|()| Acquire::Acquired),
            Held::None => {
                let locked = sys::lock(&self.file, self.byte, false).map(|()| true);
                self.take(locked, Held::Shared)
            }
        }
    }

    /// Takes the lock exclusively without waiting. Held shared, it is upgraded; when that is
    /// busy, the shared lock is kept on Linux and the Apple platforms. On Windows it is let go
    /// and taken again, which fails if another handle took the byte exclusively in between:
    /// after `Busy`, check [`held`](Self::held) to learn whether the shared lock is still held.
    pub(crate) fn try_exclusive(&mut self) -> io::Result<Acquire> {
        match self.state {
            Held::Exclusive => Ok(Acquire::Acquired),
            Held::None => self.take(sys::try_lock(&self.file, self.byte, true), Held::Exclusive),
            Held::Shared if sys::CONVERTS_IN_PLACE => {
                // fcntl replaces the shared lock with the exclusive one in a single step, and
                // leaves the shared lock in place when the exclusive one is refused
                self.take(sys::try_lock(&self.file, self.byte, true), Held::Exclusive)
            }
            Held::Shared => {
                // LockFileEx cannot convert a lock: the shared one is released first and taken
                // again when the exclusive one is busy
                sys::unlock(&self.file, self.byte)?;
                self.state = Held::None;
                match self.take(sys::try_lock(&self.file, self.byte, true), Held::Exclusive)? {
                    Acquire::Busy => {
                        // Lost only if a writer took the byte in the gap; then nothing is held
                        self.take(sys::try_lock(&self.file, self.byte, false), Held::Shared)?;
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
        match self.state {
            Held::Exclusive => Ok(Acquire::Acquired),
            Held::Shared if !sys::CONVERTS_IN_PLACE => {
                sys::unlock(&self.file, self.byte)?;
                self.state = Held::None;
                let locked = sys::lock(&self.file, self.byte, true).map(|()| true);
                self.take(locked, Held::Exclusive)
            }
            Held::None | Held::Shared => {
                let locked = sys::lock(&self.file, self.byte, true).map(|()| true);
                self.take(locked, Held::Exclusive)
            }
        }
    }

    /// Turns an exclusive lock into a shared one without letting go of the byte in between.
    /// Without an exclusive lock, does nothing.
    pub(crate) fn downgrade(&mut self) -> io::Result<()> {
        if self.state == Held::Exclusive {
            sys::downgrade(&self.file, self.byte)?;
            self.state = Held::Shared;
        }
        Ok(())
    }

    /// Lets go of the lock. Without one, does nothing.
    pub(crate) fn release(&mut self) -> io::Result<()> {
        if self.state != Held::None {
            #[cfg(test)]
            if FAIL_UNLOCK.get() == Some(self.byte) {
                return Err(io::Error::other("unlock failed (test)"));
            }
            sys::unlock(&self.file, self.byte)?;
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

#[cfg(test)]
thread_local! {
    /// The byte whose unlock fails on this thread, for tests of the error paths.
    static FAIL_UNLOCK: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Makes unlocking `byte` fail on this thread, or with `None` work again.
#[cfg(test)]
pub(crate) fn fail_unlock(byte: Option<u64>) {
    FAIL_UNLOCK.set(byte);
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
mod sys {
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

    fn flock_struct(kind: libc::c_short, byte: u64) -> Flock {
        // SAFETY: struct flock is plain old data, for which all zeroes is a valid value. Zeroed
        // rather than written field by field because its layout differs between Linux and the
        // Apple platforms; this also leaves l_pid at 0, as open file description locks require.
        let mut lock: Flock = unsafe { std::mem::zeroed() };
        lock.l_type = kind;
        lock.l_whence = libc::SEEK_SET.try_into().unwrap();
        lock.l_start = byte.try_into().unwrap();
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
    fn fcntl_retrying(
        file: &File,
        command: libc::c_int,
        kind: libc::c_short,
        byte: u64,
    ) -> io::Result<()> {
        let mut lock = flock_struct(kind, byte);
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
    pub(super) fn try_lock(file: &File, byte: u64, exclusive: bool) -> io::Result<bool> {
        match fcntl_retrying(file, libc::F_OFD_SETLK, kind(exclusive), byte) {
            Ok(()) => Ok(true),
            Err(err) => match err.raw_os_error() {
                Some(libc::EAGAIN | libc::EACCES) => Ok(false),
                _ => Err(err),
            },
        }
    }

    pub(super) fn lock(file: &File, byte: u64, exclusive: bool) -> io::Result<()> {
        fcntl_retrying(file, libc::F_OFD_SETLKW, kind(exclusive), byte)
    }

    /// Replaces the exclusive lock with a shared one; a holder's conversion never conflicts.
    pub(super) fn downgrade(file: &File, byte: u64) -> io::Result<()> {
        fcntl_retrying(file, libc::F_OFD_SETLK, kind(false), byte)
    }

    pub(super) fn unlock(file: &File, byte: u64) -> io::Result<()> {
        fcntl_retrying(file, libc::F_OFD_SETLK, lock_type(libc::F_UNLCK), byte)
    }

    /// Asks whether an exclusive lock would conflict with one held through another open file
    /// description. Taking no lock, it works on a descriptor open read-only.
    pub(super) fn held_elsewhere(file: &File, byte: u64) -> io::Result<bool> {
        let mut lock = flock_struct(lock_type(libc::F_WRLCK), byte);
        loop {
            if fcntl_lock(file, libc::F_OFD_GETLK, &mut lock) == 0 {
                // On a conflict the kernel rewrites the struct with the holder's lock;
                // otherwise it sets the type to F_UNLCK
                return Ok(lock.l_type != lock_type(libc::F_UNLCK));
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
}

// LockFileEx region locks are per handle, like open file description locks, but they do not
// convert: a shared lock is taken beside an exclusive one rather than replacing it, and each
// unlock releases one of them, the exclusive one first.
#[cfg(windows)]
mod sys {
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

    fn overlapped(event: Handle, byte: u64) -> Overlapped {
        Overlapped {
            internal: 0,
            internal_high: 0,
            offset: (byte & u64::from(Dword::MAX)) as Dword,
            offset_high: (byte >> 32) as Dword,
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
    pub(super) fn try_lock(file: &File, byte: u64, exclusive: bool) -> io::Result<bool> {
        // LOCKFILE_FAIL_IMMEDIATELY is answered rather than queued, so nothing completes into
        // the overlapped structure after the call returns and it can live on the stack
        let mut overlapped = overlapped(core::ptr::null_mut(), byte);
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
    pub(super) fn lock(file: &File, byte: u64, exclusive: bool) -> io::Result<()> {
        let handle = file.as_raw_handle();
        // SAFETY: an unnamed auto-reset event with default security; checked for null below
        let event = unsafe { CreateEventW(core::ptr::null_mut(), 0, 0, core::ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut overlapped = overlapped(event, byte);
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
    pub(super) fn downgrade(file: &File, byte: u64) -> io::Result<()> {
        // A handle's own exclusive lock does not conflict with its shared one
        if !try_lock(file, byte, false)? {
            return Err(io::Error::other(
                "could not take the shared coordination lock",
            ));
        }
        // The first unlock of a range held both ways releases the exclusive lock
        unlock(file, byte)
    }

    /// Whether another handle holds the byte in any mode: an exclusive lock is tried and, if
    /// taken, let go again at once. The handle's own shared or exclusive lock on the byte
    /// would conflict with it, so the caller must hold nothing.
    pub(super) fn held_elsewhere(file: &File, byte: u64) -> io::Result<bool> {
        if try_lock(file, byte, true)? {
            unlock(file, byte)?;
            Ok(false)
        } else {
            Ok(true)
        }
    }

    pub(super) fn unlock(file: &File, byte: u64) -> io::Result<()> {
        let mut overlapped = overlapped(core::ptr::null_mut(), byte);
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

    pub(super) fn try_lock(_file: &File, _byte: u64, _exclusive: bool) -> io::Result<bool> {
        Err(unsupported())
    }

    pub(super) fn lock(_file: &File, _byte: u64, _exclusive: bool) -> io::Result<()> {
        Err(unsupported())
    }

    pub(super) fn downgrade(_file: &File, _byte: u64) -> io::Result<()> {
        Err(unsupported())
    }

    pub(super) fn unlock(_file: &File, _byte: u64) -> io::Result<()> {
        Err(unsupported())
    }

    pub(super) fn held_elsewhere(_file: &File, _byte: u64) -> io::Result<bool> {
        Err(unsupported())
    }
}

#[cfg(all(test, any(target_os = "linux", target_vendor = "apple", windows)))]
mod tests {
    use super::{Acquire, COORD_BYTE, CoordLock, Held, READER_BYTE, SEAL_BYTE, WRITER_BYTE};
    use std::fs::{File, OpenOptions};
    use std::path::Path;
    use std::sync::Arc;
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
        (
            CoordLock::new(Arc::new(open(path)), COORD_BYTE),
            CoordLock::new(Arc::new(open(path)), COORD_BYTE),
        )
    }

    fn on(path: &Path, byte: u64) -> CoordLock {
        CoordLock::new(Arc::new(open(path)), byte)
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
    fn bytes_are_independent() {
        let (_dir, path) = scratch();
        let mut a = on(&path, COORD_BYTE);
        let mut b_reader = on(&path, READER_BYTE);
        let mut b_writer = on(&path, WRITER_BYTE);
        assert_eq!(a.try_exclusive().unwrap(), Acquire::Acquired);
        assert_eq!(b_reader.try_shared().unwrap(), Acquire::Acquired);
        assert_eq!(b_writer.try_exclusive().unwrap(), Acquire::Acquired);
    }

    #[test]
    fn one_file_four_bytes() {
        let (_dir, path) = scratch();
        let file = Arc::new(open(&path));
        let mut locks = Vec::new();
        for byte in [COORD_BYTE, READER_BYTE, WRITER_BYTE, SEAL_BYTE] {
            let mut lock = CoordLock::new(Arc::clone(&file), byte);
            assert_eq!(lock.try_exclusive().unwrap(), Acquire::Acquired);
            locks.push(lock);
        }
    }

    #[test]
    fn held_elsewhere_sees_other_handle() {
        let (_dir, path) = scratch();
        let mut a = on(&path, WRITER_BYTE);
        let b = on(&path, WRITER_BYTE);
        assert_eq!(b.held_elsewhere().unwrap(), Some(false));
        assert_eq!(a.try_shared().unwrap(), Acquire::Acquired);
        assert_eq!(b.held_elsewhere().unwrap(), Some(true));
        a.release().unwrap();
        assert_eq!(b.held_elsewhere().unwrap(), Some(false));
    }

    #[test]
    fn held_elsewhere_after_release() {
        let (_dir, path) = scratch();
        let mut a = on(&path, WRITER_BYTE);
        assert_eq!(a.try_shared().unwrap(), Acquire::Acquired);
        a.release().unwrap();
        assert_eq!(a.held_elsewhere().unwrap(), Some(false));
    }

    #[cfg(unix)]
    #[test]
    fn held_elsewhere_on_read_only_handle() {
        let (_dir, path) = scratch();
        let mut a = on(&path, WRITER_BYTE);
        let b = CoordLock::new(Arc::new(File::open(&path).unwrap()), WRITER_BYTE);
        assert_eq!(a.try_shared().unwrap(), Acquire::Acquired);
        assert_eq!(b.held_elsewhere().unwrap(), Some(true));
        assert_eq!(b.held(), Held::None);
    }
}
