//! Preferences (`<profile>/Preferences`, JSON with a schema version).
//!
//! Written atomically (temporary file + rename). Unknown fields are kept
//! out (they are dropped); a damaged file is replaced by defaults. Private
//! sessions read the profile's preferences but never write them.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Current schema version.
pub const VERSION: u32 = 1;

/// The stored preferences.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Values {
    /// Schema version.
    pub version: u32,
    /// The chosen search engine: a provider id, `custom`, or `None`
    /// (not chosen yet: DuckDuckGo).
    pub search_engine: Option<String>,
    /// The custom search template (with `%s`).
    pub custom_search: Option<String>,
    /// The first-run choice screen was shown.
    pub welcome_done: bool,
    /// Restore the last session on startup.
    pub restore_session: Option<bool>,
    /// Where downloads go (`None`: the system Downloads folder).
    pub download_dir: Option<String>,
    /// Ask where to save each download.
    pub ask_where_to_save: bool,
    /// Size of the HTTP disk cache in MiB (`None`: 512).
    pub cache_size_mb: Option<u64>,
    /// Offer to save passwords (`None`: yes).
    pub offer_save_passwords: Option<bool>,
    /// Fill saved passwords into sign-in forms (`None`: yes).
    pub autofill_passwords: Option<bool>,
    /// Compile hot page JavaScript to machine code with the baseline JIT
    /// (`None`: yes). `--jit` / `--no-jit` override it for one run.
    pub javascript_jit: Option<bool>,
    /// Draw windows in a separate GPU process (`None`: the build's
    /// default). `--gpu-process` / `--in-process-gpu` and
    /// `RUSTOMIUM_GPU_PROCESS` override it for one run.
    pub gpu_process: Option<bool>,
    /// Show the bookmarks bar under the toolbar (Ctrl+Shift+B).
    pub show_bookmarks_bar: bool,
    /// The folder the star button last saved to (its id).
    pub bookmark_folder: Option<i64>,
    /// Site permissions: origin → permission name (`notifications`,
    /// `popups`, `autoplay`, `clipboard-read`,
    /// `geolocation`) → `granted` or `denied`. Undecided permissions
    /// are absent (a request prompts; `autoplay` follows the default
    /// policy).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub site_permissions: BTreeMap<String, BTreeMap<String, String>>,
}

/// Permissions a site can be asked for (and that site settings list).
pub const PERMISSION_NAMES: &[&str] = &[
    "notifications",
    "popups",
    "autoplay",
    "clipboard-read",
    "geolocation",
    "idle-detection",
];

/// Default HTTP disk cache size in MiB.
pub const DEFAULT_CACHE_MB: u64 = 512;
/// Allowed HTTP disk cache sizes in MiB.
pub const CACHE_MB_RANGE: std::ops::RangeInclusive<u64> = 16..=16_384;

impl Values {
    /// The HTTP disk cache size in bytes.
    pub fn cache_bytes(&self) -> u64 {
        self.cache_size_mb
            .unwrap_or(DEFAULT_CACHE_MB)
            .clamp(*CACHE_MB_RANGE.start(), *CACHE_MB_RANGE.end())
            * 1024
            * 1024
    }

    /// Whether to offer saving passwords.
    pub fn offer_save_passwords(&self) -> bool {
        self.offer_save_passwords.unwrap_or(true)
    }

    /// Whether to fill saved passwords.
    pub fn autofill_passwords(&self) -> bool {
        self.autofill_passwords.unwrap_or(true)
    }

    /// Whether page JavaScript may use the baseline JIT.
    pub fn javascript_jit(&self) -> bool {
        self.javascript_jit.unwrap_or(true)
    }

    /// The stored decision on permission `name` for `origin` (`granted`
    /// or `denied`), if any.
    pub fn permission(&self, origin: &str, name: &str) -> Option<&str> {
        self.site_permissions
            .get(origin)?
            .get(name)
            .map(String::as_str)
    }

    /// Stores (or with `None` forgets) a decision. Only known permissions
    /// of `http(s)` origins and the states `granted` / `denied` are kept.
    pub fn set_permission(&mut self, origin: &str, name: &str, state: Option<&str>) {
        let valid_origin = (origin.starts_with("https://") || origin.starts_with("http://"))
            && origin.len() <= 2048;
        if !valid_origin || !PERMISSION_NAMES.contains(&name) {
            return;
        }
        match state {
            Some(s @ ("granted" | "denied")) => {
                self.site_permissions
                    .entry(origin.to_owned())
                    .or_default()
                    .insert(name.to_owned(), s.to_owned());
            }
            _ => {
                if let Some(m) = self.site_permissions.get_mut(origin) {
                    m.remove(name);
                    if m.is_empty() {
                        self.site_permissions.remove(origin);
                    }
                }
            }
        }
    }

    /// Forgets every decision for `origin` (site settings' Reset).
    pub fn reset_permissions(&mut self, origin: &str) {
        self.site_permissions.remove(origin);
    }

    /// Every decision as (origin, name, state), sorted.
    pub fn permission_entries(&self) -> Vec<(String, String, String)> {
        self.site_permissions
            .iter()
            .flat_map(|(o, m)| {
                m.iter()
                    .map(move |(n, s)| (o.clone(), n.clone(), s.clone()))
            })
            .collect()
    }
}

