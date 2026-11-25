//! The renderer's side of the browser's task manager (UI-051,
//! `rustomium://tasks`): figures only the renderer knows (the script heap,
//! the origins of its frames) and the live update of the task manager
//! page itself. CPU time and memory are measured by the browser from
//! outside (`rustomium_ipc::os::process_usage`).

use std::cell::Cell;
use std::time::{Duration, Instant};

use super::Renderer;
use crate::protocol::{FromRenderer, MAX_TASK_FRAMES};

/// The script heap is estimated by walking it (see
/// `oxide_js::vm::Vm::memory_report`): at most this often, so a task
/// manager left open does not keep a large page busy.
const JS_HEAP_INTERVAL: Duration = Duration::from_secs(5);

thread_local! {
    /// The last estimate: when, for which document, how many bytes.
    static JS_HEAP: Cell<Option<(Instant, u64, u64)>> = const { Cell::new(None) };
}

impl Renderer {
    /// Answers [`crate::ToRenderer::TaskStats`].
    pub(super) fn task_stats(&mut self) {
        let (js_heap, frames) = match self.doc.as_mut() {
            Some(doc) => {
                let generation = doc.generation;
                let cached = JS_HEAP
                    .get()
                    .filter(|&(at, _, g)| g == generation && at.elapsed() < JS_HEAP_INTERVAL);
                let js_heap = match cached {
                    Some((_, bytes, _)) => Some(bytes),
                    None => {
                        let bytes = doc.with_page(|p| p.memory_report().total() as u64);
                        if let Some(b) = bytes {
                            JS_HEAP.set(Some((Instant::now(), b, generation)));
                        }
                        bytes
                    }
                };
                let frames = doc.with_page(frame_origins).unwrap_or_default();
                (js_heap, frames)
            }
            None => (None, Vec::new()),
        };
        self.send(FromRenderer::TaskStats { js_heap, frames });
    }

    /// Answers [`crate::ToRenderer::UpdateInternalPage`]: only internal
    /// pages (whose markup comes from the browser) are updated, and not
    /// while the element is held (`data-hold`).
    pub(super) fn update_internal_page(&mut self, element: &str, html: &str) {
        let Some(doc) = self.doc.as_mut() else {
            return;
        };
        if doc.url.scheme() != crate::pages::INTERNAL_SCHEME {
            return;
        }
        let script = format!(
            "(function(){{var e=document.getElementById({});\
             if(e&&!e.hasAttribute('data-hold'))e.innerHTML={};}})()",
            js_string(element),
            js_string(html)
        );
        let ran = doc.with_page(|p| p.eval(&script));
        if ran.is_some() {
            doc.after_script();
            self.process_outbox();
        }
    }
}

/// The origins of the documents in the page's frames (opaque ones
/// left out), each once.
fn frame_origins(page: &mut rustomium_script::Page) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in page.env().windows.borrow().iter() {
        if w.frame.is_none() {
            continue;
        }
        let origin = w.origin.borrow();
        if origin.starts_with("null") || out.contains(&*origin) {
            continue;
        }
        out.push(origin.clone());
        if out.len() == MAX_TASK_FRAMES {
            break;
        }
    }
    out
}

/// A JavaScript string literal for `s`.
fn js_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            // Line and paragraph separators end lines in older grammars.
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::js_string;

    #[test]
    fn strings_are_escaped() {
        assert_eq!(
            js_string("a\"b\\c\n</script>\u{1}\u{2028}"),
            "\"a\\\"b\\\\c\\n</script>\\u0001\\u2028\""
        );
    }
}
