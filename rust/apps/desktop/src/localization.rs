//! Runtime UI localization.
//!
//! Slint's bundled translations (`@tr("...")` in `app.slint` + gettext `.po` files compiled by
//! `slint-build`) are the single source of truth for UI strings. `AppWindow` strings re-evaluate
//! automatically when [`slint::select_bundled_translation`] switches language at runtime.
//!
//! Languages shipped with bundled translations live under
//! `rust/crates/ui/ui/translations/<lang>/LC_MESSAGES/aira-ui.po`. English is the msgid source
//! (selected with `"en"`); Russian ships as `ru`. Other language codes fall back to English until
//! a `.po` catalog is added.
//!
//! The Rust host also renders some strings itself (tray popup labels, status toasts, dialogs,
//! statistics labels, login/update statuses). Those go through the table below so they follow the
//! same selected language.

use crate::platform_win::TrayMenuLabels;

/// Map a persisted Aira locale code (`ru-RU`, `en-US`, ...) to a bundled Slint catalog folder.
/// Returns `"en"` for languages without a bundled catalog yet (Slint falls back to msgid).
pub fn bundled_catalog_for_locale(locale: &str) -> &'static str {
    let primary = locale
        .trim()
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match primary.as_str() {
        "ru" => "ru",
        _ => "en",
    }
}

/// True when the persisted locale resolves to Russian (used by host-rendered strings).
pub fn is_russian(locale: &str) -> bool {
    bundled_catalog_for_locale(locale) == "ru"
}

/// Select the bundled Slint translation catalog for `locale`. Must be called after the first
/// Slint component exists (we call it after `AppWindow::new()` and again on every language
/// change). Returns `true` when a bundled catalog (or English default) was selected.
pub fn apply_slint_language(locale: &str) -> bool {
    let catalog = bundled_catalog_for_locale(locale);
    match slint::select_bundled_translation(catalog) {
        Ok(()) => true,
        Err(e) => {
            // If a particular catalog folder is missing, fall back to the English default
            // rather than leaving the previously selected language active.
            eprintln!("[i18n] select_bundled_translation({catalog}): {e}");
            if catalog != "en" {
                let _ = slint::select_bundled_translation("en");
            }
            false
        }
    }
}

/// Localized labels for the custom Slint tray popup (the old Kotlin tray used `stringResource`).
pub fn tray_menu_labels(locale: &str) -> TrayMenuLabels {
    if is_russian(locale) {
        TrayMenuLabels {
            open_app: "Открыть Aira".into(),
            play: "Воспроизвести".into(),
            pause: "Пауза".into(),
            previous: "Предыдущий трек".into(),
            next: "Следующий трек".into(),
            like: "Нравится".into(),
            unlike: "Убрать отметку".into(),
            shuffle: "Перемешать".into(),
            repeat: "Повтор".into(),
            open_mini_player: "Открыть мини-плеер".into(),
            close_mini_player: "Закрыть мини-плеер".into(),
            quit: "Выход".into(),
            now_playing: "Сейчас играет".into(),
            paused: "Пауза".into(),
        }
    } else {
        TrayMenuLabels::default()
    }
}

