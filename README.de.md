<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/design/logo/omni-lockup-dark-bg.svg">
    <img src="docs/design/logo/omni-lockup-light-bg.svg" alt="Omni" height="72">
  </picture>
</p>

<p align="center">
  Messenger ohne Server: Chats, Anrufe, Dateien und Fernsteuerung.<br>
  Für Windows und Android.
</p>

<p align="center">
  <a href="README.md">English</a> · <a href="README.ru.md">Русский</a> · <b>Deutsch</b>
</p>

<p align="center">
  <a href="../../releases">Download</a> ·
  <a href="#installation">Installation</a> ·
  <a href="#funktionsweise">Funktionsweise</a> ·
  <a href="#sicherheit">Sicherheit</a> ·
  <a href="#build">Build</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/windows-chat-dark.png">
    <img src="docs/images/windows-chat-light.png" alt="Omni für Windows" width="73%">
  </picture>
  &nbsp;
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/android-chat-dark.png">
    <img src="docs/images/android-chat-light.png" alt="Omni für Android" width="23%">
  </picture>
</p>

**Status: Alpha.** Protokoll und Datenformat können sich zwischen den Versionen ändern. Eine unabhängige
Sicherheitsprüfung gab es bisher nicht.

## Funktionen

| | Windows | Android |
|---|:---:|:---:|
| Einzel- und Gruppenchats, Sprach- und Videonachrichten, Dateien | ✓ | ✓ |
| Einzel- und Gruppenanrufe mit Video | ✓ | ✓ |
| Geteilten Bildschirm mit Ton ansehen | ✓ | ✓ |
| Eigenen Bildschirm mit Systemton teilen | ✓ | – |
| Entfernten Computer steuern: Bild, Ton, Eingabe, Zwischenablage | ✓ | ✓ |
| Dieses Gerät von einem Kontakt steuern lassen | ✓ | – |
| Dateien während einer Fernsitzung übertragen | ✓ | – |
| Mehrere Geräte pro Konto, Geräte widerrufen | ✓ | ✓ |
| Gemeinsame Workspaces: Ordner mit Versionen, Git-Repositorys, Aufgaben | ✓ | – |

Sprachen der Oberfläche: Deutsch, Englisch, Russisch.

<table>
  <tr>
    <td align="center" width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/windows-group-dark.png">
        <img src="docs/images/windows-group-light.png" alt="Gruppenchat">
      </picture>
      <br>Gruppenchat
    </td>
    <td align="center" width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/windows-call-dark.png">
        <img src="docs/images/windows-call-light.png" alt="Anruf">
      </picture>
      <br>Anruf
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/windows-contact-dark.png">
        <img src="docs/images/windows-contact-light.png" alt="Kontaktkarte">
      </picture>
      <br>Kontaktkarte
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

**Windows 10 1809+ / 11, x64.** `Omni.exe` ist eine einzelne Datei und muss nicht installiert werden. Das Profil
liegt daneben im Ordner `OmniData`. Die Datei hat keine Authenticode-Signatur, deshalb warnt SmartScreen beim
ersten Start. Sie wird [auf GitHub gebaut](.github/workflows/release.yml); ihre Herkunft lässt sich prüfen:

```powershell
gh attestation verify Omni.exe -R omnixa0-afk/Omni-preview
```

**Android 10+, arm64.** Installieren Sie die APK von der Release-Seite. Sie wird auf GitHub gebaut und vom Autor
signiert; der Signaturschlüssel liegt nicht auf GitHub.

Jedem Release liegen SHA-256-Prüfsummen bei.

**Erste Schritte**

1. Erstellen Sie ein Profil und notieren Sie die Wiederherstellungsphrase aus 24 Wörtern. Telefonnummer und
   E-Mail-Adresse sind nicht nötig.
2. Fügen Sie einen Kontakt hinzu: Erstellen und senden Sie eine Einladung oder suchen Sie die Person über ihre
   Omni-ID.
3. Lassen Sie Omni auf beiden Geräten geöffnet, bis der Kontakt erscheint, und bestätigen Sie ihn dann.

## Funktionsweise

Jede Installation ist ein vollwertiger Knoten. Protokoll, Verschlüsselung, Speicherung, Routing und Anrufsteuerung
liegen im Rust-Kern; die Apps für Windows und Android sind Oberflächen über demselben Kern.

