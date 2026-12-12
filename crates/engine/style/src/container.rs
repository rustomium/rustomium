//! Container queries (CSS Conditional 5 §6–§9): `container-type`,
//! `container-name`, the `container` shorthand and `@container`
//! conditions.
//!
//! <https://drafts.csswg.org/css-conditional-5/#container-queries>
//!
//! Size queries need the container's size, which comes from layout. The
//! embedder passes the content-box sizes of the containers from the last
//! layout ([`crate::ResolveOptions::container_sizes`]); when a layout
//! produces different sizes it restyles and lays out again (see
//! `rustomium-renderer`'s engine). Containment makes a container's size
//! independent of its content, so this converges after one extra pass per
//! level of nested containers, and steady-state frames need none.

use std::sync::Arc;

use rustomium_css_parser::ComponentValue;

use crate::computed::{ComputedValues, Device};
use crate::input::Input;
use crate::media::{MediaCondition, MediaContext};
use crate::properties::{LonghandId, SpecifiedValue};

/// `container-type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum ContainerType {
    /// `normal`: not a size container.
    #[default]
    Normal,
    /// `size`: size containment in both axes.
    Size,
    /// `inline-size`: inline-size containment.
    InlineSize,
}

impl ContainerType {
    /// Whether this establishes a size container (in any axis).
    pub fn is_container(self) -> bool {
        self != ContainerType::Normal
    }
}

/// Computed container properties.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ContainerValues {
    /// `container-type`.
    pub ty: ContainerType,
    /// `container-name` (empty = `none`).
    pub names: Arc<[Arc<str>]>,
}

/// A specified container longhand.
#[derive(Debug, Clone, PartialEq)]
pub enum ContainerValue {
    /// `container-type`.
    Type(ContainerType),
    /// `container-name`.
    Names(Vec<Arc<str>>),
}

/// Whether `id` is handled here.
pub(crate) fn is_container_longhand(id: LonghandId) -> bool {
    matches!(id, LonghandId::ContainerType | LonghandId::ContainerName)
}

/// The longhands of `container`.
pub(crate) const CONTAINER_LONGHANDS: &[LonghandId] =
    &[LonghandId::ContainerName, LonghandId::ContainerType];

fn parse_type(input: &mut Input<'_>) -> Option<ContainerType> {
    let id = input.ident()?.to_ascii_lowercase();
    Some(match id.as_str() {
        "normal" => ContainerType::Normal,
        "size" => ContainerType::Size,
        "inline-size" => ContainerType::InlineSize,
        // `scroll-state` containers: valid, but no size containment.
        "scroll-state" => ContainerType::Normal,
        _ => return None,
    })
}

