#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Builds the miserable-proxy Rune management UI for WebAssembly (wasm32-unknown-unknown).
.DESCRIPTION
    Compiles crates/miserable-ui to wasm32-unknown-unknown, runs wasm-bindgen (--target web),
    copies Rune's full Inter font faces beside app.js when present, and writes an index.html
    compatible with WebGPU, WebGL2, and Rune's CPU-first fallback canvas.
#>
[CmdletBinding()]
param(
    [string]$OutDir = "web-dist",
    [switch]$Dev,
    [switch]$Opt,
    [switch]$NoHtml
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$UiManifest = Join-Path $RepoRoot "crates\miserable-ui\Cargo.toml"

if (-not (Test-Path $UiManifest)) {
    throw "UI manifest not found at $UiManifest"
}

if ([System.IO.Path]::IsPathRooted($OutDir)) {
    $ResolvedOut = $OutDir
} else {
    $ResolvedOut = Join-Path $RepoRoot $OutDir
}

$Cargo = if ($env:CARGO) { $env:CARGO } else { "cargo" }
$WasmBindgen = Get-Command wasm-bindgen -ErrorAction SilentlyContinue
if (-not $WasmBindgen) {
    throw "wasm-bindgen CLI not found on PATH. Install with: cargo install wasm-bindgen-cli --version 0.2.129 --locked"
}
$BindgenCliVersion = (& $WasmBindgen.Source --version).Trim()
Write-Host "[build-web-ui] Using $BindgenCliVersion" -ForegroundColor DarkGray

$Profile = if ($Dev) { "debug" } else { "release" }
$BuildArgs = @(
    "build",
    "--manifest-path", $UiManifest,
    "--lib",
    "--target", "wasm32-unknown-unknown"
)

$CargoEnvKeys = @(
    "CARGO_PROFILE_RELEASE_OPT_LEVEL",
    "CARGO_PROFILE_RELEASE_LTO",
    "CARGO_PROFILE_RELEASE_CODEGEN_UNITS",
    "CARGO_PROFILE_RELEASE_DEBUG",
    "CARGO_PROFILE_RELEASE_STRIP"
)
$SavedCargoEnv = @{}
foreach ($Key in $CargoEnvKeys) {
    $SavedCargoEnv[$Key] = [System.Environment]::GetEnvironmentVariable($Key, "Process")
}

try {
    if (-not $Dev) {
        $BuildArgs += "--release"
        if (-not $env:CARGO_PROFILE_RELEASE_OPT_LEVEL) { $env:CARGO_PROFILE_RELEASE_OPT_LEVEL = "s" }
        if (-not $env:CARGO_PROFILE_RELEASE_LTO) { $env:CARGO_PROFILE_RELEASE_LTO = "thin" }
        $env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "1"
        $env:CARGO_PROFILE_RELEASE_DEBUG = "0"
        $env:CARGO_PROFILE_RELEASE_STRIP = "debuginfo"
    }

    Write-Host "[build-web-ui] Building miserable-ui ($Profile, wasm32-unknown-unknown)..." -ForegroundColor Cyan
    & $Cargo @BuildArgs
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build failed with exit code $LASTEXITCODE"
    }
} finally {
    foreach ($Key in $CargoEnvKeys) {
        [System.Environment]::SetEnvironmentVariable($Key, $SavedCargoEnv[$Key], "Process")
    }
}

$MetaJson = & $Cargo metadata --manifest-path $UiManifest --format-version 1 --filter-platform wasm32-unknown-unknown
if ($LASTEXITCODE -ne 0) {
    throw "cargo metadata failed with exit code $LASTEXITCODE"
}
$Meta = $MetaJson | ConvertFrom-Json
$TargetDir = $Meta.target_directory
$WasmArtifact = Join-Path $TargetDir "wasm32-unknown-unknown\$Profile\miserable_ui_lib.wasm"

if (-not (Test-Path $WasmArtifact)) {
    throw "Expected wasm artifact missing at $WasmArtifact"
}

New-Item -ItemType Directory -Force -Path $ResolvedOut | Out-Null
$StageDir = Join-Path $ResolvedOut ".next"
if (Test-Path $StageDir) {
    Remove-Item -Recurse -Force $StageDir
}
New-Item -ItemType Directory -Force -Path $StageDir | Out-Null

