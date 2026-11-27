//! Roles of elements: explicit ARIA roles (`role`, WAI-ARIA 1.2 §5.4,
//! first valid token) and implicit ones from HTML-AAM.

use rustomium_dom::{Namespace, NodeId};
use rustomium_forms::InputType;

use crate::AxSource;
use crate::protocol::AxRole;

/// Global ARIA states and properties: an element with one of these keeps
/// its implicit role when its author role is `none`/`presentation`
/// (presentational role conflict resolution, ARIA 1.2 §9.3).
const GLOBAL_ARIA: &[&str] = &[
    "aria-atomic",
    "aria-braillelabel",
    "aria-brailleroledescription",
    "aria-busy",
    "aria-controls",
    "aria-current",
    "aria-describedby",
    "aria-description",
    "aria-details",
    "aria-dropeffect",
    "aria-flowto",
    "aria-grabbed",
    "aria-keyshortcuts",
    "aria-label",
    "aria-labelledby",
    "aria-live",
    "aria-owns",
    "aria-relevant",
    "aria-roledescription",
];

/// The HTML local name of `el` (`None` for non-HTML elements).
pub(crate) fn html_tag(src: &dyn AxSource, el: NodeId) -> Option<&str> {
    let e = src.dom().element(el)?;
    (e.namespace == Some(Namespace::Html)).then_some(&*e.local_name)
}

/// The local name of `el` in any namespace.
pub(crate) fn local_name(src: &dyn AxSource, el: NodeId) -> Option<&str> {
    src.dom().element(el).map(|e| &*e.local_name)
}

pub(crate) fn is_svg(src: &dyn AxSource, el: NodeId) -> bool {
    src.dom()
        .element(el)
        .is_some_and(|e| e.namespace == Some(Namespace::Svg))
}

/// Whether `el` has one of the global ARIA attributes.
pub(crate) fn has_global_aria(src: &dyn AxSource, el: NodeId) -> bool {
    let Some(e) = src.dom().element(el) else {
        return false;
    };
    e.attributes.iter().any(|a| {
        a.namespace.is_none() && GLOBAL_ARIA.contains(&&*a.local_name) && !a.value.is_empty()
    })
}

/// The role named by the `role` attribute: the first token that is a
/// known, non-abstract role.
pub fn explicit_role(src: &dyn AxSource, el: NodeId) -> Option<AxRole> {
    let value = src.dom().get_attribute(el, "role")?;
    // `region` and `form` need an accessible name; without one the next
    // token (or the implicit role) applies.
    value
        .split_ascii_whitespace()
        .filter_map(AxRole::from_aria)
        .find(|r| !matches!(r, AxRole::Region | AxRole::Form) || has_name_attr(src, el))
}

/// The computed role of `el`: the explicit role when valid and allowed,
/// else the implicit one. [`AxRole::None`] for presentational elements.
pub fn role_of(src: &dyn AxSource, el: NodeId) -> AxRole {
    let implicit = || implicit_role(src, el);
    match explicit_role(src, el) {
        Some(AxRole::None) => {
            // Focusable elements and elements with global ARIA attributes
            // ignore `none`.
            if rustomium_forms::owner::is_focusable(src.dom(), el) || has_global_aria(src, el) {
                let r = implicit();
                if r == AxRole::None {
                    AxRole::Generic
                } else {
                    r
                }
            } else {
                AxRole::None
            }
        }
        // `form`, `region` and `search`... keep their author role even
        // without a name (Chrome does).
        Some(r) => r,
        None => implicit(),
    }
}

fn has_ancestor_tag(src: &dyn AxSource, el: NodeId, tags: &[&str], roles: &[AxRole]) -> bool {
    let dom = src.dom();
    let mut cur = dom.parent_element(el);
    while let Some(a) = cur {
        if let Some(t) = html_tag(src, a)
            && tags.contains(&t)
        {
            return true;
        }
        if let Some(r) = explicit_role(src, a)
            && roles.contains(&r)
        {
            return true;
        }
        cur = dom.parent_element(a);
    }
    false
}

