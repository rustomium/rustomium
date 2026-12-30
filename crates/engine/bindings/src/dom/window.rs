//! `Window` (the global object), `Location` (read-only basics),
//! `Navigator`, `Performance`, `console` and timers.
//!
//! <https://html.spec.whatwg.org/multipage/nav-history-apis.html#the-window-object>

use rustomium_dom::NodeId;

use crate::Imp;
use crate::generated::{
    LOCATION_CLASS, LOCATION_SPEC, LocationMethods, NAVIGATOR_CLASS, NAVIGATOR_SPEC,
    NavigatorMethods, PERFORMANCE_CLASS, PERFORMANCE_SPEC, PerformanceMethods, WindowMethods,
    consoleMethods, dicts, unions,
};
use crate::rt::{self, HostData, JsResult, ObjRef, ObjectKind, PropertyKey, Value, Vm};
use crate::state::{ConsoleMessage, Timer, env};

/// The Window's document (the document new nodes are created in by
/// constructors such as `new Text()`).
pub fn current_document(vm: &mut Vm) -> JsResult<NodeId> {
    let global = vm.current_realm().global;
    match crate::frames::current_window(vm)
        .and_then(|w| w.document.get())
        .or_else(|| crate::frames::window_document(vm, global))
    {
        Some(d) => Ok(d),
        None => Err(rt::dom_exception(
            vm,
            "InvalidStateError",
            "There is no document.",
        )),
    }
}

/// Sets `window.event`, returning the previous value.
pub fn swap_current_event(vm: &mut Vm, v: Value) -> Value {
    let g = vm.current_realm().global;
    match vm.host_data_mut(g) {
        Some(h) => {
            while h.slots.len() < 2 {
                h.slots.push(Value::Undefined);
            }
            std::mem::replace(&mut h.slots[1], v)
        }
        None => Value::Undefined,
    }
}

/// Records a console message.
pub fn console_message(vm: &Vm, level: &'static str, text: &str) {
    let env = env(vm);
    // The innermost script frame (DevTools shows `url:line`).
    let source = vm.capture_stack(None).and_then(|s| {
        let f = s.frames.iter().find(|f| f.path.is_some())?;
        let (line, col) = f.line_col();
        Some((f.path.as_deref()?.to_owned(), line, col))
    });
    let mut st = env.state.borrow_mut();
    if st.console_to_stderr {
        eprintln!("[console.{level}] {text}");
    }
    st.console.push(ConsoleMessage {
        level,
        text: text.to_owned(),
        source,
    });
    drop(st);
    // Browser messages about the page (DevTools `Log` domain).
    crate::inspector::log_entry(&env, level, text);
}

/// Adds an internal timer (a task after `timeout` ms that hidden pages do
/// not throttle); returns its id.
pub fn add_timer(
    vm: &mut Vm,
    callback: Value,
    args: Vec<Value>,
    timeout: f64,
    repeat: bool,
) -> u32 {
    push_timer(vm, callback, args, timeout, repeat, false)
}

/// "Timer initialization steps" on the global `this`: a string runs in its
/// realm, if its policy allows it (0 if not).
fn add_handler(
    vm: &mut Vm,
    this: ObjRef,
    handler: unions::DomStringOrFunction,
    arguments: Vec<Value>,
    timeout: f64,
    repeat: bool,
) -> JsResult<u32> {
    let mut text = match handler {
        unions::DomStringOrFunction::Function(f) => {
            return Ok(add_page_timer(vm, f, arguments, timeout, repeat));
        }
        unions::DomStringOrFunction::DomString(s) => s,
    };
    let env = env(vm);
    let realm = crate::frames::window_for_global(&env, this).map_or(vm.realm, |w| w.realm);
    let noted = env.state.borrow_mut().trusted_argument.take();
    let trusted = noted.is_some_and(|(k, t)| k == crate::trusted_types::SCRIPT && t == text);
    if !trusted && crate::trusted_types::required(vm, realm) {
        let global = if crate::integrity::is_worker(&env) {
            "WorkerGlobalScope"
        } else {
            "Window"
        };
        let what = if repeat { "setInterval" } else { "setTimeout" };
        text = crate::trusted_types::compliant(
            vm,
            realm,
            &Value::str(&text),
            crate::trusted_types::SCRIPT,
            &format!("{global} {what}"),
        )?;
    }
    let saved = std::mem::replace(&mut vm.realm, realm);
    let id = if crate::csp::timer_refused(vm, &text) {
        0
    } else {
        add_page_timer(vm, Value::str(&text), arguments, timeout, repeat)
    };
    vm.realm = saved;
    Ok(id)
}

/// Adds a page timer (`setTimeout`, `setInterval`, `AbortSignal.timeout`),
/// aligned while the page is hidden; returns its id.
pub fn add_page_timer(
    vm: &mut Vm,
    callback: Value,
    args: Vec<Value>,
    timeout: f64,
    repeat: bool,
) -> u32 {
    push_timer(vm, callback, args, timeout, repeat, true)
}

