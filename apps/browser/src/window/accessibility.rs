//! Accessibility of a browser window (FEA-020, `docs/design-accessibility.md`):
//! the AccessKit adapter (UI Automation, AT-SPI, NSAccessibility), the
//! tree of the shell's controls, the content trees of the tabs' frames
//! grafted under the content area as AccessKit subtrees, live-region
//! announcements, and actions from assistive technologies routed to the
//! shell or to a frame's renderer.
//!
//! Renderers build nothing until an assistive technology asked for the
//! tree ([`AxEvent::Activate`]); their updates are validated and repaired
//! in a [`Mirror`] per frame before anything reaches AccessKit (its
//! consumer panics on inconsistent trees).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use accesskit::{
    Action, ActionData, ActionRequest, Affine, Live, Node, NodeId, Rect, Role, Toggled, TreeId,
    TreeInfo, TreeUpdate, Uuid,
};
use rustomium_accessibility::AxAnnouncement;
use rustomium_accessibility::mirror::Mirror;
use rustomium_accessibility::protocol::{AxActionKind, AxFlags, AxLive, AxNode, AxRole, AxToggle};
use rustomium_renderer::Waker;
use rustomium_ui::ShellAccessTree;

/// The window node.
pub(crate) const WINDOW_NODE: NodeId = NodeId(1);
/// Announcer nodes for live regions (polite, assertive).
const POLITE_NODE: NodeId = NodeId(2);
const ASSERTIVE_NODE: NodeId = NodeId(3);
/// The graft node of the active tab's main frame.
pub(crate) const PAGE_GRAFT: NodeId = NodeId(4);

/// What the platform adapter reported (from any thread).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AxEvent {
    /// An assistive technology asked for the tree.
    Activate,
    /// An action.
    Action(ActionRequest),
    /// The assistive technology went away.
    Deactivate,
}

type Queue = Arc<Mutex<Vec<AxEvent>>>;

struct Handler {
    queue: Queue,
    waker: Waker,
}

impl Handler {
    fn push(&self, e: AxEvent) {
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(e);
        (self.waker)();
    }
}

impl accesskit::ActivationHandler for Handler {
    fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
        self.push(AxEvent::Activate);
        None
    }
}

impl accesskit::ActionHandler for Handler {
    fn do_action(&mut self, request: ActionRequest) {
        self.push(AxEvent::Action(request));
    }
}

impl accesskit::DeactivationHandler for Handler {
    fn deactivate_accessibility(&mut self) {
        self.push(AxEvent::Deactivate);
    }
}

/// A frame's content tree: `(tab id, None)` for a main frame,
/// `(tab id, Some(window id))` for an out-of-process frame.
pub(crate) type FrameKey = (u64, Option<u64>);

#[derive(Debug)]
struct Subtree {
    tree: TreeId,
    mirror: Mirror,
    /// AccessKit has this subtree (it is grafted and was pushed).
    pushed: bool,
    /// Nodes to push (new, changed or repaired since the last push).
    pending: HashSet<u64>,
}

/// The parts of a window the tree is built from.
#[derive(Debug)]
pub(crate) struct WindowView {
    /// The shell's nodes.
    pub(crate) shell: ShellAccessTree,
    /// The window title.
    pub(crate) title: String,
    /// Device pixels per logical px.
    pub(crate) scale: f64,
    /// The content area (logical px).
    pub(crate) content: rustomium_gfx::Rect,
    /// The active tab and its composited scroll offset.
    pub(crate) active_tab: Option<(u64, (f32, f32))>,
    /// Scroll offsets of the active tab's out-of-process frames.
    pub(crate) frame_scrolls: HashMap<u64, (f32, f32)>,
}

/// Builds AccessKit updates from the shell and the frames' mirrors
/// (platform-independent, unit-tested).
#[derive(Debug, Default)]
pub(crate) struct Stitcher {
    sent: HashMap<NodeId, Node>,
    focus: Option<NodeId>,
    subtrees: HashMap<FrameKey, Subtree>,
    grafted: Option<FrameKey>,
    next_tree: u64,
    announcement: [Option<String>; 2],
    pending_announcements: Vec<AxAnnouncement>,
}

/// Rounds a renderer string for AccessKit.
fn rect(r: rustomium_accessibility::AxRect) -> Rect {
    Rect {
        x0: f64::from(r.x),
        y0: f64::from(r.y),
        x1: f64::from(r.x + r.width),
        y1: f64::from(r.y + r.height),
    }
}

