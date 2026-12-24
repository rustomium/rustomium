//! CSS Animations and CSS Transitions properties.
//!
//! - <https://drafts.csswg.org/css-animations-1/>
//! - <https://drafts.csswg.org/css-transitions-1/>
//!
//! The animation and transition longhands are computed here; the
//! document timeline that runs them is [`crate::timeline`]. Without a
//! timeline (static rendering), an animation whose effect persists after
//! it ends (`animation-fill-mode: forwards` / `both`, a finite iteration
//! count) contributes the keyframe it ends on. `animation-composition` is
//! validated (for `@supports` and `CSS.supports()`) and otherwise ignored.
//! `animation-timeline` and `animation-range` are parsed in
//! [`crate::scroll_timeline`].

use std::sync::Arc;

use rustomium_css_parser::{ComponentValue, Token};

use crate::computed::ComputedValues;
pub use crate::easing::EasingFunction;
use crate::easing::parse_easing;
use crate::input::{Input, split_commas};
use crate::properties::{LonghandId, ShorthandId, SpecifiedValue};
use crate::scroll_timeline::{RangeBound, TimelineRef, TimelineValue};

/// `animation-duration: auto` in [`AnimationValues::durations`]: the
/// whole of a progress timeline, 0 s on the document's.
pub const AUTO_DURATION: f32 = -1.0;

/// One `transition-property` entry.
#[derive(Debug, Clone, PartialEq)]
pub enum TransitionProperty {
    /// `none`.
    None,
    /// `all`.
    All,
    /// A property by its name, and its longhand or those of a shorthand
    /// (none: an unrecognized name, kept for the list lengths).
    Named(Arc<str>, Arc<[LonghandId]>),
}

/// `animation-direction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub enum AnimationDirection {
    #[default]
    Normal,
    Reverse,
    Alternate,
    AlternateReverse,
}

/// `animation-fill-mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub enum AnimationFillMode {
    #[default]
    None,
    Forwards,
    Backwards,
    Both,
}

/// `animation-play-state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub enum AnimationPlayState {
    #[default]
    Running,
    Paused,
}

/// Computed animation longhands (lists, one entry per animation; the
/// lists of the other longhands repeat to the length of `names`).
#[derive(Debug, Clone, PartialEq)]
pub struct AnimationValues {
    /// `animation-name` (`None` is `none`).
    pub names: Arc<[Option<Arc<str>>]>,
    /// `animation-duration` in seconds (or [`AUTO_DURATION`]).
    pub durations: Arc<[f32]>,
    /// `animation-delay` in seconds.
    pub delays: Arc<[f32]>,
    /// `animation-iteration-count` (`infinite` is `f32::INFINITY`).
    pub iteration_counts: Arc<[f32]>,
    /// `animation-direction`.
    pub directions: Arc<[AnimationDirection]>,
    /// `animation-fill-mode`.
    pub fill_modes: Arc<[AnimationFillMode]>,
    /// `animation-play-state`.
    pub play_states: Arc<[AnimationPlayState]>,
    /// `animation-timing-function`.
    pub timing_functions: Arc<[EasingFunction]>,
    /// `animation-timeline`.
    pub timelines: Arc<[TimelineRef]>,
    /// `animation-range-start`.
    pub range_starts: Arc<[RangeBound]>,
    /// `animation-range-end`.
    pub range_ends: Arc<[RangeBound]>,
    /// `transition-property`.
    pub transition_properties: Arc<[TransitionProperty]>,
    /// `transition-duration` in seconds.
    pub transition_durations: Arc<[f32]>,
    /// `transition-delay` in seconds.
    pub transition_delays: Arc<[f32]>,
    /// `transition-timing-function`.
    pub transition_timing_functions: Arc<[EasingFunction]>,
    /// `transition-behavior` (`true` = `allow-discrete`).
    pub transition_behaviors: Arc<[bool]>,
}

