//! Remix/effect preset library and composition maths.
//!
//! The old Kotlin client only had a 10-band EQ, manual speed and pitch. This module holds the
//! requested remix preset catalog (speed/pitch + tone/space effects) and the deterministic rules
//! used to combine any number of enabled presets with the manual speed/pitch/EQ controls:
//!
//! * **Speed**: `effective_speed = clamp(manual_speed * product(effect.speed), 0.25, 4.0)`.
//!   It is applied by the host as mpv's `speed` property (`MpvPlayer::set_rate`, whose range is
//!   `0.25..4.0`), while pitch correction keeps the pitch governed by the pitch chain.
//! * **Pitch**: `effective_pitch = clamp(manual_pitch + sum(effect.pitch_semitones), -12, 12)`.
//!   It is applied by the lavfi `asetrate` + `aresample` + `atempo` chain so only pitch shifts.
//! * **Tone/space filters** (EQ tilt, bass shelf, low/high-pass, echo, auto-pan, saturation,
//!   limiter, ...) are emitted by `playback_effects::build_audio_filter` in catalog order, after
//!   the user's manual 10-band EQ and before the DJ-mode fade sweep.
//!
//! Manual controls never get overwritten when an effect is toggled: an effect is an extra layer on
//! top of the manual base, and removing it restores the manual setting exactly. Out-of-range
//! combinations are clamped (never fail), and `clipped_speed` / `clipped_pitch` report that.

/// Manual base speed range shared with the speed stepper/slider (old sheet 0.2x..2.0x).
pub const MIN_BASE_SPEED: f32 = 0.2;
pub const MAX_BASE_SPEED: f32 = 2.0;
/// Effective speed range applied to mpv (`MpvPlayer::set_rate` clamps to the same bounds).
pub const MIN_EFFECTIVE_SPEED: f32 = 0.25;
pub const MAX_EFFECTIVE_SPEED: f32 = 4.0;
/// Effective pitch range (semitones) applied to the asetrate/atempo chain.
pub const MIN_EFFECTIVE_PITCH: f32 = -12.0;
pub const MAX_EFFECTIVE_PITCH: f32 = 12.0;

/// Grouping used by the effects sheet (two horizontally scrollable chip rows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemixGroup {
    /// Slowed / sped-up / nightcore / daycore family (mostly tempo + pitch).
    Speed,
    /// Reverb, 8D/16D, bass, lo-fi, filter/space effects.
    SpaceAndTone,
}

/// One selectable remix preset. `speed` multiplies the manual speed and `pitch_semitones` adds
/// to the manual pitch; tone/space DSP for the same `id` lives in `playback_effects`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RemixEffect {
    pub id: &'static str,
    pub name: &'static str,
    pub ru_name: &'static str,
    pub group: RemixGroup,
    pub speed: f32,
    pub pitch_semitones: f32,
}

