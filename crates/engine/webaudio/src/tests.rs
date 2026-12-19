//! Rendering tests through the public API (offline contexts).

use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use super::*;

const SR: f32 = 48_000.0;

struct Offline {
    ctx: Context,
    rx: mpsc::Receiver<Event>,
}

fn offline(channels: usize, length: usize) -> Offline {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let events: EventSink = Arc::new(move |e| {
        let _ = tx.lock().unwrap().send(e);
    });
    Offline {
        ctx: Context::offline(SR, channels, length, events),
        rx,
    }
}

impl Offline {
    fn render(mut self) -> (Vec<Vec<f32>>, Vec<Event>) {
        self.ctx.start_rendering().unwrap();
        let mut seen = Vec::new();
        loop {
            match self
                .rx
                .recv_timeout(std::time::Duration::from_secs(20))
                .unwrap()
            {
                Event::Complete(c) => return (c, seen),
                e => seen.push(e),
            }
        }
    }
}

#[test]
fn sine_oscillator_matches_the_formula() {
    let o = offline(1, 4800);
    let (osc, _) = o.ctx.create(NodeKind::Oscillator {
        kind: OscType::Sine,
        wave: None,
    });
    o.ctx.connect(osc, 0, o.ctx.destination(), 0).unwrap();
    o.ctx.start(osc, 0.0, 0.0, None);
    let (out, _) = o.render();
    for (k, v) in out[0].iter().enumerate() {
        let want = (2.0 * std::f64::consts::PI * 440.0 * k as f64 / f64::from(SR)).sin();
        assert!((f64::from(*v) - want).abs() < 1e-4, "frame {k}");
    }
}

#[test]
fn buffer_source_is_sample_accurate_and_ends() {
    let o = offline(1, 1024);
    let (src, _) = o.ctx.create(NodeKind::BufferSource);
    let data = AudioData {
        channels: vec![vec![1.0; 100]],
        sample_rate: SR,
    };
    o.ctx.set_buffer(src, Some(Arc::new(data)));
    o.ctx.connect(src, 0, o.ctx.destination(), 0).unwrap();
    // Starts at frame 300 exactly.
    o.ctx.start(src, 300.0 / f64::from(SR), 0.0, None);
    let (out, events) = o.render();
    assert_eq!(out[0][299], 0.0);
    assert_eq!(out[0][300], 1.0);
    assert_eq!(out[0][399], 1.0);
    assert_eq!(out[0][400], 0.0);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Ended(n) if *n == src))
    );
}

#[test]
fn gain_ramp_follows_the_param() {
    let o = offline(1, 2048);
    let (c, _) = o.ctx.create(NodeKind::ConstantSource);
    let (gain, params) = o.ctx.create(NodeKind::Gain);
    o.ctx.connect(c, 0, gain, 0).unwrap();
    o.ctx.connect(gain, 0, o.ctx.destination(), 0).unwrap();
    o.ctx.start(c, 0.0, 0.0, None);
    let g = params[0].id;
    o.ctx.automate(g, Automation::Set(0.0, 0.0)).unwrap();
    o.ctx
        .automate(g, Automation::Ramp(1.0, 1000.0 / f64::from(SR), false))
        .unwrap();
    let (out, _) = o.render();
    for k in 0..1000 {
        assert!((out[0][k] - k as f32 / 1000.0).abs() < 1e-5, "frame {k}");
    }
    assert_eq!(out[0][1500], 1.0);
}

#[test]
fn biquad_impulse_response_matches_direct_form() {
    let o = offline(1, 512);
    let (src, _) = o.ctx.create(NodeKind::BufferSource);
    let mut impulse = vec![0.0; 512];
    impulse[0] = 1.0;
    o.ctx.set_buffer(
        src,
        Some(Arc::new(AudioData {
            channels: vec![impulse],
            sample_rate: SR,
        })),
    );
    let (f, params) = o.ctx.create(NodeKind::Biquad {
        kind: BiquadType::Lowpass,
    });
    o.ctx.init_param(params[0].id, 2000.0);
    o.ctx.connect(src, 0, f, 0).unwrap();
    o.ctx.connect(f, 0, o.ctx.destination(), 0).unwrap();
    o.ctx.start(src, 0.0, 0.0, None);
    let (out, _) = o.render();
    let c = nodes::filters::coefficients(BiquadType::Lowpass, f64::from(SR), 2000.0, 0.0, 1.0, 0.0);
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    for (k, v) in out[0].iter().enumerate() {
        let x = if k == 0 { 1.0 } else { 0.0 };
        let y = c.b0 * x + c.b1 * x1 + c.b2 * x2 - c.a1 * y1 - c.a2 * y2;
        (x2, x1, y2, y1) = (x1, x, y1, y);
        assert!((f64::from(*v) - y).abs() < 1e-6, "frame {k}");
    }
}

