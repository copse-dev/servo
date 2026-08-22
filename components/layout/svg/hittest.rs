/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Hit testing against a painted SVG scene.
//!
//! SVG hit testing is not bounding-box testing: a point inside a shape's box
//! but outside its outline misses, a point on a stroke hits even where the
//! fill does not reach, and `fill-rule` decides what "inside" means for a
//! self-overlapping path. All of that is geometry, so like [`super::render`]
//! this is pure and pixel-free.
//!
//! The `pointer-events` keyword set needs `stylo-0002` in the patch series:
//! SVG 2's `visiblePainted`, `visibleFill`, `visibleStroke`, `visible`,
//! `painted`, `fill`, `stroke` and `all` are all `#[cfg(feature = "gecko")]`
//! in upstream stylo, leaving Servo with `auto` and `none`. With that patch
//! applied, [`regions_for`] maps the full set onto the rules below.
//!
//! <https://svgwg.org/svg2-draft/interact.html#PointerEventsProperty>

use kurbo::{Affine, BezPath, Cap, Join, Point, Shape as _, Stroke as KurboStroke, StrokeOpts};

use super::paint::{FillRule, LineCap, LineJoin, Stroke};
use super::scene::{SVGGroup, SVGNode, SVGShape, SVGTree};

/// `pointer-events`, mirrored locally.
///
/// stylo's `PointerEvents` is the source of truth; `resolve.rs` converts. The
/// duplication buys the mapping table below being a pure function, which is
/// where the actual subtlety lives.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PointerEvents {
    Auto,
    None,
    VisiblePainted,
    VisibleFill,
    VisibleStroke,
    Visible,
    Painted,
    Fill,
    Stroke,
    All,
}

/// Which regions of a shape respond to pointer events.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct HitRegions {
    pub fill: bool,
    pub stroke: bool,
}

impl HitRegions {
    /// `pointer-events: auto` on SVG content behaves as `visiblePainted`:
    /// only regions that are actually painted are hit.
    pub(crate) const PAINTED: Self = Self {
        fill: true,
        stroke: true,
    };
    pub(crate) const NONE: Self = Self {
        fill: false,
        stroke: false,
    };
}

/// The regions a shape exposes, per its computed `pointer-events` and
/// `visibility`.
///
/// The keyword set splits along two axes: whether `visibility: hidden` content
/// can still be hit (the `visible*` values say no), and whether a region has
/// to be *painted* to be hit (the `*painted` values and `auto` say yes, so a
/// `fill: none` shape is transparent to the pointer). The `fill`/`stroke`/
/// `all` values ignore both and hit the geometry regardless — which is what
/// makes an invisible `<rect>` usable as a hit target.
pub(crate) fn regions_for(
    pointer_events: PointerEvents,
    visible: bool,
    has_fill: bool,
    has_stroke: bool,
) -> HitRegions {
    let (needs_visible, needs_paint, fill, stroke) = match pointer_events {
        PointerEvents::None => return HitRegions::NONE,
        // On SVG content `auto` is defined to behave as `visiblePainted`.
        PointerEvents::Auto | PointerEvents::VisiblePainted => (true, true, true, true),
        PointerEvents::VisibleFill => (true, false, true, false),
        PointerEvents::VisibleStroke => (true, false, false, true),
        PointerEvents::Visible => (true, false, true, true),
        PointerEvents::Painted => (false, true, true, true),
        PointerEvents::Fill => (false, false, true, false),
        PointerEvents::Stroke => (false, false, false, true),
        PointerEvents::All => (false, false, true, true),
    };
    if needs_visible && !visible {
        return HitRegions::NONE;
    }
    HitRegions {
        fill: fill && (!needs_paint || has_fill),
        stroke: stroke && (!needs_paint || has_stroke),
    }
}

/// The topmost shape in `tree` under `point`, which is in the same space the
/// tree was built in (the SVG viewport's coordinate system, CSS pixels).
///
/// Returns the shape's index in paint order, counting depth-first, so callers
/// can map back to a DOM node using the same traversal the builder used.
pub(crate) fn hit_test(tree: &SVGTree, point: Point, regions: HitRegions) -> Option<usize> {
    let mut index = 0;
    let mut hit = None;
    visit_group(&tree.root, Affine::IDENTITY, point, regions, &mut index, &mut hit);
    hit
}

