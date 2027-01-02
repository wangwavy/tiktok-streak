[CmdletBinding(DefaultParameterSetName = 'Install')]
param(
    [Parameter(ParameterSetName = 'Remove')]
    [switch]$Remove,

    [Parameter(ParameterSetName = 'Status')]
    [switch]$Status,

    [Parameter(ParameterSetName = 'Install')]
    [Parameter(ParameterSetName = 'Remove')]
    [switch]$Force
)

$ErrorActionPreference = "Stop"

$repoDir = (Split-Path -Parent $MyInvocation.MyCommand.Path)
if ($repoDir.Length -gt 3) {
    $repoDir = $repoDir.TrimEnd('\')
}
$exePath = Join-Path $repoDir "tiktok-streak.exe"
if (-not (Test-Path -LiteralPath $exePath)) {
    $exePath = Join-Path $repoDir "target\release\tiktok-streak.exe"
}
if (-not (Test-Path -LiteralPath $exePath)) {
    $fromPath = Get-Command tiktok-streak.exe -ErrorAction SilentlyContinue
    if ($fromPath) {
        $exePath = $fromPath.Source
    }
}
if (-not (Test-Path -LiteralPath $exePath)) {
    throw "tiktok-streak.exe not found next to setup-task.ps1, at target\release\tiktok-streak.exe, or in PATH. Run 'cargo install --path . --locked' or 'cargo build --release' first."
}

$extra = @()
if ($Force) {
    $extra += '--force'
}

if ($Remove) {
    & $exePath --dir $repoDir schedule remove @extra
} elseif ($Status) {
    & $exePath --dir $repoDir schedule status
} else {
    & $exePath --dir $repoDir schedule install @extra
}
exit $LASTEXITCODE
