$ErrorActionPreference = "Stop"

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$CrateDir = Resolve-Path (Join-Path $ScriptDir "..")
$RepoRoot = Resolve-Path (Join-Path $CrateDir "../..")

Write-Host "[emmy_luals] Building release binary for Windows x64..."
Push-Location $CrateDir
try {
    cargo build --release
} finally {
    Pop-Location
}

$OutDir = Join-Path $RepoRoot "src/main/resources/luals/windows/x64"
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
Copy-Item -Force (Join-Path $CrateDir "target/release/emmy_luals.exe") (Join-Path $OutDir "emmy_luals.exe")
Write-Host "[emmy_luals] Installed -> $OutDir/emmy_luals.exe"
