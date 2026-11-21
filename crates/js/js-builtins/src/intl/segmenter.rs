//! `Intl.Segmenter` (ECMA-402 §18): grapheme, word and sentence
//! segmentation with ICU4X's rule-based segmenters (UAX #29). Word
//! segmentation of scripts without spaces (CJK, Thai, …) uses the
//! rule-based fallback only (no dictionary/LSTM data, to keep the binary
//! small).

use std::rc::Rc;

use icu_segmenter::options::{SentenceBreakInvariantOptions, WordBreakInvariantOptions};
use icu_segmenter::{GraphemeClusterSegmenter, SentenceSegmenter, WordSegmenter};
use oxide_js_vm::{CallCtx, HostClass, JsResult, JsStr, ObjRef, PropertyKey, Value, Vm};

use super::{
    alloc_intl, canonicalize_locale_list, data_of, get_options_object, get_string_option,
    host_slot, make_service, put, put_str, resolve_locale, set_host_slot, this_data,
};

pub(crate) static CLASS: HostClass = HostClass {
    name: "Intl.Segmenter",
    parent: None,
    exotic: None,
};
static SEGMENTS: HostClass = HostClass {
    name: "Segments",
    parent: None,
    exotic: None,
};
static ITERATOR: HostClass = HostClass {
    name: "Segment Iterator",
    parent: None,
    exotic: None,
};

const PROTO: &str = "Intl.Segmenter.prototype";
const SEGMENTS_PROTO: &str = "%SegmentsPrototype%";
const ITERATOR_PROTO: &str = "%SegmentIteratorPrototype%";

/// The resolved state of a segmenter.
#[derive(Debug)]
pub(crate) struct SegmenterData {
    locale: String,
    granularity: String,
}

/// A segmented string: break positions (UTF-16 indices) and word-likeness.
#[derive(Debug)]
struct SegmentsData {
    input: JsStr,
    word: bool,
    breaks: Vec<usize>,
    word_like: Vec<bool>,
}

impl SegmentsData {
    fn new(input: JsStr, granularity: &str) -> Self {
        let u = input.units();
        let mut word_like = Vec::new();
        let breaks: Vec<usize> = match granularity {
            "word" => {
                let seg = WordSegmenter::new_for_non_complex_scripts(
                    WordBreakInvariantOptions::default(),
                );
                let mut it = seg.segment_utf16(u);
                let mut v = Vec::new();
                while let Some(b) = it.next() {
                    if !v.is_empty() {
                        word_like.push(it.is_word_like());
                    }
                    v.push(b);
                }
                v
            }
            "sentence" => SentenceSegmenter::new(SentenceBreakInvariantOptions::default())
                .segment_utf16(u)
                .collect(),
            _ => GraphemeClusterSegmenter::new().segment_utf16(u).collect(),
        };
        let mut breaks = breaks;
        if breaks.first() != Some(&0) {
            breaks.insert(0, 0);
            if granularity == "word" {
                word_like.insert(0, false);
            }
        }
        if breaks.last() != Some(&u.len()) {
            breaks.push(u.len());
            if granularity == "word" {
                word_like.push(false);
            }
        }
        SegmentsData {
            input,
            word: granularity == "word",
            breaks,
            word_like,
        }
    }

    /// The segment index containing code unit `n`.
    fn segment_at(&self, n: usize) -> Option<usize> {
        if n >= self.input.len() {
            return None;
        }
        match self.breaks.binary_search(&n) {
            Ok(i) => Some(i),
            Err(i) => Some(i - 1),
        }
    }

    /// CreateSegmentDataObject for segment `i`.
    fn segment_object(&self, vm: &mut Vm, i: usize) -> Value {
        let (s, e) = (self.breaks[i], self.breaks[i + 1]);
        let o = vm.new_object();
        put(vm, o, "segment", Value::String(self.input.slice(s, e)));
        put(vm, o, "index", Value::Number(s as f64));
        put(vm, o, "input", Value::String(self.input.clone()));
        if self.word {
            let wl = self.word_like.get(i).copied().unwrap_or(false);
            put(vm, o, "isWordLike", Value::Bool(wl));
        }
        Value::Object(o)
    }
}