impl Values {
    fn migrate(mut self) -> Values {
        // Version 0 (no field) and 1 share a shape.
        self.version = VERSION;
        self
    }
}

/// Preferences bound to a file (or memory).
#[derive(Debug, Clone)]
pub struct Prefs {
    path: Option<PathBuf>,
    persist: bool,
    /// The values.
    pub values: Values,
}

impl Prefs {
    /// Loads `path` (defaults if missing or damaged). With `persist`
    /// false, [`Prefs::save`] does nothing (private sessions).
    pub fn load(path: Option<PathBuf>, persist: bool) -> Prefs {
        let values = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<Values>(&s).ok())
            .unwrap_or_default()
            .migrate();
        Prefs {
            path,
            persist,
            values,
        }
    }

    /// Writes the preferences.
    pub fn save(&self) -> std::io::Result<()> {
        let (Some(path), true) = (&self.path, self.persist) else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_string_pretty(&self.values).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, path)
    }

    /// The omnibox search template.
    pub fn search_template(&self) -> String {
        crate::search::template_for(
            self.values.search_engine.as_deref(),
            self.values.custom_search.as_deref(),
        )
    }

    /// Chooses a search engine: a provider id, or a custom template.
    pub fn set_search_engine(&mut self, choice: &str) -> Result<(), String> {
        if let Some(p) = crate::search::provider(choice) {
            self.values.search_engine = Some(p.id.to_owned());
            return Ok(());
        }
        let t = crate::search::validate_custom(choice)?;
        self.values.search_engine = Some(crate::search::CUSTOM.into());
        self.values.custom_search = Some(t);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_engine_persists() {
        let dir = crate::test_dir("prefs");
        let path = dir.join("Preferences");
        let mut p = Prefs::load(Some(path.clone()), true);
        assert_eq!(p.search_template(), "https://duckduckgo.com/?q=%s");
        p.set_search_engine("google").unwrap();
        p.values.welcome_done = true;
        p.save().unwrap();
        let p = Prefs::load(Some(path.clone()), true);
        assert_eq!(p.search_template(), "https://www.google.com/search?q=%s");
        assert!(p.values.welcome_done);
        // Private sessions read but do not write.
        let mut private = Prefs::load(Some(path.clone()), false);
        private.set_search_engine("bing").unwrap();
        private.save().unwrap();
        assert_eq!(
            Prefs::load(Some(path.clone()), true).search_template(),
            "https://www.google.com/search?q=%s"
        );
        let mut p = Prefs::load(Some(path), true);
        assert!(p.set_search_engine("http://insecure/?q=%s").is_err());
        p.set_search_engine("https://s.example/?q=%s").unwrap();
        assert_eq!(p.search_template(), "https://s.example/?q=%s");
    }

    #[test]
    fn download_cache_and_password_settings_persist() {
        let dir = crate::test_dir("prefs-features");
        let path = dir.join("Preferences");
        let mut p = Prefs::load(Some(path.clone()), true);
        assert_eq!(p.values.cache_bytes(), 512 * 1024 * 1024);
        assert!(p.values.offer_save_passwords() && p.values.autofill_passwords());
        p.values.download_dir = Some("D:/dl".into());
        p.values.ask_where_to_save = true;
        p.values.cache_size_mb = Some(1);
        p.values.offer_save_passwords = Some(false);
        p.save().unwrap();
        let p = Prefs::load(Some(path), true);
        assert_eq!(p.values.download_dir.as_deref(), Some("D:/dl"));
        assert!(p.values.ask_where_to_save);
        // Clamped to the allowed range.
        assert_eq!(p.values.cache_bytes(), 16 * 1024 * 1024);
        assert!(!p.values.offer_save_passwords());
    }

    #[test]
    fn site_permissions_persist_and_reset() {
        let dir = crate::test_dir("prefs-permissions");
        let path = dir.join("Preferences");
        let mut p = Prefs::load(Some(path.clone()), true);
        assert_eq!(
            p.values.permission("https://a.example", "notifications"),
            None
        );
        p.values
            .set_permission("https://a.example", "notifications", Some("granted"));
        p.values
            .set_permission("https://a.example", "popups", Some("denied"));
        p.values
            .set_permission("https://b.example", "popups", Some("granted"));
        // Unknown permissions, states and non-HTTP origins are ignored.
        p.values
            .set_permission("https://a.example", "camera", Some("granted"));
        p.values
            .set_permission("https://a.example", "popups", Some("maybe"));
        p.values.set_permission("null", "popups", Some("granted"));
        p.save().unwrap();
        let mut p = Prefs::load(Some(path.clone()), true);
        assert_eq!(
            p.values.permission("https://a.example", "notifications"),
            Some("granted")
        );
        assert_eq!(p.values.permission("https://a.example", "popups"), None);
        assert_eq!(p.values.permission_entries().len(), 2);
        p.values.reset_permissions("https://a.example");
        assert_eq!(
            p.values.permission_entries(),
            vec![(
                "https://b.example".to_owned(),
                "popups".to_owned(),
                "granted".to_owned()
            )]
        );
        p.values.set_permission("https://b.example", "popups", None);
        assert!(p.values.site_permissions.is_empty());
    }

    #[test]
    fn damaged_file_gives_defaults() {
        let dir = crate::test_dir("prefs-bad");
        let path = dir.join("Preferences");
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(Prefs::load(Some(path), true).values.search_engine, None);
    }
}
