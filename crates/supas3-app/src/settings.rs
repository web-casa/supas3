// SPDX-License-Identifier: AGPL-3.0-or-later
//! Interface preferences that persist between runs.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

const FILE_NAME: &str = "interface.json";

/// Default and minimum logical window dimensions (in pixels).
pub const DEFAULT_WINDOW_WIDTH: u32 = 1200;
pub const DEFAULT_WINDOW_HEIGHT: u32 = 760;
pub const MIN_WINDOW_WIDTH: u32 = 900;
pub const MIN_WINDOW_HEIGHT: u32 = 540;
const MAX_WINDOW_WIDTH: u32 = 7680;
const MAX_WINDOW_HEIGHT: u32 = 4320;

/// Saved main-window size and maximized state. Normal dimensions are kept
/// separately from `maximized` so restoring from a maximized session still
/// remembers the normal window size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowPlacement {
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

impl Default for WindowPlacement {
    fn default() -> Self {
        Self {
            width: DEFAULT_WINDOW_WIDTH,
            height: DEFAULT_WINDOW_HEIGHT,
            maximized: false,
        }
    }
}

impl WindowPlacement {
    /// Replaces out-of-range hand-edited dimensions with defaults, keeping
    /// dimensions within reasonable bounds.
    pub fn sanitized(self) -> Self {
        let width = if self.width == 0 || self.width > MAX_WINDOW_WIDTH {
            DEFAULT_WINDOW_WIDTH
        } else {
            self.width.max(MIN_WINDOW_WIDTH)
        };
        let height = if self.height == 0 || self.height > MAX_WINDOW_HEIGHT {
            DEFAULT_WINDOW_HEIGHT
        } else {
            self.height.max(MIN_WINDOW_HEIGHT)
        };
        Self {
            width,
            height,
            maximized: self.maximized,
        }
    }

    /// Deducts native titlebar and window-frame margins on platforms where
    /// GPUI's `WindowBounds` specifies client-area dimensions (`Windows`),
    /// keeping `calculate_window_rect` from pushing the titlebar above `y = 0`
    /// or the bottom edge into the taskbar on compact or high-DPI displays.
    pub fn usable_display_area(raw: (f32, f32), reserve_win32_frame: bool) -> (f32, f32) {
        if !reserve_win32_frame {
            return raw;
        }
        let (w, h) = raw;
        let usable_w = if w.is_finite() && w > 0.0 {
            (w - 24.0).max(320.0).min(w)
        } else {
            w
        };
        let usable_h = if h.is_finite() && h > 0.0 {
            (h - 48.0).max(240.0).min(h)
        } else {
            h
        };
        (usable_w, usable_h)
    }

    /// Computes the window size to restore against the active display's visible
    /// bounds. Display bounds take precedence over the `900×540` minimum on
    /// small or high-DPI screens so the window never opens off-screen.
    pub fn resolved_size(self, available: Option<(f32, f32)>) -> (f32, f32) {
        let safe = self.sanitized();
        let mut width = safe.width as f32;
        let mut height = safe.height as f32;
        if let Some((avail_w, avail_h)) = available {
            if avail_w.is_finite() && avail_w > 0.0 {
                width = width.min(avail_w);
            }
            if avail_h.is_finite() && avail_h > 0.0 {
                height = height.min(avail_h);
            }
        }
        (width, height)
    }