impl Default for AnimationValues {
    fn default() -> Self {
        AnimationValues {
            names: Arc::from([None]),
            durations: Arc::from([AUTO_DURATION]),
            delays: Arc::from([0.0]),
            iteration_counts: Arc::from([1.0]),
            directions: Arc::from([AnimationDirection::Normal]),
            fill_modes: Arc::from([AnimationFillMode::None]),
            play_states: Arc::from([AnimationPlayState::Running]),
            timing_functions: Arc::from([EasingFunction::EASE]),
            timelines: Arc::from([TimelineRef::Auto]),
            range_starts: Arc::from([None]),
            range_ends: Arc::from([None]),
            transition_properties: Arc::from([TransitionProperty::All]),
            transition_durations: Arc::from([0.0]),
            transition_delays: Arc::from([0.0]),
            transition_timing_functions: Arc::from([EasingFunction::EASE]),
            transition_behaviors: Arc::from([false]),
        }
    }
}

/// The shared initial value of [`ComputedValues::animations`].
pub(crate) fn initial_animations() -> Arc<AnimationValues> {
    static INITIAL: std::sync::LazyLock<Arc<AnimationValues>> =
        std::sync::LazyLock::new(|| Arc::new(AnimationValues::default()));
    INITIAL.clone()
}

/// One animation of an element, with its list entries resolved.
#[derive(Debug, Clone, PartialEq)]
pub struct Animation {
    /// The `@keyframes` name.
    pub name: Arc<str>,
    /// Duration in seconds (or [`AUTO_DURATION`]).
    pub duration: f32,
    /// Delay in seconds.
    pub delay: f32,
    /// Iteration count.
    pub iteration_count: f32,
    /// Direction.
    pub direction: AnimationDirection,
    /// Fill mode.
    pub fill_mode: AnimationFillMode,
    /// Play state.
    pub play_state: AnimationPlayState,
    /// Timing function (applied per keyframe interval).
    pub timing_function: EasingFunction,
    /// The timeline.
    pub timeline: TimelineRef,
    /// The part of the timeline it is attached to: its start and end.
    pub range: (RangeBound, RangeBound),
}

impl Animation {
    /// The keyframe offset (0 or 1) the animation ends on, if its effect
    /// persists after it ends (`fill-mode: forwards | both` and a finite
    /// iteration count); `None` otherwise.
    ///
    /// <https://drafts.csswg.org/web-animations-1/#calculating-the-directed-progress>
    pub fn final_offset(&self) -> Option<f32> {
        if !matches!(
            self.fill_mode,
            AnimationFillMode::Forwards | AnimationFillMode::Both
        ) || !self.iteration_count.is_finite()
        {
            return None;
        }
        let count = self.iteration_count.max(0.0);
        // The iteration progress at the end of the active interval: whole
        // iteration counts end at progress 1 of the last iteration.
        let frac = count.fract();
        let (progress, last_iteration) = if count == 0.0 {
            (0.0, 0.0)
        } else if frac == 0.0 {
            (1.0, count - 1.0)
        } else {
            (frac, count.floor())
        };
        let forwards = match self.direction {
            AnimationDirection::Normal => true,
            AnimationDirection::Reverse => false,
            AnimationDirection::Alternate => last_iteration % 2.0 == 0.0,
            AnimationDirection::AlternateReverse => last_iteration % 2.0 != 0.0,
        };
        let p = if forwards { progress } else { 1.0 - progress };
        // Fractional end points snap to the nearest keyframe end (no
        // interpolation).
        Some(if p >= 0.5 { 1.0 } else { 0.0 })
    }
}

impl AnimationValues {
    /// The element's animations (entries with `animation-name: none` are
    /// skipped).
    pub fn animations(&self) -> Vec<Animation> {
        let pick = |i: usize, len: usize| if len == 0 { 0 } else { i % len };
        self.names
            .iter()
            .enumerate()
            .filter_map(|(i, n)| {
                let name = n.clone()?;
                Some(Animation {
                    name,
                    duration: self
                        .durations
                        .get(pick(i, self.durations.len()))
                        .copied()
                        .unwrap_or(0.0),
                    delay: self
                        .delays
                        .get(pick(i, self.delays.len()))
                        .copied()
                        .unwrap_or(0.0),
                    iteration_count: self
                        .iteration_counts
                        .get(pick(i, self.iteration_counts.len()))
                        .copied()
                        .unwrap_or(1.0),
                    direction: self
                        .directions
                        .get(pick(i, self.directions.len()))
                        .copied()
                        .unwrap_or_default(),
                    fill_mode: self
                        .fill_modes
                        .get(pick(i, self.fill_modes.len()))
                        .copied()
                        .unwrap_or_default(),
                    play_state: self
                        .play_states
                        .get(pick(i, self.play_states.len()))
                        .copied()
                        .unwrap_or_default(),
                    timing_function: self
                        .timing_functions
                        .get(pick(i, self.timing_functions.len()))
                        .cloned()
                        .unwrap_or(EasingFunction::EASE),
                    timeline: self
                        .timelines
                        .get(pick(i, self.timelines.len()))
                        .cloned()
                        .unwrap_or_default(),
                    range: (
                        self.range_starts
                            .get(pick(i, self.range_starts.len()))
                            .copied()
                            .flatten(),
                        self.range_ends
                            .get(pick(i, self.range_ends.len()))
                            .copied()
                            .flatten(),
                    ),
                })
            })
            .collect()
    }

