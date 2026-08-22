/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Painting an [`SVGTree`] with `vello_cpu`.
//!
//! This follows `components/canvas/vello_cpu_backend.rs`: build `kurbo` paths,
//! set a paint, fill or stroke, then render into a `Pixmap`. Servo already
//! made the path-rendering decision when canvas landed, so there is no
//! rasterizer to write and no tessellation to do.
//!
//! Like [`super::scene`], this takes no stylo or DOM types, which is what lets
//! it be tested against actual pixels rather than against a trace.

use kurbo::{Affine, Cap, Join, Point, Shape as _, Stroke as KurboStroke};
use vello_cpu::peniko::color::{AlphaColor, Srgb};
use vello_cpu::peniko::{BlendMode, Fill};
use vello_cpu::peniko;
use vello_cpu::{PaintType, Pixmap, RenderContext, RenderMode, Resources};

use super::paint::{
    self, FillRule, Gradient, GradientGeometry, GradientUnits, LineCap, LineJoin, Paint, Rgba,
    SpreadMethod, Stroke,
};
use super::scene::{SVGGroup, SVGNode, SVGShape, SVGTextRun, SVGTree};

/// Paints a tree into a new pixmap of `width` x `height` device pixels.
///
/// `base` maps the tree's own coordinates — SVG user space — onto device
/// pixels. It carries both the viewport's `viewBox`/`preserveAspectRatio`
/// transform, which depends on the element's used size and so is not known
/// when the tree is built, and the device pixel ratio. The pixmap starts fully
/// transparent: an SVG has no background of its own.
pub(crate) fn render(tree: &SVGTree, width: u16, height: u16, base: Affine) -> Pixmap {
    let mut context = RenderContext::new(width, height);
    let mut resources = Resources::new();
    let mut pixmap = Pixmap::new(width, height);

    paint_group(&mut context, &mut resources, &tree.root, base);

    context.flush();
    context.render_to_pixmap(&mut resources, &mut pixmap);
    pixmap
}

fn paint_group(
    context: &mut RenderContext,
    resources: &mut Resources,
    group: &SVGGroup,
    parent_transform: Affine,
) {
    let transform = parent_transform * group.transform;

    // Group opacity composites the group as a whole, so it needs a layer:
    // applying it per child would let overlapping siblings show through each
    // other. A clip needs one too. A plain opaque group pays for neither.
    let needs_layer = group.opacity < 1. || group.clip.is_some();
    if needs_layer {
        context.set_transform(transform);
        context.push_layer(
            group.clip.as_ref(),
            Some(BlendMode::default()),
            Some(group.opacity),
            None,
            None,
        );
    }

    for child in &group.children {
        match child {
            SVGNode::Group(child) => paint_group(context, resources, child, transform),
            SVGNode::Shape(shape) => paint_shape(context, shape, transform),
            SVGNode::Text(text) => paint_text(context, resources, text, transform),
        }
    }

    if needs_layer {
        context.pop_layer();
    }
}

fn paint_text(
    context: &mut RenderContext,
    resources: &mut Resources,
    text: &SVGTextRun,
    parent_transform: Affine,
) {
    let Some((paint, rule)) = &text.fill else {
        return;
    };
    let transform = parent_transform * text.transform;
    context.set_transform(transform);

    let needs_layer = text.clip.is_some();
    if needs_layer {
        context.push_layer(
            text.clip.as_ref(),
            Some(BlendMode::default()),
            Some(text.opacity),
            None,
            None,
        );
    }
    let alpha = if needs_layer { 1. } else { text.opacity };

    if let Some((paint, _)) = to_paint(&paint.clone().multiply_alpha(alpha), text.run.bounds()) {
        context.set_fill_rule(match rule {
            FillRule::NonZero => Fill::NonZero,
            FillRule::EvenOdd => Fill::EvenOdd,
        });
        text.run.paint(context, resources, paint);
    }

    if needs_layer {
        context.pop_layer();
    }
}

