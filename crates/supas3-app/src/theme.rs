// SPDX-License-Identifier: AGPL-3.0-or-later
//! Centralized product theme definitions for supaS3.
//!
//! All product hex colors live here and flow into `gpui_kit::component::Theme`
//! so every view and `gpui-kit` widget reads semantic `cx.theme()` tokens
//! instead of hardcoding colors inline.

use crate::settings::Appearance;
use gpui_kit::component::{Theme, ThemeConfig, ThemeMode, ThemeSet};
use gpui_kit::{App, Window};
use std::rc::Rc;

/// Dual-mode product palette pairing calm Graphite Dark (`#101217` + `#F97316`)
/// and Spruce Light (`#FFFFFF` + `#EA580C`) with restrained Orange accents.
const PRODUCT_THEMES_JSON: &str = r##"{
  "themes": [
    {
      "is_default": false,
      "name": "supaS3 Spruce Light",
      "mode": "light",
      "radius": 6,
      "radius.lg": 10,
      "shadow": true,
      "colors": {
        "background": "#FFFFFF",
        "foreground": "#111827",
        "border": "#E5E7EB",
        "input.border": "#D1D5DB",
        "muted.background": "#F3F5F8",
        "muted.foreground": "#6B7280",
        "secondary.background": "#F3F5F8",
        "secondary.hover.background": "#E8ECF1",
        "secondary.active.background": "#DCE2EA",
        "secondary.foreground": "#111827",
        "accent.background": "#F3F5F8",
        "accent.foreground": "#111827",
        "primary.background": "#EA580C",
        "primary.hover.background": "#C2410C",
        "primary.active.background": "#9A3412",
        "primary.foreground": "#FFFFFF",
        "button.background": "#FFFFFF",
        "button.hover.background": "#F3F5F8",
        "button.active.background": "#E5E7EB",
        "button.foreground": "#1F2937",
        "popover.background": "#FFFFFF",
        "popover.foreground": "#111827",
        "sidebar.background": "#F6F7FA",
        "sidebar.foreground": "#1F2937",
        "sidebar.accent.background": "#EAECF1",
        "sidebar.accent.foreground": "#111827",
        "sidebar.border": "#E5E7EB",
        "sidebar.primary.background": "#EA580C",
        "sidebar.primary.foreground": "#FFFFFF",
        "list.background": "#FFFFFF",
        "list.hover.background": "#F8FAFC",
        "list.active.background": "#EA580C18",
        "list.active.border": "#EA580C70",
        "list.even.background": "#F9FAFB",
        "list.head.background": "#F8F9FB",
        "list.highlight.foreground": "#C2410C",
        "table.background": "#FFFFFF",
        "table.hover.background": "#F4F6F9",
        "table.active.background": "#EA580C18",
        "table.active.border": "#EA580C70",
        "table.even.background": "#FFFFFF",
        "table.head.background": "#F8F9FB",
        "table.head.foreground": "#6B7280",
        "table.foot.background": "#F8F9FB",
        "table.foot.foreground": "#6B7280",
        "table.row.border": "#EEF1F5",
        "tab_bar.background": "#F6F7FA",
        "tab_bar.segmented.background": "#ECEFF4",
        "tab.background": "#00000000",
        "tab.foreground": "#6B7280",
        "tab.active.background": "#FFFFFF",
        "tab.active.foreground": "#111827",
        "progress.bar.background": "#EA580C",
        "slider.background": "#EA580C",
        "slider.thumb.background": "#EA580C",
        "switch.background": "#CBD5E1",
        "switch.thumb.background": "#FFFFFF",
        "caret": "#EA580C",
        "link": "#EA580C",
        "ring": "#EA580C99",
        "drag.border": "#EA580C",
        "drop_target.background": "#EA580C1A",
        "selection.background": "#EA580C2E",
        "scrollbar.background": "#00000000",
        "scrollbar.thumb.background": "#CBD5E1C8",
        "scrollbar.thumb.hover.background": "#94A3B8",
        "title_bar.background": "#F6F7FA",
        "title_bar.border": "#E5E7EB",
        "status_bar.background": "#F6F7FA",
        "status_bar.border": "#E5E7EB",
        "overlay": "#0F172A33",
        "window.border": "#E5E7EB",
        "success.background": "#16A34A",
        "success.foreground": "#FFFFFF",
        "warning.background": "#D97706",
        "warning.foreground": "#FFFFFF",
        "danger.background": "#DC2626",
        "danger.foreground": "#FFFFFF",
        "info.background": "#0284C7",
        "info.foreground": "#FFFFFF",
        "base.blue": "#0284C7",
        "base.cyan": "#0891B2",
        "base.green": "#16A34A",
        "base.magenta": "#9333EA",
        "base.red": "#DC2626",
        "base.yellow": "#D97706"
      }
    },
    {
      "is_default": false,
      "name": "supaS3 Graphite Dark",
      "mode": "dark",
      "radius": 6,
      "radius.lg": 10,
      "shadow": true,
      "colors": {
        "background": "#101217",
        "foreground": "#F3F4F6",
        "border": "#252A36",
        "input.border": "#313746",
        "muted.background": "#191C23",
        "muted.foreground": "#9CA3AF",
        "secondary.background": "#191C23",
        "secondary.hover.background": "#222733",
        "secondary.active.background": "#2B3140",
        "secondary.foreground": "#F3F4F6",
        "accent.background": "#222733",
        "accent.foreground": "#F3F4F6",
        "primary.background": "#F97316",
        "primary.hover.background": "#FB923C",
        "primary.active.background": "#EA580C",
        "primary.foreground": "#101217",
        "button.background": "#191C23",
        "button.hover.background": "#222733",
        "button.active.background": "#2B3140",
        "button.foreground": "#E5E7EB",
        "popover.background": "#171A21",
        "popover.foreground": "#F3F4F6",
        "sidebar.background": "#0D0F14",
        "sidebar.foreground": "#E5E7EB",
        "sidebar.accent.background": "#1E222D",
        "sidebar.accent.foreground": "#FFFFFF",
        "sidebar.border": "#222632",
        "sidebar.primary.background": "#F97316",
        "sidebar.primary.foreground": "#101217",
        "list.background": "#101217",
        "list.hover.background": "#181C24",
        "list.active.background": "#F973161E",
        "list.active.border": "#F9731670",
        "list.even.background": "#13161D",
        "list.head.background": "#14171F",
        "list.highlight.foreground": "#FB923C",
        "table.background": "#101217",
        "table.hover.background": "#181C25",
        "table.active.background": "#F973161E",
        "table.active.border": "#F9731670",
        "table.even.background": "#101217",
        "table.head.background": "#13161D",
        "table.head.foreground": "#8B95A7",
        "table.foot.background": "#13161D",
        "table.foot.foreground": "#8B95A7",
        "table.row.border": "#1D212B",
        "tab_bar.background": "#13161D",
        "tab_bar.segmented.background": "#191C23",
        "tab.background": "#00000000",
        "tab.foreground": "#9CA3AF",
        "tab.active.background": "#1E232E",
        "tab.active.foreground": "#F3F4F6",
        "progress.bar.background": "#F97316",
        "slider.background": "#F97316",
        "slider.thumb.background": "#F97316",
        "switch.background": "#2B3140",
        "switch.thumb.background": "#F3F4F6",
        "caret": "#F97316",
        "link": "#FB923C",
        "ring": "#F9731699",
        "drag.border": "#F97316",
        "drop_target.background": "#F973161F",
        "selection.background": "#F973163D",
        "scrollbar.background": "#00000000",
        "scrollbar.thumb.background": "#374151B0",
        "scrollbar.thumb.hover.background": "#4B5563",
        "title_bar.background": "#13161D",
        "title_bar.border": "#222632",
        "status_bar.background": "#13161D",
        "status_bar.border": "#222632",
        "overlay": "#00000066",
        "window.border": "#252A36",
        "success.background": "#22C55E",
        "success.foreground": "#101217",
        "warning.background": "#F59E0B",
        "warning.foreground": "#101217",
        "danger.background": "#EF4444",
        "danger.foreground": "#FFFFFF",
        "info.background": "#38BDF8",
        "info.foreground": "#101217",
        "base.blue": "#38BDF8",
        "base.cyan": "#22D3EE",
        "base.green": "#22C55E",
        "base.magenta": "#C084FC",
        "base.red": "#F87171",
        "base.yellow": "#FBBF24"
      }
    }
  ]
}
"##;

