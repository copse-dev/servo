/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The paintable form of an SVG subtree.
//!
//! Kept free of stylo and DOM types on purpose, so that [`super::render`] --
//! the part with the most ways to be subtly wrong -- can be tested against
//! real pixels without building Servo. [`super::tree`] is the DOM walk that
//! produces these.

use kurbo::{Affine, BezPath};

use super::paint::{FillRule, Rgba, Stroke};

/// A whole `<svg>` subtree, ready to paint.
#[derive(Clone, Debug)]
pub(crate) struct SVGTree {
    pub root: SVGGroup,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SVGGroup {
    pub transform: Affine,
    pub opacity: f32,
    pub children: Vec<SVGNode>,
}

#[derive(Clone, Debug)]
pub(crate) enum SVGNode {
    Group(SVGGroup),
    Shape(SVGShape),
}

#[derive(Clone, Debug)]
pub(crate) struct SVGShape {
    pub path: BezPath,
    pub transform: Affine,
    pub opacity: f32,
    /// `None` when nothing should be filled — `fill: none`, a fully
    /// transparent paint, or an unresolved paint server.
    pub fill: Option<(Rgba, FillRule)>,
    /// `None` when the stroke would put no pixels on the page.
    pub stroke: Option<Stroke>,
}

impl SVGTree {
    /// Whether anything in the tree would paint. Used to decide whether the
    /// native path can take over from rasterization at all.
    pub(crate) fn is_empty(&self) -> bool {
        fn group_is_empty(group: &SVGGroup) -> bool {
            group.children.iter().all(|child| match child {
                SVGNode::Group(group) => group_is_empty(group),
                SVGNode::Shape(shape) => shape.fill.is_none() && shape.stroke.is_none(),
            })
        }
        group_is_empty(&self.root)
    }
}
