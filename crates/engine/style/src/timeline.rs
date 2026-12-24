//! The document timeline: CSS Animations, CSS Transitions and script
//! (`element.animate()`) animations, sampled at the timeline's current
//! time.
//!
//! - <https://drafts.csswg.org/web-animations-1/>
//! - <https://drafts.csswg.org/css-animations-1/>
//! - <https://drafts.csswg.org/css-transitions-1/>
//!
//! The embedder owns a [`Timeline`], advances its clock once per frame
//! ([`Timeline::set_time`] + [`Timeline::update`]) and hands it to style
//! resolution ([`crate::ResolveOptions::timeline`]). During a resolve,
//! every element's *base* style (the cascade without animations) is given
//! to the timeline, which starts, updates and cancels the element's CSS
//! animations from its `animation-*` values, starts transitions when a
//! transitionable property changed since the previous resolve, and
//! returns the animated style (transitions, then CSS animations, then
//! script animations, each overriding the previous).
//!
//! Between resolves the embedder can re-sample the animated elements
//! alone ([`Timeline::sample`]): [`Timeline::update`] reports whether that
//! is enough (only non-inherited, paint-only properties change and no
//! effect started or ended), whether a restyle without relayout is enough
//! (inherited paint-only properties such as `color`), or whether the next
//! frame needs a full restyle and relayout. When nothing is running, the
//! timeline asks for no frames.
//!
//! Animations attached to a scroll or view progress timeline
//! ([`crate::scroll_timeline`]) do not follow the clock: the embedder finds
//! where their timelines stand ([`Timeline::attached`],
//! [`Timeline::set_progress`]). Their times are percentages of their
//! attachment range.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rustomium_dom::NodeId;

use crate::animation::{
    AUTO_DURATION, AnimationDirection, AnimationFillMode, AnimationPlayState, EasingFunction,
};
use crate::computed::{ComputedValues, Display};
use crate::interpolate;
use crate::properties::{DeclarationBlock, LonghandId, PropertyDeclaration};
use crate::scroll_timeline::{Axis, Inset, Progress, RangeBound, RangeName, Span, TimelineRef};
use crate::selectors::PseudoElement;
use crate::stylesheet::KeyframesRule;

/// An animated element or pseudo-element.
pub type AnimKey = (NodeId, Option<PseudoElement>);

/// The phase of an animation effect (Web Animations 1 §4.6.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Not yet sampled (or no longer associated).
    Idle,
    /// Before the active interval (in the start delay).
    Before,
    /// In the active interval.
    Active,
    /// After the active interval.
    After,
}

/// Timing of an animation effect (Web Animations 1 §4.6), in ms.
#[derive(Debug, Clone, PartialEq)]
pub struct Timing {
    /// Start delay.
    pub delay: f64,
    /// End delay.
    pub end_delay: f64,
    /// Iteration duration.
    pub duration: f64,
    /// Iteration count (may be infinite).
    pub iterations: f64,
    /// Iteration start.
    pub iteration_start: f64,
    /// Playback direction.
    pub direction: AnimationDirection,
    /// Fill mode.
    pub fill: AnimationFillMode,
    /// The effect's easing (CSS animations use `linear` here and ease each
    /// keyframe interval instead).
    pub easing: EasingFunction,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            delay: 0.0,
            end_delay: 0.0,
            duration: 0.0,
            iterations: 1.0,
            iteration_start: 0.0,
            direction: AnimationDirection::Normal,
            fill: AnimationFillMode::None,
            easing: EasingFunction::Linear,
        }
    }
}

/// The result of sampling a [`Timing`] at a local time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    /// The phase.
    pub phase: Phase,
    /// The transformed (eased, directed) iteration progress, if the effect
    /// is in effect.
    pub progress: Option<f64>,
    /// The current iteration (0-based; may be infinite).
    pub iteration: f64,
    /// Whether the effect is in its before phase (for step easing).
    pub before_flag: bool,
}

impl Timing {
    /// The active duration (Web Animations 1 §4.6.4).
    pub fn active_duration(&self) -> f64 {
        if self.duration <= 0.0 || self.iterations <= 0.0 {
            0.0
        } else {
            self.duration * self.iterations
        }
    }

    /// The end time.
    pub fn end_time(&self) -> f64 {
        (self.delay + self.active_duration() + self.end_delay).max(0.0)
    }

    /// Samples the effect at `local` ms (`rate_negative`: played backwards).
    ///
    /// <https://drafts.csswg.org/web-animations-1/#calculating-the-transformed-progress>
    pub fn sample(&self, local: f64, rate_negative: bool) -> Sample {
        self.sample_at(local, rate_negative, false)
    }

    /// [`Timing::sample`]; with the timeline `at_boundary` (an end of a
    /// progress timeline) the ends of the active interval belong to it.
    fn sample_at(&self, local: f64, rate_negative: bool, at_boundary: bool) -> Sample {
        let ad = self.active_duration();
        let end = self.end_time();
        let before_boundary = self.delay.min(end).max(0.0);
        let after_boundary = (self.delay + ad).min(end).max(0.0);
        let open = !at_boundary;
        let phase = if local < before_boundary
            || (open && rate_negative && local == before_boundary)
        {
            Phase::Before
        } else if local > after_boundary || (open && !rate_negative && local == after_boundary) {
            Phase::After
        } else {
            Phase::Active
        };
        let fill_back = matches!(
            self.fill,
            AnimationFillMode::Backwards | AnimationFillMode::Both
        );
        let fill_fwd = matches!(
            self.fill,
            AnimationFillMode::Forwards | AnimationFillMode::Both
        );
        let active_time = match phase {
            Phase::Before if fill_back => Some((local - self.delay).max(0.0)),
            Phase::Active => Some(local - self.delay),
            Phase::After if fill_fwd => Some((local - self.delay).min(ad).max(0.0)),
            _ => None,
        };
        let before_flag = phase == Phase::Before;
        let Some(active_time) = active_time else {
            return Sample {
                phase,
                progress: None,
                iteration: 0.0,
                before_flag,
            };
        };
        let overall = if self.duration <= 0.0 {
            if phase == Phase::Before {
                self.iteration_start
            } else {
                self.iteration_start + self.iterations.max(0.0)
            }
        } else {
            self.iteration_start + active_time / self.duration
        };
        let mut simple = if overall.is_infinite() {
            self.iteration_start % 1.0
        } else {
            overall % 1.0
        };
        if simple == 0.0
            && matches!(phase, Phase::Active | Phase::After)
            && (active_time - ad).abs() < 1e-9
            && self.iterations != 0.0
            && overall != 0.0
        {
            simple = 1.0;
        }
        let iteration = if phase == Phase::After && self.iterations.is_infinite() {
            f64::INFINITY
        } else if simple == 1.0 {
            overall.floor() - 1.0
        } else {
            overall.floor()
        };
        let forwards = match self.direction {
            AnimationDirection::Normal => true,
            AnimationDirection::Reverse => false,
            AnimationDirection::Alternate => {
                iteration.is_infinite() || (iteration as i64).rem_euclid(2) == 0
            }
            AnimationDirection::AlternateReverse => {
                !(iteration.is_infinite() || (iteration as i64).rem_euclid(2) == 0)
            }
        };
        let directed = if forwards { simple } else { 1.0 - simple };
        Sample {
            phase,
            progress: Some(self.easing.evaluate(directed, before_flag)),
            iteration,
            before_flag,
        }
    }
}

impl Timing {
    /// The timing on a progress timeline, whose whole is 100: the active
    /// interval with its delays fills the attachment range (`auto`: the
    /// iterations alone do).
    ///
    /// <https://drafts.csswg.org/web-animations-2/#normalize-specified-timing>
    fn along(mut self, auto: bool) -> Timing {
        if auto {
            self.delay = 0.0;
            self.end_delay = 0.0;
            self.duration = if self.iterations.is_finite() && self.iterations > 0.0 {
                100.0 / self.iterations
            } else {
                0.0
            };
            return self;
        }
        let end = self.delay + self.active_duration() + self.end_delay;
        let scale = if end > 0.0 && end.is_finite() {
            100.0 / end
        } else {
            0.0
        };
        self.delay *= scale;
        self.end_delay *= scale;
        self.duration *= scale;
        self
    }
}

/// How an animation is attached to a progress timeline.
#[derive(Debug, Clone, Default)]
struct Follow {
    range: (RangeBound, RangeBound),
    /// Where the timeline stands (`None`: it is inactive, or there is
    /// none).
    progress: Option<Progress>,
    /// The embedder was asked for it.
    known: bool,
    /// The iteration progress at the last update.
    shown: Option<f64>,
}

impl Follow {
    fn new(range: (RangeBound, RangeBound)) -> Self {
        Follow {
            range,
            ..Follow::default()
        }
    }

    fn span(&self) -> Option<Span> {
        self.progress
            .map(|p| p.attachment(&self.range.0, &self.range.1))
    }

    /// The time along the attachment range (0 to 100 inside it).
    fn local(&self) -> Option<f64> {
        let (start, end) = self.span()?;
        let at = self.progress?.offset;
        Some(if start == end {
            if at < start { -1.0 } else { 101.0 }
        } else {
            (at - start) / (end - start) * 100.0
        })
    }

    fn at_boundary(&self) -> bool {
        self.progress.is_some_and(|p| p.at_boundary())
    }
}

/// An effect that does not apply.
const IDLE: Sample = Sample {
    phase: Phase::Idle,
    progress: None,
    iteration: 0.0,
    before_flag: false,
};

/// One keyframe, computed in the element's context.
#[derive(Debug, Clone)]
struct Keyframe {
    offset: f64,
    style: Arc<ComputedValues>,
    /// The (physical) properties this keyframe specifies.
    props: Vec<LonghandId>,
    easing: EasingFunction,
}

/// Keyframes computed for one base style.
#[derive(Debug, Clone, Default)]
struct KeyframeSet {
    base: Option<Arc<ComputedValues>>,
    frames: Vec<Keyframe>,
    /// Every property animated by some keyframe.
    props: Vec<LonghandId>,
    /// The keyframes in named ranges, and the others: `frames` has both,
    /// for where the timeline stands.
    placed: Vec<((RangeName, f64), Keyframe)>,
    fixed: Vec<Keyframe>,
}

