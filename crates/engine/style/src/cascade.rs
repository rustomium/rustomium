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
    MaxSize, Overflow, Position, Px, Size, TextAlign, VerticalAlign, WritingMode,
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
        // (Taken, not drained: an emptied table keeps its buckets, and every
        // map cloned from this one would allocate as many.)
        for (k, v) in std::mem::take(&mut self.overlay) {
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
    /// Scope proximity (`@scope`): 255 minus the hops between the scoping
    /// root and the element; 0 unscoped.
    pub proximity: u8,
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
    /// The document's registered custom properties.
    pub registry: &'a crate::registry::Registry,
}

#[derive(Debug, Clone, Copy)]
enum Slot<'a> {
    Empty,
    /// The winning declaration (as declared: a flow-relative longhand is
    /// in the slot of its physical one) and the block it is in.
    Won(LonghandId, &'a DeclaredValue, &'a Arc<DeclarationBlock>),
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
    /// The value, and the property's name as declared (shared by the map
    /// when the property is new there).
    Won(&'a CustomValue, &'a Arc<str>),
    SkipOrigin(u8),
    SkipLayer(u8, u32),
}

/// Iterates applicable declarations from highest to lowest priority.
fn for_each_declaration<'a>(
    blocks: &[ApplicableBlock<'a>],
    mut f: impl FnMut(CascadeKey, &'a PropertyDeclaration, &'a Arc<DeclarationBlock>),
) {
    for b in blocks.iter().rev() {
        b.block.for_each_rev(|d| {
            if d.important == b.important {
                f(b.key, &d.decl, b.block);
            }
        });
    }
}

/// Words of a set of longhands.
const LONGHAND_WORDS: usize = LonghandId::COUNT.div_ceil(64);
/// No slot (see [`compute_with`]'s index).
const NO_SLOT: u16 = u16::MAX;
const _: () = assert!(LonghandId::COUNT < NO_SLOT as usize);

/// Parent custom properties to the base an element starts from (see
/// [`registered_base`]), by the parent's address.
type RegBaseCache = FxHashMap<usize, (Arc<CustomProperties>, Arc<CustomProperties>)>;

/// Buffers [`compute_with`] reuses from one call to the next (a resolver
/// keeps one: each thread that styles needs its own). Empty between
/// calls; only their allocations are kept.
#[derive(Debug, Default)]
pub(crate) struct CascadeScratch {
    slots: Vec<(LonghandId, Slot<'static>)>,
    resolved: Vec<(LonghandId, Resolved<'static>)>,
    /// The blocks that declare custom properties, by index.
    custom_blocks: Vec<usize>,
    /// The key of a [`VarMemo`] look-up.
    key: Vec<(usize, bool, CascadeKey)>,
    /// The custom properties elements start from by their parent's (see
    /// [`registered_base`]), by the parent's address (the entry keeps
    /// it alive).
    reg_base: RegBaseCache,
}

/// An empty vector of borrowed slots in the allocation of `v` (given back
/// by [`return_slots`], collected in place: the element types have the
/// same layout).
fn take_slots<'a>(v: &mut Vec<(LonghandId, Slot<'static>)>) -> Vec<(LonghandId, Slot<'a>)> {
    let mut v = std::mem::take(v);
    v.clear();
    v
}

