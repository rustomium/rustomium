//! Scroll-driven animations (<https://drafts.csswg.org/scroll-animations-1/>):
//! the properties that name scroll and view progress timelines
//! (`scroll-timeline*`, `view-timeline*`, `timeline-scope`) and attach
//! animations to them (`animation-timeline`, `animation-range*`), and the
//! progress of an animation along such a timeline ([`Progress`]).
//!
//! The embedder knows where the boxes are: it finds the timeline of each
//! attached animation ([`crate::timeline::Timeline::attached`]) and says
//! where it stands ([`crate::timeline::Timeline::set_progress`]).

use std::sync::Arc;

use rustomium_css_parser::{ComponentValue, Token};

use crate::computed::{ComputedValues, LengthPercentage};
use crate::input::{Input, split_commas};
use crate::properties::{CssWide, LonghandId, ShorthandId, SpecifiedValue};
use crate::values::{Context, SpecifiedLP, parse_length_percentage};

use LonghandId as L;

/// `<axis>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub enum Axis {
    #[default]
    Block,
    Inline,
    X,
    Y,
}

impl Axis {
    /// The keyword.
    pub fn name(self) -> &'static str {
        match self {
            Axis::Block => "block",
            Axis::Inline => "inline",
            Axis::X => "x",
            Axis::Y => "y",
        }
    }

    /// The axis with the name `s` (lowercase).
    pub fn from_name(s: &str) -> Option<Axis> {
        Some(match s {
            "block" => Axis::Block,
            "inline" => Axis::Inline,
            "x" => Axis::X,
            "y" => Axis::Y,
            _ => return None,
        })
    }
}

/// The scroller of `scroll()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub enum Scroller {
    #[default]
    Nearest,
    Root,
    /// `self`.
    Own,
}

/// `view-timeline-inset`: the start and end insets (`None`: `auto`).
#[derive(Debug, Clone, PartialEq)]
pub struct Inset<T>(pub Option<T>, pub Option<T>);

/// One `animation-timeline`.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum TimelineRef<T = LengthPercentage> {
    /// `auto`: the document's timeline.
    #[default]
    Auto,
    /// `none`.
    None,
    /// `<dashed-ident>`.
    Named(Arc<str>),
    /// `scroll()`.
    Scroll(Scroller, Axis),
    /// `view()`.
    View(Axis, Inset<T>),
}

/// `<timeline-range-name>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum RangeName {
    Cover,
    Contain,
    Entry,
    Exit,
    EntryCrossing,
    ExitCrossing,
    Scroll,
}

impl RangeName {
    /// The keyword.
    pub fn name(self) -> &'static str {
        match self {
            RangeName::Cover => "cover",
            RangeName::Contain => "contain",
            RangeName::Entry => "entry",
            RangeName::Exit => "exit",
            RangeName::EntryCrossing => "entry-crossing",
            RangeName::ExitCrossing => "exit-crossing",
            RangeName::Scroll => "scroll",
        }
    }

    /// The range with the name `s`.
    pub fn from_name(s: &str) -> Option<RangeName> {
        Some(match s.to_ascii_lowercase().as_str() {
            "cover" => RangeName::Cover,
            "contain" => RangeName::Contain,
            "entry" => RangeName::Entry,
            "exit" => RangeName::Exit,
            "entry-crossing" => RangeName::EntryCrossing,
            "exit-crossing" => RangeName::ExitCrossing,
            "scroll" => RangeName::Scroll,
            _ => return None,
        })
    }
}

/// `animation-range-start` or `-end` (`None`: `normal`).
pub type RangeBound<T = LengthPercentage> = Option<(Option<RangeName>, T)>;

/// The timelines an element declares.
#[derive(Debug, Clone, PartialEq)]
pub struct DeclaredTimelines {
    /// `scroll-timeline-name` (`None`: `none`).
    pub scroll_names: Arc<[Option<Arc<str>>]>,
    /// `scroll-timeline-axis`.
    pub scroll_axes: Arc<[Axis]>,
    /// `view-timeline-name`.
    pub view_names: Arc<[Option<Arc<str>>]>,
    /// `view-timeline-axis`.
    pub view_axes: Arc<[Axis]>,
    /// `view-timeline-inset`.
    pub view_insets: Arc<[Inset<LengthPercentage>]>,
    /// `timeline-scope`.
    pub scope: Scope,
}

/// `timeline-scope`.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Scope {
    /// `none`.
    #[default]
    None,
    /// `all`.
    All,
    /// `<dashed-ident>#`.
    Names(Arc<[Arc<str>]>),
}

