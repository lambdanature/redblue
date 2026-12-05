//! SealedBackend: constructors, reads, verify settings, busy handling, sealing on close and the
//! close report (ADR-002 sections 2-7), and sealing a closed database by hand.

use redb::{
    Builder, ConcurrencyMode, Database, ReadableDatabase, ReadableTableMetadata, StorageBackend,
    TableDefinition,
};
use redblue::{LUE_V1_LEN, Status};
use redblue_redb::{Busy, CloseOutcome, CloseReport, Error, Options, SealedBackend, Verify};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const T: TableDefinition<u64, u64> = TableDefinition::new("t");
const ROWS: u64 = 1000;

/// A cleanly closed, unsealed database with `ROWS` rows.
fn make_db(dir: &Path) -> PathBuf {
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
    path
}

fn sealed_db(dir: &Path) -> PathBuf {
    let path = make_db(dir);
    redblue::seal(&path).unwrap();
    path
}

/// Counts the rows through a read-only `SealedBackend`.
fn rows_ro(path: &Path) -> u64 {
    let (backend, _report) = SealedBackend::read_only(path, Options::default()).unwrap();
    let db = Builder::new().open_read_only_with_backend(backend).unwrap();
    db.begin_read()
        .unwrap()
        .open_table(T)
        .unwrap()
        .len()
        .unwrap()
}

fn options(verify: Verify, busy: Busy) -> Options {
    let mut options = Options::default();
    options.verify = verify;
    options.busy = busy;
    options
}

/// Flips one byte of the database's content, well before the trailer.
fn corrupt_content(path: &Path) {
    let mut bytes = fs::read(path).unwrap();
    let at = bytes.len() / 2;
    bytes[at] ^= 0xff;
    fs::write(path, bytes).unwrap();
}

/// Flips the trailer's last byte, which leaves a damaged seal.
fn damage_seal(path: &Path) {
    let mut bytes = fs::read(path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    fs::write(path, bytes).unwrap();
}

#[test]
fn read_only_open_of_sealed_file_reads_all_rows_and_keeps_seal() {
    let dir = tempfile::tempdir().unwrap();
    let path = sealed_db(dir.path());
    let before = fs::read(&path).unwrap();
    assert_eq!(rows_ro(&path), ROWS);
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
}

#[test]
fn read_only_require_on_unsealed_is_not_sealed() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_db(dir.path());
    let result = SealedBackend::read_only(&path, options(Verify::Require, Busy::Fail));
    assert!(matches!(result, Err(Error::NotSealed)), "{result:?}");
}

#[test]
fn read_only_if_sealed_on_corrupt_is_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let path = sealed_db(dir.path());
    corrupt_content(&path);
    let result = SealedBackend::read_only(&path, options(Verify::IfSealed, Busy::Fail));
    assert!(matches!(result, Err(Error::Corrupt)), "{result:?}");
}

#[test]
fn skip_on_corrupt_opens() {
    let dir = tempfile::tempdir().unwrap();
    let path = sealed_db(dir.path());
    corrupt_content(&path);
    let result = SealedBackend::read_only(&path, options(Verify::Skip, Busy::Fail));
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn default_writable_open_refuses_corrupt_sealed_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = sealed_db(dir.path());
    corrupt_content(&path);
    let before = std::fs::read(&path).unwrap();
    let result = SealedBackend::writable(&path, Options::default());
    assert!(matches!(result, Err(Error::Corrupt)), "{result:?}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn damaged_seal_is_error_for_every_verify_setting() {
    let dir = tempfile::tempdir().unwrap();
    let path = sealed_db(dir.path());
    damage_seal(&path);
    for verify in [Verify::Skip, Verify::IfSealed, Verify::Require] {
        let result = SealedBackend::read_only(&path, options(verify, Busy::Fail));
        assert!(
            matches!(result, Err(Error::DamagedSeal)),
            "{verify:?}: {result:?}"
        );
        let result = SealedBackend::writable(&path, options(verify, Busy::Fail));
        assert!(
            matches!(result, Err(Error::DamagedSeal)),
            "{verify:?}: {result:?}"
        );
    }
}

#[test]
fn read_only_backend_refuses_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = sealed_db(dir.path());
    let before = fs::read(&path).unwrap();
    let (backend, _report) = SealedBackend::read_only(&path, Options::default()).unwrap();
    assert!(backend.write(0, b"x").is_err());
    assert!(backend.set_len(0).is_err());
    drop(backend);
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn read_only_backend_shows_logical_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = sealed_db(dir.path());
    let sealed_len = fs::metadata(&path).unwrap().len();
    let (backend, _report) = SealedBackend::read_only(&path, Options::default()).unwrap();
    let len = backend.len().unwrap();
    assert_eq!(len, sealed_len - LUE_V1_LEN);
    let mut last = [0u8; 1];
    assert!(backend.read(len - 1, &mut last).is_ok());
    assert!(backend.read(len, &mut last).is_err());
}

