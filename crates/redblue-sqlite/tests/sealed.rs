//! Sealed main database files through the VFS: the trailer is hidden from SQLite, checked on
//! open, and removed before the first write.

use redblue::Status;
use redblue_sqlite::{Options, Verify, register_as};
use rusqlite::{Connection, ErrorCode, OpenFlags};
use std::path::{Path, PathBuf};

const ROWS: i64 = 1000;
const PAGE_SIZE: u64 = 4096;

/// Registers `name` with `verify` and returns it.
fn vfs(name: &'static str, verify: Verify) -> &'static str {
    let mut options = Options::default();
    options.verify = verify;
    register_as(name, options).unwrap();
    name
}

fn sealed_vfs() -> &'static str {
    vfs("rb-sealed", Verify::IfSealed)
}

fn open_with(path: &Path, vfs: &str) -> rusqlite::Result<Connection> {
    Connection::open_with_flags_and_vfs(path, OpenFlags::default(), vfs)
}

fn open(path: &Path) -> Connection {
    open_with(path, sealed_vfs()).unwrap()
}

fn count(conn: &Connection) -> i64 {
    conn.query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap()
}

fn integrity(conn: &Connection) -> String {
    conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap()
}

/// A database with `ROWS` rows in table `t`, made with stock SQLite and closed cleanly.
fn make_db(dir: &Path) -> PathBuf {
    let path = dir.join("db.sqlite");
    let mut conn = Connection::open(&path).unwrap();
    conn.execute_batch(&format!(
        "PRAGMA page_size = {PAGE_SIZE}; CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)"
    ))
    .unwrap();
    let tx = conn.transaction().unwrap();
    for i in 0..ROWS {
        tx.execute("INSERT INTO t (v) VALUES (?1)", [format!("row {i}")])
            .unwrap();
    }
    tx.commit().unwrap();
    drop(conn);
    path
}

/// `make_db`, then sealed.
fn make_sealed_db(dir: &Path) -> PathBuf {
    let path = make_db(dir);
    redblue::seal(&path).unwrap();
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    path
}

fn flip_byte(path: &Path, offset: u64) {
    let mut bytes = std::fs::read(path).unwrap();
    let offset = usize::try_from(offset).unwrap();
    bytes[offset] ^= 0xff;
    std::fs::write(path, bytes).unwrap();
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

fn error_code(result: rusqlite::Result<Connection>) -> ErrorCode {
    match result {
        Err(err) => err.sqlite_error_code().expect("a SQLite error"),
        Ok(_) => panic!("the open succeeded"),
    }
}

#[test]
fn sealed_db_reads_through_vfs() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let conn = open(&path);
    assert_eq!(count(&conn), ROWS);
    assert_eq!(integrity(&conn), "ok");
    drop(conn);
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
}

#[test]
fn sealed_db_read_only_uri_works() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let uri = format!("file:{}?mode=ro", path.to_str().unwrap());
    let conn = Connection::open_with_flags_and_vfs(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        sealed_vfs(),
    )
    .unwrap();
    assert_eq!(count(&conn), ROWS);
    assert_eq!(integrity(&conn), "ok");
    drop(conn);
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
}

#[test]
fn corrupt_sealed_db_refuses_to_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    flip_byte(&path, PAGE_SIZE + 100);
    assert_eq!(redblue::verify(&path).unwrap(), Status::Corrupt);
    let code = error_code(open_with(&path, sealed_vfs()));
    assert_eq!(code, ErrorCode::DatabaseCorrupt);
}

#[test]
fn verify_skip_opens_corrupt_sealed_db() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    // The last byte of the content: SQLite does not read it for a count
    flip_byte(&path, file_len(&path) - 64 - 1);
    assert_eq!(redblue::verify(&path).unwrap(), Status::Corrupt);
    let conn = open_with(&path, vfs("rb-skip", Verify::Skip)).unwrap();
    assert_eq!(count(&conn), ROWS);
}

#[test]
fn require_refuses_unsealed_db() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_db(dir.path());
    let code = error_code(open_with(&path, vfs("rb-req", Verify::Require)));
    assert_eq!(code, ErrorCode::CannotOpen);
}

#[test]
fn require_opens_sealed_db() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let conn = open_with(&path, vfs("rb-req", Verify::Require)).unwrap();
    assert_eq!(count(&conn), ROWS);
}

#[test]
fn damaged_seal_refuses_to_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    flip_byte(&path, file_len(&path) - 1);
    assert_eq!(redblue::verify(&path).unwrap(), Status::DamagedSeal);
    for vfs in [
        sealed_vfs(),
        vfs("rb-skip", Verify::Skip),
        vfs("rb-req", Verify::Require),
    ] {
        let code = error_code(open_with(&path, vfs));
        assert_eq!(code, ErrorCode::DatabaseCorrupt, "{vfs}");
    }
}

#[test]
fn first_write_removes_trailer() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let conn = open(&path);
    conn.execute("INSERT INTO t (v) VALUES ('new')", [])
        .unwrap();
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);
    assert_eq!(file_len(&path) % PAGE_SIZE, 0);
    assert_eq!(count(&conn), ROWS + 1);
    assert_eq!(integrity(&conn), "ok");
    drop(conn);

    let conn = Connection::open(&path).unwrap();
    assert_eq!(count(&conn), ROWS + 1);
    assert_eq!(integrity(&conn), "ok");
}

#[test]
fn idle_connection_sees_write_after_trailer_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let a = open(&path);
    assert_eq!(count(&a), ROWS);

    let mut b = open(&path);
    let tx = b.transaction().unwrap();
    for i in 0..500 {
        tx.execute("INSERT INTO t (v) VALUES (?1)", [format!("b {i}")])
            .unwrap();
    }
    tx.commit().unwrap();
    drop(b);

    assert_eq!(count(&a), ROWS + 500);
    assert_eq!(integrity(&a), "ok");
}

/// Sets SQLite's chunk size on the main file of `conn`.
fn set_chunk_size(conn: &Connection, bytes: std::ffi::c_int) {
    let mut bytes = bytes;
    // SAFETY: a valid connection handle, a NUL-terminated schema name and an int argument, as
    // SQLITE_FCNTL_CHUNK_SIZE expects
    let rc = unsafe {
        rusqlite::ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            rusqlite::ffi::SQLITE_FCNTL_CHUNK_SIZE,
            (&raw mut bytes).cast(),
        )
    };
    assert_eq!(rc, rusqlite::ffi::SQLITE_OK);
}

#[test]
fn chunk_size_growth_removes_and_restores_seal() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let conn = open(&path);
    set_chunk_size(&conn, 1 << 20);
    let tx = conn.unchecked_transaction().unwrap();
    for i in 0..2000 {
        tx.execute("INSERT INTO t (v) VALUES (?1)", [format!("more {i}")])
            .unwrap();
    }
    tx.commit().unwrap();
    assert_eq!(count(&conn), ROWS + 2000);
    drop(conn);
    assert_eq!(
        redblue_sqlite::close_outcome(&path),
        Some(redblue_sqlite::CloseOutcome::Sealed)
    );
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    let conn = open(&path);
    assert_eq!(count(&conn), ROWS + 2000);
    assert_eq!(integrity(&conn), "ok");
}
