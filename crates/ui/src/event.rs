//! Platform-independent input events (the app translates `winit` events into these).

use rustomium_gfx::{Point, Vec2};

/// A mouse/pointer button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerButton {
    /// Left button / primary touch.
    Primary,
    /// Right button.
    Secondary,
    /// Middle button / wheel click.
    Middle,
    /// Any other button.
    Other,
}

/// Keyboard modifier state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    /// Shift.
    pub shift: bool,
    /// Control.
    pub ctrl: bool,
    /// Alt / Option.
    pub alt: bool,
    /// Windows / Command / Super.
    pub meta: bool,
}

impl Modifiers {
    /// The platform "command" modifier: Cmd on macOS, Ctrl elsewhere.
    pub fn command(&self) -> bool {
        if cfg!(target_os = "macos") {
            self.meta
        } else {
            self.ctrl
        }
    }

    /// The word-navigation modifier: Option on macOS, Ctrl elsewhere.
    pub fn word(&self) -> bool {
        if cfg!(target_os = "macos") {
            self.alt
        } else {
            self.ctrl
        }
    }
}

/// Named (non-character) keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedKey {
    /// ←
    ArrowLeft,
    /// →
    ArrowRight,
    /// ↑
    ArrowUp,
    /// ↓
    ArrowDown,
    /// Home
    Home,
    /// End
    End,
    /// Backspace
    Backspace,
    /// Delete
    Delete,
    /// Enter / Return
    Enter,
    /// Escape
    Escape,
    /// Tab
    Tab,
    /// Space bar
    Space,
    /// Page Up
    PageUp,
    /// Page Down
    PageDown,
    /// F3
    F3,
    /// F5
    F5,
    /// F6
    F6,
    /// F10 (Shift+F10 opens a context menu)
    F10,
    /// F11
    F11,
    /// F12
    F12,
    /// The context menu key.
    ContextMenu,
    /// Any other named key.
    Other,
}

/// A logical key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    /// A named key.
    Named(NamedKey),
    /// A character key (layout-dependent, e.g. `"a"`, `"T"`, `"1"`).
    Character(String),
}

/// A key press.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    /// The logical key.
    pub key: Key,
    /// Modifiers held.
    pub mods: Modifiers,
    /// Text produced by the key press, if any.
    pub text: Option<String>,
    /// Whether this is an auto-repeat.
    pub repeat: bool,
}

impl KeyEvent {
    /// A key press without text.
    pub fn named(key: NamedKey, mods: Modifiers) -> Self {
        Self {
            key: Key::Named(key),
            mods,
            text: None,
            repeat: false,
        }
    }

    /// A character key press producing `text` (when no command modifier is held).
    pub fn character(text: &str, mods: Modifiers) -> Self {
        Self {
            key: Key::Character(text.to_owned()),
            mods,
            text: (!mods.ctrl && !mods.meta).then(|| text.to_owned()),
            repeat: false,
        }
    }

    /// Whether this is the character `c` (case-insensitive).
    pub fn is_char(&self, c: char) -> bool {
        matches!(&self.key, Key::Character(s) if s.chars().count() == 1 && s.chars().next().is_some_and(|k| k.eq_ignore_ascii_case(&c)))
    }
}

/// An input event in logical coordinates.
#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    /// The pointer moved.
    PointerMove(Point),
    /// A button was pressed.
    PointerDown {
        /// Position.
        pos: Point,
        /// Button.
        button: PointerButton,
    },
    /// A button was released.
    PointerUp {
        /// Position.
        pos: Point,
        /// Button.
        button: PointerButton,
    },
    /// The pointer left the window.
    PointerLeave,
    /// A key was pressed.
    Key(KeyEvent),
    /// A key was released (only forwarded to the page).
    KeyUp(KeyEvent),
    /// Modifiers changed.
    Modifiers(Modifiers),
    /// Text committed by an input method.
    Text(String),
    /// The window gained or lost focus.
    WindowFocus(bool),
    /// Mouse wheel or touchpad scrolling.
    Wheel {
        /// Pointer position.
        pos: Point,
        /// Distance to scroll content by, in logical px (positive: down/right).
        delta: Vec2,
        /// Touchpad-style precise delta (applied immediately, not animated).
        precise: bool,
    },
}

/// The mouse cursor to show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CursorKind {
    /// Arrow.
    #[default]
    Default,
    /// Hand (links, tabs are *not* this in Chrome; used sparingly).
    Pointer,
    /// I-beam.
    Text,
    /// Horizontal resize (west/east edges).
    ResizeEw,
    /// Vertical resize (north/south edges).
    ResizeNs,
    /// Diagonal resize (north-west / south-east corners).
    ResizeNwse,
    /// Diagonal resize (north-east / south-west corners).
    ResizeNesw,
    /// Crosshair (page `cursor: crosshair`).
    Crosshair,
    /// Move / all-scroll.
    Move,
    /// Not allowed / no-drop.
    NotAllowed,
    /// Busy.
    Wait,
    /// Busy in the background (arrow with spinner).
    Progress,
    /// Help (arrow with question mark).
    Help,
    /// Open hand.
    Grab,
    /// Closed hand.
    Grabbing,
    /// Zoom in.
    ZoomIn,
    /// Zoom out.
    ZoomOut,
    /// Table cell.
    Cell,
    /// Copy.
    Copy,
    /// Alias / shortcut.
    Alias,
    /// Context menu available.
    ContextMenu,
    /// Vertical I-beam.
    VerticalText,
}