#[test]
fn writable_constructor_removes_seal_before_redb_opens() {
    let dir = tempfile::tempdir().unwrap();
    let path = sealed_db(dir.path());
    let sealed_len = fs::metadata(&path).unwrap().len();
    let (_backend, _report) = SealedBackend::writable(&path, Options::default()).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), sealed_len - LUE_V1_LEN);
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);
}

#[test]
fn writable_on_missing_path_creates_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new.redb");
    let (backend, _report) = SealedBackend::writable(&path, Options::default()).unwrap();
    assert!(path.exists());
    let db = Builder::new().create_with_backend(backend).unwrap();
    let tx = db.begin_write().unwrap();
    tx.open_table(T).unwrap().insert(1, 2).unwrap();
    tx.commit().unwrap();
    drop(db);
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);
}

#[test]
fn read_only_on_missing_path_is_io_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.redb");
    let result = SealedBackend::read_only(&path, Options::default());
    assert!(
        matches!(&result, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound),
        "{result:?}"
    );
    assert!(!path.exists());
}

#[test]
fn writable_on_sealed_file_with_reader_open_is_busy() {
    let dir = tempfile::tempdir().unwrap();
    let path = sealed_db(dir.path());
    let before = fs::read(&path).unwrap();
    let (reader, _report) = SealedBackend::read_only(&path, Options::default()).unwrap();
    let result = SealedBackend::writable(&path, Options::default());
    assert!(matches!(result, Err(Error::Busy)), "{result:?}");
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    drop(reader);
}

#[test]
fn writable_wait_proceeds_after_reader_closes() {
    let dir = tempfile::tempdir().unwrap();
    let path = sealed_db(dir.path());
    let sealed_len = fs::metadata(&path).unwrap().len();
    let (reader, _report) = SealedBackend::read_only(&path, Options::default()).unwrap();
    let start = Instant::now();
    let holder = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        drop(reader);
    });
    let result = SealedBackend::writable(&path, options(Verify::Skip, Busy::Wait));
    assert!(result.is_ok(), "{result:?}");
    assert!(start.elapsed() >= Duration::from_millis(150));
    holder.join().unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), sealed_len - LUE_V1_LEN);
}

fn seal_on_close() -> Options {
    let mut options = Options::default();
    options.seal_on_close = true;
    options
}

/// Opens the file at `path` for writing through a `SealedBackend` in `mode`.
fn open_writable(path: &Path, options: Options, mode: ConcurrencyMode) -> (Database, CloseReport) {
    let (backend, report) = SealedBackend::writable(path, options).unwrap();
    let db = Builder::new()
        .set_concurrency_mode(mode)
        .create_with_backend(backend)
        .unwrap();
    (db, report)
}

/// Adds `count` rows after the first `from`.
fn add_rows(db: &Database, from: u64, count: u64) {
    let tx = db.begin_write().unwrap();
    {
        let mut t = tx.open_table(T).unwrap();
        for i in from..from + count {
            t.insert(i, i * 2).unwrap();
        }
    }
    tx.commit().unwrap();
}

/// The digest in a sealed file's trailer.
fn trailer_digest(path: &Path) -> Vec<u8> {
    let bytes = fs::read(path).unwrap();
    let lue = &bytes[bytes.len() - LUE_V1_LEN as usize..];
    lue[16..48].to_vec()
}

#[test]
fn report_is_still_open_before_close() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_db(dir.path());
    let (db, report) = open_writable(&path, seal_on_close(), ConcurrencyMode::ExclusiveWriter);
    assert_eq!(report.outcome(), CloseOutcome::StillOpen);
    assert!(report.coordinated());
    drop(db);
}

