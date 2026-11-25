//! `DOM`, `CSS` and `Overlay` (read-only): placeholder.

use serde_json::Value;

use super::super::Renderer;

/// DOM node ids handed out to the frontend.
#[derive(Debug, Default)]
pub(crate) struct NodeIds {}

impl NodeIds {
    /// Forgets every id (a new document).
    pub(crate) fn clear(&mut self) {}
}

impl Renderer {
    pub(super) fn devtools_dom(&mut self, method: &str, _params: &Value) -> super::Reply {
        Err(super::not_found(method))
    }
}