    /// Minimum window size clamped to the display's visible bounds so tiny
    /// displays can still resize or fit the window.
    pub fn resolved_min_size(available: Option<(f32, f32)>) -> (f32, f32) {
        let mut width = MIN_WINDOW_WIDTH as f32;
        let mut height = MIN_WINDOW_HEIGHT as f32;
        if let Some((avail_w, avail_h)) = available {
            if avail_w.is_finite() && avail_w > 0.0 {
                width = width.min(avail_w);
            }
            if avail_h.is_finite() && avail_h > 0.0 {
                height = height.min(avail_h);
            }
        }
        (width, height)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    /// Follow the system language.
    #[default]
    System,
    English,
    SimplifiedChinese,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    /// Follow the system's light or dark setting.
    System,
    Light,
    /// Graphite dark theme with orange primary accents.
    #[default]
    Dark,
}

/// Preferences saved in the configuration directory. Unknown or missing
/// values fall back to their defaults (system language, Graphite Dark
/// appearance).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub language: Language,
    pub appearance: Appearance,
    /// The sidebar shows only icons.
    pub sidebar_collapsed: bool,
    /// The details panel is shown beside the panes.
    pub details_open: bool,
    /// A value of the wrong type here resets only these limits, not every
    /// preference.
    #[serde(deserialize_with = "transfers_or_default")]
    pub transfers: TransferSettings,
    /// A malformed window block resets only window placement, not preferences.
    #[serde(deserialize_with = "window_or_default")]
    pub window: WindowPlacement,
    /// Saved logical pixel height of the expanded bottom transfer panel.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "task_panel_height_or_none"
    )]
    pub task_panel_height: Option<u32>,
}

/// Allowed range for a persisted expanded transfer panel height (in logical px).
const TASK_PANEL_HEIGHT_RANGE: std::ops::RangeInclusive<u32> = 80..=2000;

fn task_panel_height_or_none<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u32>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| TASK_PANEL_HEIGHT_RANGE.contains(v)))
}

fn transfers_or_default<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<TransferSettings, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

fn window_or_default<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<WindowPlacement, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

/// How many transfers run at once, as the backend allows.
pub const CONCURRENCY: std::ops::RangeInclusive<u32> = 1..=20;
/// A limit of one transfer's speed in KiB/s, as the backend allows.
pub const BANDWIDTH_KIB: std::ops::RangeInclusive<u64> = 64..=1_048_576;

/// Limits applied to transfers queued from now on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TransferSettings {
    /// Transfers running at once.
    pub concurrency: u32,
    /// Speed of each transfer in KiB/s; 0 is unlimited.
    pub bandwidth_kib: u64,
    /// Optional custom directory for staging large temporary files (cross-connection
    /// fallback, URL imports, sync snapshots). `None` uses the system temp dir.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staging_dir: Option<String>,
}

impl Default for TransferSettings {
    fn default() -> Self {
        Self {
            concurrency: 5,
            bandwidth_kib: 0,
            staging_dir: None,
        }
    }
}

/// Why a transfer setting was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferProblem {
    Concurrency,
    Bandwidth,
}

impl TransferProblem {
    pub fn message_key(self) -> &'static str {
        match self {
            Self::Concurrency => "transfers.concurrency_invalid",
            Self::Bandwidth => "transfers.bandwidth_invalid",
        }
    }
}

impl TransferSettings {
    /// The settings with values the backend would refuse replaced by the
    /// defaults, for a file edited by hand.
    pub fn sanitized(self) -> Self {
        let default = Self::default();
        let staging_dir = self
            .staging_dir
            .map(|dir| dir.trim().to_string())
            .filter(|dir| !dir.is_empty());
        Self {
            concurrency: if CONCURRENCY.contains(&self.concurrency) {
                self.concurrency
            } else {
                default.concurrency
            },
            bandwidth_kib: if self.bandwidth_kib == 0 || BANDWIDTH_KIB.contains(&self.bandwidth_kib)
            {
                self.bandwidth_kib
            } else {
                default.bandwidth_kib
            },
            staging_dir,
        }
    }

    /// The speed limit in bytes per second, as the backend takes it.
    pub fn bandwidth_bytes(&self) -> u64 {
        self.bandwidth_kib * 1024
    }

    /// Configured staging directory as a `PathBuf`, or `None` for the system
    /// default temporary directory.
    pub fn staging_path(&self) -> Option<PathBuf> {
        self.staging_dir
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
    }

