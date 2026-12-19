//! Browser features: profiles, preferences (search engine), history,
//! bookmarks, session restore and clearing browsing data (FEA-001..006,
//! FEA-017, UI-022) and the task manager (UI-051). The UI glue lives in
//! `apps/browser`.
//!
//! Everything is stored in the profile directory ([`profile`]); a private
//! (incognito) profile keeps it all in memory.

#![forbid(unsafe_code)]

pub mod bookmarks;
pub mod clear;
pub mod devtools;
pub mod downloads;
pub mod history;
pub mod pages;
pub mod passwords;
pub mod prefs;
pub mod print_preview;
pub mod profile;
pub mod search;
pub mod session;
pub mod settings;
pub mod tasks;
pub mod webauthn;

pub use rustomium_storage::db::rusqlite;

/// A fresh, empty directory for a test.
#[cfg(test)]
pub(crate) fn test_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustomium-features-test-{name}-{}-{}",
        std::process::id(),
        rustomium_storage::db::now_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}
