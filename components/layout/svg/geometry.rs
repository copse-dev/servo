/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Shape geometry: SVG's basic shapes and path data as `kurbo` outlines.
//!
//! Everything here is a pure function of numbers already resolved against the
//! viewport — no stylo types, no DOM. That is deliberate: it keeps the part of
//! SVG layout with the most edge cases (auto radii, degenerate shapes, arc
//! flags) testable without building Servo. `resolve.rs` is the thin layer that
//! turns computed styles into these inputs.
//!
//! <https://svgwg.org/svg2-draft/shapes.html>

use kurbo::{Arc, BezPath, Point, Shape as _, SvgArc, Vec2};

use super::number::NumberListParser;

/// One segment of path data, already normalized to absolute coordinates and
/// reduced to the five commands stylo's `SVGPathData::normalize(true)` emits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PathSegment {
    MoveTo {
        point: (f64, f64),
    },
    LineTo {
        point: (f64, f64),
    },
    CurveTo {
        control1: (f64, f64),
        control2: (f64, f64),
        point: (f64, f64),
    },
    ArcTo {
        radii: (f64, f64),
        /// Degrees, per the `d` grammar.
        x_rotation: f64,
        large_arc: bool,
        sweep: bool,
        point: (f64, f64),
    },
    ClosePath,
}

/// `<rect>`: <https://svgwg.org/svg2-draft/shapes.html#RectElement>
///
/// `rx`/`ry` are `Option` to model `auto`, which takes the other radius. A
/// zero or negative width or height disables rendering, and each radius is
/// clamped to half the corresponding side.
pub(crate) fn rect(
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    rx: Option<f64>,
    ry: Option<f64>,
) -> Option<BezPath> {
    if !(width > 0. && height > 0.) {
        return None;
    }
    // "auto" resolves to the other radius; both auto means square corners.
    let (rx, ry) = match (rx, ry) {
        (None, None) => (0., 0.),
        (Some(rx), None) => (rx, rx),
        (None, Some(ry)) => (ry, ry),
        (Some(rx), Some(ry)) => (rx, ry),
    };
    let rx = rx.max(0.).min(width / 2.);
    let ry = ry.max(0.).min(height / 2.);

    let rect = kurbo::Rect::new(x, y, x + width, y + height);
    if rx == 0. || ry == 0. {
        return Some(rect.to_path(TOLERANCE));
    }
    // kurbo's RoundedRect takes a single radius per corner, so an elliptical
    // corner has to be built from arcs directly.
    let mut path = BezPath::new();
    let (right, bottom) = (x + width, y + height);
    path.move_to((x + rx, y));
    path.line_to((right - rx, y));
    append_corner(&mut path, (right, y + ry), rx, ry);
    path.line_to((right, bottom - ry));
    append_corner(&mut path, (right - rx, bottom), rx, ry);
    path.line_to((x + rx, bottom));
    append_corner(&mut path, (x, bottom - ry), rx, ry);
    path.line_to((x, y + ry));
    append_corner(&mut path, (x + rx, y), rx, ry);
    path.close_path();
    Some(path)
}

/// A 90° elliptical corner from the current point to `to`, always sweeping
/// clockwise, which is the direction SVG's rounded-rect definition uses.
fn append_corner(path: &mut BezPath, to: (f64, f64), rx: f64, ry: f64) {
    let from = path
        .elements()
        .last()
        .and_then(|element| element.end_point())
        .unwrap_or(Point::ZERO);
    append_svg_arc(
        path,
        from,
        SvgArc {
            from,
            to: Point::new(to.0, to.1),
            radii: Vec2::new(rx, ry),
            x_rotation: 0.,
            large_arc: false,
            sweep: true,
        },
    );
}

/// `<circle>`: <https://svgwg.org/svg2-draft/shapes.html#CircleElement>
///
/// A zero or negative `r` disables rendering.
pub(crate) fn circle(cx: f64, cy: f64, r: f64) -> Option<BezPath> {
    (r > 0.).then(|| kurbo::Circle::new((cx, cy), r).to_path(TOLERANCE))
}

