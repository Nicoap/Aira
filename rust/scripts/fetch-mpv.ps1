param(
    [string]$Archive = "",
    [string]$Dest = (Join-Path $PSScriptRoot "..\vendor\mpv\windows-x64")
)

$ErrorActionPreference = "Stop"

if (-not $Archive) {
    $release = Invoke-RestMethod -Headers @{ "User-Agent" = "AiraRustSetup" } `
        "https://api.github.com/repos/shinchiro/mpv-winbuild-cmake/releases/latest"
    $asset = $release.assets | Where-Object { $_.name -like "mpv-dev-x86_64-*.7z" } | Select-Object -First 1
    if (-not $asset) { throw "mpv-dev-x86_64-*.7z not found in latest release" }
    $tmp = Join-Path $env:TEMP "aira-mpv-download"
    New-Item -ItemType Directory -Force -Path $tmp | Out-Null
    $Archive = Join-Path $tmp $asset.name
    Write-Host "Downloading $($asset.name)..."
    Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $Archive
}

$extract = Join-Path $env:TEMP "aira-mpv-extract"
if (Test-Path $extract) { Remove-Item -Recurse -Force $extract }
New-Item -ItemType Directory -Force -Path $extract | Out-Null
tar.exe -xf $Archive -C $extract

$root = Get-ChildItem -Path $extract -Recurse -Filter "libmpv-2.dll" | Select-Object -First 1
if (-not $root) { throw "libmpv-2.dll not found inside archive" }
$root = $root.Directory

New-Item -ItemType Directory -Force -Path $Dest | Out-Null
Copy-Item (Join-Path $root.FullName "libmpv-2.dll") $Dest -Force
$importLib = Join-Path $root.FullName "libmpv.dll.a"
if (Test-Path $importLib) { Copy-Item $importLib $Dest -Force }
$headers = Join-Path $root.FullName "include"
if (Test-Path $headers) { Copy-Item $headers (Join-Path $Dest "include") -Recurse -Force }

Write-Host "libmpv installed to $Dest"