#[test]
fn delay_in_a_feedback_loop_echoes() {
    let o = offline(1, 48_000);
    let (src, _) = o.ctx.create(NodeKind::BufferSource);
    let mut impulse = vec![0.0; 1];
    impulse[0] = 1.0;
    o.ctx.set_buffer(
        src,
        Some(Arc::new(AudioData {
            channels: vec![impulse],
            sample_rate: SR,
        })),
    );
    let (delay, dp) = o.ctx.create(NodeKind::Delay { max_delay: 1.0 });
    let (fb, gp) = o.ctx.create(NodeKind::Gain);
    o.ctx.init_param(dp[0].id, 0.1);
    o.ctx.init_param(gp[0].id, 0.5);
    o.ctx.connect(src, 0, delay, 0).unwrap();
    o.ctx.connect(delay, 0, fb, 0).unwrap();
    o.ctx.connect(fb, 0, delay, 0).unwrap();
    o.ctx.connect(delay, 0, o.ctx.destination(), 0).unwrap();
    o.ctx.start(src, 0.0, 0.0, None);
    let (out, _) = o.render();
    // 0.1 s as f32 is 4800.00007 frames.
    assert!((out[0][4800] - 1.0).abs() < 1e-3);
    assert!((out[0][9600] - 0.5).abs() < 1e-3);
    assert!((out[0][14_400] - 0.25).abs() < 1e-3);
}

#[test]
fn a_cycle_without_delay_is_silent() {
    let o = offline(1, 256);
    let (c, _) = o.ctx.create(NodeKind::ConstantSource);
    let (a, _) = o.ctx.create(NodeKind::Gain);
    let (b, _) = o.ctx.create(NodeKind::Gain);
    o.ctx.connect(c, 0, a, 0).unwrap();
    o.ctx.connect(a, 0, b, 0).unwrap();
    o.ctx.connect(b, 0, a, 0).unwrap();
    o.ctx.connect(b, 0, o.ctx.destination(), 0).unwrap();
    o.ctx.start(c, 0.0, 0.0, None);
    let (out, _) = o.render();
    assert!(out[0].iter().all(|v| *v == 0.0));
}

/// The graph audio fingerprinting scripts render (FingerprintJS): a
/// triangle oscillator at 10 kHz into a compressor.
fn fingerprint() -> f64 {
    let o = offline(1, 5000);
    let (osc, op) = o.ctx.create(NodeKind::Oscillator {
        kind: OscType::Triangle,
        wave: None,
    });
    o.ctx.init_param(op[0].id, 10_000.0);
    let (comp, cp) = o.ctx.create(NodeKind::Compressor);
    for (i, v) in [-50.0, 40.0, 12.0, 0.0, 0.25].iter().enumerate() {
        o.ctx.init_param(cp[i].id, *v);
    }
    o.ctx.connect(osc, 0, comp, 0).unwrap();
    o.ctx.connect(comp, 0, o.ctx.destination(), 0).unwrap();
    o.ctx.start(osc, 0.0, 0.0, None);
    let (out, _) = o.render();
    out[0][4500..].iter().map(|v| f64::from(v.abs())).sum()
}

#[test]
fn fingerprint_graph_is_deterministic_and_not_silent() {
    let a = fingerprint();
    let b = fingerprint();
    assert_eq!(a, b);
    assert!(a > 1.0, "sum {a}");
}

#[test]
fn analyser_finds_the_tone() {
    let o = offline(1, 8192);
    let (osc, op) = o.ctx.create(NodeKind::Oscillator {
        kind: OscType::Sine,
        wave: None,
    });
    // Bin 100 of a 2048-point FFT at 48 kHz.
    o.ctx.init_param(op[0].id, 100.0 * SR / 2048.0);
    let (an, _) = o.ctx.create(NodeKind::Analyser);
    o.ctx.connect(osc, 0, an, 0).unwrap();
    o.ctx.connect(an, 0, o.ctx.destination(), 0).unwrap();
    o.ctx.start(osc, 0.0, 0.0, None);
    o.ctx.set_analyser(an, 2048, -100.0, -30.0, 0.0);
    o.ctx.suspend_at(8064).unwrap();
    let mut ctx = o.ctx;
    ctx.start_rendering().unwrap();
    loop {
        if let Event::Suspended { .. } =
            o.rx.recv_timeout(std::time::Duration::from_secs(20))
                .unwrap()
        {
            break;
        }
    }
    let mut spectrum = vec![0f32; 1024];
    ctx.analyser_float(an, false, &mut spectrum);
    let peak = spectrum
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map(|(i, _)| i);
    assert_eq!(peak, Some(100));
    let mut bytes = vec![0u8; 1024];
    ctx.analyser_byte(an, false, &mut bytes);
    assert_eq!(bytes[100], 255);
    let mut time = vec![0f32; 2048];
    ctx.analyser_float(an, true, &mut time);
    assert!(time.iter().any(|v| *v > 0.9));
    assert!(ctx.resume_offline());
}

