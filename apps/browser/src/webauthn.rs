//! Web Authentication in the browser process: every ceremony a renderer
//! asks for is checked here (the origins against the renderer's site lock
//! and the tab, the relying party ID against the origin, one ceremony per
//! tab, the active tab), and then runs on the platform's authenticators,
//! with the client data built here:
//!
//! - Windows: `webauthn.dll` (Windows Hello, security keys, phones), with
//!   the browser window as the owner of its dialogs ([`windows`]);
//! - elsewhere: no authenticator yet (CTAP2 over USB HID is not
//!   implemented): ceremonies fail with `NotAllowedError` and there is no
//!   user-verifying platform authenticator.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError, mpsc};

use rustomium_features::webauthn::{self as wa, Caller, Ceremony, Error};
use rustomium_net::SiteLock;

#[cfg(windows)]
mod windows;

/// A finished ceremony: tab, request id, the renderer start it was for,
/// and the reply (JSON for the page, or the error).
pub(crate) type Finished = (u64, u64, u64, Result<String, Error>);

struct State {
    tx: mpsc::Sender<Finished>,
    rx: mpsc::Receiver<Finished>,
    /// Ceremonies in progress: tab → request id.
    running: HashMap<u64, u64>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut s = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    let s = s.get_or_insert_with(|| {
        let (tx, rx) = mpsc::channel();
        State {
            tx,
            rx,
            running: HashMap::new(),
        }
    });
    f(s)
}

/// The ceremonies that finished since the last call.
pub(crate) fn finished() -> Vec<Finished> {
    with(|s| {
        let done: Vec<Finished> = s.rx.try_iter().collect();
        for (tab, id, _, _) in &done {
            if s.running.get(tab) == Some(id) {
                s.running.remove(tab);
            }
        }
        done
    })
}

/// Checks who asks: the document's origin must be one the renderer may
/// host and the top-level origin the tab's committed one; a document
/// same-origin with its ancestors is the top-level origin itself.
pub(crate) fn check_caller(
    caller: &Caller,
    lock: Option<&SiteLock>,
    committed: &str,
) -> Result<(), String> {
    let lock = lock.ok_or("no renderer")?;
    if caller.origin == "null" || !lock.allows_origin(&caller.origin) {
        return Err(format!(
            "WebAuthn request for {} from a renderer locked to {lock}",
            caller.origin
        ));
    }
    let top = rustomium_url::Url::parse(committed)
        .ok()
        .map(|u| u.origin())
        .filter(|o| !o.is_opaque())
        .map(|o| o.ascii_serialization())
        .ok_or("no committed origin")?;
    if caller.top_origin != top {
        return Err(format!(
            "WebAuthn request for top-level {} in a tab at {top}",
            caller.top_origin
        ));
    }
    if !caller.cross_origin && caller.origin != caller.top_origin {
        return Err("a same-origin request from another origin".into());
    }
    Ok(())
}

