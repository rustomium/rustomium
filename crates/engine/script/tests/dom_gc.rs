//! Reclaiming DOM nodes without whole-heap collections.
//!
//! Nodes die with their wrappers. A *DOM collection*
//! ([`Page::collect_dom_garbage`]) is a minor (young-generation) collection
//! at a quiescent point that also sweeps the node arena: it frees the nodes
//! no root, no old host object and no surviving young object reaches. The
//! tests here check
//!
//! - the counts: content rebuilt through `innerHTML` is reclaimed by DOM
//!   collections alone, the arena stays bounded, and full collections remain
//!   the backstop for nodes whose wrappers grew old;
//! - safety: every kind of reference keeps a removed node, and what the node
//!   must keep, alive and usable across DOM collections while freed slots
//!   are being reused by new nodes. Each scenario runs three times: with
//!   DOM collections, with DOM collections in verify mode (every node a DOM
//!   collection would free is checked against a full marking pass), and with
//!   full collections, and must log the same lines.

use rustomium_script::{Page, PageOptions};

fn page() -> Page {
    let mut p = Page::new(PageOptions {
        url: "http://test/page.html".into(),
        ..PageOptions::default()
    });
    p.set_step_limit(Some(200_000_000));
    // Whatever `RUSTOMIUM_DOM_GC_VERIFY` says: the tests of the counts need
    // it off (verifying is a full collection), the others choose.
    p.set_dom_gc_verify(false);
    p
}

fn log(page: &mut Page) -> Vec<String> {
    page.take_console()
        .into_iter()
        .filter(|m| m.level == "log" || m.level == "error")
        .map(|m| m.text)
        .collect()
}

fn live(p: &Page) -> usize {
    p.with_dom(|d, _| d.len())
}

fn slots(p: &Page) -> usize {
    p.with_dom(|d, _| d.slot_count())
}

// ---------------------------------------------------------------- counts

#[test]
fn unreferenced_removed_subtrees_are_freed_by_a_dom_collection() {
    let mut p = page();
    p.load("<div id=list></div>", 0.0);
    p.collect_garbage();
    let base = live(&p);
    let full = p.gc_counts().full;
    p.eval(
        "var list = document.getElementById('list');
         var html = '';
         for (var i = 0; i < 1000; i++) html += '<p><b>x</b> <i>y</i></p>';
         list.innerHTML = html;",
    )
    .unwrap();
    assert!(live(&p) >= base + 6000);
    // Still in the document: nothing to free.
    p.collect_dom_garbage();
    assert!(live(&p) >= base + 6000);
    p.eval("list.innerHTML = '';").unwrap();
    assert!(live(&p) >= base + 6000, "removal alone frees nothing");
    p.collect_dom_garbage();
    assert_eq!(live(&p), base);
    assert_eq!(p.gc_counts().full, full, "no full collection");
}

#[test]
fn nodes_wrapped_and_dropped_die_young() {
    // What jQuery's `html()` does before every re-render (`cleanData`):
    // every old element gets a wrapper that is garbage right away.
    let mut p = page();
    p.load("<div id=list></div>", 0.0);
    p.collect_garbage();
    let base = live(&p);
    let full = p.gc_counts().full;
    p.eval(
        "var list = document.getElementById('list');
         var html = '';
         for (var i = 0; i < 500; i++) html += '<li><input><label>x</label></li>';
         function render() {
           var all = list.getElementsByTagName('*'), seen = 0;
           for (var i = 0; i < all.length; i++) if (all[i].nodeType === 1) seen++;
           list.innerHTML = html;
           return seen;
         }
         render(); render();",
    )
    .unwrap();
    p.collect_dom_garbage();
    // One rendering is live: 500 * (li, input, label, text).
    assert_eq!(live(&p), base + 2000);
    assert_eq!(p.gc_counts().full, full, "no full collection");
}

/// On a large heap the full collection that falls due between two tasks
/// is only started there: its marking runs in steps while the next tasks
/// run and while the page is idle, and its last pause comes between two
/// tasks (or in an idle run), where it reclaims DOM nodes like the
/// collection in one pause did.
#[test]
fn periodic_collections_of_large_heaps_run_in_steps() {
    let mut p = page();
    p.load(
        "<div id=box></div><script>
          var kept = [], ticks = 0;
          function grow(n) { for (var i = 0; i < n; i++) kept.push({ i: i }); }
          function nodes() {
            var old = [];
            for (var i = 0; i < 500; i++) old.push(document.createElement('p'));
            window.old = old;
          }
          function tick(left, n) {
            ticks++;
            grow(n);
            if (left > 1) setTimeout(tick, 0, left - 1, n);
          }
          function queue(tasks, n) { setTimeout(tick, 0, tasks, n); }
        </script>",
        0.0,
    );
    p.runtime().vm_mut().set_gc_incremental(Some(0));
    p.eval("grow(50000); nodes()").unwrap();
    // The wrappers of the 500 elements are old after this: once dropped,
    // only a full collection between tasks frees their nodes.
    p.collect_garbage();
    let before = live(&p);
    let fulls = |p: &mut Page| p.with_vm(|vm| vm.heap_stats().full_collections);
    let full = fulls(&mut p);
    p.eval("window.old = null; queue(300, 1000)").unwrap();
    // One timer task per run, then idle slices, as an embedder with
    // little time gets them.
    let (mut marking, mut runs) = (false, 0);
    loop {
        runs += 1;
        p.set_time(f64::from(runs) * 5.0);
        let more = p.run_for(std::time::Duration::from_micros(100));
        marking |= p.with_vm(|vm| vm.gc_marking());
        if !more && p.next_timer_due().is_none() {
            break;
        }
        assert!(runs < 100_000, "the page never goes idle");
    }
    assert!(marking, "the collection was not started in steps");
    assert!(fulls(&mut p) > full);
    assert!(!p.with_vm(|vm| vm.gc_marking() || vm.gc_idle_work()));
    assert!(!p.has_tasks());
    assert!(
        live(&p) + 500 <= before,
        "{} nodes, {before} before",
        live(&p)
    );
    p.eval("console.log(ticks, kept.length, kept[349999].i)")
        .unwrap();
    assert_eq!(log(&mut p), ["300 350000 999"]);
}