fn parse_product_themes() -> Option<(ThemeConfig, ThemeConfig)> {
    let set: ThemeSet = match serde_json::from_str(PRODUCT_THEMES_JSON) {
        Ok(set) => set,
        Err(error) => {
            log::error!("failed to parse product theme set: {error}");
            return None;
        }
    };
    let light = set.themes.iter().find(|t| !t.mode.is_dark()).cloned()?;
    let dark = set.themes.iter().find(|t| t.mode.is_dark()).cloned()?;
    Some((light, dark))
}

/// Registers supaS3's Graphite Dark and Spruce Light themes on `gpui-kit`.
/// Call once during application startup after `gpui_kit::init(cx)`.
pub fn install(cx: &mut App) {
    let Some((mut light, mut dark)) = parse_product_themes() else {
        return;
    };
    // Keep gpui-kit's syntax highlight palettes for code / JSON preview.
    let existing = Theme::global(cx);
    if light.highlight.is_none() {
        light.highlight = existing.light_theme.highlight.clone();
    }
    if dark.highlight.is_none() {
        dark.highlight = existing.dark_theme.highlight.clone();
    }
    let light = Rc::new(light);
    let dark = Rc::new(dark);
    Theme::update(cx, |theme| {
        theme.light_theme = light;
        theme.dark_theme = dark;
    });
}