impl Default for DeclaredTimelines {
    fn default() -> Self {
        DeclaredTimelines {
            scroll_names: Arc::from([None]),
            scroll_axes: Arc::from([Axis::Block]),
            view_names: Arc::from([None]),
            view_axes: Arc::from([Axis::Block]),
            view_insets: Arc::from([Inset(None, None)]),
            scope: Scope::None,
        }
    }
}

/// A timeline declared by an element.
#[derive(Debug, Clone, PartialEq)]
pub enum Declared {
    /// A scroll progress timeline of the element.
    Scroll(Axis),
    /// A view progress timeline of the element.
    View(Axis, Inset<LengthPercentage>),
}

impl DeclaredTimelines {
    /// The timeline `name` the element declares (scroll timelines take
    /// precedence; of two with one name the last does).
    pub fn find(&self, name: &str) -> Option<Declared> {
        // (Of a list shorter than the names' the last value counts.)
        fn omitted<T>(list: &[T], i: usize) -> Option<&T> {
            list.get(i).or(list.last())
        }
        let last = |names: &[Option<Arc<str>>]| {
            names
                .iter()
                .rposition(|n| n.as_deref().is_some_and(|n| n == name))
        };
        if let Some(i) = last(&self.scroll_names) {
            return Some(Declared::Scroll(*omitted(&self.scroll_axes, i)?));
        }
        let i = last(&self.view_names)?;
        Some(Declared::View(
            *omitted(&self.view_axes, i)?,
            omitted(&self.view_insets, i)?.clone(),
        ))
    }

    /// Whether `timeline-scope` has `name`.
    pub fn scopes(&self, name: &str) -> bool {
        match &self.scope {
            Scope::None => false,
            Scope::All => true,
            Scope::Names(n) => n.iter().any(|n| &**n == name),
        }
    }

    /// Whether the element declares no timeline and no scope.
    pub fn is_empty(&self) -> bool {
        self.scope == Scope::None
            && self
                .scroll_names
                .iter()
                .chain(self.view_names.iter())
                .all(Option::is_none)
    }
}

/// The start and end of a view timeline's named range, in the scroll
/// offsets of its scroller.
pub type Span = (f64, f64);

/// Where a progress timeline stands (all in px of scrolling along its
/// axis).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Progress {
    /// The scroll offset.
    pub offset: f64,
    /// The scroll offsets at 0 % and 100 % of the timeline.
    pub range: Span,
    /// The scroller's whole range (0 to its largest scroll offset).
    pub limits: Span,
    /// The offsets at which a view timeline's subject begins and is done
    /// entering at the end edge of the scrollport, and leaving at its
    /// start edge (`None`: a scroll timeline).
    pub view: Option<ViewEdges>,
}

/// See [`Progress::view`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewEdges {
    /// The subject's start edge meets the end of the view progress
    /// visibility range.
    pub enter: Span,
    /// Its start edge, then its end edge, meets the start of the range.
    pub leave: Span,
}

impl Progress {
    /// The span of a named range (a scroll timeline has none but its own).
    ///
    /// <https://drafts.csswg.org/scroll-animations-1/#view-timelines-ranges>
    pub fn named(&self, name: RangeName) -> Span {
        let Some(v) = self.view else {
            return self.range;
        };
        let (enter, leave) = (v.enter, v.leave);
        // The subject fits (or covers) the scrollport between these.
        let inner = (enter.1.min(leave.0), enter.1.max(leave.0));
        match name {
            RangeName::Cover => (enter.0, leave.1),
            RangeName::Contain => inner,
            RangeName::Entry => (enter.0, inner.0),
            RangeName::Exit => (inner.1, leave.1),
            RangeName::EntryCrossing => enter,
            RangeName::ExitCrossing => leave,
            RangeName::Scroll => self.limits,
        }
    }

    /// The scroll offset of a place in a named range or in the timeline.
    pub fn place(&self, name: Option<RangeName>, at: LengthPercentage) -> f64 {
        let (start, end) = name.map_or(self.range, |n| self.named(n));
        start + f64::from(at.px) + f64::from(at.fraction) * (end - start)
    }

    /// The scroll offsets an animation with this `animation-range` starts
    /// and ends at.
    pub fn attachment(&self, start: &RangeBound, end: &RangeBound) -> Span {
        let at = |b: &RangeBound, normal: f64| b.map_or(normal, |(n, lp)| self.place(n, lp));
        (at(start, self.range.0), at(end, self.range.1))
    }

    /// The timeline's progress (0 to 1; `None` without a range).
    pub fn fraction(&self) -> Option<f64> {
        let (a, b) = self.range;
        (b != a).then(|| (self.offset - a) / (b - a))
    }