fn parse_names(input: &mut Input<'_>) -> Option<Vec<Arc<str>>> {
    if input
        .try_parse(|i| i.expect_ident("none").then_some(()))
        .is_some()
    {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    while let Some(id) = input.try_parse(|i| {
        let id = i.ident()?;
        let l = id.to_ascii_lowercase();
        (!matches!(
            l.as_str(),
            "none"
                | "and"
                | "or"
                | "not"
                | "initial"
                | "inherit"
                | "unset"
                | "revert"
                | "revert-layer"
                | "default"
        ))
        .then(|| Arc::<str>::from(id))
    }) {
        out.push(id);
    }
    (!out.is_empty()).then_some(out)
}

/// Parses a container longhand.
pub(crate) fn parse_longhand(id: LonghandId, value: &[ComponentValue]) -> Option<ContainerValue> {
    let mut input = Input::new(value);
    let v = match id {
        LonghandId::ContainerType => ContainerValue::Type(parse_type(&mut input)?),
        LonghandId::ContainerName => ContainerValue::Names(parse_names(&mut input)?),
        _ => return None,
    };
    input.is_exhausted().then_some(v)
}

/// Parses `container: <name> [ / <type> ]`.
pub(crate) fn parse_shorthand(
    value: &[ComponentValue],
) -> Option<Vec<(LonghandId, SpecifiedValue)>> {
    let mut input = Input::new(value);
    let names = parse_names(&mut input)?;
    let ty = if input.delim('/') {
        parse_type(&mut input)?
    } else {
        ContainerType::Normal
    };
    if !input.is_exhausted() {
        return None;
    }
    let v = |c: ContainerValue| SpecifiedValue::Container(Box::new(c));
    Some(vec![
        (LonghandId::ContainerName, v(ContainerValue::Names(names))),
        (LonghandId::ContainerType, v(ContainerValue::Type(ty))),
    ])
}

/// Applies a specified value.
pub(crate) fn apply(v: &ContainerValue, cv: &mut ComputedValues) {
    match v {
        ContainerValue::Type(t) => cv.container.ty = *t,
        ContainerValue::Names(n) => cv.container.names = n.clone().into(),
    }
}

/// Copies a longhand's computed value.
pub(crate) fn copy_field(id: LonghandId, src: &ComputedValues, dst: &mut ComputedValues) -> bool {
    match id {
        LonghandId::ContainerType => dst.container.ty = src.container.ty,
        LonghandId::ContainerName => dst.container.names = src.container.names.clone(),
        _ => return false,
    }
    true
}

// ----- @container -----

/// A parsed `@container` condition.
#[derive(Debug, Clone, PartialEq)]
pub struct ContainerCondition {
    /// The container name to look for, if any.
    pub name: Option<Arc<str>>,
    /// The query (`None`: only a name, which never matches).
    pub query: Option<MediaCondition>,
}

/// Parses the prelude of `@container`.
pub fn parse_container_prelude(prelude: &[ComponentValue]) -> Option<ContainerCondition> {
    let mut input = Input::new(prelude);
    let name = input.try_parse(|i| {
        let id = i.ident()?;
        let l = id.to_ascii_lowercase();
        if matches!(l.as_str(), "not" | "and" | "or" | "none") {
            return None;
        }
        // A name must be followed by a query.
        Some(Arc::<str>::from(id))
    });
    if input.is_exhausted() {
        return name.map(|n| ContainerCondition {
            name: Some(n),
            query: None,
        });
    }
    let query = crate::media::parse_media_condition(&mut input)?;
    input.is_exhausted().then_some(ContainerCondition {
        name,
        query: Some(query),
    })
}

/// A query container in scope for an element: its names, type and
/// content-box size from the last layout (`None` when unknown).
#[derive(Debug, Clone)]
pub struct ContainerInfo {
    /// The container element.
    pub element: rustomium_dom::NodeId,
    /// `container-name`.
    pub names: Arc<[Arc<str>]>,
    /// `container-type`.
    pub ty: ContainerType,
    /// Content-box width and height.
    pub size: Option<(f32, f32)>,
}

fn uses_block_axis(c: &MediaCondition) -> bool {
    match c {
        MediaCondition::Feature(f) => matches!(
            &*f.name,
            "height" | "block-size" | "aspect-ratio" | "orientation"
        ),
        MediaCondition::Not(c) => uses_block_axis(c),
        MediaCondition::And(cs) | MediaCondition::Or(cs) => cs.iter().any(uses_block_axis),
        MediaCondition::Unknown => false,
    }
}

/// Evaluates a size query against a container of `size`, in three-valued
/// logic: `None` is "unknown" (unknown or non-size features,
/// `<general-enclosed>`), which `not` keeps and which only a false `and`
/// operand or a true `or` operand overrides (Media Queries 4 §3.2).
fn eval(c: &MediaCondition, size: (f32, f32)) -> Option<bool> {
    match c {
        MediaCondition::Feature(f) => {
            let mut f = f.clone();
            f.name = match &*f.name {
                "inline-size" | "width" => "width".into(),
                "block-size" | "height" => "height".into(),
                "aspect-ratio" | "orientation" => f.name.clone(),
                _ => return None,
            };
            let ctx = MediaContext {
                device: Device {
                    viewport_width: size.0,
                    viewport_height: size.1,
                    device_pixel_ratio: 1.0,
                    color_scheme: crate::computed::ColorScheme::Light,
                },
                scripting: true,
                screen: None,
                print: false,
            };
            f.evaluate3(&ctx)
        }
        MediaCondition::Not(c) => eval(c, size).map(|b| !b),
        MediaCondition::And(cs) => {
            let mut unknown = false;
            for c in cs {
                match eval(c, size) {
                    Some(false) => return Some(false),
                    None => unknown = true,
                    Some(true) => {}
                }
            }
            (!unknown).then_some(true)
        }
        MediaCondition::Or(cs) => {
            let mut unknown = false;
            for c in cs {
                match eval(c, size) {
                    Some(true) => return Some(true),
                    None => unknown = true,
                    Some(false) => {}
                }
            }
            (!unknown).then_some(false)
        }
        MediaCondition::Unknown => None,
    }
}

impl ContainerCondition {
    /// Whether the condition holds for an element whose ancestor
    /// containers are `containers` (outermost first).
    pub fn matches(&self, containers: &[ContainerInfo]) -> bool {
        let Some(q) = &self.query else {
            return false;
        };
        let block = uses_block_axis(q);
        let found = containers.iter().rev().find(|c| {
            let type_ok = if block {
                c.ty == ContainerType::Size
            } else {
                c.ty.is_container()
            };
            type_ok
                && self
                    .name
                    .as_ref()
                    .is_none_or(|n| c.names.iter().any(|m| m == n))
        });
        match found.and_then(|c| c.size) {
            Some(size) => eval(q, size) == Some(true),
            None => false,
        }
    }
}
