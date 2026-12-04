//! Basic widgets: panels, labels, icons, buttons and the text field.

mod menu;
mod text_field;

pub use menu::{ContextMenu, MENU_ROW_HEIGHT, MenuItem, MenuResponse};
pub use text_field::{EditCommand, TextField};

use rustomium_gfx::{Color, CornerRadii, Point, Rect, Shape, Size};
use rustomium_text::{FontWeight, ShapedText};

use crate::event::CursorKind;
use crate::icons::{Icon, draw_icon};
use crate::impl_as_any;
use crate::theme::Theme;
use crate::widget::{LayoutCx, PaintCx, Semantics, Widget};

/// A colour looked up from the theme at paint time.
pub type ColorFn = fn(&Theme) -> Color;

/// A container with an optional background and border.
#[derive(Debug, Clone, Default)]
pub struct Panel {
    /// Background colour.
    pub background: Option<ColorFn>,
    /// Corner radii of the background.
    pub radii: CornerRadii,
    /// Border width and colour.
    pub border: Option<(f32, ColorFn)>,
}

impl Panel {
    /// A transparent container.
    pub fn new() -> Self {
        Self::default()
    }

    /// A container filled with a theme colour.
    pub fn filled(background: ColorFn) -> Self {
        Self {
            background: Some(background),
            ..Self::default()
        }
    }
}

impl Widget for Panel {
    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        if let Some(bg) = self.background {
            if self.radii.is_zero() {
                cx.list.fill_rect(cx.rect, bg(cx.theme));
            } else {
                cx.list
                    .fill(Shape::RoundedRect(cx.rect, self.radii), bg(cx.theme));
            }
        }
        if let Some((width, color)) = self.border {
            cx.list
                .uniform_border(cx.rect, self.radii, width, color(cx.theme));
        }
    }

    impl_as_any!();
}

/// Horizontal text alignment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextAlign {
    /// Left (start).
    #[default]
    Start,
    /// Centred.
    Center,
}

/// A single line of text, truncated with an ellipsis when it does not fit.
#[derive(Debug, Clone)]
pub struct Label {
    text: String,
    /// Font size.
    pub size: f32,
    /// Font weight.
    pub weight: FontWeight,
    /// Text colour.
    pub color: ColorFn,
    /// Alignment.
    pub align: TextAlign,
    cache: Option<(f32, ShapedText)>,
}

impl Label {
    /// A label with the theme's base size and primary text colour.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            size: 14.0,
            weight: FontWeight::NORMAL,
            color: |t| t.palette.text,
            align: TextAlign::Start,
            cache: None,
        }
    }

    /// Sets the size.
    pub fn size(mut self, size: f32) -> Self {
        self.size = size;
        self
    }

    /// Sets the colour.
    pub fn color(mut self, color: ColorFn) -> Self {
        self.color = color;
        self
    }

    /// Sets the weight.
    pub fn weight(mut self, weight: FontWeight) -> Self {
        self.weight = weight;
        self
    }

    /// The text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Replaces the text.
    pub fn set_text(&mut self, text: impl Into<String>) {
        let text = text.into();
        if text != self.text {
            self.text = text;
            self.cache = None;
        }
    }
}

impl Widget for Label {
    fn measure(&mut self, cx: &mut LayoutCx<'_>) -> Size {
        let style = cx.theme.text_style(self.size, self.weight);
        let shaped = cx.fonts.shape(&self.text, &style);
        Size::new(shaped.width.ceil(), shaped.line_height().ceil())
    }

    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        let width = cx.rect.width();
        let shaped = match &self.cache {
            Some((w, s)) if (*w - width).abs() < 0.01 => s.clone(),
            _ => {
                let style = cx.theme.text_style(self.size, self.weight);
                let s = cx.fonts.shape_truncated(&self.text, &style, width);
                self.cache = Some((width, s.clone()));
                s
            }
        };
        let x = match self.align {
            TextAlign::Start => cx.rect.x0,
            TextAlign::Center => cx.rect.x0 + (width - shaped.width) / 2.0,
        };
        let baseline = baseline_in(cx.rect, &shaped);
        cx.list
            .text(&shaped, Point::new(x, baseline), (self.color)(cx.theme));
    }

    fn semantics(&self) -> Option<Semantics> {
        if self.text.trim().is_empty() {
            return None;
        }
        // AccessKit takes a label's text from its value.
        let mut s = Semantics::new(accesskit::Role::Label);
        s.value = Some(self.text.clone());
        Some(s)
    }

    impl_as_any!();
}

