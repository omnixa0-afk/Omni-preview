<#
.SYNOPSIS
    Generate the third-party notices shipped next to Omni.exe, or inside the Android app.

.DESCRIPTION
    Writes one UTF-8 text file with a section per component: name, version, license id, the full
    license text and copyright lines. Parts:

      Rust      crates linked into omni_ffi.dll and the helper binaries the shell publishes. The
                closure starts at omni-ffi, omni-rendezvous-helper, omni-dht-helper and
                omni-git-helper; only normal dependencies are followed (not dev or build deps) and
                proc-macro crates are skipped, because neither is linked into the shipped binary.
      Vendored C  C sources shipped inside -sys/-src crates (OpenSSL via openssl-src, SQLCipher and
                SQLite via libsqlite3-sys). Every -sys/-src crate in the full build closure must be
                listed in notices/vendored-crates.json or marked "no bundled C".
      Native    libwebrtc and every third_party project the media DLL links. The script first tries
                upstream's tools_webrtc/libs/generate_licenses.py against the GN output; if gn or
                depot_tools state is missing it falls back to notices/native-components.json. Every
                third_party component in the obj/webrtc.lib link inputs must be covered there.
      NuGet     packages from the shell's project.assets.json that carry runtime/compile/native
                assets, minus the Windows App SDK components the csproj drops from publish.
      .NET      self-contained runtime packs (Microsoft.NETCore.App and WindowsDesktop) from the
                publish's downloadDependencies, with their LICENSE and THIRD-PARTY-NOTICES texts.
      Assets    the emoji fonts with OFL-1.1/CC-BY-4.0/Apache-2.0 texts and their NOTICE.

    With -Platform android: the crates of omni_ffi for arm64, the vendored C, the third_party projects of the
    Android kit of libwebrtc (every one in its obj tree must be covered), and the Maven libraries of the
    release build, whose licenses their POMs name. Written where the app takes it as an asset.

    Fail closed: a component with no license text and no SPDX fallback makes the script exit 1 and
    list it. A short NOTICE is never accepted as license text. License texts are deduplicated;
    every crate keeps its own copyright lines.

.PARAMETER Platform
    windows (default) or android.

.PARAMETER Kit
    The Android kit of libwebrtc; as in build-android-media.ps1.

.PARAMETER Output
    Destination file. Defaults to <repo>\dist\THIRD_PARTY_NOTICES.txt, for Android to
    android-app\app\src\release\assets\THIRD_PARTY_NOTICES.txt.

.PARAMETER WebRtcSrc
    WebRTC source checkout. Defaults to OMNI_WEBRTC_SRC, the CMake cache of the native build, or
    E:\OmniDeps\webrtc\src.

.PARAMETER WebRtcOut
    WebRTC GN output directory. Defaults to OMNI_WEBRTC_OUT, the CMake cache, or the single
    <src>\out\*\obj\webrtc.lib that exists.

.PARAMETER CargoFeatures
    Features the publish built omni-ffi with. scripts/release.ps1 passes omni-ffi/dev-tools when
    OmniDevTools is set, so the notices closure matches the shipped DLL.

.PARAMETER PublishDeps
    The publish's Omni.deps.json. Defaults to the newest obj\...\win-x64\Omni.deps.json. It tells
    which runtime packs and runtime DLLs actually ship.
#>
param(
    [ValidateSet('windows', 'android')] [string]$Platform = 'windows',
    [string]$Kit = $env:OMNI_WEBRTC_ANDROID_KIT,
    [string]$Output = '',
    [string]$WebRtcSrc = '',
    [string]$WebRtcOut = '',
    [string[]]$CargoFeatures = @(),
    [string]$PublishDeps = ''
)

$ErrorActionPreference = 'Stop'

$repo = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path.TrimEnd('\')
$android = $Platform -eq 'android'
if (-not $Output) {
    $Output = Join-Path $repo $(if ($android) { 'android-app\app\src\release\assets\THIRD_PARTY_NOTICES.txt' } else { 'dist\THIRD_PARTY_NOTICES.txt' })
}
$Output = [System.IO.Path]::GetFullPath($Output)
$noticesDir = Join-Path $PSScriptRoot 'notices'
$licensesDir = Join-Path $noticesDir 'licenses'
$nativeJsonPath = Join-Path $noticesDir 'native-components.json'
$vendoredJsonPath = Join-Path $noticesDir 'vendored-crates.json'
$nugetUrlAllowlistPath = Join-Path $noticesDir 'nuget-url-allowlist.json'
$tempRoot = Join-Path $repo '.notices-tmp'
$utf8 = New-Object System.Text.UTF8Encoding($false)
$script:missing = New-Object System.Collections.Generic.List[string]

function Read-Text([string]$path) {
    $text = [System.IO.File]::ReadAllText($path, [System.Text.Encoding]::UTF8)
    return $text.TrimStart([char]0xFEFF)
}

function Normalize-License([string]$text) {
    if ($null -eq $text) { return '' }
    $t = $text -replace "`r`n", "`n" -replace "`r", "`n"
    $t = $t.TrimStart([char]0xFEFF)
    $lines = @($t -split "`n" | ForEach-Object { $_.TrimEnd() })
    return (($lines -join "`n").Trim())
}

function Get-License-Hash([string]$text) {
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $bytes = [System.Text.Encoding]::UTF8.GetBytes($text)
        return [System.BitConverter]::ToString($sha.ComputeHash($bytes)).Replace('-', '').ToLowerInvariant()
    } finally {
        $sha.Dispose()
    }
}

function Get-MatchingFiles([string]$dir, [string[]]$patterns) {
    if (-not (Test-Path -LiteralPath $dir)) { return @() }
    $seen = @{}
    $files = New-Object System.Collections.Generic.List[object]
    foreach ($pattern in $patterns) {
        foreach ($file in @(Get-ChildItem -LiteralPath $dir -Filter $pattern -File -ErrorAction SilentlyContinue)) {
            if (-not $seen.ContainsKey($file.FullName)) {
                $seen[$file.FullName] = $true
                [void]$files.Add($file)
            }
        }
    }
    return $files.ToArray()
}

function Split-Spdx([string]$expression) {
    $ids = New-Object System.Collections.Generic.List[string]
    if ([string]::IsNullOrWhiteSpace($expression)) { return $ids.ToArray() }
    $seen = @{}
    foreach ($match in [regex]::Matches($expression, '[A-Za-z0-9][A-Za-z0-9.+-]*(?:\s+WITH\s+[A-Za-z0-9.+-]+)?')) {
        $id = $match.Value.Trim()
        if ($id -match '^(AND|OR|WITH)$') { continue }
        if (-not $seen.ContainsKey($id)) {
            $seen[$id] = $true
            [void]$ids.Add($id)
        }
    }
    return $ids.ToArray()
}

function Resolve-Spdx([string]$expression) {
    $texts = New-Object System.Collections.Generic.List[string]
    $missingIds = New-Object System.Collections.Generic.List[string]
    foreach ($id in (Split-Spdx $expression)) {
        $path = Join-Path $licensesDir ($id + '.txt')
        if (Test-Path -LiteralPath $path) {
            [void]$texts.Add((Read-Text $path))
        } else {
            [void]$missingIds.Add($id)
        }
    }
    return [pscustomobject]@{ Texts = $texts.ToArray(); Missing = $missingIds.ToArray() }
}

function Test-CopyrightNoticeLine([string]$line) {
    if ($line -match '<year>|\[yyyy\]|<copyright holders>|\[name of copyright owner\]') { return $false }
    if ($line -match '^\s*(?i:copyright)\s*(?:\(c\)|\u00A9)') { return $true }
    if ($line -match '^\s*(?i:copyright)\s+\d{4}') { return $true }
    if ($line -cmatch '^\s*Copyright\s+[A-Z]') { return $true }
    if ($line -match '^\s*(?i:(?:\(c\)|\u00A9)\s*\d{4})') { return $true }
    if ($line -match '^\s*(?i:portions\s+copyright)') { return $true }
    return $false
}

function Get-LicenseBody([string]$text) {
    $lines = @($text -split "`n")
    $kept = New-Object System.Collections.Generic.List[string]
    foreach ($line in $lines) {
        if (Test-CopyrightNoticeLine $line) { continue }
        [void]$kept.Add($line)
    }
    $body = ($kept -join "`n")
    $body = [regex]::Replace($body, "(`n){3,}", "`n`n")
    return (Normalize-License $body)
}

