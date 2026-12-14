# ondisk performance Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Cut ondisk's overhead toward the spec's targets with the five ordered changes in `docs/perf-spec.md`, measuring each one.

**Architecture:** Folder info learns a folder's attributes from a cached listing of its parent instead of one `GetFileAttributesW` per folder (classify.rs). The pipeline (pipeline.rs) lets the emitter claim a folder check no worker has started, flushes only after 2 ms of quiet, and reuses the previous line's folder. The default thread count for folder checks is capped at 8 (cli.rs, main.rs).

**Tech Stack:** Rust (edition 2024, rust-version 1.88), windows-sys 0.101, crossbeam-channel; hyperfine 2.0 and fd for benchmarks; PowerShell 7 for the bench script.

## Global Constraints

- Spec: `docs/perf-spec.md` (approved 2026-12-14). Read the section of it that your task names.
- The safety rule never changes: a folder whose own attributes, or an ancestor's, carry a not-local bit (`NOT_LOCAL` = `RECALL_ON_DATA_ACCESS | RECALL_ON_OPEN | OFFLINE`) is never listed; nothing on a network share (remote drive, UNC path, or a link or `subst` drive leading there) is ever read.
- Verdicts never change. Every existing test keeps proving what it proves; the only allowed test edits are the ones a task spells out.
- Gates for every task, run from the repo root, all must pass:
  - `cargo fmt --check`
  - `cargo clippy --all-targets -- -D warnings` (pedantic lints are configured in `Cargo.toml`; never add `#[allow]` to silence a finding without a one-line reason comment)
  - `cargo test`
- Keep all `unsafe` code in `src/sys.rs` (no task here needs new `unsafe`).
- Measure each change with `./bench/bench-list.ps1 -Path $HOME\.local\share\scoop\apps -Runs 10 -Label <task label>` after `cargo build --release`, and add a row to the "Performance work" table in `docs/benchmarks.md`. A change that makes the numbers worse is still committed, but report it as DONE_WITH_CONCERNS with the numbers; the controller decides whether to keep it.
- Commits are GPG-signed. Never pass `--no-gpg-sign` or `-c commit.gpgsign=false`. If `git commit` fails with `gpg: signing failed: Timeout`, stop and report BLOCKED with that message.
- Commit message style: `perf: ...`, `test: ...`, `bench: ...`, `docs: ...`, ending with the attribution lines the controller gives you.
- Prose in docs (benchmarks.md, README.md, spec.md) is plain and factual: no em dashes, no bold labels, no filler.

---

## File map

| File | Change |
|---|---|
| `bench/bench-list.ps1` | New: times ondisk on a saved path list (Task 1) |
| `docs/benchmarks.md` | New "Performance work" section, one row per task (Tasks 1 to 6), final results (Task 7) |
| `src/source.rs` | `DIRECTORY` constant; `FakeSource::deny_list` (Task 2) |
| `src/classify.rs` | Parent-listing cache, `child_attributes`, `parent_listings` counter; test edits (Task 2) |
| `src/main.rs` | Stats line; thread defaults; help text (Tasks 2, 3) |
| `tests/placeholders.rs` | Comment fix (Task 2) |
| `src/cli.rs` | `folder_threads`, `command_threads` (Task 3) |
| `src/pipeline.rs` | Claimed slots (Task 4), flush throttle (Task 5), previous-folder reuse and moved records (Task 6) |
| `README.md`, `docs/spec.md` | Thread default, stats line, status (Tasks 3, 7) |

---

### Task 1: Saved-list benchmark and the v1 baseline

**Files:**
- Create: `bench/bench-list.ps1`
- Modify: `docs/benchmarks.md` (append a section)

**Interfaces:**
- Produces: `./bench/bench-list.ps1 -Path <tree> [-Runs 10] [-Label <name>]`, which prints hyperfine's table, writes it to `%TEMP%\ondisk-bench-<Label>.md`, and prints one `--stats` line per ondisk mode. Every later task runs it.

- [ ] **Step 1: Write the script**

Create `bench/bench-list.ps1`:

```powershell
#Requires -Version 7
<#
.SYNOPSIS
Times ondisk on a saved path list, so fd and the pipe are out of the timing.
.DESCRIPTION
Lists every file under -Path once with fd, then runs each command with that list as its
stdin and its output discarded (hyperfine -N --input). The findstr row is the floor: a
program that reads every line and writes it out again. Finally prints ondisk's --stats line
for each mode.
.PARAMETER Path
A large folder tree (about 150k files is a good size).
.PARAMETER Runs
Timed runs per command.
.PARAMETER Label
Names the exported results file, %TEMP%\ondisk-bench-<Label>.md.
#>
param(
    [Parameter(Mandatory)][string]$Path,
    [int]$Runs = 10,
    [string]$Label = 'current'
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

foreach ($tool in 'hyperfine', 'fd') {
    if (-not (Get-Command $tool -ErrorAction Ignore)) { throw "$tool is not installed" }
}
$ondisk = (Resolve-Path (Join-Path $PSScriptRoot '..\target\release\ondisk.exe')).Path
$temp = [IO.Path]::GetTempPath()
$list = Join-Path $temp 'ondisk-bench-list.txt'
$results = Join-Path $temp "ondisk-bench-$Label.md"

# Start-Process writes fd's bytes to the file unchanged; a PowerShell pipeline would re-encode them.
$fd = Start-Process fd -ArgumentList '-t', 'f', '--hidden', '--no-ignore', '.', "`"$Path`"" `
    -RedirectStandardOutput $list -NoNewWindow -Wait -PassThru
if ($fd.ExitCode -ne 0) { throw "fd failed with exit code $($fd.ExitCode)" }
$count = 0
foreach ($line in [IO.File]::ReadLines($list)) { $count++ }
Write-Host "$count paths in $list"

hyperfine -N --input $list --warmup 2 --runs $Runs --export-markdown $results `
    -n 'findstr pass-through' 'findstr /v /c:zzzzqq' `
    -n 'ondisk, nothing under a sync root' "`"$ondisk`"" `
    -n 'ondisk --all-paths' "`"$ondisk`" --all-paths" `
    -n 'ondisk, everything under a sync root' "`"$ondisk`" --sync-root `"$Path`""
if ($LASTEXITCODE -ne 0) { throw "hyperfine failed with exit code $LASTEXITCODE" }
Write-Host "Results: $results"