/// Host-rendered strings that are not part of the Slint component tree. `{0}`, `{1}`, ... are
/// substituted by [`host_format`]. Keep English and Russian entries in sync (tests enforce it).
pub const HOST_STRINGS: &[(&str, &str, &str)] = &[
    ("context_liked", "Liked songs", "Понравившиеся треки"),
    ("context_disliked", "Disliked songs", "Непонравившиеся треки"),
    ("context_recent", "Recently played", "Недавно прослушанные"),
    ("context_saved", "Saved tracks", "Сохранённые треки"),
    ("context_downloads", "Downloads", "Скачанное"),
    ("context_mix", "My mix", "Мой микс"),
    ("context_search", "Search results", "Результаты поиска"),
    ("context_radio", "Radio", "Радио"),
    ("context_top", "Top tracks", "Популярные треки"),
    ("context_queue", "Queue", "Очередь"),
    ("sleep_timer_off", "Sleep timer off", "Таймер сна отключён"),
    ("sleep_timer_set", "Sleep timer", "Таймер сна"),
    (
        "sleep_timer_set_min",
        "Sleep timer: {0} min",
        "Таймер сна: {0} мин",
    ),
    (
        "sleep_timer_end_of_track",
        "Sleep timer: end of current track",
        "Таймер сна: после текущего трека",
    ),
    (
        "sleep_timer_finished",
        "Sleep timer: playback paused",
        "Таймер сна: воспроизведение приостановлено",
    ),
    (
        "sleep_timer_invalid",
        "Please set the correct format time",
        "Укажите корректное время",
    ),
    (
        "background_pick_title",
        "Choose a background photo or GIF",
        "Выберите фоновое изображение или GIF",
    ),
    (
        "background_load_error",
        "Could not load the background image",
        "Не удалось загрузить фоновое изображение",
    ),
    (
        "background_copy_error",
        "Could not copy the background image into app data",
        "Не удалось скопировать фоновое изображение в данные приложения",
    ),
    (
        "wallpaper_added",
        "Wallpaper added",
        "Обои добавлены",
    ),
    (
        "wallpaper_deleted",
        "Wallpaper deleted from the library",
        "Обои удалены из библиотеки",
    ),
    (
        "wallpaper_rename_required",
        "Enter a wallpaper name",
        "Введите название обоев",
    ),
    (
        "wallpaper_clip_empty",
        "Clipboard has no image or GIF file. Copy an image or a GIF file and try again.",
        "В буфере обмена нет изображения или GIF-файла. Скопируйте картинку или GIF-файл и повторите.",
    ),
    (
        "wallpaper_clip_name",
        "Clipboard wallpaper",
        "Обои из буфера",
    ),
    (
        "explicit_skipped",
        "Explicit content is disabled in Settings",
        "Явный контент отключён в настройках",
    ),
    (
        "restore_ok",
        "Backup restored",
        "Резервная копия восстановлена",
    ),
    (
        "removed_from_playlist",
        "Removed from playlist",
        "Удалено из плейлиста",
    ),
    (
        "track_order_updated",
        "Track order updated",
        "Порядок треков обновлён",
    ),
    ("select_a_track", "Select a track", "Выберите трек"),
    ("default_playlist_name", "Playlist {0}", "Плейлист {0}"),
    (
        "dialog_new_playlist_title",
        "New playlist",
        "Новый плейлист",
    ),
    (
        "dialog_new_playlist_message",
        "Enter a playlist name",
        "Введите название плейлиста",
    ),
    ("confirm_create", "Create", "Создать"),
    ("cancel", "Cancel", "Отмена"),
    ("apply", "Apply", "Применить"),
    ("album_theme", "Album theme", "Тема альбома"),
    ("playlist_theme", "Playlist theme", "Тема плейлиста"),
    ("playback_theme_hint", "Choose a theme to use during playback.", "Выбери тему для воспроизведения."),
    ("save", "Save", "Сохранить"),
    ("confirm_delete", "Delete", "Удалить"),
    ("confirm_restore", "Restore", "Восстановить"),
    ("confirm_ok", "OK", "ОК"),
    (
        "custom_palette_missing",
        "Custom palette has not been saved yet",
        "Своя палитра ещё не сохранена",
    ),
    (
        "invalid_color_format",
        "Invalid color format. Use #RRGGBB",
        "Неверный формат цвета. Используйте #RRGGBB",
    ),
    (
        "link_copied",
        "Link copied to clipboard",
        "Ссылка скопирована в буфер обмена",
    ),
    (
        "code_copied",
        "Code copied to clipboard",
        "Код скопирован в буфер обмена",
    ),
    (
        "copy_code_failed",
        "Could not copy code",
        "Не удалось скопировать код",
    ),
    (
        "dialog_genre_chips_title",
        "Choose genres",
        "Выберите жанры",
    ),
    (
        "dialog_genre_chips_message",
        "Pick the moods, genres and Explore shortcuts shown as chips on Home",
        "Выберите настроения, жанры и разделы Explore, отображаемые на главной",
    ),
    ("select_all", "Select all", "Выбрать все"),
    ("clear_all", "Clear all", "Сбросить все"),
    (
        "select_download_folder",
        "Select download folder",
        "Выберите папку загрузок",
    ),
    (
        "save_backup_title",
        "Save Aira backup",
        "Сохранить резервную копию Aira",
    ),
    (
        "restore_backup_title",
        "Restore Aira backup",
        "Восстановить резервную копию Aira",
    ),
    (
        "restore_backup_confirm",
        "Replace your local library, settings, history and queue with the selected backup?",
        "Заменить локальную библиотеку, настройки, историю и очередь выбранной резервной копией?",
    ),
    (
        "local_mix_not_enough_history",
        "Not enough history for a local mix",
        "Недостаточно истории для локального микса",
    ),
    (
        "genre_mix_not_available",
        "Genre mix is not available",
        "Микс жанра недоступен",
    ),
    ("more_albums_title", "More albums", "Больше альбомов"),
    ("artist_album", "Albums", "Альбомы"),
    ("artist_single", "Singles", "Синглы"),
    ("artist_track", "Tracks", "Треки"),
    ("artist_playlist", "Playlists", "Плейлисты"),
    ("artist_artist", "Similar artists", "Похожие исполнители"),
    ("artist_video", "Videos", "Клипы"),
    ("artist_section_error", "Could not load the full list", "Не удалось загрузить полный список"),
    ("more_singles_title", "More singles", "Больше синглов"),
    (
        "error_load_more_albums",
        "Could not load albums",
        "Не удалось загрузить альбомы",
    ),
    (
        "dialog_rename_playlist_title",
        "Rename playlist",
        "Переименовать плейлист",
    ),
    (
        "dialog_delete_playlist_title",
        "Delete playlist",
        "Удалить плейлист",
    ),
    (
        "dialog_delete_playlist_message",
        "Delete this playlist? Downloaded tracks stay on disk.",
        "Удалить этот плейлист? Скачанные треки останутся на диске.",
    ),
    (
        "playlist_renamed",
        "Playlist renamed",
        "Плейлист переименован",
    ),
    ("playlist_deleted", "Playlist deleted", "Плейлист удалён"),
    (
        "lastfm_missing_keys",
        "Set LASTFM_API_KEY/SECRET for Last.fm",
        "Для Last.fm укажите LASTFM_API_KEY/SECRET",
    ),
    (
        "login_paste_valid_cookie",
        "Paste a valid cookie header",
        "Вставьте корректный заголовок cookie",
    ),
    (
        "playlist_name_empty",
        "Playlist name is empty",
        "Название плейлиста пустое",
    ),
    ("playlist_created", "Playlist created", "Плейлист создан"),
    (
        "error_playlist_create",
        "Could not create playlist",
        "Не удалось создать плейлист",
    ),
    (
        "error_proxy_settings",
        "Proxy settings error",
        "Ошибка настроек прокси",
    ),
    (
        "error_catalog_rebuild",
        "Could not rebuild catalog",
        "Не удалось пересобрать каталог",
    ),
    (
        "suggest_open_local",
        "Open a local playlist to suggest tracks",
        "Откройте локальный плейлист, чтобы предложить треки",
    ),
    (
        "no_suggestions",
        "No suggestions yet",
        "Пока нет предложений",
    ),
    (
        "suggestions_added",
        "Added {0} suggested tracks",
        "Добавлено подсказанных треков: {0}",
    ),
    ("already_in_queue", "Already in queue", "Уже в очереди"),
    (
        "will_play_next",
        "Will play next",
        "Будет воспроизведено следующим",
    ),
    ("added_to_queue", "Added to queue", "Добавлено в очередь"),
    (
        "added_all_to_queue",
        "Added {0} tracks to queue",
        "Добавлено треков в очередь: {0}",
    ),
    (
        "error_reorder_playlist",
        "Could not reorder playlist",
        "Не удалось изменить порядок плейлиста",
    ),
    ("error_load", "Load error", "Ошибка загрузки"),
    ("error_search", "Search error", "Ошибка поиска"),
    (
        "signed_in_successfully",
        "Signed in successfully",
        "Вход выполнен",
    ),
    ("signed_in", "Signed in", "Вход выполнен"),
    ("sign_in_failed", "Sign-in failed", "Ошибка входа"),
    ("sign_in_error", "Sign-in error", "Ошибка входа"),
    ("signed_out", "Signed out", "Выход выполнен"),
    (
        "session_restore_failed",
        "Saved YouTube session could not be restored",
        "Не удалось восстановить сохранённую сессию YouTube",
    ),
    (
        "artist_not_found",
        "Artist not found",
        "Исполнитель не найден",
    ),
    ("error_artist", "Artist error", "Ошибка исполнителя"),
    (
        "error_rating_sync",
        "YouTube Music rating sync failed",
        "Не удалось синхронизировать оценку с YouTube Music",
    ),
    (
        "error_playlist_sync",
        "YouTube playlist sync failed",
        "Не удалось синхронизировать плейлист с YouTube",
    ),
    (
        "local_sync_need_sign_in",
        "Sign in to YouTube Music to save playlists",
        "Войдите в YouTube Music, чтобы сохранять плейлисты",
    ),
    (
        "local_sync_enqueued_save",
        "Saving playlist to YouTube...",
        "Сохранение плейлиста в YouTube...",
    ),
    (
        "local_sync_enqueued_sync",
        "Syncing playlist to YouTube...",
        "Синхронизация плейлиста с YouTube...",
    ),
    (
        "local_sync_unlinked",
        "Unlinked from YouTube",
        "Плейлист отвязан от YouTube",
    ),
    (
        "local_sync_done",
        "Playlist synced to YouTube",
        "Плейлист синхронизирован с YouTube",
    ),
    (
        "local_sync_status_synced",
        "Synced to YouTube · {0}",
        "Синхронизировано с YouTube · {0}",
    ),
    (
        "local_sync_status_syncing",
        "Syncing to YouTube...",
        "Синхронизация с YouTube...",
    ),
    (
        "local_sync_status_saving",
        "Saving to YouTube...",
        "Сохранение в YouTube...",
    ),
    (
        "local_sync_status_error",
        "YouTube sync failed: {0}",
        "Ошибка синхронизации с YouTube: {0}",
    ),
    ("error_genre", "Genre error", "Ошибка жанра"),
    ("open_failed", "Could not open", "Не удалось открыть"),
    (
        "error_open_link",
        "Could not open link",
        "Не удалось открыть ссылку",
    ),
    ("listen_again", "Listen again", "Слушайте снова"),
    ("radio_not_found", "Radio not found", "Радио не найдено"),
    (
        "radio_start_failed",
        "Could not start radio",
        "Не удалось запустить радио",
    ),
    (
        "playback_libmpv_missing",
        "Error: libmpv not found",
        "Ошибка: libmpv не найден",
    ),
    ("playback_error", "Playback error", "Ошибка воспроизведения"),
    (
        "stream_resolve_failed",
        "Could not get stream",
        "Не удалось получить поток",
    ),
    (
        "download_progress",
        "Downloading: {0} — {1}% ({2}/{3} MB)",
        "Загрузка: {0} — {1}% ({2}/{3} МБ)",
    ),
    (
        "download_progress_unknown",
        "Downloading: {0} — {1} MB",
        "Загрузка: {0} — {1} МБ",
    ),
    (
        "error_download_save",
        "Failed to save download",
        "Ошибка сохранения загрузки",
    ),
    (
        "downloaded_status",
        "Downloaded: {0} ({1} bytes)",
        "Скачано: {0} ({1} байт)",
    ),
    (
        "offline_playlist_preparing",
        "Preparing offline YouTube playlists: {0}/{1}",
        "Подготовка плейлистов YouTube офлайн: {0}/{1}",
    ),
    (
        "offline_playlist_progress",
        "YouTube playlists offline: {0}/{1} tracks",
        "Плейлисты YouTube офлайн: {0}/{1} треков",
    ),
    (
        "offline_playlist_progress_title",
        "YouTube playlists offline: {0}/{1} — {2}",
        "Плейлисты YouTube офлайн: {0}/{1} — {2}",
    ),
    (
        "offline_playlist_done",
        "YouTube playlists saved offline ({0} tracks)",
        "Плейлисты YouTube сохранены офлайн ({0} треков)",
    ),
    (
        "offline_playlist_paused",
        "Automatic offline YouTube playlists paused",
        "Автосохранение плейлистов YouTube офлайн приостановлено",
    ),
    (
        "download_cancelled",
        "Download cancelled",
        "Загрузка отменена",
    ),
    ("error_download", "Download error", "Ошибка загрузки"),
    ("error_lastfm", "Last.fm error", "Ошибка Last.fm"),
    (
        "update_available",
        "Update available: v{0}",
        "Доступно обновление: v{0}",
    ),
    (
        "update_new_version_fallback",
        "A new version is available.",
        "Доступна новая версия.",
    ),
    (
        "dialog_update_title",
        "Update available",
        "Доступно обновление",
    ),
    (
        "dialog_update_message",
        "Aira {0} is available.\n\n{1}",
        "Доступна версия Aira {0}.\n\n{1}",
    ),
    ("confirm_download", "Download", "Скачать"),
    ("later", "Later", "Позже"),
    (
        "update_up_to_date",
        "You're up to date",
        "У вас последняя версия",
    ),
    ("update_check_failed", "Check failed", "Ошибка проверки"),
    (
        "update_check_failed_detail",
        "Update check failed",
        "Ошибка проверки обновлений",
    ),
    ("update_checking", "Checking…", "Проверка…"),
    (
        "link_unsupported",
        "This link is not supported",
        "Эта ссылка не поддерживается",
    ),
    ("stats_plays", "{0} plays", "Прослушиваний: {0}"),
    ("stats_seconds", "{0} seconds", "Секунд: {0}"),
    (
        "stats_no_data",
        "No data for analytics yet",
        "Пока нет данных для аналитики",
    ),
    ("dialog_good_night_title", "Good night", "Доброй ночи"),
    (
        "dialog_good_night_message",
        "Sleep timer finished. Playback paused.",
        "Таймер сна завершён. Воспроизведение приостановлено.",
    ),
    (
        "download_cancelling",
        "Cancelling download…",
        "Отмена загрузки…",
    ),
    (
        "download_already_downloading",
        "This song is already downloading",
        "Эта песня уже скачивается",
    ),
    (
        "download_already_downloaded",
        "Song already downloaded",
        "Песня уже скачана",
    ),
    (
        "error_create_download_folder",
        "Could not create download folder",
        "Не удалось создать папку загрузок",
    ),
    (
        "download_preparing",
        "Preparing download: {0}…",
        "Подготовка загрузки: {0}…",
    ),
    (
        "backup_saved",
        "Backup saved ({0} bytes)",
        "Резервная копия сохранена ({0} байт)",
    ),
    ("error_backup", "Backup error", "Ошибка резервной копии"),
    (
        "error_catalog_after_restore",
        "Catalog error after restore",
        "Ошибка каталога после восстановления",
    ),
    (
        "restored_with_warnings",
        "Data restored (warnings: {0})",
        "Данные восстановлены (предупреждений: {0})",
    ),
    ("error_restore", "Restore error", "Ошибка восстановления"),
    (
        "playback_failed",
        "Failed to play track",
        "Не удалось воспроизвести трек",
    ),
    (
        "lyrics_not_found",
        "Lyrics not found",
        "Текст песни не найден",
    ),
    (
        "youtube_captions_unavailable",
        "YouTube captions are not available",
        "Субтитры YouTube недоступны",
    ),
    ("lyrics_synced", "Synced", "Синхронизировано"),
    (
        "lyrics_rich_synced",
        "Rich synced",
        "Подробная синхронизация",
    ),
    ("lyrics_unsynced", "Unsynced", "Без синхронизации"),
    ("lyrics_label", "Lyrics", "Текст песни"),
    (
        "unknown_artist",
        "Unknown artist",
        "Неизвестный исполнитель",
    ),
    ("artist_label", "Artist", "Исполнитель"),
    (
        "settings_repaired",
        "Settings data was repaired; the original was preserved as {0}",
        "Данные настроек восстановлены; оригинал сохранён как {0}",
    ),
    (
        "settings_salvaged",
        "Settings data was partially corrupt; invalid fields were reset ({0}) and the original was preserved as {1}",
        "Данные настроек частично повреждены; неверные поля сброшены ({0}), оригинал сохранён как {1}",
    ),
    (
        "settings_corrupt_preserved",
        "Settings JSON is corrupt ({0}); defaults are in use, original preserved as {1}",
        "JSON настроек повреждён ({0}); используются настройки по умолчанию, оригинал сохранён как {1}",
    ),
    (
        "settings_corrupt_untouched",
        "Settings JSON is corrupt ({0}); defaults are in use, original row left untouched",
        "JSON настроек повреждён ({0}); используются настройки по умолчанию, исходная запись не изменена",
    ),
    (
        "file_filter_images",
        "Images (*.png;*.jpg;*.jpeg;*.webp;*.gif;*.bmp)",
        "Изображения (*.png;*.jpg;*.jpeg;*.webp;*.gif;*.bmp)",
    ),
    ("file_filter_all", "All files (*.*)", "Все файлы (*.*)"),
    (
        "file_filter_backup",
        "Aira backup (*.{0})",
        "Резервная копия Aira (*.{0})",
    ),
    (
        "local_playlist_subtitle",
        "Playlist • {0}",
        "Плейлист • {0}",
    ),
    (
        "local_playlist_description",
        "Local playlist. Add tracks with the + button.",
        "Локальный плейлист. Добавляйте треки кнопкой «+».",
    ),
    ("detail_loading", "Loading…", "Загрузка…"),
    (
        "detail_unsupported_type",
        "Unsupported type",
        "Неподдерживаемый тип",
    ),
    (
        "youtube_music_account",
        "YouTube Music account",
        "Аккаунт YouTube Music",
    ),
    ("sb_sponsor", "Sponsor", "Спонсор"),
    ("sb_selfpromo", "Self-promotion", "Самореклама"),
    (
        "sb_interaction",
        "Interaction reminder",
        "Напоминание о взаимодействии",
    ),
    ("sb_intro", "Intro animation", "Интро-анимация"),
    ("sb_outro", "Outro / endcards", "Аутро / конечные заставки"),
    ("sb_preview", "Preview / recap", "Превью / обзор"),
    (
        "sb_music_offtopic",
        "Non-music section",
        "Не музыкальная часть",
    ),
    (
        "sb_poi_highlight",
        "Highlight / point of interest",
        "Яркий момент / точка интереса",
    ),
    ("sb_filler", "Filler tangent", "Заполнитель"),
    // ---- Theme Studio editor: semantic token labels ----
    ("token.background", "Background", "Фон"),
    ("token.player_panel", "Player panel", "Панель плеера"),
    ("token.surface", "Surface", "Поверхность"),
    ("token.primary", "Accent", "Акцент"),
    ("token.text", "Text", "Текст"),
    ("token.on_background", "On background", "Текст на фоне"),
    ("token.on_surface", "On surface", "Текст на поверхности"),
    ("token.on_surface_variant", "Secondary text", "Вторичный текст"),
    ("token.surface_variant", "Surface variant", "Вариант поверхности"),
    ("token.surface_dim", "Dim surface", "Затемнённая поверхность"),
    ("token.surface_bright", "Bright surface", "Светлая поверхность"),
    ("token.surface_container_lowest", "Surface container lowest", "Контейнер поверхности (мин.)"),
    ("token.surface_container_low", "Surface container low", "Контейнер поверхности (низкий)"),
    ("token.surface_container", "Surface container", "Контейнер поверхности"),
    ("token.surface_container_high", "Surface container high", "Контейнер поверхности (высокий)"),
    ("token.surface_container_highest", "Surface container highest", "Контейнер поверхности (макс.)"),
    ("token.on_primary", "On accent", "Текст на акценте"),
    ("token.primary_container", "Accent container", "Контейнер акцента"),
    ("token.on_primary_container", "On accent container", "Текст на контейнере акцента"),
    ("token.secondary", "Secondary", "Дополнительный"),
    ("token.on_secondary", "On secondary", "Текст на дополнительном"),
    ("token.secondary_container", "Secondary container", "Контейнер дополнительного"),
    ("token.on_secondary_container", "On secondary container", "Текст на контейнере дополнительного"),
    ("token.tertiary", "Tertiary", "Третичный"),
    ("token.on_tertiary", "On tertiary", "Текст на третичном"),
    ("token.tertiary_container", "Tertiary container", "Контейнер третичного"),
    ("token.on_tertiary_container", "On tertiary container", "Текст на контейнере третичного"),
    ("token.error", "Error", "Ошибка"),
    ("token.on_error", "On error", "Текст на ошибке"),
    ("token.error_container", "Error container", "Контейнер ошибки"),
    ("token.on_error_container", "On error container", "Текст на контейнере ошибки"),
    ("token.outline", "Outline", "Обводка"),
    ("token.outline_variant", "Subtle outline", "Мягкая обводка"),
    ("token.inverse_surface", "Inverse surface", "Обратная поверхность"),
    ("token.inverse_on_surface", "On inverse surface", "Текст на обратной поверхности"),
    ("token.inverse_primary", "Inverse accent", "Обратный акцент"),
    ("token.surface_tint", "Surface tint", "Оттенок поверхности"),
    // ---- Theme Studio editor: colour groups ----
    ("group.common", "Common", "Общие"),
    ("group.sidebar", "Sidebar", "Боковая панель"),
    ("group.cards", "Cards & Lists", "Карточки и списки"),
    ("group.mini", "Mini-player", "Мини-плеер"),
    ("group.nowplaying", "Now Playing", "Сейчас играет"),
    ("group.settings", "Settings", "Настройки"),
    ("group.dialogs", "Dialogs", "Диалоги"),
    ("group.panels", "Panels", "Панели"),
    ("group.opacity", "Opacity", "Прозрачность"),
    ("group.all", "All tokens", "Все токены"),
    // ---- Theme Studio status / validation messages ----
    ("studio_badge_builtin", "Built-in", "Встроенная"),
    ("studio_badge_overridden", "Edited", "Изменена"),
    ("studio_badge_custom", "Custom", "Своя"),
    ("studio_applied", "Theme applied", "Тема применена"),
    ("studio_override_saved", "Override saved for {0}", "Переопределение сохранено для {0}"),
    ("studio_preset_updated", "Preset updated", "Пресет обновлён"),
    ("studio_preset_saved", "Custom preset saved", "Свой пресет сохранён"),
    ("studio_preset_renamed", "Preset renamed", "Пресет переименован"),
    ("studio_preset_deleted", "Preset deleted", "Пресет удалён"),
    ("studio_name_required", "Enter a theme name", "Введите название темы"),
    ("studio_export_title", "Export theme", "Экспорт темы"),
    ("studio_exported", "Theme exported: {0}", "Тема экспортирована: {0}"),
    ("studio_import_title", "Import theme", "Импорт темы"),
    ("studio_import_failed", "Import failed: {0}", "Ошибка импорта: {0}"),
    ("studio_imported", "Theme imported: {0}", "Тема импортирована: {0}"),
    ("studio_picked", "Picked {0} for {1}", "Выбран {0} для {1}"),
    ("studio_dropper_busy", "Dynamic Dropper is already active", "Пипетка уже запущена"),
    ("studio_token_restored", "Token restored", "Токен восстановлен"),
    ("studio_group_restored", "Group restored", "Группа восстановлена"),
    ("invalid_hex", "Invalid HEX color", "Неверный HEX-цвет"),
    (
        "theme_contrast_warning",
        "Low contrast: {0} on {1} is {2}:1 (needs {3}:1)",
        "Низкий контраст: {0} на {1} — {2}:1 (нужно {3}:1)",
    ),
    ("theme_contrast_more", "and {0} more", "и ещё {0}"),
    // ---- Notifications center (bell popover + local event rows) ----
    ("notif_just_now", "Just now", "Только что"),
    ("notif_minutes_ago", "{0} min ago", "{0} мин назад"),
    ("notif_hours_ago", "{0} h ago", "{0} ч назад"),
    ("notif_download_title", "Download complete", "Загрузка завершена"),
    (
        "notif_download_body",
        "{0} is available offline",
        "{0} доступен офлайн",
    ),
    ("notif_download_error_title", "Download failed", "Ошибка загрузки"),
    (
        "notif_download_error_body",
        "Could not download {0}: {1}",
        "Не удалось загрузить {0}: {1}",
    ),
    (
        "notif_sync_error_title",
        "Library sync failed",
        "Ошибка синхронизации библиотеки",
    ),
    (
        "notif_sync_error_body",
        "YouTube Music library could not be synced: {0}",
        "Не удалось синхронизировать библиотеку YouTube Music: {0}",
    ),
    ("notif_login_error_title", "Sign-in failed", "Ошибка входа"),
    (
        "notif_login_error_body",
        "Could not sign in to YouTube Music: {0}",
        "Не удалось войти в YouTube Music: {0}",
    ),
    (
        "notif_session_restore_title",
        "Session restore failed",
        "Ошибка восстановления сессии",
    ),
    (
        "notif_session_restore_body",
        "Saved session could not be restored: {0}",
        "Не удалось восстановить сохранённую сессию: {0}",
    ),
    (
        "notif_rating_sync_title",
        "Rating sync failed",
        "Ошибка синхронизации оценок",
    ),
    (
        "notif_rating_sync_body",
        "Your like/dislike change could not be sent: {0}",
        "Не удалось отправить оценку: {0}",
    ),
    (
        "notif_offline_sync_title",
        "Offline playlist sync failed",
        "Ошибка синхронизации офлайн-плейлиста",
    ),
    (
        "notif_offline_sync_body",
        "Could not refresh offline playlist {0}: {1}",
        "Не удалось обновить офлайн-плейлист {0}: {1}",
    ),
    ("notif_update_title", "Update available", "Доступно обновление"),
    (
        "notif_update_body",
        "Aira {0} is available. Open the release page to download it.",
        "Доступна Aira {0}. Откройте страницу релиза, чтобы скачать обновление.",
    ),
    ("notif_release_title", "New release", "Новый релиз"),
    (
        "notif_release_body",
        "{0} — {1}",
        "{0} — {1}",
    ),
];

