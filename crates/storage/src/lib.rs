//! Storage service: per-origin persistence for web content (Web Storage,
//! IndexedDB, the Cache API, quotas) and the SQLite layer the browser's own
//! profile data uses (see docs/03-architecture-spec.md §7).
//!
//! - [`db`]: opening SQLite databases (WAL, migrations, recovery).
//! - [`protocol`]: the IPC protocol between renderers, the browser and the
//!   service, and the [`StorageBackend`] trait the script bindings use.
//! - [`core`]: the service's state and the IndexedDB transaction scheduler.
//! - [`service`]: the service entry point ([`storage_service_main`]).
//! - [`StorageHandle`] (browser), [`StorageClient`] (renderer),
//!   [`LocalBackend`] (in-process, conformance runs).
//! - [`cookie_store`]: the encrypted persistent cookie database.
//! - [`credential_store`]: saved passwords, encrypted (FEA-007).
//! - [`safe_storage`]: the profile's keys wrapped under a secret in the OS
//!   store (Secret Service, Keychain), with the user-only file fallback.
//! - [`download_store`]: the download history (FEA-004).
//! - [`fs`]: origin private file systems and picked files (File System
//!   Standard, File System Access).
//! - [`http_cache_store`]: the HTTP cache's persistent tier (for the network service).
//!
//! **Site isolation.** Like the network service, the storage service binds
//! each renderer connection to the renderer's site lock and refuses
//! requests for origins outside it; a renderer that tries is terminated
//! (D-16: sandboxed renderers have no file access of their own).
//!
//! Layout of a profile's site storage: `<profile>/Site Storage/<origin>/`
//! with `site.sqlite` (`localStorage`, Cache API, the OPFS tree),
//! `indexeddb.sqlite` and `opfs/` (OPFS file contents).
//! Session storage lives in memory, per tab.

#![forbid(unsafe_code)]

mod client;
pub mod cookie_store;
pub mod core;
pub mod credential_store;
pub mod db;
pub mod download_store;
pub mod fs;
pub mod http_cache_store;
pub mod idb;
mod locks;
pub mod protocol;
pub mod safe_storage;
pub mod service;
pub mod service_workers;
mod site;

pub use client::{ConnectionWatcher, EventWaker, LocalBackend, StorageClient, StorageHandle};
pub use core::Config;
pub use protocol::StorageBackend;
pub use service::storage_service_main;

/// A fresh, empty directory for a test.
#[cfg(test)]
pub(crate) fn test_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustomium-storage-test-{name}-{}-{}",
        std::process::id(),
        db::now_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}
