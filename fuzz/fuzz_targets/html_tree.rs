//! Parses arbitrary input into the DOM as a document and as fragments, then
//! serializes the result. Must never panic.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rustomium_dom::testing::tree_construction;

const CONTEXTS: [Option<&str>; 6] = [
    None,
    Some("body"),
    Some("table"),
    Some("select"),
    Some("svg svg"),
    Some("template"),
];

fuzz_target!(|data: &[u8]| {
    let Some((&selector, rest)) = data.split_first() else {
        return;
    };
    let input = String::from_utf8_lossy(rest);
    let context = CONTEXTS[usize::from(selector) % CONTEXTS.len()];
    let _ = tree_construction(&input, context, selector & 0x80 != 0);
});