/// Gives the allocation of `v` back to `store` (see [`take_slots`]).
fn return_slots(store: &mut Vec<(LonghandId, Slot<'static>)>, mut v: Vec<(LonghandId, Slot<'_>)>) {
    v.clear();
    *store = v
        .into_iter()
        .map(|_| -> (LonghandId, Slot<'static>) { unreachable!("cleared") })
        .collect();
}

fn take_resolved<'a>(
    v: &mut Vec<(LonghandId, Resolved<'static>)>,
) -> Vec<(LonghandId, Resolved<'a>)> {
    let mut v = std::mem::take(v);
    v.clear();
    v
}

fn return_resolved(
    store: &mut Vec<(LonghandId, Resolved<'static>)>,
    mut v: Vec<(LonghandId, Resolved<'_>)>,
) {
    v.clear();
    *store = v
        .into_iter()
        .map(|_| -> (LonghandId, Resolved<'static>) { unreachable!("cleared") })
        .collect();
}

/// Runs the cascade and computes values.
pub(crate) fn compute(
    blocks: &[ApplicableBlock<'_>],
    inputs: &ComputeInputs<'_>,
) -> (ComputedValues, Arc<CustomProperties>) {
    compute_with(blocks, inputs, &mut CascadeScratch::default(), None)
}

/// [`compute`] with buffers kept between calls and, unless `None`, the
/// `var()` substitutions of earlier calls (see [`VarMemo`]).
pub(crate) fn compute_with(
    blocks: &[ApplicableBlock<'_>],
    inputs: &ComputeInputs<'_>,
    scratch: &mut CascadeScratch,
    mut memo: Option<&mut VarMemo>,
) -> (ComputedValues, Arc<CustomProperties>) {
    // One sweep over the declarations, highest priority first: custom
    // properties, `direction`, and the other longhands in the slots of
    // their physical longhands for the parent's direction (the element's
    // unless it declares another: then the longhands are swept again).
    let mut custom_slots: FxHashMap<&str, CustomSlot<'_>> = FxHashMap::default();
    let mut dir_slot = Slot::Empty;
    let mut wm_slot = Slot::Empty;
    // Per longhand: its position in `slots` (later in `resolved`).
    let mut index = [NO_SLOT; LonghandId::COUNT];
    let mut filled = [0u64; LONGHAND_WORDS];
    let mut slots = take_slots(&mut scratch.slots);
    let mut logical = false;
    let assumed = inputs.parent.direction;
    let assumed_wm = inputs.parent.writing_mode;
    scratch.custom_blocks.clear();
    for (bi, b) in blocks.iter().enumerate().rev() {
        let key = b.key;
        let mut declares_custom = false;
        b.block.for_each_rev(|d| {
            if d.important != b.important {
                return;
            }
            match &d.decl {
                PropertyDeclaration::Custom(name, value) => {
                    declares_custom = true;
                    let skipped = match custom_slots.get(&**name) {
                        Some(CustomSlot::Won(..)) => true,
                        Some(CustomSlot::SkipOrigin(o)) => key.origin() == *o,
                        Some(CustomSlot::SkipLayer(l, y)) => key.level == *l && key.layer == *y,
                        None => false,
                    };
                    if skipped {
                        return;
                    }
                    let new = match value {
                        CustomValue::CssWide(CssWide::Revert) => {
                            CustomSlot::SkipOrigin(key.origin())
                        }
                        CustomValue::CssWide(CssWide::RevertLayer) => {
                            CustomSlot::SkipLayer(key.level, key.layer)
                        }
                        v => CustomSlot::Won(v, name),
                    };
                    custom_slots.insert(name, new);
                }
                PropertyDeclaration::Longhand(LonghandId::Direction, v) => {
                    if !skip(dir_slot, key) {
                        dir_slot = sweep_one(LonghandId::Direction, v, key, b.block);
                    }
                }
                PropertyDeclaration::Longhand(LonghandId::WritingMode, v) => {
                    if !skip(wm_slot, key) {
                        wm_slot = sweep_one(LonghandId::WritingMode, v, key, b.block);
                    }
                }
                PropertyDeclaration::Longhand(id, v) => {
                    logical |= id.is_logical();
                    let phys = id.to_physical_wm(assumed_wm, assumed);
                    let i = phys as usize;
                    match index[i] {
                        NO_SLOT => {
                            index[i] = slots.len() as u16;
                            filled[i / 64] |= 1u64 << (i % 64);
                            slots.push((phys, sweep_one(*id, v, key, b.block)));
                        }
                        j => {
                            let slot = &mut slots[j as usize].1;
                            if !skip(*slot, key) {
                                *slot = sweep_one(*id, v, key, b.block);
                            }
                        }
                    }
                }
            }
        });
        if declares_custom {
            scratch.custom_blocks.push(bi);
        }
    }
    // Registered custom properties: the parent's values with those that
    // do not inherit back at their initial values.
    let base = if inputs.registry.is_empty() {
        inputs.parent_custom.clone()
    } else {
        registered_base(
            inputs.registry,
            inputs.parent_custom,
            Some(&mut scratch.reg_base),
        )
    };
    let mut custom = if scratch.custom_blocks.is_empty() {
        base.clone()
    } else {
        let inputs = ComputeInputs {
            parent_custom: &base,
            ..*inputs
        };
        custom_properties(blocks, &custom_slots, &inputs, scratch, memo.as_deref_mut())
    };
    let mut cyclic = [false; 2];
    if !inputs.registry.is_empty() && !scratch.custom_blocks.is_empty() {
        cyclic = break_unit_cycles(&slots, &index, &mut custom, &custom_slots, inputs);
        fix_registered(
            &mut custom,
            &custom_slots,
            inputs.registry,
            inputs.parent_custom,
            None,
        );
    }

    let direction = match resolve_slot(dir_slot, &custom, memo.as_deref_mut()) {
        Some(Resolved::Value(SpecifiedValue::Direction(d))) => *d,
        Some(Resolved::Shared(v)) => match *v {
            SpecifiedValue::Direction(d) => d,
            _ => inputs.parent.direction,
        },
        Some(Resolved::Initial) => Direction::Ltr,
        _ => inputs.parent.direction,
    };
    let writing_mode = match resolve_slot(wm_slot, &custom, memo.as_deref_mut()) {
        Some(Resolved::Value(SpecifiedValue::WritingMode(w))) => *w,
        Some(Resolved::Shared(v)) => match *v {
            SpecifiedValue::WritingMode(w) => w,
            _ => inputs.parent.writing_mode,
        },
        Some(Resolved::Initial) => WritingMode::HorizontalTb,
        _ => inputs.parent.writing_mode,
    };
    if (direction != assumed || writing_mode != assumed_wm) && logical {
        // Flow-relative longhands map to other physical ones: swept again.
        for &(id, _) in &slots {
            index[id as usize] = NO_SLOT;
        }
        slots.clear();
        filled = [0; LONGHAND_WORDS];
        for_each_declaration(blocks, |key, decl, block| {
            if let PropertyDeclaration::Longhand(id, v) = decl
                && *id != LonghandId::Direction
                && *id != LonghandId::WritingMode
            {
                let phys = id.to_physical_wm(writing_mode, direction);
                let i = phys as usize;
                match index[i] {
                    NO_SLOT => {
                        index[i] = slots.len() as u16;
                        filled[i / 64] |= 1u64 << (i % 64);
                        slots.push((phys, sweep_one(*id, v, key, block)));
                    }
                    j => {
                        let slot = &mut slots[j as usize].1;
                        if !skip(*slot, key) {
                            *slot = sweep_one(*id, v, key, block);
                        }
                    }
                }
            }
        });
    }

    let mut cv = ComputedValues::inherited_from(inputs.parent);
    cv.direction = direction;
    cv.writing_mode = writing_mode;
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
            zoom: inputs.parent.effective_zoom,
        },
        scheme: inputs.device.color_scheme,
    };
    for (k, id) in [LonghandId::FontSize, LonghandId::LineHeight]
        .into_iter()
        .enumerate()
    {
        let j = index[id as usize];
        if cyclic[k] && j != NO_SLOT {
            // (Resolves as `unset`.)
            slots[j as usize].1 = Slot::SkipOrigin(u8::MAX);
        }
    }
    // The winning values in longhand order; `index` now gives their
    // positions here.
    let mut resolved = take_resolved(&mut scratch.resolved);
    for (w, &word) in filled.iter().enumerate() {
        let mut bits = word;
        while bits != 0 {
            let i = w * 64 + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let id = LonghandId::ALL[i];
            let slot = slots[index[i] as usize].1;
            match resolve_slot(slot, &custom, memo.as_deref_mut()) {
                Some(r) => {
                    index[i] = resolved.len() as u16;
                    resolved.push((id, r));
                }
                None => index[i] = NO_SLOT,
            }
        }
    }
    return_slots(&mut scratch.slots, slots);
    let get = |id: LonghandId| match index[id as usize] {
        NO_SLOT => None,
        j => Some(&resolved[j as usize].1),
    };

    // `zoom` first: every length is multiplied by the effective zoom
    // (CSS Viewport §4).
    let own_zoom = match get(LonghandId::Zoom) {
        Some(Resolved::Inherit) => inputs.parent.zoom,
        Some(r @ (Resolved::Value(_) | Resolved::Shared(_))) => match r.value() {
            Some(SpecifiedValue::Zoom(z)) => *z,
            _ => 1.0,
        },
        _ => 1.0,
    };
    cv.zoom = own_zoom;
    cv.effective_zoom = inputs.parent.effective_zoom * own_zoom;
    if !(cv.effective_zoom.is_finite() && cv.effective_zoom > 0.0) {
        cv.effective_zoom = inputs.parent.effective_zoom;
    }
    computer.ctx.zoom = cv.effective_zoom;
    let rezoom = cv.effective_zoom / inputs.parent.effective_zoom;
    if rezoom != 1.0 {
        // Inherited lengths follow the element's own zoom.
        cv.letter_spacing *= rezoom;
        cv.word_spacing *= rezoom;
        cv.text_indent.px *= rezoom;
        cv.text_stroke_width *= rezoom;
        cv.border_spacing = (cv.border_spacing.0 * rezoom, cv.border_spacing.1 * rezoom);
        if let crate::computed::LineHeight::Length(l) = cv.line_height {
            cv.line_height = crate::computed::LineHeight::Length(l * rezoom);
        }
        if get(LonghandId::FontSize).is_none() {
            let mut font: Font = (*cv.font).clone();
            font.size *= rezoom;
            cv.font = Arc::new(font);
        }
    }
    // Fonts first (em units depend on font-size), then color, line-height, the rest.
    let font_ids = [
        LonghandId::FontFamily,
        LonghandId::FontStyle,
        LonghandId::FontWeight,
        LonghandId::FontStretch,
        LonghandId::FontSize,
    ];
    if font_ids.iter().any(|id| get(*id).is_some()) {
        let mut font: Font = (*cv.font).clone();
        for id in font_ids {
            if let Some(r) = get(id) {
                computer.apply_font(id, r, &mut font);
            }
        }
        cv.font = Arc::new(font);
    }
    computer.ctx.font_size = cv.font.size / cv.effective_zoom;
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
    computer.ctx.line_height = cv.line_height_px(cv.font.size * 1.2) / cv.effective_zoom;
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
    let mut svg_specified = 0;
    for (id, r) in &resolved {
        // Inherited SVG properties set on the element itself (for `<use>`).
        if matches!(
            r,
            Resolved::Value(_) | Resolved::Shared(_) | Resolved::Initial
        ) {
            svg_specified |= crate::svg::specified_bit(*id);
        }
        if font_ids.contains(id)
            || matches!(
                id,
                LonghandId::Color
                    | LonghandId::LineHeight
                    | LonghandId::ColorScheme
                    | LonghandId::Zoom
            )
        {
            continue;
        }
        computer.apply(*id, r, &mut cv);
    }
    if cv.effective_zoom != 1.0 {
        // Initial lengths that are not 0, at this element's zoom.
        let z = cv.effective_zoom;
        if get(LonghandId::OutlineWidth).is_none() {
            cv.outline.width *= z;
        }
        if get(LonghandId::ColumnRuleWidth).is_none() {
            cv.multicol.rule_width *= z;
        }
    }
    return_resolved(&mut scratch.resolved, resolved);
    crate::svg::set_specified(svg_specified, &mut cv);
    fixup(&mut cv, inputs);
    if !inputs.registry.is_empty() && !scratch.custom_blocks.is_empty() {
        // Typed registered values declared here, computed (`1em` → px).
        fix_registered(
            &mut custom,
            &custom_slots,
            inputs.registry,
            inputs.parent_custom,
            Some(&computer.ctx),
        );
    }
    (cv, custom)
}

/// Dependency cycles through units (CSS Properties and Values API §2.5):
/// `font-size` referencing a typed registered property whose value has
/// font-relative units (`--x: 2em; font-size: var(--x)`), or
/// `line-height` one with `lh`, would depend on itself. Both are invalid
/// at computed-value time: the custom property is unset here, and the
/// longhands whose flags are returned (`font-size`, `line-height`) act as
/// `unset` (see [`compute_with`]).
fn break_unit_cycles(
    slots: &[(LonghandId, Slot<'_>)],
    index: &[u16; LonghandId::COUNT],
    custom: &mut Arc<CustomProperties>,
    custom_slots: &FxHashMap<&str, CustomSlot<'_>>,
    inputs: &ComputeInputs<'_>,
) -> [bool; 2] {
    let mut cyclic = [false; 2];
    for (k, id) in [LonghandId::FontSize, LonghandId::LineHeight]
        .into_iter()
        .enumerate()
    {
        let j = index[id as usize];
        if j == NO_SLOT {
            continue;
        }
        let Slot::Won(_, DeclaredValue::Unparsed(u), _) = slots[j as usize].1 else {
            continue;
        };
        let mut names = Vec::new();
        var_names(&u.tokens, &mut names);
        for name in names {
            let Some(r) = inputs.registry.get(name) else {
                continue;
            };
            if r.syntax.is_universal() || !custom_slots.contains_key(name) {
                continue;
            }
            let Some(v) = custom.get(name) else {
                continue;
            };
            if !has_cyclic_unit(v, id, inputs.is_root) {
                continue;
            }
            cyclic[k] = true;
            let parent = inputs.parent_custom.get(name).cloned();
            let want = if r.inherits {
                parent.or_else(|| r.initial.clone())
            } else {
                r.initial.clone()
            };
            let map = Arc::make_mut(custom);
            match want {
                Some(v) => map.insert(r.name.clone(), v),
                None => map.remove(name),
            };
        }
    }
    cyclic
}

/// Whether `values` has a function that custom properties keep
/// unsubstituted.
fn has_unresolved_function(values: &[ComponentValue]) -> bool {
    values.iter().any(|v| match v {
        ComponentValue::Function(f) => {
            matches!(
                f.name.to_ascii_lowercase().as_str(),
                "attr"
                    | "random"
                    | "random-item"
                    | "if"
                    | "inherit"
                    | "sibling-index"
                    | "sibling-count"
            ) || has_unresolved_function(&f.arguments)
        }
        ComponentValue::Block(b) => has_unresolved_function(&b.contents),
        _ => false,
    })
}

/// The custom property names `var()` references in `values`.
fn var_names<'a>(values: &'a [ComponentValue], out: &mut Vec<&'a str>) {
    for v in values {
        match v {
            ComponentValue::Function(f) => {
                if f.name.eq_ignore_ascii_case("var")
                    && let Some(ComponentValue::Token(Token::Ident(n), _)) = f
                        .arguments
                        .iter()
                        .find(|a| !matches!(a, ComponentValue::Token(Token::Whitespace, _)))
                {
                    out.push(n);
                }
                var_names(&f.arguments, out);
            }
            ComponentValue::Block(b) => var_names(&b.contents, out),
            _ => {}
        }
    }
}

/// Whether `values` has a unit that depends on `id` (font-relative units
/// for `font-size`, `lh` for `line-height`; the root-relative ones on the
/// root).
fn has_cyclic_unit(values: &[ComponentValue], id: LonghandId, is_root: bool) -> bool {
    values.iter().any(|v| match v {
        ComponentValue::Token(Token::Dimension(_, unit), _) => {
            let u = unit.to_ascii_lowercase();
            match id {
                LonghandId::FontSize => {
                    matches!(u.as_str(), "em" | "ex" | "ch" | "cap" | "ic" | "lh")
                        || (is_root
                            && matches!(u.as_str(), "rem" | "rex" | "rch" | "rcap" | "ric" | "rlh"))
                }
                _ => u == "lh" || (is_root && u == "rlh"),
            }
        }
        ComponentValue::Function(f) => has_cyclic_unit(&f.arguments, id, is_root),
        ComponentValue::Block(b) => has_cyclic_unit(&b.contents, id, is_root),
        _ => false,
    })
}

fn same_value(a: Option<&Arc<[ComponentValue]>>, b: Option<&Arc<[ComponentValue]>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b) || **a == **b,
        (None, None) => true,
        _ => false,
    }
}

/// The custom properties an element without declarations of its own
/// gets from `parent`'s (CSS Properties and Values API §2): registered
/// properties that do not inherit at their initial values, the others
/// inherited (or initial where the parent has none, as at the root).
/// `parent` itself when that changes nothing, which is the common case
/// below the elements that set non-inherited registered properties.
pub(crate) fn registered_base(
    registry: &crate::registry::Registry,
    parent: &Arc<CustomProperties>,
    cache: Option<&mut RegBaseCache>,
) -> Arc<CustomProperties> {
    let key = Arc::as_ptr(parent) as usize;
    if let Some(c) = &cache
        && let Some((_, base)) = c.get(&key)
    {
        return base.clone();
    }
    let mut out: Option<CustomProperties> = None;
    for r in registry.iter() {
        let current = parent.get(&r.name);
        let want = if r.inherits {
            current.or(r.initial.as_ref())
        } else {
            r.initial.as_ref()
        };
        if same_value(current, want) {
            continue;
        }
        let map = out.get_or_insert_with(|| (**parent).clone());
        match want {
            Some(v) => map.insert(r.name.clone(), v.clone()),
            None => map.remove(&r.name),
        }
    }
    let base = match out {
        Some(mut m) => {
            m.compact();
            Arc::new(m)
        }
        None => parent.clone(),
    };
    if let Some(c) = cache {
        if c.len() > 4096 {
            c.clear();
        }
        c.insert(key, (parent.clone(), base.clone()));
    }
    base
}

/// Applies the registrations to the registered custom properties an
/// element declares (`custom`: its resolved custom properties):
/// a value that does not match the property's syntax after `var()`
/// substitution is invalid at computed-value time (the property acts as
/// `unset`), `initial` is the registered initial value and `inherit` the
/// parent's value. With `ctx`, typed values are also computed (lengths to
/// px, colours resolved, ...).
fn fix_registered(
    custom: &mut Arc<CustomProperties>,
    slots: &FxHashMap<&str, CustomSlot<'_>>,
    registry: &crate::registry::Registry,
    parent: &Arc<CustomProperties>,
    ctx: Option<&Context>,
) {
    for (&name, slot) in slots {
        let Some(r) = registry.get(name) else {
            continue;
        };
        let current = custom.get(name);
        let inherited = || parent.get(name).cloned().or_else(|| r.initial.clone());
        let fallback = || {
            if r.inherits {
                inherited()
            } else {
                r.initial.clone()
            }
        };
        let want: Option<Arc<[ComponentValue]>> = match slot {
            // Functions substituted later or not at all (`attr()`,
            // `random()`, ...): the tokens stay as declared, as for an
            // unregistered property.
            CustomSlot::Won(CustomValue::Tokens(_), _)
                if current.is_some_and(|v| has_unresolved_function(v)) =>
            {
                continue;
            }
            CustomSlot::Won(CustomValue::Tokens(_), _) => match (current, ctx) {
                (Some(v), None) if r.syntax.matches(v) => continue,
                (Some(_), None) | (None, _) => fallback(),
                (Some(v), Some(ctx)) => {
                    if r.syntax.is_universal() {
                        continue;
                    }
                    match r.syntax.compute(v, Some(ctx)) {
                        Some(c) => Some(c),
                        None => fallback(),
                    }
                }
            },
            CustomSlot::Won(CustomValue::CssWide(CssWide::Initial), _) => r.initial.clone(),
            CustomSlot::Won(CustomValue::CssWide(CssWide::Inherit), _) => inherited(),
            // `unset` and the reverted ones: the element's starting value
            // (see [`registered_base`]) is right.
            _ => continue,
        };
        if same_value(current, want.as_ref()) {
            continue;
        }
        let map = Arc::make_mut(custom);
        match want {
            Some(v) => map.insert(r.name.clone(), v),
            None => map.remove(name),
        }
    }
}

/// The element's custom properties (with a [`VarMemo`]: those of an
/// earlier element with the same parent map and the same blocks declaring
/// custom properties, when there was one).
fn custom_properties(
    blocks: &[ApplicableBlock<'_>],
    custom_slots: &FxHashMap<&str, CustomSlot<'_>>,
    inputs: &ComputeInputs<'_>,
    scratch: &mut CascadeScratch,
    memo: Option<&mut VarMemo>,
) -> Arc<CustomProperties> {
    let run = |memo: Option<&mut VarMemo>| match resolve_custom_properties(
        custom_slots,
        inputs.parent_custom,
        memo,
    ) {
        Some(c) => Arc::new(c),
        // Declarations that repeat the inherited values (design-system
        // tokens re-applied on nested theme containers) share the
        // parent's map, which also keeps style sharing possible.
        None => inputs.parent_custom.clone(),
    };
    let Some(memo) = memo else {
        return run(None);
    };
    // (The parent's map first, with a key no block has.)
    let key = &mut scratch.key;
    key.clear();
    key.push((
        Arc::as_ptr(inputs.parent_custom) as *const () as usize,
        false,
        PARENT_MAP_KEY,
    ));
    key.extend(scratch.custom_blocks.iter().map(|&i| {
        let b = &blocks[i];
        (Arc::as_ptr(b.block) as usize, b.important, b.key)
    }));
    if let Some(e) = memo.customs.get(key.as_slice()) {
        rustomium_base::stats::count("style.var.custom_kept");
        let kept = e.result.clone();
        if var_memo_checked() {
            let fresh = run(None);
            if !Arc::ptr_eq(&fresh, &kept) && !fresh.same_values(&kept) {
                report_var_memo(inputs, "custom properties differ from a fresh resolve");
            }
        }
        return kept;
    }
    rustomium_base::stats::count("style.var.custom_resolved");
    let result = run(Some(&mut *memo));
    memo.entries += 1;
    memo.customs.insert(
        key.clone(),
        CustomEntry {
            _blocks: scratch
                .custom_blocks
                .iter()
                .map(|&i| blocks[i].block.clone())
                .collect(),
            _parent: inputs.parent_custom.clone(),
            result: result.clone(),
        },
    );
    result
}

/// The cascade key that stands for the parent's map in the key of
/// [`VarMemo::customs`].
const PARENT_MAP_KEY: CascadeKey = CascadeKey {
    level: u8::MAX,
    context: u8::MAX,
    attached: true,
    layer: u32::MAX,
    specificity: u32::MAX,
    proximity: 0,
    order: u32::MAX,
};

/// `var()` substitutions kept from one [`compute_with`] to the next (kept
/// by the [`crate::Stylist`], dropped with its rule maps; one `Stylist` is
/// used by one thread at a time).
///
/// * The custom properties of an element, by its parent's map (by
///   identity) and the blocks that declare custom properties (by address,
///   importance and cascade key): nothing else enters
///   `resolve_custom_properties` (`env()` values are constants). Elements
///   that declare the same properties below the same map get the same map,
///   by identity.
/// * The value of a longhand declared with `var()`, by the declaration (the
///   address of its unparsed value), the longhand, and the element's map
///   (by identity): substitution reads the map only, and parsing depends
///   on the longhand only. Elements below one theme container, which share
///   one map, substitute a declaration once.
///
/// Every entry keeps what its key's addresses point to (the blocks and the
/// maps), so that an address cannot be reused for something else while
/// the entry lives.
#[derive(Debug, Default)]
pub(crate) struct VarMemo {
    customs: FxHashMap<Vec<(usize, bool, CascadeKey)>, CustomEntry>,
    /// By the unparsed value's address, the longhand, and the addresses of
    /// the values it references.
    longhands: FxHashMap<Vec<usize>, LonghandEntry>,
    /// Custom properties with `var()` substituted, by the tokens' address
    /// and the addresses of the values they reference.
    values: FxHashMap<Vec<usize>, ValueEntry>,
    entries: usize,
    /// (The key of a look-up.)
    key: Vec<usize>,
}

impl VarMemo {
    /// Most entries kept (then all are dropped, between resolves).
    pub(crate) const MAX_ENTRIES: usize = 16384;

    /// Entries of both kinds.
    pub(crate) fn len(&self) -> usize {
        self.entries
    }

    pub(crate) fn clear(&mut self) {
        self.customs.clear();
        self.longhands.clear();
        self.values.clear();
        self.entries = 0;
    }
}

#[derive(Debug)]
struct CustomEntry {
    _blocks: Vec<Arc<DeclarationBlock>>,
    _parent: Arc<CustomProperties>,
    result: Arc<CustomProperties>,
}

#[derive(Debug)]
struct LonghandEntry {
    _block: Arc<DeclarationBlock>,
    _refs: Vec<Arc<[ComponentValue]>>,
    value: Resolved<'static>,
}

#[derive(Debug)]
struct ValueEntry {
    _tokens: Arc<[ComponentValue]>,
    _refs: Vec<Arc<[ComponentValue]>>,
    value: Option<Arc<[ComponentValue]>>,
}

/// Calls `f` with the value of every custom property `values` reference
/// through `var()` (fallbacks included, in order; `None`: not defined):
/// all that [`substitute`] reads of `custom`.
fn for_each_reference<'c>(
    values: &[ComponentValue],
    custom: &'c impl VarLookup,
    f: &mut impl FnMut(Option<&'c Arc<[ComponentValue]>>),
) {
    for v in values {
        match v {
            ComponentValue::Function(fun) => {
                if fun.name.eq_ignore_ascii_case("var")
                    && let Some(name) = Input::new(&fun.arguments).ident()
                {
                    f(custom.var(name));
                }
                for_each_reference(&fun.arguments, custom, f);
            }
            ComponentValue::Block(b) => for_each_reference(&b.contents, custom, f),
            ComponentValue::Token(..) => {}
        }
    }
}

/// Appends the addresses of the values `values` reference (0: none) to
/// `key`.
fn push_references(values: &[ComponentValue], custom: &impl VarLookup, key: &mut Vec<usize>) {
    for_each_reference(values, custom, &mut |v| {
        key.push(v.map_or(0, |v| Arc::as_ptr(v) as *const () as usize));
    });
}

/// The values `values` reference (kept with a memo entry: their addresses
/// are in its key).
fn references(values: &[ComponentValue], custom: &impl VarLookup) -> Vec<Arc<[ComponentValue]>> {
    let mut out = Vec::new();
    for_each_reference(values, custom, &mut |v| out.extend(v.cloned()));
    out
}

/// `RUSTOMIUM_VAR_MEMO=0` turns the [`VarMemo`] off (for bisecting).
pub(crate) fn var_memo_enabled() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var("RUSTOMIUM_VAR_MEMO").map_or(true, |v| v.trim() != "0")
    });
    *ON
}

/// Whether [`VarMemo`] hits are checked against a fresh substitution
/// (`RUSTOMIUM_VERIFY_STYLE`; always in tests).
fn var_memo_checked() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("RUSTOMIUM_VERIFY_STYLE").is_some());
    cfg!(test) || *ON
}

fn report_var_memo(inputs: &ComputeInputs<'_>, what: &str) {
    let line = format!(
        "{}: var() memo: {what}",
        crate::verify::element_path(inputs.dom, inputs.element)
    );
    if cfg!(test) {
        panic!("{line}");
    }
    eprintln!("rustomium-verify: {line}");
}

fn sweep_one<'a>(
    id: LonghandId,
    v: &'a DeclaredValue,
    key: CascadeKey,
    block: &'a Arc<DeclarationBlock>,
) -> Slot<'a> {
    match v {
        DeclaredValue::CssWide(CssWide::Revert) => Slot::SkipOrigin(key.origin()),
        DeclaredValue::CssWide(CssWide::RevertLayer) => Slot::SkipLayer(key.level, key.layer),
        v => Slot::Won(id, v, block),
    }
}

