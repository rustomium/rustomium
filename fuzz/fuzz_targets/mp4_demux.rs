//! The MP4 demuxer (`rustomium_media::demux::mp4`): box parsing, `moov`
//! and its sample tables (stts/ctts/stsc/stsz/stz2/stco/co64/stss), edit
//! lists, sample entries and seeking. Opening, reading a bounded number of
//! packets, seeking and reading on must never panic; packets must belong
//! to a listed track and stay within the packet cap.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rustomium_media::demux::{self, Demuxer, MAX_PACKET_BYTES, mp4::Mp4Demuxer};

fn drain(d: &mut dyn Demuxer, n: usize) {
    for _ in 0..n {
        match d.next_packet() {
            Ok(Some(p)) => {
                assert!(
                    d.tracks()
                        .iter()
                        .any(|t| t.id == p.track && t.codec.supported())
                );
                assert!(p.data.len() <= MAX_PACKET_BYTES);
            }
            Ok(None) | Err(_) => break,
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&selector, rest)) = data.split_first() else {
        return;
    };
    // Through the sniffer, or straight to the MP4 driver.
    let source = Box::new(std::io::Cursor::new(rest.to_vec()));
    let opened = if selector & 1 == 0 {
        demux::open(source)
    } else {
        Mp4Demuxer::open(source).map(|d| Box::new(d) as Box<dyn Demuxer>)
    };
    let Ok(mut d) = opened else {
        return;
    };
    drain(&mut *d, 256);
    let _ = d.seek(i64::from(selector >> 1) * 250_000 - 1_000_000);
    drain(&mut *d, 256);
});
