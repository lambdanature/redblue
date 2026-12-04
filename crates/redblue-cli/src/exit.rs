//! Exit codes and how results from several files combine.

use redblue::Status;

pub const VALID: i32 = 0;
pub const CORRUPT: i32 = 1;
pub const NOT_SEALED: i32 = 2;
pub const ERROR: i32 = 3;
pub const DAMAGED: i32 = 4;
pub const UNSUPPORTED: i32 = 5;
pub const USAGE: i32 = 64;

/// How serious a code is; higher wins when several files are checked.
pub fn rank(code: i32) -> u8 {
    match code {
        ERROR => 5,
        CORRUPT => 4,
        DAMAGED => 3,
        UNSUPPORTED => 2,
        NOT_SEALED => 1,
        _ => 0,
    }
}

/// The most serious of `codes`, or `VALID` if there are none.
pub fn worst(codes: impl IntoIterator<Item = i32>) -> i32 {
    codes.into_iter().max_by_key(|&c| rank(c)).unwrap_or(VALID)
}

/// The exit code for one file's verify result.
pub fn status_code(s: Status) -> i32 {
    match s {
        Status::Valid => VALID,
        Status::Corrupt => CORRUPT,
        Status::NotSealed => NOT_SEALED,
        Status::DamagedSeal => DAMAGED,
        Status::UnsupportedVersion => UNSUPPORTED,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worst_follows_spec_order() {
        assert_eq!(worst([0, 2, 5, 4, 1, 3]), 3);
        assert_eq!(worst([0, 2, 5, 4, 1]), 1);
        assert_eq!(worst([0, 2, 5, 4]), 4);
        assert_eq!(worst([0, 2, 5]), 5);
        assert_eq!(worst([0, 2]), 2);
        assert_eq!(worst([0, 0]), 0);
        assert_eq!(worst([]), 0);
    }

    #[test]
    fn status_codes_match_spec() {
        use redblue::Status::*;
        assert_eq!(status_code(Valid), 0);
        assert_eq!(status_code(Corrupt), 1);
        assert_eq!(status_code(NotSealed), 2);
        assert_eq!(status_code(DamagedSeal), 4);
        assert_eq!(status_code(UnsupportedVersion), 5);
    }
}