$modes = [ordered]@{
    'nothing under a sync root'    = @()
    '--all-paths'                  = @('--all-paths')
    'everything under a sync root' = @('--sync-root', "`"$Path`"")
}
$stdout = Join-Path $temp 'ondisk-bench-out.txt'
$stderr = Join-Path $temp 'ondisk-bench-stats.txt'
foreach ($mode in $modes.GetEnumerator()) {
    $run = Start-Process $ondisk -ArgumentList (@('--stats') + $mode.Value) `
        -RedirectStandardInput $list -RedirectStandardOutput $stdout -RedirectStandardError $stderr `
        -NoNewWindow -Wait -PassThru
    if ($run.ExitCode -ne 0) { throw "ondisk failed with exit code $($run.ExitCode)" }
    Write-Host "$($mode.Key): $((Get-Content $stderr -Raw).Trim())"
}
```

- [ ] **Step 2: Run it on the current main build**

Run:
```powershell
cargo build --release
./bench/bench-list.ps1 -Path $HOME\.local\share\scoop\apps -Runs 10 -Label v1
```
Expected: a line like `151543 paths in ...`, a hyperfine table with four rows (findstr about 70 to 90 ms, ondisk rows several hundred ms), then three stats lines starting `nothing under a sync root: ondisk: 151543 in, ...`. If hyperfine says a command failed, fix the script, not ondisk.

- [ ] **Step 3: Add the baseline row to `docs/benchmarks.md`**

Append this section to the end of `docs/benchmarks.md`, filling each `<...>` from Step 2's output (means in ms, rounded to whole ms; the stats column is the "nothing under a sync root" stats line from "folders listed" through "links followed"):

```markdown
## Performance work

Each row is one step of `docs/perf-spec.md`, measured with
`./bench/bench-list.ps1 -Path $HOME\.local\share\scoop\apps -Runs 10 -Label <step>` on a release
build. The path list is read from a file and the output is discarded, so fd and the pipe are not
in these times. findstr is the floor: it reads and writes every line and does nothing else.

| Step | findstr [ms] | Nothing under a sync root [ms] | --all-paths [ms] | Everything under a sync root [ms] | Stats, nothing under a sync root |
|---|---:|---:|---:|---:|---|
| v1 (d0134e3) | <findstr> | <nothing> | <all-paths> | <everything> | <stats> |
```

- [ ] **Step 4: Commit**

```bash
git add bench/bench-list.ps1 docs/benchmarks.md
git commit -m "bench: time ondisk on a saved path list"
```

---

### Task 2: Folder attributes from the parent's listing (spec change 1)

**Files:**
- Modify: `src/source.rs` (constant; `FakeSource::deny_list`)
- Modify: `src/classify.rs` (cache, `child_attributes`, counter, tests)
- Modify: `src/main.rs:198-212` (stats line)
- Modify: `tests/placeholders.rs` (one comment)
- Modify: `docs/benchmarks.md` (one row)

**Interfaces:**
- Consumes: `AttributeSource::list(&self, folder: &str) -> io::Result<Vec<Entry>>`, `AttributeSource::attributes(&self, path: &str) -> Option<u32>` (unchanged).
- Produces: `pub const DIRECTORY: u32 = 0x10` in `source.rs`; `pub parent_listings: AtomicU64` on `Classifier`; stats line text `{} folders listed, {} parents listed, {} attribute reads, {} links followed`. `Classifier::listings` keeps counting only listings made for a verdict.

Background: `Classifier::child_info` (classify.rs) now calls `self.source.attributes(folder)` once per folder, ancestors included, to detect links and cloud folders. That is about 25,000 calls on the benchmark tree and most of ondisk's time. A listing of the parent returns the attributes of every child folder at once. The parent is always known to be local, not cloud and not remote before `child_info` reads anything (it returns early otherwise), so listing it fetches nothing.

- [ ] **Step 1: Add the constant and the fake's `deny_list`**

In `src/source.rs`, after `pub const REPARSE_POINT: u32 = 0x0000_0400;` add:

```rust
/// The entry is a folder.
pub const DIRECTORY: u32 = 0x0000_0010;
```

In the `fake` module: change `use std::collections::HashMap;` to `use std::collections::{HashMap, HashSet};`, add a field to `FakeSource`:

```rust
        /// Folders whose listing fails, like a folder without list permission.
        unlistable: HashSet<String>,
```

add a builder method after `drive`:

```rust
        /// Makes listing `folder` fail, while its own attributes stay readable.
        pub fn deny_list(&mut self, folder: &str) -> &mut Self {
            self.unlistable.insert(folder.to_lowercase());
            self
        }
```

and in `fn list`, right after the line that pushes onto `self.listed`, add:

```rust
            if self.unlistable.contains(&key) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
```

- [ ] **Step 2: Write the failing tests**

Add to the `tests` module of `src/classify.rs` (it already imports `FakeSource`, `DIR`, `FILE`, `RECALL_ON_DATA_ACCESS`, `OFFLINE`):

```rust
    /// No listed folder is `folder` or lies under it.
    fn assert_not_listed(source: &FakeSource, folder: &str) {
        let folder = folder.to_lowercase();
        let listed = source.listed();
        assert!(
            listed.iter().all(|path| !is_within(path, &folder)),
            "{folder} was listed: {listed:?}"
        );
    }

    #[test]
    fn folder_attributes_come_from_the_parent_listing() {
        let mut source = FakeSource::default();
        source.add(r"C:\Users\me\OneDrive\a\b\c.txt", FILE);
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\Users\me\OneDrive\a\b\c.txt"),
            ItemVerdict::OnDisk
        );
        assert_eq!(source.queried(), Vec::<String>::new());
    }

    #[test]
    fn one_listing_serves_every_sibling() {
        let mut source = FakeSource::default();
        for n in 0..10 {
            source.add(&format!(r"C:\data\d{n}\f.txt"), FILE);
        }
        let classifier = Classifier::new(&source, config(&[ROOT]));
        for n in 0..10 {
            let folder = format!(r"C:\data\d{n}");
            assert!(matches!(
                classifier.folder_verdict(&folder),
                FolderVerdict::Pass
            ));
        }
        let data_listings = source.listed().iter().filter(|p| *p == r"c:\data").count();
        assert_eq!(data_listings, 1, "{:?}", source.listed());
        assert_eq!(source.queried(), Vec::<String>::new());
    }

    #[test]
    fn a_verdict_listing_also_serves_the_child_folders() {
        let mut source = FakeSource::default();
        source
            .add(r"C:\Users\me\OneDrive\a\f.txt", FILE)
            .add(r"C:\Users\me\OneDrive\a\b\g.txt", FILE);
        let classifier = Classifier::new(&source, config(&[ROOT]));
        for (folder, name) in [
            (r"C:\Users\me\OneDrive\a", "f.txt"),
            (r"C:\Users\me\OneDrive\a\b", "g.txt"),
        ] {
            let folder_verdict = classifier.folder_verdict(folder);
            assert_eq!(
                classifier.item_verdict(folder, &folder_verdict, name),
                ItemVerdict::OnDisk
            );
        }
        let a_listings = source
            .listed()
            .iter()
            .filter(|p| *p == r"c:\users\me\onedrive\a")
            .count();
        assert_eq!(a_listings, 1, "{:?}", source.listed());
    }

    #[test]
    fn unlistable_parent_falls_back_to_reading_attributes_once() {
        let mut source = FakeSource::default();
        source
            .add(r"C:\locked\one\f.txt", FILE)
            .add(r"C:\locked\two\f.txt", FILE)
            .deny_list(r"C:\locked");
        let classifier = Classifier::new(&source, config(&[ROOT]));
        for folder in [r"C:\locked\one", r"C:\locked\two"] {
            assert!(matches!(
                classifier.folder_verdict(folder),
                FolderVerdict::Pass
            ));
        }
        let locked_listings = source.listed().iter().filter(|p| *p == r"c:\locked").count();
        assert_eq!(locked_listings, 1, "a failed listing is cached too");
        assert_eq!(source.queried(), [r"c:\locked\one", r"c:\locked\two"]);
    }

    #[test]
    fn cloud_folder_found_through_its_parent_listing_is_never_listed() {
        let mut source = FakeSource::default();
        source
            .add(r"C:\Users\me\OneDrive\Photos\2024\a.jpg", FILE)
            .add(r"C:\Users\me\OneDrive\Photos", DIR | RECALL_ON_DATA_ACCESS);
        assert_eq!(
            verdict(
                &source,
                config(&[ROOT]),
                r"C:\Users\me\OneDrive\Photos\2024\a.jpg"
            ),
            ItemVerdict::NotOnDisk
        );
        assert!(source.listed().contains(&r"c:\users\me\onedrive".to_string()));
        assert_not_listed(&source, r"C:\Users\me\OneDrive\Photos");
        assert_eq!(source.queried(), Vec::<String>::new());
    }
```

- [ ] **Step 3: Run the new tests to see them fail**

Run: `cargo test --lib classify::tests`
Expected: FAIL. `folder_attributes_come_from_the_parent_listing` fails with a non-empty `queried` list, `one_listing_serves_every_sibling` fails with `0` data listings, and the others fail similarly.

- [ ] **Step 4: Implement the parent-listing cache**

In `src/classify.rs`:

Change the imports to:

```rust
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::path::{drive_root, is_unc, is_within, normalize, split_parent};
use crate::source::{AttributeSource, DIRECTORY, DriveKind, Entry, NOT_LOCAL, REPARSE_POINT};
```

After `const MAX_LINK_HOPS: u32 = 32;` add:

```rust
/// Child folders of one folder, from one listing: lowercase name to attributes.
type Children = HashMap<String, u32>;

/// Folders whose child folders are cached. Like the folder-info cache, it is cleared when full.
const CHILDREN_CACHE_CAP: usize = 4_096;
```

Add two fields to `Classifier`, after `link_items`:

```rust
    /// Child folders by lowercase folder path; `None` when the folder couldn't be listed.
    children: Mutex<HashMap<String, Option<Arc<Children>>>>,
```

and after `pub links: AtomicU64,`:

```rust
    /// Listings made to learn child folders' attributes (not counted in `listings`).
    pub parent_listings: AtomicU64,
```

Initialize both in `Classifier::new`: `children: Mutex::default(),` and `parent_listings: AtomicU64::new(0),`.

In `folder_verdict`, replace the `Ok(entries) => FolderVerdict::Listed(...)` arm with:

```rust
            Ok(entries) => {
                // The same listing tells the child folders' attributes; keep them.
                self.store_children(folder, Some(Arc::new(child_folders(&entries))));
                FolderVerdict::Listed(
                    entries
                        .into_iter()
                        .map(|entry| (entry.name.to_lowercase(), entry))
                        .collect(),
                )
            }
```

In `info_at`, replace the `Some((parent, name)) => { ... }` arm with:

```rust
            Some((parent_path, name)) => self.child_info(
                folder,
                parent_path,
                &self.info_at(parent_path, hops),
                name,
                hops,
            ),
```

Change `child_info`'s signature and its attribute read. The signature becomes:

```rust
    fn child_info(
        &self,
        folder: &str,
        parent_path: &str,
        parent: &FolderInfo,
        name: &str,
        hops: u32,
    ) -> FolderInfo {
```

and these two lines:

```rust
        self.queries.fetch_add(1, Ordering::Relaxed);
        let attrs = self.source.attributes(folder);
```

become:

```rust
        let attrs = self.child_attributes(folder, parent_path, name);
```

(The early return above them, for a remote, cloud or missing parent, stays where it is: it is what makes listing the parent safe.)

Add these methods to `impl Classifier` (after `child_info`):

```rust
    /// Attributes of `folder`, taken from the cached listing of `parent_path` when it shows
    /// `name`, so one listing serves every sibling. Otherwise (the parent can't be listed, or
    /// `name` is a short 8.3 name or a folder created after the listing) the folder's own
    /// attributes are read. Callers have checked that the parent is local, not cloud and not
    /// remote, so listing it fetches nothing.
    fn child_attributes(&self, folder: &str, parent_path: &str, name: &str) -> Option<u32> {
        if let Some(children) = self.children_of(parent_path)
            && let Some(attrs) = children.get(&name.to_lowercase())
        {
            return Some(*attrs);
        }
        self.queries.fetch_add(1, Ordering::Relaxed);
        self.source.attributes(folder)
    }

    /// The child folders of `folder`, listed once and cached; a failed listing is cached as
    /// `None`. Two threads may list the same folder at once: both get the same answer, so
    /// that costs only the duplicate listing.
    fn children_of(&self, folder: &str) -> Option<Arc<Children>> {
        let key = folder.to_lowercase();
        if let Some(cached) = self
            .children
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
        {
            return cached.clone();
        }
        self.parent_listings.fetch_add(1, Ordering::Relaxed);
        let children = self
            .source
            .list(folder)
            .ok()
            .map(|entries| Arc::new(child_folders(&entries)));
        self.store_children(folder, children.clone());
        children
    }

    fn store_children(&self, folder: &str, children: Option<Arc<Children>>) {
        let mut cache = self.children.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= CHILDREN_CACHE_CAP {
            cache.clear();
        }
        cache.insert(folder.to_lowercase(), children);
    }
```

And a free function next to `join`:

```rust
/// The folders among `entries`, by lowercase name. Files are left out: only folders are
/// ever looked up, and a folder can hold many files.
fn child_folders(entries: &[Entry]) -> Children {
    entries
        .iter()
        .filter(|entry| entry.attrs & DIRECTORY != 0)
        .map(|entry| (entry.name.to_lowercase(), entry.attrs))
        .collect()
}
```

- [ ] **Step 5: Update the existing tests that assert nothing at all was listed**

Parents of local folders are now listed, so `source.listed()` is no longer empty in these tests. Each assertion changes to say what the test is about. In `src/classify.rs` `tests`:

| Test | Replace `assert_eq!(source.listed(), Vec::<String>::new());` with |
|---|---|
| `outside_sync_roots_passes_without_listing` | `assert_not_listed(&source, r"C:\work");` |
| `cloud_folder_is_never_listed` | `assert_not_listed(&source, r"C:\Users\me\OneDrive\Photos");` |
| `junction_elsewhere_is_not_listed` | `assert_not_listed(&source, r"C:\apps\current");` then `assert_not_listed(&source, r"C:\apps\1.0");` |
| `junction_onto_a_cloud_folder_is_not_listed` | `assert_not_listed(&source, r"C:\Users\me\OneDrive\Photos");` then `assert_not_listed(&source, r"C:\link");` |
| `subst_onto_a_cloud_folder_is_not_listed` | `assert_not_listed(&source, r"C:\Users\me\OneDrive\Photos");` then `assert_not_listed(&source, r"S:\");` |
| `missing_folder_in_a_sync_root_is_not_listed` | `assert_not_listed(&source, r"C:\Users\me\OneDrive\nope");` |
| `link_inside_a_sync_root_to_an_outside_cloud_folder_is_not_listed` | `assert_not_listed(&source, r"C:\other\Cloud");` then `assert_not_listed(&source, r"C:\Users\me\OneDrive\j");` |
| `drive_roots_are_judged_by_their_folder_info` | `assert_not_listed(&source, r"C:\Users\me\OneDrive\Photos");` then `assert_not_listed(&source, r"C:\Users\me\OneDrive\Docs");` |

Leave every other assertion in those tests as it is. `pipeline.rs`'s `no_sync_roots_passes_everything_without_listing` keeps its empty-list assertion (nothing is classified there at all).

Also check `src/classify/links.rs` tests: run `rg -n "listed\(\)" src/classify/links.rs`. Any `assert_eq!(source.listed(), Vec::<String>::new())` there gets the same treatment, naming the link and its target folder. Copy `assert_not_listed` there if needed (it is in `classify::tests`, which `links.rs` tests may reach as `super::super::tests` only if that module is `pub(super)`; if not, duplicate the 8-line helper and say so in your report).

- [ ] **Step 6: Run the classifier tests**

Run: `cargo test --lib classify`
Expected: PASS, every test including the five new ones.

- [ ] **Step 7: Show parent listings in `--stats`**

In `src/main.rs` `print_stats`, change the format string and arguments to:

```rust
    eprintln!(
        "ondisk: {} in, {} on disk, {} not on disk, {} missing, {} remote skipped; \
         {} folders listed, {} parents listed, {} attribute reads, {} links followed; {} ms",
        counts.input,
        counts.on_disk,
        counts.not_on_disk,
        counts.missing,
        counts.remote_skipped,
        classifier.listings.load(Relaxed),
        classifier.parent_listings.load(Relaxed),
        classifier.queries.load(Relaxed),
        classifier.links.load(Relaxed),
        started.elapsed().as_millis(),
    );
```

In `docs/spec.md`, the `--stats` row (line 78) becomes: `| `--stats` | On exit, print to stderr: paths in, passed, skipped, folders listed for a verdict, parents listed, attribute reads, links followed, time. |`

In `tests/placeholders.rs`, the comment above the first `" 1 folders listed"` assertion becomes:

```rust
    // Exactly one folder is listed for a verdict: `plain`, whose own attributes and ancestors
    // are local. `unpopulated` (a not-local folder) is never listed; `unpopulated\child.txt` is
    // decided from the folder's attributes alone, which come from the listing of `plain`.
    // (Parents of local folders, such as the populated sync root, are listed to learn their
    // child folders' attributes; `--stats` counts those as "parents listed".)
```

- [ ] **Step 8: Run all gates and the real placeholder test**

Run:
```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo test --test placeholders -- --ignored
```
Expected: all pass. The placeholder test registers and removes a temporary sync root; it proves on real Cloud Files placeholders that the enumeration attributes of an unpopulated folder carry the not-local bit.

- [ ] **Step 9: Measure**

Run:
```powershell
cargo build --release
./bench/bench-list.ps1 -Path $HOME\.local\share\scoop\apps -Runs 10 -Label parent-listing
```
Expected: "nothing under a sync root" clearly below the v1 row; its stats line shows a few thousand parents listed and close to 0 attribute reads (the v1 row had about 25,000). Add the row `| 1. Folder attributes from the parent's listing | ... |` to the "Performance work" table in `docs/benchmarks.md`.

- [ ] **Step 10: Commit**

```bash
git add src/source.rs src/classify.rs src/classify/links.rs src/main.rs tests/placeholders.rs docs/spec.md docs/benchmarks.md
git commit -m "perf: learn folder attributes from the parent's listing"
```

---

### Task 3: At most 8 folder threads by default (spec change 2)

**Files:**
- Modify: `src/cli.rs` (two methods, tests)
- Modify: `src/main.rs:32,128-134,163` (help text, thread counts)
- Modify: `README.md`, `docs/spec.md:75`
- Modify: `docs/benchmarks.md` (one row)

**Interfaces:**
- Consumes: `Options.threads: Option<usize>` (set by `-j`, 1 to 512).
- Produces: `Options::folder_threads(&self, cpus: usize) -> usize` and `Options::command_threads(&self, cpus: usize) -> usize`; `pub const MAX_DEFAULT_FOLDER_THREADS: usize = 8` in `cli.rs`.

- [ ] **Step 1: Write the failing test**

Add to the `tests` module of `src/cli.rs`:

```rust
    #[test]
    fn thread_defaults() {
        let none = options(&[]);
        assert_eq!(none.folder_threads(20), 8);
        assert_eq!(none.folder_threads(4), 4);
        assert_eq!(none.command_threads(20), 20);
        let set = options(&["-j", "16"]);
        assert_eq!(set.folder_threads(20), 16);
        assert_eq!(set.command_threads(20), 16);
    }
```

- [ ] **Step 2: Run it to see it fail**

Run: `cargo test --lib cli::tests::thread_defaults`
Expected: FAIL to compile, "no method named `folder_threads`".

- [ ] **Step 3: Implement**

In `src/cli.rs`, after the `Options` struct:

```rust
/// Folder checks stop getting faster past about 8 threads (docs/perf-spec.md), so their
/// default stops there.
pub const MAX_DEFAULT_FOLDER_THREADS: usize = 8;

impl Options {
    /// Threads for folder checks: `-j`, else the logical CPUs, at most 8.
    pub fn folder_threads(&self, cpus: usize) -> usize {
        self.threads.unwrap_or(cpus.min(MAX_DEFAULT_FOLDER_THREADS))
    }

    /// Commands `-x` runs at once: `-j`, else the logical CPUs, as fd does.
    pub fn command_threads(&self, cpus: usize) -> usize {
        self.threads.unwrap_or(cpus)
    }
}
```

In `src/main.rs`, replace

```rust
    let threads = options
        .threads
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, std::num::NonZero::get));
```

with

```rust
    let cpus = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
```

set `threads: options.folder_threads(cpus),` in `pipeline::Settings`, and change `exec::EachSink::start(template, threads)` to `exec::EachSink::start(template, options.command_threads(cpus))`. If `threads` is used anywhere else in `main.rs`, decide per use whether it means folder checks or commands, and say which in your report.

The help line becomes:

```text
  -j, --threads <n>          threads for folder checks and -x (default: logical CPUs; at most 8 for folder checks)
```

`docs/spec.md` line 75 becomes: `| `-j`, `--threads <n>` | Threads for folder checks and `-x`. Default: logical CPUs for `-x`, and logical CPUs up to 8 for folder checks. |`

In `README.md`, find the `-j` description (`rg -n -- "-j|threads" README.md`) and make it say the same in one sentence.

- [ ] **Step 4: Run the gates**

Run: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`
Expected: all pass.

- [ ] **Step 5: Measure**

Run `cargo build --release` and `./bench/bench-list.ps1 -Path $HOME\.local\share\scoop\apps -Runs 10 -Label threads`. Add the row `| 2. At most 8 folder threads by default | ... |`.

- [ ] **Step 6: Commit**

```bash
git add src/cli.rs src/main.rs README.md docs/spec.md docs/benchmarks.md
git commit -m "perf: at most 8 folder-check threads by default"
```

---

### Task 4: The emitter claims folders no worker has started (spec change 3)

**Files:**
- Modify: `src/pipeline.rs` (slots, worker, emitter, tests)
- Modify: `docs/benchmarks.md` (one row)

**Interfaces:**
- Consumes: `Classifier::folder_verdict(&self, folder: &str) -> FolderVerdict`, `Classifier::root_verdict(&self, root: &str) -> ItemVerdict`.
- Produces (crate-private, used by Tasks 5 and 6): `Slot::new(folder: String) -> Slot`, `RootSlot::new(root: String) -> RootSlot`, `Job::Folder(Arc<Slot>)`, `Job::Root(Arc<RootSlot>)`, `fn claim(flag: &AtomicBool) -> bool`.

Background: today the reader sends every new folder to the workers, and the emitter, which writes items in input order, waits on the folder's `OnceLock` until a worker fills it. The profile showed the emitter waiting 74% of the time. After this task, whoever claims a slot first (a worker taking the job, or the emitter reaching the item) does the check; the other side skips it (worker) or waits for it (emitter).

- [ ] **Step 1: Write the failing tests**

Add to the `tests` module of `src/pipeline.rs`:

```rust
    #[test]
    fn emitter_checks_a_folder_no_worker_has_taken() {
        let counts = within_five_seconds(|| {
            let mut source = FakeSource::default();
            source
                .add(r"C:\cloud\a.txt", FILE)
                .add(r"C:\cloud\b.txt", FILE | OFFLINE);
            let classifier = Classifier::new(&source, config(r"C:\cloud"));
            // No worker exists: the emitter must do the check itself.
            let slot = Arc::new(Slot::new(r"C:\cloud".to_string()));
            let (tx, rx) = bounded(4);
            for name in ["a.txt", "b.txt"] {
                tx.send(Item {
                    raw: format!(r"C:\cloud\{name}").into_bytes(),
                    pending: Pending::Folder(Arc::clone(&slot), name.to_string()),
                })
                .unwrap();
            }
            drop(tx);
            let mut sink = VecSink::default();
            let counts = emit(&rx, false, &classifier, &AtomicBool::new(false), &mut sink).unwrap();
            assert_eq!(sink.0, [r"C:\cloud\a.txt"]);
            counts
        });
        assert_eq!((counts.on_disk, counts.not_on_disk), (1, 1));
    }

    #[test]
    fn worker_skips_a_claimed_folder() {
        let source = FakeSource::default();
        let classifier = Classifier::new(&source, config(r"C:\cloud"));
        let slot = Arc::new(Slot::new(r"C:\cloud\x".to_string()));
        assert!(claim(&slot.claimed));
        let (job_tx, job_rx) = unbounded();
        let (_stop_tx, stop_rx) = bounded::<()>(0);
        job_tx.send(Job::Folder(Arc::clone(&slot))).unwrap();
        drop(job_tx);
        run_worker(&classifier, &job_rx, &stop_rx, &AtomicBool::new(false));
        assert!(slot.verdict.get().is_none());
        assert_eq!(source.listed(), Vec::<String>::new());
        assert_eq!(source.queried(), Vec::<String>::new());
    }
```

- [ ] **Step 2: Run them to see them fail**

Run: `cargo test --lib pipeline::tests`
Expected: FAIL to compile (`Slot::new`, `claim` and `slot.claimed` don't exist).

- [ ] **Step 3: Implement claimed slots**

In `src/pipeline.rs`, replace the `Slot`, `RootSlot`, `Pending` and `Job` definitions with:

```rust
/// One folder and its verdict. Whoever claims it first does the check: a worker, or the
/// emitter when the item reaches the front of the line before any worker took the job.
struct Slot {
    folder: String,
    claimed: AtomicBool,
    verdict: OnceLock<FolderVerdict>,
}

impl Slot {
    fn new(folder: String) -> Self {
        Self {
            folder,
            claimed: AtomicBool::new(false),
            verdict: OnceLock::new(),
        }
    }
}

/// A drive root's own verdict (the item is the root itself), claimed the same way.
struct RootSlot {
    root: String,
    claimed: AtomicBool,
    verdict: OnceLock<ItemVerdict>,
}

impl RootSlot {
    fn new(root: String) -> Self {
        Self {
            root,
            claimed: AtomicBool::new(false),
            verdict: OnceLock::new(),
        }
    }
}

/// True for the first caller only.
fn claim(flag: &AtomicBool) -> bool {
    !flag.swap(true, Ordering::AcqRel)
}

enum Pending {
    Ready(ItemVerdict),
    /// The folder's slot and the item's lowercase name.
    Folder(Arc<Slot>, String),
    Root(Arc<RootSlot>),
}

struct Item {
    raw: Vec<u8>,
    pending: Pending,
}

enum Job {
    Folder(Arc<Slot>),
    Root(Arc<RootSlot>),
}
```

Replace `run_worker`'s doc comment and its `match job { ... }` with:

```rust
/// Checks every job it takes that nobody has claimed yet.
fn run_worker(
    classifier: &Classifier<'_>,
    jobs: &Receiver<Job>,
    stop: &Receiver<()>,
    panicked: &AtomicBool,
) {
    loop {
        let job = select! {
            recv(jobs) -> job => match job {
                Ok(job) => job,
                Err(_) => return,
            },
            recv(stop) -> _ => return,
        };
        match job {
            Job::Folder(slot) => {
                if claim(&slot.claimed) {
                    check_folder(classifier, &slot, panicked);
                }
            }
            Job::Root(slot) => {
                if claim(&slot.claimed) {
                    check_root(classifier, &slot, panicked);
                }
            }
        }
    }
}

/// Fills the folder's verdict. A panicking check leaves the folder unreadable and sets
/// `panicked`, so nobody waits on a slot that is never filled.
fn check_folder(classifier: &Classifier<'_>, slot: &Slot, panicked: &AtomicBool) {
    let verdict = catch_unwind(AssertUnwindSafe(|| classifier.folder_verdict(&slot.folder)))
        .unwrap_or_else(|_| {
            panicked.store(true, Ordering::SeqCst);
            FolderVerdict::Unreadable
        });
    let _ = slot.verdict.set(verdict);
}

/// Fills the root's verdict; a panic counts as above.
fn check_root(classifier: &Classifier<'_>, slot: &RootSlot, panicked: &AtomicBool) {
    let verdict = catch_unwind(AssertUnwindSafe(|| classifier.root_verdict(&slot.root)))
        .unwrap_or_else(|_| {
            panicked.store(true, Ordering::SeqCst);
            ItemVerdict::Missing
        });
    let _ = slot.verdict.set(verdict);
}
```

In `pending_for`, the root branch becomes:

```rust
        let slot = Arc::new(RootSlot::new(full.clone()));
        let _ = jobs.send(Job::Root(Arc::clone(&slot)));
        return Pending::Root(slot);
```

and the new-slot branch builds `let slot = Arc::new(Slot::new(folder.to_string()));`. Update the comment above `split_parent` there to: `// The send results below are ignored: a send fails only once every worker has exited, and the emitter checks any slot nobody claimed.`

Replace `wait_for` with:

```rust
/// The slot's value. If nobody has started the check, the caller does it now (`check`);
/// if a worker is on it, flush the output first, so nothing waits unseen.
fn ready<'s, T>(
    claimed: &AtomicBool,
    value: &'s OnceLock<T>,
    check: impl FnOnce(),
    sink: &mut dyn Sink,
) -> io::Result<&'s T> {
    if value.get().is_none() {
        if claim(claimed) {
            check();
        } else {
            sink.flush()?;
        }
    }
    Ok(value.wait())
}
```

In `emit`, the two pending arms become:

```rust
            Pending::Folder(slot, name) => {
                let folder = ready(
                    &slot.claimed,
                    &slot.verdict,
                    || check_folder(classifier, slot, panicked),
                    sink,
                )?;
                catch_unwind(AssertUnwindSafe(|| {
                    classifier.item_verdict(&slot.folder, folder, name)
                }))
                .unwrap_or_else(|_| {
                    panicked.store(true, Ordering::SeqCst);
                    ItemVerdict::Missing
                })
            }
            Pending::Root(slot) => *ready(
                &slot.claimed,
                &slot.verdict,
                || check_root(classifier, slot, panicked),
                sink,
            )?,
```

Update `emit`'s doc comment to: `/// Writes accepted items in input order, checking any folder no worker has started. A link entry is resolved here, the first time an item names it (see `Classifier::item_verdict`); a panic there counts like one in a worker.`

- [ ] **Step 4: Run the pipeline tests**

Run: `cargo test --lib pipeline`
Expected: PASS, including `worker_panic_is_an_error_not_a_hang` (a panic in a check run by the emitter is caught by `check_folder` the same way).

- [ ] **Step 5: Run the gates**

Run: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`
Expected: all pass.

- [ ] **Step 6: Measure**

Run `cargo build --release` and `./bench/bench-list.ps1 -Path $HOME\.local\share\scoop\apps -Runs 10 -Label claim`. Add the row `| 3. The emitter claims unstarted folder checks | ... |`.

- [ ] **Step 7: Commit**

```bash
git add src/pipeline.rs docs/benchmarks.md
git commit -m "perf: the emitter checks folders no worker has started"
```

---

### Task 5: Flush after 2 ms of quiet (spec change 4)

**Files:**
- Modify: `src/pipeline.rs` (`emit`, a constant, a test)
- Modify: `docs/benchmarks.md` (one row)

**Interfaces:**
- Consumes: `emit` and `ready` from Task 4.
- Produces: `const FLUSH_AFTER: Duration` in `pipeline.rs`.

Background: `emit` flushes the sink every time the item channel is momentarily empty, which on a fast input means very often. The flush exists so a viewer like fzf sees results while the input is slow. After this task it flushes only once nothing has arrived for 2 ms. The `BufWriter` in `WriteSink` still writes by itself whenever its 64 KiB buffer fills, and `ready` still flushes before waiting on a worker.

- [ ] **Step 1: Write the test**

Add to the `tests` module of `src/pipeline.rs` (it already has `IdleAfter`, `config` and `settings`):

```rust
    /// Reports, at each flush, how many items were accepted and how long ago the last one was.
    struct FlushProbe {
        accepted: usize,
        last: std::time::Instant,
        flushes: std::sync::mpsc::Sender<(usize, std::time::Duration)>,
    }

    impl Sink for FlushProbe {
        fn accept(&mut self, _raw: &[u8]) -> io::Result<()> {
            self.accepted += 1;
            self.last = std::time::Instant::now();
            Ok(())
        }
        fn flush(&mut self) -> io::Result<()> {
            let _ = self.flushes.send((self.accepted, self.last.elapsed()));
            Ok(())
        }
    }

    #[test]
    fn waiting_output_is_flushed_soon_after_the_input_pauses() {
        let (tx, rx) = std::sync::mpsc::channel();
        // The run never ends (the input idles forever); the thread is left behind.
        std::thread::spawn(move || {
            let source = FakeSource::default();
            let classifier = Classifier::new(&source, config(r"C:\cloud"));
            let input = io::BufReader::new(IdleAfter(std::io::Cursor::new(
                b"C:\\work\\a.txt\nC:\\work\\b.txt\n".to_vec(),
            )));
            let mut sink = FlushProbe {
                accepted: 0,
                last: std::time::Instant::now(),
                flushes: tx,
            };
            let _ = run(input, &settings(), &classifier, &mut sink);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let (accepted, since_last) = rx
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("no flush with both items within 5 s");
            if accepted == 2 {
                // The target is 2 ms; the limit is loose because CI machines stall.
                assert!(since_last < std::time::Duration::from_millis(500), "{since_last:?}");
                break;
            }
        }
    }
```

- [ ] **Step 2: Run it**

Run: `cargo test --lib pipeline::tests::waiting_output_is_flushed_soon_after_the_input_pauses`
Expected: PASS already (today's code flushes at once). It guards the throttle in Step 3 against delaying output; it is not a red test.

- [ ] **Step 3: Implement the throttle**

In `src/pipeline.rs`:

Change the crossbeam import to `use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError, bounded, select, unbounded};` and add `use std::time::Duration;`.

After `const IN_FLIGHT: usize = 65_536;` add:

```rust
/// How long the emitter waits for more input before flushing what it has. Short enough that
/// a viewer like fzf shows results at once; long enough that a fast input isn't flushed line
/// by line.
const FLUSH_AFTER: Duration = Duration::from_millis(2);
```

In `emit`, replace the `Err(TryRecvError::Empty) => { ... }` arm with:

```rust
            Err(TryRecvError::Empty) => match items.recv_timeout(FLUSH_AFTER) {
                Ok(item) => item,
                Err(RecvTimeoutError::Timeout) => {
                    // The input has paused: show what we have before blocking.
                    sink.flush()?;
                    match items.recv() {
                        Ok(item) => item,
                        Err(_) => break,
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            },
```

- [ ] **Step 4: Run the gates**

Run: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`
Expected: all pass, including the new test and `sink_error_returns_promptly`.

- [ ] **Step 5: Measure**

Run `cargo build --release` and `./bench/bench-list.ps1 -Path $HOME\.local\share\scoop\apps -Runs 10 -Label flush`. Add the row `| 4. Flush after 2 ms of quiet | ... |`.

- [ ] **Step 6: Commit**

```bash
git add src/pipeline.rs docs/benchmarks.md
git commit -m "perf: flush only after the input pauses for 2 ms"
```

---

### Task 6: Reuse the previous line's folder; move records (spec change 5)

**Files:**
- Modify: `src/pipeline.rs` (`read_items`, `pending_for`, two helpers, tests)
- Modify: `docs/benchmarks.md` (one row)

**Interfaces:**
- Consumes: `Slot`, `Job`, `Pending` from Task 4.
- Produces: `fn raw_parent(record: &[u8]) -> Option<(&[u8], &[u8])>`, `struct LastFolder` (crate-private).

Background: fd prints a folder's files together, so most lines have the same folder as the line before. Today every line is decoded, normalized (several allocations) and split before the folder cache is consulted. After this task, a line whose raw bytes up to the last separator equal the previous line's, and whose name part is a plain name, reuses the previous line's slot directly. The folder of `P\N` depends only on `P` when `N` is a plain name; `normalize` treats `.` and `..` specially, and trims trailing `\r`/`\n`, so names made only of those characters are excluded.

- [ ] **Step 1: Write the failing tests**

Add to the `tests` module of `src/pipeline.rs`:

```rust
    #[test]
    fn raw_parent_splits_only_before_plain_names() {
        assert_eq!(
            raw_parent(br"C:\a\b.txt"),
            Some((&br"C:\a"[..], &b"b.txt"[..]))
        );
        assert_eq!(raw_parent(b"C:/a/b.txt"), Some((&b"C:/a"[..], &b"b.txt"[..])));
        assert_eq!(raw_parent(b"b.txt"), None);
        assert_eq!(raw_parent(br"C:\a\.."), None);
        assert_eq!(raw_parent(br"C:\a\."), None);
        assert_eq!(raw_parent(br"C:\a\"), None);
        assert_eq!(raw_parent(b"C:\\a\\.\r"), None);
        assert_eq!(raw_parent(br"C:\a\..."), None);
    }

    #[test]
    fn a_dot_dot_line_never_shares_a_folder_with_its_neighbors() {
        // `C:\cloud\sub\..` is the item `cloud` in `C:\`, outside the sync root, so it passes.
        // `sub\b.txt` has the same raw parent but lives in `C:\cloud\sub`: it must be checked.
        let mut source = FakeSource::default();
        source
            .add(r"C:\cloud\sub\a.txt", FILE)
            .add(r"C:\cloud\sub\b.txt", FILE | OFFLINE);
        let input = b"C:\\cloud\\sub\\..\nC:\\cloud\\sub\\b.txt\nC:\\cloud\\sub\\a.txt\n";
        let (out, counts) = run_with(&source, &[r"C:\cloud"], input, b'\n', false);
        assert_eq!(out, [r"C:\cloud\sub\..", r"C:\cloud\sub\a.txt"]);
        assert_eq!(counts.not_on_disk, 1);
    }

    #[test]
    fn lines_of_one_folder_share_one_check() {
        let mut source = FakeSource::default();
        source
            .add(r"C:\cloud\a.txt", FILE)
            .add(r"C:\cloud\b.txt", FILE | OFFLINE)
            .add(r"C:\cloud\c.txt", FILE);
        let (out, _) = run_with(
            &source,
            &[r"C:\cloud"],
            b"C:\\cloud\\a.txt\nC:/cloud/B.TXT\nC:\\cloud\\c.txt\r\n",
            b'\n',
            false,
        );
        assert_eq!(out, [r"C:\cloud\a.txt", r"C:\cloud\c.txt"]);
        let cloud_listings = source.listed().iter().filter(|p| *p == r"c:\cloud").count();
        assert_eq!(cloud_listings, 1);
    }
```

- [ ] **Step 2: Run them to see them fail**

Run: `cargo test --lib pipeline::tests`
Expected: FAIL to compile, `raw_parent` not found. (`a_dot_dot_line_never_shares_a_folder_with_its_neighbors` and `lines_of_one_folder_share_one_check` pass on today's code once it compiles; they guard Step 3.)

- [ ] **Step 3: Implement**

In `src/pipeline.rs`, add after `Item`:

```rust
/// The previous line's folder, keyed by its raw bytes up to the last separator. fd prints a
/// folder's files together, so most lines reuse it without being normalized.
struct LastFolder {
    parent: Vec<u8>,
    slot: Arc<Slot>,
}
```

Replace `read_items` with:

```rust
fn read_items<R: BufRead>(
    mut input: R,
    job: &ReaderJob,
    items: &Sender<Item>,
    jobs: &Sender<Job>,
) -> io::Result<()> {
    let mut slots: HashMap<String, Arc<Slot>> = HashMap::new();
    let mut last: Option<LastFolder> = None;
    let mut record = Vec::new();
    loop {
        record.clear();
        if input.read_until(job.separator, &mut record)? == 0 {
            return Ok(());
        }
        if record.last() == Some(&job.separator) {
            record.pop();
        }
        if job.separator == b'\n' && record.last() == Some(&b'\r') {
            record.pop();
        }
        if record.is_empty() {
            continue;
        }
        let pending = if job.everything_passes {
            Pending::Ready(ItemVerdict::OnDisk)
        } else {
            pending_for(&record, &job.cwd, &mut slots, &mut last, jobs)
        };
        // Moved, not copied: the next line starts a new buffer.
        let raw = std::mem::take(&mut record);
        if items.send(Item { raw, pending }).is_err() {
            return Ok(());
        }
    }
}
```

Replace `pending_for` with:

```rust
fn pending_for(
    record: &[u8],
    cwd: &str,
    slots: &mut HashMap<String, Arc<Slot>>,
    last: &mut Option<LastFolder>,
    jobs: &Sender<Job>,
) -> Pending {
    let split = raw_parent(record);
    if let (Some((parent, name)), Some(previous)) = (split, last.as_ref())
        && previous.parent == parent
    {
        return Pending::Folder(Arc::clone(&previous.slot), name_key(name));
    }
    *last = None;
    let text = String::from_utf8_lossy(record);
    let Some(full) = normalize(&text, cwd) else {
        return Pending::Ready(ItemVerdict::Missing);
    };
    // The send results below are ignored: a send fails only once every worker has exited,
    // and the emitter checks any slot nobody claimed.
    let Some((folder, name)) = split_parent(&full) else {
        // A drive root has no parent to list. Roots are rare, so they aren't cached.
        let slot = Arc::new(RootSlot::new(full.clone()));
        let _ = jobs.send(Job::Root(Arc::clone(&slot)));
        return Pending::Root(slot);
    };
    let key = folder.to_lowercase();
    let slot = if let Some(slot) = slots.get(&key) {
        Arc::clone(slot)
    } else {
        if slots.len() >= SLOT_CACHE_CAP {
            slots.clear();
        }
        let slot = Arc::new(Slot::new(folder.to_string()));
        slots.insert(key, Arc::clone(&slot));
        let _ = jobs.send(Job::Folder(Arc::clone(&slot)));
        slot
    };
    if let Some((parent, _)) = split {
        *last = Some(LastFolder {
            parent: parent.to_vec(),
            slot: Arc::clone(&slot),
        });
    }
    Pending::Folder(slot, name.to_lowercase())
}

/// Splits a raw line at its last separator (`\` or `/`) when the part after it is a plain
/// name, so the line's folder depends only on the part before. Names made only of `.`, `\r`
/// and `\n` don't count: `normalize` treats `.` and `..` as steps and trims a trailing
/// `\r`/`\n`, so such a line's folder is not the part before.
fn raw_parent(record: &[u8]) -> Option<(&[u8], &[u8])> {
    let cut = record.iter().rposition(|&byte| byte == b'\\' || byte == b'/')?;
    let (parent, name) = (&record[..cut], &record[cut + 1..]);
    name.iter()
        .any(|&byte| !matches!(byte, b'.' | b'\r' | b'\n'))
        .then_some((parent, name))
}

/// The lowercase item name `normalize` and `split_parent` would give for a plain name.
/// Splitting at an ASCII separator never cuts a UTF-8 sequence, so decoding the name alone
/// gives the same text as decoding the whole line.
fn name_key(name: &[u8]) -> String {
    String::from_utf8_lossy(name)
        .trim_end_matches(['\r', '\n'])
        .to_lowercase()
}
```

- [ ] **Step 4: Run the pipeline tests**

Run: `cargo test --lib pipeline`
Expected: PASS, every test.

- [ ] **Step 5: Run the gates**

Run: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`
Expected: all pass.

- [ ] **Step 6: Measure**

Run `cargo build --release` and `./bench/bench-list.ps1 -Path $HOME\.local\share\scoop\apps -Runs 10 -Label reuse`. Add the row `| 5. Reuse the previous line's folder; move records | ... |`.

- [ ] **Step 7: Commit**

```bash
git add src/pipeline.rs docs/benchmarks.md
git commit -m "perf: reuse the previous line's folder and move records"
```

---

### Task 7: Final benchmarks against the targets, and docs

**Files:**
- Modify: `docs/benchmarks.md`, `docs/spec.md` (status line), `docs/perf-spec.md` (status line)

**Interfaces:**
- Consumes: the release build after Tasks 1 to 6; `bench/bench.ps1` (fd piped into ondisk, unchanged).

- [ ] **Step 1: Run both benchmarks**

Run:
```powershell
cargo build --release
./bench/bench-list.ps1 -Path $HOME\.local\share\scoop\apps -Runs 30 -Label final
./bench/bench.ps1 -Path $HOME\.local\share\scoop\apps -Runs 30
```
Also measure the fair pipe baseline the targets are defined against, fd piped into findstr, with the same hyperfine settings:
```powershell
$fd = "fd -t f --hidden --no-ignore . `"$HOME\.local\share\scoop\apps`""
hyperfine --shell default --warmup 2 --runs 30 -n 'fd | findstr pass-through' "$fd | findstr /v /c:zzzzqq"
```

- [ ] **Step 2: Write the results into `docs/benchmarks.md`**

Below the "Performance work" table, add a `### Final results` subsection with:
1. The 30-run saved-list table (from `%TEMP%\ondisk-bench-final.md`).
2. The 30-run `bench.ps1` table (from `docs/benchmarks-raw.md`) plus the `fd | findstr` row.
3. The targets, each with its numbers, as "met" or "missed": nothing under a sync root under 10% over `fd | findstr`; everything under a sync root under 60% over `fd | findstr`. Overhead = (ondisk row − `fd | findstr`) / `fd | findstr`.

Keep the v1 section above it as it is: it is the record of v1.

- [ ] **Step 3: Update the status lines**

- `docs/spec.md`: the status line becomes `Status: v1 implemented; performance work done (see docs/benchmarks.md).` If a target is still missed, write `Status: v1 implemented; after the performance work, <which target> is still missed (see docs/benchmarks.md).`
- `docs/perf-spec.md`: the status line becomes `Status: implemented (2026-12-14); results in docs/benchmarks.md.`

- [ ] **Step 4: Commit**

```bash
git add docs/benchmarks.md docs/spec.md docs/perf-spec.md
git commit -m "docs: performance results"
```

Report the target outcome in your status. If either target is missed, the spec says to stop and bring the numbers to the user for a decision; say so plainly in the report.
