//! Passwords (FEA-007): matching saved sign-ins to pages, the password
//! generator, CSV import/export and the `rustomium://passwords` page. The
//! encrypted database is `rustomium_storage::credential_store`; the browser
//! glue (save bubble, filling, site-lock checks) lives in `apps/browser`.
//!
//! # Threat model
//!
//! A renderer runs untrusted page code and may be compromised. It never
//! sees the password database. It reports login forms and submitted
//! credentials; the browser checks every such message against the
//! renderer's **site lock** and the tab's committed URL, and only ever sends
//! a renderer credentials for origins of the site it is locked to:
//!
//! - automatically (on page load) only for an **exact origin** match, into
//!   visible fields of the top-level document (never into frames);
//! - credentials of other origins of the same site ("other site"
//!   suggestions, e.g. `login.example.com` for `www.example.com`) only
//!   after the user picks one in the browser's own dropdown;
//! - a renderer asking for credentials of an origin outside its site lock
//!   is broken or hostile: the browser refuses and terminates it.
//!
//! The "Save password?" prompt is browser UI anchored to the omnibox, never
//! page content, and private windows never save. Revealing or exporting
//! passwords in `rustomium://passwords` needs an explicit confirmation step
//! with a one-time token (internal pages cannot be opened by web pages).

use ring::rand::SecureRandom;
use rustomium_storage::credential_store::Login;
use rustomium_url::Url;

use crate::pages::{encode_component, escape};

/// The origin (ASCII serialization) of `url`, for HTTP(S) URLs.
pub fn origin_of(url: &str) -> Option<String> {
    let u = Url::parse(url).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| u.origin().ascii_serialization())
}

/// The site (scheme and registrable domain) of an origin or URL.
pub fn site_of(url: &str) -> Option<String> {
    let u = Url::parse(url).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    u.origin().site().map(|s| s.to_string())
}

/// How a saved sign-in relates to a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Match {
    /// Saved for this very origin: may be filled automatically.
    Exact,
    /// Saved for another origin of the same site: offered with the origin
    /// shown, filled only when picked.
    SameSite,
}

/// Sorts `logins` (all of the page's site) into matches for `origin`:
/// exact ones first.
pub fn matches_for(origin: &str, logins: &[Login]) -> Vec<(Login, Match)> {
    let mut out: Vec<(Login, Match)> = logins
        .iter()
        .map(|l| {
            let m = if l.origin == origin {
                Match::Exact
            } else {
                Match::SameSite
            };
            (l.clone(), m)
        })
        .collect();
    out.sort_by_key(|(l, m)| (*m != Match::Exact, -l.last_used));
    out
}

const LOWER: &[u8] = b"abcdefghijkmnpqrstuvwxyz";
const UPPER: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
const DIGITS: &[u8] = b"23456789";
/// Symbols most sites accept.
const SYMBOLS: &[u8] = b"-_.!@#$%";
/// Length of generated passwords when the field does not limit it.
pub const GENERATED_LENGTH: usize = 15;

fn random_below(rng: &dyn SecureRandom, n: usize) -> usize {
    // Rejection sampling for an unbiased index.
    let n32 = n as u32;
    let zone = u32::MAX - (u32::MAX % n32);
    loop {
        let mut b = [0u8; 4];
        if rng.fill(&mut b).is_err() {
            continue;
        }
        let v = u32::from_le_bytes(b);
        if v < zone {
            return (v % n32) as usize;
        }
    }
}

/// A strong random password for a field with these length limits: 15
/// characters (within `minlength`/`maxlength`), at least one lower-case
/// letter, upper-case letter, digit and symbol (when the length allows),
/// no look-alike characters.
pub fn generate_password(
    min_len: Option<usize>,
    max_len: Option<usize>,
    rng: &dyn SecureRandom,
) -> String {
    let mut len = GENERATED_LENGTH.max(min_len.unwrap_or(0)).min(64);
    if let Some(max) = max_len.filter(|&m| m > 0) {
        len = len.min(max);
    }
    let len = len.max(4.min(max_len.unwrap_or(4).max(1)));
    let classes: [&[u8]; 4] = [LOWER, UPPER, DIGITS, SYMBOLS];
    let mut chars: Vec<u8> = Vec::with_capacity(len);
    for class in classes.iter().take(len) {
        chars.push(class[random_below(rng, class.len())]);
    }
    let all: Vec<u8> = classes.concat();
    while chars.len() < len {
        chars.push(all[random_below(rng, all.len())]);
    }
    // Fisher-Yates.
    for i in (1..chars.len()).rev() {
        let j = random_below(rng, i + 1);
        chars.swap(i, j);
    }
    String::from_utf8(chars).unwrap_or_default()
}

