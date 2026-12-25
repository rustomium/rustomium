//! The style rules that differ between two lists of stylesheets, for
//! restyling only what a stylesheet change can affect (a rule inserted
//! with `insertRule()`, a `<style>` element added or removed) instead of
//! the whole document.
//!
//! Sheets are compared by identity first: the common prefix and suffix of
//! the two lists are unchanged. Of a single sheet replaced by another (its
//! text changed, so it was parsed again), only the top-level rules outside
//! the common prefix and suffix of the two rule lists (compared
//! structurally) changed. Every other sheet in the middle counts as changed
//! as a whole. A changed `@import` counts with the rules of the sheet it
//! imports, a changed `@keyframes` rule by its name (the caller restyles
//! the elements whose animations use it); `@font-face` rules change no
//! computed value. Changes whose effect is not limited to the elements
//! their selectors match (cascade layers) are reported as such: the
//! caller then restyles everything.

use std::sync::Arc;

use crate::selectors::Selector;
use crate::stylesheet::{CssRule, Stylesheet};

/// Most changed selectors worth handling incrementally (each element is
/// matched against those whose subject compound's ID, class or type it
/// has; a new stylesheet of a few thousand rules still costs less than
/// restyling everything).
pub(crate) const MAX_CHANGED_SELECTORS: usize = 4096;

/// Nested `@import` levels followed (deeper chains restyle everything).
const MAX_IMPORT_DEPTH: u32 = 8;

/// What differs between two lists of stylesheets (see
/// [`changed_selectors`]).
#[derive(Debug, Default)]
pub(crate) struct RuleChanges {
    /// The selectors of the style rules that differ.
    pub(crate) selectors: Vec<Selector>,
    /// The names of the `@keyframes` rules that differ.
    pub(crate) keyframes: Vec<Arc<str>>,
}

/// The selectors of the style rules (and the names of the `@keyframes`
/// rules) that differ between `old` and `new` (both in cascade order), or
/// why the difference cannot be limited to the elements they match.
pub(crate) fn changed_selectors(
    old: &[Arc<Stylesheet>],
    new: &[Arc<Stylesheet>],
) -> Result<RuleChanges, &'static str> {
    let prefix = old
        .iter()
        .zip(new)
        .take_while(|(a, b)| Arc::ptr_eq(a, b))
        .count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| Arc::ptr_eq(a, b))
        .count();
    let old_mid = &old[prefix..old.len() - suffix];
    let new_mid = &new[prefix..new.len() - suffix];
    let mut out = RuleChanges::default();
    if let ([a], [b]) = (old_mid, new_mid) {
        let (ra, rb) = (&a.rules, &b.rules);
        let same_start = ra
            .iter()
            .zip(rb)
            .take_while(|(x, y)| rules_equal(a, x, b, y))
            .count();
        let same_end = ra[same_start..]
            .iter()
            .rev()
            .zip(rb[same_start..].iter().rev())
            .take_while(|(x, y)| rules_equal(a, x, b, y))
            .count();
        for r in &ra[same_start..ra.len() - same_end] {
            selectors_of(a, r, &mut out, 0)?;
        }
        for r in &rb[same_start..rb.len() - same_end] {
            selectors_of(b, r, &mut out, 0)?;
        }
    } else {
        for sheet in old_mid.iter().chain(new_mid) {
            for r in &sheet.rules {
                selectors_of(sheet, r, &mut out, 0)?;
            }
        }
    }
    if out.selectors.len() > MAX_CHANGED_SELECTORS {
        return Err("too many changed rules");
    }
    Ok(out)
}