    /// Whether the scroller stands at an end of the timeline: there, an
    /// animation that ends exactly here is still active.
    ///
    /// <https://drafts.csswg.org/web-animations-2/#at-progress-timeline-boundary>
    pub fn at_boundary(&self) -> bool {
        let near = |a: f64, b: f64| (a - b).abs() < 1e-3;
        near(self.offset, self.limits.0) || near(self.offset, self.limits.1)
    }
}

/// A specified longhand of this module.
#[derive(Debug, Clone, PartialEq)]
pub enum TimelineValue {
    /// `scroll-timeline-name`, `view-timeline-name`.
    Names(Vec<Option<Arc<str>>>),
    /// `scroll-timeline-axis`, `view-timeline-axis`.
    Axes(Vec<Axis>),
    /// `view-timeline-inset`.
    Insets(Vec<Inset<SpecifiedLP>>),
    /// `timeline-scope`.
    Scope(Scope),
    /// `animation-timeline`.
    Timelines(Vec<TimelineRef<SpecifiedLP>>),
    /// `animation-range-start`, `animation-range-end`.
    Range(Vec<RangeBound<SpecifiedLP>>),
}

/// Whether `id` is one of this module's longhands.
pub(crate) fn is_timeline_longhand(id: LonghandId) -> bool {
    matches!(
        id,
        L::ScrollTimelineName
            | L::ScrollTimelineAxis
            | L::ViewTimelineName
            | L::ViewTimelineAxis
            | L::ViewTimelineInset
            | L::TimelineScope
            | L::AnimationTimeline
            | L::AnimationRangeStart
            | L::AnimationRangeEnd
    )
}

// ------------------------------------------------------------ parsing

fn dashed_ident(i: &mut Input<'_>) -> Option<Arc<str>> {
    let id = i.ident()?;
    (id.starts_with("--") && id.len() > 2).then(|| Arc::from(id))
}

fn axis(i: &mut Input<'_>) -> Option<Axis> {
    i.try_parse(|i| Axis::from_name(&i.ident()?.to_ascii_lowercase()))
}

fn name(i: &mut Input<'_>) -> Option<Option<Arc<str>>> {
    if i.expect_ident("none") {
        return Some(None);
    }
    i.try_parse(dashed_ident).map(Some)
}

/// `[ auto | <length-percentage> ]{1,2}`.
fn inset(i: &mut Input<'_>) -> Option<Inset<SpecifiedLP>> {
    let one = |i: &mut Input<'_>| {
        if i.expect_ident("auto") {
            return Some(None);
        }
        i.try_parse(parse_length_percentage).map(Some)
    };
    let start = one(i)?;
    let end = one(i).unwrap_or_else(|| start.clone());
    Some(Inset(start, end))
}

fn timeline(i: &mut Input<'_>) -> Option<TimelineRef<SpecifiedLP>> {
    if i.expect_ident("auto") {
        return Some(TimelineRef::Auto);
    }
    if i.expect_ident("none") {
        return Some(TimelineRef::None);
    }
    if let Some(n) = i.try_parse(dashed_ident) {
        return Some(TimelineRef::Named(n));
    }
    let f = i.function()?;
    let mut args = Input::new(&f.arguments);
    let args = &mut args;
    let mut ax = None;
    let v = match f.name.to_ascii_lowercase().as_str() {
        "scroll" => {
            let mut scroller = None;
            while !args.is_exhausted() {
                if ax.is_none()
                    && let Some(a) = axis(args)
                {
                    ax = Some(a);
                } else if scroller.is_none() {
                    scroller = Some(match args.ident()?.to_ascii_lowercase().as_str() {
                        "nearest" => Scroller::Nearest,
                        "root" => Scroller::Root,
                        "self" => Scroller::Own,
                        _ => return None,
                    });
                } else {
                    return None;
                }
            }
            TimelineRef::Scroll(scroller.unwrap_or_default(), ax.unwrap_or_default())
        }
        "view" => {
            let mut ins = None;
            while !args.is_exhausted() {
                if ax.is_none()
                    && let Some(a) = axis(args)
                {
                    ax = Some(a);
                } else if ins.is_none() {
                    ins = Some(inset(args)?);
                } else {
                    return None;
                }
            }
            TimelineRef::View(ax.unwrap_or_default(), ins.unwrap_or(Inset(None, None)))
        }
        _ => return None,
    };
    Some(v)
}

