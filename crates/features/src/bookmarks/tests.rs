use super::import::{self, Browser, BrowserDirs, Item};
use super::*;

const CHROME: &str = include_str!("fixtures/chrome-Bookmarks.json");
const FIREFOX_HTML: &str = include_str!("fixtures/firefox-export.html");

fn titles(b: &Bookmarks, parent: i64) -> Vec<String> {
    b.children(parent)
        .unwrap()
        .into_iter()
        .map(|n| n.title)
        .collect()
}

#[test]
fn roots_exist_and_are_fixed() {
    let b = Bookmarks::open(None).unwrap();
    assert_eq!(
        titles(&b, ROOT),
        ["Bookmarks bar", "Other bookmarks", "Mobile bookmarks"]
    );
    assert!(b.remove(BAR, 1).is_err());
    assert!(b.move_to(OTHER, BAR, None, 1).is_err());
    assert!(b.update(BAR, "x", None, 1).is_err());
    assert!(b.add_url(ROOT, None, "x", "https://x.example/", 1).is_err());
    // Mobile is only offered when it has something.
    let folders: Vec<i64> = b.folders().unwrap().iter().map(|f| f.id).collect();
    assert_eq!(folders, [BAR, OTHER]);
}

#[test]
fn order_moves_and_stable_ids() {
    let b = Bookmarks::open(None).unwrap();
    let a = b.add_url(BAR, None, "A", "https://a.example/", 1).unwrap();
    let c = b.add_url(BAR, None, "C", "https://c.example/", 2).unwrap();
    let bb = b
        .add_url(BAR, Some(1), "B", "https://b.example/", 3)
        .unwrap();
    assert_eq!(titles(&b, BAR), ["A", "B", "C"]);
    let guid = b.get(a).unwrap().unwrap().guid;
    assert_eq!(guid.len(), 24);
    // Move A to the end (index among the others), then up again.
    b.move_to(a, BAR, None, 4).unwrap();
    assert_eq!(titles(&b, BAR), ["B", "C", "A"]);
    b.shift(a, -1, 5).unwrap();
    assert_eq!(titles(&b, BAR), ["B", "A", "C"]);
    b.shift(bb, -1, 5).unwrap(); // already first: no change
    assert_eq!(titles(&b, BAR), ["B", "A", "C"]);
    // Into a folder, which cannot go into itself.
    let f = b.add_folder(OTHER, None, "Work", 6).unwrap();
    let sub = b.add_folder(f, None, "Sub", 6).unwrap();
    b.move_to(c, sub, Some(0), 7).unwrap();
    assert_eq!(titles(&b, sub), ["C"]);
    assert!(b.move_to(f, sub, None, 8).is_err());
    assert!(b.move_to(f, f, None, 8).is_err());
    assert_eq!(
        b.path(sub)
            .unwrap()
            .iter()
            .map(|n| n.id)
            .collect::<Vec<_>>(),
        [OTHER, f, sub]
    );
    // Ids and GUIDs survive moves and renames.
    b.update(a, "Renamed", Some("https://a2.example/"), 9)
        .unwrap();
    let n = b.get(a).unwrap().unwrap();
    assert_eq!(
        (n.guid, n.title.as_str(), n.url.as_deref()),
        (guid, "Renamed", Some("https://a2.example/"))
    );
    assert!(b.update(a, "x", Some("javascript:alert(1)"), 9).is_err());
    // A folder keeps no URL.
    b.update(f, "Job", Some("https://ignored.example/"), 9)
        .unwrap();
    assert_eq!(b.get(f).unwrap().unwrap().url, None);
    let picker: Vec<(String, usize)> = b
        .folders()
        .unwrap()
        .into_iter()
        .map(|f| (f.title, f.depth))
        .collect();
    assert_eq!(
        picker,
        [
            ("Bookmarks bar".into(), 0),
            ("Other bookmarks".into(), 0),
            ("Job".into(), 1),
            ("Sub".into(), 2)
        ]
    );
}