fn visit_group(
    group: &SVGGroup,
    parent_transform: Affine,
    point: Point,
    regions: HitRegions,
    index: &mut usize,
    hit: &mut Option<usize>,
) {
    let transform = parent_transform * group.transform;
    // Walk in paint order and keep overwriting: the last shape to claim the
    // point is the topmost one, which is what a hit test should return.
    for child in &group.children {
        match child {
            SVGNode::Group(child) => {
                visit_group(child, transform, point, regions, index, hit)
            },
            SVGNode::Shape(shape) => {
                let current = *index;
                *index += 1;
                if shape_contains(shape, transform, point, regions) {
                    *hit = Some(current);
                }
            },
            SVGNode::Text(text) => {
                // Text hit-tests against its ink bounds rather than its glyph
                // outlines, which is what the spec's `pointer-events: fill`
                // means for a text run.
                let current = *index;
                *index += 1;
                let combined = transform * text.transform;
                if regions.fill &&
                    text.fill.is_some() &&
                    invert(combined)
                        .is_some_and(|inverse| text.run.bounds().contains(inverse * point))
                {
                    *hit = Some(current);
                }
            },
        }
    }
}

fn shape_contains(
    shape: &SVGShape,
    parent_transform: Affine,
    point: Point,
    regions: HitRegions,
) -> bool {
    let transform = parent_transform * shape.transform;
    // Test in the shape's own space rather than transforming the outline, so
    // a non-invertible transform (`scale(0)`) collapses to no hit instead of
    // producing a degenerate outline.
    let Some(local) = invert(transform).map(|inverse| inverse * point) else {
        return false;
    };

    if regions.fill &&
        let Some((_, rule)) = shape.fill &&
        contains_with_rule(&shape.path, local, rule)
    {
        return true;
    }

    if regions.stroke &&
        let Some(stroke) = &shape.stroke
    {
        // The stroke region is the shape's stroke *outline*, filled. This is
        // why a `<line>`, which encloses no area, is still hittable.
        let outline = kurbo::stroke(
            shape.path.iter(),
            &to_kurbo_stroke(stroke),
            &StrokeOpts::default(),
            STROKE_TOLERANCE,
        );
        if outline.contains(local) {
            return true;
        }
    }

    false
}

fn contains_with_rule(path: &BezPath, point: Point, rule: FillRule) -> bool {
    let winding = path.winding(point);
    match rule {
        FillRule::NonZero => winding != 0,
        FillRule::EvenOdd => winding % 2 != 0,
    }
}

fn invert(transform: Affine) -> Option<Affine> {
    (transform.determinant().abs() > f64::EPSILON).then(|| transform.inverse())
}

/// Dashes are deliberately dropped when building the hit region: a dashed
/// stroke is hit along its whole length, not only on the dashes.
fn to_kurbo_stroke(stroke: &Stroke) -> KurboStroke {
    let cap = match stroke.line_cap {
        LineCap::Butt => Cap::Butt,
        LineCap::Round => Cap::Round,
        LineCap::Square => Cap::Square,
    };
    KurboStroke {
        width: stroke.width,
        join: match stroke.line_join {
            LineJoin::Miter => Join::Miter,
            LineJoin::Round => Join::Round,
            LineJoin::Bevel => Join::Bevel,
        },
        miter_limit: stroke.miter_limit,
        start_cap: cap,
        end_cap: cap,
        dash_pattern: Default::default(),
        dash_offset: 0.,
    }
}

const STROKE_TOLERANCE: f64 = 0.1;

/// Whether `point` is inside `path`'s fill region, per `fill-rule`.
///
/// Backs `SVGGeometryElement.isPointInFill`, which is defined on the
/// element's own coordinate system, so no transform is involved.
pub(crate) fn point_in_fill(path: &BezPath, point: Point, rule: FillRule) -> bool {
    contains_with_rule(path, point, rule)
}

