//! Design tokens: colours, radii, sizes and type scale (light/dark + accent).

use rustomium_gfx::Color;
use rustomium_text::{FontFamily, FontWeight, TextStyle};

/// Light or dark appearance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeMode {
    /// Light appearance.
    #[default]
    Light,
    /// Dark appearance.
    Dark,
}

/// Semantic colour tokens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    /// Window frame / tab strip background.
    pub frame: Color,
    /// Frame background when the window is inactive.
    pub frame_inactive: Color,
    /// Toolbar and active-tab background.
    pub toolbar: Color,
    /// Background of a hovered inactive tab.
    pub tab_hover: Color,
    /// Separator between inactive tabs.
    pub tab_separator: Color,
    /// Omnibox background (unfocused).
    pub field: Color,
    /// Omnibox background when hovered.
    pub field_hover: Color,
    /// Omnibox background when focused.
    pub field_focused: Color,
    /// Page content background.
    pub content: Color,
    /// Hairline dividers.
    pub divider: Color,
    /// Primary text.
    pub text: Color,
    /// Secondary text (inactive tab titles, placeholders).
    pub text_secondary: Color,
    /// Icon colour.
    pub icon: Color,
    /// Icon colour when disabled.
    pub icon_disabled: Color,
    /// Overlay painted over hovered controls.
    pub hover_overlay: Color,
    /// Overlay painted over pressed controls.
    pub pressed_overlay: Color,
    /// Accent colour (focus rings, caret, selection).
    pub accent: Color,
    /// Text selection background.
    pub selection: Color,
    /// Background of the hovered window close button.
    pub close_hover: Color,
    /// Foreground on `close_hover`.
    pub on_close_hover: Color,
}

/// Size, radius and type-scale tokens (logical pixels).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metrics {
    /// Height of the tab strip (title bar).
    pub tab_strip_height: f32,
    /// Height of a tab.
    pub tab_height: f32,
    /// Top corner radius of tabs (also used for the bottom flares).
    pub tab_radius: f32,
    /// Maximum tab width.
    pub tab_max_width: f32,
    /// Minimum tab width.
    pub tab_min_width: f32,
    /// Height of the toolbar.
    pub toolbar_height: f32,
    /// Size of round toolbar buttons.
    pub button_size: f32,
    /// Height of the omnibox.
    pub field_height: f32,
    /// Width of each window control (minimize/maximize/close).
    pub window_control_width: f32,
    /// Base UI font size.
    pub font_size: f32,
    /// Tab title font size.
    pub tab_font_size: f32,
    /// Focus ring width.
    pub focus_ring: f32,
}

/// A complete theme.
#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    /// Light or dark.
    pub mode: ThemeMode,
    /// Colour tokens.
    pub palette: Palette,
    /// Size tokens.
    pub metrics: Metrics,
    /// UI font stack.
    pub font_families: Vec<FontFamily>,
}

/// The default accent: a warm copper, our own brand colour.
pub const DEFAULT_ACCENT: Color = Color::hex(0xC4572A);

impl Theme {
    /// The light theme with the default accent.
    pub fn light() -> Self {
        Self::new(ThemeMode::Light, DEFAULT_ACCENT)
    }

    /// The dark theme with the default accent.
    pub fn dark() -> Self {
        Self::new(ThemeMode::Dark, DEFAULT_ACCENT)
    }

    /// The theme of private windows: dark, with a violet-tinted frame and
    /// toolbar so they never look like a normal window.
    pub fn private() -> Self {
        let mut t = Self::new(ThemeMode::Dark, Color::hex(0x9C7BD8));
        let p = &mut t.palette;
        p.frame = Color::hex(0x1E1A2B);
        p.frame_inactive = Color::hex(0x24202F);
        p.toolbar = Color::hex(0x2E2840);
        p.tab_hover = Color::hex(0x272235);
        p.field = Color::hex(0x1F1B2C);
        p.field_hover = Color::hex(0x252034);
        p.field_focused = Color::hex(0x1B1826);
        p.divider = Color::hex(0x3E3752);
        t
    }

    /// Builds a theme for `mode` with a user accent colour.
    pub fn new(mode: ThemeMode, accent: Color) -> Self {
        let palette = match mode {
            ThemeMode::Light => Palette {
                frame: Color::hex(0xDDE2E9),
                frame_inactive: Color::hex(0xEAEDF1),
                toolbar: Color::hex(0xFFFFFF),
                tab_hover: Color::hex(0xEBEEF3),
                tab_separator: Color::hex(0xA9B0BB),
                field: Color::hex(0xEEF1F5),
                field_hover: Color::hex(0xE5E9EE),
                field_focused: Color::hex(0xFFFFFF),
                content: Color::hex(0xFFFFFF),
                divider: Color::hex(0xD9DDE3),
                text: Color::hex(0x1E2126),
                text_secondary: Color::hex(0x5D636D),
                icon: Color::hex(0x464B54),
                icon_disabled: Color::hex(0xB3B8C0),
                hover_overlay: Color::rgba(30, 33, 38, 20),
                pressed_overlay: Color::rgba(30, 33, 38, 38),
                accent,
                selection: accent.with_alpha(0.28),
                close_hover: Color::hex(0xD64541),
                on_close_hover: Color::WHITE,
            },
            ThemeMode::Dark => {
                let accent = accent.mix(Color::WHITE, 0.25);
                Palette {
                    frame: Color::hex(0x1B1D21),
                    frame_inactive: Color::hex(0x222428),
                    toolbar: Color::hex(0x2B2E34),
                    tab_hover: Color::hex(0x24272C),
                    tab_separator: Color::hex(0x50555E),
                    field: Color::hex(0x1E2024),
                    field_hover: Color::hex(0x24262B),
                    field_focused: Color::hex(0x1B1D21),
                    content: Color::hex(0x202226),
                    divider: Color::hex(0x3A3E45),
                    text: Color::hex(0xE7E9ED),
                    text_secondary: Color::hex(0xA3A9B3),
                    icon: Color::hex(0xC7CCD4),
                    icon_disabled: Color::hex(0x5F646C),
                    hover_overlay: Color::rgba(255, 255, 255, 22),
                    pressed_overlay: Color::rgba(255, 255, 255, 40),
                    accent,
                    selection: accent.with_alpha(0.35),
                    close_hover: Color::hex(0xD64541),
                    on_close_hover: Color::WHITE,
                }
            }
        };
        Self {
            mode,
            palette,
            metrics: Metrics {
                tab_strip_height: 42.0,
                tab_height: 34.0,
                tab_radius: 10.0,
                tab_max_width: 240.0,
                tab_min_width: 52.0,
                toolbar_height: 46.0,
                button_size: 34.0,
                field_height: 36.0,
                window_control_width: 46.0,
                font_size: 14.0,
                tab_font_size: 12.5,
                focus_ring: 2.0,
            },
            font_families: vec![FontFamily::SystemUi, FontFamily::SansSerif],
        }
    }

    /// Returns a copy with a different accent colour.
    pub fn with_accent(&self, accent: Color) -> Self {
        Self::new(self.mode, accent)
    }

    /// A UI text style at `size` and `weight`.
    pub fn text_style(&self, size: f32, weight: FontWeight) -> TextStyle {
        TextStyle {
            families: self.font_families.clone(),
            size,
            weight,
            ..TextStyle::default()
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::light()
    }
}
