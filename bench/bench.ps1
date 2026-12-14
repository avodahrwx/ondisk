#Requires -Version 7
<#
.SYNOPSIS
Times fd alone against fd piped through ondisk, with hyperfine.
.PARAMETER Path
A large folder tree to search (about 150k files is a good size).
#>
param(
    [Parameter(Mandatory)][string]$Path,
    [int]$Runs = 10
)
Set-StrictMode -Version Latest

if (-not (Get-Command hyperfine -ErrorAction Ignore)) { throw 'hyperfine is not installed' }
$ondisk = (Resolve-Path (Join-Path $PSScriptRoot '..\target\release\ondisk.exe')).Path
$fd = "fd -t f --hidden --no-ignore . `"$Path`""
$out = Join-Path $PSScriptRoot '..\docs\benchmarks-raw.md'

hyperfine --shell default --warmup 2 --runs $Runs --export-markdown $out `
    -n 'fd alone' $fd `
    -n 'ondisk, nothing under a sync root' "$fd | `"$ondisk`"" `
    -n 'ondisk --all-paths (Decision B)' "$fd | `"$ondisk`" --all-paths" `
    -n 'ondisk, everything under a sync root' "$fd | `"$ondisk`" --sync-root `"$Path`""