/// Whether `point` is inside `path`'s stroke region.
///
/// Backs `SVGGeometryElement.isPointInStroke`. Dashes are ignored, as in
/// [`hit_test`]: a dashed stroke is one region, not a row of them.
pub(crate) fn point_in_stroke(path: &BezPath, point: Point, stroke: &Stroke) -> bool {
    if stroke.width <= 0. {
        return false;
    }
    kurbo::stroke(
        path.iter(),
        &to_kurbo_stroke(stroke),
        &StrokeOpts::default(),
        STROKE_TOLERANCE,
    )
    .contains(point)
}

/// The point `distance` along `path`, for `getPointAtLength`.
///
/// Distances outside the path clamp to its ends, which is what the spec asks
/// for. Returns `None` only for a path with no segments at all.
pub(crate) fn point_at_length(path: &BezPath, distance: f64) -> Option<Point> {
    use kurbo::ParamCurve as _;
    use kurbo::ParamCurveArclen as _;

    let segments: Vec<_> = path.segments().collect();
    let first = segments.first()?;
    if distance <= 0. {
        return Some(first.eval(0.));
    }
    let mut remaining = distance;
    for segment in &segments {
        let length = segment.arclen(ARCLEN_ACCURACY);
        if remaining <= length {
            // `inv_arclen` maps a distance along this segment back to its
            // parameter, which is the whole reason to walk segment by segment
            // rather than flattening the path.
            return Some(segment.eval(segment.inv_arclen(remaining, ARCLEN_ACCURACY)));
        }
        remaining -= length;
    }
    // Past the end: clamp to the final point.
    segments.last().map(|segment| segment.eval(1.))
}

const ARCLEN_ACCURACY: f64 = 0.01;

#[cfg(test)]
mod test {
    use kurbo::{Affine, Point};

    use super::{HitRegions, PointerEvents, hit_test, regions_for};
    use crate::svg::geometry;
    use crate::svg::paint::{FillRule, Paint, Rgba, Stroke};
    use crate::svg::scene::{SVGGroup, SVGNode, SVGShape, SVGTree};

    const RED: Rgba = Rgba {
        red: 255,
        green: 0,
        blue: 0,
        alpha: 255,
    };

    fn tree(children: Vec<SVGNode>) -> SVGTree {
        SVGTree {
            root: SVGGroup {
                transform: Affine::IDENTITY,
                opacity: 1.,
                clip: None,
                children,
            },
        }
    }

    fn filled(path: kurbo::BezPath, rule: FillRule) -> SVGNode {
        SVGNode::Shape(SVGShape {
            path,
            transform: Affine::IDENTITY,
            opacity: 1.,
            fill: Some((Paint::Color(RED), rule)),
            stroke: None,
            clip: None,
        })
    }

    fn at(scene: &SVGTree, x: f64, y: f64) -> Option<usize> {
        hit_test(scene, Point::new(x, y), HitRegions::PAINTED)
    }

    #[test]
    fn hits_inside_the_outline_not_the_bounding_box() {
        // A triangle: the top-left corner of its bounding box is outside it.
        let triangle = geometry::polygon(&[(0., 0.), (10., 10.), (0., 10.)], true).expect("renders");
        let scene = tree(vec![filled(triangle, FillRule::NonZero)]);
        assert_eq!(at(&scene, 2., 8.), Some(0));
        // Inside the bounding box, outside the triangle.
        assert_eq!(at(&scene, 8., 2.), None);
        // Outside the bounding box entirely.
        assert_eq!(at(&scene, 20., 20.), None);
    }

    #[test]
    fn fill_rule_decides_what_inside_means() {
        let mut path = geometry::rect(0., 0., 8., 8., None, None).expect("renders");
        path.extend(geometry::rect(2., 2., 4., 4., None, None).expect("renders"));
        let nonzero = tree(vec![filled(path.clone(), FillRule::NonZero)]);
        let evenodd = tree(vec![filled(path, FillRule::EvenOdd)]);
        // The inner square is solid under non-zero and a hole under even-odd.
        assert_eq!(at(&nonzero, 4., 4.), Some(0));
        assert_eq!(at(&evenodd, 4., 4.), None);
        // The outer ring hits under both.
        assert_eq!(at(&evenodd, 1., 1.), Some(0));
    }

