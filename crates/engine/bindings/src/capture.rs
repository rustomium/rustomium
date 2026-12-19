//! Media capture from elements and recording (capture.js): the tracks of
//! `HTMLCanvasElement.captureStream()` and `HTMLMediaElement.captureStream()`
//! (their pictures go to a media-process source the page feeds, which RTP
//! senders, stream players and recorders take like a camera), and
//! `MediaRecorder` (a media job: the encoders and the WebM writer run in
//! the media process).
//!
//! <https://w3c.github.io/mediacapture-fromelement/>,
//! <https://w3c.github.io/mediacapture-record/>

use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use rustomium_media::jobs::{
    JobCommand, RecordAudio, RecordAudioCodec, RecordConfig, RecordVideo, RecordVideoCodec,
};
use rustomium_media::protocol::{MAX_PUSHED_SIDE, RendererToMedia};

/// The capture prelude.
pub const CAPTURE_PRELUDE: &str = include_str!("capture.js");

/// The globals the prelude defines.
pub const GLOBALS: &[&str] = &[
    "MediaRecorder",
    "BlobEvent",
    "CanvasCaptureMediaStreamTrack",
];

fn num(vm: &mut Vm, c: &CallCtx<'_>, i: usize) -> JsResult<f64> {
    vm.to_number(&c.arg(i))
}

/// `N.pushVideo()` → the id of a new media-process video source the page
/// feeds, or 0 (no media process).
fn n_push_video(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(host) = crate::view::host_of(vm) else {
        return Ok(Value::Number(0.0));
    };
    let source = rustomium_media::capture::random_source_id();
    if !host.media_send(RendererToMedia::PushVideo { source }) {
        return Ok(Value::Number(0.0));
    }
    crate::state::env(vm).state.borrow_mut().pushed_sources += 1;
    Ok(Value::Number(source as f64))
}

/// `N.endSource(source)`.
fn n_end_source(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let source = num(vm, c, 0)?;
    if source > 0.0
        && let Some(host) = crate::view::host_of(vm)
    {
        host.media_send(RendererToMedia::EndSource {
            source: source as u64,
        });
        let env = crate::state::env(vm);
        let mut st = env.state.borrow_mut();
        st.pushed_sources = st.pushed_sources.saturating_sub(1);
    }
    Ok(Value::Undefined)
}

/// Converts premultiplied RGBA (`sw`×`sh`) to packed I420 of `dw`×`dh`
/// (nearest pixel; BT.601, limited range; transparent pixels are black).
fn rgba_to_i420(px: &[u8], (sw, sh): (u32, u32), (dw, dh): (u32, u32)) -> Vec<u8> {
    let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
    let (cw, ch) = (dw / 2, dh / 2);
    let mut out = vec![0u8; dw * dh + 2 * cw * ch];
    let at = |x: usize, y: usize| -> (i32, i32, i32) {
        let sx = x * sw / dw;
        let sy = y * sh / dh;
        let i = (sy * sw + sx) * 4;
        match px.get(i..i + 3) {
            Some(p) => (i32::from(p[0]), i32::from(p[1]), i32::from(p[2])),
            None => (0, 0, 0),
        }
    };
    let (luma, chroma) = out.split_at_mut(dw * dh);
    let (u_plane, v_plane) = chroma.split_at_mut(cw * ch);
    for y in 0..dh {
        for x in 0..dw {
            let (r, g, b) = at(x, y);
            luma[y * dw + x] = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255) as u8;
        }
    }
    for y in 0..ch {
        for x in 0..cw {
            let (mut r, mut g, mut b) = (0, 0, 0);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let p = at(2 * x + dx, 2 * y + dy);
                r += p.0;
                g += p.1;
                b += p.2;
            }
            let (r, g, b) = (r / 4, g / 4, b / 4);
            u_plane[y * cw + x] =
                (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            v_plane[y * cw + x] =
                (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
        }
    }
    out
}

/// The size a `w`×`h` picture is sent at: even sides of at most
/// [`MAX_PUSHED_SIDE`], aspect kept.
fn pushed_size(w: u32, h: u32) -> Option<(u32, u32)> {
    if w < 2 || h < 2 {
        return None;
    }
    let scale = (f64::from(MAX_PUSHED_SIDE) / f64::from(w.max(h))).min(1.0);
    let even = |v: f64| ((v as u32) & !1).max(2);
    Some((even(f64::from(w) * scale), even(f64::from(h) * scale)))
}

