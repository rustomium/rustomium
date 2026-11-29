//! Capture (WebRTC v3) with the capture process on a thread and fake
//! devices: the broker lists devices, opens a camera and a microphone, and
//! a media process's hub reads their rings (the pattern's colours, the
//! tone's level); unknown devices fail; closed sessions stop.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rustomium_ipc::{ProcessKind, ProcessLauncher, ThreadLauncher};
use rustomium_media::capture::broker::CaptureBroker;
use rustomium_media::capture::hub::{Hub, LocalFrame};
use rustomium_media::capture::{DeviceKind, VideoMode, capture_process_main, fake};

fn broker() -> CaptureBroker {
    CaptureBroker::new(
        Arc::new(|| ThreadLauncher::default().launch(ProcessKind::Utility, capture_process_main)),
        true,
    )
}

const WAIT: Duration = Duration::from_secs(10);

#[test]
fn fake_devices_deliver_through_rings() {
    let b = broker();
    let devices = b.devices(WAIT);
    assert_eq!(devices.len(), 2, "{devices:?}");
    assert!(
        devices
            .iter()
            .any(|d| d.kind == DeviceKind::VideoInput && d.label == fake::FAKE_CAMERA)
    );
    assert!(
        devices
            .iter()
            .any(|d| d.kind == DeviceKind::AudioInput && d.label == fake::FAKE_MICROPHONE_LABEL)
    );

    // A camera at 320x240.
    let cam = b
        .open(
            DeviceKind::VideoInput,
            "",
            Some(VideoMode {
                width: 320,
                height: 240,
                fps: 30,
            }),
            WAIT,
        )
        .expect("camera opens");
    assert_eq!((cam.settings.width, cam.settings.height), (320, 240));
    let hub = Hub::default();
    hub.add(1, cam.ring, cam.layout);
    assert_eq!(hub.is_video(1), Some(true));
    let frames = hub.subscribe(1).expect("subscribed");
    let deadline = Instant::now() + WAIT;
    let mut got = 0;
    let mut last = 0;
    while got < 10 {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(LocalFrame::Video(f)) = frames.recv_timeout(left) else {
            panic!("no camera frames ({got})");
        };
        assert_eq!((f.info.width, f.info.height), (320, 240));
        assert!(f.info.frame > last, "frames advance");
        last = f.info.frame;
        let y = f.plane(0).unwrap();
        assert_eq!(y[60 * 320 + 40], fake::QUADRANTS[0].0);
        assert_eq!(y[200 * 320 + 280], fake::QUADRANTS[3].0);
        got += 1;
    }

    // A microphone.
    let mic = b
        .open(DeviceKind::AudioInput, "", None, WAIT)
        .expect("microphone opens");
    assert_eq!(mic.settings.sample_rate, 48_000);
    hub.add(2, mic.ring, mic.layout);
    let audio = hub.subscribe(2).expect("subscribed");
    let mut samples = Vec::new();
    while samples.len() < 9600 {
        match audio.recv_timeout(WAIT) {
            Ok(LocalFrame::Audio(pcm, _)) => samples.extend_from_slice(&pcm),
            other => panic!("no audio: {other:?}"),
        }
    }
    let peak = samples.iter().fold(0f32, |m, v| m.max(v.abs()));
    assert!((peak - fake::TONE_AMPLITUDE).abs() < 0.01, "peak {peak}");
    assert_eq!(b.sessions(), 2);

    // Unknown devices fail; closing stops a session.
    assert!(
        b.open(DeviceKind::VideoInput, "no-such-camera", None, WAIT)
            .is_err()
    );
    b.close(cam.session);
    b.close(mic.session);
    assert_eq!(b.sessions(), 0);
    hub.remove(1);
    // The subscriber sees the source end.
    let deadline = Instant::now() + WAIT;
    loop {
        match frames.recv_timeout(Duration::from_millis(100)) {
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            _ => assert!(Instant::now() < deadline, "source did not end"),
        }
    }
    b.shutdown();
    assert!(b.open(DeviceKind::AudioInput, "", None, WAIT).is_err());
}