#[test]
fn convolving_an_impulse_gives_the_response() {
    let o = offline(1, 1024);
    let (src, _) = o.ctx.create(NodeKind::BufferSource);
    o.ctx.set_buffer(
        src,
        Some(Arc::new(AudioData {
            channels: vec![vec![1.0]],
            sample_rate: SR,
        })),
    );
    let ir: Vec<f32> = (0..300).map(|i| (i as f32 * 0.1).sin()).collect();
    let (conv, _) = o.ctx.create(NodeKind::Convolver);
    let resp = Response::new(
        &AudioData {
            channels: vec![ir.clone()],
            sample_rate: SR,
        },
        false,
    );
    o.ctx.set_convolver(conv, Some(Arc::new(resp)));
    o.ctx.connect(src, 0, conv, 0).unwrap();
    o.ctx.connect(conv, 0, o.ctx.destination(), 0).unwrap();
    o.ctx.start(src, 0.0, 0.0, None);
    let (out, _) = o.render();
    for (k, want) in ir.iter().enumerate() {
        assert!((out[0][k] - want).abs() < 1e-4, "frame {k}");
    }
    assert!(out[0][400].abs() < 1e-4);
}

#[test]
fn released_finished_sources_leave_the_graph() {
    let o = offline(1, 4096);
    let mut ids = Vec::new();
    for i in 0..10 {
        let (src, _) = o.ctx.create(NodeKind::BufferSource);
        o.ctx.set_buffer(
            src,
            Some(Arc::new(AudioData {
                channels: vec![vec![0.5; 64]],
                sample_rate: SR,
            })),
        );
        o.ctx.connect(src, 0, o.ctx.destination(), 0).unwrap();
        o.ctx.start(src, f64::from(i) * 0.001, 0.0, None);
        o.ctx.release(src);
        ids.push(src);
    }
    assert_eq!(o.ctx.node_count(), 11);
    let Offline { mut ctx, rx } = o;
    ctx.start_rendering().unwrap();
    let out = loop {
        if let Event::Complete(x) = rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap() {
            break x;
        }
    };
    assert_eq!(ctx.node_count(), 1, "only the destination is left");
    assert_eq!(out[0][10], 0.5);
}

#[test]
fn realtime_context_paces_and_reports_state() {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let ctx = Context::realtime(
        SR,
        2,
        Arc::new(move |e| {
            let _ = tx.lock().unwrap().send(e);
        }),
    );
    struct Count(Arc<Mutex<usize>>);
    impl Sink for Count {
        fn write(&mut self, d: &[f32], ch: usize, _: &AtomicBool) {
            *self.0.lock().unwrap() += d.len() / ch;
            std::thread::sleep(std::time::Duration::from_micros(500));
        }
    }
    let frames = Arc::new(Mutex::new(0));
    ctx.set_sink(Box::new(Count(frames.clone())));
    ctx.resume();
    assert!(matches!(
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),
        Event::State(State::Running)
    ));
    std::thread::sleep(std::time::Duration::from_millis(50));
    ctx.suspend();
    loop {
        if let Event::State(State::Suspended) =
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap()
        {
            break;
        }
    }
    assert!(*frames.lock().unwrap() > 0);
    assert!(ctx.current_time() > 0.0);
    ctx.close();
    loop {
        if let Event::State(State::Closed) =
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap()
        {
            break;
        }
    }
}

