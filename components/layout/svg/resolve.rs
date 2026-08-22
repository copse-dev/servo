/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Computed styles and attributes to the plain numbers [`super::geometry`] and
//! [`super::paint`] work in.
//!
//! Most of the geometry arrives through the cascade rather than off the
//! element: `SVGElement::synthesize_presentational_hints` maps `x`, `y`, `cx`,
//! `cy`, `r`, `rx`, `ry`, `width`, `height` and `d` onto real CSS longhands, so
//! selector-driven overrides and inheritance are already applied by the time
//! layout looks. The exceptions are `<line>`, `<polyline>` and `<polygon>`,
//! whose `x1`/`y1`/`x2`/`y2`/`points` are not CSS properties in SVG 2 and so
//! have to be read from the attributes.

use web_atoms::{LocalName, local_name, ns};
use kurbo::{Affine, BezPath};
use layout_api::{LayoutElement as _, LayoutNode as _};
use style::color::{AbsoluteColor, ColorSpace};
use style::computed_values::stroke_linecap::T as StrokeLinecap;
use style::computed_values::stroke_linejoin::T as StrokeLinejoin;
use style::computed_values::pointer_events::T as StyloPointerEvents;
use style::computed_values::visibility::T as Visibility;
use style::properties::ComputedValues;
use style::values::computed::{DProperty, Length, LengthPercentage};
use style::values::generics::NonNegative;
use style::values::generics::basic_shape::{
    ArcSweep, CommandEndPoint, ControlPoint, FillRule as StyloFillRule, GenericClipPath,
    GenericShapeCommand,
};
use style::values::generics::length::{GenericLengthPercentageOrAuto, GenericSize};
use style::url::ComputedUrl;
use style::values::generics::svg::{SVGLength, SVGPaintKind, SVGStrokeDashArray};

use super::geometry::{self, PathSegment};
use super::hittest::PointerEvents;
use super::paint::{FillRule, LineCap, LineJoin, Paint, PercentageBasis, Rgba, Stroke};
use super::paint::GradientUnits;
use super::pservers::PaintServers;
use super::transform::parse_transform_list;
use script::layout_dom::ServoLayoutElement;

/// Whether this element paints a shape, and if so its outline in the local
/// user space (before this element's own `transform`).
///
/// `None` covers both "not a shape" (`<g>`, `<defs>`, unknown elements) and
/// "a shape that is degenerate and so renders nothing".
pub(crate) fn shape(
    element: ServoLayoutElement<'_>,
    style: &ComputedValues,
    basis: PercentageBasis,
) -> Option<BezPath> {
    let svg = style.get_svg();
    let x = || resolve(&svg.x, basis.width);
    let y = || resolve(&svg.y, basis.height);
    let cx = || resolve(&svg.cx, basis.width);
    let cy = || resolve(&svg.cy, basis.height);

    match element.local_name() {
        name if *name == local_name!("rect") => geometry::rect(
            x(),
            y(),
            resolve_size(&style.get_position().width, basis.width),
            resolve_size(&style.get_position().height, basis.height),
            resolve_auto(&svg.rx, basis.width),
            resolve_auto(&svg.ry, basis.height),
        ),
        name if *name == local_name!("circle") => {
            geometry::circle(cx(), cy(), resolve(&svg.r.0, basis.diagonal))
        },
        name if *name == local_name!("ellipse") => geometry::ellipse(
            cx(),
            cy(),
            resolve_auto(&svg.rx, basis.width),
            resolve_auto(&svg.ry, basis.height),
        ),
        name if *name == local_name!("line") => Some(geometry::line(
            attribute_number(element, &local_name!("x1")),
            attribute_number(element, &local_name!("y1")),
            attribute_number(element, &local_name!("x2")),
            attribute_number(element, &local_name!("y2")),
        )),
        name if *name == local_name!("polyline") || *name == local_name!("polygon") => {
            let points = element
                .attribute_as_str(&ns!(), &local_name!("points"))
                .map(geometry::parse_points)
                .unwrap_or_default();
            geometry::polygon(&points, *name == local_name!("polygon"))
        },
        name if *name == local_name!("path") => match &svg.d {
            DProperty::None => None,
            DProperty::Path(data) => geometry::path(&path_segments(data)),
        },
        _ => None,
    }
}

