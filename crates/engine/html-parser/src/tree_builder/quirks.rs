//! Quirks-mode determination from a DOCTYPE token.
//!
//! <https://html.spec.whatwg.org/multipage/parsing.html#the-initial-insertion-mode>

use super::sink::QuirksMode;
use crate::tokenizer::Doctype;

/// Public identifiers that trigger quirks mode when they match exactly.
const QUIRKY_PUBLIC_EXACT: &[&str] = &[
    "-//w3o//dtd w3 html strict 3.0//en//",
    "-/w3c/dtd html 4.0 transitional/en",
    "html",
];

/// System identifiers that trigger quirks mode when they match exactly.
const QUIRKY_SYSTEM_EXACT: &[&str] =
    &["http://www.ibm.com/data/dtd/v11/ibmxhtml1-transitional.dtd"];

/// Public identifier prefixes that trigger quirks mode.
const QUIRKY_PUBLIC_PREFIXES: &[&str] = &[
    "+//silmaril//dtd html pro v0r11 19970101//",
    "-//as//dtd html 3.0 aswedit + extensions//",
    "-//advasoft ltd//dtd html 3.0 aswedit + extensions//",
    "-//ietf//dtd html 2.0 level 1//",
    "-//ietf//dtd html 2.0 level 2//",
    "-//ietf//dtd html 2.0 strict level 1//",
    "-//ietf//dtd html 2.0 strict level 2//",
    "-//ietf//dtd html 2.0 strict//",
    "-//ietf//dtd html 2.0//",
    "-//ietf//dtd html 2.1e//",
    "-//ietf//dtd html 3.0//",
    "-//ietf//dtd html 3.2 final//",
    "-//ietf//dtd html 3.2//",
    "-//ietf//dtd html 3//",
    "-//ietf//dtd html level 0//",
    "-//ietf//dtd html level 1//",
    "-//ietf//dtd html level 2//",
    "-//ietf//dtd html level 3//",
    "-//ietf//dtd html strict level 0//",
    "-//ietf//dtd html strict level 1//",
    "-//ietf//dtd html strict level 2//",
    "-//ietf//dtd html strict level 3//",
    "-//ietf//dtd html strict//",
    "-//ietf//dtd html//",
    "-//metrius//dtd metrius presentational//",
    "-//microsoft//dtd internet explorer 2.0 html strict//",
    "-//microsoft//dtd internet explorer 2.0 html//",
    "-//microsoft//dtd internet explorer 2.0 tables//",
    "-//microsoft//dtd internet explorer 3.0 html strict//",
    "-//microsoft//dtd internet explorer 3.0 html//",
    "-//microsoft//dtd internet explorer 3.0 tables//",
    "-//netscape comm. corp.//dtd html//",
    "-//netscape comm. corp.//dtd strict html//",
    "-//o'reilly and associates//dtd html 2.0//",
    "-//o'reilly and associates//dtd html extended 1.0//",
    "-//o'reilly and associates//dtd html extended relaxed 1.0//",
    "-//sq//dtd html 2.0 hotmetal + extensions//",
    "-//softquad software//dtd hotmetal pro 6.0::19990601::extensions to html 4.0//",
    "-//softquad//dtd hotmetal pro 4.0::19971010::extensions to html 4.0//",
    "-//spyglass//dtd html 2.0 extended//",
    "-//sun microsystems corp.//dtd hotjava html//",
    "-//sun microsystems corp.//dtd hotjava strict html//",
    "-//w3c//dtd html 3 1995-03-24//",
    "-//w3c//dtd html 3.2 draft//",
    "-//w3c//dtd html 3.2 final//",
    "-//w3c//dtd html 3.2//",
    "-//w3c//dtd html 3.2s draft//",
    "-//w3c//dtd html 4.0 frameset//",
    "-//w3c//dtd html 4.0 transitional//",
    "-//w3c//dtd html experimental 19960712//",
    "-//w3c//dtd html experimental 970421//",
    "-//w3c//dtd w3 html//",
    "-//w3o//dtd w3 html 3.0//",
    "-//webtechs//dtd mozilla html 2.0//",
    "-//webtechs//dtd mozilla html//",
];

/// Prefixes that mean quirks without a system identifier and
/// limited-quirks with one.
const HTML401_PREFIXES: &[&str] = &[
    "-//w3c//dtd html 4.01 frameset//",
    "-//w3c//dtd html 4.01 transitional//",
];

/// Public identifier prefixes that trigger limited-quirks mode.
const LIMITED_QUIRKY_PUBLIC_PREFIXES: &[&str] = &[
    "-//w3c//dtd xhtml 1.0 frameset//",
    "-//w3c//dtd xhtml 1.0 transitional//",
];

fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// Returns the document mode implied by `doctype` (for a document that is
/// not an iframe srcdoc document and whose mode may change).
pub fn quirks_mode_for_doctype(doctype: &Doctype) -> QuirksMode {
    if doctype.force_quirks || doctype.name.as_deref() != Some("html") {
        return QuirksMode::Quirks;
    }
    let public = doctype.public_id.as_deref();
    let system = doctype.system_id.as_deref();
    if let Some(public) = public
        && (QUIRKY_PUBLIC_EXACT
            .iter()
            .any(|p| public.eq_ignore_ascii_case(p))
            || QUIRKY_PUBLIC_PREFIXES
                .iter()
                .any(|p| starts_with_ci(public, p)))
    {
        return QuirksMode::Quirks;
    }
    if let Some(system) = system
        && QUIRKY_SYSTEM_EXACT
            .iter()
            .any(|s| system.eq_ignore_ascii_case(s))
    {
        return QuirksMode::Quirks;
    }
    if let Some(public) = public {
        if HTML401_PREFIXES.iter().any(|p| starts_with_ci(public, p)) {
            return if system.is_none_or(str::is_empty) {
                QuirksMode::Quirks
            } else {
                QuirksMode::LimitedQuirks
            };
        }
        if LIMITED_QUIRKY_PUBLIC_PREFIXES
            .iter()
            .any(|p| starts_with_ci(public, p))
        {
            return QuirksMode::LimitedQuirks;
        }
    }
    QuirksMode::NoQuirks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doctype(name: Option<&str>, public: Option<&str>, system: Option<&str>) -> Doctype {
        Doctype {
            name: name.map(str::to_owned),
            public_id: public.map(str::to_owned),
            system_id: system.map(str::to_owned),
            force_quirks: false,
        }
    }

    #[test]
    fn html5_doctype_is_no_quirks() {
        assert_eq!(
            quirks_mode_for_doctype(&doctype(Some("html"), None, None)),
            QuirksMode::NoQuirks
        );
        assert_eq!(
            quirks_mode_for_doctype(&doctype(Some("html"), None, Some("about:legacy-compat"))),
            QuirksMode::NoQuirks
        );
    }

    #[test]
    fn force_quirks_and_wrong_name_are_quirks() {
        let mut d = doctype(Some("html"), None, None);
        d.force_quirks = true;
        assert_eq!(quirks_mode_for_doctype(&d), QuirksMode::Quirks);
        assert_eq!(
            quirks_mode_for_doctype(&doctype(Some("foo"), None, None)),
            QuirksMode::Quirks
        );
        assert_eq!(
            quirks_mode_for_doctype(&doctype(None, None, None)),
            QuirksMode::Quirks
        );
    }

    #[test]
    fn legacy_public_identifiers() {
        assert_eq!(
            quirks_mode_for_doctype(&doctype(
                Some("html"),
                Some("-//W3C//DTD HTML 3.2 Final//EN"),
                None
            )),
            QuirksMode::Quirks
        );
        assert_eq!(
            quirks_mode_for_doctype(&doctype(Some("html"), Some("HTML"), None)),
            QuirksMode::Quirks
        );
        assert_eq!(
            quirks_mode_for_doctype(&doctype(
                Some("html"),
                None,
                Some("http://www.ibm.com/data/dtd/v11/ibmxhtml1-transitional.dtd")
            )),
            QuirksMode::Quirks
        );
    }

    #[test]
    fn html401_depends_on_system_identifier() {
        let public = Some("-//W3C//DTD HTML 4.01 Transitional//EN");
        assert_eq!(
            quirks_mode_for_doctype(&doctype(Some("html"), public, None)),
            QuirksMode::Quirks
        );
        assert_eq!(
            quirks_mode_for_doctype(&doctype(
                Some("html"),
                public,
                Some("http://www.w3.org/TR/html4/loose.dtd")
            )),
            QuirksMode::LimitedQuirks
        );
        assert_eq!(
            quirks_mode_for_doctype(&doctype(Some("html"), public, Some(""))),
            QuirksMode::Quirks
        );
    }

    #[test]
    fn xhtml_transitional_is_limited_quirks() {
        assert_eq!(
            quirks_mode_for_doctype(&doctype(
                Some("html"),
                Some("-//W3C//DTD XHTML 1.0 Transitional//EN"),
                None
            )),
            QuirksMode::LimitedQuirks
        );
        assert_eq!(
            quirks_mode_for_doctype(&doctype(
                Some("html"),
                Some("-//W3C//DTD XHTML 1.1//EN"),
                None
            )),
            QuirksMode::NoQuirks
        );
    }
}
