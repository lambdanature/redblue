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
    let mut holder = Reaped(
        child("wal_holding_child", &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut lines = BufReader::new(holder.0.stdout.take().unwrap()).lines();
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

    drop(holder.0.stdin.take());
    assert!(holder.0.wait().unwrap().success());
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

#[test]
fn two_connections_one_process_wal() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_wal_db(dir.path());
    let a = open(&path);
    assert_eq!(count(&a), ROWS);
    let b = open(&path);
    insert(&b, "from b");
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);
    assert_eq!(count(&a), ROWS + 1);
    a.query_row("PRAGMA wal_checkpoint", [], |_| Ok(()))
        .unwrap();
    assert_eq!(integrity(&a), "ok");
    drop(b);
    drop(a);
    assert_eq!(close_outcome(&path), Some(CloseOutcome::Sealed));
    assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    assert_eq!(stock_count(&path), ROWS + 1);
}

/// A sealed WAL database large enough that verifying it on open takes a while: `rows` rows of
/// a 4 KiB blob in table `t`.
fn make_big_sealed_wal_db(dir: &Path, rows: i64) -> PathBuf {
    let path = dir.join("big.sqlite");
    let conn = Connection::open(&path).unwrap();
    assert_eq!(journal_mode(&conn, "WAL"), "wal");
    conn.execute_batch(&format!(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v BLOB);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {rows})
         INSERT INTO t (v) SELECT randomblob(4096) FROM n;"
    ))
    .unwrap();
    drop(conn);
    redblue::seal(&path).unwrap();
    path
}

/// Connections that open, verify and read in a loop while another connection in the same
/// process makes the first WAL write, which removes the trailer: no open or read may fail
/// because the trailer went away under a check of the seal or of the file's size.
#[test]
fn verify_on_open_while_wal_writer_unseals() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;

    const BIG_ROWS: i64 = 4000;
    const ROUNDS: usize = 3;
    let dir = tempfile::tempdir().unwrap();
    let path = make_big_sealed_wal_db(dir.path(), BIG_ROWS);
    let flags = OpenFlags::default();
    for round in 0..ROUNDS {
        let written = Arc::new(AtomicBool::new(false));
        let start = Arc::new(Barrier::new(2));
        let reader = {
            let (path, written, start) = (path.clone(), Arc::clone(&written), Arc::clone(&start));
            thread::spawn(move || {
                let mut errors = Vec::new();
                let mut after = 0;
                start.wait();
                while after < 3 {
                    if written.load(Ordering::SeqCst) {
                        after += 1;
                    }
                    match Connection::open_with_flags_and_vfs(&path, flags, wal_vfs()) {
                        Ok(conn) => {
                            let rows = conn
                                .query_row("SELECT count(*) FROM t", [], |r| r.get::<_, i64>(0));
                            if let Err(err) = rows {
                                errors.push(format!("read: {err}"));
                            }
                        }
                        Err(err) => errors.push(format!("open: {err}")),
                    }
                }
                errors
            })
        };
        start.wait();
        // Let the reader get into its first verification
        thread::sleep(std::time::Duration::from_millis(5 + 20 * round as u64));
        let writer = Connection::open_with_flags_and_vfs(&path, flags, wal_vfs()).unwrap();
        writer
            .execute("INSERT INTO t (v) VALUES (randomblob(16))", [])
            .unwrap();
        written.store(true, Ordering::SeqCst);
        let errors = reader.join().unwrap();
        drop(writer);
        assert!(errors.is_empty(), "round {round}: {errors:?}");
        assert_eq!(close_outcome(&path), Some(CloseOutcome::Sealed));
        assert_eq!(redblue::verify(&path).unwrap(), Status::Valid);
    }
    let conn = Connection::open(&path).unwrap();
    assert_eq!(integrity(&conn), "ok");
    assert_eq!(count(&conn), BIG_ROWS + ROUNDS as i64);
}

/// Turns on SQLite's persistent WAL for the main file of `conn`: `-wal` stays after close.
fn persist_wal(conn: &Connection) {
    let mut on: std::ffi::c_int = 1;
    // SAFETY: a valid connection handle, a NUL-terminated schema name and an int argument, as
    // SQLITE_FCNTL_PERSIST_WAL expects
    let rc = unsafe {
        rusqlite::ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            rusqlite::ffi::SQLITE_FCNTL_PERSIST_WAL,
            (&raw mut on).cast(),
        )
    };
    assert_eq!(rc, rusqlite::ffi::SQLITE_OK);
}