/// Adds the selectors of rule `r` of `sheet` (and of the rules nested in
/// it or imported by it), and the names of its `@keyframes` rules.
fn selectors_of(
    sheet: &Stylesheet,
    r: &CssRule,
    out: &mut RuleChanges,
    depth: u32,
) -> Result<(), &'static str> {
    match r {
        CssRule::Style(s) => {
            out.selectors.extend(s.selectors.iter().cloned());
            for c in &s.children {
                selectors_of(sheet, c, out, depth)?;
            }
        }
        CssRule::Media(_, rules) | CssRule::Container(_, rules) | CssRule::Supports(_, rules) => {
            for c in rules {
                selectors_of(sheet, c, out, depth)?;
            }
        }
        // (What its rules match depends on the scope too.)
        CssRule::Scope(..) => return Err("a scope rule changed"),
        CssRule::LayerBlock(..) | CssRule::LayerStatement(_) => {
            return Err("a cascade layer rule changed");
        }
        // The imported sheet's rules come or go with the rule (one that
        // has not loaded has none).
        CssRule::Import(i) => {
            let import = sheet.imports.get(*i).ok_or("an @import rule changed")?;
            if import.layer.is_some() || depth >= MAX_IMPORT_DEPTH {
                return Err("an @import rule changed");
            }
            if let Some(imported) = &import.stylesheet {
                for c in &imported.rules {
                    selectors_of(imported, c, out, depth + 1)?;
                }
            }
        }
        // Computed values do not depend on font faces (the relayout that
        // follows any rule change picks them up).
        CssRule::FontFace(_) => {}
        CssRule::Keyframes(k) => {
            if !out.keyframes.contains(&k.name) {
                out.keyframes.push(k.name.clone());
            }
        }
        // A registration changes the values of every element.
        CssRule::Property(_) => return Err("an @property rule changed"),
        // (Position options are looked up at computed-value time.)
        CssRule::PositionTry(_) => return Err("a @position-try rule changed"),
        // (Page rules affect printing only: read when a document prints.)
        CssRule::Page(_) => {}
    }
    if out.selectors.len() > MAX_CHANGED_SELECTORS {
        return Err("too many changed rules");
    }
    Ok(())
}

