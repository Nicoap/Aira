# Aira: разработка Windows-клиента

Описание приложения, установка и лицензия: [основной README](../README.md).
Этот workspace содержит самостоятельный Windows-клиент Aira на Rust и Slint.

## Сборка

Нужны Rust с MSVC toolchain, Visual Studio C++ Build Tools и Windows SDK.
Команды выполняются из корня репозитория:

```powershell
powershell -ExecutionPolicy Bypass -File rust/scripts/fetch-mpv.ps1
cargo build --release --manifest-path rust/Cargo.toml -p aira-desktop
.\rust\target\release\aira-desktop.exe
```

Файл `libmpv-2.dll` должен находиться рядом с исполняемым файлом.
Для другого расположения можно задать `AIRA_MPV_DLL`.

После сборки установщик создаётся командой:

```powershell
powershell -ExecutionPolicy Bypass -File rust/installer/build-installer.ps1
```

Результат находится в `dist/`. Локально собранный установщик не следует
считать подписанным.

## Last.fm

Для необязательного скробблинга нужны `LASTFM_API_KEY` и `LASTFM_API_SECRET`.
Они читаются из переменных окружения, а при локальной сборке — также из
игнорируемого файла `rust/.env`:

```dotenv
LASTFM_API_KEY=your_api_key
LASTFM_API_SECRET=your_api_secret
```

Без этих данных приложение собирается без встроенных учётных данных Last.fm.

## Структура

| Каталог | Назначение |
|---|---|
| `apps/desktop` | Запуск, фоновые задачи и интеграция с Windows |
| `crates/core` | Каталог, библиотека, настройки и сервисы |
| `crates/player` | Воспроизведение через libmpv |
| `crates/ui` | Slint-интерфейс, ресурсы и UI-тесты |
| `installer` | Установщик и удаление приложения |
| `scripts` | Вспомогательные скрипты сборки |

## Проверки и данные

```powershell
cargo check --workspace --manifest-path rust/Cargo.toml
cargo test --manifest-path rust/Cargo.toml -p aira-core -p aira-player
cargo test --manifest-path rust/Cargo.toml -p aira-ui --test panel_opacity
```

Обычный запуск использует `%LOCALAPPDATA%\Aira\rust\`. Для тестов миграции
и сценариев с изменением данных нужен изолированный профиль, а не рабочая
библиотека пользователя.