/// The AccessKit role of a content role.
pub(crate) fn role(r: Option<AxRole>, n: &AxNode) -> Role {
    use AxRole as A;
    let editable = n.flags.has(AxFlags::EDITABLE);
    match r.unwrap_or(A::Generic) {
        A::Alert => Role::Alert,
        A::AlertDialog => Role::AlertDialog,
        A::Application => Role::Application,
        A::Article => Role::Article,
        A::Banner => Role::Banner,
        A::Blockquote => Role::Blockquote,
        A::Button => Role::Button,
        A::Caption => Role::Caption,
        A::Cell => Role::Cell,
        A::Checkbox => Role::CheckBox,
        A::Code => Role::Code,
        A::ColumnHeader => Role::ColumnHeader,
        A::Combobox if editable => Role::EditableComboBox,
        A::Combobox => Role::ComboBox,
        A::Comment => Role::Comment,
        A::Complementary => Role::Complementary,
        A::ContentInfo => Role::ContentInfo,
        A::Definition => Role::Definition,
        A::Deletion => Role::ContentDeletion,
        A::Dialog => Role::Dialog,
        A::Document => Role::Document,
        A::Emphasis => Role::Emphasis,
        A::Feed => Role::Feed,
        A::Figure => Role::Figure,
        A::Form => Role::Form,
        A::Generic => Role::GenericContainer,
        A::Grid => Role::Grid,
        A::GridCell => Role::GridCell,
        A::Group => Role::Group,
        A::Heading => Role::Heading,
        A::Image => Role::Image,
        A::Insertion => Role::ContentInsertion,
        A::Link => Role::Link,
        A::List => Role::List,
        A::ListBox => Role::ListBox,
        A::ListItem => Role::ListItem,
        A::Log => Role::Log,
        A::Main => Role::Main,
        A::Mark => Role::Mark,
        A::Marquee => Role::Marquee,
        A::Math => Role::Math,
        A::Menu => Role::Menu,
        A::MenuBar => Role::MenuBar,
        A::MenuItem => Role::MenuItem,
        A::MenuItemCheckbox => Role::MenuItemCheckBox,
        A::MenuItemRadio => Role::MenuItemRadio,
        A::Meter => Role::Meter,
        A::Navigation => Role::Navigation,
        A::None => Role::GenericContainer,
        A::Note => Role::Note,
        A::Option => Role::ListBoxOption,
        A::Paragraph => Role::Paragraph,
        A::ProgressBar => Role::ProgressIndicator,
        A::Radio => Role::RadioButton,
        A::RadioGroup => Role::RadioGroup,
        A::Region => Role::Region,
        A::Row => Role::Row,
        A::RowGroup => Role::RowGroup,
        A::RowHeader => Role::RowHeader,
        A::ScrollBar => Role::ScrollBar,
        A::Search => Role::Search,
        A::SearchBox => Role::SearchInput,
        A::Separator => Role::Splitter,
        A::Slider => Role::Slider,
        A::SpinButton => Role::SpinButton,
        A::Status => Role::Status,
        A::Strong => Role::Strong,
        A::Subscript | A::Superscript => Role::GenericContainer,
        A::Suggestion => Role::Suggestion,
        A::Switch => Role::Switch,
        A::Tab => Role::Tab,
        A::Table => Role::Table,
        A::TabList => Role::TabList,
        A::TabPanel => Role::TabPanel,
        A::Term => Role::Term,
        A::TextBox if n.flags.has(AxFlags::MULTILINE) => Role::MultilineTextInput,
        A::TextBox if n.flags.has(AxFlags::PROTECTED) => Role::PasswordInput,
        A::TextBox => Role::TextInput,
        A::Time => Role::Time,
        A::Timer => Role::Timer,
        A::Toolbar => Role::Toolbar,
        A::Tooltip => Role::Tooltip,
        A::Tree => Role::Tree,
        A::TreeGrid => Role::TreeGrid,
        A::TreeItem => Role::TreeItem,
        A::RootWebArea => Role::RootWebArea,
        A::StaticText => Role::Label,
        A::Iframe => Role::Iframe,
        A::LineBreak => Role::LineBreak,
        A::DescriptionList => Role::DescriptionList,
        A::Label => Role::Label,
        A::Legend => Role::Legend,
        A::Summary => Role::DisclosureTriangle,
        A::Media => Role::Video,
        A::Canvas => Role::Canvas,
        A::GraphicsDocument => Role::GraphicsDocument,
        A::Abbr => Role::Abbr,
        A::Ruby => Role::Ruby,
    }
}

fn toggled(t: AxToggle) -> Toggled {
    match t {
        AxToggle::False => Toggled::False,
        AxToggle::True => Toggled::True,
        AxToggle::Mixed => Toggled::Mixed,
    }
}

