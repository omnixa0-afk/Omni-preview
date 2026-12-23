<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/design/logo/omni-lockup-dark-bg.svg">
    <img src="docs/design/logo/omni-lockup-light-bg.svg" alt="Omni" height="72">
  </picture>
</p>

<p align="center">
  Мессенджер без серверов: переписка, звонки, файлы и удалённый рабочий стол.<br>
  Windows и Android.
</p>

<p align="center">
  <a href="README.md">English</a> · <b>Русский</b> · <a href="README.de.md">Deutsch</a>
</p>

<p align="center">
  <a href="../../releases">Скачать</a> ·
  <a href="#установка">Установка</a> ·
  <a href="#как-это-устроено">Как это устроено</a> ·
  <a href="#безопасность">Безопасность</a> ·
  <a href="#сборка">Сборка</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/windows-chat-dark.png">
    <img src="docs/images/windows-chat-light.png" alt="Omni для Windows" width="73%">
  </picture>
  &nbsp;
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/android-chat-dark.png">
    <img src="docs/images/android-chat-light.png" alt="Omni для Android" width="23%">
  </picture>
</p>

**Состояние: альфа.** Протокол и формат данных могут меняться от версии к версии. Независимой проверки
безопасности не было.

## Возможности

| | Windows | Android |
|---|:---:|:---:|
| Личные и групповые чаты, голосовые и видеосообщения, файлы | ✓ | ✓ |
| Личные и групповые звонки с видео | ✓ | ✓ |
| Просмотр чужого экрана со звуком | ✓ | ✓ |
| Показ своего экрана со звуком системы | ✓ | – |
| Управление удалённым компьютером: видео, звук, ввод, буфер обмена | ✓ | ✓ |
| Доступ контакта к управлению этим устройством | ✓ | – |
| Передача файлов во время удалённого сеанса | ✓ | – |
| Несколько устройств на одном аккаунте, отзыв устройства | ✓ | ✓ |
| Общие workspace: папки с версиями, репозитории Git, задачи | ✓ | – |

Языки интерфейса: русский, английский, немецкий.

<table>
  <tr>
    <td align="center" width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/windows-group-dark.png">
        <img src="docs/images/windows-group-light.png" alt="Групповой чат">
      </picture>
      <br>Групповой чат
    </td>
    <td align="center" width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/windows-call-dark.png">
        <img src="docs/images/windows-call-light.png" alt="Звонок">
      </picture>
      <br>Звонок
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/windows-contact-dark.png">
        <img src="docs/images/windows-contact-light.png" alt="Карточка контакта">
      </picture>
      <br>Карточка контакта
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

## Установка

**Windows 10 1809+ / 11, x64.** `Omni.exe` — один файл, установка не нужна. Профиль хранится рядом, в папке
`OmniData`. У файла нет подписи Authenticode, поэтому при первом запуске SmartScreen покажет предупреждение.
Файл собирает [GitHub](.github/workflows/release.yml), его происхождение можно проверить:

```powershell
gh attestation verify Omni.exe -R omnixa0-afk/Omni-preview
```

**Android 10+, arm64.** Установите APK со страницы релиза. Его собирает GitHub, а подписывает автор; ключ
подписи на GitHub не хранится.

К каждому релизу приложены контрольные суммы SHA-256.

**Первые шаги**

1. Создайте профиль и запишите фразу восстановления из 24 слов. Телефон и почта не нужны.
2. Добавьте контакт: создайте приглашение и отправьте его или найдите человека по Omni-ID.
3. Не закрывайте Omni на обоих устройствах, пока контакт не появится, затем подтвердите его.

## Как это устроено

Каждая установка — полноценный узел. Протокол, шифрование, хранение, маршруты и звонки ведёт ядро на Rust;
приложения для Windows и Android — оболочки над одним и тем же ядром.

**Сеть.** Узлы образуют mesh-сеть. Соединение идёт по QUIC поверх UDP, а где UDP не проходит — по TLS поверх TCP.
Каждая сторона подтверждает себя подписью. Omni пробует локальную сеть, затем прямой путь через NAT (hole
punching, UPnP, NAT-PMP), затем ретранслятор. Если находится путь лучше, Omni переходит на него без разрыва
сеанса. Ретранслятором может быть любой доступный узел; он передаёт только зашифрованные данные.

**Поиск друг друга.** Контакты из разных сетей находят друг друга через зашифрованные записи в уже существующих
сервисах: ретрансляторах Nostr, ntfy и BitTorrent Mainline DHT. Своих серверов у проекта нет.

**Доставка.** Сообщения стоят в очереди на устройстве и отправляются повторно, пока получатель не подтвердит
приём. Файлы проверяются по дереву хешей: прерванная передача продолжается, каждый блок сверяется при получении.

**Звонки и удалённый рабочий стол.** Звук и видео ведёт движок WebRTC `Call`, но вместо ICE и SRTP данные идут в
датаграммах QUIC. Скорость подбирает Google Congestion Control. Видео — H.264, HEVC или AV1, с аппаратным
ускорением, если устройство его поддерживает; звук — Opus. Удалённый сеанс идёт тем же путём: курсор передаётся
отдельно от картинки, а команды ввода подписываются.

## Безопасность

| | |
|---|---|
| Личность | Главный ключ выводится из фразы восстановления (24 слова); у каждого устройства свой ключ, заверенный аккаунтом |
| Личные сообщения | Согласование ключей X3DH, Double Ratchet |
| Группы | MLS (RFC 9420, OpenMLS) |
| Звонки | ChaCha20-Poly1305, отдельные ключи для каждого звонка и направления |
| Данные на устройстве | База SQLCipher и зашифрованное хранилище вложений; файлы, сохранённые в другое место, не шифруются |

Ограничения:

- При прямом соединении собеседник видит ваш IP-адрес. Omni не обеспечивает анонимность.
- Ретрансляторы и сервисы поиска не видят содержимого, но видят время и объём обмена.
- Omni не защищает от вредоносных программ, запущенных под вашей учётной записью.
- Если потерять фразу восстановления и все устройства, аккаунт не вернуть.

Как сообщить об уязвимости, написано в [SECURITY.md](SECURITY.md) (на английском).

## Сборка

Для приложения Windows нужны .NET 10 SDK, Rust 1.99.1 (MSVC), инструменты C++ из Visual Studio, Perl и NASM:

```powershell
dotnet publish windows-app/src/Omni.Windows.App/Omni.Windows.App.csproj -p:PublishProfile=win-x64-standalone
```

Для звонков нужен медиамодуль, он собирается отдельно с закреплённой версией libwebrtc. Полная инструкция — в
[DEVELOPING.md](DEVELOPING.md) (на английском).

| Папка | Содержимое |
|---|---|
| [`core-rust/`](core-rust) | Ядро: протокол, шифрование, хранение, сеть, управление звонками |
| [`native/omni-webrtc-media/`](native/omni-webrtc-media) | Захват, кодеки, воспроизведение, управление скоростью (C++, libwebrtc) |
| [`windows-app/`](windows-app) | Оболочка WinUI 3 (C#) |
| [`android-app/`](android-app) | Оболочка Compose (Kotlin) |

## Лицензия

[AGPL-3.0](LICENSE). Лицензии сторонних компонентов приложены к каждому релизу.
