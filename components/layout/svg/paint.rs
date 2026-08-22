/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Resolved paint and stroke, and the percentage bases SVG resolves lengths
//! against.
//!
//! Pure like [`super::geometry`]: `resolve.rs` maps computed styles onto
//! these types, and nothing here knows about stylo.

use std::sync::Arc;

use kurbo::Affine;

/// Straight-alpha RGBA in the sRGB space, which is what `vello_cpu` takes.
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq)]
pub(crate) struct Rgba {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub alpha: u8,
}

impl Rgba {
    pub(crate) const TRANSPARENT: Self = Self {
        red: 0,
        green: 0,
        blue: 0,
        alpha: 0,
    };

    /// Applies a `fill-opacity`/`stroke-opacity` factor to the alpha channel.
    pub(crate) fn multiply_alpha(self, opacity: f32) -> Self {
        let alpha = (self.alpha as f32 * opacity.clamp(0., 1.)).round();
        Self {
            alpha: alpha.clamp(0., 255.) as u8,
            ..self
        }
    }

    pub(crate) fn is_invisible(&self) -> bool {
        self.alpha == 0
    }
}

/// A resolved paint source.
///
/// An unresolvable paint server — a missing id, or a `<pattern>`, which is not
/// implemented — becomes `None` rather than black, so a shape referencing one
/// goes missing instead of turning into a solid blob that looks deliberate.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum Paint {
    #[default]
    None,
    Color(Rgba),
    Gradient(Arc<Gradient>),
}

impl Paint {
    /// The solid colour this paints, if it is one. A gradient is not a colour.
    pub(crate) fn color(&self) -> Option<Rgba> {
        match self {
            Paint::Color(color) if !color.is_invisible() => Some(*color),
            _ => None,
        }
    }

    /// Whether this would put any pixels on the page.
    pub(crate) fn is_visible(&self) -> bool {
        match self {
            Paint::None => false,
            Paint::Color(color) => !color.is_invisible(),
            Paint::Gradient(gradient) => !gradient.stops.is_empty(),
        }
    }

    /// Applies a `fill-opacity`/`stroke-opacity` factor.
    pub(crate) fn multiply_alpha(self, opacity: f32) -> Self {
        match self {
            Paint::None => Paint::None,
            Paint::Color(color) => Paint::Color(color.multiply_alpha(opacity)),
            Paint::Gradient(gradient) => {
                let mut scaled = (*gradient).clone();
                for stop in &mut scaled.stops {
                    stop.color = stop.color.multiply_alpha(opacity);
                }
                Paint::Gradient(Arc::new(scaled))
            },
        }
    }
}

/// How a gradient's coordinates are interpreted.
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq)]
pub(crate) enum GradientUnits {
    /// Fractions of the shape's bounding box. The SVG default.
    #[default]
    ObjectBoundingBox,
    /// Absolute user units.
    UserSpaceOnUse,
}

