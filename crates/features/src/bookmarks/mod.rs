//! Bookmarks (FEA-002): a tree of folders and bookmarks under three
//! fixed roots (the bookmarks bar, other bookmarks, mobile bookmarks),
//! kept in order, with stable ids (an integer id and a random GUID that
//! never changes). `Bookmarks.sqlite` in the profile (every change is one
//! SQLite transaction, so a crash never leaves half a move or import), or
//! in memory for private profiles.
//!
//! Deleting is undoable: [`Bookmarks::remove`] marks the node and its
//! subtree with a deletion stamp that [`Bookmarks::undo_remove`] clears;
//! marked nodes are invisible everywhere and purged when the profile is
//! opened again (undo lasts the session, as in other browsers).
//!
//! Import (Chrome/Edge JSON, Firefox `places.sqlite`, Netscape HTML) and
//! export (Netscape HTML) are in [`import`]; the manager page
//! (`rustomium://bookmarks`) is in [`page`].

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use rustomium_storage::db::{self, DbError, rusqlite};

pub mod import;
pub mod page;

use import::{Imported, Item};

/// The invisible root of the tree (parent of the three roots).
pub const ROOT: i64 = 1;
/// The bookmarks bar.
pub const BAR: i64 = 2;
/// Other bookmarks.
pub const OTHER: i64 = 3;
/// Mobile bookmarks (filled by imports only).
pub const MOBILE: i64 = 4;

/// Most nested folders taken from an import (deeper ones are flattened
/// into their deepest allowed ancestor).
pub const MAX_DEPTH: usize = 32;
/// Longest bookmark URL kept.
pub const MAX_URL: usize = 8192;
/// Longest title kept (characters).
pub const MAX_TITLE: usize = 1024;

const MIGRATIONS: &[db::Migration] = &[
    "
CREATE TABLE bookmarks(
    id INTEGER PRIMARY KEY,
    url TEXT NOT NULL,
    title TEXT NOT NULL,
    folder TEXT NOT NULL DEFAULT '',
    added INTEGER NOT NULL
);
CREATE INDEX bookmarks_by_url ON bookmarks(url);
",
    // The tree; the flat table of version 1 is converted on open
    // (`convert_v1`).
    "
CREATE TABLE nodes(
    id INTEGER PRIMARY KEY,
    guid TEXT NOT NULL UNIQUE,
    parent INTEGER,
    position INTEGER NOT NULL,
    title TEXT NOT NULL,
    url TEXT,
    added INTEGER NOT NULL,
    modified INTEGER NOT NULL,
    deleted INTEGER
);
CREATE INDEX nodes_by_parent ON nodes(parent, position);
CREATE INDEX nodes_by_url ON nodes(url);
INSERT INTO nodes(id, guid, parent, position, title, url, added, modified) VALUES
    (1, 'root________', NULL, 0, '', NULL, 0, 0),
    (2, 'toolbar_____', 1, 0, 'Bookmarks bar', NULL, 0, 0),
    (3, 'other_______', 1, 1, 'Other bookmarks', NULL, 0, 0),
    (4, 'mobile______', 1, 2, 'Mobile bookmarks', NULL, 0, 0);
",
];

/// A bookmark or a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// Id (stable for the profile's life).
    pub id: i64,
    /// GUID (stable; survives moves and renames).
    pub guid: String,
    /// The folder it is in ([`ROOT`] for the three roots).
    pub parent: i64,
    /// Order among its siblings (gaps allowed).
    pub position: i64,
    /// Title (folder name).
    pub title: String,
    /// The URL; `None` for a folder.
    pub url: Option<String>,
    /// When it was added (ms since the epoch).
    pub added: i64,
    /// Last change (ms since the epoch).
    pub modified: i64,
}

impl Node {
    /// Whether it is a folder.
    pub fn is_folder(&self) -> bool {
        self.url.is_none()
    }

    /// Whether it is one of the fixed roots (cannot be moved, renamed or
    /// deleted).
    pub fn is_root(&self) -> bool {
        is_root(self.id)
    }
}

/// Whether `id` is a fixed root.
pub fn is_root(id: i64) -> bool {
    matches!(id, ROOT | BAR | OTHER | MOBILE)
}

/// A node with its children (folders only have children).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeNode {
    /// The node.
    pub node: Node,
    /// Its children in order.
    pub children: Vec<TreeNode>,
}

