//! DOM-backed tests: values and sanitization, checkedness and radio
//! groups, selects, validation, form owners, entry lists and submission
//! planning.

use rustomium_dom::forms::TextSelection;
use rustomium_dom::{Dom, NodeId, ParseOptions, parse_document};
use rustomium_forms::submit::{self, Entry, Method};
use rustomium_forms::{Editor, activation, owner, validity, value};
use rustomium_url::Url;

fn parse(html: &str) -> (Dom, NodeId) {
    let mut dom = Dom::new();
    let doc = parse_document(&mut dom, html, ParseOptions::default());
    (dom, doc)
}

fn by_id(dom: &Dom, doc: NodeId, id: &str) -> NodeId {
    dom.descendants(doc)
        .find(|&n| dom.element(n).is_some() && dom.get_attribute(n, "id") == Some(id))
        .unwrap_or_else(|| panic!("no #{id}"))
}

fn entries(list: &[Entry]) -> Vec<(String, String)> {
    list.iter()
        .map(|e| (e.name.clone(), e.value.clone()))
        .collect()
}

#[test]
fn value_follows_attribute_until_dirty() {
    let (mut dom, doc) =
        parse("<input id=t value='a\nb'><textarea id=ta>\nhello\r\nworld</textarea>");
    let t = by_id(&dom, doc, "t");
    assert_eq!(value::value(&dom, t), "ab");
    dom.set_attribute(t, "value", "x");
    assert_eq!(value::value(&dom, t), "x");
    assert!(value::set_value(&mut dom, t, "typed"));
    dom.set_attribute(t, "value", "y");
    assert_eq!(value::value(&dom, t), "typed");
    value::reset_control(&mut dom, t);
    assert_eq!(value::value(&dom, t), "y");

    let ta = by_id(&dom, doc, "ta");
    // The parser drops the first newline and normalizes CRLF.
    assert_eq!(value::value(&dom, ta), "hello\nworld");
    assert_eq!(value::default_value(&dom, ta), "hello\nworld");
}

#[test]
fn typed_values_are_sanitized() {
    let (mut dom, doc) = parse(
        "<input id=n type=number value=12px><input id=r type=range min=0 max=10 step=2 value=5>\
         <input id=c type=color><input id=e type=email value=' a@b.c '>",
    );
    let n = by_id(&dom, doc, "n");
    assert_eq!(value::value(&dom, n), "");
    let r = by_id(&dom, doc, "r");
    assert_eq!(value::value(&dom, r), "6");
    assert_eq!(value::value(&dom, by_id(&dom, doc, "c")), "#000000");
    assert_eq!(value::value(&dom, by_id(&dom, doc, "e")), "a@b.c");
    // What the user types into a number field reads as "" until valid,
    // and is reported as bad input.
    value::set_user_value(&mut dom, n, "1e".into(), TextSelection::caret(2));
    assert_eq!(value::value(&dom, n), "");
    assert!(validity::validity(&dom, n).bad_input);
    value::set_user_value(&mut dom, n, "1e3".into(), TextSelection::caret(3));
    assert_eq!(value::value(&dom, n), "1e3");
}

#[test]
fn radio_groups_and_checkboxes() {
    let (mut dom, doc) = parse(
        "<form><input type=radio name=g id=a checked><input type=radio name=g id=b checked>\
         <input type=radio name=g id=c><input type=checkbox id=x></form>\
         <input type=radio name=g id=outside checked>",
    );
    let [a, b, c, x, outside] = ["a", "b", "c", "x", "outside"].map(|i| by_id(&dom, doc, i));
    // The later checked radio wins; a radio outside the form is a
    // different group.
    assert!(!value::checked(&dom, a));
    assert!(value::checked(&dom, b));
    assert!(value::checked(&dom, outside));
    value::set_checked(&mut dom, c, true);
    assert!(!value::checked(&dom, b) && value::checked(&dom, c));
    assert!(value::checked(&dom, outside));

    let saved = activation::pre_activate(&mut dom, x);
    assert!(value::checked(&dom, x));
    assert!(activation::changed(&dom, x, &saved));
    activation::cancel(&mut dom, x, saved);
    assert!(!value::checked(&dom, x));

    let saved = activation::pre_activate(&mut dom, a);
    assert!(value::checked(&dom, a) && !value::checked(&dom, c));
    activation::cancel(&mut dom, a, saved);
    assert!(!value::checked(&dom, a) && value::checked(&dom, c));
}