impl KeyframeSet {
    /// Puts the keyframes in named ranges where they are along the
    /// attachment range (nowhere without a view timeline).
    fn place(&mut self, follow: Option<&Follow>) {
        if self.placed.is_empty() {
            return;
        }
        let Some(base) = self.base.clone() else {
            return;
        };
        let at = follow.and_then(|f| {
            let p = f.progress.filter(|p| p.view.is_some())?;
            let (start, end) = f.span().filter(|(a, b)| a != b)?;
            Some((p, start, end))
        });
        let mut frames = self.fixed.clone();
        if let Some((p, start, end)) = at {
            frames.extend(self.placed.iter().map(|((name, part), k)| {
                let (a, b) = p.named(*name);
                Keyframe {
                    offset: (a + part * (b - a) - start) / (end - start),
                    ..k.clone()
                }
            }));
        }
        frames.sort_by(|a, b| a.offset.total_cmp(&b.offset));
        // Properties without a keyframe at or before 0 %, or at or after
        // 100 %, have the element's value there.
        let easing = frames
            .first()
            .map_or(EasingFunction::Linear, |k| k.easing.clone());
        let missing = |done: &dyn Fn(&Keyframe) -> bool| -> Vec<LonghandId> {
            let has = |p: &LonghandId| frames.iter().any(|k| done(k) && k.props.contains(p));
            self.props.iter().copied().filter(|p| !has(p)).collect()
        };
        let (first, last) = (missing(&|k| k.offset <= 0.0), missing(&|k| k.offset >= 1.0));
        for (offset, props) in [(0.0, first), (1.0, last)] {
            if !props.is_empty() {
                frames.push(Keyframe {
                    offset,
                    style: base.clone(),
                    props,
                    easing: easing.clone(),
                });
            }
        }
        frames.sort_by(|a, b| a.offset.total_cmp(&b.offset));
        self.frames = frames;
    }
}

#[derive(Debug, Clone)]
struct CssAnimation {
    name: Arc<str>,
    rule: Arc<KeyframesRule>,
    /// Timeline time the animation started at.
    start: f64,
    /// Local time held while paused.
    paused_local: Option<f64>,
    timing: Timing,
    easing: EasingFunction,
    keyframes: KeyframeSet,
    last_phase: Phase,
    last_iteration: f64,
    timeline: TimelineRef,
    /// On a progress timeline (or on none), not the document's.
    follow: Option<Follow>,
    /// The timing as specified, and whether its duration is `auto`.
    specified: (Timing, bool),
    /// The identity scripts know it by.
    uid: u64,
    /// A script plays it.
    control: Option<Control>,
    /// `animation-play-state: paused`.
    paused: bool,
}

impl CssAnimation {
    /// The local time (0 for an animation whose timeline is inactive).
    fn local(&self, now: f64) -> f64 {
        if let Some(c) = &self.control {
            return c.local(self.follow.as_ref(), now).unwrap_or(0.0);
        }
        self.paused_local.unwrap_or_else(|| match &self.follow {
            Some(f) => f.local().unwrap_or(0.0),
            None => now - self.start,
        })
    }

    /// Whether its time stands still.
    fn held(&self) -> bool {
        match &self.control {
            Some(c) => c.held(),
            None => self.paused_local.is_some(),
        }
    }

    fn sample(&self, now: f64) -> Sample {
        if let Some(c) = &self.control {
            let boundary = self.follow.as_ref().is_some_and(Follow::at_boundary);
            return match c.local(self.follow.as_ref(), now) {
                Some(l) => self.timing.sample_at(l, c.rate < 0.0, boundary),
                None => IDLE,
            };
        }
        match &self.follow {
            Some(f) if f.progress.is_none() => IDLE,
            Some(f) => self
                .timing
                .sample_at(self.local(now), false, f.at_boundary()),
            None => self.timing.sample(self.local(now), false),
        }
    }
}

#[derive(Debug, Clone)]
struct Transition {
    prop: LonghandId,
    from: Arc<ComputedValues>,
    to: Arc<ComputedValues>,
    start: f64,
    timing: Timing,
    reversing_adjusted_start: Arc<ComputedValues>,
    reversing_factor: f64,
    last_phase: Phase,
    /// The identity scripts know it by.
    uid: u64,
    /// A script plays it.
    control: Option<Control>,
}

impl Transition {
    fn local(&self, now: f64) -> f64 {
        match &self.control {
            Some(c) => c.local(None, now).unwrap_or(0.0),
            None => now - self.start,
        }
    }

    fn sample(&self, now: f64) -> Sample {
        match &self.control {
            Some(c) => match c.local(None, now) {
                Some(l) => self.timing.sample(l, c.rate < 0.0),
                None => IDLE,
            },
            None => self.timing.sample(now - self.start, false),
        }
    }
}

/// How a script plays a CSS animation or transition, once it did more
/// than look at it (`Animation.pause()`, `currentTime = …`).
#[derive(Debug, Clone, PartialEq)]
pub struct Control {
    /// Timeline time of the start.
    pub start: Option<f64>,
    /// The time held; without a start either, it is idle (or, on a
    /// progress timeline, begins where its range does).
    pub hold: Option<f64>,
    /// Playback rate.
    pub rate: f64,
    /// Cancelled, or replaced by a script animation.
    pub idle: bool,
    /// As [`ScriptAnimation::seen`].
    pub seen: f64,
}

impl Control {
    fn held(&self) -> bool {
        self.idle || self.hold.is_some() || self.rate == 0.0
    }

    fn local(&self, follow: Option<&Follow>, now: f64) -> Option<f64> {
        if self.idle {
            return None;
        }
        played_time(self.start, self.hold, self.rate, follow, now.max(self.seen))
    }
}

/// The current time of an animation a script plays, in the units of its
/// timing: ms, or hundredths of the attachment range on a progress timeline
/// (whose own times are hundredths of the timeline).
fn played_time(
    start: Option<f64>,
    hold: Option<f64>,
    rate: f64,
    follow: Option<&Follow>,
    now: f64,
) -> Option<f64> {
    let Some(f) = follow else {
        return hold.or_else(|| Some((now - start?) * rate));
    };
    if hold.is_none() && start.is_none() {
        let t = f.local()?;
        return Some(if rate < 0.0 { 100.0 - t } else { t });
    }
    let p = f.progress?;
    let (span, range) = (f.span()?, p.range);
    let scale = if span.0 == span.1 {
        1.0
    } else {
        (range.1 - range.0) / (span.1 - span.0)
    };
    let time = match (hold, start) {
        (Some(h), _) => h,
        (None, start) => (p.fraction()? * 100.0 - start?) * rate,
    };
    Some(time * scale)
}

/// The identities of CSS animations and transitions, apart from those
/// scripts give theirs.
fn next_uid() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1 << 40);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A CSS animation or transition, for scripts.
#[derive(Debug, Clone)]
pub struct CssPlaying {
    /// Its identity.
    pub uid: u64,
    /// Its element.
    pub target: AnimKey,
    /// `transition-property`'s longhand, for a transition.
    pub transition: Option<LonghandId>,
    /// The name of an animation.
    pub name: Arc<str>,
    /// Timeline time of the start (`None`: held, or along a progress
    /// timeline).
    pub start: Option<f64>,
    /// The time held.
    pub hold: Option<f64>,
    /// `animation-play-state: paused`.
    pub paused: bool,
    /// The specified timing.
    pub timing: Timing,
    /// `animation-duration: auto`.
    pub auto_duration: bool,
    /// `animation-timeline`.
    pub timeline: TimelineRef,
    /// `animation-range`.
    pub range: (RangeBound, RangeBound),
}

/// A computed keyframe, for scripts.
#[derive(Debug, Clone)]
pub struct CssKeyframe {
    /// The offset.
    pub offset: f64,
    /// In a named range instead.
    pub place: Option<(RangeName, f64)>,
    /// The easing to the next.
    pub easing: EasingFunction,
    /// Its style, of which only `props` count.
    pub style: Arc<ComputedValues>,
    /// The properties it has.
    pub props: Vec<LonghandId>,
}

/// A keyframe of a script animation.
#[derive(Debug, Clone)]
pub struct ScriptKeyframe {
    /// Offset in 0..=1 (computed by the caller).
    pub offset: f64,
    /// In a named range of a view timeline instead (a fraction of it).
    pub place: Option<(RangeName, f64)>,
    /// Easing to the next keyframe.
    pub easing: EasingFunction,
    /// The declarations.
    pub block: Arc<DeclarationBlock>,
}

/// An animation created by `element.animate()` (or the `Animation`
/// constructor), driven by the timeline.
#[derive(Debug, Clone)]
pub struct ScriptAnimation {
    /// The script-side identity.
    pub id: u64,
    /// The target.
    pub target: AnimKey,
    /// Keyframes, sorted by offset (`None`: those it has already).
    pub keyframes: Option<Vec<ScriptKeyframe>>,
    /// Timing.
    pub timing: Timing,
    /// Timeline time of the start (`None` while held).
    pub start: Option<f64>,
    /// Held current time (paused or finished), in ms.
    pub hold: Option<f64>,
    /// Playback rate.
    pub rate: f64,
    /// The progress timeline it is attached to and the range (`None`: the
    /// document's timeline). Its times are percentages then, and without a
    /// `start` it begins where the range does.
    pub attached: Option<(TimelineSource, (RangeBound, RangeBound))>,
    /// `duration` is `auto`.
    pub auto_duration: bool,
    /// The time the script saw when it made the change: the clock runs on
    /// between frames, and a style asked for before the next frame shows
    /// the effect at this time.
    pub seen: f64,
}

/// A progress timeline, for the embedder to find.
#[derive(Debug, Clone, PartialEq)]
pub enum TimelineSource {
    /// `animation-timeline` of the animation's element.
    Css(TimelineRef),
    /// A `ScrollTimeline` of an element (`None`: without a source).
    Scroll(Option<NodeId>, Axis),
    /// A `ViewTimeline` of an element.
    View(NodeId, Axis, Inset<crate::computed::LengthPercentage>),
}

/// An animation on a progress timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachedId {
    /// A CSS animation: its element and its place among that's.
    Css(AnimKey, usize),
    /// A script animation (its id).
    Script(u64),
}

impl ScriptState {
    fn local(&self, now: f64) -> Option<f64> {
        let a = self.anim.as_ref()?;
        played_time(
            a.start,
            a.hold,
            a.rate,
            self.follow.as_ref(),
            now.max(a.seen),
        )
    }

    /// The effect now (`None`: it has no time).
    fn sample(&self, now: f64) -> Option<Sample> {
        let a = self.anim.as_ref()?;
        let local = self.local(now)?;
        let boundary = self.follow.as_ref().is_some_and(Follow::at_boundary);
        Some(self.timing.sample_at(local, a.rate < 0.0, boundary))
    }

