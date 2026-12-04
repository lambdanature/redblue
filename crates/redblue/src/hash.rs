//! BLAKE3 over a prefix of a file.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

/// Feeds the first `n` bytes of `file` into `hasher`. Fails with
/// `UnexpectedEof` if the file holds fewer than `n` bytes.
pub(crate) fn hash_prefix_into(file: &File, n: u64, hasher: &mut blake3::Hasher) -> io::Result<()> {
    let mut f = file;
    f.seek(SeekFrom::Start(0))?;
    let copied = io::copy(&mut f.take(n), hasher)?;
    if copied < n {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "file is shorter than expected",
        ));
    }
    Ok(())
}

/// BLAKE3 digest of the first `n` bytes of `file`.
pub(crate) fn hash_prefix(file: &File, n: u64) -> io::Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    hash_prefix_into(file, n, &mut hasher)?;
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
            hash_prefix(&f, 11).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn hash_prefix_matches_blake3() {
        let bytes: Vec<u8> = (0..10).collect();
        let (_t, f) = file_with(&bytes);
        assert_eq!(
            &hash_prefix(&f, 7).unwrap(),
            blake3::hash(&bytes[..7]).as_bytes()
        );
    }
}