**Netzwerk.** Die Knoten bilden ein Mesh-Netz. Eine Verbindung läuft über QUIC auf UDP oder, wo UDP nicht
durchkommt, über TLS auf TCP. Beide Seiten weisen sich mit einer Signatur aus. Omni versucht zuerst das lokale Netz,
dann den direkten Weg durch NAT (Hole Punching, UPnP, NAT-PMP), dann ein Relay. Findet sich ein besserer Weg,
wechselt Omni ohne Unterbrechung der Sitzung. Jeder erreichbare Knoten kann Relay sein; er leitet nur verschlüsselte
Daten weiter.

**Kontakte finden.** Kontakte in verschiedenen Netzen finden sich über verschlüsselte Einträge in bestehenden
Diensten: Nostr-Relays, ntfy und BitTorrent Mainline DHT. Das Projekt betreibt keine eigenen Server.

**Zustellung.** Nachrichten warten auf dem Gerät und werden erneut gesendet, bis der Empfänger sie bestätigt. Dateien
werden über einen Hashbaum geprüft: Eine unterbrochene Übertragung wird fortgesetzt, jeder Block wird beim Empfang
kontrolliert.

**Anrufe und Fernsteuerung.** Ton und Bild laufen über die WebRTC-Engine `Call`, aber in QUIC-Datagrammen statt über
ICE und SRTP. Die Bitrate regelt Google Congestion Control. Video ist H.264, HEVC oder AV1, mit
Hardwarebeschleunigung, wo das Gerät sie unterstützt; Ton ist Opus. Eine Fernsitzung nutzt denselben Weg: Der
Mauszeiger wird getrennt vom Bild übertragen, Eingaben werden signiert.

## Sicherheit

| | |
|---|---|
| Identität | Hauptschlüssel aus der Wiederherstellungsphrase (24 Wörter); jedes Gerät hat einen eigenen, vom Konto bestätigten Schlüssel |
| Einzelchats | Schlüsselaustausch mit X3DH, Double Ratchet |
| Gruppen | MLS (RFC 9420, OpenMLS) |
| Anrufe | ChaCha20-Poly1305, eigene Schlüssel je Anruf und Richtung |
| Daten auf dem Gerät | SQLCipher-Datenbank und verschlüsselter Speicher für Anhänge; an anderen Orten gespeicherte Dateien sind nicht verschlüsselt |

Bekannte Grenzen:

- Bei einer direkten Verbindung sieht die Gegenseite Ihre IP-Adresse. Omni ist kein Anonymitätsnetz.
- Relays und Suchdienste sehen keine Inhalte, aber Zeitpunkt und Datenmenge.
- Omni schützt nicht vor Schadsoftware, die unter Ihrem Benutzerkonto läuft.
- Wenn Sie die Wiederherstellungsphrase und alle Geräte verlieren, lässt sich das Konto nicht wiederherstellen.

Wie Sie eine Sicherheitslücke melden, steht in [SECURITY.md](SECURITY.md) (auf Englisch).

## Build

Die Windows-App braucht das .NET 10 SDK, Rust 1.99.1 (MSVC), die C++-Werkzeuge von Visual Studio, Perl und NASM:

```powershell
dotnet publish windows-app/src/Omni.Windows.App/Omni.Windows.App.csproj -p:PublishProfile=win-x64-standalone
```

Für Anrufe ist das Medienmodul nötig. Es wird separat mit einer festgelegten libwebrtc-Version gebaut. Die
vollständige Anleitung steht in [DEVELOPING.md](DEVELOPING.md) (auf Englisch).

| Ordner | Inhalt |
|---|---|
| [`core-rust/`](core-rust) | Kern: Protokoll, Verschlüsselung, Speicherung, Mesh, Anrufsteuerung |
| [`native/omni-webrtc-media/`](native/omni-webrtc-media) | Aufnahme, Codecs, Wiedergabe, Bitratenregelung (C++, libwebrtc) |
| [`windows-app/`](windows-app) | WinUI-3-Oberfläche (C#) |
| [`android-app/`](android-app) | Compose-Oberfläche (Kotlin) |

## Lizenz

[AGPL-3.0](LICENSE). Die Lizenzen der Drittkomponenten liegen jedem Release bei.
