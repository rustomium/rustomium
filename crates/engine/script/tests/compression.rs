//! Compression Streams (`CompressionStream` / `DecompressionStream`):
//! round trips in every format, data from another encoder, errors, and the
//! worker global scope.

use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustomium_script::workers::MemoryEnvironment;
use rustomium_script::{Page, PageOptions};

fn run(script: &str) -> Vec<String> {
    let mut page = Page::new(PageOptions {
        url: "https://site.test/".into(),
        ..PageOptions::default()
    });
    page.feed(&format!(
        "<!doctype html><body><script>\n\
         const log = (...a) => console.log(a.map(String).join(' '));\n\
         const collect = async (readable) => {{\n\
           const parts = []; let n = 0;\n\
           for await (const c of readable) {{ if (!(c instanceof Uint8Array)) throw new Error('chunk type'); parts.push(c); n += c.length; }}\n\
           const out = new Uint8Array(n); let o = 0;\n\
           for (const p of parts) {{ out.set(p, o); o += p.length; }}\n\
           return out;\n\
         }};\n\
         const through = (bytes, ts, split = 0) => {{\n\
           const w = ts.writable.getWriter();\n\
           if (split) {{ for (let i = 0; i < bytes.length; i += split) w.write(bytes.subarray(i, i + split)); }}\n\
           else w.write(bytes);\n\
           w.close().catch(() => {{}});\n\
           return collect(ts.readable);\n\
         }};\n\
         const same = (a, b) => a.length === b.length && a.every((x, i) => x === b[i]);\n\
         (async function () {{\n\
         try {{ {script} }} catch (e) {{ log('error', e.name, e.message); }}\n}})();</script>"
    ));
    page.finish();
    page.run_virtual(200.0);
    page.take_console().into_iter().map(|m| m.text).collect()
}

fn js_bytes(b: &[u8]) -> String {
    let list: Vec<String> = b.iter().map(u8::to_string).collect();
    format!("new Uint8Array([{}])", list.join(","))
}

