//! What the network measured of the loads of a page, on its way to the
//! performance timeline: Resource Timing entries, and the Navigation Timing
//! entry and the time origin of documents.
//!
//! The embedder measures a load ([`LoadTiming`], in Unix time); whoever
//! gets the response queues it for the window or worker that asked
//! ([`queue_resource`], from anywhere). The queue goes to the script side
//! (performance.js) at the end of a task, before a `load` event, and when a
//! script asks for the entries ([`flush`]).
//!
//! A document's time origin is the start of its navigation
//! (<https://html.spec.whatwg.org/#initialise-the-document-object>), which
//! was before its window existed: [`navigated`] moves it there.

use oxide_js::vm::{CallCtx, JsResult, RealmId, Value, Vm};
use rustomium_base::load_timing::{CacheState, LoadTiming, unix_us};
use rustomium_dom::NodeId;

use crate::Env;
use crate::state::env;

/// Hosts without a clock of their own (tests) count from 0; what is before
/// this time (2001) is such a time.
const RELATIVE: u64 = 1_000_000_000_000_000;

/// How a document came to be (<https://w3c.github.io/navigation-timing/#dom-navigationtimingtype>).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NavigationType {
    /// A link, a script, an address.
    #[default]
    Navigate,
    /// It was reloaded.
    Reload,
    /// Back or Forward.
    BackForward,
}

impl NavigationType {
    /// That of a navigation with the history handling `handling`.
    pub(crate) fn of(handling: &str) -> NavigationType {
        match handling {
            "reload" => NavigationType::Reload,
            "traverse" => NavigationType::BackForward,
            _ => NavigationType::Navigate,
        }
    }
}

/// The navigation that made a document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Navigation {
    /// When it started, if that was before its request (Unix time in µs).
    pub started: Option<u64>,
    /// Its response, up to the head at least.
    pub timing: LoadTiming,
    /// What started it.
    pub kind: NavigationType,
    /// When the previous document of the same origin got its `unload`
    /// event, and was done with it (Unix time in µs).
    pub unload: Option<(u64, u64)>,
}

/// A queued Resource Timing entry.
#[derive(Debug)]
pub struct Entry {
    realm: RealmId,
    initiator: &'static str,
    /// It held up rendering.
    blocking: bool,
    timing: LoadTiming,
}

/// A request of a script that is under way.
#[derive(Debug, Clone)]
pub struct Started {
    /// What it asked for.
    pub url: String,
    /// When ([`start_clock`]).
    pub at: u64,
    /// The window or worker that asked.
    pub realm: RealmId,
    /// Its initiator type.
    pub initiator: &'static str,
}

impl Started {
    /// A request that `vm`'s current realm starts now.
    pub fn now(vm: &Vm, url: &str, initiator: &'static str) -> Started {
        Started {
            url: url.to_owned(),
            at: clock_us(&env(vm)),
            realm: vm.realm,
            initiator,
        }
    }

    /// It was answered by `response`, whose timing the entry takes. (One
    /// without a timing came from no network: a service worker's.)
    pub fn answered(self, env: &Env, response: &mut crate::view::NetResponse) {
        let timing = response.timing.take().map_or_else(
            || {
                let of_type = response
                    .headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-type"));
                answered_by_worker(
                    &self.url,
                    self.at,
                    response.status,
                    of_type.map(|(_, v)| v.clone()).unwrap_or_default(),
                    response.body.len() as u64,
                    matches!(response.kind.as_str(), "opaque" | "opaqueredirect"),
                )
            },
            |t| *t,
        );
        self.ended(env, Some(timing));
    }

    /// It ended: queues its entry (a failure has no timing).
    pub fn ended(self, env: &Env, timing: Option<LoadTiming>) {
        let timing = timing.unwrap_or_else(|| failed(&self.url, self.at));
        queue_resource(
            env,
            self.realm,
            self.initiator,
            false,
            timing,
            Some(self.at),
        );
    }
}

/// Most entries that wait (a page that never gives control back).
const MAX_QUEUED: usize = 4096;

/// The Unix time in µs of the event loop's clock.
fn clock_us(env: &Env) -> u64 {
    let clock = crate::dom::events::env_clock(env);
    let zero = env.state.borrow().clock_unix_zero.unwrap_or(0.0);
    ((zero + clock).max(0.0) * 1000.0) as u64
}

/// The time to give a load that starts now (see [`settle`]).
pub fn start_clock(env: &Env) -> u64 {
    clock_us(env)
}

