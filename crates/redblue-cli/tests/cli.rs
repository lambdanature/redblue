use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output};

fn redblue(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_redblue"))
        .args(args)
        .output()
        .unwrap()
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8(o.stdout.clone()).unwrap()
}

fn stderr(o: &Output) -> String {
    String::from_utf8(o.stderr.clone()).unwrap()
}

fn temp_with(bytes: &[u8]) -> tempfile::NamedTempFile {
    let mut f = tempfile::NamedTempFile::new().unwrap();
    f.write_all(bytes).unwrap();
    f.flush().unwrap();
    f
}

fn p(f: &tempfile::NamedTempFile) -> &str {
    f.path().to_str().unwrap()
}

fn sealed(bytes: &[u8]) -> tempfile::NamedTempFile {
    let f = temp_with(bytes);
    assert_eq!(code(&redblue(&["seal", p(&f)])), 0);
    f
}

fn xor_at(path: &Path, from_end: usize, n: usize) {
    let mut b = fs::read(path).unwrap();
    let len = b.len();
    for x in &mut b[len - from_end..len - from_end + n] {
        *x ^= 0xff;
    }
    fs::write(path, b).unwrap();
}

#[test]
fn seal_then_verify_exits_0() {
    let f = temp_with(b"data");
    let o = redblue(&["seal", p(&f)]);
    assert_eq!(code(&o), 0);
    assert_eq!(stdout(&o), format!("{}: sealed\n", p(&f)));
    let o = redblue(&["verify", p(&f)]);
    assert_eq!(code(&o), 0);
    assert_eq!(stdout(&o), format!("{}: valid\n", p(&f)));
}

#[test]
fn verify_corrupt_exits_1() {
    let f = sealed(b"data");
    let mut b = fs::read(f.path()).unwrap();
    b[0] ^= 1;
    fs::write(f.path(), b).unwrap();
    let o = redblue(&["verify", p(&f)]);
    assert_eq!(code(&o), 1);
    assert_eq!(stdout(&o), format!("{}: corrupt\n", p(&f)));
}

#[test]
fn verify_plain_exits_2() {
    let f = temp_with(b"plain");
    let o = redblue(&["verify", p(&f)]);
    assert_eq!(code(&o), 2);
    assert_eq!(stdout(&o), format!("{}: not sealed\n", p(&f)));
}

#[test]
fn verify_missing_exits_3() {
    let o = redblue(&["verify", "/nonexistent/file"]);
    assert_eq!(code(&o), 3);
    assert!(stderr(&o).starts_with("redblue: /nonexistent/file: "));
}

#[test]
fn verify_damaged_exits_4() {
    let f = sealed(b"data");
    xor_at(f.path(), 1, 1);
    let o = redblue(&["verify", p(&f)]);
    assert_eq!(code(&o), 4);
    assert_eq!(
        stdout(&o),
        format!("{}: not sealed (possibly corrupt seal)\n", p(&f))
    );
}

#[test]
fn verify_unsupported_exits_5() {
    let f = sealed(b"data");
    xor_at(f.path(), 64, 16);
    let o = redblue(&["verify", p(&f)]);
    assert_eq!(code(&o), 5);
    assert_eq!(stdout(&o), format!("{}: unsupported version\n", p(&f)));
}

#[test]
fn verify_mixed_worst_wins() {
    let valid = sealed(b"a");
    let plain = temp_with(b"b");
    let corrupt = sealed(b"c");
    let mut b = fs::read(corrupt.path()).unwrap();
    b[0] ^= 1;
    fs::write(corrupt.path(), b).unwrap();
    let o = redblue(&["verify", p(&valid), p(&plain), p(&corrupt)]);
    assert_eq!(code(&o), 1);
    assert_eq!(
        stdout(&o),
        format!(
            "{}: valid\n{}: not sealed\n{}: corrupt\n",
            p(&valid),
            p(&plain),
            p(&corrupt)
        )
    );
}

