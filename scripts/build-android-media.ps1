# The media module for a phone (native/omni-webrtc-media) against the Android kit of libwebrtc, staged for
# the app next to libomni_ffi.so. The kit's folder: -Kit or OMNI_WEBRTC_ANDROID_KIT.
# Example: .\scripts\build-android-media.ps1 -Abi x86_64
param(
    [ValidateSet('all', 'x86_64', 'arm64-v8a')] [string]$Abi = 'all',
    [string]$Kit = $env:OMNI_WEBRTC_ANDROID_KIT,
    [ValidateRange(29, 99)] [int]$Api = 29
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$ndk = $env:ANDROID_NDK_HOME
if (-not $ndk -and $env:ANDROID_HOME) { $ndk = Join-Path $env:ANDROID_HOME 'ndk\29.0.14206865' }
if (-not $ndk) { throw 'Set ANDROID_NDK_HOME or install NDK r29 under ANDROID_HOME.' }
if (-not $Kit) {
    # The newest kit in the usual place.
    $Kit = Get-ChildItem 'D:\OmniDeps\webrtc-android' -Directory -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1 -ExpandProperty FullName
}
if (-not $Kit -or -not (Test-Path "$Kit\out")) { throw 'No Android kit of libwebrtc: pass -Kit or set OMNI_WEBRTC_ANDROID_KIT.' }
$tools = Join-Path $env:ANDROID_HOME 'cmake\3.22.1\bin'
$ninja = if (Test-Path "$tools\ninja.exe") { "$tools\ninja.exe" } else { (Get-Command ninja).Source }
$module = Join-Path $repo 'native\omni-webrtc-media'
$kitPath = $Kit.Replace('\', '/')

$abis = if ($Abi -eq 'all') { 'x86_64', 'arm64-v8a' } else { $Abi }
foreach ($name in $abis) {
    $cpu = if ($name -eq 'arm64-v8a') { 'arm64' } else { 'x64' }
    $build = Join-Path $module "build\android-$name"
    & cmake -S $module -B $build -G Ninja "-DCMAKE_MAKE_PROGRAM=$ninja" `
        "-DCMAKE_TOOLCHAIN_FILE=$ndk\build\cmake\android.toolchain.cmake" `
        "-DANDROID_ABI=$name" "-DANDROID_PLATFORM=android-$Api" -DANDROID_STL=none -DCMAKE_BUILD_TYPE=Release `
        "-DOMNI_WEBRTC_MEDIA_WEBRTC_SRC=$kitPath" "-DOMNI_WEBRTC_MEDIA_WEBRTC_OUT=$kitPath/out/omni-android-$cpu"
    if ($LASTEXITCODE -ne 0) { throw "Configuring the media module for $name failed." }
    & cmake --build $build
    if ($LASTEXITCODE -ne 0) { throw "Building the media module for $name failed." }
    # The module is built optimised either way: the same file goes into developer and released apps.
    foreach ($sourceSet in 'main', 'release') {
        $output = Join-Path $repo "android-app\app\src\$sourceSet\jniLibs\$name"
        New-Item -ItemType Directory -Force -Path $output | Out-Null
        & "$ndk\toolchains\llvm\prebuilt\windows-x86_64\bin\llvm-strip.exe" --strip-unneeded `
            -o "$output\libomni_webrtc_media.so" "$build\libomni_webrtc_media.so"
        if ($LASTEXITCODE -ne 0) { throw "Staging the media module for $name failed." }
        Write-Host "Built $output\libomni_webrtc_media.so"
    }
}
