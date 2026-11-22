//! The password manager's browser side (FEA-007): what renderers report
//! (sign-in forms found, a sign-in field focused, credentials submitted)
//! is checked against the renderer's **site lock** and the tab's committed
//! URL before anything is offered, saved or filled (threat model in
//! `rustomium_features::passwords`):
//!
//! - a report for a document outside the renderer's site lock means the
//!   renderer is broken or hostile: it is refused and the renderer is
//!   terminated ([`Outcome::Kill`]);
//! - a report for an origin other than the tab's committed one (a stale
//!   message during a navigation) is ignored;
//! - credentials are filled automatically only for an exact origin match
//!   with a single saved sign-in; other sign-ins of the same site are only
//!   listed in the browser's dropdown and filled when picked;
//! - private sessions never save (the store is not even opened).

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use ring::rand::SystemRandom;
use rustomium_features::passwords::{self as pw, Match};
use rustomium_net::SiteLock;
use rustomium_renderer::protocol::{LoginField, LoginFieldKind};
use rustomium_ui::{AutofillItem, PasswordPromptCommand, PasswordPromptView};

/// What the window should do after a report.
#[derive(Debug, PartialEq)]
pub(crate) enum Outcome {
    /// Nothing.
    None,
    /// Send these credentials to the tab's renderer.
    Fill {
        /// The document's origin.
        origin: String,
        /// Username.
        username: String,
        /// Password.
        password: String,
    },
    /// Fill a generated password.
    FillGenerated {
        /// The document's origin.
        origin: String,
        /// The password.
        password: String,
    },
    /// Show the "Save password?" bubble.
    Prompt(PasswordPromptView),
    /// Show the sign-in dropdown at this field (document coordinates).
    Dropdown((f32, f32, f32, f32), Vec<AutofillItem>),
    /// Hide the dropdown.
    HideDropdown,
    /// The renderer broke its site lock: terminate it.
    Kill(String),
}

/// A pending "Save password?" question.
#[derive(Debug, Clone)]
struct PendingSave {
    origin: String,
    site: String,
    username: String,
    password: String,
}

/// An entry of a tab's open dropdown.
#[derive(Debug, Clone)]
enum Entry {
    Saved { id: i64 },
    Generated(String),
}

#[derive(Default)]
struct State {
    pending: HashMap<u64, PendingSave>,
    dropdowns: HashMap<u64, (String, Vec<Entry>)>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut guard = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    f(guard.get_or_insert_with(State::default))
}

/// Checks a report about the document at `url` from a renderer with
/// `lock`, in a tab whose committed URL is `committed`. `Ok(Some(origin))`
/// to go on, `Ok(None)` to ignore it, `Err` to terminate the renderer.
pub(crate) fn check_document(
    lock: Option<&SiteLock>,
    committed: &str,
    url: &str,
) -> Result<Option<String>, String> {
    let Some(origin) = pw::origin_of(url) else {
        return Ok(None);
    };
    let site = pw::site_of(url);
    match lock {
        Some(SiteLock::Site(s)) if site.as_deref() == Some(s.as_str()) => {}
        Some(other) => {
            return Err(format!(
                "password report for {origin} from a renderer locked to {other}"
            ));
        }
        None => return Ok(None),
    }
    if pw::origin_of(committed).as_deref() != Some(origin.as_str()) {
        return Ok(None);
    }
    Ok(Some(origin))
}

fn logins_for_site(site: &str) -> Vec<rustomium_storage::credential_store::Login> {
    crate::profile::with_credentials(|c| c.for_site(site).unwrap_or_default()).unwrap_or_default()
}

