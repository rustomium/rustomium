//! Test hooks answering WPT's `test_driver.get_computed_role(el)` and
//! `test_driver.get_computed_label(el)` from the engine's accessibility
//! tree code (`rustomium-accessibility`).
//!
//! [`install_test_hooks`] defines `__rustomium_ax = { role(el), label(el) }`
//! in the current realm. Only test runners call it (`cargo xtask wpt`);
//! pages in the browser never see it. Styles come from the embedder's
//! [`crate::ViewHost::computed_style_property`] (without layout).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use oxide_js::vm::shape::attrs;
use oxide_js::vm::{CallCtx, JsResult, PropertyKey, Value, Vm};
use rustomium_accessibility::{AxDisplay, AxSource, AxStyle};
use rustomium_dom::{Dom, NodeId};

use crate::view::{ViewHost, host_of};

struct HookSource<'a> {
    dom: &'a Dom,
    document: NodeId,
    host: Rc<dyn ViewHost>,
    styles: RefCell<HashMap<NodeId, Option<AxStyle>>>,
}

/// The strings of a serialized `content` value (`"a" attr(x) "b"` → `ab`).
fn content_text(v: &str) -> Option<String> {
    let v = v.trim();
    if v == "none" || v == "normal" || v.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c == '"' || c == '\'' {
            let quote = c;
            while let Some(d) = chars.next() {
                if d == '\\' {
                    if let Some(e) = chars.next() {
                        out.push(e);
                    }
                } else if d == quote {
                    break;
                } else {
                    out.push(d);
                }
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

impl AxSource for HookSource<'_> {
    fn dom(&self) -> &Dom {
        self.dom
    }

    fn style(&self, el: NodeId) -> Option<AxStyle> {
        if let Some(s) = self.styles.borrow().get(&el) {
            return s.clone();
        }
        let prop = |pseudo: Option<&str>, name: &str| {
            self.host
                .computed_style_property(self.dom, self.document, el, pseudo, name, false)
        };
        let s = (|| {
            let display = prop(None, "display")?;
            let display = match display.trim() {
                "none" => AxDisplay::None,
                "contents" => AxDisplay::Contents,
                d if d.starts_with("inline") && d != "inline-table" => AxDisplay::Inline,
                "" => AxDisplay::Inline,
                _ => AxDisplay::Block,
            };
            let visible = prop(None, "visibility").is_none_or(|v| v.trim() == "visible");
            let overflow = prop(None, "overflow-y").unwrap_or_default();
            Some(AxStyle {
                display,
                visible,
                before: prop(Some("::before"), "content").and_then(|c| content_text(&c)),
                after: prop(Some("::after"), "content").and_then(|c| content_text(&c)),
                scrollable: matches!(overflow.trim(), "auto" | "scroll" | "hidden"),
            })
        })();
        self.styles.borrow_mut().insert(el, s.clone());
        s
    }
}

fn query(vm: &mut Vm, c: &CallCtx<'_>, label: bool) -> JsResult<Value> {
    let Some(node) = crate::view::node_arg(vm, &c.arg(0)) else {
        return Ok(Value::str(""));
    };
    let (Some(host), Some(doc)) = (host_of(vm), crate::view::document(vm)) else {
        return Ok(Value::str(""));
    };
    let env = crate::state::env(vm);
    let dom = env.dom.borrow();
    if !dom.contains(node) || dom.element(node).is_none() {
        return Ok(Value::str(""));
    }
    let src = HookSource {
        dom: &dom,
        document: doc,
        host,
        styles: RefCell::new(HashMap::new()),
    };
    let s = if label {
        rustomium_accessibility::computed_label(&src, node)
    } else {
        rustomium_accessibility::computed_role(&src, node)
    };
    Ok(Value::str(&s))
}

fn n_role(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    query(vm, c, false)
}

fn n_label(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    query(vm, c, true)
}

/// Defines `__rustomium_ax` (see the module documentation) on the
/// current realm's global object.
pub fn install_test_hooks(vm: &mut Vm) {
    let obj = vm.new_object();
    vm.root(&Value::Object(obj));
    let list: [(&'static str, oxide_js::vm::NativeFn); 2] = [("role", n_role), ("label", n_label)];
    for (name, f) in list {
        let func = vm.new_native(PropertyKey::from_static(name), 1, f, false);
        vm.define_value(
            obj,
            PropertyKey::from_static(name),
            Value::Object(func),
            attrs::WEC,
        );
    }
    let realm = vm.realm;
    if let Ok(f) = vm.eval_script_in(
        "(function (o) { Object.defineProperty(globalThis, '__rustomium_ax',          { value: o, writable: true, configurable: true }); })",
        realm,
    ) {
        let _ = vm.call(&f, Value::Undefined, &[Value::Object(obj)]);
    }
}

#[cfg(test)]
mod tests {
    use super::content_text;

    #[test]
    fn content_strings() {
        assert_eq!(content_text("\"a\" \"b\""), Some("ab".into()));
        assert_eq!(content_text("none"), None);
        assert_eq!(content_text("'x\\'y'"), Some("x'y".into()));
    }
}
