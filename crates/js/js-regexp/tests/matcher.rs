//! Matcher tests (ECMA-262 §22.2.2 semantics) through the public API.

use oxide_js_regexp::{Flags, MatchLimit, Regex};

fn u16s(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn compile(p: &str, f: &str) -> Regex {
    Regex::new(&u16s(p), Flags::parse(f).unwrap())
        .unwrap_or_else(|e| panic!("/{p}/{f} failed to compile: {e}"))
}

/// `exec` returning the captured substrings.
fn exec(p: &str, f: &str, s: &str) -> Option<Vec<Option<String>>> {
    let re = compile(p, f);
    let input = u16s(s);
    let mut budget = 10_000_000;
    let m = re.find_from(&input, 0, &mut budget).expect("budget")?;
    Some(
        m.iter()
            .map(|c| c.map(|(a, b)| String::from_utf16_lossy(&input[a..b])))
            .collect(),
    )
}

/// Whole-match substring, or `None`.
fn m0(p: &str, f: &str, s: &str) -> Option<String> {
    exec(p, f, s).and_then(|v| v[0].clone())
}

/// Captures as `&str` options for compact assertions.
fn caps(p: &str, f: &str, s: &str) -> Vec<Option<String>> {
    exec(p, f, s).unwrap_or_else(|| panic!("/{p}/{f} did not match {s:?}"))
}

fn sv(v: &[Option<&str>]) -> Vec<Option<String>> {
    v.iter().map(|x| x.map(str::to_owned)).collect()
}

#[test]
fn literals_and_alternation() {
    assert_eq!(m0("abc", "", "xxabcxx").as_deref(), Some("abc"));
    assert_eq!(m0("abd|abc", "", "abc").as_deref(), Some("abc"));
    assert_eq!(m0("a|ab", "", "abc").as_deref(), Some("a"));
    assert_eq!(m0("", "", "abc").as_deref(), Some(""));
    assert_eq!(m0("x", "", "abc"), None);
    assert_eq!(
        m0("((a)|(ab))((c)|(bc))", "", "abc").as_deref(),
        Some("abc")
    );
    assert_eq!(
        caps("((a)|(ab))((c)|(bc))", "", "abc"),
        sv(&[
            Some("abc"),
            Some("a"),
            Some("a"),
            None,
            Some("bc"),
            None,
            Some("bc")
        ])
    );
}

#[test]
fn quantifiers() {
    assert_eq!(m0("a[a-z]{2,4}", "", "abcdefghi").as_deref(), Some("abcde"));
    assert_eq!(m0("a[a-z]{2,4}?", "", "abcdefghi").as_deref(), Some("abc"));
    assert_eq!(
        caps("(aa|aabaac|ba|b|c)*", "", "aabaac"),
        sv(&[Some("aaba"), Some("ba")])
    );
    assert_eq!(m0("a*", "", "baaa").as_deref(), Some(""));
    assert_eq!(m0("a+", "", "baaa").as_deref(), Some("aaa"));
    assert_eq!(m0("a+?", "", "baaa").as_deref(), Some("a"));
    assert_eq!(m0("a{3}", "", "aaaa").as_deref(), Some("aaa"));
    assert_eq!(m0("a{3,}", "", "aaaaa").as_deref(), Some("aaaaa"));
    assert_eq!(m0("a{0}b", "", "ab").as_deref(), Some("b"));
    assert_eq!(m0("(?:ab)+?c", "", "ababc").as_deref(), Some("ababc"));
    assert_eq!(m0("x*?y", "", "xxxy").as_deref(), Some("xxxy"));
    assert_eq!(m0("a.*b", "", "a1b2b3").as_deref(), Some("a1b2b"));
    assert_eq!(m0("a.*?b", "", "a1b2b3").as_deref(), Some("a1b"));
    assert_eq!(m0("(?:a|b)*c", "", "ababc").as_deref(), Some("ababc"));
    assert_eq!(m0("(?:a|b){2}c", "", "ababc").as_deref(), Some("abc"));
    // Huge counts are fine.
    assert_eq!(m0("a{0,4294967295}", "", "aaa").as_deref(), Some("aaa"));
    assert_eq!(m0("a{99999999999999999999}", "", "aaa"), None);
}

#[test]
fn spec_examples() {
    // §22.2.2.3.1 notes.
    assert_eq!(
        caps("(z)((a+)?(b+)?(c))*", "", "zaacbbbcac"),
        sv(&[
            Some("zaacbbbcac"),
            Some("z"),
            Some("ac"),
            Some("a"),
            None,
            Some("c")
        ])
    );
    assert_eq!(caps("(a*)*", "", "b"), sv(&[Some(""), None]));
    assert_eq!(caps("(a*)b\\1+", "", "baaaac"), sv(&[Some("b"), Some("")]));
    // §22.2.2.4 notes.
    assert_eq!(
        caps("(?=(a+))", "", "baaabac"),
        sv(&[Some(""), Some("aaa")])
    );
    assert_eq!(
        caps("(?=(a+))a*b\\1", "", "baaabac"),
        sv(&[Some("aba"), Some("a")])
    );
    assert_eq!(
        caps("(.*?)a(?!(a+)b\\2c)\\2(.*)", "", "baaabaac"),
        sv(&[Some("baaabaac"), Some("ba"), None, Some("abaac")])
    );
}

#[test]
fn empty_check() {
    assert_eq!(caps("(a?)*", "", "aa"), sv(&[Some("aa"), Some("a")]));
    assert_eq!(caps("(a*)?", "", "b"), sv(&[Some(""), None]));
    assert_eq!(caps("(?:a|())*", "", "aab"), sv(&[Some("aa"), None]));
    assert_eq!(caps("(a|)+", "", "aab"), sv(&[Some("aa"), Some("a")]));
    assert_eq!(caps("(?:(a)|b)*", "", "ab"), sv(&[Some("ab"), None]));
    assert_eq!(
        caps("(?:(a)|(b))+", "", "ab"),
        sv(&[Some("ab"), None, Some("b")])
    );
    assert_eq!(caps("(a|b)*?c", "", "abc"), sv(&[Some("abc"), Some("b")]));
    assert_eq!(caps("(){2}", "", "x"), sv(&[Some(""), Some("")]));
}

#[test]
fn anchors_and_boundaries() {
    assert_eq!(m0("^b", "", "a\nb"), None);
    assert_eq!(m0("^b", "m", "a\nb").as_deref(), Some("b"));
    assert_eq!(m0("a$", "", "a\nb"), None);
    assert_eq!(m0("a$", "m", "a\nb").as_deref(), Some("a"));
    assert_eq!(m0("a$", "m", "a\u{2028}b").as_deref(), Some("a"));
    assert_eq!(m0("\\bfoo\\b", "", "a foo b").as_deref(), Some("foo"));
    assert_eq!(m0("\\bfoo\\b", "", "afoo b"), None);
    assert_eq!(m0("\\Boo\\B", "", "foob").as_deref(), Some("oo"));
    assert_eq!(m0("^$", "", "").as_deref(), Some(""));
    assert_eq!(m0("(?m:^b)", "", "a\nb").as_deref(), Some("b"));
    assert_eq!(m0("(?-m:^b)", "m", "a\nb"), None);
    // \b with u+i treats U+017F and U+212A as word characters.
    assert_eq!(m0("\\b", "ui", "\u{17F}").as_deref(), Some(""));
    assert_eq!(m0("\\b", "u", "\u{17F}"), None);
}

#[test]
fn dot_and_escapes() {
    assert_eq!(m0("a.c", "", "a\nc"), None);
    assert_eq!(m0("a.c", "s", "a\nc").as_deref(), Some("a\nc"));
    assert_eq!(m0("a(?s:.)c", "", "a\rc").as_deref(), Some("a\rc"));
    assert_eq!(m0("\\d+", "", "ab123c").as_deref(), Some("123"));
    assert_eq!(m0("\\D+", "", "12ab3").as_deref(), Some("ab"));
    assert_eq!(m0("\\w+", "", "  a_1-").as_deref(), Some("a_1"));
    assert_eq!(m0("\\W", "", "ab-").as_deref(), Some("-"));
    assert_eq!(
        m0("\\s+", "", "a \t\u{a0}\u{feff}\u{3000}\nb").as_deref(),
        Some(" \t\u{a0}\u{feff}\u{3000}\n")
    );
    assert_eq!(m0("\\S+", "", "  ab ").as_deref(), Some("ab"));
    assert_eq!(m0("\\cJ", "", "a\nb").as_deref(), Some("\n"));
    assert_eq!(m0("\\x41\\u0042", "", "AB").as_deref(), Some("AB"));
    assert_eq!(m0("\\u{1F600}", "u", "x😀").as_deref(), Some("😀"));
    assert_eq!(m0("\\uD83D\\uDE00", "u", "x😀").as_deref(), Some("😀"));
    assert_eq!(m0("\\0", "", "a\0").as_deref(), Some("\0"));
    assert_eq!(
        m0("\\t\\n\\v\\f\\r", "", "\t\n\u{b}\u{c}\r").as_deref(),
        Some("\t\n\u{b}\u{c}\r")
    );
    assert_eq!(m0("\\/", "u", "/").as_deref(), Some("/"));
}

#[test]
fn annex_b() {
    assert_eq!(m0("\\101", "", "A").as_deref(), Some("A")); // legacy octal
    assert_eq!(m0("\\8", "", "8").as_deref(), Some("8"));
    assert_eq!(m0("(a)\\2", "", "a\u{2}").as_deref(), Some("a\u{2}"));
    assert_eq!(m0("\\a", "", "a").as_deref(), Some("a"));
    assert_eq!(m0("\\c", "", "\\c").as_deref(), Some("\\c"));
    assert_eq!(m0("[\\c_]", "", "\u{1f}").as_deref(), Some("\u{1f}"));
    assert_eq!(m0("[\\c]", "", "c").as_deref(), Some("c"));
    assert_eq!(m0("[\\c]", "", "\\").as_deref(), Some("\\"));
    assert_eq!(m0("a{", "", "a{").as_deref(), Some("a{"));
    assert_eq!(m0("a{1", "", "a{1").as_deref(), Some("a{1"));
    assert_eq!(m0("]", "", "]").as_deref(), Some("]"));
    assert_eq!(m0("}", "", "}").as_deref(), Some("}"));
    assert_eq!(m0("[\\d-z]+", "", "1-z").as_deref(), Some("1-z"));
    assert_eq!(m0("\\u{2}", "", "uu").as_deref(), Some("uu"));
    assert_eq!(m0("\\k", "", "k").as_deref(), Some("k"));
    assert_eq!(m0("\\p{L}", "", "p{L}").as_deref(), Some("p{L}"));
    assert_eq!(m0("(?=a)*b", "", "b").as_deref(), Some("b"));
    assert_eq!(m0("(?=a){2}a", "", "a").as_deref(), Some("a"));
    assert_eq!(m0("\\x4", "", "x4").as_deref(), Some("x4"));
}

#[test]
fn classes() {
    assert_eq!(m0("[a-c]+", "", "xabcd").as_deref(), Some("abc"));
    assert_eq!(m0("[^a-c]+", "", "abxyc").as_deref(), Some("xy"));
    assert_eq!(m0("[-a]+", "", "x-a-").as_deref(), Some("-a-"));
    assert_eq!(m0("[a-]+", "", "x-a-").as_deref(), Some("-a-"));
    assert_eq!(m0("[\\b]", "", "a\u{8}").as_deref(), Some("\u{8}"));
    assert_eq!(m0("[]", "", "a"), None);
    assert_eq!(m0("[^]", "", "\n").as_deref(), Some("\n"));
    assert_eq!(m0("[\\w-]+", "", "a-b").as_deref(), Some("a-b"));
    assert_eq!(m0("[\\-]", "u", "-").as_deref(), Some("-"));
    assert_eq!(m0("[😀-😂]", "u", "😁").as_deref(), Some("😁"));
    // Without u, astral characters are two code units.
    assert_eq!(m0("^[😀]$", "", "😀"), None);
    assert_eq!(m0("^[😀]$", "u", "😀").as_deref(), Some("😀"));
    assert_eq!(m0("^.$", "u", "😀").as_deref(), Some("😀"));
    assert_eq!(m0("^.$", "", "😀"), None);
    assert_eq!(m0("^..$", "", "😀").as_deref(), Some("😀"));
    assert_eq!(m0("[\\D]", "u", "😀").as_deref(), Some("😀"));
}

#[test]
fn backreferences() {
    assert_eq!(
        caps("(a+)b\\1", "", "aabaa"),
        sv(&[Some("aabaa"), Some("aa")])
    );
    assert_eq!(m0("(a)\\1", "", "aA"), None);
    assert_eq!(m0("(a)\\1", "i", "aA").as_deref(), Some("aA"));
    assert_eq!(m0("\\1(a)", "", "aa").as_deref(), Some("a")); // forward reference
    assert_eq!(m0("(a\\1)", "", "aa").as_deref(), Some("a")); // reference inside itself
    assert_eq!(m0("(?<x>b)\\k<x>", "", "abb").as_deref(), Some("bb"));
    assert_eq!(m0("\\k<x>(?<x>b)", "", "bb").as_deref(), Some("b"));
    assert_eq!(
        m0("(?:(?<a>x)|(?<a>y))\\k<a>", "", "yy").as_deref(),
        Some("yy")
    );
    assert_eq!(m0("(?:(?<a>x)|(?<a>y))\\k<a>", "", "xy"), None);
    assert_eq!(m0("(\\w)\\1", "u", "a😀😀bb").as_deref(), Some("bb"));
    assert_eq!(m0("(.)\\1", "u", "a😀😀b").as_deref(), Some("😀😀"));
    assert_eq!(
        m0("(\u{3c3})\\1", "iu", "\u{3c3}\u{3c2}").as_deref(),
        Some("\u{3c3}\u{3c2}")
    );
    assert_eq!(caps("(a)|b\\1", "", "b"), sv(&[Some("b"), None]));
}

#[test]
fn lookaround() {
    assert_eq!(m0("a(?=b)", "", "acab").as_deref(), Some("a"));
    assert_eq!(m0("a(?!b)", "", "abac").as_deref(), Some("a"));
    assert_eq!(
        caps("(?=(\\d+))\\d", "", "x123"),
        sv(&[Some("1"), Some("123")])
    );
    assert_eq!(caps("(?!(a))b", "", "b"), sv(&[Some("b"), None]));
    assert_eq!(m0("(?<=\\$)\\d+", "", "cost $42").as_deref(), Some("42"));
    assert_eq!(m0("(?<!\\$)\\b\\d+", "", "$4 5").as_deref(), Some("5"));
    // Lookbehind matches right to left: greedy quantifiers take from the right.
    assert_eq!(
        caps("(?<=(\\d+)(\\d+))$", "", "1053"),
        sv(&[Some(""), Some("1"), Some("053")])
    );
    assert_eq!(
        caps("(?<=(\\d+?)(\\d+))$", "", "1053"),
        sv(&[Some(""), Some("1"), Some("053")])
    );
    assert_eq!(
        caps("(?<=(\\d+)(\\d+?))$", "", "1053"),
        sv(&[Some(""), Some("105"), Some("3")])
    );
    // Backreferences inside lookbehind read backwards.
    // (`\1` is evaluated first, before group 1 is set, so it matches empty.)
    assert_eq!(caps("(?<=(a)\\1)b", "", "aab"), sv(&[Some("b"), Some("a")]));
    assert_eq!(m0("(?<=\\1(a))b", "", "aab").as_deref(), Some("b"));
    assert_eq!(
        caps("(?<=(?<a>\\w){3})f", "", "abcdef"),
        sv(&[Some("f"), Some("c")])
    );
    assert_eq!(m0("(?<=^|,)x", "", "a,x").as_deref(), Some("x"));
    assert_eq!(m0("(?<=a(?=b)b)c", "", "abc").as_deref(), Some("c"));
    assert_eq!(m0("(?<=😀)x", "u", "😀x").as_deref(), Some("x"));
    assert_eq!(m0("(?<=^.)x", "u", "😀x").as_deref(), Some("x"));
    assert_eq!(m0("(?<=^.)x", "", "😀x"), None);
    // Lookarounds are atomic.
    assert_eq!(m0("(?=(a+))a*b\\1", "", "aaab"), None);
    assert_eq!(m0("(?=(a+?))(\\1ab)", "", "aaab").as_deref(), Some("aab"));
    // Nested negative lookarounds.
    assert_eq!(m0("(?!(?!a)b)a", "", "a").as_deref(), Some("a"));
    assert_eq!(m0("(?<!(?<!a)b)c", "", "abc bc").as_deref(), Some("c"));
}

#[test]
fn case_insensitive() {
    assert_eq!(m0("abc", "i", "xAbC").as_deref(), Some("AbC"));
    assert_eq!(m0("[a-z]+", "i", "ABC").as_deref(), Some("ABC"));
    assert_eq!(m0("[^a-z]", "i", "Ab1"), Some("1".into()));
    // Non-Unicode: ſ (U+017F) uppercases to ASCII S, which is excluded.
    assert_eq!(m0("s", "i", "\u{17F}"), None);
    assert_eq!(m0("s", "iu", "\u{17F}").as_deref(), Some("\u{17F}"));
    assert_eq!(m0("\u{212A}", "i", "k"), None);
    assert_eq!(m0("\u{212A}", "iu", "k").as_deref(), Some("k"));
    assert_eq!(m0("\\w", "iu", "\u{212A}").as_deref(), Some("\u{212A}"));
    assert_eq!(m0("\\W", "iu", "\u{212A}"), None);
    assert_eq!(m0("\u{3a3}", "i", "\u{3c2}").as_deref(), Some("\u{3c2}"));
    assert_eq!(m0("\u{3c3}", "iu", "\u{3c2}").as_deref(), Some("\u{3c2}"));
    assert_eq!(m0("\u{df}", "i", "\u{1e9e}"), None);
    assert_eq!(m0("\u{df}", "iu", "\u{1e9e}").as_deref(), Some("\u{1e9e}"));
    assert_eq!(
        m0("\u{10428}", "iu", "\u{10400}").as_deref(),
        Some("\u{10400}")
    );
    assert_eq!(m0("\\u{10428}", "u", "\u{10400}"), None);
    assert_eq!(m0("\\p{Lu}", "iu", "a").as_deref(), Some("a"));
    assert_eq!(m0("a(?i:b)c", "", "aBc").as_deref(), Some("aBc"));
    assert_eq!(m0("a(?i:b)c", "", "aBC"), None);
    assert_eq!(m0("a(?-i:b)c", "i", "AbC").as_deref(), Some("AbC"));
    assert_eq!(m0("a(?-i:b)c", "i", "ABC"), None);
    assert_eq!(
        m0("[\\u0100-\\u017f]", "i", "\u{0101}").as_deref(),
        Some("\u{101}")
    );
}

#[test]
fn unicode_properties() {
    assert_eq!(m0("\\p{Lu}+", "u", "abCDé").as_deref(), Some("CD"));
    assert_eq!(m0("\\p{L}+", "u", "1héllo2").as_deref(), Some("héllo"));
    assert_eq!(m0("\\P{L}+", "u", "ab12c").as_deref(), Some("12"));
    assert_eq!(
        m0("\\p{Script=Greek}+", "u", "abγδε").as_deref(),
        Some("γδε")
    );
    assert_eq!(m0("\\p{sc=Hira}", "u", "aあ").as_deref(), Some("あ"));
    assert_eq!(
        m0("\\p{scx=Hira}", "u", "a\u{30FC}").as_deref(),
        Some("\u{30FC}")
    );
    assert_eq!(m0("\\p{sc=Hira}", "u", "a\u{30FC}"), None);
    assert_eq!(
        m0("\\p{General_Category=Decimal_Number}+", "u", "x٣4").as_deref(),
        Some("٣4")
    );
    assert_eq!(
        m0("\\p{ASCII_Hex_Digit}+", "u", "xbeefz").as_deref(),
        Some("beef")
    );
    assert_eq!(m0("\\p{Any}", "u", "😀").as_deref(), Some("😀"));
    assert_eq!(
        m0("\\p{Emoji_Presentation}", "u", "a😀").as_deref(),
        Some("😀")
    );
    assert_eq!(m0("[\\p{Nd}a]+", "u", "-a1b").as_deref(), Some("a1"));
    assert_eq!(m0("\\p{Assigned}", "u", "\u{378}"), None);
    assert_eq!(m0("\\p{Cn}", "u", "\u{378}").as_deref(), Some("\u{378}"));
}

#[test]
fn class_strings_longest_first() {
    assert_eq!(m0(r"[\q{a|ab|abc}]", "v", "abc").as_deref(), Some("abc"));
    assert_eq!(m0(r"[\q{a|ab|abc}]", "v", "abd").as_deref(), Some("ab"));
    assert_eq!(m0(r"[\q{ab|cab}x]", "v", "zcab").as_deref(), Some("cab"));
    assert_eq!(m0(r"[\q{AB|C}]", "vi", "xabc").as_deref(), Some("ab"));
    // Backward direction: longest string ending at the position.
    assert_eq!(
        caps(r"(?<=([\q{ab|cab}]))x", "v", "cabx"),
        sv(&[Some("x"), Some("cab")])
    );
    assert_eq!(
        caps(r"(?<=([\q{ab|b}]))x", "v", "abx"),
        sv(&[Some("x"), Some("ab")])
    );
    // Backtracking into shorter strings.
    assert_eq!(m0(r"^[\q{abc|ab}]c$", "v", "abc").as_deref(), Some("abc"));
    assert_eq!(
        m0(r"^[\q{abc|ab|}]abc$", "v", "abc").as_deref(),
        Some("abc")
    );
    // Scanning text with the large emoji string property stays cheap.
    let re = compile(r"\p{RGI_Emoji}", "v");
    let text = u16s(&("lorem ipsum ".repeat(1000) + "👍🏽"));
    let mut budget = 200_000;
    let m = re.find_from(&text, 0, &mut budget).unwrap().unwrap();
    assert_eq!(m[0], Some((12_000, 12_004)));
}

#[test]
fn unicode_sets() {
    assert_eq!(
        m0("[[a-z]--[aeiou]]+", "v", "aeixyz").as_deref(),
        Some("xyz")
    );
    assert_eq!(
        m0("[[a-z]&&[aeiou]]+", "v", "xyaei").as_deref(),
        Some("aei")
    );
    assert_eq!(m0("[\\q{abc|d}x]", "v", "zabc").as_deref(), Some("abc"));
    assert_eq!(m0("^[\\q{abc|ab|a}]$", "v", "ab").as_deref(), Some("ab"));
    assert_eq!(m0("[\\q{}]", "v", "z").as_deref(), Some(""));
    assert_eq!(m0("[^[a-z]--[x]]", "v", "abx!").as_deref(), Some("x"));
    assert_eq!(
        m0("[\\p{L}--\\p{Lu}]+", "v", "ABcdE").as_deref(),
        Some("cd")
    );
    assert_eq!(m0("\\p{RGI_Emoji}", "v", "a👨‍👩‍👧b").as_deref(), Some("👨‍👩‍👧"));
    assert_eq!(
        m0("\\p{RGI_Emoji_Flag_Sequence}", "v", "x🇫🇷").as_deref(),
        Some("🇫🇷")
    );
    assert_eq!(
        m0("[\\p{Emoji_Keycap_Sequence}]", "v", "1️⃣").as_deref(),
        Some("1️⃣")
    );
    assert_eq!(m0("[\\p{RGI_Emoji}--\\q{😀}]", "v", "😀"), None);
    assert_eq!(
        m0("[\\q{KK}]", "vi", "k\u{212A}").as_deref(),
        Some("k\u{212A}")
    );
    assert_eq!(m0("[^\\w]", "vi", "\u{17F}"), None);
    assert_eq!(m0("[\\W]", "vi", "\u{17F}"), None);
    assert_eq!(m0("[^x]", "vi", "X"), None);
    assert_eq!(m0("\\P{Ll}", "vi", "a"), None);
    assert_eq!(m0("\\P{Ll}", "ui", "a").as_deref(), Some("a"));
    assert_eq!(m0("[\\&\\-]+", "v", "x&-").as_deref(), Some("&-"));
    assert_eq!(m0("(?<=[\\q{ab}])c", "v", "abc").as_deref(), Some("c"));
}

#[test]
fn named_groups() {
    let re = compile("(?<year>\\d{4})-(?<m>\\d\\d)|(?<year>x)", "");
    assert_eq!(re.capture_count(), 3);
    assert_eq!(
        re.group_names(),
        vec![(u16s("year"), vec![1, 3]), (u16s("m"), vec![2])]
    );
    assert_eq!(
        caps("(?<year>\\d{4})-(?<m>\\d\\d)", "", "on 2024-05"),
        sv(&[Some("2024-05"), Some("2024"), Some("05")])
    );
    let re = compile("(?<\\u{1d4d1}>.)(?<$\\u0041>.)", "");
    assert_eq!(
        re.group_names(),
        vec![(u16s("\u{1d4d1}"), vec![1]), (u16s("$A"), vec![2])]
    );
}

#[test]
fn match_at_is_sticky() {
    let re = compile("b+", "");
    let input = u16s("abbb");
    let mut budget = 1000;
    assert_eq!(re.match_at(&input, 0, &mut budget), Ok(None));
    assert_eq!(
        re.match_at(&input, 1, &mut budget),
        Ok(Some(vec![Some((1, 4))]))
    );
    assert_eq!(re.match_at(&input, 5, &mut budget), Ok(None));
    assert_eq!(
        re.find_from(&input, 2, &mut budget),
        Ok(Some(vec![Some((2, 4))]))
    );
    assert_eq!(re.find_from(&input, 4, &mut budget), Ok(None));
    let re = compile("", "");
    assert_eq!(
        re.match_at(&input, 4, &mut budget),
        Ok(Some(vec![Some((4, 4))]))
    );
    // Unicode: scanning advances by code point and never splits a pair.
    let re = compile("\\uDE00", "u");
    let input = u16s("😀");
    assert_eq!(re.find_from(&input, 0, &mut budget), Ok(None));
    let re = compile("\\uDE00", "");
    assert_eq!(
        re.find_from(&input, 0, &mut budget),
        Ok(Some(vec![Some((1, 2))]))
    );
    let re = compile(".", "u");
    assert_eq!(
        re.match_at(&input, 1, &mut budget),
        Ok(Some(vec![Some((0, 2))]))
    );
    // Anchored and first-character fast paths.
    let re = compile("^a", "");
    assert_eq!(re.find_from(&u16s("ba"), 0, &mut budget), Ok(None));
    let re = compile("x(y)", "");
    assert_eq!(
        re.find_from(&u16s("aaxaxy"), 0, &mut budget),
        Ok(Some(vec![Some((4, 6)), Some((5, 6))]))
    );
}

#[test]
fn lone_surrogates() {
    let pat: Vec<u16> = vec![0xD800];
    let re = Regex::new(&pat, Flags::parse("u").unwrap()).unwrap();
    let mut budget = 1000;
    assert_eq!(
        re.find_from(&[0x61, 0xD800, 0x62], 0, &mut budget),
        Ok(Some(vec![Some((1, 2))]))
    );
    assert_eq!(re.find_from(&[0xD800, 0xDC00], 0, &mut budget), Ok(None));
    let re = Regex::new(&pat, Flags::default()).unwrap();
    assert_eq!(
        re.find_from(&[0xD800, 0xDC00], 0, &mut budget),
        Ok(Some(vec![Some((0, 1))]))
    );
}

#[test]
fn errors() {
    let bad = |p: &str, f: &str| Regex::new(&u16s(p), Flags::parse(f).unwrap()).is_err();
    assert!(bad("(", ""));
    assert!(bad("a**", ""));
    assert!(bad("\\1", "u"));
    assert!(bad("(?<a>.)(?<a>.)", ""));
    assert!(bad("\\p{Nope}", "u"));
    assert!(bad("[z-a]", ""));
    let e = Regex::new(&u16s("😀)"), Flags::parse("u").unwrap()).unwrap_err();
    assert_eq!(e.offset, 2);
}

#[test]
fn budget_exhaustion() {
    let re = compile("(a*)*b", "");
    let input = u16s(&"a".repeat(40));
    let mut budget = 1_000_000;
    assert_eq!(re.find_from(&input, 0, &mut budget), Err(MatchLimit));
    assert_eq!(budget, 0);
    let re = compile("(a|aa)+$", "");
    let input = u16s(&format!("{}b", "a".repeat(60)));
    let mut budget = 100_000;
    assert_eq!(re.match_at(&input, 0, &mut budget), Err(MatchLimit));
    // A sufficient budget succeeds and is decremented.
    let re = compile("a+b", "");
    let mut budget = 1000;
    assert!(
        re.find_from(&u16s("aaab"), 0, &mut budget)
            .unwrap()
            .is_some()
    );
    assert!(budget < 1000);
    let mut budget = 0;
    assert_eq!(re.find_from(&u16s("aaab"), 0, &mut budget), Err(MatchLimit));
}

#[test]
fn deep_nesting_small_stack() {
    // Compiling and matching fit in a small native stack.
    std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(deep_nesting)
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn deep_nesting() {
    // Too deep for the validator: an error, not a stack overflow.
    let p = format!("{}a{}", "(".repeat(10_000), ")".repeat(10_000));
    assert!(Regex::new(&u16s(&p), Flags::default()).is_err());
    let p = format!("{}a{}", "(?:".repeat(10_000), ")*".repeat(10_000));
    assert!(Regex::new(&u16s(&p), Flags::default()).is_err());
    let p = format!("{}a{}", "[".repeat(10_000), "]".repeat(10_000));
    assert!(Regex::new(&u16s(&p), Flags::parse("v").unwrap()).is_err());
    // Within the limit (the validator bounds native stack use, which allows
    // only a few dozen levels in unoptimized builds), deep nesting works.
    let p = format!("{}a{}", "(".repeat(40), ")".repeat(40));
    let re = compile(&p, "");
    assert_eq!(re.capture_count(), 40);
    let m = re.find_from(&u16s("xa"), 0, &mut 100_000).unwrap().unwrap();
    assert!(m.iter().all(|c| *c == Some((1, 2))));
    let p = format!("{}a{}", "(?:".repeat(40), ")*".repeat(40));
    let re = compile(&p, "");
    assert!(
        re.find_from(&u16s("aaa"), 0, &mut 1_000_000)
            .unwrap()
            .is_some()
    );
}

#[test]
fn long_inputs() {
    // Single-character loops do not need a frame per iteration of the body.
    let s = "a".repeat(200_000) + "b";
    let mut budget = 10_000_000;
    let re = compile("a*b", "");
    assert_eq!(
        re.find_from(&u16s(&s), 0, &mut budget),
        Ok(Some(vec![Some((0, 200_001))]))
    );
    let re = compile(".*$", "");
    assert!(re.find_from(&u16s(&s), 0, &mut budget).unwrap().is_some());
    let re = compile("(?:ab)*c", "");
    let s = "ab".repeat(50_000) + "c";
    assert!(re.find_from(&u16s(&s), 0, &mut budget).unwrap().is_some());
}

/// Pattern pieces for the random tests.
const TOKENS: &[&str] = &[
    "a",
    "b",
    "A",
    "(",
    ")",
    "(?:",
    "(?=",
    "(?!",
    "(?<=",
    "(?<!",
    "(?<n>",
    "(?i:",
    "(?-i:",
    r"\k<n>",
    "|",
    "*",
    "+",
    "?",
    "{2}",
    "{1,3}",
    "{0}",
    "*?",
    "[",
    "]",
    "[^",
    "^",
    "$",
    "-",
    r"\",
    r"\1",
    r"\2",
    r"\b",
    r"\B",
    r"\d",
    r"\W",
    r"\s",
    r"\p{L}",
    r"\P{Lu}",
    r"\p{RGI_Emoji}",
    r"\q{ab|c}",
    "&&",
    "--",
    ".",
    "\u{FFFD}",
    "😀",
    "{",
    "}",
    r"\u{1F600}",
    r"\uD83D",
    r"\c",
    r"\0",
    r"\07",
    "ſ",
    "K",
];

/// Random token soup: compiling and matching must never panic.
#[test]
fn fuzz_no_panic() {
    const FLAGS: &[&str] = &["", "i", "u", "v", "iu", "iv", "ms", "imsu"];
    const INPUTS: &[&str] = &["", "aab", "AbAb😀a", "ab\nba", "ſK k_-12"];
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut compiled = 0;
    for _ in 0..20_000 {
        let len = (next() % 10) as usize;
        let mut p = String::new();
        for _ in 0..len {
            p.push_str(TOKENS[(next() % TOKENS.len() as u64) as usize]);
        }
        let flags = Flags::parse(FLAGS[(next() % FLAGS.len() as u64) as usize]).unwrap();
        let mut pat = u16s(&p);
        if next() % 8 == 0 {
            pat.push(0xDC00); // lone trail surrogate
        }
        let Ok(re) = Regex::new(&pat, flags) else {
            continue;
        };
        compiled += 1;
        for s in INPUTS {
            let input = u16s(s);
            let mut budget = 5_000;
            let r = re.find_from(&input, 0, &mut budget);
            if let Ok(Some(m)) = r {
                assert_eq!(m.len(), re.capture_count() + 1);
                for (a, b) in m.into_iter().flatten() {
                    assert!(a <= b && b <= input.len(), "{p:?} on {s:?}");
                }
            }
            let mut budget = 5_000;
            let _ = re.match_at(&input, 1, &mut budget);
        }
    }
    assert!(compiled > 1_000, "only {compiled} patterns compiled");
}

/// `find_from` (which skips start positions with its prefilter) finds
/// the same match as trying `match_at` at every start position.
#[test]
fn find_from_agrees_with_match_at_every_position() {
    const FLAGS: &[&str] = &["", "i", "u", "v", "iu", "m", "is"];
    const INPUTS: &[&str] = &[
        "",
        "aab",
        "AbAb😀a",
        "ab\nba",
        "ſK k_-12",
        "xxAAbbaa😀Ab ba\u{212A}k",
        "gggtaaaGGTAAAtttaccc",
    ];
    let mut state: u64 = 0x2545_F491_4F6C_DD1D;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut compiled = 0;
    for _ in 0..20_000 {
        let len = 1 + (next() % 8) as usize;
        let mut p = String::new();
        for _ in 0..len {
            p.push_str(TOKENS[(next() % TOKENS.len() as u64) as usize]);
        }
        let f = FLAGS[(next() % FLAGS.len() as u64) as usize];
        let flags = Flags::parse(f).unwrap();
        let Ok(re) = Regex::new(&u16s(&p), flags) else {
            continue;
        };
        compiled += 1;
        let unicode = flags.unicode || flags.unicode_sets;
        for s in INPUTS {
            let input = u16s(s);
            let mut budget = 1_000_000;
            let Ok(found) = re.find_from(&input, 0, &mut budget) else {
                continue;
            };
            // The reference: every start position in order (AdvanceStringIndex).
            let mut expect = None;
            let mut pos = 0;
            let mut limited = false;
            while pos <= input.len() {
                let mut budget = 1_000_000;
                match re.match_at(&input, pos, &mut budget) {
                    Ok(Some(m)) => {
                        expect = Some(m);
                        break;
                    }
                    Ok(None) => {}
                    Err(_) => {
                        limited = true;
                        break;
                    }
                }
                pos += 1;
                if unicode
                    && (0xD800..0xDC00).contains(&input.get(pos - 1).copied().unwrap_or(0))
                    && (0xDC00..0xE000).contains(&input.get(pos).copied().unwrap_or(0))
                {
                    pos += 1;
                }
            }
            if !limited {
                assert_eq!(found, expect, "/{p}/{f} on {s:?}");
            }
        }
    }
    assert!(compiled > 1_000, "only {compiled} patterns compiled");
}

#[test]
fn prefilter_cases() {
    // Case-insensitive alternations of literals (regex-dna).
    let dna = "GGTAAAcgtagggtaaacgTTTACCCAgggtaaa";
    assert_eq!(
        m0("agggtaaa|tttaccct", "i", dna).as_deref(),
        Some("agggtaaa")
    );
    assert_eq!(
        m0("[cgt]gggtaaa|tttaccc[acg]", "i", dna).as_deref(),
        Some("TTTACCCA")
    );
    // A match needs more units than are left.
    assert_eq!(m0("abc", "", "xxab"), None);
    assert_eq!(m0("a.c", "s", "abc"), Some("abc".into()));
    // Optional parts: the shortest match bounds the filter.
    assert_eq!(m0("ab?", "", "xxa").as_deref(), Some("a"));
    assert_eq!(m0("(?:ab)*c", "", "xxc").as_deref(), Some("c"));
    // Non-ASCII units are never skipped; case folding into ASCII.
    assert_eq!(m0("k", "iu", "xx\u{212A}").as_deref(), Some("\u{212A}"));
    assert_eq!(m0("s", "iu", "xx\u{17F}").as_deref(), Some("\u{17F}"));
    assert_eq!(m0("😀a", "u", "xa😀a").as_deref(), Some("😀a"));
    assert_eq!(m0(".a", "u", "x😀a").as_deref(), Some("😀a"));
    // Lookarounds consume nothing.
    assert_eq!(m0("(?=b)\\w", "", "aab").as_deref(), Some("b"));
    assert_eq!(m0("(?<=a)b", "", "cbab").as_deref(), Some("b"));
    // Back references may match the empty string.
    assert_eq!(m0("(a)?\\1b", "", "xxb").as_deref(), Some("b"));
    // Global scans from a later position.
    let re = compile("ab|cd", "");
    let input = u16s("abxxcdab");
    let mut budget = 1000;
    assert_eq!(
        re.find_from(&input, 1, &mut budget).unwrap().unwrap()[0],
        Some((4, 6))
    );
}

/// Runs `p` with flags `f` on `s` from every start position with both the
/// fast matcher and the plain reference ([`Regex::new_reference`]):
/// `find_from` and `match_at` must agree on the captures.
fn agree(p: &[u16], f: &str, s: &str) -> bool {
    agree_units(p, f, &u16s(s))
}

fn agree_units(p: &[u16], f: &str, input: &[u16]) -> bool {
    let flags = Flags::parse(f).unwrap();
    let (Ok(fast), Ok(slow)) = (Regex::new(p, flags), Regex::new_reference(p, flags)) else {
        return false;
    };
    let s = String::from_utf16_lossy(input);
    let input = input.to_vec();
    for pos in 0..=input.len() + 1 {
        let (mut b1, mut b2) = (2_000_000, 2_000_000);
        let (x, y) = (
            fast.find_from(&input, pos, &mut b1),
            slow.find_from(&input, pos, &mut b2),
        );
        if x.is_ok() && y.is_ok() {
            assert_eq!(
                x,
                y,
                "find_from /{}/{f} on {s:?} at {pos}",
                String::from_utf16_lossy(p)
            );
        }
        let (mut b1, mut b2) = (2_000_000, 2_000_000);
        let (x, y) = (
            fast.match_at(&input, pos, &mut b1),
            slow.match_at(&input, pos, &mut b2),
        );
        if x.is_ok() && y.is_ok() {
            assert_eq!(
                x,
                y,
                "match_at /{}/{f} on {s:?} at {pos}",
                String::from_utf16_lossy(p)
            );
        }
    }
    true
}

/// The fast paths (start filter with lanes, unit search, branch guards,
/// follow sets of character loops, unit loops) match exactly what the
/// plain matcher matches, on random patterns.
#[test]
fn fast_paths_agree_with_reference_random() {
    const MORE: &[&str] = &[
        "a*",
        "b+",
        "[ab]*?",
        ".*",
        ".+?",
        "\\s*",
        "\\w+",
        "x{2,3}",
        "a{0,2}?",
        "c",
        "x",
        "(a|b)*",
        "(?:ab|a)+",
        "\n",
        "\\d",
        "[^a]",
        "\u{17F}",
        "\u{212A}",
    ];
    const FLAGS: &[&str] = &["", "i", "u", "v", "iu", "m", "s", "im", "ms", "imsu", "y"];
    const INPUTS: &[&str] = &[
        "",
        "aab",
        "xxaabbx ab\nba",
        "AbAb😀a\u{212A}k\u{17F}s",
        "ab\nba\r\nxcx",
        "  x1 xx22 ab_c",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbabxbc",
    ];
    let mut state: u64 = 0x1234_5678_9ABC_DEF1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut compiled = 0;
    for _ in 0..12_000 {
        let len = 1 + (next() % 7) as usize;
        let mut p = String::new();
        for _ in 0..len {
            if next() % 3 == 0 {
                p.push_str(MORE[(next() % MORE.len() as u64) as usize]);
            } else {
                p.push_str(TOKENS[(next() % TOKENS.len() as u64) as usize]);
            }
        }
        let f = FLAGS[(next() % FLAGS.len() as u64) as usize];
        let i = (next() % (INPUTS.len() as u64 + 1)) as usize;
        let input = match INPUTS.get(i) {
            Some(s) => u16s(s),
            // Lone surrogates around a pair.
            None => [0xD83D, 0x61, 0xDE00, 0x62, 0xD83D, 0xDE00, 0xDE00, 0x63].to_vec(),
        };
        if agree_units(&u16s(&p), f, &input) {
            compiled += 1;
        }
    }
    assert!(compiled > 1_000, "only {compiled} patterns compiled");
}

/// Directed cases for each fast path, against the reference.
#[test]
fn fast_paths_agree_with_reference_directed() {
    let inputs = [
        "xxabcabc foo foobar\nbar baz",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaab",
        "AGGGTAAAcgtagggtaaacgTTTACCCAgggtaaatttaccct",
        "k\u{212A}K s\u{17F}S 😀x😀y",
        "line1\nline2\r\nline3\u{2028}end",
        "a1b22c333d4444",
        "12-34 \"ab\"cd\" ss\u{17F}S kk\u{212A}",
        "",
    ];
    let cases: &[(&str, &str)] = &[
        // Greedy / lazy loops over a class or a character, then a literal.
        (".*bar", ""),
        (".*bar", "m"),
        (".*?bar", ""),
        ("[a-z]*o", ""),
        ("[a-z]+?r", "i"),
        ("a*b", ""),
        ("a*?b", ""),
        ("a{2,5}ab", ""),
        ("a{2,5}?ab", ""),
        ("a{3}", ""),
        ("\\d+\\D", ""),
        ("\\d{2,3}?\\D", ""),
        ("x*$", ""),
        ("[^\\n]*$", "m"),
        ("^\\w+$", "m"),
        ("^.*\\d$", "m"),
        // Loops whose characters cannot start what follows (no frame).
        ("\\d+-\\d+", ""),
        ("(\\d+)-(\\d*)", "y"),
        ("\"[^\"]*\"", ""),
        ("[a-c]+?d", "i"),
        ("s+\u{17F}", "iu"),
        ("s+\u{17F}", "i"),
        ("[s]+K", "iu"),
        ("k+\u{212A}", "iu"),
        ("[0-9]+[^0-9]", ""),
        // Required literals after the start.
        ("\\w+ foo", ""),
        ("\\s*bar\\b", ""),
        ("(?:x|\\d)+ab(c)", ""),
        ("[^b]+(?=a)ab", ""),
        (".😀x", "u"),
        ("\\d\\uD83D\\uDE00", ""),
        // Captures in loops, empty iterations, backtracking into loops.
        ("(a|ab)*c", ""),
        ("(?:(a)|b)+", ""),
        ("(a*)*b", ""),
        ("(a*)+?$", ""),
        ("(?:a?)*?b", ""),
        ("((a)|(b))*", ""),
        ("(\\w)(\\w)?\\2", ""),
        ("(o+)\\1", ""),
        ("(\\d)\\d*\\1", ""),
        ("(?<x>[a-z]+)\\s\\k<x>", ""),
        // Alternations (guards) and literal-prefix / multi-literal starts.
        ("agggtaaa|tttaccct", "i"),
        ("[cgt]gggtaaa|tttaccc[acg]", "i"),
        ("foo|bar|baz", ""),
        ("foo|bar|baz", "i"),
        ("(?:foo|fo)o?bar", ""),
        ("a(?:b|c|d)", ""),
        ("k", "iu"),
        ("s+", "iu"),
        ("[ks]", "i"),
        ("[ks]", "iu"),
        ("\u{212A}", "i"),
        ("😀.", "u"),
        (".y", "u"),
        ("[^x]y", "u"),
        ("\\uD83D", "u"),
        ("\\uD83D", ""),
        ("\\uDE00", "u"),
        // Lookarounds.
        ("(?=a)a+b", ""),
        ("(?!foo)\\w+", ""),
        ("(?<=a)b", ""),
        ("(?<=\\d+)\\D", ""),
        ("(?<!\\d)\\d+", ""),
        ("(?<=(a+))b", ""),
        ("(?<=^|\\s)\\w+", "m"),
        // Anchors and boundaries.
        ("^line", "m"),
        ("\\d$", "m"),
        ("\\bfoo\\b", ""),
        ("\\Bo+", ""),
        // Unicode sets.
        ("[\\q{abc|ab}a]+c", "v"),
        ("\\p{L}+\\d", "u"),
    ];
    for (p, f) in cases {
        for s in inputs {
            assert!(agree(&u16s(p), f, s), "/{p}/{f} did not compile");
            let g = format!("{f}g");
            assert!(agree(&u16s(p), &g, s));
        }
    }
}

#[test]
fn fast_path_results() {
    // Greedy loop giving back to a literal; lazy loop extended to it.
    assert_eq!(
        m0(".*o", "", "foo bar boz x").as_deref(),
        Some("foo bar bo")
    );
    assert_eq!(m0(".*?o", "", "foo bar boz x").as_deref(), Some("fo"));
    assert_eq!(m0("a{2,4}ab", "", "aaaaab").as_deref(), Some("aaaaab"));
    assert_eq!(m0("a{2,4}?ab", "", "aaaaab").as_deref(), Some("aaaaab"));
    assert_eq!(m0("a{2,4}?ab", "", "xaaab").as_deref(), Some("aaab"));
    assert_eq!(m0(".*\n", "", "ab\ncd\n").as_deref(), Some("ab\n"));
    // The end of the input is not a character.
    assert_eq!(m0("a*b", "", "aaaa"), None);
    assert_eq!(m0("a*$", "", "aaaa").as_deref(), Some("aaaa"));
    // Surrogate pairs inside a loop (Unicode) and halves of pairs (not).
    assert_eq!(m0(".+x", "u", "😀😀x").as_deref(), Some("😀😀x"));
    assert_eq!(m0("^.x", "", "😀x"), None);
    assert_eq!(m0("^..x", "", "😀x").as_deref(), Some("😀x"));
    assert_eq!(m0("[^a]+", "u", "😀b😀a").as_deref(), Some("😀b😀"));
    let re = compile("\\uDE00", "u");
    let mut budget = 1000;
    let m = re
        .find_from(&[0xD83D, 0xDE00, 0xDE00], 0, &mut budget)
        .unwrap()
        .unwrap();
    assert_eq!(m[0], Some((2, 3)));
    // Case folding through loops and guards.
    assert_eq!(m0("[a-z]+", "i", "12ABCd3").as_deref(), Some("ABCd"));
    assert_eq!(
        m0("k+s", "iu", "x\u{212A}kK\u{17F}").as_deref(),
        Some("\u{212A}kK\u{17F}")
    );
    assert_eq!(m0("k+s", "i", "x\u{212A}kK\u{17F}"), None);
    // A literal every match contains.
    assert_eq!(m0("\\d+abc", "", "12ab 3abc").as_deref(), Some("3abc"));
    assert_eq!(m0("\\d+abc", "", "12ab 3abx"), None);
    assert_eq!(m0("\\d+abc", "i", "12ab 3ABC").as_deref(), Some("3ABC"));
    assert_eq!(m0("x(?:ab)+cd", "", "xababcd").as_deref(), Some("xababcd"));
    assert_eq!(m0(".😀x", "u", "a😀x").as_deref(), Some("a😀x"));
    let re = compile("\\d+abc", "g");
    let input = u16s("1abc 2abc");
    let mut budget = 10_000;
    assert_eq!(
        re.find_from(&input, 1, &mut budget).unwrap().unwrap()[0],
        Some((5, 9))
    );
    assert_eq!(re.find_from(&input, 6, &mut budget).unwrap(), None);
    // A loop that cannot give back, and one that can (case folding).
    assert_eq!(m0("\\d+-", "", "12-").as_deref(), Some("12-"));
    assert_eq!(m0("\\d+\\d", "", "123").as_deref(), Some("123"));
    assert_eq!(
        m0("s+\u{17F}", "iu", "ss\u{17F}").as_deref(),
        Some("ss\u{17F}")
    );
    assert_eq!(
        m0("s+\u{17F}", "i", "ss\u{17F}").as_deref(),
        Some("ss\u{17F}")
    );
    assert_eq!(m0("s+S", "iu", "s\u{17F}").as_deref(), Some("s\u{17F}"));
    assert_eq!(m0("s+S", "i", "s\u{17F}"), None);
    // Captures reset in each iteration.
    assert_eq!(caps("(?:(a)|b)+", "", "ab"), sv(&[Some("ab"), None]));
    assert_eq!(
        caps("(a|(b))+", "", "ba"),
        sv(&[Some("ba"), Some("a"), None])
    );
    // Empty check.
    assert_eq!(caps("(a*)*b", "", "b"), sv(&[Some("b"), None]));
    assert_eq!(caps("(?:a*?)*?$", "", "aa"), sv(&[Some("aa")]));
    // Multiline anchors.
    let re = compile("^\\w+$", "m");
    let input = u16s("ab\ncd\r\nef");
    let mut budget = 100_000;
    assert_eq!(
        re.find_from(&input, 1, &mut budget).unwrap().unwrap()[0],
        Some((3, 5))
    );
    assert_eq!(
        re.find_from(&input, 4, &mut budget).unwrap().unwrap()[0],
        Some((7, 9))
    );
}

#[test]
fn long_scans() {
    // Start filter blocks: candidates near block edges and the end.
    for n in [0usize, 1, 2, 62, 63, 64, 65, 127, 128, 129, 200] {
        let s = format!("{}tttaccct{}", "g".repeat(n), "c".repeat(n % 7));
        assert_eq!(
            m0("agggtaaa|tttaccct", "i", &s).as_deref(),
            Some("tttaccct"),
            "{n}"
        );
        let s = format!("{}ab", "x".repeat(n));
        assert_eq!(m0("ab", "", &s).as_deref(), Some("ab"), "{n}");
        assert_eq!(m0("[ab]b", "", &s).as_deref(), Some("ab"), "{n}");
        assert_eq!(m0("abc", "", &s), None, "{n}");
        assert_eq!(m0("x[ab]$", "", &s), None, "{n}");
        let s = format!("{}😀a", "x".repeat(n));
        assert_eq!(m0(".a", "u", &s).as_deref(), Some("😀a"), "{n}");
        let re = compile("\\uDE00a", "");
        let input = u16s(&s);
        let mut budget = 100_000;
        let m = re.find_from(&input, 0, &mut budget).unwrap().unwrap();
        assert_eq!(m[0], Some((n + 1, n + 3)), "{n}");
    }
}