#[test]
fn seal_on_close_seals_new_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new.redb");
    let (db, report) = open_writable(&path, seal_on_close(), ConcurrencyMode::ExclusiveWriter);
    add_rows(&db, 0, ROWS);
    db.close().unwrap();
    assert_eq!(report.outcome(), CloseOutcome::Sealed);
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    assert_eq!(rows_ro(&path), ROWS);
}

#[test]
fn without_seal_on_close_unsealed_stays_unsealed() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_db(dir.path());
    let (db, report) = open_writable(&path, Options::default(), ConcurrencyMode::ExclusiveWriter);
    add_rows(&db, ROWS, 10);
    db.close().unwrap();
    assert_eq!(report.outcome(), CloseOutcome::NotRequested);
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);
}

#[test]
fn sealed_file_opened_for_writing_without_changes_is_resealed() {
    let dir = tempfile::tempdir().unwrap();
    let path = sealed_db(dir.path());
    let (db, report) = open_writable(&path, Options::default(), ConcurrencyMode::ExclusiveWriter);
    drop(db);
    assert_eq!(report.outcome(), CloseOutcome::Sealed);
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
}

#[test]
fn reopen_for_writing_reseals_with_new_digest() {
    let dir = tempfile::tempdir().unwrap();
    let path = sealed_db(dir.path());
    let before = trailer_digest(&path);
    let (db, report) = open_writable(&path, Options::default(), ConcurrencyMode::ExclusiveWriter);
    add_rows(&db, ROWS, 10);
    db.close().unwrap();
    assert_eq!(report.outcome(), CloseOutcome::Sealed);
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    assert_ne!(trailer_digest(&path), before);
    assert_eq!(rows_ro(&path), ROWS + 10);
}

#[test]
fn drop_without_close_fills_report() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_db(dir.path());
    let (db, report) = open_writable(&path, Options::default(), ConcurrencyMode::ExclusiveWriter);
    drop(db);
    assert_ne!(report.outcome(), CloseOutcome::StillOpen);
    assert_eq!(report.outcome(), CloseOutcome::NotRequested);
}

#[test]
fn read_only_close_is_not_requested() {
    let dir = tempfile::tempdir().unwrap();
    let path = sealed_db(dir.path());
    let before = fs::read(&path).unwrap();
    let (backend, report) = SealedBackend::read_only(&path, Options::default()).unwrap();
    let db = Builder::new().open_read_only_with_backend(backend).unwrap();
    db.close().unwrap();
    assert_eq!(report.outcome(), CloseOutcome::NotRequested);
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn repaired_database_is_sealed_on_clean_close() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_db(dir.path());
    let mut bytes = fs::read(&path).unwrap();
    bytes[9] |= 0x02;
    fs::write(&path, bytes).unwrap();
    // redb repairs the database while opening it
    let (db, report) = open_writable(&path, seal_on_close(), ConcurrencyMode::ExclusiveWriter);
    db.close().unwrap();
    assert_eq!(report.outcome(), CloseOutcome::Sealed);
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    assert_eq!(rows_ro(&path), ROWS);
}

#[test]
fn seal_on_close_skipped_while_reader_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_db(dir.path());
    let (writer, writer_report) =
        open_writable(&path, seal_on_close(), ConcurrencyMode::SingleWriter);
    let (backend, reader_report) = SealedBackend::read_only(&path, Options::default()).unwrap();
    let reader = Builder::new()
        .set_concurrency_mode(ConcurrencyMode::SingleWriter)
        .open_read_only_with_backend(backend)
        .unwrap();
    writer.close().unwrap();
    assert_eq!(
        writer_report.outcome(),
        CloseOutcome::SkippedOtherHandlesOpen
    );
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);
    reader.close().unwrap();
    assert_eq!(reader_report.outcome(), CloseOutcome::NotRequested);
}

