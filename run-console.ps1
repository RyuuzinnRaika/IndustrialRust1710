# Start IndustrialRust1710 through the Rust administrator console
# (apps/server-console). This is the #635 migration-debt replacement path
# for the C# WinForms GUI: the console runs the same release server binary,
# shows log/stats/players, forwards commands, and always stops the server
# gracefully. run-windows.ps1 and run-windows-gui.ps1 remain untouched.
# No STA host is required; Windows PowerShell 5.1, pwsh 7, and Linux pwsh
# all work (the console falls back to headless pipe mode without a TTY).
param(
    [Parameter(ValueFromRemainingArguments = $true)][string[]]$ServerArgs = @()
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location -LiteralPath $Root

$whitelist = Join-Path $Root 'whitelist.json'
if (-not (Test-Path -LiteralPath $whitelist -PathType Leaf)) {
    throw 'Missing whitelist.json. Run .\setup-windows.ps1 first and configure the whitelist.'
}
$item = Get-Item -LiteralPath $whitelist -Force
if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
    throw 'Refusing to use a reparse-point whitelist.json.'
}
$serverExe = Join-Path $Root 'target\release\vanilla-server.exe'
$consoleExe = Join-Path $Root 'target\release\server-console.exe'
$env:Path = (Join-Path $HOME '.cargo\bin') + ';' + $env:Path
$cargo = Get-Command 'cargo.exe' -ErrorAction SilentlyContinue
if (-not $cargo) { throw 'Cargo not found. Run .\setup-windows.ps1 first.' }
Write-Host 'Checking/building server-console and vanilla-server from the current source...'
# Cargo's incremental build is a no-op when inputs are current. Always ask it
# to check so a stale release executable is never reused after source changes.
# Cargo writes ordinary progress to stderr, so keep strict PowerShell error
# handling outside the native call and check the exit code instead (same
# convention as run-windows.ps1).
$previousErrorActionPreference = $ErrorActionPreference
try {
    $ErrorActionPreference = 'Continue'
    & $cargo.Source build --release -p server-console -p vanilla-server --bins
    $buildExitCode = $LASTEXITCODE
} finally {
    $ErrorActionPreference = $previousErrorActionPreference
}
if ($buildExitCode -ne 0) { throw "Rust release build failed (exit code $buildExitCode)." }
foreach ($required in @($serverExe, $consoleExe)) {
    if (-not (Test-Path -LiteralPath $required -PathType Leaf)) {
        throw "Rust release build succeeded but $required is missing."
    }
}
# Same defaults as run-windows.ps1: seeded IRW4 terrain, never touching
# world/flat.irw. Pass explicit arguments to select another world.
if ($ServerArgs.Count -eq 0) {
    $ServerArgs = @('--survival', '--expanded-seed', '42', '--world', 'world/biomes-42.irw')
    Write-Host 'Using seeded IRW4 terrain and biomes: world/biomes-42.irw (seed 42).'
    Write-Host 'Existing world/flat.irw is not modified. Pass explicit arguments to select another world.'
}
Write-Host 'Starting the Rust administrator console. Ctrl+C requests a graceful /stop.'
# The console injects the whitelist and forwards the remaining arguments to
# the server as an argument vector; no shell quoting is involved.
$consoleArgs = @('--server', $serverExe, '--', '--whitelist', $whitelist) + @($ServerArgs)
$previousErrorActionPreference = $ErrorActionPreference
try {
    $ErrorActionPreference = 'Continue'
    & $consoleExe @consoleArgs
    $consoleExitCode = $LASTEXITCODE
} finally {
    $ErrorActionPreference = $previousErrorActionPreference
}
exit $consoleExitCode