/// What happens outside the gradient's own extent.
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq)]
pub(crate) enum SpreadMethod {
    #[default]
    Pad,
    Reflect,
    Repeat,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct GradientStop {
    /// Already clamped to 0..=1 and made non-decreasing.
    pub offset: f32,
    pub color: Rgba,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum GradientGeometry {
    Linear {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
    },
    /// Two-point conical, which is what SVG's focal point (`fx`/`fy`/`fr`)
    /// describes.
    Radial {
        cx: f64,
        cy: f64,
        r: f64,
        fx: f64,
        fy: f64,
        fr: f64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Gradient {
    pub geometry: GradientGeometry,
    pub units: GradientUnits,
    /// `gradientTransform`.
    pub transform: Affine,
    pub spread: SpreadMethod,
    pub stops: Vec<GradientStop>,
}

/// Validates stops per
/// <https://svgwg.org/svg2-draft/pservers.html#GradientStops>.
///
/// Offsets are clamped to 0..=1 and forced non-decreasing — a stop may not
/// precede its predecessor, and one that tries is snapped forward. Returns
/// `None` for no stops at all, which the spec says renders as `none`; a single
/// stop is left alone for the caller to treat as a solid colour.
pub(crate) fn normalize_stops(stops: &[GradientStop]) -> Option<Vec<GradientStop>> {
    if stops.is_empty() {
        return None;
    }
    let mut previous = 0f32;
    Some(
        stops
            .iter()
            .map(|stop| {
                let offset = if stop.offset.is_finite() {
                    stop.offset.clamp(0., 1.).max(previous)
                } else {
                    previous
                };
                previous = offset;
                GradientStop {
                    offset,
                    color: stop.color,
                }
            })
            .collect(),
    )
}

/// The transform taking `objectBoundingBox` coordinates — fractions of the
/// shape's bounds — into user space.
///
/// A shape with no extent in one axis makes the mapping degenerate, and the
/// spec says the element is then not rendered, so this returns `None` rather
/// than a collapsed transform.
pub(crate) fn bounding_box_transform(bounds: kurbo::Rect) -> Option<Affine> {
    (bounds.width() > 0. && bounds.height() > 0.).then(|| {
        Affine::translate((bounds.x0, bounds.y0)) * Affine::scale_non_uniform(
            bounds.width(),
            bounds.height(),
        )
    })
}

#[derive(Clone, Copy, Debug, Default, Hash, PartialEq)]
pub(crate) enum FillRule {
    #[default]
    NonZero,
    EvenOdd,
}

#[derive(Clone, Copy, Debug, Default, Hash, PartialEq)]
pub(crate) enum LineCap {
    #[default]
    Butt,
    Round,
    Square,
}

#[derive(Clone, Copy, Debug, Default, Hash, PartialEq)]
pub(crate) enum LineJoin {
    #[default]
    Miter,
    Round,
    Bevel,
}

/// A resolved stroke, in user units.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Stroke {
    pub paint: Paint,
    pub width: f64,
    pub line_cap: LineCap,
    pub line_join: LineJoin,
    pub miter_limit: f64,
    /// Already validated and normalized to an even length; empty means solid.
    pub dash_array: Vec<f64>,
    pub dash_offset: f64,
}

impl Default for Stroke {
    fn default() -> Self {
        Self {
            paint: Paint::None,
            width: 1.,
            line_cap: LineCap::default(),
            line_join: LineJoin::default(),
            miter_limit: 4.,
            dash_array: Vec::new(),
            dash_offset: 0.,
        }
    }
}

impl Stroke {
    /// Whether this stroke would put any pixels on the page.
    pub(crate) fn is_visible(&self) -> bool {
        self.width > 0. && self.paint.is_visible()
    }
}

/// Validates and normalizes `stroke-dasharray` per
/// <https://svgwg.org/svg2-draft/painting.html#StrokeDashing>.
///
/// A negative value makes the whole list invalid, and a list summing to zero
/// means no dashing. An odd-length list is repeated once so the on/off pairs
/// come out even, which is what the spec means by "the list is repeated".
pub(crate) fn normalize_dash_array(values: &[f64]) -> Vec<f64> {
    if values.is_empty() || values.iter().any(|value| *value < 0. || !value.is_finite()) {
        return Vec::new();
    }
    if values.iter().sum::<f64>() <= 0. {
        return Vec::new();
    }
    if values.len() % 2 == 1 {
        return values.iter().chain(values.iter()).copied().collect();
    }
    values.to_vec()
}

/// The factor converting distances expressed in `pathLength` units into user
/// units, per <https://svgwg.org/svg2-draft/paths.html#PathLengthAttribute>.
///
/// `pathLength` renormalizes every distance-along-path computation so the path
/// is treated as being that long. It is what makes the standard "draw a line
/// on" trick work: `pathLength="1"` with `stroke-dasharray: 1 1` is one dash
/// covering the whole path and one gap of the same size, whatever the path's
/// real length, so animating `stroke-dashoffset` from 1 to -1 sweeps it.
///
/// Ignoring it does not merely misplace the dashes, it changes their count:
/// against a 100-unit path, `1 1` becomes fifty one-unit dashes rather than
/// one. On a long path they go sub-pixel and read as a solid, slightly
/// translucent stroke that never appears to move.
///
/// A zero or negative `pathLength` is an error and is ignored.
pub(crate) fn path_length_scale(actual_length: f64, declared: Option<f64>) -> f64 {
    match declared {
        Some(declared) if declared > 0. && actual_length > 0. && actual_length.is_finite() => {
            actual_length / declared
        },
        _ => 1.,
    }
}

/// Percent-decodes a URL fragment.
///
/// `url(#%66%6f%6f)` and `url(#foo)` name the same element, and authors do
/// write the encoded form. Only `%XX` is decoded — a fragment is not a query
/// string, so `+` stays a literal plus.
pub(crate) fn decode_fragment(fragment: &str) -> String {
    if !fragment.contains('%') {
        return fragment.to_owned();
    }
    let bytes = fragment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let decoded = (bytes[index] == b'%' && index + 2 < bytes.len())
            .then(|| {
                std::str::from_utf8(&bytes[index + 1..index + 3])
                    .ok()
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            })
            .flatten();
        match decoded {
            Some(byte) => {
                out.push(byte);
                index += 3;
            },
            None => {
                out.push(bytes[index]);
                index += 1;
            },
        }
    }
    // An escape that is not valid UTF-8 is not a valid id either; fall back to
    // the raw text rather than losing the reference to a replacement char.
    String::from_utf8(out).unwrap_or_else(|_| fragment.to_owned())
}

/// The three bases SVG resolves percentage lengths against, per
/// <https://svgwg.org/svg2-draft/coords.html#Units>.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PercentageBasis {
    pub width: f64,
    pub height: f64,
    /// For lengths in neither direction (`r`, `stroke-width`, dashes):
    /// the viewport diagonal normalized by √2.
    pub diagonal: f64,
}

impl PercentageBasis {
    pub(crate) fn for_viewport(width: f64, height: f64) -> Self {
        Self {
            width,
            height,
            diagonal: (width * width + height * height).sqrt() / std::f64::consts::SQRT_2,
        }
    }
}

#[cfg(test)]
mod test {
    use super::{PercentageBasis, Paint, Rgba, Stroke, normalize_dash_array};