/// Canonical catalog order (also the order used for labels, chips and filter chains).
pub const REMIX_EFFECTS: &[RemixEffect] = &[
    // ---- Speed & pitch family ----
    RemixEffect {
        id: "slowed",
        name: "Slowed",
        ru_name: "Slowed · замедленно",
        group: RemixGroup::Speed,
        speed: 0.85,
        pitch_semitones: -2.0,
    },
    RemixEffect {
        id: "super-slowed",
        name: "Super Slowed",
        ru_name: "Super Slowed · сильно замедленно",
        group: RemixGroup::Speed,
        speed: 0.78,
        pitch_semitones: -3.0,
    },
    RemixEffect {
        id: "ultra-slowed",
        name: "Ultra Slowed",
        ru_name: "Ultra Slowed · ультра замедленно",
        group: RemixGroup::Speed,
        speed: 0.68,
        pitch_semitones: -4.0,
    },
    RemixEffect {
        id: "sped-up",
        name: "Sped Up",
        ru_name: "Sped Up · ускоренно",
        group: RemixGroup::Speed,
        speed: 1.25,
        pitch_semitones: 2.0,
    },
    RemixEffect {
        id: "ultra-sped-up",
        name: "Ultra Sped Up",
        ru_name: "Ultra Sped Up · ультра ускоренно",
        group: RemixGroup::Speed,
        speed: 1.5,
        pitch_semitones: 4.0,
    },
    RemixEffect {
        id: "nightcore",
        name: "Nightcore",
        ru_name: "Nightcore · найткор",
        group: RemixGroup::Speed,
        speed: 1.3,
        pitch_semitones: 3.0,
    },
    RemixEffect {
        id: "nightcore-plus",
        name: "Nightcore+",
        ru_name: "Nightcore+ · найткор+",
        group: RemixGroup::Speed,
        speed: 1.5,
        pitch_semitones: 5.0,
    },
    RemixEffect {
        id: "daycore",
        name: "Daycore / Anti-Nightcore",
        ru_name: "Daycore · анти-найткор",
        group: RemixGroup::Speed,
        speed: 0.8,
        pitch_semitones: -3.0,
    },
    RemixEffect {
        id: "daycore-plus",
        name: "Daycore+",
        ru_name: "Daycore+ · анти-найткор+",
        group: RemixGroup::Speed,
        speed: 0.68,
        pitch_semitones: -5.0,
    },
    // ---- Space & tone family ----
    RemixEffect {
        id: "reverb",
        name: "Reverb",
        ru_name: "Reverb · реверберация",
        group: RemixGroup::SpaceAndTone,
        speed: 1.0,
        pitch_semitones: 0.0,
    },
    RemixEffect {
        id: "8d-audio",
        name: "8D Audio",
        ru_name: "8D Audio · 8D-звук",
        group: RemixGroup::SpaceAndTone,
        speed: 1.0,
        pitch_semitones: 0.0,
    },
    RemixEffect {
        id: "16d-audio",
        name: "16D Audio",
        ru_name: "16D Audio · 16D-звук",
        group: RemixGroup::SpaceAndTone,
        speed: 1.0,
        pitch_semitones: 0.0,
    },
    RemixEffect {
        id: "chopped-and-screwed",
        name: "Chopped and Screwed",
        ru_name: "Chopped & Screwed · чопнутый",
        group: RemixGroup::SpaceAndTone,
        speed: 0.72,
        pitch_semitones: -3.0,
    },
    RemixEffect {
        id: "muffled",
        name: "Muffled",
        ru_name: "Muffled · приглушённо",
        group: RemixGroup::SpaceAndTone,
        speed: 1.0,
        pitch_semitones: 0.0,
    },
    RemixEffect {
        id: "vaporwave",
        name: "Vaporwave",
        ru_name: "Vaporwave · вейпорвейв",
        group: RemixGroup::SpaceAndTone,
        speed: 0.8,
        pitch_semitones: -4.0,
    },
    RemixEffect {
        id: "bass-boosted",
        name: "Bass Boosted",
        ru_name: "Bass Boosted · мощные басы",
        group: RemixGroup::SpaceAndTone,
        speed: 1.0,
        pitch_semitones: 0.0,
    },
    RemixEffect {
        id: "earrape",
        name: "Earrape",
        ru_name: "Earrape · перегруз",
        group: RemixGroup::SpaceAndTone,
        speed: 1.0,
        pitch_semitones: 0.0,
    },
    RemixEffect {
        id: "lofi",
        name: "Lo-Fi (Low Fidelity)",
        ru_name: "Lo-Fi · лоу-фай",
        group: RemixGroup::SpaceAndTone,
        speed: 1.0,
        pitch_semitones: 0.0,
    },
    RemixEffect {
        id: "underwater",
        name: "Underwater",
        ru_name: "Underwater · под водой",
        group: RemixGroup::SpaceAndTone,
        speed: 1.0,
        pitch_semitones: 0.0,
    },
    RemixEffect {
        id: "radio",
        name: "Radio",
        ru_name: "Radio · радио",
        group: RemixGroup::SpaceAndTone,
        speed: 1.0,
        pitch_semitones: 0.0,
    },
];