/// The element's own transform.
///
/// SVG 2 makes `transform` a presentation attribute for the CSS `transform`
/// property, so the property wins where both are present. Servo does not
/// synthesize that hint (see [`super::transform`]), so the two sources are
/// consulted in cascade order by hand: the computed property first, falling
/// back to parsing the attribute.
///
/// A malformed attribute yields the identity rather than dropping the element,
/// which is what the spec asks for.
pub(crate) fn transform(
    element: ServoLayoutElement<'_>,
    style: &ComputedValues,
    basis: PercentageBasis,
) -> Affine {
    let box_style = style.get_box();
    let computed = &box_style.transform;
    if !computed.0.is_empty() {
        // A transform needing a reference box (percentage translations) or a
        // third dimension has no meaning here, so those fall through to the
        // attribute rather than being applied wrongly.
        if let Ok((matrix, is_3d)) = computed.to_transform_3d_matrix(None) &&
            !is_3d
        {
            let matrix = Affine::new([
                matrix.m11 as f64,
                matrix.m12 as f64,
                matrix.m21 as f64,
                matrix.m22 as f64,
                matrix.m41 as f64,
                matrix.m42 as f64,
            ]);
            // Unlike the attribute, the CSS property rotates and scales about
            // `transform-origin`. Its initial value is 50% 50%, and SVG's
            // reference box is the nearest viewport (`transform-box:
            // view-box`, which is already the initial value), so percentages
            // resolve against the viewBox. Ignoring this is not a subtle
            // error: an animated `rotate()` swings the element around the
            // viewport corner and straight off the canvas.
            let origin = &box_style.transform_origin;
            let x = resolve(&origin.horizontal, basis.width);
            let y = resolve(&origin.vertical, basis.height);
            return Affine::translate((x, y)) * matrix * Affine::translate((-x, -y));
        }
    }
    // The `transform` attribute is defined about the origin, whatever
    // `transform-origin` says.
    element
        .attribute_as_str(&ns!(), &local_name!("transform"))
        .and_then(parse_transform_list)
        .unwrap_or(Affine::IDENTITY)
}

pub(crate) fn is_visible(style: &ComputedValues) -> bool {
    // `display` is deliberately not consulted: Servo computes `display: none`
    // for every element inside an `<svg>` subtree, because on the
    // rasterization path they generate no boxes. That says nothing about
    // author intent, and honoring it here would hide every shape.
    style.get_inherited_box().visibility == Visibility::Visible
}

pub(crate) fn opacity(style: &ComputedValues) -> f32 {
    style.get_effects().opacity.clamp(0., 1.)
}

/// The resolved `fill` paint and winding rule.
pub(crate) fn fill(
    style: &ComputedValues,
    current_color: &AbsoluteColor,
    paint_servers: &PaintServers<'_>,
) -> (Paint, FillRule) {
    let svg = style.get_inherited_svg();
    let paint = paint_kind(&svg.fill.kind, current_color, paint_servers)
        .multiply_alpha(opacity_value(&svg.fill_opacity));
    let rule = match svg.fill_rule {
        StyloFillRule::Nonzero => FillRule::NonZero,
        StyloFillRule::Evenodd => FillRule::EvenOdd,
    };
    (paint, rule)
}

/// The resolved `stroke`, with every length already in user units.
pub(crate) fn stroke(
    style: &ComputedValues,
    current_color: &AbsoluteColor,
    basis: PercentageBasis,
    paint_servers: &PaintServers<'_>,
) -> Stroke {
    let svg = style.get_inherited_svg();
    let paint = paint_kind(&svg.stroke.kind, current_color, paint_servers)
        .multiply_alpha(opacity_value(&svg.stroke_opacity));

    let dash_array = match &svg.stroke_dasharray {
        // `context-value` is a Gecko-only extension for marker content.
        SVGStrokeDashArray::ContextValue => Vec::new(),
        SVGStrokeDashArray::Values(values) => super::paint::normalize_dash_array(
            &values
                .iter()
                .map(|value| resolve(&value.0, basis.diagonal))
                .collect::<Vec<_>>(),
        ),
    };

    Stroke {
        paint,
        width: svg_length(&svg.stroke_width, basis.diagonal, 1.),
        line_cap: match svg.stroke_linecap {
            StrokeLinecap::Butt => LineCap::Butt,
            StrokeLinecap::Round => LineCap::Round,
            StrokeLinecap::Square => LineCap::Square,
        },
        line_join: match svg.stroke_linejoin {
            StrokeLinejoin::Miter => LineJoin::Miter,
            StrokeLinejoin::Round => LineJoin::Round,
            StrokeLinejoin::Bevel => LineJoin::Bevel,
        },
        miter_limit: svg.stroke_miterlimit.0 as f64,
        dash_array,
        dash_offset: svg_length(&svg.stroke_dashoffset, basis.diagonal, 0.),
    }
}