/// Applies the user's configured appearance using the registered product themes.
pub fn apply_appearance(appearance: Appearance, window: Option<&mut Window>, cx: &mut App) {
    match appearance {
        Appearance::System => Theme::sync_system_appearance(window, cx),
        Appearance::Light => Theme::change(ThemeMode::Light, window, cx),
        Appearance::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
}

#[cfg(test)]
mod tests {
    use super::{apply_appearance, install, parse_product_themes};
    use crate::settings::Appearance;
    use gpui_kit::component::{ActiveTheme as _, ThemeMode};
    use gpui_kit::TestAppContext;

    #[test]
    fn product_theme_configs_parse_all_semantic_tokens() {
        let (light, dark) = parse_product_themes().expect("product themes must parse");
        assert_eq!(light.mode, ThemeMode::Light);
        assert_eq!(dark.mode, ThemeMode::Dark);
        for colors in [&light.colors, &dark.colors] {
            assert!(colors.background.is_some());
            assert!(colors.foreground.is_some());
            assert!(colors.border.is_some());
            assert!(colors.input.is_some());
            assert!(colors.primary.is_some());
            assert!(colors.primary_foreground.is_some());
            assert!(colors.secondary.is_some());
            assert!(colors.accent.is_some());
            assert!(colors.danger.is_some());
            assert!(colors.warning.is_some());
            assert!(colors.success.is_some());
            assert!(colors.info.is_some());
            assert!(colors.popover.is_some());
            assert!(colors.sidebar.is_some());
            assert!(colors.sidebar_accent.is_some());
            assert!(colors.list.is_some());
            assert!(colors.list_active.is_some());
            assert!(colors.list_hover.is_some());
            assert!(colors.table.is_some());
            assert!(colors.table_active.is_some());
            assert!(colors.progress_bar.is_some());
            assert!(colors.ring.is_some());
            assert!(colors.drag_border.is_some());
            assert!(colors.drop_target.is_some());
        }
    }

    #[gpui_kit::test]
    async fn installing_themes_applies_graphite_dark_and_spruce_light(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            let stock_light_primary = cx.theme().primary;
            install(cx);

            apply_appearance(Appearance::Dark, None, cx);
            assert!(cx.theme().mode.is_dark());
            assert_eq!(cx.theme().dark_theme.name, "supaS3 Graphite Dark");
            assert_ne!(cx.theme().primary, stock_light_primary);

            let graphite_primary = cx.theme().primary;
            apply_appearance(Appearance::Light, None, cx);
            assert!(!cx.theme().mode.is_dark());
            assert_eq!(cx.theme().light_theme.name, "supaS3 Spruce Light");
            assert_ne!(cx.theme().primary, stock_light_primary);
            assert_ne!(cx.theme().primary, graphite_primary);
        });
    }
}