/// Find a catalog effect by its stable persisted ID.
pub fn find(id: &str) -> Option<&'static RemixEffect> {
    REMIX_EFFECTS.iter().find(|effect| effect.id == id)
}

/// Display label for the UI, honoring the Russian locale for the built-in catalog.
pub fn effect_label(effect: &RemixEffect, language: &str) -> &'static str {
    if language.to_ascii_lowercase().starts_with("ru") {
        effect.ru_name
    } else {
        effect.name
    }
}

/// Canonical (catalog-ordered) list of known, deduplicated enabled IDs.
pub fn sanitize_enabled(ids: &[String]) -> Vec<String> {
    REMIX_EFFECTS
        .iter()
        .filter(|effect| ids.iter().any(|id| id == effect.id))
        .map(|effect| effect.id.to_string())
        .collect()
}

/// Toggle one effect ID in a persisted list. Returns `false` for unknown IDs (list unchanged).
/// The list is kept in canonical catalog order so filter chains are deterministic.
pub fn toggle_effect(ids: &mut Vec<String>, id: &str) -> bool {
    if find(id).is_none() {
        return false;
    }
    if let Some(pos) = ids.iter().position(|existing| existing == id) {
        ids.remove(pos);
    } else {
        ids.push(id.to_string());
    }
    *ids = sanitize_enabled(ids);
    true
}

/// Combined manual + effect speed/pitch state.
#[derive(Clone, Debug, PartialEq)]
pub struct RemixComposition {
    /// Manual base speed clamped to `MIN_BASE_SPEED..MAX_BASE_SPEED`.
    pub base_speed: f32,
    /// Manual base pitch clamped to `-12..12`.
    pub base_pitch: i32,
    /// Product of active effect speed multipliers.
    pub effect_speed: f32,
    /// Sum of active effect pitch offsets (semitones).
    pub effect_pitch: f32,
    /// Final speed sent to mpv (`set_rate`).
    pub effective_speed: f32,
    /// Final pitch (semitones) sent to the asetrate/atempo chain.
    pub effective_pitch: f32,
    /// Active effect IDs in canonical catalog order.
    pub active_ids: Vec<&'static str>,
    /// `active_ids.len()`.
    pub active_count: usize,
    /// `true` when the raw combined speed was clamped to the mpv range.
    pub clipped_speed: bool,
    /// `true` when the raw combined pitch was clamped to `-12..12` semitones.
    pub clipped_pitch: bool,
}

/// Compose manual speed/pitch with any number of enabled remix effect IDs.
pub fn compose(base_speed: f32, base_pitch: i32, enabled_ids: &[String]) -> RemixComposition {
    let base_speed = if base_speed.is_finite() {
        base_speed.clamp(MIN_BASE_SPEED, MAX_BASE_SPEED)
    } else {
        1.0
    };
    let base_pitch = base_pitch.clamp(-12, 12);
    let mut effect_speed = 1.0f32;
    let mut effect_pitch = 0.0f32;
    let mut active_ids: Vec<&'static str> = Vec::new();
    for effect in REMIX_EFFECTS {
        if enabled_ids.iter().any(|id| id == effect.id) {
            effect_speed *= effect.speed;
            effect_pitch += effect.pitch_semitones;
            active_ids.push(effect.id);
        }
    }
    let raw_speed = base_speed * effect_speed;
    let raw_pitch = base_pitch as f32 + effect_pitch;
    let effective_speed = raw_speed.clamp(MIN_EFFECTIVE_SPEED, MAX_EFFECTIVE_SPEED);
    let effective_pitch = raw_pitch.clamp(MIN_EFFECTIVE_PITCH, MAX_EFFECTIVE_PITCH);
    RemixComposition {
        base_speed,
        base_pitch,
        effect_speed,
        effect_pitch,
        effective_speed,
        effective_pitch,
        active_count: active_ids.len(),
        active_ids,
        clipped_speed: (raw_speed - effective_speed).abs() > 1e-4,
        clipped_pitch: (raw_pitch - effective_pitch).abs() > 1e-4,
    }
}

