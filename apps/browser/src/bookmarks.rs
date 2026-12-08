//! Bookmarks in the browser: the manager page's actions
//! (`rustomium://bookmarks/<action>`), and the shell's views of the
//! bookmarks (the bar, the star's dialog). The model is
//! `rustomium_features::bookmarks`; the window glue is
//! `window/bookmarks.rs`.

use rustomium_features::bookmarks::import::{self, BrowserDirs};
use rustomium_features::bookmarks::page::{self, ManagerView, folder_url};
use rustomium_features::bookmarks::{BAR, Bookmarks, TreeNode, allowed_url};
use rustomium_features::pages;
use rustomium_ui::{BookmarkEditorView, BookmarkFolder, BookmarkItem};

use crate::profile::{Internal, now};

/// Where other browsers are looked for (nowhere in unit tests: they never
/// look at this computer's real browser profiles).
fn browser_dirs() -> BrowserDirs {
    if cfg!(test) {
        BrowserDirs::default()
    } else {
        BrowserDirs::from_env()
    }
}

fn id_param(url: &str, name: &str) -> Option<i64> {
    pages::query_param(url, name).and_then(|v| v.trim().parse().ok())
}

fn redirect(folder: i64, message: &str) -> Internal {
    Internal::Redirect(folder_url(folder, Some(message)))
}

/// Imports from another browser or a file; the message to show.
fn import(b: &Bookmarks, url: &str) -> String {
    let (imported, label) = if let Some(i) = id_param(url, "source") {
        let sources = import::find_sources(&browser_dirs());
        let Some(source) = usize::try_from(i).ok().and_then(|i| sources.get(i)) else {
            return "That browser was not found".into();
        };
        (source.read(), source.label())
    } else {
        let file = pages::query_param(url, "file").unwrap_or_default();
        let file = file.trim();
        if file.is_empty() {
            return "Enter the path of a bookmarks file".into();
        }
        (
            import::read_file(std::path::Path::new(file)),
            "a file".to_owned(),
        )
    };
    match imported {
        Ok(i) => match b.import(&i, &label, now()) {
            Ok(n) => format!("Imported {n} bookmarks from {label}"),
            Err(e) => format!("Cannot import: {e}"),
        },
        Err(e) => format!("Cannot import from {label}: {e}"),
    }
}