    fn set(&mut self, anim: ScriptAnimation) {
        self.timing = anim.timing.clone();
        self.follow = anim.attached.as_ref().map(|(_, range)| {
            self.timing = anim.timing.clone().along(anim.auto_duration);
            let old = self.follow.take().unwrap_or_default();
            let same =
                self.anim.as_ref().and_then(|a| a.attached.as_ref()) == anim.attached.as_ref();
            Follow {
                range: *range,
                known: old.known && same,
                ..old
            }
        });
        self.anim = Some(anim);
    }
}

#[derive(Debug, Clone, Default)]
struct ScriptState {
    anim: Option<ScriptAnimation>,
    keyframes: KeyframeSet,
    /// The timing in the units of its timeline.
    timing: Timing,
    follow: Option<Follow>,
}

#[derive(Debug, Clone, Default)]
struct ElementAnimations {
    seen: u64,
    /// The base style of the last resolve.
    base: Option<Arc<ComputedValues>>,
    css: Vec<CssAnimation>,
    transitions: Vec<Transition>,
}

impl ElementAnimations {
    fn is_empty(&self) -> bool {
        self.css.is_empty() && self.transitions.is_empty()
    }

    /// Removes the animations and transitions, with the cancel events of
    /// those that had started.
    fn cancel(&mut self, key: AnimKey, now: f64, events: &mut Vec<AnimationEvent>) {
        for a in self.css.drain(..) {
            if matches!(a.last_phase, Phase::Before | Phase::Active) {
                events.push(AnimationEvent {
                    target: key,
                    kind: AnimationEventKind::AnimationCancel,
                    name: a.name.to_string(),
                    elapsed: cancel_elapsed(&a.timing, a.local(now)),
                    at: now,
                });
            }
        }
        for t in self.transitions.drain(..) {
            if matches!(t.last_phase, Phase::Before | Phase::Active) {
                events.push(AnimationEvent {
                    target: key,
                    kind: AnimationEventKind::TransitionCancel,
                    name: t.prop.name().to_owned(),
                    elapsed: cancel_elapsed(&t.timing, t.local(now)),
                    at: now,
                });
            }
        }
    }
}

/// The kind of an animation event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnimationEventKind {
    /// `animationstart`.
    AnimationStart,
    /// `animationiteration`.
    AnimationIteration,
    /// `animationend`.
    AnimationEnd,
    /// `animationcancel`.
    AnimationCancel,
    /// `transitionrun`.
    TransitionRun,
    /// `transitionstart`.
    TransitionStart,
    /// `transitionend`.
    TransitionEnd,
    /// `transitioncancel`.
    TransitionCancel,
}

impl AnimationEventKind {
    /// The event type.
    pub fn event_type(self) -> &'static str {
        match self {
            AnimationEventKind::AnimationStart => "animationstart",
            AnimationEventKind::AnimationIteration => "animationiteration",
            AnimationEventKind::AnimationEnd => "animationend",
            AnimationEventKind::AnimationCancel => "animationcancel",
            AnimationEventKind::TransitionRun => "transitionrun",
            AnimationEventKind::TransitionStart => "transitionstart",
            AnimationEventKind::TransitionEnd => "transitionend",
            AnimationEventKind::TransitionCancel => "transitioncancel",
        }
    }

    /// Whether this is a transition event (`propertyName`) rather than an
    /// animation event (`animationName`).
    pub fn is_transition(self) -> bool {
        matches!(
            self,
            AnimationEventKind::TransitionRun
                | AnimationEventKind::TransitionStart
                | AnimationEventKind::TransitionEnd
                | AnimationEventKind::TransitionCancel
        )
    }
}

/// An animation event to dispatch.
#[derive(Debug, Clone, PartialEq)]
pub struct AnimationEvent {
    /// The target (the originating element for pseudo-elements).
    pub target: AnimKey,
    /// The kind.
    pub kind: AnimationEventKind,
    /// `animationName` or `propertyName`.
    pub name: String,
    /// `elapsedTime` in seconds.
    pub elapsed: f64,
    /// When it happened, on the timeline (ms): events go to the page in the
    /// order of these times.
    /// <https://drafts.csswg.org/web-animations-1/#scheduled-event-time>
    pub at: f64,
}

/// What turns times of an animation into times of the timeline.
#[derive(Clone, Copy)]
struct Clock {
    now: f64,
    local: f64,
    rate: f64,
    /// Its times are not those of the timeline (scroll-driven).
    progress: bool,
}

impl Clock {
    /// When its local time was `local` (not after now).
    fn at(self, local: f64) -> f64 {
        if self.progress || self.rate == 0.0 {
            return self.now;
        }
        (self.now + (local - self.local) / self.rate).min(self.now)
    }
}

/// What the next frame needs after [`Timeline::update`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Update {
    /// An effect started or stopped applying (or the keyframes changed):
    /// restyle and relayout.
    pub structure_changed: bool,
    /// The elements whose effects started or stopped applying (or whose
    /// animations changed): only these, and their descendants where their
    /// values changed, need the restyle (every element when
    /// `structure_changed` is set and this is empty).
    pub restyle: Vec<AnimKey>,
    /// A running effect animates a property that affects layout.
    pub layout: bool,
    /// A running effect animates an inherited (paint-only) property:
    /// descendants must be restyled.
    pub inherited: bool,
    /// The elements whose animated values change (for re-sampling).
    pub changing: Vec<AnimKey>,
}

/// The document timeline and every running animation of a document.
#[derive(Debug, Default, Clone)]
pub struct Timeline {
    now: f64,
    generation: u64,
    elements: HashMap<AnimKey, ElementAnimations>,
    script: Vec<ScriptState>,
    events: Vec<AnimationEvent>,
    /// Keys whose effects had an effect at the last update (structure).
    effective: HashSet<AnimKey>,
    /// Elements whose animations changed since the last update (structure).
    structure_dirty: HashSet<AnimKey>,
    /// An animation came to a progress timeline whose place the embedder
    /// has not said yet.
    unplaced: bool,
    /// Recent answers of `transition: all`'s value comparisons.
    all_diffs: AllDiffs,
    /// The DOM version at which every element tracked was last known to
    /// be connected (see [`Timeline::connected_at`]).
    connected_at: Option<u64>,
}

/// Most pairs of styles [`AllDiffs`] keeps.
const ALL_DIFFS: usize = 32;

/// The transitionable properties that differ between two styles, for
/// recent pairs (by address; the styles are held). An element with
/// `transition: all` compares ~200 properties at each change of its
/// style, and elements toggled back and forth (menus, hovered links) go
/// between the same styles again and again: the cascade's memo gives the
/// same allocations for the same inputs.
#[derive(Default, Clone)]
struct AllDiffs {
    /// Most recent last.
    entries: Vec<AllDiff>,
}

/// A pair of styles and the transitionable properties that differ.
type AllDiff = (Arc<ComputedValues>, Arc<ComputedValues>, Arc<[LonghandId]>);

impl std::fmt::Debug for AllDiffs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AllDiffs({} pairs)", self.entries.len())
    }
}

impl AllDiffs {
    /// The properties of [`all_transitionable`] whose values differ
    /// between `a` and `b`.
    fn get(&mut self, a: &Arc<ComputedValues>, b: &Arc<ComputedValues>) -> Arc<[LonghandId]> {
        if let Some(i) = self
            .entries
            .iter()
            .rposition(|(x, y, _)| Arc::ptr_eq(x, a) && Arc::ptr_eq(y, b))
        {
            let hit = self.entries.remove(i);
            let out = hit.2.clone();
            self.entries.push(hit);
            return out;
        }
        let out: Arc<[LonghandId]> =
            interpolate::differing_values(all_transitionable(), a, b).into();
        if self.entries.len() >= ALL_DIFFS {
            self.entries.remove(0);
        }
        self.entries.push((a.clone(), b.clone(), out.clone()));
        out
    }
}

/// The longhands a keyframe block declares (physical, animatable).
fn declared(block: &DeclarationBlock, base: &ComputedValues) -> Vec<LonghandId> {
    let mut out = Vec::new();
    for d in block.iter() {
        if let PropertyDeclaration::Longhand(id, _) = &d.decl {
            let id = interpolate::physical(*id, base);
            if interpolate::is_animatable(id) && !out.contains(&id) {
                out.push(id);
            }
        }
    }
    out
}

fn same_style(a: &Option<Arc<ComputedValues>>, b: &Arc<ComputedValues>) -> bool {
    match a {
        Some(a) => Arc::ptr_eq(a, b) || **a == **b,
        None => false,
    }
}

/// Every animatable physical longhand (for `transition-property: all`).
fn all_transitionable() -> &'static [LonghandId] {
    static ALL: std::sync::LazyLock<Vec<LonghandId>> = std::sync::LazyLock::new(|| {
        LonghandId::ALL
            .iter()
            .copied()
            .filter(|l| !l.is_logical() && interpolate::is_animatable(*l))
            .collect()
    });
    &ALL
}

/// The styles at the ends of the keyframe interval of `set` that
/// iteration progress `p` is in, for `prop` (implicit 0% / 100% frames
/// take the base value), as [`apply_keyframes`] interpolates.
fn keyframe_interval<'a>(
    set: &'a KeyframeSet,
    base: &'a ComputedValues,
    prop: LonghandId,
    p: f64,
) -> (&'a ComputedValues, &'a ComputedValues) {
    let mut prev: &ComputedValues = base;
    let mut next: Option<&ComputedValues> = None;
    for k in &set.frames {
        if !k.props.contains(&prop) {
            continue;
        }
        if k.offset <= p {
            prev = &k.style;
        } else {
            next = Some(&k.style);
            break;
        }
    }
    (prev, next.unwrap_or(base))
}

/// See [`Timeline::holds`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Holds {
    /// `opacity` holds.
    pub opacity: bool,
    /// `transform`, `translate`, `rotate` and `scale` hold.
    pub transform: bool,
}