/// Converts a validated content node. `graft`: the subtree of the
/// out-of-process frame it shows, when that is pushed with this update.
pub(crate) fn convert(n: &AxNode, graft: Option<TreeId>, frame_scroll: (f32, f32)) -> Node {
    let r = role(n.role, n);
    let mut node = Node::new(r);
    if r == Role::Label {
        // AccessKit reads a label's text from its value.
        if let Some(t) = n.name.as_ref().or(n.value.as_ref()) {
            node.set_value(t.as_str());
        }
    } else {
        if let Some(t) = &n.name {
            node.set_label(t.as_str());
        }
        if let Some(v) = &n.value {
            node.set_value(v.as_str());
        }
    }
    if let Some(d) = &n.description {
        node.set_description(d.as_str());
    }
    if let Some(p) = &n.placeholder {
        node.set_placeholder(p.as_str());
    }
    if let Some(u) = &n.url {
        node.set_url(u.as_str());
    }
    if let Some(t) = &n.tag {
        node.set_html_tag(t.as_str());
    }
    if let Some(b) = n.bounds {
        node.set_bounds(rect(b));
    }
    match (graft, n.child_offset) {
        (Some(tree), offset) => {
            node.set_tree_id(tree);
            let (x, y) = offset.unwrap_or((0.0, 0.0));
            node.set_transform(Affine::translate((
                f64::from(x - frame_scroll.0),
                f64::from(y - frame_scroll.1),
            )));
        }
        (None, Some((x, y))) => {
            node.set_children(n.children.iter().map(|&c| NodeId(c)).collect::<Vec<_>>());
            node.set_transform(Affine::translate((f64::from(x), f64::from(y))));
        }
        (None, None) => {
            node.set_children(n.children.iter().map(|&c| NodeId(c)).collect::<Vec<_>>());
        }
    }
    let f = n.flags;
    if f.has(AxFlags::DISABLED) {
        node.set_disabled();
    }
    if f.has(AxFlags::REQUIRED) {
        node.set_required();
    }
    if f.has(AxFlags::INVALID) {
        node.set_invalid(accesskit::Invalid::True);
    }
    if f.has(AxFlags::READONLY) {
        node.set_read_only();
    }
    if f.has(AxFlags::MULTISELECTABLE) {
        node.set_multiselectable();
    }
    if f.has(AxFlags::BUSY) {
        node.set_busy();
    }
    if f.has(AxFlags::MODAL) {
        node.set_modal();
    }
    if f.has(AxFlags::HASPOPUP) {
        node.set_has_popup(if r == Role::ComboBox || r == Role::EditableComboBox {
            accesskit::HasPopup::Listbox
        } else {
            accesskit::HasPopup::Menu
        });
    }
    if f.has(AxFlags::CURRENT) {
        node.set_aria_current(accesskit::AriaCurrent::True);
    }
    if matches!(
        r,
        Role::Slider | Role::Splitter | Role::ScrollBar | Role::TabList
    ) {
        node.set_orientation(if f.has(AxFlags::HORIZONTAL) {
            accesskit::Orientation::Horizontal
        } else {
            accesskit::Orientation::Vertical
        });
    }
    if let Some(c) = n.checked {
        node.set_toggled(toggled(c));
    }
    if let Some(p) = n.pressed {
        node.set_toggled(toggled(p));
    }
    if let Some(e) = n.expanded {
        node.set_expanded(e);
    }
    if let Some(s) = n.selected {
        node.set_selected(s);
    }
    if let Some(l) = n.level {
        node.set_level(l as usize);
    }
    if let Some(num) = n.numeric {
        if let Some(v) = num.value {
            node.set_numeric_value(v);
        }
        if let Some(v) = num.min {
            node.set_min_numeric_value(v);
        }
        if let Some(v) = num.max {
            node.set_max_numeric_value(v);
        }
        if let Some(v) = num.step {
            node.set_numeric_value_step(v);
        }
    }
    if let Some(t) = n.table {
        if let Some(v) = t.row_index {
            node.set_row_index(v as usize);
        }
        if let Some(v) = t.col_index {
            node.set_column_index(v as usize);
        }
        if let Some(v) = t.row_span {
            node.set_row_span(v as usize);
        }
        if let Some(v) = t.col_span {
            node.set_column_span(v as usize);
        }
        if let Some(v) = t.row_count {
            node.set_row_count(v as usize);
        }
        if let Some(v) = t.col_count {
            node.set_column_count(v as usize);
        }
    }
    if let Some(l) = n.live {
        node.set_live(match l.live {
            AxLive::Polite => Live::Polite,
            AxLive::Assertive => Live::Assertive,
        });
        if l.atomic {
            node.set_live_atomic();
        }
    }
    // Actions.
    if f.has(AxFlags::FOCUSABLE) {
        node.add_action(Action::Focus);
    }
    if f.has(AxFlags::CLICKABLE) {
        node.add_action(Action::Click);
    }
    node.add_action(Action::ScrollIntoView);
    if f.has(AxFlags::EDITABLE) {
        node.add_action(Action::SetValue);
        node.add_action(Action::SetTextSelection);
    }
    if matches!(r, Role::Slider | Role::SpinButton) && !f.has(AxFlags::DISABLED) {
        node.add_action(Action::Increment);
        node.add_action(Action::Decrement);
        node.add_action(Action::SetValue);
    }
    if n.expanded.is_some() && matches!(n.role, Some(AxRole::Summary) | Some(AxRole::Group)) {
        node.add_action(if n.expanded == Some(true) {
            Action::Collapse
        } else {
            Action::Expand
        });
    }
    node
}

