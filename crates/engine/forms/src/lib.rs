//! HTML form controls (HTML Standard §4.10 and Rendering §15.5).
//!
//! The DOM keeps each control's raw internal slots
//! ([`rustomium_dom::forms::ControlState`]: value and dirty flag,
//! checkedness, option selectedness, selection, custom validity); this
//! crate implements their semantics, shared by the JS bindings (DOM APIs)
//! and the renderer (user interaction and painting):
//!
//! - [`types`]: element categories (listed, submittable, labelable, …) and
//!   the `input` type state;
//! - [`value`]: value sanitization per type, values, checkedness and radio
//!   groups, the selectedness setting algorithm of `select`, reset;
//! - [`owner`]: form owners (including the `form` attribute), listed
//!   elements, labels, disabledness, focusability and the sequential
//!   navigation order;
//! - [`validity`]: constraint validation (`required`, type, `pattern`,
//!   `min`/`max`/`step`, `minlength`/`maxlength`, custom errors) and
//!   validation messages;
//! - [`editing`]: text editing (insertion, deletion by grapheme or word,
//!   caret movement and selection);
//! - [`submit`]: the entry list, the three form encodings and the
//!   submission plan (action, method, target, body);
//! - [`autofill`]: sign-in forms for the password manager (find,
//!   capture, fill);
//! - [`activation`]: the checkbox / radio pre-activation and cancel steps;
//! - [`widget`]: which elements are drawn by the engine, their natural
//!   sizes, text layout and hit testing, and painting into a
//!   [`rustomium_gfx::DisplayList`] (light and dark palettes, `accent-color`,
//!   `caret-color`, `appearance: none`).
//!
//! `color` and the date/time types are edited as plain text fields; file
//! inputs have no picker and contribute no entries to submissions.

#![forbid(unsafe_code)]

pub mod activation;
pub mod autofill;
pub mod datetime;
pub mod editing;
pub mod number;
pub mod owner;
pub mod submit;
pub mod types;
pub mod validity;
pub mod value;
pub mod widget;

pub use editing::{Edit, Editor};
pub use types::{ButtonType, ControlKind, InputType};
pub use validity::Validity;
pub use widget::{PaintState, Widget};
