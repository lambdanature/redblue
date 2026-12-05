//! The shim VFS with no seal involved: registration, and that SQLite works through it exactly
//! as through the default VFS.

use redblue_sqlite::{Error, Options, Verify, register_as};
use rusqlite::{Connection, OpenFlags};

const VFS: &str = "rb-pass";
const ROWS: i64 = 1000;

fn open(path: &str) -> Connection {
    register_as(VFS, Options::default()).unwrap();
    Connection::open_with_flags_and_vfs(path, OpenFlags::default(), VFS).unwrap()
}

fn count(conn: &Connection) -> i64 {
    conn.query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap()
}

fn integrity(conn: &Connection) -> String {
    conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap()
}

/// Creates table `t` and fills it with `ROWS` rows.
fn fill(conn: &mut Connection) {
    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)", [])
        .unwrap();
    let tx = conn.transaction().unwrap();
    for i in 0..ROWS {
        tx.execute("INSERT INTO t (v) VALUES (?1)", [format!("row {i}")])
            .unwrap();
    }
    tx.commit().unwrap();
}

#[test]
fn unsealed_db_works_through_vfs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let mut conn = open(path.to_str().unwrap());
    fill(&mut conn);
    assert_eq!(count(&conn), ROWS);
    assert_eq!(integrity(&conn), "ok");
    drop(conn);

    let conn = Connection::open(&path).unwrap();
    assert_eq!(count(&conn), ROWS);
    assert_eq!(integrity(&conn), "ok");
}

#[test]
fn memory_and_temp_dbs_work() {
    for path in [":memory:", ""] {
        let mut conn = open(path);
        // A one-page cache makes the temporary database spill to its file
        conn.execute_batch("PRAGMA cache_size = 1").unwrap();
        fill(&mut conn);
        assert_eq!(count(&conn), ROWS, "{path:?}");
        assert_eq!(integrity(&conn), "ok", "{path:?}");
    }
}

#[test]
fn register_twice_same_options_is_ok() {
    let mut options = Options::default();
    options.seal_on_close = true;
    register_as("rb-twice-same", options.clone()).unwrap();
    register_as("rb-twice-same", options).unwrap();
}

#[test]
fn register_twice_different_options_errs() {
    register_as("rb-twice-different", Options::default()).unwrap();
    let mut options = Options::default();
    options.verify = Verify::Require;
    assert!(matches!(
        register_as("rb-twice-different", options),
        Err(Error::AlreadyRegistered)
    ));
}

#[test]
fn name_of_another_vfs_is_taken() {
    // Register a VFS so the default one is surely set up, then try SQLite's own name for it
    register_as("rb-other", Options::default()).unwrap();
    let default = if cfg!(windows) { "win32" } else { "unix" };
    assert!(matches!(
        register_as(default, Options::default()),
        Err(Error::AlreadyRegistered)
    ));
}

#[test]
fn name_with_nul_is_invalid() {
    assert!(matches!(
        register_as("rb\0pass", Options::default()),
        Err(Error::InvalidName)
    ));
    assert!(matches!(
        register_as("", Options::default()),
        Err(Error::InvalidName)
    ));
}

#[test]
fn other_journal_modes_pass_through() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let mut conn = open(path.to_str().unwrap());
    fill(&mut conn);
    for mode in ["truncate", "persist", "memory", "delete"] {
        let set: String = conn
            .query_row(&format!("PRAGMA journal_mode = {mode}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(set, mode);
        conn.execute("INSERT INTO t (v) VALUES (?1)", [mode])
            .unwrap();
    }
    assert_eq!(count(&conn), ROWS + 4);
    // A pragma SQLite answers itself, as through the default VFS
    let page_size: i64 = conn
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .unwrap();
    assert!(page_size > 0);
}
