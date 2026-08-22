/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The paintable form of an SVG subtree.
//!
//! Kept free of stylo and DOM types on purpose, so that [`super::render`] --
//! the part with the most ways to be subtly wrong -- can be tested against
//! real pixels without building Servo. [`super::tree`] is the DOM walk that
//! produces these.

use std::hash::{Hash, Hasher};

use kurbo::{Affine, BezPath, PathEl, Point};

use super::paint::{FillRule, GradientGeometry, Paint, Stroke};

/// A whole `<svg>` subtree, ready to paint.
#[derive(Clone, Debug)]
pub(crate) struct SVGTree {
    pub root: SVGGroup,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SVGGroup {
    pub transform: Affine,
    pub opacity: f32,
    /// `clip-path`, already resolved into this element's own coordinates.
    pub clip: Option<BezPath>,
    pub children: Vec<SVGNode>,
}

#[derive(Clone, Debug)]
pub(crate) enum SVGNode {
    Group(SVGGroup),
    Shape(SVGShape),
    Text(SVGTextRun),
}

/// Painting a shaped text run.
///
/// A trait rather than a concrete type so this module stays free of the font
/// machinery: the shaped glyphs and their `FontRef` live in
/// [`super::text`], which is stylo- and DOM-coupled, while everything here
/// and in [`super::render`] remains testable without building Servo.
pub(crate) trait PaintText: std::fmt::Debug + Send + Sync {
    /// Paints the run at the origin of the current transform.
    fn paint(
        &self,
        context: &mut vello_cpu::RenderContext,
        resources: &mut vello_cpu::Resources,
        paint: vello_cpu::PaintType,
    );
    /// The run's ink bounds, for hit testing and `getBBox`.
    fn bounds(&self) -> kurbo::Rect;
}

#[derive(Clone, Debug)]
pub(crate) struct SVGTextRun {
    #[allow(clippy::type_complexity)]
    pub run: std::sync::Arc<dyn PaintText>,
    pub transform: Affine,
    pub opacity: f32,
    pub fill: Option<(Paint, FillRule)>,
    pub clip: Option<BezPath>,
    /// Distinguishes runs for the content hash; the glyphs themselves are not
    /// cheap to hash and the text's own identity is enough.
    pub hash_key: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct SVGShape {
    pub path: BezPath,
    pub transform: Affine,
    pub opacity: f32,
    /// `None` when nothing should be filled — `fill: none`, a fully
    /// transparent paint, or an unresolved paint server.
    pub fill: Option<(Paint, FillRule)>,
    /// `None` when the stroke would put no pixels on the page.
    pub stroke: Option<Stroke>,
    /// `clip-path`, already resolved into this element's own coordinates.
    pub clip: Option<BezPath>,
}

impl SVGTree {
    /// Whether anything in the tree would paint. Used to decide whether the
    /// native path can take over from rasterization at all.
    pub(crate) fn is_empty(&self) -> bool {
        fn group_is_empty(group: &SVGGroup) -> bool {
            group.children.iter().all(|child| match child {
                SVGNode::Group(group) => group_is_empty(group),
                SVGNode::Shape(shape) => shape.fill.is_none() && shape.stroke.is_none(),
                SVGNode::Text(text) => text.fill.is_none(),
            })
        }
        group_is_empty(&self.root)
    }
}


/// A content hash of the whole scene.
///
/// Used to decide whether a re-layout actually changed the pixels, so an
/// unchanged SVG is not re-rendered and re-uploaded to the compositor on
/// every reflow. `f64` has no `Hash`, so coordinates are hashed by bit
/// pattern; that makes `-0.0` and `0.0` hash differently, which costs an
/// occasional redundant repaint and never a missed one — the safe direction.
pub(crate) fn content_hash(tree: &SVGTree) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hash_group(&tree.root, &mut hasher);
    hasher.finish()
}

fn hash_group(group: &SVGGroup, hasher: &mut impl Hasher) {
    hash_affine(&group.transform, hasher);
    group.opacity.to_bits().hash(hasher);
    hash_optional_path(&group.clip, hasher);
    group.children.len().hash(hasher);
    for child in &group.children {
        match child {
            SVGNode::Group(group) => {
                0u8.hash(hasher);
                hash_group(group, hasher);
            },
            SVGNode::Shape(shape) => {
                1u8.hash(hasher);
                hash_shape(shape, hasher);
            },
            SVGNode::Text(text) => {
                2u8.hash(hasher);
                text.hash_key.hash(hasher);
                hash_affine(&text.transform, hasher);
                text.opacity.to_bits().hash(hasher);
                hash_optional_path(&text.clip, hasher);
                match &text.fill {
                    None => 0u8.hash(hasher),
                    Some((paint, rule)) => {
                        1u8.hash(hasher);
                        hash_paint(paint, hasher);
                        rule.hash(hasher);
                    },
                }
            },
        }
    }
}

fn hash_shape(shape: &SVGShape, hasher: &mut impl Hasher) {
    hash_path(&shape.path, hasher);
    hash_optional_path(&shape.clip, hasher);
    hash_affine(&shape.transform, hasher);
    shape.opacity.to_bits().hash(hasher);
    match &shape.fill {
        None => 0u8.hash(hasher),
        Some((paint, rule)) => {
            1u8.hash(hasher);
            hash_paint(paint, hasher);
            rule.hash(hasher);
        },
    }
    match &shape.stroke {
        None => 0u8.hash(hasher),
        Some(stroke) => {
            1u8.hash(hasher);
            hash_paint(&stroke.paint, hasher);
            stroke.width.to_bits().hash(hasher);
            stroke.line_cap.hash(hasher);
            stroke.line_join.hash(hasher);
            stroke.miter_limit.to_bits().hash(hasher);
            stroke.dash_offset.to_bits().hash(hasher);
            stroke.dash_array.len().hash(hasher);
            for dash in &stroke.dash_array {
                dash.to_bits().hash(hasher);
            }
        },
    }
}

/// `Paint` cannot derive `Hash` because a gradient carries `f32`/`f64`
/// offsets and coordinates.
fn hash_paint(paint: &Paint, hasher: &mut impl Hasher) {
    match paint {
        Paint::None => 0u8.hash(hasher),
        Paint::Color(color) => {
            1u8.hash(hasher);
            color.hash(hasher);
        },
        Paint::Gradient(gradient) => {
            2u8.hash(hasher);
            match gradient.geometry {
                GradientGeometry::Linear { x1, y1, x2, y2 } => {
                    (0u8, x1.to_bits(), y1.to_bits(), x2.to_bits(), y2.to_bits()).hash(hasher)
                },
                GradientGeometry::Radial {
                    cx,
                    cy,
                    r,
                    fx,
                    fy,
                    fr,
                } => (
                    1u8,
                    cx.to_bits(),
                    cy.to_bits(),
                    r.to_bits(),
                    fx.to_bits(),
                    fy.to_bits(),
                    fr.to_bits(),
                )
                    .hash(hasher),
            }
            gradient.units.hash(hasher);
            gradient.spread.hash(hasher);
            hash_affine(&gradient.transform, hasher);
            gradient.stops.len().hash(hasher);
            for stop in &gradient.stops {
                stop.offset.to_bits().hash(hasher);
                stop.color.hash(hasher);
            }
        },
    }
}

fn hash_optional_path(path: &Option<BezPath>, hasher: &mut impl Hasher) {
    match path {
        None => 0u8.hash(hasher),
        Some(path) => {
            1u8.hash(hasher);
            hash_path(path, hasher);
        },
    }
}

fn hash_path(path: &BezPath, hasher: &mut impl Hasher) {
    path.elements().len().hash(hasher);
    for element in path.elements() {
        match element {
            PathEl::MoveTo(a) => (0u8, hash_point(a)).hash(hasher),
            PathEl::LineTo(a) => (1u8, hash_point(a)).hash(hasher),
            PathEl::QuadTo(a, b) => (2u8, hash_point(a), hash_point(b)).hash(hasher),
            PathEl::CurveTo(a, b, c) => {
                (3u8, hash_point(a), hash_point(b), hash_point(c)).hash(hasher)
            },
            PathEl::ClosePath => 4u8.hash(hasher),
        }
    }
}

fn hash_point(point: &Point) -> (u64, u64) {
    (point.x.to_bits(), point.y.to_bits())
}

fn hash_affine(transform: &Affine, hasher: &mut impl Hasher) {
    for coefficient in transform.as_coeffs() {
        coefficient.to_bits().hash(hasher);
    }
}
