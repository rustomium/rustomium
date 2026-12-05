//! The cascade and computed-value computation.
//!
//! <https://www.w3.org/TR/css-cascade-5/#cascading> — declarations are
//! sorted by origin and importance, element-attached (style attribute),
//! layer, specificity and order of appearance; the highest-priority
//! declaration of each property wins. `revert`/`revert-layer` roll back to
//! lower origins/layers. Custom properties are resolved first (with
//! `var()` cycle detection), then `direction` (to map flow-relative
//! properties), then all other properties, which are computed into
//! [`ComputedValues`].

use std::sync::Arc;

use crate::fxhash::FxHashMap;

use rustomium_css_parser::{ComponentValue, Function, SimpleBlock, Token};
use rustomium_dom::{Dom, NodeId};

use crate::color::SpecifiedColor;
use crate::computed::FlexBasis;
use crate::computed::{
    BorderStyle, Clear, ComputedValues, Content, ContentItem, Corners, Device, Direction, Display,
    DisplayInside, DisplayOutside, Float, Font, LengthPercentage, LengthPercentageAuto, LineHeight,
    MaxSize, Overflow, Position, Px, Size, TextAlign, VerticalAlign,
};
use crate::input::{Input, split_commas};
use crate::properties::FlexBasisSpec;
use crate::properties::{
    ClearSpec, ContentItemSpec, ContentSpec, CssWide, CustomValue, DeclarationBlock, DeclaredValue,
    FloatSpec, FontSizeSpec, FontWeightSpec, LPAuto, LineHeightSpec, LineWidth, LonghandId,
    MaxSizeSpec, PropertyDeclaration, SizeSpec, SpecifiedValue, TextAlignSpec, VerticalAlignSpec,
    parse_longhand_value, parse_shorthand,
};
use crate::selectors::PseudoElement;
use crate::values::{Context, SpecifiedLP};

/// Custom properties of an element (all inherited).
/// Computed custom properties of an element.
///
/// Elements inherit all their parent's custom properties, and pages often
/// define hundreds (design-system tokens on `:root`), so a plain map copied
/// for every element that declares one made style resolution quadratic in
/// practice. This map shares an immutable `base` with its ancestors and
/// keeps its own changes in a small `overlay`, which is folded into a new
/// base once it grows past [`MAX_OVERLAY`].
#[derive(Debug, Clone, Default)]
pub(crate) struct CustomProperties {
    base: Arc<FxHashMap<Arc<str>, Arc<[ComponentValue]>>>,
    /// Changes over `base` (`None`: removed).
    overlay: FxHashMap<Arc<str>, Option<Arc<[ComponentValue]>>>,
}

/// Most overlay entries before they are folded into a new base (see
/// [`CustomProperties::overlay_limit`]).
const MAX_OVERLAY: usize = 32;

impl CustomProperties {
    pub(crate) fn get(&self, name: &str) -> Option<&Arc<[ComponentValue]>> {
        if self.overlay.is_empty() {
            return self.base.get(name);
        }
        match self.overlay.get(name) {
            Some(v) => v.as_ref(),
            None => self.base.get(name),
        }
    }

    /// The overlay size past which it is folded into a new base: a fixed
    /// floor, and a fraction of the base, so that elements declaring a few
    /// dozen properties below a design system's hundreds keep sharing its
    /// base (copying it for each of them was a large part of restyles, and
    /// a shared base keeps [`CustomProperties::same_values`] cheap).
    fn overlay_limit(&self) -> usize {
        MAX_OVERLAY.max(self.base.len() / 16)
    }

    pub(crate) fn insert(&mut self, name: Arc<str>, value: Arc<[ComponentValue]>) {
        self.overlay.insert(name, Some(value));
    }

    pub(crate) fn remove(&mut self, name: &str) {
        if self.base.contains_key(name) {
            self.overlay.insert(name.into(), None);
        } else {
            self.overlay.remove(name);
        }
    }

    /// Folds a large overlay into a new shared base.
    fn compact(&mut self) {
        if self.overlay.len() <= self.overlay_limit() {
            return;
        }
        let mut base = (*self.base).clone();
        for (k, v) in self.overlay.drain() {
            match v {
                Some(v) => {
                    base.insert(k, v);
                }
                None => {
                    base.remove(&k);
                }
            }
        }
        self.base = Arc::new(base);
    }

    /// The map's own `Arc` of `name`, to share it when inserting.
    fn key(&self, name: &str) -> Option<Arc<str>> {
        if let Some((k, _)) = self.overlay.get_key_value(name) {
            return Some(k.clone());
        }
        self.base.get_key_value(name).map(|(k, _)| k.clone())
    }

    /// Every property (in no particular order).
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&Arc<str>, &Arc<[ComponentValue]>)> {
        self.base
            .iter()
            .filter(|(k, _)| !self.overlay.contains_key(&***k))
            .chain(
                self.overlay
                    .iter()
                    .filter_map(|(k, v)| Some((k, v.as_ref()?))),
            )
    }

    /// Whether both define the same properties with the same values.
    pub(crate) fn same_values(&self, other: &CustomProperties) -> bool {
        if Arc::ptr_eq(&self.base, &other.base) {
            // Only the overlays can differ.
            let same =
                |a: Option<&Arc<[ComponentValue]>>, b: Option<&Arc<[ComponentValue]>>| match (a, b)
                {
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
                    (None, None) => true,
                    _ => false,
                };
            return self
                .overlay
                .keys()
                .chain(other.overlay.keys())
                .all(|k| same(self.get(k), other.get(k)));
        }
        let mut count = 0usize;
        for (k, v) in self.iter() {
            count += 1;
            match other.get(k) {
                Some(o) if Arc::ptr_eq(o, v) || o == v => {}
                _ => return false,
            }
        }
        count == other.iter().count()
    }
}

/// Maximum number of tokens a single `var()` substitution may produce
/// (protects against exponential expansion).
const MAX_SUBSTITUTION_TOKENS: usize = 100_000;

/// The cascade priority of a declaration block (higher wins).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct CascadeKey {
    /// Origin and importance: UA, user, author, author !important,
    /// user !important, UA !important.
    pub level: u8,
    /// Shadow-tree context (CSS Scoping): for normal declarations, rules
    /// from the element's own tree (255) beat rules from shadow trees
    /// inside it (`:host`, `::slotted()`: 255 - depth); for `!important`
    /// ones the inner trees win (depth vs. 0).
    pub context: u8,
    /// Element-attached (style attribute).
    pub attached: bool,
    /// Layer rank (already inverted for important declarations).
    pub layer: u32,
    /// Specificity.
    pub specificity: u32,
    /// Order of appearance.
    pub order: u32,
}

impl CascadeKey {
    /// The origin a level belongs to (0 UA, 1 user, 2 author).
    fn origin(self) -> u8 {
        match self.level {
            0 | 5 => 0,
            1 | 4 => 1,
            _ => 2,
        }
    }
}

/// A declaration block that applies, with its priority. `important`
/// selects which declarations of the block this entry contributes.
#[derive(Debug, Clone)]
pub(crate) struct ApplicableBlock<'a> {
    pub key: CascadeKey,
    pub block: &'a Arc<DeclarationBlock>,
    pub important: bool,
}

