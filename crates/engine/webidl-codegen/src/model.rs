//! Resolution of parsed definitions into a model: partial interfaces and
//! dictionaries are merged, mixins are included, typedefs are recorded.

use std::collections::{BTreeMap, BTreeSet};

use crate::ast::*;

/// A merged interface-like definition.
#[derive(Debug, Clone)]
pub struct Iface {
    /// Name.
    pub name: String,
    /// Kind.
    pub kind: InterfaceKind,
    /// Inherited interface.
    pub inherits: Option<String>,
    /// Members (including partials and mixins), each with the extended
    /// attributes of the definition it came from (for `[Exposed]`).
    pub members: Vec<(Member, Vec<ExtAttr>)>,
    /// Extended attributes of the main definition.
    pub ext_attrs: Vec<ExtAttr>,
}

/// A merged dictionary.
#[derive(Debug, Clone)]
pub struct Dict {
    /// Name.
    pub name: String,
    /// Inherited dictionary.
    pub inherits: Option<String>,
    /// Members.
    pub members: Vec<DictionaryMember>,
}

/// A callback function.
#[derive(Debug, Clone)]
pub struct CallbackFn {
    /// Return type.
    pub ret: Type,
    /// Arguments.
    pub args: Vec<Argument>,
    /// Extended attributes.
    pub ext_attrs: Vec<ExtAttr>,
}

/// All definitions, resolved.
#[derive(Debug, Default)]
pub struct Model {
    /// Interfaces, callback interfaces and namespaces.
    pub interfaces: BTreeMap<String, Iface>,
    /// Interface mixins (already included into their targets).
    pub mixins: BTreeMap<String, Iface>,
    /// Dictionaries.
    pub dictionaries: BTreeMap<String, Dict>,
    /// Enumerations.
    pub enums: BTreeMap<String, Vec<String>>,
    /// Callback functions.
    pub callbacks: BTreeMap<String, CallbackFn>,
    /// Typedefs.
    pub typedefs: BTreeMap<String, Type>,
}

/// What a named type refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamedKind<'a> {
    /// An interface (not a callback interface).
    Interface(&'a str),
    /// A callback interface.
    CallbackInterface,
    /// A dictionary.
    Dictionary,
    /// An enumeration.
    Enum,
    /// A callback function.
    Callback,
    /// Not defined anywhere (treated as `any`).
    Unknown,
}

impl Model {
    /// Builds the model from parsed definitions.
    pub fn build(defs: Vec<Definition>) -> Result<Model, String> {
        let mut m = Model::default();
        let mut partial_ifaces: Vec<Interface> = Vec::new();
        let mut partial_dicts: Vec<Dictionary> = Vec::new();
        let mut includes: Vec<(String, String)> = Vec::new();
        for d in defs {
            match d {
                Definition::Interface(i) if i.partial => partial_ifaces.push(i),
                Definition::Interface(i) => {
                    let ext = i.ext_attrs.clone();
                    let iface = Iface {
                        name: i.name.clone(),
                        kind: i.kind,
                        inherits: i.inherits,
                        members: i.members.into_iter().map(|mm| (mm, ext.clone())).collect(),
                        ext_attrs: i.ext_attrs,
                    };
                    let map = if i.kind == InterfaceKind::Mixin {
                        &mut m.mixins
                    } else {
                        &mut m.interfaces
                    };
                    if map.insert(i.name.clone(), iface).is_some() {
                        return Err(format!("interface {} defined twice", i.name));
                    }
                }
                Definition::Dictionary(d) if d.partial => partial_dicts.push(d),
                Definition::Dictionary(d) => {
                    m.dictionaries.insert(
                        d.name.clone(),
                        Dict {
                            name: d.name,
                            inherits: d.inherits,
                            members: d.members,
                        },
                    );
                }
                Definition::Enum { name, values, .. } => {
                    m.enums.insert(name, values);
                }
                Definition::Callback {
                    name,
                    ret,
                    args,
                    ext_attrs,
                } => {
                    m.callbacks.insert(
                        name,
                        CallbackFn {
                            ret,
                            args,
                            ext_attrs,
                        },
                    );
                }
                Definition::Typedef { name, ty } => {
                    m.typedefs.insert(name, ty);
                }
                Definition::Includes { target, mixin } => includes.push((target, mixin)),
            }
        }
        for p in partial_ifaces {
            let map = if p.kind == InterfaceKind::Mixin {
                &mut m.mixins
            } else {
                &mut m.interfaces
            };
            // Partials of interfaces defined in specs we do not vendor are
            // dropped.
            let Some(target) = map.get_mut(&p.name) else {
                continue;
            };
            let mut ext = target.ext_attrs.clone();
            ext.retain(|a| a.name != "Exposed" || p.ext_attrs.get_attr("Exposed").is_none());
            ext.extend(p.ext_attrs.iter().cloned());
            target
                .members
                .extend(p.members.into_iter().map(|mm| (mm, ext.clone())));
        }
        for p in partial_dicts {
            if let Some(target) = m.dictionaries.get_mut(&p.name) {
                target.members.extend(p.members);
            }
        }
        for (target, mixin) in includes {
            let Some(mx) = m.mixins.get(&mixin).cloned() else {
                continue;
            };
            let Some(t) = m.interfaces.get_mut(&target) else {
                continue;
            };
            let mut members = mx.members;
            for (_, ext) in &mut members {
                // Members of a mixin are exposed where both are.
                if ext.get_attr("Exposed").is_none() {
                    ext.extend(t.ext_attrs.iter().filter(|a| a.name == "Exposed").cloned());
                }
            }
            t.members.extend(members);
        }
        Ok(m)
    }

