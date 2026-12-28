# Build Aira's Android preview APK (aarch64-linux-android).
# Usage: powershell -ExecutionPolicy Bypass -File rust/scripts/build-android.ps1
$ErrorActionPreference = 'Stop'
$root = Resolve-Path (Join-Path $PSScriptRoot '..\..')
if (-not $env:ANDROID_HOME) { $env:ANDROID_HOME = 'C:\Android\Sdk' }
if (-not $env:ANDROID_NDK_ROOT -and (Test-Path (Join-Path $env:ANDROID_HOME 'ndk'))) {
    $ndkDir = Get-ChildItem (Join-Path $env:ANDROID_HOME 'ndk') -Directory | Sort-Object Name -Descending | Select-Object -First 1
    if ($ndkDir) { $env:ANDROID_NDK_ROOT = $ndkDir.FullName }
}
if (-not $env:ANDROID_NDK_HOME) { $env:ANDROID_NDK_HOME = $env:ANDROID_NDK_ROOT }
if (-not $env:JAVA_HOME) { $env:JAVA_HOME = 'C:\Program Files\Java\jdk-17' }
$env:PATH = (Join-Path $env:JAVA_HOME 'bin') + ';' + $env:PATH
$toolchain = Join-Path $env:ANDROID_NDK_ROOT 'toolchains\llvm\prebuilt\windows-x86_64\bin'
$env:CC_aarch64_linux_android = Join-Path $toolchain 'aarch64-linux-android28-clang.cmd'
$env:CXX_aarch64_linux_android = Join-Path $toolchain 'aarch64-linux-android28-clang++.cmd'
$env:AR_aarch64_linux_android = Join-Path $toolchain 'llvm-ar.exe'
$env:CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER = $env:CC_aarch64_linux_android
# Preview builds are signed with the standard local Android debug keystore.
$debugKey = Join-Path $env:USERPROFILE '.android\debug.keystore'
if ((Test-Path $debugKey) -and -not $env:CARGO_APK_RELEASE_KEYSTORE) {
    $env:CARGO_APK_RELEASE_KEYSTORE = $debugKey
    $env:CARGO_APK_RELEASE_KEYSTORE_PASSWORD = 'android'
}
Push-Location $root
try {
    cargo apk build --manifest-path rust/Cargo.toml -p aira-mobile --target aarch64-linux-android --lib --release
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} finally { Pop-Location }
$version = (Select-String -Path (Join-Path $root 'rust\Cargo.toml') -Pattern '^version = "([^"]+)"').Matches[0].Groups[1].Value
$apk = Join-Path $root 'rust\target\release\apk\aira_mobile.apk'
if (Test-Path $apk) {
    $outDir = Join-Path $root 'dist'
    New-Item -ItemType Directory -Force $outDir | Out-Null
    $out = Join-Path $outDir "Aira-Android-$version-preview.apk"
    Copy-Item $apk $out -Force
    Write-Host "APK: $out"
    Write-Host ("SHA256: " + (Get-FileHash $out -Algorithm SHA256).Hash)
}

