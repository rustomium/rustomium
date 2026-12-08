//! Preference changes from `rustomium://settings`, which saves each
//! control on its own (no Save button, as in other browsers): the page's
//! script sends `rustomium://settings/set?<key>=<value>&status=<id>&auto=1`
//! when a checkbox, radio or select changes, or a text field changes
//! (blur) or gets Enter. Without scripts (`--disable-javascript`) each
//! section is a form with a fallback Save button that sends the same
//! request without `auto`.
//!
//! [`apply`] validates and saves; invalid values change nothing and come
//! back as the error the page shows next to the control.

use crate::pages::query_param;
use crate::prefs::{CACHE_MB_RANGE, Prefs};

/// The endpoint of the settings page's changes.
pub const SET_URL: &str = "rustomium://settings/set";

/// What [`apply`] changed that needs more than the saved preference.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Applied {
    /// The disk cache limit changed (bytes).
    pub cache_bytes: Option<u64>,
    /// The GPU process preference changed (applies at the next start).
    pub gpu_process: Option<bool>,
}

/// A checkbox value: `1`/`on`/`true` or `0`/`off`/`false`.
fn parse_bool(v: &str) -> Option<bool> {
    match v.trim() {
        "1" | "on" | "true" => Some(true),
        "0" | "off" | "false" => Some(false),
        _ => None,
    }
}

/// The checkboxes this module knows (`checkboxes=` of a fallback form
/// lists those of the form: one that is missing was unchecked).
const CHECKBOXES: &[&str] = &["ask", "offer", "autofill", "gpu-process"];

/// Applies and saves the preferences in the query of `url` (a
/// [`SET_URL`] request); `Err` is the message to show (nothing was
/// changed then).
pub fn apply(prefs: &mut Prefs, url: &str) -> Result<Applied, String> {
    let param = |n: &str| query_param(url, n);
    // A fallback form sends only its checked checkboxes.
    let unchecked: Vec<&str> = param("checkboxes")
        .map(|list| {
            CHECKBOXES
                .iter()
                .copied()
                .filter(|c| list.split(',').any(|l| l == *c) && param(c).is_none())
                .collect()
        })
        .unwrap_or_default();
    let flag = |name: &str| -> Result<Option<bool>, String> {
        if unchecked.contains(&name) {
            return Ok(Some(false));
        }
        match param(name) {
            None => Ok(None),
            Some(v) => parse_bool(&v)
                .map(Some)
                .ok_or_else(|| format!("Not a valid value for {name}")),
        }
    };
    // Everything is checked before anything changes.
    let mut values = prefs.values.clone();
    let mut applied = Applied::default();
    let engine = param("engine");
    let template = param("template");
    match (engine.as_deref(), template.as_deref()) {
        (Some(crate::search::CUSTOM), t) | (None, t @ Some(_)) => {
            let t = t.unwrap_or_default();
            if t.trim().is_empty() {
                return Err("Enter a custom search address first".into());
            }
            let t = crate::search::validate_custom(t.trim())?;
            values.search_engine = Some(crate::search::CUSTOM.into());
            values.custom_search = Some(t);
            values.welcome_done = true;
        }
        (Some(id), _) => {
            let p = crate::search::provider(id).ok_or("Choose a search engine from the list")?;
            values.search_engine = Some(p.id.to_owned());
            values.welcome_done = true;
        }
        (None, None) => {}
    }
    if let Some(dir) = param("dir") {
        let dir = dir.trim();
        if !dir.is_empty() && !std::path::Path::new(dir).is_absolute() {
            return Err("The downloads location must be a full path".into());
        }
        values.download_dir = (!dir.is_empty()).then(|| dir.to_owned());
    }
    if let Some(ask) = flag("ask")? {
        values.ask_where_to_save = ask;
    }
    if let Some(mb) = param("mb") {
        match mb.trim().parse::<u64>() {
            Ok(mb) if CACHE_MB_RANGE.contains(&mb) => {
                values.cache_size_mb = Some(mb);
                applied.cache_bytes = Some(values.cache_bytes());
            }
            _ => {
                return Err(format!(
                    "Choose a cache size between {} and {} MB",
                    CACHE_MB_RANGE.start(),
                    CACHE_MB_RANGE.end()
                ));
            }
        }
    }
    if let Some(offer) = flag("offer")? {
        values.offer_save_passwords = Some(offer);
    }
    if let Some(autofill) = flag("autofill")? {
        values.autofill_passwords = Some(autofill);
    }
    if let Some(on) = flag("gpu-process")? {
        values.gpu_process = Some(on);
        applied.gpu_process = Some(on);
    }
    let before = std::mem::replace(&mut prefs.values, values);
    if prefs.save().is_err() {
        prefs.values = before;
        return Err("Could not save the setting".into());
    }
    Ok(applied)
}

/// The id of the element that shows a request's outcome (`status=`, an
/// id of the settings page's own status elements only).
pub fn status_element(url: &str) -> Option<String> {
    query_param(url, "status").filter(|s| {
        s.len() <= 40
            && s.strip_prefix("status-").is_some_and(|rest| {
                !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
            })
    })
}