fn push_timer(
    vm: &mut Vm,
    callback: Value,
    args: Vec<Value>,
    timeout: f64,
    repeat: bool,
    throttle: bool,
) -> u32 {
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.next_timer_id += 1;
    let id = st.next_timer_id;
    st.timer_seq += 1;
    let nesting = st.timer_nesting + 1;
    let t = if timeout.is_finite() {
        timeout.max(0.0)
    } else {
        0.0
    };
    let t = crate::state::nested_delay(t, nesting);
    let due = st.timer_due(t);
    let seq = st.timer_seq;
    st.timers.push(Timer {
        id,
        due,
        seq,
        callback,
        args,
        repeat: repeat.then_some(t),
        nesting,
        throttle,
        realm: Some(vm.realm),
        priority: crate::scheduler::PRIORITY_NORMAL,
    });
    id
}

fn clear_timer(vm: &Vm, id: i32) {
    env(vm)
        .state
        .borrow_mut()
        .timers
        .retain(|t| t.id as i32 != id);
}

/// Navigates to a fragment of the current document: updates the URL and
/// queues a `hashchange` event. Other navigations are ignored. `replace`:
/// the current history entry goes.
pub fn navigate_fragment(vm: &mut Vm, new_url: &str, replace: bool) {
    let env = env(vm);
    let old = env.url.borrow().clone();
    let strip = |u: &str| u.split('#').next().unwrap_or(u).to_owned();
    if strip(&old) != strip(new_url) || old == new_url {
        return;
    }
    drop(env);
    crate::navigation::fragment_entry(vm, new_url, replace);
    let env = crate::state::env(vm);
    *env.url.borrow_mut() = new_url.to_owned();
    let document = env.windows.borrow().first().and_then(|w| w.document.get());
    drop(env);
    if let Some(document) = document {
        crate::dom::node::with_dom_mut(vm, |dom| {
            if let Some(d) = dom.document_data_mut(document) {
                d.url = Some(new_url.into());
            }
        });
    }
    let f = vm.new_native_with_slots(
        "hashchange",
        0,
        |vm, c| {
            let slots = vm.native_slots(c.callee).to_vec();
            let Some(g) = crate::state::env(vm).global.get() else {
                return Ok(Value::Undefined);
            };
            let proto = rt::interface_proto(vm, &crate::generated::HASH_CHANGE_EVENT_SPEC);
            let e = crate::dom::events::new_event_object(
                vm,
                &crate::generated::HASH_CHANGE_EVENT_CLASS,
                proto,
                "hashchange",
                true,
                false,
            );
            crate::dom::events::set_field(
                vm,
                e,
                "oldURL",
                slots.first().cloned().unwrap_or_default(),
            );
            crate::dom::events::set_field(
                vm,
                e,
                "newURL",
                slots.get(1).cloned().unwrap_or_default(),
            );
            crate::dom::events::dispatch(vm, g, e)?;
            Ok(Value::Undefined)
        },
        false,
        vec![Value::str(&old), Value::str(new_url)],
    );
    add_timer(vm, Value::Object(f), Vec::new(), 0.0, false);
}

/// Parts of a URL for `location`.
#[derive(Debug, Default)]
pub struct UrlParts {
    /// `protocol` (with `:`)
    pub protocol: String,
    /// `host` (with port)
    pub host: String,
    /// `hostname`
    pub hostname: String,
    /// `port`
    pub port: String,
    /// `pathname`
    pub pathname: String,
    /// `search` (with `?`)
    pub search: String,
    /// `hash` (with `#`)
    pub hash: String,
}

/// Splits an absolute URL (simple parser sufficient for `location`).
pub fn url_parts(url: &str) -> UrlParts {
    let mut p = UrlParts::default();
    let (rest, hash) = match url.find('#') {
        Some(i) => (&url[..i], &url[i..]),
        None => (url, ""),
    };
    p.hash = if hash.len() > 1 {
        hash.to_owned()
    } else {
        String::new()
    };
    let (rest, search) = match rest.find('?') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    p.search = if search.len() > 1 {
        search.to_owned()
    } else {
        String::new()
    };
    let Some(colon) = rest.find(':') else {
        p.pathname = rest.to_owned();
        return p;
    };
    p.protocol = rest[..=colon].to_owned();
    let after = &rest[colon + 1..];
    if let Some(auth) = after.strip_prefix("//") {
        let (host, path) = match auth.find('/') {
            Some(i) => (&auth[..i], &auth[i..]),
            None => (auth, "/"),
        };
        let host = host.rsplit('@').next().unwrap_or(host);
        p.host = host.to_owned();
        match host.rfind(':') {
            Some(i) if !host.ends_with(']') => {
                p.hostname = host[..i].to_owned();
                p.port = host[i + 1..].to_owned();
            }
            _ => p.hostname = host.to_owned(),
        }
        p.pathname = path.to_owned();
    } else {
        p.pathname = after.to_owned();
    }
    p
}

/// The `Location` object of the window (`[SameObject]`).
pub fn location_object(vm: &mut Vm) -> JsResult<ObjRef> {
    let g = vm.current_realm().global;
    location_object_of(vm, g)
}

/// The `Location` object of the window whose global is `g`.
pub fn location_object_of(vm: &mut Vm, g: ObjRef) -> JsResult<ObjRef> {
    if let Some(Value::Object(l)) = vm.host_data(g).and_then(|h| h.slots.get(2).cloned()) {
        return Ok(l);
    }
    let proto = rt::interface_proto(vm, &LOCATION_SPEC);
    let l = vm.new_object_with(
        Some(proto),
        ObjectKind::Host(Box::new(HostData::new(&LOCATION_CLASS))),
    );
    rt::install::define_unforgeables(vm, l, &LOCATION_SPEC);
    if let Some(h) = vm.host_data_mut(g) {
        while h.slots.len() < 3 {
            h.slots.push(Value::Undefined);
        }
        h.slots[2] = Value::Object(l);
    }
    Ok(l)
}