    /// Reads what the user typed: a whole number of transfers, and a speed
    /// in MiB/s that may have decimals, empty for unlimited.
    #[cfg(test)]
    pub fn parse(concurrency: &str, bandwidth_mib: &str) -> Result<Self, TransferProblem> {
        Self::parse_with_staging(concurrency, bandwidth_mib, "")
    }

    /// Reads concurrency, bandwidth (MiB/s), and optional staging directory path.
    pub fn parse_with_staging(
        concurrency: &str,
        bandwidth_mib: &str,
        staging_dir: &str,
    ) -> Result<Self, TransferProblem> {
        let concurrency = concurrency
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|value| CONCURRENCY.contains(value))
            .ok_or(TransferProblem::Concurrency)?;
        // A decimal comma is read as a point.
        let bandwidth = bandwidth_mib.trim().replace(',', ".");
        let bandwidth_kib = if bandwidth.is_empty() {
            0
        } else {
            bandwidth
                .parse::<f64>()
                .ok()
                .filter(|mib| mib.is_finite() && *mib > 0.0)
                .map(|mib| (mib * 1024.0).round() as u64)
                .filter(|kib| BANDWIDTH_KIB.contains(kib))
                .ok_or(TransferProblem::Bandwidth)?
        };
        let staging_dir = {
            let trimmed = staging_dir.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        Ok(Self {
            concurrency,
            bandwidth_kib,
            staging_dir,
        })
    }

    /// The speed limit as typed in MiB/s: empty for unlimited, otherwise
    /// without trailing zeros.
    pub fn bandwidth_text(&self) -> String {
        if self.bandwidth_kib == 0 {
            return String::new();
        }
        let text = format!("{:.4}", self.bandwidth_kib as f64 / 1024.0);
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

impl Settings {
    fn path(config_dir: &Path) -> PathBuf {
        config_dir.join(FILE_NAME)
    }

    /// Reads saved preferences. A missing or unreadable file means defaults:
    /// preferences are a convenience and must never stop the app from opening.
    pub fn load(config_dir: &Path) -> Self {
        std::fs::read_to_string(Self::path(config_dir))
            .ok()
            .and_then(|text| serde_json::from_str::<Self>(&text).ok())
            .map(|settings| Self {
                transfers: settings.transfers.sanitized(),
                window: settings.window.sanitized(),
                task_panel_height: settings
                    .task_panel_height
                    .filter(|h| TASK_PANEL_HEIGHT_RANGE.contains(h)),
                ..settings
            })
            .unwrap_or_default()
    }

    /// Allocates a strictly increasing sequence number for ordered background
    /// writes so an older debounced resize snapshot can never overwrite newer
    /// preference changes.
    pub fn next_save_seq() -> u64 {
        static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);
        NEXT_SEQ.fetch_add(1, Ordering::AcqRel)
    }

    /// Saves `self` only if no newer sequence number has already been written
    /// to `config_dir`. Returns `Ok(true)` if written, `Ok(false)` if skipped
    /// as stale.
    pub fn save_ordered(&self, config_dir: &Path, seq: u64) -> std::io::Result<bool> {
        static SAVE_LOCK: OnceLock<Mutex<HashMap<PathBuf, u64>>> = OnceLock::new();
        let lock = SAVE_LOCK.get_or_init(|| Mutex::new(HashMap::new()));
        let mut last_written = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = config_dir.to_path_buf();
        if last_written.get(&key).is_some_and(|&prev| seq < prev) {
            return Ok(false);
        }
        std::fs::create_dir_all(config_dir)?;
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        // Write beside the file and rename over it, so an interrupted write
        // cannot leave a half-written file that silently resets preferences.
        let path = Self::path(config_dir);
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, text)?;
        std::fs::rename(&temporary, &path)?;
        last_written.insert(key, seq);
        Ok(true)
    }