/// Inputs to computing one element's (or pseudo-element's) style.
#[derive(Debug)]
pub(crate) struct ComputeInputs<'a> {
    pub parent: &'a ComputedValues,
    pub parent_custom: &'a Arc<CustomProperties>,
    pub root_font_size: Px,
    pub root_line_height: Px,
    pub device: &'a Device,
    pub is_root: bool,
    /// The parent box's display, for flex/grid item blockification.
    pub parent_display: Option<Display>,
    pub dom: &'a Dom,
    pub element: NodeId,
    pub pseudo: Option<PseudoElement>,
    /// Content-box width/height of the nearest query containers (`cq*`
    /// units).
    pub container: (Option<Px>, Option<Px>),
}

#[derive(Debug, Clone, Copy)]
enum Slot<'a> {
    Empty,
    Won(LonghandId, &'a DeclaredValue),
    /// `revert`: ignore declarations from this origin.
    SkipOrigin(u8),
    /// `revert-layer`: ignore declarations from this level and layer.
    SkipLayer(u8, u32),
}

fn skip(slot: Slot<'_>, key: CascadeKey) -> bool {
    match slot {
        Slot::Won(..) => true,
        Slot::SkipOrigin(o) => key.origin() == o,
        Slot::SkipLayer(level, layer) => key.level == level && key.layer == layer,
        Slot::Empty => false,
    }
}

/// Resolved custom value state during the sweep.
#[derive(Debug, Clone, Copy)]
enum CustomSlot<'a> {
    Won(&'a CustomValue),
    SkipOrigin(u8),
    SkipLayer(u8, u32),
}

/// Iterates applicable declarations from highest to lowest priority.
fn for_each_declaration<'a>(
    blocks: &[ApplicableBlock<'a>],
    mut f: impl FnMut(CascadeKey, &'a PropertyDeclaration),
) {
    for b in blocks.iter().rev() {
        b.block.for_each_rev(|d| {
            if d.important == b.important {
                f(b.key, &d.decl);
            }
        });
    }
}

/// Runs the cascade and computes values.
pub(crate) fn compute(
    blocks: &[ApplicableBlock<'_>],
    inputs: &ComputeInputs<'_>,
) -> (ComputedValues, Arc<CustomProperties>) {
    // 1. Custom properties.
    let mut custom_slots: FxHashMap<&str, CustomSlot<'_>> = FxHashMap::default();
    let mut any_custom = false;
    for_each_declaration(blocks, |key, decl| {
        if let PropertyDeclaration::Custom(name, value) = decl {
            any_custom = true;
            let slot = custom_slots.get(&**name).copied();
            let skipped = match slot {
                Some(CustomSlot::Won(_)) => true,
                Some(CustomSlot::SkipOrigin(o)) => key.origin() == o,
                Some(CustomSlot::SkipLayer(l, y)) => key.level == l && key.layer == y,
                None => false,
            };
            if skipped {
                return;
            }
            let new = match value {
                CustomValue::CssWide(CssWide::Revert) => CustomSlot::SkipOrigin(key.origin()),
                CustomValue::CssWide(CssWide::RevertLayer) => {
                    CustomSlot::SkipLayer(key.level, key.layer)
                }
                v => CustomSlot::Won(v),
            };
            custom_slots.insert(name, new);
        }
    });
    let custom = if any_custom {
        match resolve_custom_properties(&custom_slots, inputs.parent_custom) {
            Some(c) => Arc::new(c),
            // Declarations that repeat the inherited values (design-system
            // tokens re-applied on nested theme containers) share the
            // parent's map, which also keeps style sharing possible.
            None => inputs.parent_custom.clone(),
        }
    } else {
        inputs.parent_custom.clone()
    };

    // 2. `direction` first (flow-relative properties depend on it).
    let mut dir_slot = Slot::Empty;
    for_each_declaration(blocks, |key, decl| {
        if let PropertyDeclaration::Longhand(LonghandId::Direction, v) = decl
            && !skip(dir_slot, key)
        {
            dir_slot = sweep_one(LonghandId::Direction, v, key);
        }
    });
    let direction = match resolve_slot(dir_slot, &custom) {
        Some(Resolved::Value(SpecifiedValue::Direction(d))) => d,
        Some(Resolved::Initial) => Direction::Ltr,
        _ => inputs.parent.direction,
    };

    // 3. All other longhands.
    let mut slots: Vec<Slot<'_>> = vec![Slot::Empty; LonghandId::COUNT];
    for_each_declaration(blocks, |key, decl| {
        if let PropertyDeclaration::Longhand(id, v) = decl {
            let phys = id.to_physical(direction);
            let i = phys as usize;
            if skip(slots[i], key) {
                return;
            }
            slots[i] = sweep_one(*id, v, key);
        }
    });

    let mut cv = ComputedValues::inherited_from(inputs.parent);
    cv.direction = direction;
    let mut computer = Computer {
        inputs,
        ctx: Context {
            font_size: inputs.parent.font.size,
            root_font_size: inputs.root_font_size,
            line_height: 0.0,
            root_line_height: inputs.root_line_height,
            viewport_width: inputs.device.viewport_width,
            viewport_height: inputs.device.viewport_height,
            container_width: inputs.container.0,
            container_height: inputs.container.1,
        },
        scheme: inputs.device.color_scheme,
    };
    let resolved: Vec<(LonghandId, Resolved)> = LonghandId::ALL
        .iter()
        .filter_map(|&id| {
            if id == LonghandId::Direction {
                return None;
            }
            resolve_slot(slots[id as usize], &custom).map(|r| (id, r))
        })
        .collect();
    let get = |id: LonghandId| resolved.iter().find(|(i, _)| *i == id).map(|(_, r)| r);

    // Fonts first (em units depend on font-size), then color, line-height, the rest.
    let font_ids = [
        LonghandId::FontFamily,
        LonghandId::FontStyle,
        LonghandId::FontWeight,
        LonghandId::FontStretch,
        LonghandId::FontSize,
    ];
    if font_ids.iter().any(|id| get(*id).is_some()) {
        let mut font: Font = (*inputs.parent.font).clone();
        for id in font_ids {
            if let Some(r) = get(id) {
                computer.apply_font(id, r, &mut font);
            }
        }
        cv.font = Arc::new(font);
    }
    computer.ctx.font_size = cv.font.size;
    if let Some(r) = get(LonghandId::ColorScheme) {
        computer.apply(LonghandId::ColorScheme, r, &mut cv);
    }
    computer.scheme = cv.color_scheme.used(inputs.device.color_scheme);
    if let Some(r) = get(LonghandId::Color) {
        computer.apply(LonghandId::Color, r, &mut cv);
    }
    if let Some(r) = get(LonghandId::LineHeight) {
        computer.apply(LonghandId::LineHeight, r, &mut cv);
    }
    computer.ctx.line_height = cv.line_height_px(cv.font.size * 1.2);
    // `currentcolor` initial values follow the element's own colour.
    cv.text_decoration_color = cv.color;
    crate::background::fix_current_color_shadows(&mut cv);
    for side in [
        &mut cv.border.top,
        &mut cv.border.right,
        &mut cv.border.bottom,
        &mut cv.border.left,
    ] {
        side.color = cv.color;
    }
    for (id, r) in &resolved {
        if font_ids.contains(id)
            || matches!(
                id,
                LonghandId::Color | LonghandId::LineHeight | LonghandId::ColorScheme
            )
        {
            continue;
        }
        computer.apply(*id, r, &mut cv);
    }
    // Inherited SVG properties set on the element itself (for `<use>`).
    let svg_specified = resolved
        .iter()
        .filter(|(_, r)| matches!(r, Resolved::Value(_) | Resolved::Initial))
        .fold(0, |m, (id, _)| m | crate::svg::specified_bit(*id));
    crate::svg::set_specified(svg_specified, &mut cv);
    fixup(&mut cv, inputs);
    (cv, custom)
}

fn sweep_one<'a>(id: LonghandId, v: &'a DeclaredValue, key: CascadeKey) -> Slot<'a> {
    match v {
        DeclaredValue::CssWide(CssWide::Revert) => Slot::SkipOrigin(key.origin()),
        DeclaredValue::CssWide(CssWide::RevertLayer) => Slot::SkipLayer(key.level, key.layer),
        v => Slot::Won(id, v),
    }
}

