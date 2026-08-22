/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Resolved paint and stroke, and the percentage bases SVG resolves lengths
//! against.
//!
//! Pure like [`super::geometry`]: `resolve.rs` maps computed styles onto
//! these types, and nothing here knows about stylo.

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

/// A resolved paint source. Paint servers (gradients, patterns) are not
/// resolved yet; they arrive as `None` so that a referencing shape does not
/// silently paint solid black.
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq)]
pub(crate) enum Paint {
    #[default]
    None,
    Color(Rgba),
}

impl Paint {
    pub(crate) fn color(&self) -> Option<Rgba> {
        match self {
            Paint::None => None,
            Paint::Color(color) if color.is_invisible() => None,
            Paint::Color(color) => Some(*color),
        }
    }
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
        self.width > 0. && self.paint.color().is_some()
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