    #[test]
    fn the_topmost_shape_wins() {
        let scene = tree(vec![
            filled(geometry::rect(0., 0., 10., 10., None, None).expect("renders"), FillRule::NonZero),
            filled(geometry::rect(0., 0., 5., 5., None, None).expect("renders"), FillRule::NonZero),
        ]);
        // Where they overlap, the later (topmost) shape is returned.
        assert_eq!(at(&scene, 2., 2.), Some(1));
        // Where only the first covers, it is.
        assert_eq!(at(&scene, 8., 8.), Some(0));
    }

    #[test]
    fn strokes_are_hittable_where_fills_are_not() {
        // A line encloses no area at all, so only its stroke can be hit.
        let scene = tree(vec![SVGNode::Shape(SVGShape {
            path: geometry::line(0., 5., 10., 5.),
            transform: Affine::IDENTITY,
            opacity: 1.,
            fill: None,
            stroke: Some(Stroke {
                paint: Paint::Color(RED),
                width: 4.,
                ..Default::default()
            }),
            clip: None,
        })]);
        assert_eq!(at(&scene, 5., 5.), Some(0));
        // Just inside the 4-wide stroke, then just outside it.
        assert_eq!(at(&scene, 5., 6.5), Some(0));
        assert_eq!(at(&scene, 5., 8.), None);
    }

    #[test]
    fn dashed_strokes_are_hit_along_their_whole_length() {
        let scene = tree(vec![SVGNode::Shape(SVGShape {
            path: geometry::line(0., 5., 20., 5.),
            transform: Affine::IDENTITY,
            opacity: 1.,
            fill: None,
            stroke: Some(Stroke {
                paint: Paint::Color(RED),
                width: 4.,
                dash_array: vec![2., 8.],
                ..Default::default()
            }),
            clip: None,
        })]);
        // x=5 falls in a gap between dashes, but the line is still hittable
        // there: hit regions ignore dashing.
        assert_eq!(at(&scene, 5., 5.), Some(0));
    }

    #[test]
    fn transforms_move_the_hit_region_with_the_shape() {
        let mut shape = match filled(
            geometry::rect(0., 0., 4., 4., None, None).expect("renders"),
            FillRule::NonZero,
        ) {
            SVGNode::Shape(shape) => shape,
            _ => unreachable!(),
        };
        shape.transform = Affine::translate((10., 0.));
        let scene = SVGTree {
            root: SVGGroup {
                transform: Affine::translate((0., 10.)),
                opacity: 1.,
                clip: None,
                children: vec![SVGNode::Shape(shape)],
            },
        };
        assert_eq!(at(&scene, 12., 12.), Some(0));
        assert_eq!(at(&scene, 2., 2.), None);
    }

    #[test]
    fn a_collapsed_transform_cannot_be_hit() {
        let mut shape = match filled(
            geometry::rect(0., 0., 4., 4., None, None).expect("renders"),
            FillRule::NonZero,
        ) {
            SVGNode::Shape(shape) => shape,
            _ => unreachable!(),
        };
        // scale(0) is not invertible; the shape occupies no area.
        shape.transform = Affine::scale(0.);
        let scene = tree(vec![SVGNode::Shape(shape)]);
        assert_eq!(at(&scene, 0., 0.), None);
    }

    #[test]
    fn point_in_fill_and_stroke_are_independent_regions() {
        use super::{point_in_fill, point_in_stroke};

        let path = geometry::rect(0., 0., 10., 10., None, None).expect("renders");
        let stroke = Stroke {
            paint: Paint::Color(RED),
            width: 4.,
            ..Default::default()
        };
        // The centre is fill, not stroke.
        assert!(point_in_fill(&path, Point::new(5., 5.), FillRule::NonZero));
        assert!(!point_in_stroke(&path, Point::new(5., 5.), &stroke));
        // Just outside the edge is stroke, not fill.
        assert!(!point_in_fill(&path, Point::new(-1., 5.), FillRule::NonZero));
        assert!(point_in_stroke(&path, Point::new(-1., 5.), &stroke));
        // A zero-width stroke has no region.
        assert!(!point_in_stroke(
            &path,
            Point::new(-1., 5.),
            &Stroke {
                width: 0.,
                ..stroke.clone()
            }
        ));
    }