/// `<ellipse>`: <https://svgwg.org/svg2-draft/shapes.html#EllipseElement>
///
/// `auto` on one radius takes the other; a zero or negative radius disables
/// rendering.
pub(crate) fn ellipse(cx: f64, cy: f64, rx: Option<f64>, ry: Option<f64>) -> Option<BezPath> {
    let (rx, ry) = match (rx, ry) {
        // Both auto is "auto auto", which per spec means the used value is 0
        // for both, so nothing renders.
        (None, None) => return None,
        (Some(rx), None) => (rx, rx),
        (None, Some(ry)) => (ry, ry),
        (Some(rx), Some(ry)) => (rx, ry),
    };
    (rx > 0. && ry > 0.)
        .then(|| kurbo::Ellipse::new((cx, cy), (rx, ry), 0.).to_path(TOLERANCE))
}

/// `<line>`: <https://svgwg.org/svg2-draft/shapes.html#LineElement>
///
/// A line has no fill region, only a stroke — including the degenerate
/// zero-length case, which still paints caps.
pub(crate) fn line(x1: f64, y1: f64, x2: f64, y2: f64) -> BezPath {
    let mut path = BezPath::new();
    path.move_to((x1, y1));
    path.line_to((x2, y2));
    path
}

/// `<polyline>` and `<polygon>`:
/// <https://svgwg.org/svg2-draft/shapes.html#PolylineElement>
///
/// Per spec an odd trailing coordinate is dropped and the points before the
/// error are still rendered, so this never fails — it renders what it could
/// read.
pub(crate) fn polygon(points: &[(f64, f64)], close: bool) -> Option<BezPath> {
    let (first, rest) = points.split_first()?;
    let mut path = BezPath::new();
    path.move_to(*first);
    for point in rest {
        path.line_to(*point);
    }
    if close {
        path.close_path();
    }
    Some(path)
}

/// The `points` attribute: a comma-wsp separated list of coordinate pairs.
///
/// An unpaired trailing number is dropped, and parsing stops at the first
/// thing that is not a number — both are "render what came before the error",
/// which is what SVG's error handling requires for this attribute.
pub(crate) fn parse_points(input: &str) -> Vec<(f64, f64)> {
    let mut parser = NumberListParser::new(input);
    let mut points = Vec::new();
    while let Some(x) = parser.next_number() {
        let Some(y) = parser.next_number() else { break };
        points.push((x as f64, y as f64));
    }
    points
}

/// `<path>`: <https://svgwg.org/svg2-draft/paths.html#PathElement>
pub(crate) fn path(segments: &[PathSegment]) -> Option<BezPath> {
    let mut path = BezPath::new();
    // SVG requires path data to begin with a moveto; anything before one is
    // an error and the whole path is not rendered.
    if !matches!(segments.first(), Some(PathSegment::MoveTo { .. })) {
        return None;
    }
    let mut current = Point::ZERO;
    let mut subpath_start = Point::ZERO;
    for segment in segments {
        match *segment {
            PathSegment::MoveTo { point } => {
                current = point.into();
                subpath_start = current;
                path.move_to(current);
            },
            PathSegment::LineTo { point } => {
                current = point.into();
                path.line_to(current);
            },
            PathSegment::CurveTo {
                control1,
                control2,
                point,
            } => {
                current = point.into();
                path.curve_to(Point::from(control1), Point::from(control2), current);
            },
            PathSegment::ArcTo {
                radii,
                x_rotation,
                large_arc,
                sweep,
                point,
            } => {
                let to = Point::from(point);
                append_svg_arc(
                    &mut path,
                    current,
                    SvgArc {
                        from: current,
                        to,
                        radii: Vec2::new(radii.0, radii.1),
                        x_rotation: x_rotation.to_radians(),
                        large_arc,
                        sweep,
                    },
                );
                current = to;
            },
            PathSegment::ClosePath => {
                path.close_path();
                current = subpath_start;
            },
        }
    }
    Some(path)
}