#[test]
fn select_selectedness() {
    let (mut dom, doc) = parse(
        "<select id=s><option disabled>d<option value=1>One<option selected>Two\
         <optgroup label=G><option id=o3>Three</optgroup></select>\
         <select id=m multiple><option selected>a<option selected>b<option>c</select>\
         <select id=e><option disabled>x</select>",
    );
    let s = by_id(&dom, doc, "s");
    assert_eq!(value::options(&dom, s).len(), 4);
    assert_eq!(value::selected_index(&dom, s), 2);
    assert_eq!(value::select_value(&dom, s), "Two");
    let o3 = by_id(&dom, doc, "o3");
    value::set_option_selected(&mut dom, o3, true);
    assert_eq!(value::selected_index(&dom, s), 3);
    value::set_select_value(&mut dom, s, "1");
    assert_eq!(value::selected_index(&dom, s), 1);
    value::set_selected_index(&mut dom, s, -1);
    // A drop-down always shows a selection: the first enabled option.
    assert_eq!(value::selected_index(&dom, s), 1);

    let m = by_id(&dom, doc, "m");
    assert_eq!(value::selected_options(&dom, m).len(), 2);
    let e = by_id(&dom, doc, "e");
    assert_eq!(value::selected_index(&dom, e), -1);
}

#[test]
fn constraint_validation() {
    let (mut dom, doc) = parse(
        "<form id=f>\
         <input id=req required>\
         <input id=mail type=email value=nope>\
         <input id=url type=url value='http://ok.example/'>\
         <input id=pat pattern='[0-9]{3}' value=12a>\
         <input id=num type=number min=1 max=5 step=2 value=4>\
         <input id=box type=checkbox required>\
         <select id=sel required><option value=''>Choose<option>A</select>\
         <input id=dis required disabled>\
         <input id=ro required readonly>\
         <input id=len minlength=3 value=ab>\
         </form>",
    );
    let v = |dom: &Dom, id: &str| validity::validity(dom, by_id(dom, doc, id));
    assert!(v(&dom, "req").value_missing);
    assert!(v(&dom, "mail").type_mismatch);
    assert!(v(&dom, "url").valid());
    assert!(v(&dom, "pat").pattern_mismatch);
    let num = v(&dom, "num");
    assert!(num.step_mismatch && !num.range_overflow);
    assert!(v(&dom, "box").value_missing);
    assert!(v(&dom, "sel").value_missing);
    let dis = by_id(&dom, doc, "dis");
    assert!(!owner::will_validate(&dom, dis));
    assert!(validity::is_valid(&dom, dis));
    assert!(!owner::will_validate(&dom, by_id(&dom, doc, "ro")));
    // minlength only applies to values the user edited.
    assert!(v(&dom, "len").valid());
    let len = by_id(&dom, doc, "len");
    value::set_user_value(&mut dom, len, "ab".into(), TextSelection::caret(2));
    assert!(v(&dom, "len").too_short);

    assert_eq!(
        validity::validation_message(&dom, by_id(&dom, doc, "req")),
        "Please fill out this field."
    );
    let num = by_id(&dom, doc, "num");
    assert_eq!(
        validity::validation_message(&dom, num),
        "Please enter a valid value. The two nearest valid values are 3 and 5."
    );
    let req = by_id(&dom, doc, "req");
    validity::set_custom_validity(&mut dom, req, "custom!");
    assert_eq!(validity::validation_message(&dom, req), "custom!");

    let f = by_id(&dom, doc, "f");
    let invalid = validity::invalid_controls(&dom, f);
    assert_eq!(invalid.first(), Some(&req));
    assert!(validity::container_invalid(&dom, f));
}

#[test]
fn form_owner_and_labels() {
    let (dom, doc) = parse(
        "<form id=f1><input id=a><fieldset id=fs><input id=b></fieldset></form>\
         <form id=f2></form><input id=c form=f1><input id=d form=f2><input id=e form=missing>\
         <label id=l1 for=a>A</label><label id=l2><input id=g>G</label>",
    );
    let id = |s: &str| by_id(&dom, doc, s);
    assert_eq!(owner::form_owner(&dom, id("a")), Some(id("f1")));
    assert_eq!(owner::form_owner(&dom, id("c")), Some(id("f1")));
    assert_eq!(owner::form_owner(&dom, id("d")), Some(id("f2")));
    assert_eq!(owner::form_owner(&dom, id("e")), None);
    assert_eq!(
        owner::listed_elements(&dom, id("f1")),
        vec![id("a"), id("fs"), id("b"), id("c")]
    );
    assert_eq!(owner::labeled_control(&dom, id("l1")), Some(id("a")));
    assert_eq!(owner::labeled_control(&dom, id("l2")), Some(id("g")));
    assert_eq!(owner::labels(&dom, id("a")), vec![id("l1")]);
}

