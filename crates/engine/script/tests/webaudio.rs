//! The Web Audio API through pages: `OfflineAudioContext` rendering,
//! `AnalyserNode` data, the autoplay policy of `AudioContext`,
//! `decodeAudioData` through the embedder's decoder (resampled to the
//! context's rate), argument checks, and the graph audio fingerprinting
//! scripts render. The engine itself is tested in `rustomium-webaudio`.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use rustomium_bindings::webaudio::DecodeDone;
use rustomium_script::{Page, PageOptions, ViewHost};

#[derive(Debug, Default)]
struct FakeHost {
    autoplay: Cell<bool>,
}

/// Decodes the 16-bit PCM WAV files the tests make.
fn decode_wav(bytes: &[u8]) -> Result<rustomium_bindings::webaudio::AudioData, String> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a WAV file".into());
    }
    let channels = u16::from_le_bytes([bytes[22], bytes[23]]) as usize;
    let rate = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]);
    let data = &bytes[44..];
    let frames = data.len() / 2 / channels.max(1);
    let mut out = vec![Vec::with_capacity(frames); channels];
    for f in 0..frames {
        for (c, ch) in out.iter_mut().enumerate() {
            let at = (f * channels + c) * 2;
            ch.push(f32::from(i16::from_le_bytes([data[at], data[at + 1]])) / 32768.0);
        }
    }
    Ok(rustomium_bindings::webaudio::AudioData {
        channels: out,
        sample_rate: rate as f32,
    })
}

impl ViewHost for FakeHost {
    fn autoplay_allowed(&self, _origin: &str) -> bool {
        self.autoplay.get()
    }
    fn webaudio_decode(&self, bytes: Vec<u8>, done: DecodeDone) -> Result<(), DecodeDone> {
        std::thread::spawn(move || done(decode_wav(&bytes)));
        Ok(())
    }
}

struct Harness {
    page: Page,
    host: Rc<FakeHost>,
}

impl Harness {
    fn new() -> Harness {
        let host = Rc::new(FakeHost::default());
        let view: Rc<dyn ViewHost> = host.clone();
        let mut page = Page::new(PageOptions {
            url: "https://site.test/".into(),
            view: Some(view),
            ..PageOptions::default()
        });
        page.set_agent_wait_limit(Duration::from_secs(20));
        page.feed(
            "<!doctype html><body><script>const log = (...a) => console.log(a.join(' '));</script>",
        );
        page.finish();
        page.run_virtual(10.0);
        Harness { page, host }
    }

    /// Runs `script` and the event loop until nothing is left to do.
    fn run(&mut self, script: &str) -> Vec<String> {
        let wrapped = format!(
            "(async () => {{ {script} }})().catch((e) => log('error', e.name, e.message));"
        );
        self.page.eval(&wrapped).unwrap();
        self.page.run_virtual(10_000.0);
        self.logs()
    }

    fn logs(&mut self) -> Vec<String> {
        self.page
            .take_console()
            .into_iter()
            .filter(|m| m.level == "log" || m.level == "error")
            .map(|m| m.text)
            .collect()
    }

