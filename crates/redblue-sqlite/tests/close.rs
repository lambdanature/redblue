//! Sealing on close: the last connection to close a database reseals it when a seal was
//! removed (or `seal_on_close` is on), the close was clean and nothing else has it open.

use redblue::Status;
use redblue_sqlite::{CloseOutcome, Options, close_outcome, register_as};
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::process::Command;

const ROWS: i64 = 1000;

/// Set in a child process to the database the crash test's child writes to.
const CRASH_ENV: &str = "REDBLUE_SQLITE_CRASH_CHILD";

/// The default options.
fn close_vfs() -> &'static str {
    register_as("rb-close", Options::default()).unwrap();
    "rb-close"
}

/// `seal_on_close` on.
fn soc_vfs() -> &'static str {
    let mut options = Options::default();
    options.seal_on_close = true;
    register_as("rb-soc", options).unwrap();
    "rb-soc"
}

fn open_with(path: &Path, vfs: &str) -> Connection {
    Connection::open_with_flags_and_vfs(path, OpenFlags::default(), vfs).unwrap()
}

fn open(path: &Path) -> Connection {
    open_with(path, close_vfs())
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

/// A database with `ROWS` rows in table `t`, made with stock SQLite and closed cleanly.
fn make_db(dir: &Path) -> PathBuf {
    let path = dir.join("db.sqlite");
    let mut conn = Connection::open(&path).unwrap();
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

fn make_sealed_db(dir: &Path) -> PathBuf {
    let path = make_db(dir);
    redblue::seal(&path).unwrap();
    path
}

/// The row count through stock SQLite.
fn stock_count(path: &Path) -> i64 {
    let conn = Connection::open(path).unwrap();
    assert_eq!(integrity(&conn), "ok");
    count(&conn)
}

#[test]
fn write_then_close_reseals() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let conn = open(&path);
    insert(&conn, "new");
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);
    drop(conn);
    assert_eq!(close_outcome(&path), Some(CloseOutcome::Sealed));
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    assert_eq!(stock_count(&path), ROWS + 1);
}

#[test]
fn read_only_use_leaves_seal() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let before = std::fs::read(&path).unwrap();
    let conn = open(&path);
    assert_eq!(count(&conn), ROWS);
    drop(conn);
    assert_eq!(close_outcome(&path), Some(CloseOutcome::StillSealed));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn vacuum_then_close_reseals() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let conn = open(&path);
    conn.execute("DELETE FROM t WHERE id % 2 = 0", []).unwrap();
    conn.execute_batch("VACUUM").unwrap();
    assert_eq!(integrity(&conn), "ok");
    drop(conn);
    assert_eq!(close_outcome(&path), Some(CloseOutcome::Sealed));
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    assert_eq!(stock_count(&path), ROWS / 2);
}

#[test]
fn unsealed_db_stays_unsealed() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_db(dir.path());
    let conn = open(&path);
    insert(&conn, "new");
    drop(conn);
    assert_eq!(close_outcome(&path), Some(CloseOutcome::NotRequested));
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);
}

#[test]
fn seal_on_close_seals_new_db() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new.sqlite");
    let conn = open_with(&path, soc_vfs());
    conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)")
        .unwrap();
    insert(&conn, "first");
    drop(conn);
    assert_eq!(close_outcome(&path), Some(CloseOutcome::Sealed));
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    assert_eq!(stock_count(&path), 1);
}

#[test]
fn seal_on_close_leaves_non_sqlite_file_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    let text = b"These are notes, not a database. They go on for a while to fill a page.\n";
    std::fs::write(&path, text.repeat(20)).unwrap();
    let conn = open_with(&path, soc_vfs());
    assert!(
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| r
            .get::<_, i64>(0))
            .is_err()
    );
    drop(conn);
    assert_eq!(close_outcome(&path), Some(CloseOutcome::NotRequested));
    assert_eq!(std::fs::read(&path).unwrap(), text.repeat(20));
}

#[test]
fn other_journal_modes_reseal() {
    for mode in ["TRUNCATE", "PERSIST", "MEMORY", "OFF"] {
        let dir = tempfile::tempdir().unwrap();
        let path = make_sealed_db(dir.path());
        let conn = open(&path);
        let set: String = conn
            .query_row(&format!("PRAGMA journal_mode = {mode}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(set, mode.to_lowercase());
        insert(&conn, "new");
        drop(conn);
        assert_eq!(close_outcome(&path), Some(CloseOutcome::Sealed), "{mode}");
        assert_eq!(redblue::verify(&path).unwrap(), Status::Valid, "{mode}");
        assert_eq!(stock_count(&path), ROWS + 1, "{mode}");
    }
}

/// The first bytes of a hot rollback journal.
const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

#[test]
fn hot_journal_skips_seal() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let conn = open(&path);
    insert(&conn, "new");
    let mut journal = JOURNAL_MAGIC.to_vec();
    journal.resize(512, 0);
    std::fs::write(sibling(&path, "-journal"), journal).unwrap();
    drop(conn);
    assert_eq!(
        close_outcome(&path),
        Some(CloseOutcome::SkippedUncleanShutdown)
    );
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);
}

/// The child of `crash_mid_write_leaves_file_unsealed`: does nothing unless run as one.
#[test]
fn crash_child() {
    let Some(path) = std::env::var_os(CRASH_ENV) else {
        return;
    };
    let conn = open(Path::new(&path));
    // A one-page cache makes SQLite write pages to the file before the commit
    conn.execute_batch("PRAGMA cache_size = 1; BEGIN").unwrap();
    for i in 0..2000 {
        insert(&conn, &format!("crash {i} {}", "x".repeat(100)));
    }
    std::process::exit(0);
}

#[test]
fn crash_mid_write_leaves_file_unsealed() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_child", "--nocapture"])
        .env(CRASH_ENV, &path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);

    let conn = open(&path);
    assert_eq!(count(&conn), ROWS);
    assert_eq!(integrity(&conn), "ok");
}

#[cfg(unix)]
#[test]
fn read_only_file_opens_and_stays_sealed() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
    if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
        return; // running as root: nothing is read-only
    }
    let conn = open(&path);
    assert_eq!(count(&conn), ROWS);
    drop(conn);
    assert_eq!(close_outcome(&path), Some(CloseOutcome::StillSealed));
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
}