/// A winning value after `var()` substitution.
#[derive(Debug, Clone)]
enum Resolved {
    Value(SpecifiedValue),
    Inherit,
    Initial,
    /// `unset` (or invalid at computed-value time).
    Unset,
}

fn resolve_slot(slot: Slot<'_>, custom: &CustomProperties) -> Option<Resolved> {
    match slot {
        Slot::Empty => None,
        // Reverted past the UA origin: behaves like `unset`.
        Slot::SkipOrigin(_) | Slot::SkipLayer(..) => Some(Resolved::Unset),
        Slot::Won(id, v) => Some(match v {
            DeclaredValue::Value(v) => Resolved::Value(v.clone()),
            DeclaredValue::CssWide(CssWide::Inherit) => Resolved::Inherit,
            DeclaredValue::CssWide(CssWide::Initial) => Resolved::Initial,
            DeclaredValue::CssWide(_) => Resolved::Unset,
            DeclaredValue::Unparsed(u) => {
                let Some(tokens) = substitute(&u.tokens, custom) else {
                    return Some(Resolved::Unset);
                };
                let mut input = Input::new(&tokens);
                if let Some(k) = input.ident().and_then(CssWide::from_ident)
                    && input.is_exhausted()
                {
                    return Some(match k {
                        CssWide::Inherit => Resolved::Inherit,
                        CssWide::Initial => Resolved::Initial,
                        _ => Resolved::Unset,
                    });
                }
                let parsed = match u.shorthand {
                    Some(sh) => parse_shorthand(sh, &tokens)
                        .and_then(|vals| vals.into_iter().find(|(i, _)| *i == id).map(|(_, v)| v)),
                    None => parse_longhand_value(id, &tokens),
                };
                match parsed {
                    Some(v) => Resolved::Value(v),
                    None => Resolved::Unset,
                }
            }
        }),
    }
}

/// Looks up custom properties by name (for `var()` substitution).
pub(crate) trait VarLookup {
    fn var(&self, name: &str) -> Option<&Arc<[ComponentValue]>>;
}

impl VarLookup for CustomProperties {
    fn var(&self, name: &str) -> Option<&Arc<[ComponentValue]>> {
        self.get(name)
    }
}

/// The parent's custom properties seen through an element's own
/// declarations (`None`: removed), while they are being resolved: nothing
/// of the parent is copied unless the result differs from it.
struct CustomView<'p, 'a> {
    parent: &'p CustomProperties,
    local: FxHashMap<&'a str, Option<Arc<[ComponentValue]>>>,
}

impl VarLookup for CustomView<'_, '_> {
    fn var(&self, name: &str) -> Option<&Arc<[ComponentValue]>> {
        match self.local.get(name) {
            Some(v) => v.as_ref(),
            None => self.parent.get(name),
        }
    }
}

/// Resolves the element's custom properties: inherited ones overridden by
/// declared ones, with `var()` references substituted and cycles made
/// invalid (removed). `None` if they are the parent's.
///
/// <https://www.w3.org/TR/css-variables-1/#cycles>
fn resolve_custom_properties<'a>(
    slots: &FxHashMap<&'a str, CustomSlot<'a>>,
    parent: &CustomProperties,
) -> Option<CustomProperties> {
    let same = |a: Option<&Arc<[ComponentValue]>>, b: Option<&Arc<[ComponentValue]>>| match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b) || **a == **b,
        (None, None) => true,
        _ => false,
    };
    // The element's declarations are resolved in a view over the parent's
    // map; the map is copied only if the result differs from it (elements
    // that re-declare inherited values, such as a design system's tokens
    // set again on every component, keep sharing it without a copy).
    let mut view = CustomView {
        parent,
        local: FxHashMap::default(),
    };
    let mut pending: FxHashMap<&'a str, &'a [ComponentValue]> = FxHashMap::default();
    for (&name, &slot) in slots {
        match slot {
            CustomSlot::Won(CustomValue::Tokens(t)) => {
                if crate::input::contains_var(t) {
                    pending.insert(name, t);
                    // Pending names are unset until resolved, so lookups
                    // during resolution see only resolved or inherited
                    // values.
                    view.local.insert(name, None);
                } else {
                    view.local.insert(name, Some(t.clone()));
                }
            }
            CustomSlot::Won(CustomValue::CssWide(CssWide::Initial)) => {
                view.local.insert(name, None);
            }
            // `inherit`, `unset` (custom properties inherit) and reverted
            // properties keep the inherited value.
            _ => {}
        }
    }
    if !pending.is_empty() {
        #[derive(Clone, Copy, PartialEq)]
        enum State {
            Visiting,
            Done,
        }
        fn visit<'a>(
            name: &'a str,
            pending: &FxHashMap<&'a str, &'a [ComponentValue]>,
            view: &mut CustomView<'_, 'a>,
            state: &mut FxHashMap<&'a str, State>,
            depth: u32,
        ) {
            if state.contains_key(name) {
                return;
            }
            let Some(&tokens) = pending.get(name) else {
                return;
            };
            if depth > 256 {
                state.insert(name, State::Done);
                return;
            }
            state.insert(name, State::Visiting);
            // Resolve dependencies first.
            let mut deps = Vec::new();
            collect_var_names(tokens, &mut deps);
            let mut cyclic = false;
            for d in deps {
                if let Some((&d, _)) = pending.get_key_value(d) {
                    if state.get(d) == Some(&State::Visiting) {
                        cyclic = true;
                        continue;
                    }
                    visit(d, pending, view, state, depth + 1);
                    if state.get(d) == Some(&State::Visiting) {
                        cyclic = true;
                    }
                }
            }
            // Properties in a cycle stay unset; so do properties
            // referencing them without a fallback (failed substitution).
            if !cyclic && let Some(v) = substitute(tokens, view) {
                view.local.insert(name, Some(v.into()));
            }
            state.insert(name, State::Done);
        }
        let mut state: FxHashMap<&'a str, State> = FxHashMap::default();
        for &name in pending.keys() {
            visit(name, &pending, &mut view, &mut state, 0);
        }
    }
    let mut out: Option<CustomProperties> = None;
    for (name, v) in view.local {
        let inherited = parent.get(name);
        if same(v.as_ref(), inherited) {
            continue;
        }
        let out = out.get_or_insert_with(|| parent.clone());
        match v {
            Some(v) => {
                let key = parent.key(name).unwrap_or_else(|| name.into());
                out.insert(key, v);
            }
            None => out.remove(name),
        }
    }
    out.map(|mut out| {
        out.compact();
        out
    })
}

