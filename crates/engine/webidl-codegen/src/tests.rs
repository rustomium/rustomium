use crate::ast::*;
use crate::codegen::snake;
use crate::model::Model;
use crate::parser::parse;

#[test]
fn parses_interfaces_members_and_ext_attrs() {
    let defs = parse(
        r#"
        [Exposed=Window]
        interface Node : EventTarget {
          const unsigned short ELEMENT_NODE = 1;
          readonly attribute unsigned short nodeType;
          [CEReactions] attribute DOMString? nodeValue;
          [CEReactions] Node appendChild(Node node);
          boolean isEqualNode(Node? otherNode);
          undefined f(optional (AddEventListenerOptions or boolean) options = {}, long... rest);
          getter Element? item(unsigned long index);
          iterable<Node>;
          stringifier;
        };
        dictionary EventInit { boolean bubbles = false; required DOMString type; };
        enum ShadowRootMode { "open", "closed" };
        callback EventHandlerNonNull = any (Event event);
        typedef EventHandlerNonNull? EventHandler;
        Node includes Mixin;
        partial interface mixin Mixin { attribute [LegacyNullToEmptyString] DOMString x; };
        "#,
    )
    .unwrap();
    assert_eq!(defs.len(), 7);
    let Definition::Interface(i) = &defs[0] else {
        panic!()
    };
    assert_eq!(i.inherits.as_deref(), Some("EventTarget"));
    assert_eq!(i.members.len(), 9);
    assert!(matches!(&i.ext_attrs[0].value, ExtAttrValue::Ident(w) if w == "Window"));
    let Member::Operation(f) = &i.members[5] else {
        panic!()
    };
    assert!(f.args[0].optional && f.args[1].variadic);
    assert!(matches!(f.args[0].ty.kind, TypeKind::Union(_)));
    assert_eq!(f.args[0].default, Some(DefaultValue::EmptyDictionary));
    let Member::Operation(g) = &i.members[6] else {
        panic!()
    };
    assert_eq!(g.specials, [Special::Getter]);
}

#[test]
fn reports_errors_with_lines() {
    let e = parse("interface A {\n  attribute ;\n};").unwrap_err();
    assert_eq!(e.line, 2);
}

#[test]
fn snake_case_names() {
    assert_eq!(snake("innerHTML"), "inner_html");
    assert_eq!(
        snake("getElementsByTagNameNS"),
        "get_elements_by_tag_name_ns"
    );
    assert_eq!(snake("URL"), "url");
    assert_eq!(snake("documentURI"), "document_uri");
    assert_eq!(snake("HTMLCollection"), "html_collection");
}

#[test]
fn vendored_idl_parses_and_merges() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../resources/webidl");
    let mut defs = Vec::new();
    for f in [
        "dom",
        "html",
        "uievents",
        "pointerevents",
        "webidl",
        "console",
        "hr-time",
    ] {
        let src = std::fs::read_to_string(dir.join(format!("{f}.webidl"))).unwrap();
        defs.extend(parse(&src).unwrap_or_else(|e| panic!("{f}: {e}")));
    }
    let m = Model::build(defs).unwrap();
    let node = &m.interfaces["Node"];
    assert!(node.members.len() > 30);
    // Mixins are included: Element gets ParentNode's members.
    let el = &m.interfaces["Element"];
    assert!(el.members.iter().any(
        |(mm, _)| matches!(mm, Member::Operation(o) if o.name.as_deref() == Some("querySelector"))
    ));
}

#[test]
fn generates_code_for_a_small_set() {
    let src = r#"
        [Exposed=Window] interface EventTarget { constructor(); undefined dispatch(DOMString type, optional long n = 3); };
        [Exposed=Window] interface Node : EventTarget { readonly attribute DOMString nodeName; getter Node? item(unsigned long i); };
    "#;
    let cfg = crate::Config {
        global: "Window".into(),
        node_root: "Node".into(),
        expose: vec!["Node".into()],
        imp: "crate::Imp".into(),
        rt: "crate::rt".into(),
        event_root: None,
        implemented: None,
    };
    let code = crate::generate(&[("t", src)], &cfg).unwrap();
    assert!(code.contains("pub trait NodeMethods"));
    assert!(code.contains("fn node_name(vm: &mut Vm, this: NodeId) -> JsResult<String>"));
    assert!(code.contains("pub static EVENT_TARGET_SPEC"));
    assert!(code.contains("&EVENT_TARGET_SPEC, &NODE_SPEC"));
}

#[test]
fn unimplemented_members_are_left_off_when_asked() {
    let src = r#"
        [Exposed=Window] interface EventTarget { undefined a(); undefined b(); };
        [Exposed=Window] interface Node : EventTarget { readonly attribute DOMString nodeName; };
    "#;
    let mut cfg = crate::Config {
        global: "Window".into(),
        node_root: "Node".into(),
        expose: vec!["Node".into()],
        imp: "crate::Imp".into(),
        rt: "crate::rt".into(),
        event_root: None,
        implemented: None,
    };
    let all = crate::generate(&[("t", src)], &cfg).unwrap();
    assert!(!all.contains("// omitted:"));
    let mut implemented = std::collections::BTreeMap::new();
    implemented.insert(
        "EventTarget".to_owned(),
        std::collections::BTreeSet::from(["a".to_owned()]),
    );
    cfg.implemented = Some(implemented);
    let code = crate::generate(&[("t", src)], &cfg).unwrap();
    assert!(code.contains("OpSpec { name: \"a\""));
    assert!(!code.contains("OpSpec { name: \"b\""));
    assert!(code.contains("// omitted: EventTarget.b"));
    // Node attributes without an implementation answer with a default
    // value instead (they are kept).
    assert!(!code.contains("// omitted: Node.nodeName"));
}