/// A page that never goes idle (a timer that always queues the next one)
/// still finishes its collections in steps, one after the other, and
/// neither its heap nor its nodes pile up: what its tasks keep for a while
/// (objects and elements that grow old before they are dropped) is
/// reclaimed by the collections that end between two tasks.
#[test]
fn collections_in_steps_keep_up_with_a_page_that_never_idles() {
    let mut p = page();
    p.load(
        "<script>
          var ring = [], n = 0, base = [];
          for (var i = 0; i < 80000; i++) base.push({ i: i });
          function tick() {
            var objs = [], els = [];
            for (var i = 0; i < 3000; i++) objs.push({ i: i, n: n });
            for (var i = 0; i < 50; i++) els.push(document.createElement('p'));
            ring[n++ % 40] = [objs, els];
            setTimeout(tick, 0);
          }
          setTimeout(tick, 0);
        </script>",
        0.0,
    );
    p.runtime().vm_mut().set_gc_incremental(Some(0));
    p.set_step_limit(None);
    p.collect_garbage();
    let full = p.with_vm(|vm| vm.heap_stats().full_collections);
    let (mut most_cells, mut most_nodes, mut cycles, mut was_marking) = (0, 0, 0, false);
    for t in 1..=4000 {
        p.set_time(f64::from(t) * 5.0);
        let more = p.run_for(std::time::Duration::from_micros(100));
        // The next timer is not due yet: only the collector may have work.
        let marking = p.with_vm(|vm| vm.gc_marking());
        assert!(!more || marking || p.with_vm(|vm| vm.gc_idle_work()));
        cycles += usize::from(marking && !was_marking);
        was_marking = marking;
        most_cells = most_cells.max(p.with_vm(|vm| vm.heap_live()));
        most_nodes = most_nodes.max(live(&p));
    }
    p.eval("console.log(n >= 4000)").unwrap();
    assert_eq!(log(&mut p), ["true"]);
    let fulls = p.with_vm(|vm| vm.heap_stats().full_collections) - full;
    assert!(cycles >= 3, "{cycles} collections in steps, {fulls} in all");
    assert!((3..=400).contains(&fulls), "{fulls} full collections");
    // 12 million cells and 200,000 elements were allocated; about 80,000
    // + 40 * 3,000 cells and 2,000 elements are alive at any time.
    assert!(most_cells < 1_500_000, "{most_cells} cells");
    assert!(most_nodes < 40_000, "{most_nodes} nodes");
}

/// A collection the host asks for while one is in progress in steps (a
/// page that is hidden, trimmed or kept for back/forward navigation)
/// frees what died after that one started, nodes included; and a page run
/// to idleness without a time limit (a worker, a test) leaves no
/// collection in progress.
#[test]
fn host_collections_during_a_collection_in_steps_are_complete() {
    for how in 0..3 {
        let mut p = page();
        p.load(
            "<script>
              var kept = [];
              for (var i = 0; i < 100000; i++) kept.push({ i: i });
              var old = [];
              for (var i = 0; i < 500; i++) old.push(document.createElement('p'));
            </script>",
            0.0,
        );
        p.runtime().vm_mut().set_gc_incremental(Some(0));
        p.collect_garbage();
        let before = live(&p);
        let full = p.with_vm(|vm| vm.heap_stats().full_collections);
        assert!(p.with_vm(|vm| vm.start_full_collection()));
        // Dropped after the collection started: that one may keep them.
        p.eval("old = null; kept.length = 1000;").unwrap();
        assert!(p.with_vm(|vm| vm.gc_marking()), "{how}");
        match how {
            0 => p.collect_garbage(),
            1 => {
                p.trim_memory(true, true);
            }
            _ => {
                p.run_until_idle();
                assert!(!p.with_vm(|vm| vm.gc_marking() || vm.gc_idle_work()));
                assert!(!p.has_tasks());
                assert_eq!(p.with_vm(|vm| vm.heap_stats().full_collections), full + 1);
                continue;
            }
        }
        assert!(!p.with_vm(|vm| vm.gc_marking()));
        assert_eq!(p.with_vm(|vm| vm.heap_stats().full_collections), full + 2);
        assert!(
            live(&p) + 500 <= before,
            "{how}: {} nodes, {before} before",
            live(&p)
        );
        p.eval("console.log(kept.length, kept[999].i)").unwrap();
        assert_eq!(log(&mut p), ["1000 999"]);
    }
}