/// Applies a keyframe set at iteration progress `p` onto `out`.
fn apply_keyframes(
    set: &KeyframeSet,
    base: &Arc<ComputedValues>,
    p: f64,
    before_flag: bool,
    out: &mut ComputedValues,
) {
    for &prop in &set.props {
        // The keyframes specifying `prop`, with implicit 0% / 100% frames
        // taking the base value.
        let first = set.frames.first().map(|k| &k.easing);
        let mut prev: (f64, &ComputedValues, Option<&EasingFunction>) = (0.0, base, first);
        let mut before = prev;
        let mut next: Option<(f64, &ComputedValues)> = None;
        let mut at_end = 0;
        for k in &set.frames {
            if !k.props.contains(&prop) {
                continue;
            }
            // Several keyframes at the same offset: the last one wins when
            // moving forward; the first after `p` bounds the interval.
            // (Before 0 the first interval goes on.)
            if k.offset <= p.max(0.0) {
                if k.offset > prev.0 {
                    before = prev;
                }
                at_end += usize::from(k.offset >= 1.0);
                prev = (k.offset, &k.style, Some(&k.easing));
            } else {
                next = Some((k.offset, &k.style));
                break;
            }
        }
        // Past 1 the last interval goes on (Web Animations 1 §5.3.3).
        if p > 1.0 && next.is_none() && prev.0 >= 1.0 && before.0 < 1.0 && at_end == 1 {
            next = Some((prev.0, prev.1));
            prev = before;
        }
        let (o1, s1) = next.unwrap_or((1.0, base));
        let (o0, s0, easing) = prev;
        // Of several keyframes at the start, the first is what comes before
        // it (and the last of those at the end what comes after).
        let several = |at: f64| {
            let of = |k: &&Keyframe| k.offset == at && k.props.contains(&prop);
            let mut all = set.frames.iter().filter(of);
            let first = all.next();
            all.next_back().and(first)
        };
        if p < 0.0
            && let Some(k) = several(0.0)
        {
            interpolate::copy_value(prop, &k.style, out);
            continue;
        }
        if p >= 1.0 && next.is_none() && o0 >= 1.0 {
            interpolate::copy_value(prop, s0, out);
            continue;
        }
        let span = o1 - o0;
        let local = if span <= 0.0 { 1.0 } else { (p - o0) / span };
        let eased = easing.map_or(local, |e| e.evaluate(local, before_flag));
        interpolate::interpolate(prop, s0, s1, eased, out);
    }
}

impl Timeline {
    /// A new timeline at time 0.
    pub fn new() -> Self {
        Timeline::default()
    }

    /// The current time in ms.
    pub fn now(&self) -> f64 {
        self.now
    }

    /// Sets the current time (ms; the document's time origin is 0).
    pub fn set_time(&mut self, now: f64) {
        if now.is_finite() && now >= self.now {
            self.now = now;
        }
    }

    /// Takes the events generated since the last call.
    pub fn take_events(&mut self) -> Vec<AnimationEvent> {
        std::mem::take(&mut self.events)
    }

    /// Whether anything animates (or may start animating) at all.
    pub fn is_empty(&self) -> bool {
        self.elements.values().all(ElementAnimations::is_empty)
            && self.script.iter().all(|s| s.anim.is_none())
    }

    /// The elements with CSS animations, transitions or script animations
    /// (on themselves or a pseudo-element): their values depend on when
    /// they were sampled (restyle verification leaves them out).
    pub fn animated_elements(&self) -> HashSet<rustomium_dom::NodeId> {
        self.elements
            .iter()
            .filter(|(_, a)| !a.is_empty())
            .map(|(k, _)| k.0)
            .chain(
                self.script
                    .iter()
                    .filter_map(|s| s.anim.as_ref().map(|a| a.target.0)),
            )
            .collect()
    }

    /// What the timeline holds for `node` (restyle verification reports):
    /// the timeline time, and per key its animations and transitions.
    pub fn describe(&self, node: rustomium_dom::NodeId) -> Option<String> {
        let mut parts = Vec::new();
        for (k, a) in &self.elements {
            if k.0 != node {
                continue;
            }
            let mut s = format!(
                "{:?}: base {}",
                k.1,
                if a.base.is_some() { "kept" } else { "none" }
            );
            for c in &a.css {
                s.push_str(&format!(", animation {} from {:.0} ms", c.name, c.start));
            }
            for t in &a.transitions {
                s.push_str(&format!(
                    ", transition of {:?} from {:.0} ms for {:.0} ms ({:?})",
                    t.prop, t.start, t.timing.duration, t.last_phase
                ));
            }
            parts.push(s);
        }
        (!parts.is_empty()).then(|| format!("timeline at {:.0} ms: {}", self.now, parts.join("; ")))
    }

    // ----- script animations -----

    /// Adds or replaces a script animation (by id).
    pub fn set_script_animation(&mut self, anim: ScriptAnimation) {
        self.structure_dirty.insert(anim.target);
        if let Some(s) = self
            .script
            .iter_mut()
            .find(|s| s.anim.as_ref().is_some_and(|a| a.id == anim.id))
        {
            if let Some(old) = &s.anim {
                self.structure_dirty.insert(old.target);
            }
            let mut anim = anim;
            let old = s.anim.as_mut().and_then(|a| {
                let same = a.target == anim.target;
                same.then(|| a.keyframes.take()).flatten()
            });
            match &anim.keyframes {
                None if old.is_some() => anim.keyframes = old,
                _ => s.keyframes = KeyframeSet::default(),
            }
            s.set(anim);
            s.keyframes.place(s.follow.as_ref());
            self.unplaced |= s.follow.as_ref().is_some_and(|f| !f.known);
            return;
        }
        let mut s = ScriptState::default();
        s.set(anim);
        self.unplaced |= s.follow.is_some();
        self.script.push(s);
    }

    /// Removes a script animation.
    pub fn remove_script_animation(&mut self, id: u64) {
        let dirty = &mut self.structure_dirty;
        self.script.retain(|s| match &s.anim {
            Some(a) if a.id == id => {
                dirty.insert(a.target);
                false
            }
            _ => true,
        });
    }

    /// Whether `key` is the target of a script animation.
    fn has_script_for(&self, key: AnimKey) -> bool {
        self.script
            .iter()
            .any(|s| s.anim.as_ref().is_some_and(|a| a.target == key))
    }

    // ----- CSS animations and transitions for scripts -----

    /// The CSS animations and transitions, in composite order of each
    /// element.
    pub fn css_playing(&self) -> Vec<CssPlaying> {
        let mut out = Vec::new();
        for (key, e) in &self.elements {
            for t in &e.transitions {
                let (start, hold) = played_from(t.control.as_ref(), Some(t.start), None);
                out.push(CssPlaying {
                    uid: t.uid,
                    target: *key,
                    transition: Some(t.prop),
                    name: t.prop.name().into(),
                    start,
                    hold,
                    paused: false,
                    timing: t.timing.clone(),
                    auto_duration: false,
                    timeline: TimelineRef::Auto,
                    range: (None, None),
                });
            }
            for a in &e.css {
                if a.control.as_ref().is_some_and(|c| c.idle) {
                    continue;
                }
                let start = a.follow.is_none().then_some(a.start);
                let (start, hold) = played_from(a.control.as_ref(), start, a.paused_local);
                out.push(CssPlaying {
                    uid: a.uid,
                    target: *key,
                    transition: None,
                    name: a.name.clone(),
                    start,
                    hold,
                    paused: a.paused,
                    timing: a.specified.0.clone(),
                    auto_duration: a.specified.1,
                    timeline: a.timeline.clone(),
                    range: a.follow.as_ref().map_or((None, None), |f| f.range),
                });
            }
        }
        out
    }

    /// Start and held time of a CSS animation or transition, and whether
    /// its style has it paused. One that a script cancelled has neither
    /// time, and can be played again.
    pub fn css_times(&self, uid: u64) -> Option<(Option<f64>, Option<f64>, bool)> {
        let p = self.css_playing().into_iter().find(|p| p.uid == uid);
        if let Some(p) = p {
            return Some((p.start, p.hold, p.paused));
        }
        let mut all = self.elements.values().flat_map(|e| &e.css);
        all.find(|a| a.uid == uid).map(|a| (None, None, a.paused))
    }

    /// The keyframes of a CSS animation or transition.
    pub fn css_keyframes(&self, uid: u64) -> Vec<CssKeyframe> {
        for e in self.elements.values() {
            if let Some(a) = e.css.iter().find(|a| a.uid == uid) {
                let k = &a.keyframes;
                let frame = |f: &Keyframe, place| CssKeyframe {
                    offset: f.offset,
                    place,
                    easing: f.easing.clone(),
                    style: f.style.clone(),
                    props: f.props.clone(),
                };
                if k.placed.is_empty() {
                    return k.frames.iter().map(|f| frame(f, None)).collect();
                }
                let placed = k.placed.iter().map(|(p, f)| frame(f, Some(*p)));
                return placed
                    .chain(k.fixed.iter().map(|f| frame(f, None)))
                    .collect();
            }
            if let Some(t) = e.transitions.iter().find(|t| t.uid == uid) {
                let frame = |offset, style: &Arc<ComputedValues>| CssKeyframe {
                    offset,
                    place: None,
                    easing: EasingFunction::Linear,
                    style: style.clone(),
                    props: vec![t.prop],
                };
                return vec![frame(0.0, &t.from), frame(1.0, &t.to)];
            }
        }
        Vec::new()
    }

    /// A script plays the CSS animation or transition `uid` from now on.
    /// `silent`: its cancellation is no event. Returns its element.
    pub fn control_css(&mut self, uid: u64, control: Control, silent: bool) -> Option<AnimKey> {
        let now = self.now;
        for (key, e) in &mut self.elements {
            let mut event = None;
            if let Some(a) = e.css.iter_mut().find(|a| a.uid == uid) {
                if control.idle && matches!(a.last_phase, Phase::Before | Phase::Active) {
                    event = Some((
                        AnimationEventKind::AnimationCancel,
                        a.name.to_string(),
                        cancel_elapsed(&a.timing, a.local(now)),
                    ));
                }
                a.control = Some(control.clone());
            } else if let Some(i) = e.transitions.iter().position(|t| t.uid == uid) {
                let t = &mut e.transitions[i];
                if control.idle && t.last_phase != Phase::After {
                    event = Some((
                        AnimationEventKind::TransitionCancel,
                        t.prop.name().to_owned(),
                        cancel_elapsed(&t.timing, t.local(now)),
                    ));
                }
                if control.idle {
                    e.transitions.remove(i);
                } else {
                    t.control = Some(control.clone());
                }
            } else {
                continue;
            }
            if let Some((kind, name, elapsed)) = event.filter(|_| !silent) {
                self.events.push(AnimationEvent {
                    target: *key,
                    kind,
                    name,
                    elapsed,
                    at: now,
                });
            }
            self.structure_dirty.insert(*key);
            return Some(*key);
        }
        None
    }

    // ----- progress timelines -----