fn paint_shape(context: &mut RenderContext, shape: &SVGShape, parent_transform: Affine) {
    let transform = parent_transform * shape.transform;
    context.set_transform(transform);

    // Element opacity is a group-like effect too: a shape with both a fill and
    // a stroke must composite them together before applying it, or the stroke
    // shows through its own translucent fill where they overlap. A clip also
    // needs a layer.
    let needs_layer = (shape.opacity < 1. && shape.fill.is_some() && shape.stroke.is_some()) ||
        shape.clip.is_some();
    if needs_layer {
        context.push_layer(
            shape.clip.as_ref(),
            Some(BlendMode::default()),
            Some(shape.opacity),
            None,
            None,
        );
    }
    // Without a layer the opacity folds into each paint's alpha.
    let alpha = if needs_layer { 1. } else { shape.opacity };
    // The clip is in the shape's own space, which `set_transform` above
    // established, so it needs no mapping of its own.

    // A gradient in `objectBoundingBox` units is defined against the shape's
    // own bounds, so they have to be measured before either paint is built.
    let bounds = shape.path.bounding_box();

    if let Some((paint, rule)) = &shape.fill &&
        let Some((paint, paint_transform)) = to_paint(&paint.clone().multiply_alpha(alpha), bounds)
    {
        context.set_fill_rule(match rule {
            FillRule::NonZero => Fill::NonZero,
            FillRule::EvenOdd => Fill::EvenOdd,
        });
        context.set_paint(paint);
        apply_paint_transform(context, paint_transform);
        context.fill_path(&shape.path);
        context.reset_paint_transform();
    }

    if let Some(stroke) = &shape.stroke &&
        let Some((paint, paint_transform)) =
            to_paint(&stroke.paint.clone().multiply_alpha(alpha), bounds)
    {
        context.set_stroke(to_kurbo_stroke(stroke));
        context.set_paint(paint);
        apply_paint_transform(context, paint_transform);
        context.stroke_path(&shape.path);
        context.reset_paint_transform();
    }

    if needs_layer {
        context.pop_layer();
    }
}

fn apply_paint_transform(context: &mut RenderContext, transform: Option<Affine>) {
    match transform {
        Some(transform) => context.set_paint_transform(transform),
        None => context.reset_paint_transform(),
    }
}

fn to_alpha_color(color: Rgba) -> AlphaColor<Srgb> {
    AlphaColor::from_rgba8(color.red, color.green, color.blue, color.alpha)
}

/// A resolved [`Paint`] as something `vello_cpu` can paint with, or `None`
/// when it would put no pixels down.
///
/// `bounds` is the shape's own bounding box, needed for the default
/// `objectBoundingBox` gradient units.
fn to_paint(paint: &Paint, bounds: kurbo::Rect) -> Option<(PaintType, Option<Affine>)> {
    match paint {
        Paint::None => None,
        Paint::Color(color) => {
            (!color.is_invisible()).then(|| (to_alpha_color(*color).into(), None))
        },
        Paint::Gradient(gradient) => to_gradient(gradient, bounds),
    }
}

fn to_gradient(
    gradient: &Gradient,
    bounds: kurbo::Rect,
) -> Option<(PaintType, Option<Affine>)> {
    let stops = paint::normalize_stops(&gradient.stops)?;
    // One stop is a solid colour, not a gradient; peniko would be within its
    // rights to reject the degenerate ramp.
    if stops.len() == 1 {
        let color = stops[0].color;
        return (!color.is_invisible()).then(|| (to_alpha_color(color).into(), None));
    }

    // In `objectBoundingBox` units the coordinates are fractions of the
    // shape's bounds, expressed as an extra transform rather than by scaling
    // the coordinates, so a non-uniform box skews the gradient as it should.
    let units_transform = match gradient.units {
        GradientUnits::UserSpaceOnUse => Affine::IDENTITY,
        GradientUnits::ObjectBoundingBox => paint::bounding_box_transform(bounds)?,
    };

    let mut built = match gradient.geometry {
        GradientGeometry::Linear { x1, y1, x2, y2 } => {
            peniko::Gradient::new_linear(Point::new(x1, y1), Point::new(x2, y2))
        },
        GradientGeometry::Radial {
            cx,
            cy,
            r,
            fx,
            fy,
            fr,
        } => peniko::Gradient::new_two_point_radial(
            Point::new(fx, fy),
            fr as f32,
            Point::new(cx, cy),
            r as f32,
        ),
    };
    built.extend = match gradient.spread {
        SpreadMethod::Pad => peniko::Extend::Pad,
        SpreadMethod::Reflect => peniko::Extend::Reflect,
        SpreadMethod::Repeat => peniko::Extend::Repeat,
    };
    built.stops = peniko::ColorStops(
        stops
            .iter()
            .map(|stop| peniko::ColorStop {
                offset: stop.offset,
                color: to_alpha_color(stop.color).into(),
            })
            .collect(),
    );

    // peniko's gradient carries no transform of its own, so the units mapping
    // and `gradientTransform` are handed to the context as a paint transform.
    Some((
        PaintType::Gradient(built),
        Some(units_transform * gradient.transform),
    ))
}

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
        dash_pattern: stroke.dash_array.iter().copied().collect(),
        dash_offset: stroke.dash_offset,
    }
}

