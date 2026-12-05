//! Seal files with an embedded BLAKE3 trailer (the LUE) and verify them later.

mod error;
mod format;
mod hash;
mod ops;

pub use error::Error;
pub use format::{FINGERPRINT_UUID, LUE_V1_LEN, SCHEMA_UUID_V1};
pub use ops::{
    Inspection, Storage, inspect_file, inspect_storage, seal, seal_file, seal_storage, unseal,
    unseal_file, unseal_storage, verify, verify_file, verify_storage,
};

/// What checking a file's seal found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Both UUIDs and the digest match: the file is what was sealed.
    Valid,
    /// Both UUIDs match but the digest does not: the file changed.
    Corrupt,
    /// The trailer is partly there: probably a seal that was itself damaged.
    DamagedSeal,
    /// Sealed by a newer version of redblue that this one cannot check.
    UnsupportedVersion,
    /// No seal.
    NotSealed,
}