function Get-CopyrightLines([string[]]$texts) {
    $seen = @{}
    $lines = New-Object System.Collections.Generic.List[string]
    foreach ($text in @($texts)) {
        foreach ($line in ($text -split "`n")) {
            if (Test-CopyrightNoticeLine $line) {
                $clean = ($line.Trim() -replace '\s+', ' ')
                if ($clean.Length -gt 0 -and $clean.Length -le 300 -and -not $seen.ContainsKey($clean)) {
                    $seen[$clean] = $true
                    [void]$lines.Add($clean)
                }
            }
        }
    }
    return $lines.ToArray()
}

function New-Component {
    param(
        [string]$Part,
        [string]$Name,
        [string]$Version,
        [string]$License,
        [string[]]$LicenseTexts,
        [string[]]$Notices,
        [string[]]$Copyright,
        [string]$Url
    )
    $component = [pscustomobject]@{
        Part = $Part
        Name = $Name
        Version = $Version
        License = $License
        LicenseTexts = @()
        Hashes = @()
        NoticeTexts = @(@($Notices) | Where-Object { $_ })
        Copyright = @(@($Copyright) | Where-Object { $_ })
        Url = $Url
    }
    $unique = New-Object System.Collections.Generic.List[string]
    $hashes = New-Object System.Collections.Generic.List[string]
    $seen = @{}
    foreach ($text in @($LicenseTexts)) {
        $normalized = Normalize-License $text
        if ($normalized.Length -eq 0) { continue }
        # The per-crate copyright notices are listed separately, so the same license body can be
        # printed once for all crates that share it.
        $body = Get-LicenseBody $normalized
        if ($body.Length -eq 0) { $body = $normalized }
        $hash = Get-License-Hash $body
        if (-not $seen.ContainsKey($hash)) {
            $seen[$hash] = $true
            [void]$unique.Add($body)
            [void]$hashes.Add($hash)
        }
    }
    $component.LicenseTexts = $unique.ToArray()
    $component.Hashes = $hashes.ToArray()
    return $component
}

function Get-CargoMetadata {
    $manifest = Join-Path $repo 'core-rust\Cargo.toml'
    $arguments = @('metadata', '--manifest-path', $manifest, '--format-version', '1',
        '--filter-platform', $(if ($android) { 'aarch64-linux-android' } else { 'x86_64-pc-windows-msvc' }), '--locked')
    if (@($CargoFeatures).Count -gt 0) {
        $arguments += @('--features', (@($CargoFeatures) -join ','))
    }
    # Windows PowerShell treats Cargo's download/progress output on stderr as error records.
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $jsonText = (& cargo @arguments) -join "`n"
        $metadataExit = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previous
    }
    if ($metadataExit -ne 0) { throw 'cargo metadata failed; cannot list Rust crates' }
    return ($jsonText | ConvertFrom-Json)
}

function Get-PackageClosure($meta, [bool]$includeBuild, [bool]$skipProcMacro) {
    $packages = @{}
    foreach ($package in @($meta.packages)) { $packages[$package.id] = $package }
    $nodes = @{}
    foreach ($node in @($meta.resolve.nodes)) { $nodes[$node.id] = $node }
    $workspaceIds = @{}
    foreach ($id in @($meta.workspace_members)) { $workspaceIds[$id] = $true }

    $roots = New-Object System.Collections.Generic.List[string]
    # The phone's app has no helper programs: what they do runs inside omni_ffi.
    $names = if ($android) { @('omni-ffi') } else { @('omni-ffi', 'omni-rendezvous-helper', 'omni-dht-helper', 'omni-git-helper') }
    foreach ($name in $names) {
        $match = @($meta.packages | Where-Object { $_.name -eq $name -and $workspaceIds.ContainsKey($_.id) })[0]
        if (-not $match) { throw "workspace package not found: $name" }
        [void]$roots.Add($match.id)
    }

    $seen = New-Object 'System.Collections.Generic.HashSet[string]'
    $stack = New-Object 'System.Collections.Generic.Stack[string]'
    foreach ($root in $roots) { $stack.Push($root) }
    while ($stack.Count -gt 0) {
        $id = $stack.Pop()
        $package = $packages[$id]
        if (-not $package) { continue }
        $isProcMacro = $false
        foreach ($target in @($package.targets)) {
            if (@($target.kind) -contains 'proc-macro') { $isProcMacro = $true; break }
        }
        if ($skipProcMacro -and $isProcMacro) { continue }
        if (-not $seen.Add($id)) { continue }
        $node = $nodes[$id]
        if (-not $node) { continue }
        foreach ($dep in @($node.deps)) {
            $kinds = @($dep.dep_kinds)
            $follow = ($kinds.Count -eq 0)
            foreach ($kind in $kinds) {
                $kindName = "$($kind.kind)"
                if ($null -eq $kind.kind -or $kindName -eq '' -or $kindName -eq 'normal' -or
                    ($includeBuild -and $kindName -eq 'build')) {
                    $follow = $true
                    break
                }
            }
            if ($follow) { $stack.Push($dep.pkg) }
        }
    }
    return $seen
}

