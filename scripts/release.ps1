<#
.SYNOPSIS
    Build the portable release exe.

.DESCRIPTION
    0. Checks the dependencies (scripts/check-dependencies.ps1 -Release); a finding stops the release.
    1. Publishes the single-file standalone build (win-x64-standalone profile).
    2. Generates dist\THIRD_PARTY_NOTICES.txt; a component without a license text stops the release.
    3. Copies the exe and omni\LICENSE to dist (Omni.exe, LICENSE.txt) and writes dist\SHA256SUMS.txt.

.PARAMETER TargetDir
    Cargo's target directory for the release core. Outside the source tree by default, so the release
    build never shares artifacts with development builds.
#>
param(
    [switch]$SkipBuild,
    [string]$TargetDir = ''
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'build-tools-env.ps1')
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path.TrimEnd('\')
if (-not $TargetDir) { $TargetDir = Join-Path ([System.IO.Path]::GetPathRoot($repo)) 'omni-release-target' }
$TargetDir = [System.IO.Path]::GetFullPath($TargetDir).TrimEnd('\')
if ($TargetDir.StartsWith($repo, [StringComparison]::OrdinalIgnoreCase)) {
    throw "TargetDir must be outside the source tree: $TargetDir"
}
$app = Join-Path $repo 'windows-app\src\Omni.Windows.App'
$publishDir = Join-Path $app 'bin\x64\publish-standalone'
$dist = Join-Path $repo 'dist'

# The project file bundles the media DLL only if it exists, so without it the publish succeeds and
# the exe silently has no calls at all (the media engine fails to load). Check before the long build.
if (-not (Get-ChildItem (Join-Path $repo 'native\omni-webrtc-media\build') -Recurse -Filter 'omni_webrtc_media.dll' -ErrorAction SilentlyContinue)) {
    throw 'No native media DLL was built: an exe without it has no audio or video. Run scripts\build-omni-webrtc-media.ps1 -Configuration Release -UseLibWebRtc first (see DEVELOPING.md).'
}

# Dependency gate (docs/decisions/dependency-gate.md): a known vulnerability, a yanked version, a crate
# from an unknown source or under an unknown license stops the release, and so does a check that
# cannot run. OmniReleaseGate makes the NuGet audit of the shell's packages fail the build the same way.
& powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'check-dependencies.ps1') -Release
if ($LASTEXITCODE -ne 0) { throw "dependency check failed ($LASTEXITCODE)" }

if (-not $SkipBuild) {
    dotnet publish (Join-Path $app 'Omni.Windows.App.csproj') -p:PublishProfile=win-x64-standalone -p:OmniReleaseGate=true "-p:OmniCoreTargetDir=$TargetDir"
    if ($LASTEXITCODE -ne 0) { throw "dotnet publish failed ($LASTEXITCODE)" }
}

$exe = Join-Path $publishDir 'Omni.exe'
if (-not (Test-Path $exe)) { throw "Published exe not found: $exe" }

New-Item -ItemType Directory -Force $dist | Out-Null

# Third-party notices (scripts/generate-third-party-notices.ps1). Generated after publish so the
# shell's project.assets.json exists; a component without license text fails the release. The
# closure must match the publish: OmniDevTools adds omni-ffi/dev-tools to the core build.
$notices = Join-Path $dist 'THIRD_PARTY_NOTICES.txt'
$cargoFeatures = @()
if ($env:OmniDevTools -eq 'true') { $cargoFeatures += 'omni-ffi/dev-tools' }
$generatorArgs = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File',
    (Join-Path $PSScriptRoot 'generate-third-party-notices.ps1'), '-Output', $notices)
if ($cargoFeatures.Count -gt 0) { $generatorArgs += @('-CargoFeatures', ($cargoFeatures -join ',')) }
$publishDeps = @(Get-ChildItem (Join-Path $app 'obj') -Recurse -Filter 'Omni.deps.json' -File -ErrorAction SilentlyContinue |
    Where-Object { $_.FullName -match '\\Release\\' -and $_.FullName -match '\\win-x64\\' } |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1)
if ($publishDeps) { $generatorArgs += @('-PublishDeps', $publishDeps.FullName) }
& powershell @generatorArgs
if ($LASTEXITCODE -ne 0) { throw "third-party notices generation failed ($LASTEXITCODE)" }

Copy-Item $exe (Join-Path $dist 'Omni.exe') -Force
Copy-Item (Join-Path $repo 'LICENSE') (Join-Path $dist 'LICENSE.txt') -Force
$exeHash = (Get-FileHash (Join-Path $dist 'Omni.exe') -Algorithm SHA256).Hash.ToLowerInvariant()
$noticesHash = (Get-FileHash $notices -Algorithm SHA256).Hash.ToLowerInvariant()
$licenseHash = (Get-FileHash (Join-Path $dist 'LICENSE.txt') -Algorithm SHA256).Hash.ToLowerInvariant()
[System.IO.File]::WriteAllText((Join-Path $dist 'SHA256SUMS.txt'), "$exeHash  Omni.exe`n$noticesHash  THIRD_PARTY_NOTICES.txt`n$licenseHash  LICENSE.txt`n")
Write-Host ''
Write-Host "dist\Omni.exe  sha256 $exeHash" -ForegroundColor Green
Write-Host "dist\THIRD_PARTY_NOTICES.txt  sha256 $noticesHash" -ForegroundColor Green
Write-Host "dist\LICENSE.txt  sha256 $licenseHash" -ForegroundColor Green