/// Random graphs with odd values render without panicking and produce
/// finite samples (a cheap stand-in for a fuzz target).
#[test]
fn random_graphs_never_panic() {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let odd: [f64; 11] = [
        0.0, -1.0, 1e-30, 1e30, -1e30, 0.5, 2.0, 1e9, -1e9, 22_050.0, 48_000.0,
    ];
    for round in 0..40 {
        let o = offline(2, 2048);
        let mut nodes = vec![o.ctx.destination()];
        let mut params = Vec::new();
        for _ in 0..8 {
            let kind = match next() % 16 {
                0 => NodeKind::Gain,
                1 => NodeKind::Delay { max_delay: 0.01 },
                2 => NodeKind::Oscillator {
                    kind: OscType::Square,
                    wave: None,
                },
                3 => NodeKind::BufferSource,
                4 => NodeKind::ConstantSource,
                5 => NodeKind::Biquad {
                    kind: BiquadType::Peaking,
                },
                6 => NodeKind::StereoPanner,
                7 => NodeKind::Panner,
                8 => NodeKind::Compressor,
                9 => NodeKind::Convolver,
                10 => NodeKind::Analyser,
                11 => NodeKind::Splitter { outputs: 3 },
                12 => NodeKind::Merger { inputs: 3 },
                13 => NodeKind::WaveShaper,
                14 => NodeKind::Iir {
                    feedforward: vec![0.5, 0.5],
                    feedback: vec![1.0, -0.9],
                },
                _ => NodeKind::ScriptProcessor {
                    buffer_size: 256,
                    inputs: 1,
                    outputs: 2,
                },
            };
            let (n, ps) = o.ctx.create(kind);
            o.ctx.start(n, odd[(next() % 3) as usize].abs(), 0.0, None);
            o.ctx.set_buffer(
                n,
                Some(Arc::new(AudioData {
                    channels: vec![vec![0.25; 100], vec![-0.25; 100]],
                    sample_rate: 8000.0,
                })),
            );
            o.ctx.set_loop(
                n,
                next() % 2 == 0,
                odd[(next() % 11) as usize],
                odd[(next() % 11) as usize],
            );
            o.ctx
                .set_wave_shaper(n, Some(Arc::from(vec![-1.0, 0.0, 1.0])), Oversample::X4);
            o.ctx.set_convolver(
                n,
                Some(Arc::new(Response::new(
                    &AudioData {
                        channels: vec![vec![0.5; 300]; 4],
                        sample_rate: SR,
                    },
                    true,
                ))),
            );
            params.extend(ps.iter().map(|p| p.id));
            nodes.push(n);
        }
        for _ in 0..16 {
            let a = nodes[(next() % nodes.len() as u64) as usize];
            let b = nodes[(next() % nodes.len() as u64) as usize];
            let _ = o
                .ctx
                .connect(a, (next() % 3) as usize, b, (next() % 3) as usize);
            if let Some(p) = params.get((next() % (params.len() as u64 + 1)) as usize) {
                let _ = o.ctx.connect_param(a, 0, *p);
            }
        }
        for p in &params {
            let v = odd[(next() % 11) as usize] as f32;
            let t = odd[(next() % 11) as usize].abs() / 1e6;
            let _ = match next() % 6 {
                0 => o.ctx.automate(*p, Automation::Set(v, t)),
                1 => o.ctx.automate(*p, Automation::Ramp(v, t, true)),
                2 => o.ctx.automate(*p, Automation::Target(v, t, 0.001)),
                3 => o
                    .ctx
                    .automate(*p, Automation::Curve(Arc::from(vec![v, -v, v]), t, 0.01)),
                4 => o.ctx.automate(*p, Automation::CancelAndHold(t)),
                _ => o.ctx.set_param_value(*p, v),
            };
        }
        let (out, _) = o.render();
        assert!(
            out.iter().flatten().all(|v| v.is_finite()),
            "round {round}: non-finite output"
        );
    }
}

/// Collects what reaches a stream sink.
struct Collect(Arc<Mutex<Vec<(usize, f32)>>>);

impl Tap for Collect {
    fn write(&mut self, input: &[[f32; QUANTUM]], silent: bool) -> bool {
        let peak = if silent {
            0.0
        } else {
            input
                .iter()
                .flat_map(|c| c.iter())
                .fold(0f32, |m, v| m.max(v.abs()))
        };
        self.0.lock().unwrap().push((input.len(), peak));
        Arc::strong_count(&self.0) > 1
    }
}

#[test]
fn stream_sinks_hand_their_input_to_their_taps() {
    let o = offline(1, QUANTUM * 4);
    let (osc, _) = o.ctx.create(NodeKind::Oscillator {
        kind: OscType::Sine,
        wave: None,
    });
    let (sink, _) = o.ctx.create(NodeKind::StreamSink);
    o.ctx.connect(osc, 0, sink, 0).unwrap();
    o.ctx.start(osc, 0.0, 0.0, None);
    let seen = Arc::new(Mutex::new(Vec::new()));
    o.ctx
        .output()
        .add_tap(sink, Box::new(Collect(seen.clone())));
    let (out, _) = o.render();
    // Nothing reaches the destination; every quantum reaches the tap,
    // up-mixed to the sink's two channels.
    assert!(out[0].iter().all(|v| *v == 0.0));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert!(
        seen.iter()
            .all(|(channels, peak)| *channels == 2 && *peak > 0.5)
    );
}
