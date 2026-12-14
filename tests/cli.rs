//! End-to-end tests with real files. The offline bit (`attrib +O`) stands in for
//! a cloud placeholder: user code can set it, and ondisk treats it the same way.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn ondisk(args: &[&str], stdin: &[u8], cwd: &Path) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ondisk"))
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start ondisk");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(stdin)
        .expect("write stdin");
    child.wait_with_output().expect("ondisk output")
}

fn lines(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

fn set_offline(path: &Path) {
    assert!(
        Command::new("attrib")
            .arg("+O")
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
}

/// `<tmp>/cloud/{local.txt, remote.txt (offline)}` and `<tmp>/plain/a.txt`.
fn tree() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let cloud = dir.path().join("cloud");
    std::fs::create_dir(&cloud).unwrap();
    std::fs::write(cloud.join("local.txt"), "x").unwrap();
    std::fs::write(cloud.join("remote.txt"), "x").unwrap();
    set_offline(&cloud.join("remote.txt"));
    std::fs::create_dir(dir.path().join("plain")).unwrap();
    std::fs::write(dir.path().join("plain").join("a.txt"), "x").unwrap();
    (dir, cloud)
}

#[test]
fn drops_files_not_on_disk_under_a_sync_root() {
    let (dir, cloud) = tree();
    let out = ondisk(
        &["--sync-root", cloud.to_str().unwrap()],
        b"cloud\\local.txt\ncloud\\remote.txt\nplain\\a.txt\n",
        dir.path(),
    );
    assert!(out.status.success());
    assert_eq!(lines(&out), [r"cloud\local.txt", r"plain\a.txt"]);
}

#[test]
fn invert_prints_what_would_be_skipped() {
    let (dir, cloud) = tree();
    let out = ondisk(
        &["-v", "--sync-root", cloud.to_str().unwrap()],
        b"cloud\\local.txt\ncloud\\remote.txt\n",
        dir.path(),
    );
    assert_eq!(lines(&out), [r"cloud\remote.txt"]);
}

#[test]
fn junction_into_a_sync_root_is_checked() {
    let (dir, cloud) = tree();
    let link = dir.path().join("link");
    let made = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(&link)
        .arg(&cloud)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(made.success());
    let out = ondisk(
        &["--sync-root", cloud.to_str().unwrap()],
        b"link\\remote.txt\nlink\\local.txt\n",
        dir.path(),
    );
    assert_eq!(lines(&out), [r"link\local.txt"]);
}

#[test]
fn nul_crlf_and_forward_slashes() {
    let (dir, cloud) = tree();
    let root = cloud.to_str().unwrap();
    let out = ondisk(
        &["-0", "--sync-root", root],
        b"cloud/local.txt\0cloud/remote.txt\0",
        dir.path(),
    );
    assert_eq!(out.stdout, b"cloud/local.txt\0");
    let out = ondisk(
        &["--sync-root", root],
        b"cloud/local.txt\r\ncloud/remote.txt\r\n",
        dir.path(),
    );
    assert_eq!(lines(&out), ["cloud/local.txt"]);
}

#[test]
fn missing_paths_are_dropped_only_where_checked() {
    let (dir, cloud) = tree();
    let out = ondisk(
        &["--sync-root", cloud.to_str().unwrap()],
        b"cloud\\gone.txt\nplain\\gone.txt\n",
        dir.path(),
    );
    assert_eq!(lines(&out), [r"plain\gone.txt"]);
}

#[test]
fn all_paths_checks_folders_outside_sync_roots() {
    let (dir, _cloud) = tree();
    set_offline(&dir.path().join("plain").join("a.txt"));
    assert_eq!(
        lines(&ondisk(&[], b"plain\\a.txt\n", dir.path())),
        [r"plain\a.txt"]
    );
    assert_eq!(
        lines(&ondisk(&["--all-paths"], b"plain\\a.txt\n", dir.path())),
        Vec::<String>::new()
    );
}

#[test]
fn lister_mode_filters_the_child_output() {
    let (dir, cloud) = tree();
    std::fs::write(
        dir.path().join("list.txt"),
        "cloud\\local.txt\r\ncloud\\remote.txt\r\n",
    )
    .unwrap();
    let out = ondisk(
        &[
            "--sync-root",
            cloud.to_str().unwrap(),
            "--",
            "cmd",
            "/c",
            "type",
            "list.txt",
        ],
        b"",
        dir.path(),
    );
    assert!(out.status.success());
    assert_eq!(lines(&out), [r"cloud\local.txt"]);
}

#[test]
fn lister_exit_code_is_passed_through() {
    let (dir, _cloud) = tree();
    let out = ondisk(&["--", "cmd", "/c", "exit 3"], b"", dir.path());
    assert_eq!(out.status.code(), Some(3));
}

#[test]
fn fd_exec_flags_are_refused_before_anything_runs() {
    let (dir, _cloud) = tree();
    let out = ondisk(&["--", "fd", "-x", "echo"], b"", dir.path());
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("`-x`"));
}

#[test]
fn exec_runs_only_on_local_files() {
    let (dir, cloud) = tree();
    let root = cloud.to_str().unwrap();
    let input = b"cloud\\local.txt\ncloud\\remote.txt\n";
    let batch = ondisk(
        &["--sync-root", root, "-X", "cmd", "/c", "echo", "{}"],
        input,
        dir.path(),
    );
    assert!(batch.status.success());
    let text = String::from_utf8_lossy(&batch.stdout);
    assert!(
        text.contains(r"cloud\local.txt") && !text.contains("remote"),
        "{text}"
    );
    let each = ondisk(
        &["--sync-root", root, "-x", "cmd", "/c", "echo", "{/}"],
        input,
        dir.path(),
    );
    assert_eq!(lines(&each), ["local.txt"]);
}

#[test]
fn stats_go_to_stderr() {
    let (dir, cloud) = tree();
    let out = ondisk(
        &["--stats", "--sync-root", cloud.to_str().unwrap()],
        b"cloud\\local.txt\ncloud\\remote.txt\n",
        dir.path(),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("2 in, 1 on disk, 1 not on disk"),
        "{stderr}"
    );
}

#[test]
fn help_version_and_usage_errors() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        String::from_utf8_lossy(&ondisk(&["--help"], b"", dir.path()).stdout).contains("Usage:")
    );
    assert!(
        String::from_utf8_lossy(&ondisk(&["-V"], b"", dir.path()).stdout).starts_with("ondisk ")
    );
    assert_eq!(ondisk(&["--bogus"], b"", dir.path()).status.code(), Some(1));
}