/// The collection of a full memory trim, run in steps ahead of it for a
/// visible page: the host waits while the page reports work, idle runs do
/// it, and the trim that follows frees what a trim always freed (dead
/// objects and nodes) without collecting again.
#[test]
fn the_collection_of_a_trim_runs_in_steps_first() {
    let mut p = page();
    p.load(
        "<script>
          var kept = [];
          for (var i = 0; i < 150000; i++) kept.push({ i: i });
          var old = [];
          for (var i = 0; i < 500; i++) old.push(document.createElement('p'));
        </script>",
        0.0,
    );
    p.runtime().vm_mut().set_gc_incremental(Some(0));
    p.collect_garbage();
    let before = live(&p);
    let cells = p.with_vm(|vm| vm.heap_live());
    p.eval("old = null; kept.length = 1000;").unwrap();
    let full = p.with_vm(|vm| vm.heap_stats().full_collections);
    let mut waits = 0;
    while p.collect_before_trim() {
        waits += 1;
        assert!(waits < 100_000, "the collection never ends");
        assert!(p.has_tasks(), "nothing brings the host back");
        p.run_for(std::time::Duration::from_micros(200));
    }
    assert!(waits > 0, "the collection ran at once");
    assert!(!p.with_vm(|vm| vm.gc_marking() || vm.gc_idle_work()));
    assert_eq!(p.with_vm(|vm| vm.heap_stats().full_collections), full + 1);
    assert!(live(&p) + 500 <= before, "{} nodes", live(&p));
    assert!(p.with_vm(|vm| vm.heap_live()) + 140_000 < cells);
    p.trim_memory(true, true);
    assert_eq!(p.with_vm(|vm| vm.heap_stats().full_collections), full + 1);
    // A trim nobody prepared collects itself, as does the next one.
    p.eval("kept = null;").unwrap();
    p.trim_memory(true, true);
    assert_eq!(p.with_vm(|vm| vm.heap_stats().full_collections), full + 2);
    // A small heap is collected at once (what is left is its lazy sweep).
    p.runtime().vm_mut().set_gc_incremental(Some(1 << 30));
    let mut waits = 0;
    while p.collect_before_trim() {
        waits += 1;
        assert!(waits < 100_000 && !p.with_vm(|vm| vm.gc_marking()));
        p.run_for(std::time::Duration::from_micros(200));
    }
    assert_eq!(p.with_vm(|vm| vm.heap_stats().full_collections), full + 3);
    p.trim_memory(true, true);
    assert_eq!(p.with_vm(|vm| vm.heap_stats().full_collections), full + 3);
    p.eval("console.log(typeof document.createElement('p'))")
        .unwrap();
    assert_eq!(log(&mut p), ["object"]);
}

/// A page that never paints content (an empty frame, say) still comes to
/// rest: the collector's idle work is not cut short for a frame that is due.
#[test]
fn idle_work_goes_on_while_nothing_is_painted() {
    let mut p = page();
    p.load(
        "<script>
          var kept = [];
          for (var i = 0; i < 150000; i++) kept.push({ i: i });
        </script>",
        0.0,
    );
    p.runtime().vm_mut().set_gc_incremental(Some(0));
    p.set_unpainted(Some(std::time::Instant::now()));
    assert!(p.collect_before_trim(), "no idle work to do");
    let mut runs = 0;
    while p.has_tasks() {
        p.run_for(std::time::Duration::from_secs(5));
        runs += 1;
        assert!(runs < 20, "the event loop spins");
    }
}

#[test]
fn inner_html_churn_needs_no_full_collection() {
    let mut p = page();
    p.load(
        "<div id=list></div><script>
          var list = document.getElementById('list');
          var html = '';
          for (var i = 0; i < 1000; i++) html += '<p><b>x</b> <i>y</i></p>';
          var frames = 0;
          function clean() {
            // jQuery's cleanData: touch every element about to be replaced.
            var all = list.getElementsByTagName('*');
            for (var i = 0; i < all.length; i++) all[i].nodeType;
          }
          function frame() {
            for (var k = 0; k < 4; k++) { clean(); list.innerHTML = html; }
            frames++;
            requestAnimationFrame(frame);
          }
          requestAnimationFrame(frame);
        </script>",
        0.0,
    );
    p.collect_garbage();
    let before = p.gc_counts();
    let (mut most_slots, mut most_live) = (0, 0);
    for f in 1..120 {
        p.run_animation_frame(f64::from(f) * 16.0);
        most_slots = most_slots.max(slots(&p));
        most_live = most_live.max(live(&p));
    }
    let after = p.gc_counts();
    // 24,000 nodes per frame, 2.8 million in all.
    assert!(p.with_dom(|d, _| d.allocated()) > 2_500_000);
    assert!(most_slots < 200_000, "{most_slots} slots");
    assert!(most_live < 200_000, "{most_live} live nodes");
    // While the heap is small the engine's own minor collections are
    // frequent; one that runs between `clean` and the next rendering finds
    // the wrappers of nodes still in the document and promotes them, and
    // only a full collection reclaims those nodes later (the backstop).
    let full = after.full - before.full;
    assert!(full <= 2, "{full} full collections");
    assert!(after.minor - before.minor >= 30);
    // The arena does not creep: a DOM collection leaves one rendering.
    // Whether the last frames left a rendering promoted depends on where
    // the engine's own minor collections fell (the nursery follows the
    // live heap; a promoted rendering waits for a full collection, see
    // `nodes_with_old_wrappers_fall_back_to_full_collections`). So the
    // check starts from a full collection and runs a frame of churn with
    // no engine collection inside it: the DOM collection after it must
    // free the three renderings the frame replaced.
    p.collect_garbage();
    p.runtime().vm_mut().set_gc_nursery(Some(1 << 20));
    let minor = p.gc_counts().minor;
    p.run_animation_frame(120.0 * 16.0);
    assert_eq!(p.gc_counts().minor, minor, "no collection inside the frame");
    assert!(live(&p) > 20_000, "{} live nodes before", live(&p));
    p.collect_dom_garbage();
    assert!(live(&p) < 7000, "{} live nodes", live(&p));
}

#[test]
fn nodes_with_old_wrappers_fall_back_to_full_collections() {
    // Wrappers that survived a collection are old: only a full collection
    // proves them dead. The backstop keeps the arena bounded, at a small
    // fraction of the frames.
    let mut p = page();
    p.load(
        "<div id=list></div><script>
          var list = document.getElementById('list');
          var html = '';
          for (var i = 0; i < 1000; i++) html += '<p><b>x</b> <i>y</i></p>';
          var held = [];
          function frame() {
            held = [];
            for (var k = 0; k < 4; k++) {
              list.innerHTML = html;
              // Held until the next frame: these wrappers grow old.
              held.push(Array.prototype.slice.call(list.getElementsByTagName('*')));
            }
            requestAnimationFrame(frame);
          }
          requestAnimationFrame(frame);
        </script>",
        0.0,
    );
    p.collect_garbage();
    let before = p.gc_counts();
    let mut most_slots = 0;
    let frames: u32 = 120;
    for f in 1..=frames {
        p.run_animation_frame(f64::from(f) * 16.0);
        p.collect_dom_garbage();
        most_slots = most_slots.max(slots(&p));
    }
    let after = p.gc_counts();
    assert!(most_slots < 400_000, "{most_slots} slots");
    let full = after.full - before.full;
    assert!(full > 0, "the backstop ran");
    assert!(
        full * 2 < u64::from(frames),
        "{full} full collections in {frames} frames"
    );
}