fn push_picture(vm: &Vm, source: u64, image: &rustomium_canvas::CanvasImage) -> bool {
    let (w, h) = (image.width(), image.height());
    let (Some(size), Some(px)) = (pushed_size(w, h), image.premultiplied_pixels()) else {
        return false;
    };
    let Some(host) = crate::view::host_of(vm) else {
        return false;
    };
    host.media_send(RendererToMedia::SourceVideo {
        source,
        width: size.0,
        height: size.1,
        data: rgba_to_i420(px, (w, h), size),
    })
}

/// `N.canvasFrame(canvas, source, last, force)` → the canvas's version
/// after sending its picture to `source`, or -1 (nothing sent: unchanged
/// since version `last` and not forced, or no 2D picture).
fn n_canvas_frame(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(node) = crate::rt::wrap::node_of_value(vm, &c.arg(0)) else {
        return Ok(Value::Number(-1.0));
    };
    let source = num(vm, c, 1)?;
    let last = num(vm, c, 2)?;
    let force = c.arg(3).to_boolean();
    let env = crate::state::env(vm);
    let Some((version, image)) = crate::canvas::capture_image(&env, node) else {
        return Ok(Value::Number(-1.0));
    };
    // Versions stay below 2^53 (the epoch counts context resets).
    let v = (version & ((1 << 53) - 1)) as f64;
    if v == last && !force {
        return Ok(Value::Number(-1.0));
    }
    if source > 0.0 && !push_picture(vm, source as u64, &image) {
        return Ok(Value::Number(-1.0));
    }
    Ok(Value::Number(v))
}

/// `N.elementFrame(video, source)` → whether the element's current picture
/// went to `source`.
fn n_element_frame(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(node) = crate::rt::wrap::node_of_value(vm, &c.arg(0)) else {
        return Ok(Value::Bool(false));
    };
    let source = num(vm, c, 1)?;
    let Some(image) = crate::media::video_frame(vm, node) else {
        return Ok(Value::Bool(false));
    };
    Ok(Value::Bool(
        source > 0.0 && push_picture(vm, source as u64, &image),
    ))
}

/// `N.recordStart(json)` → the id of a recording job, or 0. `json`:
/// `{matroska, timeslice, video: {source, codec, bitrate, width, height,
/// keyMs, keyFrames}, audio: {source, codec, bitrate}}`.
fn n_record_start(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let json = vm.to_string(&c.arg(0))?.to_rust_string();
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&json) else {
        return Ok(Value::Number(0.0));
    };
    let u = |v: &serde_json::Value, k: &str| -> u32 {
        v.get(k)
            .and_then(serde_json::Value::as_f64)
            .map_or(0, |f| f.clamp(0.0, f64::from(u32::MAX)) as u32)
    };
    let source = |v: &serde_json::Value| -> u64 {
        v.get("source")
            .and_then(serde_json::Value::as_f64)
            .map_or(0, |f| f.max(0.0) as u64)
    };
    let video = v
        .get("video")
        .filter(|x| x.is_object())
        .map(|x| RecordVideo {
            source: source(x),
            codec: if x.get("codec").and_then(|c| c.as_str()) == Some("vp9") {
                RecordVideoCodec::Vp9
            } else {
                RecordVideoCodec::Vp8
            },
            bitrate: u(x, "bitrate"),
            width: u(x, "width").min(MAX_PUSHED_SIDE),
            height: u(x, "height").min(MAX_PUSHED_SIDE),
            key_interval_ms: u(x, "keyMs"),
            key_interval_frames: u(x, "keyFrames"),
        });
    let audio = v
        .get("audio")
        .filter(|x| x.is_object())
        .map(|x| RecordAudio {
            source: source(x),
            codec: if x.get("codec").and_then(|c| c.as_str()) == Some("pcm") {
                RecordAudioCodec::Pcm
            } else {
                RecordAudioCodec::Opus
            },
            bitrate: u(x, "bitrate"),
        });
    let config = RecordConfig {
        matroska: v.get("matroska").and_then(serde_json::Value::as_bool) == Some(true),
        video,
        audio,
        timeslice_ms: v
            .get("timeslice")
            .and_then(serde_json::Value::as_f64)
            .map(|t| t.clamp(0.0, 86_400_000.0) as u32),
    };
    let Some(job) = crate::mediajobs::start(vm, "capture:recorder", false) else {
        return Ok(Value::Number(0.0));
    };
    crate::mediajobs::command(vm, job, JobCommand::Record(config));
    Ok(Value::Number(job as f64))
}

