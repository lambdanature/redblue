//! How stock redb 5 (without redblue-redb) treats extra bytes at the end of
//! its file, such as a redblue seal. These pin the behaviour the redblue-redb
//! design relies on; if a redb upgrade changes it, they fail.
//!
//! Observed with redb 5.0.1:
//! - A read-only open in the default `ExclusiveWriter` mode refuses any file
//!   with extra bytes (`RepairAborted`).
//! - A read-only open in `SingleWriter` or `MultiWriter` mode does not check
//!   the file length: it opens a sealed file, reads all rows and leaves the
//!   file unchanged.
//! - A writable open refuses a file whose length is not a whole number of
//!   pages (`Corrupted`) and leaves it untouched. A 64-byte seal is never
//!   page-aligned, so stock redb cannot damage a sealed file.
//! - A writable open of a file with page-aligned extra bytes repairs it and
//!   cuts the extra bytes off.

use redb::{
    Builder, ConcurrencyMode, Database, DatabaseError, ReadOnlyDatabase, ReadableDatabase,
    ReadableTableMetadata, StorageError, TableDefinition,
};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const T: TableDefinition<u64, u64> = TableDefinition::new("t");
const ROWS: u64 = 1000;

/// A cleanly closed database with `ROWS` rows; returns its path and length.
fn make_db(dir: &Path) -> (PathBuf, u64) {
    let path = dir.join("db.redb");
    let db = Database::create(&path).unwrap();
    let tx = db.begin_write().unwrap();
    {
        let mut t = tx.open_table(T).unwrap();
        for i in 0..ROWS {
            t.insert(i, i * 2).unwrap();
        }
    }
    tx.commit().unwrap();
    drop(db);
    let len = fs::metadata(&path).unwrap().len();
    (path, len)
}

fn append(path: &Path, extra: &[u8]) {
    let mut f = fs::OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(extra).unwrap();
}

fn rows(db: &Database) -> u64 {
    db.begin_read()
        .unwrap()
        .open_table(T)
        .unwrap()
        .len()
        .unwrap()
}

#[test]
fn read_only_open_refuses_sealed_file() {
    let dir = tempfile::tempdir().unwrap();
    let (path, _) = make_db(dir.path());
    redblue::seal(&path).unwrap();
    assert!(matches!(
        ReadOnlyDatabase::open(&path),
        Err(DatabaseError::RepairAborted)
    ));
}

#[test]
fn writable_open_refuses_sealed_file_and_leaves_it_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (path, _) = make_db(dir.path());
    redblue::seal(&path).unwrap();
    let before = fs::read(&path).unwrap();
    assert!(matches!(
        Database::open(&path),
        Err(DatabaseError::Storage(StorageError::Corrupted(_)))
    ));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(redblue::verify(&path).unwrap(), redblue::Status::Valid);
}

#[test]
fn writable_open_refuses_any_unaligned_extra_bytes() {
    for extra_len in [1usize, 48, 63, 64, 65, 4095] {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = make_db(dir.path());
        append(&path, &vec![0xa5; extra_len]);
        let before = fs::read(&path).unwrap();
        assert!(
            matches!(
                Database::open(&path),
                Err(DatabaseError::Storage(StorageError::Corrupted(_)))
            ),
            "extra {extra_len}"
        );
        assert_eq!(fs::read(&path).unwrap(), before, "extra {extra_len}");
    }
}

#[test]
fn read_only_open_refuses_any_extra_bytes() {
    for extra_len in [1usize, 64, 4096] {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = make_db(dir.path());
        append(&path, &vec![0xa5; extra_len]);
        assert!(
            matches!(
                ReadOnlyDatabase::open(&path),
                Err(DatabaseError::RepairAborted)
            ),
            "extra {extra_len}"
        );
    }
}

#[test]
fn writable_open_repairs_and_drops_page_aligned_extra_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let (path, clean_len) = make_db(dir.path());
    append(&path, &[0xa5; 4096]);
    let db = Database::open(&path).unwrap();
    assert_eq!(rows(&db), ROWS);
    drop(db);
    assert_eq!(fs::metadata(&path).unwrap().len(), clean_len);
    assert!(ReadOnlyDatabase::open(&path).is_ok());
}

/// Creates a database in `mode`, seals it, opens it read-only in the same
/// mode, checks the rows and that the file still verifies `Valid`.
fn sealed_read_only_open_in_mode_succeeds(mode: ConcurrencyMode) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.redb");
    {
        let db = Builder::new()
            .set_concurrency_mode(mode)
            .create(&path)
            .unwrap();
        let tx = db.begin_write().unwrap();
        {
            let mut t = tx.open_table(T).unwrap();
            for i in 0..ROWS {
                t.insert(i, i * 2).unwrap();
            }
        }
        tx.commit().unwrap();
    }
    redblue::seal(&path).unwrap();
    let before = fs::read(&path).unwrap();
    let db = Builder::new()
        .set_concurrency_mode(mode)
        .open_read_only(&path)
        .unwrap();
    let n = db
        .begin_read()
        .unwrap()
        .open_table(T)
        .unwrap()
        .len()
        .unwrap();
    assert_eq!(n, ROWS);
    drop(db);
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(redblue::verify(&path).unwrap(), redblue::Status::Valid);
}

#[test]
fn read_only_open_in_single_writer_mode_opens_sealed_file() {
    sealed_read_only_open_in_mode_succeeds(ConcurrencyMode::SingleWriter);
}

#[test]
fn read_only_open_in_multi_writer_mode_opens_sealed_file() {
    sealed_read_only_open_in_mode_succeeds(ConcurrencyMode::MultiWriter);
}
