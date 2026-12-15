# ondisk performance: spec

Status: implemented (2026-12-14); targets missed and kept as goals; results in docs/benchmarks.md.

## Problem

v1 misses its overhead targets (docs/benchmarks.md). On the 151,543-path scoop tree, with the path
list read from a file so fd and the pipe are out of the picture:

| Run | Time |
|---|---|
| `copy` of the list to NUL | 31 ms |
| `findstr` pass-through | 76 ms |
| ondisk, default 20 threads | 546 ms |
| ondisk, `-j 1` | 662 ms |

Nothing is listed on this tree (no sync roots under it), so all of that time is overhead.

## Where the time goes

A samply profile of the run above:

- The folder workers spend about 82% of their samples in `NtQueryAttributesFile`, the kernel call
  behind `GetFileAttributesW`. ondisk makes one such call per distinct folder, ancestors included
  (25,346 on this tree), to detect links and cloud folders (Decision A).
- The main (emitter) thread spends about 74% of its samples waiting for those results.
- More threads barely help: per-folder attribute reads contend inside the file system stack.

Measured on the same 17,266 folders:

| Threads | One `GetFileAttributesW` per folder | List each parent folder once (3,622 listings) |
|---|---|---|
| 1 | 402 ms | 192 ms |
| 2 | 234 ms | 101 ms |
| 4 | 138 ms | 57 ms |
| 8 | 216 ms | 39 ms |
| 20 | 237 ms | 52 ms |

A listing returns every child folder's attributes and reparse tag at once, so learning a folder's
attributes from its parent's listing costs 3 to 6 times less. This is what the original spec
proposed for Decision A; v1 replaced it with one read per folder.

## Changes, in order

Each change is measured on its own (same tree, same script) and kept only if it helps.

1. Folder attributes from the parent's listing. A folder's attributes come from a cached listing
   of its parent instead of `GetFileAttributesW`. The safety rule is unchanged: a folder whose own
   attributes (or an ancestor's) carry a not-local bit is never listed, so its children are judged
   cloud without being looked at. The cache keeps only child folders and is bounded like the
   folder-info cache. A listing made for a verdict fills it too. When the parent can't be listed,
   or its listing doesn't show the name (a short 8.3 name, a folder created a moment ago), the
   folder's own attributes are read as before. Drive roots are judged as now, with no read.
2. Fewer threads by default for folder checks: `min(logical CPUs, 8)`, since listings stop
   scaling past about 8 threads and attribute reads past about 4. `-x` still runs as many commands
   at once as there are logical CPUs, as fd does. `-j` sets both, as before.
3. The emitter stops waiting on hand-offs. When the item at the front of the line belongs to a
   folder no worker has started on, the emitter checks that folder itself instead of waiting.
   Workers skip a folder someone has already claimed. (Deciding on the reader thread, the first
   idea, doesn't work: the reader is detached so it can't hold the classifier.) Measured, it gave
   no gain, so it was taken out again (see docs/benchmarks.md).
4. Flush less. The emitter flushes when its buffer fills or after 2 ms with nothing to emit,
   instead of every time the queue is momentarily empty. fzf still sees results within 2 ms.
5. Less work per line: reuse the previous line's folder when consecutive lines share the same
   parent bytes (fd prints a folder's files together), and move each record instead of copying it.

## Targets

Keep the spec's targets, measured against the fair baseline (fd piped into a pass-through
program), on the scoop tree:

- Nothing under a sync root: under 10% over the baseline.
- Everything under a sync root: under 60% over the baseline.

If change 1 to 5 still miss them, report the numbers and stop for a decision.

## Not changing

- The safety rules, the verdicts and what every existing test proves. Tests that assert no folder
  at all was listed now assert that the cloud folder, or the folder being judged, was not listed,
  since parents of local folders are now listed.
- Decision A itself, `--all-paths` and the known limits.

## Testing

Every change keeps the full suite, clippy and fmt green. New tests:

- A fake-source test proving folder attributes come from the parent listing (no `attributes` call
  for a non-root folder) and that a cloud parent is still never listed.
- A pipeline test proving the emitter checks a folder no worker has taken, and that a worker
  skips a folder that is already claimed (removed with change 3).
- The flush throttle: output that is waiting gets flushed soon after the input pauses
  (a watchdog test with a generous limit, since CI timing varies).
- Reusing the previous line's folder: a line whose name is `..` never shares a folder with its
  neighbors.

Benchmarks: a new script, `bench/bench-list.ps1`, times ondisk on a saved path list (no fd and no
pipe in the timing) after each change. `bench/bench.ps1` runs once at the end. Both go into
`docs/benchmarks.md`.
