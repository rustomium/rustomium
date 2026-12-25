//! Constraint validation (HTML §4.10.20): the `ValidityState` flags, the
//! validation messages and `checkValidity()`.

use rustomium_dom::{Dom, NodeId};

use crate::number::{parse_valid_float, serialize_float};
use crate::owner::{self, is_mutable, will_validate};
use crate::types::{ControlKind, InputType, control_kind};
use crate::value::{self, checked, raw_value, selected_options};

/// The `ValidityState` flags of one element.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Validity {
    /// `valueMissing`
    pub value_missing: bool,
    /// `typeMismatch`
    pub type_mismatch: bool,
    /// `patternMismatch`
    pub pattern_mismatch: bool,
    /// `tooLong`
    pub too_long: bool,
    /// `tooShort`
    pub too_short: bool,
    /// `rangeUnderflow`
    pub range_underflow: bool,
    /// `rangeOverflow`
    pub range_overflow: bool,
    /// `stepMismatch`
    pub step_mismatch: bool,
    /// `badInput`
    pub bad_input: bool,
    /// `customError`
    pub custom_error: bool,
}

impl Validity {
    /// `valid`: no flag is set.
    pub fn valid(&self) -> bool {
        *self == Validity::default()
    }
}

/// A valid e-mail address (the HTML Standard's grammar).
///
/// <https://html.spec.whatwg.org/multipage/input.html#valid-e-mail-address>
pub fn is_valid_email(s: &str) -> bool {
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    let local_ok = !local.is_empty()
        && local
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".!#$%&'*+/=?^_`{|}~-".contains(c));
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    local_ok && domain.split('.').all(label_ok)
}

fn is_valid_url(s: &str) -> bool {
    rustomium_url::Url::parse(s).is_ok()
}

/// Whether `value` matches the `pattern` attribute (compiled as
/// `^(?:pattern)$` with the `v` flag). Invalid patterns match everything.
pub fn pattern_matches(pattern: &str, value: &str) -> bool {
    let src: Vec<u16> = format!("^(?:{pattern})$").encode_utf16().collect();
    let flags = oxide_js_regexp::Flags {
        unicode_sets: true,
        ..Default::default()
    };
    let Ok(re) = oxide_js_regexp::Regex::new(&src, flags) else {
        return true;
    };
    let input: Vec<u16> = value.encode_utf16().collect();
    let mut budget = 1_000_000u64;
    !matches!(re.match_at(&input, 0, &mut budget), Ok(None))
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn length_attr(dom: &Dom, el: NodeId, name: &str) -> Option<usize> {
    dom.get_attribute(el, name)
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|&n| n >= 0)
        .map(|n| n as usize)
}

/// Whether a `select`'s first option is a placeholder label option
/// (required, single, display size 1, first option with empty value and
/// child of the select).
fn placeholder_option(dom: &Dom, select: NodeId) -> Option<NodeId> {
    if value::is_multiple(dom, select) || value::display_size(dom, select) != 1 {
        return None;
    }
    let first = *value::options(dom, select).first()?;
    (dom.parent(first) == Some(select) && value::option_value(dom, first).is_empty())
        .then_some(first)
}

