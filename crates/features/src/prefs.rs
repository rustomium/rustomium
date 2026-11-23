//! Preferences (`<profile>/Preferences`, JSON with a schema version).
//!
//! Written atomically (temporary file + rename). Unknown fields are kept
//! out (they are dropped); a damaged file is replaced by defaults. Private
//! sessions read the profile's preferences but never write them.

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
}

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
    fn damaged_file_gives_defaults() {
        let dir = crate::test_dir("prefs-bad");
        let path = dir.join("Preferences");
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(Prefs::load(Some(path), true).values.search_engine, None);
    }
}