    #[cfg(test)]
    pub fn save(&self, config_dir: &Path) -> std::io::Result<()> {
        self.save_ordered(config_dir, Self::next_save_seq())
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Appearance, Language, Settings, TransferProblem, TransferSettings, WindowPlacement,
    };

    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("supas3-settings-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn saved_preferences_are_read_back() {
        let dir = test_dir("roundtrip");
        let settings = Settings {
            language: Language::SimplifiedChinese,
            appearance: Appearance::Dark,
            sidebar_collapsed: true,
            details_open: true,
            transfers: TransferSettings {
                concurrency: 3,
                bandwidth_kib: 2048,
                staging_dir: Some("/tmp/supas3-stage".into()),
            },
            window: WindowPlacement {
                width: 1440,
                height: 900,
                maximized: true,
            },
            task_panel_height: Some(260),
        };
        settings.save(&dir).unwrap();
        assert_eq!(Settings::load(&dir), settings);
        // Saving again replaces the file and leaves no temporary behind.
        Settings::default().save(&dir).unwrap();
        assert_eq!(Settings::load(&dir), Settings::default());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_damaged_or_partial_files_fall_back_to_the_system() {
        let dir = test_dir("fallback");
        assert_eq!(Settings::load(&dir), Settings::default());

        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("interface.json"), "{not json").unwrap();
        assert_eq!(Settings::load(&dir), Settings::default());

        std::fs::write(dir.join("interface.json"), r#"{"language":"english"}"#).unwrap();
        assert_eq!(
            Settings::load(&dir),
            Settings {
                language: Language::English,
                ..Settings::default()
            }
        );

        std::fs::write(dir.join("interface.json"), r#"{"language":"klingon"}"#).unwrap();
        assert_eq!(Settings::load(&dir), Settings::default());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn transfer_limits_are_read_as_typed() {
        let parsed = TransferSettings::parse(" 8 ", "").unwrap();
        assert_eq!(parsed.concurrency, 8);
        assert_eq!(parsed.bandwidth_bytes(), 0);
        let parsed = TransferSettings::parse("1", "2.5").unwrap();
        assert_eq!(parsed.bandwidth_kib, 2560);
        assert_eq!(parsed.bandwidth_bytes(), 2560 * 1024);
        assert_eq!(parsed.bandwidth_text(), "2.5");
        assert_eq!(
            TransferSettings::parse("20", "1024")
                .unwrap()
                .bandwidth_text(),
            "1024"
        );
        assert_eq!(
            TransferSettings::parse("1", "0.0625")
                .unwrap()
                .bandwidth_kib,
            64
        );
        assert_eq!(
            TransferSettings::parse("1", "2,5").unwrap().bandwidth_kib,
            2560
        );

        for concurrency in ["0", "21", "-1", "two", ""] {
            assert_eq!(
                TransferSettings::parse(concurrency, ""),
                Err(TransferProblem::Concurrency)
            );
        }
        for bandwidth in ["0", "0.05", "1025", "-3", "fast", "NaN", "inf"] {
            assert_eq!(
                TransferSettings::parse("5", bandwidth),
                Err(TransferProblem::Bandwidth)
            );
        }
    }

    #[test]
    fn hand_edited_transfer_limits_out_of_range_fall_back() {
        let dir = test_dir("transfers");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("interface.json"),
            r#"{"language":"english","transfers":{"concurrency":99,"bandwidth_kib":1}}"#,
        )
        .unwrap();
        let settings = Settings::load(&dir);
        assert_eq!(settings.language, Language::English);
        assert_eq!(settings.transfers, TransferSettings::default());

        // A value of the wrong type costs only the transfer limits.
        std::fs::write(
            dir.join("interface.json"),
            r#"{"language":"english","transfers":{"concurrency":"5"}}"#,
        )
        .unwrap();
        let settings = Settings::load(&dir);
        assert_eq!(settings.language, Language::English);
        assert_eq!(settings.transfers, TransferSettings::default());

        std::fs::write(
            dir.join("interface.json"),
            r#"{"transfers":{"concurrency":2}}"#,
        )
        .unwrap();
        assert_eq!(
            Settings::load(&dir).transfers,
            TransferSettings {
                concurrency: 2,
                bandwidth_kib: 0,
                staging_dir: None,
            }
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn malformed_window_block_resets_only_window_and_clamps_to_small_displays() {
        let dir = test_dir("window-fallback");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("interface.json"),
            r#"{"language":"english","window":{"width":"bad","height":-1}}"#,
        )
        .unwrap();
        let loaded = Settings::load(&dir);
        assert_eq!(loaded.language, Language::English);
        assert_eq!(loaded.window, WindowPlacement::default());

        // Small display visible bounds take precedence over the 900x540 minimum.
        let large = WindowPlacement {
            width: 1920,
            height: 1080,
            maximized: false,
        };
        assert_eq!(large.resolved_size(Some((800.0, 500.0))), (800.0, 500.0));
        assert_eq!(
            WindowPlacement::resolved_min_size(Some((800.0, 500.0))),
            (800.0, 500.0)
        );
        assert_eq!(
            large.resolved_size(Some((2560.0, 1440.0))),
            (1920.0, 1080.0)
        );

        // Windows client-area frame allowance keeps both initial size and
        // minimum size inside compact (1280x800 -> 1280x752 work area) and
        // high-DPI (1920x1080 @ 175% -> 1097x569 work area) screens.
        let win_wxga = WindowPlacement::usable_display_area((1280.0, 752.0), true);
        assert_eq!(win_wxga, (1256.0, 704.0));
        assert_eq!(
            WindowPlacement::default().resolved_size(Some(win_wxga)),
            (1200.0, 704.0)
        );
        let win_hidpi = WindowPlacement::usable_display_area((1097.0, 569.0), true);
        assert_eq!(win_hidpi, (1073.0, 521.0));
        assert_eq!(
            WindowPlacement::default().resolved_size(Some(win_hidpi)),
            (1073.0, 521.0)
        );
        assert_eq!(
            WindowPlacement::resolved_min_size(Some(win_hidpi)),
            (900.0, 521.0)
        );
        assert_eq!(
            WindowPlacement::usable_display_area((1280.0, 752.0), false),
            (1280.0, 752.0)
        );

        // Ordered writer skips stale sequence numbers so an old debounced write
        // cannot overwrite newer preferences.
        let old_seq = Settings::next_save_seq();
        let new_seq = Settings::next_save_seq();
        let newer = Settings {
            language: Language::SimplifiedChinese,
            ..Settings::default()
        };
        let older = Settings {
            language: Language::English,
            ..Settings::default()
        };
        assert!(newer.save_ordered(&dir, new_seq).unwrap());
        assert!(!older.save_ordered(&dir, old_seq).unwrap());
        assert_eq!(Settings::load(&dir).language, Language::SimplifiedChinese);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn task_panel_height_persists_and_sanitizes_malformed_values() {
        let dir = test_dir("task-panel-height");
        let saved = Settings {
            task_panel_height: Some(312),
            ..Settings::default()
        };
        saved.save(&dir).unwrap();
        assert_eq!(Settings::load(&dir).task_panel_height, Some(312));

        // Malformed type resets only task_panel_height, keeping other fields.
        std::fs::write(
            dir.join("interface.json"),
            r#"{"appearance":"dark","task_panel_height":"tall"}"#,
        )
        .unwrap();
        let loaded = Settings::load(&dir);
        assert_eq!(loaded.appearance, Appearance::Dark);
        assert_eq!(loaded.task_panel_height, None);

        // Out-of-range values sanitize to None.
        std::fs::write(
            dir.join("interface.json"),
            r#"{"appearance":"light","task_panel_height":99999}"#,
        )
        .unwrap();
        let loaded = Settings::load(&dir);
        assert_eq!(loaded.appearance, Appearance::Light);
        assert_eq!(loaded.task_panel_height, None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