/// One row of a password CSV file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvLogin {
    /// The site's URL or origin.
    pub url: String,
    /// The username.
    pub username: String,
    /// The password.
    pub password: String,
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) || s.starts_with([' ', '=', '+', '-', '@']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

/// Writes sign-ins in the CSV format other browsers use
/// (`name,url,username,password,note`).
pub fn export_csv(rows: &[CsvLogin]) -> String {
    let mut out = String::from("name,url,username,password,note\n");
    for r in rows {
        let name = Url::parse(&r.url)
            .ok()
            .and_then(|u| u.host().map(|h| h.to_string()))
            .unwrap_or_default();
        out.push_str(&format!(
            "{},{},{},{},\n",
            csv_field(&name),
            csv_field(&r.url),
            csv_field(&r.username),
            csv_field(&r.password)
        ));
    }
    out
}

/// Parses CSV records (RFC 4180: quoted fields, doubled quotes, CRLF).
fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                field.push('"');
                chars.next();
            }
            '"' if quoted => quoted = false,
            '"' if field.is_empty() => quoted = true,
            ',' if !quoted => row.push(std::mem::take(&mut field)),
            '\r' if !quoted => {}
            '\n' if !quoted => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            c => field.push(c),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

/// Reads a password CSV file (Chrome, Edge, Firefox and Bitwarden column
/// names); rows without a usable URL or password are skipped.
pub fn import_csv(text: &str) -> Vec<CsvLogin> {
    let text = text.trim_start_matches('\u{FEFF}');
    let rows = parse_csv(text);
    let Some(header) = rows.first() else {
        return Vec::new();
    };
    let col = |names: &[&str]| {
        header
            .iter()
            .position(|h| names.contains(&h.trim().to_ascii_lowercase().as_str()))
    };
    let (Some(url), Some(pass)) = (
        col(&["url", "origin", "login_uri", "website"]),
        col(&["password", "login_password"]),
    ) else {
        return Vec::new();
    };
    let user = col(&["username", "login", "login_username", "user"]);
    rows.iter()
        .skip(1)
        .filter_map(|r| {
            let url = r.get(url)?.trim().to_owned();
            let password = r.get(pass)?.clone();
            origin_of(&url)?;
            (!password.is_empty()).then(|| CsvLogin {
                url,
                username: user.and_then(|u| r.get(u)).cloned().unwrap_or_default(),
                password,
            })
        })
        .collect()
}

/// What `rustomium://passwords` shows besides the list.
#[derive(Debug, Default)]
pub struct PageState<'a> {
    /// The search text.
    pub query: &'a str,
    /// A message at the top.
    pub message: Option<&'a str>,
    /// A revealed password: (login id, password).
    pub revealed: Option<(i64, &'a str)>,
    /// Origins the user chose "Never" for.
    pub never: &'a [String],
    /// Saving is turned off in settings.
    pub saving_off: bool,
    /// A private window (nothing is saved).
    pub private: bool,
}