/// A folder for a folder picker: in tree order, with its depth (the
/// roots are at depth 0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderEntry {
    /// The folder's id.
    pub id: i64,
    /// Its name.
    pub title: String,
    /// Nesting depth.
    pub depth: usize,
}

/// Why a change was refused.
#[derive(Debug)]
pub enum BookmarkError {
    /// The database failed.
    Db(DbError),
    /// No such (visible) node.
    NotFound,
    /// Roots cannot be changed that way, a folder cannot go into itself,
    /// a bookmark is no folder, or the URL is not allowed.
    Invalid(&'static str),
}

impl std::fmt::Display for BookmarkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BookmarkError::Db(e) => write!(f, "{e}"),
            BookmarkError::NotFound => f.write_str("no such bookmark"),
            BookmarkError::Invalid(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for BookmarkError {}

impl From<DbError> for BookmarkError {
    fn from(e: DbError) -> Self {
        BookmarkError::Db(e)
    }
}

impl From<rusqlite::Error> for BookmarkError {
    fn from(e: rusqlite::Error) -> Self {
        BookmarkError::Db(e.into())
    }
}

/// Result of bookmark operations.
pub type Result<T> = std::result::Result<T, BookmarkError>;

/// The bookmarks database.
#[derive(Debug)]
pub struct Bookmarks {
    conn: Connection,
}

const COLUMNS: &str = "id, guid, parent, position, title, url, added, modified";

fn node_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<Node> {
    Ok(Node {
        id: r.get(0)?,
        guid: r.get(1)?,
        parent: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
        position: r.get(3)?,
        title: r.get(4)?,
        url: r.get(5)?,
        added: r.get(6)?,
        modified: r.get(7)?,
    })
}

/// A new random GUID (24 hex digits).
fn new_guid() -> String {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 12];
    let _ = ring::rand::SystemRandom::new().fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether a URL may be bookmarked or imported: http(s), file and ftp
/// only (no `javascript:` bookmarklets, no `data:`), at most [`MAX_URL`]
/// bytes.
pub fn allowed_url(url: &str) -> bool {
    let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
    matches!(scheme.as_str(), "http" | "https" | "file" | "ftp")
        && url.len() <= MAX_URL
        && !url.chars().any(char::is_control)
}

fn clean_title(title: &str) -> String {
    let t: String = title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_TITLE)
        .collect();
    t.trim().to_owned()
}

/// The position for a new child of `parent` at visible index `index`
/// (`None` or past the end: last); shifts the later siblings.
fn slot(conn: &Connection, parent: i64, index: Option<usize>) -> rusqlite::Result<i64> {
    if let Some(i) = index {
        let p: Option<i64> = conn
            .query_row(
                "SELECT position FROM nodes WHERE parent = ?1 AND deleted IS NULL \
                 ORDER BY position, id LIMIT 1 OFFSET ?2",
                params![parent, i as i64],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(p) = p {
            conn.execute(
                "UPDATE nodes SET position = position + 1 WHERE parent = ?1 AND position >= ?2",
                params![parent, p],
            )?;
            return Ok(p);
        }
    }
    conn.query_row(
        "SELECT COALESCE(MAX(position) + 1, 0) FROM nodes WHERE parent = ?1",
        [parent],
        |r| r.get(0),
    )
}

fn insert(
    conn: &Connection,
    parent: i64,
    index: Option<usize>,
    title: &str,
    url: Option<&str>,
    added: i64,
) -> rusqlite::Result<i64> {
    let position = slot(conn, parent, index)?;
    conn.execute(
        "INSERT INTO nodes(guid, parent, position, title, url, added, modified) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        params![new_guid(), parent, position, clean_title(title), url, added],
    )?;
    Ok(conn.last_insert_rowid())
}

fn is_visible_folder(conn: &Connection, id: i64) -> rusqlite::Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM nodes WHERE id = ?1 AND url IS NULL AND deleted IS NULL",
            [id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Adds the imported `items` to folder `parent` (at its end); returns the
/// number of bookmarks added.
fn insert_items(
    conn: &Connection,
    parent: i64,
    items: &[Item],
    depth: usize,
    now: i64,
) -> rusqlite::Result<usize> {
    let mut count = 0;
    for item in items {
        match item {
            Item::Url { title, url, added } => {
                if !allowed_url(url) {
                    continue;
                }
                let title = if title.trim().is_empty() { url } else { title };
                insert(conn, parent, None, title, Some(url), added.unwrap_or(now))?;
                count += 1;
            }
            Item::Folder {
                title,
                added,
                children,
            } => {
                if depth >= MAX_DEPTH {
                    count += insert_items(conn, parent, children, depth, now)?;
                } else {
                    let id = insert(conn, parent, None, title, None, added.unwrap_or(now))?;
                    count += insert_items(conn, id, children, depth + 1, now)?;
                }
            }
        }
    }
    Ok(count)
}

impl Bookmarks {
    /// Opens `<dir>/Bookmarks.sqlite` (`None`: in memory), converts a
    /// version 1 (flat) database and purges what was deleted in the last
    /// session.
    pub fn open(dir: Option<&Path>) -> std::result::Result<Bookmarks, DbError> {
        let path = dir.map(|d| d.join("Bookmarks.sqlite"));
        let b = Bookmarks {
            conn: db::open(path.as_deref(), MIGRATIONS)?,
        };
        b.convert_v1()?;
        b.conn
            .execute("DELETE FROM nodes WHERE deleted IS NOT NULL", [])?;
        Ok(b)
    }

    /// Moves the bookmarks of the flat version 1 table into the tree: the
    /// top level goes to the bookmarks bar, `A/B` folder paths become
    /// nested folders there.
    fn convert_v1(&self) -> std::result::Result<(), DbError> {
        let exists = self
            .conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'bookmarks'",
                [],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !exists {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        let rows: Vec<(String, String, String, i64)> = {
            let mut st =
                tx.prepare("SELECT url, title, folder, added FROM bookmarks ORDER BY folder, id")?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut folders: std::collections::HashMap<String, i64> = Default::default();
        for (url, title, folder, added) in rows {
            let mut parent = BAR;
            let mut path = String::new();
            for part in folder.split('/').filter(|p| !p.trim().is_empty()) {
                if !path.is_empty() {
                    path.push('/');
                }
                path.push_str(part);
                parent = match folders.get(&path) {
                    Some(&id) => id,
                    None => {
                        let id = insert(&tx, parent, None, part, None, added)?;
                        folders.insert(path.clone(), id);
                        id
                    }
                };
            }
            insert(&tx, parent, None, &title, Some(&url), added)?;
        }
        tx.execute_batch("DROP TABLE bookmarks")?;
        tx.commit()?;
        Ok(())
    }

    /// A visible node.
    pub fn get(&self, id: i64) -> Result<Option<Node>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM nodes WHERE id = ?1 AND deleted IS NULL"),
                [id],
                node_of,
            )
            .optional()?)
    }

    /// The visible children of folder `parent`, in order.
    pub fn children(&self, parent: i64) -> Result<Vec<Node>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM nodes WHERE parent = ?1 AND deleted IS NULL ORDER BY position, id"
        ))?;
        let rows = st.query_map([parent], node_of)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Folder `id` with everything in it.
    pub fn tree(&self, id: i64) -> Result<Option<TreeNode>> {
        let Some(node) = self.get(id)? else {
            return Ok(None);
        };
        Ok(Some(self.subtree(node, 0)?))
    }

