//! `Intl.ListFormat` (ECMA-402 §13).

use std::fmt;

use icu_list::options::{ListFormatterOptions, ListLength};
use icu_list::{ListFormatter, ListFormatterPreferences};
use oxide_js_vm::{CallCtx, HostClass, JsResult, ObjRef, Value, Vm};
use writeable::{Part, PartsWrite, Writeable};

use super::{
    alloc_intl, canonicalize_locale_list, get_options_object, get_string_option, make_service,
    put_str, resolve_locale, this_data,
};

pub(crate) static CLASS: HostClass = HostClass {
    name: "Intl.ListFormat",
    parent: None,
    exotic: None,
};

const PROTO: &str = "Intl.ListFormat.prototype";

/// The resolved state of a list format.
#[derive(Debug)]
pub(crate) struct ListFormatData {
    locale: String,
    ty: String,
    style: String,
    formatter: Option<ListFormatter>,
}

#[derive(Default)]
struct Sink {
    s: String,
    elements: Vec<(usize, usize)>,
}

impl fmt::Write for Sink {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.s.push_str(s);
        Ok(())
    }
}

impl PartsWrite for Sink {
    type SubPartsWrite = Sink;
    fn with_part(
        &mut self,
        part: Part,
        mut f: impl FnMut(&mut Self::SubPartsWrite) -> fmt::Result,
    ) -> fmt::Result {
        let start = self.s.len();
        f(self)?;
        if part == icu_list::parts::ELEMENT {
            self.elements.push((start, self.s.len()));
        }
        Ok(())
    }
}

impl ListFormatData {
    /// Creates the formatter for a locale / type / style.
    pub(crate) fn new(
        locale: String,
        data_locale: &icu_locale::Locale,
        ty: &str,
        style: &str,
    ) -> Self {
        let prefs: ListFormatterPreferences = data_locale.into();
        let mut o = ListFormatterOptions::default();
        o.length = Some(match style {
            "short" => ListLength::Short,
            "narrow" => ListLength::Narrow,
            _ => ListLength::Wide,
        });
        let formatter = match ty {
            "disjunction" => ListFormatter::try_new_or(prefs, o),
            "unit" => ListFormatter::try_new_unit(prefs, o),
            _ => ListFormatter::try_new_and(prefs, o),
        }
        .ok();
        ListFormatData {
            locale,
            ty: ty.to_string(),
            style: style.to_string(),
            formatter,
        }
    }

    /// CreatePartsFromList: `(is_element, text)` pieces.
    pub(crate) fn parts(&self, list: &[String]) -> Vec<(bool, String)> {
        let Some(f) = &self.formatter else {
            return list.iter().map(|s| (true, s.clone())).collect();
        };
        let w = f.format(list.iter().map(String::as_str));
        let mut sink = Sink::default();
        let _ = w.write_to_parts(&mut sink);
        let mut out = Vec::new();
        let mut pos = 0;
        for (s, e) in &sink.elements {
            if *s > pos {
                out.push((false, sink.s[pos..*s].to_string()));
            }
            out.push((true, sink.s[*s..*e].to_string()));
            pos = *e;
        }
        if pos < sink.s.len() {
            out.push((false, sink.s[pos..].to_string()));
        }
        out
    }
}

pub(super) fn init(vm: &mut Vm, intl: ObjRef) {
    let (_c, proto) = make_service(vm, intl, "ListFormat", 0, construct, PROTO);
    vm.define_method(proto, "format", 1, |vm, c| {
        let d =
            this_data::<ListFormatData>(vm, &c.this, &CLASS, "Intl.ListFormat.prototype.format")?;
        let list = string_list_from_iterable(vm, &c.arg(0))?;
        let s: String = d.parts(&list).into_iter().map(|(_, s)| s).collect();
        Ok(Value::str(&s))
    });
    vm.define_method(proto, "formatToParts", 1, |vm, c| {
        let d = this_data::<ListFormatData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.ListFormat.prototype.formatToParts",
        )?;
        let list = string_list_from_iterable(vm, &c.arg(0))?;
        let mut vals = Vec::new();
        for (el, s) in d.parts(&list) {
            let o = vm.new_object();
            put_str(vm, o, "type", if el { "element" } else { "literal" });
            put_str(vm, o, "value", &s);
            vals.push(Value::Object(o));
        }
        Ok(Value::Object(vm.new_array(vals)))
    });
    vm.define_method(proto, "resolvedOptions", 0, |vm, c| {
        let d = this_data::<ListFormatData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.ListFormat.prototype.resolvedOptions",
        )?;
        let o = vm.new_object();
        put_str(vm, o, "locale", &d.locale);
        put_str(vm, o, "type", &d.ty);
        put_str(vm, o, "style", &d.style);
        Ok(Value::Object(o))
    });
}

/// StringListFromIterable (§13.5.3).
fn string_list_from_iterable(vm: &mut Vm, v: &Value) -> JsResult<Vec<String>> {
    if v.is_undefined() {
        return Ok(Vec::new());
    }
    let (it, next) = vm.get_iterator(v)?;
    let mut out = Vec::new();
    while let Some(x) = vm.iterator_step_value(&it, &next)? {
        match &x {
            Value::String(s) => out.push(s.to_rust_string()),
            _ => {
                let err = vm.type_error("Iterable yielded a non-String value");
                vm.iterator_close(&it)?;
                return Err(err);
            }
        }
    }
    Ok(out)
}

fn construct(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Constructor Intl.ListFormat requires 'new'"));
    };
    let requested = canonicalize_locale_list(vm, &c.arg(0))?;
    let opts = get_options_object(vm, &c.arg(1))?;
    get_string_option(
        vm,
        opts,
        "localeMatcher",
        &["lookup", "best fit"],
        Some("best fit"),
    )?;
    let r = resolve_locale(&requested, &[], &[], |_, _| Vec::new());
    let ty = get_string_option(
        vm,
        opts,
        "type",
        &["conjunction", "disjunction", "unit"],
        Some("conjunction"),
    )?
    .unwrap_or_default();
    let style = get_string_option(
        vm,
        opts,
        "style",
        &["long", "short", "narrow"],
        Some("long"),
    )?
    .unwrap_or_default();
    let d = ListFormatData::new(r.locale, &r.data_locale, &ty, &style);
    let o = alloc_intl(vm, Some(nt), PROTO, &CLASS, d)?;
    Ok(Value::Object(o))
}