/// Look up a host-rendered string in the selected language. Unknown keys pass through unchanged.
pub fn host_text(locale: &str, key: &str) -> String {
    match HOST_STRINGS.iter().find(|(k, _, _)| *k == key) {
        Some((_, en, ru)) => {
            if is_russian(locale) && !ru.is_empty() {
                (*ru).to_string()
            } else {
                (*en).to_string()
            }
        }
        None => key.to_string(),
    }
}

/// Like [`host_text`], substituting `{0}`, `{1}`, ... placeholders with `args`.
pub fn host_format(locale: &str, key: &str, args: &[&str]) -> String {
    let mut out = host_text(locale, key);
    for (i, arg) in args.iter().enumerate() {
        out = out.replace(&format!("{{{i}}}"), arg);
    }
    out
}

/// Localized "N track(s)" used by local playlist subtitles/cards.
pub fn track_count(locale: &str, n: usize) -> String {
    if is_russian(locale) {
        let mod100 = n % 100;
        let mod10 = n % 10;
        let word = if (11..=14).contains(&mod100) {
            "треков"
        } else {
            match mod10 {
                1 => "трек",
                2..=4 => "трека",
                _ => "треков",
            }
        };
        format!("{n} {word}")
    } else if n == 1 {
        "1 track".to_string()
    } else {
        format!("{n} tracks")
    }
}