$BindgenArgs = @("--target", "web", "--out-dir", $StageDir, "--out-name", "app")
if (-not $Dev) {
    $BindgenArgs += "--remove-name-section"
}
$BindgenArgs += $WasmArtifact

Write-Host "[build-web-ui] Running wasm-bindgen..." -ForegroundColor Cyan
& $WasmBindgen.Source @BindgenArgs
if ($LASTEXITCODE -ne 0) {
    throw "wasm-bindgen failed with exit code $LASTEXITCODE"
}

if ($Opt -and -not $Dev) {
    $WasmOpt = Get-Command wasm-opt -ErrorAction SilentlyContinue
    if (-not $WasmOpt) {
        throw "-Opt requested but wasm-opt was not found on PATH."
    }
    $RawWasm = Join-Path $StageDir "app_bg.wasm"
    $OptWasm = Join-Path $StageDir "app_bg.opt.wasm"
    Write-Host "[build-web-ui] Running wasm-opt -Oz..." -ForegroundColor Cyan
    & $WasmOpt.Source -Oz `
        --enable-bulk-memory `
        --enable-nontrapping-float-to-int `
        --enable-sign-ext `
        --enable-reference-types `
        --enable-exception-handling `
        $RawWasm -o $OptWasm
    if ($LASTEXITCODE -ne 0) {
        throw "wasm-opt failed with exit code $LASTEXITCODE"
    }
    Move-Item -Force $OptWasm $RawWasm
}

# Copy Rune's full Inter faces beside app.js when present in the resolved rune package.
$RunePkg = $Meta.packages | Where-Object { $_.name -eq "rune" } | Select-Object -First 1
if ($RunePkg) {
    $RuneWebAssets = Join-Path (Split-Path $RunePkg.manifest_path -Parent) "assets\web"
    $Faces = @("Inter-Regular.ttf", "Inter-Medium.ttf", "Inter-SemiBold.ttf")
    foreach ($Face in $Faces) {
        $SrcFace = Join-Path $RuneWebAssets $Face
        if (Test-Path $SrcFace) {
            Copy-Item -Force $SrcFace (Join-Path $StageDir $Face)
        }
    }
}

# Move staged artifacts into destination atomically per entry.
Get-ChildItem -Path $StageDir | ForEach-Object {
    $DestEntry = Join-Path $ResolvedOut $_.Name
    if (Test-Path $DestEntry) {
        Remove-Item -Recurse -Force $DestEntry
    }
    Move-Item -Force $_.FullName $DestEntry
}
Remove-Item -Recurse -Force $StageDir

if (-not $NoHtml) {
    $IndexPath = Join-Path $ResolvedOut "index.html"
    $Html = @'
<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no,viewport-fit=cover">
<meta name="color-scheme" content="dark light">
<title>Miserable Proxy</title>
<style>
  :root { color-scheme: dark light; }
  html, body {
    margin: 0;
    width: 100%;
    height: 100%;
    overflow: hidden;
    overscroll-behavior: none;
    touch-action: none;
    background: #111317;
    color: #E8ECF2;
    font: 14px/1.5 -apple-system, BlinkMacSystemFont, "Inter", "Segoe UI", system-ui, sans-serif;
  }
  @media (prefers-color-scheme: light) {
    html, body {
      background: #F7F6F3;
      color: #14161A;
    }
  }
  #status {
    position: fixed;
    inset: 0;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 24px;
    text-align: center;
    opacity: 0.82;
  }
</style>
</head>
<body>
<div id="status">Loading Miserable Proxy&hellip;</div>
<script type="module">
import init from './app.js';
try {
    await init();
    document.querySelector('#status')?.remove();
} catch (error) {
    const el = document.querySelector('#status');
    if (el) el.textContent = 'Failed to start Miserable Proxy UI: ' + String(error);
    console.error(error);
}
</script>
</body>
</html>
'@
    [System.IO.File]::WriteAllText($IndexPath, $Html, [System.Text.UTF8Encoding]::new($false))
}

$FinalWasm = Join-Path $ResolvedOut "app_bg.wasm"
$WasmBytes = (Get-Item $FinalWasm).Length
Write-Host ("[build-web-ui] Done! Output: {0} (app_bg.wasm: {1:N0} bytes)" -f $ResolvedOut, $WasmBytes) -ForegroundColor Green
