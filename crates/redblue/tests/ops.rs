use redblue::{Error, Inspection, Status};
use std::io::Write;

fn sealed_bytes(content: &[u8]) -> Vec<u8> {
    let mut v = [content, &redblue::SCHEMA_UUID_V1[..]].concat();
    let d = blake3::hash(&v);
    v.extend_from_slice(d.as_bytes());
    v.extend_from_slice(&redblue::FINGERPRINT_UUID);
    v
}

fn temp_with(bytes: &[u8]) -> tempfile::NamedTempFile {
    let mut f = tempfile::NamedTempFile::new().unwrap();
    f.write_all(bytes).unwrap();
    f.flush().unwrap();
    f
}

fn verify_bytes(bytes: &[u8]) -> Status {
    redblue::verify(temp_with(bytes).path()).unwrap()
}

#[test]
fn verify_valid() {
    assert_eq!(
        redblue::verify(temp_with(&sealed_bytes(b"hello")).path()).unwrap(),
        Status::Valid
    );
}

#[test]
fn verify_valid_empty_content() {
    assert_eq!(
        redblue::verify(temp_with(&sealed_bytes(b"")).path()).unwrap(),
        Status::Valid
    );
}

#[test]
fn verify_content_bit_flip_is_corrupt() {
    let mut b = sealed_bytes(b"hello");
    b[1] ^= 1;
    assert_eq!(verify_bytes(&b), Status::Corrupt);
}

#[test]
fn verify_digest_bit_flip_is_corrupt() {
    let mut b = sealed_bytes(b"hello");
    let n = b.len();
    b[n - 20] ^= 1;
    assert_eq!(verify_bytes(&b), Status::Corrupt);
}

#[test]
fn verify_plain_file_is_not_sealed() {
    assert_eq!(verify_bytes(b"just some bytes"), Status::NotSealed);
}

#[test]
fn verify_empty_file_is_not_sealed() {
    assert_eq!(verify_bytes(b""), Status::NotSealed);
}

#[test]
fn verify_truncated_seal_is_never_valid() {
    let b = sealed_bytes(b"hello");
    for cut in 1..=64 {
        assert_ne!(
            verify_bytes(&b[..b.len() - cut]),
            Status::Valid,
            "cut {cut}"
        );
    }
}

#[test]
fn interop_digest_is_blake3_of_all_but_last_48() {
    let b = sealed_bytes(b"interop");
    let n = b.len();
    assert_eq!(blake3::hash(&b[..n - 48]).as_bytes(), &b[n - 48..n - 16]);
}

#[test]
fn verify_missing_file_is_io_error() {
    assert!(matches!(
        redblue::verify("/nonexistent/x"),
        Err(Error::Io(_))
    ));
}

fn seal_bytes(bytes: &[u8]) -> Result<(), Error> {
    redblue::seal(temp_with(bytes).path())
}

fn unseal_bytes(bytes: &[u8]) -> Result<(), Error> {
    redblue::unseal(temp_with(bytes).path())
}

fn round_trip(bytes: &[u8]) {
    let f = temp_with(bytes);
    redblue::seal(f.path()).unwrap();
    assert_eq!(redblue::verify(f.path()).unwrap(), Status::Valid);
    redblue::unseal(f.path()).unwrap();
    assert_eq!(std::fs::read(f.path()).unwrap(), bytes);
}

fn damaged() -> Vec<u8> {
    let mut b = sealed_bytes(b"x");
    let n = b.len();
    b[n - 1] ^= 0xff;
    b
}

fn unsupported() -> Vec<u8> {
    let mut b = sealed_bytes(b"x");
    let n = b.len();
    for x in &mut b[n - 64..n - 48] {
        *x ^= 0xff;
    }
    b
}

#[test]
fn seal_then_verify_is_valid() {
    let f = temp_with(b"data");
    redblue::seal(f.path()).unwrap();
    assert_eq!(redblue::verify(f.path()).unwrap(), Status::Valid);
}

#[test]
fn seal_writes_exact_v1_lue() {
    let f = temp_with(b"data");
    redblue::seal(f.path()).unwrap();
    assert_eq!(std::fs::read(f.path()).unwrap(), sealed_bytes(b"data"));
}