/// Localized, comma-separated SponsorBlock category summary for the Settings row.
pub fn sponsorblock_categories(locale: &str, categories: &[&str]) -> String {
    categories
        .iter()
        .map(|c| host_text(locale, &format!("sb_{c}")))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_mapping_selects_russian_catalog_and_english_fallback() {
        assert_eq!(bundled_catalog_for_locale("ru-RU"), "ru");
        assert_eq!(bundled_catalog_for_locale("ru"), "ru");
        assert_eq!(bundled_catalog_for_locale("en-US"), "en");
        assert_eq!(bundled_catalog_for_locale("de-DE"), "en");
        assert_eq!(bundled_catalog_for_locale(""), "en");
        assert!(is_russian("ru-RU"));
        assert!(!is_russian("en-US"));
    }

    #[test]
    fn tray_labels_are_localized() {
        let en = tray_menu_labels("en-US");
        assert_eq!(en.quit, "Quit");
        let ru = tray_menu_labels("ru-RU");
        assert_eq!(ru.quit, "Выход");
        assert_eq!(ru.play, "Воспроизвести");
        assert_ne!(ru.previous, en.previous);
        assert_eq!(en.now_playing, "Now playing");
        assert_eq!(ru.now_playing, "Сейчас играет");
        assert_eq!(ru.paused, "Пауза");
    }

    #[test]
    fn host_text_switches_language() {
        assert_eq!(host_text("en-US", "sleep_timer_off"), "Sleep timer off");
        assert_eq!(host_text("ru-RU", "sleep_timer_off"), "Таймер сна отключён");
        // Unknown keys pass through unchanged.
        assert_eq!(host_text("ru-RU", "unknown-key"), "unknown-key");
    }

    #[test]
    fn host_strings_are_complete_and_placeholders_match() {
        let mut seen = std::collections::HashSet::new();
        for (key, en, ru) in HOST_STRINGS {
            assert!(seen.insert(*key), "duplicate host key: {key}");
            assert!(!en.trim().is_empty(), "empty English host string: {key}");
            assert!(!ru.trim().is_empty(), "empty Russian host string: {key}");
            for i in 0..4 {
                let ph = format!("{{{i}}}");
                assert_eq!(
                    en.matches(&ph).count(),
                    ru.matches(&ph).count(),
                    "placeholder {ph} mismatch for {key}"
                );
            }
            // Russian text should actually differ from English except for brand-only strings.
            if !matches!(*key, "youtube_music_account") && en.chars().any(|c| c.is_alphabetic()) {
                assert_ne!(en, ru, "Russian host string is still English: {key}");
            }
        }
        assert_eq!(
            host_format("ru-RU", "suggestions_added", &["5"]),
            "Добавлено подсказанных треков: 5"
        );
        assert_eq!(
            host_format("en-US", "download_progress", &["Song", "42", "1.0", "2.0"]),
            "Downloading: Song — 42% (1.0/2.0 MB)"
        );
    }

    #[test]
    fn track_count_and_sponsorblock_labels_are_localized() {
        assert_eq!(track_count("en-US", 0), "0 tracks");
        assert_eq!(track_count("en-US", 1), "1 track");
        assert_eq!(track_count("en-US", 3), "3 tracks");
        assert_eq!(track_count("ru-RU", 1), "1 трек");
        assert_eq!(track_count("ru-RU", 2), "2 трека");
        assert_eq!(track_count("ru-RU", 5), "5 треков");
        assert_eq!(track_count("ru-RU", 11), "11 треков");
        assert_eq!(track_count("ru-RU", 21), "21 трек");
        assert_eq!(
            sponsorblock_categories("en-US", &["sponsor", "intro"]),
            "Sponsor, Intro animation"
        );
        assert_eq!(
            sponsorblock_categories("ru-RU", &["sponsor", "intro"]),
            "Спонсор, Интро-анимация"
        );
    }

    #[test]
    fn every_slint_tr_msgid_has_non_empty_russian_translation() {
        let (msgids, po) = (slint_tr_msgids(SLINT_SOURCE), parse_po(PO_RU));
        assert!(!msgids.is_empty());
        let mut missing = Vec::new();
        let mut empty = Vec::new();
        let mut placeholder_mismatch = Vec::new();
        for id in &msgids {
            match po.get(id.as_str()) {
                None => missing.push(id.clone()),
                Some(tr) if tr.trim().is_empty() => empty.push(id.clone()),
                Some(tr) => {
                    if tr.matches("{}").count() != id.matches("{}").count() {
                        placeholder_mismatch.push(id.clone());
                    }
                }
            }
        }
        assert!(missing.is_empty(), "msgids missing from ru PO: {missing:?}");
        assert!(
            empty.is_empty(),
            "msgids with empty ru translation: {empty:?}"
        );
        assert!(
            placeholder_mismatch.is_empty(),
            "ru translations with mismatched {{}} placeholders: {placeholder_mismatch:?}"
        );
    }

    #[test]
    fn ru_po_has_no_duplicate_or_malformed_entries() {
        let po = PO_RU;
        let blocks: Vec<&str> = po.split("\n\n").collect();
        let mut seen = std::collections::HashSet::new();
        for block in blocks.iter().skip(1) {
            let id = block
                .lines()
                .find_map(|l| l.strip_prefix("msgid \""))
                .and_then(|l| l.strip_suffix('"'))
                .unwrap_or("");
            assert!(!id.is_empty(), "malformed PO block: {block:?}");
            assert!(seen.insert(id.to_string()), "duplicate msgid in PO: {id}");
            assert!(block.contains("msgstr \""), "missing msgstr for {id}");
        }
    }

    const SLINT_SOURCE: &str = include_str!("../../../crates/ui/ui/app.slint");
    const PO_RU: &str =
        include_str!("../../../crates/ui/ui/translations/ru/LC_MESSAGES/aira-ui.po");

    fn slint_tr_msgids(src: &str) -> Vec<String> {
        let mut ids = Vec::new();
        let mut rest = src;
        while let Some(pos) = rest.find("@tr(") {
            rest = &rest[pos + 4..];
            let mut chars = rest.char_indices().peekable();
            while let Some((_, c)) = chars.peek() {
                if c.is_whitespace() {
                    chars.next();
                } else {
                    break;
                }
            }
            let Some((start, '"')) = chars.next() else {
                continue;
            };
            let mut out = String::new();
            let mut escaped = false;
            let mut end = None;
            for (i, c) in rest[start + 1..].char_indices() {
                if escaped {
                    out.push(match c {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        '"' => '"',
                        '\\' => '\\',
                        other => other,
                    });
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    end = Some(start + 1 + i);
                    break;
                } else {
                    out.push(c);
                }
            }
            if end.is_some() {
                ids.push(out);
            }
        }
        ids.sort();
        ids.dedup();
        ids
    }

    fn parse_po(src: &str) -> std::collections::HashMap<String, String> {
        let mut map = std::collections::HashMap::new();
        for block in src.split("\n\n").skip(1) {
            let mut id = None;
            let mut tr = None;
            for line in block.lines() {
                if let Some(v) = line.strip_prefix("msgid ") {
                    id = Some(po_unescape(v.trim().trim_matches('"')));
                } else if let Some(v) = line.strip_prefix("msgstr ") {
                    tr = Some(po_unescape(v.trim().trim_matches('"')));
                }
            }
            if let (Some(id), Some(tr)) = (id, tr) {
                if !id.is_empty() {
                    map.insert(id, tr);
                }
            }
        }
        map
    }

    fn po_unescape(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => out.push(other),
                    None => {}
                }
            } else {
                out.push(c);
            }
        }
        out
    }
}