#[test]
fn persistent_wal_close_reports_persistent_wal() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_sealed_wal_db(dir.path());
    let conn = open(&path);
    persist_wal(&conn);
    insert(&conn, "new");
    drop(conn);
    assert!(std::fs::metadata(sibling(&path, "-wal")).unwrap().len() > 0);
    assert_eq!(
        close_outcome(&path),
        Some(CloseOutcome::SkippedPersistentWal)
    );
    assert_eq!(redblue::verify(&path).unwrap(), Status::NotSealed);
    assert_eq!(stock_count(&path), ROWS + 1);
}

/// Flips the byte at `offset` of the file at `path`.
fn flip_byte(path: &Path, offset: u64) {
    let mut bytes = std::fs::read(path).unwrap();
    let offset = usize::try_from(offset).unwrap();
    bytes[offset] ^= 0xff;
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn stale_seal_is_not_verified() {
    let dir = tempfile::tempdir().unwrap();
    let (path, stock) = stale_seal_db(dir.path());
    // A byte of the trailer's digest (bytes 48 to 16 from the end): verifying now fails
    let len = std::fs::metadata(&path).unwrap().len();
    flip_byte(&path, len - 40);
    assert_eq!(redblue::verify(&path).unwrap(), Status::Corrupt);
    let conn = open(&path);
    assert_eq!(count(&conn), ROWS + 1);
    assert_eq!(integrity(&conn), "ok");
    drop(conn);
    drop(stock);
}

fn skip_vfs() -> &'static str {
    let mut options = Options::default();
    options.verify = Verify::Skip;
    register_as("rb-wal-skip", options).unwrap();
    "rb-wal-skip"
}

#[test]
fn stale_seal_opens_when_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let (path, stock) = stale_seal_db(dir.path());
    let conn =
        Connection::open_with_flags_and_vfs(&path, OpenFlags::default(), skip_vfs()).unwrap();
    assert_eq!(count(&conn), ROWS + 1);
    insert(&conn, "skipped");
    conn.query_row("PRAGMA wal_checkpoint", [], |_| Ok(()))
        .unwrap();
    assert_eq!(integrity(&conn), "ok");
    drop(conn);
    drop(stock);
    assert_eq!(stock_count(&path), ROWS + 2);
}

/// What the stale-seal child prints once it has opened the database.
const OPENED: &str = "child: opened";

/// The child of `two_processes_write_past_a_stale_seal`: opens the database through the VFS,
/// waits for a line on stdin, writes, and keeps the database open until its stdin closes.
/// Does nothing unless run as a child.
#[test]
fn stale_seal_writer_child() {
    let Some(path) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let conn = open(Path::new(&path));
    println!("{OPENED}");
    std::io::stdout().flush().unwrap();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    insert(&conn, "from the child");
    println!("{READY}");
    std::io::stdout().flush().unwrap();
    while std::io::stdin().read_line(&mut line).unwrap() > 0 {}
    drop(conn);
}

#[test]
fn two_processes_write_past_a_stale_seal() {
    let dir = tempfile::tempdir().unwrap();
    let (path, stock) = stale_seal_db(dir.path());
    let mut writer = Reaped(
        child("stale_seal_writer_child", &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut lines = BufReader::new(writer.0.stdout.take().unwrap()).lines();
    // libtest prints the test's name on the same line
    let mut wait_for = |marker: &str| {
        assert!(
            lines.any(|line| line.unwrap().ends_with(marker)),
            "the child never printed {marker:?}"
        );
    };
    wait_for(OPENED);
    let conn = open(&path);
    // Both processes write past the stale trailer at about the same time: one cuts it off, the
    // other must find it gone. Too coarse to catch the race the seal lock prevents; the seal
    // byte tests in the registry cover that
    writeln!(writer.0.stdin.as_mut().unwrap(), "go").unwrap();
    insert(&conn, "from the parent");
    wait_for(READY);
    conn.query_row("PRAGMA wal_checkpoint", [], |_| Ok(()))
        .unwrap();
    assert_eq!(integrity(&conn), "ok");
    assert_eq!(count(&conn), ROWS + 3);
    drop(writer.0.stdin.take());
    assert!(writer.0.wait().unwrap().success());
    drop(conn);
    drop(stock);
    assert_eq!(stock_count(&path), ROWS + 3);
}
