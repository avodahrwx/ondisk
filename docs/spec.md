# ondisk: design spec

Status: v1 implemented; after the performance work, both overhead targets are still missed (see docs/benchmarks.md).

## Problem

Tools that walk the file system (fd, rg, image converters, tag editors) can't tell a real file from
a cloud placeholder. Reading a placeholder (OneDrive, iCloud and Dropbox on Windows) makes the sync
client download it. A broad search or batch job over a folder tree can then pull gigabytes from the
cloud and fill the disk.

`ondisk` is a small, fast filter. It takes a list of paths from any tool and passes on only the
ones whose data is fully on the local disk.

## Goals

- Never cause a download, a hydration, or a fetch of a folder listing from the cloud.
- Work with any tool that lists paths (fd, `rg --files`, `es.exe`, `git ls-files`, `dir /b /s`) and
  hand the result to any tool that consumes paths.
- Keep overhead small next to fd's own walk, from one path up to millions.
- Stream: the first result comes out as soon as it is known, so fzf stays responsive.
- One static binary with no runtime dependencies. Works the same from PowerShell, Git Bash and cmd.

## Non-goals (v1)

- Walking the file system itself. fd does that better and in parallel; `ondisk` only filters.
- macOS (`SF_DATALESS`) and Linux FUSE providers. They come later, behind the same interface.
- Google Drive for desktop. It uses its own virtual drive, not the Cloud Files API, and sets none of
  the attributes below. Documented as a known gap.
- Downloading, pinning or freeing files. `attrib +p/-p/+u` already does that.

## Background: how a file is marked as not on disk

Measured 2026-12-14 with a C# prototype on Windows 11. Sources are listed at the end.

| Attribute | Value | Meaning |
|---|---|---|
| `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS` | `0x00400000` | File: not all data is local; reading it fetches the rest. Folder: some entries are virtual; listing it fetches them. |
| `FILE_ATTRIBUTE_RECALL_ON_OPEN` | `0x00040000` | Opening the item fetches it (older providers, folders not yet populated). |
| `FILE_ATTRIBUTE_OFFLINE` | `0x00001000` | Data is on offline storage (HSM, older OneDrive). |

Reading attributes never triggers a recall. An item counts as on disk when none of these three bits
is set. The pinned and unpinned bits (`0x80000`/`0x100000`) record what the user asked the provider to
keep, so `ondisk` ignores them. A partly hydrated file keeps `RECALL_ON_DATA_ACCESS` and is excluded.

### Cost of checking (151,545 files, scoop\apps, warm cache)

| Method | Total | Per file |
|---|---|---|
| fd alone (walk + print) | 509 ms | 3.4 µs |
| `GetFileAttributesW` on each path, compiled, parallel | 2,016 ms | 13 µs |
| List each parent folder once, read attributes from the listing, parallel | 261 ms | 1.7 µs |

Checking path by path costs four times fd's entire run. Listing each parent folder once costs
about half of it, and nothing at all for folders known to be outside every sync root (see Decision).

## Interface

```text
ondisk [OPTIONS]                          filter: read paths on stdin
ondisk [OPTIONS] -- <lister> [ARGS...]    run a lister and filter its output
```

The second form makes wrappers one-liners: `lfd` is `ondisk -- fd`.

### Options

| Option | Meaning |
|---|---|
| `-0`, `--null` | Paths are NUL-separated on input and output (default: newline; CRLF accepted). |
| `--print0` | NUL-separated output only (for `xargs -0` after a newline-based lister). |
| `-v`, `--invert` | Print only the items that are *not* on disk (what would have been skipped). |
| `-x`, `--exec <cmd> [args]` | Run `cmd` once per local file, in parallel (fd-style `{}` placeholders). |
| `-X`, `--exec-batch <cmd> [args]` | Run `cmd` with as many local files per call as fit in a Windows command line (32,767 chars). |
| `-j`, `--threads <n>` | Threads for folder checks and `-x`. Default: logical CPUs for `-x`, and logical CPUs up to 8 for folder checks. |
| `--all-paths` | Check every path, not only those under a registered sync root (see Decision). |
| `--remote <keep\|skip>` | What to do with paths on network drives (default `keep`). |
| `--stats` | On exit, print to stderr: paths in, passed, skipped, folders listed for a verdict, parents listed, attribute reads, links followed, time. |