    fn subtree(&self, node: Node, depth: usize) -> Result<TreeNode> {
        let mut children = Vec::new();
        if node.is_folder() && depth <= MAX_DEPTH + 4 {
            for c in self.children(node.id)? {
                children.push(self.subtree(c, depth + 1)?);
            }
        }
        Ok(TreeNode { node, children })
    }

    /// Every folder in tree order (bar, other, then mobile when it has
    /// something), for folder pickers.
    pub fn folders(&self) -> Result<Vec<FolderEntry>> {
        let mut out = Vec::new();
        for root in [BAR, OTHER, MOBILE] {
            if root == MOBILE && self.children(MOBILE)?.is_empty() {
                continue;
            }
            if let Some(t) = self.tree(root)? {
                fn walk(t: &TreeNode, depth: usize, out: &mut Vec<FolderEntry>) {
                    out.push(FolderEntry {
                        id: t.node.id,
                        title: t.node.title.clone(),
                        depth,
                    });
                    for c in t.children.iter().filter(|c| c.node.is_folder()) {
                        walk(c, depth + 1, out);
                    }
                }
                walk(&t, 0, &mut out);
            }
        }
        Ok(out)
    }

    /// The folders from the root down to `id` (inclusive; without
    /// [`ROOT`]).
    pub fn path(&self, id: i64) -> Result<Vec<Node>> {
        let mut out = Vec::new();
        let mut cur = self.get(id)?;
        while let Some(n) = cur {
            if n.id == ROOT || out.len() > MAX_DEPTH + 8 {
                break;
            }
            let parent = n.parent;
            out.push(n);
            cur = self.get(parent)?;
        }
        out.reverse();
        Ok(out)
    }

