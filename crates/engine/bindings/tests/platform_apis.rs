//! Web Crypto (promises, key formats, usage checks, secure contexts) and
//! the CSS Font Loading API through the script-facing API.

use oxide_js::Runtime;
use rustomium_dom::{Dom, ParseOptions, parse_document};

fn run(url: &str, js: &str) -> Vec<String> {
    let mut rt = Runtime::new_bare();
    let mut dom = Dom::new();
    let doc = parse_document(&mut dom, "<!doctype html><body>", ParseOptions::default());
    let env = rustomium_bindings::install(rt.vm_mut(), dom, url);
    rustomium_bindings::set_document(rt.vm_mut(), &env, doc);
    rt.set_step_limit(Some(50_000_000));
    if let Err(e) = rt.eval_script(js, "test.js") {
        return vec![format!("ERROR: {e}")];
    }
    let _ = rt.run_jobs();
    env.state
        .borrow()
        .console
        .iter()
        .map(|m| m.text.clone())
        .collect()
}

const HEX: &str = "const hex = (b) => Array.from(new Uint8Array(b), (x) => x.toString(16).padStart(2, '0')).join('');
const enc = (s) => new TextEncoder().encode(s);
const log = (...a) => console.log(a.join(' '));
const err = (e) => log('error', e.name);
";

#[test]
fn random_values_and_uuid() {
    let out = run(
        "https://example.test/",
        &format!(
            "{HEX}
            const a = new Uint8Array(32);
            log(crypto.getRandomValues(a) === a, a.some((x) => x !== 0));
            const b = new Uint32Array(4); crypto.getRandomValues(b);
            log(b.some((x) => x !== 0));
            try {{ crypto.getRandomValues(new Float32Array(4)); }} catch (e) {{ err(e); }}
            try {{ crypto.getRandomValues(new Uint8Array(65537)); }} catch (e) {{ err(e); }}
            try {{ crypto.getRandomValues([1, 2]); }} catch (e) {{ log(e instanceof TypeError); }}
            log(crypto.getRandomValues(new Uint8Array(65536)).length);
            const u = crypto.randomUUID();
            log(/^[0-9a-f]{{8}}-[0-9a-f]{{4}}-4[0-9a-f]{{3}}-[89ab][0-9a-f]{{3}}-[0-9a-f]{{12}}$/.test(u), u !== crypto.randomUUID());
            log(isSecureContext, typeof crypto.subtle, String(crypto), String(crypto.subtle));
            try {{ new Crypto(); }} catch (e) {{ log(e instanceof TypeError); }}
            "
        ),
    );
    assert_eq!(
        out,
        [
            "true true",
            "true",
            "error TypeMismatchError",
            "error QuotaExceededError",
            "true",
            "65536",
            "true true",
            "true object [object Crypto] [object SubtleCrypto]",
            "true",
        ]
    );
}

#[test]
fn subtle_is_absent_in_insecure_contexts() {
    let out = run(
        "http://example.test/",
        "console.log(isSecureContext, 'subtle' in crypto, typeof SubtleCrypto, typeof CryptoKey, \
         crypto.getRandomValues(new Uint8Array(2)).length)",
    );
    assert_eq!(out, ["false false undefined undefined 2"]);
    let out = run(
        "http://localhost:8000/",
        "console.log(isSecureContext, typeof crypto.subtle)",
    );
    assert_eq!(out, ["true object"]);
}