/// `header`/`footer` are landmarks only when not scoped to sectioning
/// content or `main` (HTML-AAM).
fn sectioning_scoped(src: &dyn AxSource, el: NodeId) -> bool {
    has_ancestor_tag(
        src,
        el,
        &["article", "aside", "main", "nav", "section"],
        &[
            AxRole::Article,
            AxRole::Complementary,
            AxRole::Main,
            AxRole::Navigation,
            AxRole::Region,
        ],
    )
}

fn has_name_attr(src: &dyn AxSource, el: NodeId) -> bool {
    let dom = src.dom();
    dom.get_attribute(el, "aria-label")
        .is_some_and(|v| !v.trim().is_empty())
        || dom
            .get_attribute(el, "aria-labelledby")
            .is_some_and(|v| !v.trim().is_empty())
        || dom
            .get_attribute(el, "title")
            .is_some_and(|v| !v.trim().is_empty())
}

/// The table (or grid) containing a table part.
pub(crate) fn enclosing_table(src: &dyn AxSource, el: NodeId) -> Option<NodeId> {
    let dom = src.dom();
    let mut cur = dom.parent_element(el);
    while let Some(a) = cur {
        if html_tag(src, a) == Some("table")
            || matches!(
                explicit_role(src, a),
                Some(AxRole::Table | AxRole::Grid | AxRole::TreeGrid)
            )
        {
            return Some(a);
        }
        cur = dom.parent_element(a);
    }
    None
}

fn in_grid(src: &dyn AxSource, el: NodeId) -> bool {
    enclosing_table(src, el)
        .is_some_and(|t| matches!(explicit_role(src, t), Some(AxRole::Grid | AxRole::TreeGrid)))
}

/// `th`: column header unless it heads a row.
fn th_role(src: &dyn AxSource, el: NodeId) -> AxRole {
    let dom = src.dom();
    match dom
        .get_attribute(el, "scope")
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("row" | "rowgroup") => return AxRole::RowHeader,
        Some("col" | "colgroup") => return AxRole::ColumnHeader,
        _ => {}
    }
    let Some(row) = dom.parent_element(el) else {
        return AxRole::ColumnHeader;
    };
    if dom
        .parent_element(row)
        .is_some_and(|g| html_tag(src, g) == Some("thead"))
    {
        return AxRole::ColumnHeader;
    }
    // A header followed by data cells in its row heads that row (unless
    // every cell of the row is a header).
    let cells: Vec<NodeId> = dom
        .element_children(row)
        .filter(|&c| matches!(html_tag(src, c), Some("td" | "th")))
        .collect();
    let has_td = cells.iter().any(|&c| html_tag(src, c) == Some("td"));
    if has_td {
        AxRole::RowHeader
    } else {
        AxRole::ColumnHeader
    }
}

fn input_role(src: &dyn AxSource, el: NodeId) -> AxRole {
    let dom = src.dom();
    let list = dom.has_attribute(el, "list");
    match rustomium_forms::types::input_type(dom, el) {
        InputType::Hidden => AxRole::None,
        InputType::Button | InputType::Submit | InputType::Reset | InputType::Image => {
            AxRole::Button
        }
        InputType::Checkbox => {
            if dom.has_attribute(el, "switch") {
                AxRole::Switch
            } else {
                AxRole::Checkbox
            }
        }
        InputType::Radio => AxRole::Radio,
        InputType::Range => AxRole::Slider,
        InputType::Number => AxRole::SpinButton,
        InputType::Search if !list => AxRole::SearchBox,
        InputType::Text
        | InputType::Search
        | InputType::Tel
        | InputType::Url
        | InputType::Email
            if list =>
        {
            AxRole::Combobox
        }
        InputType::Text
        | InputType::Tel
        | InputType::Url
        | InputType::Email
        | InputType::Password => AxRole::TextBox,
        InputType::File => AxRole::Button,
        _ => AxRole::Generic,
    }
}