/// `N.recordCmd(job, name)`: `pause`, `resume`, `requestData`, `stop`.
fn n_record_cmd(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let job = num(vm, c, 0)? as u64;
    let name = vm.to_string(&c.arg(1))?.to_rust_string();
    let cmd = match name.as_str() {
        "pause" => JobCommand::Pause,
        "resume" => JobCommand::Resume,
        "requestData" => {
            crate::mediajobs::expect(vm, job);
            JobCommand::RequestData
        }
        "stop" => {
            crate::mediajobs::expect(vm, job);
            JobCommand::Stop
        }
        _ => return Ok(Value::Undefined),
    };
    crate::mediajobs::command(vm, job, cmd);
    Ok(Value::Undefined)
}

/// `N.recordEnabled(job, video, audio)`.
fn n_record_enabled(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let job = num(vm, c, 0)? as u64;
    crate::mediajobs::command(
        vm,
        job,
        JobCommand::Enabled {
            video: c.arg(1).to_boolean(),
            audio: c.arg(2).to_boolean(),
        },
    );
    Ok(Value::Undefined)
}

/// `N.jobClose(job)`.
fn n_job_close(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let job = num(vm, c, 0)? as u64;
    crate::mediajobs::close(vm, job);
    Ok(Value::Undefined)
}

/// `N.jobHook(fn)`: the realm's recorder events hook.
fn n_job_hook(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    crate::mediajobs::set_hook(vm, "capture:recorder", c.arg(0));
    Ok(Value::Undefined)
}

/// `N.canEncode(codec)`: whether this build has the encoder (`vp8`,
/// `vp9`, `opus`, `pcm`).
fn n_can_encode(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let codec = vm.to_string(&c.arg(0))?.to_rust_string();
    let native = rustomium_media::jobs::ENCODERS;
    Ok(Value::Bool(match codec.as_str() {
        "pcm" => true,
        "vp8" | "vp9" | "opus" => native,
        _ => false,
    }))
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("pushVideo", 0, n_push_video),
    ("endSource", 1, n_end_source),
    ("canvasFrame", 4, n_canvas_frame),
    ("elementFrame", 2, n_element_frame),
    ("recordStart", 1, n_record_start),
    ("recordCmd", 2, n_record_cmd),
    ("recordEnabled", 3, n_record_enabled),
    ("jobClose", 1, n_job_close),
    ("jobHook", 1, n_job_hook),
    ("canEncode", 1, n_can_encode),
    ("rtcShared", 1, crate::media::n_rtc_shared),
    ("dispatch", 2, crate::view::n_dispatch),
    ("trusted", 1, crate::view::n_trusted),
    ("fullyActive", 0, crate::locks::n_fully_active),
];

/// Runs [`CAPTURE_PRELUDE`] in the current (window) realm.
pub(crate) fn install_capture_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:capture", CAPTURE_PRELUDE, NATIVES);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_convert() {
        // White, black: Y 235 and 16, neutral chroma.
        let white = vec![255u8; 4 * 4 * 4];
        let pic = rgba_to_i420(&white, (4, 4), (4, 4));
        assert_eq!(pic.len(), 16 + 8);
        assert!(pic[..16].iter().all(|&y| y == 235));
        assert!(pic[16..].iter().all(|&c| c == 128));
        let black = vec![0u8; 4 * 4 * 4];
        let pic = rgba_to_i420(&black, (4, 4), (2, 2));
        assert!(pic[..4].iter().all(|&y| y == 16));
        assert_eq!(pushed_size(1, 5), None);
        assert_eq!(pushed_size(5, 3), Some((4, 2)));
        assert_eq!(pushed_size(8192, 4096), Some((4096, 2048)));
    }
}
