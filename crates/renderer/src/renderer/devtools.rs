//! The renderer's side of the DevTools protocol (DEV-002): the domains
//! that need the page — `Runtime` (evaluation, remote objects, console and
//! exception events; `rustomium_bindings::inspector`), `DOM` and `CSS`
//! (read-only, see `dom.rs`) — for the debugging sessions the browser's hub
//! routes here ([`ToRenderer::DevTools`]).
//!
//! The browser keeps track of each session's domains; the renderer only
//! knows which sessions enabled what, to report events once (for every
//! session, `session: None`) and to answer `Runtime.enable` with the
//! current execution context and the console messages logged so far (as
//! Chrome replays them). The page's main world is the execution context
//! whose id is the document's generation; a new document clears the
//! contexts, and object handles go with the old document.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::Renderer;
use crate::protocol::{DevToolsOut, FromRenderer};

mod dom;

/// What the sessions of this renderer enabled.
#[derive(Debug, Default)]
pub(super) struct DevToolsState {
    runtime: BTreeSet<u64>,
    dom: BTreeSet<u64>,
    css: BTreeSet<u64>,
    /// The main frame's id (the browser's target id).
    frame_id: String,
    /// `Page.addScriptToEvaluateOnNewDocument`: (session, identifier, source).
    scripts: Vec<(u64, String, String)>,
    /// The execution context announced for the current document.
    context: Option<u64>,
    /// DOM node ids handed out (see `dom.rs`).
    pub(super) nodes: dom::NodeIds,
}

impl DevToolsState {
    /// Whether a session watches the page.
    pub(super) fn attached(&self) -> bool {
        !(self.runtime.is_empty() && self.dom.is_empty() && self.css.is_empty())
    }
}

type Reply = Result<Value, (i64, String)>;

fn not_found(method: &str) -> (i64, String) {
    (-32601, format!("'{method}' wasn't found"))
}

impl Renderer {
    fn devtools_event(&self, session: Option<u64>, method: &str, params: Value) {
        self.send(FromRenderer::DevTools(DevToolsOut::Event {
            session,
            method: method.to_owned(),
            params: params.to_string(),
        }));
    }

    fn context_json(&self, ctx: u64) -> Value {
        let origin = self
            .doc
            .as_ref()
            .map(|d| d.url.origin().ascii_serialization())
            .unwrap_or_default();
        json!({
            "id": ctx,
            "origin": origin,
            "name": "",
            "uniqueId": format!("{}.{ctx}", self.devtools.frame_id),
            "auxData": {
                "isDefault": true,
                "type": "default",
                "frameId": self.devtools.frame_id,
            },
        })
    }

    /// Handles [`crate::ToRenderer::DevTools`].
    pub(super) fn devtools_message(
        &mut self,
        session: u64,
        request: u64,
        method: &str,
        params: &str,
    ) {
        let params: Value = serde_json::from_str(params).unwrap_or_else(|_| json!({}));
        let reply = self.devtools_command(session, request, method, &params);
        if let Some(result) = reply {
            self.send(FromRenderer::DevTools(DevToolsOut::Reply {
                request,
                result: result.map(|v| v.to_string()),
            }));
        }
        self.process_outbox();
    }

    fn devtools_command(
        &mut self,
        session: u64,
        request: u64,
        method: &str,
        params: &Value,
    ) -> Option<Reply> {
        let d = &mut self.devtools;
        Some(match method {
            "Runtime.enable" => {
                if let Some(f) = params.get("frameId").and_then(Value::as_str) {
                    d.frame_id = f.to_owned();
                }
                d.runtime.insert(session);
                self.runtime_enabled(session);
                Ok(json!({}))
            }
            "Runtime.disable" => {
                d.runtime.remove(&session);
                if d.runtime.is_empty() {
                    self.runtime_off();
                }
                Ok(json!({}))
            }
            "DevTools.detach" => {
                d.runtime.remove(&session);
                d.dom.remove(&session);
                d.css.remove(&session);
                d.scripts.retain(|(s, _, _)| *s != session);
                if d.runtime.is_empty() {
                    self.runtime_off();
                }
                Ok(json!({}))
            }
            "DevTools.addScript" => {
                let id = params["identifier"].as_str().unwrap_or("").to_owned();
                let source = params["source"].as_str().unwrap_or("").to_owned();
                d.scripts.push((session, id, source));
                Ok(json!({}))
            }
            "DevTools.removeScript" => {
                let id = params["identifier"].as_str().unwrap_or("");
                d.scripts.retain(|(s, i, _)| !(*s == session && i == id));
                Ok(json!({}))
            }
            "Page.createIsolatedWorld" => match d.context {
                // No isolated worlds: the main world serves.
                Some(ctx) => Ok(json!({ "executionContextId": ctx })),
                None => Err((
                    -32000,
                    "Cannot create an isolated world: the page has no script context".into(),
                )),
            },
            "DOM.enable" | "CSS.enable" => {
                if method == "DOM.enable" {
                    d.dom.insert(session);
                } else {
                    d.css.insert(session);
                }
                Ok(json!({}))
            }
            "DOM.disable" | "CSS.disable" => {
                if method == "DOM.disable" {
                    d.dom.remove(&session);
                } else {
                    d.css.remove(&session);
                }
                Ok(json!({}))
            }
            m if m.starts_with("Runtime.") => {
                let Some(doc) = self.doc.as_mut() else {
                    return Some(Err((
                        -32000,
                        "Cannot find default execution context".into(),
                    )));
                };
                let text = params.to_string();
                let r = doc.with_page(|p| p.devtools_command(request, m, &text));
                doc.after_script();
                match r {
                    None => Err((-32000, "Cannot find default execution context".into())),
                    Some(None) => return None,
                    Some(Some(Ok(json))) => {
                        Ok(serde_json::from_str(&json).unwrap_or_else(|_| json!({})))
                    }
                    Some(Some(Err(e))) => Err(e),
                }
            }
            m if m.starts_with("DOM.") || m.starts_with("CSS.") || m.starts_with("Overlay.") => {
                return Some(self.devtools_dom(m, params));
            }
            m => Err(not_found(m)),
        })
    }

