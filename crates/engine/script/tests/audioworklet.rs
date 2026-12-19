//! AudioWorklet through pages (docs/design-media.md §18.5): `addModule`,
//! `registerProcessor`, `AudioWorkletNode` options and params, messages
//! both ways, `process()` return values and errors, WebAssembly in the
//! scope, offline rendering, and a slow processor in a real-time context.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rustomium_script::workers::MemoryEnvironment;
use rustomium_script::{Page, PageOptions, ViewHost};

/// Allows autoplay (real-time contexts start without a gesture).
#[derive(Debug)]
struct Autoplay;

impl ViewHost for Autoplay {
    fn autoplay_allowed(&self, _origin: &str) -> bool {
        true
    }
}

const ORIGIN: &str = "https://a.test";

fn page_with(files: &[(&str, &str)]) -> Page {
    let mut page = Page::new(PageOptions {
        url: format!("{ORIGIN}/index.html"),
        view: Some(std::rc::Rc::new(Autoplay)),
        ..PageOptions::default()
    });
    page.set_agent_wait_limit(Duration::from_secs(20));
    let env = Arc::new(MemoryEnvironment::new());
    for (path, body) in files {
        env.insert(
            &format!("{ORIGIN}/{path}"),
            "text/javascript",
            body.as_bytes(),
        );
    }
    page.set_worker_environment(Some(env));
    page
}

/// Runs `script` (an async function body) and the event loop until it
/// logged `DONE` (or a timeout); returns the `log` lines before it.
fn run(page: &mut Page, script: &str) -> Vec<String> {
    let html = format!(
        "<!doctype html><script>const log = (...a) => console.log(a.join(' '));\n\
         (async () => {{ {script}\n }})().then(() => log('DONE'), (e) => {{ log('error', e.name, e.message); log('DONE'); }});</script>"
    );
    page.load(&html, 60_000.0);
    let mut out: Vec<String> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        for m in page.take_console() {
            if m.level == "log" {
                out.push(m.text);
            }
        }
        if out.iter().any(|l| l == "DONE") || Instant::now() > deadline {
            break;
        }
        let now = page.time();
        page.run_virtual(now + 10.0);
        std::thread::sleep(Duration::from_millis(2));
    }
    out.retain(|l| l != "DONE");
    out
}

const GAIN: &str = r"
class Gain extends AudioWorkletProcessor {
  static get parameterDescriptors() {
    return [{ name: 'gain', defaultValue: 0.5, minValue: 0, maxValue: 4 }];
  }
  constructor(options) {
    super();
    this.port.postMessage({ hello: options.processorOptions.who, rate: sampleRate });
    this.port.onmessage = (e) => this.port.postMessage({ echo: e.data, frame: currentFrame });
  }
  process(inputs, outputs, parameters) {
    const g = parameters.gain;
    const input = inputs[0], output = outputs[0];
    for (let c = 0; c < output.length; c++) {
      for (let i = 0; i < output[c].length; i++) {
        const x = input[c] ? input[c][i] : 0;
        output[c][i] = x * (g.length > 1 ? g[i] : g[0]);
      }
    }
    return true;
  }
}
registerProcessor('gain', Gain);
";

#[test]
fn offline_gain_processor_renders_with_automation() {
    let mut page = page_with(&[("gain.js", GAIN)]);
    let logs = run(
        &mut page,
        r"
        const ctx = new OfflineAudioContext(1, 512, 48000);
        log(typeof ctx.audioWorklet, typeof AudioWorkletNode);
        try { new AudioWorkletNode(ctx, 'gain'); } catch (e) { log('before', e.name); }
        await ctx.audioWorklet.addModule('gain.js');
        const node = new AudioWorkletNode(ctx, 'gain', { processorOptions: { who: 'me' } });
        const hello = await new Promise((r) => { node.port.onmessage = (e) => r(e.data); });
        log('hello', hello.hello, hello.rate);
        const p = node.parameters.get('gain');
        log('param', p.defaultValue, p.minValue, p.maxValue, node.parameters.size);
        const src = new ConstantSourceNode(ctx);
        src.connect(node).connect(ctx.destination);
        src.start();
        p.setValueAtTime(2, 256 / 48000);
        const buf = await ctx.startRendering();
        const d = buf.getChannelData(0);
        log('out', d[0], d[255], d[256], d[511]);
        ",
    );
    assert_eq!(
        logs,
        [
            "object function",
            "before InvalidStateError",
            "hello me 48000",
            "param 0.5 0 4 1",
            "out 0.5 0.5 2 2",
        ]
    );
}

