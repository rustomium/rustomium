//! A media source driven by a script of operations
//! (`rustomium_media::mse::MediaSourceEngine`): appends of the input's
//! bytes to a WebM and an MP4 source buffer, removals, timestamp offsets,
//! modes, append windows, aborts, `changeType`, durations, end of stream,
//! and reads and seeks of the player's demuxer in between. The coded frame
//! processing, removal, eviction and the readers must never panic, and
//! every report must pass the renderer's validation.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rustomium_ipc::Validate;
use rustomium_media::mse::{MediaSourceEngine, Next};
use rustomium_media::protocol::{AppendMode, MseCommand};

fuzz_target!(|data: &[u8]| {
    let mut e = MediaSourceEngine::new();
    for (id, mime) in [(1, "video/webm"), (2, "video/mp4")] {
        e.command(MseCommand::AddSourceBuffer { id, mime: mime.into() }, 0);
    }
    let mut i = 0;
    let mut seq = 0;
    let mut now = 0i64;
    while i + 2 <= data.len() {
        let (op, arg) = (data[i], data[i + 1]);
        i += 2;
        let id = 1 + u32::from(op & 1);
        let t = f64::from(arg) / 8.0;
        seq += 1;
        let cmd = match op >> 1 & 15 {
            0..=5 => {
                let n = (usize::from(arg) * 16).min(data.len() - i);
                let chunk = data[i..i + n].to_vec();
                i += n;
                MseCommand::Append { id, seq, data: chunk, last: op & 0x80 == 0 }
            }
            6 => MseCommand::Remove { id, seq, start: t, end: t + 1.0 + f64::from(op >> 5) },
            7 => MseCommand::SetTimestampOffset { id, offset: t - 8.0 },
            8 => MseCommand::SetMode {
                id,
                mode: if arg & 1 == 0 { AppendMode::Segments } else { AppendMode::Sequence },
            },
            9 => MseCommand::SetAppendWindow { id, start: t, end: t + 0.5 + f64::from(arg & 7) },
            10 => MseCommand::Abort { id },
            11 => MseCommand::ChangeType {
                id,
                mime: if arg & 1 == 0 { "video/webm".into() } else { "video/mp4".into() },
            },
            12 => MseCommand::SetDuration { duration: t + 1.0, seq },
            13 => MseCommand::EndOfStream(None),
            _ => {
                // Reads and seeks.
                let ids: Vec<u64> = e.tracks().iter().map(|(t, _)| t.id).collect();
                if arg & 1 == 0 {
                    for _ in 0..usize::from(arg) {
                        match e.next_packet(&ids) {
                            Next::Packet(p) => now = p.pts_us,
                            Next::Wait | Next::End => break,
                        }
                    }
                } else {
                    let _ = e.seek(&ids, i64::from(arg) * 50_000);
                }
                continue;
            }
        };
        if let Some(r) = e.command(cmd, now) {
            assert!(r.validate().is_ok());
        }
    }
});