/// `normal | <length-percentage> | <timeline-range-name>
/// <length-percentage>?` (`missing`: the percentage of a name alone).
fn bound(i: &mut Input<'_>, missing: f32) -> Option<RangeBound<SpecifiedLP>> {
    if i.expect_ident("normal") {
        return Some(None);
    }
    if let Some(lp) = i.try_parse(parse_length_percentage) {
        return Some(Some((None, lp)));
    }
    let n = i.try_parse(|i| RangeName::from_name(i.ident()?))?;
    let at = i
        .try_parse(parse_length_percentage)
        .unwrap_or(SpecifiedLP::Percentage(missing));
    Some(Some((Some(n), at)))
}

fn list<T>(
    value: &[ComponentValue],
    mut item: impl FnMut(&mut Input<'_>) -> Option<T>,
) -> Option<Vec<T>> {
    split_commas(value)
        .into_iter()
        .map(|part| {
            let mut i = Input::new(part);
            let v = item(&mut i)?;
            i.is_exhausted().then_some(v)
        })
        .collect()
}

/// Parses a longhand of this module.
pub(crate) fn parse_longhand(id: LonghandId, value: &[ComponentValue]) -> Option<TimelineValue> {
    Some(match id {
        L::ScrollTimelineName | L::ViewTimelineName => TimelineValue::Names(list(value, name)?),
        L::ScrollTimelineAxis | L::ViewTimelineAxis => TimelineValue::Axes(list(value, axis)?),
        L::ViewTimelineInset => TimelineValue::Insets(list(value, inset)?),
        L::TimelineScope => {
            let is = |word: &str| {
                let mut i = Input::new(value);
                i.expect_ident(word) && i.is_exhausted()
            };
            TimelineValue::Scope(if is("none") {
                Scope::None
            } else if is("all") {
                Scope::All
            } else {
                Scope::Names(list(value, dashed_ident)?.into())
            })
        }
        L::AnimationTimeline => TimelineValue::Timelines(list(value, timeline)?),
        L::AnimationRangeStart => TimelineValue::Range(list(value, |i| bound(i, 0.0))?),
        L::AnimationRangeEnd => TimelineValue::Range(list(value, |i| bound(i, 100.0))?),
        _ => return None,
    })
}

/// The specified value.
pub(crate) fn value(v: TimelineValue) -> SpecifiedValue {
    SpecifiedValue::Timeline(Box::new(v))
}

fn parse_shorthand_values(
    id: ShorthandId,
    value: &[ComponentValue],
) -> Option<Vec<(LonghandId, TimelineValue)>> {
    use TimelineValue as V;
    let parts = split_commas(value);
    Some(match id {
        ShorthandId::AnimationRange => {
            let (mut starts, mut ends) = (Vec::new(), Vec::new());
            for part in parts {
                let mut i = Input::new(part);
                let start = bound(&mut i, 0.0)?;
                let end = if i.is_exhausted() {
                    match &start {
                        Some((Some(n), _)) => Some((Some(*n), SpecifiedLP::Percentage(100.0))),
                        _ => None,
                    }
                } else {
                    bound(&mut i, 100.0)?
                };
                if !i.is_exhausted() {
                    return None;
                }
                starts.push(start);
                ends.push(end);
            }
            vec![
                (L::AnimationRangeStart, V::Range(starts)),
                (L::AnimationRangeEnd, V::Range(ends)),
            ]
        }
        ShorthandId::ScrollTimeline | ShorthandId::ViewTimeline => {
            let view = id == ShorthandId::ViewTimeline;
            let (mut names, mut axes, mut insets) = (Vec::new(), Vec::new(), Vec::new());
            for part in parts {
                let mut i = Input::new(part);
                names.push(name(&mut i)?);
                let (mut ax, mut ins) = (None, None);
                while !i.is_exhausted() {
                    if ax.is_none()
                        && let Some(a) = axis(&mut i)
                    {
                        ax = Some(a);
                    } else if view && ins.is_none() {
                        ins = Some(inset(&mut i)?);
                    } else {
                        return None;
                    }
                }
                axes.push(ax.unwrap_or_default());
                insets.push(ins.unwrap_or(Inset(None, None)));
            }
            if view {
                vec![
                    (L::ViewTimelineName, V::Names(names)),
                    (L::ViewTimelineAxis, V::Axes(axes)),
                    (L::ViewTimelineInset, V::Insets(insets)),
                ]
            } else {
                vec![
                    (L::ScrollTimelineName, V::Names(names)),
                    (L::ScrollTimelineAxis, V::Axes(axes)),
                ]
            }
        }
        _ => return None,
    })
}

/// Parses `scroll-timeline`, `view-timeline` and `animation-range`.
pub(crate) fn parse_shorthand(
    id: ShorthandId,
    value: &[ComponentValue],
) -> Option<Vec<(LonghandId, SpecifiedValue)>> {
    let parsed = parse_shorthand_values(id, value)?;
    Some(
        parsed
            .into_iter()
            .map(|(l, v)| (l, self::value(v)))
            .collect(),
    )
}

/// A range bound given by a script (`entry 25%`, `40px`).
pub fn script_range(text: &str, end: bool) -> RangeBound {
    let tokens = rustomium_css_parser::parse_component_values(text).output;
    let mut i = Input::new(&tokens);
    let b = bound(&mut i, if end { 100.0 } else { 0.0 })??;
    i.is_exhausted()
        .then(|| (b.0, b.1.compute(&Context::default())))
}

/// The offset of a script's keyframe in a named range (`entry 25%`).
pub fn script_place(text: &str) -> Option<(RangeName, f64)> {
    let tokens = rustomium_css_parser::parse_component_values(text).output;
    let (name, part) = parse_keyframe_place(&mut Input::new(&tokens))?;
    Some((name, f64::from(part)))
}

/// The inset of a script's `ViewTimeline`.
pub fn script_inset(text: &str) -> Inset<LengthPercentage> {
    let tokens = rustomium_css_parser::parse_component_values(text).output;
    let mut i = Input::new(&tokens);
    inset(&mut i)
        .filter(|_| i.is_exhausted())
        .map_or(Inset(None, None), |v| {
            compute_inset(&v, &Context::default())
        })
}

/// The longhands of a shorthand of this module.
pub(crate) fn longhands(id: ShorthandId) -> Option<&'static [LonghandId]> {
    Some(match id {
        ShorthandId::ScrollTimeline => &[L::ScrollTimelineName, L::ScrollTimelineAxis],
        ShorthandId::ViewTimeline => &[
            L::ViewTimelineName,
            L::ViewTimelineAxis,
            L::ViewTimelineInset,
        ],
        ShorthandId::AnimationRange => &[L::AnimationRangeStart, L::AnimationRangeEnd],
        _ => return None,
    })
}

