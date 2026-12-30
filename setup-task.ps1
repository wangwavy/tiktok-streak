[CmdletBinding(DefaultParameterSetName = 'Install')]
param(
    [Parameter(ParameterSetName = 'Remove')]
    [switch]$Remove,

    [Parameter(ParameterSetName = 'Status')]
    [switch]$Status
)

$ErrorActionPreference = "Stop"

$repoDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$exePath = Join-Path $repoDir "target\release\tiktok-streak.exe"
if (-not (Test-Path $exePath)) {
    throw "Release binary not found at $exePath. Run 'cargo build --release' first."
}

if ($Remove) {
    & $exePath --dir $repoDir schedule remove
} elseif ($Status) {
    & $exePath --dir $repoDir schedule status
} else {
    & $exePath --dir $repoDir schedule install
}
exit $LASTEXITCODE
