//! Read-only connections to sealed WAL files open immutable: SQLite reads the main file with no
//! locks, `-wal` or `-shm`, and read-write connections wait until they close (ADR-005
//! section 3). An immutable connection reports journal mode `delete`; a normal WAL reader
//! reports `wal`.

use redblue::Status;
use redblue_sqlite::{CloseOutcome, Options, Verify, close_outcome, register_as};
use rusqlite::{Connection, ErrorCode, OpenFlags};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const ROWS: i64 = 100;

/// Set in a child process to the database it opens.
const CHILD_ENV: &str = "REDBLUE_SQLITE_IMMUTABLE_CHILD";
/// What a child that holds an immutable reader open prints once it has.
const READY: &str = "child: immutable reader open";

/// The default options: verify if sealed, `seal_on_close` off.
fn vfs() -> &'static str {
    register_as("rb-immutable", Options::default()).unwrap();
    "rb-immutable"
}

/// A VFS that opens sealed files without verifying them.
fn skip_vfs() -> &'static str {
    let mut options = Options::default();
    options.verify = Verify::Skip;
    register_as("rb-immutable-skip", options).unwrap();
    "rb-immutable-skip"
}

fn open_rw_with(path: &Path, vfs: &str) -> rusqlite::Result<Connection> {
    Connection::open_with_flags_and_vfs(path, OpenFlags::default(), vfs)
}

fn open_rw(path: &Path) -> rusqlite::Result<Connection> {
    open_rw_with(path, vfs())
}

fn open_ro_with(path: &Path, vfs: &str) -> rusqlite::Result<Connection> {
    Connection::open_with_flags_and_vfs(path, OpenFlags::SQLITE_OPEN_READ_ONLY, vfs)
}

fn open_ro(path: &Path) -> Connection {
    open_ro_with(path, vfs()).unwrap()
}

fn count(conn: &Connection) -> i64 {
    conn.query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap()
}

fn journal_mode(conn: &Connection) -> String {
    conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap()
}

fn insert(conn: &Connection, v: &str) {
    conn.execute("INSERT INTO t (v) VALUES (?1)", [v]).unwrap();
}

/// A sealed database with `ROWS` rows in table `t`, made with stock SQLite in journal mode
/// `mode` and closed cleanly.
fn make_sealed_db(dir: &Path, mode: &str) -> PathBuf {
    let path = dir.join("db.sqlite");
    let mut conn = Connection::open(&path).unwrap();
    let set: String = conn
        .query_row(&format!("PRAGMA journal_mode = {mode}"), [], |r| r.get(0))
        .unwrap();
    assert_eq!(set, mode.to_lowercase());
    conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)")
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

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn assert_busy(result: rusqlite::Result<Connection>) {
    let err = result.expect_err("the read-write open succeeded");
    assert_eq!(
        err.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy),
        "{err}"
    );
}

/// A child process that is killed if the test ends before it exits on its own, so a failed
/// assert never leaves it holding the database.
struct Reaped(std::process::Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs this test binary's test `name` as a child with `CHILD_ENV` set to `path`.
fn child(name: &str, path: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, path);
    command
}

#[cfg(unix)]
#[test]
fn sealed_wal_reads_on_read_only_dir() {
    use std::os::unix::fs::PermissionsExt;
    /// Makes the directory writable again when the test ends, even by a panic, so it can be
    /// removed.
    struct Writable<'a>(&'a Path);
    impl Drop for Writable<'_> {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path(), "WAL");
    let _writable = Writable(dir.path());
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let probe = dir.path().join("probe");
    if std::fs::File::create(&probe).is_ok() {
        std::fs::remove_file(&probe).unwrap();
        println!("skipped: the directory is still writable after chmod 0555 (running as root?)");
        return;
    }

    let conn = open_ro(&path);
    let rows = count(&conn);
    drop(conn);
    let names = names_in(dir.path());
    assert_eq!(rows, ROWS);
    assert_eq!(names, ["db.sqlite"]);
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
}

#[test]
fn immutable_reader_creates_no_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path(), "WAL");
    let conn = open_ro(&path);
    assert_eq!(journal_mode(&conn), "delete");
    assert_eq!(count(&conn), ROWS);
    assert!(!sibling(&path, "-wal").exists());
    assert!(!sibling(&path, "-shm").exists());
    drop(conn);
    assert_eq!(names_in(dir.path()), ["db.sqlite"]);
}