/// `rustomium://passwords`: saved sign-ins (passwords masked), search,
/// reveal (after confirmation), edit, delete, import and export.
pub fn passwords_page(logins: &[Login], state: &PageState<'_>) -> String {
    let mut body = crate::pages::note_html(state.message);
    if state.private {
        body.push_str("<p class=muted>Private window: passwords are not saved here.</p>");
    } else if state.saving_off {
        body.push_str(
            "<p class=muted>Offering to save passwords is off (see <a href=\"rustomium://settings/\">Settings</a>).</p>",
        );
    }
    body.push_str(&format!(
        "<form action=\"rustomium://passwords/\" method=get><input type=search name=q value=\"{}\" placeholder=\"Search passwords\"> <button>Search</button></form>",
        escape(state.query)
    ));
    let q = state.query.to_lowercase();
    let shown: Vec<&Login> = logins
        .iter()
        .filter(|l| {
            q.is_empty()
                || l.origin.to_lowercase().contains(&q)
                || l.username.to_lowercase().contains(&q)
        })
        .collect();
    if shown.is_empty() {
        body.push_str("<p class=muted id=empty>No saved passwords.</p>");
    } else {
        body.push_str("<ul class=list id=passwords>");
        for l in shown {
            let secret = match state.revealed {
                Some((id, pw)) if id == l.id => format!(
                    "<code class=secret id=revealed>{}</code> <a class=action href=\"rustomium://passwords/\">Hide</a>",
                    escape(pw)
                ),
                _ => format!(
                    "<code class=secret>••••••••</code> <a class=action href=\"rustomium://passwords/reveal?id={}\">Show</a>",
                    l.id
                ),
            };
            let user = if l.username.is_empty() {
                "<span class=muted>(no username)</span>".to_owned()
            } else {
                escape(&l.username)
            };
            body.push_str(&format!(
                "<li data-id={id}><div class=title>{user}</div><div class=url>{}</div><div>{secret}\
                 <a class=action href=\"rustomium://passwords/edit?id={id}\">Edit</a>\
                 <a class=action href=\"rustomium://passwords/delete?id={id}\">Delete</a></div></li>",
                escape(&l.origin),
                id = l.id
            ));
        }
        body.push_str("</ul>");
    }
    if !state.never.is_empty() {
        body.push_str("<h2>Never saved</h2><ul class=list id=never>");
        for o in state.never {
            body.push_str(&format!(
                "<li>{} <a class=action href=\"rustomium://passwords/unnever?origin={}\">Remove</a></li>",
                escape(o),
                encode_component(o)
            ));
        }
        body.push_str("</ul>");
    }
    body.push_str(
        "<h2>Import and export</h2>\
         <form action=\"rustomium://passwords/import\" method=get>Import a password CSV file: \
         <input type=text name=file placeholder=\"C:\\path\\passwords.csv\"> <button>Import</button></form>\
         <p><a href=\"rustomium://passwords/export\">Export passwords…</a></p>",
    );
    crate::pages::page_html("Passwords", &body)
}

/// The confirmation step before revealing a password.
pub fn reveal_confirm_page(login: &Login, token: &str) -> String {
    let body = format!(
        "<p>Show the saved password for <b>{}</b> on {}?</p>\
         <p class=muted>Make sure nobody else can see your screen.</p>\
         <p><a class=choice id=confirm href=\"rustomium://passwords/reveal?id={}&amp;token={}\">Show password</a>\
         <a href=\"rustomium://passwords/\">Cancel</a></p>",
        escape(&login.username),
        escape(&login.origin),
        login.id,
        encode_component(token)
    );
    crate::pages::page_html("Show password", &body)
}

/// The edit form of a sign-in (the password is not pre-filled).
pub fn edit_page(login: &Login, token: &str) -> String {
    let body = format!(
        "<p>{}</p><form action=\"rustomium://passwords/update\" method=get>\
         <input type=hidden name=id value={}><input type=hidden name=token value=\"{}\">\
         <p><label>Username <input type=text name=username value=\"{}\"></label></p>\
         <p><label>New password <input type=password name=password autocomplete=off></label></p>\
         <button>Save</button> <a href=\"rustomium://passwords/\">Cancel</a></form>",
        escape(&login.origin),
        login.id,
        escape(token),
        escape(&login.username)
    );
    crate::pages::page_html("Edit password", &body)
}

/// The warning and form before exporting passwords to a file.
pub fn export_page(token: &str) -> String {
    let body = format!(
        "<p class=warn>The exported file contains your passwords in plain text. Anyone who can \
         read the file can see them. Delete it when you no longer need it.</p>\
         <form action=\"rustomium://passwords/export\" method=get>\
         <input type=hidden name=token value=\"{}\">\
         File: <input type=text name=file placeholder=\"C:\\path\\passwords.csv\"> \
         <button>Export passwords</button></form><p><a href=\"rustomium://passwords/\">Cancel</a></p>",
        escape(token)
    );
    crate::pages::page_html("Export passwords", &body)
}

