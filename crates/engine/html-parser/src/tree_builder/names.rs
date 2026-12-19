//! Interned element names and the case-fixing tables used by tree construction.
//!
//! Every tag name that the tree construction algorithm mentions is a static
//! [`Atom`], so the hot paths (scope checks, "is the current node a ..."
//! tests) compare integers. Other names are interned per parser on demand.

use std::collections::HashMap;

/// An interned local name. Static atoms are listed below; dynamic ones are
/// allocated by [`Atoms::intern`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Atom(pub(crate) u32);

macro_rules! atoms {
    ($($name:ident => $s:literal),* $(,)?) => {
        #[allow(non_camel_case_types, clippy::upper_case_acronyms, dead_code)]
        #[repr(u32)]
        enum AtomIndex { $($name),* }
        $(pub(crate) const $name: Atom = Atom(AtomIndex::$name as u32);)*
        const STATIC_ATOMS: &[&str] = &[$($s),*];
        fn static_atom(s: &str) -> Option<Atom> {
            match s {
                $($s => Some($name),)*
                _ => None,
            }
        }
    };
}

atoms! {
    A => "a", ADDRESS => "address", APPLET => "applet", AREA => "area",
    ARTICLE => "article", ASIDE => "aside", B => "b", BASE => "base",
    BASEFONT => "basefont", BGSOUND => "bgsound", BIG => "big",
    BLOCKQUOTE => "blockquote", BODY => "body", BR => "br", BUTTON => "button",
    CAPTION => "caption", CENTER => "center", CODE => "code", COL => "col",
    COLGROUP => "colgroup", DD => "dd", DETAILS => "details", DIALOG => "dialog",
    DIR => "dir", DIV => "div", DL => "dl", DT => "dt", EM => "em",
    EMBED => "embed", FIELDSET => "fieldset", FIGCAPTION => "figcaption",
    FIGURE => "figure", FONT => "font", FOOTER => "footer", FORM => "form",
    FRAME => "frame", FRAMESET => "frameset", H1 => "h1", H2 => "h2",
    H3 => "h3", H4 => "h4", H5 => "h5", H6 => "h6", HEAD => "head",
    HEADER => "header", HGROUP => "hgroup", HR => "hr", HTML => "html",
    I => "i", IFRAME => "iframe", IMAGE => "image", IMG => "img",
    INPUT => "input", KEYGEN => "keygen", LI => "li", LINK => "link",
    LISTING => "listing", MAIN => "main", MARQUEE => "marquee", MENU => "menu",
    META => "meta", NAV => "nav", NOBR => "nobr", NOEMBED => "noembed",
    NOFRAMES => "noframes", NOSCRIPT => "noscript", OBJECT => "object",
    OL => "ol", OPTGROUP => "optgroup", OPTION => "option", P => "p",
    PARAM => "param", PLAINTEXT => "plaintext", PRE => "pre", RB => "rb",
    RP => "rp", RT => "rt", RTC => "rtc", RUBY => "ruby", S => "s",
    SCRIPT => "script", SEARCH => "search", SECTION => "section",
    SELECT => "select", SMALL => "small", SOURCE => "source", SPAN => "span",
    STRIKE => "strike", STRONG => "strong", STYLE => "style", SUB => "sub",
    SUMMARY => "summary", SUP => "sup", TABLE => "table", TBODY => "tbody",
    TD => "td", TEMPLATE => "template", TEXTAREA => "textarea", TFOOT => "tfoot",
    TH => "th", THEAD => "thead", TITLE => "title", TR => "tr", TRACK => "track",
    TT => "tt", U => "u", UL => "ul", VAR => "var", WBR => "wbr", XMP => "xmp",
    MATH => "math", SVG => "svg", MI => "mi", MO => "mo", MN => "mn",
    MS => "ms", MTEXT => "mtext", ANNOTATION_XML => "annotation-xml",
    MGLYPH => "mglyph", MALIGNMARK => "malignmark",
    FOREIGN_OBJECT => "foreignObject", DESC => "desc",
}

/// Number of static atoms (their indices are `0..STATIC_ATOM_COUNT`).
pub(crate) const STATIC_ATOM_COUNT: usize = STATIC_ATOMS.len();

/// Per-parser name interner.
#[derive(Debug, Default)]
pub(crate) struct Atoms {
    dynamic: HashMap<Box<str>, Atom>,
    names: Vec<Box<str>>,
}

impl Atoms {
    /// Returns the atom for `name`, allocating one if needed.
    pub(crate) fn intern(&mut self, name: &str) -> Atom {
        if let Some(atom) = self.get(name) {
            return atom;
        }
        let atom = Atom(u32::try_from(STATIC_ATOMS.len() + self.names.len()).unwrap_or(u32::MAX));
        self.names.push(name.into());
        self.dynamic.insert(name.into(), atom);
        atom
    }

    /// Returns the atom for `name` if it has been interned.
    pub(crate) fn get(&self, name: &str) -> Option<Atom> {
        static_atom(name).or_else(|| self.dynamic.get(name).copied())
    }

    /// The string for `atom`.
    pub(crate) fn name(&self, atom: Atom) -> &str {
        let i = atom.0 as usize;
        match STATIC_ATOMS.get(i) {
            Some(s) => s,
            None => self
                .names
                .get(i - STATIC_ATOMS.len())
                .map_or("", |s| s.as_ref()),
        }
    }

