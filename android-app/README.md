# Omni for Android

A Kotlin and Compose shell over the same Rust core, database and media engine as the Windows app. It needs
Android 10 (API 29) or later; releases are built for arm64, the emulator uses x86-64.

Not available on Android: sharing the screen, being controlled remotely, transferring files inside a remote
session, and workspaces.

## Structure

| Path | Contents |
|---|---|
| `app/src/main/java/org/omni/android/ui` | Screens |
| `app/src/main/java/org/omni/android/core` | The bridge to the core and the profile's keys |
| `app/src/main/cpp` | JNI over the core's C ABI |
| `app/src/main/strings` | Translations of strings that only the Android app uses |

Strings are looked up by their Russian text (`tr("…")`).

## Platform behaviour

- **Pairing.** Keep both apps open while an invite (`om4:`) is being used. An emulator usually cannot accept
  inbound connections, so create the invite on the other device.
- **Networks.** The core keeps running when the network changes and immediately looks for contacts it has no link
  to. Omni uses the system's default network and does not bypass a VPN.
- **Background delivery** runs in a foreground service. When it is off, the core closes shortly after the app
  leaves the screen. There is no cloud push: Doze can delay messages, and after a force stop they arrive only
  when the app is opened again.
- **Files.** Omni uses the system pickers and needs no storage permission. Files are encrypted as they are
  copied into the core's storage; other apps read them through `FilesProvider`, without an unencrypted copy on
  disk. Photos are re-encoded without metadata; anything sent as a file is left unchanged.

## Build

JDK 21, Android SDK 36, Build Tools 36.0.0, CMake 3.22.1, NDK 29.0.14206865 and the Rust toolchain pinned in
`../core-rust/rust-toolchain.toml`. Set `ANDROID_HOME` and `JAVA_HOME`. OpenSSL inside the core needs GNU make and
Perl with `IPC::Cmd`, `Pod::Usage` and `ExtUtils::MakeMaker` (on Windows from MSYS2).

```powershell
rustup target add --toolchain 1.99.1 x86_64-linux-android aarch64-linux-android
..\scripts\build-android-core.ps1 -Abi x86_64
.\gradlew.bat -PomniAbi=x86_64 :app:assembleDebug
```

On Linux and macOS use `../scripts/build-android-core.sh --abi x86_64`. For a phone use `arm64-v8a`.

Calls need the media module, which links a libwebrtc built for Android. libwebrtc builds for Android only on
Linux: `scripts/android/bootstrap-libwebrtc-android.sh`, `build-libwebrtc-android.sh` and
`pack-libwebrtc-android-kit.sh`. Unpack the kit, then on Windows:

```powershell
..\scripts\build-android-media.ps1 -Abi arm64-v8a -Kit <folder>
```

An optimised build also needs the core built with `-Release` and the third-party notices
(`scripts/generate-third-party-notices.ps1 -Platform android`). `:app:assemblePreview` signs with the development
key and installs next to a release; `:app:assembleRelease` leaves the package unsigned. Published packages come from
`.github/workflows/release.yml`.

## Tests

`:app:testDebugUnitTest` runs on the computer. The instrumentation tests need an emulator and use a separate
database. Run them twice in a row to also check that the Keystore-protected key survives a process restart:

```sh
adb install -r app/build/outputs/apk/debug/app-debug.apk
adb install -r app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk
adb shell am instrument -w org.omni.android.debug.test/androidx.test.runner.AndroidJUnitRunner
```

Never use real invites or recovery words in test commands or logs.