#[test]
fn subtle_operations() {
    let out = run(
        "https://example.test/",
        &format!(
            "{HEX}
            (async () => {{
              const s = crypto.subtle;
              log('sha256', hex(await s.digest('SHA-256', enc('abc'))));
              log('sha1', hex(await s.digest({{ name: 'sha-1' }}, enc('abc').buffer)));
              await s.digest('MD5', enc('x')).catch(err);
              await s.digest('SHA-256', 'nope').catch((e) => log('type', e instanceof TypeError));

              const hk = await s.importKey('raw', enc('Jefe'), {{ name: 'HMAC', hash: 'SHA-256' }}, true, ['sign', 'verify']);
              log('hmac key', hk.type, hk.extractable, hk.algorithm.name, hk.algorithm.hash.name, hk.algorithm.length, hk.usages.join(','));
              const sig = await s.sign('HMAC', hk, enc('what do ya want for nothing?'));
              log('hmac', hex(sig));
              log('verify', await s.verify('HMAC', hk, sig, enc('what do ya want for nothing?')),
                  await s.verify('HMAC', hk, sig, enc('other')));
              const jwk = await s.exportKey('jwk', hk);
              log('jwk', jwk.kty, jwk.k, jwk.alg, jwk.ext, jwk.key_ops.join(','));
              const hk2 = await s.importKey('jwk', jwk, {{ name: 'HMAC', hash: 'SHA-256' }}, false, ['sign']);
              log('jwk sig', hex(await s.sign('HMAC', hk2, enc('what do ya want for nothing?'))) === hex(sig));
              await s.exportKey('raw', hk2).catch(err);
              await s.verify('HMAC', hk2, sig, enc('x')).catch(err);
              await s.importKey('raw', enc('k'), {{ name: 'HMAC', hash: 'SHA-256' }}, true, ['encrypt']).catch(err);

              const gk = await s.generateKey({{ name: 'HMAC', hash: 'SHA-512' }}, true, ['sign']);
              log('gen hmac', gk.algorithm.length, (await s.exportKey('raw', gk)).byteLength);

              const key = await s.importKey('raw', new Uint8Array([0xfe,0xff,0xe9,0x92,0x86,0x65,0x73,0x1c,0x6d,0x6a,0x8f,0x94,0x67,0x30,0x83,0x08]),
                'AES-GCM', true, ['encrypt', 'decrypt', 'wrapKey', 'unwrapKey']);
              const iv = new Uint8Array([0xca,0xfe,0xba,0xbe,0xfa,0xce,0xdb,0xad,0xde,0xca,0xf8,0x88]);
              const ct = await s.encrypt({{ name: 'AES-GCM', iv }}, key, enc('hello'));
              log('gcm', ct.byteLength, new TextDecoder().decode(await s.decrypt({{ name: 'AES-GCM', iv }}, key, ct)));
              const bad = new Uint8Array(ct); bad[0] ^= 1;
              await s.decrypt({{ name: 'AES-GCM', iv }}, key, bad).catch(err);
              log('aes jwk', (await s.exportKey('jwk', key)).alg);

              const ck = await s.generateKey({{ name: 'AES-CBC', length: 256 }}, false, ['encrypt', 'decrypt']);
              const civ = crypto.getRandomValues(new Uint8Array(16));
              const cct = await s.encrypt({{ name: 'AES-CBC', iv: civ }}, ck, enc('sixteen byte msg'));
              log('cbc', cct.byteLength, new TextDecoder().decode(await s.decrypt({{ name: 'AES-CBC', iv: civ }}, ck, cct)));
              await s.encrypt({{ name: 'AES-CBC', iv: new Uint8Array(8) }}, ck, enc('x')).catch(err);
              await s.generateKey({{ name: 'AES-CBC', length: 100 }}, false, ['encrypt']).catch(err);

              const pw = await s.importKey('raw', enc('password'), 'PBKDF2', false, ['deriveBits', 'deriveKey']);
              log('pbkdf2', hex(await s.deriveBits({{ name: 'PBKDF2', salt: enc('salt'), iterations: 2, hash: 'SHA-1' }}, pw, 160)));
              const dk = await s.deriveKey({{ name: 'PBKDF2', salt: enc('salt'), iterations: 1000, hash: 'SHA-256' }}, pw,
                {{ name: 'AES-GCM', length: 256 }}, true, ['encrypt']);
              log('derived', dk.algorithm.name, dk.algorithm.length, (await s.exportKey('raw', dk)).byteLength);
              await s.importKey('raw', enc('p'), 'PBKDF2', true, ['deriveBits']).catch(err);

              const ikm = await s.importKey('raw', new Uint8Array(22).fill(0x0b), 'HKDF', false, ['deriveBits']);
              const salt = new Uint8Array([0,1,2,3,4,5,6,7,8,9,10,11,12]);
              const info = new Uint8Array([0xf0,0xf1,0xf2,0xf3,0xf4,0xf5,0xf6,0xf7,0xf8,0xf9]);
              log('hkdf', hex(await s.deriveBits({{ name: 'HKDF', hash: 'SHA-256', salt, info }}, ikm, 336)));

              const wrapped = await s.wrapKey('jwk', hk, key, {{ name: 'AES-GCM', iv }});
              const unwrapped = await s.unwrapKey('jwk', wrapped, key, {{ name: 'AES-GCM', iv }}, {{ name: 'HMAC', hash: 'SHA-256' }}, true, ['sign']);
              log('unwrap', hex(await s.exportKey('raw', unwrapped)) === hex(enc('Jefe')));
              await s.encrypt({{ name: 'RSA-OAEP' }}, key, enc('x')).catch(err);
            }})().catch((e) => log('FAILED', e && e.name, e && e.message));
            "
        ),
    );
    assert_eq!(
        out,
        [
            "sha256 ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "sha1 a9993e364706816aba3e25717850c26c9cd0d89d",
            "error NotSupportedError",
            "type true",
            "hmac key secret true HMAC SHA-256 32 sign,verify",
            "hmac 5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
            "verify true false",
            "jwk oct SmVmZQ HS256 true sign,verify",
            "jwk sig true",
            "error InvalidAccessError",
            "error InvalidAccessError",
            "error SyntaxError",
            "gen hmac 1024 128",
            "gcm 21 hello",
            "error OperationError",
            "aes jwk A128GCM",
            "cbc 32 sixteen byte msg",
            "error OperationError",
            "error OperationError",
            "pbkdf2 ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957",
            "derived AES-GCM 256 32",
            "error SyntaxError",
            "hkdf 3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865",
            "unwrap true",
            "error NotSupportedError",
        ]
    );
}

