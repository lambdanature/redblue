//! How stock SQLite (without the redblue VFS) treats a sealed file. These pin the behaviour
//! ADR-004's spike found and the redblue-sqlite design relies on; if a SQLite upgrade changes
//! it, they fail.
//!
//! Observed with the SQLite that rusqlite 0.43 bundles:
//! - SQLite trusts the page count in its header and ignores the 64 extra bytes: a sealed
//!   file opens, reads all rows and passes `integrity_check`, and stays sealed.
//! - A small write rewrites pages in place and leaves the old trailer behind: the file then
//!   verifies as corrupt although its data is fine.
//! - A write that adds pages overwrites the trailer, and `VACUUM` truncates it away: the file
//!   is no longer sealed.

use redblue::Status;
use rusqlite::Connection;
use std::path::{Path, PathBuf};

const ROWS: i64 = 100;

/// A cleanly closed, sealed database with `ROWS` small rows in table `t`.
fn make_sealed_db(dir: &Path) -> PathBuf {
    let path = dir.join("db.sqlite");
    let mut conn = Connection::open(&path).unwrap();
    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)", [])
        .unwrap();
    let tx = conn.transaction().unwrap();
    for i in 0..ROWS {
        tx.execute("INSERT INTO t (v) VALUES (?1)", [format!("row {i}")])
            .unwrap();
    }
    tx.commit().unwrap();
    drop(conn);
    redblue::seal(&path).unwrap();
    path
}

fn count(conn: &Connection) -> i64 {
    conn.query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap()
}

fn len(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

#[test]
fn stock_reads_sealed_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let before = std::fs::read(&path).unwrap();
    let conn = Connection::open(&path).unwrap();
    assert_eq!(count(&conn), ROWS);
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(check, "ok");
    drop(conn);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
}

#[test]
fn stock_small_write_leaves_stale_seal() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let sealed_len = len(&path);
    let conn = Connection::open(&path).unwrap();
    conn.execute("INSERT INTO t (v) VALUES ('one more')", [])
        .unwrap();
    assert_eq!(count(&conn), ROWS + 1);
    drop(conn);
    assert_eq!(len(&path), sealed_len);
    assert_eq!(redblue::verify(&path).unwrap(), Status::Corrupt);
}

#[test]
fn stock_growth_overwrites_trailer() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let sealed_len = len(&path);
    let conn = Connection::open(&path).unwrap();
    // Each blob needs pages of its own
    for _ in 0..4 {
        conn.execute("INSERT INTO t (v) VALUES (zeroblob(8192))", [])
            .unwrap();
    }
    drop(conn);
    assert!(len(&path) > sealed_len);
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);
}

#[test]
fn stock_vacuum_drops_trailer() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let sealed_len = len(&path);
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("VACUUM").unwrap();
    assert_eq!(count(&conn), ROWS);
    drop(conn);
    assert_eq!(len(&path), sealed_len - redblue::LUE_V1_LEN);
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);
}