/// A paint source, or `None` when nothing should be painted.
///
/// A paint server reference resolves to `None` rather than to the fallback or
/// to black: gradients and patterns are not implemented yet, and painting a
/// gradient-filled shape solid black would look far more broken than leaving
/// it unpainted.
fn paint_kind(
    kind: &SVGPaintKind<style::values::computed::Color, style::values::computed::url::ComputedUrl>,
    current_color: &AbsoluteColor,
    paint_servers: &PaintServers<'_>,
) -> Paint {
    match kind {
        SVGPaintKind::None => Paint::None,
        SVGPaintKind::Color(color) => {
            Paint::Color(to_rgba(&color.resolve_to_absolute(current_color)))
        },
        // An unresolvable reference — a missing id, or a `<pattern>`, which is
        // not implemented — paints nothing rather than black, so the shape
        // goes missing instead of turning into a solid blob.
        // A valid computed url is absolutized against the document base, so
        // only its fragment identifies the paint server. An invalid one keeps
        // the author's original string, which still carries the fragment.
        SVGPaintKind::PaintServer(url) => {
            let text = match url {
                ComputedUrl::Valid(url) => url.as_str(),
                ComputedUrl::Invalid(text) => text.as_str(),
            };
            paint_servers
                .lookup(text)
                .map_or(Paint::None, Paint::Gradient)
        },
        // Gecko-only, and only meaningful inside marker content.
        SVGPaintKind::ContextFill | SVGPaintKind::ContextStroke => Paint::None,
    }
}

fn opacity_value(opacity: &style::values::computed::SVGOpacity) -> f32 {
    match opacity {
        style::values::generics::svg::SVGOpacity::Opacity(value) => *value,
        _ => 1.,
    }
}

pub(crate) fn to_rgba(color: &AbsoluteColor) -> Rgba {
    let srgb = color.to_color_space(ColorSpace::Srgb);
    let channel = |value: f32| (value.clamp(0., 1.) * 255.).round() as u8;
    Rgba {
        red: channel(srgb.components.0),
        green: channel(srgb.components.1),
        blue: channel(srgb.components.2),
        alpha: channel(srgb.alpha),
    }
}

fn resolve(length: &LengthPercentage, basis: f64) -> f64 {
    length.resolve(Length::new(basis as f32)).px() as f64
}

/// `width`/`height` on `<rect>` and `<image>`, where SVG 2 defines `auto` as 0.
fn resolve_size(size: &GenericSize<NonNegative<LengthPercentage>>, basis: f64) -> f64 {
    match size {
        GenericSize::LengthPercentage(length) => resolve(&length.0, basis),
        _ => 0.,
    }
}

/// `rx`/`ry`, where `auto` is meaningful and so survives as `None`.
fn resolve_auto(
    value: &GenericLengthPercentageOrAuto<NonNegative<LengthPercentage>>,
    basis: f64,
) -> Option<f64> {
    match value {
        GenericLengthPercentageOrAuto::Auto => None,
        GenericLengthPercentageOrAuto::LengthPercentage(length) => Some(resolve(&length.0, basis)),
    }
}

fn svg_length<L>(length: &SVGLength<L>, basis: f64, context_value: f64) -> f64
where
    L: AsLengthPercentage,
{
    match length {
        SVGLength::LengthPercentage(value) => resolve(value.as_length_percentage(), basis),
        SVGLength::ContextValue => context_value,
    }
}

/// Lets `svg_length` accept both `SVGLength` (plain) and `SVGWidth`
/// (non-negative) without duplicating the match.
trait AsLengthPercentage {
    fn as_length_percentage(&self) -> &LengthPercentage;
}

impl AsLengthPercentage for LengthPercentage {
    fn as_length_percentage(&self) -> &LengthPercentage {
        self
    }
}

impl AsLengthPercentage for NonNegative<LengthPercentage> {
    fn as_length_percentage(&self) -> &LengthPercentage {
        &self.0
    }
}

