//! `PannerNode` and the `AudioListener` (§1.27, §1.29, §6): azimuth and
//! elevation from the source and listener geometry, equal-power panning
//! (the HRTF model also pans equal-power for now), distance models and
//! sound cones.
//!
//! Params: positionX/Y/Z, orientationX/Y/Z. The listener's nine params
//! (position, forward, up) are the context's.

use std::any::Any;
use std::f64::consts::{FRAC_PI_2, PI};

use crate::QUANTUM;
use crate::graph::{ProcessCx, Processor};
use crate::param::Param;

/// `DistanceModelType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DistanceModel {
    /// `linear`.
    Linear,
    /// `inverse`.
    Inverse,
    /// `exponential`.
    Exponential,
}

/// The non-param attributes of a panner.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PannerSettings {
    /// `distanceModel`.
    pub distance_model: DistanceModel,
    /// `refDistance`.
    pub ref_distance: f64,
    /// `maxDistance`.
    pub max_distance: f64,
    /// `rolloffFactor`.
    pub rolloff: f64,
    /// `coneInnerAngle`.
    pub cone_inner: f64,
    /// `coneOuterAngle`.
    pub cone_outer: f64,
    /// `coneOuterGain`.
    pub cone_outer_gain: f64,
}

impl Default for PannerSettings {
    fn default() -> Self {
        PannerSettings {
            distance_model: DistanceModel::Inverse,
            ref_distance: 1.0,
            max_distance: 10_000.0,
            rolloff: 1.0,
            cone_inner: 360.0,
            cone_outer: 360.0,
            cone_outer_gain: 0.0,
        }
    }
}

type V3 = [f64; 3];

fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn norm(a: V3) -> f64 {
    dot(a, a).sqrt()
}
fn normalize(a: V3) -> V3 {
    let n = norm(a);
    if n == 0.0 {
        a
    } else {
        [a[0] / n, a[1] / n, a[2] / n]
    }
}

/// The geometry at one instant.
#[derive(Debug, Clone, Copy)]
pub struct Geometry {
    /// Source position.
    pub position: V3,
    /// Source orientation.
    pub orientation: V3,
    /// Listener position.
    pub listener: V3,
    /// Listener forward.
    pub forward: V3,
    /// Listener up.
    pub up: V3,
}

/// Azimuth and elevation in degrees (§6.2).
pub fn azimuth_elevation(g: &Geometry) -> (f64, f64) {
    let source = sub(g.position, g.listener);
    if norm(source) == 0.0 {
        return (0.0, 0.0);
    }
    let source = normalize(source);
    let right = normalize(cross(g.forward, g.up));
    let front = normalize(g.forward);
    let up = cross(right, front);
    let up_proj = dot(source, up);
    let projected = normalize(sub(
        source,
        [up[0] * up_proj, up[1] * up_proj, up[2] * up_proj],
    ));
    let mut azimuth = 180.0 / PI * dot(projected, right).clamp(-1.0, 1.0).acos();
    if dot(projected, front) < 0.0 {
        azimuth = 360.0 - azimuth;
    }
    azimuth = if (0.0..=270.0).contains(&azimuth) {
        90.0 - azimuth
    } else {
        450.0 - azimuth
    };
    let mut elevation = 90.0 - 180.0 / PI * dot(source, up).clamp(-1.0, 1.0).acos();
    if elevation > 90.0 {
        elevation = 180.0 - elevation;
    } else if elevation < -90.0 {
        elevation = -180.0 - elevation;
    }
    (azimuth, elevation)
}

/// The distance gain (§6.4).
pub fn distance_gain(s: &PannerSettings, distance: f64) -> f64 {
    let (r, m, f) = (s.ref_distance, s.max_distance, s.rolloff);
    match s.distance_model {
        DistanceModel::Linear => {
            let d = distance.clamp(r.min(m), r.max(m));
            if m == r {
                return 1.0 - f.clamp(0.0, 1.0);
            }
            1.0 - f.clamp(0.0, 1.0) * (d - r) / (m - r)
        }
        DistanceModel::Inverse => {
            let d = distance.max(r);
            if r == 0.0 && d == 0.0 {
                return 1.0;
            }
            r / (r + f * (d - r))
        }
        DistanceModel::Exponential => {
            let d = distance.max(r);
            if r == 0.0 {
                return if d == 0.0 { 1.0 } else { 0.0 };
            }
            (d / r).powf(-f)
        }
    }
}