Placeholders for `-x`/`-X` follow fd: `{}` path, `{/}` file name, `{//}` parent folder, `{.}` path
without extension, `{/.}` file name without extension.

### Behavior

- Output strings are the input strings, unchanged (relative stays relative, `/` stays `/`). Paths are
  resolved against the current folder only to check them.
- Order is kept. Folder listings run ahead in parallel; output waits for its own result, so a
  sorted input (`git ls-files`, `fd -j1`) stays sorted.
- Folders in the input (`fd -t d`) are checked the same way: a folder with any of the three bits is
  dropped, because listing it would fetch entries.
- A path that no longer exists, or can't be read, is dropped and counted (`--stats`). It's never an
  error, since listers race with the file system.
- Lister exec flags are refused. With `-- fd ...`, `ondisk` refuses `-x`/`-X`/`--exec`/`--exec-batch`
  in fd's arguments and names its own `-x`/`-X` instead. fd would run the command before the filter.
  This is the only lister-specific rule (a small table, so `rg`/`es` can be added).
- Exit code: the lister's exit code if it failed, else `1` on an `ondisk` error, `0` otherwise.
  Exec failures follow fd: `1` if any command failed.

### Examples

```powershell
fd -e jpg . ~\Pictures | ondisk -X magick mogrify -resize 50% {}
rg --files -g '*.md' ~ | ondisk -X rg -n 'TODO'                 # rg reads only local files
lfd -e flac . ~\Music | fzf                                     # lfd = ondisk -- fd
es ext:flac | ondisk -x metaflac --show-tag=ARTIST {}
ondisk -v -- fd . ~\OneDrive                                    # what is cloud-only?
```

## Design

### Pipeline

```text
stdin / lister stdout
   │  reader thread: split lines, keep raw bytes, resolve to an absolute key
   ▼
classify(path) ──► outside every sync root? ──► PASS (no system call)
   │ inside
   ▼
folder cache: parent folder ─► listing task (worker pool, once per folder)
   │                              FindFirstFileExW(FindExInfoBasic, LARGE_FETCH)
   │                              → { name → attributes }
   ▼
ordered emitter: wait for the item's folder result; pass/skip; write or queue for -x/-X
```

### Sync roots

