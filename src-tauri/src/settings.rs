//! Settings model, defaults and JSON persistence.
//!
//! Settings are stored as a single JSON document in the app config dir so a
//! user can inspect, back up or hand-edit them. Every load is clamped so a
//! corrupt or hand-edited file can never produce out-of-range behaviour.
//!
//! After the simplification Ember only keeps a handful of user options; every
//! other policy is hardcoded. The constants below are the single source of
//! truth for those fixed values.

use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::paths;

// ---------------------------------------------------------------------------
// Always-on policy (hardcoded, no user toggles)
// ---------------------------------------------------------------------------

/// Anti-flap: stay awake this long after the last agent activity.
pub const GRACE_SECS: u64 = 15;
/// How long a session may go silent before it is demoted to idle.
pub const STALE_TIMEOUT_MIN: u64 = 20;
/// Battery floor: releases the hold below this percentage.
pub const STOP_BELOW_PERCENT: u8 = 15;
/// Legacy fixed chime volume constant, 0.0 ..= 1.0.
pub const NOTIFY_VOLUME: f32 = 0.7;
/// Default user-adjustable sound volume, 0.0 ..= 1.0.
pub const DEFAULT_SOUND_VOLUME: f32 = 0.55;

/// Sound presets synthesised in Rust — no audio files ship with Ember.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SoundPreset {
    /// Very soft, low, slow fade — never startling. Default.
    #[default]
    Calm,
    /// Gentle rising and falling tones.
    Smooth,
    /// Light and glassy.
    Crystal,
    /// One quiet tick.
    Minimal,
    /// The original Ember chimes.
    Classic,
    /// Notifications only, no sound.
    Silent,
}

impl SoundPreset {
    pub const ALL: [SoundPreset; 6] = [
        SoundPreset::Calm,
        SoundPreset::Smooth,
        SoundPreset::Crystal,
        SoundPreset::Minimal,
        SoundPreset::Classic,
        SoundPreset::Silent,
    ];

    pub fn id(self) -> &'static str {
        match self {
            SoundPreset::Calm => "calm",
            SoundPreset::Smooth => "smooth",
            SoundPreset::Crystal => "crystal",
            SoundPreset::Minimal => "minimal",
            SoundPreset::Classic => "classic",
            SoundPreset::Silent => "silent",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SoundPreset::Calm => "Calm",
            SoundPreset::Smooth => "Smooth",
            SoundPreset::Crystal => "Crystal",
            SoundPreset::Minimal => "Minimal",
            SoundPreset::Classic => "Classic",
            SoundPreset::Silent => "Silent",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

/// The ten chimes. All are synthesised in Rust; nothing is shipped as audio.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Chime {
    Glass,
    Droplet,
    Bell,
    Marimba,
    Pulse,
    Sparkle,
    LowTone,
    DoubleTap,
    Rise,
    Fall,
}

impl Chime {
    pub const ALL: [Chime; 10] = [
        Chime::Glass,
        Chime::Droplet,
        Chime::Bell,
        Chime::Marimba,
        Chime::Pulse,
        Chime::Sparkle,
        Chime::LowTone,
        Chime::DoubleTap,
        Chime::Rise,
        Chime::Fall,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Chime::Glass => "glass",
            Chime::Droplet => "droplet",
            Chime::Bell => "bell",
            Chime::Marimba => "marimba",
            Chime::Pulse => "pulse",
            Chime::Sparkle => "sparkle",
            Chime::LowTone => "low_tone",
            Chime::DoubleTap => "double_tap",
            Chime::Rise => "rise",
            Chime::Fall => "fall",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Chime::Glass => "Glass",
            Chime::Droplet => "Droplet",
            Chime::Bell => "Bell",
            Chime::Marimba => "Marimba",
            Chime::Pulse => "Pulse",
            Chime::Sparkle => "Sparkle",
            Chime::LowTone => "Low Tone",
            Chime::DoubleTap => "Double Tap",
            Chime::Rise => "Rise",
            Chime::Fall => "Fall",
        }
    }
}

fn default_true() -> bool {
    true
}

/// The battery floor's default source of truth. The field below is a user
/// option, but its default is fixed policy.
fn default_battery_floor_percent() -> u8 {
    STOP_BELOW_PERCENT
}

fn default_sound_volume() -> f32 {
    DEFAULT_SOUND_VOLUME
}

/// Separate switches for Windows toast notifications and synthesized sounds,
/// plus sound preset and volume.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Notifications {
    /// Legacy single mute switch kept for backwards-compatible JSON loading.
    pub mute: bool,
    /// Play synthesized sounds on hold events.
    #[serde(default = "default_true")]
    pub sounds_enabled: bool,
    /// Show Windows toast notifications on hold events.
    #[serde(default = "default_true")]
    pub toasts_enabled: bool,
    /// Active synthesized sound preset (defaults to `Calm`).
    #[serde(default)]
    pub sound_preset: SoundPreset,
    /// Master sound volume (`0.0..=1.0`).
    #[serde(default = "default_sound_volume")]
    pub volume: f32,
}

