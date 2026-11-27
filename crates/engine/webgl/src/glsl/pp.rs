//! Lexer and preprocessor (GLSL ES 1.00 §3.3–3.4, GLSL ES 3.00 §3.4).
//!
//! The source is split into lines (comments removed, `\` continuations
//! joined), directives are executed and the remaining text is tokenized and
//! macro-expanded. Expansion works on runs of consecutive text lines, so
//! function-like macro invocations may span lines.

use std::collections::{HashMap, HashSet};

use super::Diag;

/// Maximum number of tokens after macro expansion.
const MAX_TOKENS: usize = 1 << 20;
/// Maximum nesting of `#if` groups.
const MAX_IF_DEPTH: usize = 64;
/// Maximum nesting of macro expansions.
const MAX_EXPANSION_DEPTH: usize = 64;

/// A token.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Tok {
    Ident(String),
    /// An integer literal as written (decimal, octal or hex, optional `u`).
    Int(String),
    /// A floating-point literal as written.
    Float(String),
    Punct(&'static str),
}

/// A token with the line it came from.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Token {
    pub(crate) tok: Tok,
    pub(crate) line: u32,
}

impl Token {
    pub(crate) fn is(&self, p: &str) -> bool {
        matches!(&self.tok, Tok::Punct(q) if *q == p)
    }
    pub(crate) fn ident(&self) -> Option<&str> {
        match &self.tok {
            Tok::Ident(s) => Some(s),
            _ => None,
        }
    }
}

const PUNCTS: &[&str] = &[
    "<<=", ">>=", "++", "--", "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "^^", "+=", "-=",
    "*=", "/=", "%=", "&=", "|=", "^=", "##", "(", ")", "[", "]", "{", "}", ".", ",", "+", "-",
    "!", "~", "*", "/", "%", "<", ">", "&", "^", "|", "?", ":", "=", ";", "#",
];

/// Result of preprocessing.
#[derive(Debug)]
pub(crate) struct Preprocessed {
    pub(crate) tokens: Vec<Token>,
    /// 100 or 300.
    pub(crate) version: u32,
    /// Extensions named in `#extension … : enable|require|warn`.
    pub(crate) extensions: HashSet<String>,
}

#[derive(Clone, Debug)]
struct Macro {
    params: Option<Vec<String>>,
    body: Vec<Token>,
}

/// Removes comments (keeping newlines) and joins `\` continued lines.
/// Returns the logical lines with their 1-based starting line numbers.
fn logical_lines(src: &str, diag: &mut Diag) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_line = 1u32;
    let mut line = 1u32;
    let b = src.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut closed = false;
            while i < b.len() {
                if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                    i += 2;
                    closed = true;
                    break;
                }
                if b[i] == b'\n' {
                    // Keep line numbering: a comment spanning lines ends the
                    // logical line here, like a newline would.
                    out.push((cur_line, std::mem::take(&mut cur)));
                    line += 1;
                    cur_line = line;
                }
                i += 1;
            }
            if !closed {
                diag.error(line, "unterminated comment");
            }
            cur.push(' ');
            continue;
        }
        if c == b'\\'
            && (b.get(i + 1) == Some(&b'\n')
                || (b.get(i + 1) == Some(&b'\r') && b.get(i + 2) == Some(&b'\n')))
        {
            i += if b[i + 1] == b'\r' { 3 } else { 2 };
            line += 1;
            continue;
        }
        if c == b'\n' {
            out.push((cur_line, std::mem::take(&mut cur)));
            line += 1;
            cur_line = line;
            i += 1;
            continue;
        }
        if c == b'\r' {
            i += 1;
            continue;
        }
        // Copy one UTF-8 character.
        let len = utf8_len(c);
        let end = (i + len).min(b.len());
        cur.push_str(std::str::from_utf8(&b[i..end]).unwrap_or("\u{FFFD}"));
        i = end;
    }
    out.push((cur_line, cur));
    out
}

