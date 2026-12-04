//! The LUE trailer format: UUIDs, known versions, and classification of a
//! file's tail.

/// `redblue-schema-uuid` of LUE version 1 (`f42a1511-f45e-4172-ba68-335984a5cf44`),
/// the first 16 bytes of a version 1 trailer.
pub const SCHEMA_UUID_V1: [u8; 16] = [
    0xf4, 0x2a, 0x15, 0x11, 0xf4, 0x5e, 0x41, 0x72, 0xba, 0x68, 0x33, 0x59, 0x84, 0xa5, 0xcf, 0x44,
];

/// `redblue-fingerprint-uuid` (`a5a6b59f-bb54-460e-9d4c-950e49076d4c`), the last
/// 16 bytes of every redblue trailer, in all versions.
pub const FINGERPRINT_UUID: [u8; 16] = [
    0xa5, 0xa6, 0xb5, 0x9f, 0xbb, 0x54, 0x46, 0x0e, 0x9d, 0x4c, 0x95, 0x0e, 0x49, 0x07, 0x6d, 0x4c,
];

/// Length in bytes of a version 1 trailer.
pub const LUE_V1_LEN: u64 = 64;

/// A LUE version this crate knows: its schema UUID and its trailer length.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Version {
    pub schema: [u8; 16],
    pub len: usize,
}

pub(crate) const V1: Version = Version {
    schema: SCHEMA_UUID_V1,
    len: LUE_V1_LEN as usize,
};

/// Every version this crate can read.
pub(crate) const KNOWN: &[Version] = &[V1];

/// The longest trailer of any known version.
pub(crate) const MAX_LUE_LEN: usize = 64;

/// With an exact fingerprint UUID, a known schema UUID with at least this
/// many matching bytes is taken as a damaged seal of that version.
const DAMAGED_MIN_SCHEMA_MATCH: usize = 8;

/// Without an exact fingerprint UUID, at least this many matching bytes
/// across both UUIDs is taken as a damaged seal.
const DAMAGED_MIN_UUID_MATCH: usize = 16;

/// What the end of a file holds.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Tail {
    Sealed(&'static Version),
    DamagedSeal,
    UnsupportedVersion,
    NotSealed,
}

fn matches(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).filter(|(x, y)| x == y).count()
}

/// Classifies a file's tail: its last `min(file_len, MAX_LUE_LEN)` bytes.
pub(crate) fn classify(tail: &[u8]) -> Tail {
    let n = tail.len();
    let schema_at = |v: &Version| &tail[n - v.len..n - v.len + 16];
    let fitting = || KNOWN.iter().filter(|v| n >= v.len);

    let fp = (n >= 16).then(|| &tail[n - 16..]);
    if fp == Some(&FINGERPRINT_UUID[..]) {
        if let Some(v) = fitting().find(|v| schema_at(v) == v.schema) {
            return Tail::Sealed(v);
        }
        if fitting().any(|v| matches(schema_at(v), &v.schema) >= DAMAGED_MIN_SCHEMA_MATCH) {
            return Tail::DamagedSeal;
        }
        return Tail::UnsupportedVersion;
    }
    let damaged = fitting().any(|v| {
        matches(schema_at(v), &v.schema) + matches(&tail[n - 16..], &FINGERPRINT_UUID)
            >= DAMAGED_MIN_UUID_MATCH
    });
    if damaged {
        Tail::DamagedSeal
    } else {
        Tail::NotSealed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uuid(hex: &str) -> [u8; 16] {
        u128::from_str_radix(hex, 16).unwrap().to_be_bytes()
    }
    fn v1(schema: [u8; 16], fp: [u8; 16]) -> Vec<u8> {
        [&schema[..], &[7u8; 32], &fp[..]].concat()
    }
    fn flip(mut b: [u8; 16], n: usize) -> [u8; 16] {
        for x in &mut b[..n] {
            *x ^= 0xff;
        }
        b
    }

    #[test]
    fn uuid_bytes_match_spec() {
        assert_eq!(SCHEMA_UUID_V1, uuid("f42a1511f45e4172ba68335984a5cf44"));
        assert_eq!(FINGERPRINT_UUID, uuid("a5a6b59fbb54460e9d4c950e49076d4c"));
    }
    #[test]
    fn exact_v1_is_sealed() {
        assert_eq!(
            classify(&v1(SCHEMA_UUID_V1, FINGERPRINT_UUID)),
            Tail::Sealed(&V1)
        );
    }
    #[test]
    fn schema_8_damaged_bytes_is_damaged() {
        assert_eq!(
            classify(&v1(flip(SCHEMA_UUID_V1, 8), FINGERPRINT_UUID)),
            Tail::DamagedSeal
        );
    }
    #[test]
    fn schema_9_damaged_bytes_is_unsupported() {
        assert_eq!(
            classify(&v1(flip(SCHEMA_UUID_V1, 9), FINGERPRINT_UUID)),
            Tail::UnsupportedVersion
        );
    }
    #[test]
    fn foreign_schema_is_unsupported() {
        assert_eq!(
            classify(&v1(flip(SCHEMA_UUID_V1, 16), FINGERPRINT_UUID)),
            Tail::UnsupportedVersion
        );
    }
    #[test]
    fn fingerprint_1_damaged_byte_is_damaged() {
        assert_eq!(
            classify(&v1(SCHEMA_UUID_V1, flip(FINGERPRINT_UUID, 1))),
            Tail::DamagedSeal
        );
    }
    #[test]
    fn exactly_16_matching_bytes_is_damaged() {
        assert_eq!(
            classify(&v1(SCHEMA_UUID_V1, flip(FINGERPRINT_UUID, 16))),
            Tail::DamagedSeal
        );
    }
    #[test]
    fn fifteen_matching_bytes_is_not_sealed() {
        assert_eq!(
            classify(&v1(flip(SCHEMA_UUID_V1, 1), flip(FINGERPRINT_UUID, 16))),
            Tail::NotSealed
        );
    }
    #[test]
    fn short_and_plain_tails_are_not_sealed() {
        for t in [&[][..], &[0u8; 15][..], &[0u8; 63][..], &[0u8; 64][..]] {
            assert_eq!(classify(t), Tail::NotSealed);
        }
    }
    #[test]
    fn short_tail_ending_in_fingerprint_is_unsupported() {
        assert_eq!(
            classify(&[&[0u8; 4][..], &FINGERPRINT_UUID[..]].concat()),
            Tail::UnsupportedVersion
        );
    }
}