/// The markup of a status element for an outcome: "Saved" or the error.
pub fn status_html(result: &Result<Applied, String>) -> String {
    match result {
        Ok(_) => "<span class=ok>Saved</span>".into(),
        Err(e) => format!(
            "<span class=error role=alert>{} (not saved)</span>",
            crate::pages::escape(e)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefs(name: &str) -> (Prefs, std::path::PathBuf) {
        let path = crate::test_dir(name).join("Preferences");
        (Prefs::load(Some(path.clone()), true), path)
    }

    #[test]
    fn a_checkbox_change_is_saved_without_a_save_action() {
        let (mut p, path) = prefs("settings-checkbox");
        assert!(p.values.offer_save_passwords());
        let r = apply(
            &mut p,
            "rustomium://settings/set?offer=0&status=status-offer&auto=1",
        );
        assert_eq!(r, Ok(Applied::default()));
        // On disk at once.
        let again = Prefs::load(Some(path.clone()), true);
        assert!(!again.values.offer_save_passwords());
        assert!(again.values.autofill_passwords(), "others unchanged");
        apply(&mut p, "rustomium://settings/set?offer=1&auto=1").unwrap();
        assert!(Prefs::load(Some(path), true).values.offer_save_passwords());
    }

    #[test]
    fn invalid_values_are_not_saved() {
        let (mut p, path) = prefs("settings-invalid");
        apply(&mut p, "rustomium://settings/set?mb=64").unwrap();
        assert!(apply(&mut p, "rustomium://settings/set?mb=3").is_err());
        assert!(apply(&mut p, "rustomium://settings/set?mb=lots").is_err());
        assert!(apply(&mut p, "rustomium://settings/set?dir=relative%2Fdir").is_err());
        assert!(
            apply(
                &mut p,
                "rustomium://settings/set?template=http%3A%2F%2Fx%2F%25s"
            )
            .is_err()
        );
        assert!(apply(&mut p, "rustomium://settings/set?engine=custom&template=").is_err());
        assert!(apply(&mut p, "rustomium://settings/set?engine=nope").is_err());
        assert!(apply(&mut p, "rustomium://settings/set?ask=maybe").is_err());
        // A bad value in a request changes nothing else in it.
        assert!(apply(&mut p, "rustomium://settings/set?offer=0&mb=1").is_err());
        let again = Prefs::load(Some(path), true);
        assert_eq!(again.values.cache_size_mb, Some(64));
        assert_eq!(again.values.offer_save_passwords, None);
        assert_eq!(again.values.download_dir, None);
        assert_eq!(again.values.search_engine, None);
    }

    #[test]
    fn each_setting_saves() {
        let (mut p, path) = prefs("settings-each");
        let a = apply(&mut p, "rustomium://settings/set?mb=100").unwrap();
        assert_eq!(a.cache_bytes, Some(100 * 1024 * 1024));
        let a = apply(&mut p, "rustomium://settings/set?gpu-process=1").unwrap();
        assert_eq!(a.gpu_process, Some(true));
        apply(&mut p, "rustomium://settings/set?ask=1").unwrap();
        apply(&mut p, "rustomium://settings/set?engine=google").unwrap();
        let abs = if cfg!(windows) { "C:\\dl" } else { "/dl" };
        apply(
            &mut p,
            &format!("{SET_URL}?dir={}", crate::pages::encode_component(abs)),
        )
        .unwrap();
        let v = Prefs::load(Some(path.clone()), true).values;
        assert_eq!(v.cache_size_mb, Some(100));
        assert_eq!(v.gpu_process, Some(true));
        assert!(v.ask_where_to_save && v.welcome_done);
        assert_eq!(v.search_engine.as_deref(), Some("google"));
        assert_eq!(v.download_dir.as_deref(), Some(abs));
        // A custom address alone selects the custom engine.
        apply(
            &mut p,
            "rustomium://settings/set?template=https%3A%2F%2Fs.example%2F%3Fq%3D%25s",
        )
        .unwrap();
        let v = Prefs::load(Some(path.clone()), true).values;
        assert_eq!(v.search_engine.as_deref(), Some("custom"));
        assert_eq!(v.custom_search.as_deref(), Some("https://s.example/?q=%s"));
        // An empty location means the default folder.
        apply(&mut p, "rustomium://settings/set?dir=").unwrap();
        // The no-script fallback form: unchecked boxes are not sent.
        apply(
            &mut p,
            "rustomium://settings/set?autofill=on&checkboxes=offer%2Cautofill",
        )
        .unwrap();
        let v = Prefs::load(Some(path), true).values;
        assert_eq!(v.download_dir, None);
        assert_eq!(v.offer_save_passwords, Some(false));
        assert_eq!(v.autofill_passwords, Some(true));
    }

    #[test]
    fn status_elements_are_the_pages_own() {
        let id = |q: &str| status_element(&format!("{SET_URL}?{q}"));
        assert_eq!(
            id("status=status-gpu-process").as_deref(),
            Some("status-gpu-process")
        );
        assert_eq!(id("status=tasks"), None);
        assert_eq!(id("status=status-"), None);
        assert_eq!(id("status=status-x%22y"), None);
        assert!(status_html(&Err("<bad>".into())).contains("&lt;bad&gt; (not saved)"));
        assert!(status_html(&Ok(Applied::default())).contains("Saved"));
    }
}