fn utf8_len(c: u8) -> usize {
    match c {
        0..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

/// Tokenizes one logical line.
pub(crate) fn tokenize(text: &str, line: u32, diag: &mut Diag) -> Vec<Token> {
    let b = text.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() {
        let c = b[i];
        if c == b' ' || c == b'\t' || c == 0x0b || c == 0x0c {
            i += 1;
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            let s = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push(Token {
                tok: Tok::Ident(text[s..i].to_string()),
                line,
            });
            continue;
        }
        if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
            let s = i;
            let mut float = false;
            if c == b'0' && matches!(b.get(i + 1), Some(b'x' | b'X')) {
                i += 2;
                while i < b.len() && b[i].is_ascii_hexdigit() {
                    i += 1;
                }
            } else {
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                if i < b.len() && b[i] == b'.' {
                    float = true;
                    i += 1;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
                    let save = i;
                    i += 1;
                    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
                        i += 1;
                    }
                    if i < b.len() && b[i].is_ascii_digit() {
                        float = true;
                        while i < b.len() && b[i].is_ascii_digit() {
                            i += 1;
                        }
                    } else {
                        i = save;
                    }
                }
            }
            let suffix = if float { *b"fF" } else { *b"uU" };
            if i < b.len() && suffix.contains(&b[i]) {
                i += 1;
            }
            let lit = text[s..i].to_string();
            if i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                diag.error(line, &format!("invalid number suffix after '{lit}'"));
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                continue;
            }
            out.push(Token {
                tok: if float {
                    Tok::Float(lit)
                } else {
                    Tok::Int(lit)
                },
                line,
            });
            continue;
        }
        let rest = &text[i..];
        if let Some(p) = PUNCTS.iter().find(|p| rest.starts_with(**p)) {
            out.push(Token {
                tok: Tok::Punct(p),
                line,
            });
            i += p.len();
            continue;
        }
        let ch = rest.chars().next().unwrap_or('?');
        diag.error(
            line,
            &format!("invalid character '{}'", ch.escape_default()),
        );
        i += ch.len_utf8();
    }
    out
}

struct Cond {
    /// This group's text is being emitted.
    active: bool,
    /// Some branch of this `#if` chain was taken already.
    taken: bool,
    /// The enclosing group is active.
    parent: bool,
    seen_else: bool,
}