    const RED: Rgba = Rgba {
        red: 255,
        green: 0,
        blue: 0,
        alpha: 255,
    };

    #[test]
    fn opacity_multiplies_into_alpha() {
        assert_eq!(RED.multiply_alpha(1.).alpha, 255);
        assert_eq!(RED.multiply_alpha(0.5).alpha, 128);
        assert_eq!(RED.multiply_alpha(0.).alpha, 0);
        // Out-of-range opacities clamp rather than wrap.
        assert_eq!(RED.multiply_alpha(4.).alpha, 255);
        assert_eq!(RED.multiply_alpha(-1.).alpha, 0);
    }

    #[test]
    fn fully_transparent_paint_is_no_paint() {
        assert_eq!(Paint::Color(RED).color(), Some(RED));
        assert_eq!(Paint::Color(RED.multiply_alpha(0.)).color(), None);
        assert_eq!(Paint::None.color(), None);
        // An unresolved paint server must not fall back to black.
        assert_eq!(Paint::default(), Paint::None);
    }

    #[test]
    fn stroke_visibility_needs_width_and_paint() {
        let visible = Stroke {
            paint: Paint::Color(RED),
            ..Default::default()
        };
        assert!(visible.is_visible());
        assert!(!Stroke::default().is_visible());
        assert!(
            !Stroke {
                width: 0.,
                ..visible
            }
            .is_visible()
        );
    }

    #[test]
    fn dash_array_validation() {
        assert_eq!(normalize_dash_array(&[4., 2.]), vec![4., 2.]);
        // Odd length repeats so on/off pairs are even.
        assert_eq!(normalize_dash_array(&[4.]), vec![4., 4.]);
        assert_eq!(normalize_dash_array(&[1., 2., 3.]), vec![1., 2., 3., 1., 2., 3.]);
        // A negative anywhere invalidates the whole list.
        assert_eq!(normalize_dash_array(&[4., -1.]), Vec::<f64>::new());
        // All-zero means no dashing rather than an invisible stroke.
        assert_eq!(normalize_dash_array(&[0., 0.]), Vec::<f64>::new());
        assert_eq!(normalize_dash_array(&[]), Vec::<f64>::new());
        assert_eq!(normalize_dash_array(&[f64::NAN, 1.]), Vec::<f64>::new());
    }

