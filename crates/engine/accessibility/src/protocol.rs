//! The wire format of the web content accessibility tree (renderer →
//! browser) and of accessibility actions (browser → renderer).
//!
//! It is our own compact format rather than `accesskit::Node`: the browser
//! converts it (see [`crate::mirror`]) after validating it, so a renderer can
//! never hand AccessKit an inconsistent tree (its consumer panics on one), and
//! the IPC format does not follow AccessKit's releases.
//!
//! Coordinates are CSS px in the coordinate space of the node's document
//! (document origin, scroll offset not applied).

use rustomium_ipc::{Validate, ValidationError};
use serde::{Deserialize, Serialize};

/// Most nodes in one update.
pub const MAX_UPDATE_NODES: usize = 200_000;
/// Most children of one node.
pub const MAX_CHILDREN: usize = 100_000;
/// Longest string accepted in a node (names, values, descriptions, URLs).
pub const MAX_STRING: usize = 64 * 1024;
/// Most announcements in one update.
pub const MAX_ANNOUNCEMENTS: usize = 16;
/// Longest announcement.
pub const MAX_ANNOUNCEMENT: usize = 4 * 1024;
/// Largest coordinate accepted (CSS px).
pub const MAX_COORD: f32 = 1.0e7;

macro_rules! roles {
    ($($(#[$m:meta])* $v:ident = $s:literal,)*) => {
        /// A node's role. ARIA 1.2 roles plus the few HTML-AAM / platform
        /// roles that ARIA lacks.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[repr(u8)]
        pub enum AxRole {
            $($(#[$m])* $v,)*
        }

        impl AxRole {
            /// Every role.
            pub const ALL: &'static [AxRole] = &[$(AxRole::$v,)*];

            /// The role as `test_driver.get_computed_role()` (Chrome's
            /// `computedRole`) reports it: the ARIA role name, `""` for
            /// roles that are not ARIA roles.
            pub fn as_str(self) -> &'static str {
                match self {
                    $(AxRole::$v => $s,)*
                }
            }
        }
    };
}

roles! {
    /// `alert`
    Alert = "alert",
    /// `alertdialog`
    AlertDialog = "alertdialog",
    /// `application`
    Application = "application",
    /// `article`
    Article = "article",
    /// `banner`
    Banner = "banner",
    /// `blockquote`
    Blockquote = "blockquote",
    /// `button`
    Button = "button",
    /// `caption`
    Caption = "caption",
    /// `cell`
    Cell = "cell",
    /// `checkbox`
    Checkbox = "checkbox",
    /// `code`
    Code = "code",
    /// `columnheader`
    ColumnHeader = "columnheader",
    /// `combobox`
    Combobox = "combobox",
    /// `comment`
    Comment = "comment",
    /// `complementary`
    Complementary = "complementary",
    /// `contentinfo`
    ContentInfo = "contentinfo",
    /// `definition`
    Definition = "definition",
    /// `deletion`
    Deletion = "deletion",
    /// `dialog`
    Dialog = "dialog",
    /// `document`
    Document = "document",
    /// `emphasis`
    Emphasis = "emphasis",
    /// `feed`
    Feed = "feed",
    /// `figure`
    Figure = "figure",
    /// `form`
    Form = "form",
    /// `generic`
    Generic = "generic",
    /// `grid`
    Grid = "grid",
    /// `gridcell`
    GridCell = "gridcell",
    /// `group`
    Group = "group",
    /// `heading`
    Heading = "heading",
    /// `image` (`img`)
    Image = "image",
    /// `insertion`
    Insertion = "insertion",
    /// `link`
    Link = "link",
    /// `list`
    List = "list",
    /// `listbox`
    ListBox = "listbox",
    /// `listitem`
    ListItem = "listitem",
    /// `log`
    Log = "log",
    /// `main`
    Main = "main",
    /// `mark`
    Mark = "mark",
    /// `marquee`
    Marquee = "marquee",
    /// `math`
    Math = "math",
    /// `menu`
    Menu = "menu",
    /// `menubar`
    MenuBar = "menubar",
    /// `menuitem`
    MenuItem = "menuitem",
    /// `menuitemcheckbox`
    MenuItemCheckbox = "menuitemcheckbox",
    /// `menuitemradio`
    MenuItemRadio = "menuitemradio",
    /// `meter`
    Meter = "meter",
    /// `navigation`
    Navigation = "navigation",
    /// `none` / `presentation` (only reported for computed roles; such
    /// nodes are not in the tree)
    None = "none",
    /// `note`
    Note = "note",
    /// `option`
    Option = "option",
    /// `paragraph`
    Paragraph = "paragraph",
    /// `progressbar`
    ProgressBar = "progressbar",
    /// `radio`
    Radio = "radio",
    /// `radiogroup`
    RadioGroup = "radiogroup",
    /// `region`
    Region = "region",
    /// `row`
    Row = "row",
    /// `rowgroup`
    RowGroup = "rowgroup",
    /// `rowheader`
    RowHeader = "rowheader",
    /// `scrollbar`
    ScrollBar = "scrollbar",
    /// `search`
    Search = "search",
    /// `searchbox`
    SearchBox = "searchbox",
    /// `separator`
    Separator = "separator",
    /// `slider`
    Slider = "slider",
    /// `spinbutton`
    SpinButton = "spinbutton",
    /// `status`
    Status = "status",
    /// `strong`
    Strong = "strong",
    /// `subscript`
    Subscript = "subscript",
    /// `suggestion`
    Suggestion = "suggestion",
    /// `superscript`
    Superscript = "superscript",
    /// `switch`
    Switch = "switch",
    /// `tab`
    Tab = "tab",
    /// `table`
    Table = "table",
    /// `tablist`
    TabList = "tablist",
    /// `tabpanel`
    TabPanel = "tabpanel",
    /// `term`
    Term = "term",
    /// `textbox`
    TextBox = "textbox",
    /// `time`
    Time = "time",
    /// `timer`
    Timer = "timer",
    /// `toolbar`
    Toolbar = "toolbar",
    /// `tooltip`
    Tooltip = "tooltip",
    /// `tree`
    Tree = "tree",
    /// `treegrid`
    TreeGrid = "treegrid",
    /// `treeitem`
    TreeItem = "treeitem",
    /// The document of a frame (Chrome's `RootWebArea`).
    RootWebArea = "",
    /// A text node.
    StaticText = "",
    /// `<iframe>`, `<frame>`, `<object>`/`<embed>` showing a document.
    Iframe = "",
    /// `<br>`.
    LineBreak = "",
    /// `<dl>` (ARIA has no role; Chrome reports `list`... in its tree but
    /// `""` as computed role for `DescriptionList`).
    DescriptionList = "",
    /// `<label>`.
    Label = "",
    /// `<legend>`.
    Legend = "",
    /// `<details>`' `<summary>` (Chrome's `DisclosureTriangle`).
    Summary = "",
    /// `<video>`, `<audio>`.
    Media = "",
    /// `<canvas>`.
    Canvas = "",
    /// `<svg>` (`graphics-document`).
    GraphicsDocument = "graphics-document",
    /// `<abbr>`.
    Abbr = "",
    /// `<ruby>`.
    Ruby = "",
}

impl AxRole {
    /// The role for an ARIA role token (`role="..."`, ASCII
    /// case-insensitive), or `None` for unknown and abstract roles.
    /// `presentation` and `none` map to [`AxRole::None`]; `img` and
    /// `image` to [`AxRole::Image`].
    pub fn from_aria(token: &str) -> Option<AxRole> {
        let t = token.to_ascii_lowercase();
        match t.as_str() {
            "presentation" | "none" => return Some(AxRole::None),
            "img" | "image" => return Some(AxRole::Image),
            "directory" => return Some(AxRole::List),
            "" => return None,
            _ => {}
        }
        AxRole::ALL
            .iter()
            .copied()
            .find(|r| r.as_str() == t && *r != AxRole::Image)
    }

    /// Whether the role's name may come from its content (accname 1.2,
    /// "name from: contents").
    pub fn name_from_content(self) -> bool {
        use AxRole::*;
        matches!(
            self,
            Button
                | Cell
                | Checkbox
                | ColumnHeader
                | Comment
                | GridCell
                | Heading
                | Link
                | MenuItem
                | MenuItemCheckbox
                | MenuItemRadio
                | Option
                | Radio
                | Row
                | RowHeader
                | Suggestion
                | Switch
                | Tab
                | Tooltip
                | TreeItem
                | Label
                | Legend
                | Summary
                | Caption
                | StaticText
        )
    }

    /// Roles whose name is prohibited (ARIA 1.2: names are not computed
    /// for them, even from `aria-label`).
    pub fn name_prohibited(self) -> bool {
        use AxRole::*;
        matches!(
            self,
            Caption
                | Code
                | Deletion
                | Emphasis
                | Generic
                | Insertion
                | Paragraph
                | Strong
                | Subscript
                | Superscript
                | Time
                | Mark
                | Suggestion
                | Term
                | Definition
        )
    }

    /// Landmark roles.
    pub fn is_landmark(self) -> bool {
        use AxRole::*;
        matches!(
            self,
            Banner | Complementary | ContentInfo | Form | Main | Navigation | Region | Search
        )
    }

    /// Roles whose children are presentational (ARIA "Children
    /// Presentational: True"): their descendants are not exposed.
    pub fn children_presentational(self) -> bool {
        use AxRole::*;
        matches!(
            self,
            Button
                | Checkbox
                | Image
                | Math
                | MenuItemCheckbox
                | MenuItemRadio
                | Meter
                | Option
                | ProgressBar
                | Radio
                | ScrollBar
                | Separator
                | Slider
                | SpinButton
                | Switch
                | Tab
                | TextBox
                | SearchBox
                | Combobox
        )
    }
}

/// A tri-state toggle (`aria-checked`, `aria-pressed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AxToggle {
    /// Off.
    False,
    /// On.
    True,
    /// Indeterminate.
    Mixed,
}

/// Politeness of a live region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AxLive {
    /// `aria-live="polite"`.
    Polite,
    /// `aria-live="assertive"`.
    Assertive,
}

/// A rectangle in CSS px.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct AxRect {
    /// Left.
    pub x: f32,
    /// Top.
    pub y: f32,
    /// Width.
    pub width: f32,
    /// Height.
    pub height: f32,
}