/// Runs the preprocessor. `predefined` are object-like macros (name, value)
/// added after the built-in ones (`GL_ES`, `__VERSION__`, …).
pub(crate) fn preprocess(src: &str, predefined: &[(&str, &str)], diag: &mut Diag) -> Preprocessed {
    let lines = logical_lines(src, diag);
    let mut macros: HashMap<String, Macro> = HashMap::new();
    let mut version = 100;
    // #version must come before anything else except whitespace/comments.
    let mut first_content = true;
    let mut conds: Vec<Cond> = Vec::new();
    let mut pending: Vec<Token> = Vec::new();
    let mut out: Vec<Token> = Vec::new();
    let mut extensions = HashSet::new();
    let mut line_offset: i64 = 0;
    let mut defined_builtins = false;

    let define_builtins = |macros: &mut HashMap<String, Macro>, version: u32| {
        let mut obj = |n: &str, v: &str| {
            let body = tokenize(v, 0, &mut Diag::default());
            macros.insert(n.to_string(), Macro { params: None, body });
        };
        obj("GL_ES", "1");
        obj("__VERSION__", &version.to_string());
        obj("GL_FRAGMENT_PRECISION_HIGH", "1");
        for (n, v) in predefined {
            obj(n, v);
        }
    };

    for (num, text) in &lines {
        let line = (*num as i64 + line_offset).max(0) as u32;
        let trimmed = text.trim_start();
        let active = conds.last().is_none_or(|c| c.active);
        if let Some(directive) = trimmed.strip_prefix('#') {
            // Flush pending text before a directive changes macros.
            if !pending.is_empty() {
                expand_into(&mut out, std::mem::take(&mut pending), &macros, diag);
            }
            let toks = tokenize(directive, line, diag);
            let name = toks.first().and_then(|t| t.ident()).unwrap_or("");
            match name {
                "if" | "ifdef" | "ifndef" => {
                    if conds.len() >= MAX_IF_DEPTH {
                        diag.error(line, "#if nesting too deep");
                        conds.push(Cond {
                            active: false,
                            taken: true,
                            parent: false,
                            seen_else: false,
                        });
                        continue;
                    }
                    let value = if !active {
                        false
                    } else if name == "if" {
                        eval_if(&toks[1..], &macros, line, diag)
                    } else {
                        let id = toks.get(1).and_then(|t| t.ident());
                        match id {
                            Some(id) => macros.contains_key(id) == (name == "ifdef"),
                            None => {
                                diag.error(line, &format!("#{name} needs a macro name"));
                                false
                            }
                        }
                    };
                    conds.push(Cond {
                        active: active && value,
                        taken: value,
                        parent: active,
                        seen_else: false,
                    });
                }
                "elif" => match conds.last_mut() {
                    Some(c) if !c.seen_else => {
                        let parent = c.parent;
                        let taken = c.taken;
                        let v = if parent && !taken {
                            eval_if(&toks[1..], &macros, line, diag)
                        } else {
                            false
                        };
                        let c = conds.last_mut().expect("checked");
                        c.active = parent && !taken && v;
                        c.taken |= v;
                    }
                    _ => diag.error(line, "#elif without #if"),
                },
                "else" => match conds.last_mut() {
                    Some(c) if !c.seen_else => {
                        c.active = c.parent && !c.taken;
                        c.taken = true;
                        c.seen_else = true;
                    }
                    _ => diag.error(line, "#else without #if"),
                },
                "endif" => {
                    if conds.pop().is_none() {
                        diag.error(line, "#endif without #if");
                    }
                }
                _ if !active => {}
                "" => {}
                "version" => {
                    if !first_content {
                        diag.error(line, "#version must occur before anything else");
                    }
                    let v = toks.get(1).map(|t| t.tok.clone());
                    let es = toks.get(2).and_then(|t| t.ident());
                    match (v, es) {
                        (Some(Tok::Int(v)), None) if v == "100" => version = 100,
                        (Some(Tok::Int(v)), Some("es")) if v == "300" => version = 300,
                        _ => diag.error(line, "unsupported #version (only 100 and 300 es)"),
                    }
                }
                "define" => define(&toks[1..], &mut macros, line, diag),
                "undef" => match toks.get(1).and_then(|t| t.ident()) {
                    Some(n) if n.starts_with("GL_") || n.starts_with("__") => {
                        diag.error(line, &format!("cannot undefine '{n}'"))
                    }
                    Some(n) => {
                        macros.remove(n);
                    }
                    None => diag.error(line, "#undef needs a macro name"),
                },
                "extension" => {
                    // #extension name : behavior
                    let ext = toks.get(1).and_then(|t| t.ident()).map(str::to_string);
                    let behavior = toks.get(3).and_then(|t| t.ident()).unwrap_or("");
                    match ext {
                        Some(e) if toks.get(2).is_some_and(|t| t.is(":")) => {
                            if !matches!(behavior, "enable" | "require" | "warn" | "disable") {
                                diag.error(
                                    line,
                                    &format!("invalid extension behavior '{behavior}'"),
                                );
                            } else if behavior != "disable" {
                                extensions.insert(e);
                            }
                        }
                        _ => diag.error(line, "malformed #extension"),
                    }
                }
                "pragma" => {}
                "line" => {
                    let rest = expand(toks[1..].to_vec(), &macros, diag);
                    if let Some(Token {
                        tok: Tok::Int(n), ..
                    }) = rest.first()
                    {
                        if let Some(n) = parse_int(n) {
                            // The next line gets number n.
                            line_offset = n as i64 - (*num as i64 + 1);
                        }
                    } else {
                        diag.error(line, "malformed #line");
                    }
                }
                "error" => diag.error(
                    line,
                    &format!("#error{}", &directive[5.min(directive.len())..]),
                ),
                other => diag.error(line, &format!("unknown directive '#{other}'")),
            }
            if !name.is_empty() {
                if first_content && !defined_builtins {
                    define_builtins(&mut macros, version);
                    defined_builtins = true;
                }
                first_content = false;
            }
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        if first_content {
            first_content = false;
        }
        if !defined_builtins {
            define_builtins(&mut macros, version);
            defined_builtins = true;
        }
        if !active {
            continue;
        }
        let toks = tokenize(text, line, diag);
        pending.extend(toks);
        if pending.len() > MAX_TOKENS {
            diag.error(line, "shader too long");
            break;
        }
    }
    if !pending.is_empty() {
        expand_into(&mut out, pending, &macros, diag);
    }
    if !conds.is_empty() {
        diag.error(lines.last().map_or(0, |l| l.0), "unterminated #if");
    }
    if out.len() > MAX_TOKENS {
        diag.error(0, "shader too long after macro expansion");
        out.truncate(MAX_TOKENS);
    }
    Preprocessed {
        tokens: out,
        version,
        extensions,
    }
}

fn define(toks: &[Token], macros: &mut HashMap<String, Macro>, line: u32, diag: &mut Diag) {
    let Some(name) = toks.first().and_then(|t| t.ident()) else {
        diag.error(line, "#define needs a macro name");
        return;
    };
    if name.starts_with("GL_") || name.contains("__") {
        diag.error(line, &format!("macro name '{name}' is reserved"));
        return;
    }
    // Function-like only when '(' immediately follows: the tokenizer drops
    // whitespace, so compare positions in a re-tokenization is impossible;
    // GLSL sources practically never write `#define F (x)` meaning an
    // object-like macro whose body starts with '(' *and* a parameter list,
    // so a '(' followed by identifiers/commas and ')' is a parameter list.
    let mut params = None;
    let mut body_start = 1;
    if toks.get(1).is_some_and(|t| t.is("(")) && is_param_list(&toks[1..]) {
        let mut ps = Vec::new();
        let mut i = 2;
        while i < toks.len() && !toks[i].is(")") {
            if let Some(p) = toks[i].ident() {
                ps.push(p.to_string());
            }
            i += 1;
        }
        params = Some(ps);
        body_start = i + 1;
    }
    let body = toks.get(body_start..).unwrap_or(&[]).to_vec();
    let m = Macro { params, body };
    if let Some(old) = macros.get(name)
        && (old.params != m.params
            || old
                .body
                .iter()
                .map(|t| &t.tok)
                .ne(m.body.iter().map(|t| &t.tok)))
    {
        diag.error(line, &format!("macro '{name}' redefined"));
    }
    macros.insert(name.to_string(), m);
}

fn is_param_list(toks: &[Token]) -> bool {
    // toks[0] is '('.
    let mut want_ident = true;
    for (i, t) in toks.iter().enumerate().skip(1) {
        if t.is(")") {
            return i == 1 || !want_ident;
        }
        if want_ident {
            if t.ident().is_none() {
                return false;
            }
        } else if !t.is(",") {
            return false;
        }
        want_ident = !want_ident;
    }
    false
}

fn expand_into(
    out: &mut Vec<Token>,
    toks: Vec<Token>,
    macros: &HashMap<String, Macro>,
    diag: &mut Diag,
) {
    let e = expand(toks, macros, diag);
    out.extend(e);
}

/// Macro-expands `toks`.
fn expand(toks: Vec<Token>, macros: &HashMap<String, Macro>, diag: &mut Diag) -> Vec<Token> {
    let mut out = Vec::with_capacity(toks.len());
    let mut active = Vec::new();
    expand_rec(&toks, macros, &mut active, &mut out, diag, 0);
    out
}

fn expand_rec(
    toks: &[Token],
    macros: &HashMap<String, Macro>,
    active: &mut Vec<String>,
    out: &mut Vec<Token>,
    diag: &mut Diag,
    depth: usize,
) {
    if depth > MAX_EXPANSION_DEPTH {
        diag.error(
            toks.first().map_or(0, |t| t.line),
            "macro expansion too deep",
        );
        return;
    }
    let mut i = 0;
    while i < toks.len() {
        if out.len() > MAX_TOKENS {
            diag.error(toks[i].line, "macro expansion too long");
            return;
        }
        let t = &toks[i];
        let Some(name) = t.ident() else {
            out.push(t.clone());
            i += 1;
            continue;
        };
        if name == "__LINE__" {
            out.push(Token {
                tok: Tok::Int(t.line.to_string()),
                line: t.line,
            });
            i += 1;
            continue;
        }
        if name == "__FILE__" {
            out.push(Token {
                tok: Tok::Int("0".into()),
                line: t.line,
            });
            i += 1;
            continue;
        }
        let Some(m) = macros.get(name) else {
            out.push(t.clone());
            i += 1;
            continue;
        };
        if active.iter().any(|a| a == name) {
            out.push(t.clone());
            i += 1;
            continue;
        }
        let line = t.line;
        match &m.params {
            None => {
                active.push(name.to_string());
                let body: Vec<Token> = m
                    .body
                    .iter()
                    .map(|b| Token {
                        tok: b.tok.clone(),
                        line,
                    })
                    .collect();
                let body = paste(&body);
                expand_rec(&body, macros, active, out, diag, depth + 1);
                active.pop();
                i += 1;
            }
            Some(params) => {
                if !toks.get(i + 1).is_some_and(|t| t.is("(")) {
                    out.push(t.clone());
                    i += 1;
                    continue;
                }
                // Collect arguments.
                let mut args: Vec<Vec<Token>> = vec![Vec::new()];
                let mut level = 0;
                let mut j = i + 2;
                let mut closed = false;
                while j < toks.len() {
                    let a = &toks[j];
                    if a.is("(") {
                        level += 1;
                    } else if a.is(")") {
                        if level == 0 {
                            closed = true;
                            break;
                        }
                        level -= 1;
                    } else if a.is(",") && level == 0 {
                        args.push(Vec::new());
                        j += 1;
                        continue;
                    }
                    args.last_mut().expect("non-empty").push(a.clone());
                    j += 1;
                }
                if !closed {
                    diag.error(line, &format!("unterminated invocation of macro '{name}'"));
                    return;
                }
                if params.is_empty() && args.len() == 1 && args[0].is_empty() {
                    args.clear();
                }
                if args.len() != params.len() {
                    diag.error(
                        line,
                        &format!(
                            "macro '{name}' expects {} arguments, got {}",
                            params.len(),
                            args.len()
                        ),
                    );
                    i = j + 1;
                    continue;
                }
                // Arguments are fully expanded before substitution.
                let expanded: Vec<Vec<Token>> = args
                    .iter()
                    .map(|a| {
                        let mut o = Vec::new();
                        expand_rec(a, macros, active, &mut o, diag, depth + 1);
                        o
                    })
                    .collect();
                let mut body = Vec::new();
                for b in &m.body {
                    if let Some(id) = b.ident()
                        && let Some(k) = params.iter().position(|p| p == id)
                    {
                        body.extend(expanded[k].iter().map(|t| Token {
                            tok: t.tok.clone(),
                            line,
                        }));
                        continue;
                    }
                    body.push(Token {
                        tok: b.tok.clone(),
                        line,
                    });
                }
                let body = paste(&body);
                active.push(name.to_string());
                expand_rec(&body, macros, active, out, diag, depth + 1);
                active.pop();
                i = j + 1;
            }
        }
    }
}

/// Applies `##` token pasting (identifiers and numbers only).
fn paste(toks: &[Token]) -> Vec<Token> {
    if !toks.iter().any(|t| t.is("##")) {
        return toks.to_vec();
    }
    let mut out: Vec<Token> = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        if toks[i].is("##") && !out.is_empty() && i + 1 < toks.len() {
            let left = out.pop().expect("non-empty");
            let text = format!("{}{}", tok_text(&left.tok), tok_text(&toks[i + 1].tok));
            let mut d = Diag::default();
            let mut t = tokenize(&text, left.line, &mut d);
            if t.len() == 1 {
                out.push(t.remove(0));
            } else {
                out.push(left);
                out.push(toks[i + 1].clone());
            }
            i += 2;
            continue;
        }
        out.push(toks[i].clone());
        i += 1;
    }
    out
}

