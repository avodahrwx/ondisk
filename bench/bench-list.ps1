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
