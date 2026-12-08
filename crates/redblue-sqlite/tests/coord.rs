//! Sealing on close with other connections about: in this process the last close seals, and
//! a connection in another process keeps the file unsealed.

use redblue::Status;
use redblue_sqlite::{CloseOutcome, Options, close_outcome, register_as};
use rusqlite::{Connection, OpenFlags};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const ROWS: i64 = 100;

/// Set in a child process to the database it opens.
const CHILD_ENV: &str = "REDBLUE_SQLITE_COORD_CHILD";
/// What a child that holds the database open prints once it has.
const READY: &str = "child: database open";

fn coord_vfs() -> &'static str {
    register_as("rb-coord", Options::default()).unwrap();
    "rb-coord"
}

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
    open_with(path, coord_vfs())
}

fn insert(conn: &Connection, v: &str) {
    conn.execute("INSERT INTO t (v) VALUES (?1)", [v]).unwrap();
}

fn make_sealed_db(dir: &Path) -> PathBuf {
    let path = dir.join("db.sqlite");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)")
        .unwrap();
    for i in 0..ROWS {
        insert(&conn, &format!("row {i}"));
    }
    drop(conn);
    redblue::seal(&path).unwrap();
    path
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

#[test]
fn second_connection_delays_seal_until_last_close() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let a = open(&path);
    let b = open(&path);
    insert(&a, "from a");
    drop(a);
    assert_eq!(close_outcome(&path), Some(CloseOutcome::StillOpen));
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);
    drop(b);
    assert_eq!(close_outcome(&path), Some(CloseOutcome::Sealed));
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
}

/// The child of `other_process_keeps_file_unsealed`: opens the database through the VFS and
/// keeps it open until its stdin closes. Does nothing unless run as a child.
#[test]
fn holding_child() {
    let Some(path) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let conn = open(Path::new(&path));
    println!("{READY}");
    std::io::stdout().flush().unwrap();
    let mut rest = String::new();
    while std::io::stdin().read_line(&mut rest).unwrap() > 0 {}
    drop(conn);
}

#[test]
fn other_process_keeps_file_unsealed() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let mut holder = Reaped(
        child("holding_child", &path)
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

    let conn = open(&path);
    insert(&conn, "while the child has it open");
    drop(conn);
    assert_eq!(
        close_outcome(&path),
        Some(CloseOutcome::SkippedOtherHandlesOpen)
    );
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);

    drop(holder.0.stdin.take());
    assert!(holder.0.wait().unwrap().success());

    // No connection in this process removed a seal since, so nothing asks for one
    drop(open(&path));
    assert_eq!(close_outcome(&path), Some(CloseOutcome::NotRequested));
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);

    drop(open_with(&path, soc_vfs()));
    assert_eq!(close_outcome(&path), Some(CloseOutcome::Sealed));
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
}

/// The child of `closing_a_connection_keeps_sqlite_locks`: stock SQLite must find the database
/// locked. Does nothing unless run as a child.
#[cfg(unix)]
#[test]
fn stock_writer_child() {
    let Some(path) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let conn = Connection::open(Path::new(&path)).unwrap();
    conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    let err = conn.execute_batch("BEGIN IMMEDIATE").unwrap_err();
    assert_eq!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy)
    );
}

#[cfg(unix)]
#[test]
fn closing_a_connection_keeps_sqlite_locks() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_db(dir.path());
    let a = open(&path);
    a.execute_batch("BEGIN IMMEDIATE").unwrap();
    drop(open(&path));
    let out = child("stock_writer_child", &path).output().unwrap();
    assert!(
        out.status.success(),
        "stock SQLite got the write lock: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    a.execute_batch("COMMIT").unwrap();
}
