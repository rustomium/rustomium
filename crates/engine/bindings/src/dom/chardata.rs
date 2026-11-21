//! `CharacterData`, `Text`, `Comment`, `ProcessingInstruction`,
//! `CDATASection`. Offsets are in UTF-16 code units.
//!
//! <https://dom.spec.whatwg.org/#interface-characterdata>

use rustomium_dom::{NodeData, NodeId};

use crate::Imp;
use crate::dom::node::{self as nodes, with_dom, with_dom_mut};
use crate::generated::{
    CDATASectionMethods, CharacterDataMethods, CommentMethods, ProcessingInstructionMethods,
    TextMethods, unions::NodeOrDomString,
};
use crate::rt::{self, JsResult, ObjRef, Vm};

fn data16(vm: &Vm, node: NodeId) -> Vec<u16> {
    with_dom(vm, |d| {
        d.character_data(node)
            .map(|s| s.encode_utf16().collect())
            .unwrap_or_default()
    })
}

/// "Replace data" (`count == u32::MAX` means to the end).
pub fn replace_data(
    vm: &mut Vm,
    node: NodeId,
    offset: u32,
    count: u32,
    data: &str,
) -> JsResult<()> {
    let len = data16(vm, node).len();
    if offset as usize > len {
        return Err(rt::dom_exception(
            vm,
            "IndexSizeError",
            "The offset is greater than the node's length.",
        ));
    }
    let old = with_dom_mut(vm, |d| d.replace_data(node, offset, count, data));
    if let Some(old) = old {
        crate::dom::mutation_observer::queue_character_data_record(vm, node, &old);
    }
    Ok(())
}

fn substring(vm: &mut Vm, node: NodeId, offset: u32, count: u32) -> JsResult<String> {
    let units = data16(vm, node);
    let offset = offset as usize;
    if offset > units.len() {
        return Err(rt::dom_exception(
            vm,
            "IndexSizeError",
            "The offset is greater than the node's length.",
        ));
    }
    let end = offset.saturating_add(count as usize).min(units.len());
    Ok(String::from_utf16_lossy(&units[offset..end]))
}

impl CharacterDataMethods for Imp {
    fn data(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| {
            d.character_data(this).unwrap_or("").to_owned()
        }))
    }
    fn set_data(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        replace_data(vm, this, 0, u32::MAX, &value)
    }
    fn length(vm: &mut Vm, this: NodeId) -> JsResult<u32> {
        Ok(data16(vm, this).len() as u32)
    }
    fn previous_element_sibling(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(nodes::previous_element_sibling(vm, this))
    }
    fn next_element_sibling(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(nodes::next_element_sibling(vm, this))
    }
    fn substring_data(vm: &mut Vm, this: NodeId, offset: u32, count: u32) -> JsResult<String> {
        substring(vm, this, offset, count)
    }
    fn append_data(vm: &mut Vm, this: NodeId, data: String) -> JsResult<()> {
        let len = data16(vm, this).len() as u32;
        replace_data(vm, this, len, 0, &data)
    }
    fn insert_data(vm: &mut Vm, this: NodeId, offset: u32, data: String) -> JsResult<()> {
        replace_data(vm, this, offset, 0, &data)
    }
    fn delete_data(vm: &mut Vm, this: NodeId, offset: u32, count: u32) -> JsResult<()> {
        replace_data(vm, this, offset, count, "")
    }
    fn replace_data(
        vm: &mut Vm,
        this: NodeId,
        offset: u32,
        count: u32,
        data: String,
    ) -> JsResult<()> {
        replace_data(vm, this, offset, count, &data)
    }
    fn before(vm: &mut Vm, this: NodeId, n: Vec<NodeOrDomString>) -> JsResult<()> {
        nodes::before(vm, this, n)
    }
    fn after(vm: &mut Vm, this: NodeId, n: Vec<NodeOrDomString>) -> JsResult<()> {
        nodes::after(vm, this, n)
    }
    fn replace_with(vm: &mut Vm, this: NodeId, n: Vec<NodeOrDomString>) -> JsResult<()> {
        nodes::replace_with(vm, this, n)
    }
    fn remove(vm: &mut Vm, this: NodeId) -> JsResult<()> {
        nodes::remove(vm, this)
    }
}