fn collect_var_names<'a>(values: &'a [ComponentValue], out: &mut Vec<&'a str>) {
    for v in values {
        match v {
            ComponentValue::Function(f) => {
                if f.name.eq_ignore_ascii_case("var")
                    && let Some(name) = Input::new(&f.arguments).ident()
                {
                    out.push(name);
                }
                collect_var_names(&f.arguments, out);
            }
            ComponentValue::Block(b) => collect_var_names(&b.contents, out),
            ComponentValue::Token(..) => {}
        }
    }
}

/// Substitutes `var()` (and `env()`) references; `None` if invalid.
///
/// <https://www.w3.org/TR/css-variables-1/#substitute-a-var>
pub(crate) fn substitute(
    values: &[ComponentValue],
    custom: &impl VarLookup,
) -> Option<Vec<ComponentValue>> {
    let mut out = Vec::with_capacity(values.len());
    let mut budget = MAX_SUBSTITUTION_TOKENS;
    substitute_into(values, custom, &mut out, &mut budget, 0)?;
    Some(out)
}

fn substitute_into(
    values: &[ComponentValue],
    custom: &impl VarLookup,
    out: &mut Vec<ComponentValue>,
    budget: &mut usize,
    depth: u32,
) -> Option<()> {
    if depth > 64 {
        return None;
    }
    for v in values {
        match v {
            ComponentValue::Function(f)
                if f.name.eq_ignore_ascii_case("var") || f.name.eq_ignore_ascii_case("env") =>
            {
                let is_var = f.name.eq_ignore_ascii_case("var");
                let parts = split_once_comma(&f.arguments);
                let mut name_input = Input::new(parts.0);
                let name = name_input.ident()?;
                if !name_input.is_exhausted() {
                    return None;
                }
                let value: Option<Arc<[ComponentValue]>> = if is_var {
                    if !name.starts_with("--") {
                        return None;
                    }
                    custom.var(name).cloned()
                } else {
                    env_value(name)
                };
                match (value, parts.1) {
                    (Some(v), _) => {
                        *budget = budget.checked_sub(v.len())?;
                        out.extend(v.iter().cloned());
                    }
                    (None, Some(fallback)) => {
                        substitute_into(fallback, custom, out, budget, depth + 1)?;
                    }
                    (None, None) => return None,
                }
            }
            ComponentValue::Function(f) => {
                let mut args = Vec::with_capacity(f.arguments.len());
                substitute_into(&f.arguments, custom, &mut args, budget, depth + 1)?;
                out.push(ComponentValue::Function(Function {
                    name: f.name.clone(),
                    arguments: args,
                    location: f.location,
                }));
            }
            ComponentValue::Block(b) => {
                let mut contents = Vec::with_capacity(b.contents.len());
                substitute_into(&b.contents, custom, &mut contents, budget, depth + 1)?;
                out.push(ComponentValue::Block(SimpleBlock {
                    kind: b.kind,
                    contents,
                    location: b.location,
                }));
            }
            other => {
                *budget = budget.checked_sub(1)?;
                out.push(other.clone());
            }
        }
    }
    Some(())
}

/// `env()` values: safe-area insets are 0; others are unknown.
fn env_value(name: &str) -> Option<Arc<[ComponentValue]>> {
    if name.starts_with("safe-area-inset-") || name.starts_with("titlebar-area-") {
        let v = rustomium_css_parser::parse_component_values("0px").output;
        return Some(v.into());
    }
    None
}

fn split_once_comma(values: &[ComponentValue]) -> (&[ComponentValue], Option<&[ComponentValue]>) {
    match values
        .iter()
        .position(|v| matches!(v.token(), Some(Token::Comma)))
    {
        Some(p) => (&values[..p], Some(&values[p + 1..])),
        None => (values, None),
    }
}

struct Computer<'a, 'b> {
    inputs: &'a ComputeInputs<'b>,
    ctx: Context,
    /// The element's used colour scheme (`color-scheme` and the user's
    /// preference), for `light-dark()`.
    scheme: crate::computed::ColorScheme,
}

fn lpa(v: &LPAuto, ctx: &Context) -> LengthPercentageAuto {
    match v {
        LPAuto::Auto => LengthPercentageAuto::Auto,
        LPAuto::LP(lp) => LengthPercentageAuto::LengthPercentage(lp.compute(ctx)),
    }
}

fn size(v: &SizeSpec, ctx: &Context) -> Size {
    match v {
        SizeSpec::Auto => Size::Auto,
        SizeSpec::LP(lp) => Size::LengthPercentage(lp.compute(ctx)),
        SizeSpec::MinContent => Size::MinContent,
        SizeSpec::MaxContent => Size::MaxContent,
        SizeSpec::FitContent => Size::FitContent,
    }
}

fn max_size(v: &MaxSizeSpec, ctx: &Context) -> MaxSize {
    match v {
        MaxSizeSpec::None => MaxSize::None,
        MaxSizeSpec::LP(lp) => MaxSize::LengthPercentage(lp.compute(ctx)),
        MaxSizeSpec::MinContent => MaxSize::MinContent,
        MaxSizeSpec::MaxContent => MaxSize::MaxContent,
        MaxSizeSpec::FitContent => MaxSize::FitContent,
    }
}

/// Snaps a line width to device pixels (CSS Values 4 §6.2: line widths
/// ≥ 1 device pixel are floored to whole device pixels; smaller non-zero
/// widths become one device pixel).
fn snap_line_width(px: Px, dpr: f32) -> Px {
    if px <= 0.0 || !px.is_finite() {
        return 0.0;
    }
    let dpr = if dpr > 0.0 { dpr } else { 1.0 };
    let device = px * dpr;
    if device < 1.0 {
        1.0 / dpr
    } else {
        device.floor() / dpr
    }
}

fn bolder(w: f32) -> f32 {
    if w < 350.0 {
        400.0
    } else if w < 550.0 {
        700.0
    } else if w < 900.0 {
        900.0
    } else {
        w
    }
}

fn lighter(w: f32) -> f32 {
    if w < 100.0 {
        w
    } else if w < 550.0 {
        100.0
    } else if w < 750.0 {
        400.0
    } else {
        700.0
    }
}

impl Computer<'_, '_> {
    fn parent(&self) -> &ComputedValues {
        self.inputs.parent
    }

