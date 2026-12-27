# Aira

<img src="rust/crates/ui/assets/aira_logo.png" alt="Aira" width="100"/>

Aira is an open-source music player for Windows, built with Rust and Slint.
Browse YouTube Music, organize your library and keep playback controls close
with a compact player or a floating Dynamic Island.

[English](#english) · [Русский](#русский) · [Español](#español)

## Screenshots

| Standard theme | Themed player with custom wallpaper |
| --- | --- |
| <img src="docs/screenshots/player-standard.png" alt="Aira Now Playing with the standard Graphite theme" width="100%"> | <img src="docs/screenshots/player-themed.png" alt="Aira Now Playing with a light theme and custom wallpaper" width="100%"> |

<img src="docs/screenshots/dynamic-island.png" alt="Aira Dynamic Island: expanded controls and compact capsule" width="100%">

## English

### Get started

Use the Windows `.exe` setup from the latest release. It installs Aira for your
user account, includes the playback library and optionally creates a desktop
shortcut. A separate VLC installation is not required.

### Listening and your library

- Browse albums, artists and playlists, search the catalog, and start a queue
  or radio from a track.
- Keep liked tracks, local playlists, followed artists and listening history
  together. Download tracks for offline playback.
- Follow synchronized lyrics in the side pane or fullscreen player. Adjust
  playback speed, pitch and equalizer settings without leaving the player.
- Use Windows media controls, the system tray and keyboard shortcuts. Discord
  presence and Last.fm scrobbling are optional integrations configured in
  Settings.
- Save themes with custom colors, opacity and wallpapers, and bind a theme to
  a playback collection.

### Dynamic Island

Dynamic Island is a separate floating player that stays above other windows.
In its compact state it shows the current track and playback status; hover or
click to expand it into a full panel with artwork, a seek bar, volume and
transport controls, plus a live waveform visualizer along the bottom edge.
Its colors follow the active theme, so it blends with the rest of the player.

Online catalog and streaming availability depend on YouTube and your network.
Account-dependent features require signing in. Some optional features are still
being refined.

### Build on Windows

Install the Rust MSVC toolchain, Visual Studio C++ Build Tools and Windows SDK.
Run these commands from the repository root:

```powershell
powershell -ExecutionPolicy Bypass -File rust/scripts/fetch-mpv.ps1
cargo build --release --manifest-path rust/Cargo.toml -p aira-desktop
.\rust\target\release\aira-desktop.exe
```

Keep `libmpv-2.dll` alongside the executable. To package an already built release:

```powershell
powershell -ExecutionPolicy Bypass -File rust/installer/build-installer.ps1
```

The setup is written to `dist/`. Local packaging does not imply code signing.

### Development

The Rust workspace is in [`rust/`](rust/):

- `apps/desktop`: application startup and Windows integration.
- `crates/core`: catalog, settings, library and other application services.
- `crates/player`: playback.
- `crates/ui`: interface, assets and UI tests.

```powershell
cargo check --workspace --manifest-path rust/Cargo.toml
cargo test --manifest-path rust/Cargo.toml -p aira-core -p aira-player
```

UI tests are in `rust/crates/ui/tests`.

## Русский

Aira — открытый музыкальный плеер для Windows на Rust и Slint. В нём можно
искать музыку в YouTube Music, собирать библиотеку и управлять воспроизведением
через основной плеер, компактную панель или плавающий Dynamic Island.

### Установка

Запустите `.exe`-установщик из последнего релиза. Он устанавливает Aira для
текущего пользователя, включает библиотеку воспроизведения и по желанию создаёт
ярлык на рабочем столе. Устанавливать VLC отдельно не нужно.

### Возможности

- Поиск, альбомы, исполнители, плейлисты, очередь и радио по треку.
- Лайки, локальные плейлисты, подписки на исполнителей, история и скачивание
  для прослушивания без сети.
- Синхронизированный текст, полноэкранный плеер, эквалайзер, скорость и тональность.
- Системное управление Windows, трей, горячие клавиши, Discord Rich Presence
  и необязательный скробблинг в Last.fm.
- Сохранённые темы с собственными цветами, прозрачностью, обоями и привязкой
  к музыкальной коллекции.

### Dynamic Island

Dynamic Island — отдельный плавающий плеер, который остаётся поверх других окон.
В компактном состоянии он показывает текущий трек и статус воспроизведения;
при наведении или клике раскрывается в панель с обложкой, шкалой перемотки,
громкостью, кнопками управления и живой звуковой волной по нижнему краю.
Цвета следуют активной теме, поэтому остров выглядит частью плеера.

Доступность каталога и потоков зависит от YouTube и сети. Для функций аккаунта
нужно войти в него. Некоторые дополнительные возможности ещё дорабатываются.

### Сборка

Команды сборки, тестов и создания установщика приведены в разделе
[Build on Windows](#build-on-windows).

## Español

Aira es un reproductor de música de código abierto para Windows, desarrollado
con Rust y Slint. Permite explorar YouTube Music, organizar una biblioteca y
controlar la reproducción desde el reproductor principal, la barra compacta o
Dynamic Island.

### Instalación

Ejecute el instalador `.exe` de la última versión. Instala Aira para el usuario
actual, incluye la biblioteca de reproducción y crea opcionalmente un acceso
directo en el escritorio. No necesita una instalación separada de VLC.

### Dynamic Island

Dynamic Island es un reproductor flotante independiente que permanece sobre las
demás ventanas. En su estado compacto muestra la pista actual y el estado de
reproducción; al pasar el cursor o hacer clic se expande en un panel con
carátula, barra de búsqueda, volumen, controles de reproducción y un visualizador
de onda en vivo en el borde inferior. Sus colores siguen el tema activo.

La aplicación ofrece búsqueda, listas de reproducción, favoritos, descargas,
letras sincronizadas, controles de Windows, Discord Rich Presence, Last.fm y
temas con fondos personalizados. La disponibilidad del servicio depende de
YouTube y de la conexión. Algunas funciones opcionales aún se están perfeccionando.

### Compilación

Las instrucciones de compilación están en [Build on Windows](#build-on-windows).

## License and credits

Aira is an independent project. Wavora inspired its visual direction, and
earlier open-source music clients including [SimpMusic](https://github.com/maxrave-dev/SimpMusic)
informed feature ideas. The current codebase is a standalone Rust/Slint
implementation.

The application uses open-source components including Rust, Slint, mpv,
rustypipe and SQLite. Their respective licenses apply.

Aira is distributed under [GNU GPL v3.0](LICENSE).