    /// Whether `url` is bookmarked.
    pub fn contains(&self, url: &str) -> bool {
        self.find_url(url).ok().flatten().is_some()
    }

    /// The first bookmark of `url`.
    pub fn find_url(&self, url: &str) -> Result<Option<Node>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM nodes WHERE url = ?1 AND deleted IS NULL ORDER BY id LIMIT 1"
                ),
                [url],
                node_of,
            )
            .optional()?)
    }

    /// Adds a bookmark to folder `parent` at `index` (`None`: last).
    pub fn add_url(
        &self,
        parent: i64,
        index: Option<usize>,
        title: &str,
        url: &str,
        now: i64,
    ) -> Result<i64> {
        if !allowed_url(url) {
            return Err(BookmarkError::Invalid("this address cannot be bookmarked"));
        }
        if parent == ROOT || !is_visible_folder(&self.conn, parent)? {
            return Err(BookmarkError::Invalid("not a folder"));
        }
        let title = if title.trim().is_empty() { url } else { title };
        let tx = self.conn.unchecked_transaction()?;
        let id = insert(&tx, parent, index, title, Some(url), now)?;
        tx.commit()?;
        Ok(id)
    }

    /// Adds a folder to `parent` at `index` (`None`: last).
    pub fn add_folder(
        &self,
        parent: i64,
        index: Option<usize>,
        title: &str,
        now: i64,
    ) -> Result<i64> {
        if parent == ROOT || !is_visible_folder(&self.conn, parent)? {
            return Err(BookmarkError::Invalid("not a folder"));
        }
        let title = if title.trim().is_empty() {
            "New folder"
        } else {
            title
        };
        let tx = self.conn.unchecked_transaction()?;
        let id = insert(&tx, parent, index, title, None, now)?;
        tx.commit()?;
        Ok(id)
    }

    /// The star button: the bookmark of `url`, adding one to folder
    /// `folder` (when it exists, else the bookmarks bar) if there is none.
    /// Returns the id and whether it was added now.
    pub fn bookmark_page(
        &self,
        url: &str,
        title: &str,
        folder: i64,
        now: i64,
    ) -> Result<(i64, bool)> {
        if let Some(n) = self.find_url(url)? {
            return Ok((n.id, false));
        }
        let folder = if folder != ROOT && is_visible_folder(&self.conn, folder)? {
            folder
        } else {
            BAR
        };
        Ok((self.add_url(folder, None, title, url, now)?, true))
    }

    /// Renames a node and, for a bookmark, changes its URL (`None`: keep).
    pub fn update(&self, id: i64, title: &str, url: Option<&str>, now: i64) -> Result<()> {
        let node = self.get(id)?.ok_or(BookmarkError::NotFound)?;
        if node.is_root() {
            return Err(BookmarkError::Invalid("the top folders cannot be renamed"));
        }
        let url = match (url.map(str::trim).filter(|u| !u.is_empty()), &node.url) {
            (Some(u), Some(_)) if allowed_url(u) => Some(u.to_owned()),
            (Some(_), Some(_)) => {
                return Err(BookmarkError::Invalid("this address cannot be bookmarked"));
            }
            (_, old) => old.clone(),
        };
        let title = match (title.trim().is_empty(), &url) {
            (true, Some(u)) => u.clone(),
            (true, None) => node.title.clone(),
            (false, _) => clean_title(title),
        };
        self.conn.execute(
            "UPDATE nodes SET title = ?2, url = ?3, modified = ?4 WHERE id = ?1",
            params![id, title, url, now],
        )?;
        Ok(())
    }

    /// Moves node `id` into folder `parent` at `index` (counted among the
    /// folder's children without the moved node; `None`: last).
    pub fn move_to(&self, id: i64, parent: i64, index: Option<usize>, now: i64) -> Result<()> {
        let node = self.get(id)?.ok_or(BookmarkError::NotFound)?;
        if node.is_root() {
            return Err(BookmarkError::Invalid("the top folders cannot be moved"));
        }
        if parent == ROOT || !is_visible_folder(&self.conn, parent)? {
            return Err(BookmarkError::Invalid("not a folder"));
        }
        if self.path(parent)?.iter().any(|n| n.id == id) {
            return Err(BookmarkError::Invalid("a folder cannot go into itself"));
        }
        let tx = self.conn.unchecked_transaction()?;
        // Detach it so that the index counts the other children only.
        tx.execute("UPDATE nodes SET parent = NULL WHERE id = ?1", [id])?;
        let position = slot(&tx, parent, index)?;
        tx.execute(
            "UPDATE nodes SET parent = ?2, position = ?3, modified = ?4 WHERE id = ?1",
            params![id, parent, position, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Moves node `id` one place up (`-1`) or down (`1`) among its
    /// siblings.
    pub fn shift(&self, id: i64, delta: i32, now: i64) -> Result<()> {
        let node = self.get(id)?.ok_or(BookmarkError::NotFound)?;
        let siblings = self.children(node.parent)?;
        let Some(i) = siblings.iter().position(|n| n.id == id) else {
            return Err(BookmarkError::NotFound);
        };
        let target = i as i64 + i64::from(delta);
        if target < 0 || target >= siblings.len() as i64 {
            return Ok(());
        }
        self.move_to(id, node.parent, Some(target as usize), now)
    }

    /// Deletes node `id` and everything in it, undoably; returns the
    /// deletion stamp for [`Bookmarks::undo_remove`].
    pub fn remove(&self, id: i64, now: i64) -> Result<i64> {
        let node = self.get(id)?.ok_or(BookmarkError::NotFound)?;
        if node.is_root() {
            return Err(BookmarkError::Invalid("the top folders cannot be deleted"));
        }
        let tx = self.conn.unchecked_transaction()?;
        let last: i64 = tx.query_row("SELECT COALESCE(MAX(deleted), 0) FROM nodes", [], |r| {
            r.get(0)
        })?;
        let stamp = now.max(last + 1);
        tx.execute(
            "WITH RECURSIVE sub(id) AS (SELECT ?1 UNION ALL \
               SELECT n.id FROM nodes n JOIN sub ON n.parent = sub.id WHERE n.deleted IS NULL) \
             UPDATE nodes SET deleted = ?2 WHERE id IN sub AND deleted IS NULL",
            params![id, stamp],
        )?;
        tx.commit()?;
        Ok(stamp)
    }

    /// Restores what [`Bookmarks::remove`] deleted with `stamp`; returns
    /// the number of nodes restored. A node whose folder was deleted since
    /// comes back in other bookmarks.
    pub fn undo_remove(&self, stamp: i64) -> Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        // The tops of the deleted subtree whose folder is gone now.
        let orphans: Vec<i64> = {
            let mut st = tx.prepare(
                "SELECT n.id FROM nodes n LEFT JOIN nodes p ON p.id = n.parent \
                 WHERE n.deleted = ?1 AND (p.id IS NULL OR (p.deleted IS NOT NULL AND p.deleted != ?1))",
            )?;
            st.query_map([stamp], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let n = tx.execute(
            "UPDATE nodes SET deleted = NULL WHERE deleted = ?1",
            [stamp],
        )?;
        for id in orphans {
            let position = slot(&tx, OTHER, None)?;
            tx.execute(
                "UPDATE nodes SET parent = ?2, position = ?3 WHERE id = ?1",
                params![id, OTHER, position],
            )?;
        }
        tx.commit()?;
        Ok(n)
    }

    /// Deletes every bookmark of `url` (undoably; the stamps).
    pub fn remove_url(&self, url: &str, now: i64) -> Result<Vec<i64>> {
        let mut stamps = Vec::new();
        while let Some(n) = self.find_url(url)? {
            stamps.push(self.remove(n.id, now)?);
        }
        Ok(stamps)
    }

    /// Bookmarks and folders whose title or URL contains `query` (case
    /// insensitive), at most `limit`.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Node>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let pattern = format!(
            "%{}%",
            q.replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        let mut st = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM nodes WHERE deleted IS NULL AND parent != {ROOT} AND id != {ROOT} \
             AND (title LIKE ?1 ESCAPE '\\' OR url LIKE ?1 ESCAPE '\\') ORDER BY title, id LIMIT ?2"
        ))?;
        let rows = st.query_map(params![pattern, limit as i64], node_of)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Bookmarks for the address bar: every word of `input` is in the
    /// title or URL; pages whose address starts with the input first, then
    /// title word starts, then the rest.
    pub fn suggest(&self, input: &str, limit: usize) -> Result<Vec<Node>> {
        let input = input.trim().to_lowercase();
        let words: Vec<&str> = input.split_whitespace().collect();
        let Some(first) = words.first() else {
            return Ok(Vec::new());
        };
        let mut candidates: Vec<Node> = self
            .search(first, 500)?
            .into_iter()
            .filter(|n| !n.is_folder())
            .filter(|n| {
                let hay = format!(
                    "{} {}",
                    n.title.to_lowercase(),
                    n.url.as_deref().unwrap_or("").to_lowercase()
                );
                words.iter().all(|w| hay.contains(w))
            })
            .collect();
        let score = |n: &Node| {
            let url = n.url.as_deref().unwrap_or("").to_lowercase();
            let shown = crate::history::display_url(&url).to_owned();
            if shown.starts_with(&input) || url.starts_with(&input) {
                0
            } else if n
                .title
                .to_lowercase()
                .split_whitespace()
                .any(|w| w.starts_with(*first))
            {
                1
            } else {
                2
            }
        };
        candidates.sort_by_key(|n| (score(n), n.title.to_lowercase(), n.id));
        let mut seen = std::collections::HashSet::new();
        candidates.retain(|n| seen.insert(n.url.clone()));
        candidates.truncate(limit);
        Ok(candidates)
    }

    /// The number of visible bookmarks (not folders).
    pub fn count(&self) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM nodes WHERE url IS NOT NULL AND deleted IS NULL",
            [],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// Adds imported bookmarks from `source` ("Chrome", "Firefox", "a
    /// file", …) in one transaction; returns the number of bookmarks
    /// added. An empty bookmarks bar takes the imported bar; everything
    /// else goes into a new "Imported from …" folder in other bookmarks
    /// (with the bar as a "Bookmarks bar" folder in it when ours already
    /// has bookmarks).
    pub fn import(&self, imported: &Imported, source: &str, now: i64) -> Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        let bar_empty: bool = tx
            .query_row(
                "SELECT 1 FROM nodes WHERE parent = ?1 AND deleted IS NULL LIMIT 1",
                [BAR],
                |_| Ok(()),
            )
            .optional()?
            .is_none();
        let mut count = 0;
        let mut rest: Vec<Item> = Vec::new();
        if bar_empty {
            count += insert_items(&tx, BAR, &imported.bar, 0, now)?;
        } else if !imported.bar.is_empty() {
            rest.push(Item::Folder {
                title: "Bookmarks bar".into(),
                added: None,
                children: imported.bar.clone(),
            });
        }
        rest.extend(imported.other.iter().cloned());
        if !imported.mobile.is_empty() {
            rest.push(Item::Folder {
                title: "Mobile bookmarks".into(),
                added: None,
                children: imported.mobile.clone(),
            });
        }
        if !rest.is_empty() {
            let folder = insert(
                &tx,
                OTHER,
                None,
                &format!("Imported from {source}"),
                None,
                now,
            )?;
            let n = insert_items(&tx, folder, &rest, 1, now)?;
            if n == 0 {
                tx.execute("DELETE FROM nodes WHERE parent = ?1", [folder])?;
                tx.execute("DELETE FROM nodes WHERE id = ?1", [folder])?;
            }
            count += n;
        }
        tx.commit()?;
        Ok(count)
    }

    /// Exports everything in the Netscape bookmark file format (what every
    /// browser imports).
    pub fn export_netscape(&self) -> Result<String> {
        let tree = |id| {
            self.tree(id)
                .map(|t| t.map(|t| t.children).unwrap_or_default())
        };
        Ok(import::export_netscape(
            &tree(BAR)?,
            &tree(OTHER)?,
            &tree(MOBILE)?,
        ))
    }

    /// Imports a Netscape bookmark file (see [`Bookmarks::import`]).
    pub fn import_netscape(&self, html: &str, now: i64) -> Result<usize> {
        self.import(&import::parse_netscape(html), "a file", now)
    }
}

#[cfg(test)]
mod tests;