    fn apply_font(&mut self, id: LonghandId, r: &Resolved, font: &mut Font) {
        let parent = &self.inputs.parent.font;
        let initial = &ComputedValues::initial_ref().font;
        let inherit = match r {
            Resolved::Inherit | Resolved::Unset => true,
            Resolved::Initial => false,
            Resolved::Value(v) => {
                match (id, v) {
                    (LonghandId::FontFamily, SpecifiedValue::FontFamily(f)) => {
                        font.family = f.clone();
                    }
                    (LonghandId::FontStyle, SpecifiedValue::FontStyle(s)) => font.style = *s,
                    (LonghandId::FontStretch, SpecifiedValue::FontStretch(s)) => font.stretch = *s,
                    (LonghandId::FontWeight, SpecifiedValue::FontWeight(w)) => {
                        font.weight = match w {
                            FontWeightSpec::Absolute(w) => *w,
                            FontWeightSpec::Bolder => bolder(parent.weight),
                            FontWeightSpec::Lighter => lighter(parent.weight),
                        };
                    }
                    (LonghandId::FontSize, SpecifiedValue::FontSize(s)) => {
                        let ctx = Context {
                            font_size: parent.size,
                            ..self.ctx
                        };
                        let px = match s {
                            FontSizeSpec::Keyword(f) => 16.0 * f,
                            FontSizeSpec::Smaller => parent.size / 1.2,
                            FontSizeSpec::Larger => parent.size * 1.2,
                            FontSizeSpec::LP(lp) => {
                                // `rem` on the root refers to the initial font size.
                                lp.compute(&ctx).resolve(parent.size)
                            }
                        };
                        font.size = if px.is_finite() {
                            px.max(0.0)
                        } else {
                            parent.size
                        };
                    }
                    _ => {}
                }
                return;
            }
        };
        let src = if inherit { &**parent } else { initial };
        match id {
            LonghandId::FontFamily => font.family = src.family.clone(),
            LonghandId::FontStyle => font.style = src.style,
            LonghandId::FontWeight => font.weight = src.weight,
            LonghandId::FontStretch => font.stretch = src.stretch,
            LonghandId::FontSize => font.size = src.size,
            _ => {}
        }
    }

    fn color(&self, c: &SpecifiedColor, current: crate::computed::Rgba) -> crate::computed::Rgba {
        c.to_rgba(current, self.scheme)
    }

    fn apply(&mut self, id: LonghandId, r: &Resolved, cv: &mut ComputedValues) {
        let inherit = match r {
            Resolved::Inherit => true,
            Resolved::Initial => false,
            Resolved::Unset => id.is_inherited(),
            Resolved::Value(v) => {
                self.apply_value(id, v, cv);
                return;
            }
        };
        if inherit {
            let parent = self.parent().clone();
            copy_field(id, &parent, cv);
        } else {
            let mut initial = ComputedValues::initial();
            // `currentcolor` initial values.
            initial.text_decoration_color = cv.color;
            for s in [
                &mut initial.border.top,
                &mut initial.border.right,
                &mut initial.border.bottom,
                &mut initial.border.left,
            ] {
                s.color = cv.color;
            }
            copy_field(id, &initial, cv);
        }
    }

