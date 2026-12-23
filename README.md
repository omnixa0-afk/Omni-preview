<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/design/logo/omni-lockup-dark-bg.svg">
    <img src="docs/design/logo/omni-lockup-light-bg.svg" alt="Omni" height="72">
  </picture>
</p>

<p align="center">
  Peer-to-peer messenger with calls, file transfer and remote desktop.<br>
  Windows and Android.
</p>

<p align="center">
  <b>English</b> · <a href="README.ru.md">Русский</a> · <a href="README.de.md">Deutsch</a>
</p>

<p align="center">
  <a href="../../releases">Releases</a> ·
  <a href="#installation">Installation</a> ·
  <a href="#how-it-works">How it works</a> ·
  <a href="#security">Security</a> ·
  <a href="#building">Building</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/windows-chat-dark.png">
    <img src="docs/images/windows-chat-light.png" alt="Omni for Windows" width="73%">
  </picture>
  &nbsp;
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/android-chat-dark.png">
    <img src="docs/images/android-chat-light.png" alt="Omni for Android" width="23%">
  </picture>
</p>

**Status: alpha.** The protocol and the storage format may change between releases. There has been no
independent security audit.

## Features

| | Windows | Android |
|---|:---:|:---:|
| Direct and group chats, voice and video messages, files | ✓ | ✓ |
| Direct and group calls with video | ✓ | ✓ |
| Watching a shared screen, with its sound | ✓ | ✓ |
| Sharing your own screen, with system sound | ✓ | – |
| Controlling a remote computer: video, sound, input, clipboard | ✓ | ✓ |
| Letting a contact control this device | ✓ | – |
| File transfer inside a remote session | ✓ | – |
| Several devices on one account, with device revocation | ✓ | ✓ |
| Shared workspaces: versioned folders, Git repositories, tasks | ✓ | – |

Interface languages: English, German, Russian.

<table>
  <tr>
    <td align="center" width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/windows-group-dark.png">
        <img src="docs/images/windows-group-light.png" alt="Group chat">
      </picture>
      <br>Group chat
    </td>
    <td align="center" width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/windows-call-dark.png">
        <img src="docs/images/windows-call-light.png" alt="Call">
      </picture>
      <br>Call
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/windows-contact-dark.png">
        <img src="docs/images/windows-contact-light.png" alt="Contact card">
      </picture>
      <br>Contact card
    </td>
    <td align="center" width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/windows-workspace-dark.png">
        <img src="docs/images/windows-workspace-light.png" alt="Workspace">
      </picture>
      <br>Workspace
    </td>
  </tr>
</table>

## Installation

**Windows 10 1809+ / 11, x64.** `Omni.exe` is a single portable file; the profile is stored in `OmniData` next to
it. The binary has no Authenticode signature, so SmartScreen warns on the first start. It is built by the
[release workflow](.github/workflows/release.yml) with a provenance attestation:

```powershell
gh attestation verify Omni.exe -R omnixa0-afk/Omni-preview
```

**Android 10+, arm64.** Install the APK from the release. It is built by the same workflow and signed by the
maintainer; the signing key is not stored on GitHub.

SHA-256 checksums are attached to each release.

**First steps**

1. Create a profile and write down the 24-word recovery phrase. No phone number or email is needed.
2. Add a contact: create an invitation and send it to them, or find them by Omni ID.
3. Keep Omni running on both devices until the contact appears, then confirm it.

## How it works

Every installation is a full node. The Rust core holds the protocol, cryptography, storage, routing and call
control; the Windows and Android apps are shells over the same core.

**Network.** Nodes form a mesh overlay. A link is QUIC over UDP or, where UDP does not pass, TLS over TCP, and
each link is authenticated by a signed challenge. Omni tries the local network, then a direct path through NAT
(hole punching, UPnP, NAT-PMP), then a relay. A better path replaces a worse one without dropping the session.
Any reachable node can act as a relay; it forwards ciphertext.

**Discovery.** Contacts on different networks find each other through sealed records on infrastructure that already
exists: Nostr relays, ntfy and the BitTorrent Mainline DHT. The project runs no servers of its own.

**Delivery.** Messages are queued locally and retried until the recipient acknowledges them. Files are addressed
by a hash tree, so a transfer resumes and every block is verified on arrival.

**Calls and remote desktop.** Media runs on WebRTC's `Call` engine, carried in QUIC datagrams instead of
ICE and SRTP. Bandwidth follows Google Congestion Control. Video is H.264, HEVC or AV1, hardware-accelerated where the
device supports it; sound is Opus. A remote session reuses the same path, with the cursor sent separately from the
picture and input events signed.

## Security

| | |
|---|---|
| Identity | Master key derived from a 24-word recovery phrase; a separate key per device, certified by the account |
| Direct messages | X3DH key agreement, Double Ratchet |
| Groups | MLS (RFC 9420, OpenMLS) |
| Calls | ChaCha20-Poly1305, separate keys per call and direction |
| Data at rest | SQLCipher database and an encrypted attachment store; files saved elsewhere are not encrypted |

Known limits:

- A peer you connect to directly sees your IP address. Omni is not an anonymity network.
- Relays and discovery services do not see content, but do see timing and volume.
- Omni does not protect against malware running under your user account.
- If you lose the recovery phrase and all your devices, the account cannot be recovered.

Report vulnerabilities as described in [SECURITY.md](SECURITY.md).

## Building

The Windows app needs the .NET 10 SDK, Rust 1.99.1 (MSVC), Visual Studio C++ tools, Perl and NASM:

```powershell
dotnet publish windows-app/src/Omni.Windows.App/Omni.Windows.App.csproj -p:PublishProfile=win-x64-standalone
```

Calls need the native media module, which is built separately against a pinned libwebrtc revision. The full
procedure is in [DEVELOPING.md](DEVELOPING.md).

| Path | Contents |
|---|---|
| [`core-rust/`](core-rust) | Core: protocol, cryptography, storage, mesh, call control |
| [`native/omni-webrtc-media/`](native/omni-webrtc-media) | Capture, codecs, playback, congestion control (C++, libwebrtc) |
| [`windows-app/`](windows-app) | WinUI 3 shell (C#) |
| [`android-app/`](android-app) | Compose shell (Kotlin) |

## License

[AGPL-3.0](LICENSE). Third-party notices are attached to each release.
