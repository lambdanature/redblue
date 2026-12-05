//! Settings for the [`SealedBackend`](crate::SealedBackend) constructors (ADR-002 sections 4,
//! 5 and 7).

/// Whether a constructor checks the seal's digest before redb sees the file. Checking reads the
/// whole file. A damaged seal, or one from an unsupported version, is an error whatever this
/// setting says.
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

/// What a constructor does when another redblue-redb handle stands in its way: a writer
/// removing a seal for a reader, any other handle for a writer that must remove one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Busy {
    /// Return [`Error::Busy`](crate::Error::Busy).
    #[default]
    Fail,
    /// Wait until the other handles have closed. This waits before redb takes any locks of its
    /// own, so it cannot deadlock with them, but it waits for as long as another handle stays
    /// open, indefinitely if that handle never closes. Only the constructors wait; closing
    /// never does.
    Wait,
}

/// Settings for both constructors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Options {
    /// Whether to check the seal on open. Default: [`Verify::IfSealed`].
    pub verify: Verify,
    /// Writable backends only: also seal a file on close that was not sealed when opened.
    /// Hashing reads the whole file. Default: off.
    pub seal_on_close: bool,
    /// What to do when other handles are in the way. Default: [`Busy::Fail`].
    pub busy: Busy,
}