impl Default for Notifications {
    fn default() -> Self {
        Notifications {
            mute: false,
            sounds_enabled: true,
            toasts_enabled: true,
            sound_preset: SoundPreset::Calm,
            volume: DEFAULT_SOUND_VOLUME,
        }
    }
}

impl Notifications {
    /// True when sounds should actually be synthesized and played.
    pub fn sounds_active(&self) -> bool {
        self.sounds_enabled
            && self.sound_preset != SoundPreset::Silent
            && self.volume > 0.001
    }

    /// True when Windows toast notifications should be shown.
    pub fn toasts_active(&self) -> bool {
        self.toasts_enabled
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct WindowState {
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
    /// False until the user has moved or resized the window once.
    pub placed: bool,
}

impl Default for WindowState {
    fn default() -> Self {
        WindowState {
            x: None,
            y: None,
            width: 1146,
            height: 715,
            maximized: false,
            placed: false,
        }
    }
}

/// The surviving user options. Everything else Ember does is fixed policy.
///
/// `#[serde(default)]` at the container level means an old settings.json (with
/// the removed options) still loads: unknown keys are ignored and missing keys
/// fall back to the default.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Settings {
    // Appearance
    pub theme: Theme,
    // General
    #[serde(default = "default_true")]
    pub launch_at_login: bool,
    // Watching
    /// The Overview master toggle.
    #[serde(default = "default_true")]
    pub watching: bool,
    // Lid
    pub lid_proof: bool,
    /// Require AC power before lid-proof changes the lid-close action. Unplugging
    /// restores the user's lid action while the normal keep-awake hold continues.
    pub require_charger_for_lid: bool,
    // Power
    /// Release the hold below this battery percentage (5..=50). Defaults to
    /// [`STOP_BELOW_PERCENT`].
    #[serde(default = "default_battery_floor_percent")]
    pub battery_floor_percent: u8,
    /// Also hold a `DisplayRequired` power request, keeping the screen on.
    pub keep_display_on: bool,
    // Notifications
    pub notifications: Notifications,
    // Window geometry, remembered between runs (physical pixels).
    pub window: WindowState,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: Theme::System,
            launch_at_login: true,
            watching: true,
            lid_proof: false,
            require_charger_for_lid: false,
            battery_floor_percent: STOP_BELOW_PERCENT,
            keep_display_on: false,
            notifications: Notifications::default(),
            window: WindowState::default(),
        }
    }
}

impl Settings {
    pub fn clamp(&mut self) {
        self.window.width = self.window.width.clamp(760, 10000);
        self.window.height = self.window.height.clamp(520, 10000);
        // The floor is a user knob, so a hand-edited file cannot push it to a
        // value that would either never trip or trip immediately.
        self.battery_floor_percent = self.battery_floor_percent.clamp(5, 50);
        if !self.notifications.volume.is_finite() {
            self.notifications.volume = DEFAULT_SOUND_VOLUME;
        }
        self.notifications.volume = self.notifications.volume.clamp(0.0, 1.0);
        // Keep legacy `mute` mirror consistent for any external reader.
        self.notifications.mute =
            !self.notifications.sounds_enabled && !self.notifications.toasts_enabled;
    }

    pub fn load() -> Settings {
        let path = paths::settings_path();
        let mut settings = match std::fs::read_to_string(&path) {
            Ok(text) => parse_document(&text),
            Err(_) => Settings::default(),
        };
        settings.clamp();
        settings
    }

    pub fn save(&self) -> Result<(), String> {
        let path = paths::settings_path();
        paths::ensure_parent(&path);
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        write_atomic(&path, text.as_bytes())
    }
}

/// Parse a settings document, tolerating a leading byte-order mark: many
/// Windows editors add one, `serde_json` rejects it, and the fallback used to
/// silently reset every preference in the file to its default.
///
/// Also migrates v1.3.0 files that only stored `"notifications": { "mute": true }`
/// without the newer `sounds_enabled` / `toasts_enabled` switches.
fn parse_document(text: &str) -> Settings {
    let clean = text.trim_start_matches('\u{feff}');
    let mut settings: Settings = serde_json::from_str(clean).unwrap_or_default();
    if let Ok(raw) = serde_json::from_str::<serde_json::Value>(clean)
        && let Some(notif) = raw.get("notifications").and_then(|v| v.as_object())
    {
        let has_split =
            notif.contains_key("sounds_enabled") || notif.contains_key("toasts_enabled");
        let legacy_muted = notif.get("mute").and_then(|v| v.as_bool()) == Some(true);
        if !has_split && legacy_muted {
            settings.notifications.sounds_enabled = false;
            settings.notifications.toasts_enabled = false;
        }
    }
    settings
}

