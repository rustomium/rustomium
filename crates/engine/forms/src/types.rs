//! Element categories of HTML §4.10.2 and the `input` type state.

use rustomium_dom::{Dom, Namespace, NodeId};

/// The state of an `input` element's `type` attribute (HTML §4.10.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputType {
    /// `hidden`
    Hidden,
    /// `text` (also the invalid value default)
    Text,
    /// `search`
    Search,
    /// `tel`
    Tel,
    /// `url`
    Url,
    /// `email`
    Email,
    /// `password`
    Password,
    /// `date`
    Date,
    /// `month`
    Month,
    /// `week`
    Week,
    /// `time`
    Time,
    /// `datetime-local`
    DatetimeLocal,
    /// `number`
    Number,
    /// `range`
    Range,
    /// `color`
    Color,
    /// `checkbox`
    Checkbox,
    /// `radio`
    Radio,
    /// `file`
    File,
    /// `submit`
    Submit,
    /// `image`
    Image,
    /// `reset`
    Reset,
    /// `button`
    Button,
}

impl InputType {
    /// Parses a `type` attribute value (ASCII case-insensitive); invalid
    /// and missing values map to [`InputType::Text`].
    pub fn parse(value: Option<&str>) -> InputType {
        let Some(v) = value else {
            return InputType::Text;
        };
        match v.to_ascii_lowercase().as_str() {
            "hidden" => InputType::Hidden,
            "search" => InputType::Search,
            "tel" => InputType::Tel,
            "url" => InputType::Url,
            "email" => InputType::Email,
            "password" => InputType::Password,
            "date" => InputType::Date,
            "month" => InputType::Month,
            "week" => InputType::Week,
            "time" => InputType::Time,
            "datetime-local" => InputType::DatetimeLocal,
            "number" => InputType::Number,
            "range" => InputType::Range,
            "color" => InputType::Color,
            "checkbox" => InputType::Checkbox,
            "radio" => InputType::Radio,
            "file" => InputType::File,
            "submit" => InputType::Submit,
            "image" => InputType::Image,
            "reset" => InputType::Reset,
            "button" => InputType::Button,
            _ => InputType::Text,
        }
    }

    /// The canonical keyword (`input.type`).
    pub fn as_str(self) -> &'static str {
        match self {
            InputType::Hidden => "hidden",
            InputType::Text => "text",
            InputType::Search => "search",
            InputType::Tel => "tel",
            InputType::Url => "url",
            InputType::Email => "email",
            InputType::Password => "password",
            InputType::Date => "date",
            InputType::Month => "month",
            InputType::Week => "week",
            InputType::Time => "time",
            InputType::DatetimeLocal => "datetime-local",
            InputType::Number => "number",
            InputType::Range => "range",
            InputType::Color => "color",
            InputType::Checkbox => "checkbox",
            InputType::Radio => "radio",
            InputType::File => "file",
            InputType::Submit => "submit",
            InputType::Image => "image",
            InputType::Reset => "reset",
            InputType::Button => "button",
        }
    }

    /// Text-like types edited as a single line of text. Date/time types
    /// are edited as plain text for now (no picker).
    pub fn is_text_field(self) -> bool {
        matches!(
            self,
            InputType::Text
                | InputType::Search
                | InputType::Tel
                | InputType::Url
                | InputType::Email
                | InputType::Password
                | InputType::Number
                | InputType::Date
                | InputType::Month
                | InputType::Week
                | InputType::Time
                | InputType::DatetimeLocal
        )
    }

    /// Types whose value mode is "value" (HTML §4.10.5.4).
    pub fn value_mode(self) -> ValueMode {
        match self {
            InputType::Hidden
            | InputType::Submit
            | InputType::Image
            | InputType::Reset
            | InputType::Button => ValueMode::Default,
            InputType::Checkbox | InputType::Radio => ValueMode::DefaultOn,
            InputType::File => ValueMode::Filename,
            _ => ValueMode::Value,
        }
    }

    /// Whether `select()` / `selectionStart` & co. apply.
    pub fn has_selection_api(self) -> bool {
        matches!(
            self,
            InputType::Text
                | InputType::Search
                | InputType::Url
                | InputType::Tel
                | InputType::Password
        )
    }

    /// Whether the type is a button (submit, reset, image, button).
    pub fn is_button(self) -> bool {
        matches!(
            self,
            InputType::Submit | InputType::Reset | InputType::Button | InputType::Image
        )
    }

    /// Types for which `readonly` applies.
    pub fn readonly_applies(self) -> bool {
        self.is_text_field()
    }

    /// Types for which `required` applies.
    pub fn required_applies(self) -> bool {
        self.is_text_field()
            || matches!(
                self,
                InputType::Checkbox | InputType::Radio | InputType::File
            )
    }

    /// Types for which `placeholder` applies.
    pub fn placeholder_applies(self) -> bool {
        matches!(
            self,
            InputType::Text
                | InputType::Search
                | InputType::Url
                | InputType::Tel
                | InputType::Email
                | InputType::Password
                | InputType::Number
        )
    }

    /// Types for which `min` / `max` / `step` apply.
    pub fn is_numeric(self) -> bool {
        matches!(self, InputType::Number | InputType::Range)
    }

    /// Types for which `minlength` / `maxlength` / `pattern` apply.
    pub fn length_applies(self) -> bool {
        matches!(
            self,
            InputType::Text
                | InputType::Search
                | InputType::Url
                | InputType::Tel
                | InputType::Email
                | InputType::Password
        )
    }

    /// Whether implicit submission is blocked by this field type
    /// ("fields that block implicit submission").
    pub fn blocks_implicit_submission(self) -> bool {
        self.is_text_field()
    }
}