/// The user submitted credentials: maybe ask to save them.
pub(crate) fn submitted(
    tab: u64,
    lock: Option<&SiteLock>,
    committed: &str,
    url: &str,
    username: &str,
    password: &str,
) -> Outcome {
    let origin = match check_document(lock, committed, url) {
        Err(v) => return Outcome::Kill(v),
        Ok(None) => return Outcome::None,
        Ok(Some(o)) => o,
    };
    if password.is_empty() || !crate::profile::offer_to_save_passwords() {
        return Outcome::None;
    }
    let Some(site) = pw::site_of(&origin) else {
        return Outcome::None;
    };
    let never = crate::profile::with_credentials(|c| c.is_never_save(&origin).unwrap_or(false))
        .unwrap_or(true);
    if never {
        return Outcome::None;
    }
    let existing = logins_for_site(&site)
        .into_iter()
        .find(|l| l.origin == origin && l.username == username);
    let update = match &existing {
        Some(l) => {
            let same = crate::profile::with_credentials(|c| c.password(l.id).ok().flatten())
                .flatten()
                .is_some_and(|p| p == password);
            if same {
                let _ =
                    crate::profile::with_credentials(|c| c.mark_used(l.id, crate::profile::now()));
                return Outcome::None;
            }
            true
        }
        None => false,
    };
    with_state(|s| {
        s.pending.insert(
            tab,
            PendingSave {
                origin: origin.clone(),
                site,
                username: username.to_owned(),
                password: password.to_owned(),
            },
        );
    });
    Outcome::Prompt(PasswordPromptView {
        username: username.to_owned(),
        update,
        origin,
    })
}

/// The user answered the prompt of `tab`.
pub(crate) fn answer(tab: u64, command: PasswordPromptCommand) {
    let Some(p) = with_state(|s| s.pending.remove(&tab)) else {
        return;
    };
    match command {
        PasswordPromptCommand::Save => {
            let saved = crate::profile::with_credentials(|c| {
                c.save(
                    &p.origin,
                    &p.site,
                    &p.username,
                    &p.password,
                    crate::profile::now(),
                )
            });
            if let Some(Err(e)) = saved {
                eprintln!("rustomium: cannot save the password: {e}");
            }
        }
        PasswordPromptCommand::Never => {
            let _ = crate::profile::with_credentials(|c| c.set_never_save(&p.origin));
        }
        PasswordPromptCommand::Dismiss => {}
    }
}

/// The page has a visible sign-in form: fill an exact-origin sign-in if it
/// is the only one.
pub(crate) fn forms_found(lock: Option<&SiteLock>, committed: &str, url: &str) -> Outcome {
    let origin = match check_document(lock, committed, url) {
        Err(v) => return Outcome::Kill(v),
        Ok(None) => return Outcome::None,
        Ok(Some(o)) => o,
    };
    if !crate::profile::autofill_passwords() {
        return Outcome::None;
    }
    let Some(site) = pw::site_of(&origin) else {
        return Outcome::None;
    };
    let exact: Vec<_> = pw::matches_for(&origin, &logins_for_site(&site))
        .into_iter()
        .filter(|(_, m)| *m == Match::Exact)
        .collect();
    let [(login, _)] = exact.as_slice() else {
        return Outcome::None;
    };
    let Some(password) =
        crate::profile::with_credentials(|c| c.password(login.id).ok().flatten()).flatten()
    else {
        return Outcome::None;
    };
    let _ = crate::profile::with_credentials(|c| c.mark_used(login.id, crate::profile::now()));
    Outcome::Fill {
        origin,
        username: login.username.clone(),
        password,
    }
}

