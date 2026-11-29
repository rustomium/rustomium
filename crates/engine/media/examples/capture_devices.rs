//! Lists the system's cameras and microphones as the capture process sees
//! them (WebRTC v3), without opening any: a smoke check of Media
//! Foundation's camera enumeration and cpal's input devices.
//!
//! `cargo run --release -p rustomium-media --features native,cpal --example capture_devices`
//! (`--fake` lists the synthetic devices instead).

use std::sync::Arc;
use std::time::Duration;

use rustomium_ipc::{ProcessKind, ProcessLauncher, ThreadLauncher};
use rustomium_media::capture::broker::CaptureBroker;
use rustomium_media::capture::capture_process_main;

fn main() {
    let fake = std::env::args().any(|a| a == "--fake");
    let broker = CaptureBroker::new(
        Arc::new(|| ThreadLauncher::default().launch(ProcessKind::Utility, capture_process_main)),
        fake,
    );
    let devices = broker.devices(Duration::from_secs(10));
    if devices.is_empty() {
        println!("no devices");
    }
    for d in devices {
        println!(
            "{:<11} {}{}  ({} modes)",
            d.kind.as_str(),
            d.label,
            if d.default { "  [default]" } else { "" },
            d.modes.len()
        );
    }
    broker.shutdown();
}
