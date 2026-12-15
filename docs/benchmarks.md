# Benchmarks

Date: 2026-12-14
Machine: 12th Gen Intel Core i7-12700KF, Windows 11 build 26300
Tree: `~\.local\share\scoop\apps`, 151,544 files
Command: `./bench/bench.ps1 -Path $HOME\.local\share\scoop\apps -Runs 30` (release build, 2 warmup runs)

| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `fd alone` | 404.4 ± 135.1 |  |  |
| `ondisk, nothing under a sync root` | 765.5 ± 204.0 | +89.3% | (1.9x slower) |
| `ondisk --all-paths (Decision B)` | 1077.9 ± 246.6 | +166.6% | (2.7x slower) |
| `ondisk, everything under a sync root` | 1116.5 ± 247.0 | +176.1% | (2.8x slower) |

The numbers are noisy: fd alone varies by about 135 ms between runs. A first 10-run pass gave 397 ms
for fd alone and 648 ms, 1158 ms and 1001 ms for the three ondisk rows. In both passes fd alone is
fastest and "nothing under a sync root" is the fastest ondisk row. The other two ondisk rows swap
places between passes and can't be told apart within the noise.

hyperfine runs the commands through the default shell (cmd.exe). "fd alone" writes to hyperfine's
null output, while the ondisk rows write through a pipe into a second process, so the overhead
figures include the pipe and the second process. The same tree with fd piped to a pass-through
consumer (`findstr /v /c:zzzzqq`, 10 runs) took about 441 ms, against about 404 ms for fd alone.

The machine has registered sync roots (OneDrive, iCloud), so the "nothing under a sync root" row
includes one attribute read per folder. On a machine with no sync roots ondisk takes a faster path
that checks nothing.

One ondisk run on this tree reported: 151,544 paths in, 0 folders listed, 24,800 attribute reads
(one per folder, for link detection), 0 links followed.

## Targets from the spec

- Under 10% overhead with nothing under a sync root: missed. +89% (765 ms against 404 ms).
- Under 60% overhead with everything under a sync root: missed. +176% (1117 ms against 404 ms).
- Decision A against `--all-paths`: 766 ms against 1078 ms in the 30-run pass, about 29% or 0.31 s
  faster. The spread of each row is as large as that difference, so treat it as an estimate. With
  everything under a sync root, ondisk was about as slow as `--all-paths`, within the noise.

Per-folder attribute reads for link detection and per-line work in the pipeline are the likely
costs; profiling is needed. No tuning was done in this task.

## Performance work

Each row is one step of `docs/perf-spec.md`, measured with
`./bench/bench-list.ps1 -Path $HOME\.local\share\scoop\apps -Runs 10 -Label <step>` on a release
build. The path list is read from a file and the output is discarded, so fd and the pipe are not
in these times. findstr is the floor: it reads and writes every line and does nothing else.

| Step | findstr [ms] | Nothing under a sync root [ms] | --all-paths [ms] | Everything under a sync root [ms] | Stats, nothing under a sync root |
|---|---:|---:|---:|---:|---|
| v1 (d0134e3) | 29 | 301 | 534 | 545 | 0 folders listed, 25311 attribute reads, 0 links followed |
| 1. Folder attributes from the parent's listing | 32 | 207 | 324 | 353 | 0 folders listed, 3622 parents listed, 0 attribute reads, 0 links followed |
| 2. At most 8 folder threads by default | 29 | 162 | 285 | 288 | 0 folders listed, 3622 parents listed, 0 attribute reads, 0 links followed |
| 3. The emitter claims unstarted folder checks | 29 | 160 | 286 | 290 | 0 folders listed, 3622 parents listed, 0 attribute reads, 0 links followed |
| 4. Flush after 2 ms of quiet | 29 | 159 | 268 | 357 | 0 folders listed, 3622 parents listed, 0 attribute reads, 0 links followed |
| 5. Reuse the previous line's folder; move records | 32 | 119 | 273 | 264 | 0 folders listed, 3623 parents listed, 0 attribute reads, 0 links followed |

Step 3 gave no gain. On the finished branch, 30 runs each, the emitter claiming checks measured
108.9 ± 15.2 ms against 105.8 ± 6.5 ms without it (nothing under a sync root), and
281.9 ± 64.3 ms against 273.3 ± 33.4 ms (everything under a sync root). It was taken out again.

### Final results

Measured on the finished branch with 30 runs per row, a release build, and the scoop apps tree
(about 151,600 paths).

Saved list (`./bench/bench-list.ps1 -Path $HOME\.local\share\scoop\apps -Runs 30 -Label final`).
The path list is read from a file and the output is discarded.

| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `findstr pass-through` | 41.6 ± 19.6 |  |  |
| `ondisk, nothing under a sync root` | 112.6 ± 15.6 | +170.8% | (2.7x slower) |
| `ondisk --all-paths` | 287.4 ± 33.5 | +591.4% | (6.9x slower) |
| `ondisk, everything under a sync root` | 287.9 ± 26.8 | +592.6% | (6.9x slower) |

Pipe (`./bench/bench.ps1 -Path $HOME\.local\share\scoop\apps -Runs 30`, fd piped into ondisk),
plus fd piped into findstr, the baseline the targets are defined against
(`hyperfine --shell default --warmup 2 --runs 30`).

| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `fd alone` | 282.3 ± 36.2 |  |  |
| `fd \| findstr pass-through` | 296.5 ± 45.0 |  |  |
| `ondisk, nothing under a sync root` | 350.7 ± 40.0 | +24.2% (against fd alone) |  |
| `ondisk --all-paths (Decision B)` | 536.0 ± 60.6 | +89.9% (against fd alone) | (1.9x slower) |
| `ondisk, everything under a sync root` | 529.1 ± 55.3 | +87.5% (against fd alone) | (1.9x slower) |

Targets, with overhead taken as (ondisk row - `fd | findstr`) / `fd | findstr`, using the
296.5 ms baseline:

- Under 10% overhead with nothing under a sync root: missed. 350.7 ms is 54.2 ms over 296.5 ms,
  +18.3%.
- Under 60% overhead with everything under a sync root: missed. 529.1 ms is 232.6 ms over
  296.5 ms, +78.4%.

For context, on the saved list ondisk with nothing under a sync root is 71.0 ms over the findstr
floor (112.6 ms against 41.6 ms). The targets are judged on the pipe benchmark above. The spread
of each row (σ of 40 to 55 ms on the pipe rows) is comparable to the gap between the 10% target
and the measured 18.3%, so the first miss is small relative to the noise; the second is outside it.

Both targets stay as goals. The results above were accepted on 2026-12-14.
