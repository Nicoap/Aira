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
//! The Rust host also renders some strings itself (tray popup labels, sleep timer/status toasts).
//! Those go through the tiny `t()` table below so they follow the same selected language.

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
        }
    } else {
        TrayMenuLabels::default()
    }
}

/// Host-rendered strings that are not part of the Slint component tree.
pub fn host_text(locale: &str, key: &str) -> String {
    if is_russian(locale) {
        match key {
            "sleep_timer_off" => "Таймер сна отключён".into(),
            "sleep_timer_set" => "Таймер сна".into(),
            "sleep_timer_end_of_track" => "Таймер сна: после текущего трека".into(),
            "sleep_timer_finished" => "Таймер сна: воспроизведение приостановлено".into(),
            "background_pick_title" => "Выберите фоновое изображение или GIF".into(),
            "background_load_error" => "Не удалось загрузить фоновое изображение".into(),
            "explicit_skipped" => "Явный контент отключён в настройках".into(),
            "restore_ok" => "Резервная копия восстановлена".into(),
            _ => key.into(),
        }
    } else {
        match key {
            "sleep_timer_off" => "Sleep timer off".into(),
            "sleep_timer_set" => "Sleep timer".into(),
            "sleep_timer_end_of_track" => "Sleep timer: end of current track".into(),
            "sleep_timer_finished" => "Sleep timer: playback paused".into(),
            "background_pick_title" => "Choose a background photo or GIF".into(),
            "background_load_error" => "Could not load the background image".into(),
            "explicit_skipped" => "Explicit content is disabled in Settings".into(),
            "restore_ok" => "Backup restored".into(),
            _ => key.into(),
        }
    }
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
    }

    #[test]
    fn host_text_switches_language() {
        assert_eq!(host_text("en-US", "sleep_timer_off"), "Sleep timer off");
        assert_eq!(host_text("ru-RU", "sleep_timer_off"), "Таймер сна отключён");
        // Unknown keys pass through unchanged.
        assert_eq!(host_text("ru-RU", "unknown-key"), "unknown-key");
    }
}