    /// Resolves typedefs (repeatedly), merging nullability and extended
    /// attributes.
    pub fn resolve(&self, ty: &Type) -> Type {
        let mut t = ty.clone();
        for _ in 0..16 {
            let TypeKind::Named(n) = &t.kind else {
                break;
            };
            let Some(def) = self.typedefs.get(n) else {
                break;
            };
            let mut d = def.clone();
            d.nullable |= t.nullable;
            d.ext_attrs.extend(t.ext_attrs.iter().cloned());
            t = d;
        }
        t
    }

    /// Classifies a named type.
    pub fn named_kind<'a>(&'a self, name: &'a str) -> NamedKind<'a> {
        if let Some(i) = self.interfaces.get(name) {
            return if i.kind == InterfaceKind::Callback {
                NamedKind::CallbackInterface
            } else {
                NamedKind::Interface(&i.name)
            };
        }
        if self.dictionaries.contains_key(name) {
            NamedKind::Dictionary
        } else if self.enums.contains_key(name) {
            NamedKind::Enum
        } else if self.callbacks.contains_key(name) {
            NamedKind::Callback
        } else {
            NamedKind::Unknown
        }
    }

    /// The inheritance chain of an interface, starting with itself.
    pub fn ancestors(&self, name: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = Some(name.to_owned());
        while let Some(n) = cur {
            if out.contains(&n) {
                break;
            }
            cur = self.interfaces.get(&n).and_then(|i| i.inherits.clone());
            out.push(n);
        }
        out
    }

    /// Whether `name` is `ancestor` or inherits from it.
    pub fn inherits_from(&self, name: &str, ancestor: &str) -> bool {
        self.ancestors(name).iter().any(|a| a == ancestor)
    }

    /// The dictionary chain, base first.
    pub fn dict_chain(&self, name: &str) -> Vec<&Dict> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let mut cur = self.dictionaries.get(name);
        while let Some(d) = cur {
            if !seen.insert(d.name.clone()) {
                break;
            }
            out.push(d);
            cur = d.inherits.as_ref().and_then(|p| self.dictionaries.get(p));
        }
        out.reverse();
        out
    }
}

/// Whether a set of extended attributes exposes something in `global`
/// (e.g. `Window`). Without `[Exposed]` the answer is `default`.
pub fn exposed_in(ext: &[ExtAttr], global: &str, default: bool) -> bool {
    match ext.get_attr("Exposed").map(|a| &a.value) {
        None => default,
        Some(ExtAttrValue::Wildcard) => true,
        Some(ExtAttrValue::Ident(g)) => g == global,
        Some(ExtAttrValue::IdentList(l)) => l.iter().any(|g| g == global),
        Some(_) => default,
    }
}