// ---------------------------------------------------------------- safety

/// How the garbage of a scenario is collected.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    /// DOM collections (minor).
    Dom,
    /// DOM collections, each checked against a full marking pass.
    DomVerified,
    /// Full collections (the reference behaviour).
    Full,
    /// DOM collections, with the scripts run in stress mode (collections
    /// inside scripts, mostly minor ones that do not walk the DOM).
    Stressed,
}

/// Loads `html`, runs `setup`, then collects several times while new nodes
/// take the freed slots, runs `after` and returns what the page logged.
fn scenario(html: &str, setup: &str, after: &str, mode: Mode) -> Vec<String> {
    let mut p = page();
    p.set_dom_gc_verify(matches!(mode, Mode::DomVerified | Mode::Stressed));
    p.load(&format!("{html}<div id=churn></div>"), 0.0);
    // Everything created by the page so far grows old, as on a page that
    // has been running for a while.
    p.collect_garbage();
    let stress = |p: &mut Page, on: bool| {
        if mode == Mode::Stressed {
            p.with_vm(|vm| vm.set_gc_stress(on));
        }
    };
    stress(&mut p, true);
    let r = p.eval(setup);
    stress(&mut p, false);
    if let Err(e) = r {
        panic!("setup: {e}");
    }
    p.run_until_idle();
    let collect = |p: &mut Page| match mode {
        Mode::Dom | Mode::DomVerified | Mode::Stressed => p.collect_dom_garbage(),
        Mode::Full => p.collect_garbage(),
    };
    for _ in 0..4 {
        collect(&mut p);
        // New nodes reuse the slots just freed: a stale id would now name
        // another node.
        stress(&mut p, true);
        p.eval(
            "(function () {
               var c = document.getElementById('churn'), s = '';
               for (var i = 0; i < 300; i++) s += '<u><s>junk</s><!--c--></u>';
               c.innerHTML = s;
               var all = c.getElementsByTagName('*');
               for (var i = 0; i < all.length; i += 3) all[i].junk = i;
               c.innerHTML = '';
             })();",
        )
        .unwrap();
        stress(&mut p, false);
    }
    collect(&mut p);
    stress(&mut p, true);
    let r = p.eval(after);
    stress(&mut p, false);
    if let Err(e) = r {
        panic!("after: {e}");
    }
    p.run_until_idle();
    log(&mut p)
}

fn check(html: &str, setup: &str, after: &str, expected: &[&str]) {
    for mode in [Mode::Full, Mode::Dom, Mode::DomVerified, Mode::Stressed] {
        let out = scenario(html, setup, after, mode);
        assert_eq!(out, expected, "{mode:?}");
    }
}

const LIST: &str =
    "<ul id=list><li id=one><b>first</b> <i>item</i></li><li id=two><b>second</b></li></ul>";

#[test]
fn a_wrapper_in_a_variable_keeps_its_subtree() {
    check(
        LIST,
        "var list = document.getElementById('list');
         var keep = list.firstChild;
         list.innerHTML = '';",
        "console.log(keep.id, keep.textContent, keep.parentNode, keep.childNodes.length,
                     keep.firstChild.nodeName, keep.lastChild.firstChild.data,
                     keep.ownerDocument === document, keep.isConnected);",
        &["one first item null 3 B item true false"],
    );
}

#[test]
fn expandos_survive_on_unreferenced_wrappers() {
    check(
        LIST,
        "document.getElementById('one').mark = 42;
         document.getElementById('two').firstChild.firstChild.mark = 'text';
         var root = document.createElement('div');
         root.innerHTML = '<p><span>deep</span></p>';
         root.firstChild.firstChild.mark = 7;
         root.firstChild.firstChild.firstChild.mark = 8;",
        "console.log(document.getElementById('one').mark,
                     document.getElementById('two').firstChild.firstChild.mark,
                     root.firstChild.firstChild.mark,
                     root.querySelector('span').firstChild.mark);",
        &["42 text 7 8"],
    );
}

#[test]
fn expandos_survive_on_a_removed_subtree_reachable_from_its_root() {
    check(
        LIST,
        "var list = document.getElementById('list');
         list.firstChild.firstChild.mark = 'b';
         list.lastChild.mark = 'two';
         var keep = list;
         list.remove();
         list = null;",
        "console.log(keep.firstChild.firstChild.mark, keep.lastChild.mark, keep.parentNode);
         document.body.appendChild(keep);
         console.log(document.getElementById('two').mark);",
        &["b two null", "two"],
    );
}

#[test]
fn range_endpoints_keep_removed_nodes() {
    check(
        LIST,
        "var list = document.getElementById('list');
         var range = document.createRange();
         (function () {
           var one = list.firstChild;
           list.innerHTML = '';
           range.setStart(one.firstChild.firstChild, 2);
           range.setEnd(one.lastChild.firstChild, 3);
         })();",
        "console.log(range.startContainer.data, range.startOffset,
                     range.endContainer.data, range.endOffset, range.toString(),
                     range.commonAncestorContainer.id,
                     range.startContainer.parentNode.parentNode.parentNode);",
        &["first 2 item 3 rst ite one null"],
    );
}

