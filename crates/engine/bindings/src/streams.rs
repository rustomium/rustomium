//! The Streams Standard (`ReadableStream`, `WritableStream`,
//! `TransformStream`, queuing strategies, `TextEncoderStream` /
//! `TextDecoderStream`), plus `Blob.prototype.stream()` and
//! `Response.body` on top of it. Written entirely in JavaScript
//! ([`STREAMS_PRELUDE`]).

/// The script-facing implementation, in JavaScript.
pub const STREAMS_PRELUDE: &str = include_str!("streams.js");

/// Runs [`STREAMS_PRELUDE`] in the current realm.
pub(crate) fn install_streams_prelude(vm: &mut oxide_js::vm::Vm) {
    crate::view::run_prelude_module(vm, "rustomium:streams", STREAMS_PRELUDE, &[]);
}