/// Write via a temp file + rename so a crash can never truncate settings.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp-ember");
    paths::ensure_parent(path);
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_spec() {
        let s = Settings::default();
        assert_eq!(s.theme, Theme::System);
        assert!(s.launch_at_login);
        assert!(s.watching);
        assert!(!s.lid_proof);
        assert!(!s.require_charger_for_lid);
        assert_eq!(s.battery_floor_percent, 15);
        assert!(!s.keep_display_on);
        assert!(!s.notifications.mute);
    }

    #[test]
    fn policy_constants_match_the_spec() {
        assert_eq!(GRACE_SECS, 15);
        assert_eq!(STALE_TIMEOUT_MIN, 20);
        assert_eq!(STOP_BELOW_PERCENT, 15);
        assert!((NOTIFY_VOLUME - 0.7).abs() < f32::EPSILON);
    }

    #[test]
    fn clamp_bounds() {
        let mut s = Settings::default();
        s.window.width = 10;
        s.window.height = 10;
        s.clamp();
        assert_eq!(s.window.width, 760);
        assert_eq!(s.window.height, 520);

        s.window.width = 99_999;
        s.window.height = 99_999;
        s.clamp();
        assert_eq!(s.window.width, 10_000);
        assert_eq!(s.window.height, 10_000);

        // The battery floor is clamped to the documented 5..=50 range.
        s.battery_floor_percent = 1;
        s.clamp();
        assert_eq!(s.battery_floor_percent, 5);
        s.battery_floor_percent = 200;
        s.clamp();
        assert_eq!(s.battery_floor_percent, 50);
    }

    #[test]
    fn round_trip_json() {
        let s = Settings::default();
        let text = serde_json::to_string(&s).unwrap();
        let back: Settings = serde_json::from_str(&text).unwrap();
        assert_eq!(back.theme, s.theme);
        assert!(!back.notifications.mute);
        assert!(back.watching);
    }

    #[test]
    fn a_byte_order_mark_does_not_reset_settings() {
        // Editors love adding a BOM; serde_json rejects it and the loader's
        // fallback used to silently reset the whole document to defaults.
        let marked = "\u{feff}{\"lid_proof\":true}";
        assert!(parse_document(marked).lid_proof);
        // Garbage still falls back to defaults instead of panicking.
        assert!(!parse_document("not json").lid_proof);
    }

    #[test]
    fn an_old_settings_file_still_loads() {
        // A settings.json from before the simplification: unknown keys are
        // ignored and the missing new keys fall back to their defaults.
        let old = r#"{
            "theme": "dark",
            "material": "mica",
            "launch_at_login": false,
            "always_on_top": true,
            "show_title_status": false,
            "watching": false,
            "agent_watch": { "codex": false },
            "keep_awake_after_sec": 15,
            "stale_timeout_min": 20,
            "lid_proof": true,
            "lid_cap_hours": 6,
            "only_when_plugged": true,
            "stop_below_enabled": true,
            "stop_below_percent": 15,
            "respect_battery_saver": true,
            "display_policy": "let_sleep",
            "turn_off_on_lid_close": false,
            "turn_off_after_enabled": false,
            "turn_off_after_sec": 300,
            "keep_on_for_manual": true,
            "notifications": { "master_mute": true, "volume": 0.5 },
            "window": { "x": null, "y": null, "width": 920, "height": 640, "maximized": false, "placed": false }
        }"#;
        let s: Settings = serde_json::from_str(old).unwrap();
        assert_eq!(s.theme, Theme::Dark);
        assert!(!s.launch_at_login);
        assert!(!s.watching);
        assert!(s.lid_proof);
        // The old `stop_below_percent` key is ignored; the new `battery_floor_percent`
        // falls back to its default. Likewise the new power/lid toggles default off.
        assert_eq!(s.battery_floor_percent, 15);
        assert!(!s.require_charger_for_lid);
        assert!(!s.keep_display_on);
        // The old notifications blob has no `mute`, so it defaults to unmuted
        // with the new Calm preset and preserved volume.
        assert!(!s.notifications.mute);
        assert!(s.notifications.sounds_enabled);
        assert!(s.notifications.toasts_enabled);
        assert_eq!(s.notifications.sound_preset, SoundPreset::Calm);
        assert!((s.notifications.volume - 0.5).abs() < 0.001);

        // A v1.3.0 settings file with `"notifications": { "mute": true }`
        // migrates both switches to off cleanly.
        let v13_muted = r#"{"notifications":{"mute":true}}"#;
        let migrated = parse_document(v13_muted);
        assert!(!migrated.notifications.sounds_enabled);
        assert!(!migrated.notifications.toasts_enabled);
        assert_eq!(migrated.notifications.sound_preset, SoundPreset::Calm);
    }

    #[test]
    fn sound_presets_are_unique_and_default_to_calm() {
        assert_eq!(SoundPreset::default(), SoundPreset::Calm);
        let mut ids: Vec<&str> = SoundPreset::ALL.iter().map(|p| p.id()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 6);
    }

    #[test]
    fn chime_ids_are_unique() {
        let mut ids: Vec<&str> = Chime::ALL.iter().map(|c| c.id()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 10);
    }
}