impl TextMethods for Imp {
    fn assigned_slot(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(crate::dom::shadow::assigned_slot(vm, this))
    }
    fn constructor(vm: &mut Vm, proto: ObjRef, data: String) -> JsResult<ObjRef> {
        let doc = crate::dom::window::current_document(vm)?;
        let id = with_dom_mut(vm, |d| d.create_text(doc, &data));
        Ok(rt::wrap::wrap_node_with_proto(vm, id, proto))
    }
    fn whole_text(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| {
            let is_text = |n: NodeId| matches!(d.data(n), NodeData::Text(_));
            let mut first = this;
            while let Some(p) = d.previous_sibling(first).filter(|&p| is_text(p)) {
                first = p;
            }
            let mut out = String::new();
            let mut cur = Some(first);
            while let Some(c) = cur.filter(|&c| is_text(c)) {
                out.push_str(d.character_data(c).unwrap_or(""));
                cur = d.next_sibling(c);
            }
            out
        }))
    }
    fn split_text(vm: &mut Vm, this: NodeId, offset: u32) -> JsResult<NodeId> {
        let units = data16(vm, this);
        if offset as usize > units.len() {
            return Err(rt::dom_exception(
                vm,
                "IndexSizeError",
                "The offset is greater than the node's length.",
            ));
        }
        let new_data = String::from_utf16_lossy(&units[offset as usize..]);
        let (new, parent, next) = with_dom_mut(vm, |d| {
            let doc = d.node_document(this);
            (
                d.create_text(doc, &new_data),
                d.parent(this),
                d.next_sibling(this),
            )
        });
        if let Some(p) = parent {
            crate::dom::mutation::insert(vm, new, p, next);
            with_dom_mut(vm, |d| d.split_text_ranges(this, new, offset));
        }
        replace_data(vm, this, offset, u32::MAX, "")?;
        Ok(new)
    }
}

impl CommentMethods for Imp {
    fn constructor(vm: &mut Vm, proto: ObjRef, data: String) -> JsResult<ObjRef> {
        let doc = crate::dom::window::current_document(vm)?;
        let id = with_dom_mut(vm, |d| d.create_comment(doc, &data));
        Ok(rt::wrap::wrap_node_with_proto(vm, id, proto))
    }
}

/// Parses pseudo-attributes (`PseudoAtts` of xml-stylesheet); `None` on
/// any error.
fn parse_pseudo_atts(data: &str) -> Option<Vec<(String, String)>> {
    let ws = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r');
    let chars: Vec<char> = data.chars().collect();
    let mut i = 0;
    let mut out: Vec<(String, String)> = Vec::new();
    let skip = |i: &mut usize| {
        let start = *i;
        while *i < chars.len() && ws(chars[*i]) {
            *i += 1;
        }
        *i > start
    };
    skip(&mut i);
    while i < chars.len() {
        let start = i;
        while i < chars.len() && !ws(chars[i]) && chars[i] != '=' {
            i += 1;
        }
        let name: String = chars[start..i].iter().collect();
        if !crate::dom::names::is_xml_name(&name) {
            return None;
        }
        skip(&mut i);
        if chars.get(i) != Some(&'=') {
            return None;
        }
        i += 1;
        skip(&mut i);
        let quote = *chars.get(i)?;
        if quote != '"' && quote != '\'' {
            return None;
        }
        i += 1;
        let mut value = String::new();
        loop {
            let c = *chars.get(i)?;
            i += 1;
            if c == quote {
                break;
            }
            match c {
                '<' => return None,
                '&' => {
                    let end = chars[i..].iter().position(|&c| c == ';')? + i;
                    let ent: String = chars[i..end].iter().collect();
                    i = end + 1;
                    let ch = match ent.as_str() {
                        "amp" => '&',
                        "lt" => '<',
                        "gt" => '>',
                        "quot" => '"',
                        "apos" => '\'',
                        e => {
                            let n = if let Some(h) = e.strip_prefix("#x") {
                                if h.is_empty() || !h.chars().all(|c| c.is_ascii_hexdigit()) {
                                    return None;
                                }
                                u32::from_str_radix(h, 16).ok()?
                            } else {
                                let d = e.strip_prefix('#')?;
                                if d.is_empty() || !d.chars().all(|c| c.is_ascii_digit()) {
                                    return None;
                                }
                                d.parse::<u32>().ok()?
                            };
                            let ch = char::from_u32(n)?;
                            if !is_xml_char(ch) {
                                return None;
                            }
                            ch
                        }
                    };
                    value.push(ch);
                }
                c => value.push(c),
            }
        }
        if out.iter().any(|(n, _)| *n == name) {
            return None;
        }
        out.push((name, value));
        let had_ws = skip(&mut i);
        if i < chars.len() && !had_ws {
            return None;
        }
    }
    Some(out)
}