    /// Whether an animation is on a progress timeline (`new`: on one whose
    /// place is not known yet).
    pub fn has_attached(&self, new: bool) -> bool {
        if new {
            return self.unplaced;
        }
        self.elements
            .values()
            .any(|e| e.css.iter().any(|a| a.follow.is_some()))
            || self.script.iter().any(|s| s.follow.is_some())
    }

    /// The animations on progress timelines, with their elements.
    pub fn attached(&self) -> Vec<(AttachedId, AnimKey, TimelineSource)> {
        let mut out = Vec::new();
        for (key, e) in &self.elements {
            for (i, a) in e.css.iter().enumerate() {
                if a.follow.is_some() {
                    let source = TimelineSource::Css(a.timeline.clone());
                    out.push((AttachedId::Css(*key, i), *key, source));
                }
            }
        }
        for s in &self.script {
            if let Some(a) = &s.anim
                && let Some((source, _)) = &a.attached
            {
                out.push((AttachedId::Script(a.id), a.target, source.clone()));
            }
        }
        out
    }

    /// Says where the timelines of animations stand (`None`: inactive).
    /// Returns whether one moved: the next [`Timeline::update`] tells what
    /// changes.
    pub fn set_progress(&mut self, at: &[(AttachedId, Option<Progress>)]) -> bool {
        self.unplaced = false;
        let mut moved = false;
        let mut set = |f: &mut Option<Follow>, k: &mut KeyframeSet, p: Option<Progress>| {
            let Some(f) = f else { return };
            moved |= !f.known || f.progress != p;
            f.known = true;
            if f.progress != p {
                f.progress = p;
                k.place(Some(f));
            }
        };
        for (id, p) in at {
            match id {
                AttachedId::Css(key, i) => {
                    if let Some(a) = self.elements.get_mut(key).and_then(|e| e.css.get_mut(*i)) {
                        set(&mut a.follow, &mut a.keyframes, *p);
                    }
                }
                AttachedId::Script(id) => {
                    let has = |s: &&mut ScriptState| s.anim.as_ref().is_some_and(|a| a.id == *id);
                    if let Some(s) = self.script.iter_mut().find(has) {
                        set(&mut s.follow, &mut s.keyframes, *p);
                    }
                }
            }
        }
        moved
    }

    // ----- resolution -----

    /// Starts a style resolve (see [`Timeline::end_resolve`]).
    pub fn begin_resolve(&mut self) {
        self.generation += 1;
    }

    /// Ends an incremental style resolve, which styled only some elements:
    /// those it did not style keep their animations while `keep` says they
    /// still have styles; the others are cancelled as by
    /// [`Timeline::end_resolve`].
    pub fn end_partial_resolve(&mut self, keep: &dyn Fn(rustomium_dom::NodeId) -> bool) {
        let generation = self.generation;
        for (key, e) in self.elements.iter_mut() {
            if e.seen != generation && keep(key.0) {
                e.seen = generation;
            }
        }
        self.end_resolve();
    }

    /// The DOM version at which every element in `Timeline::elements`
    /// was last known to be connected (set by the resolver at the end of a
    /// resolve): while no node was removed since, the elements a partial
    /// resolve did not style still are.
    pub fn connected_at(&self) -> Option<u64> {
        self.connected_at
    }

    /// Sets [`Timeline::connected_at`].
    pub fn set_connected_at(&mut self, version: Option<u64>) {
        self.connected_at = version;
    }

    /// Ends a style resolve: the animations and transitions of elements
    /// that were not styled (removed or `display: none`) are cancelled.
    pub fn end_resolve(&mut self) {
        let generation = self.generation;
        let now = self.now;
        let mut events = Vec::new();
        self.elements.retain(|key, e| {
            if e.seen == generation {
                return true;
            }
            e.cancel(*key, now, &mut events);
            false
        });
        self.structure_dirty.extend(events.iter().map(|e| e.target));
        self.events.extend(events);
    }

    /// Whether [`Timeline::resolve_element`] has anything to do for `key`
    /// with this base style.
    pub fn wants(&self, key: AnimKey, base: &ComputedValues) -> bool {
        base.animations.has_names()
            || base.animations.has_transitions()
            || self.elements.contains_key(&key)
            || self.has_script_for(key)
    }

    /// Updates `key`'s animations from its base style and returns its
    /// animated style. `before_change` is the element's previous style,
    /// for an element not tracked yet (its transitions start from it).
    /// `keyframes` looks up `@keyframes` rules by name;
    /// `compute` computes the element's style with extra declaration
    /// blocks applied on top of its cascade (for keyframes).
    pub fn resolve_element(
        &mut self,
        key: AnimKey,
        base: &Arc<ComputedValues>,
        before_change: Option<Arc<ComputedValues>>,
        keyframes: &dyn Fn(&str) -> Option<Arc<KeyframesRule>>,
        compute: &mut dyn FnMut(&[&Arc<DeclarationBlock>]) -> Arc<ComputedValues>,
    ) -> Arc<ComputedValues> {
        if !self.wants(key, base) {
            return base.clone();
        }
        // The base it had (the memo gives the same allocation when it
        // comes back to the same values), nothing running and no CSS
        // animation: nothing to start, stop or sample. (With transition
        // properties: the entry stays, as below.)
        if base.animations.has_transitions()
            && !base.animations.has_names()
            && !self.has_script_for(key)
            && let Some(e) = self.elements.get_mut(&key)
            && e.css.is_empty()
            && e.transitions.is_empty()
            && e.base.as_ref().is_some_and(|b| Arc::ptr_eq(b, base))
        {
            e.seen = self.generation;
            return base.clone();
        }
        let now = self.now;
        let generation = self.generation;
        let mut structure = false;
        let mut events = Vec::new();
        let entry = self.elements.entry(key).or_default();
        entry.seen = generation;
        let had_animations = !entry.is_empty();

        // CSS animations.
        let desired = base.animations.animations();
        let mut old = std::mem::take(&mut entry.css);
        let mut css = Vec::with_capacity(desired.len());
        for d in desired {
            let Some(rule) = keyframes(&d.name) else {
                continue;
            };
            let auto = d.duration == AUTO_DURATION;
            let mut timing = Timing {
                delay: d.delay as f64 * 1000.0,
                end_delay: 0.0,
                duration: d.duration.max(0.0) as f64 * 1000.0,
                iterations: d.iteration_count as f64,
                iteration_start: 0.0,
                direction: d.direction,
                fill: d.fill_mode,
                easing: EasingFunction::Linear,
            };
            let clock_end = timing.end_time();
            let specified = (timing.clone(), auto);
            let follows = !matches!(d.timeline, TimelineRef::Auto | TimelineRef::None);
            if follows {
                timing = timing.along(auto);
            }
            let mut a = if let Some(i) = old.iter().position(|a| a.name == d.name) {
                let mut a = old.remove(i);
                if !Arc::ptr_eq(&a.rule, &rule) {
                    a.rule = rule;
                    a.keyframes = KeyframeSet::default();
                    structure = true;
                }
                if a.timing != timing {
                    structure = true;
                }
                a.timing = timing;
                a.specified = specified;
                a.easing = d.timing_function.clone();
                if a.timeline != d.timeline {
                    structure = true;
                    if !follows && let Some(f) = &a.follow {
                        // It goes on from where it was.
                        let part = f.local().unwrap_or(0.0) / 100.0;
                        a.start = now - part * clock_end.min(1e15);
                    }
                    a.follow = follows.then(|| Follow::new(d.range));
                    a.paused_local = None;
                    a.control = None;
                    a.timeline = d.timeline.clone();
                    a.keyframes = KeyframeSet::default();
                } else if let Some(f) = a.follow.as_mut().filter(|f| f.range != d.range) {
                    structure = true;
                    f.range = d.range;
                    a.keyframes.place(a.follow.as_ref());
                }
                a
            } else {
                structure = true;
                CssAnimation {
                    name: d.name.clone(),
                    rule,
                    start: now,
                    paused_local: None,
                    timing,
                    easing: d.timing_function.clone(),
                    keyframes: KeyframeSet::default(),
                    last_phase: Phase::Idle,
                    last_iteration: 0.0,
                    timeline: d.timeline.clone(),
                    follow: follows.then(|| Follow::new(d.range)),
                    specified,
                    uid: next_uid(),
                    control: None,
                    paused: false,
                }
            };
            self.unplaced |= a.follow.as_ref().is_some_and(|f| !f.known);
            a.paused = d.play_state == AnimationPlayState::Paused;
            match (d.play_state, a.paused_local) {
                // Without a timeline it stays at its start.
                _ if d.timeline == TimelineRef::None => a.paused_local = Some(0.0),
                _ if a.control.is_some() => {}
                (AnimationPlayState::Paused, None) => a.paused_local = Some(a.local(now)),
                (AnimationPlayState::Running, Some(l)) => {
                    a.start = now - l;
                    a.paused_local = None;
                }
                _ => {}
            }
            if !same_style(&a.keyframes.base, base) {
                a.keyframes = build_css_keyframes(&a.rule, base, &a.easing, compute);
                a.keyframes.place(a.follow.as_ref());
            }
            css.push(a);
        }
        for a in old {
            structure = true;
            if matches!(a.last_phase, Phase::Before | Phase::Active) {
                events.push(AnimationEvent {
                    target: key,
                    kind: AnimationEventKind::AnimationCancel,
                    name: a.name.to_string(),
                    elapsed: cancel_elapsed(&a.timing, a.local(now)),
                    at: now,
                });
            }
        }
        entry.css = css;

        // Script animation keyframes.
        for s in &mut self.script {
            let Some(a) = &s.anim else { continue };
            if a.target != key || same_style(&s.keyframes.base, base) {
                continue;
            }
            s.keyframes =
                build_script_keyframes(a.keyframes.as_deref().unwrap_or_default(), base, compute);
            s.keyframes.place(s.follow.as_ref());
        }

        // Transitions. An element that was not rendered has no
        // before-change style (unless a transition of `display` kept it).
        let prev_base = entry
            .base
            .replace(base.clone())
            .or(before_change)
            .filter(|p| p.display != Display::None || !entry.transitions.is_empty());
        if let Some(prev) = prev_base.filter(|p| !Arc::ptr_eq(p, base) && **p != **base)
            && (base.animations.has_transitions() || !entry.transitions.is_empty())
        {
            let anims = &base.animations;
            // With `all`: the transitionable properties whose values
            // differ (kept for the pair), in the order of
            // `all_transitionable`.
            let all_diffs = anims
                .transitions_all()
                .then(|| self.all_diffs.get(&prev, base));
            let candidates: Vec<LonghandId> = if let Some(diffs) = &all_diffs {
                // Only those that changed or run: for the others nothing
                // starts (their values are the same) and nothing stops.
                if diffs.is_empty() && entry.transitions.is_empty() {
                    Vec::new()
                } else {
                    all_transitionable()
                        .iter()
                        .copied()
                        .filter(|p| {
                            diffs.contains(p) || entry.transitions.iter().any(|t| t.prop == *p)
                        })
                        .collect()
                }
            } else {
                let mut v: Vec<LonghandId> = anims
                    .transition_longhands()
                    .into_iter()
                    .map(|l| interpolate::physical(l, base))
                    .filter(|l| interpolate::is_animatable(*l))
                    .collect();
                v.sort();
                v.dedup();
                for t in &entry.transitions {
                    if !v.contains(&t.prop) {
                        v.push(t.prop);
                    }
                }
                v
            };
            // Animations override the values of their properties before and
            // after the change: no transition starts for these.
            let mut covered: Vec<LonghandId> = Vec::new();
            for a in &entry.css {
                if a.sample(now).progress.is_some() {
                    covered.extend(&a.keyframes.props);
                }
            }
            for s in &self.script {
                if s.anim.as_ref().is_some_and(|a| a.target == key)
                    && s.sample(now).is_some_and(|s| s.progress.is_some())
                {
                    covered.extend(&s.keyframes.props);
                }
            }
            // The candidates that may start a transition, with whether
            // their value changed (asked together: see
            // `interpolate::differing_values`).
            let startable: Vec<LonghandId> = candidates
                .iter()
                .copied()
                .filter(|&prop| {
                    !entry.transitions.iter().any(|t| t.prop == prop)
                        && !covered.contains(&prop)
                        && anims
                            .transition_for(prop)
                            .is_some_and(|(duration, delay, ..)| duration + delay > 0.0)
                })
                .collect();
            let changed: Vec<LonghandId> = if let Some(diffs) = &all_diffs {
                diffs
                    .iter()
                    .copied()
                    .filter(|p| startable.contains(p))
                    .collect()
            } else {
                interpolate::differing_values(&startable, &prev, base)
            };
            for prop in candidates {
                let running = entry.transitions.iter().position(|t| t.prop == prop);
                let params = anims.transition_for(prop);
                if let Some(i) = running {
                    let t = &entry.transitions[i];
                    let keep = params.is_some() && interpolate::values_equal(prop, &t.to, base);
                    if keep {
                        continue;
                    }
                    // The end value changed (or transitions were turned
                    // off): cancel, and maybe start from the current value.
                    let t = entry.transitions.remove(i);
                    structure = true;
                    if matches!(t.last_phase, Phase::Before | Phase::Active | Phase::Idle) {
                        events.push(AnimationEvent {
                            target: key,
                            kind: AnimationEventKind::TransitionCancel,
                            name: prop.name().to_owned(),
                            elapsed: cancel_elapsed(&t.timing, t.local(now)),
                            at: now,
                        });
                    }
                    let Some((duration, delay, easing, discrete)) = params else {
                        continue;
                    };
                    if duration + delay <= 0.0 {
                        continue;
                    }
                    let s = t.sample(now);
                    let mut current = (**base).clone();
                    if let Some(p) = s.progress {
                        interpolate::interpolate(prop, &t.from, &t.to, p, &mut current);
                    } else {
                        interpolate::copy_value(prop, &t.from, &mut current);
                    }
                    let current = Arc::new(current);
                    if !discrete && !interpolate::interpolates_smoothly(prop, &current, base) {
                        continue;
                    }
                    // Reversing a transition shortens it (CSS Transitions 1
                    // §3.4.1).
                    let (factor, adjusted_start) =
                        if interpolate::values_equal(prop, &t.reversing_adjusted_start, base) {
                            let portion = s.progress.unwrap_or(0.0).clamp(0.0, 1.0);
                            (
                                (portion * t.reversing_factor + (1.0 - t.reversing_factor))
                                    .clamp(0.0, 1.0),
                                t.to.clone(),
                            )
                        } else {
                            (1.0, current.clone())
                        };
                    let d = duration as f64 * 1000.0 * factor;
                    let dl = if delay < 0.0 {
                        delay as f64 * 1000.0 * factor
                    } else {
                        delay as f64 * 1000.0
                    };
                    entry.transitions.push(new_transition(
                        prop,
                        current,
                        base.clone(),
                        now,
                        d,
                        dl,
                        easing,
                        adjusted_start,
                        factor,
                    ));
                    continue;
                }
                let Some((duration, delay, easing, discrete)) = params else {
                    continue;
                };
                if duration + delay <= 0.0 || !changed.contains(&prop) {
                    continue;
                }
                if !discrete && !interpolate::interpolates_smoothly(prop, &prev, base) {
                    continue;
                }
                structure = true;
                entry.transitions.push(new_transition(
                    prop,
                    prev.clone(),
                    base.clone(),
                    now,
                    duration as f64 * 1000.0,
                    delay as f64 * 1000.0,
                    easing,
                    prev.clone(),
                    1.0,
                ));
            }
        }
        let mut out = self.sample(key, base);
        // An element that is not rendered has no CSS animations and no
        // transitions (one of `display` keeps it rendered while it runs).
        if base.display == Display::None
            && out.display == Display::None
            && let Some(entry) = self.elements.get_mut(&key)
            && !entry.is_empty()
        {
            entry.cancel(key, now, &mut events);
            structure = had_animations;
            out = self.sample(key, base);
        }
        if structure {
            self.structure_dirty.insert(key);
        }
        self.events.extend(events);
        let entry = self.elements.get(&key);
        if entry.is_some_and(|e| e.is_empty() && !base.animations.has_transitions())
            && !self.has_script_for(key)
        {
            self.elements.remove(&key);
        }
        out
    }