/// Turns the times of a host that counts from 0 into those of a load that
/// started at `started` and ends now.
fn settle(env: &Env, timing: LoadTiming, started: Option<u64>) -> LoadTiming {
    if timing.start >= RELATIVE {
        return timing;
    }
    let now = clock_us(env);
    let mut t = timing.starting_at(started.unwrap_or(now));
    t.response_end = t.response_end.max(now);
    t
}

/// The realm of the window of `doc` (`None`: the top-level one).
pub fn realm_of(env: &Env, doc: Option<NodeId>) -> Option<RealmId> {
    let windows = env.windows.borrow();
    match doc {
        Some(d) => windows
            .iter()
            .find(|w| w.document.get() == Some(d))
            .map(|w| w.realm),
        None => windows.first().map(|w| w.realm),
    }
}

/// Queues the Resource Timing entry of a load that `realm` asked for.
/// `started`: when, for a host that counts from 0 ([`start_clock`]).
/// <https://w3c.github.io/resource-timing/#dfn-mark-resource-timing>
pub fn queue_resource(
    env: &Env,
    realm: RealmId,
    initiator: &'static str,
    blocking: bool,
    timing: LoadTiming,
    started: Option<u64>,
) {
    if !(timing.url.starts_with("http:") || timing.url.starts_with("https:")) {
        return;
    }
    // (Which sheet asked is not known.)
    if initiator == "css" && env.state.borrow().opaque_sheets.contains(&realm) {
        let windows = env.windows.borrow();
        let own = windows
            .iter()
            .find(|w| w.realm == realm)
            .is_some_and(|w| *w.origin.borrow() == crate::frames::origin_of_url(&timing.url, None));
        if !own {
            return;
        }
    }
    let mut timing = settle(env, timing, started);
    if !timing.same_origin {
        timing.hide_response();
    }
    if !timing.allowed {
        timing.hide_steps();
    }
    let mut st = env.state.borrow_mut();
    if st.load_entries.len() < MAX_QUEUED {
        st.load_entries.push(Entry {
            realm,
            initiator,
            blocking,
            timing,
        });
    }
}

/// The document of `realm` has a style sheet with this timing: if its
/// scripts may not read it, they do not get to know what it loads.
pub fn sheet_timed(env: &Env, realm: RealmId, timing: &LoadTiming) {
    if !timing.same_origin {
        env.state.borrow_mut().opaque_sheets.insert(realm);
    }
}

/// The initiator type of the resource of `element`
/// (<https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-initiatortype>).
pub fn initiator_of(env: &Env, element: NodeId) -> &'static str {
    let dom = env.dom.borrow();
    let name = dom
        .contains(element)
        .then(|| dom.element(element).map(|e| e.local_name.as_ref()))
        .flatten();
    const NAMES: &[&str] = &[
        "img", "image", "script", "link", "iframe", "frame", "video", "audio", "embed", "object",
        "input", "track", "body", "use",
    ];
    NAMES
        .iter()
        .find(|n| Some(**n) == name)
        .copied()
        .unwrap_or("other")
}

/// Whether the style sheet of `el` blocks rendering in its document.
pub fn sheet_blocks_rendering(env: &Env, dom: &rustomium_dom::Dom, el: NodeId) -> bool {
    blocks_rendering(dom, el, !scripted_sheet(env, el))
}

/// Whether the first paint waits for the style sheet of `el`: as
/// [`sheet_blocks_rendering`], and for those the parser found in the body,
/// whose content would show without its style. It does not for one a script
/// inserted, unless it says so (`blocking=render`).
pub fn sheet_holds_paint(env: &Env, dom: &rustomium_dom::Dom, el: NodeId) -> bool {
    !scripted_sheet(env, el) || blocks_rendering(dom, el, false)
}

/// Whether a script inserted the style sheet of `el`.
fn scripted_sheet(env: &Env, el: NodeId) -> bool {
    // (A layout query may come while the state is in use.)
    env.state
        .try_borrow()
        .is_ok_and(|s| s.scripted_sheets.contains(&el))
}

/// Whether the resource of `el` (a script or a style sheet) blocks
/// rendering: `implicit` says whether elements like it do in the head
/// without a `blocking` attribute.
/// <https://html.spec.whatwg.org/#render-blocking>
pub fn blocks_rendering(dom: &rustomium_dom::Dom, el: NodeId, implicit: bool) -> bool {
    let asked = || {
        dom.get_attribute(el, "blocking").is_some_and(|b| {
            b.split_ascii_whitespace()
                .any(|t| t.eq_ignore_ascii_case("render"))
        })
    };
    (implicit || asked()) && dom.ancestors(el).any(|a| dom.is_html_element(a, "head"))
}

