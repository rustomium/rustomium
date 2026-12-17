//! oxide-js: ECMAScript standard library built-ins.
//!
//! [`init_realm`] is the realm initializer installed through
//! `oxide_js_vm::vm::HostHooks::init_realm`: it creates every intrinsic of a
//! fresh realm and populates its global object. Each area of the library
//! lives in its own module with an `init` function.
//!
//! # Cargo features
//!
//! * `intl` (default): ECMA-402 `Intl` and locale-sensitive
//!   `toLocaleString` / `localeCompare` / `toLocaleUpperCase` through ICU4X
//!   compiled data (the largest part of the binary). Without it `Intl` is
//!   absent and the `toLocale*` methods use the locale-independent
//!   behaviour that ECMA-262 specifies for hosts without ECMA-402.
//! * `temporal` (default): the `Temporal` global (via `temporal_rs`).
//!
//! Named (IANA) time zones for `Date` need the time zone database that comes
//! with `temporal_rs`, i.e. either feature; with neither, the local time zone
//! is `UTC` or an offset zone set with [`set_default_time_zone`].

#![forbid(unsafe_code)]

mod array;
pub mod atomics;
mod base64;
mod bigint;
mod boolean;
mod buffer;
mod collections;
#[cfg(test)]
mod concat_tests;
mod date;
mod date_parse;
mod disposable;
mod error;
mod function;
mod generator;
mod global;
#[cfg(feature = "intl")]
mod intl;
mod iterator;
mod iterhelp;
mod json;
#[cfg(test)]
mod json_tests;
mod math;
mod module_source;
mod number;
mod object;
mod promise;
#[cfg(test)]
mod proto_shape_tests;
#[cfg(test)]
mod realm_gc_tests;
mod reflect;
mod regexp;
mod shadow_realm;
mod string;
mod symbol;
#[cfg(test)]
mod weakref_gc_tests;
// Also compiled for `intl` alone: `Intl.DateTimeFormat` / `DurationFormat`
// format Temporal objects and durations.
#[cfg(any(feature = "intl", feature = "temporal"))]
#[cfg_attr(not(feature = "temporal"), allow(dead_code))]
mod temporal;
mod typed;
mod tz;
mod unorm;
mod unorm_tables;
pub mod util;

pub use crate::tz::set_default_time_zone;

use oxide_js_vm::{RealmId, Vm};

/// Installs all built-ins into realm `realm` (which must be current).
pub fn init_realm(vm: &mut Vm, realm: RealmId) {
    debug_assert_eq!(vm.realm, realm);
    object::init(vm);
    function::init(vm);
    error::init(vm);
    symbol::init(vm);
    iterator::init(vm);
    generator::init(vm);
    array::init(vm);
    string::init(vm);
    boolean::init(vm);
    number::init(vm);
    bigint::init(vm);
    math::init(vm);
    json::init(vm);
    promise::init(vm);
    reflect::init(vm);
    collections::init(vm);
    iterhelp::init(vm);
    disposable::init(vm);
    module_source::init(vm);
    shadow_realm::init(vm);
    regexp::init(vm);
    date::init(vm);
    #[cfg(feature = "temporal")]
    temporal::init(vm);
    #[cfg(feature = "intl")]
    intl::init(vm);
    typed::init(vm);
    global::init(vm);
}