/// The implicit role of an element (HTML-AAM §4, SVG-AAM for a few).
pub fn implicit_role(src: &dyn AxSource, el: NodeId) -> AxRole {
    let dom = src.dom();
    if is_svg(src, el) {
        return match local_name(src, el) {
            Some("svg") => AxRole::GraphicsDocument,
            Some("a") if dom.has_attribute(el, "href") => AxRole::Link,
            Some("g") if has_name_attr(src, el) => AxRole::Group,
            Some("image") => AxRole::Image,
            _ => AxRole::Generic,
        };
    }
    let Some(tag) = html_tag(src, el) else {
        return AxRole::Generic;
    };
    match tag {
        "a" | "area" if dom.has_attribute(el, "href") => AxRole::Link,
        "a" | "area" => AxRole::Generic,
        "abbr" => AxRole::Abbr,
        "address" | "details" | "fieldset" | "hgroup" | "optgroup" => AxRole::Group,
        "article" => AxRole::Article,
        "aside" => {
            if !sectioning_scoped(src, el) || has_name_attr(src, el) {
                AxRole::Complementary
            } else {
                AxRole::Generic
            }
        }
        "audio" | "video" => AxRole::Media,
        "blockquote" => AxRole::Blockquote,
        "br" => AxRole::LineBreak,
        "button" => AxRole::Button,
        "canvas" => AxRole::Canvas,
        "caption" => AxRole::Caption,
        "code" => AxRole::Code,
        "datalist" => AxRole::ListBox,
        "dd" => AxRole::Definition,
        "del" | "s" => AxRole::Deletion,
        "dfn" | "dt" => AxRole::Term,
        "dialog" => AxRole::Dialog,
        "dl" => AxRole::DescriptionList,
        "em" => AxRole::Emphasis,
        "embed" | "iframe" | "frame" => AxRole::Iframe,
        "figure" => AxRole::Figure,
        "footer" => {
            if sectioning_scoped(src, el) {
                AxRole::Generic
            } else {
                AxRole::ContentInfo
            }
        }
        "form" => AxRole::Form,
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => AxRole::Heading,
        "header" => {
            if sectioning_scoped(src, el) {
                AxRole::Generic
            } else {
                AxRole::Banner
            }
        }
        "hr" => AxRole::Separator,
        "html" => AxRole::Generic,
        "img" => match dom.get_attribute(el, "alt") {
            Some("")
                if !has_global_aria(src, el) && !rustomium_forms::owner::is_focusable(dom, el) =>
            {
                AxRole::None
            }
            _ => AxRole::Image,
        },
        "input" => input_role(src, el),
        "ins" => AxRole::Insertion,
        "label" => AxRole::Label,
        "legend" => AxRole::Legend,
        "li" => AxRole::ListItem,
        "main" => AxRole::Main,
        "mark" => AxRole::Mark,
        "math" => AxRole::Math,
        "dir" | "menu" | "ol" | "ul" => AxRole::List,
        "meter" => AxRole::Meter,
        "nav" => AxRole::Navigation,
        "object" => AxRole::Iframe,
        "option" => AxRole::Option,
        "output" => AxRole::Status,
        "p" => AxRole::Paragraph,
        "progress" => AxRole::ProgressBar,
        "ruby" => AxRole::Ruby,
        "search" => AxRole::Search,
        "section" => {
            if has_name_attr(src, el) {
                AxRole::Region
            } else {
                AxRole::Generic
            }
        }
        "select" => {
            if rustomium_forms::value::is_dropdown(dom, el) {
                AxRole::Combobox
            } else {
                AxRole::ListBox
            }
        }
        "strong" => AxRole::Strong,
        "sub" => AxRole::Subscript,
        "summary" => AxRole::Summary,
        "sup" => AxRole::Superscript,
        "svg" => AxRole::GraphicsDocument,
        "table" => AxRole::Table,
        "tbody" | "tfoot" | "thead" => AxRole::RowGroup,
        "td" => {
            if in_grid(src, el) {
                AxRole::GridCell
            } else {
                AxRole::Cell
            }
        }
        "textarea" => AxRole::TextBox,
        "th" => th_role(src, el),
        "time" => AxRole::Time,
        "tr" => AxRole::Row,
        // `b`, `body`, `bdi`, `bdo`, `data`, `div`, `i`, `pre`, `q`,
        // `samp`, `small`, `span`, `u`, ... and unknown elements.
        _ => AxRole::Generic,
    }
}
