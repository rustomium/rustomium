//! CSS Font Loading (`FontFace`, `FontFaceSet`, `document.fonts`): the
//! native half. The API is written in JavaScript ([`FONTS_PRELUDE`]);
//! script-created faces are registered with the embedder through
//! [`crate::ViewHost::register_font`], and the embedder reports the state of
//! `@font-face` faces with the `fontsUpdated` prelude hook (see
//! [`crate::view::call_hook`]).

use oxide_js::vm::object::ObjectKind;
use oxide_js::vm::{CallCtx, JsResult, Value, Vm};

/// The script-facing implementation, in JavaScript.
pub const FONTS_PRELUDE: &str = include_str!("fonts.js");

/// The CSS descriptors of a script-created `FontFace` (as CSS text).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FontDescriptors {
    /// `font-weight`, e.g. `bold` or `100 900`.
    pub weight: String,
    /// `font-style`.
    pub style: String,
    /// `font-stretch`.
    pub stretch: String,
    /// `unicode-range`.
    pub unicode_range: String,
}

fn string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

/// `N.register(family, buffer, weight, style, stretch, unicodeRange)`:
/// `undefined`, or an error message.
fn n_register(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let family = string(vm, &c.arg(0))?;
    let data = match c.arg(1) {
        Value::Object(o) => match &vm.obj_for_kind(o).kind {
            ObjectKind::ArrayBuffer(b) => b.bytes.get().map(<[u8]>::to_vec).unwrap_or_default(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    let descriptors = FontDescriptors {
        weight: string(vm, &c.arg(2))?,
        style: string(vm, &c.arg(3))?,
        stretch: string(vm, &c.arg(4))?,
        unicode_range: string(vm, &c.arg(5))?,
    };
    let result = match crate::view::host_of(vm) {
        Some(h) => h.register_font(&family, &data, &descriptors),
        // Without an embedder (workers, headless runs) only validate; the
        // face is also made available to canvas text.
        None => match data.get(..4) {
            Some(b"wOFF" | b"wOF2" | b"OTTO" | b"true" | b"ttcf" | [0, 1, 0, 0]) => {
                let _ = crate::canvas::register_worker_font(&family, &data);
                Ok(())
            }
            _ => Err("The font data could not be decoded".into()),
        },
    };
    Ok(match result {
        Ok(()) => Value::Undefined,
        Err(e) => Value::str(&e),
    })
}

/// `N.registerLocal(family, localName)`: makes the installed font
/// `localName` (a `local()` source) available as `family`; `false` if no
/// such font is installed (or the document has no system fonts).
fn n_register_local(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let family = string(vm, &c.arg(0))?;
    let local = string(vm, &c.arg(1))?;
    let Some(fonts) = crate::view::host_of(vm).and_then(|h| h.font_context()) else {
        return Ok(Value::Bool(false));
    };
    let face = rustomium_text::WebFontFace::new(family);
    let found = fonts.borrow_mut().register_local_font(&local, &face);
    Ok(Value::Bool(found))
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("register", 6, n_register),
    ("registerLocal", 2, n_register_local),
    ("setHook", 2, crate::view::n_set_hook),
    ("allowed", 2, crate::csp::n_allowed),
];

/// Runs [`FONTS_PRELUDE`] in the current realm.
pub(crate) fn install_fonts_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:fonts", FONTS_PRELUDE, NATIVES);
}
