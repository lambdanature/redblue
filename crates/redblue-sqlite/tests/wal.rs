//! WAL mode through the shim: switching to it works, and the seal comes off before the first
//! write to the `-wal` file, while a connection that only reads leaves it on (ADR-005
//! sections 1 and 2).

use redblue::Status;
use redblue_sqlite::{CloseOutcome, Options, Verify, close_outcome, register_as};
use rusqlite::{Connection, ErrorCode, OpenFlags};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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

/// A VFS that refuses a file that is not sealed.
fn require_vfs() -> &'static str {
    let mut options = Options::default();
    options.verify = Verify::Require;
    register_as("rb-wal-require", options).unwrap();
    "rb-wal-require"
}

fn open_require(path: &Path) -> rusqlite::Result<Connection> {
    Connection::open_with_flags_and_vfs(path, OpenFlags::default(), require_vfs())
}

/// A sealed WAL database with a stock connection that inserted one row and stays open, so the
/// `-wal` file holds that row and the main file still ends in a stale trailer.
fn stale_seal_db(dir: &Path) -> (PathBuf, Connection) {
    let path = make_sealed_wal_db(dir);
    let stock = Connection::open(&path).unwrap();
    insert(&stock, "stock");
    assert!(std::fs::metadata(sibling(&path, "-wal")).unwrap().len() > 0);
    (path, stock)
}

#[test]
fn stale_seal_is_refused_when_required() {
    let dir = tempfile::tempdir().unwrap();
    let (path, stock) = stale_seal_db(dir.path());
    let err = open_require(&path).unwrap_err();
    assert_eq!(
        err.sqlite_error_code(),
        Some(ErrorCode::CannotOpen),
        "{err}"
    );
    drop(stock);
}

#[test]
fn stale_seal_opens_when_if_sealed() {
    let dir = tempfile::tempdir().unwrap();
    let (path, stock) = stale_seal_db(dir.path());
    let conn = open(&path);
    assert_eq!(count(&conn), ROWS + 1);
    // A checkpoint writes the main file while the trailer is still there
    conn.query_row("PRAGMA wal_checkpoint", [], |_| Ok(()))
        .unwrap();
    assert_eq!(integrity(&conn), "ok");
    drop(conn);
    drop(stock);
    assert_eq!(stock_count(&path), ROWS + 1);
}

#[test]
fn empty_wal_does_not_make_seal_stale() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_wal_db(dir.path());
    let stock = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(count(&stock), ROWS);
    drop(stock);
    assert_eq!(std::fs::metadata(sibling(&path, "-wal")).unwrap().len(), 0);
    let conn = open_require(&path).unwrap();
    assert_eq!(count(&conn), ROWS);
}

/// Set in a child process to the database it opens.
const CHILD_ENV: &str = "REDBLUE_SQLITE_WAL_CHILD";
/// What the holding child prints once it has written.
const READY: &str = "child: wrote";

/// `seal_on_close` on.
fn soc_vfs() -> &'static str {
    let mut options = Options::default();
    options.seal_on_close = true;
    register_as("rb-wal-soc", options).unwrap();
    "rb-wal-soc"
}

/// Runs this test binary's test `name` as a child with `CHILD_ENV` set to `path`.
fn child(name: &str, path: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, path);
    command
}

/// The child of `wal_left_by_other_process_reports_other_handles`: writes through a
/// read-write VFS connection, so the `-wal` file is non-empty, and keeps it open until its
/// stdin closes. Does nothing unless run as a child.
#[test]
fn wal_holding_child() {
    let Some(path) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let conn = open(Path::new(&path));
    insert(&conn, "from the child");
    println!("{READY}");
    std::io::stdout().flush().unwrap();
    let mut rest = String::new();
    while std::io::stdin().read_line(&mut rest).unwrap() > 0 {}
    drop(conn);
}

#[test]
fn wal_left_by_other_process_reports_other_handles() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_wal_db(dir.path());
    let mut holder = child("wal_holding_child", &path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(holder.stdout.take().unwrap()).lines();
    assert!(
        // libtest prints the test's name on the same line
        lines.any(|line| line.unwrap().ends_with(READY)),
        "the child never wrote"
    );
    assert!(std::fs::metadata(sibling(&path, "-wal")).unwrap().len() > 0);

    let conn = Connection::open_with_flags_and_vfs(&path, OpenFlags::default(), soc_vfs()).unwrap();
    insert(&conn, "from the parent");
    drop(conn);
    assert_eq!(
        close_outcome(&path),
        Some(CloseOutcome::SkippedOtherHandlesOpen)
    );
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);

    drop(holder.stdin.take());
    assert!(holder.wait().unwrap().success());
}

/// The child of `crash_in_wal_mode_then_clean_close_reseals`: writes in WAL mode and exits
/// without closing. Does nothing unless run as a child.
#[test]
fn wal_crash_child() {
    let Some(path) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let conn = open(Path::new(&path));
    insert(&conn, "from the crashed child");
    std::process::exit(0);
}

#[test]
fn crash_in_wal_mode_then_clean_close_reseals() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_wal_db(dir.path());
    let out = child("wal_crash_child", &path).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(std::fs::metadata(sibling(&path, "-wal")).unwrap().len() > 0);

    // No connection in this process removes a seal, so `seal_on_close` asks for the reseal
    let conn = Connection::open_with_flags_and_vfs(&path, OpenFlags::default(), soc_vfs()).unwrap();
    assert_eq!(count(&conn), ROWS + 1);
    drop(conn);
    assert_eq!(close_outcome(&path), Some(CloseOutcome::Sealed));
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    assert!(!sibling(&path, "-wal").exists());
}
