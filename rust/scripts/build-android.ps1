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
$apkDir = Join-Path $root 'rust\target\release\apk'
$apk = Join-Path $apkDir 'aira_mobile.apk'
if (Test-Path $apk) {
    # Repack with a manifest that declares PlaybackService (foreground media playback) and
    # package the compiled Java bridge as classes.dex so Android can instantiate the service.
    $buildTools = Get-ChildItem (Join-Path $env:ANDROID_HOME 'build-tools') -Directory | Sort-Object { [version]($_.Name) } -Descending | Select-Object -First 1
    $aapt2 = Join-Path $buildTools.FullName 'aapt2.exe'
    $zipalign = Join-Path $buildTools.FullName 'zipalign.exe'
    $apksigner = Join-Path $buildTools.FullName 'apksigner.bat'
    $platform = Get-ChildItem (Join-Path $env:ANDROID_HOME 'platforms') -Directory | Where-Object { $_.Name -match '^android-(\d+)$' } | Sort-Object { [int]($_.Name -replace '^android-','') } -Descending | Select-Object -First 1
    $androidJar = Join-Path $platform.FullName 'android.jar'
    $repack = Join-Path $apkDir 'repack'
    if (Test-Path $repack) { Remove-Item $repack -Recurse -Force }
    New-Item -ItemType Directory -Force $repack | Out-Null
    $customManifest = Join-Path $root 'rust\apps\mobile\android\AndroidManifest.xml'
    $cargoManifestPath = Join-Path $apkDir 'AndroidManifest.xml'
    $versionCode = '16908288'
    if (Test-Path $cargoManifestPath) {
        $m = Select-String -Path $cargoManifestPath -Pattern 'android:versionCode="(\d+)"'
        if ($m) { $versionCode = $m.Matches[0].Groups[1].Value }
    }
    & $aapt2 compile --dir (Join-Path $root 'rust\apps\mobile\res') -o (Join-Path $repack 'compiled.zip')
    if ($LASTEXITCODE -ne 0) { throw 'aapt2 compile failed' }
    & $aapt2 link -o (Join-Path $repack 'base.apk') -I $androidJar --manifest $customManifest --min-sdk-version 26 --target-sdk-version 34 --version-code $versionCode --version-name $version --auto-add-overlay (Join-Path $repack 'compiled.zip')
    if ($LASTEXITCODE -ne 0) { throw 'aapt2 link failed' }

    $dexCandidates = @(Get-ChildItem (Join-Path $root 'rust\target') -Recurse -Filter 'ejs.dex' -ErrorAction SilentlyContinue | Where-Object { $_.FullName -match 'release' } | Sort-Object LastWriteTime -Descending)
    if ($dexCandidates.Count -eq 0) { throw 'ejs.dex not found (release build output missing)' }
    $classesDex = Join-Path $repack 'classes.dex'
    Copy-Item $dexCandidates[0].FullName $classesDex -Force

    Add-Type -AssemblyName System.IO.Compression
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $stageApk = Join-Path $repack 'stage.apk'
    Copy-Item (Join-Path $repack 'base.apk') $stageApk -Force
    $zip = [System.IO.Compression.ZipFile]::Open($stageApk, [System.IO.Compression.ZipArchiveMode]::Update)
    try {
        [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $classesDex, 'classes.dex', [System.IO.Compression.CompressionLevel]::Optimal) | Out-Null
        $libDir = Join-Path $apkDir 'lib\arm64-v8a'
        if (Test-Path $libDir) {
            Get-ChildItem $libDir -Filter '*.so' | ForEach-Object {
                [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $_.FullName, "lib/arm64-v8a/$($_.Name)", [System.IO.Compression.CompressionLevel]::Optimal) | Out-Null
            }
        }
    } finally { $zip.Dispose() }

    $alignedApk = Join-Path $repack 'aligned.apk'
    & $zipalign -f -p 4 $stageApk $alignedApk
    if ($LASTEXITCODE -ne 0) { throw 'zipalign failed' }
    $signedApk = Join-Path $repack 'aira_mobile_repacked.apk'
    & $apksigner sign --ks $debugKey --ks-key-alias androiddebugkey --ks-pass 'pass:android' --key-pass 'pass:android' --out $signedApk $alignedApk
    if ($LASTEXITCODE -ne 0) { throw 'apksigner failed' }
    Copy-Item $signedApk $apk -Force

    $outDir = Join-Path $root 'dist'
    New-Item -ItemType Directory -Force $outDir | Out-Null
    $out = Join-Path $outDir "Aira-Android-$version-preview.apk"
    Copy-Item $signedApk $out -Force
    Write-Host "APK: $out"
    Write-Host ("SHA256: " + (Get-FileHash $out -Algorithm SHA256).Hash)
}

