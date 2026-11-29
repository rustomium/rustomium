//! Real devices in the capture process: cameras through Media Foundation
//! (`rustomium-media-native`, Windows, feature `native`) and microphones
//! through cpal's input streams (WASAPI on Windows, feature `cpal`).

use super::process::Source;
use super::{CaptureSettings, DeviceInfo, DeviceKind, VideoMode};

/// The system's cameras and microphones.
pub(crate) fn devices() -> Vec<DeviceInfo> {
    let mut out = Vec::new();
    out.extend(super::mic::devices());
    out.extend(super::camera::devices());
    out.truncate(super::MAX_DEVICES);
    out
}

/// Opens a device (empty `device`: the default one).
pub(crate) fn open(
    kind: DeviceKind,
    device: &str,
    mode: Option<VideoMode>,
) -> Result<(CaptureSettings, Box<dyn Source>), String> {
    match kind {
        DeviceKind::AudioInput => super::mic::open(device),
        DeviceKind::VideoInput => super::camera::open(device, mode),
    }
}