/// Whether a user-verifying platform authenticator is available.
pub(crate) fn user_verifying_platform() -> bool {
    #[cfg(windows)]
    {
        windows::user_verifying_platform()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Whose ceremony: request `id` of `tab` (whose renderer started
/// `renderer_starts` times), shown over window `hwnd` (Windows).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ticket {
    /// The tab.
    pub tab: u64,
    /// The request.
    pub id: u64,
    /// The tab's renderer starts (the answer is for that document only).
    pub renderer_starts: u64,
    /// The window that owns the OS's dialogs.
    pub hwnd: Option<isize>,
}

/// Starts ceremony `op` (`create` or `get`): `Err` to answer at once.
pub(crate) fn start(
    ticket: Ticket,
    caller: Caller,
    op: &str,
    options: &str,
    waker: rustomium_renderer::Waker,
) -> Result<(), Error> {
    let Ticket {
        tab,
        id,
        renderer_starts,
        hwnd,
    } = ticket;
    let ceremony = wa::parse(op, options).map_err(|e| {
        tracing_log(&format!("malformed WebAuthn options: {e}"));
        wa::not_allowed()
    })?;
    wa::check_caller(&caller, ceremony.rp_id())?;
    let busy = with(|s| match s.running.entry(tab) {
        std::collections::hash_map::Entry::Occupied(_) => true,
        std::collections::hash_map::Entry::Vacant(e) => {
            e.insert(id);
            false
        }
    });
    if busy {
        return Err(wa::not_allowed());
    }
    let tx = with(|s| s.tx.clone());
    let spawned = std::thread::Builder::new()
        .name("rustomium-webauthn".into())
        .spawn(move || {
            let result = run(tab, hwnd, &caller, &ceremony);
            let _ = tx.send((tab, id, renderer_starts, result));
            waker();
        });
    if spawned.is_err() {
        with(|s| s.running.remove(&tab));
        return Err(wa::not_allowed());
    }
    Ok(())
}

fn tracing_log(message: &str) {
    eprintln!("rustomium: {message}");
}

#[cfg_attr(not(windows), allow(unused_variables))]
fn run(
    tab: u64,
    hwnd: Option<isize>,
    caller: &Caller,
    ceremony: &Ceremony,
) -> Result<String, Error> {
    #[cfg(windows)]
    {
        match ceremony {
            Ceremony::Create(o) => {
                let made = windows::make_credential(tab, hwnd.unwrap_or(0), caller, o)?;
                made.to_page_json(o.cred_props)
            }
            Ceremony::Get(o) => {
                Ok(windows::get_assertion(tab, hwnd.unwrap_or(0), caller, o)?.to_page_json())
            }
        }
    }
    #[cfg(not(windows))]
    {
        Err((
            "NotAllowedError".into(),
            "No authenticator is available on this platform.".into(),
        ))
    }
}

/// A relying party's signal (`PublicKeyCredential.signal*()`): checked,
/// then dropped (the platform's authenticators take no signals).
pub(crate) fn signal(caller: &Caller, options: &str) -> Result<String, Error> {
    let s = wa::Signal::parse(options).map_err(|_| wa::not_allowed())?;
    wa::check_caller(caller, s.rp_id())?;
    Ok("null".into())
}

/// Cancels `tab`'s ceremony (its signal aborted, or the tab went away).
pub(crate) fn cancel(tab: u64) {
    let running = with(|s| s.running.contains_key(&tab));
    if running {
        #[cfg(windows)]
        windows::cancel(tab);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(origin: &str, top: &str, cross: bool) -> Caller {
        Caller {
            origin: origin.into(),
            top_origin: top.into(),
            cross_origin: cross,
        }
    }

    #[test]
    fn callers_must_match_the_renderer_and_the_tab() {
        let lock = SiteLock::for_url_str("https://www.example.com/");
        let tab = "https://www.example.com/login";
        let ok = caller("https://www.example.com", "https://www.example.com", false);
        assert!(check_caller(&ok, Some(&lock), tab).is_ok());
        // A same-site frame.
        let frame = caller("https://id.example.com", "https://www.example.com", true);
        assert!(check_caller(&frame, Some(&lock), tab).is_ok());
        // Another site than the renderer's.
        let other = caller("https://evil.test", "https://www.example.com", true);
        assert!(check_caller(&other, Some(&lock), tab).is_err());
        // A top-level origin the tab is not at.
        let stale = caller("https://www.example.com", "https://www.example.com", false);
        assert!(check_caller(&stale, Some(&lock), "https://other.example.com/").is_err());
        // Claiming to be same-origin with another top-level origin.
        let liar = caller("https://id.example.com", "https://www.example.com", false);
        assert!(check_caller(&liar, Some(&lock), tab).is_err());
        assert!(check_caller(&ok, None, tab).is_err());
    }

    #[test]
    fn malformed_options_are_not_allowed() {
        let c = caller("https://example.com", "https://example.com", false);
        let waker: rustomium_renderer::Waker = std::sync::Arc::new(|| {});
        let ticket = |id| Ticket {
            tab: 1,
            id,
            renderer_starts: 0,
            hwnd: None,
        };
        let r = start(ticket(1), c.clone(), "create", "{", waker.clone());
        assert_eq!(r.unwrap_err().0, "NotAllowedError");
        // The RP ID is checked before any authenticator runs.
        let r = start(
            ticket(2),
            c,
            "get",
            r#"{"rpId":"other.com","challenge":"AAAA"}"#,
            waker,
        );
        assert_eq!(r.unwrap_err().0, "SecurityError");
    }
}
