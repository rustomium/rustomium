//! XPath: `document.evaluate()`, `XPathEvaluator`, `XPathExpression` and
//! `XPathResult` (`xpath.js`, over [`rustomium_dom::xpath`]).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use oxide_js::vm::{CallCtx, JsResult, PropertyKey, Value, Vm};
use rustomium_dom::xpath::{self, Expression, XNode};

/// The globals the prelude defines.
pub(crate) const GLOBALS: &[&str] = &["XPathResult", "XPathExpression", "XPathEvaluator"];

pub(crate) const XPATH_PRELUDE: &str = include_str!("xpath.js");

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("prefixes", 1, n_prefixes),
    ("evaluate", 4, n_evaluate),
    ("domVersion", 0, crate::compat::n_dom_version),
];

/// Runs the prelude in the current realm.
pub(crate) fn install_xpath_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:xpath", XPATH_PRELUDE, NATIVES);
}

/// How many parsed expressions are kept (pages evaluate the same few many
/// times).
const CACHED: usize = 32;

/// An expression's text, its prefixes with their namespaces, and its
/// parsed form.
type Parsed = (String, Vec<String>, Rc<Expression>);

thread_local! {
    /// The last expressions evaluated, the latest at the end.
    static CACHE: RefCell<Vec<Parsed>> = const { RefCell::new(Vec::new()) };
}

fn parse(text: &str, spaces: Vec<String>) -> Result<Rc<Expression>, xpath::Error> {
    let cached = CACHE.with_borrow_mut(|c| {
        let i = c.iter().position(|e| e.0 == text && e.1 == spaces)?;
        let e = c.remove(i);
        let parsed = e.2.clone();
        c.push(e);
        Some(parsed)
    });
    if let Some(e) = cached {
        return Ok(e);
    }
    let pairs = spaces.as_chunks::<2>().0;
    let namespaces: HashMap<&str, &str> = pairs.iter().map(|[p, url]| (&**p, &**url)).collect();
    let e = Rc::new(Expression::parse(text, &mut |p| {
        namespaces.get(p).map(|&url| url.to_owned())
    })?);
    CACHE.with_borrow_mut(|c| {
        if c.len() == CACHED {
            c.remove(0);
        }
        c.push((text.to_owned(), spaces, e.clone()));
    });
    Ok(e)
}

/// `N.prefixes(text)`: the namespace prefixes of an expression, each once;
/// `null` if it is not a valid expression.
fn n_prefixes(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = vm.to_string(&c.arg(0))?.to_rust_string();
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let parsed = Expression::parse(&text, &mut |p| {
        if seen.insert(p.to_owned()) {
            found.push(Value::str(p));
        }
        Some(String::new())
    });
    if parsed.is_err() {
        return Ok(Value::Null);
    }
    Ok(Value::Object(vm.new_array(found)))
}

/// `N.evaluate(text, [prefix, namespace, …], node, type)`: [type, value],
/// converted to the type unless that is 0; or the number of an error (1:
/// syntax, 3: a value that is not a node-set is used as one).
fn n_evaluate(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = vm.to_string(&c.arg(0))?.to_rust_string();
    let mut spaces = Vec::new();
    if let Value::Object(list) = c.arg(1) {
        let n = vm.get_prop(list, "length")?;
        for i in 0..vm.to_number(&n)? as u32 {
            let v = vm.get_v(&c.arg(1), &PropertyKey::from(i.to_string().as_str()))?;
            spaces.push(vm.to_string(&v)?.to_rust_string());
        }
    }
    let Some(node) = crate::rt::wrap::node_of_value(vm, &c.arg(2)) else {
        return Ok(Value::Number(3.0));
    };
    let wanted = vm.to_number(&c.arg(3))? as u8;
    let env = crate::state::env(vm);
    let value = parse(&text, spaces).and_then(|e| {
        let dom = env.dom.borrow();
        let v = e.evaluate(&dom, node)?;
        Ok(match wanted {
            1 => xpath::Value::Number(xpath::number(&dom, &v)),
            2 => xpath::Value::String(xpath::string(&dom, &v)),
            3 => xpath::Value::Boolean(xpath::boolean(&v)),
            _ => v,
        })
    });
    let (kind, value) = match value {
        Err(xpath::Error::Type) => return Ok(Value::Number(3.0)),
        Err(_) => return Ok(Value::Number(1.0)),
        Ok(xpath::Value::Number(n)) => (1.0, Value::Number(n)),
        Ok(xpath::Value::String(s)) => (2.0, Value::str(&s)),
        Ok(xpath::Value::Boolean(b)) => (3.0, Value::Bool(b)),
        Ok(xpath::Value::Nodes(set)) => {
            let mut nodes = Vec::with_capacity(set.len());
            for n in set {
                let id = match n {
                    XNode::Node(n) => Some(n),
                    XNode::Attribute(el, i) => {
                        crate::dom::attrs::attr_node_at(&mut env.dom.borrow_mut(), el, i)
                    }
                };
                // (New wrappers are rooted until this returns.)
                nodes.extend(id.map(|n| Value::Object(crate::rt::wrap::wrap_node(vm, n))));
            }
            (4.0, Value::Object(vm.new_array(nodes)))
        }
    };
    Ok(Value::Object(
        vm.new_array(vec![Value::Number(kind), value]),
    ))
}