impl AxRect {
    /// The smallest rectangle containing both.
    pub fn union(self, other: AxRect) -> AxRect {
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = (self.x + self.width).max(other.x + other.width);
        let y1 = (self.y + self.height).max(other.y + other.height);
        AxRect {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        }
    }

    fn finite(&self) -> bool {
        [self.x, self.y, self.width, self.height]
            .iter()
            .all(|v| v.is_finite() && v.abs() <= MAX_COORD)
    }
}

/// A numeric value (ranges, progress, meters, spin buttons).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct AxNumeric {
    /// Current value.
    pub value: Option<f64>,
    /// Minimum.
    pub min: Option<f64>,
    /// Maximum.
    pub max: Option<f64>,
    /// Step.
    pub step: Option<f64>,
}

/// Position of a node in a table or grid (0-based indices).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AxTableInfo {
    /// Row index of a row or cell.
    pub row_index: Option<u32>,
    /// Column index of a cell.
    pub col_index: Option<u32>,
    /// Rows spanned by a cell.
    pub row_span: Option<u32>,
    /// Columns spanned by a cell.
    pub col_span: Option<u32>,
    /// Rows of a table.
    pub row_count: Option<u32>,
    /// Columns of a table.
    pub col_count: Option<u32>,
}

/// Live region properties of a node inside (or at the root of) a live region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxLiveInfo {
    /// Politeness.
    pub live: AxLive,
    /// `aria-atomic`.
    pub atomic: bool,
}

