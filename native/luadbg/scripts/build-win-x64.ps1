# Builds luadbg.dll (x86_64 MSVC, static CRT) for the Unity Editor on Windows.
#
#   .\scripts\build-win-x64.ps1 [UNITY_PLUGIN_DIR]
#
# If UNITY_PLUGIN_DIR (e.g. <project>\Assets\Plugins\Editor\x86_64) is given, the DLL is copied there.
param(
    [string]$UnityPluginDir = ""
)

$ErrorActionPreference = "Stop"

$Root = Resolve-Path (Join-Path $PSScriptRoot "..")
Push-Location $Root
try {
    $target = "x86_64-pc-windows-msvc"
    $installed = rustup target list --installed
    if (-not ($installed -contains $target)) {
        rustup target add $target
    }

    $env:RUSTFLAGS = "-C target-feature=+crt-static"
    cargo build --release --target $target

    $outDir = Join-Path $Root "target\windows-x64"
    New-Item -ItemType Directory -Force -Path $outDir | Out-Null
    $srcDll = Join-Path $Root "target\$target\release\luadbg.dll"
    $dstDll = Join-Path $outDir "luadbg.dll"
    Copy-Item -Force $srcDll $dstDll
    Write-Host "Built $dstDll"

    if ($UnityPluginDir -ne "") {
        New-Item -ItemType Directory -Force -Path $UnityPluginDir | Out-Null
        Copy-Item -Force $dstDll (Join-Path $UnityPluginDir "luadbg.dll")
        Write-Host "Copied to $(Join-Path $UnityPluginDir 'luadbg.dll') (restart the Unity Editor to reload native plugins)"
    }
} finally {
    Pop-Location
}