/// Gives the script side the entries that wait.
pub fn flush(vm: &mut Vm) -> JsResult<()> {
    let env = env(vm);
    if env.state.borrow().load_entries.is_empty() {
        return Ok(());
    }
    let entries = std::mem::take(&mut env.state.borrow_mut().load_entries);
    let zero = env.state.borrow().clock_unix_zero.unwrap_or(0.0);
    for e in entries {
        let origin = env.state.borrow().time_origins.get(&e.realm).copied();
        let Some(origin) = origin else { continue };
        if crate::frames::realm_hook(vm, e.realm, "timeline").is_none() {
            continue;
        }
        let mut values = vec![
            Value::str("resource"),
            Value::str(e.initiator),
            Value::Bool(e.blocking),
        ];
        push_timing(vm, &mut values, &e.timing, zero + origin);
        let entry = Value::Object(vm.new_array(values));
        vm.root(&entry);
        crate::timeline::deliver(vm, e.realm, vec![entry])?;
    }
    Ok(())
}

/// Appends the values of `t`, in the order performance.js takes them;
/// `origin` is the time origin (Unix time in ms).
fn push_timing(vm: &mut Vm, out: &mut Vec<Value>, t: &LoadTiming, origin: f64) {
    let c = &t.connection;
    // (0 is "did not happen"; the first tenth of a millisecond is not.)
    let ms = |us: u64| match us {
        0 => 0.0,
        us => (us as f64 / 1000.0 - origin).max(0.0),
    };
    out.push(Value::str(&t.url));
    for us in [
        t.start,
        t.redirect_start,
        t.redirect_end,
        t.worker_start,
        t.fetch_start,
        c.lookup_start,
        c.lookup_end,
        c.connect_start,
        c.secure_start,
        c.connect_end,
        t.request_start,
        t.response_start,
        t.response_end,
    ] {
        out.push(Value::Number(ms(us)));
    }
    out.push(Value::str(&t.protocol));
    out.push(Value::str(match t.cache {
        CacheState::Local => "cache",
        _ => "",
    }));
    for n in [t.transfer_size(), t.encoded_size, t.decoded_size] {
        out.push(Value::Number(n as f64));
    }
    out.push(Value::Number(f64::from(t.status)));
    out.push(Value::str(&t.minimized_type()));
    out.push(Value::str(t.filtered_encoding()));
    let mut metrics = Vec::new();
    if !t.server_timing.is_empty() {
        for (name, duration, description) in t.server_metrics() {
            metrics.push(Value::str(&name));
            metrics.push(Value::Number(duration));
            metrics.push(Value::str(&description));
        }
    }
    let metrics = Value::Object(vm.new_array(metrics));
    vm.root(&metrics);
    out.push(metrics);
}

/// Notes the navigation that made the document `doc` of a frame, until its
/// window gets it ([`document_set`]).
pub fn note_navigation(env: &Env, doc: NodeId, mut navigation: Navigation, started: Option<u64>) {
    navigation.timing = settle(env, navigation.timing, started);
    env.state
        .borrow_mut()
        .navigations
        .insert(doc, Box::new(navigation));
}

/// The document before `doc` in its frame was unloaded from `start` until
/// now: `doc` may know, if both and all redirects are of one origin.
pub(crate) fn unloaded(env: &Env, doc: NodeId, start: u64, same_origin: bool) {
    let end = clock_us(env);
    if let Some(n) = env.state.borrow_mut().navigations.get_mut(&doc)
        && same_origin
        && (n.timing.redirects == 0 || n.timing.same_origin)
    {
        n.unload = Some((start, end));
    }
}

/// The window of `realm` shows `doc` now.
pub(crate) fn document_set(vm: &mut Vm, realm: RealmId, doc: NodeId) {
    let navigation = env(vm).state.borrow_mut().navigations.remove(&doc);
    if let Some(n) = navigation {
        navigated(vm, realm, &n);
    }
}