/// `rustomium://bookmarks/<path>` (the bookmarks are locked by the
/// caller; changes are announced by it).
pub(crate) fn manager(b: &Bookmarks, path: &str, url: &str, msg: Option<&str>) -> Internal {
    let folder = id_param(url, "folder")
        .filter(|&f| {
            b.get(f)
                .ok()
                .flatten()
                .is_some_and(|n| n.is_folder() && n.id != 1)
        })
        .unwrap_or(BAR);
    match path {
        "remove" => {
            let Some(node) = id_param(url, "id").and_then(|id| b.get(id).ok().flatten()) else {
                return redirect(folder, "No such bookmark");
            };
            match b.remove(node.id, now()) {
                Ok(stamp) => Internal::Redirect(format!(
                    "{}&undo={stamp}",
                    folder_url(folder, Some(&format!("Deleted “{}”", node.title)))
                )),
                Err(e) => redirect(folder, &e.to_string()),
            }
        }
        "undo" => {
            let n = id_param(url, "stamp")
                .and_then(|s| b.undo_remove(s).ok())
                .unwrap_or(0);
            redirect(
                folder,
                if n > 0 {
                    "Restored"
                } else {
                    "Nothing to restore"
                },
            )
        }
        "move" => {
            if let Some(id) = id_param(url, "id") {
                let delta = match pages::query_param(url, "dir").as_deref() {
                    Some("up") => -1,
                    _ => 1,
                };
                let _ = b.shift(id, delta, now());
            }
            Internal::Redirect(folder_url(folder, None))
        }
        "edit" => match id_param(url, "id").and_then(|id| b.get(id).ok().flatten()) {
            Some(node) if !node.is_root() => {
                Internal::Html(page::edit_page(&node, &b.folders().unwrap_or_default()))
            }
            _ => redirect(folder, "No such bookmark"),
        },
        "update" => {
            let Some(node) = id_param(url, "id").and_then(|id| b.get(id).ok().flatten()) else {
                return redirect(folder, "No such bookmark");
            };
            let title = pages::query_param(url, "title").unwrap_or_default();
            let address = pages::query_param(url, "url");
            let target = id_param(url, "folder").unwrap_or(node.parent);
            let result = b
                .update(node.id, &title, address.as_deref(), now())
                .and_then(|()| {
                    if target == node.parent {
                        Ok(())
                    } else {
                        b.move_to(node.id, target, None, now())
                    }
                });
            match result {
                Ok(()) => redirect(target, "Saved"),
                Err(e) => redirect(node.parent, &format!("Cannot save: {e}")),
            }
        }
        "newfolder" => {
            let parent = id_param(url, "parent").unwrap_or(BAR);
            let title = pages::query_param(url, "title").unwrap_or_default();
            match b.add_folder(parent, None, &title, now()) {
                Ok(_) => redirect(parent, "Folder added"),
                Err(e) => redirect(folder, &format!("Cannot add the folder: {e}")),
            }
        }
        "add" => {
            let parent = id_param(url, "parent").unwrap_or(BAR);
            let title = pages::query_param(url, "title").unwrap_or_default();
            let address = pages::query_param(url, "url").unwrap_or_default();
            let address = address.trim();
            // A scheme is letters before a colon not followed by a port.
            let has_scheme = address.split_once(':').is_some_and(|(scheme, rest)| {
                !scheme.is_empty()
                    && scheme
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
                    && !scheme.contains('.')
                    && !rest.starts_with(|c: char| c.is_ascii_digit())
            });
            let address = if has_scheme {
                address.to_owned()
            } else {
                format!("https://{address}")
            };
            if address == "https://" || !allowed_url(&address) {
                return redirect(parent, "Enter an http, https, ftp or file address");
            }
            match b.add_url(parent, None, &title, &address, now()) {
                Ok(_) => redirect(parent, "Bookmark added"),
                Err(e) => redirect(parent, &format!("Cannot add the bookmark: {e}")),
            }
        }
        "import" => redirect(folder, &import(b, url)),
        "export" => {
            let file = pages::query_param(url, "file").unwrap_or_default();
            let message = if file.trim().is_empty() {
                "Enter the path of the file to write".to_owned()
            } else {
                match b.export_netscape() {
                    Ok(html) => match std::fs::write(file.trim(), html) {
                        Ok(()) => format!("Exported to {}", file.trim()),
                        Err(e) => format!("Cannot write the file: {e}"),
                    },
                    Err(e) => format!("Cannot export: {e}"),
                }
            };
            redirect(folder, &message)
        }
        _ => {
            let query = pages::query_param(url, "q").filter(|q| !q.trim().is_empty());
            let folders = b.folders().unwrap_or_default();
            let path = b.path(folder).unwrap_or_default();
            let items = match &query {
                Some(q) => b.search(q, 500).unwrap_or_default(),
                None => b.children(folder).unwrap_or_default(),
            };
            let sources: Vec<String> = import::find_sources(&browser_dirs())
                .iter()
                .map(|s| s.label())
                .collect();
            Internal::Html(page::manager_page(&ManagerView {
                folders: &folders,
                path: &path,
                items: &items,
                query: query.as_deref(),
                message: msg,
                undo: id_param(url, "undo"),
                sources: &sources,
            }))
        }
    }
}

fn item(t: &TreeNode) -> BookmarkItem {
    BookmarkItem {
        id: t.node.id,
        title: t.node.title.clone(),
        url: t.node.url.clone(),
        children: t.children.iter().map(item).collect(),
    }
}

/// The bookmarks bar's contents.
pub(crate) fn bar_items(b: &Bookmarks) -> Vec<BookmarkItem> {
    b.tree(BAR)
        .ok()
        .flatten()
        .map(|t| t.children.iter().map(item).collect())
        .unwrap_or_default()
}

/// The star's dialog for bookmark `id`.
pub(crate) fn editor_view(b: &Bookmarks, id: i64, added: bool) -> Option<BookmarkEditorView> {
    let node = b.get(id).ok().flatten()?;
    let folders = b
        .folders()
        .unwrap_or_default()
        .into_iter()
        .map(|f| BookmarkFolder {
            id: f.id,
            title: f.title,
            depth: f.depth,
        })
        .collect();
    Some(BookmarkEditorView {
        id,
        title: node.title,
        folder: node.parent,
        folders,
        added,
    })
}

#[cfg(test)]
mod tests {
    use rustomium_features::pages::encode_component;