/// The `pathLength` attribute, if it is a valid number.
///
/// Not a CSS property in SVG 2, so it comes off the element rather than the
/// cascade.
pub(crate) fn path_length(element: ServoLayoutElement<'_>) -> Option<f64> {
    element
        .attribute_as_str(&ns!(), &local_name!("pathLength"))
        .and_then(|value| {
            let mut parser = super::number::NumberListParser::new(value);
            let number = parser.next_number()?;
            parser.at_end().then_some(number as f64)
        })
}

/// A bare number attribute, defaulting to 0 as SVG's geometry attributes do.
fn attribute_number(element: ServoLayoutElement<'_>, name: &LocalName) -> f64 {
    element
        .attribute_as_str(&ns!(), name)
        .and_then(|value| {
            let mut parser = super::number::NumberListParser::new(value);
            let number = parser.next_number()?;
            parser.at_end().then_some(number as f64)
        })
        .unwrap_or(0.)
}

/// Converts stylo's path data into [`PathSegment`]s.
///
/// `normalize(true)` makes every command absolute and reduces the set to
/// M/L/C/A/Z, so only five variants have to be handled here; the relative
/// forms, `H`/`V` and the smooth curves are all folded away by stylo.
fn path_segments(data: &style::values::specified::svg_path::SVGPathData) -> Vec<PathSegment> {
    let normalized = data.normalize(true);
    let point = |end: &CommandEndPoint<
        style::values::specified::svg_path::SVGPathPosition,
        f32,
    >| match end {
        CommandEndPoint::ToPosition(position) => {
            (position.horizontal as f64, position.vertical as f64)
        },
        // Unreachable after normalization, but a wrong coordinate is worse
        // than a dropped one, so fall back to the origin rather than guess.
        CommandEndPoint::ByCoordinate(_) => (0., 0.),
    };
    let control = |value: &ControlPoint<
        style::values::specified::svg_path::SVGPathPosition,
        f32,
    >| match value {
        ControlPoint::Absolute(position) => (position.horizontal as f64, position.vertical as f64),
        ControlPoint::Relative(_) => (0., 0.),
    };

    normalized
        .commands()
        .iter()
        .filter_map(|command| match command {
            GenericShapeCommand::Move { point: end } => Some(PathSegment::MoveTo {
                point: point(end),
            }),
            GenericShapeCommand::Line { point: end } => Some(PathSegment::LineTo {
                point: point(end),
            }),
            GenericShapeCommand::CubicCurve {
                point: end,
                control1,
                control2,
            } => Some(PathSegment::CurveTo {
                control1: control(control1),
                control2: control(control2),
                point: point(end),
            }),
            GenericShapeCommand::Arc {
                point: end,
                radii,
                arc_sweep,
                arc_size,
                rotate,
            } => Some(PathSegment::ArcTo {
                radii: (
                    radii.rx as f64,
                    radii.ry.clone().into_rust().unwrap_or(radii.rx) as f64,
                ),
                x_rotation: *rotate as f64,
                large_arc: *arc_size == style::values::generics::basic_shape::ArcSize::Large,
                sweep: *arc_sweep == ArcSweep::Cw,
                point: point(end),
            }),
            GenericShapeCommand::Close => Some(PathSegment::ClosePath),
            // Removed by `normalize(true)`.
            _ => None,
        })
        .collect()
}

/// stylo's `pointer-events` to the local mirror in [`super::hittest`].
///
/// The SVG keywords only exist with `stylo-0002` applied; upstream stylo gates
/// all of them behind `#[cfg(feature = "gecko")]`.
pub(crate) fn pointer_events(style: &ComputedValues) -> PointerEvents {
    match style.get_inherited_ui().pointer_events {
        StyloPointerEvents::Auto => PointerEvents::Auto,
        StyloPointerEvents::None => PointerEvents::None,
        StyloPointerEvents::Visiblepainted => PointerEvents::VisiblePainted,
        StyloPointerEvents::Visiblefill => PointerEvents::VisibleFill,
        StyloPointerEvents::Visiblestroke => PointerEvents::VisibleStroke,
        StyloPointerEvents::Visible => PointerEvents::Visible,
        StyloPointerEvents::Painted => PointerEvents::Painted,
        StyloPointerEvents::Fill => PointerEvents::Fill,
        StyloPointerEvents::Stroke => PointerEvents::Stroke,
        StyloPointerEvents::All => PointerEvents::All,
    }
}