    fn apply_value(&mut self, id: LonghandId, v: &SpecifiedValue, cv: &mut ComputedValues) {
        use LonghandId as L;
        use SpecifiedValue as V;
        let ctx = self.ctx;
        // Float/clear logical values map against the containing block's direction.
        let cb_dir = self.parent().direction;
        match (id, v) {
            (L::Display, V::Display(d)) => cv.display = *d,
            (L::Position, V::Position(p)) => cv.position = *p,
            (L::Float, V::Float(f)) => {
                cv.float = match (f, cb_dir) {
                    (FloatSpec::None, _) => Float::None,
                    (FloatSpec::Left, _)
                    | (FloatSpec::InlineStart, Direction::Ltr)
                    | (FloatSpec::InlineEnd, Direction::Rtl) => Float::Left,
                    _ => Float::Right,
                }
            }
            (L::Clear, V::Clear(c)) => {
                cv.clear = match (c, cb_dir) {
                    (ClearSpec::None, _) => Clear::None,
                    (ClearSpec::Both, _) => Clear::Both,
                    (ClearSpec::Left, _)
                    | (ClearSpec::InlineStart, Direction::Ltr)
                    | (ClearSpec::InlineEnd, Direction::Rtl) => Clear::Left,
                    _ => Clear::Right,
                }
            }
            (L::BoxSizing, V::BoxSizing(b)) => cv.box_sizing = *b,
            (L::OverflowX, V::Overflow(o)) => cv.overflow_x = *o,
            (L::OverflowY, V::Overflow(o)) => cv.overflow_y = *o,
            (L::Top, V::LPAuto(v)) => cv.inset.top = lpa(v, &ctx),
            (L::Right, V::LPAuto(v)) => cv.inset.right = lpa(v, &ctx),
            (L::Bottom, V::LPAuto(v)) => cv.inset.bottom = lpa(v, &ctx),
            (L::Left, V::LPAuto(v)) => cv.inset.left = lpa(v, &ctx),
            (L::MarginTop, V::LPAuto(v)) => cv.margin.top = lpa(v, &ctx),
            (L::MarginRight, V::LPAuto(v)) => cv.margin.right = lpa(v, &ctx),
            (L::MarginBottom, V::LPAuto(v)) => cv.margin.bottom = lpa(v, &ctx),
            (L::MarginLeft, V::LPAuto(v)) => cv.margin.left = lpa(v, &ctx),
            (L::PaddingTop, V::LP(v)) => cv.padding.top = v.compute(&ctx),
            (L::PaddingRight, V::LP(v)) => cv.padding.right = v.compute(&ctx),
            (L::PaddingBottom, V::LP(v)) => cv.padding.bottom = v.compute(&ctx),
            (L::PaddingLeft, V::LP(v)) => cv.padding.left = v.compute(&ctx),
            (L::ZIndex, V::ZIndex(z)) => cv.z_index = *z,
            (L::Width, V::Size(s)) => cv.width = size(s, &ctx),
            (L::Height, V::Size(s)) => cv.height = size(s, &ctx),
            (L::MinWidth, V::Size(s)) => cv.min_width = size(s, &ctx),
            (L::MinHeight, V::Size(s)) => cv.min_height = size(s, &ctx),
            (L::MaxWidth, V::MaxSize(s)) => cv.max_width = max_size(s, &ctx),
            (L::MaxHeight, V::MaxSize(s)) => cv.max_height = max_size(s, &ctx),
            (
                L::BorderTopWidth | L::BorderRightWidth | L::BorderBottomWidth | L::BorderLeftWidth,
                V::LineWidth(w),
            ) => {
                let px = match w {
                    LineWidth::Thin => 1.0,
                    LineWidth::Medium => 3.0,
                    LineWidth::Thick => 5.0,
                    LineWidth::Length(l) => l.compute(&ctx).px,
                };
                let px = snap_line_width(px, self.inputs.device.device_pixel_ratio);
                match id {
                    L::BorderTopWidth => cv.border.top.width = px,
                    L::BorderRightWidth => cv.border.right.width = px,
                    L::BorderBottomWidth => cv.border.bottom.width = px,
                    _ => cv.border.left.width = px,
                }
            }
            (L::BorderTopStyle, V::BorderStyle(s)) => cv.border.top.style = *s,
            (L::BorderRightStyle, V::BorderStyle(s)) => cv.border.right.style = *s,
            (L::BorderBottomStyle, V::BorderStyle(s)) => cv.border.bottom.style = *s,
            (L::BorderLeftStyle, V::BorderStyle(s)) => cv.border.left.style = *s,
            (L::BorderTopColor, V::Color(c)) => cv.border.top.color = self.color(c, cv.color),
            (L::BorderRightColor, V::Color(c)) => cv.border.right.color = self.color(c, cv.color),
            (L::BorderBottomColor, V::Color(c)) => {
                cv.border.bottom.color = self.color(c, cv.color);
            }
            (L::BorderLeftColor, V::Color(c)) => cv.border.left.color = self.color(c, cv.color),
            (L::BorderTopLeftRadius, V::Radius(h, v)) => {
                cv.border_radius.top_left = (h.compute(&ctx), v.compute(&ctx));
            }
            (L::BorderTopRightRadius, V::Radius(h, v)) => {
                cv.border_radius.top_right = (h.compute(&ctx), v.compute(&ctx));
            }
            (L::BorderBottomRightRadius, V::Radius(h, v)) => {
                cv.border_radius.bottom_right = (h.compute(&ctx), v.compute(&ctx));
            }
            (L::BorderBottomLeftRadius, V::Radius(h, v)) => {
                cv.border_radius.bottom_left = (h.compute(&ctx), v.compute(&ctx));
            }
            (L::VerticalAlign, V::VerticalAlign(v)) => {
                cv.vertical_align = match v {
                    VerticalAlignSpec::Keyword(k) => *k,
                    VerticalAlignSpec::LP(lp) => VerticalAlign::LengthPercentage(lp.compute(&ctx)),
                };
            }
            (L::BackgroundColor, V::Color(c)) => cv.background_color = self.color(c, cv.color),
            (L::Opacity, V::Opacity(o)) => cv.opacity = *o,
            (L::TextDecorationLine, V::TextDecorationLine(l)) => cv.text_decoration_line = *l,
            (L::TextDecorationStyle, V::TextDecorationStyle(s)) => cv.text_decoration_style = *s,
            (L::TextDecorationColor, V::Color(c)) => {
                cv.text_decoration_color = self.color(c, cv.color);
            }
            (L::Content, V::Content(c)) => cv.content = self.content(c),
            (L::Color, V::Color(c)) => {
                // `currentcolor` in `color` means the inherited colour.
                cv.color = self.color(c, self.parent().color);
            }
            (L::LineHeight, V::LineHeight(lh)) => {
                cv.line_height = match lh {
                    LineHeightSpec::Normal => LineHeight::Normal,
                    LineHeightSpec::Number(n) => LineHeight::Number(*n),
                    LineHeightSpec::LP(lp) => {
                        LineHeight::Length(lp.compute(&ctx).resolve(cv.font.size))
                    }
                };
            }
            (L::TextAlign, V::TextAlign(t)) => {
                cv.text_align = match t {
                    TextAlignSpec::Start => TextAlign::Start,
                    TextAlignSpec::End => TextAlign::End,
                    TextAlignSpec::Left => TextAlign::Left,
                    TextAlignSpec::Right => TextAlign::Right,
                    TextAlignSpec::Center => TextAlign::Center,
                    TextAlignSpec::Justify => TextAlign::Justify,
                    TextAlignSpec::MatchParent => {
                        let p = self.parent();
                        match (p.text_align, p.direction) {
                            (TextAlign::Start, Direction::Ltr)
                            | (TextAlign::End, Direction::Rtl) => TextAlign::Left,
                            (TextAlign::Start, Direction::Rtl)
                            | (TextAlign::End, Direction::Ltr) => TextAlign::Right,
                            (other, _) => other,
                        }
                    }
                    TextAlignSpec::ThCenter => match self.parent().text_align {
                        TextAlign::Start => TextAlign::Center,
                        other => other,
                    },
                };
            }
            (L::TextIndent, V::LP(lp)) => cv.text_indent = lp.compute(&ctx),
            (L::WhiteSpaceCollapse, V::WhiteSpaceCollapse(w)) => cv.white_space_collapse = *w,
            (L::TextWrapMode, V::TextWrapMode(w)) => cv.text_wrap_mode = *w,
            (L::TextTransform, V::TextTransform(t)) => cv.text_transform = *t,
            (L::LetterSpacing, V::Spacing(s)) => {
                cv.letter_spacing = s
                    .as_ref()
                    .map_or(0.0, |lp| lp.compute(&ctx).resolve(cv.font.size));
            }
            (L::WordSpacing, V::Spacing(s)) => {
                // Percentages refer to the width of a space; approximated as 0.25em.
                cv.word_spacing = s
                    .as_ref()
                    .map_or(0.0, |lp| lp.compute(&ctx).resolve(cv.font.size * 0.25));
            }
            (L::Visibility, V::Visibility(v)) => cv.visibility = *v,
            (L::ListStyleType, V::ListStyleType(t)) => cv.list_style_type = t.clone(),
            (L::ListStylePosition, V::ListStylePosition(p)) => cv.list_style_position = *p,
            (L::OverflowWrap, V::OverflowWrap(w)) => cv.overflow_wrap = *w,
            (L::FlexDirection, V::FlexDirection(d)) => cv.flex_direction = *d,
            (L::FlexWrap, V::FlexWrap(w)) => cv.flex_wrap = *w,
            (L::FlexGrow, V::Number(n)) => cv.flex_grow = *n,
            (L::FlexShrink, V::Number(n)) => cv.flex_shrink = *n,
            (L::FlexBasis, V::FlexBasis(b)) => {
                cv.flex_basis = match b {
                    FlexBasisSpec::Content => FlexBasis::Content,
                    FlexBasisSpec::Size(s) => FlexBasis::Size(size(s, &ctx)),
                };
            }
            (L::Order, V::Integer(n)) => cv.order = *n,
            (L::JustifyContent, V::Alignment(a)) => cv.justify_content = *a,
            (L::AlignContent, V::Alignment(a)) => cv.align_content = *a,
            (L::AlignItems, V::Alignment(a)) => cv.align_items = *a,
            (L::AlignSelf, V::Alignment(a)) => cv.align_self = *a,
            (L::RowGap, V::Gap(g)) => cv.row_gap = g.as_ref().map(|l| l.compute(&ctx)),
            (L::ColumnGap, V::Gap(g)) => cv.column_gap = g.as_ref().map(|l| l.compute(&ctx)),
            (L::TableLayout, V::TableLayout(t)) => cv.table_layout = *t,
            (L::BorderCollapse, V::BorderCollapse(b)) => cv.border_collapse = *b,
            (L::BorderSpacing, V::BorderSpacing(h, v)) => {
                let px = |l: &SpecifiedLP| {
                    let v = l.compute(&ctx).px;
                    if v.is_finite() { v.max(0.0) } else { 0.0 }
                };
                cv.border_spacing = (px(h), px(v));
            }
            (L::CaptionSide, V::CaptionSide(c)) => cv.caption_side = *c,
            (L::EmptyCells, V::EmptyCells(e)) => cv.empty_cells = *e,
            (L::Appearance, V::Ui(crate::ui::UiValue::Appearance(a))) => cv.appearance = *a,
            (L::AccentColor, V::Ui(crate::ui::UiValue::AutoColor(c))) => {
                cv.accent_color = c.as_ref().map(|c| self.color(c, cv.color));
            }
            (L::CaretColor, V::Ui(crate::ui::UiValue::AutoColor(c))) => {
                cv.caret_color = c.as_ref().map(|c| self.color(c, cv.color));
            }
            (L::ColorScheme, V::Ui(crate::ui::UiValue::ColorScheme(s))) => cv.color_scheme = *s,
            (L::UserSelect, V::Ui(crate::ui::UiValue::UserSelect(u))) => cv.user_select = *u,
            (L::PointerEvents, V::Ui(crate::ui::UiValue::PointerEvents(u))) => {
                cv.pointer_events = *u;
            }
            (_, V::Background(b)) => {
                let cx = crate::background::ComputeContext {
                    ctx: &ctx,
                    scheme: self.inputs.device.color_scheme,
                    current_color: cv.color,
                };
                crate::background::apply(id, b, &cx, cv);
            }
            (L::JustifyItems, V::Alignment(a)) => cv.justify_items = *a,
            (L::JustifySelf, V::Alignment(a)) => cv.justify_self = *a,
            (L::WebkitBoxAlign, V::Alignment(a)) => cv.webkit_box_align = Some(*a),
            (_, V::Grid(g)) => crate::grid::apply(id, g, &ctx, cv),
            (_, V::Transform(t)) => crate::transform::apply(id, t, &ctx, cv),
            (_, V::Animation(a)) => crate::animation::apply(id, a, cv),
            (_, V::Outline(o)) => crate::outline::apply(id, o, &ctx, self.scheme, cv),
            (_, V::Container(c)) => crate::container::apply(c, cv),
            (_, V::Svg(v)) => crate::svg::apply(id, v, &ctx, self.scheme, cv),
            _ => {}
        }
    }