    use super::*;

    fn redirect_of(i: Internal) -> String {
        match i {
            Internal::Redirect(u) => u,
            Internal::Html(h) => panic!("expected a redirect, got {h}"),
            Internal::Update(u) => panic!("expected a redirect, got {u:?}"),
        }
    }

    #[test]
    fn manager_actions() {
        let b = Bookmarks::open(None).unwrap();
        let u = redirect_of(manager(
            &b,
            "add",
            "rustomium://bookmarks/add?parent=2&title=Ex&url=example.com",
            None,
        ));
        assert!(u.contains("Bookmark%20added"), "{u}");
        let id = b.find_url("https://example.com").unwrap().unwrap().id;
        let u = redirect_of(manager(
            &b,
            "add",
            "rustomium://bookmarks/add?parent=2&title=J&url=javascript%3Aalert(1)",
            None,
        ));
        assert!(u.contains("Enter"), "{u}");
        // New folder, then move the bookmark there through the edit form.
        redirect_of(manager(
            &b,
            "newfolder",
            "rustomium://bookmarks/newfolder?parent=3&title=Work",
            None,
        ));
        let work = b.children(3).unwrap()[0].id;
        redirect_of(manager(
            &b,
            "update",
            &format!(
                "rustomium://bookmarks/update?id={id}&title=Renamed&url=https%3A%2F%2Fexample.org%2F&folder={work}"
            ),
            None,
        ));
        let n = b.get(id).unwrap().unwrap();
        assert_eq!(
            (n.title.as_str(), n.url.as_deref(), n.parent),
            ("Renamed", Some("https://example.org/"), work)
        );
        // Delete and undo.
        let u = redirect_of(manager(
            &b,
            "remove",
            &format!("rustomium://bookmarks/remove?id={id}&folder={work}"),
            None,
        ));
        assert!(b.get(id).unwrap().is_none());
        let stamp = pages::query_param(&u, "undo").unwrap();
        redirect_of(manager(
            &b,
            "undo",
            &format!("rustomium://bookmarks/undo?stamp={stamp}&folder={work}"),
            None,
        ));
        assert!(b.get(id).unwrap().is_some());
        // The page lists it.
        let Internal::Html(html) = manager(
            &b,
            "",
            &format!("rustomium://bookmarks/?folder={work}"),
            None,
        ) else {
            panic!("page");
        };
        assert!(html.contains("Renamed"));
        // Roots cannot be edited.
        let u = redirect_of(manager(&b, "edit", "rustomium://bookmarks/edit?id=2", None));
        assert!(u.contains("No%20such"), "{u}");
    }

    #[test]
    fn import_and_export_files() {
        let dir = std::env::temp_dir().join(format!(
            "rustomium-bm-browser-{}-{}",
            std::process::id(),
            now()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let b = Bookmarks::open(None).unwrap();
        b.add_url(BAR, None, "A", "https://a.example/", 1000)
            .unwrap();
        let file = dir.join("out.html");
        let enc = encode_component(&file.display().to_string());
        let u = redirect_of(manager(
            &b,
            "export",
            &format!("rustomium://bookmarks/export?file={enc}"),
            None,
        ));
        assert!(u.contains("Exported"), "{u}");
        let other = Bookmarks::open(None).unwrap();
        let u = redirect_of(manager(
            &other,
            "import",
            &format!("rustomium://bookmarks/import?file={enc}"),
            None,
        ));
        assert!(u.contains("Imported%201%20bookmarks"), "{u}");
        assert!(other.contains("https://a.example/"));
        let u = redirect_of(manager(
            &other,
            "import",
            "rustomium://bookmarks/import?source=999",
            None,
        ));
        assert!(u.contains("not%20found"), "{u}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_views() {
        let b = Bookmarks::open(None).unwrap();
        let f = b.add_folder(BAR, None, "F", 1).unwrap();
        let x = b.add_url(f, None, "X", "https://x.example/", 1).unwrap();
        let items = bar_items(&b);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].url, None);
        assert_eq!(items[0].children[0].id, x);
        let v = editor_view(&b, x, true).unwrap();
        assert_eq!((v.folder, v.added, v.title.as_str()), (f, true, "X"));
        assert_eq!(
            v.folders.iter().map(|f| f.depth).collect::<Vec<_>>(),
            [0, 1, 0]
        );
    }
}