/// Boolean states of a node (bit set).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
pub struct AxFlags(pub u32);

impl AxFlags {
    /// Can take keyboard focus.
    pub const FOCUSABLE: u32 = 1 << 0;
    /// Disabled.
    pub const DISABLED: u32 = 1 << 1;
    /// `required` / `aria-required`.
    pub const REQUIRED: u32 = 1 << 2;
    /// Invalid (constraint validation, `aria-invalid`).
    pub const INVALID: u32 = 1 << 3;
    /// Read-only.
    pub const READONLY: u32 = 1 << 4;
    /// Several options can be selected.
    pub const MULTISELECTABLE: u32 = 1 << 5;
    /// `aria-busy`.
    pub const BUSY: u32 = 1 << 6;
    /// A modal dialog.
    pub const MODAL: u32 = 1 << 7;
    /// A multi-line text field.
    pub const MULTILINE: u32 = 1 << 8;
    /// Editable text (text fields, `contenteditable`).
    pub const EDITABLE: u32 = 1 << 9;
    /// Has a pop-up (`aria-haspopup`, combo boxes, `list`).
    pub const HASPOPUP: u32 = 1 << 10;
    /// A password field (its value is masked).
    pub const PROTECTED: u32 = 1 << 11;
    /// Has a default action (click).
    pub const CLICKABLE: u32 = 1 << 12;
    /// A scroll container.
    pub const SCROLLABLE: u32 = 1 << 13;
    /// `aria-current` (any non-false value).
    pub const CURRENT: u32 = 1 << 14;
    /// Horizontal orientation (sliders, separators, scroll bars, lists).
    pub const HORIZONTAL: u32 = 1 << 15;

