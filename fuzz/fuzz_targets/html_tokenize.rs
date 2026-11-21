//! Tokenizes arbitrary input in every initial state. Must never panic.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rustomium_html_parser::testing::{TokenizerState, tokenize};

const STATES: [TokenizerState; 6] = [
    TokenizerState::Data,
    TokenizerState::Plaintext,
    TokenizerState::Rcdata,
    TokenizerState::Rawtext,
    TokenizerState::ScriptData,
    TokenizerState::CdataSection,
];

fuzz_target!(|data: &[u8]| {
    let Some((&selector, rest)) = data.split_first() else {
        return;
    };
    let input = String::from_utf8_lossy(rest);
    let state = STATES[usize::from(selector) % STATES.len()];
    let _ = tokenize(&input, state, Some("title"));
});
