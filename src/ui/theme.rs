//! The single source of colour, spacing and shape tokens for the Jalb UI.
//!
//! Views must read colours from here or from the active [`Theme`]; no view
//! file hard-codes a colour. The palette mirrors `docs/BRAND.md`.

use gpui::{App, FontWeight, Hsla, Pixels, Styled, WindowAppearance, px, rgb};
use gpui_component::theme::{Theme, ThemeMode};
use gpui_kit_assets::IconName;

use jalb::core::Status;

/// Spacing scale (px): 4, 8, 12, 16, 24, 32.
pub const SPACE_XS: Pixels = px(4.0);
pub const SPACE_SM: Pixels = px(8.0);
pub const SPACE_MD: Pixels = px(12.0);
pub const SPACE_LG: Pixels = px(16.0);
pub const SPACE_XL: Pixels = px(24.0);
pub const SPACE_2XL: Pixels = px(32.0);

/// Corner radius tokens (px): 6 controls, 10 cards, 14 dialogs.
pub const RADIUS_SM: Pixels = px(6.0);
pub const RADIUS_MD: Pixels = px(10.0);
pub const RADIUS_LG: Pixels = px(14.0);

/// Thickness of every progress bar.
pub const PROGRESS_HEIGHT: Pixels = px(6.0);

/// Title style from `docs/BRAND.md`: 20 / 28, weight 600.
pub fn title<E: Styled>(el: E) -> E {
    el.text_size(px(20.0))
        .line_height(px(28.0))
        .font_weight(FontWeight::SEMIBOLD)
}

/// Heading style from `docs/BRAND.md`: 16 / 24, weight 600.
pub fn heading<E: Styled>(el: E) -> E {
    el.text_size(px(16.0))
        .line_height(px(24.0))
        .font_weight(FontWeight::SEMIBOLD)
}

/// Body style from `docs/BRAND.md`: 14 / 20, weight 400.
pub fn body<E: Styled>(el: E) -> E {
    el.text_size(px(14.0))
        .line_height(px(20.0))
        .font_weight(FontWeight::NORMAL)
}

/// Caption style from `docs/BRAND.md`: 12 / 16, weight 400.
pub fn caption<E: Styled>(el: E) -> E {
    el.text_size(px(12.0))
        .line_height(px(16.0))
        .font_weight(FontWeight::NORMAL)
}

/// Window background token.
pub fn background(theme: &Theme) -> Hsla {
    theme.background
}

/// Card and sidebar surface token.
pub fn surface(theme: &Theme) -> Hsla {
    theme.muted
}

/// Stronger fill for thumbnails and placeholders.
pub fn fill(theme: &Theme) -> Hsla {
    theme.secondary_active
}

/// Divider token.
pub fn border(theme: &Theme) -> Hsla {
    theme.border
}

/// Main text token.
pub fn text(theme: &Theme) -> Hsla {
    theme.foreground
}

/// Secondary text token.
pub fn text_muted(theme: &Theme) -> Hsla {
    theme.muted_foreground
}

/// Error token.
pub fn error(theme: &Theme) -> Hsla {
    theme.danger
}

/// Brand colours for one appearance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Palette {
    pub primary: Hsla,
    pub primary_hover: Hsla,
    pub primary_active: Hsla,
    pub on_primary: Hsla,
    pub background: Hsla,
    pub surface: Hsla,
    pub surface_hover: Hsla,
    pub surface_active: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    pub text_muted: Hsla,
    pub success: Hsla,
    pub warning: Hsla,
    pub error: Hsla,
    pub info: Hsla,
    pub on_accent: Hsla,
}

fn hex(value: u32) -> Hsla {
    Hsla::from(rgb(value))
}

/// Light palette from `docs/BRAND.md`.
pub fn light() -> Palette {
    Palette {
        primary: hex(0xC2410C),
        primary_hover: hex(0xA83709),
        primary_active: hex(0x8F2F09),
        on_primary: hex(0xFFFFFF),
        background: hex(0xFFFFFF),
        surface: hex(0xF3F4F6),
        surface_hover: hex(0xE5E7EB),
        surface_active: hex(0xD1D5DB),
        border: hex(0xD1D5DB),
        text: hex(0x111827),
        text_muted: hex(0x4B5563),
        success: hex(0x15803D),
        warning: hex(0x854D0E),
        error: hex(0xB91C1C),
        info: hex(0x1D4ED8),
        on_accent: hex(0xFFFFFF),
    }
}

