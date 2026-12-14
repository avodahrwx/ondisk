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

The numbers are noisy: fd alone varies by about 135 ms between runs, and a first 10-run pass gave
648 ms, 1158 ms and 1001 ms for the three ondisk rows. The ordering was the same in both passes.

## Targets from the spec

- Under 10% overhead with nothing under a sync root: missed. +89% (765 ms against 404 ms).
- Under 60% overhead with everything under a sync root: missed. +176% (1117 ms against 404 ms).
- Decision A against `--all-paths`: about 29% faster (766 ms against 1078 ms), 0.31 s saved. With
  everything under a sync root, ondisk is no faster than `--all-paths`, as expected.

A likely cause, not measured: the tree holds many junctions (scoop's `current` folders), and each costs an open to resolve.
No tuning was done in this task.