#[test]
fn read_write_open_waits_for_immutable_reader() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path(), "WAL");
    let reader = open_ro(&path);
    assert_eq!(journal_mode(&reader), "delete");
    let start = Instant::now();
    assert_busy(open_rw(&path));
    assert!(start.elapsed() >= Duration::from_secs(4));
    drop(reader);
    // The refused open left nothing registered: the reader's close was the last one
    assert_eq!(close_outcome(&path), Some(CloseOutcome::StillSealed));

    let conn = open_rw(&path).unwrap();
    assert_eq!(count(&conn), ROWS);
}

/// The child of `read_write_open_waits_for_reader_in_other_process`: holds an immutable
/// reader open until its stdin closes. Does nothing unless run as a child.
#[test]
fn immutable_child() {
    let Some(path) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let conn = open_ro(Path::new(&path));
    assert_eq!(journal_mode(&conn), "delete");
    println!("{READY}");
    std::io::stdout().flush().unwrap();
    let mut rest = String::new();
    while std::io::stdin().read_line(&mut rest).unwrap() > 0 {}
    drop(conn);
}

#[test]
fn read_write_open_waits_for_reader_in_other_process() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path(), "WAL");
    let mut holder = Reaped(
        child("immutable_child", &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut lines = BufReader::new(holder.0.stdout.take().unwrap()).lines();
    assert!(
        // libtest prints the test's name on the same line
        lines.any(|line| line.unwrap().ends_with(READY)),
        "the child never opened the database"
    );

    assert_busy(open_rw(&path));

    drop(holder.0.stdin.take());
    assert!(holder.0.wait().unwrap().success());
    let conn = open_rw(&path).unwrap();
    assert_eq!(count(&conn), ROWS);
}

#[test]
fn reader_is_not_immutable_while_writer_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path(), "WAL");
    let writer = open_rw(&path).unwrap();
    let reader = open_ro(&path);
    assert_eq!(journal_mode(&reader), "wal");
    assert_eq!(count(&reader), ROWS);
    drop(reader);
    drop(writer);
}

#[test]
fn rollback_reader_does_not_block_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path(), "DELETE");
    let reader = open_ro(&path);
    assert_eq!(count(&reader), ROWS);
    let start = Instant::now();
    let writer = open_rw(&path).unwrap();
    assert!(start.elapsed() < Duration::from_secs(1));
    drop(writer);
    drop(reader);
}

#[test]
fn stale_wal_reader_is_not_immutable() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path(), "WAL");
    let stock = Connection::open(&path).unwrap();
    insert(&stock, "stock");
    assert!(std::fs::metadata(sibling(&path, "-wal")).unwrap().len() > 0);

    let reader = open_ro(&path);
    assert_eq!(journal_mode(&reader), "wal");
    assert_eq!(count(&reader), ROWS + 1);
    drop(reader);
    drop(stock);
}

#[test]
fn immutable_close_reports_still_sealed() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path(), "WAL");
    let reader = open_ro(&path);
    assert_eq!(journal_mode(&reader), "delete");
    drop(reader);
    assert_eq!(close_outcome(&path), Some(CloseOutcome::StillSealed));
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
}

/// Flips the last byte before the trailer, so the seal no longer matches.
fn corrupt(path: &Path) {
    let mut bytes = std::fs::read(path).unwrap();
    let last = bytes.len() - 64 - 1;
    bytes[last] ^= 0xff;
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn failed_opens_leave_no_role_behind() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path(), "WAL");
    corrupt(&path);

    // Refused after taking the immutable role: a read-write open still gets in at once
    let err = open_ro_with(&path, vfs()).unwrap_err();
    assert_eq!(err.sqlite_error_code(), Some(ErrorCode::DatabaseCorrupt));
    let start = Instant::now();
    drop(open_rw_with(&path, skip_vfs()).unwrap());
    assert!(start.elapsed() < Duration::from_secs(1));

    // Refused after taking the writer role: a reader still opens immutable
    let err = open_rw(&path).unwrap_err();
    assert_eq!(err.sqlite_error_code(), Some(ErrorCode::DatabaseCorrupt));
    let reader = open_ro_with(&path, skip_vfs()).unwrap();
    assert_eq!(journal_mode(&reader), "delete");
}