impl Stitcher {
    /// Forgets what AccessKit has (a new activation).
    pub(crate) fn reset(&mut self) {
        self.sent.clear();
        self.focus = None;
        self.grafted = None;
        for s in self.subtrees.values_mut() {
            s.pushed = false;
            s.pending.clear();
        }
    }

    /// Drops everything (deactivated).
    pub(crate) fn clear(&mut self) {
        self.reset();
        self.subtrees.clear();
        self.pending_announcements.clear();
    }

    /// Drops the trees of a tab that closed or moved to another window.
    pub(crate) fn remove_tab(&mut self, tab: u64) {
        self.subtrees.retain(|k, _| k.0 != tab);
        if self.grafted.is_some_and(|g| g.0 == tab) {
            self.grafted = None;
        }
    }

    /// Applies a renderer's update to the frame's mirror.
    pub(crate) fn content_update(
        &mut self,
        key: FrameKey,
        update: rustomium_accessibility::AxTreeUpdate,
    ) {
        let next = &mut self.next_tree;
        let s = self.subtrees.entry(key).or_insert_with(|| {
            *next += 1;
            Subtree {
                tree: TreeId(Uuid::from_u64_pair(0x7275_7374_6f6d_6975, *next)),
                mirror: Mirror::new(),
                pushed: false,
                pending: HashSet::new(),
            }
        });
        match s.mirror.apply(update) {
            Ok(applied) => {
                if applied.root_changed && s.pushed {
                    // A new root: push the whole tree again (AccessKit
                    // drops the old root's nodes).
                    s.pending.clear();
                    s.pending.extend(s.mirror.all());
                } else {
                    s.pending.extend(applied.changed);
                }
                self.pending_announcements.extend(applied.announcements);
            }
            Err(e) => {
                eprintln!(
                    "rustomium: accessibility tree of tab {} dropped: {e:?}",
                    key.0
                );
                s.mirror.clear();
                s.pending.clear();
            }
        }
        // Nodes that left the tree must not be pushed.
        let mirror = &s.mirror;
        s.pending.retain(|id| mirror.node(*id).is_some());
    }

    /// The tabs with trees.
    pub(crate) fn tabs(&self) -> Vec<u64> {
        let mut t: Vec<u64> = self.subtrees.keys().map(|k| k.0).collect();
        t.sort_unstable();
        t.dedup();
        t
    }

    /// The subtree of a frame (tests, action routing).
    pub(crate) fn frame_of_tree(&self, tree: TreeId) -> Option<FrameKey> {
        self.subtrees
            .iter()
            .find(|(_, s)| s.tree == tree)
            .map(|(k, _)| *k)
    }

    fn pushable(&self, key: FrameKey) -> bool {
        self.subtrees
            .get(&key)
            .is_some_and(|s| !s.mirror.is_empty())
    }