#[test]
fn errors_lifetime_and_messages() {
    let module = r"
    registerProcessor('thrower', class extends AudioWorkletProcessor {
      process() { throw new Error('boom'); }
    });
    registerProcessor('ctor-thrower', class extends AudioWorkletProcessor {
      constructor() { super(); throw new TypeError('no'); }
    });
    registerProcessor('once', class extends AudioWorkletProcessor {
      process() { this.port.postMessage('called'); return false; }
    });
    try { registerProcessor('', class extends AudioWorkletProcessor {}); } catch (e) { port.postMessage('empty ' + e.name); }
    try { registerProcessor('once', class extends AudioWorkletProcessor {}); } catch (e) { port.postMessage('dup ' + e.name); }
    try {
      registerProcessor('bad', class extends AudioWorkletProcessor {
        static get parameterDescriptors() { return [{ name: 'x', defaultValue: 5, maxValue: 1 }]; }
      });
    } catch (e) { port.postMessage('range ' + e.name); }
    try { new AudioWorkletProcessor(); } catch (e) { port.postMessage('direct ' + e.name); }
    port.postMessage(typeof setTimeout + ' ' + typeof self + ' ' + typeof WebAssembly + ' ' + String(globalThis));
    ";
    let mut page = page_with(&[("m.js", module)]);
    let logs = run(
        &mut page,
        r"
        const ctx = new OfflineAudioContext(1, 128 * 8, 48000);
        const scope = [];
        ctx.audioWorklet.port.onmessage = (e) => scope.push(e.data);
        await ctx.audioWorklet.addModule('m.js');
        try { await ctx.audioWorklet.addModule('missing.js'); } catch (e) { log('missing', e.name); }
        const a = new AudioWorkletNode(ctx, 'thrower');
        const b = new AudioWorkletNode(ctx, 'ctor-thrower');
        const c = new AudioWorkletNode(ctx, 'once');
        let calls = 0;
        c.port.onmessage = () => calls++;
        const errs = [];
        a.onprocessorerror = (e) => errs.push('a ' + (e instanceof ErrorEvent));
        b.onprocessorerror = () => errs.push('b');
        a.connect(ctx.destination); c.connect(ctx.destination);
        await ctx.startRendering();
        await new Promise((r) => setTimeout(r, 50));
        log(scope.join('|'));
        log(errs.sort().join(','), 'calls', calls);
        try { new AudioWorkletNode(ctx, 'once', { numberOfInputs: 0, numberOfOutputs: 0 }); } catch (e) { log('io', e.name); }
        try { new AudioWorkletNode(ctx, 'once', { outputChannelCount: [1, 2] }); } catch (e) { log('occ', e.name); }
        try { new AudioWorkletNode(ctx, 'once', { processorOptions: { f() {} } }); } catch (e) { log('clone', e.name); }
        ",
    );
    assert_eq!(
        logs,
        [
            "missing AbortError",
            "empty NotSupportedError|dup NotSupportedError|range InvalidStateError|direct TypeError|undefined undefined object [object AudioWorkletGlobalScope]",
            "a true,b calls 1",
            "io NotSupportedError",
            "occ IndexSizeError",
            "clone DataCloneError",
        ]
    );
}

/// A WebAssembly module compiled in the scope from bytes passed in
/// `processorOptions` (what loop-gizmo does), driving the output.
#[test]
fn wasm_in_processor_options() {
    // (module (func (export "twice") (param f32) (result f32)
    //   local.get 0 local.get 0 f32.add))
    let module = r"
    registerProcessor('wasm', class extends AudioWorkletProcessor {
      constructor(o) {
        super();
        this.f = null;
        WebAssembly.compile(o.processorOptions.wasm)
          .then((m) => WebAssembly.instantiate(m, {}))
          .then((i) => { this.f = i.exports.twice; this.port.postMessage('ready'); },
                (e) => this.port.postMessage('fail ' + e));
      }
      process(inputs, outputs) {
        if (this.f) outputs[0][0].fill(this.f(0.25));
        return true;
      }
    });
    ";
    let mut page = page_with(&[("w.js", module)]);
    let logs = run(
        &mut page,
        r"
        const bytes = new Uint8Array([0,97,115,109,1,0,0,0,1,6,1,96,1,125,1,125,3,2,1,0,7,9,1,5,116,119,105,99,101,0,0,10,9,1,7,0,32,0,32,0,146,11]);
        const ctx = new OfflineAudioContext(1, 256, 48000);
        await ctx.audioWorklet.addModule('w.js');
        const node = new AudioWorkletNode(ctx, 'wasm', { outputChannelCount: [1], processorOptions: { wasm: bytes.buffer } });
        log(await new Promise((r) => { node.port.onmessage = (e) => r(e.data); }));
        node.connect(ctx.destination);
        const buf = await ctx.startRendering();
        log('out', buf.getChannelData(0)[100]);
        ",
    );
    assert_eq!(logs, ["ready", "out 0.5"]);
}

/// A processor slower than real time glitches but does not stall the
/// page: the main thread's graph calls keep returning promptly.
#[test]
fn slow_processor_does_not_stall_the_page() {
    let module = r"
    registerProcessor('slow', class extends AudioWorkletProcessor {
      process(inputs, outputs) {
        const end = Date.now() + 40;
        while (Date.now() < end) {}
        outputs[0][0].fill(1);
        return true;
      }
    });
    ";
    let mut page = page_with(&[("s.js", module)]);
    let logs = run(
        &mut page,
        r"
        const ctx = new AudioContext();
        await ctx.audioWorklet.addModule('s.js');
        const node = new AudioWorkletNode(ctx, 'slow');
        node.connect(ctx.destination);
        await ctx.resume();
        const g = new GainNode(ctx);
        let worst = 0;
        for (let i = 0; i < 40; i++) {
          const t0 = performance.now();
          g.gain.value = i;
          node.connect(g);
          worst = Math.max(worst, performance.now() - t0);
          await new Promise((r) => setTimeout(r, 5));
        }
        log('worst-ok', worst < 30, ctx.currentTime > 0);
        await ctx.close();
        ",
    );
    assert_eq!(logs, ["worst-ok true true"]);
}