#[test]
fn an_old_range_moved_into_a_removed_subtree_keeps_it() {
    // The Range object is old when its boundaries change: nothing reports
    // the change to the collector but the range itself.
    let setup = "var list = document.getElementById('list');
         var range = document.createRange();
         range.selectNode(list);";
    let mut p = page();
    p.set_dom_gc_verify(true);
    p.load(LIST, 0.0);
    p.eval(setup).unwrap();
    p.collect_garbage();
    p.collect_dom_garbage();
    p.eval(
        "(function () {
           var two = list.lastChild;
           list.innerHTML = '';
           range.selectNodeContents(two.firstChild);
         })();",
    )
    .unwrap();
    for _ in 0..3 {
        p.collect_dom_garbage();
        p.eval("list.innerHTML = '<li>a</li><li>b</li><li>c</li>'; list.innerHTML = '';")
            .unwrap();
    }
    p.eval(
        "console.log(range.startContainer.nodeName, range.toString(),
                     range.startContainer.parentNode.id);",
    )
    .unwrap();
    assert_eq!(log(&mut p), ["B second two"]);
}

#[test]
fn node_iterators_keep_their_root_and_reference_node() {
    check(
        LIST,
        "var list = document.getElementById('list');
         var it;
         (function () {
           var one = list.firstChild;
           list.innerHTML = '';
           it = document.createNodeIterator(one, NodeFilter.SHOW_ELEMENT);
           it.nextNode(); it.nextNode();
         })();",
        "console.log(it.root.id, it.referenceNode.nodeName, it.nextNode().nodeName,
                     it.nextNode(), it.previousNode().firstChild.data);",
        &["one B I null item"],
    );
}

#[test]
fn tree_walkers_keep_their_current_node() {
    check(
        LIST,
        "var list = document.getElementById('list');
         var w;
         (function () {
           var one = list.firstChild;
           list.innerHTML = '';
           w = document.createTreeWalker(one, NodeFilter.SHOW_TEXT);
           w.nextNode();
         })();",
        "console.log(w.root.id, w.currentNode.data, w.nextNode().data, w.nextNode().data,
                     w.currentNode.parentNode.parentNode.id);",
        &["one first   item one"],
    );
}

#[test]
fn mutation_records_keep_removed_nodes() {
    check(
        LIST,
        "var list = document.getElementById('list');
         var records = [];
         var mo = new MutationObserver(function (r) { records = records.concat(r); });
         mo.observe(list, { childList: true, subtree: true });
         list.innerHTML = '<li id=three>third</li>';",
        "var r = records[0];
         console.log(records.length, r.type, r.target.id, r.removedNodes.length,
                     r.removedNodes[0].id, r.removedNodes[0].textContent,
                     r.removedNodes[1].firstChild.firstChild.data,
                     r.removedNodes[0].parentNode, r.addedNodes[0].id,
                     r.addedNodes[0].parentNode.id);",
        &["1 childList list 2 one first item second null three list"],
    );
}

#[test]
fn undelivered_mutation_records_keep_removed_nodes() {
    check(
        LIST,
        "var list = document.getElementById('list');
         var mo = new MutationObserver(function () {});
         mo.observe(list, { childList: true });
         var taken;
         (function () {
           list.removeChild(list.firstChild);
           taken = mo.takeRecords();
         })();",
        "console.log(taken.length, taken[0].removedNodes[0].id,
                     taken[0].removedNodes[0].lastChild.textContent,
                     taken[0].nextSibling.id, taken[0].previousSibling);",
        &["1 one item two null"],
    );
}

#[test]
fn listener_closures_keep_captured_nodes() {
    check(
        LIST,
        "var list = document.getElementById('list');
         (function () {
           var one = list.firstChild, inner = list.lastChild.firstChild;
           document.addEventListener('ping', function () {
             console.log(one.id, one.textContent, inner.textContent,
                         inner.parentNode.id, inner.parentNode.parentNode);
           });
           list.innerHTML = '';
         })();",
        "document.dispatchEvent(new Event('ping'));",
        &["one first item second two null"],
    );
}

#[test]
fn listeners_of_removed_nodes_fire_after_reinsertion() {
    check(
        LIST,
        "var list = document.getElementById('list');
         var keep = list.firstChild;
         keep.firstChild.addEventListener('ping', function (e) {
           console.log('b', e.target.nodeName, e.currentTarget.textContent);
         });
         keep.addEventListener('ping', function (e) {
           console.log('li', e.target.nodeName, this.id);
         });
         list.innerHTML = '';",
        "keep.firstChild.dispatchEvent(new Event('ping', { bubbles: true }));
         list.appendChild(keep);
         list.addEventListener('ping', function (e) { console.log('ul', e.target.nodeName); });
         document.getElementById('one').firstChild
           .dispatchEvent(new Event('ping', { bubbles: true }));",
        &["b B first", "li B one", "b B first", "li B one", "ul B"],
    );
}

#[test]
fn a_removed_node_can_be_inserted_again() {
    check(
        LIST,
        "var list = document.getElementById('list');
         var one = list.removeChild(list.firstChild);
         var frag = document.createDocumentFragment();
         frag.appendChild(list.firstChild);",
        "list.appendChild(one);
         list.appendChild(frag);
         console.log(list.innerHTML, frag.childNodes.length,
                     document.getElementById('one') === one, one.isConnected);",
        &[
            "<li id=\"one\"><b>first</b> <i>item</i></li><li id=\"two\"><b>second</b></li> 0 true true",
        ],
    );
}

#[test]
fn a_referenced_descendant_keeps_the_removed_tree_around_it() {
    check(
        "<div id=box><section id=s><p id=p1>a</p><p id=p2><em id=deep>x</em>y</p><p id=p3>c</p></section><aside id=side>z</aside></div>",
        "var deep = document.getElementById('deep');
         document.getElementById('box').remove();",
        "var chain = [];
         for (var n = deep; n; n = n.parentNode) chain.push(n.id || n.nodeName);
         var p2 = deep.parentNode;
         console.log(chain.join('>'), p2.previousSibling.textContent,
                     p2.nextSibling.id, deep.nextSibling.data,
                     p2.parentNode.nextSibling.textContent,
                     p2.parentNode.parentNode.querySelectorAll('p').length,
                     deep.getRootNode().id, document.getElementById('deep'));",
        &["deep>p2>s>box a p3 y z 3 box null"],
    );
}