#[cfg(test)]
mod tests {
    use ring::rand::SystemRandom;

    use super::*;

    fn login(id: i64, origin: &str, user: &str, last_used: i64) -> Login {
        Login {
            id,
            origin: origin.into(),
            site: site_of(origin).unwrap_or_default(),
            username: user.into(),
            created: 0,
            last_used,
            times_used: 0,
        }
    }

    #[test]
    fn origins_and_sites() {
        assert_eq!(
            origin_of("https://login.example.co.uk/a?b").as_deref(),
            Some("https://login.example.co.uk")
        );
        assert_eq!(
            site_of("https://login.example.co.uk/").as_deref(),
            Some("https://example.co.uk")
        );
        assert_eq!(origin_of("file:///x"), None);
        assert_eq!(origin_of("rustomium://passwords/"), None);
    }

    #[test]
    fn exact_matches_come_first() {
        let list = [
            login(1, "https://login.example.com", "a", 100),
            login(2, "https://www.example.com", "b", 50),
            login(3, "https://www.example.com", "c", 70),
        ];
        let m = matches_for("https://www.example.com", &list);
        assert_eq!(
            m.iter().map(|(l, k)| (l.id, *k)).collect::<Vec<_>>(),
            [(3, Match::Exact), (2, Match::Exact), (1, Match::SameSite)]
        );
    }

    #[test]
    fn generated_passwords_are_strong_and_fit_the_field() {
        let rng = SystemRandom::new();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..50 {
            let p = generate_password(None, None, &rng);
            assert_eq!(p.len(), GENERATED_LENGTH);
            assert!(p.bytes().any(|b| b.is_ascii_lowercase()));
            assert!(p.bytes().any(|b| b.is_ascii_uppercase()));
            assert!(p.bytes().any(|b| b.is_ascii_digit()));
            assert!(p.bytes().any(|b| SYMBOLS.contains(&b)));
            assert!(!p.contains(['l', 'I', 'O', '0', '1']));
            seen.insert(p);
        }
        assert_eq!(seen.len(), 50, "no repeats");
        assert_eq!(generate_password(None, Some(8), &rng).len(), 8);
        assert_eq!(generate_password(Some(20), None, &rng).len(), 20);
        assert_eq!(generate_password(None, Some(2), &rng).len(), 2);
    }

    #[test]
    fn csv_round_trip() {
        let rows = vec![
            CsvLogin {
                url: "https://a.example/".into(),
                username: "ann, \"the\" user".into(),
                password: "p,w\"1\nx".into(),
            },
            CsvLogin {
                url: "https://b.example/login".into(),
                username: String::new(),
                password: "=cmd".into(),
            },
        ];
        let text = export_csv(&rows);
        assert!(text.starts_with("name,url,username,password,note\n"));
        assert_eq!(import_csv(&text), rows);
        // Firefox-style columns, BOM, junk rows.
        let ff = "\u{FEFF}\"url\",\"username\",\"password\"\r\n\"https://c.test\",\"u\",\"p\"\r\nnot-a-url,u,p\r\nhttps://d.test,u,\r\n";
        let got = import_csv(ff);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].url, "https://c.test");
        assert!(import_csv("a,b\n1,2").is_empty());
    }

    #[test]
    fn page_masks_passwords_until_revealed() {
        let list = [login(4, "https://a.test", "<ann>", 0)];
        let html = passwords_page(&list, &PageState::default());
        assert!(html.contains("••••••••") && !html.contains("<ann>"));
        assert!(html.contains("rustomium://passwords/reveal?id=4"));
        let html = passwords_page(
            &list,
            &PageState {
                revealed: Some((4, "s3cret<")),
                ..PageState::default()
            },
        );
        assert!(html.contains("s3cret&lt;"));
        let html = passwords_page(
            &list,
            &PageState {
                query: "zzz",
                ..PageState::default()
            },
        );
        assert!(html.contains("No saved passwords"));
        assert!(reveal_confirm_page(&list[0], "tok").contains("token=tok"));
        assert!(export_page("t").contains("plain text"));
    }
}
