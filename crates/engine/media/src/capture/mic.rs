//! Microphones in the capture process: cpal's input streams (WASAPI shared
//! mode on Windows), downmixed to mono and resampled to 48 kHz.
//!
//! Echo cancellation, noise suppression and gain control are whatever the
//! OS endpoint applies in shared mode (docs/design-webrtc.md §13.4, open
//! question 14).

use super::process::Source;
use super::{CaptureSettings, DeviceInfo};

#[cfg(feature = "cpal")]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{FromSample, SizedSample};

    use super::super::process::{Ring, Source};
    use super::super::{CAPTURE_RATE, CaptureSettings, DeviceInfo, DeviceKind};
    use crate::audio::resample::Resampler;

    fn id_of(d: &cpal::Device) -> String {
        d.id().map(|i| i.to_string()).unwrap_or_default()
    }

    fn label_of(d: &cpal::Device) -> String {
        d.description()
            .map(|n| n.name().to_owned())
            .unwrap_or_default()
    }

    pub(super) fn devices() -> Vec<DeviceInfo> {
        let host = cpal::default_host();
        let default = host.default_input_device().map(|d| id_of(&d));
        let Ok(list) = host.input_devices() else {
            return Vec::new();
        };
        list.filter_map(|d| {
            let id = id_of(&d);
            if id.is_empty() {
                return None;
            }
            let label: String = label_of(&d).chars().take(200).collect();
            Some(DeviceInfo {
                kind: DeviceKind::AudioInput,
                default: default.as_deref() == Some(id.as_str()),
                group: id.chars().take(500).collect(),
                id: id.chars().take(500).collect(),
                label,
                modes: Vec::new(),
            })
        })
        .collect()
    }

    pub(super) struct Mic {
        device: cpal::Device,
        config: cpal::StreamConfig,
        sample: cpal::SampleFormat,
    }

    pub(super) fn open(device: &str) -> Result<(CaptureSettings, Box<dyn Source>), String> {
        let host = cpal::default_host();
        let dev = if device.is_empty() || device == "default" {
            host.default_input_device()
        } else {
            host.input_devices()
                .map_err(|e| e.to_string())?
                .find(|d| id_of(d) == device)
        }
        .ok_or("no such microphone")?;
        let supported = dev.default_input_config().map_err(|e| e.to_string())?;
        let settings = CaptureSettings {
            width: 0,
            height: 0,
            fps: 0,
            sample_rate: CAPTURE_RATE,
            channels: 1,
            max_width: 0,
            max_height: 0,
            max_fps: 0,
        };
        Ok((
            settings,
            Box::new(Mic {
                device: dev,
                sample: supported.sample_format(),
                config: supported.config(),
            }),
        ))
    }

    fn build<T: SizedSample>(
        mic: &Mic,
        tx: mpsc::SyncSender<Vec<f32>>,
        failed: std::sync::Arc<AtomicBool>,
    ) -> Result<cpal::Stream, String>
    where
        f32: FromSample<T>,
    {
        let channels = usize::from(mic.config.channels.max(1));
        mic.device
            .build_input_stream::<T, _, _>(
                mic.config,
                move |data: &[T], _| {
                    let mono: Vec<f32> = data
                        .chunks(channels)
                        .map(|f| {
                            f.iter().map(|s| s.to_sample::<f32>()).sum::<f32>() / f.len() as f32
                        })
                        .collect();
                    // A full queue drops audio rather than blocking the
                    // device's thread.
                    let _ = tx.try_send(mono);
                },
                move |e| {
                    eprintln!("rustomium: microphone error: {e}");
                    failed.store(true, Ordering::Release);
                },
                None,
            )
            .map_err(|e| e.to_string())
    }

    impl Source for Mic {
        fn run(self: Box<Self>, ring: Ring, stop: &AtomicBool) {
            let Ring::Audio(mut ring) = ring else { return };
            let (tx, rx) = mpsc::sync_channel(64);
            let failed = std::sync::Arc::new(AtomicBool::new(false));
            let stream = match self.sample {
                cpal::SampleFormat::F32 => build::<f32>(&self, tx, failed.clone()),
                cpal::SampleFormat::I16 => build::<i16>(&self, tx, failed.clone()),
                cpal::SampleFormat::U16 => build::<u16>(&self, tx, failed.clone()),
                cpal::SampleFormat::I32 => build::<i32>(&self, tx, failed.clone()),
                other => Err(format!("unsupported sample format {other:?}")),
            };
            let stream = match stream.and_then(|s| s.play().map(|()| s).map_err(|e| e.to_string()))
            {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("rustomium: cannot start the microphone: {e}");
                    return;
                }
            };
            let mut resampler = Resampler::new(self.config.sample_rate, 1, CAPTURE_RATE, 1);
            let mut out = vec![0f32; 4800];
            while !stop.load(Ordering::Acquire) && !failed.load(Ordering::Acquire) {
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(chunk) => {
                        resampler.push(&chunk);
                        loop {
                            let n = resampler.pull(&mut out);
                            if n == 0 {
                                break;
                            }
                            ring.write(&out[..n]);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            drop(stream);
        }
    }
}

/// The system's microphones.
pub(crate) fn devices() -> Vec<DeviceInfo> {
    #[cfg(feature = "cpal")]
    {
        imp::devices()
    }
    #[cfg(not(feature = "cpal"))]
    {
        Vec::new()
    }
}

/// Opens a microphone (empty or `default`: the default one).
pub(crate) fn open(device: &str) -> Result<(CaptureSettings, Box<dyn Source>), String> {
    #[cfg(feature = "cpal")]
    {
        imp::open(device)
    }
    #[cfg(not(feature = "cpal"))]
    {
        let _ = device;
        Err("no microphone support in this build".into())
    }
}
