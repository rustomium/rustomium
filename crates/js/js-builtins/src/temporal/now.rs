//! Temporal.Now (Temporal proposal §2). The host time zone is the engine's
//! local time zone (`crate::tz::local_time_zone`, shared with `Date`).

use oxide_js_vm::shape::attrs;
use oxide_js_vm::{JsResult, ObjRef, Value, Vm};
use temporal_rs::{Calendar, Instant, TimeZone, ZonedDateTime};

use super::*;

fn system_ns() -> i128 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

fn system_instant(vm: &mut Vm) -> JsResult<Instant> {
    Instant::try_new(system_ns()).or_throw(vm)
}

/// SystemDateTime(temporalTimeZoneLike) as a ZonedDateTime.
fn system_zoned(vm: &mut Vm, tz_like: &Value) -> JsResult<ZonedDateTime> {
    let tz = if tz_like.is_undefined() {
        let id = crate::tz::local_time_zone();
        TimeZone::try_from_str(&id).unwrap_or_else(|_| TimeZone::utc())
    } else {
        to_time_zone_identifier(vm, tz_like)?
    };
    let i = system_instant(vm)?;
    ZonedDateTime::try_new(i.as_i128(), tz, Calendar::ISO).or_throw(vm)
}

pub(super) fn init(vm: &mut Vm, ns: ObjRef) {
    let n = vm.new_object();
    to_string_tag(vm, n, "Temporal.Now");
    vm.define_value(ns, "Now", Value::Object(n), attrs::WC);

    vm.define_method(n, "timeZoneId", 0, |_, _| {
        Ok(Value::str(&crate::tz::local_time_zone()))
    });
    vm.define_method(n, "instant", 0, |vm, _| {
        let i = system_instant(vm)?;
        create_instant(vm, &i, None)
    });
    vm.define_method(n, "plainDateTimeISO", 0, |vm, c| {
        let z = system_zoned(vm, &c.arg(0))?;
        create_datetime(vm, &z.to_plain_date_time(), None)
    });
    vm.define_method(n, "zonedDateTimeISO", 0, |vm, c| {
        let z = system_zoned(vm, &c.arg(0))?;
        create_zoned(vm, &z, None)
    });
    vm.define_method(n, "plainDateISO", 0, |vm, c| {
        let z = system_zoned(vm, &c.arg(0))?;
        create_date(vm, &z.to_plain_date(), None)
    });
    vm.define_method(n, "plainTimeISO", 0, |vm, c| {
        let z = system_zoned(vm, &c.arg(0))?;
        create_time(vm, &z.to_plain_time(), None)
    });
}