/// The value of an `@keyframes` selector `<timeline-range-name>
/// <percentage>`.
pub(crate) fn parse_keyframe_place(i: &mut Input<'_>) -> Option<(RangeName, f32)> {
    let n = RangeName::from_name(i.ident()?)?;
    match i.next()? {
        ComponentValue::Token(Token::Percentage(p), _) => Some((n, p.f32() / 100.0)),
        ComponentValue::Function(_) => {
            // (A math function without lengths.)
            None
        }
        _ => None,
    }
}

// ------------------------------------------------------------ computing

fn compute_inset(v: &Inset<SpecifiedLP>, ctx: &Context) -> Inset<LengthPercentage> {
    let c = |v: &Option<SpecifiedLP>| v.as_ref().map(|v| v.compute(ctx));
    Inset(c(&v.0), c(&v.1))
}

/// Applies a specified value to the computed values.
pub(crate) fn apply(id: LonghandId, v: &TimelineValue, ctx: &Context, cv: &mut ComputedValues) {
    use TimelineValue as V;
    match (id, v) {
        (L::AnimationTimeline, V::Timelines(t)) => {
            Arc::make_mut(&mut cv.animations).timelines = t
                .iter()
                .map(|t| match t {
                    TimelineRef::Auto => TimelineRef::Auto,
                    TimelineRef::None => TimelineRef::None,
                    TimelineRef::Named(n) => TimelineRef::Named(n.clone()),
                    TimelineRef::Scroll(s, a) => TimelineRef::Scroll(*s, *a),
                    TimelineRef::View(a, i) => TimelineRef::View(*a, compute_inset(i, ctx)),
                })
                .collect();
            return;
        }
        (L::AnimationRangeStart | L::AnimationRangeEnd, V::Range(r)) => {
            let r = r
                .iter()
                .map(|b| b.as_ref().map(|(n, lp)| (*n, lp.compute(ctx))))
                .collect();
            let a = Arc::make_mut(&mut cv.animations);
            if id == L::AnimationRangeStart {
                a.range_starts = r;
            } else {
                a.range_ends = r;
            }
            return;
        }
        _ => {}
    }
    let t = &mut Arc::make_mut(&mut cv.scroll).timelines;
    match (id, v) {
        (L::ScrollTimelineName, V::Names(n)) => t.scroll_names = n.clone().into(),
        (L::ScrollTimelineAxis, V::Axes(a)) => t.scroll_axes = a.clone().into(),
        (L::ViewTimelineName, V::Names(n)) => t.view_names = n.clone().into(),
        (L::ViewTimelineAxis, V::Axes(a)) => t.view_axes = a.clone().into(),
        (L::ViewTimelineInset, V::Insets(i)) => {
            t.view_insets = i.iter().map(|i| compute_inset(i, ctx)).collect();
        }
        (L::TimelineScope, V::Scope(s)) => t.scope = s.clone(),
        _ => {}
    }
}

