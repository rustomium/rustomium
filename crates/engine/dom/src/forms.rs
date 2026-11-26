//! Internal state of form-associated elements (HTML §4.10).
//!
//! The DOM only stores the raw per-element slots the HTML Standard gives
//! form controls (value and its dirty flag, checkedness and its dirty flag,
//! option selectedness, the selection, the custom validity error message);
//! their semantics (value sanitization, radio groups, the selectedness
//! setting algorithm, validation, submission) live in `rustomium-forms`.
//!
//! State is created lazily: an element without an entry behaves like a
//! control whose dirty flags are all unset, so its value and checkedness
//! follow its content attributes. Every mutable access bumps the DOM
//! version, so layout and style caches see the change.
//!
//! Cloning an element copies its state (the "cloning steps" of `input`,
//! `textarea` and `option`); freeing a node drops it.

use std::collections::HashMap;
use std::sync::Arc;

use crate::node::{Dom, NodeId};

/// Direction of a text selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectionDirection {
    /// `"none"` (also reported as `"forward"` on platforms without it).
    #[default]
    None,
    /// `"forward"`: the caret is at the end.
    Forward,
    /// `"backward"`: the caret is at the start.
    Backward,
}

/// A text control's selection, as byte offsets into its current value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TextSelection {
    /// Start (inclusive), a char boundary.
    pub start: usize,
    /// End (exclusive), a char boundary, `>= start`.
    pub end: usize,
    /// Which end holds the caret.
    pub direction: SelectionDirection,
}

impl TextSelection {
    /// A collapsed selection (a caret) at `offset`.
    pub fn caret(offset: usize) -> Self {
        TextSelection {
            start: offset,
            end: offset,
            direction: SelectionDirection::None,
        }
    }

    /// Whether the selection is collapsed.
    pub fn is_collapsed(&self) -> bool {
        self.start == self.end
    }

    /// The caret position (the moving end).
    pub fn focus(&self) -> usize {
        if self.direction == SelectionDirection::Backward {
            self.start
        } else {
            self.end
        }
    }

    /// The fixed end.
    pub fn anchor(&self) -> usize {
        if self.direction == SelectionDirection::Backward {
            self.end
        } else {
            self.start
        }
    }
}

/// A file selected in an `<input type=file>` (HTML "selected files"): the
/// browser read it on the user's behalf and handed its contents over; the
/// renderer never opens files itself.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SelectedFile {
    /// The file name (no directories).
    pub name: String,
    /// The MIME type guessed from the extension (may be empty).
    pub mime: String,
    /// Last modification time in ms since the epoch.
    pub last_modified_ms: i64,
    /// The path relative to the chosen directory (`webkitdirectory`;
    /// empty otherwise).
    pub relative_path: String,
    /// The contents.
    pub data: Arc<[u8]>,
}

/// What a media element's controls show (`<audio controls>`,
/// `<video controls>`) and how a `<video>` paints and lays out: a copy of
/// the element's state that the bindings keep current, for painting.
/// Without `controls` only the video fields (and `paused`) are kept
/// current, so playback does not change the DOM every `timeupdate`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MediaUi {
    /// `paused`.
    pub paused: bool,
    /// `currentTime` when the copy was made (it is refreshed with every
    /// `timeupdate`).
    pub current_time: f64,
    /// `duration` (NaN: unknown yet, infinite: a stream).
    pub duration: f64,
    /// `volume`.
    pub volume: f64,
    /// `muted`.
    pub muted: bool,
    /// The end of the buffered range containing the current time.
    pub buffered_end: f64,
    /// The element has an error.
    pub error: bool,
    /// `<video>`: the player showing its frames (the renderer's player key;
    /// 0: none yet).
    pub player: u64,
    /// `<video>`: `videoWidth` × `videoHeight` ((0, 0): not known).
    pub video: (u32, u32),
    /// `<video>`: the element represents its poster frame (HTML's show
    /// poster flag, or no frame yet).
    pub poster: bool,
}

/// The internal slots of one form-associated element.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ControlState {
    /// The value of an `input` / `textarea` whose dirty value flag is set
    /// (`None`: not dirty, the value follows the default value).
    pub value: Option<String>,
    /// The checkedness of an `input` whose dirty checkedness flag is set.
    pub checked: Option<bool>,
    /// `input.indeterminate`.
    pub indeterminate: bool,
    /// The selectedness of an `option` whose dirtiness is set.
    pub selected: Option<bool>,
    /// The text selection (byte offsets into the current value); `None`
    /// puts the caret at the end of the value.
    pub selection: Option<TextSelection>,
    /// The custom validity error message (`setCustomValidity`).
    pub custom_validity: String,
    /// The user interacted with the control (for `:user-invalid`).
    pub user_interacted: bool,
    /// Scroll offset of the control's contents (text fields, text areas,
    /// list boxes) in CSS px.
    pub scroll: (f32, f32),
    /// The selected files of an `<input type=file>`.
    pub files: Vec<SelectedFile>,
    /// Bumped whenever [`ControlState::files`] changes (scripts cache
    /// their `FileList` by it).
    pub files_version: u64,
    /// A media element's state for its controls.
    pub media: Option<MediaUi>,
    /// A `<video>`'s text track cues shown now, as plain text lines (the
    /// active cues of its showing subtitles and captions, in order).
    pub captions: Vec<String>,
}

/// Per-element form state, keyed by node (boxed so that DOMs without
/// form state stay small).
#[derive(Debug, Default, Clone)]
#[allow(clippy::box_collection)]
pub(crate) struct FormStates {
    map: Option<Box<HashMap<NodeId, ControlState>>>,
}

impl FormStates {
    pub(crate) fn remove(&mut self, id: NodeId) -> Option<ControlState> {
        self.map.as_mut().filter(|m| !m.is_empty())?.remove(&id)
    }

    fn get(&self, id: NodeId) -> Option<&ControlState> {
        self.map.as_ref()?.get(&id)
    }

    fn entry(&mut self, id: NodeId) -> &mut ControlState {
        self.map
            .get_or_insert_with(Default::default)
            .entry(id)
            .or_default()
    }
}

impl Dom {
    /// The form state of `id`, if any was ever written.
    pub fn control_state(&self, id: NodeId) -> Option<&ControlState> {
        self.forms.get(id)
    }

    /// The form state of `id` for writing (created on first use). Logged
    /// as a change of `id`'s data (like an attribute change).
    pub fn control_state_mut(&mut self, id: NodeId) -> &mut ControlState {
        self.record_data_change(id);
        self.forms.entry(id)
    }

    /// Drops the form state of `id` (back to "nothing dirty").
    pub fn clear_control_state(&mut self, id: NodeId) {
        if self.forms.remove(id).is_some() {
            self.record_data_change(id);
        }
    }

    /// Copies the form state of `from` to `to` (cloning steps).
    pub(crate) fn copy_control_state(&mut self, from: NodeId, to: NodeId) {
        if let Some(s) = self.forms.get(from).cloned() {
            *self.forms.entry(to) = s;
        }
    }
}
