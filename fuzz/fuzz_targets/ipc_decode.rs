//! Decodes arbitrary bytes as an IPC message, as a privileged process does
//! with data from a compromised renderer. Decoding must never panic, and any
//! message that decodes must re-encode to an equal message.
#![no_main]

use std::collections::BTreeMap;

use libfuzzer_sys::fuzz_target;
use rustomium_ipc::wire::{decode, encode};
use serde::{Deserialize, Serialize};

/// Covers the serde shapes real protocol messages use.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum Sample {
    Unit,
    Navigate {
        frame: u64,
        url: String,
        headers: Vec<(String, String)>,
    },
    Resize(u32, u32),
    Blob(Vec<u8>),
    Nested(Option<Box<Sample>>),
    Map(BTreeMap<String, i64>),
    Float(f32),
}

fuzz_target!(|data: &[u8]| {
    if let Ok(msg) = decode::<Sample>(data) {
        let bytes = encode(&msg).expect("decoded message re-encodes");
        let again: Sample = decode(&bytes).expect("re-encoded message decodes");
        // NaN != NaN, so compare encodings rather than values.
        assert_eq!(encode(&again).expect("encodes"), bytes);
    }
});