/// Copies longhand `id` from `src` to `dst` (`inherit` / `initial`).
/// Returns whether `id` belongs to this module.
pub(crate) fn copy_field(id: LonghandId, src: &ComputedValues, dst: &mut ComputedValues) -> bool {
    if !is_timeline_longhand(id) {
        return false;
    }
    if matches!(
        id,
        L::AnimationTimeline | L::AnimationRangeStart | L::AnimationRangeEnd
    ) {
        if !Arc::ptr_eq(&src.animations, &dst.animations) {
            let (s, d) = (&src.animations, Arc::make_mut(&mut dst.animations));
            match id {
                L::AnimationTimeline => d.timelines = s.timelines.clone(),
                L::AnimationRangeStart => d.range_starts = s.range_starts.clone(),
                _ => d.range_ends = s.range_ends.clone(),
            }
        }
        return true;
    }
    if Arc::ptr_eq(&src.scroll, &dst.scroll) {
        return true;
    }
    let s = &src.scroll.timelines;
    let d = &mut Arc::make_mut(&mut dst.scroll).timelines;
    match id {
        L::ScrollTimelineName => d.scroll_names = s.scroll_names.clone(),
        L::ScrollTimelineAxis => d.scroll_axes = s.scroll_axes.clone(),
        L::ViewTimelineName => d.view_names = s.view_names.clone(),
        L::ViewTimelineAxis => d.view_axes = s.view_axes.clone(),
        L::ViewTimelineInset => d.view_insets = s.view_insets.clone(),
        _ => d.scope = s.scope.clone(),
    }
    true
}

// ------------------------------------------------------------ serialization

/// A length as CSS text.
pub trait LengthText {
    /// The text.
    fn text(&self) -> String;
}

impl LengthText for SpecifiedLP {
    fn text(&self) -> String {
        self.to_css()
    }
}

impl LengthText for LengthPercentage {
    fn text(&self) -> String {
        let n = |v: f32| crate::values::css_number(v);
        let px = |v: f32| format!("{}px", n(crate::values::unzoom(v)));
        if self.fraction == 0.0 {
            px(self.px)
        } else if self.px == 0.0 {
            format!("{}%", n(self.fraction * 100.0))
        } else {
            let sign = if self.px < 0.0 { '-' } else { '+' };
            format!(
                "calc({}% {sign} {})",
                n(self.fraction * 100.0),
                px(self.px.abs())
            )
        }
    }
}

fn commas(parts: impl Iterator<Item = String>) -> String {
    parts.collect::<Vec<_>>().join(", ")
}

/// Timeline names.
pub fn names_css(names: &[Option<Arc<str>>]) -> String {
    commas(names.iter().map(|n| ident_or_none(n.as_deref())))
}

fn ident(n: &str) -> String {
    let mut out = String::new();
    rustomium_css_parser::serialize_identifier(n, &mut out);
    out
}

fn ident_or_none(n: Option<&str>) -> String {
    n.map_or_else(|| "none".into(), ident)
}

/// Axes.
pub fn axes_css(axes: &[Axis]) -> String {
    commas(axes.iter().map(|a| a.name().to_owned()))
}

fn inset_css<T: LengthText + PartialEq>(i: &Inset<T>) -> String {
    let one = |v: &Option<T>| v.as_ref().map_or_else(|| "auto".into(), T::text);
    let (a, b) = (one(&i.0), one(&i.1));
    if a == b { a } else { format!("{a} {b}") }
}

/// Insets.
pub fn insets_css<T: LengthText + PartialEq>(v: &[Inset<T>]) -> String {
    commas(v.iter().map(inset_css))
}

/// `timeline-scope`.
pub fn scope_css(s: &Scope) -> String {
    match s {
        Scope::None => "none".into(),
        Scope::All => "all".into(),
        Scope::Names(n) => commas(n.iter().map(|n| ident(n))),
    }
}

/// `animation-timeline`.
pub fn timelines_css<T: LengthText + PartialEq>(v: &[TimelineRef<T>]) -> String {
    commas(v.iter().map(|t| match t {
        TimelineRef::Auto => "auto".into(),
        TimelineRef::None => "none".into(),
        TimelineRef::Named(n) => ident(n),
        TimelineRef::Scroll(s, a) => {
            let mut parts = Vec::new();
            match s {
                Scroller::Nearest => {}
                Scroller::Root => parts.push("root"),
                Scroller::Own => parts.push("self"),
            }
            if *a != Axis::Block {
                parts.push(a.name());
            }
            format!("scroll({})", parts.join(" "))
        }
        TimelineRef::View(a, i) => {
            let mut parts = Vec::new();
            if *a != Axis::Block {
                parts.push(a.name().to_owned());
            }
            if *i != Inset(None, None) {
                parts.push(inset_css(i));
            }
            format!("view({})", parts.join(" "))
        }
    }))
}

