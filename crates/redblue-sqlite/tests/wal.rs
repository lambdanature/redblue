//! WAL mode through the shim: switching to it works, and the seal comes off before the first
//! write to the `-wal` file, while a connection that only reads leaves it on (ADR-005
//! sections 1 and 2).

use redblue::Status;
use redblue_sqlite::{CloseOutcome, Options, close_outcome, register_as};
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};

const ROWS: i64 = 1000;

/// The default options: `seal_on_close` off.
fn wal_vfs() -> &'static str {
    register_as("rb-wal", Options::default()).unwrap();
    "rb-wal"
}

fn open(path: &Path) -> Connection {
    Connection::open_with_flags_and_vfs(path, OpenFlags::default(), wal_vfs()).unwrap()
}

fn count(conn: &Connection) -> i64 {
    conn.query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap()
}

fn integrity(conn: &Connection) -> String {
    conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap()
}

fn insert(conn: &Connection, v: &str) {
    conn.execute("INSERT INTO t (v) VALUES (?1)", [v]).unwrap();
}

fn journal_mode(conn: &Connection, mode: &str) -> String {
    conn.query_row(&format!("PRAGMA journal_mode = {mode}"), [], |r| r.get(0))
        .unwrap()
}

/// A database with `ROWS` rows in table `t`, made with stock SQLite in `mode` and closed
/// cleanly.
fn make_db(dir: &Path, mode: &str) -> PathBuf {
    let path = dir.join("db.sqlite");
    let mut conn = Connection::open(&path).unwrap();
    assert_eq!(journal_mode(&conn, mode), mode.to_lowercase());
    conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)")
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

/// A sealed database in WAL mode, with `ROWS` rows in table `t`.
fn make_sealed_wal_db(dir: &Path) -> PathBuf {
    let path = make_db(dir, "WAL");
    redblue::seal(&path).unwrap();
    path
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Bytes 18 and 19 of the database header: 1 and 1 for rollback journal, 2 and 2 for WAL.
fn header_mode(path: &Path) -> (u8, u8) {
    let bytes = std::fs::read(path).unwrap();
    (bytes[18], bytes[19])
}

/// The row count through stock SQLite, after an integrity check.
fn stock_count(path: &Path) -> i64 {
    let conn = Connection::open(path).unwrap();
    assert_eq!(integrity(&conn), "ok");
    count(&conn)
}

#[test]
fn switch_to_wal_works() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_db(dir.path(), "DELETE");
    let conn = open(&path);
    assert_eq!(journal_mode(&conn, "WAL"), "wal");
    insert(&conn, "new");
    drop(conn);

    let conn = open(&path);
    assert_eq!(count(&conn), ROWS + 1);
    assert_eq!(integrity(&conn), "ok");
    drop(conn);
    assert_eq!(header_mode(&path), (2, 2));
}

#[test]
fn first_wal_write_removes_seal() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_wal_db(dir.path());
    let conn = open(&path);
    insert(&conn, "new");
    // The new row is only in the -wal file, and the seal is already gone
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);
    assert!(std::fs::metadata(sibling(&path, "-wal")).unwrap().len() > 0);
    drop(conn);
    assert_eq!(stock_count(&path), ROWS + 1);
}

#[test]
fn read_write_read_only_leaves_seal() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_wal_db(dir.path());
    let conn = open(&path);
    assert_eq!(count(&conn), ROWS);
    drop(conn);
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    assert_eq!(close_outcome(&path), Some(CloseOutcome::StillSealed));
}

#[test]
fn wal_write_then_close_reseals() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_wal_db(dir.path());
    let conn = open(&path);
    insert(&conn, "new");
    drop(conn);
    assert_eq!(close_outcome(&path), Some(CloseOutcome::Sealed));
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    assert!(!sibling(&path, "-wal").exists());
    assert_eq!(stock_count(&path), ROWS + 1);
}

#[test]
fn switch_from_wal_to_delete_reseals() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_wal_db(dir.path());
    let conn = open(&path);
    assert_eq!(journal_mode(&conn, "DELETE"), "delete");
    drop(conn);
    assert_eq!(close_outcome(&path), Some(CloseOutcome::Sealed));
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    assert_eq!(header_mode(&path), (1, 1));
    assert_eq!(stock_count(&path), ROWS);
}