/// Dark palette from `docs/BRAND.md`.
pub fn dark() -> Palette {
    Palette {
        primary: hex(0xFB923C),
        primary_hover: hex(0xFCA55B),
        primary_active: hex(0xFDBA74),
        on_primary: hex(0x111418),
        background: hex(0x111418),
        surface: hex(0x1B2027),
        surface_hover: hex(0x232A33),
        surface_active: hex(0x2C343F),
        border: hex(0x343B45),
        text: hex(0xF3F4F6),
        text_muted: hex(0x9CA3AF),
        success: hex(0x4ADE80),
        warning: hex(0xFACC15),
        error: hex(0xF87171),
        info: hex(0x60A5FA),
        on_accent: hex(0x111418),
    }
}

/// The palette matching a theme mode.
pub fn palette_for(mode: ThemeMode) -> Palette {
    if mode.is_dark() { dark() } else { light() }
}

/// Resolves the persisted theme setting and system appearance to a mode.
pub fn mode_for(setting: &str, appearance: WindowAppearance) -> ThemeMode {
    match setting {
        "light" => ThemeMode::Light,
        "dark" => ThemeMode::Dark,
        _ => match appearance {
            WindowAppearance::Dark | WindowAppearance::VibrantDark => ThemeMode::Dark,
            WindowAppearance::Light | WindowAppearance::VibrantLight => ThemeMode::Light,
        },
    }
}

/// Applies the brand palette for `setting` ("system", "light" or "dark").
///
/// gpui-component reloads its registered theme on every mode change, so the
/// palette is applied after the mode switch.
pub fn apply(cx: &mut App, setting: &str, appearance: WindowAppearance) {
    let mode = mode_for(setting, appearance);
    Theme::change(mode, None, cx);
    let palette = palette_for(mode);
    Theme::update(cx, |theme| {
        apply_palette(theme, palette);
        theme.radius = RADIUS_SM;
        theme.radius_lg = RADIUS_MD;
        theme.window_radius = RADIUS_LG;
    });
}

fn apply_palette(theme: &mut Theme, p: Palette) {
    let colors = &mut theme.colors;

    colors.background = p.background;
    colors.foreground = p.text;
    colors.border = p.border;
    colors.input = p.border;
    colors.popover = p.background;
    colors.popover_foreground = p.text;
    colors.caret = p.primary;

    colors.primary = p.primary;
    colors.primary_foreground = p.on_primary;
    colors.primary_hover = p.primary_hover;
    colors.primary_active = p.primary_active;

    colors.button = p.surface;
    colors.button_hover = p.surface_hover;
    colors.button_active = p.surface_active;
    colors.button_foreground = p.text;

    colors.button_primary = p.primary;
    colors.button_primary_hover = p.primary_hover;
    colors.button_primary_active = p.primary_active;
    colors.button_primary_foreground = p.on_primary;

    colors.secondary = p.surface;
    colors.secondary_foreground = p.text;
    colors.secondary_hover = p.surface_hover;
    colors.secondary_active = p.surface_active;

    colors.button_secondary = p.surface;
    colors.button_secondary_foreground = p.text;
    colors.button_secondary_hover = p.surface_hover;
    colors.button_secondary_active = p.surface_active;

    colors.muted = p.surface;
    colors.muted_foreground = p.text_muted;
    colors.accent = p.surface_hover;
    colors.accent_foreground = p.text;

    colors.success = p.success;
    colors.success_foreground = p.on_accent;
    colors.success_hover = p.success;
    colors.success_active = p.success;

    colors.warning = p.warning;
    colors.warning_foreground = p.on_accent;
    colors.warning_hover = p.warning;
    colors.warning_active = p.warning;

    colors.danger = p.error;
    colors.danger_foreground = p.on_accent;
    colors.danger_hover = p.error;
    colors.danger_active = p.error;

    colors.info = p.info;
    colors.info_foreground = p.on_accent;
    colors.info_hover = p.info;
    colors.info_active = p.info;

    colors.button_danger = p.error;
    colors.button_danger_foreground = p.on_accent;
    colors.button_danger_hover = p.error;
    colors.button_danger_active = p.error;

    colors.button_success = p.success;
    colors.button_success_foreground = p.on_accent;
    colors.button_success_hover = p.success;
    colors.button_success_active = p.success;

    colors.button_warning = p.warning;
    colors.button_warning_foreground = p.on_accent;
    colors.button_warning_hover = p.warning;
    colors.button_warning_active = p.warning;

    colors.button_info = p.info;
    colors.button_info_foreground = p.on_accent;
    colors.button_info_hover = p.info;
    colors.button_info_active = p.info;

    colors.ring = p.primary;
    colors.selection = Hsla {
        a: 0.25,
        ..p.primary
    };
    colors.link = p.primary;
    colors.link_hover = p.primary_hover;
    colors.link_active = p.primary_active;
    colors.progress_bar = p.primary;

    colors.list = p.background;
    colors.list_hover = p.surface;
    colors.list_active = p.surface_hover;
    colors.list_active_border = p.border;

    colors.sidebar = p.surface;
    colors.sidebar_foreground = p.text;
    colors.sidebar_border = p.border;
    colors.sidebar_accent = p.surface_hover;
    colors.sidebar_accent_foreground = p.text;
    colors.sidebar_primary = p.primary;
    colors.sidebar_primary_foreground = p.on_primary;

    colors.title_bar = p.background;
    colors.title_bar_border = p.border;
    colors.status_bar = p.surface;
    colors.status_bar_border = p.border;
    colors.scrollbar_thumb = p.border;
    colors.scrollbar_thumb_hover = p.text_muted;
}