fn global_slot_object(
    vm: &mut Vm,
    slot: usize,
    spec: &'static rt::InterfaceSpec,
    class: &'static rt::HostClass,
    event_target: bool,
) -> ObjRef {
    let g = vm.current_realm().global;
    if let Some(Value::Object(o)) = vm.host_data(g).and_then(|h| h.slots.get(slot).cloned()) {
        return o;
    }
    let proto = rt::interface_proto(vm, spec);
    let mut hd = HostData::new(class);
    if event_target {
        hd.payload = Some(Box::new(crate::dom::events::EventTargetData::default()));
    }
    let o = vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd)));
    if let Some(h) = vm.host_data_mut(g) {
        while h.slots.len() <= slot {
            h.slots.push(Value::Undefined);
        }
        h.slots[slot] = Value::Object(o);
    }
    o
}

fn url(vm: &Vm) -> String {
    env(vm).url.borrow().clone()
}

/// The plain text of a console message: the console's formatter applied
/// when the first argument is a string (`%s %d %i %f %o %O` take the next
/// argument, `%c` takes its CSS and shows nothing, `%%` is `%`), then the
/// remaining arguments separated by spaces.
fn format_args(vm: &mut Vm, data: &[Value]) -> String {
    let mut parts = Vec::new();
    let mut rest = data;
    if let [Value::String(f), tail @ ..] = data
        && !tail.is_empty()
    {
        let fmt = f.to_rust_string();
        if fmt.contains('%') {
            let mut out = String::new();
            let mut args = tail.iter();
            let mut chars = fmt.chars().peekable();
            while let Some(c) = chars.next() {
                let spec = match (c, chars.peek()) {
                    ('%', Some(&d)) if "sdifoOc%".contains(d) => d,
                    _ => {
                        out.push(c);
                        continue;
                    }
                };
                chars.next();
                if spec == '%' {
                    out.push('%');
                    continue;
                }
                let Some(a) = args.next() else {
                    out.push('%');
                    out.push(spec);
                    continue;
                };
                match spec {
                    'c' => {}
                    'd' | 'i' => match a {
                        Value::Number(n) if n.is_finite() => out.push_str(&n.trunc().to_string()),
                        other => out.push_str(&arg_text(vm, other)),
                    },
                    _ => out.push_str(&arg_text(vm, a)),
                }
            }
            parts.push(out);
            rest = args.as_slice();
        }
    }
    for v in rest {
        parts.push(arg_text(vm, v));
    }
    parts.join(" ")
}

/// One console argument as plain text.
fn arg_text(vm: &mut Vm, v: &Value) -> String {
    match v {
        Value::String(s) => s.to_rust_string(),
        Value::Object(o) if matches!(vm.obj_for_kind(*o).kind, ObjectKind::Error(_)) => {
            crate::dom::events::describe(vm, v)
        }
        Value::Object(o) => crate::inspector::console_object_text(vm, *o),
        other => vm
            .to_string(other)
            .map(|s| s.to_rust_string())
            .unwrap_or_default(),
    }
}