/// Silences an unused-import warning until the delivery path picks a render
/// mode; `RenderMode` is part of the API this module will need.
#[expect(dead_code)]
fn render_mode_placeholder(_: RenderMode) {}

#[cfg(test)]
mod test {
    use kurbo::Affine;

    use super::render;
    use crate::svg::geometry;
    use crate::svg::paint::{FillRule, Rgba, Stroke, Paint};
    use crate::svg::scene::{SVGGroup, SVGNode, SVGShape, SVGTree};

    const RED: Rgba = Rgba {
        red: 255,
        green: 0,
        blue: 0,
        alpha: 255,
    };
    const BLUE: Rgba = Rgba {
        red: 0,
        green: 0,
        blue: 255,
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

    fn filled_rect(x: f64, y: f64, w: f64, h: f64, color: Rgba) -> SVGNode {
        SVGNode::Shape(SVGShape {
            path: geometry::rect(x, y, w, h, None, None).expect("renders"),
            transform: Affine::IDENTITY,
            opacity: 1.,
            fill: Some((Paint::Color(color), FillRule::NonZero)),
            stroke: None,
            clip: None,
        })
    }

    /// Un-premultiplied RGBA at a pixel.
    fn pixel(pixmap: &vello_cpu::Pixmap, x: u16, y: u16) -> (u8, u8, u8, u8) {
        let premultiplied = pixmap.data()[(y as usize) * (pixmap.width() as usize) + x as usize];
        let alpha = premultiplied.a;
        let unpremultiply = |channel: u8| match alpha {
            0 => 0,
            _ => ((channel as u32 * 255 + alpha as u32 / 2) / alpha as u32).min(255) as u8,
        };
        (
            unpremultiply(premultiplied.r),
            unpremultiply(premultiplied.g),
            unpremultiply(premultiplied.b),
            alpha,
        )
    }

    #[test]
    fn an_empty_tree_paints_nothing() {
        let pixmap = render(&tree(vec![]), 8, 8, Affine::IDENTITY);
        assert!(pixmap.data().iter().all(|pixel| pixel.a == 0));
    }

    #[test]
    fn a_filled_rect_lands_where_it_should() {
        let pixmap = render(&tree(vec![filled_rect(2., 2., 4., 4., RED)]), 8, 8, Affine::IDENTITY);
        // Inside the rect.
        assert_eq!(pixel(&pixmap, 3, 3), (255, 0, 0, 255));
        assert_eq!(pixel(&pixmap, 5, 5), (255, 0, 0, 255));
        // Outside it, on every side.
        assert_eq!(pixel(&pixmap, 1, 3).3, 0);
        assert_eq!(pixel(&pixmap, 6, 3).3, 0);
        assert_eq!(pixel(&pixmap, 3, 1).3, 0);
        assert_eq!(pixel(&pixmap, 3, 6).3, 0);
    }

    #[test]
    fn the_device_scale_scales_the_scene() {
        // The same 2x2 rect at 2x covers 4x4 device pixels.
        let scene = tree(vec![filled_rect(0., 0., 2., 2., RED)]);
        let pixmap = render(&scene, 8, 8, Affine::scale(2.));
        assert_eq!(pixel(&pixmap, 3, 3), (255, 0, 0, 255));
        assert_eq!(pixel(&pixmap, 4, 4).3, 0);
    }

    #[test]
    fn later_siblings_paint_over_earlier_ones() {
        let pixmap = render(
            &tree(vec![
                filled_rect(0., 0., 8., 8., RED),
                filled_rect(0., 0., 4., 4., BLUE),
            ]),
            8,
            8,
            Affine::IDENTITY,
        );
        assert_eq!(pixel(&pixmap, 1, 1), (0, 0, 255, 255));
        assert_eq!(pixel(&pixmap, 6, 6), (255, 0, 0, 255));
    }

    #[test]
    fn shape_transforms_compose_with_group_transforms() {
        let mut shape = match filled_rect(0., 0., 2., 2., RED) {
            SVGNode::Shape(shape) => shape,
            _ => unreachable!(),
        };
        shape.transform = Affine::translate((2., 0.));
        let scene = SVGTree {
            root: SVGGroup {
                transform: Affine::translate((0., 4.)),
                opacity: 1.,
                clip: None,
                children: vec![SVGNode::Shape(shape)],
            },
        };
        let pixmap = render(&scene, 8, 8, Affine::IDENTITY);
        // Translated 2 right by the shape and 4 down by the group.
        assert_eq!(pixel(&pixmap, 3, 5), (255, 0, 0, 255));
        assert_eq!(pixel(&pixmap, 1, 1).3, 0);
    }

    #[test]
    fn group_opacity_composites_the_group_as_a_unit() {
        // Two overlapping opaque rects in a 50%-opacity group. In the overlap
        // the result must be 50% of the *top* rect, not 50% twice over: if
        // opacity were applied per shape the lower one would show through.
        let scene = SVGTree {
            root: SVGGroup {
                transform: Affine::IDENTITY,
                opacity: 0.5,
                clip: None,
                children: vec![
                    filled_rect(0., 0., 8., 8., RED),
                    filled_rect(0., 0., 8., 8., BLUE),
                ],
            },
        };
        let pixmap = render(&scene, 8, 8, Affine::IDENTITY);
        let (red, green, blue, alpha) = pixel(&pixmap, 4, 4);
        assert_eq!(alpha, 128);
        assert_eq!((red, green), (0, 0));
        assert!(blue > 250, "overlap should be pure blue, got {blue}");
    }

    #[test]
    fn strokes_paint_outside_and_inside_the_outline() {
        let scene = tree(vec![SVGNode::Shape(SVGShape {
            path: geometry::rect(2., 2., 4., 4., None, None).expect("renders"),
            transform: Affine::IDENTITY,
            opacity: 1.,
            fill: None,
            stroke: Some(Stroke {
                paint: Paint::Color(BLUE),
                width: 2.,
                ..Default::default()
            }),
            clip: None,
        })]);
        let pixmap = render(&scene, 8, 8, Affine::IDENTITY);
        // A width-2 stroke straddles the edge, so it covers one pixel either
        // side of x=2: the interior centre stays empty.
        assert_eq!(pixel(&pixmap, 1, 4), (0, 0, 255, 255));
        assert_eq!(pixel(&pixmap, 2, 4), (0, 0, 255, 255));
        assert_eq!(pixel(&pixmap, 4, 4).3, 0);
    }

    #[test]
    fn even_odd_and_nonzero_differ_on_a_self_overlapping_path() {
        // A square with a smaller square inside it, both wound the same way.
        // Non-zero fills the hole; even-odd leaves it empty.
        let mut path = geometry::rect(0., 0., 8., 8., None, None).expect("renders");
        path.extend(geometry::rect(2., 2., 4., 4., None, None).expect("renders"));

        let with_rule = |rule| {
            render(
                &tree(vec![SVGNode::Shape(SVGShape {
                    path: path.clone(),
                    transform: Affine::IDENTITY,
                    opacity: 1.,
                    fill: Some((Paint::Color(RED), rule)),
                    stroke: None,
                    clip: None,
                })]),
                8,
                8,
                Affine::IDENTITY,
            )
        };
        assert_eq!(pixel(&with_rule(FillRule::NonZero), 4, 4).3, 255);
        assert_eq!(pixel(&with_rule(FillRule::EvenOdd), 4, 4).3, 0);
        // The outer ring is filled under both rules.
        assert_eq!(pixel(&with_rule(FillRule::EvenOdd), 1, 1).3, 255);
    }

    #[test]
    fn dashes_leave_gaps() {
        let scene = tree(vec![SVGNode::Shape(SVGShape {
            path: geometry::line(0., 4., 16., 4.),
            transform: Affine::IDENTITY,
            opacity: 1.,
            fill: None,
            stroke: Some(Stroke {
                paint: Paint::Color(RED),
                width: 2.,
                dash_array: vec![4., 4.],
                ..Default::default()
            }),
            clip: None,
        })]);
        let pixmap = render(&scene, 16, 8, Affine::IDENTITY);
        // On for [0,4), off for [4,8), on again for [8,12).
        assert_eq!(pixel(&pixmap, 1, 4).3, 255);
        assert_eq!(pixel(&pixmap, 5, 4).3, 0);
        assert_eq!(pixel(&pixmap, 9, 4).3, 255);
    }
}
