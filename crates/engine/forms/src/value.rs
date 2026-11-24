//! Values, checkedness and selectedness of form controls (HTML §4.10.5.4,
//! §4.10.7, §4.10.11, §4.10.18.3), on top of the raw state the DOM keeps
//! ([`rustomium_dom::forms`]).

use rustomium_dom::forms::TextSelection;
use rustomium_dom::{Dom, NodeData, NodeId};

use crate::number::{StepInfo, parse_valid_float, serialize_float};
use crate::owner;
use crate::types::{
    ControlKind, InputType, ValueMode, control_kind, html_name, input_type, is_html,
};

// ------------------------------------------------------------ sanitization

fn strip_newlines(v: &str) -> String {
    v.chars().filter(|&c| c != '\r' && c != '\n').collect()
}

fn trim_ascii_ws(v: &str) -> &str {
    v.trim_matches(|c: char| c.is_ascii_whitespace())
}

fn digits(s: &str, n: usize) -> Option<u32> {
    (s.len() == n && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

fn days_in_month(y: u32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400) => 29,
        2 => 28,
        _ => 0,
    }
}

fn valid_year(s: &str) -> Option<u32> {
    (s.len() >= 4 && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
        .filter(|&y| y > 0)
}

/// A valid month string (`YYYY-MM`).
pub fn is_valid_month(s: &str) -> bool {
    let Some((y, m)) = s.rsplit_once('-') else {
        return false;
    };
    valid_year(y).is_some() && digits(m, 2).is_some_and(|m| (1..=12).contains(&m))
}

/// A valid date string (`YYYY-MM-DD`).
pub fn is_valid_date(s: &str) -> bool {
    let Some((ym, d)) = s.rsplit_once('-') else {
        return false;
    };
    let Some((y, m)) = ym.rsplit_once('-') else {
        return false;
    };
    let (Some(y), Some(m), Some(d)) = (valid_year(y), digits(m, 2), digits(d, 2)) else {
        return false;
    };
    (1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m)
}

/// A valid week string (`YYYY-Www`).
pub fn is_valid_week(s: &str) -> bool {
    let Some((y, w)) = s.rsplit_once("-W") else {
        return false;
    };
    valid_year(y).is_some() && digits(w, 2).is_some_and(|w| (1..=53).contains(&w))
}

/// A valid time string (`HH:MM`, `HH:MM:SS`, `HH:MM:SS.sss`).
pub fn is_valid_time(s: &str) -> bool {
    let mut parts = s.split(':');
    let (Some(h), Some(m)) = (parts.next(), parts.next()) else {
        return false;
    };
    let sec = parts.next();
    if parts.next().is_some() {
        return false;
    }
    if !digits(h, 2).is_some_and(|h| h < 24) || !digits(m, 2).is_some_and(|m| m < 60) {
        return false;
    }
    match sec {
        None => true,
        Some(sec) => {
            let (whole, frac) = match sec.split_once('.') {
                Some((w, f)) => (w, Some(f)),
                None => (sec, None),
            };
            digits(whole, 2).is_some_and(|s| s < 60)
                && frac.is_none_or(|f| {
                    (1..=3).contains(&f.len()) && f.bytes().all(|b| b.is_ascii_digit())
                })
        }
    }
}

/// A valid simple colour (`#rrggbb`).
pub fn is_valid_simple_color(s: &str) -> bool {
    s.len() == 7 && s.starts_with('#') && s[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// The value sanitization algorithm of an `input` type
/// (HTML §4.10.5.1.*). `step` is used by `range`.
pub fn sanitize(ty: InputType, value: &str, step: Option<&StepInfo>) -> String {
    match ty {
        InputType::Text | InputType::Search | InputType::Tel | InputType::Password => {
            strip_newlines(value)
        }
        InputType::Url => trim_ascii_ws(&strip_newlines(value)).to_owned(),
        InputType::Email => {
            let v = strip_newlines(value);
            if v.contains(',') {
                v.split(',')
                    .map(trim_ascii_ws)
                    .collect::<Vec<_>>()
                    .join(",")
            } else {
                trim_ascii_ws(&v).to_owned()
            }
        }
        InputType::Number => match parse_valid_float(value) {
            Some(_) => value.to_owned(),
            None => String::new(),
        },
        InputType::Range => {
            let info = step.copied().unwrap_or(StepInfo {
                step: Some(1.0),
                base: 0.0,
                min: Some(0.0),
                max: Some(100.0),
            });
            let (lo, hi) = (info.min.unwrap_or(0.0), info.max.unwrap_or(100.0));
            let v =
                parse_valid_float(value).unwrap_or(if hi < lo { lo } else { lo + (hi - lo) / 2.0 });
            serialize_float(info.clamp_to_step(v))
        }
        InputType::Color => {
            if is_valid_simple_color(value) {
                value.to_ascii_lowercase()
            } else {
                "#000000".into()
            }
        }
        InputType::Date => keep_if(value, is_valid_date),
        InputType::Month => keep_if(value, is_valid_month),
        InputType::Week => keep_if(value, is_valid_week),
        InputType::Time => keep_if(value, is_valid_time),
        InputType::DatetimeLocal => {
            let v = value.replacen(' ', "T", 1);
            match v.split_once('T') {
                Some((d, t)) if is_valid_date(d) && is_valid_time(t) => v,
                _ => String::new(),
            }
        }
        _ => value.to_owned(),
    }
}

fn keep_if(v: &str, ok: fn(&str) -> bool) -> String {
    if ok(v) { v.to_owned() } else { String::new() }
}

// ------------------------------------------------------------ input / textarea values

/// The step parameters of a numeric `input`.
pub fn step_info(dom: &Dom, el: NodeId) -> StepInfo {
    let ty = input_type(dom, el);
    if crate::datetime::is_datetime(ty) {
        let (default_step, scale, default_base) = crate::datetime::step_params(ty);
        let typed = |name: &str| {
            dom.get_attribute(el, name)
                .and_then(|v| crate::datetime::parse(ty, v.trim()))
        };
        let (min, max) = (typed("min"), typed("max"));
        let step = match dom.get_attribute(el, "step") {
            Some(s) if s.trim().eq_ignore_ascii_case("any") => None,
            Some(s) => Some(
                crate::number::parse_float_lenient(s)
                    .filter(|&v| v > 0.0)
                    .map_or(default_step * scale, |v| {
                        if ty == InputType::Month {
                            v.round().max(1.0) * scale
                        } else {
                            v * scale
                        }
                    }),
            ),
            None => Some(default_step * scale),
        };
        return StepInfo {
            step,
            base: min.or_else(|| typed("value")).unwrap_or(default_base),
            min,
            max,
        };
    }
    StepInfo::new(
        dom.get_attribute(el, "step"),
        dom.get_attribute(el, "min"),
        dom.get_attribute(el, "max"),
        dom.get_attribute(el, "value"),
        input_type(dom, el) == InputType::Range,
    )
}

/// The number of an `input`'s value (`valueAsNumber`): for `number` and
/// `range` the parsed value, for date/time types their numeric form.
pub fn value_as_number(dom: &Dom, el: NodeId) -> Option<f64> {
    let ty = input_type(dom, el);
    let v = value(dom, el);
    if crate::datetime::is_datetime(ty) {
        crate::datetime::parse(ty, &v)
    } else if ty.is_numeric() {
        parse_valid_float(&v)
    } else {
        None
    }
}

/// The value string for a number (`valueAsNumber` setter, stepping).
pub fn number_to_value(ty: InputType, n: f64) -> Option<String> {
    if crate::datetime::is_datetime(ty) {
        crate::datetime::serialize(ty, n)
    } else if ty.is_numeric() {
        n.is_finite().then(|| serialize_float(n))
    } else {
        None
    }
}

/// A `min` / `max` attribute as a number of `el`'s type.
pub fn typed_attribute(dom: &Dom, el: NodeId, name: &str) -> Option<f64> {
    let ty = input_type(dom, el);
    let v = dom.get_attribute(el, name)?;
    if crate::datetime::is_datetime(ty) {
        crate::datetime::parse(ty, v.trim())
    } else {
        crate::number::parse_float_lenient(v)
    }
}

/// The child text content of `el` (its text node children).
pub fn child_text_content(dom: &Dom, el: NodeId) -> String {
    dom.children(el)
        .filter_map(|c| match dom.data(c) {
            NodeData::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect()
}

/// The default value: an `input`'s `value` attribute (or `""`), a
/// `textarea`'s child text content.
pub fn default_value(dom: &Dom, el: NodeId) -> String {
    if is_html(dom, el, "textarea") {
        return child_text_content(dom, el);
    }
    dom.get_attribute(el, "value").unwrap_or("").to_owned()
}

/// Whether the dirty value flag is set.
pub fn is_dirty(dom: &Dom, el: NodeId) -> bool {
    dom.control_state(el).is_some_and(|s| s.value.is_some())
}

/// The text the user sees and edits: for `input` in value mode, the dirty
/// value or the sanitized default value; for `textarea`, the raw value.
pub fn raw_value(dom: &Dom, el: NodeId) -> String {
    if let Some(v) = dom.control_state(el).and_then(|s| s.value.clone()) {
        return v;
    }
    let d = default_value(dom, el);
    match control_kind(dom, el) {
        Some(ControlKind::Input(t)) if t.value_mode() == ValueMode::Value => {
            let info = (t == InputType::Range).then(|| step_info(dom, el));
            sanitize(t, &d, info.as_ref())
        }
        _ => d,
    }
}

/// The `value` IDL attribute.
pub fn value(dom: &Dom, el: NodeId) -> String {
    match control_kind(dom, el) {
        Some(ControlKind::Input(t)) => match t.value_mode() {
            ValueMode::Value => {
                let raw = raw_value(dom, el);
                if matches!(
                    t,
                    InputType::Text | InputType::Search | InputType::Tel | InputType::Password
                ) {
                    raw
                } else {
                    // What the user typed is reported sanitized (an
                    // unparsable number reads as "").
                    let info = (t == InputType::Range).then(|| step_info(dom, el));
                    sanitize(t, &raw, info.as_ref())
                }
            }
            ValueMode::Default => dom.get_attribute(el, "value").unwrap_or("").to_owned(),
            ValueMode::DefaultOn => dom.get_attribute(el, "value").unwrap_or("on").to_owned(),
            // https://html.spec.whatwg.org/multipage/input.html#dom-input-value-filename
            ValueMode::Filename => dom
                .control_state(el)
                .and_then(|s| s.files.first())
                .map(|f| format!("C:\\fakepath\\{}", f.name))
                .unwrap_or_default(),
        },
        Some(ControlKind::TextArea) => raw_value(dom, el).replace("\r\n", "\n").replace('\r', "\n"),
        Some(ControlKind::Select) => select_value(dom, el),
        Some(ControlKind::Button(_)) => dom.get_attribute(el, "value").unwrap_or("").to_owned(),
        Some(ControlKind::Output) => dom.text_content(el).unwrap_or_default(),
        _ => {
            if is_html(dom, el, "option") {
                option_value(dom, el)
            } else {
                String::new()
            }
        }
    }
}

/// The selected files of a file input.
pub fn files(dom: &Dom, el: NodeId) -> &[rustomium_dom::forms::SelectedFile] {
    dom.control_state(el).map_or(&[], |s| s.files.as_slice())
}

/// Replaces the selected files of a file input (bumps its files version).
pub fn set_files(dom: &mut Dom, el: NodeId, files: Vec<rustomium_dom::forms::SelectedFile>) {
    let s = dom.control_state_mut(el);
    s.files = files;
    s.files_version += 1;
}

/// The `value` IDL setter. Returns `false` when it must throw
/// (`InvalidStateError` for file inputs with a non-empty value).
pub fn set_value(dom: &mut Dom, el: NodeId, v: &str) -> bool {
    match control_kind(dom, el) {
        Some(ControlKind::Input(t)) => match t.value_mode() {
            ValueMode::Value => {
                let old = raw_value(dom, el);
                let info = (t == InputType::Range).then(|| step_info(dom, el));
                let new = sanitize(t, v, info.as_ref());
                let changed = old != new;
                let s = dom.control_state_mut(el);
                s.value = Some(new.clone());
                if changed {
                    s.selection = Some(TextSelection::caret(new.len()));
                }
                true
            }
            ValueMode::Default | ValueMode::DefaultOn => {
                dom.set_attribute(el, "value", v);
                true
            }
            ValueMode::Filename => {
                if !v.is_empty() {
                    return false;
                }
                // Setting the empty string empties the list of selected
                // files.
                if dom.control_state(el).is_some_and(|s| !s.files.is_empty()) {
                    set_files(dom, el, Vec::new());
                }
                true
            }
        },
        Some(ControlKind::TextArea) => {
            let old = raw_value(dom, el);
            let new = v.replace("\r\n", "\n").replace('\r', "\n");
            let changed = old != new;
            let s = dom.control_state_mut(el);
            s.value = Some(new.clone());
            if changed {
                s.selection = Some(TextSelection::caret(new.len()));
            }
            true
        }
        Some(ControlKind::Select) => {
            set_select_value(dom, el, v);
            true
        }
        Some(ControlKind::Button(_)) => {
            dom.set_attribute(el, "value", v);
            true
        }
        _ => true,
    }
}

/// Sets the value from user editing (dirty, not sanitized).
pub fn set_user_value(dom: &mut Dom, el: NodeId, v: String, selection: TextSelection) {
    let s = dom.control_state_mut(el);
    s.value = Some(v);
    s.selection = Some(selection);
    s.user_interacted = true;
}

/// The selection of a text control, clamped to its value.
pub fn selection(dom: &Dom, el: NodeId) -> TextSelection {
    let len = raw_value(dom, el).len();
    match dom.control_state(el).and_then(|s| s.selection) {
        Some(mut s) => {
            s.start = s.start.min(len);
            s.end = s.end.min(len).max(s.start);
            s
        }
        None => TextSelection::caret(len),
    }
}

/// Sets the selection (byte offsets, clamped and snapped to char boundaries).
pub fn set_selection(dom: &mut Dom, el: NodeId, mut sel: TextSelection) {
    let v = raw_value(dom, el);
    let fix = |mut i: usize| {
        i = i.min(v.len());
        while !v.is_char_boundary(i) {
            i -= 1;
        }
        i
    };
    sel.start = fix(sel.start);
    sel.end = fix(sel.end).max(sel.start);
    dom.control_state_mut(el).selection = Some(sel);
}

/// Converts a byte offset to UTF-16 code units (selection APIs).
pub fn utf16_offset(s: &str, byte: usize) -> usize {
    s[..byte.min(s.len())].encode_utf16().count()
}

/// Converts UTF-16 code units to a byte offset (clamped).
pub fn byte_offset(s: &str, units: usize) -> usize {
    let mut n = 0;
    for (i, c) in s.char_indices() {
        if n >= units {
            return i;
        }
        n += c.len_utf16();
    }
    s.len()
}

// ------------------------------------------------------------ checkedness

/// The checkedness of a checkbox / radio `input`.
pub fn checked(dom: &Dom, el: NodeId) -> bool {
    if let Some(c) = dom.control_state(el).and_then(|s| s.checked) {
        return c;
    }
    if !dom.has_attribute(el, "checked") {
        return false;
    }
    // A radio with the attribute is unchecked if a later radio of its
    // group also has it and nothing is dirty (the parser checks them in
    // order, each unchecking the previous one).
    if input_type(dom, el) == InputType::Radio {
        let group = radio_group(dom, el);
        if group
            .iter()
            .any(|&o| dom.control_state(o).and_then(|s| s.checked) == Some(true))
        {
            return false;
        }
        let me = group.iter().position(|&o| o == el);
        if let Some(me) = me
            && group[me + 1..].iter().any(|&o| {
                dom.control_state(o).and_then(|s| s.checked).is_none()
                    && dom.has_attribute(o, "checked")
            })
        {
            return false;
        }
    }
    true
}

/// The radio button group of `el` (including `el`), in tree order: radio
/// inputs with the same non-empty `name` and the same form owner (or both
/// without one, in the same tree).
pub fn radio_group(dom: &Dom, el: NodeId) -> Vec<NodeId> {
    let Some(name) = dom.get_attribute(el, "name").filter(|n| !n.is_empty()) else {
        return vec![el];
    };
    let form = owner::form_owner(dom, el);
    let root = dom.root(el);
    dom.descendants(root)
        .filter(|&n| {
            n == el
                || (is_html(dom, n, "input")
                    && input_type(dom, n) == InputType::Radio
                    && dom.get_attribute(n, "name") == Some(name)
                    && owner::form_owner(dom, n) == form)
        })
        .collect()
}

/// Sets checkedness (dirty). Checking a radio unchecks the rest of its
/// group.
pub fn set_checked(dom: &mut Dom, el: NodeId, on: bool) {
    if on && input_type(dom, el) == InputType::Radio {
        for o in radio_group(dom, el) {
            if o != el {
                dom.control_state_mut(o).checked = Some(false);
            }
        }
    }
    dom.control_state_mut(el).checked = Some(on);
}

/// `input.indeterminate`.
pub fn indeterminate(dom: &Dom, el: NodeId) -> bool {
    dom.control_state(el).is_some_and(|s| s.indeterminate)
}

// ------------------------------------------------------------ select / option

/// The list of options of a `select`: `option` children, and `option`
/// children of `optgroup` children, in tree order.
pub fn options(dom: &Dom, select: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    if !dom.contains(select) {
        return out;
    }
    for c in dom.element_children(select) {
        match html_name(dom, c) {
            Some("option") => out.push(c),
            Some("optgroup") => {
                out.extend(
                    dom.element_children(c)
                        .filter(|&o| is_html(dom, o, "option")),
                );
            }
            _ => {}
        }
    }
    out
}

/// The `select` an `option` belongs to.
pub fn option_select(dom: &Dom, option: NodeId) -> Option<NodeId> {
    let p = dom.parent_element(option)?;
    if is_html(dom, p, "select") {
        return Some(p);
    }
    if is_html(dom, p, "optgroup") {
        let g = dom.parent_element(p)?;
        return is_html(dom, g, "select").then_some(g);
    }
    None
}

/// Whether a `select` allows multiple selections.
pub fn is_multiple(dom: &Dom, select: NodeId) -> bool {
    dom.has_attribute(select, "multiple")
}

/// The display size of a `select` (`size`, default 4 with `multiple`, else 1).
pub fn display_size(dom: &Dom, select: NodeId) -> u32 {
    dom.get_attribute(select, "size")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(if is_multiple(dom, select) { 4 } else { 1 })
}

/// Whether a `select` renders as a drop-down box (not a list box).
pub fn is_dropdown(dom: &Dom, select: NodeId) -> bool {
    !is_multiple(dom, select) && display_size(dom, select) == 1
}

/// Whether an `option` is disabled (itself or its `optgroup`).
pub fn option_disabled(dom: &Dom, option: NodeId) -> bool {
    dom.has_attribute(option, "disabled")
        || dom
            .parent_element(option)
            .is_some_and(|p| is_html(dom, p, "optgroup") && dom.has_attribute(p, "disabled"))
}

fn raw_selected(dom: &Dom, option: NodeId) -> bool {
    dom.control_state(option)
        .and_then(|s| s.selected)
        .unwrap_or_else(|| dom.has_attribute(option, "selected"))
}

/// The selected options of a `select`, after the selectedness setting
/// algorithm (single selects keep the last selected option, and a
/// drop-down with none selected selects the first enabled option).
pub fn selected_options(dom: &Dom, select: NodeId) -> Vec<NodeId> {
    let opts = options(dom, select);
    let mut sel: Vec<NodeId> = opts
        .iter()
        .copied()
        .filter(|&o| raw_selected(dom, o))
        .collect();
    if !is_multiple(dom, select) {
        if sel.len() > 1 {
            sel = vec![*sel.last().expect("non-empty")];
        }
        if sel.is_empty()
            && display_size(dom, select) == 1
            && let Some(&first) = opts.iter().find(|&&o| !option_disabled(dom, o))
        {
            sel.push(first);
        }
    }
    sel
}

/// The selectedness of an `option`.
pub fn option_selected(dom: &Dom, option: NodeId) -> bool {
    match option_select(dom, option) {
        Some(select) => selected_options(dom, select).contains(&option),
        None => raw_selected(dom, option),
    }
}

/// Sets an option's selectedness (dirty). In a single select, selecting
/// one option deselects the others.
pub fn set_option_selected(dom: &mut Dom, option: NodeId, on: bool) {
    if let Some(select) = option_select(dom, option)
        && !is_multiple(dom, select)
    {
        if on {
            for o in options(dom, select) {
                dom.control_state_mut(o).selected = Some(o == option);
            }
            return;
        }
        // Keep the others as they are (resolved), so deselecting does not
        // resurrect an attribute-selected option.
        let current = selected_options(dom, select);
        for o in options(dom, select) {
            dom.control_state_mut(o).selected = Some(o != option && current.contains(&o));
        }
        return;
    }
    dom.control_state_mut(option).selected = Some(on);
}

/// `select.selectedIndex` (`-1` if none).
pub fn selected_index(dom: &Dom, select: NodeId) -> i32 {
    let opts = options(dom, select);
    selected_options(dom, select)
        .first()
        .and_then(|s| opts.iter().position(|o| o == s))
        .map_or(-1, |i| i as i32)
}

/// Sets `select.selectedIndex`.
pub fn set_selected_index(dom: &mut Dom, select: NodeId, index: i32) {
    let opts = options(dom, select);
    for (i, &o) in opts.iter().enumerate() {
        dom.control_state_mut(o).selected = Some(i as i32 == index);
    }
}

/// `select.value`: the value of the first selected option.
pub fn select_value(dom: &Dom, select: NodeId) -> String {
    selected_options(dom, select)
        .first()
        .map(|&o| option_value(dom, o))
        .unwrap_or_default()
}

/// Sets `select.value`: selects the first option with that value.
pub fn set_select_value(dom: &mut Dom, select: NodeId, v: &str) {
    let opts = options(dom, select);
    let mut found = false;
    for o in opts {
        let hit = !found && option_value(dom, o) == v;
        found |= hit;
        dom.control_state_mut(o).selected = Some(hit);
    }
}

/// `option.text`: the text content with ASCII whitespace collapsed.
pub fn option_text(dom: &Dom, option: NodeId) -> String {
    let t = dom.text_content(option).unwrap_or_default();
    t.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
}

/// `option.value`: the `value` attribute, or the text.
pub fn option_value(dom: &Dom, option: NodeId) -> String {
    match dom.get_attribute(option, "value") {
        Some(v) => v.to_owned(),
        None => option_text(dom, option),
    }
}

/// `option.label`: the `label` attribute, or the text.
pub fn option_label(dom: &Dom, option: NodeId) -> String {
    match dom.get_attribute(option, "label") {
        Some(v) => v.to_owned(),
        None => option_text(dom, option),
    }
}

// ------------------------------------------------------------ reset

/// The reset algorithm of one resettable element.
pub fn reset_control(dom: &mut Dom, el: NodeId) {
    match control_kind(dom, el) {
        Some(ControlKind::Input(_) | ControlKind::TextArea) => {
            let s = dom.control_state_mut(el);
            s.value = None;
            s.checked = None;
            s.selection = None;
            s.user_interacted = false;
            s.scroll = (0.0, 0.0);
            if !s.files.is_empty() {
                s.files.clear();
                s.files_version += 1;
            }
        }
        Some(ControlKind::Select) => {
            for o in options(dom, el) {
                dom.control_state_mut(o).selected = None;
            }
            dom.control_state_mut(el).user_interacted = false;
        }
        _ => {}
    }
}

/// Resets every resettable element of `form`.
pub fn reset_form(dom: &mut Dom, form: NodeId) {
    for el in owner::listed_elements(dom, form) {
        if crate::types::is_resettable(dom, el) {
            reset_control(dom, el);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitization_per_type() {
        assert_eq!(sanitize(InputType::Text, "a\nb\rc", None), "abc");
        assert_eq!(sanitize(InputType::Url, "  http://x \n", None), "http://x");
        assert_eq!(
            sanitize(InputType::Email, " a@b.c , d@e.f ", None),
            "a@b.c,d@e.f"
        );
        assert_eq!(sanitize(InputType::Number, "12.5", None), "12.5");
        assert_eq!(sanitize(InputType::Number, "12px", None), "");
        assert_eq!(sanitize(InputType::Range, "", None), "50");
        assert_eq!(sanitize(InputType::Range, "300", None), "100");
        assert_eq!(sanitize(InputType::Color, "#ABCDEF", None), "#abcdef");
        assert_eq!(sanitize(InputType::Color, "red", None), "#000000");
        assert_eq!(sanitize(InputType::Date, "2024-02-29", None), "2024-02-29");
        assert_eq!(sanitize(InputType::Date, "2023-02-29", None), "");
        assert_eq!(sanitize(InputType::Time, "12:30:15.5", None), "12:30:15.5");
        assert_eq!(sanitize(InputType::Time, "24:00", None), "");
        assert_eq!(sanitize(InputType::Month, "2024-13", None), "");
        assert_eq!(sanitize(InputType::Week, "2024-W05", None), "2024-W05");
        assert_eq!(
            sanitize(InputType::DatetimeLocal, "2024-01-02 03:04", None),
            "2024-01-02T03:04"
        );
    }

    #[test]
    fn utf16_conversion() {
        let s = "a\u{1F600}b";
        assert_eq!(utf16_offset(s, 5), 3);
        assert_eq!(byte_offset(s, 3), 5);
        assert_eq!(byte_offset(s, 99), s.len());
    }
}