/// Baseline that vertically centres a line of text in `rect`.
pub fn baseline_in(rect: Rect, shaped: &ShapedText) -> f32 {
    let content = shaped.ascent + shaped.descent;
    (rect.y0 + (rect.height() - content) / 2.0 + shaped.ascent).round()
}

/// A non-interactive icon.
#[derive(Debug, Clone)]
pub struct IconView {
    /// The icon.
    pub icon: Icon,
    /// Colour.
    pub color: ColorFn,
}

impl IconView {
    /// An icon in the theme's icon colour.
    pub fn new(icon: Icon) -> Self {
        Self {
            icon,
            color: |t| t.palette.icon,
        }
    }
}

impl Widget for IconView {
    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        draw_icon(cx.list, self.icon, cx.rect, (self.color)(cx.theme));
    }

    impl_as_any!();
}

/// Visual style of a [`Button`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ButtonShape {
    /// Circular hover highlight (toolbar buttons).
    Circle,
    /// Rounded-rectangle highlight.
    Rounded(f32),
    /// Rectangular window control; `close` uses the red hover colour.
    WindowControl {
        /// Whether this is the close button.
        close: bool,
    },
}

/// A clickable icon button.
#[derive(Debug, Clone)]
pub struct Button {
    /// The icon.
    pub icon: Icon,
    /// Icon box size.
    pub icon_size: f32,
    /// Highlight style.
    pub shape: ButtonShape,
    /// Disabled buttons are drawn dimmed and ignore clicks.
    pub enabled: bool,
    /// Tab stops at the button (off for buttons inside a tab, which the
    /// keyboard reaches with shortcuts instead).
    pub tab_stop: bool,
}

impl Button {
    /// A circular toolbar button.
    pub fn new(icon: Icon) -> Self {
        Self {
            icon,
            icon_size: 20.0,
            shape: ButtonShape::Circle,
            enabled: true,
            tab_stop: true,
        }
    }

    /// Sets the icon size.
    pub fn icon_size(mut self, size: f32) -> Self {
        self.icon_size = size;
        self
    }

    /// Sets the shape.
    pub fn shape(mut self, shape: ButtonShape) -> Self {
        self.shape = shape;
        self
    }
}

impl Widget for Button {
    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        let p = &cx.theme.palette;
        let r = cx.rect;
        let overlay = if !self.enabled {
            None
        } else if cx.state.pressed {
            Some(p.pressed_overlay)
        } else if cx.state.hot {
            Some(p.hover_overlay)
        } else {
            None
        };
        let mut icon_color = if self.enabled {
            p.icon
        } else {
            p.icon_disabled
        };
        match self.shape {
            ButtonShape::Circle => {
                if let Some(o) = overlay {
                    cx.list.fill(Shape::Ellipse(r), o);
                }
            }
            ButtonShape::Rounded(radius) => {
                if let Some(o) = overlay {
                    cx.list.fill_rounded_rect(r, radius, o);
                }
            }
            ButtonShape::WindowControl { close } => {
                if close && (cx.state.hot || cx.state.pressed) {
                    let bg = if cx.state.pressed {
                        p.close_hover.mix(Color::BLACK, 0.15)
                    } else {
                        p.close_hover
                    };
                    cx.list.fill_rect(r, bg);
                    icon_color = p.on_close_hover;
                } else if let Some(o) = overlay {
                    cx.list.fill_rect(r, o);
                }
                if !cx.state.window_active && !(close && cx.state.hot) {
                    icon_color = icon_color.with_alpha(0.55);
                }
            }
        }
        if cx.state.focus_visible {
            cx.list.uniform_border(
                r.inflate(-1.0, -1.0),
                CornerRadii::uniform(r.height() / 2.0),
                cx.theme.metrics.focus_ring,
                p.accent,
            );
        }
        let c = r.center();
        let half = self.icon_size / 2.0;
        let icon_rect = Rect::new(c.x - half, c.y - half, c.x + half, c.y + half);
        draw_icon(cx.list, self.icon, icon_rect, icon_color);
    }

    fn interactive(&self) -> bool {
        true
    }

    fn focusable(&self) -> bool {
        self.enabled
    }

    fn focus_on_click(&self) -> bool {
        false
    }

    fn tab_stop(&self) -> bool {
        self.enabled && self.tab_stop
    }

    fn semantics(&self) -> Option<Semantics> {
        let mut s = Semantics::new(accesskit::Role::Button);
        s.disabled = !self.enabled;
        Some(s)
    }

    fn cursor(&self) -> CursorKind {
        CursorKind::Default
    }

    impl_as_any!();
}