    /// The animated style of `key` at the current time, given its base
    /// style.
    pub fn sample(&self, key: AnimKey, base: &Arc<ComputedValues>) -> Arc<ComputedValues> {
        let now = self.now;
        let mut out: Option<ComputedValues> = None;
        if let Some(e) = self.elements.get(&key) {
            for t in &e.transitions {
                let s = t.sample(now);
                if let Some(p) = s.progress {
                    let o = out.get_or_insert_with(|| (**base).clone());
                    interpolate::interpolate(t.prop, &t.from, &t.to, p, o);
                }
            }
            for a in &e.css {
                let s = a.sample(now);
                if let Some(p) = s.progress
                    && !a.keyframes.props.is_empty()
                {
                    let o = out.get_or_insert_with(|| (**base).clone());
                    apply_keyframes(&a.keyframes, base, p, s.before_flag, o);
                }
            }
        }
        for s in &self.script {
            let Some(a) = &s.anim else { continue };
            if a.target != key || s.keyframes.props.is_empty() {
                continue;
            }
            let Some(smp) = s.sample(now) else { continue };
            if let Some(p) = smp.progress {
                let o = out.get_or_insert_with(|| (**base).clone());
                apply_keyframes(&s.keyframes, base, p, smp.before_flag, o);
            }
        }
        match out {
            Some(o) => Arc::new(o),
            None => base.clone(),
        }
    }

    /// The base style `key` had at the last resolve.
    pub fn base_of(&self, key: AnimKey) -> Option<&Arc<ComputedValues>> {
        self.elements.get(&key).and_then(|e| e.base.as_ref())
    }

    /// Advances the effects to the current time: generates events, drops
    /// finished transitions, and reports what the next frame must redo.
    pub fn update(&mut self) -> Update {
        let now = self.now;
        let mut dirty = std::mem::take(&mut self.structure_dirty);
        let mut out = Update::default();
        let mut effective = HashSet::new();
        let mut events = Vec::new();
        let note = |out: &mut Update, props: &mut dyn Iterator<Item = LonghandId>| {
            for p in props {
                if !interpolate::is_paint_only(p) {
                    out.layout = true;
                } else if p.is_inherited() {
                    out.inherited = true;
                }
            }
        };
        for (key, e) in &mut self.elements {
            let mut changing = false;
            let mut has_effect = false;
            for a in &mut e.css {
                let s = a.sample(now);
                let clock = Clock {
                    now,
                    local: a.local(now),
                    rate: a.control.as_ref().map_or(1.0, |c| c.rate),
                    progress: a.follow.is_some(),
                };
                css_events(*key, a, &s, clock, &mut events);
                a.last_phase = s.phase;
                a.last_iteration = s.iteration;
                // (One on a progress timeline changes when that moved.)
                let moves = match &mut a.follow {
                    Some(f) => std::mem::replace(&mut f.shown, s.progress) != s.progress,
                    None => s.phase == Phase::Active && !a.held(),
                };
                if s.progress.is_some() && !a.keyframes.props.is_empty() {
                    has_effect = true;
                    if moves {
                        changing = true;
                        note(&mut out, &mut a.keyframes.props.iter().copied());
                    }
                }
            }
            e.transitions.retain_mut(|t| {
                let s = t.sample(now);
                let clock = Clock {
                    now,
                    local: t.local(now),
                    rate: t.control.as_ref().map_or(1.0, |c| c.rate),
                    progress: false,
                };
                transition_events(*key, t, &s, clock, &mut events);
                t.last_phase = s.phase;
                if s.phase == Phase::After {
                    return false;
                }
                has_effect = true;
                if s.phase == Phase::Active {
                    changing = true;
                    note(&mut out, &mut std::iter::once(t.prop));
                }
                true
            });
            if has_effect {
                effective.insert(*key);
            }
            if changing {
                out.changing.push(*key);
            }
        }
        for s in &mut self.script {
            let smp = s.sample(now);
            let shown = smp.and_then(|s| s.progress);
            let moved = match &mut s.follow {
                Some(f) => Some(std::mem::replace(&mut f.shown, shown) != shown),
                None => None,
            };
            let (Some(a), Some(smp)) = (&s.anim, smp) else {
                continue;
            };
            if smp.progress.is_some() && !s.keyframes.props.is_empty() {
                effective.insert(a.target);
                if moved.unwrap_or(smp.phase == Phase::Active && a.hold.is_none() && a.rate != 0.0)
                {
                    if !out.changing.contains(&a.target) {
                        out.changing.push(a.target);
                    }
                    note(&mut out, &mut s.keyframes.props.iter().copied());
                }
            }
        }
        if effective != self.effective {
            dirty.extend(effective.symmetric_difference(&self.effective).copied());
            self.effective = effective;
        }
        out.structure_changed = !dirty.is_empty();
        out.restyle = dirty.into_iter().collect();
        self.events.extend(events);
        out
    }

