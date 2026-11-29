//! Cameras in the capture process (Media Foundation through
//! `rustomium-media-native`, Windows, feature `native`).

use super::process::Source;
use super::{CaptureSettings, DeviceInfo, VideoMode};

#[cfg(feature = "native")]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    use rustomium_media_native::camera::{Camera, CameraMode};

    use super::super::process::{Ring, Source, push_video};
    use super::super::{CaptureSettings, DeviceInfo, DeviceKind, MAX_CAPTURE_SIDE, VideoMode};

    pub(super) fn devices() -> Vec<DeviceInfo> {
        let Ok(list) = rustomium_media_native::camera::cameras() else {
            return Vec::new();
        };
        list.into_iter()
            .enumerate()
            .map(|(i, c)| DeviceInfo {
                kind: DeviceKind::VideoInput,
                default: i == 0,
                group: c.id.chars().take(500).collect(),
                id: c.id.chars().take(500).collect(),
                label: c.name.chars().take(200).collect(),
                // Modes are read when a camera opens (reading them here
                // would start every camera at enumeration).
                modes: Vec::new(),
            })
            .collect()
    }

    pub(super) struct Cam {
        camera: Camera,
    }

    pub(super) fn open(
        device: &str,
        mode: Option<VideoMode>,
    ) -> Result<(CaptureSettings, Box<dyn Source>), String> {
        let choose = |modes: &[CameraMode]| {
            let vm: Vec<VideoMode> = modes
                .iter()
                .filter(|m| m.width % 2 == 0 && m.height % 2 == 0)
                .filter(|m| m.width <= MAX_CAPTURE_SIDE && m.height <= MAX_CAPTURE_SIDE)
                .map(|m| VideoMode {
                    width: m.width,
                    height: m.height,
                    fps: m.fps,
                })
                .collect();
            super::super::fake::choose_mode(&vm, mode).map(|m| CameraMode {
                width: m.width,
                height: m.height,
                fps: m.fps,
            })
        };
        let camera = Camera::open(device, &choose)?;
        let m = camera.mode();
        let max = camera.modes().iter().fold((0, 0, 0), |a, x| {
            (a.0.max(x.width), a.1.max(x.height), a.2.max(x.fps))
        });
        let settings = CaptureSettings {
            width: m.width,
            height: m.height,
            fps: m.fps,
            sample_rate: 0,
            channels: 0,
            max_width: max.0,
            max_height: max.1,
            max_fps: max.2,
        };
        Ok((settings, Box::new(Cam { camera })))
    }

    impl Source for Cam {
        fn run(mut self: Box<Self>, ring: Ring, stop: &AtomicBool) {
            let Ring::Video(mut ring) = ring else { return };
            let start = Instant::now();
            let mut n = 0u64;
            let mut misses = 0;
            let fps = self.camera.mode().fps.max(1);
            while !stop.load(Ordering::Acquire) {
                match self.camera.read() {
                    Ok(Some(f)) => {
                        misses = 0;
                        n += 1;
                        let pts = start.elapsed().as_micros() as i64;
                        if !push_video(
                            &mut ring,
                            n,
                            pts,
                            1_000_000 / fps,
                            (f.width, f.height),
                            &f.data,
                        ) {
                            return;
                        }
                    }
                    Ok(None) => {
                        misses += 1;
                        if misses > 1000 {
                            return;
                        }
                    }
                    Err(e) => {
                        eprintln!("rustomium: camera: {e}");
                        return;
                    }
                }
            }
        }
    }
}

/// The system's cameras.
pub(crate) fn devices() -> Vec<DeviceInfo> {
    #[cfg(feature = "native")]
    {
        imp::devices()
    }
    #[cfg(not(feature = "native"))]
    {
        Vec::new()
    }
}

/// Opens a camera (empty: the first) in the mode closest to `mode`.
pub(crate) fn open(
    device: &str,
    mode: Option<VideoMode>,
) -> Result<(CaptureSettings, Box<dyn Source>), String> {
    #[cfg(feature = "native")]
    {
        imp::open(device, mode)
    }
    #[cfg(not(feature = "native"))]
    {
        let _ = (device, mode);
        Err("no camera support in this build".into())
    }
}
