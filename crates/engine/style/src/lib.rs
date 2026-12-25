//! Selector matching, cascade, computed values and style invalidation.
//!
//! [`computed`] is the contract with layout: the cascade produces
//! [`ComputedValues`](computed::ComputedValues) and exposes them through
//! [`StyleLookup`](computed::StyleLookup).
//!
//! - [`Stylist`] collects stylesheets (the built-in UA sheet, user sheets,
//!   `<style>` elements found in the DOM, and `<link>` sheets supplied by
//!   the embedder with [`Stylist::set_external_stylesheet`]) and resolves
//!   a document into [`ComputedStyles`].
//! - [`selectors`] / [`matching`]: Selectors Level 4.
//! - [`stylesheet`]: the rule model (`@media`, `@supports`, `@layer`,
//!   `@import`, `@font-face`, nesting).
//! - [`properties`], [`values`], [`color`]: property and value parsing;
//!   [`background`]: backgrounds, gradients, masks, shadows, `cursor`.
//! - `cascade` (internal): CSS Cascade 5 and value computation.

#![forbid(unsafe_code)]

pub mod anchor;
pub mod animation;
pub mod background;
mod cascade;
pub mod color;
pub mod compositing;
pub mod computed;
pub mod container;
pub mod counters;
mod dependencies;
pub mod easing;
pub mod fast_value;
pub mod font_face;
pub mod font_features;
pub(crate) mod fxhash;
pub mod grid;
pub mod inline_style;
pub mod input;
pub mod interpolate;
mod invalidation;
pub mod matching;
pub mod media;
pub mod multicol;
pub mod outline;
pub mod page;
pub mod properties;
pub mod registry;
mod rule_map;
pub mod scroll_snap;
pub mod scroll_timeline;
pub mod selectors;
pub mod shape;
mod sheet_diff;
pub mod stylesheet;
mod stylist;
pub mod svg;
pub mod timeline;
pub mod transform;
pub mod truncation;
pub mod ui;
pub mod values;
pub mod verify;

#[cfg(test)]
mod invalidation_tests;
#[cfg(test)]
mod sharing_tests;
#[cfg(test)]
mod tests;

pub use dependencies::FocusReach;
pub use stylist::{
    ComputedStyles, DocumentStylesheet, QUIRKS_STYLESHEET, ResolveOptions, StyleImports, Stylist,
    UA_STYLESHEET,
};
