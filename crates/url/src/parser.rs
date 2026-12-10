//! The basic URL parser state machine.
//!
//! Spec: <https://url.spec.whatwg.org/#concept-basic-url-parser>. Step and
//! state names follow the spec so the two can be read side by side.
//! Validation errors are not reported (they never change the result).

use crate::host::Host;
use crate::percent::{self, EncodeSet};
use crate::{Path, Url, default_port, is_special_scheme};

/// Parser states. <https://url.spec.whatwg.org/#scheme-start-state> and following.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    SchemeStart,
    Scheme,
    NoScheme,
    SpecialRelativeOrAuthority,
    PathOrAuthority,
    Relative,
    RelativeSlash,
    SpecialAuthoritySlashes,
    SpecialAuthorityIgnoreSlashes,
    Authority,
    Host,
    Hostname,
    Port,
    File,
    FileSlash,
    FileHost,
    PathStart,
    Path,
    OpaquePath,
    Query,
    Fragment,
}

/// The parser returned failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Failure;

/// <https://url.spec.whatwg.org/#windows-drive-letter>
fn is_windows_drive_letter(s: &[char], normalized_only: bool) -> bool {
    s.len() == 2 && s[0].is_ascii_alphabetic() && (s[1] == ':' || (!normalized_only && s[1] == '|'))
}

/// <https://url.spec.whatwg.org/#normalized-windows-drive-letter>
pub(crate) fn is_normalized_windows_drive_letter(s: &str) -> bool {
    let chars: Vec<char> = s.chars().collect();
    is_windows_drive_letter(&chars, true)
}

/// <https://url.spec.whatwg.org/#start-with-a-windows-drive-letter>
fn starts_with_windows_drive_letter(s: &[char]) -> bool {
    s.len() >= 2
        && is_windows_drive_letter(&s[..2], false)
        && (s.len() == 2 || matches!(s[2], '/' | '\\' | '?' | '#'))
}

/// <https://url.spec.whatwg.org/#single-dot-path-segment>
fn is_single_dot(s: &str) -> bool {
    s == "." || s.eq_ignore_ascii_case("%2e")
}

/// <https://url.spec.whatwg.org/#double-dot-path-segment>
fn is_double_dot(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().as_str(),
        ".." | ".%2e" | "%2e." | "%2e%2e"
    )
}

/// <https://url.spec.whatwg.org/#shorten-a-urls-path>
fn shorten_path(url: &mut Url) {
    let is_file = url.scheme == "file";
    if let Path::Segments(segments) = &mut url.path {
        if is_file && segments.len() == 1 && is_normalized_windows_drive_letter(&segments[0]) {
            return;
        }
        segments.pop();
    }
}

fn segments(url: &mut Url) -> &mut Vec<String> {
    if let Path::Opaque(_) = url.path {
        url.path = Path::Segments(Vec::new());
    }
    match &mut url.path {
        Path::Segments(s) => s,
        Path::Opaque(_) => unreachable!("replaced above"),
    }
}

