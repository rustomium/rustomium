//! The WebVTT parser (`rustomium_media::webvtt`): file parsing, cue
//! settings and the cue-text tokenizer/tree builder. Nothing may panic,
//! times must be finite and non-negative, percentages in range, and the
//! plain text of a cue must not contain markup characters produced by tags.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rustomium_media::webvtt::{self, CueNode, LinePosition, MAX_CUE_DEPTH, MAX_CUES};

fn depth(nodes: &[CueNode]) -> usize {
    nodes
        .iter()
        .map(|n| match n {
            CueNode::Element { children, .. } => 1 + depth(children),
            CueNode::Text(_) | CueNode::Timestamp(_) => 0,
        })
        .max()
        .unwrap_or(0)
}

fn check_text(text: &str) {
    let nodes = webvtt::parse_cue_text(text);
    assert!(depth(&nodes) <= MAX_CUE_DEPTH);
    let plain = webvtt::cue_plain_text(text);
    // Tags never leak into plain text; only character references make '<'.
    assert!(text.contains('&') || !plain.contains('<'));
    // References only shrink text, tags are removed.
    assert!(plain.chars().count() <= text.chars().count());
}

fuzz_target!(|data: &[u8]| {
    // Raw cue text, without the file wrapper.
    if let Ok(s) = std::str::from_utf8(data) {
        check_text(s);
    }
    // Prefix the signature so most inputs reach the block parser.
    let mut prefixed = b"WEBVTT\n\n".to_vec();
    prefixed.extend_from_slice(data);
    for input in [data, &prefixed[..]] {
        let Ok(file) = webvtt::parse(input) else {
            continue;
        };
        assert!(file.cues.len() <= MAX_CUES);
        for cue in &file.cues {
            assert!(cue.start.is_finite() && cue.start >= 0.0);
            assert!(cue.end.is_finite() && cue.end >= 0.0);
            let s = &cue.settings;
            assert!((0.0..=100.0).contains(&s.size));
            if let Some(p) = s.position {
                assert!((0.0..=100.0).contains(&p));
            }
            match s.line {
                Some(LinePosition::Percent(p)) => assert!((0.0..=100.0).contains(&p)),
                Some(LinePosition::Lines(n)) => assert!(n.is_finite()),
                None => {}
            }
            if s.region.is_some() {
                assert!(file.regions.iter().any(|r| Some(&r.id) == s.region.as_ref()));
            }
            check_text(&cue.text);
        }
        for r in &file.regions {
            assert!((0.0..=100.0).contains(&r.width));
        }
    }
});
