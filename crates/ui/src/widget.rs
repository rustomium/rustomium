//! The [`Widget`] trait, layout style and the contexts passed to widgets.

use std::any::Any;
use std::fmt::Debug;

use rustomium_gfx::{DisplayList, Insets, Point, Rect, Size, Vec2};
use rustomium_text::FontContext;

use crate::event::{CursorKind, KeyEvent, Modifiers, PointerButton};
use crate::theme::Theme;

/// Stable handle to a node of the widget tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WidgetId {
    pub(crate) index: u32,
    pub(crate) generation: u32,
}

/// Layout axis.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Axis {
    /// Children are laid out left to right.
    #[default]
    Row,
    /// Children are laid out top to bottom.
    Column,
}

/// Size along one axis.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Length {
    /// A fixed size.
    Fixed(f32),
    /// A share of the remaining space (flex-grow), stretching on the cross axis.
    Flex(f32),
    /// The intrinsic size of the content.
    Fit,
}

/// Cross-axis alignment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Align {
    /// Top / left.
    Start,
    /// Centred.
    #[default]
    Center,
    /// Bottom / right.
    End,
}

/// Main-axis distribution of leftover space.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Justify {
    /// Pack at the start.
    #[default]
    Start,
    /// Centre.
    Center,
    /// Pack at the end.
    End,
}

/// Layout properties of a node (a small subset of flexbox).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
    /// Direction children are laid out in.
    pub direction: Axis,
    /// Width.
    pub width: Length,
    /// Height.
    pub height: Length,
    /// Minimum size along the parent's main axis when flexing.
    pub min_main: f32,
    /// Maximum size along the parent's main axis when flexing.
    pub max_main: f32,
    /// Inner padding.
    pub padding: Insets,
    /// Outer margin.
    pub margin: Insets,
    /// Space between children.
    pub gap: f32,
    /// Cross-axis alignment of children.
    pub align: Align,
    /// Overrides the parent's `align` for this node.
    pub align_self: Option<Align>,
    /// Main-axis distribution of leftover space.
    pub justify: Justify,
    /// Clip children to this node's rectangle.
    pub clip: bool,
    /// Hidden nodes take no space and are not painted or hit.
    pub visible: bool,
    /// Moves the node and its subtree after layout without affecting its
    /// siblings (like CSS `position: relative`); used for drag animations.
    pub offset: Vec2,
    /// Painted above (and hit before) its non-raised siblings.
    pub raised: bool,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            direction: Axis::Row,
            width: Length::Fit,
            height: Length::Fit,
            min_main: 0.0,
            max_main: f32::INFINITY,
            padding: Insets::ZERO,
            margin: Insets::ZERO,
            gap: 0.0,
            align: Align::Center,
            align_self: None,
            justify: Justify::Start,
            clip: false,
            visible: true,
            offset: Vec2::ZERO,
            raised: false,
        }
    }
}

impl Style {
    /// A row filling its parent.
    pub fn row() -> Self {
        Self {
            direction: Axis::Row,
            width: Length::Flex(1.0),
            height: Length::Flex(1.0),
            ..Self::default()
        }
    }

    /// A column filling its parent.
    pub fn column() -> Self {
        Self {
            direction: Axis::Column,
            width: Length::Flex(1.0),
            height: Length::Flex(1.0),
            ..Self::default()
        }
    }

    /// A fixed-size node.
    pub fn fixed(width: f32, height: f32) -> Self {
        Self {
            width: Length::Fixed(width),
            height: Length::Fixed(height),
            ..Self::default()
        }
    }

    /// Sets the width.
    pub fn width(mut self, width: Length) -> Self {
        self.width = width;
        self
    }

    /// Sets the height.
    pub fn height(mut self, height: Length) -> Self {
        self.height = height;
        self
    }

    /// Sets the padding.
    pub fn padding(mut self, padding: Insets) -> Self {
        self.padding = padding;
        self
    }

    /// Sets the margin.
    pub fn margin(mut self, margin: Insets) -> Self {
        self.margin = margin;
        self
    }

    /// Sets the gap.
    pub fn gap(mut self, gap: f32) -> Self {
        self.gap = gap;
        self
    }

    /// Sets the cross-axis alignment of children.
    pub fn align(mut self, align: Align) -> Self {
        self.align = align;
        self
    }

    /// Sets this node's own cross-axis alignment.
    pub fn align_self(mut self, align: Align) -> Self {
        self.align_self = Some(align);
        self
    }

    /// Sets main-axis justification.
    pub fn justify(mut self, justify: Justify) -> Self {
        self.justify = justify;
        self
    }

    /// Sets min/max main-axis sizes for flexing.
    pub fn main_range(mut self, min: f32, max: f32) -> Self {
        self.min_main = min;
        self.max_main = max;
        self
    }