fn bound_css<T: LengthText>(b: &RangeBound<T>, missing: &str) -> String {
    match b {
        None => "normal".into(),
        Some((None, at)) => at.text(),
        Some((Some(n), at)) => {
            let at = at.text();
            if at == missing {
                n.name().into()
            } else {
                format!("{} {at}", n.name())
            }
        }
    }
}

/// `animation-range-start` (or `-end`: `end`).
pub fn range_css<T: LengthText>(v: &[RangeBound<T>], end: bool) -> String {
    let missing = if end { "100%" } else { "0%" };
    commas(v.iter().map(|b| bound_css(b, missing)))
}

/// `animation-range`; empty if the lists are not of one length.
pub fn range_shorthand_css<T: LengthText>(
    starts: &[RangeBound<T>],
    ends: &[RangeBound<T>],
) -> String {
    if starts.len() != ends.len() {
        return String::new();
    }
    commas(starts.iter().zip(ends).map(|(s, e)| {
        let start = bound_css(s, "0%");
        let end = bound_css(e, "100%");
        // (The end that the start alone gives.)
        let implied = match (s, e) {
            (Some((Some(a), _)), Some((Some(b), _))) => a == b && end == b.name(),
            (Some((None, _)), Some((None, at))) => at.text() == "100%",
            (None | Some((None, _)), None) => true,
            _ => false,
        };
        if implied {
            start
        } else {
            format!("{start} {end}")
        }
    }))
}

/// `scroll-timeline`, or `view-timeline` with `insets`; empty if the lists
/// are not of one length.
pub fn timeline_shorthand_css<T: LengthText + PartialEq>(
    names: &[Option<Arc<str>>],
    axes: &[Axis],
    insets: Option<&[Inset<T>]>,
) -> String {
    if names.len() != axes.len() || insets.is_some_and(|i| i.len() != names.len()) {
        return String::new();
    }
    commas(names.iter().zip(axes).enumerate().map(|(i, (n, a))| {
        let mut out = ident_or_none(n.as_deref());
        if *a != Axis::Block {
            out.push(' ');
            out.push_str(a.name());
        }
        if let Some(ins) = insets.map(|v| &v[i]).filter(|i| **i != Inset(None, None)) {
            out.push(' ');
            out.push_str(&inset_css(ins));
        }
        out
    }))
}

impl TimelineValue {
    fn to_css(&self, id: LonghandId) -> String {
        match self {
            TimelineValue::Names(n) => names_css(n),
            TimelineValue::Axes(a) => axes_css(a),
            TimelineValue::Insets(i) => insets_css(i),
            TimelineValue::Scope(s) => scope_css(s),
            TimelineValue::Timelines(t) => timelines_css(t),
            TimelineValue::Range(r) => range_css(r, id == L::AnimationRangeEnd),
        }
    }
}

fn shorthand_css(values: &[(LonghandId, TimelineValue)]) -> Option<String> {
    use TimelineValue as V;
    Some(match values {
        [(_, V::Range(s)), (_, V::Range(e))] => range_shorthand_css(s, e),
        [(_, V::Names(n)), (_, V::Axes(a))] => timeline_shorthand_css::<SpecifiedLP>(n, a, None),
        [(_, V::Names(n)), (_, V::Axes(a)), (_, V::Insets(i))] => {
            timeline_shorthand_css(n, a, Some(i))
        }
        _ => return None,
    })
}

/// The components of a value, if it is one of its own (no `var()`, no
/// CSS-wide keyword: those stay as written).
fn components(text: &str) -> Option<Vec<ComponentValue>> {
    let tokens = rustomium_css_parser::parse_component_values(text).output;
    if crate::input::contains_var(&tokens) || CssWide::from_ident(text.trim()).is_some() {
        return None;
    }
    Some(tokens)
}

/// The canonical specified value of a declaration of one of this module's
/// properties (`None`: not one of them, or as written).
pub fn specified_value(name: &str, text: &str) -> Option<String> {
    if let Some(id) = LonghandId::from_name(name) {
        if !is_timeline_longhand(id) {
            return None;
        }
        return parse_longhand(id, &components(text)?).map(|v| v.to_css(id));
    }
    let id = ShorthandId::from_name(name)?;
    longhands(id)?;
    shorthand_css(&parse_shorthand_values(id, &components(text)?)?)
}

