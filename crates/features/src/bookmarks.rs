//! Bookmarks (FEA-002, basics): a flat list with folders by name, the
//! omnibox star toggles a bookmark, Netscape HTML import/export.
//! `Bookmarks.sqlite`, or in memory for private profiles.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use rustomium_storage::db::{self, DbError, rusqlite};

const MIGRATIONS: &[db::Migration] = &["
CREATE TABLE bookmarks(
    id INTEGER PRIMARY KEY,
    url TEXT NOT NULL,
    title TEXT NOT NULL,
    folder TEXT NOT NULL DEFAULT '',
    added INTEGER NOT NULL
);
CREATE INDEX bookmarks_by_url ON bookmarks(url);
"];

/// A bookmark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bookmark {
    /// Id.
    pub id: i64,
    /// URL.
    pub url: String,
    /// Title.
    pub title: String,
    /// Folder path (`""` for the top level, `/`-separated).
    pub folder: String,
    /// When it was added (ms since the epoch).
    pub added: i64,
}

/// The bookmarks database.
#[derive(Debug)]
pub struct Bookmarks {
    conn: Connection,
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let i = lower.find(&format!("{name}=\""))? + name.len() + 2;
    let end = tag[i..].find('"')? + i;
    Some(unescape(&tag[i..end]))
}

impl Bookmarks {
    /// Opens `<dir>/Bookmarks.sqlite` (`None`: in memory).
    pub fn open(dir: Option<&Path>) -> Result<Bookmarks, DbError> {
        let path = dir.map(|d| d.join("Bookmarks.sqlite"));
        Ok(Bookmarks {
            conn: db::open(path.as_deref(), MIGRATIONS)?,
        })
    }

