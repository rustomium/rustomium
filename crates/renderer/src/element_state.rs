//! Dynamic element state for selector matching (`:hover`, `:active`) and
//! the page cursor (CSS UI 4 `cursor`).
//!
//! The renderer tracks the element under the pointer (from layout hit
//! testing on coalesced pointer moves) and the element pressed with the
//! primary button. When either changes, the engine's style generation is
//! bumped so the next frame restyles with the new state; nothing is
//! restyled while the pointer moves within the same element.

use rustomium_dom::{Dom, NodeData, NodeId};
use rustomium_style::computed::{Cursor, StyleLookup};
use rustomium_style::matching::ElementStateProvider;

use crate::protocol::PageCursor;

/// The hovered and active elements.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ElementState {
    /// The element under the pointer (`:hover` matches it and its ancestors).
    pub(crate) hover: Option<NodeId>,
    /// The element being activated (`:active` matches it and its ancestors).
    pub(crate) active: Option<NodeId>,
}

impl ElementStateProvider for ElementState {
    fn hovered(&self) -> Option<NodeId> {
        self.hover
    }

    fn active(&self) -> Option<NodeId> {
        self.active
    }
}

/// Maps a computed `cursor` to the cursor shown, given what is under the
/// pointer (`auto`: a hand over links, an I-beam over text, else an arrow).
pub(crate) fn page_cursor(cursor: Cursor, over_text: bool, over_link: bool) -> PageCursor {
    use Cursor as C;
    use PageCursor as P;
    match cursor {
        C::Auto if over_link => P::Pointer,
        C::Auto if over_text => P::Text,
        C::Auto | C::Default => P::Default,
        C::None => P::None,
        C::ContextMenu => P::ContextMenu,
        C::Help => P::Help,
        C::Pointer => P::Pointer,
        C::Progress => P::Progress,
        C::Wait => P::Wait,
        C::Cell => P::Cell,
        C::Crosshair => P::Crosshair,
        C::Text => P::Text,
        C::VerticalText => P::VerticalText,
        C::Alias => P::Alias,
        C::Copy => P::Copy,
        C::Move | C::AllScroll => P::Move,
        C::NoDrop | C::NotAllowed => P::NotAllowed,
        C::Grab => P::Grab,
        C::Grabbing => P::Grabbing,
        C::EResize | C::WResize | C::EwResize | C::ColResize => P::ResizeEw,
        C::NResize | C::SResize | C::NsResize | C::RowResize => P::ResizeNs,
        C::NeResize | C::SwResize | C::NeswResize => P::ResizeNesw,
        C::NwResize | C::SeResize | C::NwseResize => P::ResizeNwse,
        C::ZoomIn => P::ZoomIn,
        C::ZoomOut => P::ZoomOut,
    }
}

/// The cursor for the hit node `hit` (text or element).
pub(crate) fn cursor_for_hit(
    dom: &Dom,
    styles: &impl StyleLookup,
    hit: Option<NodeId>,
    over_link: bool,
) -> PageCursor {
    let Some(hit) = hit.filter(|&h| dom.contains(h)) else {
        return PageCursor::Default;
    };
    let over_text = matches!(dom.data(hit), NodeData::Text(_));
    let element = if dom.element(hit).is_some() {
        Some(hit)
    } else {
        dom.parent_element(hit)
    };
    let cursor = element
        .and_then(|e| styles.element_styles(e))
        .map_or(Cursor::Auto, |s| s.primary.cursor);
    page_cursor(cursor, over_text, over_link)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_cursor_depends_on_content() {
        assert_eq!(page_cursor(Cursor::Auto, true, false), PageCursor::Text);
        assert_eq!(page_cursor(Cursor::Auto, true, true), PageCursor::Pointer);
        assert_eq!(page_cursor(Cursor::Auto, false, false), PageCursor::Default);
        assert_eq!(
            page_cursor(Cursor::Default, true, true),
            PageCursor::Default
        );
        assert_eq!(
            page_cursor(Cursor::ColResize, false, false),
            PageCursor::ResizeEw
        );
    }
}