/// `realm` is the window of a document made by `navigation`: its time
/// origin is the start of that, and its Navigation Timing entry tells of it.
pub fn navigated(vm: &mut Vm, realm: RealmId, navigation: &Navigation) {
    let env = env(vm);
    let t = &navigation.timing;
    if t.start < RELATIVE {
        // (A host that counts from 0: the origin stays.)
        let origin = (origin_of(&env, realm) * 1000.0).ceil() as u64;
        let mut n = navigation.clone();
        n.timing = settle(&env, n.timing, Some(origin));
        let _ = navigation_values(vm, realm, &n.timing, Some(&n));
        return;
    }
    {
        // (Sets the zero of the clock, if nothing did.)
        let clock = crate::dom::events::env_clock(&env);
        let mut st = env.state.borrow_mut();
        let zero = st.clock_unix_zero.unwrap_or(0.0);
        // Not in the future, and not of a clock that was set since.
        let start = navigation.started.map_or(t.start, |s| s.min(t.start));
        let start = (start as f64 / 1000.0 - zero).clamp(clock - 600_000.0, clock);
        st.time_origins.insert(realm, (start * 10.0).floor() * 0.1);
    }
    let _ = navigation_values(vm, realm, t, Some(navigation));
}

/// The time origin of `realm` (Unix time in ms).
fn origin_of(env: &Env, realm: RealmId) -> f64 {
    let st = env.state.borrow();
    st.clock_unix_zero.unwrap_or(0.0) + st.time_origins.get(&realm).copied().unwrap_or(0.0)
}

/// The response of the document of `realm` is complete.
pub fn navigation_ended(vm: &mut Vm, realm: RealmId, timing: &LoadTiming) {
    let env = env(vm);
    let origin = (origin_of(&env, realm) * 1000.0).ceil() as u64;
    let timing = settle(&env, timing.clone(), Some(origin));
    let _ = navigation_values(vm, realm, &timing, None);
}

/// Tells the script side of the navigation of `realm`; `made`: all of it,
/// the first time.
fn navigation_values(
    vm: &mut Vm,
    realm: RealmId,
    timing: &LoadTiming,
    made: Option<&Navigation>,
) -> JsResult<()> {
    let env = env(vm);
    let origin = origin_of(&env, realm);
    let mut t = timing.clone();
    let redirects = if t.redirects_allowed { t.redirects } else { 0 };
    if !t.redirects_allowed {
        (t.redirect_start, t.redirect_end) = (0, 0);
    }
    // (A document may know all of its own response.)
    t.allowed = true;
    let kind = match made.map(|n| n.kind) {
        Some(NavigationType::Navigate) => Value::str("navigate"),
        Some(NavigationType::Reload) => Value::str("reload"),
        Some(NavigationType::BackForward) => Value::str("back_forward"),
        None => Value::Null,
    };
    let unload = made.and_then(|n| n.unload);
    let ms = |us: u64| (us as f64 / 1000.0 - origin).max(0.1);
    let (unload_start, unload_end) = unload.map_or((0.0, 0.0), |(a, b)| (ms(a), ms(b)));
    let mut values = vec![
        Value::str("navigation"),
        kind,
        Value::Number(f64::from(redirects)),
        Value::Number(unload_start),
        Value::Number(unload_end),
    ];
    push_timing(vm, &mut values, &t, origin);
    let entry = Value::Object(vm.new_array(values));
    vm.root(&entry);
    crate::timeline::deliver(vm, realm, vec![entry])
}

/// `N.flushLoads()`: the entries that wait are there when it returns.
pub(crate) fn n_flush_loads(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    flush(vm)?;
    Ok(Value::Undefined)
}

/// `N.beacon()`: the `fetch()` that follows is `sendBeacon`'s.
pub(crate) fn n_beacon(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    env(vm).state.borrow_mut().beacon_next = true;
    Ok(Value::Undefined)
}

/// `N.isBeacon()`: whether this `fetch()` is (asked once).
pub(crate) fn n_is_beacon(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let env = env(vm);
    let next = std::mem::take(&mut env.state.borrow_mut().beacon_next);
    Ok(Value::Bool(next))
}

/// The timing of a request for `url` that a service worker answered, since
/// `started`.
pub fn answered_by_worker(
    url: &str,
    started: u64,
    status: u16,
    content_type: String,
    size: u64,
    opaque: bool,
) -> LoadTiming {
    let mut t = LoadTiming::begin(url);
    let now = t.start;
    t.start = started.min(now);
    t.worker_start = t.start;
    t.fetch_start = t.start;
    t.connection = Default::default();
    t.connection = t.connection.clamped(t.start);
    t.request_start = t.start;
    t.response_start = now;
    t.response_end = now;
    t.status = status;
    t.content_type = content_type;
    t.encoded_size = size;
    t.decoded_size = size;
    t.allowed = !opaque;
    t.same_origin = !opaque;
    t.redirects_allowed = true;
    t
}

/// The timing of a request that failed: `url`, asked for at `started`.
pub fn failed(url: &str, started: u64) -> LoadTiming {
    let mut t = LoadTiming::begin(url);
    t.start = started.min(unix_us());
    t.failed()
}
