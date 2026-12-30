[CmdletBinding(DefaultParameterSetName = 'Install')]
param(
    [Parameter(ParameterSetName = 'Remove')]
    [switch]$Remove,

    [Parameter(ParameterSetName = 'Status')]
    [switch]$Status
)

$ErrorActionPreference = "Stop"

$repoDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$exePath = Join-Path $repoDir "tiktok-streak.exe"
if (-not (Test-Path $exePath)) {
    $exePath = Join-Path $repoDir "target\release\tiktok-streak.exe"
}
if (-not (Test-Path $exePath)) {
    throw "Release binary not found next to setup-task.ps1 or at target\release\tiktok-streak.exe. Run 'cargo build --release' first."
}

if ($Remove) {
    & $exePath --dir $repoDir schedule remove
} elseif ($Status) {
    & $exePath --dir $repoDir schedule status
} else {
    & $exePath --dir $repoDir schedule install
}
exit $LASTEXITCODE