    /// Whether `bit` is set.
    pub fn has(self, bit: u32) -> bool {
        self.0 & bit != 0
    }

    /// Sets or clears `bit`.
    pub fn set(&mut self, bit: u32, on: bool) {
        if on {
            self.0 |= bit;
        } else {
            self.0 &= !bit;
        }
    }
}

/// One node of a content tree.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct AxNode {
    /// Id, unique within the frame's tree (the DOM node id; never 0).
    pub id: u64,
    /// Role.
    pub role: Option<AxRole>,
    /// Accessible name.
    pub name: Option<String>,
    /// Accessible description.
    pub description: Option<String>,
    /// Value (text fields, selects, `aria-valuetext`).
    pub value: Option<String>,
    /// Placeholder of a text field.
    pub placeholder: Option<String>,
    /// URL of a link.
    pub url: Option<String>,
    /// Children in order.
    pub children: Vec<u64>,
    /// Bounding box (document coordinates).
    pub bounds: Option<AxRect>,
    /// Translation applied to the descendants' coordinates (the content
    /// box of an in-process frame minus its scroll offset, in this node's
    /// document).
    pub child_offset: Option<(f32, f32)>,
    /// States.
    pub flags: AxFlags,
    /// Checked state.
    pub checked: Option<AxToggle>,
    /// Pressed state of toggle buttons.
    pub pressed: Option<AxToggle>,
    /// Expanded state.
    pub expanded: Option<bool>,
    /// Selected state.
    pub selected: Option<bool>,
    /// Heading or tree level (1-based).
    pub level: Option<u32>,
    /// Numeric value.
    pub numeric: Option<AxNumeric>,
    /// Table position.
    pub table: Option<AxTableInfo>,
    /// Live region membership.
    pub live: Option<AxLiveInfo>,
    /// An out-of-process frame shown by this node (its window id, see
    /// `docs/design-oopif.md`): the browser grafts the frame's tree here.
    pub remote_frame: Option<u64>,
    /// The element's local name (HTML tag), for platform hints and debugging.
    pub tag: Option<String>,
}

impl AxNode {
    /// A node with an id and a role.
    pub fn new(id: u64, role: AxRole) -> AxNode {
        AxNode {
            id,
            role: Some(role),
            ..AxNode::default()
        }
    }

    fn check(&self) -> Result<(), ValidationError> {
        if self.id == 0 {
            return Err(ValidationError::new("accessibility node id 0"));
        }
        if self.children.len() > MAX_CHILDREN {
            return Err(ValidationError::new("too many accessibility children"));
        }
        for s in [
            &self.name,
            &self.description,
            &self.value,
            &self.placeholder,
            &self.url,
            &self.tag,
        ]
        .into_iter()
        .flatten()
        {
            if s.len() > MAX_STRING {
                return Err(ValidationError::new("accessibility string too long"));
            }
        }
        if self.bounds.is_some_and(|b| !b.finite()) {
            return Err(ValidationError::new("bad accessibility bounds"));
        }
        if self.child_offset.is_some_and(|(x, y)| {
            !x.is_finite() || !y.is_finite() || x.abs() > MAX_COORD || y.abs() > MAX_COORD
        }) {
            return Err(ValidationError::new("bad accessibility offset"));
        }
        if let Some(n) = &self.numeric
            && [n.value, n.min, n.max, n.step]
                .iter()
                .flatten()
                .any(|v| !v.is_finite())
        {
            return Err(ValidationError::new("bad accessibility number"));
        }
        if self.level.is_some_and(|l| l > 1000) {
            return Err(ValidationError::new("bad accessibility level"));
        }
        Ok(())
    }
}

/// A text a live region asks the screen reader to speak.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxAnnouncement {
    /// The text.
    pub text: String,
    /// Politeness.
    pub live: AxLive,
}