/// UI label for the applied combined speed (`x0.85`, `x1.00`).
pub fn effective_speed_label(speed: f32) -> String {
    let speed = if speed.is_finite() {
        speed.clamp(MIN_EFFECTIVE_SPEED, MAX_EFFECTIVE_SPEED)
    } else {
        1.0
    };
    format!("x{speed:.2}")
}

/// UI label for the applied combined pitch (`0.0`, `+3.0`, `-2.5`).
pub fn effective_pitch_label(pitch: f32) -> String {
    let rounded = if pitch.is_finite() {
        (pitch * 10.0).round() / 10.0
    } else {
        0.0
    };
    if rounded.abs() < 0.05 {
        "0.0".to_string()
    } else {
        format!("{rounded:+.1}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn catalog_covers_requested_modes_with_unique_ids() {
        let mut seen_ids = std::collections::HashSet::new();
        let mut seen_names = std::collections::HashSet::new();
        for effect in REMIX_EFFECTS {
            assert!(seen_ids.insert(effect.id), "duplicate id {}", effect.id);
            assert!(
                seen_names.insert(effect.name),
                "duplicate name {}",
                effect.name
            );
            assert!(effect.speed > 0.0 && effect.speed.is_finite());
            assert!(effect.pitch_semitones.is_finite());
            assert!(!effect.ru_name.is_empty());
        }
        for required in [
            "slowed",
            "super-slowed",
            "ultra-slowed",
            "sped-up",
            "ultra-sped-up",
            "nightcore",
            "nightcore-plus",
            "daycore",
            "daycore-plus",
            "reverb",
            "8d-audio",
            "16d-audio",
            "chopped-and-screwed",
            "muffled",
            "vaporwave",
            "bass-boosted",
            "earrape",
            "lofi",
            "underwater",
            "radio",
        ] {
            assert!(find(required).is_some(), "missing preset {required}");
        }
        assert_eq!(REMIX_EFFECTS.len(), 20);
        let speed = REMIX_EFFECTS
            .iter()
            .filter(|e| e.group == RemixGroup::Speed)
            .count();
        let tone = REMIX_EFFECTS
            .iter()
            .filter(|e| e.group == RemixGroup::SpaceAndTone)
            .count();
        assert_eq!((speed, tone), (9, 11));
    }

    #[test]
    fn neutral_and_invalid_manual_values_compose_to_identity() {
        let c = compose(1.0, 0, &[]);
        assert_eq!(c.effective_speed, 1.0);
        assert_eq!(c.effective_pitch, 0.0);
        assert_eq!(c.active_count, 0);
        assert!(!c.clipped_speed && !c.clipped_pitch);

        let c = compose(f32::NAN, 0, &ids(&["unknown", ""]));
        assert_eq!(c.base_speed, 1.0);
        assert_eq!(c.effective_speed, 1.0);
        assert_eq!(c.active_count, 0);
        assert!(c.active_ids.is_empty());
    }

    #[test]
    fn effects_multiply_speed_and_add_pitch_on_top_of_manual_base() {
        let c = compose(1.0, 0, &ids(&["slowed", "reverb"]));
        assert_eq!(c.active_ids, vec!["slowed", "reverb"]);
        assert_eq!(c.active_count, 2);
        assert!((c.effective_speed - 0.85).abs() < 1e-6);
        assert!((c.effective_pitch - (-2.0)).abs() < 1e-6);

        // Manual base is preserved and composes multiplicatively / additively.
        let c = compose(1.2, 3, &ids(&["nightcore", "8d-audio"]));
        assert_eq!(c.base_speed, 1.2);
        assert_eq!(c.base_pitch, 3);
        assert!((c.effective_speed - 1.2 * 1.3).abs() < 1e-5);
        assert!((c.effective_pitch - 6.0).abs() < 1e-6);

        // Combining slowed + sped up nearly cancels tempo and pitch.
        let c = compose(1.0, 0, &ids(&["slowed", "sped-up"]));
        assert!((c.effective_speed - 1.0625).abs() < 1e-5);
        assert!(c.effective_pitch.abs() < 1e-6);

        // Duplicates and unknown IDs do not double-apply.
        let c = compose(1.0, 0, &ids(&["ultra-slowed", "ultra-slowed", "nope"]));
        assert_eq!(c.active_count, 1);
        assert!((c.effective_speed - 0.68).abs() < 1e-6);
        assert!((c.effective_pitch - (-4.0)).abs() < 1e-6);
    }

    #[test]
    fn combined_speed_and_pitch_clamp_to_safe_ranges() {
        // 2.0 * 1.5 * 1.5 = 4.5 -> clamped to mpv max 4.0.
        let c = compose(2.0, 0, &ids(&["nightcore-plus", "ultra-sped-up"]));
        assert_eq!(c.effective_speed, MAX_EFFECTIVE_SPEED);
        assert!(c.clipped_speed);
        assert!((c.effect_speed - 2.25).abs() < 1e-5);

        // 0.2 * 0.85 * 0.68 * 0.68 = 0.0786 -> clamped to mpv min 0.25.
        let c = compose(0.2, 0, &ids(&["slowed", "ultra-slowed", "daycore-plus"]));
        assert_eq!(c.effective_speed, MIN_EFFECTIVE_SPEED);
        assert!(c.clipped_speed);

        // Pitch: 12 + 5 + 3 = 20 -> clamped to +12; -12 - 3 - 5 - 4 = -24 -> clamped to -12.
        let up = compose(1.0, 12, &ids(&["nightcore-plus", "nightcore"]));
        assert_eq!(up.effective_pitch, MAX_EFFECTIVE_PITCH);
        assert!(up.clipped_pitch);
        let down = compose(1.0, -12, &ids(&["daycore", "daycore-plus", "ultra-slowed"]));
        assert_eq!(down.effective_pitch, MIN_EFFECTIVE_PITCH);
        assert!(down.clipped_pitch);

        // Base settings themselves are clamped too.
        let c = compose(9.0, 40, &[]);
        assert_eq!(c.base_speed, MAX_BASE_SPEED);
        assert_eq!(c.base_pitch, 12);
        assert_eq!(c.effective_speed, MAX_BASE_SPEED);
        assert_eq!(c.effective_pitch, 12.0);
    }

    #[test]
    fn toggle_and_sanitize_keep_canonical_order_and_ignore_unknown() {
        let mut enabled = Vec::new();
        assert!(toggle_effect(&mut enabled, "reverb"));
        assert!(toggle_effect(&mut enabled, "slowed"));
        assert_eq!(enabled, ids(&["slowed", "reverb"]));
        assert!(toggle_effect(&mut enabled, "slowed"));
        assert_eq!(enabled, ids(&["reverb"]));
        assert!(!toggle_effect(&mut enabled, "made-up"));
        assert_eq!(enabled, ids(&["reverb"]));
        assert_eq!(
            sanitize_enabled(&ids(&["radio", "bogus", "radio", "8d-audio"])),
            ids(&["8d-audio", "radio"])
        );
    }

    #[test]
    fn labels_and_localized_names_are_stable() {
        assert_eq!(effective_speed_label(0.85), "x0.85");
        assert_eq!(effective_speed_label(1.0), "x1.00");
        assert_eq!(effective_speed_label(f32::NAN), "x1.00");
        assert_eq!(effective_speed_label(99.0), "x4.00");
        assert_eq!(effective_pitch_label(0.0), "0.0");
        assert_eq!(effective_pitch_label(-0.01), "0.0");
        assert_eq!(effective_pitch_label(3.0), "+3.0");
        assert_eq!(effective_pitch_label(-2.5), "-2.5");
        assert_eq!(effective_pitch_label(f32::NAN), "0.0");

        let slowed = find("slowed").unwrap();
        assert_eq!(effect_label(slowed, "en-US"), "Slowed");
        assert_eq!(effect_label(slowed, "ru-RU"), "Slowed · замедленно");
        let radio = find("radio").unwrap();
        assert_eq!(effect_label(radio, "ru"), "Radio · радио");
        assert_eq!(effect_label(radio, "de-DE"), "Radio");
    }
}