function Get-RustComponents($meta, $shipsIds) {
    $packages = @{}
    foreach ($package in @($meta.packages)) { $packages[$package.id] = $package }
    $workspaceIds = @{}
    foreach ($id in @($meta.workspace_members)) { $workspaceIds[$id] = $true }

    $components = New-Object System.Collections.Generic.List[object]
    foreach ($id in $shipsIds) {
        if ($workspaceIds.ContainsKey($id)) { continue }
        $package = $packages[$id]
        $dir = Split-Path -Parent $package.manifest_path
        $licenseFiles = @(Get-MatchingFiles $dir @('LICENSE*', 'COPYING*', 'LICENCE*'))
        $noticeFiles = @(Get-MatchingFiles $dir @('NOTICE*'))

        if ($package.license_file) {
            if ([System.IO.Path]::IsPathRooted($package.license_file)) {
                $licenseFile = $package.license_file
            } else {
                $licenseFile = Join-Path $dir $package.license_file
            }
            if (Test-Path -LiteralPath $licenseFile) {
                $already = $false
                foreach ($file in $licenseFiles) {
                    if ($file.FullName -eq $licenseFile) { $already = $true; break }
                }
                if (-not $already) {
                    $licenseFiles = @($licenseFiles) + @(Get-Item -LiteralPath $licenseFile)
                }
            }
        }

        $licenseTexts = @()
        foreach ($file in $licenseFiles) { $licenseTexts += (Read-Text $file.FullName) }
        $noticeTexts = @()
        foreach ($file in $noticeFiles) { $noticeTexts += (Read-Text $file.FullName) }

        $copyright = @(Get-CopyrightLines $licenseTexts)
        if ($copyright.Count -eq 0 -and @($package.authors).Count -gt 0) {
            $authors = (@($package.authors) | Where-Object { $_ }) -join '; '
            if ($authors) { $copyright = @("Authors: $authors") }
        }

        $license = $package.license
        if (-not $license) {
            if ($licenseFiles.Count -gt 0) { $license = 'See included license files' }
            else { $license = 'Unknown' }
        }

        if ($licenseTexts.Count -eq 0) {
            $spdx = Resolve-Spdx $package.license
            if ($spdx.Texts.Count -gt 0) {
                $licenseTexts = $spdx.Texts
            } else {
                $missingWhat = if ($spdx.Missing.Count -gt 0) { ($spdx.Missing -join ', ') } else { $package.license }
                [void]$script:missing.Add("Rust $($package.name) $($package.version): no license text (declared: $missingWhat)")
            }
        }

        [void]$components.Add((New-Component -Part 'Rust' -Name $package.name -Version $package.version `
            -License $license -LicenseTexts $licenseTexts -Notices $noticeTexts -Copyright $copyright))
    }
    return $components.ToArray()
}

function Resolve-VendoredPath([string]$path, [string]$crateDir) {
    if ($path -like 'notices/*') {
        return (Join-Path $noticesDir $path.Substring('notices/'.Length))
    }
    return (Join-Path $crateDir $path)
}

function Get-VendoredComponents($meta, $fullIds) {
    if (-not (Test-Path -LiteralPath $vendoredJsonPath)) {
        throw "vendored crate list not found: $vendoredJsonPath"
    }
    $vendored = Read-Text $vendoredJsonPath | ConvertFrom-Json
    $entries = @{}
    foreach ($property in @($vendored.crates.PSObject.Properties)) { $entries[$property.Name] = $property.Value }

    $packages = @{}
    foreach ($package in @($meta.packages)) { $packages[$package.id] = $package }

    $components = New-Object System.Collections.Generic.List[object]
    $added = @{}
    foreach ($id in $fullIds) {
        $package = $packages[$id]
        if (-not $package) { continue }
        if ($package.name -notmatch '-(sys|src)$') { continue }
        if (-not $entries.ContainsKey($package.name)) {
            [void]$script:missing.Add("Vendored C check: $($package.name) $($package.version) is a -sys/-src crate but has no entry in notices/vendored-crates.json")
            continue
        }
        $entry = $entries[$package.name]
        if ($entry.bundledC -eq $false) { continue }
        if ($added.ContainsKey($package.name)) { continue }
        $added[$package.name] = $true

        $crateDir = Split-Path -Parent $package.manifest_path
        $licenseTexts = @()
        foreach ($relative in @($entry.licenseFiles)) {
            if (-not $relative) { continue }
            $path = Resolve-VendoredPath $relative $crateDir
            if (Test-Path -LiteralPath $path) {
                $licenseTexts += (Read-Text $path)
            } else {
                [void]$script:missing.Add("Vendored C $($package.name): license file not found ($relative)")
            }
        }
        $noticeTexts = @()
        foreach ($relative in @($entry.noticeFiles)) {
            if (-not $relative) { continue }
            $path = Resolve-VendoredPath $relative $crateDir
            if (Test-Path -LiteralPath $path) {
                $noticeTexts += (Read-Text $path)
            } else {
                [void]$script:missing.Add("Vendored C $($package.name): notice file not found ($relative)")
            }
        }
        $copyright = @($entry.copyright) + @(Get-CopyrightLines $licenseTexts)
        $name = $entry.displayName
        if (-not $name) { $name = $package.name }
        $license = $entry.license
        if (-not $license) { $license = 'See included license files' }
        $component = New-Component -Part 'VendoredC' -Name $name -Version $package.version `
            -License $license -LicenseTexts $licenseTexts -Notices $noticeTexts -Copyright $copyright
        if ($component.LicenseTexts.Count -eq 0) {
            [void]$script:missing.Add("Vendored C $($package.name) $($package.version): no license text")
        }
        [void]$components.Add($component)
    }
    return $components.ToArray()
}

function Find-WebRtcSrc {
    if ($WebRtcSrc) { return [System.IO.Path]::GetFullPath($WebRtcSrc).TrimEnd('\') }
    if ($env:OMNI_WEBRTC_SRC) { return [System.IO.Path]::GetFullPath($env:OMNI_WEBRTC_SRC).TrimEnd('\') }
    $buildRoot = Join-Path $repo 'native\omni-webrtc-media\build'
    if (Test-Path -LiteralPath $buildRoot) {
        $caches = @(Get-ChildItem -LiteralPath $buildRoot -Recurse -Filter 'CMakeCache.txt' -File -ErrorAction SilentlyContinue)
        $ordered = @($caches | Where-Object { $_.DirectoryName -match 'Release-libwebrtc$' }) +
                   @($caches | Where-Object { $_.DirectoryName -notmatch 'Release-libwebrtc$' })
        foreach ($cache in $ordered) {
            foreach ($line in Get-Content -LiteralPath $cache.FullName -Encoding UTF8) {
                if ($line -match '^OMNI_WEBRTC_MEDIA_WEBRTC_SRC:PATH=(.+)$') { return $Matches[1].TrimEnd('\') }
            }
        }
    }
    $default = 'E:\OmniDeps\webrtc\src'
    if (Test-Path -LiteralPath (Join-Path $default 'BUILD.gn')) { return $default }
    return ''
}

function Find-WebRtcOut([string]$src) {
    if ($WebRtcOut) { return [System.IO.Path]::GetFullPath($WebRtcOut).TrimEnd('\') }
    if ($env:OMNI_WEBRTC_OUT) { return [System.IO.Path]::GetFullPath($env:OMNI_WEBRTC_OUT).TrimEnd('\') }
    $buildRoot = Join-Path $repo 'native\omni-webrtc-media\build'
    if (Test-Path -LiteralPath $buildRoot) {
        $caches = @(Get-ChildItem -LiteralPath $buildRoot -Recurse -Filter 'CMakeCache.txt' -File -ErrorAction SilentlyContinue)
        $ordered = @($caches | Where-Object { $_.DirectoryName -match 'Release-libwebrtc$' }) +
                   @($caches | Where-Object { $_.DirectoryName -notmatch 'Release-libwebrtc$' })
        foreach ($cache in $ordered) {
            foreach ($line in Get-Content -LiteralPath $cache.FullName -Encoding UTF8) {
                if ($line -match '^OMNI_WEBRTC_MEDIA_WEBRTC_OUT:PATH=(.+)$') { return $Matches[1].TrimEnd('\') }
            }
        }
    }
    if (-not $src) { return '' }
    $candidates = @(Get-ChildItem -LiteralPath (Join-Path $src 'out') -Directory -ErrorAction SilentlyContinue |
        Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName 'obj\webrtc.lib') })
    if ($candidates.Count -eq 1) { return $candidates[0].FullName.TrimEnd('\') }
    $preferred = $candidates | Where-Object { $_.Name -eq 'omni-win-x64-noh264' } | Select-Object -First 1
    if ($preferred) { return $preferred.FullName.TrimEnd('\') }
    if ($candidates.Count -gt 1) { throw "several WebRTC out directories have obj\webrtc.lib: $(($candidates | ForEach-Object { $_.FullName }) -join ', '); pass -WebRtcOut" }
    return ''
}

function ConvertFrom-UpstreamMarkdown([string]$markdown) {
    $components = New-Object System.Collections.Generic.List[object]
    $nameMap = @{
        'webrtc' = 'WebRTC'
        'abseil-cpp' = 'Abseil'
        'boringssl' = 'BoringSSL'
        'dav1d' = 'dav1d'
        'fft' = 'FFT (modules/third_party/fft)'
        'g711' = 'G.711'
        'g722' = 'G.722'
        'libaom' = 'libaom'
        'libjpeg_turbo' = 'libjpeg-turbo'
        'libsrtp' = 'libsrtp'
        'libvpx' = 'libvpx'
        'libyuv' = 'libyuv'
        'opus' = 'Opus'
        'ooura' = 'Ooura FFT'
        'perfetto' = 'Perfetto'
        'pffft' = 'PFFFT'
        'protobuf' = 'Protobuf'
        'rnnoise' = 'RNNoise'
        'spl_sqrt_floor' = 'spl_sqrt_floor'
        'libc++' = 'libc++'
        'libc++abi' = 'libc++abi'
        'compiler-rt' = 'compiler-rt builtins'
        'fiat' = 'Fiat (BoringSSL)'
    }
    foreach ($section in [regex]::Split($markdown, '(?m)^# ')) {
        if ($section.Trim().Length -eq 0) { continue }
        $newline = $section.IndexOf("`n")
        if ($newline -lt 1) { continue }
        $key = $section.Substring(0, $newline).Trim()
        $body = $section.Substring($newline + 1)
        $match = [regex]::Match($body, '(?s)```\r?\n(.*?)\r?\n```')
        if (-not $match.Success) { continue }
        $text = [System.Net.WebUtility]::HtmlDecode($match.Groups[1].Value)
        $name = $key
        if ($nameMap.ContainsKey($key)) { $name = $nameMap[$key] }
        $license = 'See included license'
        $json = $null
        if (Test-Path -LiteralPath $nativeJsonPath) {
            $json = Read-Text $nativeJsonPath | ConvertFrom-Json
            foreach ($known in @($json.components)) {
                if ($known.name -eq $name) { $license = $known.license; break }
            }
        }
        $copyright = @(Get-CopyrightLines @($text))
        [void]$components.Add((New-Component -Part 'Native' -Name $name -Version '' `
            -License $license -LicenseTexts @($text) -Notices @() -Copyright $copyright))
    }
    return $components.ToArray()
}

function Invoke-UpstreamNativeTool([string]$src, [string]$outDir) {
    $tool = Join-Path $src 'tools_webrtc\libs\generate_licenses.py'
    if (-not (Test-Path -LiteralPath $tool)) { return $null }
    $gn = ''
    foreach ($candidate in @((Join-Path $src 'buildtools\win\gn.exe'), (Join-Path $src 'third_party\gn\gn.exe'))) {
        if (Test-Path -LiteralPath $candidate) { $gn = $candidate; break }
    }
    if (-not $gn) { return $null }
    if (-not (Get-Command python -ErrorAction SilentlyContinue)) { return $null }

    $work = Join-Path $tempRoot 'native-upstream'
    New-Item -ItemType Directory -Force $work | Out-Null
    $log = Join-Path $work 'run.log'
    $oldPath = $env:PATH
    $oldToolchain = $env:DEPOT_TOOLS_WIN_TOOLCHAIN
    $env:PATH = "$(Split-Path -Parent $gn);$(Join-Path $src 'third_party\depot_tools');$(Join-Path $src 'third_party\ninja');$env:PATH"
    $env:DEPOT_TOOLS_WIN_TOOLCHAIN = '0'
    $exitCode = 1
    try {
        & python $tool --target webrtc $work $outDir *> $log
        $exitCode = $LASTEXITCODE
    } catch {
        $exitCode = 1
    } finally {
        $env:PATH = $oldPath
        if ($null -eq $oldToolchain) {
            Remove-Item Env:DEPOT_TOOLS_WIN_TOOLCHAIN -ErrorAction SilentlyContinue
        } else {
            $env:DEPOT_TOOLS_WIN_TOOLCHAIN = $oldToolchain
        }
    }
    if ($exitCode -ne 0) { return $null }
    $markdownPath = Join-Path $work 'LICENSE.md'
    if (-not (Test-Path -LiteralPath $markdownPath)) { return $null }
    $components = @(ConvertFrom-UpstreamMarkdown (Read-Text $markdownPath))
    if ($components.Count -eq 0) { return $null }
    return $components
}

function Get-NativeComponents([string]$src, [string]$outDir) {
    $upstream = $(if (-not $android) { Invoke-UpstreamNativeTool $src $outDir })
    if ($upstream) {
        Write-Host "Native notices: upstream generate_licenses.py ($($upstream.Count) components)"
        return $upstream
    }
    Write-Host 'Native notices: from notices/native-components.json'

    if (-not (Test-Path -LiteralPath $nativeJsonPath)) { throw "native components list not found: $nativeJsonPath" }
    $json = Read-Text $nativeJsonPath | ConvertFrom-Json
    $components = New-Object System.Collections.Generic.List[object]
    foreach ($entry in @($json.components)) {
        if ($entry.platform -and $entry.platform -ne $Platform) { continue }
        $licenseTexts = @()
        $notices = @()
        foreach ($relative in @($entry.licenseFiles)) {
            if (-not $relative) { continue }
            $path = Join-Path $src $relative
            if (-not (Test-Path -LiteralPath $path)) {
                [void]$script:missing.Add("Native $($entry.name): license file not found ($relative)")
                continue
            }
            $licenseTexts += (Read-Text $path)
            $dir = Split-Path -Parent $path
            foreach ($file in @(Get-MatchingFiles $dir @('NOTICE*'))) {
                $notices += (Read-Text $file.FullName)
            }
        }
        $copyright = @(Get-CopyrightLines $licenseTexts)
        $component = New-Component -Part 'Native' -Name $entry.name -Version '' `
            -License $entry.license -LicenseTexts $licenseTexts -Notices $notices -Copyright $copyright
        if ($component.LicenseTexts.Count -eq 0) {
            [void]$script:missing.Add("Native $($entry.name): no license text")
        }
        [void]$components.Add($component)
    }
    return $components.ToArray()
}

function Get-RepoNativeComponents {
    # Third-party code kept in this repository and compiled into the native media DLL; neither
    # upstream generate_licenses.py nor the libwebrtc list above can see it.
    if (-not (Test-Path -LiteralPath $nativeJsonPath)) { throw "native components list not found: $nativeJsonPath" }
    $json = Read-Text $nativeJsonPath | ConvertFrom-Json
    $components = New-Object System.Collections.Generic.List[object]
    foreach ($entry in @($json.repoComponents)) {
        if (-not $entry -or ($entry.platform -and $entry.platform -ne $Platform)) { continue }
        $licenseTexts = @()
        foreach ($relative in @($entry.licenseFiles)) {
            if (-not $relative) { continue }
            $path = Join-Path $repo $relative
            if (-not (Test-Path -LiteralPath $path)) {
                [void]$script:missing.Add("Native $($entry.name): license file not found ($relative)")
                continue
            }
            $licenseTexts += (Read-Text $path)
        }
        $copyright = @(Get-CopyrightLines $licenseTexts)
        $component = New-Component -Part 'Native' -Name $entry.name -Version '' `
            -License $entry.license -LicenseTexts $licenseTexts -Notices @() -Copyright $copyright
        if ($component.LicenseTexts.Count -eq 0) {
            [void]$script:missing.Add("Native $($entry.name): no license text")
        }
        [void]$components.Add($component)
    }
    return $components.ToArray()
}

function Get-NativeLinkComponents([string]$outDir) {
    $ninja = Join-Path $outDir 'obj\webrtc.ninja'
    if (-not (Test-Path -LiteralPath $ninja)) {
        throw "WebRTC link inputs not found: $ninja"
    }
    $line = @([System.IO.File]::ReadAllLines($ninja) | Where-Object { $_ -like 'build obj/webrtc.lib:*' })[0]
    if (-not $line) { throw "obj/webrtc.lib build line not found in $ninja" }

    $names = New-Object 'System.Collections.Generic.HashSet[string]'
    foreach ($match in [regex]::Matches($line, '(?:buildtools/)?third_party/([\w\-+]+)')) {
        [void]$names.Add($match.Groups[1].Value)
    }
    $fromNinja = $names.Count
    if ($fromNinja -lt 10) {
        [void]$script:missing.Add("Native link check: only $fromNinja third_party components extracted from webrtc.ninja (expected at least 10); the link inputs were not parsed")
    }
    # Linked separately by native/omni-webrtc-media/CMakeLists.txt.
    foreach ($extra in @('libc++', 'opus', 'compiler-rt')) { [void]$names.Add($extra) }
    return $names
}

function Get-AndroidKitComponents {
    # Every third_party project with objects in the kit: libwebrtc.a names its members without folders.
    $kitDir = $Kit
    if (-not $kitDir) {
        $kitDir = Get-ChildItem 'D:\OmniDeps\webrtc-android' -Directory -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTime -Descending | Select-Object -First 1 -ExpandProperty FullName
    }
    $obj = if ($kitDir) { Join-Path $kitDir 'out\omni-android-arm64\obj' } else { '' }
    if (-not $obj -or -not (Test-Path -LiteralPath $obj)) { throw 'No Android kit of libwebrtc: pass -Kit or set OMNI_WEBRTC_ANDROID_KIT.' }
    $names = New-Object 'System.Collections.Generic.HashSet[string]'
    foreach ($thirdParty in @(Get-ChildItem -LiteralPath $obj -Recurse -Directory -Filter 'third_party')) {
        foreach ($project in @(Get-ChildItem -LiteralPath $thirdParty.FullName -Directory)) {
            if (@(Get-ChildItem -LiteralPath $project.FullName -Recurse -File).Count -gt 0) { [void]$names.Add($project.Name) }
        }
    }
    if ($names.Count -lt 10) { [void]$script:missing.Add("Native link check: only $($names.Count) third_party projects in the Android kit (expected at least 10)") }
    return $names
}

function Get-MavenLicenses([string]$cache, [string]$group, [string]$name, [string]$version) {
    # A POM without licenses has them in its parent.
    for ($depth = 0; $depth -lt 6 -and $name; $depth++) {
        $dir = Join-Path $cache "$group\$name\$version"
        $file = @(Get-ChildItem -LiteralPath $dir -Recurse -Filter '*.pom' -File -ErrorAction SilentlyContinue)[0]
        if (-not $file) { return $null }
        $pom = ([xml](Read-Text $file.FullName)).project
        $licenses = @($pom.licenses.license | Where-Object { $_ })
        if ($licenses.Count -gt 0) {
            return [pscustomobject]@{
                Licenses = $licenses
                By = @(@($pom.developers.developer | ForEach-Object { $_.name; $_.organization }) + @($pom.organization.name) | Where-Object { $_ } | Select-Object -Unique)
            }
        }
        $group = "$($pom.parent.groupId)"; $name = "$($pom.parent.artifactId)"; $version = "$($pom.parent.version)"
    }
    return $null
}

function Get-PackedNotices([System.IO.Stream]$stream) {
    # The NOTICE files inside a jar, or inside the jar of an aar.
    $texts = @()
    $zip = New-Object System.IO.Compression.ZipArchive($stream, [System.IO.Compression.ZipArchiveMode]::Read)
    try {
        foreach ($entry in $zip.Entries) {
            if ($entry.FullName -match '(^|/)NOTICE(\.txt|\.md)?$') {
                $reader = New-Object System.IO.StreamReader($entry.Open(), [System.Text.Encoding]::UTF8)
                try { $texts += $reader.ReadToEnd() } finally { $reader.Dispose() }
            } elseif ($entry.FullName -eq 'classes.jar') {
                $copy = New-Object System.IO.MemoryStream
                $inner = $entry.Open()
                try { $inner.CopyTo($copy) } finally { $inner.Dispose() }
                $copy.Position = 0
                $texts += @(Get-PackedNotices $copy)
            }
        }
    } finally { $zip.Dispose() }
    return $texts
}

function Get-MavenComponents {
    Add-Type -AssemblyName System.IO.Compression
    $list = Join-Path $tempRoot 'libraries.txt'
    $gradle = Join-Path $repo 'android-app\gradlew.bat'
    # Gradle writes warnings to stderr, which Windows PowerShell takes for errors.
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & $gradle -p (Join-Path $repo 'android-app') ':app:listLibraries' "-PomniLibraries=$list" --quiet | Out-Host
        $gradleExit = $LASTEXITCODE
    } finally { $ErrorActionPreference = $previous }
    if ($gradleExit -ne 0 -or -not (Test-Path -LiteralPath $list)) { throw 'gradle listLibraries failed; cannot list the Android libraries' }
    $gradleHome = if ($env:GRADLE_USER_HOME) { $env:GRADLE_USER_HOME } else { Join-Path $env:USERPROFILE '.gradle' }
    $cache = Join-Path $gradleHome 'caches\modules-2\files-2.1'

    $components = New-Object System.Collections.Generic.List[object]
    foreach ($line in [System.IO.File]::ReadAllLines($list)) {
        $group, $name, $version = $line -split ':'
        $found = Get-MavenLicenses $cache $group $name $version
        if (-not $found) {
            [void]$script:missing.Add("Maven ${line}: no license in its POM")
            continue
        }
        $ids = @()
        $texts = @()
        foreach ($license in $found.Licenses) {
            if ("$($license.name) $($license.url)" -match '(?i)apache.*2\.0') { $ids += 'Apache-2.0' }
            elseif ("$($license.name)" -match '(?i)^(the )?MIT( license)?$') { $ids += 'MIT' }
            elseif ("$($license.url)" -match '/libyuv/') {
                # CameraX carries libyuv.
                $ids += 'BSD-3-Clause (libyuv)'
                $texts += (Read-Text (Join-Path $webRtcSrc 'third_party\libyuv\LICENSE'))
            }
            else { [void]$script:missing.Add("Maven ${line}: unknown license '$($license.name)'") }
        }
        $notices = @()
        foreach ($file in @(Get-ChildItem -LiteralPath (Join-Path $cache "$group\$name\$version") -Recurse -File | Where-Object { $_.Extension -in '.jar', '.aar' })) {
            $stream = [System.IO.File]::OpenRead($file.FullName)
            try { $notices += @(Get-PackedNotices $stream) } finally { $stream.Dispose() }
        }
        $texts = @($ids | Where-Object { $_ -notmatch 'libyuv' } | Select-Object -Unique | ForEach-Object { (Resolve-Spdx $_).Texts }) + $texts
        $by = if (@($found.By).Count -gt 0) { @("Authors: $(@($found.By) -join '; ')") } else { @() }
        [void]$components.Add((New-Component -Part 'Maven' -Name "${group}:$name" -Version $version `
            -License (@($ids | Select-Object -Unique) -join ' / ') -LicenseTexts $texts -Notices @($notices | Select-Object -Unique) -Copyright $by))
    }
    if ($components.Count -lt 20) { [void]$script:missing.Add("Maven: only $($components.Count) libraries listed (expected at least 20)") }
    return $components.ToArray()
}

function Assert-NativeLinkCoverage($linkNames) {
    if (-not (Test-Path -LiteralPath $nativeJsonPath)) {
        [void]$script:missing.Add("Native link check: notices/native-components.json not found")
        return
    }
    $json = Read-Text $nativeJsonPath | ConvertFrom-Json
    $covered = @{}
    foreach ($entry in @($json.components) + @($json.repoComponents)) {
        foreach ($name in @($entry.linkNames | Where-Object { $_ })) { $covered[$name] = $true }
    }
    $missingLinks = @($linkNames | Where-Object { -not $covered.ContainsKey($_) } | Sort-Object)
    foreach ($name in $missingLinks) {
        [void]$script:missing.Add("Native link check: '$name' is linked but has no entry in notices/native-components.json")
    }
    $listed = (@($linkNames | Sort-Object) -join ', ')
    if ($missingLinks.Count -eq 0) {
        Write-Host "Native link check: $($linkNames.Count) components ($listed); all covered by native-components.json"
    } else {
        Write-Host "Native link check: $($linkNames.Count) components ($listed); MISSING: $($missingLinks -join ', ')" -ForegroundColor Red
    }
}

function Get-UnusedWinAppSdkPackages {
    $csproj = Join-Path $repo 'windows-app\src\Omni.Windows.App\Omni.Windows.App.csproj'
    $unused = New-Object System.Collections.Generic.List[string]
    if (-not (Test-Path -LiteralPath $csproj)) { return $unused.ToArray() }
    $text = Read-Text $csproj
    $match = [regex]::Match($text, '<OmniUnusedWinAppSdkPackage\s+Include="([^"]+)"')
    if ($match.Success) {
        foreach ($name in ($match.Groups[1].Value -split ';')) {
            if ($name.Trim()) { [void]$unused.Add($name.Trim().ToLowerInvariant()) }
        }
    }
    return $unused.ToArray()
}

function Test-PackageHasRuntimeFiles([string]$packageDir) {
    foreach ($sub in @('lib', 'runtimes', 'runtimes-framework', 'runtimes-win', 'metadata')) {
        $dir = Join-Path $packageDir $sub
        if (-not (Test-Path -LiteralPath $dir)) { continue }
        $files = @(Get-ChildItem -LiteralPath $dir -Recurse -File -ErrorAction SilentlyContinue |
            Where-Object { $_.Extension -in @('.dll', '.winmd') })
        if ($files.Count -gt 0) { return $true }
    }
    return $false
}

function Get-NuGetComponents {
    $project = Join-Path $repo 'windows-app\src\Omni.Windows.App'
    $assetsPath = Join-Path $project 'obj\project.assets.json'
    if (-not (Test-Path -LiteralPath $assetsPath)) {
        throw "project.assets.json not found: $assetsPath. Restore the shell first (dotnet restore)."
    }
    $assets = Read-Text $assetsPath | ConvertFrom-Json
    $targetProperties = @($assets.targets.PSObject.Properties)
    $targetProperty = @($targetProperties | Where-Object { $_.Name -match '/win-x64$' })[0]
    if (-not $targetProperty) { $targetProperty = $targetProperties[0] }
    $packageRoots = @($assets.packageFolders.PSObject.Properties.Name)
    $unused = @(Get-UnusedWinAppSdkPackages)
    $buildOnly = @('microsoft.net.illink.tasks', 'microsoft.windows.sdk.buildtools', 'microsoft.windows.sdk.buildtools.msix')
    $urlAllowlist = @{}
    if (Test-Path -LiteralPath $nugetUrlAllowlistPath) {
        $allowlist = Read-Text $nugetUrlAllowlistPath | ConvertFrom-Json
        foreach ($property in @($allowlist.packages.PSObject.Properties)) {
            $urlAllowlist[$property.Name.ToLowerInvariant()] = $property.Value
        }
    }
    $components = New-Object System.Collections.Generic.List[object]

    foreach ($libraryProperty in @($targetProperty.Value.PSObject.Properties)) {
        $libraryKey = $libraryProperty.Name
        $library = $libraryProperty.Value
        if ($library.type -ne 'package') { continue }
        $slash = $libraryKey.LastIndexOf('/')
        if ($slash -lt 1) { continue }
        $id = $libraryKey.Substring(0, $slash)
        $version = $libraryKey.Substring($slash + 1)
        $idLower = $id.ToLowerInvariant()
        if ($unused -contains $idLower -or $buildOnly -contains $idLower) { continue }

        $ships = $false
        foreach ($assetKind in @('compile', 'runtime', 'native', 'runtimeTargets')) {
            if (@($library.PSObject.Properties.Name) -contains $assetKind) { $ships = $true; break }
        }

        $packageDir = ''
        foreach ($root in $packageRoots) {
            $candidate = Join-Path $root (Join-Path $idLower $version.ToLowerInvariant())
            if (Test-Path -LiteralPath $candidate) { $packageDir = $candidate; break }
        }
        if (-not $packageDir) {
            if ($ships) {
                [void]$script:missing.Add("NuGet ${id} ${version}: package directory not found under the NuGet global packages folders")
            }
            continue
        }
        if (-not $ships -and -not (Test-PackageHasRuntimeFiles $packageDir)) { continue }

        $expression = ''
        $licenseUrl = ''
        $copyrightText = ''
        $nuspec = @(Get-ChildItem -LiteralPath $packageDir -Filter '*.nuspec' -File -ErrorAction SilentlyContinue) | Select-Object -First 1
        if ($nuspec) {
            try {
                [xml]$spec = Read-Text $nuspec.FullName
                $licenseNode = $spec.SelectSingleNode('/*[local-name()="package"]/*[local-name()="metadata"]/*[local-name()="license"]')
                if ($licenseNode) {
                    if ($licenseNode.GetAttribute('type') -eq 'expression') { $expression = $licenseNode.InnerText.Trim() }
                }
                $urlNode = $spec.SelectSingleNode('/*[local-name()="package"]/*[local-name()="metadata"]/*[local-name()="licenseUrl"]')
                if ($urlNode) { $licenseUrl = $urlNode.InnerText.Trim() }
                $copyrightNode = $spec.SelectSingleNode('/*[local-name()="package"]/*[local-name()="metadata"]/*[local-name()="copyright"]')
                if ($copyrightNode) { $copyrightText = $copyrightNode.InnerText.Trim() }
            } catch {
                Write-Host "NuGet ${id} ${version}: could not parse nuspec ($($_.Exception.Message))"
            }
        }

        $licenseFiles = @(Get-MatchingFiles $packageDir @('LICENSE*', 'license.txt', 'LICENCE*'))
        $noticeFiles = @(Get-MatchingFiles $packageDir @('NOTICE*', 'THIRD-PARTY-NOTICES*', 'ThirdPartyNotices*'))
        $licenseTexts = @()
        foreach ($file in $licenseFiles) { $licenseTexts += (Read-Text $file.FullName) }
        $noticeTexts = @()
        foreach ($file in $noticeFiles) { $noticeTexts += (Read-Text $file.FullName) }

        $copyright = @()
        if ($copyrightText) { $copyright += $copyrightText }
        $copyright += @(Get-CopyrightLines $licenseTexts)

        $license = $expression
        if (-not $license) {
            if ($licenseFiles.Count -gt 0) { $license = 'See included license files' }
            elseif ($licenseUrl) { $license = $licenseUrl }
            else { $license = 'Unknown' }
        }

        $url = ''
        if ($licenseTexts.Count -eq 0) {
            if ($expression) {
                $spdx = Resolve-Spdx $expression
                if ($spdx.Texts.Count -gt 0) {
                    $licenseTexts = $spdx.Texts
                } else {
                    $missingWhat = if ($spdx.Missing.Count -gt 0) { ($spdx.Missing -join ', ') } else { $expression }
                    [void]$script:missing.Add("NuGet ${id} ${version}: no license text (declared: $missingWhat)")
                }
            } elseif ($licenseUrl) {
                $url = $licenseUrl
                if ($urlAllowlist.ContainsKey($idLower)) {
                    $allowEntry = $urlAllowlist[$idLower]
                    $allowedTexts = @()
                    foreach ($relative in @($allowEntry.licenseFiles)) {
                        $allowedPath = Join-Path $noticesDir $relative
                        if (Test-Path -LiteralPath $allowedPath) {
                            $allowedTexts += (Read-Text $allowedPath)
                        } else {
                            [void]$script:missing.Add("NuGet ${id} ${version}: allowlist license file not found ($relative)")
                        }
                    }
                    if ($allowedTexts.Count -gt 0) {
                        $licenseTexts = $allowedTexts
                        if ($allowEntry.license) { $license = $allowEntry.license }
                        Write-Host "NuGet ${id} ${version}: license URL only, covered by allowlist"
                    } else {
                        [void]$script:missing.Add("NuGet ${id} ${version}: license URL only and the allowlist carries no text")
                    }
                } else {
                    [void]$script:missing.Add("NuGet ${id} ${version}: license URL only ($licenseUrl); add checked-in text to notices/nuget-url-allowlist.json")
                }
            } else {
                [void]$script:missing.Add("NuGet ${id} ${version}: no license text, no expression and no license URL")
            }
        }

        [void]$components.Add((New-Component -Part 'NuGet' -Name $id -Version $version `
            -License $license -LicenseTexts $licenseTexts -Notices $noticeTexts -Copyright $copyright -Url $url))
    }
    return $components.ToArray()
}

function Find-PublishDeps {
    if ($PublishDeps) {
        if (Test-Path -LiteralPath $PublishDeps) { return [System.IO.Path]::GetFullPath($PublishDeps) }
        throw "Omni.deps.json not found: $PublishDeps"
    }
    $obj = Join-Path $repo 'windows-app\src\Omni.Windows.App\obj'
    if (-not (Test-Path -LiteralPath $obj)) { return '' }
    $files = @(Get-ChildItem -LiteralPath $obj -Recurse -Filter 'Omni.deps.json' -File -ErrorAction SilentlyContinue)
    if ($files.Count -eq 0) { return '' }
    $preferred = @($files | Where-Object { $_.FullName -match '\\Release\\' -and $_.FullName -match '\\win-x64\\' } |
        Sort-Object LastWriteTime -Descending)
    if ($preferred.Count -gt 0) { return $preferred[0].FullName }
    return (@($files | Sort-Object LastWriteTime -Descending)[0]).FullName
}

function Get-DotNetRuntimeComponents {
    $project = Join-Path $repo 'windows-app\src\Omni.Windows.App'
    $assetsPath = Join-Path $project 'obj\project.assets.json'
    if (-not (Test-Path -LiteralPath $assetsPath)) {
        throw "project.assets.json not found: $assetsPath. Restore the shell first (dotnet restore)."
    }
    $assets = Read-Text $assetsPath | ConvertFrom-Json
    $packageRoots = @($assets.packageFolders.PSObject.Properties.Name)

    $depsPath = Find-PublishDeps
    if (-not $depsPath) {
        [void]$script:missing.Add('NuGet: Omni.deps.json not found; publish the shell before generating notices')
        return @()
    }
    $deps = Read-Text $depsPath | ConvertFrom-Json

    $frameworks = @($assets.project.frameworks.PSObject.Properties)
    $framework = @($frameworks | Where-Object { $_.Name -like 'net10.0-windows*' })[0]
    if (-not $framework) { $framework = $frameworks[0] }
    $downloadNames = @()
    foreach ($dependency in @($framework.Value.downloadDependencies)) { $downloadNames += $dependency.name }

    $urlAllowlist = @{}
    if (Test-Path -LiteralPath $nugetUrlAllowlistPath) {
        $allowlist = Read-Text $nugetUrlAllowlistPath | ConvertFrom-Json
        foreach ($property in @($allowlist.packages.PSObject.Properties)) {
            $urlAllowlist[$property.Name.ToLowerInvariant()] = $property.Value
        }
    }

    # Runtime packs and the runtime DLLs they actually put into the publish.
    $packs = @{}
    foreach ($targetProperty in @($deps.targets.PSObject.Properties)) {
        if ($targetProperty.Name -notmatch '/win-x64$') { continue }
        foreach ($libraryProperty in @($targetProperty.Value.PSObject.Properties)) {
            if ($libraryProperty.Name -notmatch '^runtimepack\.(.+)/([^/]+)$') { continue }
            $id = $Matches[1]
            $version = $Matches[2]
            $runtime = $libraryProperty.Value.runtime
            if (-not $runtime) { continue }
            $dlls = @($runtime.PSObject.Properties.Name)
            if ($dlls.Count -eq 0) { continue }
            $packs["$id/$version"] = [pscustomobject]@{ Id = $id; Version = $version; Dlls = $dlls }
        }
    }
    if ($packs.Count -eq 0) {
        [void]$script:missing.Add('NuGet: no runtimepack entries in Omni.deps.json; cannot verify the .NET runtime')
    }

    $components = New-Object System.Collections.Generic.List[object]
    foreach ($pack in @($packs.Values | Sort-Object Id, Version)) {
        $idLower = $pack.Id.ToLowerInvariant()
        $packageDir = ''
        foreach ($root in $packageRoots) {
            $candidate = Join-Path $root (Join-Path $idLower $pack.Version.ToLowerInvariant())
            if (Test-Path -LiteralPath $candidate) { $packageDir = $candidate; break }
        }
        if (-not $packageDir) {
            [void]$script:missing.Add("NuGet $($pack.Id) $($pack.Version): shipped runtime pack directory not found")
            continue
        }

        $licenseFiles = @(Get-MatchingFiles $packageDir @('LICENSE*'))
        $noticeFiles = @(Get-MatchingFiles $packageDir @('THIRD-PARTY-NOTICES*'))
        $licenseTexts = @()
        foreach ($file in $licenseFiles) { $licenseTexts += (Read-Text $file.FullName) }
        $noticeTexts = @()
        foreach ($file in $noticeFiles) { $noticeTexts += (Read-Text $file.FullName) }

        $license = ''
        $copyright = @()
        $nuspec = @(Get-ChildItem -LiteralPath $packageDir -Filter '*.nuspec' -File -ErrorAction SilentlyContinue) | Select-Object -First 1
        if ($nuspec) {
            try {
                [xml]$spec = Read-Text $nuspec.FullName
                $licenseNode = $spec.SelectSingleNode('/*[local-name()="package"]/*[local-name()="metadata"]/*[local-name()="license"]')
                if ($licenseNode -and $licenseNode.GetAttribute('type') -eq 'expression') {
                    $license = $licenseNode.InnerText.Trim()
                }
                $copyrightNode = $spec.SelectSingleNode('/*[local-name()="package"]/*[local-name()="metadata"]/*[local-name()="copyright"]')
                if ($copyrightNode -and $copyrightNode.InnerText.Trim()) { $copyright += $copyrightNode.InnerText.Trim() }
            } catch {
                Write-Host "NuGet $($pack.Id): could not parse runtime pack nuspec ($($_.Exception.Message))"
            }
        }

        if ($licenseTexts.Count -eq 0) {
            if ($urlAllowlist.ContainsKey($idLower)) {
                $allowEntry = $urlAllowlist[$idLower]
                foreach ($relative in @($allowEntry.licenseFiles)) {
                    if (-not $relative) { continue }
                    $allowedPath = Join-Path $noticesDir $relative
                    if (Test-Path -LiteralPath $allowedPath) {
                        $licenseTexts += (Read-Text $allowedPath)
                    } else {
                        [void]$script:missing.Add("NuGet $($pack.Id) $($pack.Version): allowlist license file not found ($relative)")
                    }
                }
                if ($allowEntry.license) { $license = $allowEntry.license }
            } else {
                [void]$script:missing.Add("NuGet $($pack.Id) $($pack.Version): shipped runtime pack has no license text and no allowlist entry")
            }
        }
        if (-not $license) {
            if ($licenseFiles.Count -gt 0) { $license = 'See included license files' }
            else { $license = 'Unknown' }
        }
        $copyright += @(Get-CopyrightLines $licenseTexts)
        $component = New-Component -Part 'DotNet' -Name $pack.Id -Version $pack.Version `
            -License $license -LicenseTexts $licenseTexts -Notices $noticeTexts -Copyright $copyright
        if ($component.LicenseTexts.Count -eq 0) {
            [void]$script:missing.Add("NuGet $($pack.Id) $($pack.Version): shipped runtime pack has no license text")
        }
        [void]$components.Add($component)
        Write-Host "Shipped runtime pack: $($pack.Id) $($pack.Version) -> $($pack.Dlls -join ', ')"
    }

    foreach ($name in $downloadNames) {
        if (-not @($packs.Values | Where-Object { $_.Id -eq $name })) {
            Write-Host "Not shipped (downloadDependency): $name"
        }
    }
    return $components.ToArray()
}

function Get-AssetComponents {
    $assetsDir = Join-Path $repo 'windows-app\src\Omni.Windows.App\Assets'
    $components = New-Object System.Collections.Generic.List[object]
    if (-not (Test-Path -LiteralPath $assetsDir)) { return $components.ToArray() }

    $allFiles = @(Get-ChildItem -LiteralPath $assetsDir -Recurse -File -ErrorAction SilentlyContinue)
    $emojiNoticeTexts = @()
    foreach ($file in $allFiles) {
        if ($file.FullName -match '\\Emoji\\NOTICE\.txt$') { $emojiNoticeTexts += (Read-Text $file.FullName) }
    }
    if ($emojiNoticeTexts.Count -eq 0 -and (Test-Path -LiteralPath (Join-Path $assetsDir 'Emoji'))) {
        [void]$script:missing.Add('Assets: Assets\Emoji\NOTICE.txt is missing')
    }

    $fonts = @(
        @{
            Name = 'Noto Color Emoji'
            File = Join-Path $assetsDir 'Emoji\noto.ttf.gz'
            License = 'OFL-1.1'
            LicenseIds = @('OFL-1.1')
            Copyright = @(Get-CopyrightLines $emojiNoticeTexts)
        },
        @{
            Name = 'Twemoji Mozilla'
            File = Join-Path $assetsDir 'Emoji\twemoji.ttf.gz'
            License = 'CC-BY-4.0 / Apache-2.0'
            LicenseIds = @('CC-BY-4.0', 'Apache-2.0')
            Copyright = @('Graphics by Twitter and other contributors', 'Font build by the Mozilla Foundation')
        }
    )
    foreach ($font in $fonts) {
        if (-not (Test-Path -LiteralPath $font.File)) { continue }
        $texts = @()
        foreach ($licenseId in $font.LicenseIds) {
            $spdx = Resolve-Spdx $licenseId
            if ($spdx.Texts.Count -gt 0) { $texts += $spdx.Texts }
            else { [void]$script:missing.Add("Assets $($font.Name): no license text for $licenseId") }
        }
        $component = New-Component -Part 'Assets' -Name $font.Name -Version '' `
            -License $font.License -LicenseTexts $texts -Notices $emojiNoticeTexts -Copyright $font.Copyright
        if ($component.LicenseTexts.Count -eq 0) {
            [void]$script:missing.Add("Assets $($font.Name): no license text")
        }
        [void]$components.Add($component)
    }

    # Any other third-party asset: a LICENSE/COPYING file is license text; a bare NOTICE is not,
    # so a notice-only asset fails closed until its license text is added.
    foreach ($file in $allFiles) {
        $relative = $file.FullName.Substring($assetsDir.Length).TrimStart('\')
        if ($relative -match '^Emoji\\') { continue }
        if ($file.Name -match '^(LICENSE|LICENCE|COPYING)') {
            $text = Read-Text $file.FullName
            [void]$components.Add((New-Component -Part 'Assets' -Name $relative -Version '' `
                -License 'See included license files' -LicenseTexts @($text) -Notices @() `
                -Copyright @(Get-CopyrightLines @($text))))
        } elseif ($file.Name -match '^NOTICE') {
            $text = Read-Text $file.FullName
            [void]$script:missing.Add("Assets ${relative}: only a NOTICE file; add its license text")
            [void]$components.Add((New-Component -Part 'Assets' -Name $relative -Version '' `
                -License 'See notice' -LicenseTexts @() -Notices @($text) -Copyright @()))
        }
    }
    return $components.ToArray()
}

function Add-Part([System.Text.StringBuilder]$builder, [string]$title, [string]$description, [object[]]$components) {
    [void]$builder.AppendLine('')
    [void]$builder.AppendLine(('=' * 80))
    [void]$builder.AppendLine($title)
    [void]$builder.AppendLine(('=' * 80))
    if ($description) { [void]$builder.AppendLine($description) }
    [void]$builder.AppendLine('')

    $groups = @{}
    foreach ($component in @($components)) {
        $key = 'MISSING'
        if (@($component.Hashes).Count -gt 0) { $key = (@($component.Hashes) -join '+') }
        if (-not $groups.ContainsKey($key)) { $groups[$key] = New-Object System.Collections.ArrayList }
        [void]$groups[$key].Add($component)
    }

    $groupInfo = @()
    foreach ($key in $groups.Keys) {
        $first = @($groups[$key])[0]
        $groupInfo += [pscustomobject]@{ Key = $key; Label = $first.License }
    }
    $groupInfo = @($groupInfo | Sort-Object Label, Key)

    $number = 0
    foreach ($info in $groupInfo) {
        $number++
        $group = @($groups[$info.Key])
        [void]$builder.AppendLine(('-' * 80))
        [void]$builder.AppendLine("License group $number of $($groupInfo.Count): $($info.Label)")
        [void]$builder.AppendLine('')
        [void]$builder.AppendLine('Components:')
        foreach ($component in @($group | Sort-Object Name, Version)) {
            $versionText = ''
            if ($component.Version) { $versionText = " $($component.Version)" }
            [void]$builder.AppendLine("  - $($component.Name)$versionText [$($component.License)]")
            if ($component.Url) { [void]$builder.AppendLine("    License URL: $($component.Url)") }
            foreach ($line in @($component.Copyright)) { [void]$builder.AppendLine("    $line") }
        }
        [void]$builder.AppendLine('')
        [void]$builder.AppendLine('License text:')
        [void]$builder.AppendLine('')
        if (@($group[0].LicenseTexts).Count -eq 0) {
            [void]$builder.AppendLine('[MISSING LICENSE TEXT - see the failure list]')
        } else {
            $firstText = $true
            foreach ($text in @($group[0].LicenseTexts)) {
                if (-not $firstText) {
                    [void]$builder.AppendLine('')
                    [void]$builder.AppendLine('---')
                    [void]$builder.AppendLine('')
                }
                [void]$builder.AppendLine($text)
                $firstText = $false
            }
        }
        [void]$builder.AppendLine('')
    }

    $withExtras = @($components | Where-Object { @($_.NoticeTexts).Count -gt 0 -or $_.Url })
    if ($withExtras.Count -gt 0) {
        [void]$builder.AppendLine(('-' * 80))
        [void]$builder.AppendLine('NOTICES AND ADDITIONAL ATTRIBUTIONS')
        [void]$builder.AppendLine(('-' * 80))
        foreach ($component in @($withExtras | Sort-Object Name, Version)) {
            $versionText = ''
            if ($component.Version) { $versionText = " $($component.Version)" }
            [void]$builder.AppendLine('')
            [void]$builder.AppendLine("$($component.Name)$versionText")
            if ($component.Url) { [void]$builder.AppendLine("License URL: $($component.Url)") }
            foreach ($notice in @($component.NoticeTexts)) {
                [void]$builder.AppendLine('')
                [void]$builder.AppendLine($notice)
            }
        }
        [void]$builder.AppendLine('')
    }
}

function Remove-LocalPaths([string]$text) {
    $result = $text
    foreach ($root in @($repo, $env:USERPROFILE, $env:CARGO_HOME, $env:NUGET_PACKAGES, $WebRtcSrc, $WebRtcOut)) {
        if ($root) { $result = $result -replace [regex]::Escape($root.TrimEnd('\')), '<path>' }
    }
    if ($env:USERNAME) {
        # Only a user path, never a bare word: <drive>:/Users/<name>/... or the same under Documents and Settings
        $user = [regex]::Escape($env:USERNAME)
        $result = $result -replace "(?i)([A-Za-z]:[\\/](?:Users|Documents and Settings)[\\/]+)$user(?=[\\/]|$)", '<path>'
    }
    $result = [regex]::Replace($result, '(?<![A-Za-z0-9])[A-Za-z]:[\\/][^\s"<>|]*', '<path>')
    return [regex]::Replace($result, "\r?\n", "`r`n")
}

# ---- main --------------------------------------------------------------------------------------

New-Item -ItemType Directory -Force $tempRoot | Out-Null
$tempOutput = $Output + '.tmp'
$webRtcSrc = Find-WebRtcSrc
$resolvedOut = ''
if ($webRtcSrc -and $android) {
    # The kit has no license texts: they come from the source checkout.
    $resolvedOut = 'kit'
} elseif ($webRtcSrc) {
    $resolvedOut = Find-WebRtcOut $webRtcSrc
    if (-not $resolvedOut) { throw "no WebRTC GN output with obj\webrtc.lib found under $webRtcSrc\out; pass -WebRtcOut" }
} else {
    [void]$script:missing.Add('Native: WebRTC source checkout not found (pass -WebRtcSrc)')
}

try {
    $meta = Get-CargoMetadata
    $fullIds = Get-PackageClosure $meta $true $false
    $shipsIds = Get-PackageClosure $meta $false $true
    $rust = @(Get-RustComponents $meta $shipsIds)
    $vendored = @(Get-VendoredComponents $meta $fullIds)
    $native = @()
    if ($webRtcSrc -and $resolvedOut) {
        $native = @(Get-NativeComponents $webRtcSrc $resolvedOut)
        Assert-NativeLinkCoverage $(if ($android) { Get-AndroidKitComponents } else { Get-NativeLinkComponents $resolvedOut })
    }
    $native = @($native) + @(Get-RepoNativeComponents)
    $nuget = @(); $dotnet = @(); $assets = @(); $maven = @()
    if ($android) {
        $maven = @(Get-MavenComponents)
    } else {
        $nuget = @(Get-NuGetComponents)
        $dotnet = @(Get-DotNetRuntimeComponents)
        $assets = @(Get-AssetComponents)
    }

    if ($script:missing.Count -gt 0) {
        Write-Host "THIRD-PARTY NOTICES FAILED: no license text for:" -ForegroundColor Red
        foreach ($item in $script:missing) { Write-Host "  - $item" -ForegroundColor Red }
        exit 1
    }

    $builder = New-Object System.Text.StringBuilder
    [void]$builder.AppendLine('THIRD-PARTY NOTICES')
    [void]$builder.AppendLine('===================')
    [void]$builder.AppendLine('')
    [void]$builder.AppendLine("Omni itself is licensed under the GNU Affero General Public License, version 3$(if (-not $android) { ' (LICENSE.txt)' }).")
    [void]$builder.AppendLine("This file covers only the third-party components included in $(if ($android) { 'Omni for Android' } else { 'the Omni.exe distribution' }), with")
    [void]$builder.AppendLine('their licenses, copyright notices and license texts.')
    [void]$builder.AppendLine('')
    [void]$builder.AppendLine('Generated by scripts/generate-third-party-notices.ps1. Do not edit by hand.')

    if ($android) {
        Add-Part $builder 'PART 1 - RUST CRATES' 'Crates linked into libomni_ffi.so.' $rust
        Add-Part $builder 'PART 2 - VENDORED C LIBRARIES' 'C sources built into libomni_ffi.so inside -sys/-src crates.' $vendored
        Add-Part $builder 'PART 3 - NATIVE (libwebrtc)' 'libwebrtc and the third_party projects linked into libomni_webrtc_media.so.' $native
        Add-Part $builder 'PART 4 - ANDROID LIBRARIES' 'Maven libraries of the application.' $maven
    } else {
        Add-Part $builder 'PART 1 - RUST CRATES' 'Crates linked into omni_ffi.dll and the helper binaries shipped with Omni.' $rust
        Add-Part $builder 'PART 2 - VENDORED C LIBRARIES' 'C sources built into omni_ffi.dll inside -sys/-src crates.' $vendored
        Add-Part $builder 'PART 3 - NATIVE (libwebrtc and CMake-linked libraries)' 'libwebrtc and the third_party projects linked into omni_webrtc_media.dll.' $native
        Add-Part $builder 'PART 4 - NUGET PACKAGES' 'NuGet packages that provide runtime, compile or native assets to the published shell.' $nuget
        Add-Part $builder 'PART 5 - .NET RUNTIME PACKS' 'Self-contained .NET runtime packs bundled into the single-file publish.' $dotnet
        Add-Part $builder 'PART 6 - ASSETS' 'Third-party fonts and other assets bundled with the shell.' $assets
    }

    $text = Remove-LocalPaths $builder.ToString()
    New-Item -ItemType Directory -Force (Split-Path -Parent $Output) | Out-Null
    [System.IO.File]::WriteAllText($tempOutput, $text, $utf8)
    Move-Item -LiteralPath $tempOutput -Destination $Output -Force

    $size = (Get-Item -LiteralPath $Output).Length
    Write-Host ''
    Write-Host ("Third-party notices: Rust {0}, vendored C {1}, native {2}, NuGet {3}, .NET {4}, assets {5}, Maven {6}; {7:N1} KB" -f `
        $rust.Count, $vendored.Count, $native.Count, $nuget.Count, $dotnet.Count, $assets.Count, $maven.Count, ($size / 1KB))
    Write-Host "Wrote $Output"
    exit 0
} finally {
    if (Test-Path -LiteralPath $tempOutput) { Remove-Item -LiteralPath $tempOutput -Force -ErrorAction SilentlyContinue }
    if (Test-Path -LiteralPath $tempRoot) {
        Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}