/// A longhand from the declaration of its shorthand, or a shorthand from
/// those of its longhands (`decl`: the declared text and importance).
pub fn cssom_value(
    name: &str,
    decl: impl Fn(&str) -> Option<(String, bool)>,
) -> Option<(String, bool)> {
    if let Some(sh) = ShorthandId::from_name(name) {
        let mut values = Vec::new();
        let mut importance = None;
        for &l in longhands(sh)? {
            let (text, important) = decl(l.name())?;
            if importance
                .replace(important)
                .is_some_and(|i| i != important)
            {
                return None;
            }
            values.push((l, parse_longhand(l, &components(&text)?)?));
        }
        let text = shorthand_css(&values).filter(|t| !t.is_empty())?;
        return Some((text, importance?));
    }
    let id = LonghandId::from_name(name)?;
    let sh = match id {
        L::ScrollTimelineName | L::ScrollTimelineAxis => ShorthandId::ScrollTimeline,
        L::ViewTimelineName | L::ViewTimelineAxis | L::ViewTimelineInset => {
            ShorthandId::ViewTimeline
        }
        L::AnimationRangeStart | L::AnimationRangeEnd => ShorthandId::AnimationRange,
        _ => return None,
    };
    let (text, important) = decl(sh.name())?;
    let Some(tokens) = components(&text) else {
        return CssWide::from_ident(text.trim())
            .map(|_| (text.trim().to_ascii_lowercase(), important));
    };
    let parsed = parse_shorthand_values(sh, &tokens)?;
    let (_, v) = parsed.iter().find(|(l, _)| *l == id)?;
    Some((v.to_css(id), important))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_serialize_in_their_shortest_form() {
        for (name, text, want) in [
            ("animation-timeline", "scroll(y root)", "scroll(root y)"),
            ("animation-timeline", "scroll(block nearest)", "scroll()"),
            ("animation-timeline", "view(1px 2px y)", "view(y 1px 2px)"),
            ("animation-timeline", "view(auto)", "view()"),
            ("animation-timeline", "--a, none, auto", "--a, none, auto"),
            ("animation-range", "entry 0% entry 100%", "entry"),
            ("animation-range", "entry 0% exit 0%", "entry exit 0%"),
            ("animation-range", "entry normal", "entry normal"),
            ("animation-range", "10% normal", "10%"),
            ("animation-range", "normal 100px", "normal 100px"),
            ("animation-range-end", "exit 100%", "exit"),
            ("view-timeline-inset", "auto auto, 1px 1px", "auto, 1px"),
            (
                "view-timeline",
                "--a 1px 2px inline, --b block",
                "--a inline 1px 2px, --b",
            ),
            ("scroll-timeline", "none block", "none"),
            ("timeline-scope", "ALL", "all"),
        ] {
            assert_eq!(
                specified_value(name, text).as_deref(),
                Some(want),
                "{name}: {text}"
            );
        }
        for (name, text) in [
            ("animation-timeline", "foo"),
            ("animation-timeline", "view(1px y 3px)"),
            ("animation-range-end", "50% contain"),
            ("timeline-scope", "none, --a"),
            ("scroll-timeline", "--a 1px"),
        ] {
            assert_eq!(specified_value(name, text), None, "{name}: {text}");
        }
    }

    #[test]
    fn named_ranges_of_a_view_timeline() {
        // A subject of 100 px at 500 px, in a scrollport of 300 px.
        let p = Progress {
            offset: 250.0,
            range: (200.0, 600.0),
            limits: (0.0, 1000.0),
            view: Some(ViewEdges {
                enter: (200.0, 300.0),
                leave: (500.0, 600.0),
            }),
        };
        assert_eq!(p.named(RangeName::Entry), (200.0, 300.0));
        assert_eq!(p.named(RangeName::Contain), (300.0, 500.0));
        assert_eq!(p.named(RangeName::Exit), (500.0, 600.0));
        assert_eq!(p.fraction(), Some(0.125));
        let start = Some((Some(RangeName::Entry), LengthPercentage::percent(50.0)));
        assert_eq!(p.attachment(&start, &None), (250.0, 600.0));
        // One taller than the scrollport: it covers it in between.
        let tall = Progress {
            view: Some(ViewEdges {
                enter: (200.0, 700.0),
                leave: (500.0, 1000.0),
            }),
            ..p
        };
        assert_eq!(tall.named(RangeName::Entry), (200.0, 500.0));
        assert_eq!(tall.named(RangeName::Contain), (500.0, 700.0));
        assert_eq!(tall.named(RangeName::Exit), (700.0, 1000.0));
    }
}
