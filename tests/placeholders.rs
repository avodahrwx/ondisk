//! Real Cloud Files placeholders. Registers a temporary sync root, so it is opt-in:
//! `cargo test --test placeholders -- --ignored`
//!
//! A hard kill (no unwinding) can leave a sync-root registration behind, named `ondisk-test-<pid>`.
//! Remove it by deleting the matching key under
//! `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager` (admin), then the
//! folder under `target\tmp`.

use std::io::Write;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use cloud_filter::metadata::Metadata;
use cloud_filter::placeholder::{Placeholder, UpdateOptions};
use cloud_filter::placeholder_create_info::PlaceholderCreateInfo;
use cloud_filter::root::{
    HydrationPolicy, HydrationType, PopulationType, SecurityId, SyncRootId, SyncRootIdBuilder,
    SyncRootInfo,
};

const RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

struct Root {
    path: PathBuf,
    id: SyncRootId,
    registered: bool,
}

impl Root {
    fn register() -> Self {
        let name = format!("ondisk-test-{}", std::process::id());
        // WinRT refuses sync roots under AppData\Temp; the cargo target folder works.
        let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(&name);
        let _ = std::fs::remove_dir_all(&path);
        // The plain folder exists before registration: creating it afterwards fails (no provider).
        std::fs::create_dir_all(path.join("plain")).unwrap();
        // From here on every panic cleans up: the guard exists before anything can fail.
        let mut root = Self {
            path: path.clone(),
            id: SyncRootIdBuilder::new(name.clone()).build(),
            registered: false,
        };
        let id = SyncRootIdBuilder::new(name)
            .user_security_id(SecurityId::current_user().expect("current user"))
            .build();
        let info = SyncRootInfo::default()
            .with_display_name("ondisk test")
            .with_icon("%SystemRoot%\\system32\\charmap.exe,0")
            .with_version("1.0.0")
            .with_hydration_type(HydrationType::Full)
            .with_hydration_policy(HydrationPolicy::AutoDehydrationAllowed)
            .with_population_type(PopulationType::Full)
            .with_path(&path)
            .expect("sync root path");
        root.id = id;
        root.id.register(info).expect("register sync root");
        root.registered = true;
        // No provider ever populates the root, so do what a provider does: mark it populated.
        let mut placeholder: Placeholder = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&path)
            .expect("open sync root")
            .into();
        placeholder
            .update(
                UpdateOptions::default().has_no_children().mark_in_sync(),
                None,
            )
            .expect("mark sync root populated");
        root
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        if self.registered
            && let Err(error) = self.id.unregister()
        {
            eprintln!("cleanup: unregister failed: {error}");
        }
        if let Err(error) = std::fs::remove_dir_all(&self.path) {
            eprintln!("cleanup: removing {} failed: {error}", self.path.display());
        }
    }
}

/// Runs ondisk; returns its stdout lines and its stderr.
fn ondisk(args: &[&str], stdin: &[u8], cwd: &std::path::Path) -> (Vec<String>, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ondisk"))
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "ondisk failed: {stderr}");
    let lines = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    (lines, stderr)
}

#[test]
#[ignore = "registers a temporary sync root; run with --ignored"]
fn skips_dehydrated_placeholders_and_unpopulated_folders() {
    let root = Root::register();
    assert_eq!(
        std::fs::metadata(&root.path).unwrap().file_attributes() & RECALL_ON_DATA_ACCESS,
        0,
        "fixture precondition: the sync root must be marked populated, as a provider does"
    );
    // A plain (non-placeholder) folder, so listing it never asks a provider for entries.
    let folder = root.path.join("plain");
    PlaceholderCreateInfo::new("cloud.txt")
        .metadata(Metadata::file().size(8192))
        .blob(b"cloud.txt".to_vec())
        .mark_in_sync()
        .create(&folder)
        .expect("file placeholder");
    PlaceholderCreateInfo::new("unpopulated")
        .metadata(Metadata::directory())
        .blob(b"unpopulated".to_vec())
        .mark_in_sync()
        .create(&folder)
        .expect("folder placeholder");
    std::fs::write(folder.join("local.txt"), "x").unwrap();
    let sync_root = root.path.to_str().unwrap();
    let input = b"cloud.txt\nunpopulated\nlocal.txt\nunpopulated\\child.txt\n";
    let (kept, stats) = ondisk(&["--stats", "--sync-root", sync_root], input, &folder);
    assert_eq!(kept, ["local.txt"], "stderr: {stats}");
    // Exactly one folder is listed for a verdict: `plain`, whose own attributes and ancestors
    // are local. `unpopulated` (a not-local folder) is never listed; `unpopulated\child.txt` is
    // decided from the folder's attributes alone, which come from the listing of `plain`.
    // (Parents of local folders, such as the populated sync root, are listed to learn their
    // child folders' attributes; `--stats` counts those as "parents listed".)
    assert!(stats.contains(" 1 folders listed"), "stderr: {stats}");
    let (skipped, stats) = ondisk(&["-v", "--stats", "--sync-root", sync_root], input, &folder);
    assert_eq!(
        skipped,
        ["cloud.txt", "unpopulated", "unpopulated\\child.txt"],
        "stderr: {stats}"
    );
    assert!(stats.contains(" 1 folders listed"), "stderr: {stats}");

    let attrs = std::fs::symlink_metadata(folder.join("cloud.txt"))
        .unwrap()
        .file_attributes();
    assert_ne!(attrs & RECALL_ON_DATA_ACCESS, 0, "cloud.txt was hydrated");
}