    /// The window's updates for AccessKit, in the order they must be applied.
    pub(crate) fn updates(&mut self, view: WindowView) -> Vec<TreeUpdate> {
        let mut out = Vec::new();
        let active_main = view.active_tab.map(|(t, _)| (t, None));
        let graft = active_main.filter(|&k| self.pushable(k));
        if graft != self.grafted {
            // AccessKit removes the subtree of a graft that changed.
            if let Some(old) = self.grafted
                && let Some(s) = self.subtrees.get_mut(&old)
            {
                s.pushed = false;
            }
            // Out-of-process frames under the old graft go with it.
            for (k, s) in &mut self.subtrees {
                if k.1.is_some() && Some(k.0) != active_main.map(|m| m.0) {
                    s.pushed = false;
                }
            }
            self.grafted = graft;
        }
        // Root tree.
        let mut nodes: Vec<(NodeId, Node)> = Vec::new();
        let mut window = Node::new(Role::Window);
        window.set_label(view.title.as_str());
        window.set_transform(Affine::scale(view.scale));
        let mut top = view.shell.top.clone();
        top.push(POLITE_NODE);
        top.push(ASSERTIVE_NODE);
        window.set_children(top);
        nodes.push((WINDOW_NODE, window));
        for a in std::mem::take(&mut self.pending_announcements) {
            let slot = usize::from(a.live == AxLive::Assertive);
            // The same text again must still change the node.
            let mut text = a.text;
            if self.announcement[slot].as_deref() == Some(text.as_str()) {
                text.push('\u{a0}');
            }
            self.announcement[slot] = Some(text);
        }
        for (slot, (id, live)) in [
            (POLITE_NODE, Live::Polite),
            (ASSERTIVE_NODE, Live::Assertive),
        ]
        .into_iter()
        .enumerate()
        {
            let mut n = Node::new(Role::Label);
            n.set_live(live);
            n.set_bounds(Rect::new(0.0, 0.0, 1.0, 1.0));
            if let Some(t) = &self.announcement[slot] {
                n.set_value(t.as_str());
            }
            nodes.push((id, n));
        }
        for (id, mut n) in view.shell.nodes {
            if id == view.shell.content && graft.is_some() {
                let mut children = vec![PAGE_GRAFT];
                children.extend(n.children().iter().copied());
                n.set_children(children);
            }
            nodes.push((id, n));
        }
        if let (Some(key), Some((_, scroll))) = (graft, view.active_tab)
            && let Some(s) = self.subtrees.get(&key)
        {
            let mut g = Node::new(Role::GenericContainer);
            g.set_tree_id(s.tree);
            let c = view.content;
            let (sx, sy) = (f64::from(scroll.0), f64::from(scroll.1));
            g.set_transform(Affine::translate((
                f64::from(c.x0) - sx,
                f64::from(c.y0) - sy,
            )));
            g.set_bounds(Rect::new(
                sx,
                sy,
                sx + f64::from(c.width()),
                sy + f64::from(c.height()),
            ));
            nodes.push((PAGE_GRAFT, g));
        }
        // Focus: a shell widget, else the page (through the graft once its
        // subtree exists), else the content area.
        let subtree_ready = graft.is_some_and(|k| self.subtrees.get(&k).is_some_and(|s| s.pushed));
        let wants_page = view.shell.focus.is_none() && graft.is_some();
        // A focused widget without a node (no semantics) cannot be the
        // focus: AccessKit requires a node of the tree.
        let shell_focus = view
            .shell
            .focus
            .filter(|f| nodes.iter().any(|(id, _)| id == f));
        let focus = shell_focus.unwrap_or(if wants_page && subtree_ready {
            PAGE_GRAFT
        } else {
            view.shell.content
        });
        let present: HashSet<NodeId> = nodes.iter().map(|(id, _)| *id).collect();
        self.sent.retain(|id, _| present.contains(id));
        let changed: Vec<(NodeId, Node)> = nodes
            .into_iter()
            .filter(|(id, n)| self.sent.get(id) != Some(n))
            .collect();
        if !changed.is_empty() || self.focus != Some(focus) || self.sent.is_empty() {
            for (id, n) in &changed {
                self.sent.insert(*id, n.clone());
            }
            out.push(TreeUpdate {
                nodes: changed,
                tree: Some(TreeInfo {
                    root: WINDOW_NODE,
                    toolkit_name: Some("rustOmium".into()),
                    toolkit_version: Some(env!("CARGO_PKG_VERSION").into()),
                }),
                tree_id: TreeId::ROOT,
                focus,
            });
            self.focus = Some(focus);
        }
        if graft.is_none() {
            self.sent.remove(&PAGE_GRAFT);
        }
        // Subtrees: the main frame, then out-of-process frames whose graft
        // node is in a pushed subtree.
        let Some(main) = graft else { return out };
        let tab = main.0;
        let mut order = vec![main];
        let mut frames: Vec<FrameKey> = self
            .subtrees
            .keys()
            .filter(|k| k.0 == tab && k.1.is_some())
            .copied()
            .collect();
        frames.sort();
        // Embedders first: repeat until no frame can be placed.
        let mut placed: HashSet<FrameKey> = HashSet::from([main]);
        loop {
            let mut progress = false;
            for &f in &frames {
                if placed.contains(&f) || !self.pushable(f) {
                    continue;
                }
                let window = f.1.expect("frame key");
                let embedder = placed.iter().copied().find(|e| {
                    self.subtrees.get(e).is_some_and(|s| {
                        s.mirror.all().iter().any(|&id| {
                            s.mirror
                                .node(id)
                                .is_some_and(|n| n.remote_frame == Some(window))
                        })
                    })
                });
                if embedder.is_some() {
                    placed.insert(f);
                    order.push(f);
                    progress = true;
                }
            }
            if !progress {
                break;
            }
        }
        let grafts: HashMap<u64, TreeId> = order
            .iter()
            .filter_map(|k| Some((k.1?, self.subtrees.get(k)?.tree)))
            .collect();
        for key in order {
            let frame_trees = &grafts;
            let pushed_now: HashSet<u64> = frame_trees.keys().copied().collect();
            let s = self.subtrees.get_mut(&key).expect("listed");
            let full = !s.pushed;
            let ids: Vec<u64> = if full {
                s.mirror.all()
            } else {
                s.pending.iter().copied().collect()
            };
            // Graft nodes of frames that appeared since: re-send them.
            let mut ids = ids;
            if !full {
                for id in s.mirror.all() {
                    if let Some(w) = s.mirror.node(id).and_then(|n| n.remote_frame)
                        && pushed_now.contains(&w)
                        && !ids.contains(&id)
                    {
                        ids.push(id);
                    }
                }
            }
            let nodes: Vec<(NodeId, Node)> = ids
                .iter()
                .filter_map(|&id| {
                    let n = s.mirror.node(id)?;
                    let graft = n.remote_frame.and_then(|w| frame_trees.get(&w).copied());
                    let scroll = n
                        .remote_frame
                        .and_then(|w| view.frame_scrolls.get(&w).copied())
                        .unwrap_or((0.0, 0.0));
                    let mut node = convert(n, graft, scroll);
                    if graft.is_none() && n.remote_frame.is_some() {
                        node.clear_tree_id();
                    }
                    Some((NodeId(id), node))
                })
                .collect();
            s.pending.clear();
            // Focus on the graft of a frame whose subtree is not there
            // would make AccessKit panic: use the root instead.
            let focus_id = s.mirror.focus();
            let focus = match s.mirror.node(focus_id).and_then(|n| n.remote_frame) {
                Some(w) if !frame_trees.contains_key(&w) => s.mirror.root(),
                _ => focus_id,
            };
            if !nodes.is_empty() || full {
                out.push(TreeUpdate {
                    nodes,
                    tree: Some(TreeInfo::new(NodeId(s.mirror.root()))),
                    tree_id: s.tree,
                    focus: NodeId(focus),
                });
            } else {
                out.push(TreeUpdate {
                    nodes: Vec::new(),
                    tree: None,
                    tree_id: s.tree,
                    focus: NodeId(focus),
                });
            }
            s.pushed = true;
        }
        // The page's focus now reaches through the graft.
        if wants_page && !subtree_ready {
            out.push(TreeUpdate {
                nodes: Vec::new(),
                tree: None,
                tree_id: TreeId::ROOT,
                focus: PAGE_GRAFT,
            });
            self.focus = Some(PAGE_GRAFT);
        }
        out
    }
}