    /// Whether `url` is bookmarked.
    pub fn contains(&self, url: &str) -> bool {
        self.conn
            .query_row("SELECT 1 FROM bookmarks WHERE url = ?1", [url], |_| Ok(()))
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    /// Adds a bookmark.
    pub fn add(&self, url: &str, title: &str, folder: &str, added: i64) -> Result<(), DbError> {
        self.conn.execute(
            "INSERT INTO bookmarks(url, title, folder, added) VALUES (?1, ?2, ?3, ?4)",
            params![url, title, folder, added],
        )?;
        Ok(())
    }

    /// Removes every bookmark of `url`.
    pub fn remove_url(&self, url: &str) -> Result<(), DbError> {
        self.conn
            .execute("DELETE FROM bookmarks WHERE url = ?1", [url])?;
        Ok(())
    }

    /// Removes a bookmark by id.
    pub fn remove(&self, id: i64) -> Result<(), DbError> {
        self.conn
            .execute("DELETE FROM bookmarks WHERE id = ?1", [id])?;
        Ok(())
    }

    /// The star button: bookmarks `url` or removes its bookmark; returns
    /// whether it is bookmarked now.
    pub fn toggle(&self, url: &str, title: &str, now: i64) -> Result<bool, DbError> {
        if self.contains(url) {
            self.remove_url(url)?;
            Ok(false)
        } else {
            let title = if title.is_empty() { url } else { title };
            self.add(url, title, "", now)?;
            Ok(true)
        }
    }

    /// All bookmarks, by folder then insertion.
    pub fn list(&self) -> Result<Vec<Bookmark>, DbError> {
        let mut st = self
            .conn
            .prepare("SELECT id, url, title, folder, added FROM bookmarks ORDER BY folder, id")?;
        let rows = st.query_map([], |r| {
            Ok(Bookmark {
                id: r.get(0)?,
                url: r.get(1)?,
                title: r.get(2)?,
                folder: r.get(3)?,
                added: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Exports in the Netscape bookmark file format (what browsers import).
    pub fn export_netscape(&self) -> Result<String, DbError> {
        let mut out = String::from(
            "<!DOCTYPE NETSCAPE-Bookmark-file-1>\n<META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">\n<TITLE>Bookmarks</TITLE>\n<H1>Bookmarks</H1>\n<DL><p>\n",
        );
        let list = self.list()?;
        let mut current: Option<String> = None;
        for b in &list {
            if current.as_deref() != Some(b.folder.as_str()) {
                if current.as_deref().is_some_and(|f| !f.is_empty()) {
                    out.push_str("    </DL><p>\n");
                }
                if !b.folder.is_empty() {
                    out.push_str(&format!(
                        "    <DT><H3>{}</H3>\n    <DL><p>\n",
                        escape(&b.folder)
                    ));
                }
                current = Some(b.folder.clone());
            }
            let indent = if b.folder.is_empty() {
                "    "
            } else {
                "        "
            };
            out.push_str(&format!(
                "{indent}<DT><A HREF=\"{}\" ADD_DATE=\"{}\">{}</A>\n",
                escape(&b.url),
                b.added / 1000,
                escape(&b.title)
            ));
        }
        if current.as_deref().is_some_and(|f| !f.is_empty()) {
            out.push_str("    </DL><p>\n");
        }
        out.push_str("</DL><p>\n");
        Ok(out)
    }

    /// Imports a Netscape bookmark file; returns the number of bookmarks
    /// added. Only http(s)/file/ftp links are taken; folders keep their
    /// names (nested ones as `A/B`).
    pub fn import_netscape(&self, html: &str, now: i64) -> Result<usize, DbError> {
        let mut folders: Vec<String> = Vec::new();
        let mut pending_folder: Option<String> = None;
        let mut count = 0;
        let tx = self.conn.unchecked_transaction()?;
        let mut rest = html;
        while let Some(i) = rest.find('<') {
            rest = &rest[i..];
            let end = rest.find('>').unwrap_or(rest.len());
            let tag = &rest[..end.min(rest.len())];
            let upper = tag.to_ascii_uppercase();
            if upper.starts_with("<H3") {
                let text_end = rest.to_ascii_uppercase().find("</H3>").unwrap_or(end);
                pending_folder = Some(unescape(rest.get(end + 1..text_end).unwrap_or("").trim()));
            } else if upper.starts_with("<DL") {
                if let Some(f) = pending_folder.take() {
                    folders.push(f);
                } else {
                    folders.push(String::new());
                }
            } else if upper.starts_with("</DL") {
                folders.pop();
            } else if upper.starts_with("<A ") {
                let text_end = rest.to_ascii_uppercase().find("</A>").unwrap_or(end);
                let title = unescape(rest.get(end + 1..text_end).unwrap_or("").trim());
                if let Some(href) = attr(tag, "href") {
                    let scheme = href.split(':').next().unwrap_or("").to_ascii_lowercase();
                    if matches!(scheme.as_str(), "http" | "https" | "file" | "ftp")
                        && href.len() <= 8192
                    {
                        let added = attr(tag, "add_date")
                            .and_then(|d| d.parse::<i64>().ok())
                            .map_or(now, |s| s.saturating_mul(1000));
                        let folder = folders
                            .iter()
                            .filter(|f| !f.is_empty())
                            .cloned()
                            .collect::<Vec<_>>()
                            .join("/");
                        tx.execute(
                            "INSERT INTO bookmarks(url, title, folder, added) VALUES (?1, ?2, ?3, ?4)",
                            params![href, if title.is_empty() { &href } else { &title }, folder, added],
                        )?;
                        count += 1;
                    }
                }
            }
            rest = &rest[end.min(rest.len())..];
            if rest.starts_with('>') {
                rest = &rest[1..];
            }
        }
        tx.commit()?;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_and_netscape_round_trip() {
        let b = Bookmarks::open(None).unwrap();
        assert!(b.toggle("https://a.example/", "A & B", 1000).unwrap());
        assert!(b.contains("https://a.example/"));
        assert!(!b.toggle("https://a.example/", "A & B", 1000).unwrap());
        b.add("https://a.example/", "A & B", "", 2000).unwrap();
        b.add("https://c.example/?x=1&y=2", "C", "Work/Docs", 3000)
            .unwrap();
        let html = b.export_netscape().unwrap();
        assert!(html.contains("<H3>Work/Docs</H3>"));
        assert!(html.contains("A &amp; B"));
        let other = Bookmarks::open(None).unwrap();
        assert_eq!(other.import_netscape(&html, 0).unwrap(), 2);
        let list = other.list().unwrap();
        assert!(list.iter().any(|x| x.title == "A & B" && x.added == 2000));
        assert!(
            list.iter()
                .any(|x| x.url == "https://c.example/?x=1&y=2" && x.folder == "Work/Docs")
        );
    }

    #[test]
    fn import_skips_scripts_and_garbage() {
        let b = Bookmarks::open(None).unwrap();
        let n = b
            .import_netscape(
                "<DL><p><DT><A HREF=\"javascript:alert(1)\">x</A><DT><A HREF=\"https://ok.example/\">ok</A><<<>><A",
                0,
            )
            .unwrap();
        assert_eq!(n, 1);
    }
}