/// Whether rule `x` of sheet `a` and rule `y` of sheet `b` are the same
/// (source positions aside).
fn rules_equal(a: &Stylesheet, x: &CssRule, b: &Stylesheet, y: &CssRule) -> bool {
    let all = |xs: &[CssRule], ys: &[CssRule]| {
        xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| rules_equal(a, x, b, y))
    };
    match (x, y) {
        (CssRule::Style(x), CssRule::Style(y)) => {
            (Arc::ptr_eq(&x.selectors, &y.selectors) || x.selectors == y.selectors)
                && (Arc::ptr_eq(&x.block, &y.block) || x.block == y.block)
                && all(&x.children, &y.children)
        }
        (CssRule::Media(mx, x), CssRule::Media(my, y)) => mx == my && all(x, y),
        (CssRule::Container(cx, x), CssRule::Container(cy, y)) => {
            (Arc::ptr_eq(cx, cy) || cx == cy) && all(x, y)
        }
        (CssRule::Supports(sx, x), CssRule::Supports(sy, y)) => sx == sy && all(x, y),
        (CssRule::Scope(sx, x), CssRule::Scope(sy, y)) => sx == sy && all(x, y),
        (CssRule::LayerBlock(nx, x), CssRule::LayerBlock(ny, y)) => nx == ny && all(x, y),
        (CssRule::LayerStatement(x), CssRule::LayerStatement(y)) => x == y,
        (CssRule::Import(i), CssRule::Import(j)) => match (a.imports.get(*i), b.imports.get(*j)) {
            (Some(x), Some(y)) => {
                x.source == y.source
                    && x.layer == y.layer
                    && x.supports == y.supports
                    && x.media == y.media
                    && match (&x.stylesheet, &y.stylesheet) {
                        (None, None) => true,
                        (Some(s), Some(t)) => Arc::ptr_eq(s, t),
                        _ => false,
                    }
            }
            _ => false,
        },
        (CssRule::FontFace(i), CssRule::FontFace(j)) => {
            matches!((a.font_faces.get(*i), b.font_faces.get(*j)), (Some(x), Some(y)) if x == y)
        }
        (CssRule::Keyframes(x), CssRule::Keyframes(y)) => {
            Arc::ptr_eq(x, y) || format!("{x:?}") == format!("{y:?}")
        }
        (CssRule::Property(x), CssRule::Property(y)) => x == y,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stylesheet::Origin;

    fn sheet(text: &str) -> Arc<Stylesheet> {
        Arc::new(Stylesheet::parse(text, Origin::Author, None))
    }

    fn texts(v: &[Selector]) -> Vec<String> {
        v.iter().map(Selector::describe).collect()
    }

    #[test]
    fn an_inserted_rule_is_the_only_change() {
        let keep = sheet("p { color: red }");
        let old = sheet(".a { color: red } @keyframes k { to { color: blue } } .c { margin: 0 }");
        let new = sheet(
            ".a { color: red } @keyframes k { to { color: blue } } .b, .x > .y { margin: 1px } .c { margin: 0 }",
        );
        let changed =
            changed_selectors(&[keep.clone(), old], &[keep.clone(), new]).expect("limited");
        assert_eq!(texts(&changed.selectors), [".b", ".x > .y"]);
        assert!(changed.keyframes.is_empty());
        // A changed declaration block counts too.
        let old = sheet(".a { color: red } .c { margin: 0 }");
        let new = sheet(".a { color: blue } .c { margin: 0 }");
        assert_eq!(
            texts(&changed_selectors(&[old], &[new]).unwrap().selectors),
            [".a", ".a"]
        );
    }

    #[test]
    fn added_and_removed_sheets_change_all_their_rules() {
        let a = sheet("p { color: red }");
        let b = sheet("@media (min-width: 1px) { .m { color: red } } div:has(> .k) { color: red }");
        let changed = changed_selectors(std::slice::from_ref(&a), &[a.clone(), b.clone()]).unwrap();
        assert_eq!(texts(&changed.selectors), [".m", "div:has(> .k)"]);
        let changed = changed_selectors(&[b, a.clone()], &[a]).unwrap();
        assert_eq!(changed.selectors.len(), 2);
    }

    #[test]
    fn global_rules_are_not_limited() {
        let a = sheet(".a { color: red }");
        for text in ["@layer x { .a { color: red } }", "@layer x;"] {
            let b = sheet(&format!(".a {{ color: red }} {text}"));
            assert!(
                changed_selectors(std::slice::from_ref(&a), &[b]).is_err(),
                "{text}"
            );
        }
        let i = sheet("@import url(x.css) layer(l); .a { color: red }");
        let j = sheet("@import url(y.css) layer(l); .a { color: red }");
        assert!(changed_selectors(&[i], &[j]).is_err());
        assert!(
            changed_selectors(std::slice::from_ref(&a), std::slice::from_ref(&a))
                .unwrap()
                .selectors
                .is_empty()
        );
    }

    #[test]
    fn font_faces_change_no_selector() {
        let a = sheet(".a { color: red }");
        let b = sheet(".a { color: red } @font-face { font-family: x; src: local(x) }");
        let changed = changed_selectors(std::slice::from_ref(&a), &[b]).unwrap();
        assert!(changed.selectors.is_empty() && changed.keyframes.is_empty());
    }

    #[test]
    fn keyframes_changes_are_reported_by_name() {
        let a = sheet(".a { color: red }");
        let b = sheet(".a { color: red } @keyframes spin { to { rotate: 1turn } }");
        let changed = changed_selectors(std::slice::from_ref(&a), &[b]).unwrap();
        assert!(changed.selectors.is_empty());
        assert_eq!(changed.keyframes, [Arc::<str>::from("spin")]);
    }

    #[test]
    fn imports_change_with_the_rules_they_import() {
        let outer = Stylesheet::parse(
            "@import url(x.css); .a { color: red }",
            Origin::Author,
            None,
        );
        let before = Arc::new(outer.clone());
        let mut loaded = outer;
        loaded.imports[0].stylesheet = Some(sheet(".x, .y > p { color: blue }"));
        let changed = changed_selectors(&[before], &[Arc::new(loaded)]).unwrap();
        assert_eq!(texts(&changed.selectors), [".x", ".y > p"]);
        // Imports without their sheets change nothing by themselves.
        let i = sheet("@import url(x.css); .a { color: red }");
        let j = sheet("@import url(y.css); .a { color: red }");
        assert!(changed_selectors(&[i], &[j]).unwrap().selectors.is_empty());
    }
}
