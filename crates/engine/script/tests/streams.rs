//! The Streams Standard prelude: readable/writable/transform streams,
//! piping, tee, async iteration, BYOB reads, encoding streams,
//! `Blob.stream()` and `Response.body`.

use rustomium_script::{Page, PageOptions};

fn run(script: &str) -> Vec<String> {
    let mut page = Page::new(PageOptions {
        url: "https://site.test/".into(),
        ..PageOptions::default()
    });
    page.feed(&format!(
        "<!doctype html><body><script>(async function () {{\n\
         const log = (...a) => console.log(a.map(String).join(' '));\n\
         try {{ {script} }} catch (e) {{ log('error', e.name, e.message); }}\n}})();</script>"
    ));
    page.finish();
    page.run_virtual(200.0);
    page.take_console().into_iter().map(|m| m.text).collect()
}

#[test]
fn readable_streams() {
    let out = run(r#"
        const rs = new ReadableStream({
          start(c) { c.enqueue('a'); c.enqueue('b'); },
          pull(c) { c.enqueue('p'); c.close(); },
        });
        log(rs.locked, String(rs), typeof ReadableStream.prototype.pipeThrough);
        const r = rs.getReader();
        log(rs.locked);
        const got = [];
        for (;;) { const { value, done } = await r.read(); if (done) break; got.push(value); }
        log(got.join(','));
        await r.closed; log('closed');
        // Errors reach pending reads.
        let ctl;
        const bad = new ReadableStream({ start(c) { ctl = c; } });
        const br = bad.getReader();
        const p = br.read();
        ctl.error(new Error('boom'));
        try { await p; } catch (e) { log('read error', e.message); }
        // Async iteration and ReadableStream.from.
        const parts = [];
        for await (const x of ReadableStream.from([1, 2, 3])) parts.push(x);
        log(parts.join(''));
        // tee
        const [t1, t2] = ReadableStream.from(['x', 'y']).tee();
        const all = async (s) => { const o = []; for await (const v of s) o.push(v); return o.join(''); };
        log(await all(t1), await all(t2));
        // cancel
        let reason;
        const c = new ReadableStream({ cancel(r) { reason = r; } });
        await c.cancel('why'); log('cancel', reason);
        try { new ReadableStream({ type: 'nope' }); } catch (e) { log(e.name); }
        // Strategy and desiredSize.
        let dc;
        new ReadableStream({ start(c) { dc = c; } }, new CountQueuingStrategy({ highWaterMark: 3 }));
        dc.enqueue(1); log('desired', dc.desiredSize);
        // BYOB
        const bytes = new ReadableStream({ type: 'bytes', start(c) { c.enqueue(new Uint8Array([1, 2, 3, 4, 5])); c.close(); } });
        const by = bytes.getReader({ mode: 'byob' });
        const v1 = await by.read(new Uint8Array(3));
        const v2 = await by.read(new Uint8Array(3));
        log('byob', Array.from(v1.value).join(''), Array.from(v2.value).join(''));
    "#);
    assert_eq!(
        out,
        [
            "false [object ReadableStream] function",
            "true",
            "a,b,p",
            "closed",
            "read error boom",
            "123",
            "xy xy",
            "cancel why",
            "TypeError",
            "desired 2",
            "byob 123 45",
        ]
    );
}

#[test]
fn writable_transform_and_pipes() {
    let out = run(r#"
        const written = [];
        const ws = new WritableStream({
          write(chunk) { return new Promise((r) => setTimeout(() => { written.push(chunk); r(); }, 1)); },
          close() { written.push('<close>'); },
        });
        const w = ws.getWriter();
        await w.ready;
        w.write('1'); w.write('2');
        await w.close();
        log(written.join(','));
        // TransformStream + pipeThrough + pipeTo
        const upper = new TransformStream({ transform(c, ctl) { ctl.enqueue(String(c).toUpperCase()); } });
        const sink = [];
        await ReadableStream.from(['a', 'b']).pipeThrough(upper)
          .pipeTo(new WritableStream({ write(c) { sink.push(c); } }));
        log(sink.join(''));
        // Encoding streams
        const enc = ReadableStream.from(['hé', 'llo']).pipeThrough(new TextEncoderStream())
          .pipeThrough(new TextDecoderStream());
        let text = '';
        for await (const s of enc) text += s;
        log(text);
        // A failing sink errors the pipe and cancels the source.
        let cancelled = false;
        const src = new ReadableStream({ pull(c) { c.enqueue(1); }, cancel() { cancelled = true; } });
        try {
          await src.pipeTo(new WritableStream({ write() { throw new Error('sink'); } }));
        } catch (e) { log('pipe', e.message, cancelled); }
        // Blob.stream() and Response.body
        const b = new Blob(['ab', 'c']);
        let n = 0;
        for await (const chunk of b.stream()) n += chunk.byteLength;
        log('blob', n);
        const res = new Response('body text');
        const rd = res.body.getReader();
        const { value } = await rd.read();
        log('response', new TextDecoder().decode(value), res.bodyUsed);
        log(new Response(null, { status: 204 }).body);
    "#);
    assert_eq!(
        out,
        [
            "1,2,<close>",
            "AB",
            "h\u{e9}llo",
            "pipe sink true",
            "blob 3",
            "response body text true",
            "null",
        ]
    );
}
