# Local build environment for Tube DPI (Rust + Tauri). The toolchain is shared with the other projects:
# .toolchain is a junction to ..\Android TODO\.toolchain (rustup, cargo, gh).
# Variables are set for the current PowerShell process only.
# Usage:  . .\env.ps1 ; .\scripts\fetch-engine.ps1 ; cd src-tauri ; cargo tauri build
# ASCII only: Windows PowerShell 5.1 reads BOM-less scripts in the ANSI code page.

$tc = Join-Path $PSScriptRoot '.toolchain'
if (-not (Test-Path $tc)) {
    cmd /c mklink /J "$tc" (Join-Path $PSScriptRoot '..\Android TODO\.toolchain') | Out-Null
}

$env:RUSTUP_HOME   = Join-Path $tc 'rustup'
$env:CARGO_HOME    = Join-Path $tc 'cargo'
$env:GH_CONFIG_DIR = Join-Path $tc 'gh-config'

$env:PATH = @(
    (Join-Path $tc 'gh\bin'),
    (Join-Path $env:CARGO_HOME 'bin'),
    $env:PATH
) -join ';'
