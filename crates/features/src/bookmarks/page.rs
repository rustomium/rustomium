//! The bookmark manager, `rustomium://bookmarks`: the folder tree, the
//! open folder's contents (rename and move through the edit page, up and
//! down, delete with undo, new folder, add a bookmark), search, import
//! from other browsers or a file, and export.
//!
//! Like the other internal pages it acts through links and GET forms to
//! `rustomium://bookmarks/<action>` that the browser carries out
//! (`apps/browser/src/profile.rs`).

use super::{FolderEntry, Node};
use crate::pages::{encode_component, escape, note_html, page_html};

/// Extra style of the manager.
const STYLE: &str = "<style>\
.bm { display: flex; gap: 24px; align-items: flex-start; }\
.bm nav.tree { width: 210px; flex: none; font-size: 14px; }\
.bm nav.tree a { display: block; padding: 4px 6px; margin: 0; border-radius: 4px; text-decoration: none; color: inherit; }\
.bm nav.tree a.open { background: rgba(66,133,244,0.18); font-weight: 600; }\
.bm section { flex: 1; min-width: 0; }\
.kind { font-size: 11px; color: #5f6368; border: 1px solid rgba(127,127,127,0.5); border-radius: 3px; padding: 0 4px; margin-right: 6px; }\
.path { font-size: 13px; margin: 0 0 8px; }\
</style>";

/// What the manager shows.
#[derive(Debug, Default)]
pub struct ManagerView<'a> {
    /// Every folder (the tree on the left).
    pub folders: &'a [FolderEntry],
    /// The open folder and the folders down to it.
    pub path: &'a [Node],
    /// The open folder's contents (or the search results).
    pub items: &'a [Node],
    /// The search text (`Some`: the items are search results).
    pub query: Option<&'a str>,
    /// The message at the top.
    pub message: Option<&'a str>,
    /// A deletion that can be undone (its stamp).
    pub undo: Option<i64>,
    /// Labels of the other browsers that can be imported from.
    pub sources: &'a [String],
}

fn folder_options(folders: &[FolderEntry], selected: i64, skip: Option<i64>) -> String {
    let mut out = String::new();
    let mut skip_depth: Option<usize> = None;
    for f in folders {
        // A folder cannot go into itself or its subfolders.
        if let Some(d) = skip_depth {
            if f.depth > d {
                continue;
            }
            skip_depth = None;
        }
        if Some(f.id) == skip {
            skip_depth = Some(f.depth);
            continue;
        }
        out.push_str(&format!(
            "<option value={}{}>{}{}</option>",
            f.id,
            if f.id == selected { " selected" } else { "" },
            "\u{a0}\u{a0}\u{a0}".repeat(f.depth),
            escape(&f.title)
        ));
    }
    out
}