#[test]
fn disabled_fieldsets() {
    let (dom, doc) = parse(
        "<fieldset disabled><legend><input id=in_legend></legend><input id=inside></fieldset>",
    );
    assert!(!owner::is_disabled(&dom, by_id(&dom, doc, "in_legend")));
    assert!(owner::is_disabled(&dom, by_id(&dom, doc, "inside")));
}

#[test]
fn entry_list_and_submission() {
    let (mut dom, doc) = parse(
        "<form id=f action='/search?old=1' method=get>\
         <input name=q value='rust lang'>\
         <input type=checkbox name=c1 checked><input type=checkbox name=c2 value=v2>\
         <input type=radio name=r value=x><input type=radio name=r value=y checked>\
         <select name=s multiple><option selected>one<option value=2 selected>two<option>3</select>\
         <textarea name=t>a\nb</textarea>\
         <input name=dis disabled value=no><input value=noname>\
         <input type=hidden name=_charset_>\
         <input type=text name=dir dirname=dir.dir value=x>\
         <button name=b1 value=pressed id=b1>Go</button><input type=submit name=b2 value=Other>\
         <input type=image name=img id=img>\
         </form>",
    );
    let f = by_id(&dom, doc, "f");
    let b1 = by_id(&dom, doc, "b1");
    let list = entries(&submit::entry_list(&dom, f, Some(b1)));
    let expect: Vec<(String, String)> = [
        ("q", "rust lang"),
        ("c1", "on"),
        ("r", "y"),
        ("s", "one"),
        ("s", "2"),
        ("t", "a\nb"),
        ("_charset_", "UTF-8"),
        ("dir", "x"),
        ("dir.dir", "ltr"),
        ("b1", "pressed"),
    ]
    .iter()
    .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
    .collect();
    assert_eq!(list, expect);
    let img = by_id(&dom, doc, "img");
    let with_img = entries(&submit::entry_list(&dom, f, Some(img)));
    assert!(with_img.contains(&("img.x".into(), "0".into())));

    let base = Url::parse("file:///C:/site/page.html").expect("url");
    let plan = submit::plan(&dom, f, Some(b1), &base, &base).expect("plan");
    assert_eq!(plan.method, Method::Get);
    assert!(
        plan.url
            .starts_with("file:///C:/search?q=rust+lang&c1=on&r=y")
    );
    assert!(plan.url.contains("t=a%0D%0Ab"));

    // Internal pages' GET forms (a scheme the spec's table does not list)
    // mutate the action URL like http; javascript: is left alone.
    dom.set_attribute(f, "action", "rustomium://settings/gpu");
    let plan = submit::plan(&dom, f, None, &base, &base).expect("plan");
    assert_eq!(plan.method, Method::Get);
    assert!(
        plan.url
            .starts_with("rustomium://settings/gpu?q=rust+lang&c1=on")
    );
    dom.set_attribute(f, "action", "javascript:void(0)");
    let plan = submit::plan(&dom, f, None, &base, &base).expect("plan");
    assert_eq!(plan.method, Method::Get);
    assert_eq!(plan.url, "javascript:void(0)");

    dom.set_attribute(f, "method", "post");
    dom.set_attribute(f, "action", "https://example.com/post");
    let plan = submit::plan(&dom, f, None, &base, &base).expect("plan");
    assert_eq!(plan.method, Method::Post);
    assert_eq!(
        plan.content_type.as_deref(),
        Some("application/x-www-form-urlencoded")
    );
    let body = String::from_utf8(plan.body.expect("body")).expect("utf8");
    assert!(body.starts_with("q=rust+lang&c1=on"));
    assert!(!body.contains("b1="));

    dom.set_attribute(b1, "formenctype", "multipart/form-data");
    dom.set_attribute(b1, "formaction", "/upload");
    let plan = submit::plan(
        &dom,
        f,
        Some(b1),
        &Url::parse("https://example.com/a/").expect("url"),
        &base,
    )
    .expect("plan");
    assert_eq!(plan.url, "https://example.com/upload");
    assert!(
        plan.content_type
            .as_deref()
            .is_some_and(|c| c.starts_with("multipart/form-data; boundary="))
    );
    dom.set_attribute(b1, "formmethod", "get");
    let plan = submit::plan(
        &dom,
        f,
        Some(b1),
        &Url::parse("https://example.com/a/").expect("url"),
        &base,
    )
    .expect("plan");
    assert_eq!(plan.method, Method::Get);
    assert!(
        plan.url
            .starts_with("https://example.com/upload?q=rust+lang")
    );
    assert!(!submit::no_validate(&dom, f, Some(b1)));
    dom.set_attribute(b1, "formnovalidate", "");
    assert!(submit::no_validate(&dom, f, Some(b1)));
    assert_eq!(owner::default_button(&dom, f), Some(b1));
}