#[test]
fn seal_unseal_round_trip_empty() {
    round_trip(b"");
}

#[test]
fn seal_unseal_round_trip_small() {
    round_trip(&[1u8; 63]);
}

#[test]
fn seal_unseal_round_trip_large() {
    round_trip(&(0..(1 << 20) + 13).map(|i| i as u8).collect::<Vec<_>>());
}

#[test]
fn seal_refuses_sealed() {
    assert!(matches!(
        seal_bytes(&sealed_bytes(b"x")),
        Err(Error::AlreadySealed)
    ));
}

#[test]
fn seal_refuses_corrupt() {
    let mut b = sealed_bytes(b"x");
    b[0] ^= 1;
    assert!(matches!(seal_bytes(&b), Err(Error::AlreadySealed)));
}

#[test]
fn seal_refuses_damaged() {
    assert!(matches!(seal_bytes(&damaged()), Err(Error::DamagedSeal)));
}

#[test]
fn seal_refuses_unsupported() {
    assert!(matches!(
        seal_bytes(&unsupported()),
        Err(Error::UnsupportedVersion)
    ));
}

#[test]
fn unseal_refuses_plain() {
    assert!(matches!(unseal_bytes(b"plain"), Err(Error::NotSealed)));
}

#[test]
fn unseal_refuses_damaged() {
    assert!(matches!(unseal_bytes(&damaged()), Err(Error::DamagedSeal)));
}

#[test]
fn unseal_refuses_unsupported() {
    assert!(matches!(
        unseal_bytes(&unsupported()),
        Err(Error::UnsupportedVersion)
    ));
}

#[test]
fn unseal_corrupt_removes_64_bytes() {
    let mut b = sealed_bytes(b"abc");
    b[0] ^= 1;
    let f = temp_with(&b);
    redblue::unseal(f.path()).unwrap();
    assert_eq!(std::fs::read(f.path()).unwrap(), [b'a' ^ 1, b'b', b'c']);
}

#[test]
fn torn_seal_is_never_valid() {
    let full = sealed_bytes(b"content");
    for keep in 1..64 {
        let b = &full[..full.len() - 64 + keep];
        assert_ne!(verify_bytes(b), Status::Valid, "keep {keep}");
    }
}

#[test]
fn seal_through_read_only_handle_fails_and_leaves_file() {
    let f = temp_with(b"data");
    let ro = std::fs::File::open(f.path()).unwrap();
    assert!(matches!(redblue::seal_file(&ro), Err(Error::Io(_))));
    assert_eq!(std::fs::read(f.path()).unwrap(), b"data");
}

#[cfg(unix)]
#[test]
fn seal_refuses_non_regular_file() {
    assert!(matches!(redblue::seal("/dev/null"), Err(Error::Io(_))));
}

#[test]
fn verify_directory_is_io_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(redblue::verify(dir.path()), Err(Error::Io(_))));
}

fn inspect_bytes(bytes: &[u8]) -> Inspection {
    redblue::inspect_file(temp_with(bytes).as_file()).unwrap()
}

#[test]
fn inspect_sealed_reports_content_len() {
    assert_eq!(
        inspect_bytes(&sealed_bytes(b"hello")),
        Inspection::Sealed { content_len: 5 }
    );
}

#[test]
fn inspect_corrupt_is_still_sealed() {
    let mut b = sealed_bytes(b"hello");
    b[1] ^= 1;
    assert_eq!(inspect_bytes(&b), Inspection::Sealed { content_len: 5 });
}

#[test]
fn inspect_damaged() {
    let mut b = sealed_bytes(b"hello");
    let n = b.len();
    b[n - 1] ^= 1;
    assert_eq!(inspect_bytes(&b), Inspection::DamagedSeal);
}

#[test]
fn inspect_unsupported() {
    let mut b = sealed_bytes(b"hello");
    for x in &mut b[5..21] {
        *x ^= 0xff;
    }
    assert_eq!(inspect_bytes(&b), Inspection::UnsupportedVersion);
}

#[test]
fn inspect_plain() {
    assert_eq!(inspect_bytes(b"just some bytes"), Inspection::NotSealed);
}