    /// Number of atoms allocated so far (an upper bound for atom indices).
    pub(crate) fn len(&self) -> usize {
        STATIC_ATOMS.len() + self.names.len()
    }
}

/// The SVG tag name case fix-ups.
///
/// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-inforeign>
pub(crate) fn adjust_svg_tag_name(name: &str) -> Option<&'static str> {
    Some(match name {
        "altglyph" => "altGlyph",
        "altglyphdef" => "altGlyphDef",
        "altglyphitem" => "altGlyphItem",
        "animatecolor" => "animateColor",
        "animatemotion" => "animateMotion",
        "animatetransform" => "animateTransform",
        "clippath" => "clipPath",
        "feblend" => "feBlend",
        "fecolormatrix" => "feColorMatrix",
        "fecomponenttransfer" => "feComponentTransfer",
        "fecomposite" => "feComposite",
        "feconvolvematrix" => "feConvolveMatrix",
        "fediffuselighting" => "feDiffuseLighting",
        "fedisplacementmap" => "feDisplacementMap",
        "fedistantlight" => "feDistantLight",
        "fedropshadow" => "feDropShadow",
        "feflood" => "feFlood",
        "fefunca" => "feFuncA",
        "fefuncb" => "feFuncB",
        "fefuncg" => "feFuncG",
        "fefuncr" => "feFuncR",
        "fegaussianblur" => "feGaussianBlur",
        "feimage" => "feImage",
        "femerge" => "feMerge",
        "femergenode" => "feMergeNode",
        "femorphology" => "feMorphology",
        "feoffset" => "feOffset",
        "fepointlight" => "fePointLight",
        "fespecularlighting" => "feSpecularLighting",
        "fespotlight" => "feSpotLight",
        "fetile" => "feTile",
        "feturbulence" => "feTurbulence",
        "foreignobject" => "foreignObject",
        "glyphref" => "glyphRef",
        "lineargradient" => "linearGradient",
        "radialgradient" => "radialGradient",
        "textpath" => "textPath",
        _ => return None,
    })
}

/// The SVG attribute name case fix-ups ("adjust SVG attributes").
///
/// <https://html.spec.whatwg.org/multipage/parsing.html#adjust-svg-attributes>
pub(crate) fn adjust_svg_attribute_name(name: &str) -> Option<&'static str> {
    Some(match name {
        "attributename" => "attributeName",
        "attributetype" => "attributeType",
        "basefrequency" => "baseFrequency",
        "baseprofile" => "baseProfile",
        "calcmode" => "calcMode",
        "clippathunits" => "clipPathUnits",
        "diffuseconstant" => "diffuseConstant",
        "edgemode" => "edgeMode",
        "filterunits" => "filterUnits",
        "glyphref" => "glyphRef",
        "gradienttransform" => "gradientTransform",
        "gradientunits" => "gradientUnits",
        "kernelmatrix" => "kernelMatrix",
        "kernelunitlength" => "kernelUnitLength",
        "keypoints" => "keyPoints",
        "keysplines" => "keySplines",
        "keytimes" => "keyTimes",
        "lengthadjust" => "lengthAdjust",
        "limitingconeangle" => "limitingConeAngle",
        "markerheight" => "markerHeight",
        "markerunits" => "markerUnits",
        "markerwidth" => "markerWidth",
        "maskcontentunits" => "maskContentUnits",
        "maskunits" => "maskUnits",
        "numoctaves" => "numOctaves",
        "pathlength" => "pathLength",
        "patterncontentunits" => "patternContentUnits",
        "patterntransform" => "patternTransform",
        "patternunits" => "patternUnits",
        "pointsatx" => "pointsAtX",
        "pointsaty" => "pointsAtY",
        "pointsatz" => "pointsAtZ",
        "preservealpha" => "preserveAlpha",
        "preserveaspectratio" => "preserveAspectRatio",
        "primitiveunits" => "primitiveUnits",
        "refx" => "refX",
        "refy" => "refY",
        "repeatcount" => "repeatCount",
        "repeatdur" => "repeatDur",
        "requiredextensions" => "requiredExtensions",
        "requiredfeatures" => "requiredFeatures",
        "specularconstant" => "specularConstant",
        "specularexponent" => "specularExponent",
        "spreadmethod" => "spreadMethod",
        "startoffset" => "startOffset",
        "stddeviation" => "stdDeviation",
        "stitchtiles" => "stitchTiles",
        "surfacescale" => "surfaceScale",
        "systemlanguage" => "systemLanguage",
        "tablevalues" => "tableValues",
        "targetx" => "targetX",
        "targety" => "targetY",
        "textlength" => "textLength",
        "viewbox" => "viewBox",
        "viewtarget" => "viewTarget",
        "xchannelselector" => "xChannelSelector",
        "ychannelselector" => "yChannelSelector",
        "zoomandpan" => "zoomAndPan",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_and_dynamic_atoms_round_trip() {
        let mut atoms = Atoms::default();
        assert_eq!(atoms.intern("div"), DIV);
        assert_eq!(atoms.name(FOREIGN_OBJECT), "foreignObject");
        let custom = atoms.intern("my-element");
        assert_eq!(atoms.intern("my-element"), custom);
        assert_eq!(atoms.name(custom), "my-element");
        assert_eq!(atoms.get("unknown"), None);
        assert!(atoms.len() > custom.0 as usize);
    }
}
