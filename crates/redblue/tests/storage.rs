use std::io;

use redblue::{
    Error, Inspection, Status, Storage, inspect_storage, seal_file, seal_storage, unseal_storage,
    verify_storage,
};

#[derive(Clone)]
struct Mem(Vec<u8>);

impl Storage for Mem {
    fn len(&mut self) -> io::Result<u64> {
        Ok(self.0.len() as u64)
    }
    fn read_exact_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let start = offset as usize;
        let end = start + buf.len();
        if end > self.0.len() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.copy_from_slice(&self.0[start..end]);
        Ok(())
    }
    fn write_all_at(&mut self, buf: &[u8], offset: u64) -> io::Result<()> {
        let start = offset as usize;
        if self.0.len() < start + buf.len() {
            self.0.resize(start + buf.len(), 0);
        }
        self.0[start..start + buf.len()].copy_from_slice(buf);
        Ok(())
    }
    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.0.resize(len as usize, 0);
        Ok(())
    }
    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Writes only part of the trailer, then fails.
struct FailWrites {
    inner: Mem,
}

impl Storage for FailWrites {
    fn len(&mut self) -> io::Result<u64> {
        self.inner.len()
    }
    fn read_exact_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.inner.read_exact_at(buf, offset)
    }
    fn write_all_at(&mut self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.inner.write_all_at(&buf[..buf.len() / 2], offset)?;
        Err(io::Error::other("disk full"))
    }
    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
    fn sync(&mut self) -> io::Result<()> {
        self.inner.sync()
    }
}

fn content() -> Vec<u8> {
    b"hello".repeat(1000)
}

#[test]
fn seal_then_verify_storage_is_valid() {
    let mut m = Mem(content());
    seal_storage(&mut m).unwrap();
    assert_eq!(m.0.len(), 5000 + 64);
    assert_eq!(verify_storage(&mut m).unwrap(), Status::Valid);
}

#[test]
fn inspect_storage_reports_content_len() {
    let mut m = Mem(content());
    seal_storage(&mut m).unwrap();
    assert_eq!(
        inspect_storage(&mut m).unwrap(),
        Inspection::Sealed { content_len: 5000 }
    );
}

#[test]
fn unseal_storage_restores_bytes() {
    let mut m = Mem(content());
    seal_storage(&mut m).unwrap();
    unseal_storage(&mut m).unwrap();
    assert_eq!(m.0, content());
}

#[test]
fn sealing_twice_is_refused() {
    let mut m = Mem(content());
    seal_storage(&mut m).unwrap();
    assert!(matches!(seal_storage(&mut m), Err(Error::AlreadySealed)));
}

#[test]
fn storage_and_file_seal_identically() {
    use std::io::Write;
    let mut t = tempfile::NamedTempFile::new().unwrap();
    t.write_all(&content()).unwrap();
    t.flush().unwrap();
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(t.path())
        .unwrap();
    seal_file(&f).unwrap();
    let mut m = Mem(content());
    seal_storage(&mut m).unwrap();
    assert_eq!(std::fs::read(t.path()).unwrap(), m.0);
}

#[test]
fn failed_seal_storage_cuts_back() {
    let mut s = FailWrites {
        inner: Mem(content()),
    };
    assert!(matches!(seal_storage(&mut s), Err(Error::Io(_))));
    assert_eq!(s.inner.0, content());
}