/// A winning value after `var()` substitution.
#[derive(Debug, Clone, PartialEq)]
enum Resolved<'a> {
    /// As declared.
    Value(&'a SpecifiedValue),
    /// Parsed after substitution.
    Shared(Arc<SpecifiedValue>),
    Inherit,
    Initial,
    /// `unset` (or invalid at computed-value time).
    Unset,
}

impl Resolved<'_> {
    fn value(&self) -> Option<&SpecifiedValue> {
        match self {
            Resolved::Value(v) => Some(v),
            Resolved::Shared(v) => Some(v),
            _ => None,
        }
    }
}

fn resolve_slot<'a>(
    slot: Slot<'a>,
    custom: &Arc<CustomProperties>,
    memo: Option<&mut VarMemo>,
) -> Option<Resolved<'a>> {
    match slot {
        Slot::Empty => None,
        // Reverted past the UA origin: behaves like `unset`.
        Slot::SkipOrigin(_) | Slot::SkipLayer(..) => Some(Resolved::Unset),
        Slot::Won(id, v, block) => Some(match v {
            DeclaredValue::Value(v) => Resolved::Value(v),
            DeclaredValue::CssWide(CssWide::Inherit) => Resolved::Inherit,
            DeclaredValue::CssWide(CssWide::Initial) => Resolved::Initial,
            DeclaredValue::CssWide(_) => Resolved::Unset,
            DeclaredValue::Unparsed(u) => {
                let Some(memo) = memo else {
                    return Some(substitute_longhand(id, u, custom));
                };
                let mut key = std::mem::take(&mut memo.key);
                key.clear();
                key.push(std::ptr::from_ref(u) as usize);
                key.push(id as usize);
                push_references(&u.tokens, &**custom, &mut key);
                let kept = memo.longhands.get(key.as_slice()).map(|e| e.value.clone());
                memo.key = key;
                if let Some(kept) = kept {
                    rustomium_base::stats::count("style.var.kept");
                    if var_memo_checked() && substitute_longhand(id, u, custom) != kept {
                        eprintln!(
                            "rustomium-verify: var() memo: {} differs from a fresh substitution",
                            id.name()
                        );
                        if cfg!(test) {
                            panic!("var() memo: {} differs", id.name());
                        }
                    }
                    return Some(kept);
                }
                rustomium_base::stats::count("style.var.substituted");
                let r = substitute_longhand(id, u, custom);
                memo.entries += 1;
                memo.longhands.insert(
                    memo.key.clone(),
                    LonghandEntry {
                        _block: block.clone(),
                        _refs: references(&u.tokens, &**custom),
                        value: r.clone(),
                    },
                );
                r
            }
        }),
    }
}