#[test]
fn legacy_encoding_submission() {
    let (mut dom, doc) = parse(
        "<form id=f action='/a?end=\u{DF}' method=get>\
         <input name='\u{DF}' value='\u{E9}\u{20AC}'>\
         <input type=hidden name=_charset_>\
         </form>",
    );
    dom.document_data_mut(doc).expect("doc").encoding = Some("windows-1252");
    let f = by_id(&dom, doc, "f");
    let base = Url::parse("http://example.com/").expect("url");
    // The action's query and the entries are in windows-1252 (where the
    // euro sign is 0x80); `_charset_` names it.
    let plan = submit::plan(&dom, f, None, &base, &base).expect("plan");
    assert_eq!(
        plan.url,
        "http://example.com/a?%DF=%E9%80&_charset_=windows-1252"
    );
    // Characters outside the encoding become numeric references.
    dom.set_attribute(f, "accept-charset", "bogus ISO-8859-2");
    dom.set_attribute(f, "method", "post");
    let plan = submit::plan(&dom, f, None, &base, &base).expect("plan");
    assert_eq!(
        plan.body.as_deref(),
        Some(&b"%DF=%E9%26%238364%3B&_charset_=ISO-8859-2"[..])
    );
    // UTF-16 submits as UTF-8; unknown labels only give UTF-8.
    dom.set_attribute(f, "accept-charset", "utf-16le");
    assert_eq!(submit::form_encoding(&dom, f).name(), "UTF-8");
    dom.set_attribute(f, "accept-charset", "bogus");
    assert_eq!(submit::form_encoding(&dom, f).name(), "UTF-8");
}

#[test]
fn editor_round_trip_through_dom() {
    let (mut dom, doc) = parse("<input id=t value=hello maxlength=8>");
    let t = by_id(&dom, doc, "t");
    let mut ed = Editor::new(value::raw_value(&dom, t), value::selection(&dom, t), false);
    ed.max_length = Some(8);
    ed.insert(" world", "insertText");
    value::set_user_value(&mut dom, t, ed.text.clone(), ed.sel);
    assert_eq!(value::value(&dom, t), "hello wo");
    assert_eq!(value::selection(&dom, t), TextSelection::caret(8));
}

#[test]
fn clone_copies_state() {
    let (mut dom, doc) = parse("<input id=t>");
    let t = by_id(&dom, doc, "t");
    value::set_value(&mut dom, t, "dirty");
    let copy = dom.clone_node(t, false);
    assert_eq!(value::value(&dom, copy), "dirty");
}

#[test]
fn video_controls_check_survives_a_freed_node() {
    // The renderer asks about the element the pointer left, which the page
    // may have removed and the DOM's garbage collection freed since.
    let (mut dom, doc) = parse("<video id=v controls></video><p id=p></p>");
    let v = by_id(&dom, doc, "v");
    let p = by_id(&dom, doc, "p");
    assert!(rustomium_forms::widget::is_video_controls(&dom, v));
    assert!(!rustomium_forms::widget::is_video_controls(&dom, p));
    let parent = dom.parent(v).unwrap();
    dom.remove_child(parent, v).unwrap();
    dom.collect_garbage([doc]);
    assert!(!dom.contains(v));
    assert!(!rustomium_forms::widget::is_video_controls(&dom, v));
}
