# Developing Omni

How to build, run, test and debug Omni from source. All commands run from the repository root in PowerShell.

## Components

| Part | Language | Where | Built by |
|---|---|---|---|
| Core (protocol, network, crypto, storage, logic) | Rust | `core-rust/` | Cargo |
| Shell (windows, controls, screens) | C# / WinUI 3 | `windows-app/` | dotnet / MSBuild |
| Media engine (capture, codecs) — optional | C++ | `native/` | CMake |
| Android shell | Kotlin / Compose | `android-app/` | Gradle, see [its README](android-app/README.md) |

Application logic and state live in the Rust core. The shells display that state and send commands over a
C ABI.

You do not build Rust separately: `dotnet build` (and F5 in an IDE) runs `cargo build` itself and
places `omni_ffi.dll` next to the app. Without the C++ media DLL the app builds and runs, but native call audio and video are unavailable.

## Prerequisites

- **.NET SDK 10** — pinned in `global.json` (`dotnet --list-sdks`)
- **Rust 1.99.1** via rustup; the `x86_64-pc-windows-msvc` target comes from `core-rust/rust-toolchain.toml`
- **Visual Studio 2022/2026** with the C++ and Windows App SDK workloads (XAML designer, C# debugging,
  MSVC linker for Rust)
- **Perl and NASM** on PATH for native dependencies of the Rust core (the Windows CI uses Strawberry Perl).
- **CMake** — only for the native media module
- **VS Code** with rust-analyzer is convenient for the Rust side

```powershell
rustc --version; dotnet --list-sdks; cmake --version
```

## Opening the project

- **Visual Studio:** open `windows-app\Omni.Windows.sln` (not the repository root), choose **Debug**
  and **x64** (not Any CPU), press F5.
- **VS Code:** open the repository root; point rust-analyzer at `core-rust/Cargo.toml`
  (`"rust-analyzer.linkedProjects": ["core-rust/Cargo.toml"]`) since there is no `Cargo.toml` at the root.

## Everyday commands

```powershell
# Build the whole app (Rust + C#)
dotnet build .\windows-app\Omni.Windows.sln -p:Platform=x64

# Run it
.\windows-app\src\Omni.Windows.App\bin\x64\Debug\net10.0-windows10.0.19041.0\win-x64\Omni.exe

# Core tests (all) / one crate
powershell -ExecutionPolicy Bypass -File .\scripts\test-core.ps1
cargo test --manifest-path core-rust\Cargo.toml -p omni-network

# Rust only (fast iteration)
cargo build --manifest-path core-rust\Cargo.toml -p omni-ffi --target x86_64-pc-windows-msvc

# Format / lint
cargo fmt --manifest-path core-rust\Cargo.toml
cargo clippy --manifest-path core-rust\Cargo.toml --workspace --all-targets -- -D warnings
```

## Two instances on one machine

Give each instance its own data directory:

```powershell
$exe = ".\windows-app\src\Omni.Windows.App\bin\x64\Debug\net10.0-windows10.0.19041.0\win-x64\Omni.exe"
& $exe --app-dir "$env:TEMP\omni-a"
& $exe --app-dir "$env:TEMP\omni-b"
```

`scripts\two-instance-local.ps1` starts two instances of one account (a second device) to check
multi-device behaviour without a second machine.

## Release build (single portable exe)

```powershell
dotnet publish windows-app/src/Omni.Windows.App/Omni.Windows.App.csproj -p:PublishProfile=win-x64-standalone
```

The result is one self-contained `Omni.exe` in
`windows-app\src\Omni.Windows.App\bin\x64\publish-standalone\` that runs on a clean Windows 10/11 x64
without installing anything. Release builds remap source paths, so the binaries do not record where
they were built.

### Native media module (video codecs)

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\bootstrap-libwebrtc.ps1 -Sync -RunHooks   # depot_tools + libwebrtc checkout (large)
powershell -ExecutionPolicy Bypass -File .\scripts\build-libwebrtc.ps1
powershell -ExecutionPolicy Bypass -File .\scripts\build-omni-webrtc-media.ps1 -Configuration Release -UseLibWebRtc
```

`-DependencyRoot` (and `-WebRtcSrc` for the last script) choose where the libwebrtc checkout lives;
the default is `D:\OmniDeps`. The app build picks the DLL up automatically once it exists. Details:
`native/omni-webrtc-media/README.md`.

### Publishing a release

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\release.ps1
```

Checks the dependencies, builds the portable exe, names it `Omni.exe` and writes the third-party notices and
`SHA256SUMS.txt`. Output goes to `dist\`.

Published releases are not built on a developer machine: `.github/workflows/release.yml` builds `Omni.exe` and the
Android package from source on GitHub-hosted runners when a `v*` tag is pushed, with attested libwebrtc kits from
`libwebrtc.yml` and `libwebrtc-android.yml`, and attaches a build provenance attestation. The Android package is
then signed by the maintainer. To check that a downloaded `Omni.exe` came from that workflow and from which commit:

```powershell
gh attestation verify Omni.exe -R <owner>/<repo>
```

## Troubleshooting

| Symptom | Fix |
|---|---|
| Visual Studio opened the repo but there is nothing to run | Open `windows-app\Omni.Windows.sln` instead of the folder |
| `cargo: command not found` during the C# build | Rust is not on PATH for the IDE; reopen it after installing rustup |
| `Rust DLL not found ... after cargo build` | `cargo build` failed — the real Rust error is earlier in the build output |
| `omni_ffi.dll` is locked | The app is still running; close every `Omni.exe` |
| Platform errors | Build **x64** only, not Any CPU or x86 |
| `net10.0` is not recognised | Install the .NET 10 SDK and a current Visual Studio |
| A clean rebuild is needed | Delete `core-rust\target` and `windows-app\src\Omni.Windows.App\bin` + `obj` |

## Before opening a PR

- Run the core tests and build the app.
- The clippy command above passes.
- A change to the core or its C ABI reaches the shells in the same change.
- Do not commit build output, local databases, logs or screenshots — they are in `.gitignore`.

Comments in the code refer to `docs/`, `ARCHITECTURE.md` and `CONTRIBUTING.md`: internal notes that are not
published.