    /// Enables clipping of children.
    pub fn clip(mut self, clip: bool) -> Self {
        self.clip = clip;
        self
    }
}

/// Interaction state of a widget, passed to painting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WidgetState {
    /// The pointer is over this widget or one of its descendants.
    pub hovered: bool,
    /// The pointer is over this widget itself (not a descendant).
    pub hot: bool,
    /// The primary button was pressed on this widget and is still down over it.
    pub pressed: bool,
    /// This widget has keyboard focus.
    pub focused: bool,
    /// Focus was reached with the keyboard (show a focus ring).
    pub focus_visible: bool,
    /// The window is active.
    pub window_active: bool,
}

/// Events delivered to a widget.
#[derive(Clone, Debug, PartialEq)]
pub enum WidgetEvent {
    /// A button went down over the widget.
    PointerDown {
        /// Position (logical px, window coordinates).
        pos: Point,
        /// Button.
        button: PointerButton,
        /// 1 for single, 2 for double click, …
        click_count: u32,
        /// Modifiers.
        mods: Modifiers,
    },
    /// The pointer moved over the widget (or anywhere while it is pressed).
    PointerMove {
        /// Position.
        pos: Point,
        /// Modifiers.
        mods: Modifiers,
    },
    /// A button was released (delivered to the widget that got the press).
    PointerUp {
        /// Position.
        pos: Point,
        /// Button.
        button: PointerButton,
    },
    /// Press and release of the primary button happened on this widget
    /// (or Enter/Space while focused).
    Click,
    /// A key press while focused.
    Key(KeyEvent),
    /// Text from an input method while focused.
    Text(String),
    /// The widget gained focus.
    FocusGained {
        /// Focus came from a pointer press (rather than the keyboard).
        by_pointer: bool,
    },
    /// The widget lost focus.
    FocusLost,
    /// An editing command for a text field (context menu).
    Edit(crate::widgets::EditCommand),
}

/// What a widget reports to the application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionKind {
    /// Primary click (or keyboard activation).
    Click,
    /// Middle click.
    MiddleClick,
    /// The text of a text field changed.
    TextChanged(String),
    /// Enter was pressed in a text field.
    Submit(String),
    /// Escape was pressed in a text field.
    Cancel,
}

/// An action emitted by a widget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Action {
    /// Widget that emitted it.
    pub source: WidgetId,
    /// What happened.
    pub kind: ActionKind,
}

/// What a widget is for assistive technologies (screen readers): role,
/// name and states. Widgets report their own ([`Widget::semantics`]); the
/// application adds names for icon-only buttons and roles for containers
/// with [`crate::Ui::set_semantics`]. Nodes with no semantics are left out
/// of the accessibility tree (their children are hoisted).
#[derive(Clone, Debug, PartialEq)]
pub struct Semantics {
    /// Role.
    pub role: accesskit::Role,
    /// Accessible name.
    pub label: Option<String>,
    /// Description (tooltips, second lines).
    pub description: Option<String>,
    /// Value (text fields, counts).
    pub value: Option<String>,
    /// Placeholder of a text field.
    pub placeholder: Option<String>,
    /// Keyboard shortcut (`Ctrl+T`).
    pub shortcut: Option<String>,
    /// Disabled.
    pub disabled: bool,
    /// Selected (tabs, list rows).
    pub selected: Option<bool>,
    /// Expanded (buttons opening pop-ups, combo boxes).
    pub expanded: Option<bool>,
    /// Toggled on (bookmark star).
    pub toggled: Option<bool>,
    /// Has a pop-up.
    pub has_popup: bool,
    /// Modal (dialogs).
    pub modal: bool,
    /// The node is not exposed at all (with its subtree).
    pub hidden: bool,
}

impl Semantics {
    /// Semantics with a role.
    pub fn new(role: accesskit::Role) -> Self {
        Self {
            role,
            label: None,
            description: None,
            value: None,
            placeholder: None,
            shortcut: None,
            disabled: false,
            selected: None,
            expanded: None,
            toggled: None,
            has_popup: false,
            modal: false,
            hidden: false,
        }
    }

    /// Sets the name.
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Sets the description.
    pub fn description(mut self, text: impl Into<String>) -> Self {
        self.description = Some(text.into());
        self
    }

    /// Sets the keyboard shortcut.
    pub fn shortcut(mut self, text: impl Into<String>) -> Self {
        self.shortcut = Some(text.into());
        self
    }