/// The validity flags of `el`.
pub fn validity(dom: &Dom, el: NodeId) -> Validity {
    if let Some(form) = dom.form_associated(el) {
        let f = form.validity;
        return Validity {
            value_missing: f[0],
            type_mismatch: f[1],
            pattern_mismatch: f[2],
            too_long: f[3],
            too_short: f[4],
            range_underflow: f[5],
            range_overflow: f[6],
            step_mismatch: f[7],
            bad_input: f[8],
            custom_error: f[9],
        };
    }
    let mut v = Validity {
        custom_error: dom
            .control_state(el)
            .is_some_and(|s| !s.custom_validity.is_empty()),
        ..Validity::default()
    };
    let user_edited = dom.control_state(el).is_some_and(|s| s.user_interacted);
    let required = dom.has_attribute(el, "required");
    match control_kind(dom, el) {
        Some(ControlKind::Input(t)) => {
            let raw = raw_value(dom, el);
            let val = value::value(dom, el);
            if t.required_applies() && required && is_mutable(dom, el) {
                v.value_missing = match t {
                    InputType::Checkbox => !checked(dom, el),
                    InputType::Radio => {
                        !value::radio_group(dom, el).iter().any(|&r| checked(dom, r))
                    }
                    InputType::File => value::files(dom, el).is_empty(),
                    _ => val.is_empty(),
                };
            }
            if t == InputType::Radio && required && !v.value_missing {
                v.value_missing = !value::radio_group(dom, el).iter().any(|&r| checked(dom, r));
            }
            if !val.is_empty() {
                let multiple = dom.has_attribute(el, "multiple");
                match t {
                    InputType::Email => {
                        v.type_mismatch = if multiple {
                            !val.split(',').all(is_valid_email)
                        } else {
                            !is_valid_email(&val)
                        };
                    }
                    InputType::Url => v.type_mismatch = !is_valid_url(&val),
                    _ => {}
                }
                if t.length_applies()
                    && let Some(p) = dom.get_attribute(el, "pattern")
                {
                    v.pattern_mismatch = if t == InputType::Email && multiple {
                        !val.split(',').all(|x| pattern_matches(p, x))
                    } else {
                        !pattern_matches(p, &val)
                    };
                }
            }
            if t.length_applies() && user_edited {
                let n = utf16_len(&raw);
                if let Some(max) = length_attr(dom, el, "maxlength") {
                    v.too_long = n > max;
                }
                if let Some(min) = length_attr(dom, el, "minlength") {
                    v.too_short = n > 0 && n < min;
                }
            }
            if t == InputType::Number && !raw.is_empty() && parse_valid_float(&raw).is_none() {
                v.bad_input = true;
            }
            if (t.is_numeric() || crate::datetime::is_datetime(t))
                && let Some(n) = value::value_as_number(dom, el)
            {
                let info = value::step_info(dom, el);
                let (min, max) = (
                    value::typed_attribute(dom, el, "min"),
                    value::typed_attribute(dom, el, "max"),
                );
                let reversed = matches!((min, max), (Some(a), Some(b)) if a > b);
                if t == InputType::Time && reversed {
                    // A reversed time range wraps around midnight.
                    let (a, b) = (min.unwrap_or(0.0), max.unwrap_or(0.0));
                    v.range_underflow = n > b && n < a;
                    v.range_overflow = v.range_underflow;
                } else {
                    if let Some(min) = min {
                        v.range_underflow = n < min;
                    }
                    if let Some(max) = max {
                        v.range_overflow = n > max;
                    }
                }
                v.step_mismatch = !info.matches_step(n);
            }
        }
        Some(ControlKind::TextArea) => {
            let raw = raw_value(dom, el);
            if required && is_mutable(dom, el) {
                v.value_missing = raw.is_empty();
            }
            if user_edited {
                let n = utf16_len(&raw.replace("\r\n", "\n"));
                if let Some(max) = length_attr(dom, el, "maxlength") {
                    v.too_long = n > max;
                }
                if let Some(min) = length_attr(dom, el, "minlength") {
                    v.too_short = n > 0 && n < min;
                }
            }
        }
        Some(ControlKind::Select) if required && !owner::is_disabled(dom, el) => {
            let sel = selected_options(dom, el);
            v.value_missing =
                sel.is_empty() || (sel.len() == 1 && placeholder_option(dom, el) == Some(sel[0]));
        }
        _ => {}
    }
    v
}

/// Whether `el` satisfies its constraints (`:valid`): not a candidate for
/// constraint validation, or valid.
pub fn is_valid(dom: &Dom, el: NodeId) -> bool {
    !will_validate(dom, el) || validity(dom, el).valid()
}

/// Whether a `form` or `fieldset` contains an invalid control (`:invalid`
/// on forms and fieldsets).
pub fn container_invalid(dom: &Dom, container: NodeId) -> bool {
    if crate::types::is_html(dom, container, "form") {
        return owner::listed_elements(dom, container)
            .into_iter()
            .any(|e| !is_valid(dom, e));
    }
    dom.descendants(container)
        .skip(1)
        .any(|e| crate::types::is_submittable(dom, e) && !is_valid(dom, e))
}