/// An action for a content node, as the renderer takes it.
pub(crate) fn content_action(req: &ActionRequest) -> Option<AxActionKind> {
    Some(match req.action {
        Action::Focus => AxActionKind::Focus,
        Action::Click => AxActionKind::Click,
        Action::ScrollIntoView => AxActionKind::ScrollIntoView,
        Action::Increment => AxActionKind::Increment,
        Action::Decrement => AxActionKind::Decrement,
        Action::Expand => AxActionKind::Expand,
        Action::Collapse => AxActionKind::Collapse,
        Action::SetValue => match &req.data {
            Some(ActionData::Value(v)) => AxActionKind::SetValue(v.to_string()),
            Some(ActionData::NumericValue(n)) if n.is_finite() => AxActionKind::SetNumericValue(*n),
            _ => return None,
        },
        Action::SetTextSelection => match &req.data {
            Some(ActionData::SetTextSelection(sel)) => AxActionKind::SetSelection {
                anchor: sel.anchor.character_index as u32,
                focus: sel.focus.character_index as u32,
            },
            _ => return None,
        },
        _ => return None,
    })
}

/// A window's accessibility: the platform adapter and the stitcher.
pub(crate) struct WindowAccess {
    adapter: accesskit_winit::Adapter,
    queue: Queue,
    /// An assistive technology asked for the tree.
    pub(crate) active: bool,
    pub(crate) stitcher: Stitcher,
}

impl std::fmt::Debug for WindowAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowAccess")
            .field("active", &self.active)
            .finish_non_exhaustive()
    }
}

impl WindowAccess {
    /// Creates the adapter; must run before the window is first shown.
    pub(crate) fn new(
        event_loop: &winit::event_loop::ActiveEventLoop,
        window: &winit::window::Window,
        waker: Waker,
    ) -> WindowAccess {
        let queue: Queue = Arc::new(Mutex::new(Vec::new()));
        let handler = || Handler {
            queue: queue.clone(),
            waker: waker.clone(),
        };
        let adapter = accesskit_winit::Adapter::with_direct_handlers(
            event_loop,
            window,
            handler(),
            handler(),
            handler(),
        );
        WindowAccess {
            adapter,
            queue,
            active: false,
            stitcher: Stitcher::default(),
        }
    }

    /// Lets the adapter see a window event (focus, size, ...).
    pub(crate) fn process_event(
        &mut self,
        window: &winit::window::Window,
        event: &winit::event::WindowEvent,
    ) {
        self.adapter.process_event(window, event);
    }

