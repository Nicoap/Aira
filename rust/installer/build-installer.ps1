param(
    [string]$Version = "",
    [string]$OutputDir = "",
    [switch]$KeepBuild
)
$ErrorActionPreference = "Stop"

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$repoRoot = (Resolve-Path (Join-Path $scriptDir "..\..")).Path
$rustRoot = Join-Path $repoRoot "rust"
$releaseDir = Join-Path $rustRoot "target\release"
$exePath = Join-Path $releaseDir "aira-desktop.exe"
$iconPath = Join-Path $repoRoot "composeApp\icon\circle_app_icon.ico"
$licensePath = Join-Path $repoRoot "LICENSE"
$buildDir = Join-Path $scriptDir "build"
$stageDir = Join-Path $buildDir "payload"

if ([string]::IsNullOrWhiteSpace($OutputDir)) {
    $OutputDir = Join-Path $repoRoot "dist"
}

if (-not (Test-Path $exePath)) {
    throw "Release binary not found: $exePath. Build it first: cargo build --release --offline --manifest-path rust/Cargo.toml -p aira-desktop"
}
if (-not (Test-Path $iconPath)) { throw "App icon not found: $iconPath" }

if ([string]::IsNullOrWhiteSpace($Version)) {
    $cargoToml = Get-Content (Join-Path $rustRoot "Cargo.toml") -Raw
    $m = [regex]::Match($cargoToml, '(?m)^version\s*=\s*"([^"]+)"')
    if (-not $m.Success) { throw "Could not read workspace version from rust/Cargo.toml" }
    $Version = $m.Groups[1].Value
}

$dllPath = Join-Path $releaseDir "libmpv-2.dll"
if (-not (Test-Path $dllPath)) {
    $vendorDll = Join-Path $rustRoot "vendor\mpv\windows-x64\libmpv-2.dll"
    if (-not (Test-Path $vendorDll)) {
        throw "libmpv-2.dll not found next to release exe or in rust/vendor/mpv/windows-x64"
    }
    Copy-Item $vendorDll $dllPath -Force
}

$csc = Join-Path $env:WINDIR "Microsoft.NET\Framework64\v4.0.30319\csc.exe"
if (-not (Test-Path $csc)) {
    $csc = Join-Path $env:WINDIR "Microsoft.NET\Framework\v4.0.30319\csc.exe"
}
if (-not (Test-Path $csc)) { throw "csc.exe (.NET Framework 4.x) not found" }

$frameworkDir = Split-Path -Parent $csc
foreach ($asm in @("System.IO.Compression.dll", "System.IO.Compression.FileSystem.dll")) {
    if (-not (Test-Path (Join-Path $frameworkDir $asm))) {
        throw "$asm not found in $frameworkDir; .NET Framework 4.5+ is required"
    }
}

$manifestPath = Join-Path $scriptDir "app.manifest"

if (Test-Path $buildDir) { Remove-Item $buildDir -Recurse -Force }
New-Item -ItemType Directory -Path $stageDir -Force | Out-Null
New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null

Write-Host "Staging Aira $Version payload..."
Copy-Item $exePath (Join-Path $stageDir "aira-desktop.exe") -Force
Copy-Item $dllPath (Join-Path $stageDir "libmpv-2.dll") -Force
Copy-Item $iconPath (Join-Path $stageDir "aira.ico") -Force
if (Test-Path $licensePath) { Copy-Item $licensePath (Join-Path $stageDir "LICENSE") -Force }

$installedBytes = 0L
foreach ($f in Get-ChildItem $stageDir -File) { $installedBytes += $f.Length }
$installedBytes += 20000L  # uninstaller

Add-Type -AssemblyName System.IO.Compression.FileSystem
$zipPath = Join-Path $buildDir "payload.zip"
[System.IO.Compression.ZipFile]::CreateFromDirectory(
    $stageDir, $zipPath,
    [System.IO.Compression.CompressionLevel]::Optimal,
    $false)

$numericParts = @()
foreach ($part in ($Version -split '\.')) {
    if ($part -match '^\d+$') { $numericParts += [int]$part } else { break }
}
while ($numericParts.Count -lt 4) { $numericParts += 0 }
$numericVersion = ($numericParts[0..3] -join ".")
$numericVersion4 = ($numericParts[0..3] -join ".")

$buildInfo = @"
using System.Reflection;
[assembly: AssemblyTitle("Aira Setup")]
[assembly: AssemblyProduct("Aira")]
[assembly: AssemblyCompany("Nicoap")]
[assembly: AssemblyDescription("Aira installer")]
[assembly: AssemblyVersion("$numericVersion")]
[assembly: AssemblyFileVersion("$numericVersion4")]
namespace AiraSetup
{
    internal static class BuildInfo
    {
        public const string Version = "$Version";
        public const long InstalledBytes = ${installedBytes}L;
    }
}
"@
$buildInfoPath = Join-Path $buildDir "BuildInfo.g.cs"
[System.IO.File]::WriteAllText($buildInfoPath, $buildInfo, (New-Object System.Text.UTF8Encoding($false)))

$uninstallerExe = Join-Path $buildDir "Uninstall.exe"
Write-Host "Compiling uninstaller..."
& $csc /nologo /target:winexe /platform:x64 /optimize+ /codepage:65001 `
    "/win32icon:$iconPath" "/win32manifest:$manifestPath" `
    "/out:$uninstallerExe" (Join-Path $scriptDir "uninstaller.cs")
if ($LASTEXITCODE -ne 0) { throw "Uninstaller compilation failed" }

$outFile = Join-Path $OutputDir "Aira-Setup-$Version.exe"
Write-Host "Compiling installer..."
& $csc /nologo /target:winexe /platform:x64 /optimize+ /codepage:65001 `
    "/win32icon:$iconPath" "/win32manifest:$manifestPath" `
    /r:System.Windows.Forms.dll /r:System.Drawing.dll `
    /r:System.IO.Compression.dll /r:System.IO.Compression.FileSystem.dll `
    "/resource:$zipPath,payload.zip" `
    "/resource:$uninstallerExe,Uninstall.exe" `
    "/out:$outFile" (Join-Path $scriptDir "installer.cs") $buildInfoPath
if ($LASTEXITCODE -ne 0) { throw "Installer compilation failed" }

if (-not $KeepBuild) {
    Remove-Item $buildDir -Recurse -Force
}

$info = Get-Item $outFile
$hash = (Get-FileHash $outFile -Algorithm SHA256).Hash
$sizeMb = [math]::Round($info.Length / 1MB, 1)
Write-Host ""
Write-Host "Installer created:"
Write-Host "  Path   : $outFile"
Write-Host "  Size   : $sizeMb MB"
Write-Host "  SHA256 : $hash"
Write-Host "  App    : Aira $Version (installed size $([math]::Round($installedBytes / 1MB, 1)) MB)"