pub(crate) fn tok_text(t: &Tok) -> &str {
    match t {
        Tok::Ident(s) | Tok::Int(s) | Tok::Float(s) => s,
        Tok::Punct(p) => p,
    }
}

/// Parses an integer literal (decimal, octal, hex; `u` suffix ignored).
pub(crate) fn parse_int(s: &str) -> Option<u64> {
    let s = s.trim_end_matches(['u', 'U']);
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).ok()
    } else if s.len() > 1 && s.starts_with('0') {
        u64::from_str_radix(&s[1..], 8).ok()
    } else {
        s.parse().ok()
    }
}

/// Evaluates a `#if`/`#elif` expression.
fn eval_if(toks: &[Token], macros: &HashMap<String, Macro>, line: u32, diag: &mut Diag) -> bool {
    // Replace `defined X` / `defined(X)` before expansion.
    let mut pre = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        if toks[i].ident() == Some("defined") {
            let (name, skip) = if toks.get(i + 1).is_some_and(|t| t.is("(")) {
                (
                    toks.get(i + 2).and_then(|t| t.ident()),
                    if toks.get(i + 3).is_some_and(|t| t.is(")")) {
                        4
                    } else {
                        0
                    },
                )
            } else {
                (toks.get(i + 1).and_then(|t| t.ident()), 2)
            };
            match (name, skip) {
                (Some(n), s) if s > 0 => {
                    let v = if macros.contains_key(n) { "1" } else { "0" };
                    pre.push(Token {
                        tok: Tok::Int(v.into()),
                        line,
                    });
                    i += s;
                    continue;
                }
                _ => {
                    diag.error(line, "malformed 'defined'");
                    return false;
                }
            }
        }
        pre.push(toks[i].clone());
        i += 1;
    }
    let toks = expand(pre, macros, diag);
    let mut p = IfParser {
        toks: &toks,
        pos: 0,
        error: None,
    };
    let v = p.expr(0, 0);
    if p.error.is_none() && p.pos != toks.len() {
        p.error = Some("unexpected token in #if expression".into());
    }
    if let Some(e) = p.error {
        diag.error(line, &e);
        return false;
    }
    v != 0
}