fn is_xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}')
}

fn pi_attrs(vm: &Vm, this: NodeId) -> Vec<(String, String)> {
    with_dom(vm, |d| {
        d.character_data(this)
            .and_then(parse_pseudo_atts)
            .unwrap_or_default()
    })
}

fn set_pi_attrs(vm: &mut Vm, this: NodeId, attrs: &[(String, String)]) -> JsResult<()> {
    let data = attrs
        .iter()
        .map(|(n, v)| {
            let v = v
                .replace('&', "&amp;")
                .replace('"', "&quot;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            format!("{n}=\"{v}\"")
        })
        .collect::<Vec<_>>()
        .join(" ");
    replace_data(vm, this, 0, u32::MAX, &data)
}

fn check_pi_name(vm: &mut Vm, name: &str) -> JsResult<()> {
    if crate::dom::names::is_xml_name(name) {
        Ok(())
    } else {
        Err(rt::dom_exception(
            vm,
            "InvalidCharacterError",
            &format!("'{name}' is not a valid attribute name."),
        ))
    }
}

impl ProcessingInstructionMethods for Imp {
    fn target(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| match d.data(this) {
            NodeData::ProcessingInstruction { target, .. } => target.to_string(),
            _ => String::new(),
        }))
    }
    fn has_attributes(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(!pi_attrs(vm, this).is_empty())
    }
    fn get_attribute_names(vm: &mut Vm, this: NodeId) -> JsResult<Vec<String>> {
        Ok(pi_attrs(vm, this).into_iter().map(|(n, _)| n).collect())
    }
    fn get_attribute(vm: &mut Vm, this: NodeId, name: String) -> JsResult<Option<String>> {
        Ok(pi_attrs(vm, this)
            .into_iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v))
    }
    fn has_attribute(vm: &mut Vm, this: NodeId, name: String) -> JsResult<bool> {
        Ok(pi_attrs(vm, this).iter().any(|(n, _)| *n == name))
    }
    fn set_attribute(vm: &mut Vm, this: NodeId, name: String, value_: String) -> JsResult<()> {
        check_pi_name(vm, &name)?;
        if !value_.chars().all(is_xml_char) {
            return Err(rt::dom_exception(
                vm,
                "InvalidCharacterError",
                "The value contains characters that are not allowed.",
            ));
        }
        let mut attrs = pi_attrs(vm, this);
        match attrs.iter_mut().find(|(n, _)| *n == name) {
            Some(a) => a.1 = value_,
            None => attrs.push((name, value_)),
        }
        set_pi_attrs(vm, this, &attrs)
    }
    fn remove_attribute(vm: &mut Vm, this: NodeId, name: String) -> JsResult<()> {
        let mut attrs = pi_attrs(vm, this);
        let before = attrs.len();
        attrs.retain(|(n, _)| *n != name);
        if attrs.len() != before {
            set_pi_attrs(vm, this, &attrs)?;
        }
        Ok(())
    }
    fn toggle_attribute(
        vm: &mut Vm,
        this: NodeId,
        name: String,
        force: Option<bool>,
    ) -> JsResult<bool> {
        check_pi_name(vm, &name)?;
        let mut attrs = pi_attrs(vm, this);
        if attrs.iter().any(|(n, _)| *n == name) {
            if force == Some(true) {
                return Ok(true);
            }
            attrs.retain(|(n, _)| *n != name);
            set_pi_attrs(vm, this, &attrs)?;
            return Ok(false);
        }
        if force == Some(false) {
            return Ok(false);
        }
        attrs.push((name, String::new()));
        set_pi_attrs(vm, this, &attrs)?;
        Ok(true)
    }
}

impl CDATASectionMethods for Imp {}