/// An incremental update of a frame's content tree.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct AxTreeUpdate {
    /// Every node before this update is discarded (new document, or the
    /// first update after enabling).
    pub reset: bool,
    /// The root node's id.
    pub root: u64,
    /// New and changed nodes (complete nodes, not deltas). Nodes no longer
    /// reachable from the root are removed.
    pub nodes: Vec<AxNode>,
    /// The focused node (`None`: the root).
    pub focus: Option<u64>,
    /// Live region announcements.
    pub announcements: Vec<AxAnnouncement>,
}

impl Validate for AxTreeUpdate {
    fn validate(&self) -> Result<(), ValidationError> {
        if self.root == 0 {
            return Err(ValidationError::new("accessibility root id 0"));
        }
        if self.nodes.len() > MAX_UPDATE_NODES {
            return Err(ValidationError::new("too many accessibility nodes"));
        }
        if self.announcements.len() > MAX_ANNOUNCEMENTS
            || self
                .announcements
                .iter()
                .any(|a| a.text.len() > MAX_ANNOUNCEMENT)
        {
            return Err(ValidationError::new("bad accessibility announcement"));
        }
        self.nodes.iter().try_for_each(AxNode::check)
    }
}

/// An action an assistive technology asks for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AxActionKind {
    /// Move keyboard focus to the node.
    Focus,
    /// The default action (click).
    Click,
    /// Scroll the node into view.
    ScrollIntoView,
    /// Set the value of a text field or range.
    SetValue(String),
    /// Set a numeric value.
    SetNumericValue(f64),
    /// Step a range or spin button up.
    Increment,
    /// Step a range or spin button down.
    Decrement,
    /// Expand (`details`).
    Expand,
    /// Collapse.
    Collapse,
    /// Select text in a text field (character offsets into the value).
    SetSelection {
        /// Anchor (UTF-16 code units).
        anchor: u32,
        /// Focus.
        focus: u32,
    },
}

/// Messages from the browser about accessibility.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AxRequest {
    /// Start (`true`) or stop building the tree. Starting always sends a
    /// full tree ([`AxTreeUpdate::reset`]).
    Enable(bool),
    /// Perform an action on a node.
    Action {
        /// The node.
        node: u64,
        /// What to do.
        action: AxActionKind,
    },
}

impl Validate for AxRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            AxRequest::Action {
                action: AxActionKind::SetValue(v),
                ..
            } if v.len() > MAX_STRING => Err(ValidationError::new("value too long")),
            AxRequest::Action {
                action: AxActionKind::SetNumericValue(v),
                ..
            } if !v.is_finite() => Err(ValidationError::new("bad value")),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aria_tokens() {
        assert_eq!(AxRole::from_aria("Button"), Some(AxRole::Button));
        assert_eq!(AxRole::from_aria("img"), Some(AxRole::Image));
        assert_eq!(AxRole::from_aria("presentation"), Some(AxRole::None));
        assert_eq!(AxRole::from_aria("widget"), None, "abstract");
        assert_eq!(AxRole::from_aria("bogus"), None);
        assert_eq!(AxRole::Image.as_str(), "image");
        assert_eq!(AxRole::from_aria("image"), Some(AxRole::Image));
    }

    #[test]
    fn validation() {
        let mut u = AxTreeUpdate {
            root: 1,
            nodes: vec![AxNode::new(1, AxRole::RootWebArea)],
            ..AxTreeUpdate::default()
        };
        assert!(u.validate().is_ok());
        u.nodes[0].name = Some("x".repeat(MAX_STRING + 1));
        assert!(u.validate().is_err());
        u.nodes[0].name = None;
        u.nodes[0].bounds = Some(AxRect {
            x: f32::NAN,
            ..AxRect::default()
        });
        assert!(u.validate().is_err());
        u.nodes[0].bounds = None;
        u.nodes.push(AxNode::default());
        assert!(u.validate().is_err(), "id 0");
        u.nodes.pop();
        u.root = 0;
        assert!(u.validate().is_err());
    }

    #[test]
    fn roundtrip() {
        let mut n = AxNode::new(7, AxRole::Heading);
        n.level = Some(2);
        n.name = Some("Title".into());
        n.children = vec![8, 9];
        let bytes = postcard::to_stdvec(&n).unwrap();
        let back: AxNode = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(n, back);
    }
}