/// The sound cone gain (§6.5).
pub fn cone_gain(s: &PannerSettings, g: &Geometry) -> f64 {
    if norm(g.orientation) == 0.0 || (s.cone_inner == 360.0 && s.cone_outer == 360.0) {
        return 1.0;
    }
    let to_listener = normalize(sub(g.listener, g.position));
    let orientation = normalize(g.orientation);
    let angle = 180.0 / PI * dot(to_listener, orientation).clamp(-1.0, 1.0).acos();
    let abs_angle = angle.abs();
    let inner = s.cone_inner.abs() / 2.0;
    let outer = s.cone_outer.abs() / 2.0;
    if abs_angle <= inner {
        1.0
    } else if abs_angle >= outer {
        s.cone_outer_gain
    } else {
        let x = (abs_angle - inner) / (outer - inner);
        (1.0 - x) + s.cone_outer_gain * x
    }
}

/// Equal-power gains (left, right) for `azimuth` and the input's channel
/// count; for stereo input the result is applied as in §6.3.
fn equal_power(azimuth: f64, stereo: bool) -> (f64, f64, bool) {
    let mut az = azimuth.clamp(-180.0, 180.0);
    if az < -90.0 {
        az = -180.0 - az;
    } else if az > 90.0 {
        az = 180.0 - az;
    }
    let x = if !stereo {
        (az + 90.0) / 180.0
    } else if az <= 0.0 {
        (az + 90.0) / 90.0
    } else {
        az / 90.0
    };
    ((x * FRAC_PI_2).cos(), (x * FRAC_PI_2).sin(), az <= 0.0)
}

/// `PannerNode`.
#[derive(Debug, Default)]
pub(crate) struct Panner {
    pub settings: PannerSettings,
}

fn v3(p: &[&Param], at: usize, i: usize) -> V3 {
    [
        f64::from(p[at].at(i)),
        f64::from(p[at + 1].at(i)),
        f64::from(p[at + 2].at(i)),
    ]
}

impl Processor for Panner {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let input = &cx.inputs[0];
        let out = &mut cx.outputs[0];
        if input.silent {
            out.make_silent();
            return false;
        }
        let listener: Vec<&Param> = cx.listener.iter().collect();
        let varying = cx.params.iter().any(|p| p.len > 1) || listener.iter().any(|p| p.len > 1);
        let stereo = input.channels() >= 2;
        out.reset(2);
        out.silent = false;
        let mut gains = (0.0, 0.0, true, 1.0);
        for i in 0..QUANTUM {
            if i == 0 || varying {
                let g = Geometry {
                    position: v3(&cx.params, 0, i),
                    orientation: v3(&cx.params, 3, i),
                    listener: v3(&listener, 0, i),
                    forward: v3(&listener, 3, i),
                    up: v3(&listener, 6, i),
                };
                let (az, _) = azimuth_elevation(&g);
                let (l, r, left) = equal_power(az, stereo);
                let dist = norm(sub(g.position, g.listener));
                let total = distance_gain(&self.settings, dist) * cone_gain(&self.settings, &g);
                gains = (l, r, left, total);
            }
            let (gl, gr, left, total) = gains;
            if stereo {
                let (l, r) = (f64::from(input.ch[0][i]), f64::from(input.ch[1][i]));
                let (ol, or) = if left {
                    (l + r * gl, r * gr)
                } else {
                    (l * gl, r + l * gr)
                };
                out.ch[0][i] = (ol * total) as f32;
                out.ch[1][i] = (or * total) as f32;
            } else {
                let s = f64::from(input.ch[0][i]);
                out.ch[0][i] = (s * gl * total) as f32;
                out.ch[1][i] = (s * gr * total) as f32;
            }
        }
        true
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn azimuth_of_a_source_to_the_right() {
        let g = Geometry {
            position: [1.0, 0.0, 0.0],
            orientation: [1.0, 0.0, 0.0],
            listener: [0.0, 0.0, 0.0],
            forward: [0.0, 0.0, -1.0],
            up: [0.0, 1.0, 0.0],
        };
        let (az, el) = azimuth_elevation(&g);
        assert!((az - 90.0).abs() < 1e-9 && el.abs() < 1e-9);
        let s = PannerSettings::default();
        assert!((distance_gain(&s, 2.0) - 0.5).abs() < 1e-12);
    }
}