    /// Whether any animation is named.
    pub fn has_names(&self) -> bool {
        self.names.iter().any(Option::is_some)
    }

    /// Whether any transition could run (a positive combined duration).
    pub fn has_transitions(&self) -> bool {
        let n = self.transition_properties.len();
        (0..n).any(|i| {
            !matches!(self.transition_properties[i], TransitionProperty::None)
                && self.transition_duration(i).max(0.0) + self.transition_delay(i) > 0.0
        })
    }

    fn transition_duration(&self, i: usize) -> f32 {
        let l = self.transition_durations.len().max(1);
        self.transition_durations.get(i % l).copied().unwrap_or(0.0)
    }

    fn transition_delay(&self, i: usize) -> f32 {
        let l = self.transition_delays.len().max(1);
        self.transition_delays.get(i % l).copied().unwrap_or(0.0)
    }

    /// The transition parameters for `id` (the last matching entry of
    /// `transition-property` wins): (duration s, delay s, easing,
    /// allow-discrete).
    pub fn transition_for(&self, id: LonghandId) -> Option<(f32, f32, EasingFunction, bool)> {
        let mut found = None;
        for (i, p) in self.transition_properties.iter().enumerate() {
            let hit = match p {
                TransitionProperty::All => true,
                TransitionProperty::Named(_, l) => l.contains(&id),
                _ => false,
            };
            if hit {
                found = Some(i);
            }
        }
        let i = found?;
        let tl = self.transition_timing_functions.len().max(1);
        let bl = self.transition_behaviors.len().max(1);
        Some((
            self.transition_duration(i).max(0.0),
            self.transition_delay(i),
            self.transition_timing_functions
                .get(i % tl)
                .cloned()
                .unwrap_or(EasingFunction::EASE),
            self.transition_behaviors
                .get(i % bl)
                .copied()
                .unwrap_or(false),
        ))
    }

    /// Whether `transition-property` names every property (`all`).
    pub fn transitions_all(&self) -> bool {
        self.transition_properties
            .iter()
            .any(|p| matches!(p, TransitionProperty::All))
    }

    /// The longhands named explicitly by `transition-property`.
    pub fn transition_longhands(&self) -> Vec<LonghandId> {
        let mut out = Vec::new();
        for p in self.transition_properties.iter() {
            if let TransitionProperty::Named(_, l) = p {
                out.extend(l.iter().copied());
            }
        }
        out
    }
}

/// A specified animation/transition longhand value.
#[derive(Debug, Clone, PartialEq)]
pub enum AnimValue {
    /// `animation-name`.
    Names(Vec<Option<Arc<str>>>),
    /// `animation-duration` / `animation-delay` (seconds).
    Times(Vec<f32>),
    /// `animation-iteration-count`.
    Iterations(Vec<f32>),
    /// `animation-direction`.
    Directions(Vec<AnimationDirection>),
    /// `animation-fill-mode`.
    FillModes(Vec<AnimationFillMode>),
    /// `animation-play-state`.
    PlayStates(Vec<AnimationPlayState>),
    /// `animation-timing-function` / `transition-timing-function`.
    Easings(Vec<EasingFunction>),
    /// `transition-property`.
    TransitionProperties(Vec<TransitionProperty>),
    /// `transition-behavior` (`true` = `allow-discrete`).
    Behaviors(Vec<bool>),
    /// A validated value without computed effect (`animation-composition`).
    Ignored,
}