/// Appends an SVG arc as cubics, falling back to a line for the degenerate
/// cases the spec defines that way: either radius zero, or coincident
/// endpoints.
fn append_svg_arc(path: &mut BezPath, from: Point, arc: SvgArc) {
    match Arc::from_svg_arc(&arc) {
        Some(arc) => {
            for element in arc.append_iter(TOLERANCE) {
                path.push(element);
            }
        },
        None if from != arc.to => path.line_to(arc.to),
        None => {},
    }
}

/// Curve-flattening tolerance in user units. Arcs and ellipses are converted
/// to cubics at construction, so this bounds the geometric error of the
/// outline itself, not of rasterization.
const TOLERANCE: f64 = 0.1;

#[cfg(test)]
mod test {
    use kurbo::{PathEl, Shape as _};

    use super::{PathSegment, circle, ellipse, line, parse_points, path, polygon, rect};

    /// The outline's bounding box, rounded, which is the cheapest assertion
    /// that says something real about a curve's shape.
    fn bounds(path: &kurbo::BezPath) -> (i64, i64, i64, i64) {
        let bounds = path.bounding_box();
        (
            bounds.x0.round() as i64,
            bounds.y0.round() as i64,
            bounds.x1.round() as i64,
            bounds.y1.round() as i64,
        )
    }

    #[test]
    fn square_cornered_rect_is_four_lines() {
        let path = rect(10., 20., 30., 40., None, None).expect("renders");
        assert_eq!(bounds(&path), (10, 20, 40, 60));
        assert_eq!(
            path.elements()
                .iter()
                .filter(|element| matches!(element, PathEl::CurveTo(..)))
                .count(),
            0
        );
    }

    #[test]
    fn rect_radii_resolve_auto_and_clamp() {
        // One `auto` radius takes the other.
        let one = rect(0., 0., 100., 100., Some(10.), None).expect("renders");
        let both = rect(0., 0., 100., 100., Some(10.), Some(10.)).expect("renders");
        assert_eq!(one.to_svg(), both.to_svg());

        // Radii are clamped to half the side, so an over-large radius gives
        // the same outline as exactly half.
        let huge = rect(0., 0., 40., 20., Some(500.), Some(500.)).expect("renders");
        let half = rect(0., 0., 40., 20., Some(20.), Some(10.)).expect("renders");
        assert_eq!(huge.to_svg(), half.to_svg());

        // Rounded corners stay inside the rect.
        assert_eq!(bounds(&one), (0, 0, 100, 100));
    }

    #[test]
    fn degenerate_shapes_do_not_render() {
        assert!(rect(0., 0., 0., 10., None, None).is_none());
        assert!(rect(0., 0., 10., -1., None, None).is_none());
        assert!(circle(0., 0., 0.).is_none());
        assert!(circle(0., 0., -5.).is_none());
        assert!(ellipse(0., 0., Some(0.), Some(10.)).is_none());
        // `auto` on both radii means no ellipse at all.
        assert!(ellipse(0., 0., None, None).is_none());
        assert!(polygon(&[], false).is_none());
    }

    #[test]
    fn circle_and_ellipse_bounds() {
        assert_eq!(bounds(&circle(50., 50., 25.).expect("renders")), (25, 25, 75, 75));
        assert_eq!(
            bounds(&ellipse(50., 50., Some(40.), Some(10.)).expect("renders")),
            (10, 40, 90, 60)
        );
        // A single `auto` radius takes the other, giving a circle.
        assert_eq!(
            ellipse(0., 0., Some(7.), None).expect("renders").to_svg(),
            ellipse(0., 0., Some(7.), Some(7.)).expect("renders").to_svg()
        );
    }

    #[test]
    fn line_is_unclosed_and_survives_zero_length() {
        let path = line(1., 2., 3., 4.);
        assert_eq!(bounds(&path), (1, 2, 3, 4));
        assert!(!path.elements().iter().any(|el| matches!(el, PathEl::ClosePath)));
        // A zero-length line still exists, so caps can paint.
        assert_eq!(line(5., 5., 5., 5.).elements().len(), 2);
    }