    /// Runs the event loop in real time until a log line arrives.
    fn wait_for_log(&mut self, max: Duration) -> Vec<String> {
        let start = std::time::Instant::now();
        let mut out = Vec::new();
        while start.elapsed() < max {
            let now = self.page.time();
            self.page.run_virtual(now + 1.0);
            out.extend(self.logs());
            if !out.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        out
    }
}

#[test]
fn offline_rendering_produces_the_graph_output() {
    let mut h = Harness::new();
    let logs = h.run(
        r"
        const ctx = new OfflineAudioContext(2, 4800, 48000);
        log(ctx.state, ctx.length, ctx.sampleRate, ctx.destination.maxChannelCount);
        const osc = ctx.createOscillator();
        osc.frequency.value = 1000;
        const gain = new GainNode(ctx, { gain: 0.5 });
        osc.connect(gain).connect(ctx.destination);
        osc.start();
        let completed = false;
        ctx.oncomplete = (e) => { completed = e.renderedBuffer instanceof AudioBuffer; };
        ctx.onstatechange = () => log('state', ctx.state);
        const buf = await ctx.startRendering();
        const d = buf.getChannelData(1);
        let err = 0;
        for (let k = 0; k < d.length; k++) err = Math.max(err, Math.abs(d[k] - 0.5 * Math.sin(2 * Math.PI * 1000 * k / 48000)));
        log('rendered', buf.numberOfChannels, buf.length, buf.duration, err < 1e-4);
        await null;
        log('complete', completed, ctx.state, ctx.currentTime);
        try { await ctx.startRendering(); } catch (e) { log('again', e.name); }
        ",
    );
    assert_eq!(
        logs,
        [
            "suspended 4800 48000 2",
            "state running",
            "rendered 2 4800 0.1 true",
            "state closed",
            "complete true closed 0.10133333333333333",
            "again InvalidStateError",
        ]
    );
}

#[test]
fn sources_end_and_params_automate() {
    let mut h = Harness::new();
    let logs = h.run(
        r"
        const ctx = new OfflineAudioContext({ length: 1000, sampleRate: 8000 });
        const src = new ConstantSourceNode(ctx);
        src.offset.setValueAtTime(0, 0).linearRampToValueAtTime(1, 500 / 8000);
        src.connect(ctx.destination);
        src.start(0);
        src.stop(600 / 8000);
        src.onended = () => log('ended', ctx.currentTime >= 600 / 8000);
        const buf = await ctx.startRendering();
        const d = buf.getChannelData(0);
        log(d[0], d[250], d[500], d[599], d[600]);
        ",
    );
    assert_eq!(logs, ["ended true", "0 0.5 1 1 0"]);
}

#[test]
fn analyser_reports_the_spectrum_while_suspended() {
    let mut h = Harness::new();
    let logs = h.run(
        r"
        const ctx = new OfflineAudioContext(1, 16384, 48000);
        const osc = new OscillatorNode(ctx, { frequency: 100 * 48000 / 2048 });
        const an = new AnalyserNode(ctx, { smoothingTimeConstant: 0 });
        osc.connect(an).connect(ctx.destination);
        osc.start();
        ctx.suspend(8192 / 48000).then(() => {
          const f = new Float32Array(an.frequencyBinCount);
          an.getFloatFrequencyData(f);
          let peak = 0;
          for (let i = 1; i < f.length; i++) if (f[i] > f[peak]) peak = i;
          const b = new Uint8Array(an.frequencyBinCount);
          an.getByteFrequencyData(b);
          const t = new Float32Array(an.fftSize);
          an.getFloatTimeDomainData(t);
          log('peak', peak, b[peak], Math.max(...t) > 0.9, ctx.state, ctx.currentTime * 48000);
          ctx.resume();
        });
        await ctx.startRendering();
        log('done');
        ",
    );
    assert_eq!(logs, ["peak 100 255 true suspended 8192", "done"]);
}

#[test]
fn audio_context_waits_for_autoplay_permission() {
    let mut h = Harness::new();
    let logs = h.run(
        r"
        window.ctx = new AudioContext();
        log(ctx.state, ctx.sampleRate, ctx.baseLatency > 0, typeof webkitAudioContext);
        ctx.onstatechange = () => log('statechange', ctx.state);
        ctx.resume().then(() => log('resumed', ctx.state));
        ",
    );
    assert_eq!(logs, ["suspended 48000 true function"]);
    // Still blocked: nothing happens.
    assert!(h.wait_for_log(Duration::from_millis(100)).is_empty());
    // A gesture later, the page's next resume() starts it.
    h.host.autoplay.set(true);
    h.page.eval("ctx.resume();").unwrap();
    let mut got = h.wait_for_log(Duration::from_secs(5));
    if got.len() < 2 {
        got.extend(h.wait_for_log(Duration::from_secs(5)));
    }
    assert_eq!(got, ["statechange running", "resumed running"]);
    h.page
        .eval("ctx.close().then(() => log('closed', ctx.state));")
        .unwrap();
    let mut got = h.wait_for_log(Duration::from_secs(5));
    if got.len() < 2 {
        got.extend(h.wait_for_log(Duration::from_secs(5)));
    }
    assert_eq!(got, ["statechange closed", "closed closed"]);
}

#[test]
fn decode_audio_data_goes_through_the_embedder() {
    let mut h = Harness::new();
    let logs = h.run(
        r"
        // A 24 kHz mono WAV: 2400 frames of a 1 kHz tone at half scale.
        const frames = 2400, rate = 24000;
        const bytes = new Uint8Array(44 + frames * 2);
        const dv = new DataView(bytes.buffer);
        const str = (at, s) => { for (let i = 0; i < s.length; i++) bytes[at + i] = s.charCodeAt(i); };
        str(0, 'RIFF'); dv.setUint32(4, 36 + frames * 2, true); str(8, 'WAVE');
        str(12, 'fmt '); dv.setUint32(16, 16, true); dv.setUint16(20, 1, true); dv.setUint16(22, 1, true);
        dv.setUint32(24, rate, true); dv.setUint32(28, rate * 2, true); dv.setUint16(32, 2, true); dv.setUint16(34, 16, true);
        str(36, 'data'); dv.setUint32(40, frames * 2, true);
        for (let k = 0; k < frames; k++) dv.setInt16(44 + 2 * k, Math.round(16384 * Math.sin(2 * Math.PI * 1000 * k / rate)), true);
        const ctx = new OfflineAudioContext(1, 128, 48000);
        const ab = bytes.buffer;
        let called = false;
        const buf = await ctx.decodeAudioData(ab, () => { called = true; });
        log('decoded', buf.sampleRate, buf.length, buf.numberOfChannels, called, ab.byteLength);
        const d = buf.getChannelData(0);
        let err = 0;
        for (let k = 200; k < 4600; k++) err = Math.max(err, Math.abs(d[k] - 0.5 * Math.sin(2 * Math.PI * 1000 * k / 48000)));
        log('accurate', err < 5e-3);
        try { await ctx.decodeAudioData(new Uint8Array([1, 2, 3]).buffer); } catch (e) { log('bad', e.name); }
        try { await ctx.decodeAudioData('x'); } catch (e) { log('type', e.name); }
        ",
    );
    assert_eq!(
        logs,
        [
            "decoded 48000 4800 1 true 0",
            "accurate true",
            "bad EncodingError",
            "type TypeError"
        ]
    );
}

#[test]
fn argument_checks() {
    let mut h = Harness::new();
    let logs = h.run(
        r"
        const ctx = new OfflineAudioContext(1, 128, 8000);
        const t = (name, f) => { try { f(); log(name, 'ok'); } catch (e) { log(name, e.name); } };
        t('rate', () => new OfflineAudioContext(1, 1, 100));
        t('frames', () => new AudioBuffer({ length: 0, sampleRate: 8000 }));
        t('delay', () => ctx.createDelay(200));
        t('fft', () => { ctx.createAnalyser().fftSize = 100; });
        t('splitter', () => ctx.createChannelSplitter(0));
        t('count', () => { ctx.createGain().channelCount = 0; });
        t('panner', () => { ctx.createStereoPanner().channelCount = 3; });
        t('merger', () => { ctx.createChannelMerger().channelCountMode = 'max'; });
        t('exp', () => ctx.createGain().gain.exponentialRampToValueAtTime(0, 1));
        t('neg', () => ctx.createGain().gain.setValueAtTime(1, -1));
        t('nan', () => ctx.createGain().gain.setValueAtTime(NaN, 1));
        t('curve', () => { const g = ctx.createGain().gain; g.setValueCurveAtTime([0, 1], 1, 1); g.setValueAtTime(1, 1.5); });
        t('start', () => { const s = ctx.createBufferSource(); s.start(); s.start(); });
        t('stop', () => ctx.createOscillator().stop());
        t('custom', () => { ctx.createOscillator().type = 'custom'; });
        t('rateFixed', () => { ctx.createBufferSource().playbackRate.automationRate = 'a-rate'; });
        t('connect', () => ctx.createGain().connect(ctx.destination, 1));
        t('foreign', () => ctx.createGain().connect(new OfflineAudioContext(1, 1, 8000).destination));
        t('disconnect', () => ctx.createGain().disconnect(ctx.destination));
        t('iir', () => ctx.createIIRFilter([0], [1]));
        t('shaper', () => { ctx.createWaveShaper().curve = new Float32Array(1); });
        t('wave', () => ctx.createPeriodicWave([0, 1], [0, 1, 2]));
        t('illegal', () => new AudioParam());
        log(ctx.createGain().gain.defaultValue, ctx.createBiquadFilter().frequency.maxValue, ctx.createDynamicsCompressor().ratio.automationRate);
        ",
    );
    assert_eq!(
        logs,
        [
            "rate NotSupportedError",
            "frames NotSupportedError",
            "delay NotSupportedError",
            "fft IndexSizeError",
            "splitter IndexSizeError",
            "count NotSupportedError",
            "panner NotSupportedError",
            "merger InvalidStateError",
            "exp RangeError",
            "neg RangeError",
            "nan TypeError",
            "curve NotSupportedError",
            "start InvalidStateError",
            "stop InvalidStateError",
            "custom InvalidStateError",
            "rateFixed InvalidStateError",
            "connect IndexSizeError",
            "foreign InvalidAccessError",
            "disconnect InvalidAccessError",
            "iir InvalidStateError",
            "shaper InvalidStateError",
            "wave IndexSizeError",
            "illegal TypeError",
            "1 4000 k-rate",
        ]
    );
}

#[test]
fn script_processor_gets_its_input() {
    let mut h = Harness::new();
    let logs = h.run(
        r"
        const ctx = new OfflineAudioContext(1, 2048, 8000);
        const src = new ConstantSourceNode(ctx, { offset: 0.5 });
        const sp = ctx.createScriptProcessor(256, 1, 1);
        let calls = 0, first;
        sp.onaudioprocess = (e) => {
          if (!calls++) first = [e.inputBuffer.getChannelData(0)[10], e.outputBuffer.length, e.inputBuffer.numberOfChannels, e instanceof AudioProcessingEvent];
          e.outputBuffer.getChannelData(0).fill(0.25);
        };
        src.connect(sp).connect(ctx.destination);
        src.start();
        await ctx.startRendering();
        log('audioprocess', calls > 0, ...first, sp.bufferSize);
        try { ctx.createScriptProcessor(100); } catch (e) { log(e.name); }
        ",
    );
    assert_eq!(
        logs,
        ["audioprocess true 0.5 256 1 true 256", "IndexSizeError"]
    );
}

/// The audio fingerprint of FingerprintJS (v3): a triangle oscillator at
/// 10 kHz through a compressor, rendered offline; the sum of the absolute
/// values of samples 4500..5000.
const FINGERPRINT: &str = r"
    const ctx = new OfflineAudioContext(1, 5000, 44100);
    const osc = ctx.createOscillator();
    osc.type = 'triangle';
    osc.frequency.value = 10000;
    const c = ctx.createDynamicsCompressor();
    c.threshold.value = -50; c.knee.value = 40; c.ratio.value = 12; c.attack.value = 0; c.release.value = 0.25;
    osc.connect(c); c.connect(ctx.destination);
    osc.start(0);
    const buf = await new Promise((resolve) => { ctx.oncomplete = (e) => resolve(e.renderedBuffer); ctx.startRendering(); });
    const d = buf.getChannelData(0);
    let sum = 0;
    for (let i = 4500; i < 5000; i++) sum += Math.abs(d[i]);
    log(sum);
";

#[test]
fn fingerprint_is_deterministic_and_plausible() {
    let a = Harness::new().run(FINGERPRINT);
    let b = Harness::new().run(FINGERPRINT);
    assert_eq!(a, b);
    let v: f64 = a[0].parse().unwrap();
    eprintln!("fingerprint {v}");
    assert!(v > 1.0 && v < 500.0, "fingerprint {v}");
}