    /// Whether every effect still running or yet to run repeats forever
    /// (CSS and script animations with infinite iterations): no
    /// transition, and no animation that will end or has yet to start, is
    /// in progress. True for an idle timeline. Such a document never stops
    /// rendering by itself; `rustomium --screenshot` does not wait for it.
    pub fn only_endless_effects(&self) -> bool {
        let now = self.now;
        let endless = |t: &Timing| t.iterations.is_infinite() && t.duration > 0.0;
        let pending = |t: &Timing, local: f64, rate_negative: bool| {
            matches!(
                t.sample(local, rate_negative).phase,
                Phase::Before | Phase::Active
            )
        };
        for e in self.elements.values() {
            if !e.transitions.is_empty() {
                return false;
            }
            for a in &e.css {
                if !a.held()
                    && a.follow.is_none()
                    && !endless(&a.timing)
                    && pending(&a.timing, a.local(now), false)
                {
                    return false;
                }
            }
        }
        for st in &self.script {
            let Some(a) = &st.anim else { continue };
            if a.hold.is_some() || a.rate == 0.0 || endless(&a.timing) || st.follow.is_some() {
                continue;
            }
            if let Some(local) = st.local(now)
                && pending(&a.timing, local, a.rate < 0.0)
            {
                return false;
            }
        }
        true
    }

    /// Which of the values of `key` that can make it invisible (its
    /// opacity, its transform) hold until [`Timeline::next_keyframe_time`]:
    /// those its effects do not animate, or animate between equal values
    /// in the keyframe interval they are in now (animation throttling: an
    /// element kept invisible by such a value stays so until then).
    /// Transitions and script animations are not analysed.
    pub fn holds(&self, key: AnimKey) -> Holds {
        let mut holds = Holds {
            opacity: true,
            transform: true,
        };
        let transformish = |p: LonghandId| {
            matches!(
                p,
                LonghandId::Transform
                    | LonghandId::Translate
                    | LonghandId::Rotate
                    | LonghandId::Scale
            )
        };
        let release = |prop: LonghandId, holds: &mut Holds| {
            if prop == LonghandId::Opacity {
                holds.opacity = false;
            } else if transformish(prop) {
                holds.transform = false;
            }
        };
        if self
            .script
            .iter()
            .any(|s| s.anim.as_ref().is_some_and(|a| a.target == key))
        {
            return Holds {
                opacity: false,
                transform: false,
            };
        }
        let Some(e) = self.elements.get(&key) else {
            return holds;
        };
        for t in &e.transitions {
            release(t.prop, &mut holds);
        }
        for a in &e.css {
            if a.held() {
                continue;
            }
            if a.control.is_some() {
                for &prop in &a.keyframes.props {
                    release(prop, &mut holds);
                }
                continue;
            }
            let Some(p) = a.sample(self.now).progress else {
                continue;
            };
            let Some(base) = a.keyframes.base.as_ref() else {
                for &prop in &a.keyframes.props {
                    release(prop, &mut holds);
                }
                continue;
            };
            for &prop in &a.keyframes.props {
                let opacity = prop == LonghandId::Opacity;
                if !opacity && !transformish(prop) {
                    continue;
                }
                let (s0, s1) = keyframe_interval(&a.keyframes, base, prop, p);
                let same = if opacity {
                    s0.opacity == s1.opacity
                } else {
                    s0.transforms == s1.transforms
                };
                if !same {
                    release(prop, &mut holds);
                }
            }
        }
        holds
    }

    /// The next time after now at which a CSS animation reaches one of
    /// its keyframes, or starts or ends an iteration or its active
    /// interval (until then, what [`Timeline::holds`] reports holds, and
    /// no animation event is due); `None` if no animation runs. With
    /// transitions or script animations running: now (not analysed).
    pub fn next_keyframe_time(&self) -> Option<f64> {
        let now = self.now;
        let mut next: Option<f64> = None;
        let mut at = |t: f64| next = Some(next.map_or(t, |n: f64| n.min(t)));
        let script = self.script.iter().any(|s| {
            s.follow.is_none()
                && s.anim
                    .as_ref()
                    .is_some_and(|a| a.hold.is_none() && a.rate != 0.0)
                && s.sample(now)
                    .is_some_and(|s| matches!(s.phase, Phase::Before | Phase::Active))
        });
        if script {
            return Some(now);
        }
        for e in self.elements.values() {
            if !e.transitions.is_empty() {
                return Some(now);
            }
            for a in &e.css {
                if a.held() || a.follow.is_some() {
                    continue;
                }
                // (`display` changes between keyframes, and what has no box
                // now gets one.)
                if a.control.is_some() || a.keyframes.props.contains(&LonghandId::Display) {
                    return Some(now);
                }
                let t = &a.timing;
                let local = a.local(now);
                if local < t.delay {
                    at(a.start + t.delay);
                    continue;
                }
                let ad = t.active_duration();
                let active = local - t.delay;
                if t.duration <= 0.0 || active >= ad {
                    continue;
                }
                let overall = t.iteration_start + active / t.duration;
                let iteration = overall.floor();
                let simple = overall - iteration;
                let even = (iteration as i64).rem_euclid(2) == 0;
                let forwards = match t.direction {
                    AnimationDirection::Normal => true,
                    AnimationDirection::Reverse => false,
                    AnimationDirection::Alternate => even,
                    AnimationDirection::AlternateReverse => !even,
                };
                // The next keyframe in this iteration, or its end.
                let mut to = 1.0f64;
                for k in &a.keyframes.frames {
                    let s = if forwards { k.offset } else { 1.0 - k.offset };
                    if s > simple + 1e-9 && s < to {
                        to = s;
                    }
                }
                let time = a.start + t.delay + (iteration + to - t.iteration_start) * t.duration;
                at(time.min(a.start + t.delay + ad));
            }
        }
        next
    }

    /// When the next frame is needed: `Some(now)` (or earlier) while
    /// something animates, the start of the next delayed effect, or `None`
    /// when nothing will change by itself.
    pub fn next_frame_time(&self) -> Option<f64> {
        let now = self.now;
        let mut next: Option<f64> = None;
        let mut at = |t: f64| next = Some(next.map_or(t, |n: f64| n.min(t)));
        let check = |timing: &Timing, local: f64, at: &mut dyn FnMut(f64), offset: f64| {
            let s = timing.sample(local, false);
            match s.phase {
                Phase::Active => at(now),
                Phase::Before | Phase::Idle => at(offset + timing.delay.max(0.0)),
                Phase::After => {}
            }
        };
        let played = |timing: &Timing, start: Option<f64>, rate: f64, at: &mut dyn FnMut(f64)| {
            let Some(start) = start else { return };
            match timing.sample((now - start) * rate, rate < 0.0).phase {
                Phase::Active => at(now),
                Phase::Before | Phase::Idle if rate > 0.0 => at(start + timing.delay / rate),
                // Backwards, the end delay comes first.
                Phase::After if rate < 0.0 => {
                    at(start + (timing.delay + timing.active_duration()) / rate)
                }
                _ => {}
            }
        };
        for e in self.elements.values() {
            for a in &e.css {
                if a.held() || a.follow.is_some() {
                    continue;
                }
                match &a.control {
                    Some(c) => played(&a.timing, c.start, c.rate, &mut at),
                    None => check(&a.timing, a.local(now), &mut at, a.start),
                }
            }
            for t in &e.transitions {
                let s = t.sample(now);
                // Transitions also need the frame that ends them.
                match (s.phase, &t.control) {
                    (Phase::After, _) => at(now),
                    (_, Some(c)) if c.held() => {}
                    (_, Some(c)) => played(&t.timing, c.start, c.rate, &mut at),
                    _ => check(&t.timing, now - t.start, &mut at, t.start),
                }
            }
        }
        for s in &self.script {
            let Some(a) = &s.anim else { continue };
            if a.hold.is_some() || a.rate == 0.0 || s.follow.is_some() {
                continue;
            }
            played(&a.timing, a.start, a.rate, &mut at);
        }
        // Effects whose last sampled phase differs from the current one
        // need a frame for their events.
        if self
            .elements
            .values()
            .any(|e| e.css.iter().any(|a| a.sample(now).phase != a.last_phase))
        {
            at(now);
        }
        next
    }
}

/// The start and the held time of a CSS animation: as a script plays it, or
/// its own.
fn played_from(
    control: Option<&Control>,
    start: Option<f64>,
    hold: Option<f64>,
) -> (Option<f64>, Option<f64>) {
    match control {
        Some(c) => (c.start, c.hold),
        None if hold.is_some() => (None, hold),
        None => (start, None),
    }
}

#[allow(clippy::too_many_arguments)]
fn new_transition(
    prop: LonghandId,
    from: Arc<ComputedValues>,
    to: Arc<ComputedValues>,
    now: f64,
    duration: f64,
    delay: f64,
    easing: EasingFunction,
    reversing_adjusted_start: Arc<ComputedValues>,
    reversing_factor: f64,
) -> Transition {
    Transition {
        prop,
        from,
        to,
        start: now,
        timing: Timing {
            delay,
            end_delay: 0.0,
            duration,
            iterations: 1.0,
            iteration_start: 0.0,
            direction: AnimationDirection::Normal,
            // Transitions fill backwards (the start value during the delay).
            fill: AnimationFillMode::Backwards,
            easing,
        },
        reversing_adjusted_start,
        reversing_factor,
        last_phase: Phase::Idle,
        uid: next_uid(),
        control: None,
    }
}

/// `elapsedTime` for a cancel event.
fn cancel_elapsed(t: &Timing, local: f64) -> f64 {
    ((local - t.delay).clamp(0.0, t.active_duration().min(1e15))) / 1000.0
}

fn css_events(
    key: AnimKey,
    a: &CssAnimation,
    s: &Sample,
    clock: Clock,
    out: &mut Vec<AnimationEvent>,
) {
    let t = &a.timing;
    let ad = t.active_duration();
    let start_elapsed = ((-t.delay).max(0.0).min(ad)) / 1000.0;
    let end_elapsed = ad.min(1e15) / 1000.0;
    let ev = |kind, elapsed| AnimationEvent {
        target: key,
        kind,
        name: a.name.to_string(),
        elapsed,
        at: clock.at(t.delay + elapsed * 1000.0),
    };
    use AnimationEventKind as K;
    match (a.last_phase, s.phase) {
        (Phase::Idle | Phase::Before, Phase::Active) => {
            out.push(ev(K::AnimationStart, start_elapsed))
        }
        (Phase::Idle | Phase::Before, Phase::After) => {
            out.push(ev(K::AnimationStart, start_elapsed));
            out.push(ev(K::AnimationEnd, end_elapsed));
        }
        (Phase::Active, Phase::Active)
            if s.iteration != a.last_iteration && s.iteration.is_finite() =>
        {
            out.push(ev(
                K::AnimationIteration,
                ((s.iteration - t.iteration_start) * t.duration).max(0.0) / 1000.0,
            ));
        }
        (Phase::Active, Phase::After) => out.push(ev(K::AnimationEnd, end_elapsed)),
        _ => {}
    }
}

