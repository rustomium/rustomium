//! Code images of scripts that ran, for the next VM that runs them.
//!
//! A page is loaded in a VM of its own, and the pages of a site load the
//! same scripts: the next page (or the same one, reloaded) would parse and
//! compile again what this process compiled a moment ago. The code cache
//! ([`crate::codecache`]) cannot help, as its code belongs to a VM. Where
//! the embedder asks for it ([`enable`]), the sources a VM compiled are
//! handed to a background thread that serializes their bytecode
//! ([`oxide_js_bytecode::image`]) once no source came for [`QUIET`] (the
//! page has loaded); a VM that meets one of them again decodes its
//! top-level code, and each function when it is first called.
//!
//! The images are kept with their sources, which are compared (not only
//! their hashes), up to [`MAX_BYTES`] in all, least recently used out
//! first. Code with tagged templates may not be shared within a VM (each
//! evaluation has template objects of its own, so the code cache leaves it
//! out), but every decoding makes new template sites: it has images too.
//!
//! `OXJS_CODE_IMAGES=0` turns the store off; `OXJS_CODE_IMAGES=all` runs
//! every script and module of every VM from an image made on the spot (a
//! check for test suites).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use oxide_js_bytecode::hash::FastHashMap;
use oxide_js_bytecode::image;

/// Sources shorter than this are compiled in no time.
const MIN_SOURCE: usize = 2 << 10;
/// Longer ones are not kept.
const MAX_SOURCE: usize = 4 << 20;
/// Bytes of sources and images kept.
const MAX_BYTES: usize = 24 << 20;
/// Images are made when no source was handed over for this long.
const QUIET: Duration = Duration::from_millis(700);
/// The stack of the thread that makes them (the parser and the compiler
/// limit their depth to less).
const STACK: usize = 16 << 20;

/// What a source is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Script,
    Module,
}

type Key = (Kind, usize, u64);

struct Entry {
    source: Arc<str>,
    /// Whether the code may go into a VM's code cache.
    cacheable: bool,
    /// `None`: being made, or it could not be.
    image: Option<Arc<[u8]>>,
    last: u64,
}

impl Entry {
    fn bytes(&self) -> usize {
        self.source.len() + self.image.as_ref().map_or(0, |i| i.len())
    }
}

#[derive(Default)]
struct Store {
    entries: FastHashMap<Key, Entry>,
    bytes: usize,
    tick: u64,
    /// Sources to make images of.
    waiting: Vec<Key>,
    /// When the last one was handed over.
    asked: Option<Instant>,
    /// The thread that makes them runs.
    working: bool,
}

static USED: AtomicU64 = AtomicU64::new(0);
static ENABLED: AtomicBool = AtomicBool::new(false);
static STORE: OnceLock<Mutex<Store>> = OnceLock::new();

fn store() -> MutexGuard<'static, Store> {
    STORE
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn setting() -> &'static str {
    static SETTING: OnceLock<String> = OnceLock::new();
    SETTING.get_or_init(|| std::env::var("OXJS_CODE_IMAGES").unwrap_or_default())
}

/// Whether every VM runs from images made on the spot.
fn checking() -> bool {
    setting() == "all"
}

/// Keeps images of what the VMs of this process compile from now on.
pub fn enable() {
    ENABLED.store(setting() != "0", Ordering::Relaxed);
}

/// Forgets every image (memory trims).
pub(crate) fn clear() {
    if ENABLED.load(Ordering::Relaxed) {
        let mut s = store();
        s.entries = FastHashMap::default();
        s.waiting = Vec::new();
        s.bytes = 0;
    }
}

fn key(kind: Kind, source: &str) -> Key {
    (kind, source.len(), image::source_hash(source))
}

fn encode(kind: Kind, source: &str) -> Option<Arc<[u8]>> {
    match kind {
        Kind::Script => image::encode_script(source),
        Kind::Module => image::encode_module(source),
    }
    .ok()
    .map(Into::into)
}