#[test]
fn verify_directory_is_error_and_others_still_checked() {
    let dir = tempfile::tempdir().unwrap();
    let valid = sealed(b"a");
    let o = redblue(&["verify", dir.path().to_str().unwrap(), p(&valid)]);
    assert_eq!(code(&o), 3);
    assert_eq!(stdout(&o), format!("{}: valid\n", p(&valid)));
    assert!(stderr(&o).contains(dir.path().to_str().unwrap()));
}

#[test]
fn seal_same_file_twice_in_one_call() {
    let f = temp_with(b"data");
    let o = redblue(&["seal", p(&f), p(&f)]);
    assert_eq!(code(&o), 3);
    assert!(stderr(&o).contains("already sealed"));
    assert_eq!(fs::metadata(f.path()).unwrap().len(), 4 + 64);
}

#[test]
fn unseal_plain_exits_3() {
    let f = temp_with(b"plain");
    let o = redblue(&["unseal", p(&f)]);
    assert_eq!(code(&o), 3);
    assert!(stderr(&o).contains("not sealed"));
}

#[test]
fn unseal_sealed_exits_0() {
    let f = sealed(b"data");
    let o = redblue(&["unseal", p(&f)]);
    assert_eq!(code(&o), 0);
    assert_eq!(stdout(&o), format!("{}: unsealed\n", p(&f)));
    assert_eq!(fs::read(f.path()).unwrap(), b"data");
}

#[test]
fn quiet_prints_nothing() {
    let f = temp_with(b"plain");
    let o = redblue(&["verify", "-q", p(&f)]);
    assert_eq!(code(&o), 2);
    assert_eq!(stdout(&o), "");
    assert_eq!(stderr(&o), "");
    let o = redblue(&["-q", "verify", "/nonexistent/file"]);
    assert_eq!(code(&o), 3);
    assert_eq!(stderr(&o), "");
}

#[test]
fn usage_error_exits_64() {
    assert_eq!(code(&redblue(&[])), 64);
    assert_eq!(code(&redblue(&["verify"])), 64);
    assert_eq!(code(&redblue(&["frobnicate", "x"])), 64);
}

#[test]
fn help_exits_0_and_lists_exit_codes() {
    let o = redblue(&["--help"]);
    assert_eq!(code(&o), 0);
    let s = stdout(&o);
    assert!(s.contains("unsupported version"));
    assert!(s.contains("non-zero"));
}

#[cfg(unix)]
#[test]
fn failed_seal_leaves_file_unchanged() {
    use std::os::unix::process::CommandExt;

    // 1000 bytes of content, a file size limit of 1024 bytes: the 64-byte
    // trailer can only be written partly. The limit is set in bytes with
    // setrlimit rather than with the shell's `ulimit -f`, whose block size
    // differs between shells (512 bytes for dash, 1024 for macOS /bin/sh).
    let f = temp_with(&[9u8; 1000]);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_redblue"));
    cmd.arg("seal").arg(f.path());
    // SAFETY: setrlimit and signal are async-signal-safe, so they may run
    // between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: 1024,
                rlim_max: 1024,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Ignore SIGXFSZ so the oversized write fails with EFBIG
            // instead of killing the process.
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            Ok(())
        });
    }
    let o = cmd.output().unwrap();
    assert_eq!(code(&o), 3, "stderr: {}", stderr(&o));
    assert_eq!(fs::read(f.path()).unwrap(), vec![9u8; 1000]);
}

#[test]
fn closed_stdout_still_processes_every_file() {
    let files: Vec<_> = (0..5).map(|i| temp_with(&[i as u8; 10])).collect();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let status = Command::new(env!("CARGO_BIN_EXE_redblue"))
        .arg("seal")
        .args(files.iter().map(|f| f.path()))
        .stdout(writer)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(0));
    for f in &files {
        assert_eq!(fs::metadata(f.path()).unwrap().len(), 10 + 64);
    }
}

#[cfg(unix)]
#[test]
fn verify_named_pipe_is_error_not_hang() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("fifo");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_redblue"))
        .arg("verify")
        .arg(&fifo)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break Some(s);
        }
        if start.elapsed() > std::time::Duration::from_secs(5) {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(
        status.and_then(|s| s.code()),
        Some(3),
        "hung or wrong exit code"
    );
}