fn transition_events(
    key: AnimKey,
    t: &Transition,
    s: &Sample,
    clock: Clock,
    out: &mut Vec<AnimationEvent>,
) {
    let ad = t.timing.active_duration();
    let start_elapsed = ((-t.timing.delay).max(0.0).min(ad)) / 1000.0;
    let ev = |kind, elapsed| AnimationEvent {
        target: key,
        kind,
        name: t.prop.name().to_owned(),
        elapsed,
        at: clock.at(t.timing.delay + elapsed * 1000.0),
    };
    use AnimationEventKind as K;
    match (t.last_phase, s.phase) {
        (Phase::Idle, Phase::Before) => out.push(ev(K::TransitionRun, start_elapsed)),
        (Phase::Idle, Phase::Active) => {
            out.push(ev(K::TransitionRun, start_elapsed));
            out.push(ev(K::TransitionStart, start_elapsed));
        }
        (Phase::Idle, Phase::After) => {
            out.push(ev(K::TransitionRun, start_elapsed));
            out.push(ev(K::TransitionStart, start_elapsed));
            out.push(ev(K::TransitionEnd, ad / 1000.0));
        }
        (Phase::Before, Phase::Active) => out.push(ev(K::TransitionStart, start_elapsed)),
        (Phase::Before, Phase::After) => {
            out.push(ev(K::TransitionStart, start_elapsed));
            out.push(ev(K::TransitionEnd, ad / 1000.0));
        }
        (Phase::Active, Phase::After) => out.push(ev(K::TransitionEnd, ad / 1000.0)),
        _ => {}
    }
}

fn build_css_keyframes(
    rule: &KeyframesRule,
    base: &Arc<ComputedValues>,
    default_easing: &EasingFunction,
    compute: &mut dyn FnMut(&[&Arc<DeclarationBlock>]) -> Arc<ComputedValues>,
) -> KeyframeSet {
    let mut offsets: Vec<f32> = rule
        .keyframes
        .iter()
        .flat_map(|k| k.offsets.iter().copied())
        .collect();
    offsets.sort_by(f32::total_cmp);
    offsets.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    let mut set = KeyframeSet {
        base: Some(base.clone()),
        ..KeyframeSet::default()
    };
    let places = rule.keyframes.iter().flat_map(|k| {
        k.places
            .iter()
            .map(move |p| (Some(*p), 0.0, vec![&k.block]))
    });
    let blocks = offsets
        .iter()
        .map(|&o| (None, o, rule.blocks_at(o).collect::<Vec<_>>()));
    for (place, o, blocks) in blocks.chain(places) {
        let mut props = Vec::new();
        let mut easing_declared = false;
        for b in &blocks {
            for p in declared(b, base) {
                if p == LonghandId::AnimationTimingFunction {
                    continue;
                }
                if !props.contains(&p) {
                    props.push(p);
                }
            }
            easing_declared |= b.iter().any(|d| {
                matches!(
                    &d.decl,
                    PropertyDeclaration::Longhand(LonghandId::AnimationTimingFunction, _)
                )
            });
        }
        // `animation-timing-function` itself is not animatable, so
        // `declared` filtered it; check the block directly.
        let style = compute(&blocks);
        let easing = if easing_declared {
            style
                .animations
                .timing_functions
                .first()
                .cloned()
                .unwrap_or(EasingFunction::EASE)
        } else {
            default_easing.clone()
        };
        for p in &props {
            if !set.props.contains(p) {
                set.props.push(*p);
            }
        }
        let frame = Keyframe {
            offset: o as f64,
            style,
            props,
            easing,
        };
        match place {
            Some((name, part)) => set.placed.push(((name, f64::from(part)), frame)),
            None => set.frames.push(frame),
        }
    }
    if !set.placed.is_empty() {
        set.fixed = std::mem::take(&mut set.frames);
        return set;
    }
    // Properties without a 0% / 100% keyframe use the element's base
    // value there with the animation's easing: add explicit frames so
    // the easing of the implicit interval is right.
    if !set.frames.iter().any(|k| k.offset == 0.0) {
        set.frames.insert(
            0,
            Keyframe {
                offset: 0.0,
                style: base.clone(),
                props: set.props.clone(),
                easing: default_easing.clone(),
            },
        );
    } else if let Some(first) = set.frames.first_mut() {
        let missing: Vec<LonghandId> = set
            .props
            .iter()
            .copied()
            .filter(|p| !first.props.contains(p))
            .collect();
        if !missing.is_empty() {
            // Keep the frame's own style for its properties; the implicit
            // base value for the others is the base style, which the
            // keyframe style equals for undeclared properties.
            first.props.extend(missing);
        }
    }
    if !set.frames.iter().any(|k| k.offset == 1.0) {
        set.frames.push(Keyframe {
            offset: 1.0,
            style: base.clone(),
            props: set.props.clone(),
            easing: default_easing.clone(),
        });
    } else if let Some(last) = set.frames.last_mut() {
        let missing: Vec<LonghandId> = set
            .props
            .iter()
            .copied()
            .filter(|p| !last.props.contains(p))
            .collect();
        last.props.extend(missing);
    }
    set
}

fn build_script_keyframes(
    frames: &[ScriptKeyframe],
    base: &Arc<ComputedValues>,
    compute: &mut dyn FnMut(&[&Arc<DeclarationBlock>]) -> Arc<ComputedValues>,
) -> KeyframeSet {
    let mut set = KeyframeSet {
        base: Some(base.clone()),
        ..KeyframeSet::default()
    };
    for f in frames {
        let props = declared(&f.block, base);
        let style = compute(&[&f.block]);
        for p in &props {
            if !set.props.contains(p) {
                set.props.push(*p);
            }
        }
        let frame = Keyframe {
            offset: f.offset.clamp(0.0, 1.0),
            style,
            props,
            easing: f.easing.clone(),
        };
        match f.place {
            Some(place) => set.placed.push((place, frame)),
            None => set.frames.push(frame),
        }
    }
    if !set.placed.is_empty() {
        set.fixed = std::mem::take(&mut set.frames);
        return set;
    }
    set.frames.sort_by(|a, b| a.offset.total_cmp(&b.offset));
    if !set.frames.iter().any(|k| k.offset == 0.0) {
        set.frames.insert(
            0,
            Keyframe {
                offset: 0.0,
                style: base.clone(),
                props: set.props.clone(),
                easing: EasingFunction::Linear,
            },
        );
    }
    if !set.frames.iter().any(|k| k.offset == 1.0) {
        set.frames.push(Keyframe {
            offset: 1.0,
            style: base.clone(),
            props: set.props.clone(),
            easing: EasingFunction::Linear,
        });
    }
    set
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_endless_effects_ignores_animations_that_repeat_forever() {
        let anim = |id: u64, iterations: f64, delay: f64| ScriptAnimation {
            id,
            target: (NodeId::from_bits(id), None),
            keyframes: Some(Vec::new()),
            timing: Timing {
                delay,
                duration: 1000.0,
                iterations,
                ..Timing::default()
            },
            start: Some(0.0),
            hold: None,
            rate: 1.0,
            attached: None,
            auto_duration: false,
            seen: 0.0,
        };
        let mut tl = Timeline::new();
        assert!(tl.only_endless_effects(), "idle");
        tl.set_script_animation(anim(1, f64::INFINITY, 0.0));
        tl.set_time(500.0);
        assert!(tl.only_endless_effects(), "a spinner");
        tl.set_script_animation(anim(2, 2.0, 0.0));
        assert!(!tl.only_endless_effects(), "one that ends at 2000 ms");
        tl.set_time(2500.0);
        assert!(tl.only_endless_effects(), "it ended");
        tl.set_script_animation(anim(3, 1.0, 5000.0));
        assert!(!tl.only_endless_effects(), "one that has yet to start");
    }

    #[test]
    fn transition_all_diffs_are_kept_by_pair() {
        let a = Arc::new(ComputedValues::initial());
        let mut b = ComputedValues::initial();
        b.opacity = 0.5;
        b.width =
            crate::computed::Size::LengthPercentage(crate::computed::LengthPercentage::px(10.0));
        let b = Arc::new(b);
        let mut d = AllDiffs::default();
        let first = d.get(&a, &b);
        let mut want = interpolate::differing_values(all_transitionable(), &a, &b);
        want.sort();
        let mut got = first.to_vec();
        got.sort();
        assert_eq!(got, want);
        assert_eq!(got, {
            let mut v = vec![LonghandId::Opacity, LonghandId::Width];
            v.sort();
            v
        });
        // The same pair: the kept answer; the reverse pair is another.
        assert!(Arc::ptr_eq(&first, &d.get(&a, &b)));
        assert!(!Arc::ptr_eq(&first, &d.get(&b, &a)));
        // Bounded.
        for _ in 0..2 * ALL_DIFFS {
            d.get(&Arc::new(ComputedValues::initial()), &b);
        }
        assert_eq!(d.entries.len(), ALL_DIFFS);
    }

    #[test]
    fn timing_phases() {
        let t = Timing {
            delay: 100.0,
            duration: 1000.0,
            iterations: 2.0,
            direction: AnimationDirection::Alternate,
            fill: AnimationFillMode::Both,
            ..Timing::default()
        };
        let s = t.sample(50.0, false);
        assert_eq!(s.phase, Phase::Before);
        assert_eq!(s.progress, Some(0.0));
        let s = t.sample(600.0, false);
        assert_eq!(s.phase, Phase::Active);
        assert!((s.progress.unwrap() - 0.5).abs() < 1e-9);
        let s = t.sample(1350.0, false);
        assert_eq!(s.iteration, 1.0);
        assert!((s.progress.unwrap() - 0.75).abs() < 1e-9);
        let s = t.sample(5000.0, false);
        assert_eq!(s.phase, Phase::After);
        // Two alternate iterations end on progress 0.
        assert_eq!(s.progress, Some(0.0));
        let t = Timing {
            duration: 1000.0,
            ..Timing::default()
        };
        assert_eq!(t.sample(2000.0, false).progress, None);
    }
}