/// Runs the basic URL parser over `input`, modifying `url`.
///
/// Without `state_override`, `url` must be a fresh [`Url::empty`] and the
/// input is trimmed first. With a state override (URL API setters), `Ok`
/// means "return" (keep the modifications) and `Err` means failure.
pub(crate) fn basic_parse(
    input: &str,
    base: Option<&Url>,
    url: &mut Url,
    state_override: Option<State>,
    encoding: Option<crate::QueryEncoder<'_>>,
) -> Result<(), Failure> {
    let trimmed = if state_override.is_none() {
        input.trim_matches(|c: char| c <= ' ')
    } else {
        input
    };
    let input: Vec<char> = trimmed
        .chars()
        .filter(|&c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let len = input.len() as isize;
    let mut state = state_override.unwrap_or(State::SchemeStart);
    let mut buffer = String::new();
    let mut at_sign_seen = false;
    let mut inside_brackets = false;
    let mut password_token_seen = false;
    let mut pointer: isize = 0;

    let remaining = |p: isize| -> &[char] {
        let start = (p + 1).clamp(0, len) as usize;
        &input[start..]
    };

    loop {
        let c: Option<char> = if (0..len).contains(&pointer) {
            Some(input[pointer as usize])
        } else {
            None
        };
        match state {
            // https://url.spec.whatwg.org/#scheme-start-state
            State::SchemeStart => match c {
                Some(c) if c.is_ascii_alphabetic() => {
                    buffer.push(c.to_ascii_lowercase());
                    state = State::Scheme;
                }
                _ if state_override.is_none() => {
                    state = State::NoScheme;
                    pointer -= 1;
                }
                _ => return Err(Failure),
            },
            // https://url.spec.whatwg.org/#scheme-state
            State::Scheme => match c {
                Some(c) if c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.') => {
                    buffer.push(c.to_ascii_lowercase());
                }
                Some(':') => {
                    if state_override.is_some() {
                        let url_special = url.is_special();
                        let buffer_special = is_special_scheme(&buffer);
                        if url_special != buffer_special {
                            return Ok(());
                        }
                        if (url.includes_credentials() || url.port.is_some()) && buffer == "file" {
                            return Ok(());
                        }
                        if url.scheme == "file" && url.host.as_ref().is_some_and(Host::is_empty) {
                            return Ok(());
                        }
                    }
                    url.scheme = std::mem::take(&mut buffer);
                    if state_override.is_some() {
                        if url.port.is_some() && url.port == default_port(&url.scheme) {
                            url.port = None;
                        }
                        return Ok(());
                    }
                    if url.scheme == "file" {
                        state = State::File;
                    } else if url.is_special()
                        && let Some(base) = base
                        && base.scheme == url.scheme
                    {
                        state = State::SpecialRelativeOrAuthority;
                    } else if url.is_special() {
                        state = State::SpecialAuthoritySlashes;
                    } else if remaining(pointer).first() == Some(&'/') {
                        state = State::PathOrAuthority;
                        pointer += 1;
                    } else {
                        url.path = Path::Opaque(String::new());
                        state = State::OpaquePath;
                    }
                }
                _ if state_override.is_none() => {
                    buffer.clear();
                    state = State::NoScheme;
                    pointer = -1;
                }
                _ => return Err(Failure),
            },
            // https://url.spec.whatwg.org/#no-scheme-state
            State::NoScheme => {
                let Some(base) = base else {
                    return Err(Failure);
                };
                let base_opaque = matches!(base.path, Path::Opaque(_));
                if base_opaque && c != Some('#') {
                    return Err(Failure);
                } else if base_opaque {
                    url.scheme = base.scheme.clone();
                    url.path = base.path.clone();
                    url.query = base.query.clone();
                    url.fragment = Some(String::new());
                    state = State::Fragment;
                } else if base.scheme != "file" {
                    state = State::Relative;
                    pointer -= 1;
                } else {
                    state = State::File;
                    pointer -= 1;
                }
            }
            // https://url.spec.whatwg.org/#special-relative-or-authority-state
            State::SpecialRelativeOrAuthority => {
                if c == Some('/') && remaining(pointer).first() == Some(&'/') {
                    state = State::SpecialAuthorityIgnoreSlashes;
                    pointer += 1;
                } else {
                    state = State::Relative;
                    pointer -= 1;
                }
            }
            // https://url.spec.whatwg.org/#path-or-authority-state
            State::PathOrAuthority => {
                if c == Some('/') {
                    state = State::Authority;
                } else {
                    state = State::Path;
                    pointer -= 1;
                }
            }
            // https://url.spec.whatwg.org/#relative-state
            State::Relative => {
                let base = base.ok_or(Failure)?;
                url.scheme = base.scheme.clone();
                if c == Some('/') || (url.is_special() && c == Some('\\')) {
                    state = State::RelativeSlash;
                } else {
                    url.username = base.username.clone();
                    url.password = base.password.clone();
                    url.host = base.host.clone();
                    url.port = base.port;
                    url.path = base.path.clone();
                    url.query = base.query.clone();
                    match c {
                        Some('?') => {
                            url.query = Some(String::new());
                            state = State::Query;
                        }
                        Some('#') => {
                            url.fragment = Some(String::new());
                            state = State::Fragment;
                        }
                        Some(_) => {
                            url.query = None;
                            shorten_path(url);
                            state = State::Path;
                            pointer -= 1;
                        }
                        None => {}
                    }
                }
            }
            // https://url.spec.whatwg.org/#relative-slash-state
            State::RelativeSlash => {
                if url.is_special() && matches!(c, Some('/' | '\\')) {
                    state = State::SpecialAuthorityIgnoreSlashes;
                } else if c == Some('/') {
                    state = State::Authority;
                } else {
                    let base = base.ok_or(Failure)?;
                    url.username = base.username.clone();
                    url.password = base.password.clone();
                    url.host = base.host.clone();
                    url.port = base.port;
                    state = State::Path;
                    pointer -= 1;
                }
            }
            // https://url.spec.whatwg.org/#special-authority-slashes-state
            State::SpecialAuthoritySlashes => {
                if c == Some('/') && remaining(pointer).first() == Some(&'/') {
                    state = State::SpecialAuthorityIgnoreSlashes;
                    pointer += 1;
                } else {
                    state = State::SpecialAuthorityIgnoreSlashes;
                    pointer -= 1;
                }
            }
            // https://url.spec.whatwg.org/#special-authority-ignore-slashes-state
            State::SpecialAuthorityIgnoreSlashes => {
                if !matches!(c, Some('/' | '\\')) {
                    state = State::Authority;
                    pointer -= 1;
                }
            }
            // https://url.spec.whatwg.org/#authority-state
            State::Authority => {
                if c == Some('@') {
                    if at_sign_seen {
                        buffer.insert_str(0, "%40");
                    }
                    at_sign_seen = true;
                    for cp in buffer.chars() {
                        if cp == ':' && !password_token_seen {
                            password_token_seen = true;
                            continue;
                        }
                        let target = if password_token_seen {
                            &mut url.password
                        } else {
                            &mut url.username
                        };
                        percent::encode_char(target, cp, EncodeSet::Userinfo);
                    }
                    buffer.clear();
                } else if matches!(c, None | Some('/' | '?' | '#'))
                    || (url.is_special() && c == Some('\\'))
                {
                    if at_sign_seen && buffer.is_empty() {
                        return Err(Failure);
                    }
                    pointer -= buffer.chars().count() as isize + 1;
                    buffer.clear();
                    state = State::Host;
                } else if let Some(c) = c {
                    buffer.push(c);
                }
            }
            // https://url.spec.whatwg.org/#host-state
            State::Host | State::Hostname => {
                if state_override.is_some() && url.scheme == "file" {
                    pointer -= 1;
                    state = State::FileHost;
                } else if c == Some(':') && !inside_brackets {
                    if buffer.is_empty() {
                        return Err(Failure);
                    }
                    if state_override == Some(State::Hostname) {
                        return Err(Failure);
                    }
                    let host = Host::parse(&buffer, !url.is_special()).map_err(|_| Failure)?;
                    url.host = Some(host);
                    buffer.clear();
                    state = State::Port;
                } else if matches!(c, None | Some('/' | '?' | '#'))
                    || (url.is_special() && c == Some('\\'))
                {
                    pointer -= 1;
                    // Special URLs need a host; a setter may not empty the
                    // host of a URL with credentials or a port.
                    if buffer.is_empty()
                        && (url.is_special()
                            || (state_override.is_some()
                                && (url.includes_credentials() || url.port.is_some())))
                    {
                        return Err(Failure);
                    }
                    let host = if buffer.is_empty() {
                        Host::Empty
                    } else {
                        Host::parse(&buffer, !url.is_special()).map_err(|_| Failure)?
                    };
                    url.host = Some(host);
                    buffer.clear();
                    state = State::PathStart;
                    if state_override.is_some() {
                        return Ok(());
                    }
                } else if let Some(c) = c {
                    if c == '[' {
                        inside_brackets = true;
                    } else if c == ']' {
                        inside_brackets = false;
                    }
                    buffer.push(c);
                }
            }
            // https://url.spec.whatwg.org/#port-state
            State::Port => {
                if let Some(d) = c.filter(char::is_ascii_digit) {
                    buffer.push(d);
                } else if matches!(c, None | Some('/' | '?' | '#'))
                    || (url.is_special() && c == Some('\\'))
                    || state_override.is_some()
                {
                    if !buffer.is_empty() {
                        let digits = buffer.trim_start_matches('0');
                        let port: u32 = if digits.len() > 5 {
                            return Err(Failure);
                        } else if digits.is_empty() {
                            0
                        } else {
                            digits.parse().map_err(|_| Failure)?
                        };
                        let port = u16::try_from(port).map_err(|_| Failure)?;
                        url.port = if default_port(&url.scheme) == Some(port) {
                            None
                        } else {
                            Some(port)
                        };
                        buffer.clear();
                        if state_override.is_some() {
                            return Ok(());
                        }
                    }
                    // An empty port with a state override (a setter
                    // given e.g. "abc") is a failure.
                    if state_override.is_some() {
                        return Err(Failure);
                    }
                    state = State::PathStart;
                    pointer -= 1;
                } else {
                    return Err(Failure);
                }
            }
            // https://url.spec.whatwg.org/#file-state
            State::File => {
                url.scheme = "file".into();
                url.host = Some(Host::Empty);
                if matches!(c, Some('/' | '\\')) {
                    state = State::FileSlash;
                } else if let Some(base) = base.filter(|b| b.scheme == "file") {
                    url.host = base.host.clone();
                    url.path = base.path.clone();
                    url.query = base.query.clone();
                    match c {
                        Some('?') => {
                            url.query = Some(String::new());
                            state = State::Query;
                        }
                        Some('#') => {
                            url.fragment = Some(String::new());
                            state = State::Fragment;
                        }
                        Some(_) => {
                            url.query = None;
                            let rest = &input[pointer as usize..];
                            if !starts_with_windows_drive_letter(rest) {
                                shorten_path(url);
                            } else {
                                url.path = Path::Segments(Vec::new());
                            }
                            state = State::Path;
                            pointer -= 1;
                        }
                        None => {}
                    }
                } else {
                    state = State::Path;
                    pointer -= 1;
                }
            }
            // https://url.spec.whatwg.org/#file-slash-state
            State::FileSlash => {
                if matches!(c, Some('/' | '\\')) {
                    state = State::FileHost;
                } else {
                    if let Some(base) = base.filter(|b| b.scheme == "file") {
                        url.host = base.host.clone();
                        let rest = &input[pointer.clamp(0, len) as usize..];
                        if !starts_with_windows_drive_letter(rest)
                            && let Path::Segments(base_segments) = &base.path
                            && let Some(first) = base_segments.first()
                            && is_normalized_windows_drive_letter(first)
                        {
                            segments(url).push(first.clone());
                        }
                    }
                    state = State::Path;
                    pointer -= 1;
                }
            }
            // https://url.spec.whatwg.org/#file-host-state
            State::FileHost => {
                if matches!(c, None | Some('/' | '\\' | '?' | '#')) {
                    pointer -= 1;
                    let buffer_chars: Vec<char> = buffer.chars().collect();
                    if state_override.is_none() && is_windows_drive_letter(&buffer_chars, false) {
                        // The buffer is reused as the first path segment.
                        state = State::Path;
                    } else if buffer.is_empty() {
                        url.host = Some(Host::Empty);
                        if state_override.is_some() {
                            return Ok(());
                        }
                        state = State::PathStart;
                    } else {
                        let mut host =
                            Host::parse(&buffer, !url.is_special()).map_err(|_| Failure)?;
                        if host == Host::Domain("localhost".into()) {
                            host = Host::Empty;
                        }
                        url.host = Some(host);
                        if state_override.is_some() {
                            return Ok(());
                        }
                        buffer.clear();
                        state = State::PathStart;
                    }
                } else if let Some(c) = c {
                    buffer.push(c);
                }
            }
            // https://url.spec.whatwg.org/#path-start-state
            State::PathStart => {
                if url.is_special() {
                    state = State::Path;
                    if !matches!(c, Some('/' | '\\')) {
                        pointer -= 1;
                    }
                } else if state_override.is_none() && c == Some('?') {
                    url.query = Some(String::new());
                    state = State::Query;
                } else if state_override.is_none() && c == Some('#') {
                    url.fragment = Some(String::new());
                    state = State::Fragment;
                } else if c.is_some() {
                    state = State::Path;
                    if c != Some('/') {
                        pointer -= 1;
                    }
                } else if state_override.is_some() && url.host.is_none() {
                    segments(url).push(String::new());
                }
            }
            // https://url.spec.whatwg.org/#path-state
            State::Path => {
                let slash = c == Some('/') || (url.is_special() && c == Some('\\'));
                if c.is_none()
                    || slash
                    || (state_override.is_none() && matches!(c, Some('?' | '#')))
                {
                    if is_double_dot(&buffer) {
                        shorten_path(url);
                        if !slash {
                            segments(url).push(String::new());
                        }
                    } else if is_single_dot(&buffer) {
                        if !slash {
                            segments(url).push(String::new());
                        }
                    } else {
                        let is_file = url.scheme == "file";
                        let segs = segments(url);
                        let chars: Vec<char> = buffer.chars().collect();
                        if is_file && segs.is_empty() && is_windows_drive_letter(&chars, false) {
                            buffer = format!("{}:", chars[0]);
                        }
                        segs.push(std::mem::take(&mut buffer));
                    }
                    buffer.clear();
                    if c == Some('?') {
                        url.query = Some(String::new());
                        state = State::Query;
                    }
                    if c == Some('#') {
                        url.fragment = Some(String::new());
                        state = State::Fragment;
                    }
                } else if let Some(c) = c {
                    percent::encode_char(&mut buffer, c, EncodeSet::Path);
                }
            }
            // https://url.spec.whatwg.org/#cannot-be-a-base-url-path-state
            State::OpaquePath => {
                let Path::Opaque(path) = &mut url.path else {
                    return Err(Failure);
                };
                match c {
                    Some('?') => {
                        url.query = Some(String::new());
                        state = State::Query;
                    }
                    Some('#') => {
                        url.fragment = Some(String::new());
                        state = State::Fragment;
                    }
                    Some(' ') => {
                        if matches!(remaining(pointer).first(), Some('?' | '#')) {
                            path.push_str("%20");
                        } else {
                            path.push(' ');
                        }
                    }
                    Some(c) => percent::encode_char(path, c, EncodeSet::C0Control),
                    None => {}
                }
            }
            // https://url.spec.whatwg.org/#query-state
            State::Query => {
                if (state_override.is_none() && c == Some('#')) || c.is_none() {
                    let set = if url.is_special() {
                        EncodeSet::SpecialQuery
                    } else {
                        EncodeSet::Query
                    };
                    // The encoding override applies to special URLs other
                    // than ws: and wss: (and only matters for non-ASCII).
                    let encoder = encoding.filter(|_| {
                        url.is_special()
                            && !matches!(url.scheme.as_str(), "ws" | "wss")
                            && !buffer.is_ascii()
                    });
                    let query = url.query.get_or_insert_with(String::new);
                    match encoder {
                        Some(encode) => query.push_str(&percent::percent_encode_bytes(
                            &encode(&buffer),
                            set,
                            false,
                        )),
                        None => {
                            for ch in buffer.chars() {
                                percent::encode_char(query, ch, set);
                            }
                        }
                    }
                    buffer.clear();
                    if c == Some('#') {
                        url.fragment = Some(String::new());
                        state = State::Fragment;
                    }
                } else if let Some(c) = c {
                    buffer.push(c);
                }
            }
            // https://url.spec.whatwg.org/#fragment-state
            State::Fragment => {
                if let Some(c) = c {
                    let fragment = url.fragment.get_or_insert_with(String::new);
                    percent::encode_char(fragment, c, EncodeSet::Fragment);
                }
            }
        }
        if pointer >= len {
            break;
        }
        pointer += 1;
    }
    Ok(())
}