#[test]
fn font_loading_api() {
    let out = run(
        "https://example.test/",
        r#"
        const log = (...a) => console.log(a.join(' '));
        const fonts = document.fonts;
        log(fonts === document.fonts, fonts instanceof FontFaceSet, fonts instanceof EventTarget, fonts.status, fonts.size);
        const woff2 = new Uint8Array([0x77, 0x4f, 0x46, 0x32, 0, 0, 0, 0]);
        const f = new FontFace('My Font', woff2, { weight: 'bold', unicodeRange: 'U+0041-005A' });
        log(f.family, f.weight, f.style, f.unicodeRange, f.status);
        fonts.add(f);
        log(fonts.size, fonts.has(f), fonts.check('12px "My Font"'), fonts.check('12px Other'));
        f.loaded.then((x) => log('loaded', x === f, f.status, fonts.check('bold 12px My Font', 'A')));
        fonts.ready.then(() => log('ready', fonts.status));
        const bad = new FontFace('Bad', new Uint8Array([1, 2, 3, 4]));
        bad.loaded.catch((e) => log('bad', e.name, bad.status));
        try { fonts.check('nonsense'); } catch (e) { log('check', e.name); }
        fonts.load('12px "My Font"', 'z').then((l) => log('load', l.length));
        try { new FontFaceSet(); } catch (e) { log(e instanceof TypeError); }
        "#,
    );
    assert_eq!(
        out,
        [
            "true true true loaded 0",
            "My Font bold normal U+0041-005A loading",
            "1 true false true",
            "check SyntaxError",
            "true",
            "load 0",
            "loaded true loaded true",
            "ready loaded",
            "bad SyntaxError error",
        ]
    );
}