impl WindowMethods for Imp {
    fn get_selection(vm: &mut Vm, this: ObjRef) -> JsResult<Option<ObjRef>> {
        let doc = vm
            .host_data(this)
            .and_then(|h| h.external)
            .map(NodeId::from_bits);
        match doc {
            Some(d) if crate::dom::node::with_dom(vm, |dom| dom.contains(d)) => {
                crate::dom::selection::get_selection(vm, d)
            }
            _ => Ok(None),
        }
    }
    fn custom_elements(vm: &mut Vm, this: ObjRef) -> JsResult<ObjRef> {
        Ok(crate::dom::custom_elements::registry_for_global(vm, this))
    }
    fn window(vm: &mut Vm, this: ObjRef) -> JsResult<ObjRef> {
        let _ = vm;
        Ok(this)
    }
    fn self_(_vm: &mut Vm, this: ObjRef) -> JsResult<ObjRef> {
        Ok(this)
    }
    fn document(vm: &mut Vm, this: ObjRef) -> JsResult<NodeId> {
        match crate::frames::window_for_global(&env(vm), this)
            .and_then(|w| w.document.get())
            .or_else(|| crate::frames::window_document(vm, this))
        {
            Some(d) => Ok(d),
            None => current_document(vm),
        }
    }
    fn name(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        // The navigable's target name (a nested one's starts as its
        // container's `name`).
        Ok(crate::frames::navigable_name(&env(vm), this))
    }
    fn set_name(vm: &mut Vm, this: ObjRef, value: String) -> JsResult<()> {
        crate::frames::set_navigable_name(&env(vm), this, value);
        Ok(())
    }
    fn location(vm: &mut Vm, this: ObjRef) -> JsResult<ObjRef> {
        location_object_of(vm, this)
    }
    fn status(_vm: &mut Vm, _this: ObjRef) -> JsResult<String> {
        Ok(String::new())
    }
    fn set_status(_vm: &mut Vm, _this: ObjRef, _value: String) -> JsResult<()> {
        Ok(())
    }
    fn closed(_vm: &mut Vm, _this: ObjRef) -> JsResult<bool> {
        Ok(false)
    }
    fn frames(_vm: &mut Vm, this: ObjRef) -> JsResult<ObjRef> {
        Ok(this)
    }
    fn length(vm: &mut Vm, this: ObjRef) -> JsResult<u32> {
        let env = env(vm);
        let n = env
            .windows
            .borrow()
            .iter()
            .filter(|w| w.parent == Some(this))
            .count();
        Ok(n as u32)
    }
    fn top(vm: &mut Vm, this: ObjRef) -> JsResult<Option<ObjRef>> {
        let env = env(vm);
        // An out-of-process iframe: the tab's top window is elsewhere.
        if crate::oopif::context(&env).is_some()
            && let Some(top) = crate::oopif::top_id(&env)
        {
            let o = crate::oopif::object_for(vm, top);
            return Ok(Some(crate::frames::window_value(vm, o)));
        }
        let mut cur = this;
        for _ in 0..=crate::frames::MAX_FRAME_DEPTH + 1 {
            match crate::frames::window_for_global(&env, cur).and_then(|w| w.parent) {
                Some(p) => cur = p,
                None => break,
            }
        }
        Ok(Some(crate::frames::window_value(vm, cur)))
    }
    fn opener(_vm: &mut Vm, _this: ObjRef) -> JsResult<Value> {
        Ok(Value::Null)
    }
    fn set_opener(_vm: &mut Vm, _this: ObjRef, _value: Value) -> JsResult<()> {
        Ok(())
    }
    fn parent(vm: &mut Vm, this: ObjRef) -> JsResult<Option<ObjRef>> {
        let env = env(vm);
        if let Some(p) = crate::oopif::root_parent(&env, this) {
            let o = crate::oopif::object_for(vm, p);
            return Ok(Some(crate::frames::window_value(vm, o)));
        }
        let p = crate::frames::window_for_global(&env, this)
            .and_then(|w| w.parent)
            .unwrap_or(this);
        Ok(Some(crate::frames::window_value(vm, p)))
    }
    fn frame_element(vm: &mut Vm, this: ObjRef) -> JsResult<Option<NodeId>> {
        // Null when the embedding document is cross-origin.
        let env = env(vm);
        let w = crate::frames::window_for_global(&env, this);
        Ok(
            w.filter(|w| w.parent.is_none_or(|p| crate::frames::can_access(vm, p)))
                .and_then(|w| w.frame),
        )
    }
    fn navigator(vm: &mut Vm, _this: ObjRef) -> JsResult<ObjRef> {
        Ok(global_slot_object(
            vm,
            3,
            &NAVIGATOR_SPEC,
            &NAVIGATOR_CLASS,
            false,
        ))
    }
    fn client_information(vm: &mut Vm, this: ObjRef) -> JsResult<ObjRef> {
        <Imp as WindowMethods>::navigator(vm, this)
    }
    fn origin_agent_cluster(_vm: &mut Vm, _this: ObjRef) -> JsResult<bool> {
        Ok(false)
    }
    fn event(vm: &mut Vm, this: ObjRef) -> JsResult<unions::EventOrUndefined> {
        Ok(
            match vm.host_data(this).and_then(|h| h.slots.get(1).cloned()) {
                Some(Value::Object(e)) => unions::EventOrUndefined::Event(e),
                _ => unions::EventOrUndefined::Undefined(()),
            },
        )
    }
    fn origin(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        let o = crate::frames::window_origin(&env(vm), this);
        Ok(crate::frames::display_origin(&o).to_owned())
    }
    fn is_secure_context(vm: &mut Vm, this: ObjRef) -> JsResult<bool> {
        let realm = crate::frames::window_for_global(&env(vm), this).map_or(vm.realm, |w| w.realm);
        Ok(crate::crypto::is_secure_context(vm, realm))
    }
    fn cross_origin_isolated(_vm: &mut Vm, _this: ObjRef) -> JsResult<bool> {
        Ok(false)
    }
    fn performance(vm: &mut Vm, _this: ObjRef) -> JsResult<ObjRef> {
        Ok(global_slot_object(
            vm,
            4,
            &PERFORMANCE_SPEC,
            &PERFORMANCE_CLASS,
            true,
        ))
    }
    fn close(_vm: &mut Vm, _this: ObjRef) -> JsResult<()> {
        Ok(())
    }
    fn stop(vm: &mut Vm, this: ObjRef) -> JsResult<()> {
        // "Stop document loading": the streamed requests of the window's
        // scripts are aborted (`fetch()` bodies error, event sources fail).
        let env = crate::state::env(vm);
        let realm = crate::frames::window_for_global(&env, this).map(|w| w.realm);
        if let Some(realm) = realm {
            crate::netstream::abort_realm(&env, realm);
            crate::frames::stop_navigations(&env, this);
            drop(env);
            // The Navigation API aborts its ongoing navigation.
            if let Some(f) = crate::frames::realm_hook(vm, realm, "stop") {
                let saved = vm.realm;
                vm.realm = realm;
                let r = vm.call(&f, Value::Undefined, &[]);
                vm.realm = saved;
                r?;
            }
        }
        Ok(())
    }
    fn focus(_vm: &mut Vm, _this: ObjRef) -> JsResult<()> {
        Ok(())
    }
    fn blur(_vm: &mut Vm, _this: ObjRef) -> JsResult<()> {
        Ok(())
    }
    fn open(
        vm: &mut Vm,
        this: ObjRef,
        u: String,
        t: String,
        _f: String,
    ) -> JsResult<Option<ObjRef>> {
        if let Some(w) = crate::navigation::open_existing(vm, this, u.trim(), &t) {
            return Ok(Some(w));
        }
        // A new tab cannot be scripted from here: the opener gets `null`
        // (as with `noopener`).
        crate::view::open_window(vm, &u);
        Ok(None)
    }
    fn alert(_vm: &mut Vm, _this: ObjRef) -> JsResult<()> {
        Ok(())
    }
    fn alert_1(vm: &mut Vm, _this: ObjRef, message: String) -> JsResult<()> {
        console_message(vm, "alert", &message);
        Ok(())
    }
    fn confirm(_vm: &mut Vm, _this: ObjRef, _message: String) -> JsResult<bool> {
        Ok(false)
    }
    fn prompt(_vm: &mut Vm, _this: ObjRef, _m: String, _d: String) -> JsResult<Option<String>> {
        Ok(None)
    }
    fn print(_vm: &mut Vm, _this: ObjRef) -> JsResult<()> {
        Ok(())
    }
    fn capture_events(_vm: &mut Vm, _this: ObjRef) -> JsResult<()> {
        Ok(())
    }
    fn release_events(_vm: &mut Vm, _this: ObjRef) -> JsResult<()> {
        Ok(())
    }
    fn report_error(vm: &mut Vm, _this: ObjRef, e: Value) -> JsResult<()> {
        crate::dom::events::report_exception(vm, rt::Throw::Value(e))
    }
    fn btoa(vm: &mut Vm, _this: ObjRef, data: String) -> JsResult<String> {
        let mut bytes = Vec::with_capacity(data.len());
        for c in data.chars() {
            if c as u32 > 0xFF {
                return Err(rt::dom_exception(
                    vm,
                    "InvalidCharacterError",
                    "The string contains characters outside of the Latin1 range.",
                ));
            }
            bytes.push(c as u8);
        }
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        Ok(out)
    }
    fn atob(vm: &mut Vm, _this: ObjRef, data: String) -> JsResult<String> {
        let mut s: Vec<u8> = data
            .bytes()
            .filter(|b| !matches!(b, b'\t' | b'\n' | b'\x0C' | b'\r' | b' '))
            .collect();
        if s.len().is_multiple_of(4) && s.ends_with(b"==") {
            s.truncate(s.len() - 2);
        } else if s.len().is_multiple_of(4) && s.ends_with(b"=") {
            s.truncate(s.len() - 1);
        }
        let bad = s.len() % 4 == 1
            || s.iter()
                .any(|b| !(b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/'));
        if bad {
            return Err(rt::dom_exception(
                vm,
                "InvalidCharacterError",
                "The string to be decoded is not correctly encoded.",
            ));
        }
        let val = |b: u8| -> u32 {
            match b {
                b'A'..=b'Z' => u32::from(b - b'A'),
                b'a'..=b'z' => u32::from(b - b'a') + 26,
                b'0'..=b'9' => u32::from(b - b'0') + 52,
                b'+' => 62,
                _ => 63,
            }
        };
        let mut out = String::new();
        for chunk in s.chunks(4) {
            let mut n = 0u32;
            for (i, &b) in chunk.iter().enumerate() {
                n |= val(b) << (18 - 6 * i);
            }
            let count = chunk.len() - 1;
            for i in 0..count {
                out.push(char::from(((n >> (16 - 8 * i)) & 0xFF) as u8));
            }
        }
        Ok(out)
    }
    fn set_timeout(
        vm: &mut Vm,
        this: ObjRef,
        handler: unions::DomStringOrFunction,
        timeout: i32,
        arguments: Vec<Value>,
    ) -> JsResult<i32> {
        Ok(add_handler(vm, this, handler, arguments, f64::from(timeout), false)? as i32)
    }
    fn clear_timeout(vm: &mut Vm, _this: ObjRef, id: i32) -> JsResult<()> {
        clear_timer(vm, id);
        Ok(())
    }
    fn set_interval(
        vm: &mut Vm,
        this: ObjRef,
        handler: unions::DomStringOrFunction,
        timeout: i32,
        arguments: Vec<Value>,
    ) -> JsResult<i32> {
        Ok(add_handler(vm, this, handler, arguments, f64::from(timeout), true)? as i32)
    }
    fn clear_interval(vm: &mut Vm, _this: ObjRef, id: i32) -> JsResult<()> {
        clear_timer(vm, id);
        Ok(())
    }
    fn queue_microtask(vm: &mut Vm, _this: ObjRef, callback: Value) -> JsResult<()> {
        let f = vm.new_native_with_slots(
            "microtask",
            0,
            |vm, c| {
                let cb = vm
                    .native_slots(c.callee)
                    .first()
                    .cloned()
                    .unwrap_or_default();
                if let Err(t) = vm.call(&cb, Value::Undefined, &[]) {
                    crate::dom::events::report_exception(vm, t)?;
                }
                Ok(Value::Undefined)
            },
            false,
            vec![callback],
        );
        vm.enqueue_job(oxide_js::vm::vm::Job::Callback {
            f: Value::Object(f),
            args: Vec::new(),
        });
        Ok(())
    }
    fn structured_clone(
        vm: &mut Vm,
        _this: ObjRef,
        value: Value,
        _options: dicts::StructuredSerializeOptions,
    ) -> JsResult<Value> {
        match &value {
            Value::Object(_) => Err(rt::dom_exception(
                vm,
                "DataCloneError",
                "structuredClone of objects is not implemented.",
            )),
            _ => Ok(value),
        }
    }
    fn request_animation_frame(vm: &mut Vm, _this: ObjRef, callback: Value) -> JsResult<u32> {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        st.next_frame_id += 1;
        let id = st.next_frame_id;
        st.animation_frame_callbacks.push((id, callback));
        Ok(id)
    }
    fn cancel_animation_frame(vm: &mut Vm, _this: ObjRef, handle: u32) -> JsResult<()> {
        env(vm)
            .state
            .borrow_mut()
            .animation_frame_callbacks
            .retain(|(id, _)| *id != handle);
        Ok(())
    }
}

impl LocationMethods for Imp {
    fn href(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        Ok(loc_url(vm, this))
    }
    fn set_href(vm: &mut Vm, this: ObjRef, value: String) -> JsResult<()> {
        location_navigate(vm, this, &value, "auto");
        Ok(())
    }
    fn assign(vm: &mut Vm, this: ObjRef, url: String) -> JsResult<()> {
        location_navigate(vm, this, &url, "auto");
        Ok(())
    }
    fn replace(vm: &mut Vm, this: ObjRef, url: String) -> JsResult<()> {
        location_navigate(vm, this, &url, "replace");
        Ok(())
    }
    fn set_protocol(vm: &mut Vm, this: ObjRef, value: String) -> JsResult<()> {
        main_location(vm, this)?;
        set_location_part(vm, |u| u.set_protocol(&value));
        Ok(())
    }
    fn set_host(vm: &mut Vm, this: ObjRef, value: String) -> JsResult<()> {
        main_location(vm, this)?;
        set_location_part(vm, |u| u.set_host(&value));
        Ok(())
    }
    fn set_hostname(vm: &mut Vm, this: ObjRef, value: String) -> JsResult<()> {
        main_location(vm, this)?;
        set_location_part(vm, |u| u.set_hostname(&value));
        Ok(())
    }
    fn set_port(vm: &mut Vm, this: ObjRef, value: String) -> JsResult<()> {
        main_location(vm, this)?;
        set_location_part(vm, |u| u.set_port(&value));
        Ok(())
    }
    fn set_pathname(vm: &mut Vm, this: ObjRef, value: String) -> JsResult<()> {
        main_location(vm, this)?;
        set_location_part(vm, |u| u.set_pathname(&value));
        Ok(())
    }
    fn set_search(vm: &mut Vm, this: ObjRef, value: String) -> JsResult<()> {
        main_location(vm, this)?;
        set_location_part(vm, |u| u.set_search(&value));
        Ok(())
    }
    fn origin(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        let g = window_of_location(vm, this).unwrap_or_else(|| vm.current_realm().global);
        <Imp as WindowMethods>::origin(vm, g)
    }
    fn protocol(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        Ok(url_parts(&loc_url(vm, this)).protocol)
    }
    fn host(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        Ok(url_parts(&loc_url(vm, this)).host)
    }
    fn hostname(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        Ok(url_parts(&loc_url(vm, this)).hostname)
    }
    fn port(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        Ok(url_parts(&loc_url(vm, this)).port)
    }
    fn pathname(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        Ok(url_parts(&loc_url(vm, this)).pathname)
    }
    fn search(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        Ok(url_parts(&loc_url(vm, this)).search)
    }
    fn hash(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        Ok(url_parts(&loc_url(vm, this)).hash)
    }
    fn set_hash(vm: &mut Vm, this: ObjRef, value: String) -> JsResult<()> {
        let current = loc_url(vm, this);
        let Ok(mut u) = rustomium_url::Url::parse(&current) else {
            return Ok(());
        };
        let old = u.fragment().map(str::to_owned);
        let frag = value.strip_prefix('#').unwrap_or(&value);
        u.set_hash(&format!("#{frag}"));
        // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-location-hash
        // (the same fragment does not navigate).
        if u.fragment().map(str::to_owned) == old {
            return Ok(());
        }
        let href = u.href();
        location_navigate(vm, this, &href, "auto");
        Ok(())
    }
    fn reload(vm: &mut Vm, this: ObjRef) -> JsResult<()> {
        let current = loc_url(vm, this);
        location_navigate(vm, this, &current, "reload");
        Ok(())
    }
}

/// Navigates the window of the `Location` object `loc` to `url` (a
/// `Location` method or setter): the window's Navigation API sees it
/// first.
fn location_navigate(vm: &mut Vm, loc: ObjRef, url: &str, handling: &'static str) {
    let p = crate::navigation::NavParams {
        handling,
        source: "location",
        cross_document: handling == "reload",
        initiator: crate::frames::incumbent(vm).map(|w| w.realm),
        ..Default::default()
    };
    match frame_of_location(vm, loc) {
        Some(frame) => crate::frames::navigate_frame_with(vm, frame, url, &p),
        None => crate::view::navigate_with(vm, url, &p),
    }
}

/// The window whose `Location` object is `loc`.
fn window_of_location(vm: &Vm, loc: ObjRef) -> Option<ObjRef> {
    let env = env(vm);
    let globals: Vec<ObjRef> = env.windows.borrow().iter().map(|w| w.global).collect();
    globals.into_iter().find(|&g| {
        matches!(vm.host_data(g).and_then(|h| h.slots.get(2)), Some(Value::Object(l)) if *l == loc)
    })
}

/// The frame element of the nested browsing context whose `Location` is
/// `loc` (`None` for the top-level window).
fn frame_of_location(vm: &Vm, loc: ObjRef) -> Option<NodeId> {
    let g = window_of_location(vm, loc)?;
    crate::frames::window_for_global(&env(vm), g)?.frame
}

/// The URL shown by the `Location` object `loc`: its window's document URL.
fn loc_url(vm: &Vm, loc: ObjRef) -> String {
    let env = env(vm);
    let doc_url = window_of_location(vm, loc)
        .and_then(|g| crate::frames::window_for_global(&env, g))
        .filter(|w| w.frame.is_some())
        .and_then(|w| w.document.get())
        .map(|d| {
            env.dom
                .borrow()
                .document_data(d)
                .and_then(|d| d.url.as_deref().map(str::to_owned))
                .unwrap_or_else(|| "about:blank".into())
        });
    doc_url.unwrap_or_else(|| url(vm))
}

/// Navigation only applies to the main window: nested browsing contexts
/// have no navigable of their own yet.
fn main_location(vm: &mut Vm, this: ObjRef) -> JsResult<()> {
    let main = env(vm).global.get();
    let is_main = match main {
        Some(g) => location_object_of(vm, g)? == this,
        None => false,
    };
    if is_main {
        Ok(())
    } else {
        Err(rt::dom_exception(
            vm,
            "NotSupportedError",
            "Navigating nested browsing contexts is not supported.",
        ))
    }
}

/// Applies a URL setter to the document URL and navigates there.
fn set_location_part(vm: &mut Vm, f: impl FnOnce(&mut rustomium_url::Url)) {
    let current = url(vm);
    let Ok(mut u) = rustomium_url::Url::parse(&current) else {
        return;
    };
    f(&mut u);
    let href = u.href();
    if href != current {
        let p = crate::navigation::NavParams {
            source: "location",
            ..Default::default()
        };
        crate::view::navigate_with(vm, &href, &p);
    }
}

impl NavigatorMethods for Imp {
    fn user_agent(_vm: &mut Vm, _this: ObjRef) -> JsResult<String> {
        // The same string as the `User-Agent` request header.
        Ok(rustomium_base::user_agent())
    }
    fn app_code_name(_vm: &mut Vm, _this: ObjRef) -> JsResult<String> {
        Ok("Mozilla".into())
    }
    fn app_name(_vm: &mut Vm, _this: ObjRef) -> JsResult<String> {
        Ok("Netscape".into())
    }
    fn app_version(_vm: &mut Vm, _this: ObjRef) -> JsResult<String> {
        // The user agent without its leading `Mozilla/`, as browsers report it.
        let ua = rustomium_base::user_agent();
        Ok(ua.strip_prefix("Mozilla/").unwrap_or(&ua).to_owned())
    }
    fn platform(_vm: &mut Vm, _this: ObjRef) -> JsResult<String> {
        Ok(rustomium_base::navigator_platform().into())
    }
    fn product(_vm: &mut Vm, _this: ObjRef) -> JsResult<String> {
        Ok("Gecko".into())
    }
    fn product_sub(_vm: &mut Vm, _this: ObjRef) -> JsResult<String> {
        Ok("20030107".into())
    }
    // https://html.spec.whatwg.org/multipage/system-state.html#dom-navigator-vendor
    // The user agent claims Chrome compatibility (`rustomium_base::user_agent`),
    // so this is the Chrome compatibility mode value: libraries that check
    // `vendor` before Chrome-only features fail without it ("detectIncognito
    // cannot determine the browser").
    fn vendor(_vm: &mut Vm, _this: ObjRef) -> JsResult<String> {
        Ok("Google Inc.".into())
    }
    fn vendor_sub(_vm: &mut Vm, _this: ObjRef) -> JsResult<String> {
        Ok(String::new())
    }
    fn language(_vm: &mut Vm, _this: ObjRef) -> JsResult<String> {
        Ok("en-US".into())
    }
    fn languages(_vm: &mut Vm, _this: ObjRef) -> JsResult<Vec<String>> {
        Ok(vec!["en-US".into()])
    }
    fn on_line(_vm: &mut Vm, _this: ObjRef) -> JsResult<bool> {
        Ok(true)
    }
    // https://html.spec.whatwg.org/multipage/system-state.html#dom-navigator-cookieenabled
    // (cookies are on; third-party contexts get none, like their requests).
    fn cookie_enabled(_vm: &mut Vm, _this: ObjRef) -> JsResult<bool> {
        Ok(true)
    }
    // https://html.spec.whatwg.org/multipage/workers.html#dom-navigator-hardwareconcurrency
    // (the number of logical processors, as Chrome reports it; `1` stood
    // out as a headless or automated browser to bot-protection scripts).
    fn hardware_concurrency(_vm: &mut Vm, _this: ObjRef) -> JsResult<u64> {
        Ok(logical_processors())
    }
    // https://w3c.github.io/pointerevents/#dom-navigator-maxtouchpoints
    // (no touch input is supported).
    fn max_touch_points(vm: &mut Vm, _this: ObjRef) -> JsResult<i32> {
        let n = crate::view::host(vm).map_or(0, |h| h.max_touch_points());
        Ok(i32::try_from(n).unwrap_or(0))
    }
    // https://html.spec.whatwg.org/multipage/system-state.html#pdf-viewing-support
    // (the renderer shows PDFs inline, in tabs and in frames).
    fn pdf_viewer_enabled(_vm: &mut Vm, _this: ObjRef) -> JsResult<bool> {
        Ok(true)
    }
    fn java_enabled(_vm: &mut Vm, _this: ObjRef) -> JsResult<bool> {
        Ok(false)
    }
    fn taint_enabled(_vm: &mut Vm, _this: ObjRef) -> JsResult<bool> {
        Ok(false)
    }
}

impl PerformanceMethods for Imp {
    fn time_origin(vm: &mut Vm, _this: ObjRef) -> JsResult<f64> {
        Ok(crate::dom::events::time_origin(vm))
    }
    fn now(vm: &mut Vm, _this: ObjRef) -> JsResult<f64> {
        let t = crate::dom::events::now(vm);
        // Lines up benchmark iterations with the engine's events.
        if oxide_js::vm::evlog::enabled() {
            oxide_js::vm::evlog::event("performance_now", format_args!("value={t:.3}"));
        }
        Ok(t)
    }
    fn to_json(vm: &mut Vm, this: ObjRef) -> JsResult<ObjRef> {
        let o = vm.new_object();
        let t = <Imp as PerformanceMethods>::time_origin(vm, this)?;
        vm.define_value(
            o,
            PropertyKey::from_static("timeOrigin"),
            Value::Number(t),
            rt::attrs::WEC,
        );
        Ok(o)
    }
}

macro_rules! console_level {
    ($($name:ident => $level:literal, $kind:literal);*) => {$(
        fn $name(vm: &mut Vm, data: Vec<Value>) -> JsResult<()> {
            crate::inspector::console_called(vm, $kind, &data);
            let s = format_args(vm, &data);
            crate::inspector::in_console_call(vm, || console_message(vm, $level, &s));
            Ok(())
        }
    )*};
}

/// Records a console call's message (already reported to DevTools with
/// its arguments).
fn console_text(vm: &Vm, level: &'static str, text: &str) {
    crate::inspector::in_console_call(vm, || console_message(vm, level, text));
}

impl consoleMethods for Imp {
    console_level!(
        log => "log", "log";
        info => "info", "info";
        warn => "warn", "warning";
        error => "error", "error";
        debug => "debug", "debug";
        trace => "trace", "trace";
        dirxml => "log", "dirxml";
        group => "log", "startGroup";
        group_collapsed => "log", "startGroupCollapsed"
    );
    fn assert(vm: &mut Vm, condition: bool, data: Vec<Value>) -> JsResult<()> {
        if !condition {
            let mut args = vec![Value::str("Assertion failed:")];
            args.extend(data.iter().cloned());
            crate::inspector::console_called(vm, "assert", &args);
            let s = format_args(vm, &data);
            console_text(vm, "error", &format!("Assertion failed: {s}"));
        }
        Ok(())
    }
    fn clear(vm: &mut Vm) -> JsResult<()> {
        crate::inspector::console_called(vm, "clear", &[Value::str("console.clear")]);
        Ok(())
    }
    fn table(vm: &mut Vm, tabular_data: Value, _properties: Option<Vec<String>>) -> JsResult<()> {
        crate::inspector::console_called(vm, "table", std::slice::from_ref(&tabular_data));
        let s = format_args(vm, &[tabular_data]);
        console_text(vm, "log", &s);
        Ok(())
    }
    fn dir(vm: &mut Vm, item: Value, _options: Option<Option<ObjRef>>) -> JsResult<()> {
        crate::inspector::console_called(vm, "dir", std::slice::from_ref(&item));
        let s = format_args(vm, &[item]);
        console_text(vm, "log", &s);
        Ok(())
    }
    fn count(_vm: &mut Vm, _label: String) -> JsResult<()> {
        Ok(())
    }
    fn count_reset(_vm: &mut Vm, _label: String) -> JsResult<()> {
        Ok(())
    }
    fn group_end(vm: &mut Vm) -> JsResult<()> {
        crate::inspector::console_called(vm, "endGroup", &[Value::str("console.groupEnd")]);
        Ok(())
    }
    fn time(_vm: &mut Vm, _label: String) -> JsResult<()> {
        Ok(())
    }
    fn time_log(_vm: &mut Vm, _label: String, _data: Vec<Value>) -> JsResult<()> {
        Ok(())
    }
    fn time_end(_vm: &mut Vm, _label: String) -> JsResult<()> {
        Ok(())
    }
}

/// The number of logical processors (`navigator.hardwareConcurrency`).
pub(crate) fn logical_processors() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get() as u64))
}
