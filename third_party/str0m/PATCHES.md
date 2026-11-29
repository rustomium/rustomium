# Local patches to str0m 0.26.0

This is str0m 0.26.0 from crates.io (`src/`, `README.md`, `LICENSE-MIT.txt`;
the crate is MIT OR Apache-2.0 — the Apache-2.0 text is `src/packet/LICENSE-APACHE.txt`
and the workspace's `LICENSE-APACHE`), used through `[patch.crates-io]` in the
workspace `Cargo.toml`. `Cargo.toml` is rewritten for a library-only copy
(no tests, examples or crypto backends). Every change is marked
"rustomium patch" in the source. All are small and meant for upstream; drop
this copy when they are released.

| File | Change | Why |
|---|---|---|
| `src/change/direct.rs` | `DirectApi::set_codec_config`, `set_extension_map`, `set_remote_pts` | With the Direct API the negotiation happens outside str0m (rustOmium's renderer runs JSEP), so the negotiated payload types and `a=extmap` ids are known only after the `Rtc` is built; without these, incoming RTP of a remote that numbers its codecs differently (Firefox, SFUs) cannot be mapped |
| `src/format/payload_params.rs` | `PayloadParams::set_red` | the negotiated RED payload type of Opus (Chrome offers `63 red/48000/2`) |
| `src/change/direct.rs` | `DirectApi::start_sctp_with_max_message_size` | `start_sctp` keeps the remote max-message-size at 64 KiB; Chrome peers announce 262144 |
| `src/lib.rs`, `src/change/direct.rs` | `DirectApi::srtp_profile` | the negotiated SRTP profile for `getStats()` (`srtpCipher`) |
| `src/sctp/mod.rs` | an empty message is sent as one zero byte with the "empty" PPID | RFC 8831 §6.6; sctp-proto makes no DATA chunk for a zero-length message, so `send('')` never arrived |