/// The value of longhand `id` declared as `u` with the custom properties
/// `custom`.
fn substitute_longhand(
    id: LonghandId,
    u: &crate::properties::UnparsedValue,
    custom: &CustomProperties,
) -> Resolved<'static> {
    let Some(tokens) = substitute(&u.tokens, custom) else {
        return Resolved::Unset;
    };
    let mut input = Input::new(&tokens);
    if let Some(k) = input.ident().and_then(CssWide::from_ident)
        && input.is_exhausted()
    {
        return match k {
            CssWide::Inherit => Resolved::Inherit,
            CssWide::Initial => Resolved::Initial,
            _ => Resolved::Unset,
        };
    }
    let parsed = match u.shorthand {
        Some(sh) => parse_shorthand(sh, &tokens)
            .and_then(|vals| vals.into_iter().find(|(i, _)| *i == id).map(|(_, v)| v)),
        None => parse_longhand_value(id, &tokens),
    };
    match parsed {
        Some(v) => Resolved::Shared(Arc::new(v)),
        None => Resolved::Unset,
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
    mut memo: Option<&mut VarMemo>,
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
    let mut pending: FxHashMap<&'a str, &'a Arc<[ComponentValue]>> = FxHashMap::default();
    for (&name, &slot) in slots {
        match slot {
            CustomSlot::Won(CustomValue::Tokens(t), _) => {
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
            CustomSlot::Won(CustomValue::CssWide(CssWide::Initial), _) => {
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
            pending: &FxHashMap<&'a str, &'a Arc<[ComponentValue]>>,
            view: &mut CustomView<'_, 'a>,
            state: &mut FxHashMap<&'a str, State>,
            depth: u32,
            memo: &mut Option<&mut VarMemo>,
            deps: &mut Vec<&'a str>,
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
            // Resolve dependencies first (their names on `deps` above
            // `start`, a stack shared by the recursion).
            let start = deps.len();
            collect_var_names(tokens, deps);
            let end = deps.len();
            let mut cyclic = false;
            for i in start..end {
                let d = deps[i];
                if let Some((&d, _)) = pending.get_key_value(d) {
                    if state.get(d) == Some(&State::Visiting) {
                        cyclic = true;
                        continue;
                    }
                    visit(d, pending, view, state, depth + 1, memo, deps);
                    if state.get(d) == Some(&State::Visiting) {
                        cyclic = true;
                    }
                }
            }
            deps.truncate(start);
            // Properties in a cycle stay unset; so do properties
            // referencing them without a fallback (failed substitution).
            if !cyclic && let Some(v) = substitute_custom(tokens, view, memo.as_deref_mut()) {
                view.local.insert(name, Some(v));
            }
            state.insert(name, State::Done);
        }
        let mut state: FxHashMap<&'a str, State> = FxHashMap::default();
        let mut deps: Vec<&'a str> = Vec::new();
        for &name in pending.keys() {
            visit(
                name, &pending, &mut view, &mut state, 0, &mut memo, &mut deps,
            );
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
                // (The map's own name, or the declaration's.)
                let key = parent.key(name).unwrap_or_else(|| match slots.get(name) {
                    Some(CustomSlot::Won(_, n)) => Arc::clone(n),
                    _ => name.into(),
                });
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

/// `tokens`, the value of a custom property, with `var()` substituted from
/// `view` (with a memo: the same allocation as an earlier substitution of
/// these tokens with the same referenced values).
fn substitute_custom(
    tokens: &Arc<[ComponentValue]>,
    view: &CustomView<'_, '_>,
    memo: Option<&mut VarMemo>,
) -> Option<Arc<[ComponentValue]>> {
    let Some(memo) = memo else {
        return substitute(tokens, view).map(Arc::from);
    };
    let mut key = std::mem::take(&mut memo.key);
    key.clear();
    key.push(Arc::as_ptr(tokens) as *const () as usize);
    push_references(tokens, view, &mut key);
    let kept = memo.values.get(key.as_slice()).map(|e| e.value.clone());
    memo.key = key;
    if let Some(kept) = kept {
        rustomium_base::stats::count("style.var.custom_values_kept");
        if var_memo_checked() && substitute(tokens, view).map(Arc::from) != kept {
            eprintln!(
                "rustomium-verify: var() memo: a custom property differs from a fresh substitution"
            );
            if cfg!(test) {
                panic!("var() memo: a custom property differs");
            }
        }
        return kept;
    }
    rustomium_base::stats::count("style.var.custom_values_substituted");
    let value: Option<Arc<[ComponentValue]>> = substitute(tokens, view).map(Arc::from);
    memo.entries += 1;
    memo.values.insert(
        memo.key.clone(),
        ValueEntry {
            _tokens: tokens.clone(),
            _refs: references(tokens, view),
            value: value.clone(),
        },
    );
    value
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
    rustomium_base::stats::count("style.var.substitutions");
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
        SizeSpec::Auto | SizeSpec::Stretch => Size::Auto,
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

    fn apply_font(&mut self, id: LonghandId, r: &Resolved<'_>, font: &mut Font) {
        let parent = &self.inputs.parent.font;
        let initial = &ComputedValues::initial_ref().font;
        let inherit = match r {
            Resolved::Inherit | Resolved::Unset => true,
            Resolved::Initial => false,
            Resolved::Value(_) | Resolved::Shared(_) => {
                let v = r.value().expect("a value");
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
                        // (Zoomed: the parent's size at this element's zoom.)
                        let pz = self.inputs.parent.effective_zoom;
                        let base = parent.size * self.ctx.zoom / pz;
                        let ctx = Context {
                            font_size: parent.size / pz,
                            ..self.ctx
                        };
                        let px = match s {
                            FontSizeSpec::Keyword(f) => 16.0 * f * self.ctx.zoom,
                            FontSizeSpec::Smaller => base / 1.2,
                            FontSizeSpec::Larger => base * 1.2,
                            FontSizeSpec::LP(lp) => {
                                // `rem` on the root refers to the initial font size.
                                lp.compute(&ctx).resolve(base)
                            }
                        };
                        font.size = if px.is_finite() { px.max(0.0) } else { base };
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
            LonghandId::FontSize => {
                let z = if inherit {
                    self.ctx.zoom / self.inputs.parent.effective_zoom
                } else {
                    self.ctx.zoom
                };
                font.size = src.size * z;
            }
            _ => {}
        }
    }

    fn color(&self, c: &SpecifiedColor, current: crate::computed::Rgba) -> crate::computed::Rgba {
        c.to_rgba(current, self.scheme)
    }

    /// A computed colour and, when it is not a legacy sRGB colour, the
    /// colour with its space (see [`ComputedValues::color_exact`]).
    fn exact_color(
        &self,
        c: &SpecifiedColor,
        current: crate::color::AbsoluteColor,
    ) -> (
        crate::computed::Rgba,
        Option<Arc<crate::color::AbsoluteColor>>,
    ) {
        if let SpecifiedColor::Absolute(a) | SpecifiedColor::Named { color: a, .. } = c
            && a.space.is_legacy()
        {
            return (a.to_rgba(), None);
        }
        let exact = c.resolve(&crate::color::ResolveContext {
            current,
            scheme: self.scheme,
            lengths: self.ctx,
        });
        let rgba = exact.to_rgba();
        (rgba, (!exact.space.is_legacy()).then(|| Arc::new(exact)))
    }

    fn apply(&mut self, id: LonghandId, r: &Resolved<'_>, cv: &mut ComputedValues) {
        let inherit = match r {
            Resolved::Inherit => true,
            Resolved::Initial => false,
            Resolved::Unset => id.is_inherited(),
            Resolved::Value(_) | Resolved::Shared(_) => {
                let v = r.value().expect("a value");
                self.apply_value(id, v, cv);
                return;
            }
        };
        if inherit {
            // (At this element's zoom.)
            let rezoom = self.ctx.zoom / self.inputs.parent.effective_zoom;
            if rezoom == 1.0 {
                copy_field(id, self.inputs.parent, cv);
            } else {
                copy_field(id, &self.inputs.parent.rezoomed(rezoom), cv);
            }
            return;
        }
        // `currentcolor` initial values.
        match id {
            LonghandId::TextDecorationColor => cv.text_decoration_color = cv.color,
            LonghandId::BorderTopColor => cv.border.top.color = cv.color,
            LonghandId::BorderRightColor => cv.border.right.color = cv.color,
            LonghandId::BorderBottomColor => cv.border.bottom.color = cv.color,
            LonghandId::BorderLeftColor => cv.border.left.color = cv.color,
            _ if self.ctx.zoom == 1.0 => copy_field(id, ComputedValues::initial_ref(), cv),
            _ => copy_field(id, &ComputedValues::initial().rezoomed(self.ctx.zoom), cv),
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
            (L::OverscrollBehaviorX, V::Overscroll(o)) => cv.overscroll_behavior.0 = *o,
            (L::OverscrollBehaviorY, V::Overscroll(o)) => cv.overscroll_behavior.1 = *o,
            (
                L::Top
                | L::Right
                | L::Bottom
                | L::Left
                | L::MarginTop
                | L::MarginRight
                | L::MarginBottom
                | L::MarginLeft,
                V::LPAuto(v),
            ) => {
                let p = crate::anchor::AnchorProp::of(id).expect("an anchor property");
                let e = match v {
                    LPAuto::LP(l) => crate::anchor::expr_of(l, &ctx),
                    LPAuto::Auto => None,
                };
                let margin = matches!(
                    id,
                    L::MarginTop | L::MarginRight | L::MarginBottom | L::MarginLeft
                );
                // (With an anchor function: the initial value, until layout.)
                let value = match (&e, margin) {
                    (None, _) => lpa(v, &ctx),
                    (Some(_), true) => LengthPercentageAuto::ZERO,
                    (Some(_), false) => LengthPercentageAuto::Auto,
                };
                match id {
                    L::Top => cv.inset.top = value,
                    L::Right => cv.inset.right = value,
                    L::Bottom => cv.inset.bottom = value,
                    L::Left => cv.inset.left = value,
                    L::MarginTop => cv.margin.top = value,
                    L::MarginRight => cv.margin.right = value,
                    L::MarginBottom => cv.margin.bottom = value,
                    _ => cv.margin.left = value,
                }
                crate::anchor::set_expr(cv, p, e);
            }
            (L::PaddingTop, V::LP(v)) => cv.padding.top = v.compute(&ctx),
            (L::PaddingRight, V::LP(v)) => cv.padding.right = v.compute(&ctx),
            (L::PaddingBottom, V::LP(v)) => cv.padding.bottom = v.compute(&ctx),
            (L::PaddingLeft, V::LP(v)) => cv.padding.left = v.compute(&ctx),
            (L::ZIndex, V::ZIndex(z)) => cv.z_index = *z,
            (L::Width | L::Height | L::MinWidth | L::MinHeight, V::Size(s)) => {
                let e = match s {
                    SizeSpec::LP(l) => crate::anchor::expr_of(l, &ctx),
                    _ => None,
                };
                let value = if e.is_some() {
                    Size::Auto
                } else {
                    size(s, &ctx)
                };
                match id {
                    L::Width => {
                        cv.width = value;
                        cv.width_stretch = *s == SizeSpec::Stretch;
                    }
                    L::Height => {
                        cv.height = value;
                        cv.height_stretch = *s == SizeSpec::Stretch;
                    }
                    L::MinWidth => cv.min_width = value,
                    _ => cv.min_height = value,
                }
                let p = crate::anchor::AnchorProp::of(id).expect("an anchor property");
                crate::anchor::set_expr(cv, p, e);
            }
            (L::MaxWidth | L::MaxHeight, V::MaxSize(s)) => {
                let e = match s {
                    MaxSizeSpec::LP(l) => crate::anchor::expr_of(l, &ctx),
                    _ => None,
                };
                let value = if e.is_some() {
                    MaxSize::None
                } else {
                    max_size(s, &ctx)
                };
                if id == L::MaxWidth {
                    cv.max_width = value;
                } else {
                    cv.max_height = value;
                }
                let p = crate::anchor::AnchorProp::of(id).expect("an anchor property");
                crate::anchor::set_expr(cv, p, e);
            }
            (
                L::BorderTopWidth | L::BorderRightWidth | L::BorderBottomWidth | L::BorderLeftWidth,
                V::LineWidth(w),
            ) => {
                let px = match w {
                    LineWidth::Thin => ctx.zoom,
                    LineWidth::Medium => 3.0 * ctx.zoom,
                    LineWidth::Thick => 5.0 * ctx.zoom,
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
            (L::WebkitTextStrokeWidth, V::LineWidth(w)) => {
                cv.text_stroke_width = match w {
                    LineWidth::Thin => ctx.zoom,
                    LineWidth::Medium => 3.0 * ctx.zoom,
                    LineWidth::Thick => 5.0 * ctx.zoom,
                    LineWidth::Length(l) => l.compute(&ctx).px,
                };
            }
            (L::WebkitTextStrokeColor, V::Color(c)) => {
                cv.text_stroke_color = match c {
                    SpecifiedColor::CurrentColor => None,
                    c => Some(self.color(c, cv.color)),
                };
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
            (L::BackgroundColor, V::Color(c)) => {
                let (rgba, exact) = self.exact_color(c, cv.color_exact());
                cv.background_color = rgba;
                cv.background_color_exact = exact;
            }
            (L::Opacity, V::Opacity(o)) => cv.opacity = *o,
            (L::Zoom, V::Zoom(z)) => cv.zoom = *z,
            (L::TextDecorationLine, V::TextDecorationLine(l)) => cv.text_decoration_line = *l,
            (L::TextDecorationStyle, V::TextDecorationStyle(s)) => cv.text_decoration_style = *s,
            (L::TextDecorationColor, V::Color(c)) => {
                cv.text_decoration_color = self.color(c, cv.color);
            }
            (L::Content, V::Content(c)) => cv.content = self.content(c),
            (L::Color, V::Color(c)) => {
                // `currentcolor` in `color` means the inherited colour.
                let (rgba, exact) = self.exact_color(c, self.parent().color_exact());
                cv.color = rgba;
                cv.color_exact = exact;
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
            (L::WritingMode, V::WritingMode(w)) => cv.writing_mode = *w,
            (L::TextOrientation, V::TextOrientation(t)) => cv.text_orientation = *t,
            (L::TextCombineUpright, V::TextCombineUpright(t)) => cv.text_combine_upright = *t,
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
            (L::ScrollbarWidth, V::Ui(crate::ui::UiValue::ScrollbarWidth(w))) => {
                cv.scrollbar_width = *w;
            }
            (L::Hyphens, V::Ui(crate::ui::UiValue::Hyphens(h))) => cv.hyphens = *h,
            (L::WordBreak, V::Ui(crate::ui::UiValue::WordBreak(w))) => cv.word_break = *w,
            (L::LineBreak, V::Ui(crate::ui::UiValue::LineBreak(l))) => cv.line_break = *l,
            (L::WrapInside, V::Ui(crate::ui::UiValue::WrapInside(w))) => cv.wrap_inside = *w,
            (L::Contain, V::Ui(crate::ui::UiValue::Contain(c))) => cv.contain = *c,
            (L::ContentVisibility, V::Ui(crate::ui::UiValue::ContentVisibility(c))) => {
                cv.content_visibility = *c;
            }
            (L::CounterReset, V::Counters(c)) => cv.counter_reset = c.clone(),
            (L::CounterIncrement, V::Counters(c)) => cv.counter_increment = c.clone(),
            (L::CounterSet, V::Counters(c)) => cv.counter_set = c.clone(),
            (
                L::TextOverflow | L::MaxLines | L::BlockEllipsis | L::Continue | L::WebkitBoxOrient,
                V::Ui(v),
            ) => crate::truncation::apply(id, v, cv),
            (L::ScrollbarColor, V::Ui(crate::ui::UiValue::ScrollbarColor(c))) => {
                cv.scrollbar_color = c.as_deref().map(|(thumb, track)| {
                    (self.color(thumb, cv.color), self.color(track, cv.color))
                });
            }
            (L::UserSelect, V::Ui(crate::ui::UiValue::UserSelect(u))) => cv.user_select = *u,
            (L::TouchAction, V::Ui(crate::ui::UiValue::TouchAction(t))) => cv.touch_action = *t,
            (L::ScrollbarGutter, V::Ui(crate::ui::UiValue::ScrollbarGutter(g))) => {
                cv.scrollbar_gutter = *g;
            }
            (L::FieldSizing, V::Ui(crate::ui::UiValue::FieldSizing(f))) => cv.field_sizing = *f,
            (L::PointerEvents, V::Ui(crate::ui::UiValue::PointerEvents(u))) => {
                cv.pointer_events = *u;
            }
            (_, V::Background(b)) => {
                let cx = crate::background::ComputeContext {
                    ctx: &ctx,
                    scheme: self.inputs.device.color_scheme,
                    current_color: cv.color,
                    current_exact: cv.color_exact(),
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
            (_, V::Multicol(m)) => crate::multicol::apply(id, m, &ctx, self.scheme, cv),
            (_, V::Timeline(t)) => crate::scroll_timeline::apply(id, t, &ctx, cv),
            (_, V::Scroll(s)) => crate::scroll_snap::apply(id, s, &ctx, cv),
            (_, V::Compositing(c)) => crate::compositing::apply(id, c, &ctx, self.scheme, cv),
            (_, V::FontFeature(f)) => crate::font_features::apply(id, f, cv),
            (_, V::Container(c)) => crate::container::apply(c, cv),
            (_, V::Anchor(a)) => crate::anchor::apply(a, cv),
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
                        ContentItemSpec::Counter(name, style) => {
                            out.push(ContentItem::Counter(name.clone(), style.clone()));
                        }
                        ContentItemSpec::Counters(name, sep, style) => out.push(
                            ContentItem::Counters(name.clone(), sep.clone(), style.clone()),
                        ),
                        ContentItemSpec::NoOpenQuote | ContentItemSpec::NoCloseQuote => {}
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
    if crate::anchor::copy_field(id, src, dst) {
        return;
    }
    match id {
        L::Display => dst.display = src.display,
        L::Position => dst.position = src.position,
        L::Float => dst.float = src.float,
        L::Clear => dst.clear = src.clear,
        L::BoxSizing => dst.box_sizing = src.box_sizing,
        L::OverflowX => dst.overflow_x = src.overflow_x,
        L::OverflowY => dst.overflow_y = src.overflow_y,
        L::OverscrollBehaviorX => dst.overscroll_behavior.0 = src.overscroll_behavior.0,
        L::OverscrollBehaviorY => dst.overscroll_behavior.1 = src.overscroll_behavior.1,
        L::Top => dst.inset.top = src.inset.top,
        L::Right => dst.inset.right = src.inset.right,
        L::Bottom => dst.inset.bottom = src.inset.bottom,
        L::Left => dst.inset.left = src.inset.left,
        L::ZIndex => dst.z_index = src.z_index,
        L::Width => {
            dst.width = src.width;
            dst.width_stretch = src.width_stretch;
        }
        L::Height => {
            dst.height = src.height;
            dst.height_stretch = src.height_stretch;
        }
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
        L::BackgroundColor => {
            dst.background_color = src.background_color;
            dst.background_color_exact = src.background_color_exact.clone();
        }
        L::Opacity => dst.opacity = src.opacity,
        L::Zoom => dst.zoom = src.zoom,
        L::TextDecorationLine => dst.text_decoration_line = src.text_decoration_line,
        L::TextDecorationStyle => dst.text_decoration_style = src.text_decoration_style,
        L::TextDecorationColor => dst.text_decoration_color = src.text_decoration_color,
        L::Content => dst.content = src.content.clone(),
        L::Color => {
            dst.color = src.color;
            dst.color_exact = src.color_exact.clone();
        }
        L::LineHeight => dst.line_height = src.line_height,
        L::TextAlign => dst.text_align = src.text_align,
        L::TextIndent => dst.text_indent = src.text_indent,
        L::Direction => dst.direction = src.direction,
        L::WritingMode => dst.writing_mode = src.writing_mode,
        L::TextOrientation => dst.text_orientation = src.text_orientation,
        L::TextCombineUpright => dst.text_combine_upright = src.text_combine_upright,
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
        L::WebkitTextStrokeWidth => dst.text_stroke_width = src.text_stroke_width,
        L::WebkitTextStrokeColor => dst.text_stroke_color = src.text_stroke_color,
        L::ColorScheme => dst.color_scheme = src.color_scheme,
        L::ScrollbarWidth => dst.scrollbar_width = src.scrollbar_width,
        L::Hyphens => dst.hyphens = src.hyphens,
        L::WordBreak => dst.word_break = src.word_break,
        L::LineBreak => dst.line_break = src.line_break,
        L::WrapInside => dst.wrap_inside = src.wrap_inside,
        L::Contain => dst.contain = src.contain,
        L::ContentVisibility => dst.content_visibility = src.content_visibility,
        L::CounterReset => dst.counter_reset = src.counter_reset.clone(),
        L::CounterIncrement => dst.counter_increment = src.counter_increment.clone(),
        L::CounterSet => dst.counter_set = src.counter_set.clone(),
        L::ScrollbarColor => dst.scrollbar_color = src.scrollbar_color,
        L::UserSelect => dst.user_select = src.user_select,
        L::TouchAction => dst.touch_action = src.touch_action,
        L::ScrollbarGutter => dst.scrollbar_gutter = src.scrollbar_gutter,
        L::FieldSizing => dst.field_sizing = src.field_sizing,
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
                || crate::multicol::copy_field(id, src, dst)
                || crate::scroll_snap::copy_field(id, src, dst)
                || crate::scroll_timeline::copy_field(id, src, dst)
                || crate::compositing::copy_field(id, src, dst)
                || crate::font_features::copy_field(id, src, dst)
                || crate::truncation::copy_field(id, src, dst)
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

/// The used line clamp (CSS Overflow 4 §4.2): `max-lines` applies with
/// `continue: discard | collapse`, and with `-webkit-legacy` (what
/// `-webkit-line-clamp` sets) only to `display: -webkit-box` /
/// `-webkit-inline-box` with `-webkit-box-orient: vertical`, which then
/// compute to `flow-root` / `inline-block`.
fn line_clamp_fixup(cv: &mut ComputedValues) {
    use crate::truncation::{BoxOrient, Continue};
    cv.clamp_lines = 0;
    let legacy_box = match cv.display {
        Display::Normal {
            outside,
            inside: DisplayInside::WebkitBox,
            list_item,
        } if cv.webkit_box_orient == BoxOrient::Vertical => Some((outside, list_item)),
        _ => None,
    };
    let applies = match cv.continue_ {
        Continue::Normal => false,
        Continue::Discard | Continue::Collapse => true,
        Continue::WebkitLegacy => legacy_box.is_some(),
    };
    if !applies {
        return;
    }
    if let Some((outside, list_item)) = legacy_box {
        cv.display = Display::Normal {
            outside,
            inside: DisplayInside::FlowRoot,
            list_item,
        };
    }
    cv.clamp_lines = cv.max_lines.lines.unwrap_or(0);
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
            inside: DisplayInside::Flex | DisplayInside::Grid | DisplayInside::WebkitBox,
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
    line_clamp_fixup(cv);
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
            | L::X
            | L::Y
            | L::Cx
            | L::Cy
            | L::R
            | L::Rx
            | L::Ry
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
    custom: &Arc<CustomProperties>,
    changed: &[LonghandId],
) {
    let direction = cv.direction;
    let writing_mode = cv.writing_mode;
    let mut computer = Computer {
        inputs,
        ctx: Context {
            font_size: cv.font.size / cv.effective_zoom,
            root_font_size: inputs.root_font_size,
            line_height: cv.line_height_px(cv.font.size * 1.2) / cv.effective_zoom,
            root_line_height: inputs.root_line_height,
            viewport_width: inputs.device.viewport_width,
            viewport_height: inputs.device.viewport_height,
            container_width: inputs.container.0,
            container_height: inputs.container.1,
            zoom: cv.effective_zoom,
        },
        scheme: cv.color_scheme.used(inputs.device.color_scheme),
    };
    for &id in changed {
        debug_assert!(patchable(id));
        let mut slot = Slot::Empty;
        for_each_declaration(blocks, |key, decl, block| {
            if let PropertyDeclaration::Longhand(d, v) = decl
                && d.to_physical_wm(writing_mode, direction) == id
                && !skip(slot, key)
            {
                slot = sweep_one(*d, v, key, block);
            }
        });
        match resolve_slot(slot, custom, None) {
            Some(r) => computer.apply(id, &r, cv),
            // (Not declared: what `ComputedValues::inherited_from` gives a
            // non-inherited property.)
            None => copy_field(id, ComputedValues::initial_ref(), cv),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folded_overlay_leaves_no_room_for_copies_to_repeat() {
        let value: Arc<[ComponentValue]> = Arc::from(Vec::new());
        let mut root = CustomProperties::default();
        for i in 0..2000 {
            root.insert(format!("--token-{i}").into(), value.clone());
        }
        root.compact();
        assert_eq!(root.base.len(), 2000);
        assert_eq!(root.overlay.capacity(), 0);
        // An element that sets one property has a table of that size.
        let mut child = root.clone();
        child.insert("--own".into(), value);
        child.compact();
        assert!(Arc::ptr_eq(&child.base, &root.base));
        assert!(child.overlay.capacity() < 16);
        assert_eq!(child.iter().count(), 2001);
    }
}
