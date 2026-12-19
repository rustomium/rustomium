//! Retained-mode widget toolkit and the Chrome-like browser shell.
//!
//! - [`Ui`] owns a tree of [`Widget`]s with a small flexbox-like layout
//!   ([`Style`]: fixed/flex/fit sizes, rows and columns, padding, gaps,
//!   alignment), hit testing, hover/pressed/focus state, keyboard focus
//!   traversal and input dispatch. Painting produces a
//!   [`rustomium_gfx::DisplayList`].
//! - [`theme`] holds the design tokens (light/dark palettes, accent colour,
//!   sizes, type scale); [`icons`] our own vector icon set.
//! - [`widgets`] has the basic widgets (panel, label, icon, button, text field).
//! - [`shell`] builds the browser window UI: tab strip (in the title bar when
//!   custom decorations are used), toolbar with omnibox, and the content area.
//! - [`tab_drag`] has the geometry of dragging tabs (reorder, tear-off,
//!   drop into another window's strip).
//!
//! This crate depends only on `rustomium-gfx` and `rustomium-text`.

#![forbid(unsafe_code)]

mod access;
pub mod clipboard;
mod content;
mod event;
pub mod icons;
pub mod shell;
pub mod tab_drag;
pub mod theme;
mod tree;
mod widget;
pub mod widgets;

pub use access::UI_NODE_BASE;
pub use accesskit;
pub use clipboard::{Clipboard, MemoryClipboard};
pub use content::PageView;
pub use event::{CursorKind, InputEvent, Key, KeyEvent, Modifiers, NamedKey, PointerButton};
pub use shell::{
    AutofillItem, BOOKMARKS_BAR_HEIGHT, BookmarkCommand, BookmarkEditorView, BookmarkFolder,
    BookmarkItem, BrowserShell, DetachedTab, DownloadCommand, DownloadItemState, DownloadItemView,
    Favicon, FieldMenuAction, MAX_SUGGESTIONS, MenuCommand, OMNIBOX_DEBOUNCE, OmniboxQuery,
    OmniboxSuggestion, PagePromptView, PasswordPromptCommand, PasswordPromptView, PdfAction,
    PdfState, PromptAnswer, PromptButton, PromptField, ResizeEdge, ScreenshotOptions,
    ShellAccessTree, ShellCommand, ShellOptions, SuggestionKind, TabAudio, TabInfo, TouchPhase,
    WindowRegion, render_screenshot, render_shell, render_shell_with_videos,
};
pub use theme::{Theme, ThemeMode};
pub use tree::Ui;
pub use widget::{
    Action, ActionKind, Align, Axis, EventCx, Justify, LayoutCx, Length, PaintCx, Semantics, Style,
    Widget, WidgetEvent, WidgetId, WidgetState,
};