#[test]
fn delete_is_undoable_and_purged_on_reopen() {
    let dir = crate::test_dir("bookmarks-undo");
    {
        let b = Bookmarks::open(Some(&dir)).unwrap();
        let f = b.add_folder(BAR, None, "F", 1).unwrap();
        let x = b.add_url(f, None, "X", "https://x.example/", 1).unwrap();
        let y = b.add_url(BAR, None, "Y", "https://y.example/", 1).unwrap();
        let stamp = b.remove(f, 10).unwrap();
        assert!(b.get(x).unwrap().is_none(), "the subtree goes with it");
        assert!(!b.contains("https://x.example/"));
        assert_eq!(titles(&b, BAR), ["Y"]);
        assert_eq!(b.undo_remove(stamp).unwrap(), 2);
        assert_eq!(titles(&b, BAR), ["F", "Y"], "back in its place");
        assert!(b.contains("https://x.example/"));
        // Undoing a bookmark whose folder was deleted since: other bookmarks.
        let s1 = b.remove(x, 20).unwrap();
        let s2 = b.remove(f, 20).unwrap();
        assert_ne!(s1, s2, "stamps are unique");
        b.undo_remove(s1).unwrap();
        assert_eq!(b.get(x).unwrap().unwrap().parent, OTHER);
        // Deleted at exit: gone next time.
        b.remove(y, 30).unwrap();
    }
    let b = Bookmarks::open(Some(&dir)).unwrap();
    assert!(!b.contains("https://y.example/"));
    assert!(b.contains("https://x.example/"));
    assert_eq!(b.undo_remove(30).unwrap(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn star_adds_once_and_respects_the_folder() {
    let b = Bookmarks::open(None).unwrap();
    let f = b.add_folder(OTHER, None, "Read later", 1).unwrap();
    let (id, added) = b.bookmark_page("https://p.example/", "", f, 2).unwrap();
    assert!(added);
    let n = b.get(id).unwrap().unwrap();
    assert_eq!((n.parent, n.title.as_str()), (f, "https://p.example/"));
    assert_eq!(
        b.bookmark_page("https://p.example/", "P", BAR, 3).unwrap(),
        (id, false)
    );
    // A folder that is gone: the bar.
    let stamp = b.remove(f, 4).unwrap();
    let _ = stamp;
    let (id2, _) = b.bookmark_page("https://q.example/", "Q", f, 5).unwrap();
    assert_eq!(b.get(id2).unwrap().unwrap().parent, BAR);
    assert!(b.bookmark_page("javascript:x", "J", BAR, 6).is_err());
    assert_eq!(b.remove_url("https://q.example/", 7).unwrap().len(), 1);
    assert!(!b.contains("https://q.example/"));
}

#[test]
fn search_and_suggestions() {
    let b = Bookmarks::open(None).unwrap();
    b.add_url(BAR, None, "Rust language", "https://www.rust-lang.org/", 1)
        .unwrap();
    b.add_url(BAR, None, "Trusted docs", "https://docs.example/trust", 1)
        .unwrap();
    b.add_url(OTHER, None, "100% off_sale", "https://shop.example/", 1)
        .unwrap();
    let f = b.add_folder(OTHER, None, "Rusty folder", 1).unwrap();
    let _ = f;
    let s: Vec<String> = b
        .suggest("rust", 8)
        .unwrap()
        .into_iter()
        .map(|n| n.title)
        .collect();
    // Address match first, then the word match; no folders.
    assert_eq!(s, ["Rust language", "Trusted docs"]);
    let s = b.suggest("rust docs", 8).unwrap();
    assert_eq!(s.len(), 1);
    // LIKE wildcards are literal.
    assert_eq!(b.search("%", 10).unwrap().len(), 1);
    assert_eq!(b.search("f_s", 10).unwrap().len(), 1);
    assert_eq!(
        b.search("rusty", 10).unwrap().len(),
        1,
        "folders are found too"
    );
    assert!(b.suggest("  ", 8).unwrap().is_empty());
}

#[test]
fn converts_the_flat_v1_table() {
    let dir = crate::test_dir("bookmarks-v1");
    {
        let conn = db::open(Some(&dir.join("Bookmarks.sqlite")), &MIGRATIONS[..1]).unwrap();
        conn.execute_batch(
            "INSERT INTO bookmarks(url, title, folder, added) VALUES
             ('https://top.example/', 'Top', '', 1),
             ('https://deep.example/', 'Deep', 'Work/Docs', 2),
             ('https://work.example/', 'Work page', 'Work', 3);",
        )
        .unwrap();
    }
    let b = Bookmarks::open(Some(&dir)).unwrap();
    assert_eq!(titles(&b, BAR), ["Top", "Work"]);
    let work = b.children(BAR).unwrap()[1].id;
    assert_eq!(titles(&b, work), ["Work page", "Docs"]);
    let docs = b.children(work).unwrap()[1].id;
    assert_eq!(titles(&b, docs), ["Deep"]);
    drop(b);
    // Converted once.
    let b = Bookmarks::open(Some(&dir)).unwrap();
    assert_eq!(b.count().unwrap(), 3);
    drop(b);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn netscape_round_trip() {
    let b = Bookmarks::open(None).unwrap();
    b.add_url(BAR, None, "A & B", "https://a.example/", 2000)
        .unwrap();
    let f = b.add_folder(BAR, None, "Work <stuff>", 2000).unwrap();
    b.add_url(f, None, "C", "https://c.example/?x=1&y=2", 3000)
        .unwrap();
    b.add_url(OTHER, None, "O", "https://o.example/", 4000)
        .unwrap();
    let html = b.export_netscape().unwrap();
    assert!(html.contains("PERSONAL_TOOLBAR_FOLDER=\"true\""));
    assert!(html.contains("A &amp; B"));
    assert!(html.contains("Work &lt;stuff&gt;"));
    let other = Bookmarks::open(None).unwrap();
    assert_eq!(other.import_netscape(&html, 0).unwrap(), 3);
    // The bar was empty: it takes the bar; the rest goes to a folder.
    assert_eq!(titles(&other, BAR), ["A & B", "Work <stuff>"]);
    let folder = other.children(BAR).unwrap()[1].id;
    let c = &other.children(folder).unwrap()[0];
    assert_eq!(c.url.as_deref(), Some("https://c.example/?x=1&y=2"));
    assert_eq!(c.added, 3000);
    assert_eq!(titles(&other, OTHER), ["Imported from a file"]);
    // Importing again: the bar is taken, so everything goes in a folder.
    assert_eq!(other.import_netscape(&html, 0).unwrap(), 3);
    assert_eq!(titles(&other, BAR).len(), 2);
    let second = other.children(OTHER).unwrap()[1].id;
    assert_eq!(titles(&other, second), ["Bookmarks bar", "O"]);
}

#[test]
fn netscape_import_skips_scripts_and_survives_garbage() {
    let b = Bookmarks::open(None).unwrap();
    let n = b
        .import_netscape(
            "<DL><p><DT><A HREF=\"javascript:alert(1)\">x</A><DT><A HREF=\"https://ok.example/\">ok</A><<<>><A",
            0,
        )
        .unwrap();
    assert_eq!(n, 1);
    for junk in [
        "",
        "<",
        "</DL></DL><DL>",
        "<H3>x",
        "<A HREF=\"",
        "<DL><DL><DL><H3>a</H3>",
    ] {
        let _ = import::parse_netscape(junk);
    }
}

#[test]
fn firefox_html_export() {
    let i = import::parse_netscape(FIREFOX_HTML);
    let names = |items: &[Item]| -> Vec<String> {
        items
            .iter()
            .map(|i| match i {
                Item::Url { title, .. } | Item::Folder { title, .. } => title.clone(),
            })
            .collect()
    };
    assert_eq!(names(&i.bar), ["Toolbar & co", "Nested"]);
    assert_eq!(names(&i.other), ["Menu page", "Mozilla Firefox", "Unfiled"]);
    let b = Bookmarks::open(None).unwrap();
    // `place:` queries are skipped.
    assert_eq!(b.import(&i, "Firefox", 0).unwrap(), 5);
    let nested = b.children(BAR).unwrap()[1].id;
    assert_eq!(titles(&b, nested), ["Deep"]);
    assert_eq!(
        b.get(b.children(BAR).unwrap()[0].id)
            .unwrap()
            .unwrap()
            .added,
        1_700_000_000_000
    );
}

#[test]
fn chrome_json() {
    let i = import::parse_chrome_json(CHROME).unwrap();
    assert_eq!(i.count(), 5);
    let b = Bookmarks::open(None).unwrap();
    b.add_url(BAR, None, "Mine", "https://mine.example/", 1)
        .unwrap();
    // The bookmarklet is skipped.
    assert_eq!(b.import(&i, "Chrome", 5).unwrap(), 4);
    assert_eq!(titles(&b, BAR), ["Mine"], "our bar is kept as it was");
    let imported = b.children(OTHER).unwrap()[0].clone();
    assert_eq!(imported.title, "Imported from Chrome");
    assert_eq!(
        titles(&b, imported.id),
        ["Bookmarks bar", "Other page", "Mobile bookmarks"]
    );
    let bar = b.children(imported.id).unwrap()[0].id;
    assert_eq!(titles(&b, bar), ["Example", "Work"]);
    let first = &b.children(bar).unwrap()[0];
    assert_eq!(first.added, 1_695_526_400_000);
    assert!(import::parse_chrome_json("{\"nope\": 1}").is_err());
    assert!(import::parse_chrome_json("not json").is_err());
}

/// A minimal `places.sqlite` with Firefox's tables (only the columns the
/// import reads).
fn firefox_fixture(path: &std::path::Path) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE moz_places(id INTEGER PRIMARY KEY, url TEXT, title TEXT);
         CREATE TABLE moz_bookmarks(id INTEGER PRIMARY KEY, type INTEGER, fk INTEGER, parent INTEGER,
             position INTEGER, title TEXT, dateAdded INTEGER, lastModified INTEGER, guid TEXT);
         INSERT INTO moz_places VALUES (1, 'https://toolbar.example/', 't'), (2, 'https://menu.example/', 'm'),
             (3, 'https://unfiled.example/', 'u'), (4, 'place:tag=x', 'q'), (5, 'https://nested.example/', 'n');
         INSERT INTO moz_bookmarks VALUES
             (1, 2, NULL, 0, 0, '', 0, 0, 'root________'),
             (2, 2, NULL, 1, 0, 'menu', 0, 0, 'menu________'),
             (3, 2, NULL, 1, 1, 'toolbar', 0, 0, 'toolbar_____'),
             (4, 2, NULL, 1, 2, 'tags', 0, 0, 'tags________'),
             (5, 2, NULL, 1, 3, 'unfiled', 0, 0, 'unfiled_____'),
             (6, 2, NULL, 1, 4, 'mobile', 0, 0, 'mobile______'),
             (10, 1, 1, 3, 1, 'Toolbar page', 1700000000000000, 0, 'a'),
             (11, 2, NULL, 3, 0, 'Toolbar folder', 1700000000000000, 0, 'b'),
             (12, 1, 5, 11, 0, 'Nested', 0, 0, 'c'),
             (13, 1, 2, 2, 0, 'Menu page', 0, 0, 'd'),
             (14, 3, NULL, 2, 1, '', 0, 0, 'e'),
             (15, 1, 3, 5, 0, 'Unfiled page', 0, 0, 'f'),
             (16, 1, 4, 5, 1, 'Query', 0, 0, 'g'),
             (17, 2, NULL, 4, 0, 'some tag', 0, 0, 'h');",
    )
    .unwrap();
}

#[test]
fn firefox_places_from_a_copy() {
    let dir = crate::test_dir("bookmarks-firefox");
    let places = dir.join("places.sqlite");
    firefox_fixture(&places);
    let before = std::fs::read(&places).unwrap();
    let i = import::read_firefox(&places).unwrap();
    // The original is untouched and has no side files.
    assert_eq!(std::fs::read(&places).unwrap(), before);
    assert!(!dir.join("places.sqlite-shm").exists());
    assert!(!dir.join("places.sqlite-wal").exists());
    assert_eq!(i.bar.len(), 2);
    match &i.bar[0] {
        Item::Folder {
            title, children, ..
        } => {
            assert_eq!(title, "Toolbar folder");
            assert_eq!(children.len(), 1);
        }
        other => panic!("{other:?}"),
    }
    match &i.bar[1] {
        Item::Url { url, added, .. } => {
            assert_eq!(url, "https://toolbar.example/");
            assert_eq!(*added, Some(1_700_000_000_000));
        }
        other => panic!("{other:?}"),
    }
    let b = Bookmarks::open(None).unwrap();
    // Toolbar page, nested, menu page, unfiled page; no query, no tags.
    assert_eq!(b.import(&i, "Firefox", 1).unwrap(), 4);
    // By content, through `read_file`.
    assert_eq!(import::read_file(&places).unwrap(), i);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_file_detects_the_format() {
    let dir = crate::test_dir("bookmarks-file");
    let json = dir.join("Bookmarks");
    std::fs::write(&json, CHROME).unwrap();
    assert_eq!(import::read_file(&json).unwrap().count(), 5);
    let html = dir.join("bookmarks.html");
    std::fs::write(&html, FIREFOX_HTML).unwrap();
    assert_eq!(import::read_file(&html).unwrap().bar.len(), 2);
    let junk = dir.join("junk.txt");
    std::fs::write(&junk, "hello").unwrap();
    assert!(import::read_file(&junk).is_err());
    assert!(import::read_file(&dir.join("missing")).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn finds_other_browsers_under_given_dirs() {
    let dir = crate::test_dir("bookmarks-sources");
    let local = dir.join("Local");
    let roaming = dir.join("Roaming");
    for p in [
        "Google/Chrome/User Data/Default",
        "Google/Chrome/User Data/Profile 2",
        "Google/Chrome/User Data/System Profile",
        "Microsoft/Edge/User Data/Default",
    ] {
        std::fs::create_dir_all(local.join(p)).unwrap();
    }
    for p in [
        "Google/Chrome/User Data/Default/Bookmarks",
        "Google/Chrome/User Data/Profile 2/Bookmarks",
        "Microsoft/Edge/User Data/Default/Bookmarks",
    ] {
        std::fs::write(local.join(p), CHROME).unwrap();
    }
    let ff = roaming.join("Mozilla/Firefox");
    std::fs::create_dir_all(ff.join("Profiles/abc.default-release")).unwrap();
    std::fs::write(
        ff.join("profiles.ini"),
        "[General]\nStartWithLastProfile=1\n\n[Profile0]\nName=default-release\nIsRelative=1\nPath=Profiles/abc.default-release\n\n[Profile1]\nName=gone\nIsRelative=1\nPath=Profiles/gone\n\n[Install123]\nDefault=Profiles/abc.default-release\n",
    )
    .unwrap();
    firefox_fixture(&ff.join("Profiles/abc.default-release/places.sqlite"));
    let sources = import::find_sources(&BrowserDirs {
        local_app_data: Some(local),
        app_data: Some(roaming),
        home: None,
    });
    let labels: Vec<String> = sources.iter().map(|s| s.label()).collect();
    assert_eq!(
        labels,
        [
            "Chrome",
            "Chrome (Profile 2)",
            "Edge",
            "Firefox (default-release)"
        ]
    );
    assert_eq!(sources[3].browser, Browser::Firefox);
    assert_eq!(sources[0].read().unwrap().count(), 5);
    assert_eq!(
        sources[3].read().unwrap().count(),
        5,
        "with the query, skipped later"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn manager_pages() {
    let b = Bookmarks::open(None).unwrap();
    let f = b.add_folder(BAR, None, "Work", 1).unwrap();
    b.add_url(BAR, None, "<A>", "https://a.example/?q=\"x\"", 1)
        .unwrap();
    let folders = b.folders().unwrap();
    let path = b.path(BAR).unwrap();
    let items = b.children(BAR).unwrap();
    let html = page::manager_page(&page::ManagerView {
        folders: &folders,
        path: &path,
        items: &items,
        undo: Some(42),
        sources: &["Chrome".to_owned()],
        ..Default::default()
    });
    assert!(html.contains("&lt;A&gt;"));
    assert!(html.contains("q=&quot;x&quot;"));
    assert!(html.contains(&format!("rustomium://bookmarks/?folder={f}")));
    assert!(html.contains("undo?stamp=42"));
    assert!(html.contains("import?source=0"));
    // A folder's edit page does not offer itself (or its subfolders).
    let sub = b.add_folder(f, None, "Sub", 1).unwrap();
    let folders = b.folders().unwrap();
    let html = page::edit_page(&b.get(f).unwrap().unwrap(), &folders);
    assert!(!html.contains(&format!("value={f}>")));
    assert!(!html.contains(&format!("value={sub}>")));
    assert!(html.contains(&format!("value={BAR} selected")));
}
