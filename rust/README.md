# Aira Rust — новый лёгкий клиент

Экспериментальный кроссплатформенный стек для Windows и Android на общей базе.
Старое Kotlin Multiplatform/Compose-приложение остаётся в репозитории нетронутым.

## Текущий статус (Windows PoC)

- **UI:** Slint 1.19.1 (Skia renderer), тёмная тема Aira, Poppins, градиенты, без живого blur.
- **Каталог:** `rustypipe` 0.11.4 — реальные данные YouTube Music (главная, поиск, альбомы, плейлисты, исполнители, аудиопотоки).
- **Плеер:** `libmpv` через динамическую загрузку (`libloading`), аудио-режим без окна.
- **Хранилище:** SQLite (`rusqlite`, bundled) — лайки, недавние треки, настройки (громкость).
- **Обложки:** 2 фоновых потока загрузки/декодирования, ограниченный кэш, отдельная предразмытая подложка для Now Playing (без live-размытия).
- **Потоки:** 2 worker-потока tokio, 2 потока изображений; UI-таймер 10 Гц только для событий/позиции.

Измерения release-сборки на Windows (1920x1080/2560x1440, главная загружена, простой):

| Метрика | Значение |
|---|---|
| Working Set | ~183–185 МБ |
| Private Bytes | ~273 МБ (включает GPU/D3D-аллокации) |
| GPU dedicated (счётчик Windows) | ~156 МБ |
| Потоки ОС | ~39–49 |
| CPU в простое | ~0.02 с / 3 с (≈0.7% одного ядра) |
| Размер exe | 23.5 МБ |

Для сравнения: оптимизированный Kotlin/Compose-клиент — WS 431–443 МБ, Private 503–521 МБ,
GPU 148 МБ, startup ~3 с. Новый клиент уже укладывается в Working Set <200 МБ;
Private Bytes ещё можно снизить (см. roadmap).

## Сборка и запуск (Windows)

Требования: Rust 1.95+ (MSVC toolchain), Visual Studio Build Tools.

```powershell
# 1. Скачать libmpv в rust/vendor/mpv/windows-x64 (в .gitignore)
powershell -ExecutionPolicy Bypass -File rust/scripts/fetch-mpv.ps1

# 2. Собрать и запустить
cargo run --release --manifest-path rust/Cargo.toml -p aira-desktop
```

Если `libmpv-2.dll` лежит в другом месте — задайте `AIRA_MPV_DLL`.
Данные нового клиента: `%LOCALAPPDATA%\Aira\rust\` (`music.db`, `rustypipe\`).

> В Cargo.lock зафиксированы совместимые с Rust 1.95 версии `parlance 0.1.1` и
> `prettyplease 0.2.37` — не обновляйте их без проверки сборки `skia-bindings`.

## Структура workspace

```
rust/
  crates/core      — модели, каталог (rustypipe), SQLite-хранилище
  crates/player    — безопасная обёртка над libmpv (FFI, без JNA/JVM)
  crates/ui        — Slint-интерфейс и ассеты (шрифты, иконка)
  apps/desktop     — Windows-хост: tokio, загрузка изображений, события UI
  scripts          — fetch-mpv.ps1
```

## Что уже работает

- Главная: Quick Picks, топ треки, исполнители, чарты/плейлисты, новые релизы, новые клипы.
- Клик по треку — запуск; клик по альбому/плейлисту/исполнителю — загрузка списка и старт первого трека.
- Поиск треков, лайки, недавние треки, очередь, переключение треков, seek, громкость.
- Now Playing: увеличенная обложка, предразмытый фон, очередь, управление.

## Дальше (roadmap)

1. Проверить и отполировать Now Playing/поиск/библиотеку в release-сборке.
2. Снизить Private Bytes: убрать дублирующий TLS-стек (reqwest → native-tls), оценить Skia OpenGL/femtovg,
   ограничить кэш изображений по байтам, не держать все обложки в памяти.
3. Общий Rust-core для Android через UniFFI/JNI: SQLite-схема, очередь, каталог, настройки.
4. Android-оболочка: Kotlin + Media3/ExoPlayer (или libmpv), уведомления, MediaSession, виджет, Cast, эквалайзер.
5. Windows-интеграции: трей, SMTC, глобальные хоткеи, deep links, автозапуск, WebView2-логин, обновления.
6. Полный перенос функций: кроссфейд/DJ, лирика, скачивание, плейлисты, радио, синхронизация.
7. Упаковка: установщик/portable, подпись, автообновление.