/// Colour token for a task status. Pair it with [`status_icon`] and a label.
pub fn status_color(status: Status, theme: &Theme) -> Hsla {
    match status {
        Status::Queued | Status::Cancelled => theme.muted_foreground,
        Status::Fetching | Status::Processing => theme.info,
        Status::Downloading => theme.primary,
        Status::Paused => theme.warning,
        Status::Completed => theme.success,
        Status::Failed => theme.danger,
    }
}

/// Icon token for a task status. Status is never shown by colour alone.
pub fn status_icon(status: Status) -> IconName {
    match status {
        Status::Queued => IconName::Clock,
        Status::Fetching => IconName::Globe,
        Status::Downloading => IconName::ArrowDownToLine,
        Status::Processing => IconName::LoaderCircle,
        Status::Paused => IconName::CirclePause,
        Status::Completed => IconName::CircleCheck,
        Status::Failed => IconName::CircleAlert,
        Status::Cancelled => IconName::CircleX,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brand_palette_values_match_docs() {
        let light = light();
        assert_eq!(light.primary, hex(0xC2410C));
        assert_eq!(light.background, hex(0xFFFFFF));
        assert_eq!(light.surface, hex(0xF3F4F6));
        assert_eq!(light.border, hex(0xD1D5DB));
        assert_eq!(light.text, hex(0x111827));
        assert_eq!(light.text_muted, hex(0x4B5563));
        assert_eq!(light.success, hex(0x15803D));
        assert_eq!(light.warning, hex(0x854D0E));
        assert_eq!(light.error, hex(0xB91C1C));
        assert_eq!(light.info, hex(0x1D4ED8));

        let dark = dark();
        assert_eq!(dark.primary, hex(0xFB923C));
        assert_eq!(dark.on_primary, hex(0x111418));
        assert_eq!(dark.background, hex(0x111418));
        assert_eq!(dark.surface, hex(0x1B2027));
        assert_eq!(dark.border, hex(0x343B45));
        assert_eq!(dark.text, hex(0xF3F4F6));
        assert_eq!(dark.text_muted, hex(0x9CA3AF));
        assert_eq!(dark.success, hex(0x4ADE80));
        assert_eq!(dark.warning, hex(0xFACC15));
        assert_eq!(dark.error, hex(0xF87171));
        assert_eq!(dark.info, hex(0x60A5FA));
    }

    #[test]
    fn mode_resolution_follows_setting_and_appearance() {
        assert_eq!(mode_for("light", WindowAppearance::Dark), ThemeMode::Light);
        assert_eq!(mode_for("dark", WindowAppearance::Light), ThemeMode::Dark);
        assert_eq!(mode_for("system", WindowAppearance::Dark), ThemeMode::Dark);
        assert_eq!(
            mode_for("system", WindowAppearance::VibrantDark),
            ThemeMode::Dark
        );
        assert_eq!(
            mode_for("system", WindowAppearance::Light),
            ThemeMode::Light
        );
        assert_eq!(
            mode_for("unknown", WindowAppearance::Light),
            ThemeMode::Light
        );
    }

    #[test]
    fn spacing_and_radius_tokens_match_brand() {
        assert_eq!(SPACE_XS, px(4.0));
        assert_eq!(SPACE_SM, px(8.0));
        assert_eq!(SPACE_MD, px(12.0));
        assert_eq!(SPACE_LG, px(16.0));
        assert_eq!(SPACE_XL, px(24.0));
        assert_eq!(SPACE_2XL, px(32.0));
        assert_eq!(RADIUS_SM, px(6.0));
        assert_eq!(RADIUS_MD, px(10.0));
        assert_eq!(RADIUS_LG, px(14.0));
        assert_eq!(PROGRESS_HEIGHT, px(6.0));
    }
}