/// A sign-in field got (or lost) the focus: the dropdown of saved
/// sign-ins of the site, or the generator for new-password fields.
pub(crate) fn field_focused(
    tab: u64,
    lock: Option<&SiteLock>,
    committed: &str,
    url: &str,
    field: Option<LoginField>,
) -> Outcome {
    let origin = match check_document(lock, committed, url) {
        Err(v) => return Outcome::Kill(v),
        Ok(None) => return Outcome::None,
        Ok(Some(o)) => o,
    };
    let Some(field) = field else {
        with_state(|s| s.dropdowns.remove(&tab));
        return Outcome::HideDropdown;
    };
    let mut items = Vec::new();
    let mut entries = Vec::new();
    if field.kind == LoginFieldKind::NewPassword {
        let password = pw::generate_password(
            field.min_length.map(|v| v as usize),
            field.max_length.map(|v| v as usize),
            &SystemRandom::new(),
        );
        items.push(AutofillItem {
            title: "Use suggested password".into(),
            subtitle: Some(password.clone()),
        });
        entries.push(Entry::Generated(password));
    } else if crate::profile::autofill_passwords()
        && let Some(site) = pw::site_of(&origin)
    {
        for (login, m) in pw::matches_for(&origin, &logins_for_site(&site)) {
            let title = if login.username.is_empty() {
                "(no username)".to_owned()
            } else {
                login.username.clone()
            };
            let subtitle = match m {
                Match::Exact => None,
                // Another origin of the same site: say which.
                Match::SameSite => Some(login.origin.clone()),
            };
            items.push(AutofillItem { title, subtitle });
            entries.push(Entry::Saved { id: login.id });
        }
    }
    if items.is_empty() {
        with_state(|s| s.dropdowns.remove(&tab));
        return Outcome::HideDropdown;
    }
    with_state(|s| s.dropdowns.insert(tab, (origin, entries)));
    Outcome::Dropdown(field.rect, items)
}

/// The user picked entry `index` of `tab`'s dropdown. The credential's
/// site is checked against the renderer's lock again.
pub(crate) fn pick(tab: u64, index: usize, lock: Option<&SiteLock>, committed: &str) -> Outcome {
    let Some((origin, entries)) = with_state(|s| s.dropdowns.remove(&tab)) else {
        return Outcome::None;
    };
    if pw::origin_of(committed).as_deref() != Some(origin.as_str()) {
        return Outcome::None;
    }
    match entries.get(index) {
        Some(Entry::Generated(password)) => Outcome::FillGenerated {
            origin,
            password: password.clone(),
        },
        Some(Entry::Saved { id }) => {
            let Some(login) =
                crate::profile::with_credentials(|c| c.get(*id).ok().flatten()).flatten()
            else {
                return Outcome::None;
            };
            let allowed = matches!(lock, Some(SiteLock::Site(s)) if *s == login.site);
            if !allowed {
                return Outcome::None;
            }
            let Some(password) =
                crate::profile::with_credentials(|c| c.password(*id).ok().flatten()).flatten()
            else {
                return Outcome::None;
            };
            let _ = crate::profile::with_credentials(|c| c.mark_used(*id, crate::profile::now()));
            Outcome::Fill {
                origin,
                username: login.username,
                password,
            }
        }
        None => Outcome::None,
    }
}

/// Forgets a closed tab's state.
pub(crate) fn tab_closed(tab: u64) {
    with_state(|s| {
        s.pending.remove(&tab);
        s.dropdowns.remove(&tab);
    });
}

#[cfg(test)]
mod tests {
    use rustomium_storage::credential_store::CredentialStore;

    use super::*;