    /// Reports the current context and the console so far to a session
    /// that enabled `Runtime`.
    fn runtime_enabled(&mut self, session: u64) {
        let Some(doc) = self.doc.as_mut() else {
            return;
        };
        if !doc.has_page() {
            return;
        }
        let ctx = doc.generation;
        doc.with_page(|p| p.devtools_enable(Some(ctx)));
        let console = doc.console.clone();
        self.devtools.context = Some(ctx);
        let context = self.context_json(ctx);
        self.devtools_event(
            Some(session),
            "Runtime.executionContextCreated",
            json!({ "context": context }),
        );
        let now = wall_ms();
        for entry in console {
            let kind = match entry.level.as_str() {
                "warn" => "warning",
                "error" => "error",
                "info" => "info",
                "debug" => "debug",
                _ => "log",
            };
            let frame = entry.source.as_ref().map(|(url, line, col)| {
                json!({
                    "functionName": "",
                    "scriptId": "0",
                    "url": url,
                    "lineNumber": line.saturating_sub(1),
                    "columnNumber": col.saturating_sub(1),
                })
            });
            // Uncaught exceptions and rejections were logged as errors.
            if kind == "error"
                && let Some(message) = entry.text.strip_prefix("Uncaught ")
            {
                let (text, description) = match message.strip_prefix("(in promise) ") {
                    Some(m) => ("Uncaught (in promise)", m),
                    None => ("Uncaught", message),
                };
                let mut details = json!({
                    "exceptionId": 0,
                    "text": text,
                    "lineNumber": frame.as_ref().map_or(json!(0), |f| f["lineNumber"].clone()),
                    "columnNumber": frame.as_ref().map_or(json!(0), |f| f["columnNumber"].clone()),
                    "executionContextId": ctx,
                    "exception": {
                        "type": "object",
                        "subtype": "error",
                        "className": "Error",
                        "description": description,
                    },
                });
                if let Some(f) = &frame {
                    details["url"] = f["url"].clone();
                }
                self.devtools_event(
                    Some(session),
                    "Runtime.exceptionThrown",
                    json!({ "timestamp": now, "exceptionDetails": details }),
                );
                continue;
            }
            let mut params = json!({
                "type": kind,
                "args": [{ "type": "string", "value": entry.text }],
                "executionContextId": ctx,
                "timestamp": now,
            });
            if let Some(f) = frame {
                params["stackTrace"] = json!({ "callFrames": [f] });
            }
            self.devtools_event(Some(session), "Runtime.consoleAPICalled", params);
        }
    }

    fn runtime_off(&mut self) {
        if let Some(doc) = self.doc.as_mut() {
            doc.with_page(|p| p.devtools_enable(None));
        }
    }

    /// A new document committed: its execution context replaces the old
    /// one, and `Page.addScriptToEvaluateOnNewDocument` scripts run before
    /// the page's own.
    pub(super) fn devtools_new_document(&mut self) {
        let runtime = !self.devtools.runtime.is_empty();
        if runtime {
            if let Some(old) = self.devtools.context.take() {
                self.devtools_event(
                    None,
                    "Runtime.executionContextDestroyed",
                    json!({
                        "executionContextId": old,
                        "executionContextUniqueId": format!("{}.{old}", self.devtools.frame_id),
                    }),
                );
            }
            self.devtools_event(None, "Runtime.executionContextsCleared", json!({}));
        }
        self.devtools.nodes.clear();
        if !self.devtools.dom.is_empty() {
            self.devtools_event(None, "DOM.documentUpdated", json!({}));
        }
        let scripts: Vec<String> = self
            .devtools
            .scripts
            .iter()
            .map(|(_, _, s)| s.clone())
            .collect();
        let Some(doc) = self.doc.as_mut() else {
            return;
        };
        if !doc.has_page() {
            return;
        }
        let ctx = doc.generation;
        if runtime {
            doc.with_page(|p| p.devtools_enable(Some(ctx)));
            self.devtools.context = Some(ctx);
            let context = self.context_json(ctx);
            self.devtools_event(
                None,
                "Runtime.executionContextCreated",
                json!({ "context": context }),
            );
        }
        if !scripts.is_empty()
            && let Some(doc) = self.doc.as_mut()
        {
            for s in &scripts {
                let _ = doc.with_page(|p| p.eval(s));
            }
            doc.after_script();
        }
    }

    /// Sends the page's DevTools events and late replies (called with the
    /// rest of the outbox).
    pub(super) fn devtools_flush(&mut self) {
        let Some(doc) = self.doc.as_mut() else {
            return;
        };
        let Some((events, replies)) = doc.with_page(rustomium_script::Page::devtools_take_out)
        else {
            return;
        };
        for (method, params) in events {
            self.send(FromRenderer::DevTools(DevToolsOut::Event {
                session: None,
                method,
                params,
            }));
        }
        for (request, result) in replies {
            self.send(FromRenderer::DevTools(DevToolsOut::Reply {
                request,
                result,
            }));
        }
    }
}

/// Milliseconds since the epoch.
fn wall_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}