#[test]
fn nodes_adopted_into_another_document_stay_with_it() {
    check(
        LIST,
        "var list = document.getElementById('list');
         var other = document.implementation.createHTMLDocument('other');
         other.body.appendChild(list.firstChild);
         var moved = other.adoptNode(list.firstChild);
         // Only `moved` keeps the second document below.
         var second = document.implementation.createHTMLDocument('second');
         var lone = second.createElement('q');
         second.body.appendChild(lone);
         second = null;",
        "console.log(other.body.firstChild.id, other.body.firstChild.textContent,
                     other.body.firstChild.ownerDocument === other,
                     moved.id, moved.ownerDocument === other, moved.parentNode,
                     lone.ownerDocument.title, lone.parentNode.nodeName,
                     lone.ownerDocument.body.firstChild === lone,
                     list.childNodes.length);",
        &["one first item true two true null second BODY true 0"],
    );
}

#[test]
fn shadow_trees_live_and_die_with_their_hosts() {
    check(
        "<div id=host><span id=light>light</span></div>",
        "var inner, host2;
         (function () {
           var host = document.getElementById('host');
           var root = host.attachShadow({ mode: 'open' });
           root.innerHTML = '<p id=in><slot></slot></p>';
           inner = root.firstChild.firstChild;
           host.remove();
           host2 = document.createElement('div');
           host2.attachShadow({ mode: 'open' }).innerHTML = '<b>shadow</b>';
           host2.shadowRoot.firstChild.mark = 5;
         })();",
        "var root = inner.getRootNode();
         console.log(inner.nodeName, root.nodeType, root.host.id,
                     root.host.firstChild.textContent,
                     inner.assignedNodes().length, inner.assignedNodes()[0].id,
                     root.host.parentNode, root.host.shadowRoot === root,
                     host2.shadowRoot.firstChild.textContent,
                     host2.shadowRoot.firstChild.mark, host2.shadowRoot.host === host2);",
        &["SLOT 11 host light 1 light null true shadow 5 true"],
    );
}

#[test]
fn template_contents_live_with_their_template() {
    check(
        "<template id=t><p id=tp>in <b>template</b></p></template><template id=u><i>u</i></template>",
        "var inside, tpl;
         (function () {
           var t = document.getElementById('t');
           inside = t.content.firstChild.lastChild;
           t.remove();
           tpl = document.getElementById('u');
           tpl.remove();
         })();",
        "var frag = inside.parentNode.parentNode;
         console.log(inside.textContent, inside.parentNode.id, frag.nodeType,
                     frag.childNodes.length, inside.ownerDocument === document,
                     inside.ownerDocument.defaultView,
                     tpl.content.firstChild.textContent, tpl.content.childNodes.length,
                     document.importNode(tpl.content, true).firstChild.nodeName);",
        &["template tp 11 1 false null u 1 I"],
    );
}

#[test]
fn form_controls_keep_their_form_owner() {
    check(
        "<form id=f><input name=a value=1><fieldset><select name=s><option>o</option></select></fieldset></form><input id=out form=f name=x>",
        "var input, option;
         (function () {
           var f = document.getElementById('f');
           input = f.elements[0];
           option = f.querySelector('option');
           f.remove();
         })();",
        "console.log(input.form.id, input.form.elements.length, input.value,
                     option.form.id, option.parentNode.name,
                     input.form.elements.s === option.parentNode,
                     document.getElementById('out').form,
                     new FormData(input.form).get('a'));",
        &["f 3 1 f s true null 1"],
    );
}

#[test]
fn custom_elements_keep_state_and_reactions() {
    check(
        "<div id=box></div>",
        "var seen = [];
         var created = 0;
         class XItem extends HTMLElement {
           static get observedAttributes() { return ['v']; }
           constructor() { super(); this.serial = ++created; }
           connectedCallback() { seen.push('+' + this.serial); }
           disconnectedCallback() { seen.push('-' + this.serial); }
           attributeChangedCallback(n, o, v) { seen.push(n + this.serial + '=' + v); }
         }
         var box = document.getElementById('box');
         // Created before the definition: upgraded by `define`.
         box.innerHTML = '<x-item id=a></x-item><x-item id=b></x-item>';
         var pending = document.createElement('x-item');
         customElements.define('x-item', XItem);
         var kept = box.lastChild;
         box.removeChild(kept);
         box.appendChild(document.createElement('x-item'));",
        "console.log(seen.join(' '));
         seen = [];
         console.log(document.getElementById('a').serial, kept.serial,
                     box.lastChild.serial, pending instanceof XItem, pending.serial);
         box.appendChild(pending);
         kept.setAttribute('v', 'k');
         box.appendChild(kept);
         box.innerHTML = '';
         console.log(seen.join(' '), pending.serial, kept.getAttribute('v'));",
        &[
            "+1 +2 -2 +3",
            "1 2 3 false undefined",
            "+4 v2=k +2 -1 -3 -4 -2 4 k",
        ],
    );
}

#[test]
fn removed_iframes_keep_their_documents_while_referenced() {
    check(
        "<iframe id=f></iframe><iframe id=g></iframe>",
        "var inner, gdoc;
         (function () {
           var f = document.getElementById('f');
           f.contentDocument.body.innerHTML = '<p id=ip>framed <b>text</b></p>';
           inner = f.contentDocument.getElementById('ip').lastChild;
           f.remove();
           var g = document.getElementById('g');
           gdoc = g.contentDocument;
           gdoc.body.innerHTML = '<i>g</i>';
           g.remove();
         })();",
        "console.log(inner.textContent, inner.parentNode.id,
                     inner.ownerDocument.body.firstChild.id,
                     inner.ownerDocument === document,
                     inner.ownerDocument.body.childNodes.length,
                     gdoc.body.firstChild.textContent, gdoc.documentElement.nodeName,
                     document.getElementsByTagName('iframe').length);",
        &["text ip ip false 1 g HTML 0"],
    );
}