    #[test]
    fn fragments_are_percent_decoded() {
        use super::decode_fragment;

        assert_eq!(decode_fragment("foo"), "foo");
        assert_eq!(decode_fragment("%66%6f%6f"), "foo");
        assert_eq!(decode_fragment("%62%61%72%2e%62%61%7a"), "bar.baz");
        // Mixed, and case-insensitive hex.
        assert_eq!(decode_fragment("a%2Db"), "a-b");
        // A fragment is not a query string.
        assert_eq!(decode_fragment("a+b"), "a+b");
        // Truncated or invalid escapes are left alone rather than dropped.
        assert_eq!(decode_fragment("a%"), "a%");
        assert_eq!(decode_fragment("a%2"), "a%2");
        assert_eq!(decode_fragment("a%zz"), "a%zz");
        // Multi-byte UTF-8 round-trips.
        assert_eq!(decode_fragment("%C3%A9"), "\u{e9}");
    }

    #[test]
    fn gradient_stops_are_clamped_and_made_monotonic() {
        use super::{GradientStop, normalize_stops};

        let stop = |offset| GradientStop {
            offset,
            color: RED,
        };
        let offsets = |stops: Option<Vec<GradientStop>>| {
            stops.map(|s| s.iter().map(|stop| stop.offset).collect::<Vec<_>>())
        };
        // Already valid, left alone.
        assert_eq!(offsets(normalize_stops(&[stop(0.), stop(0.5), stop(1.)])), Some(vec![0., 0.5, 1.]));
        // Out of range clamps.
        assert_eq!(offsets(normalize_stops(&[stop(-1.), stop(2.)])), Some(vec![0., 1.]));
        // A stop that goes backwards snaps forward to its predecessor.
        assert_eq!(offsets(normalize_stops(&[stop(0.6), stop(0.2), stop(0.8)])), Some(vec![0.6, 0.6, 0.8]));
        // NaN takes the previous offset rather than poisoning the list.
        assert_eq!(offsets(normalize_stops(&[stop(0.3), stop(f32::NAN)])), Some(vec![0.3, 0.3]));
        // No stops at all renders as `none`.
        assert_eq!(normalize_stops(&[]), None);
        // One stop survives, for the caller to paint as a solid colour.
        assert_eq!(offsets(normalize_stops(&[stop(0.4)])), Some(vec![0.4]));
    }

    #[test]
    fn object_bounding_box_maps_unit_space_onto_the_shape() {
        use kurbo::{Point, Rect};

        use super::bounding_box_transform;

        let transform = bounding_box_transform(Rect::new(10., 20., 110., 70.)).expect("has extent");
        // (0,0) and (1,1) in unit space are the box's corners.
        assert_eq!(transform * Point::new(0., 0.), Point::new(10., 20.));
        assert_eq!(transform * Point::new(1., 1.), Point::new(110., 70.));
        assert_eq!(transform * Point::new(0.5, 0.5), Point::new(60., 45.));
        // A shape with no extent in one axis cannot be mapped onto.
        assert_eq!(bounding_box_transform(Rect::new(0., 0., 0., 50.)), None);
        assert_eq!(bounding_box_transform(Rect::new(0., 0., 50., 0.)), None);
    }

    #[test]
    fn path_length_rescales_dash_distances() {
        use super::path_length_scale;

        // A 100-unit path declared as 1 unit long: every dash distance is
        // multiplied by 100, so `stroke-dasharray: 1 1` covers it exactly.
        assert_eq!(path_length_scale(100., Some(1.)), 100.);
        assert_eq!(path_length_scale(250., Some(100.)), 2.5);
        // Absent, zero, negative or nonsensical values leave distances alone.
        assert_eq!(path_length_scale(100., None), 1.);
        assert_eq!(path_length_scale(100., Some(0.)), 1.);
        assert_eq!(path_length_scale(100., Some(-5.)), 1.);
        // A degenerate path cannot be renormalized either.
        assert_eq!(path_length_scale(0., Some(1.)), 1.);
        assert_eq!(path_length_scale(f64::INFINITY, Some(1.)), 1.);
    }

    #[test]
    fn percentage_bases_follow_the_viewport() {
        let basis = PercentageBasis::for_viewport(300., 400.);
        assert_eq!(basis.width, 300.);
        assert_eq!(basis.height, 400.);
        // sqrt(300^2 + 400^2) / sqrt(2) = 500 / sqrt(2)
        assert!((basis.diagonal - 500. / std::f64::consts::SQRT_2).abs() < 1e-9);
        // A square viewport's diagonal basis is its side.
        let square = PercentageBasis::for_viewport(100., 100.);
        assert!((square.diagonal - 100.).abs() < 1e-9);
    }
}