#[test]
fn round_trips_every_format() {
    let out = run(r#"
        const data = new Uint8Array(200000);
        for (let i = 0; i < data.length; i++) data[i] = (i * 7) % 251 ^ (i >> 10);
        for (const f of ['gzip', 'deflate', 'deflate-raw']) {
          const z = await through(data, new CompressionStream(f));
          const back = await through(z, new DecompressionStream(f));
          const bytewise = await through(z.slice(0, 3000), new DecompressionStream(f), 1).catch((e) => e.name);
          const split = await through(z, new DecompressionStream(f), 777);
          log(f, z.length < data.length, same(back, data), same(split, data), bytewise);
        }
        // Magic numbers of each format.
        const hello = new TextEncoder().encode('hello');
        const gz = await through(hello, new CompressionStream('gzip'));
        const zl = await through(hello, new CompressionStream('deflate'));
        log(gz[0], gz[1], zl[0] & 0x0f);
        // pipeThrough, other BufferSources, empty input.
        const text = new TextDecoder().decode(await collect(new Blob(['abc'.repeat(1000)]).stream()
          .pipeThrough(new CompressionStream('deflate-raw'))
          .pipeThrough(new DecompressionStream('deflate-raw'))));
        log(text.length, text.slice(0, 6));
        const dv = await through(new DataView(hello.buffer), new CompressionStream('gzip'));
        const ab = (await through(hello.buffer, new CompressionStream('gzip')));
        log(same(dv, gz), same(ab, gz));
        const empty = await through(new Uint8Array(0), new CompressionStream('gzip'));
        log(empty.length > 0, (await through(empty, new DecompressionStream('gzip'))).length);
        // Interface shape.
        const cs = new CompressionStream('gzip');
        log(String(cs), cs.readable instanceof ReadableStream, cs.writable instanceof WritableStream,
            CompressionStream.length, DecompressionStream.name);
    "#);
    assert_eq!(
        out,
        [
            "gzip true true true TypeError",
            "deflate true true true TypeError",
            "deflate-raw true true true TypeError",
            "31 139 8",
            "3000 abcabc",
            "true true",
            "true 0",
            "[object CompressionStream] true true 1 DecompressionStream",
        ]
    );
}

#[test]
fn decompresses_data_from_another_encoder() {
    let text = "rustOmium ".repeat(5000);
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    e.write_all(text.as_bytes()).unwrap();
    let gz = e.finish().unwrap();
    let out = run(&format!(
        r#"
        const back = await through({}, new DecompressionStream('gzip'));
        const s = new TextDecoder().decode(back);
        log(s.length, s.slice(0, 10), s === 'rustOmium '.repeat(5000));
        "#,
        js_bytes(&gz)
    ));
    assert_eq!(out, ["50000 rustOmium  true"]);
}

#[test]
fn errors() {
    let out = run(r#"
        for (const bad of ['', 'GZIP', 'br', 'zstd']) {
          try { new DecompressionStream(bad); log('no error'); } catch (e) { log('format', JSON.stringify(bad), e.name); }
        }
        try { new CompressionStream(); } catch (e) { log('missing', e.name); }
        try { CompressionStream('gzip'); } catch (e) { log('call', e.name); }
        // Non-BufferSource chunks error both sides.
        for (const chunk of [undefined, null, 1, 'abc', [1, 2], {}, new SharedArrayBuffer(4), new Uint8Array(new SharedArrayBuffer(4))]) {
          const ds = new CompressionStream('gzip');
          const w = ds.writable.getWriter();
          const wr = w.write(chunk).then(() => 'ok', (e) => e.name);
          const rd = ds.readable.getReader().read().then(() => 'ok', (e) => e.name);
          log('chunk', Object.prototype.toString.call(chunk), await wr, await rd);
        }
        const hello = new TextEncoder().encode('hello hello hello');
        const gz = await through(hello, new CompressionStream('gzip'));
        const result = (p) => p.then((r) => 'ok ' + r.length, (e) => e.name + ': ' + e.message);
        // Corrupt data.
        log('junk', await result(through(new TextEncoder().encode('not compressed'), new DecompressionStream('gzip'))));
        const bad = gz.slice(); bad[bad.length - 6] ^= 1;
        log('crc', await result(through(bad, new DecompressionStream('gzip'))));
        // Truncated at flush.
        for (const f of ['gzip', 'deflate', 'deflate-raw']) {
          const z = await through(hello, new CompressionStream(f));
          log('truncated', f, await result(through(z.subarray(0, z.length - 1), new DecompressionStream(f))));
          const extra = new Uint8Array(z.length + 1); extra.set(z);
          log('trailing', f, await result(through(extra, new DecompressionStream(f))));
        }
        // The writable side errors too.
        const ds = new DecompressionStream('deflate');
        const w = ds.writable.getWriter();
        const r = ds.readable.getReader();
        const first = w.write(new Uint8Array([1, 2, 3, 4])).then(() => 'ok', (e) => e.name);
        log('read', await r.read().then(() => 'ok', (e) => e.name), 'write', await first,
            'closed', await w.closed.then(() => 'ok', (e) => e.name));
    "#);
    assert_eq!(
        out,
        [
            "format \"\" TypeError",
            "format \"GZIP\" TypeError",
            "format \"br\" TypeError",
            "format \"zstd\" TypeError",
            "missing TypeError",
            "call TypeError",
            "chunk [object Undefined] TypeError TypeError",
            "chunk [object Null] TypeError TypeError",
            "chunk [object Number] TypeError TypeError",
            "chunk [object String] TypeError TypeError",
            "chunk [object Array] TypeError TypeError",
            "chunk [object Object] TypeError TypeError",
            "chunk [object SharedArrayBuffer] TypeError TypeError",
            "chunk [object Uint8Array] TypeError TypeError",
            "junk TypeError: invalid gzip header",
            "crc TypeError: gzip checksum mismatch",
            "truncated gzip TypeError: the compressed stream is truncated",
            "trailing gzip TypeError: trailing data after the end of the compressed stream",
            "truncated deflate TypeError: the compressed stream is truncated",
            "trailing deflate TypeError: trailing data after the end of the compressed stream",
            "truncated deflate-raw TypeError: the compressed stream is truncated",
            "trailing deflate-raw TypeError: trailing data after the end of the compressed stream",
            "read TypeError write TypeError closed TypeError",
        ]
    );
}

#[test]
fn bombs_stream_out_at_the_readers_pace() {
    // 32 MiB of zeros, compressed to ~32 KiB: the writer's promise waits
    // for the reader instead of inflating everything at once.
    let zeros = vec![0u8; 32 << 20];
    let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    e.write_all(&zeros).unwrap();
    let z = e.finish().unwrap();
    let out = run(&format!(
        r#"
        const ds = new DecompressionStream('deflate-raw');
        const w = ds.writable.getWriter();
        let written = false;
        w.write({}).then(() => {{ written = true; }});
        w.close();
        await new Promise((r) => setTimeout(r, 10));
        log('written before reading', written);
        const r = ds.readable.getReader();
        let total = 0, max = 0;
        for (;;) {{ const {{ value, done }} = await r.read(); if (done) break; total += value.length; max = Math.max(max, value.length); }}
        log('total', total, 'max', max, 'written', written);
        "#,
        js_bytes(&z)
    ));
    assert_eq!(
        out,
        [
            "written before reading false",
            "total 33554432 max 65536 written true",
        ]
    );
}

#[test]
fn exposed_in_workers() {
    const ORIGIN: &str = "https://a.test";
    let mut page = Page::new(PageOptions {
        url: format!("{ORIGIN}/index.html"),
        ..PageOptions::default()
    });
    page.set_agent_wait_limit(Duration::from_secs(3));
    let env = Arc::new(MemoryEnvironment::new());
    env.insert(
        &format!("{ORIGIN}/w.js"),
        "text/javascript",
        b"(async () => {\
            const ts = new CompressionStream('deflate');\
            const w = ts.writable.getWriter(); w.write(new Uint8Array([1, 2, 3])); w.close();\
            const r = ts.readable.pipeThrough(new DecompressionStream('deflate')).getReader();\
            const parts = [];\
            for (;;) { const x = await r.read(); if (x.done) break; parts.push(...x.value); }\
            postMessage(typeof DecompressionStream + ' ' + parts.join());\
          })();",
    );
    page.set_worker_environment(Some(env));
    page.load(
        "<script>const w = new Worker('w.js'); w.onmessage = (e) => { console.log(e.data); console.log('DONE'); };</script>",
        60_000.0,
    );
    let mut out: Vec<String> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !out.iter().any(|l| l == "DONE") && Instant::now() < deadline {
        out.extend(page.take_console().into_iter().map(|m| m.text));
        page.agent().inbox.wait(Some(Duration::from_millis(20)));
        page.run_virtual(60_000.0);
    }
    assert!(out.contains(&"function 1,2,3".to_owned()), "{out:?}");
}

#[test]
fn response_reads_decompressed_streams() {
    // The common pattern: `new Response(blob.stream().pipeThrough(ds)).json()`.
    let out = run(r#"
        const json = JSON.stringify({ a: [1, 2, 3], s: 'x'.repeat(1000) });
        const gz = await new Response(new Blob([json]).stream().pipeThrough(new CompressionStream('gzip'))).arrayBuffer();
        const back = await new Response(new Blob([gz]).stream().pipeThrough(new DecompressionStream('gzip'))).json();
        log(gz.byteLength < json.length, back.a.join(), back.s.length);
        const r = new Response(new Blob(['hi'], { type: 'text/x-test' }));
        const c = r.clone();
        log(r.headers.get('content-type'), await r.text(), await c.text(), r.bodyUsed);
        const s = new Response(ReadableStream.from([new Uint8Array([104, 105])]));
        const s2 = s.clone();
        log(await s.text(), await s2.text());
        try { await new Response(ReadableStream.from(['no'])).text(); } catch (e) { log(e.name); }
    "#);
    assert_eq!(
        out,
        [
            "true 1,2,3 1000",
            "text/x-test hi hi true",
            "hi hi",
            "TypeError"
        ]
    );
}