#[test]
fn attributes_and_their_owner_elements_keep_each_other() {
    check(
        LIST,
        "var attr, owner;
         (function () {
           var list = document.getElementById('list');
           attr = list.firstChild.getAttributeNode('id');
           owner = list.lastChild;
           owner.setAttribute('data-k', 'v');
           owner.getAttributeNode('data-k').mark = 9;
           list.innerHTML = '';
         })();",
        "console.log(attr.value, attr.ownerElement.id, attr.ownerElement.textContent,
                     owner.getAttributeNode('data-k').mark, owner.dataset.k,
                     owner.attributes.length);",
        &["one one first item 9 v 2"],
    );
}

#[test]
fn live_collections_and_static_lists_keep_their_nodes() {
    check(
        LIST,
        "var kids, items, found, tokens;
         (function () {
           var list = document.getElementById('list');
           kids = list.firstChild.childNodes;
           items = list.getElementsByTagName('b');
           found = list.querySelectorAll('li');
           tokens = list.lastChild.classList;
           tokens.add('x');
           list.remove();
         })();",
        "console.log(kids.length, kids[0].textContent, kids[0].parentNode.id,
                     items.length, items[1].textContent, found.length, found[1].id,
                     found[0].parentNode.id, String(tokens), found[1].className);",
        &["3 first one 2 second 2 two list x x"],
    );
}

#[test]
fn timers_and_promises_keep_captured_nodes() {
    check(
        LIST,
        "var list = document.getElementById('list');
         var resolve;
         (function () {
           var one = list.firstChild;
           new Promise(function (r) { resolve = r; }).then(function () {
             console.log('promise', one.id, one.textContent);
           });
           window.later = function () { console.log('call', one.lastChild.textContent); };
           list.innerHTML = '';
         })();",
        "later(); resolve();",
        &["call item", "promise one first item"],
    );
}

#[test]
fn weak_references_to_wrappers_follow_the_node() {
    // A wrapper lives as long as its node is reachable, even when nothing
    // in the script refers to the wrapper itself.
    check(
        LIST,
        "var wm = new WeakMap(), ref;
         (function () {
           var one = document.getElementById('one');
           wm.set(one, 'data');
           ref = new WeakRef(one.firstChild);
         })();",
        "console.log(wm.get(document.getElementById('one')),
                     ref.deref() === document.getElementById('one').firstChild);",
        &["data true"],
    );
}

#[test]
fn weak_references_to_removed_nodes_are_cleared() {
    // A removed node that only weak references reach dies with its wrapper
    // (in DOM collections and full ones alike): the WeakRef is emptied and
    // the FinalizationRegistry's cleanup runs as a task. A node still in
    // the document keeps its wrapper, and so the WeakRef's target.
    for full in [false, true] {
        let mut p = page();
        p.load(LIST, 0.0);
        p.collect_garbage();
        p.eval(
            "var gone, kept, fr = new FinalizationRegistry(function (h) {
               console.log('finalized', h);
             });
             (function () {
               var two = document.getElementById('two');
               gone = new WeakRef(two);
               kept = new WeakRef(document.getElementById('one'));
               fr.register(two, 'two');
               fr.register(document.getElementById('one'), 'one');
               two.remove();
             })();",
        )
        .unwrap();
        let before = live(&p);
        if full {
            p.collect_garbage();
        } else {
            p.collect_dom_garbage();
        }
        assert!(
            live(&p) < before,
            "the removed node is freed (full: {full})"
        );
        p.run_until_idle();
        p.eval(
            "console.log(String(gone.deref()), kept.deref() === document.getElementById('one'));",
        )
        .unwrap();
        assert_eq!(
            log(&mut p),
            ["finalized two", "undefined true"],
            "full: {full}"
        );
    }
}

/// The host side of images and file choosers: images load until the test
/// says they are done, the page has user activation, and chooser requests
/// are recorded for the test to answer.
#[derive(Debug, Default)]
struct LoadingHost {
    loaded: std::cell::RefCell<Vec<rustomium_dom::NodeId>>,
    choosers: std::cell::RefCell<Vec<u64>>,
}

impl rustomium_script::ViewHost for LoadingHost {
    fn image_loading(&self, node: rustomium_dom::NodeId) -> bool {
        self.loaded
            .try_borrow()
            .map_or(true, |l| !l.contains(&node))
    }
    fn consume_user_activation(&self) -> bool {
        true
    }
    fn browser_request(
        &self,
        id: u64,
        request: rustomium_bindings::browser::BrowserRequest,
    ) -> bool {
        assert!(matches!(
            request,
            rustomium_bindings::browser::BrowserRequest::ChooseFiles { .. }
        ));
        self.choosers.borrow_mut().push(id);
        true
    }
}

fn page_with_host(host: &std::rc::Rc<LoadingHost>) -> Page {
    let view: std::rc::Rc<dyn rustomium_script::ViewHost> = host.clone();
    let mut p = Page::new(PageOptions {
        url: "http://test/page.html".into(),
        view: Some(view),
        ..PageOptions::default()
    });
    p.set_step_limit(Some(200_000_000));
    p.set_dom_gc_verify(false);
    p
}

/// Runs `script` with the collector in stress mode: a collection at every
/// safepoint, every fourth one full. Collections inside a script are not
/// quiescent: they free no node, but drop the wrappers nothing reaches.
fn eval_stressed(p: &mut Page, script: &str) {
    p.with_vm(|vm| vm.set_gc_stress(true));
    let r = p.eval(script);
    p.with_vm(|vm| vm.set_gc_stress(false));
    r.unwrap();
}

