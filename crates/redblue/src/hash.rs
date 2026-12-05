//! BLAKE3 over a prefix of a storage.

use std::io;

use crate::Storage;

const CHUNK: usize = 64 * 1024;

/// Feeds the first `n` bytes of `s` into `hasher`, 64 KiB at a time. Fails
/// with `UnexpectedEof` if the storage holds fewer than `n` bytes.
pub(crate) fn hash_prefix_into<S: Storage + ?Sized>(
    s: &mut S,
    n: u64,
    hasher: &mut blake3::Hasher,
) -> io::Result<()> {
    if s.len()? < n {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "file is shorter than expected",
        ));
    }
    let mut buf = vec![0u8; CHUNK];
    let mut offset = 0u64;
    while offset < n {
        let k = (n - offset).min(CHUNK as u64) as usize;
        s.read_exact_at(&mut buf[..k], offset)?;
        hasher.update(&buf[..k]);
        offset += k as u64;
    }
    Ok(())
}

/// BLAKE3 digest of the first `n` bytes of `s`.
pub(crate) fn hash_prefix<S: Storage + ?Sized>(s: &mut S, n: u64) -> io::Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    hash_prefix_into(s, n, &mut hasher)?;
    Ok(*hasher.finalize().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Write};

    fn file_with(bytes: &[u8]) -> (tempfile::NamedTempFile, std::fs::File) {
        let mut t = tempfile::NamedTempFile::new().unwrap();
        t.write_all(bytes).unwrap();
        t.flush().unwrap();
        let f = std::fs::File::open(t.path()).unwrap();
        (t, f)
    }

    #[test]
    fn hash_prefix_past_end_is_unexpected_eof() {
        let (_t, f) = file_with(&[1u8; 10]);
        assert_eq!(
            hash_prefix(&mut &f, 11).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn hash_prefix_matches_blake3() {
        let bytes: Vec<u8> = (0..10).collect();
        let (_t, f) = file_with(&bytes);
        assert_eq!(
            &hash_prefix(&mut &f, 7).unwrap(),
            blake3::hash(&bytes[..7]).as_bytes()
        );
    }
}
