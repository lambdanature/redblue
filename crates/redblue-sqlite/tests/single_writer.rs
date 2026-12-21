//! With `Options::single_writer`, only one process at a time has a file open for writing
//! through the VFS; another process's read-write open is refused at once with
//! `SQLITE_BUSY`, and `open_refusal` says why (DRAFT-36-redblue-sqlite-single-writer).

use redblue_sqlite::{OpenRefusal, Options, open_refusal, register_as};
use rusqlite::{Connection, ErrorCode, OpenFlags};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Set in a child process to the database it opens.
const CHILD_ENV: &str = "REDBLUE_SQLITE_SINGLE_WRITER_CHILD";
/// What a child prints once it holds its read-write connection open.
const READY: &str = "child: writer open";

fn single_vfs() -> &'static str {
    let mut options = Options::default();
    options.single_writer = true;
    register_as("rb-single", options).unwrap();
    "rb-single"
}

fn plain_vfs() -> &'static str {
    register_as("rb-single-plain", Options::default()).unwrap();
    "rb-single-plain"
}

fn open_rw(path: &Path, vfs: &str) -> rusqlite::Result<Connection> {
    Connection::open_with_flags_and_vfs(path, OpenFlags::default(), vfs)
}

fn make_db(dir: &Path) -> PathBuf {
    let path = dir.join("db.sqlite");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE t (v TEXT); INSERT INTO t VALUES ('a')")
        .unwrap();
    path
}

fn count(conn: &Connection) -> i64 {
    conn.query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap()
}

fn assert_busy(result: rusqlite::Result<Connection>) {
    let err = result.expect_err("the read-write open succeeded");
    assert_eq!(
        err.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy),
        "{err}"
    );
}

/// A child process that is killed if the test ends before it exits on its own.
struct Reaped(std::process::Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts this test binary's `single_writer_child` holding a single-writer connection to
/// `path` open, and waits until it has.
fn writer_elsewhere(path: &Path) -> Reaped {
    let mut child = Reaped(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "single_writer_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut lines = BufReader::new(child.0.stdout.take().unwrap()).lines();
    assert!(
        // libtest prints the test's name on the same line
        lines.any(|line| line.unwrap().ends_with(READY)),
        "the child never opened the database"
    );
    // Keeps reading, so the child's last lines never hit a closed pipe
    std::thread::spawn(move || lines.for_each(drop));
    child
}

/// Lets the child close its connection and exit.
fn finish(mut child: Reaped) {
    drop(child.0.stdin.take());
    assert!(child.0.wait().unwrap().success());
}

/// Holds a single-writer connection to the database in `CHILD_ENV` open until its stdin
/// closes. Does nothing unless run as a child.
#[test]
fn single_writer_child() {
    let Some(path) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let conn = open_rw(Path::new(&path), single_vfs()).unwrap();
    println!("{READY}");
    std::io::stdout().flush().unwrap();
    let mut rest = String::new();
    while std::io::stdin().read_line(&mut rest).unwrap() > 0 {}
    drop(conn);
}

/// Whether this platform has the byte-range locks the option needs.
fn locks_supported() -> bool {
    cfg!(any(target_os = "linux", target_vendor = "apple", windows))
}

#[test]
fn second_process_is_refused_at_once() {
    if !locks_supported() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = make_db(dir.path());
    let child = writer_elsewhere(&path);

    let start = Instant::now();
    assert_busy(open_rw(&path, single_vfs()));
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(open_refusal(&path), Some(OpenRefusal::OtherWriter));

    // Readers still get in
    let ro =
        Connection::open_with_flags_and_vfs(&path, OpenFlags::SQLITE_OPEN_READ_ONLY, single_vfs())
            .unwrap();
    assert_eq!(count(&ro), 1);
    drop(ro);

    finish(child);
    let conn = open_rw(&path, single_vfs()).unwrap();
    assert_eq!(open_refusal(&path), None);
    conn.execute("INSERT INTO t VALUES ('b')", []).unwrap();
    assert_eq!(count(&conn), 2);
}

#[test]
fn plain_writer_elsewhere_waits_then_names_the_writer() {
    if !locks_supported() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = make_db(dir.path());
    let child = writer_elsewhere(&path);
    assert_busy(open_rw(&path, plain_vfs()));
    assert_eq!(open_refusal(&path), Some(OpenRefusal::OtherWriter));
    finish(child);
}

#[test]
fn connections_in_one_process_share_the_writer_role() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_db(dir.path());
    let a = open_rw(&path, single_vfs()).unwrap();
    let b = open_rw(&path, single_vfs()).unwrap();
    a.execute("INSERT INTO t VALUES ('b')", []).unwrap();
    assert_eq!(count(&b), 2);
    assert_eq!(open_refusal(&path), None);
}

#[test]
fn open_refusal_is_none_for_an_unknown_file() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(open_refusal(dir.path().join("missing")), None);
}