#[test]
fn elements_awaiting_host_events_keep_their_listeners() {
    // `new Image()` with a listener and a source: the host finds it in the
    // arena between tasks and fires `load` later. A file input made for one
    // `click()`: the host fires `change` when the chooser answers. Until
    // then nothing in the script refers to the elements, and the engine's
    // collections run in between: minor ones, and full ones (which used to
    // depend on how much else the heap held), all inside a script.
    let host = std::rc::Rc::new(LoadingHost::default());
    let mut p = page_with_host(&host);
    p.load("<p>images</p>", 0.0);
    p.eval(
        "(function () {
           for (var i = 0; i < 3; i++) {
             var image = new Image();
             image.serial = i;
             image.addEventListener('load', function () {
               console.log('loaded', this.serial, this.getAttribute('src'));
               if (typeof churn === 'function') churn();
             }, { once: true });
             image.src = 'squares_' + i + '.jpg';
           }
           var input = document.createElement('input');
           input.type = 'file';
           input.onchange = function () { console.log('changed', this.type); };
           input.click();
         })();",
    )
    .unwrap();
    let full = p.gc_counts().full;
    eval_stressed(
        &mut p,
        "var junk;
         for (var k = 0; k < 40; k++) junk = { k: k, list: [k] };",
    );
    assert!(
        p.gc_counts().full > full + 2,
        "full collections inside the script"
    );
    p.collect_dom_garbage();
    p.collect_garbage();
    let images: Vec<_> = p.with_dom(|d, _| {
        d.all_nodes()
            .filter(|&n| d.is_html_element(n, "img"))
            .collect()
    });
    assert_eq!(images.len(), 3);
    // As the renderer does: one resource answers all three, the host stops
    // reporting them as loading, then fires their events; the listener of
    // the first one collects (stress again) while the others wait.
    host.loaded.borrow_mut().extend(images.iter().copied());
    p.eval(
        "function churn() {
           for (var k = 0; k < 40; k++) junk = { k: k, list: [k] };
         }",
    )
    .unwrap();
    p.with_vm(|vm| vm.set_gc_stress(true));
    let events: Vec<_> = images.iter().map(|&n| (n, "load")).collect();
    p.dispatch_simple_events(&events, false);
    p.with_vm(|vm| vm.set_gc_stress(false));
    let chooser = host.choosers.borrow().clone();
    assert_eq!(chooser.len(), 1, "one chooser request");
    p.deliver_browser_reply(
        chooser[0],
        rustomium_bindings::browser::BrowserReply::Files(vec![
            rustomium_dom::forms::SelectedFile {
                name: "a.txt".into(),
                mime: "text/plain".into(),
                last_modified_ms: 0,
                relative_path: String::new(),
                data: std::sync::Arc::from(&b"a"[..]),
            },
        ]),
    );
    assert_eq!(
        log(&mut p),
        [
            "loaded 0 squares_0.jpg",
            "loaded 1 squares_1.jpg",
            "loaded 2 squares_2.jpg",
            "changed file"
        ]
    );
    // Unreferenced: garbage like any other node (their wrappers are old by
    // now, so for a full collection).
    let before = live(&p);
    p.collect_garbage();
    assert_eq!(live(&p), before - 4);
}

#[test]
fn dropped_images_with_only_handlers_get_their_load_events() {
    // As WPT's drawimage_crossorigin: `new Image()`, its source, then only
    // `onload` / `onerror` handlers (no listener), and nothing else refers
    // to it. Minor and full collections run before the load (in a script
    // and at quiescent points), then the host records every image as
    // loaded before it fires their events, and the handler of the first
    // one collects (full collections included) while the others wait.
    let host = std::rc::Rc::new(LoadingHost::default());
    let mut p = page_with_host(&host);
    p.load("<p>images</p>", 0.0);
    p.eval(
        "var junk;
         function churn() {
           for (var k = 0; k < 40; k++) junk = { k: k, list: [k] };
         }
         for (var i = 0; i < 4; i++) (function (i) {
           var image = new Image();
           image.src = 'green_' + i + '.png';
           image.onload = function () { console.log('loaded', i); churn(); };
           image.onerror = function () { console.log('error', i); };
         })(i);",
    )
    .unwrap();
    let full = p.gc_counts().full;
    eval_stressed(&mut p, "churn();");
    assert!(
        p.gc_counts().full > full,
        "full collections inside the script"
    );
    p.collect_dom_garbage();
    p.collect_garbage();
    p.collect_dom_garbage();
    let images: Vec<_> = p.with_dom(|d, _| {
        d.all_nodes()
            .filter(|&n| d.is_html_element(n, "img"))
            .collect()
    });
    assert_eq!(images.len(), 4);
    host.loaded.borrow_mut().extend(images.iter().copied());
    p.with_vm(|vm| vm.set_gc_stress(true));
    let events: Vec<_> = images.iter().map(|&n| (n, "load")).collect();
    p.dispatch_simple_events(&events, false);
    p.with_vm(|vm| vm.set_gc_stress(false));
    let mut lines = log(&mut p);
    lines.sort();
    assert_eq!(lines, ["loaded 0", "loaded 1", "loaded 2", "loaded 3"]);
    // Loaded and unreferenced: reclaimed (not immortal).
    let before = live(&p);
    p.collect_garbage();
    assert_eq!(live(&p), before - 4);
}

#[test]
fn focus_and_selection_survive_collections() {
    check(
        "<input id=in value=abc><p id=p>select me</p>",
        "document.getElementById('in').focus();
         var sel = getSelection();
         sel.selectAllChildren(document.getElementById('p'));",
        "console.log(document.activeElement.id, String(getSelection()),
                     getSelection().anchorNode.id, sel.rangeCount);",
        &["in select me p 1"],
    );
}