/// Whether `id` is handled by this module.
pub(crate) fn is_animation_longhand(id: LonghandId) -> bool {
    use LonghandId as L;
    matches!(
        id,
        L::AnimationName
            | L::AnimationDuration
            | L::AnimationDelay
            | L::AnimationIterationCount
            | L::AnimationDirection
            | L::AnimationFillMode
            | L::AnimationPlayState
            | L::AnimationTimingFunction
            | L::AnimationComposition
            | L::TransitionProperty
            | L::TransitionDuration
            | L::TransitionDelay
            | L::TransitionTimingFunction
            | L::TransitionBehavior
    )
}

/// The longhands of the `animation` shorthand.
pub(crate) const ANIMATION_LONGHANDS: &[LonghandId] = &[
    LonghandId::AnimationName,
    LonghandId::AnimationDuration,
    LonghandId::AnimationTimingFunction,
    LonghandId::AnimationDelay,
    LonghandId::AnimationIterationCount,
    LonghandId::AnimationDirection,
    LonghandId::AnimationFillMode,
    LonghandId::AnimationPlayState,
    LonghandId::AnimationTimeline,
    LonghandId::AnimationRangeStart,
    LonghandId::AnimationRangeEnd,
];

/// The longhands of the `transition` shorthand.
pub(crate) const TRANSITION_LONGHANDS: &[LonghandId] = &[
    LonghandId::TransitionProperty,
    LonghandId::TransitionDuration,
    LonghandId::TransitionTimingFunction,
    LonghandId::TransitionDelay,
    LonghandId::TransitionBehavior,
];

/// `<time>` in seconds.
fn parse_time(input: &mut Input<'_>) -> Option<f32> {
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Dimension(n, unit), _) => {
            let v = n.f32();
            match unit.to_ascii_lowercase().as_str() {
                "s" => Some(v),
                "ms" => Some(v / 1000.0),
                _ => None,
            }
        }
        // Unitless zero is not a valid <time>, but browsers accept `0` in
        // the shorthand only as an iteration count; keep it strict.
        _ => None,
    })
}

fn keyword<T: Copy>(input: &mut Input<'_>, table: &[(&str, T)]) -> Option<T> {
    input.try_parse(|i| {
        let id = i.ident()?;
        table
            .iter()
            .find(|(n, _)| id.eq_ignore_ascii_case(n))
            .map(|(_, v)| *v)
    })
}

const DIRECTIONS: &[(&str, AnimationDirection)] = &[
    ("normal", AnimationDirection::Normal),
    ("reverse", AnimationDirection::Reverse),
    ("alternate", AnimationDirection::Alternate),
    ("alternate-reverse", AnimationDirection::AlternateReverse),
];
const FILL_MODES: &[(&str, AnimationFillMode)] = &[
    ("none", AnimationFillMode::None),
    ("forwards", AnimationFillMode::Forwards),
    ("backwards", AnimationFillMode::Backwards),
    ("both", AnimationFillMode::Both),
];
const PLAY_STATES: &[(&str, AnimationPlayState)] = &[
    ("running", AnimationPlayState::Running),
    ("paused", AnimationPlayState::Paused),
];

/// `<single-animation-iteration-count>`.
fn parse_iteration(input: &mut Input<'_>) -> Option<f32> {
    if input.expect_ident("infinite") {
        return Some(f32::INFINITY);
    }
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Number(n), _) if n.value >= 0.0 => Some(n.f32()),
        _ => None,
    })
}

/// `<keyframes-name>`: a custom ident (not a CSS-wide keyword or `none`)
/// or a string.
fn parse_name(input: &mut Input<'_>) -> Option<Option<Arc<str>>> {
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Ident(id), _) => {
            let lower = id.to_ascii_lowercase();
            match lower.as_str() {
                "none" => Some(None),
                "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "default" => None,
                _ => Some(Some(Arc::from(&**id))),
            }
        }
        ComponentValue::Token(Token::String(s), _) => Some(Some(Arc::from(&**s))),
        _ => None,
    })
}