/// `rustomium://bookmarks`.
pub fn manager_page(v: &ManagerView<'_>) -> String {
    let open = v.path.last().map_or(super::BAR, |n| n.id);
    let mut body = String::from(STYLE);
    body.push_str(&note_html(v.message));
    if let Some(stamp) = v.undo {
        body.push_str(&format!(
            "<p class=note id=undo><a href=\"rustomium://bookmarks/undo?stamp={stamp}&folder={open}\">Undo delete</a></p>"
        ));
    }
    body.push_str(&format!(
        "<form action=\"rustomium://bookmarks/\" method=get><input type=search name=q value=\"{}\" placeholder=\"Search bookmarks\"> <button>Search</button></form>",
        escape(v.query.unwrap_or(""))
    ));
    body.push_str("<div class=bm><nav class=tree id=tree>");
    for f in v.folders {
        body.push_str(&format!(
            "<a href=\"rustomium://bookmarks/?folder={}\"{} style=\"padding-left: {}px\">{}</a>",
            f.id,
            if f.id == open && v.query.is_none() {
                " class=open"
            } else {
                ""
            },
            6 + 14 * f.depth,
            escape(&f.title)
        ));
    }
    body.push_str("</nav><section>");
    match v.query {
        Some(q) => body.push_str(&format!(
            "<p class=path>Search results for “{}” · <a href=\"rustomium://bookmarks/?folder={open}\">back</a></p>",
            escape(q)
        )),
        None => {
            let names: Vec<String> = v.path.iter().map(|n| escape(&n.title)).collect();
            body.push_str(&format!("<p class=path id=path>{}</p>", names.join(" › ")));
        }
    }
    if v.items.is_empty() {
        body.push_str(if v.query.is_some() {
            "<p class=muted id=empty>No bookmarks found.</p>"
        } else {
            "<p class=muted id=empty>This folder is empty. Use the star in the address bar to add a bookmark.</p>"
        });
    } else {
        body.push_str("<ul class=list id=items>");
        for n in v.items {
            let id = n.id;
            let actions = format!(
                "<a class=action href=\"rustomium://bookmarks/edit?id={id}\">Edit</a>\
                 <a class=action href=\"rustomium://bookmarks/move?id={id}&dir=up&folder={open}\">Up</a>\
                 <a class=action href=\"rustomium://bookmarks/move?id={id}&dir=down&folder={open}\">Down</a>\
                 <a class=action href=\"rustomium://bookmarks/remove?id={id}&folder={open}\">Delete</a>"
            );
            match &n.url {
                Some(url) => body.push_str(&format!(
                    "<li id=b{id}><a class=title href=\"{}\">{}</a><div class=url>{}</div><div>{actions}</div></li>",
                    escape(url),
                    escape(&n.title),
                    escape(url)
                )),
                None => body.push_str(&format!(
                    "<li id=b{id}><span class=kind>Folder</span><a class=title href=\"rustomium://bookmarks/?folder={id}\">{}</a><div>{actions}</div></li>",
                    escape(&n.title)
                )),
            }
        }
        body.push_str("</ul>");
    }
    if v.query.is_none() {
        body.push_str(&format!(
            "<form action=\"rustomium://bookmarks/newfolder\" method=get id=newfolder><input type=hidden name=parent value={open}>\
             <input type=text name=title placeholder=\"Folder name\"> <button>New folder</button></form>\
             <form action=\"rustomium://bookmarks/add\" method=get id=add><input type=hidden name=parent value={open}>\
             <input type=text name=title placeholder=\"Name\"> <input type=text name=url placeholder=\"https://…\"> <button>Add bookmark</button></form>"
        ));
    }
    body.push_str("</section></div>");
    body.push_str("<h2>Import</h2>");
    if !v.sources.is_empty() {
        body.push_str("<p id=sources>");
        for (i, s) in v.sources.iter().enumerate() {
            body.push_str(&format!(
                "<a class=action href=\"rustomium://bookmarks/import?source={i}\">Import from {}</a>",
                escape(s)
            ));
        }
        body.push_str("</p>");
    }
    body.push_str(
        "<form action=\"rustomium://bookmarks/import\" method=get>From a file (bookmarks HTML, Chrome or Edge <code>Bookmarks</code>, Firefox <code>places.sqlite</code>): \
         <input type=text name=file placeholder=\"C:\\path\\bookmarks.html\"> <button>Import</button></form>\
         <h2>Export</h2>\
         <form action=\"rustomium://bookmarks/export\" method=get>To a bookmarks HTML file: \
         <input type=text name=file placeholder=\"C:\\path\\bookmarks.html\"> <button>Export</button></form>",
    );
    page_html("Bookmarks", &body)
}

/// `rustomium://bookmarks/edit?id=`: name, address and folder.
pub fn edit_page(node: &Node, folders: &[FolderEntry]) -> String {
    let id = node.id;
    let mut body = format!(
        "<form action=\"rustomium://bookmarks/update\" method=get id=edit><input type=hidden name=id value=\"{id}\">\
         <p>Name<br><input type=text name=title value=\"{}\"></p>",
        escape(&node.title)
    );
    if let Some(url) = &node.url {
        body.push_str(&format!(
            "<p>Address<br><input type=text name=url value=\"{}\"></p>",
            escape(url)
        ));
    }
    let skip = node.is_folder().then_some(id);
    body.push_str(&format!(
        "<p>Folder<br><select name=folder>{}</select></p><p><button>Save</button> \
         <a class=action href=\"rustomium://bookmarks/?folder={}\">Cancel</a></p></form>",
        folder_options(folders, node.parent, skip),
        node.parent
    ));
    page_html(
        if node.is_folder() {
            "Edit folder"
        } else {
            "Edit bookmark"
        },
        &body,
    )
}

/// The manager's address for folder `folder` with a message.
pub fn folder_url(folder: i64, message: Option<&str>) -> String {
    match message {
        Some(m) => format!(
            "rustomium://bookmarks/?folder={folder}&message={}",
            encode_component(m)
        ),
        None => format!("rustomium://bookmarks/?folder={folder}"),
    }
}