Read once at startup from
`HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager\*\UserSyncRoots`,
value named by the current user's SID (sub-millisecond). This finds OneDrive, iCloud Drive, iCloud
Photos, Dropbox and any other Cloud Files provider. The roots are stored canonical (case-folded, `\`, no trailing separator) and
matched on whole path components.

### Decision: which paths get checked

The prefix test is free, but it is lexical: a path that reaches a sync root through a junction,
symlink or `subst` drive doesn't start with the root's path. Dotfile managers that link config
folders with junctions make this common.

- A. Check folders under a sync root, plus folders whose path has a reparse point.
  A folder's attributes come from one listing of its parent, which serves every sibling and is
  cached (ancestors included, each judged once); `GetFileAttributesW` is the fallback when the
  parent can't be listed. The attributes find links and not-local bits. A parent is listed only
  after it is known to be local, not cloud and not remote. A folder reached through a reparse point is checked like a
  sync-root folder. Listings happen only where needed.
- B. Check every folder. Always correct and simplest. Costs about 1.7 µs per file (+50% of an
  fd run on large trees).
- C. Prefix test only. Fastest, but misses junctions. Only behind a flag.

Decided (2026-12-14): A by default, with `--all-paths` (B) as the escape hatch. The benchmark
below records what A saves over B.

### Folder listing

`FindFirstFileExW` with `FindExInfoBasic` (skips 8.3 names) and `FIND_FIRST_EX_LARGE_FETCH`, or
`NtQueryDirectoryFile` with a 64 KiB buffer if measurably faster. Both return attributes in the
listing buffer, with no per-file open. A parent folder that itself has one of the three bits is
never listed; everything under it is reported not on disk without touching it.

Three caches are used, each cleared when full: 256 folder listings (results waiting for the emitter),
65,536 entries of folder info (attributes, cloud state, resolved links), and the child folders of
65,536 folders (names and attributes, filled by one listing of each folder, even when it is
requested from several threads at once). fd prints each folder's
files close together, so the hit rate is high even with small caches.

### Network drives

Drive type is looked up once per volume (`GetDriveTypeW`). `--remote skip` drops remote paths;
`keep` (the default, decided 2026-12-14) passes them without checks, since SMB has no placeholders.

## Implementation

- Rust stable, Windows target first. Crates: `windows-sys` (Win32), `lexopt` (argument parsing,
  fast startup), `crossbeam-channel`. No async runtime.
- Strict: `#![deny(unsafe_op_in_unsafe_fn)]`, `clippy::pedantic` as warnings, `-D warnings` in CI.
  `unsafe` lives only in one `sys` module behind a safe API.
- A seam for tests: `trait AttributeSource { fn list(&self, dir) -> Listing; fn sync_roots(&self) }`;
  the real one calls Win32, tests use an in-memory fake.

## Testing

- Unit tests on the fake: classification, order preservation, folder cache, `-x`/`-X` batching at
  the 32,767-character limit, CRLF and NUL input, relative paths, lister exec-flag refusal.
- Integration tests with real placeholders: register a temporary sync root with the
  `cloud-filter` crate (a safe Cloud Filter API wrapper), create hydrated, dehydrated and partial
  placeholders plus an unpopulated folder, and check that `ondisk` passes only the hydrated ones.
  The test provider fails every fetch callback, so any recall fails the test.
  Runs on Windows CI (NTFS).
- Benchmarks (`hyperfine`) on a fixed tree of about 150k files, 0% / 1% / 100% under a sync root:
  `fd` vs `fd | ondisk` (A and B). Target: under 10% overhead at 0%, under 60% at 100%.

## Known limits

- `ondisk` can't protect the walk itself. If a sync folder's listing isn't local, fd's walk fetches
  it (names and metadata, no file data) before `ondisk` sees anything. OneDrive keeps its whole tree local,
  so this is rare. The full fix is in the walker (below).
- Other programs (antivirus, Windows Search, thumbnailers) can still hydrate files; out of scope.
- Items in folders that aren't checked (outside every sync root and not reached through a link)
  aren't looked at one by one, so a symbolic link or junction there that leads into a sync root is
  passed. `--all-paths` closes this.
- A loopback admin share (`\\localhost\C$\...`) counts as a network path, even when it reaches a
  sync root on this machine. Use `--remote skip`, or the local path.
- Link targets are matched against sync roots as written in the link. A target written with 8.3
  short names (`C:\Users\LONGNA~1\...`) doesn't match a sync root's long name; its cloud bits are
  still read, but its folder isn't listed unless `--all-paths` is given.
- When sync roots are registered, ondisk lists each ancestor folder of the input once to learn
  its child folders' attributes, outside sync roots too. A path under a folder with very many
  entries pays for one large listing instead of one attribute read; the result is cached.

## Later

- Propose a placeholder-skip option for BurntSushi's `ignore` crate, the walker under both fd and
  rg, which would also fix the walk. In ripgrep #1218 BurntSushi said he would reconsider skipping
  sync folders given research into a contained way to do it. Open an issue to discuss first.
- macOS: `SF_DATALESS` from `stat`.
- Scoop manifest and a DotForge `Tools/ondisk.json` with the `lfd` wrapper.

## Changes made while implementing

- Decision A resolves links instead of listing every linked folder. A folder with the reparse-point
  bit has its link target read from its reparse data (`FSCTL_GET_REPARSE_POINT` on the link itself,
  opened with `FILE_FLAG_OPEN_REPARSE_POINT`, attribute-only access and `FILE_FLAG_OPEN_NO_RECALL`),
  one hop at a time, and it is checked only if the target is inside a sync root. The link is never
  followed by Windows, so a link to a network share never contacts the server. A `subst` drive is
  resolved the same way through `QueryDosDeviceW`. Junctions that lead elsewhere (scoop's `current`
  folders, dotfile links) cost one open each and are never listed.
- `--sync-root <path>` (repeatable) adds sync roots the registry doesn't know about.
- `-v` can't be combined with `-x`/`-X`: it would run commands on files that aren't on disk.
- Missing paths are dropped only in checked folders; elsewhere nothing is looked up, so they pass.
- `-X` uses an 8,191-character limit for `.bat`/`.cmd` programs, which run through cmd.exe. Rust
  only finds a batch file by its full name, so `-x npm.cmd`, not `-x npm`.
- When the output reader goes away (`ondisk | head`), ondisk exits with 0.
- A link or `subst` drive that leads to a folder carrying a not-local bit is itself treated as not on
  disk, and every link that isn't already known to be cloud is followed, including links inside a
  sync root. A folder whose attributes can't be read is never listed when it needs a check.
- Folder listing stops with an error (instead of a silently short listing) when `FindNextFileW`
  fails for any reason other than "no more files".
- A crash in a folder check ends the run with an error instead of hanging, and a closed output
  (`ondisk | head`) returns at once without waiting for more input.
- Options that take no value reject `--name=value`; `-j` takes 1 to 512. On an error after the
  lister has started, ondisk stops and reaps it.
- With `-X`, `.bat`/`.cmd` programs are costed with the quoting Rust uses for them (every argument
  quoted, plus the `cmd.exe /e:ON /v:OFF /d /c` wrapper).
- A sync root registered with no provider running keeps `RECALL_ON_DATA_ACCESS` until the provider
  populates it; ondisk then treats its whole tree as not on disk. Real providers populate their
  roots (OneDrive and iCloud roots measured at 0x431 on the development machine), and the opt-in
  placeholder test marks its root populated for the same reason.
- A junction or symbolic link given as an item, in a folder that is checked, is judged by where it
  leads: the target's own bits and its folders' bits. Links are told apart by their reparse tag
  (symbolic link or mount point), never by the reparse-point bit, which cloud placeholders carry too.
  A link is resolved only when an input line names it, and the result is cached. A link whose target
  can't be read counts as missing, and so does a chain of more than 32 links.
- A folder on a network share, reached directly, through a link or through a `subst` drive, follows
  `--remote`, and nothing below it is read. Nothing under a cloud folder is read either.
- A drive root given as an item (`S:\`) is judged by its folder info, so a `subst` drive onto a cloud
  folder counts as not on disk.
- `\\.\`, `\\?\` and `\??\` prefixes are aliases of the plain path and are checked like it. A
  device or volume path (`\\?\Volume{GUID}\...`) can't be matched against sync roots, so it counts
  as missing: it's dropped, and `-v` doesn't print it.
- Commands run by `-x`/`-X` get no stdin, so they can't read ondisk's own input.

## Decisions (2026-12-14)

1. Name: `ondisk`.
2. Which paths get checked: A (sync roots plus folders reached through a reparse point).
3. `--remote` default: `keep`.
4. Repository: public on GitHub (avodahrwx) from the start.

## Sources

- MS-FSCC 2.6 File Attributes: https://learn.microsoft.com/openspecs/windows_protocols/ms-fscc/ca28ec38-f155-4768-81d6-4bfeb8586fc9
- Placeholder guidance for minifilters: https://learn.microsoft.com/windows-hardware/drivers/ifs/placeholders_guidance
- OneDrive Files On-Demand states: https://learn.microsoft.com/en-us/OneDrive/files-on-demand-windows
- ripgrep #705 (OneDrive placeholders): https://github.com/BurntSushi/ripgrep/issues/705
- ripgrep #1218 (skip sync folders; asks for this research): https://github.com/BurntSushi/ripgrep/issues/1218
- Everything 1.5 U/P/M attributes: https://voidtools.com/forum/viewtopic.php?p=40187