/// Parses a comma-separated list with `item` for every entry.
fn list<T>(
    value: &[ComponentValue],
    mut item: impl FnMut(&mut Input<'_>) -> Option<T>,
) -> Option<Vec<T>> {
    let mut out = Vec::new();
    for part in split_commas(value) {
        let mut input = Input::new(part);
        let v = item(&mut input)?;
        if !input.is_exhausted() {
            return None;
        }
        out.push(v);
    }
    (!out.is_empty()).then_some(out)
}

/// `transition-property` entry: `none`, `all` or a property name.
fn parse_transition_property(input: &mut Input<'_>) -> Option<TransitionProperty> {
    let id = input.ident()?.to_ascii_lowercase();
    if matches!(
        id.as_str(),
        "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "default"
    ) {
        return None;
    }
    Some(transition_property_named(&id))
}

/// The `transition-property` entry for a (lowercase) name.
pub fn transition_property_named(id: &str) -> TransitionProperty {
    match id {
        "none" => TransitionProperty::None,
        "all" => TransitionProperty::All,
        _ => {
            if let Some(l) = LonghandId::from_name(id) {
                TransitionProperty::Named(l.name().into(), Arc::from([l]))
            } else if let Some(s) = ShorthandId::from_name(id) {
                TransitionProperty::Named(s.name().into(), s.longhands().into())
            } else {
                TransitionProperty::Named(id.into(), Arc::from([]))
            }
        }
    }
}

/// Parses an animation/transition longhand value.
pub(crate) fn parse_longhand(id: LonghandId, value: &[ComponentValue]) -> Option<AnimValue> {
    use LonghandId as L;
    Some(match id {
        L::AnimationName => AnimValue::Names(list(value, parse_name)?),
        L::AnimationDuration => AnimValue::Times(list(value, |i| {
            if i.expect_ident("auto") {
                Some(AUTO_DURATION)
            } else {
                parse_time(i).filter(|t| *t >= 0.0)
            }
        })?),
        L::TransitionDuration => {
            AnimValue::Times(list(value, |i| parse_time(i).filter(|t| *t >= 0.0))?)
        }
        L::AnimationDelay => AnimValue::Times(list(value, parse_time)?),
        L::TransitionDelay => AnimValue::Times(list(value, parse_time)?),
        L::AnimationIterationCount => AnimValue::Iterations(list(value, parse_iteration)?),
        L::AnimationDirection => AnimValue::Directions(list(value, |i| keyword(i, DIRECTIONS))?),
        L::AnimationFillMode => AnimValue::FillModes(list(value, |i| keyword(i, FILL_MODES))?),
        L::AnimationPlayState => AnimValue::PlayStates(list(value, |i| keyword(i, PLAY_STATES))?),
        L::AnimationTimingFunction | L::TransitionTimingFunction => {
            AnimValue::Easings(list(value, parse_easing)?)
        }
        L::AnimationComposition => {
            list(value, |i| {
                keyword(i, &[("replace", ()), ("add", ()), ("accumulate", ())])
            })?;
            AnimValue::Ignored
        }
        L::TransitionProperty => {
            let l = list(value, parse_transition_property)?;
            // `none` is only valid on its own.
            if l.len() > 1 && l.iter().any(|p| matches!(p, TransitionProperty::None)) {
                return None;
            }
            AnimValue::TransitionProperties(l)
        }
        L::TransitionBehavior => AnimValue::Behaviors(list(value, |i| {
            keyword(i, &[("normal", false), ("allow-discrete", true)])
        })?),
        _ => return None,
    })
}

/// Parses the `animation` shorthand.
///
/// <https://drafts.csswg.org/css-animations-1/#animation>
pub(crate) fn parse_animation_shorthand(
    value: &[ComponentValue],
) -> Option<Vec<(LonghandId, SpecifiedValue)>> {
    let mut names = Vec::new();
    let mut durations = Vec::new();
    let mut delays = Vec::new();
    let mut counts = Vec::new();
    let mut dirs = Vec::new();
    let mut fills = Vec::new();
    let mut plays = Vec::new();
    let mut easings = Vec::new();
    for part in split_commas(value) {
        let mut input = Input::new(part);
        let (mut name, mut dur, mut delay, mut count, mut dir, mut fill, mut play, mut easing) =
            (None, None, None, None, None, None, None, None);
        while !input.is_exhausted() {
            if dur.is_none() && input.expect_ident("auto") {
                dur = Some(AUTO_DURATION);
                continue;
            }
            if let Some(t) = parse_time(&mut input) {
                if dur.is_none() {
                    if t < 0.0 {
                        return None;
                    }
                    dur = Some(t);
                } else if delay.is_none() {
                    delay = Some(t);
                } else {
                    return None;
                }
                continue;
            }
            if easing.is_none()
                && let Some(e) = parse_easing(&mut input)
            {
                easing = Some(e);
                continue;
            }
            if count.is_none()
                && let Some(c) = parse_iteration(&mut input)
            {
                count = Some(c);
                continue;
            }
            if dir.is_none()
                && let Some(d) = keyword(&mut input, DIRECTIONS)
            {
                dir = Some(d);
                continue;
            }
            if fill.is_none()
                && let Some(f) = keyword(&mut input, FILL_MODES)
            {
                fill = Some(f);
                continue;
            }
            if play.is_none()
                && let Some(p) = keyword(&mut input, PLAY_STATES)
            {
                play = Some(p);
                continue;
            }
            if name.is_none()
                && let Some(n) = parse_name(&mut input)
            {
                name = Some(n);
                continue;
            }
            return None;
        }
        names.push(name.unwrap_or(None));
        durations.push(dur.unwrap_or(AUTO_DURATION));
        delays.push(delay.unwrap_or(0.0));
        counts.push(count.unwrap_or(1.0));
        dirs.push(dir.unwrap_or_default());
        fills.push(fill.unwrap_or_default());
        plays.push(play.unwrap_or_default());
        easings.push(easing.unwrap_or(EasingFunction::EASE));
    }
    if names.is_empty() {
        return None;
    }
    use LonghandId as L;
    let v = |a: AnimValue| SpecifiedValue::Animation(Box::new(a));
    Some(vec![
        (L::AnimationName, v(AnimValue::Names(names))),
        (L::AnimationDuration, v(AnimValue::Times(durations))),
        (L::AnimationTimingFunction, v(AnimValue::Easings(easings))),
        (L::AnimationDelay, v(AnimValue::Times(delays))),
        (L::AnimationIterationCount, v(AnimValue::Iterations(counts))),
        (L::AnimationDirection, v(AnimValue::Directions(dirs))),
        (L::AnimationFillMode, v(AnimValue::FillModes(fills))),
        (L::AnimationPlayState, v(AnimValue::PlayStates(plays))),
        // (Reset only.)
        (
            L::AnimationTimeline,
            crate::scroll_timeline::value(TimelineValue::Timelines(vec![TimelineRef::Auto])),
        ),
        (
            L::AnimationRangeStart,
            crate::scroll_timeline::value(TimelineValue::Range(vec![None])),
        ),
        (
            L::AnimationRangeEnd,
            crate::scroll_timeline::value(TimelineValue::Range(vec![None])),
        ),
    ])
}

/// Parses the `transition` shorthand.
///
/// <https://drafts.csswg.org/css-transitions-1/#transition-shorthand-property>
pub(crate) fn parse_transition_shorthand(
    value: &[ComponentValue],
) -> Option<Vec<(LonghandId, SpecifiedValue)>> {
    let parts = split_commas(value);
    let count = parts.len();
    let (mut props, mut durs, mut delays, mut easings, mut behaviors) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for part in parts {
        let mut input = Input::new(part);
        let (mut prop, mut times, mut easing, mut behavior) = (None, Vec::new(), None, None);
        while !input.is_exhausted() {
            if let Some(t) = parse_time(&mut input) {
                if times.len() >= 2 || (times.is_empty() && t < 0.0) {
                    return None;
                }
                times.push(t);
                continue;
            }
            if easing.is_none()
                && let Some(e) = parse_easing(&mut input)
            {
                easing = Some(e);
                continue;
            }
            if behavior.is_none()
                && let Some(b) = keyword(&mut input, &[("normal", false), ("allow-discrete", true)])
            {
                behavior = Some(b);
                continue;
            }
            if prop.is_none()
                && let Some(p) = input.try_parse(|i| {
                    let id = i.ident()?.to_ascii_lowercase();
                    // `none` is only valid as the sole transition.
                    if id == "none" && count != 1 {
                        return None;
                    }
                    if matches!(
                        id.as_str(),
                        "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "default"
                    ) {
                        return None;
                    }
                    Some(transition_property_named(&id))
                })
            {
                prop = Some(p);
                continue;
            }
            return None;
        }
        props.push(prop.unwrap_or(TransitionProperty::All));
        durs.push(times.first().copied().unwrap_or(0.0));
        delays.push(times.get(1).copied().unwrap_or(0.0));
        easings.push(easing.unwrap_or(EasingFunction::EASE));
        behaviors.push(behavior.unwrap_or(false));
    }
    use LonghandId as L;
    let v = |a: AnimValue| SpecifiedValue::Animation(Box::new(a));
    Some(vec![
        (
            L::TransitionProperty,
            v(AnimValue::TransitionProperties(props)),
        ),
        (L::TransitionDuration, v(AnimValue::Times(durs))),
        (L::TransitionTimingFunction, v(AnimValue::Easings(easings))),
        (L::TransitionDelay, v(AnimValue::Times(delays))),
        (L::TransitionBehavior, v(AnimValue::Behaviors(behaviors))),
    ])
}

/// Applies a specified value to the computed values.
pub(crate) fn apply(id: LonghandId, v: &AnimValue, cv: &mut ComputedValues) {
    use LonghandId as L;
    let a = Arc::make_mut(&mut cv.animations);
    match (id, v) {
        (L::AnimationName, AnimValue::Names(n)) => a.names = n.clone().into(),
        (L::AnimationDuration, AnimValue::Times(t)) => a.durations = t.clone().into(),
        (L::AnimationDelay, AnimValue::Times(t)) => a.delays = t.clone().into(),
        (L::AnimationIterationCount, AnimValue::Iterations(c)) => {
            a.iteration_counts = c.clone().into();
        }
        (L::AnimationDirection, AnimValue::Directions(d)) => a.directions = d.clone().into(),
        (L::AnimationFillMode, AnimValue::FillModes(f)) => a.fill_modes = f.clone().into(),
        (L::AnimationPlayState, AnimValue::PlayStates(p)) => a.play_states = p.clone().into(),
        (L::AnimationTimingFunction, AnimValue::Easings(e)) => {
            a.timing_functions = e.clone().into();
        }
        (L::TransitionProperty, AnimValue::TransitionProperties(p)) => {
            a.transition_properties = p.clone().into();
        }
        (L::TransitionDuration, AnimValue::Times(t)) => a.transition_durations = t.clone().into(),
        (L::TransitionDelay, AnimValue::Times(t)) => a.transition_delays = t.clone().into(),
        (L::TransitionTimingFunction, AnimValue::Easings(e)) => {
            a.transition_timing_functions = e.clone().into();
        }
        (L::TransitionBehavior, AnimValue::Behaviors(b)) => {
            a.transition_behaviors = b.clone().into();
        }
        _ => {}
    }
}

/// Copies a longhand's computed value (for `inherit` / `initial`).
pub(crate) fn copy_field(id: LonghandId, src: &ComputedValues, dst: &mut ComputedValues) -> bool {
    use LonghandId as L;
    if !is_animation_longhand(id) {
        return false;
    }
    if Arc::ptr_eq(&src.animations, &dst.animations) {
        return true;
    }
    let s = &*src.animations;
    let d = Arc::make_mut(&mut dst.animations);
    match id {
        L::AnimationName => d.names = s.names.clone(),
        L::AnimationDuration => d.durations = s.durations.clone(),
        L::AnimationDelay => d.delays = s.delays.clone(),
        L::AnimationIterationCount => d.iteration_counts = s.iteration_counts.clone(),
        L::AnimationDirection => d.directions = s.directions.clone(),
        L::AnimationFillMode => d.fill_modes = s.fill_modes.clone(),
        L::AnimationPlayState => d.play_states = s.play_states.clone(),
        L::AnimationTimingFunction => d.timing_functions = s.timing_functions.clone(),
        L::TransitionProperty => d.transition_properties = s.transition_properties.clone(),
        L::TransitionDuration => d.transition_durations = s.transition_durations.clone(),
        L::TransitionDelay => d.transition_delays = s.transition_delays.clone(),
        L::TransitionTimingFunction => {
            d.transition_timing_functions = s.transition_timing_functions.clone();
        }
        L::TransitionBehavior => d.transition_behaviors = s.transition_behaviors.clone(),
        _ => {}
    }
    true
}