    /// Fills the fields `self` leaves unset from `other` (the widget's own
    /// semantics under an application annotation).
    pub fn or(mut self, other: Semantics) -> Self {
        if self.role == accesskit::Role::Unknown {
            self.role = other.role;
        }
        self.label = self.label.or(other.label);
        self.description = self.description.or(other.description);
        self.value = self.value.or(other.value);
        self.placeholder = self.placeholder.or(other.placeholder);
        self.shortcut = self.shortcut.or(other.shortcut);
        self.disabled |= other.disabled;
        self.selected = self.selected.or(other.selected);
        self.expanded = self.expanded.or(other.expanded);
        self.toggled = self.toggled.or(other.toggled);
        self.has_popup |= other.has_popup;
        self.modal |= other.modal;
        self
    }
}

/// Context for measuring a widget.
pub struct LayoutCx<'a> {
    /// Font context for measuring text.
    pub fonts: &'a mut FontContext,
    /// Current theme.
    pub theme: &'a Theme,
}

impl Debug for LayoutCx<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayoutCx").finish_non_exhaustive()
    }
}

/// Context for painting a widget.
pub struct PaintCx<'a> {
    /// Output display list.
    pub list: &'a mut DisplayList,
    /// Font context.
    pub fonts: &'a mut FontContext,
    /// Current theme.
    pub theme: &'a Theme,
    /// The widget's rectangle.
    pub rect: Rect,
    /// Interaction state.
    pub state: WidgetState,
    /// Current time in seconds (for animations such as caret blinking).
    pub time: f64,
}

impl Debug for PaintCx<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaintCx")
            .field("rect", &self.rect)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// Context for handling an event.
pub struct EventCx<'a> {
    /// Font context.
    pub fonts: &'a mut FontContext,
    /// Current theme.
    pub theme: &'a Theme,
    /// The widget's rectangle.
    pub rect: Rect,
    /// Interaction state.
    pub state: WidgetState,
    /// Current time in seconds.
    pub time: f64,
    pub(crate) id: WidgetId,
    pub(crate) actions: &'a mut Vec<Action>,
    /// The clipboard (copy, cut, paste).
    pub clipboard: &'a mut dyn crate::clipboard::Clipboard,
    pub(crate) redraw: bool,
}

impl Debug for EventCx<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventCx")
            .field("id", &self.id)
            .field("rect", &self.rect)
            .finish_non_exhaustive()
    }
}

impl EventCx<'_> {
    /// Emits an action from this widget.
    pub fn emit(&mut self, kind: ActionKind) {
        self.actions.push(Action {
            source: self.id,
            kind,
        });
        self.redraw = true;
    }

    /// Requests a repaint.
    pub fn request_redraw(&mut self) {
        self.redraw = true;
    }

    /// The widget's id.
    pub fn id(&self) -> WidgetId {
        self.id
    }
}

/// A node's behaviour: measuring, painting and event handling.
///
/// Containers are widgets too; the tree lays out and paints children after
/// the parent's [`paint`](Widget::paint).
pub trait Widget: Debug + 'static {
    /// Intrinsic size used for [`Length::Fit`] (leaf widgets).
    fn measure(&mut self, _cx: &mut LayoutCx<'_>) -> Size {
        Size::ZERO
    }

    /// Paints the widget (before its children).
    fn paint(&mut self, _cx: &mut PaintCx<'_>) {}

    /// Paints over the children (focus rings, overlays).
    fn paint_over(&mut self, _cx: &mut PaintCx<'_>) {}

    /// Handles an event; returns `true` if consumed.
    fn event(&mut self, _cx: &mut EventCx<'_>, _event: &WidgetEvent) -> bool {
        false
    }

    /// Whether the widget receives pointer events (participates in hit testing).
    fn interactive(&self) -> bool {
        false
    }

    /// Whether the widget can take keyboard focus.
    fn focusable(&self) -> bool {
        false
    }

    /// Whether a pointer press focuses the widget (text fields). Buttons
    /// are focusable from the keyboard but a click leaves focus where it
    /// was, as in Chrome.
    fn focus_on_click(&self) -> bool {
        self.focusable()
    }

    /// Whether Tab stops at the widget (a roving tab strip has one stop:
    /// the active tab).
    fn tab_stop(&self) -> bool {
        self.focusable()
    }

    /// Role, name and states for assistive technologies.
    fn semantics(&self) -> Option<Semantics> {
        None
    }

    /// Cursor shown while hovering.
    fn cursor(&self) -> CursorKind {
        CursorKind::Default
    }

    /// Next time (seconds) the widget needs repainting while focused, for animations.
    fn next_frame(&self, _time: f64) -> Option<f64> {
        None
    }

    /// Downcasting support.
    fn as_any(&self) -> &dyn Any;

    /// Downcasting support.
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

/// Implements the `as_any` methods of [`Widget`].
#[macro_export]
macro_rules! impl_as_any {
    () => {
        fn as_any(&self) -> &dyn ::std::any::Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn ::std::any::Any {
            self
        }
    };
}