    /// The adapter's events since the last call.
    pub(crate) fn take_events(&mut self) -> Vec<AxEvent> {
        std::mem::take(&mut *self.queue.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Hands updates to the platform.
    pub(crate) fn push(&mut self, updates: Vec<TreeUpdate>) {
        for u in updates {
            self.adapter.update_if_active(|| u);
        }
    }
}

impl super::App {
    /// Handles the adapters' events (activation, actions) and sends the
    /// windows' tree updates (called when the event loop goes idle).
    pub(super) fn sync_accessibility(&mut self, event_loop: &winit::event_loop::ActiveEventLoop) {
        for index in 0..self.windows.len() {
            let Some(state) = self.windows.get_mut(index) else {
                continue;
            };
            let Some(access) = state.access.as_mut() else {
                continue;
            };
            let events = access.take_events();
            let mut commands = Vec::new();
            for e in events {
                match e {
                    AxEvent::Activate => {
                        access.active = true;
                        access.stitcher.reset();
                        for tab in &mut state.tabs {
                            tab.set_accessibility(true);
                        }
                    }
                    AxEvent::Deactivate => {
                        access.active = false;
                        access.stitcher.clear();
                        for tab in &mut state.tabs {
                            tab.set_accessibility(false);
                        }
                    }
                    AxEvent::Action(req) if req.target_tree == TreeId::ROOT => {
                        if req.target_node == PAGE_GRAFT {
                            // The page itself: keys go to it.
                            state.shell.ui().blur();
                        } else {
                            state.shell.accessibility_action(
                                req.target_node,
                                req.action,
                                req.data.as_ref(),
                            );
                        }
                        commands.extend(state.shell.take_commands());
                        state.window.request_redraw();
                    }
                    AxEvent::Action(req) => {
                        let Some((tab, frame)) = access.stitcher.frame_of_tree(req.target_tree)
                        else {
                            continue;
                        };
                        if let Some(kind) = content_action(&req)
                            && let Some(t) = state.tabs.iter_mut().find(|t| t.id == tab)
                        {
                            // Keys go to the page while it has an element focused.
                            if kind == AxActionKind::Focus {
                                state.shell.ui().blur();
                            }
                            t.accessibility_action(frame, req.target_node.0, kind);
                        }
                    }
                }
            }
            if !access.active {
                for command in commands {
                    self.current = index;
                    self.execute(event_loop, command);
                }
                continue;
            }
            // Tabs opened since activation, tabs gone.
            let ids: Vec<u64> = state.tabs.iter().map(|t| t.id).collect();
            for tab in &mut state.tabs {
                tab.set_accessibility(true);
            }
            let stale: Vec<u64> = access
                .stitcher
                .tabs()
                .into_iter()
                .filter(|t| !ids.contains(t))
                .collect();
            for t in stale {
                access.stitcher.remove_tab(t);
            }
            let active = state
                .shell
                .tabs()
                .get(state.shell.active_tab())
                .map(|t| t.id);
            let active_tab = active.map(|id| {
                let s = state.shell.page_scroll(id);
                (id, (s.x, s.y))
            });
            let frame_scrolls = active
                .and_then(|id| state.tabs.iter().find(|t| t.id == id))
                .map(|t| t.frame_scrolls())
                .unwrap_or_default();
            let view = WindowView {
                shell: state.shell.accessibility_tree(),
                title: state.title.clone(),
                scale: state.window.scale_factor(),
                content: state.shell.content_rect(),
                active_tab,
                frame_scrolls,
            };
            let updates = access.stitcher.updates(view);
            access.push(updates);
            for command in commands {
                self.current = index;
                self.execute(event_loop, command);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustomium_accessibility::AxTreeUpdate;

    fn shell_tree() -> ShellAccessTree {
        let mut content = Node::new(Role::Pane);
        content.set_label("Page content");
        let mut button = Node::new(Role::Button);
        button.set_label("Back");
        ShellAccessTree {
            top: vec![NodeId(100), NodeId(101)],
            nodes: vec![(NodeId(100), button), (NodeId(101), content)],
            focus: None,
            content: NodeId(101),
        }
    }

    fn view(tab: u64) -> WindowView {
        WindowView {
            shell: shell_tree(),
            title: "Test".into(),
            scale: 1.5,
            content: rustomium_gfx::Rect::new(0.0, 80.0, 800.0, 600.0),
            active_tab: Some((tab, (0.0, 120.0))),
            frame_scrolls: HashMap::new(),
        }
    }

    fn page(root: u64, extra: Vec<AxNode>) -> AxTreeUpdate {
        let mut r = AxNode::new(root, AxRole::RootWebArea);
        r.children = extra.iter().map(|n| n.id).collect();
        let mut nodes = vec![r];
        nodes.extend(extra);
        AxTreeUpdate {
            reset: true,
            root,
            nodes,
            focus: None,
            announcements: Vec::new(),
        }
    }

    #[test]
    fn page_is_grafted_with_its_transform_and_focus() {
        let mut s = Stitcher::default();
        // No page yet: the content area has the focus, no graft.
        let u = s.updates(view(7));
        assert_eq!(u.len(), 1);
        assert_eq!(u[0].focus, NodeId(101));
        assert!(!u[0].nodes.iter().any(|(id, _)| *id == PAGE_GRAFT));
        let mut h = AxNode::new(5, AxRole::Heading);
        h.name = Some("Title".into());
        s.content_update((7, None), page(9, vec![h]));
        let u = s.updates(view(7));
        // Root (with the graft), the page subtree, then the focus moves
        // through the graft.
        assert_eq!(u.len(), 3);
        let graft = &u[0]
            .nodes
            .iter()
            .find(|(id, _)| *id == PAGE_GRAFT)
            .unwrap()
            .1;
        let tree = graft.tree_id().unwrap();
        assert_eq!(
            graft.transform().unwrap().as_coeffs(),
            Affine::translate((0.0, 80.0 - 120.0)).as_coeffs()
        );
        let content = &u[0]
            .nodes
            .iter()
            .find(|(id, _)| *id == NodeId(101))
            .unwrap()
            .1;
        assert_eq!(content.children(), &[PAGE_GRAFT]);
        assert_eq!(u[1].tree_id, tree);
        assert_eq!(u[1].nodes.len(), 2);
        assert_eq!(u[1].tree.as_ref().unwrap().root, NodeId(9));
        assert_eq!((u[2].tree_id, u[2].focus), (TreeId::ROOT, PAGE_GRAFT));
        // Nothing changed: the page subtree is re-confirmed with an empty
        // update only.
        let u = s.updates(view(7));
        assert!(u.iter().all(|x| x.nodes.is_empty()));
        assert_eq!(s.frame_of_tree(tree), Some((7, None)));
    }

    #[test]
    fn incremental_content_updates_and_announcements() {
        let mut s = Stitcher::default();
        s.content_update((7, None), page(9, vec![AxNode::new(5, AxRole::Paragraph)]));
        s.updates(view(7));
        let mut p = AxNode::new(5, AxRole::Paragraph);
        p.children = vec![6, 404];
        let mut t = AxNode::new(6, AxRole::StaticText);
        t.name = Some("Saved".into());
        s.content_update(
            (7, None),
            AxTreeUpdate {
                reset: false,
                root: 9,
                nodes: vec![p, t],
                focus: None,
                announcements: vec![AxAnnouncement {
                    text: "Saved".into(),
                    live: AxLive::Polite,
                }],
            },
        );
        let u = s.updates(view(7));
        let polite = u[0]
            .nodes
            .iter()
            .find(|(id, _)| *id == POLITE_NODE)
            .expect("announcer changed");
        assert_eq!(polite.1.value(), Some("Saved"));
        let sub = &u[1];
        let ids: Vec<u64> = sub.nodes.iter().map(|(id, _)| id.0).collect();
        assert!(ids.contains(&5) && ids.contains(&6), "{ids:?}");
        let para = &sub.nodes.iter().find(|(id, _)| id.0 == 5).unwrap().1;
        assert_eq!(para.children(), &[NodeId(6)], "dangling child dropped");
        let text = &sub.nodes.iter().find(|(id, _)| id.0 == 6).unwrap().1;
        assert_eq!((text.role(), text.value()), (Role::Label, Some("Saved")));
    }

    #[test]
    fn remote_frames_graft_under_their_iframe_and_tabs_switch() {
        let mut s = Stitcher::default();
        let mut iframe = AxNode::new(5, AxRole::Iframe);
        iframe.remote_frame = Some(77);
        iframe.child_offset = Some((10.0, 20.0));
        s.content_update((7, None), page(9, vec![iframe]));
        s.content_update((7, Some(77)), page(3, vec![AxNode::new(4, AxRole::Button)]));
        let mut v = view(7);
        v.frame_scrolls.insert(77, (0.0, 5.0));
        let u = s.updates(v);
        assert_eq!(u.len(), 4, "root, main, frame, focus");
        let frame_tree = u[2].tree_id;
        let iframe = &u[1].nodes.iter().find(|(id, _)| id.0 == 5).unwrap().1;
        assert_eq!(iframe.tree_id(), Some(frame_tree));
        assert!(iframe.children().is_empty());
        assert_eq!(
            iframe.transform().unwrap().as_coeffs(),
            Affine::translate((10.0, 15.0)).as_coeffs()
        );
        // Another tab becomes active: its tree is grafted instead and the
        // first tab's trees must be pushed in full again later.
        s.content_update((8, None), page(9, vec![]));
        let u = s.updates(view(8));
        assert!(
            u.iter()
                .any(|x| x.tree.is_some() && x.tree_id != TreeId::ROOT)
        );
        let u = s.updates(view(7));
        let main = u
            .iter()
            .find(|x| x.tree_id != TreeId::ROOT && x.tree.is_some());
        assert!(main.is_some_and(|m| m.nodes.len() == 2), "full again");
    }

    #[test]
    fn content_roles_and_actions() {
        let mut n = AxNode::new(1, AxRole::TextBox);
        n.flags.set(AxFlags::EDITABLE, true);
        n.flags.set(AxFlags::FOCUSABLE, true);
        n.value = Some("abc".into());
        let node = convert(&n, None, (0.0, 0.0));
        assert_eq!(node.role(), Role::TextInput);
        assert!(node.supports_action(Action::SetValue));
        assert!(node.supports_action(Action::Focus));
        let req = ActionRequest {
            action: Action::SetValue,
            target_tree: TreeId::ROOT,
            target_node: NodeId(1),
            data: Some(ActionData::Value("x".into())),
        };
        assert_eq!(
            content_action(&req),
            Some(AxActionKind::SetValue("x".into()))
        );
        let req = ActionRequest {
            action: Action::ShowContextMenu,
            data: None,
            ..req
        };
        assert_eq!(content_action(&req), None);
    }
}