/// The clip path for an element, in that element's own coordinates.
///
/// Only `clip-path: url(#id)` referencing a `<clipPath>` is handled; the CSS
/// basic shapes (`circle()`, `inset()`, …) are a separate feature and resolve
/// to no clip rather than a wrong one.
///
/// A reference that does not resolve means *no clip*, not a hidden element:
/// <https://drafts.fxtf.org/css-masking-1/#the-clip-path> says an invalid
/// reference makes the property be ignored. WPT's
/// `css-masking/clip-path/reference-nonexisting-existing-local.html` pins this
/// down — its reference rendering is the unclipped element. SVG 1.1 treated it
/// as an error that suppressed rendering, so it is an easy thing to get
/// backwards, and getting it backwards silently hides content.
pub(crate) fn clip_path(
    style: &ComputedValues,
    paint_servers: &PaintServers<'_>,
    basis: PercentageBasis,
    bounds: kurbo::Rect,
) -> Option<ClipResolution> {
    let url = match &style.get_svg().clip_path {
        GenericClipPath::None => return None,
        GenericClipPath::Url(url) => url,
        // A basic shape or a reference box; not implemented.
        _ => return None,
    };
    let text = match url {
        ComputedUrl::Valid(url) => url.as_str(),
        ComputedUrl::Invalid(text) => text.as_str(),
    };
    let definition = paint_servers.clip_path(text)?;

    // A clipPath's own children are shapes; their union is the clip region.
    let mut union: Option<kurbo::BezPath> = None;
    for child in definition.node.dom_children() {
        let Some(element) = child.as_element() else {
            continue;
        };
        let Some(child_style) = super::tree::primary_style(element) else {
            continue;
        };
        let Some(path) = shape(element, &child_style, basis) else {
            continue;
        };
        let path = transform(element, &child_style, basis) * path;
        match &mut union {
            Some(existing) => existing.extend(path),
            None => union = Some(path),
        }
    }
    let union = union?;

    Some(ClipResolution::Path(match definition.units {
        GradientUnits::UserSpaceOnUse => union,
        // In objectBoundingBox units the clip is expressed as fractions of the
        // clipped element's own bounds. A shape with no extent has nothing to
        // map onto, and an empty clip region hides it — which is right here,
        // unlike the unresolvable-reference case above.
        GradientUnits::ObjectBoundingBox => match super::paint::bounding_box_transform(bounds) {
            Some(transform) => transform * union,
            None => return Some(ClipResolution::ClipEverything),
        },
    }))
}

/// What a `clip-path` resolved to.
pub(crate) enum ClipResolution {
    Path(kurbo::BezPath),
    /// An unresolvable reference, which hides the element entirely.
    ClipEverything,
}

/// A `<foreignObject>`'s rectangle, from the same geometry properties
/// `<image>` uses.
pub(crate) fn foreign_object_rect(
    style: &ComputedValues,
    basis: PercentageBasis,
) -> kurbo::Rect {
    let svg = style.get_svg();
    let position = style.get_position();
    let x = resolve(&svg.x, basis.width);
    let y = resolve(&svg.y, basis.height);
    let width = resolve_size(&position.width, basis.width);
    let height = resolve_size(&position.height, basis.height);
    kurbo::Rect::new(x, y, x + width, y + height)
}

/// The three vertex-marker references, resolved against the collected
/// definitions. Indexed start, mid, end.
pub(crate) fn markers<'dom>(
    style: &ComputedValues,
    paint_servers: &PaintServers<'dom>,
) -> [Option<super::pservers::MarkerDef<'dom>>; 3] {
    use style::values::generics::url::UrlOrNone;

    let svg = style.get_inherited_svg();
    let resolve_one = |value: &style::values::computed::url::UrlOrNone| match value {
        UrlOrNone::None => None,
        UrlOrNone::Url(url) => {
            let text = match url {
                ComputedUrl::Valid(url) => url.as_str(),
                ComputedUrl::Invalid(text) => text.as_str(),
            };
            paint_servers.marker(text)
        },
    };
    [
        resolve_one(&svg.marker_start),
        resolve_one(&svg.marker_mid),
        resolve_one(&svg.marker_end),
    ]
}
