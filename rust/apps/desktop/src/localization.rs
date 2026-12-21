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