#[test]
fn failed_redb_open_restores_seal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("zeros");
    fs::write(&path, vec![0u8; 8192]).unwrap();
    redblue::seal(&path).unwrap();
    let before = fs::read(&path).unwrap();
    let (backend, report) = SealedBackend::writable(&path, Options::default()).unwrap();
    assert!(Builder::new().create_with_backend(backend).is_err());
    assert_eq!(report.outcome(), CloseOutcome::Sealed);
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn seal_on_close_leaves_non_redb_file_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    let content = b"forty bytes of plain text, not redb!!!!\n";
    assert_eq!(content.len(), 40);
    fs::write(&path, content).unwrap();
    let (backend, report) = SealedBackend::writable(&path, seal_on_close()).unwrap();
    assert!(Builder::new().create_with_backend(backend).is_err());
    assert_eq!(report.outcome(), CloseOutcome::NotRequested);
    assert_eq!(fs::read(&path).unwrap(), content);
}

#[test]
fn dropped_writable_backend_restores_seal() {
    let dir = tempfile::tempdir().unwrap();
    let path = sealed_db(dir.path());
    let before = fs::read(&path).unwrap();
    let (backend, report) = SealedBackend::writable(&path, Options::default()).unwrap();
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);
    drop(backend);
    assert_eq!(report.outcome(), CloseOutcome::Sealed);
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn dropped_read_only_backend_reports_not_requested() {
    let dir = tempfile::tempdir().unwrap();
    let path = sealed_db(dir.path());
    let before = fs::read(&path).unwrap();
    let (backend, report) = SealedBackend::read_only(&path, Options::default()).unwrap();
    drop(backend);
    assert_eq!(report.outcome(), CloseOutcome::NotRequested);
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn two_multi_writer_writers_on_sealed_file_do_not_deadlock() {
    let dir = tempfile::tempdir().unwrap();
    let path = sealed_db(dir.path());
    let (done, finished) = mpsc::channel();
    let worker = thread::spawn(move || {
        let (a, a_report) = open_writable(&path, Options::default(), ConcurrencyMode::MultiWriter);
        let (b, b_report) = open_writable(&path, Options::default(), ConcurrencyMode::MultiWriter);
        a.close().unwrap();
        let a_outcome = a_report.outcome();
        b.close().unwrap();
        let status = redblue::verify(&path).unwrap();
        done.send((a_outcome, b_report.outcome(), status)).unwrap();
    });
    let (a_outcome, b_outcome, status) = finished
        .recv_timeout(Duration::from_secs(10))
        .expect("two MultiWriter writers did not finish within 10 s");
    worker.join().unwrap();
    assert_eq!(a_outcome, CloseOutcome::SkippedOtherHandlesOpen);
    assert_eq!(b_outcome, CloseOutcome::NotRequested);
    assert_eq!(status, Status::NotSealed);
}

#[test]
fn seal_closed_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_db(dir.path());
    redblue_redb::seal(&path).unwrap();
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    assert_eq!(rows_ro(&path), ROWS);
}

#[test]
fn seal_refuses_needs_repair() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_db(dir.path());
    let mut bytes = fs::read(&path).unwrap();
    bytes[9] |= 0x02;
    fs::write(&path, &bytes).unwrap();
    let result = redblue_redb::seal(&path);
    assert!(matches!(result, Err(Error::NeedsRepair)), "{result:?}");
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn seal_refuses_non_redb() {
    let dir = tempfile::tempdir().unwrap();
    for (name, content) in [("text", &b"not a redb database"[..]), ("short", b"redb")] {
        let path = dir.path().join(name);
        fs::write(&path, content).unwrap();
        let result = redblue_redb::seal(&path);
        assert!(matches!(result, Err(Error::NotRedb)), "{name}: {result:?}");
        assert_eq!(fs::read(&path).unwrap(), content, "{name}");
    }
}

#[test]
fn seal_refuses_while_reader_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_db(dir.path());
    let before = fs::read(&path).unwrap();
    let (reader, _report) = SealedBackend::read_only(&path, Options::default()).unwrap();
    let result = redblue_redb::seal(&path);
    assert!(matches!(result, Err(Error::Busy)), "{result:?}");
    assert_eq!(fs::read(&path).unwrap(), before);
    drop(reader);
    redblue_redb::seal(&path).unwrap();
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
}

#[test]
fn seal_twice_is_already_sealed() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_db(dir.path());
    redblue_redb::seal(&path).unwrap();
    let before = fs::read(&path).unwrap();
    let result = redblue_redb::seal(&path);
    assert!(matches!(result, Err(Error::AlreadySealed)), "{result:?}");
    assert_eq!(fs::read(&path).unwrap(), before);
}