/// The value mode of an `input` (HTML §4.10.5.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueMode {
    /// `value`: the value is the element's own (dirty-able) value.
    Value,
    /// `default`: reflects the `value` attribute, or `""`.
    Default,
    /// `default/on`: reflects the `value` attribute, or `"on"`.
    DefaultOn,
    /// `filename`.
    Filename,
}

/// What kind of form-associated element a node is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlKind {
    /// `<input>` with its type.
    Input(InputType),
    /// `<button>` (`type` submit / reset / button).
    Button(ButtonType),
    /// `<select>`.
    Select,
    /// `<textarea>`.
    TextArea,
    /// `<output>`.
    Output,
    /// `<fieldset>`.
    FieldSet,
    /// `<object>`.
    Object,
    /// A form-associated custom element.
    Custom,
}

/// The type of a `<button>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonType {
    /// `submit` (the default).
    Submit,
    /// `reset`.
    Reset,
    /// `button`.
    Button,
}

impl ButtonType {
    /// `button.type`.
    pub fn as_str(self) -> &'static str {
        match self {
            ButtonType::Submit => "submit",
            ButtonType::Reset => "reset",
            ButtonType::Button => "button",
        }
    }
}

/// Whether `el` is an HTML element named `name`.
pub fn is_html(dom: &Dom, el: NodeId, name: &str) -> bool {
    dom.contains(el) && dom.is_html_element(el, name)
}

/// The local name of an HTML element.
pub fn html_name(dom: &Dom, el: NodeId) -> Option<&str> {
    if !dom.contains(el) {
        return None;
    }
    let e = dom.element(el)?;
    (e.namespace == Some(Namespace::Html)).then_some(&*e.local_name)
}

/// Whether activating a control of this type shows a picker (dates, times
/// and colours; files have their own chooser).
pub fn has_picker(t: InputType) -> bool {
    matches!(
        t,
        InputType::Date
            | InputType::Month
            | InputType::Week
            | InputType::Time
            | InputType::DatetimeLocal
            | InputType::Color
    )
}

/// The `type` state of an `input`.
pub fn input_type(dom: &Dom, el: NodeId) -> InputType {
    InputType::parse(dom.get_attribute(el, "type"))
}

/// The type of a `<button>`.
pub fn button_type(dom: &Dom, el: NodeId) -> ButtonType {
    match dom
        .get_attribute(el, "type")
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("reset") => ButtonType::Reset,
        Some("button") => ButtonType::Button,
        Some("submit") => ButtonType::Submit,
        // The Auto state (missing or invalid value): a button that
        // commands another element is not a submit button.
        _ if dom.get_attribute(el, "commandfor").is_some()
            || dom.get_attribute(el, "command").is_some() =>
        {
            ButtonType::Button
        }
        _ => ButtonType::Submit,
    }
}

/// The control kind of `el`, if it is a listed form-associated element.
pub fn control_kind(dom: &Dom, el: NodeId) -> Option<ControlKind> {
    Some(match html_name(dom, el)? {
        "input" => ControlKind::Input(input_type(dom, el)),
        "button" => ControlKind::Button(button_type(dom, el)),
        "select" => ControlKind::Select,
        "textarea" => ControlKind::TextArea,
        "output" => ControlKind::Output,
        "fieldset" => ControlKind::FieldSet,
        "object" => ControlKind::Object,
        _ if dom.form_associated(el).is_some() => ControlKind::Custom,
        _ => return None,
    })
}

/// Listed elements (`form.elements`): button, fieldset, input, object,
/// output, select, textarea, form-associated custom elements.
pub fn is_listed(dom: &Dom, el: NodeId) -> bool {
    control_kind(dom, el).is_some()
}

/// Submittable elements: button, input, select, textarea, form-associated
/// custom elements.
pub fn is_submittable(dom: &Dom, el: NodeId) -> bool {
    matches!(
        control_kind(dom, el),
        Some(
            ControlKind::Input(_)
                | ControlKind::Button(_)
                | ControlKind::Select
                | ControlKind::TextArea
                | ControlKind::Custom
        )
    )
}

/// Resettable elements: input, output, select, textarea (form-associated
/// custom elements reset themselves in their `formResetCallback`).
pub fn is_resettable(dom: &Dom, el: NodeId) -> bool {
    matches!(
        control_kind(dom, el),
        Some(
            ControlKind::Input(_)
                | ControlKind::Output
                | ControlKind::Select
                | ControlKind::TextArea
        )
    )
}

/// Labelable elements: button, input (not hidden), meter, output,
/// progress, select, textarea, form-associated custom elements.
pub fn is_labelable(dom: &Dom, el: NodeId) -> bool {
    match html_name(dom, el) {
        Some("button" | "meter" | "output" | "progress" | "select" | "textarea") => true,
        Some("input") => input_type(dom, el) != InputType::Hidden,
        Some(_) => dom.form_associated(el).is_some(),
        None => false,
    }
}

/// Whether `el` is a submit button (`input type=submit|image`,
/// `button type=submit`).
pub fn is_submit_button(dom: &Dom, el: NodeId) -> bool {
    matches!(
        control_kind(dom, el),
        Some(
            ControlKind::Input(InputType::Submit | InputType::Image)
                | ControlKind::Button(ButtonType::Submit)
        )
    )
}

/// Whether `el` is a text control the user edits (text-like `input`,
/// `textarea`).
pub fn is_text_control(dom: &Dom, el: NodeId) -> bool {
    match control_kind(dom, el) {
        Some(ControlKind::Input(t)) => t.is_text_field(),
        Some(ControlKind::TextArea) => true,
        _ => false,
    }
}
