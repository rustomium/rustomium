//! Ranges (live updates), the Selection API, editing commands
//! (`execCommand`, `contentEditable`, undo), and the popover / dialog
//! state machines through the script-facing API.

use oxide_js::Runtime;
use rustomium_dom::{Dom, ParseOptions, parse_document};

fn run(html: &str, js: &str) -> Vec<String> {
    let mut rt = Runtime::new_bare();
    let mut dom = Dom::new();
    let doc = parse_document(&mut dom, html, ParseOptions::default());
    let env = rustomium_bindings::install(rt.vm_mut(), dom, "https://example.test/");
    rustomium_bindings::set_document(rt.vm_mut(), &env, doc);
    rt.set_step_limit(Some(50_000_000));
    let src = format!("const log = (...a) => console.log(a.join(' '));\n{js}");
    if let Err(e) = rt.eval_script(&src, "test.js") {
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

#[test]
fn range_basics_and_live_updates() {
    let out = run(
        "<!doctype html><body><p id=p>Hello <b>big</b> world</p>",
        "const p = document.getElementById('p');
         const t = p.firstChild;
         const r = document.createRange();
         r.setStart(t, 2); r.setEnd(p.lastChild, 3);
         log(r.toString(), r.collapsed, r.commonAncestorContainer === p);
         // Live update: inserting text before the start shifts offsets.
         t.insertData(0, 'XX');
         log(r.startOffset, r.toString());
         // Removing the <b> keeps the range valid.
         p.removeChild(p.querySelector('b'));
         log(r.toString());
         // splitText moves the end into the new node.
         const r2 = document.createRange();
         r2.setStart(t, 5); r2.setEnd(t, 7);
         const n = t.splitText(4);
         log(r2.startContainer === n, r2.startOffset, r2.endOffset);
         // compareBoundaryPoints, comparePoint, intersectsNode.
         const a = document.createRange(); a.selectNodeContents(p);
         log(a.compareBoundaryPoints(Range.START_TO_START, r), a.comparePoint(t, 0), a.intersectsNode(t));
         // extract / clone / insertNode / surroundContents.
         const q = document.createElement('div');
         q.innerHTML = 'ab<i>cd</i>ef';
         document.body.append(q);
         const e = document.createRange();
         e.setStart(q.firstChild, 1); e.setEnd(q.lastChild, 1);
         log(e.cloneContents().textContent, q.innerHTML);
         const f = e.extractContents();
         log(f.childNodes.length, q.innerHTML, e.collapsed);
         const s = document.createElement('span');
         e.insertNode(s);
         log(q.innerHTML);
         const g = document.createRange(); g.selectNodeContents(q.firstChild);
         g.surroundContents(document.createElement('u'));
         log(q.innerHTML);
         try { r.setStart(document.doctype, 0); } catch (err) { log(err.name); }
         try { r.setStart(t, 99); } catch (err) { log(err.name); }
         const st = new StaticRange({startContainer: t, startOffset: 0, endContainer: t, endOffset: 1});
         log(st instanceof AbstractRange, st.collapsed, st.endOffset);",
    );
    assert_eq!(
        out,
        [
            "llo big wo false true",
            "4 llo big wo",
            "llo  wo",
            "true 1 3",
            "-1 0 true",
            "bcde ab<i>cd</i>ef",
            "3 af true",
            "a<span></span>f",
            "<u>a</u><span></span>f",
            "InvalidNodeTypeError",
            "IndexSizeError",
            "true false 1",
        ]
    );
}

#[test]
fn selection_api() {
    let out = run(
        "<!doctype html><body><p id=p>one two three</p><p id=q>four</p>",
        "const s = getSelection();
         const t = document.getElementById('p').firstChild;
         log(s === document.getSelection(), s.rangeCount, s.type, s.direction);
         const r = document.createRange(); r.setStart(t, 0); r.setEnd(t, 3);
         s.addRange(r);
         log(s.rangeCount, s.getRangeAt(0) === r, s.toString(), s.type);
         s.collapse(t, 4);
         log(s.isCollapsed, s.anchorOffset, s.type);
         s.extend(t, 7);
         log(s.toString(), s.direction, s.focusOffset);
         s.setBaseAndExtent(t, 7, t, 4);
         log(s.toString(), s.direction, s.anchorOffset, s.focusOffset);
         s.selectAllChildren(document.getElementById('q'));
         log(s.toString(), s.containsNode(document.getElementById('q').firstChild));
         s.collapse(t, 0); s.modify('extend', 'forward', 'word');
         log(JSON.stringify(s.toString()));
         s.removeAllRanges();
         log(s.rangeCount, s.anchorNode);
         try { s.collapse(t, 99); } catch (e) { log(e.name); }
         try { s.getRangeAt(0); } catch (e) { log(e.name); }
         let fired = 0;
         document.addEventListener('selectionchange', () => fired++);
         s.collapse(t, 1);
         log(document.implementation.createHTMLDocument('').getSelection());",
    );
    assert_eq!(
        out,
        [
            "true 0 None none",
            "1 true one Range",
            "true 4 Caret",
            "two forward 7",
            "two backward 7 4",
            "four true",
            "\"one\"",
            "0 ",
            "IndexSizeError",
            "IndexSizeError",
            "",
        ]
    );
}

#[test]
fn content_editable_and_exec_command() {
    let out = run(
        "<!doctype html><body><div id=e contenteditable>ab</div><p id=n>x</p>",
        "const e = document.getElementById('e');
         log(e.isContentEditable, e.contentEditable, document.getElementById('n').isContentEditable);
         const s = getSelection();
         s.collapse(e.firstChild, 2);
         let inputs = [];
         e.addEventListener('input', (ev) => inputs.push(ev.inputType));
         log(document.execCommand('insertText', false, 'cd'), e.innerHTML);
         document.execCommand('insertParagraph');
         document.execCommand('insertText', false, 'ef');
         log(e.innerHTML);
         document.execCommand('delete'); document.execCommand('delete');
         log(e.innerHTML);
         document.execCommand('delete');
         log(e.innerHTML);
         document.execCommand('insertLineBreak');
         log(e.innerHTML, document.queryCommandEnabled('undo'), document.queryCommandEnabled('redo'));
         document.execCommand('undo');
         log(e.innerHTML, document.queryCommandEnabled('redo'));
         document.execCommand('redo');
         log(e.innerHTML);
         log(document.execCommand('defaultParagraphSeparator', false, 'p'),
             document.queryCommandValue('defaultParagraphSeparator'),
             document.execCommand('nope'), document.queryCommandEnabled('bold'));
         log(inputs.join(','));
         log(document.queryCommandSupported('bold'), document.queryCommandSupported('nope'));
         e.contentEditable = 'false';
         log(e.isContentEditable, e.getAttribute('contenteditable'));
         try { e.contentEditable = 'bogus'; } catch (err) { log(err.name); }
         document.designMode = 'on';
         log(document.designMode, document.getElementById('n').isContentEditable);",
    );
    assert_eq!(
        out,
        [
            "true true false",
            "true abcd",
            // The Editing APIs draft wraps both halves of a split line of
            // the editing host (Chrome leaves the first one unwrapped).
            "<div>abcd</div><div>ef</div>",
            "<div>abcd</div><div><br></div>",
            "<div>abcd</div>",
            "<div>abcd<br><br></div> true false",
            "<div>abcd</div> true",
            "<div>abcd<br><br></div>",
            "true p false true",
            "insertText,insertParagraph,insertText,deleteContentBackward,deleteContentBackward,deleteContentBackward,insertLineBreak,historyUndo,historyRedo",
            "true false",
            "false false",
            "SyntaxError",
            "on true",
        ]
    );
}

#[test]
fn popover_state_machine() {
    let out = run(
        "<!doctype html><body><div id=a popover>A<div id=b popover>B</div></div><div id=m popover=manual>M</div>
         <button id=btn popovertarget=m>t</button>",
        "const a = document.getElementById('a'), b = document.getElementById('b'), m = document.getElementById('m');
         const ev = [];
         for (const el of [a, b, m]) {
           el.addEventListener('beforetoggle', (e) => ev.push(el.id + ':' + e.oldState + '>' + e.newState));
         }
         log(a.popover, m.popover, document.createElement('div').popover);
         a.showPopover();
         log(a.matches(':popover-open'), b.matches(':popover-open'));
         b.showPopover();
         log(a.matches(':popover-open'), b.matches(':popover-open'));
         m.showPopover();
         a.hidePopover();
         log(a.matches(':popover-open'), b.matches(':popover-open'), m.matches(':popover-open'));
         log(a.togglePopover(), a.togglePopover(false));
         try { document.createElement('div').showPopover(); } catch (e) { log(e.name); }
         const btn = document.getElementById('btn');
         log(btn.popoverTargetElement === m, btn.popoverTargetAction);
         btn.click();
         log(m.matches(':popover-open'));
         btn.popoverTargetElement = a;
         log(btn.getAttribute('popovertarget'), btn.popoverTargetElement === a);
         log(ev.join(' '));",
    );
    assert_eq!(
        out,
        [
            "auto manual ",
            "true false",
            "true true",
            "false false true",
            "true false",
            "NotSupportedError",
            "true toggle",
            "false",
            " true",
            "a:closed>open b:closed>open m:closed>open b:open>closed a:open>closed a:closed>open a:open>closed m:open>closed",
        ]
    );
}

#[test]
fn dialog_state_machine() {
    let out = run(
        "<!doctype html><body><dialog id=d><form method=dialog><button id=ok value=yes>OK</button></form></dialog><p id=x>x</p>",
        "const d = document.getElementById('d');
         const ev = [];
         d.addEventListener('close', () => { ev.push('close:' + d.returnValue); });
         d.addEventListener('cancel', () => ev.push('cancel'));
         d.showModal();
         log(d.open, d.matches(':modal'), d.matches(':open'));
         try { d.show(); } catch (e) { log(e.name); }
         d.close('done');
         log(d.open, d.returnValue, d.matches(':modal'));
         d.show();
         log(d.open, d.matches(':modal'));
         d.close();
         d.showModal();
         document.getElementById('ok').click();
         log(d.open, d.returnValue);
         d.showModal();
         d.requestClose('r');
         log(d.open, ev.join(' '));",
    );
    assert_eq!(
        out,
        [
            "true true true",
            "InvalidStateError",
            "false done false",
            "true false",
            "false yes",
            "false cancel",
        ]
    );
}

#[test]
fn tree_walker_and_node_iterator() {
    let out = run(
        "<!doctype html><body><div id=r><p>a<b>b</b></p><!--c--><i>d</i></div>",
        "const r = document.getElementById('r');
         const w = document.createTreeWalker(r, NodeFilter.SHOW_ELEMENT);
         const names = [];
         while (w.nextNode()) names.push(w.currentNode.nodeName);
         log(names.join(','));
         while (w.previousNode()) names.push(w.currentNode.nodeName);
         log(names.join(','));
         const t = document.createTreeWalker(r, NodeFilter.SHOW_TEXT,
           (n) => n.data === 'b' ? NodeFilter.FILTER_SKIP : NodeFilter.FILTER_ACCEPT);
         const texts = [];
         while (t.nextNode()) texts.push(t.currentNode.data);
         log(texts.join(','), t.firstChild(), w.root === r);
         const it = document.createNodeIterator(r, NodeFilter.SHOW_COMMENT | NodeFilter.SHOW_TEXT);
         const seen = [];
         let n;
         while ((n = it.nextNode())) seen.push(n.nodeValue);
         log(seen.join(','), it.previousNode().nodeValue, it.pointerBeforeReferenceNode);
         const h = document.createElement('div');
         h.hidden = 'until-found';
         log(h.getAttribute('hidden'), h.hidden);
         h.hidden = false;
         log(h.hasAttribute('hidden'));",
    );
    assert_eq!(
        out,
        [
            "P,B,I",
            "P,B,I,B,P,DIV",
            "a,d  true",
            "a,b,c,d d true",
            "until-found until-found",
            "false",
        ]
    );
}