    #[test]
    fn polygon_closes_and_polyline_does_not() {
        let points = [(0., 0.), (10., 0.), (10., 10.)];
        let closed = polygon(&points, true).expect("renders");
        let open = polygon(&points, false).expect("renders");
        assert!(closed.elements().iter().any(|el| matches!(el, PathEl::ClosePath)));
        assert!(!open.elements().iter().any(|el| matches!(el, PathEl::ClosePath)));
        assert_eq!(bounds(&closed), (0, 0, 10, 10));
    }

    #[test]
    fn points_parsing_follows_svg_error_handling() {
        assert_eq!(parse_points("0,0 10,0 10,10"), vec![(0., 0.), (10., 0.), (10., 10.)]);
        assert_eq!(parse_points("0 0 10 0"), vec![(0., 0.), (10., 0.)]);
        // An unpaired trailing number is dropped, earlier points survive.
        assert_eq!(parse_points("1,2 3"), vec![(1., 2.)]);
        // Parsing stops at the first error, keeping what came before.
        assert_eq!(parse_points("1,2 3,4 bogus"), vec![(1., 2.), (3., 4.)]);
        assert_eq!(parse_points(""), vec![]);
    }

    #[test]
    fn path_must_begin_with_a_moveto() {
        assert!(path(&[PathSegment::LineTo { point: (1., 1.) }]).is_none());
        assert!(path(&[]).is_none());
        assert!(path(&[PathSegment::MoveTo { point: (1., 1.) }]).is_some());
    }

    #[test]
    fn path_segments_build_the_expected_outline() {
        let built = path(&[
            PathSegment::MoveTo { point: (0., 0.) },
            PathSegment::LineTo { point: (10., 0.) },
            PathSegment::CurveTo {
                control1: (10., 5.),
                control2: (5., 10.),
                point: (0., 10.),
            },
            PathSegment::ClosePath,
        ])
        .expect("renders");
        assert_eq!(bounds(&built), (0, 0, 10, 10));
        assert!(matches!(built.elements()[0], PathEl::MoveTo(..)));
        assert!(matches!(built.elements().last(), Some(PathEl::ClosePath)));
    }

    #[test]
    fn arcs_become_curves_and_degenerate_to_lines() {
        // A half-circle arc of radius 5 from (0,0) to (10,0). `sweep: true` is
        // SVG's "positive-angle direction", and because SVG's y axis points
        // down that sweeps the arc through negative y — above the chord on
        // screen, not below it.
        let arc = path(&[
            PathSegment::MoveTo { point: (0., 0.) },
            PathSegment::ArcTo {
                radii: (5., 5.),
                x_rotation: 0.,
                large_arc: false,
                sweep: true,
                point: (10., 0.),
            },
        ])
        .expect("renders");
        assert_eq!(bounds(&arc), (0, -5, 10, 0));
        // `sweep: false` bulges the other way.
        let other = path(&[
            PathSegment::MoveTo { point: (0., 0.) },
            PathSegment::ArcTo {
                radii: (5., 5.),
                x_rotation: 0.,
                large_arc: false,
                sweep: false,
                point: (10., 0.),
            },
        ])
        .expect("renders");
        assert_eq!(bounds(&other), (0, 0, 10, 5));

        // A zero radius is a straight line, per spec, not a dropped segment.
        let zero = path(&[
            PathSegment::MoveTo { point: (0., 0.) },
            PathSegment::ArcTo {
                radii: (0., 0.),
                x_rotation: 0.,
                large_arc: false,
                sweep: true,
                point: (10., 4.),
            },
        ])
        .expect("renders");
        assert_eq!(bounds(&zero), (0, 0, 10, 4));
        assert!(!zero.elements().iter().any(|el| matches!(el, PathEl::CurveTo(..))));
    }
}