    /// The save → fill → dropdown → pick flow, with the generator and the
    /// site-lock checks (one test: the store is process-wide).
    #[test]
    fn save_fill_and_pick_flow() {
        crate::profile::test_credentials::set(Some(CredentialStore::in_memory().unwrap()));
        let lock = SiteLock::Site("https://example.com".into());
        let page = "https://www.example.com/login";
        // Nothing saved: no fill.
        assert_eq!(forms_found(Some(&lock), page, page), Outcome::None);
        // A submission asks to save; "Save" stores it.
        let Outcome::Prompt(view) = submitted(7, Some(&lock), page, page, "ann", "pw1") else {
            panic!("no prompt");
        };
        assert_eq!(view.username, "ann");
        assert!(!view.update);
        answer(7, PasswordPromptCommand::Save);
        // The same credentials again: nothing to ask.
        assert_eq!(
            submitted(7, Some(&lock), page, page, "ann", "pw1"),
            Outcome::None
        );
        // A changed password: "Update password?".
        let Outcome::Prompt(view) = submitted(7, Some(&lock), page, page, "ann", "pw2") else {
            panic!("no prompt");
        };
        assert!(view.update);
        answer(7, PasswordPromptCommand::Save);
        // The exact origin gets filled on load.
        assert_eq!(
            forms_found(Some(&lock), page, page),
            Outcome::Fill {
                origin: "https://www.example.com".into(),
                username: "ann".into(),
                password: "pw2".into()
            }
        );
        // Another origin of the site: not filled automatically, but listed
        // (marked with its origin) and filled when picked.
        let other = "https://login.example.com/";
        assert_eq!(forms_found(Some(&lock), other, other), Outcome::None);
        let field = LoginField {
            kind: LoginFieldKind::Username,
            rect: (1.0, 2.0, 3.0, 4.0),
            min_length: None,
            max_length: None,
        };
        let Outcome::Dropdown(rect, items) =
            field_focused(8, Some(&lock), other, other, Some(field))
        else {
            panic!("no dropdown");
        };
        assert_eq!(rect, (1.0, 2.0, 3.0, 4.0));
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].subtitle.as_deref(),
            Some("https://www.example.com")
        );
        assert_eq!(
            pick(8, 0, Some(&lock), other),
            Outcome::Fill {
                origin: "https://login.example.com".into(),
                username: "ann".into(),
                password: "pw2".into()
            }
        );
        // A pick from a renderer of another site gets nothing.
        field_focused(8, Some(&lock), other, other, Some(field));
        assert_eq!(
            pick(
                8,
                0,
                Some(&SiteLock::Site("https://other.test".into())),
                other
            ),
            Outcome::None
        );
        // New-password fields get the generator.
        let new = LoginField {
            kind: LoginFieldKind::NewPassword,
            max_length: Some(12),
            ..field
        };
        let Outcome::Dropdown(_, items) = field_focused(9, Some(&lock), page, page, Some(new))
        else {
            panic!("no generator");
        };
        assert_eq!(items[0].title, "Use suggested password");
        let Outcome::FillGenerated { password, .. } = pick(9, 0, Some(&lock), page) else {
            panic!("no generated password");
        };
        assert_eq!(password.len(), 12);
        // "Never" stops the prompts for the origin.
        let Outcome::Prompt(_) = submitted(10, Some(&lock), other, other, "bob", "x") else {
            panic!("no prompt");
        };
        answer(10, PasswordPromptCommand::Never);
        assert_eq!(
            submitted(10, Some(&lock), other, other, "bob", "y"),
            Outcome::None
        );
        crate::profile::test_credentials::set(None);
    }

    #[test]
    fn reports_outside_the_site_lock_kill_the_renderer() {
        let lock = SiteLock::Site("https://example.com".into());
        // Same site, committed origin: go on.
        assert_eq!(
            check_document(
                Some(&lock),
                "https://www.example.com/login",
                "https://www.example.com/login?x"
            ),
            Ok(Some("https://www.example.com".into()))
        );
        // Another site than the lock: the renderer is lying.
        assert!(
            check_document(
                Some(&lock),
                "https://www.example.com/",
                "https://bank.test/"
            )
            .is_err()
        );
        assert!(
            check_document(
                Some(&SiteLock::Opaque),
                "https://www.example.com/",
                "https://www.example.com/"
            )
            .is_err()
        );
        // Same site but not the committed origin (stale): ignored.
        assert_eq!(
            check_document(
                Some(&lock),
                "https://www.example.com/",
                "https://login.example.com/"
            ),
            Ok(None)
        );
        // Not HTTP(S): ignored.
        assert_eq!(
            check_document(Some(&lock), "https://www.example.com/", "data:text/html,x"),
            Ok(None)
        );
        // A forged report through the full path is a kill too.
        assert!(matches!(
            forms_found(
                Some(&lock),
                "https://www.example.com/",
                "https://bank.test/"
            ),
            Outcome::Kill(_)
        ));
        assert!(matches!(
            submitted(
                1,
                Some(&lock),
                "https://www.example.com/",
                "https://bank.test/",
                "u",
                "p"
            ),
            Outcome::Kill(_)
        ));
    }
}