    #[test]
    fn point_at_length_walks_the_path() {
        use super::point_at_length;

        // A 100-unit horizontal line.
        let line = geometry::line(0., 5., 100., 5.);
        assert_eq!(point_at_length(&line, 0.), Some(Point::new(0., 5.)));
        assert_eq!(point_at_length(&line, 25.), Some(Point::new(25., 5.)));
        assert_eq!(point_at_length(&line, 100.), Some(Point::new(100., 5.)));
        // Out of range clamps to the ends rather than failing.
        assert_eq!(point_at_length(&line, -10.), Some(Point::new(0., 5.)));
        assert_eq!(point_at_length(&line, 500.), Some(Point::new(100., 5.)));

        // Across a corner: 10 right then 10 down, so 15 is halfway down.
        let corner = geometry::polygon(&[(0., 0.), (10., 0.), (10., 10.)], false).expect("renders");
        let at = point_at_length(&corner, 15.).expect("on the path");
        assert!((at.x - 10.).abs() < 1e-6 && (at.y - 5.).abs() < 1e-6, "got {at:?}");
    }

    #[test]
    fn pointer_events_maps_onto_regions() {
        let painted = |events| regions_for(events, true, true, true);
        // `auto` behaves as `visiblePainted` on SVG content.
        assert_eq!(painted(PointerEvents::Auto), HitRegions::PAINTED);
        assert_eq!(painted(PointerEvents::VisiblePainted), HitRegions::PAINTED);
        assert_eq!(painted(PointerEvents::None), HitRegions::NONE);

        // The fill/stroke split.
        assert_eq!(
            painted(PointerEvents::VisibleFill),
            HitRegions { fill: true, stroke: false }
        );
        assert_eq!(
            painted(PointerEvents::VisibleStroke),
            HitRegions { fill: false, stroke: true }
        );

        // `visibility: hidden` kills the `visible*` values but not the rest.
        assert_eq!(regions_for(PointerEvents::VisiblePainted, false, true, true), HitRegions::NONE);
        assert_eq!(regions_for(PointerEvents::Visible, false, true, true), HitRegions::NONE);
        assert_eq!(regions_for(PointerEvents::Painted, false, true, true), HitRegions::PAINTED);
        assert_eq!(regions_for(PointerEvents::All, false, true, true), HitRegions::PAINTED);

        // The `*painted` values need actual paint; `all`/`fill`/`stroke` do
        // not, which is what makes an unpainted <rect> usable as a target.
        assert_eq!(regions_for(PointerEvents::Auto, true, false, false), HitRegions::NONE);
        assert_eq!(regions_for(PointerEvents::All, true, false, false), HitRegions::PAINTED);
        assert_eq!(
            regions_for(PointerEvents::Visible, true, false, false),
            HitRegions::PAINTED
        );
        // `painted` with only a stroke exposes only the stroke.
        assert_eq!(
            regions_for(PointerEvents::Painted, true, false, true),
            HitRegions { fill: false, stroke: true }
        );
    }

    #[test]
    fn regions_can_be_restricted() {
        let scene = tree(vec![SVGNode::Shape(SVGShape {
            path: geometry::rect(0., 0., 10., 10., None, None).expect("renders"),
            transform: Affine::IDENTITY,
            opacity: 1.,
            fill: Some((Paint::Color(RED), FillRule::NonZero)),
            stroke: Some(Stroke {
                paint: Paint::Color(RED),
                width: 4.,
                ..Default::default()
            }),
            clip: None,
        })]);
        let fill_only = HitRegions {
            fill: true,
            stroke: false,
        };
        let stroke_only = HitRegions {
            fill: false,
            stroke: true,
        };
        // The centre is fill but not stroke.
        assert_eq!(hit_test(&scene, Point::new(5., 5.), fill_only), Some(0));
        assert_eq!(hit_test(&scene, Point::new(5., 5.), stroke_only), None);
        // Just outside the edge is stroke but not fill.
        assert_eq!(hit_test(&scene, Point::new(-1., 5.), stroke_only), Some(0));
        assert_eq!(hit_test(&scene, Point::new(-1., 5.), fill_only), None);
        // `pointer-events: none` never hits.
        assert_eq!(hit_test(&scene, Point::new(5., 5.), HitRegions::NONE), None);
    }
}