    fn content(&self, c: &ContentSpec) -> Content {
        let is_box_pseudo = matches!(
            self.inputs.pseudo,
            Some(PseudoElement::Before | PseudoElement::After)
        );
        match c {
            ContentSpec::Normal => {
                if is_box_pseudo {
                    Content::None
                } else {
                    Content::Normal
                }
            }
            ContentSpec::None => Content::None,
            ContentSpec::Items(items) => {
                let mut out = Vec::new();
                for item in items {
                    match item {
                        ContentItemSpec::String(s) => out.push(ContentItem::String(s.clone())),
                        ContentItemSpec::Attr(name) => {
                            let value = self
                                .inputs
                                .dom
                                .element(self.inputs.element)
                                .and_then(|e| e.attribute(&name.to_ascii_lowercase()))
                                .unwrap_or("");
                            out.push(ContentItem::Attr(value.into()));
                        }
                        ContentItemSpec::OpenQuote => out.push(ContentItem::OpenQuote),
                        ContentItemSpec::CloseQuote => out.push(ContentItem::CloseQuote),
                        ContentItemSpec::NoOpenQuote
                        | ContentItemSpec::NoCloseQuote
                        | ContentItemSpec::Counter => {}
                    }
                }
                Content::Items(out.into())
            }
        }
    }
}

/// Copies one longhand's computed value from `src` to `dst`.
pub(crate) fn copy_field(id: LonghandId, src: &ComputedValues, dst: &mut ComputedValues) {
    use LonghandId as L;
    match id {
        L::Display => dst.display = src.display,
        L::Position => dst.position = src.position,
        L::Float => dst.float = src.float,
        L::Clear => dst.clear = src.clear,
        L::BoxSizing => dst.box_sizing = src.box_sizing,
        L::OverflowX => dst.overflow_x = src.overflow_x,
        L::OverflowY => dst.overflow_y = src.overflow_y,
        L::Top => dst.inset.top = src.inset.top,
        L::Right => dst.inset.right = src.inset.right,
        L::Bottom => dst.inset.bottom = src.inset.bottom,
        L::Left => dst.inset.left = src.inset.left,
        L::ZIndex => dst.z_index = src.z_index,
        L::Width => dst.width = src.width,
        L::Height => dst.height = src.height,
        L::MinWidth => dst.min_width = src.min_width,
        L::MinHeight => dst.min_height = src.min_height,
        L::MaxWidth => dst.max_width = src.max_width,
        L::MaxHeight => dst.max_height = src.max_height,
        L::MarginTop => dst.margin.top = src.margin.top,
        L::MarginRight => dst.margin.right = src.margin.right,
        L::MarginBottom => dst.margin.bottom = src.margin.bottom,
        L::MarginLeft => dst.margin.left = src.margin.left,
        L::PaddingTop => dst.padding.top = src.padding.top,
        L::PaddingRight => dst.padding.right = src.padding.right,
        L::PaddingBottom => dst.padding.bottom = src.padding.bottom,
        L::PaddingLeft => dst.padding.left = src.padding.left,
        L::BorderTopWidth => dst.border.top.width = src.border.top.width,
        L::BorderRightWidth => dst.border.right.width = src.border.right.width,
        L::BorderBottomWidth => dst.border.bottom.width = src.border.bottom.width,
        L::BorderLeftWidth => dst.border.left.width = src.border.left.width,
        L::BorderTopStyle => dst.border.top.style = src.border.top.style,
        L::BorderRightStyle => dst.border.right.style = src.border.right.style,
        L::BorderBottomStyle => dst.border.bottom.style = src.border.bottom.style,
        L::BorderLeftStyle => dst.border.left.style = src.border.left.style,
        L::BorderTopColor => dst.border.top.color = src.border.top.color,
        L::BorderRightColor => dst.border.right.color = src.border.right.color,
        L::BorderBottomColor => dst.border.bottom.color = src.border.bottom.color,
        L::BorderLeftColor => dst.border.left.color = src.border.left.color,
        L::BorderTopLeftRadius => dst.border_radius.top_left = src.border_radius.top_left,
        L::BorderTopRightRadius => dst.border_radius.top_right = src.border_radius.top_right,
        L::BorderBottomRightRadius => {
            dst.border_radius.bottom_right = src.border_radius.bottom_right;
        }
        L::BorderBottomLeftRadius => dst.border_radius.bottom_left = src.border_radius.bottom_left,
        L::VerticalAlign => dst.vertical_align = src.vertical_align,
        L::BackgroundColor => dst.background_color = src.background_color,
        L::Opacity => dst.opacity = src.opacity,
        L::TextDecorationLine => dst.text_decoration_line = src.text_decoration_line,
        L::TextDecorationStyle => dst.text_decoration_style = src.text_decoration_style,
        L::TextDecorationColor => dst.text_decoration_color = src.text_decoration_color,
        L::Content => dst.content = src.content.clone(),
        L::Color => dst.color = src.color,
        L::LineHeight => dst.line_height = src.line_height,
        L::TextAlign => dst.text_align = src.text_align,
        L::TextIndent => dst.text_indent = src.text_indent,
        L::Direction => dst.direction = src.direction,
        L::WhiteSpaceCollapse => dst.white_space_collapse = src.white_space_collapse,
        L::TextWrapMode => dst.text_wrap_mode = src.text_wrap_mode,
        L::TextTransform => dst.text_transform = src.text_transform,
        L::LetterSpacing => dst.letter_spacing = src.letter_spacing,
        L::WordSpacing => dst.word_spacing = src.word_spacing,
        L::Visibility => dst.visibility = src.visibility,
        L::ListStyleType => dst.list_style_type = src.list_style_type.clone(),
        L::ListStylePosition => dst.list_style_position = src.list_style_position,
        L::OverflowWrap => dst.overflow_wrap = src.overflow_wrap,
        L::FlexDirection => dst.flex_direction = src.flex_direction,
        L::FlexWrap => dst.flex_wrap = src.flex_wrap,
        L::FlexGrow => dst.flex_grow = src.flex_grow,
        L::FlexShrink => dst.flex_shrink = src.flex_shrink,
        L::FlexBasis => dst.flex_basis = src.flex_basis,
        L::Order => dst.order = src.order,
        L::JustifyContent => dst.justify_content = src.justify_content,
        L::AlignContent => dst.align_content = src.align_content,
        L::AlignItems => dst.align_items = src.align_items,
        L::AlignSelf => dst.align_self = src.align_self,
        L::RowGap => dst.row_gap = src.row_gap,
        L::ColumnGap => dst.column_gap = src.column_gap,
        L::TableLayout => dst.table_layout = src.table_layout,
        L::BorderCollapse => dst.border_collapse = src.border_collapse,
        L::BorderSpacing => dst.border_spacing = src.border_spacing,
        L::CaptionSide => dst.caption_side = src.caption_side,
        L::EmptyCells => dst.empty_cells = src.empty_cells,
        L::Appearance => dst.appearance = src.appearance,
        L::AccentColor => dst.accent_color = src.accent_color,
        L::CaretColor => dst.caret_color = src.caret_color,
        L::ColorScheme => dst.color_scheme = src.color_scheme,
        L::UserSelect => dst.user_select = src.user_select,
        L::PointerEvents => dst.pointer_events = src.pointer_events,
        // Font longhands are handled by `apply_font`; logical ones are mapped
        // to physical before reaching here.
        L::JustifyItems => dst.justify_items = src.justify_items,
        L::JustifySelf => dst.justify_self = src.justify_self,
        L::WebkitBoxAlign => dst.webkit_box_align = src.webkit_box_align,
        _ => {
            let _ = crate::background::copy_field(id, src, dst)
                || crate::grid::copy_field(id, src, dst)
                || crate::transform::copy_field(id, src, dst)
                || crate::animation::copy_field(id, src, dst)
                || crate::outline::copy_field(id, src, dst)
                || crate::container::copy_field(id, src, dst)
                || crate::svg::copy_field(id, src, dst);
        }
    }
}

