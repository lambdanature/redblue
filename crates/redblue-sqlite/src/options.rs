//! Settings for a registered redblue VFS (ADR-004 sections 3 and 4).

/// Whether opening a database checks the seal's digest before SQLite sees the file. Checking
/// reads the whole file. A damaged seal, or one from an unsupported version, is an error
/// whatever this setting says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Verify {
    /// Do not check the digest. Saves reading the whole file on open.
    ///
    /// For a writable open this means a corrupt file loses its seal unchecked, and a clean
    /// close then seals the damaged content again under a fresh digest, so the damage can no
    /// longer be detected. Use it for writable opens only where that is acceptable.
    Skip,
    /// Check the digest of a sealed file; an unsealed file opens unchecked. The default, so
    /// a writable open never re-seals content that rotted while sealed.
    #[default]
    IfSealed,
    /// Check the digest, and refuse a file that is not sealed.
    Require,
}

/// Settings for every database opened through one registered VFS.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Options {
    /// Whether to check the seal on open. Default: [`Verify::IfSealed`].
    pub verify: Verify,
    /// Also seal a file on close that was not sealed when opened. Hashing reads the whole
    /// file. Default: off.
    pub seal_on_close: bool,
    /// Let only one process at a time have a file open for writing. A read-write open while
    /// another process has the file open for writing then fails at once with `SQLITE_BUSY`,
    /// and [`open_refusal`](crate::open_refusal) says
    /// [`OtherWriter`](crate::OpenRefusal::OtherWriter). Read-write connections inside one
    /// process share the role and are all allowed, also those opened without this option; other
    /// processes are then kept out until the last of them closes. Read-only connections are not
    /// affected.
    /// Where the file system has no byte-range locks, writers are not kept apart. Default:
    /// off. See ADR-007-redblue-sqlite-single-writer.
    pub single_writer: bool,
}