struct IfParser<'a> {
    toks: &'a [Token],
    pos: usize,
    error: Option<String>,
}

impl IfParser<'_> {
    fn peek(&self) -> Option<&Token> {
        self.toks.get(self.pos)
    }
    fn fail(&mut self, msg: &str) -> i64 {
        if self.error.is_none() {
            self.error = Some(msg.to_string());
        }
        0
    }
    fn primary(&mut self, depth: u32) -> i64 {
        if depth > 64 {
            return self.fail("#if expression too deep");
        }
        let Some(t) = self.peek().cloned() else {
            return self.fail("missing expression in #if");
        };
        self.pos += 1;
        match &t.tok {
            Tok::Int(s) => match parse_int(s) {
                Some(v) => v as i64,
                None => self.fail("invalid integer in #if"),
            },
            Tok::Punct("(") => {
                let v = self.expr(0, depth + 1);
                if self.peek().is_some_and(|t| t.is(")")) {
                    self.pos += 1;
                } else {
                    return self.fail("missing ')' in #if");
                }
                v
            }
            Tok::Punct("!") => (self.primary(depth + 1) == 0) as i64,
            Tok::Punct("~") => !self.primary(depth + 1),
            Tok::Punct("-") => self.primary(depth + 1).wrapping_neg(),
            Tok::Punct("+") => self.primary(depth + 1),
            Tok::Ident(n) => {
                let n = n.clone();
                self.fail(&format!("'{n}' : undefined identifier in #if"))
            }
            _ => self.fail("invalid token in #if expression"),
        }
    }
    fn expr(&mut self, min_prec: u8, depth: u32) -> i64 {
        let mut lhs = self.primary(depth);
        loop {
            let Some(Token {
                tok: Tok::Punct(op),
                ..
            }) = self.peek()
            else {
                break;
            };
            let op = *op;
            let prec = match op {
                "||" => 1,
                "&&" => 2,
                "|" => 3,
                "^" => 4,
                "&" => 5,
                "==" | "!=" => 6,
                "<" | ">" | "<=" | ">=" => 7,
                "<<" | ">>" => 8,
                "+" | "-" => 9,
                "*" | "/" | "%" => 10,
                _ => break,
            };
            if prec < min_prec || prec == 0 {
                break;
            }
            self.pos += 1;
            let rhs = self.expr(prec + 1, depth + 1);
            lhs = match op {
                "||" => (lhs != 0 || rhs != 0) as i64,
                "&&" => (lhs != 0 && rhs != 0) as i64,
                "|" => lhs | rhs,
                "^" => lhs ^ rhs,
                "&" => lhs & rhs,
                "==" => (lhs == rhs) as i64,
                "!=" => (lhs != rhs) as i64,
                "<" => (lhs < rhs) as i64,
                ">" => (lhs > rhs) as i64,
                "<=" => (lhs <= rhs) as i64,
                ">=" => (lhs >= rhs) as i64,
                "<<" => lhs.wrapping_shl(rhs as u32),
                ">>" => lhs.wrapping_shr(rhs as u32),
                "+" => lhs.wrapping_add(rhs),
                "-" => lhs.wrapping_sub(rhs),
                "*" => lhs.wrapping_mul(rhs),
                "/" | "%" if rhs == 0 => self.fail("division by zero in #if"),
                "/" => lhs.wrapping_div(rhs),
                _ => lhs.wrapping_rem(rhs),
            };
        }
        lhs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pp(src: &str) -> (String, Diag) {
        let mut d = Diag::default();
        let p = preprocess(src, &[], &mut d);
        let s: Vec<&str> = p.tokens.iter().map(|t| tok_text(&t.tok)).collect();
        (s.join(" "), d)
    }

    #[test]
    fn defines_and_conditionals() {
        let (s, d) = pp(
            "#define N 3\n#define F(a, b) ((a) * (b))\n#if N > 2 && defined(N)\nint x = F(N, 2);\n#else\nint y;\n#endif\n",
        );
        assert!(d.ok(), "{}", d.log());
        assert_eq!(s, "int x = ( ( 3 ) * ( 2 ) ) ;");
    }

    #[test]
    fn multiline_invocation_and_nesting() {
        let (s, d) = pp(
            "#define SQ(x) (x*x)\nfloat a = SQ(\n 2.0 );\n#ifdef NOPE\n#if garbage(\n#endif\n#endif\n",
        );
        assert!(d.ok(), "{}", d.log());
        assert_eq!(s, "float a = ( 2.0 * 2.0 ) ;");
    }

    #[test]
    fn version_and_errors() {
        let mut d = Diag::default();
        let p = preprocess("#version 300 es\nprecision highp float;", &[], &mut d);
        assert_eq!(p.version, 300);
        assert!(d.ok());
        let (_, d) = pp("void main(){}\n#version 300 es\n");
        assert!(!d.ok());
        let (_, d) = pp("#if UNDEFINED_THING\n#endif\n");
        assert!(!d.ok());
        let (_, d) = pp("#if 1\n");
        assert!(!d.ok());
        let (_, d) = pp("#define A A B\nA\n");
        assert!(d.ok(), "self-reference must not loop");
    }

    #[test]
    fn line_numbers_survive_comments() {
        let mut d = Diag::default();
        let p = preprocess("/* a\n b */ int\n// c\nx;", &[], &mut d);
        assert_eq!(p.tokens[0].line, 2);
        assert_eq!(p.tokens[1].line, 4);
    }
}
