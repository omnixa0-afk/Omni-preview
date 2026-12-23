# Windows host. Requires rustup targets, an Android NDK, MSYS2 GNU make and MSYS2 Perl
# (IPC::Cmd, ExtUtils::MakeMaker, Pod::Usage). OpenSSL is built from Cargo.lock for each ABI.
# Example: .\scripts\build-android-core.ps1 -Abi x86_64
param(
    [ValidateSet('all', 'x86_64', 'arm64-v8a')] [string]$Abi = 'all',
    [switch]$Release,
    [ValidateRange(1, 64)] [int]$Jobs = 4,
    [ValidateRange(29, 99)] [int]$Api = 29
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$ndk = $env:ANDROID_NDK_HOME
if (-not $ndk -and $env:ANDROID_HOME) {
    $ndk = Join-Path $env:ANDROID_HOME 'ndk\29.0.14206865'
}
if (-not $ndk) { throw 'Set ANDROID_NDK_HOME or install NDK r29 under ANDROID_HOME.' }
$bin = Join-Path $ndk 'toolchains\llvm\prebuilt\windows-x86_64\bin'
if (-not (Test-Path "$bin\clang.exe")) { throw "NDK clang not found in $bin" }

# Keep all configuration local to this invocation, including when called from a developer shell.
$previous = @{}
function Set-AndroidBuildVariable([string]$Name, [string]$Value) {
    if (-not $previous.ContainsKey($Name)) {
        $previous[$Name] = [Environment]::GetEnvironmentVariable($Name)
    }
    [Environment]::SetEnvironmentVariable($Name, $Value)
}

Push-Location (Join-Path $repo 'core-rust')
try {
    $paths = @($bin)
    if ($env:ANDROID_HOME) {
        # Optional portable install: MSYS2 make and extra Perl modules alongside the SDK,
        # with the matching runtime and Unix tools supplied by Git for Windows.
        $makeRoot = Join-Path (Split-Path -Parent $env:ANDROID_HOME) 'msys-make'
        if (Test-Path "$makeRoot\usr\bin\make.exe") {
            # git.exe sits in <Git>\cmd or <Git>\mingw64\bin depending on the install: walk up to <Git>.
            $gitRoot = Split-Path -Parent (Get-Command git.exe).Source
            while ($gitRoot -and -not (Test-Path "$gitRoot\usr\bin\cygpath.exe")) { $gitRoot = Split-Path -Parent $gitRoot }
            if (-not $gitRoot) { throw 'Could not find the Git for Windows root (usr\bin).' }
            $paths += "$gitRoot\usr\bin", "$makeRoot\usr\bin"
            if (Test-Path "$makeRoot\lib") {
                $perlLib = & "$gitRoot\usr\bin\cygpath.exe" -u "$makeRoot\lib"
                if ($LASTEXITCODE -ne 0) { throw 'Could not resolve the Perl library path.' }
                Set-AndroidBuildVariable 'PERL5LIB' $perlLib
            }
        }
    }
    Set-AndroidBuildVariable 'PATH' (($paths + $env:PATH) -join ';')
    Set-AndroidBuildVariable 'MAKEFLAGS' "-j$Jobs"
    Get-Command make.exe, perl.exe, sh.exe | Out-Null
    & perl.exe -MIPC::Cmd -MPod::Usage -MExtUtils::MakeMaker -e 1
    if ($LASTEXITCODE -ne 0) { throw 'Install the required MSYS2 Perl modules for OpenSSL.' }
    if (-not $Release) { Set-AndroidBuildVariable 'CARGO_PROFILE_DEV_DEBUG' '0' }
    $targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }
    $profile = if ($Release) { 'android' } else { 'debug' }
    $sourceSet = if ($Release) { 'release' } else { 'main' }
    $abis = if ($Abi -eq 'all') { 'x86_64', 'arm64-v8a' } else { $Abi }
    foreach ($name in $abis) {
        $triple = if ($name -eq 'arm64-v8a') { 'aarch64-linux-android' } else { 'x86_64-linux-android' }
        $suffix = $triple.Replace('-', '_')
        $prefix = 'CARGO_TARGET_' + $suffix.ToUpperInvariant()
        $target = "--target=$triple$Api"
        Set-AndroidBuildVariable "CC_$suffix" 'clang'
        Set-AndroidBuildVariable "CFLAGS_$suffix" $target
        Set-AndroidBuildVariable "AR_$suffix" 'llvm-ar'
        Set-AndroidBuildVariable "RANLIB_$suffix" 'llvm-ranlib'
        Set-AndroidBuildVariable "${prefix}_LINKER" 'clang'
        Set-AndroidBuildVariable "${prefix}_RUSTFLAGS" "-C link-arg=$target -C link-arg=-Wl,-soname,libomni_ffi.so -C link-arg=-Wl,-z,max-page-size=16384"
        $cargoArgs = @('build', '--locked', '-p', 'omni-ffi', '--target', $triple, '-j', $Jobs)
        if ($Release) { $cargoArgs += @('--profile', $profile) }
        & cargo @cargoArgs
        if ($LASTEXITCODE -ne 0) { throw "Building omni-ffi for $name failed." }
        $output = Join-Path $repo "android-app\app\src\$sourceSet\jniLibs\$name"
        New-Item -ItemType Directory -Force -Path $output | Out-Null
        & "$bin\llvm-strip.exe" --strip-unneeded -o "$output\libomni_ffi.so" "$targetDir\$triple\$profile\libomni_ffi.so"
        if ($LASTEXITCODE -ne 0) { throw "Staging libomni_ffi.so for $name failed." }
        Write-Host "Built $output\libomni_ffi.so ($profile)"
    }
} finally {
    Pop-Location
    foreach ($entry in $previous.GetEnumerator()) {
        if ($null -eq $entry.Value) {
            Remove-Item -LiteralPath "Env:$($entry.Key)" -ErrorAction SilentlyContinue
        } else {
            [Environment]::SetEnvironmentVariable($entry.Key, $entry.Value)
        }
    }
}