/// `validationMessage`: empty when the element is valid or not a candidate
/// (a form-associated custom element's is what it set).
pub fn validation_message(dom: &Dom, el: NodeId) -> String {
    if let Some(form) = dom.form_associated(el) {
        return form.message.clone();
    }
    if !will_validate(dom, el) {
        return String::new();
    }
    let v = validity(dom, el);
    if v.custom_error {
        return dom
            .control_state(el)
            .map(|s| s.custom_validity.clone())
            .unwrap_or_default();
    }
    let kind = control_kind(dom, el);
    if v.value_missing {
        return match kind {
            Some(ControlKind::Input(InputType::Checkbox)) => {
                "Please check this box if you want to proceed.".into()
            }
            Some(ControlKind::Input(InputType::Radio)) | Some(ControlKind::Select) => {
                "Please select one of these options.".into()
            }
            Some(ControlKind::Input(InputType::File)) => "Please select a file.".into(),
            _ => "Please fill out this field.".into(),
        };
    }
    if v.bad_input {
        return "Please enter a number.".into();
    }
    if v.type_mismatch {
        return match kind {
            Some(ControlKind::Input(InputType::Email)) => {
                let val = value::value(dom, el);
                if !val.contains('@') {
                    format!(
                        "Please include an '@' in the email address. '{val}' is missing an '@'."
                    )
                } else {
                    "Please enter an email address.".into()
                }
            }
            _ => "Please enter a URL.".into(),
        };
    }
    if v.pattern_mismatch {
        return match dom.get_attribute(el, "title") {
            Some(t) if !t.is_empty() => format!("Please match the requested format.\n{t}"),
            _ => "Please match the requested format.".into(),
        };
    }
    let len = utf16_len(&raw_value(dom, el));
    if v.too_long {
        let max = length_attr(dom, el, "maxlength").unwrap_or(0);
        return format!(
            "Please shorten this text to {max} characters or less (you are currently using {len} characters)."
        );
    }
    if v.too_short {
        let min = length_attr(dom, el, "minlength").unwrap_or(0);
        return format!(
            "Please lengthen this text to {min} characters or more (you are currently using {len} characters)."
        );
    }
    if v.range_underflow {
        let min = dom.get_attribute(el, "min").unwrap_or("").trim();
        return format!("Value must be greater than or equal to {min}.");
    }
    if v.range_overflow {
        let max = dom.get_attribute(el, "max").unwrap_or("").trim();
        return format!("Value must be less than or equal to {max}.");
    }
    if v.step_mismatch {
        let info = value::step_info(dom, el);
        if let (Some(step), Some(n)) = (info.step, parse_valid_float(&value::value(dom, el))) {
            let k = ((n - info.base) / step).floor();
            let lo = info.base + k * step;
            let hi = lo + step;
            return format!(
                "Please enter a valid value. The two nearest valid values are {} and {}.",
                serialize_float(lo),
                serialize_float(hi)
            );
        }
        return "Please enter a valid value.".into();
    }
    String::new()
}

/// `setCustomValidity(message)`.
pub fn set_custom_validity(dom: &mut Dom, el: NodeId, message: &str) {
    dom.control_state_mut(el).custom_validity = message.to_owned();
}

/// The invalid submittable elements of a form, in tree order (what
/// "statically validate the constraints" returns as unhandled).
pub fn invalid_controls(dom: &Dom, form: NodeId) -> Vec<NodeId> {
    owner::listed_elements(dom, form)
        .into_iter()
        .filter(|&e| crate::types::is_submittable(dom, e) && !is_valid(dom, e))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emails() {
        assert!(is_valid_email("a@b"));
        assert!(is_valid_email("first.last+tag@example.co.uk"));
        assert!(!is_valid_email("a@"));
        assert!(!is_valid_email("@b"));
        assert!(!is_valid_email("a b@c"));
        assert!(!is_valid_email("a@-b.c"));
    }

    #[test]
    fn patterns() {
        assert!(pattern_matches("[0-9]{3}", "123"));
        assert!(!pattern_matches("[0-9]{3}", "1234"));
        assert!(!pattern_matches("[0-9]{3}", "12a"));
        assert!(pattern_matches("a|b", "b"));
        assert!(pattern_matches("(", "anything"));
    }
}