/// The image of `source`, if there is one, and whether the code decoded
/// from it may go into the VM's code cache.
pub(crate) fn get(kind: Kind, source: &str) -> Option<(Arc<[u8]>, bool)> {
    if checking() {
        return Some((encode(kind, source)?, false));
    }
    if !ENABLED.load(Ordering::Relaxed) || !(MIN_SOURCE..=MAX_SOURCE).contains(&source.len()) {
        return None;
    }
    let mut s = store();
    if s.entries.is_empty() {
        return None;
    }
    s.tick += 1;
    let tick = s.tick;
    let e = s.entries.get_mut(&key(kind, source))?;
    e.last = tick;
    let image = e.image.clone()?;
    let kept = e.source.clone();
    let cacheable = e.cacheable;
    // (Compared without holding the others up.)
    drop(s);
    if *kept != *source {
        return None;
    }
    USED.fetch_add(1, Ordering::Relaxed);
    Some((image, cacheable))
}

/// How many times code came from an image (statistics and tests).
pub fn used() -> u64 {
    USED.load(Ordering::Relaxed)
}

/// `source` was compiled by a VM (`cacheable`: for its code cache too): an
/// image of it will be made.
pub(crate) fn compiled(kind: Kind, source: &str, cacheable: bool) {
    if !ENABLED.load(Ordering::Relaxed) || !(MIN_SOURCE..=MAX_SOURCE).contains(&source.len()) {
        return;
    }
    let key = key(kind, source);
    let mut s = store();
    if s.entries.contains_key(&key) {
        return;
    }
    s.asked = Some(Instant::now());
    s.tick += 1;
    let e = Entry {
        source: Arc::from(source),
        cacheable,
        image: None,
        last: s.tick,
    };
    s.bytes += e.bytes();
    s.entries.insert(key, e);
    s.waiting.push(key);
    make_room(&mut s);
    if !s.working {
        s.working = std::thread::Builder::new()
            .name("oxjs-images".into())
            .stack_size(STACK)
            .spawn(make_images)
            .is_ok();
    }
}

/// Drops the least recently used entries until the rest fits.
fn make_room(s: &mut Store) {
    if s.bytes <= MAX_BYTES {
        return;
    }
    let mut all: Vec<(u64, Key)> = s.entries.iter().map(|(k, e)| (e.last, *k)).collect();
    all.sort_unstable_by_key(|e| e.0);
    for (_, k) in all {
        // (Some more than needed: not again for every source.)
        if s.bytes <= MAX_BYTES / 8 * 7 {
            break;
        }
        if let Some(e) = s.entries.remove(&k) {
            s.bytes -= e.bytes();
        }
    }
}

/// The background thread: waits for the page to settle, makes the images
/// asked for, and ends.
fn make_images() {
    loop {
        let quiet = store().asked.map_or(QUIET, |t| t.elapsed());
        if quiet < QUIET {
            std::thread::sleep(QUIET - quiet);
            continue;
        }
        let (key, source) = {
            let mut s = store();
            let Some(key) = s.waiting.pop() else {
                s.working = false;
                return;
            };
            match s.entries.get(&key) {
                Some(e) => (key, e.source.clone()),
                None => continue,
            }
        };
        let image = encode(key.0, &source);
        let mut s = store();
        let added = image.as_ref().map_or(0, |i| i.len());
        if let Some(e) = s.entries.get_mut(&key)
            && e.image.is_none()
        {
            e.image = image;
            s.bytes += added;
            make_room(&mut s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test: the store is the process's.
    #[test]
    fn images_are_made_and_make_room() {
        let src = format!(
            "var x = 1; function f(a) {{ return a + x; }}{}",
            " ".repeat(MIN_SOURCE)
        );
        compiled(Kind::Script, &src, true);
        assert!(store().entries.is_empty(), "not asked for");
        enable();
        compiled(Kind::Script, &src, true);
        let start = Instant::now();
        let image = loop {
            if let Some((i, true)) = get(Kind::Script, &src) {
                break i;
            }
            assert!(start.elapsed() < Duration::from_secs(60), "no image");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(image::decode_script(image, &src).is_some());
        assert!(get(Kind::Module, &src).is_none(), "a module is another");
        // Room is made for new sources, the least recently used go.
        for i in 0..20 {
            let s = format!("/*{i}*/{}", " ".repeat(2 << 20));
            compiled(Kind::Script, &s, true);
            assert!(store().bytes <= MAX_BYTES);
        }
        assert!(get(Kind::Script, &src).is_none());
        clear();
        assert_eq!(store().bytes, 0);
    }
}