/// Blockifies a display value.
///
/// <https://www.w3.org/TR/css-display-3/#blockify>
pub(crate) fn blockify(d: Display) -> Display {
    match d {
        Display::Normal {
            outside: DisplayOutside::Inline,
            inside,
            list_item,
        } => Display::Normal {
            outside: DisplayOutside::Block,
            inside: match inside {
                // `inline-block` blockifies to `block` (a block container
                // establishing a BFC: flow-root).
                DisplayInside::Flow if !list_item => DisplayInside::Flow,
                other => other,
            },
            list_item,
        },
        Display::Internal(_) => Display::BLOCK,
        other => other,
    }
}

/// Post-cascade adjustments.
fn fixup(cv: &mut ComputedValues, inputs: &ComputeInputs<'_>) {
    // Absolutely positioned boxes don't float.
    // <https://www.w3.org/TR/CSS2/visuren.html#dis-pos-flo>
    if matches!(cv.position, Position::Absolute | Position::Fixed) {
        cv.float = Float::None;
    }
    let mut needs_block = inputs.is_root
        || cv.float != Float::None
        || matches!(cv.position, Position::Absolute | Position::Fixed);
    // Flex and grid items are blockified.
    if inputs.pseudo != Some(PseudoElement::Marker)
        && let Some(Display::Normal {
            inside: DisplayInside::Flex | DisplayInside::Grid,
            ..
        }) = inputs.parent_display
    {
        needs_block = true;
        // `float` does not apply to flex/grid items (CSS Flexbox 1 §3).
        cv.float = Float::None;
    }
    if needs_block {
        cv.display = blockify(cv.display);
    }
    if inputs.is_root && cv.display == Display::Contents {
        cv.display = Display::BLOCK;
    }
    // Overflow: `visible`/`clip` paired with a scrolling value compute to auto/hidden.
    // <https://www.w3.org/TR/css-overflow-3/#overflow-control>
    let scrolls = |o: Overflow| matches!(o, Overflow::Hidden | Overflow::Scroll | Overflow::Auto);
    if scrolls(cv.overflow_x) || scrolls(cv.overflow_y) {
        let fix = |o: Overflow| match o {
            Overflow::Visible => Overflow::Auto,
            Overflow::Clip => Overflow::Hidden,
            o => o,
        };
        cv.overflow_x = fix(cv.overflow_x);
        cv.overflow_y = fix(cv.overflow_y);
    }
    // Border widths are 0 when the style is none/hidden.
    for side in [
        &mut cv.border.top,
        &mut cv.border.right,
        &mut cv.border.bottom,
        &mut cv.border.left,
    ] {
        if matches!(side.style, BorderStyle::None | BorderStyle::Hidden) {
            side.width = 0.0;
        }
    }
    let _ = (
        Corners::ZERO,
        LengthPercentage::ZERO,
        SpecifiedLP::ZERO,
        split_commas,
    );
}

/// Whether longhand `id`'s computed value can be recomputed alone by
/// [`patch`]: a physical, non-inherited property whose value no other
/// property's computation reads (`font-size`, `color`, `direction`,
/// `display`, `position`, `float`, `border-*-style` and `overflow` are
/// read by others or adjusted by [`fixup`]) and that [`fixup`] leaves
/// alone.
pub(crate) fn patchable(id: LonghandId) -> bool {
    use LonghandId as L;
    matches!(
        id,
        L::Top
            | L::Right
            | L::Bottom
            | L::Left
            | L::Width
            | L::Height
            | L::MinWidth
            | L::MinHeight
            | L::MaxWidth
            | L::MaxHeight
            | L::MarginTop
            | L::MarginRight
            | L::MarginBottom
            | L::MarginLeft
            | L::PaddingTop
            | L::PaddingRight
            | L::PaddingBottom
            | L::PaddingLeft
            | L::ZIndex
            | L::Opacity
            | L::BackgroundColor
            | L::Transform
            | L::Translate
            | L::Rotate
            | L::Scale
            | L::TransformOrigin
    )
}

/// Makes `cv` what [`compute`] gives for `blocks` and `inputs`, when it is
/// what it gave for blocks that differ from `blocks` only in declarations
/// of the `changed` longhands (all [`patchable`]), with the same inputs
/// and the custom properties `custom`. Only the changed longhands' values
/// are computed again (their winning declarations looked up among
/// `blocks`); the rest are left as they are.
pub(crate) fn patch(
    blocks: &[ApplicableBlock<'_>],
    inputs: &ComputeInputs<'_>,
    cv: &mut ComputedValues,
    custom: &CustomProperties,
    changed: &[LonghandId],
) {
    let direction = cv.direction;
    let mut computer = Computer {
        inputs,
        ctx: Context {
            font_size: cv.font.size,
            root_font_size: inputs.root_font_size,
            line_height: cv.line_height_px(cv.font.size * 1.2),
            root_line_height: inputs.root_line_height,
            viewport_width: inputs.device.viewport_width,
            viewport_height: inputs.device.viewport_height,
            container_width: inputs.container.0,
            container_height: inputs.container.1,
        },
        scheme: cv.color_scheme.used(inputs.device.color_scheme),
    };
    for &id in changed {
        debug_assert!(patchable(id));
        let mut slot = Slot::Empty;
        for_each_declaration(blocks, |key, decl| {
            if let PropertyDeclaration::Longhand(d, v) = decl
                && d.to_physical(direction) == id
                && !skip(slot, key)
            {
                slot = sweep_one(*d, v, key);
            }
        });
        match resolve_slot(slot, custom) {
            Some(r) => computer.apply(id, &r, cv),
            // (Not declared: what `ComputedValues::inherited_from` gives a
            // non-inherited property.)
            None => copy_field(id, ComputedValues::initial_ref(), cv),
        }
    }
}