pub(super) fn init(vm: &mut Vm, intl: ObjRef) {
    let (_c, proto) = make_service(vm, intl, "Segmenter", 0, construct, PROTO);
    vm.define_method(proto, "segment", 1, |vm, c| {
        let d =
            this_data::<SegmenterData>(vm, &c.this, &CLASS, "Intl.Segmenter.prototype.segment")?;
        let s = vm.to_string(&c.arg(0))?;
        let data = SegmentsData::new(s, &d.granularity);
        let o = alloc_intl(vm, None, SEGMENTS_PROTO, &SEGMENTS, data)?;
        Ok(Value::Object(o))
    });
    vm.define_method(proto, "resolvedOptions", 0, |vm, c| {
        let d = this_data::<SegmenterData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.Segmenter.prototype.resolvedOptions",
        )?;
        let o = vm.new_object();
        put_str(vm, o, "locale", &d.locale);
        put_str(vm, o, "granularity", &d.granularity);
        Ok(Value::Object(o))
    });

    // %SegmentsPrototype%
    let sp = vm.new_object();
    vm.intrinsics_mut().extra.insert(SEGMENTS_PROTO, sp);
    vm.define_method(sp, "containing", 1, |vm, c| {
        let d =
            this_data::<SegmentsData>(vm, &c.this, &SEGMENTS, "%Segments.prototype%.containing")?;
        let n = vm.to_integer_or_infinity(&c.arg(0))?;
        if n < 0.0 || n >= d.input.len() as f64 {
            return Ok(Value::Undefined);
        }
        match d.segment_at(n as usize) {
            Some(i) => Ok(d.segment_object(vm, i)),
            None => Ok(Value::Undefined),
        }
    });
    let iter_key = PropertyKey::Symbol(vm.symbols.iterator.clone());
    let f = vm.new_native("[Symbol.iterator]", 0, segments_iterator, false);
    vm.define_value(
        sp,
        iter_key,
        Value::Object(f),
        oxide_js_vm::shape::attrs::WC,
    );

    // %SegmentIteratorPrototype%
    let ip_parent = vm.intrinsics().iterator_prototype;
    let ip = vm.new_object_with(Some(ip_parent), oxide_js_vm::ObjectKind::Ordinary);
    vm.intrinsics_mut().extra.insert(ITERATOR_PROTO, ip);
    crate::util::to_string_tag(vm, ip, "Segmenter String Iterator");
    vm.define_method(ip, "next", 0, |vm, c| {
        let d = this_data::<Rc<SegmentsData>>(
            vm,
            &c.this,
            &ITERATOR,
            "%SegmentIterator.prototype%.next",
        )?;
        let Value::Object(o) = c.this else {
            return Err(vm.type_error("not a Segment Iterator"));
        };
        let pos = match host_slot(vm, o, 0) {
            Some(Value::Number(n)) => n as usize,
            _ => 0,
        };
        if pos + 1 >= d.breaks.len() {
            return Ok(vm.create_iter_result(Value::Undefined, true));
        }
        set_host_slot(vm, o, 0, Value::Number((pos + 1) as f64));
        let v = d.segment_object(vm, pos);
        Ok(vm.create_iter_result(v, false))
    });
}

fn segments_iterator(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(d) = data_of::<SegmentsData>(vm, &c.this, &SEGMENTS) else {
        return Err(
            vm.type_error("%Segments.prototype%[@@iterator] called on incompatible receiver")
        );
    };
    // Share the break table with the iterator.
    let shared = Rc::new(SegmentsData {
        input: d.input.clone(),
        word: d.word,
        breaks: d.breaks.clone(),
        word_like: d.word_like.clone(),
    });
    let o = alloc_intl(vm, None, ITERATOR_PROTO, &ITERATOR, shared)?;
    set_host_slot(vm, o, 0, Value::Number(0.0));
    Ok(Value::Object(o))
}

fn construct(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Constructor Intl.Segmenter requires 'new'"));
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
    let granularity = get_string_option(
        vm,
        opts,
        "granularity",
        &["grapheme", "word", "sentence"],
        Some("grapheme"),
    )?
    .unwrap_or_default();
    let d = SegmenterData {
        locale: r.locale,
        granularity,
    };
    let o = alloc_intl(vm, Some(nt), PROTO, &CLASS, d)?;
    Ok(Value::Object(o))
}
