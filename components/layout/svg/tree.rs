/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The rendering tree for a native SVG subtree.
//!
//! Walks the DOM under an `<svg>` and produces outlines and resolved paints in
//! the viewport's coordinate system. This is the whole point of the native
//! path: the subtree keeps its computed styles instead of being serialized to
//! markup and re-parsed with no CSS context, so selector-driven styling,
//! inheritance and — once the damage path is wired up — animation all work
//! without anything SVG-specific.
//!
//! Groups stay groups rather than being flattened, because group `opacity`
//! composites the group as a unit: flattening it into each child would let
//! overlapping siblings show through one another.

use kurbo::{Affine, Shape as _};
use layout_api::LayoutElement as _;
use layout_api::LayoutNode as _;
use script::layout_dom::{ServoLayoutElement, ServoLayoutNode};
use style::properties::ComputedValues;
use web_atoms::local_name;

use super::paint::{self, PercentageBasis};
use super::scene::{SVGGroup, SVGNode, SVGShape, SVGTree};
use super::resolve;

/// Builds the tree for an `<svg>` element's subtree, in SVG user space.
///
/// The viewport transform is deliberately *not* baked in: it depends on the
/// element's used content-box size, which is not known at box construction.
/// [`super::render`] applies it, which also means a resize repaints without
/// rebuilding the tree.
///
/// `user_space_size` is the viewBox's size when there is one — inside a
/// viewBox, percentages resolve against it, not against the CSS box — and the
/// element's natural size otherwise.
pub(crate) fn build(svg_root: ServoLayoutNode<'_>, user_space_size: (f64, f64)) -> SVGTree {
    let basis = PercentageBasis::for_viewport(user_space_size.0, user_space_size.1);
    let mut root = SVGGroup {
        transform: Affine::IDENTITY,
        opacity: 1.,
        children: Vec::new(),
    };
    append_children(svg_root, basis, &mut root.children);
    SVGTree { root }
}

fn append_children(parent: ServoLayoutNode<'_>, basis: PercentageBasis, out: &mut Vec<SVGNode>) {
    for child in parent.dom_children() {
        let Some(element) = child.as_element() else {
            // Text nodes only matter inside `<text>`, which is out of scope.
            continue;
        };
        let Some(style) = primary_style(element) else {
            // The style system skipped this element entirely.
            continue;
        };
        if let Some(node) = build_node(child, element, &style, basis) {
            out.push(node);
        }
    }
}

fn build_node(
    node: ServoLayoutNode<'_>,
    element: ServoLayoutElement<'_>,
    style: &ComputedValues,
    basis: PercentageBasis,
) -> Option<SVGNode> {
    let name = element.local_name();

    // Elements that never render, and whose subtrees never render with them.
    // `<defs>` and `<symbol>` content only renders through `<use>`, and the
    // metadata elements never render at all.
    if matches!(
        name,
        name if *name == local_name!("defs") ||
            *name == local_name!("symbol") ||
            *name == local_name!("title") ||
            *name == local_name!("desc") ||
            *name == local_name!("metadata") ||
            *name == local_name!("style") ||
            *name == local_name!("script") ||
            *name == local_name!("linearGradient") ||
            *name == local_name!("radialGradient") ||
            *name == local_name!("pattern") ||
            *name == local_name!("clipPath") ||
            *name == local_name!("mask") ||
            *name == local_name!("marker")
    ) {
        return None;
    }

    // `<use>` is a bare DOM stub in Servo — it does no shadow instancing — so
    // there is nothing under it to walk. Rendering it means resolving its
    // href against the document and re-walking the referenced subtree, which
    // needs an id lookup layout does not currently have. Skipped rather than
    // approximated, so a missing icon is obvious.
    if *name == local_name!("use") {
        return None;
    }

    let transform = resolve::transform(element, style, basis);
    let opacity = resolve::opacity(style);
    // A group with zero opacity, and everything under it, is invisible.
    if opacity == 0. {
        return None;
    }

    // `<g>`, `<a>` and a nested `<svg>` are containers. A nested `<svg>`
    // establishes its own viewport, which is not handled yet; treating it as
    // a plain group at least renders its children in the parent's space.
    if *name == local_name!("g") || *name == local_name!("a") || *name == local_name!("svg") {
        let mut group = SVGGroup {
            transform,
            opacity,
            children: Vec::new(),
        };
        append_children(node, basis, &mut group.children);
        return (!group.children.is_empty()).then_some(SVGNode::Group(group));
    }

    // `visibility` is checked only on shapes: it is inherited, so a hidden
    // group's children compute `hidden` themselves, and `visibility: visible`
    // on a child of a hidden group must still show.
    if !resolve::is_visible(style) {
        return None;
    }

    let path = resolve::shape(element, style, basis)?;
    let current_color = style.get_inherited_text().clone_color();
    let (fill_paint, fill_rule) = resolve::fill(style, &current_color);
    let mut stroke = resolve::stroke(style, &current_color, basis);

    // `pathLength` renormalizes distances along the path, which for painting
    // means the dash pattern. Only measure the path when the attribute is
    // actually present and there is a dash pattern to rescale — `perimeter`
    // walks every segment.
    if !stroke.dash_array.is_empty() &&
        let Some(declared) = resolve::path_length(element)
    {
        let scale = paint::path_length_scale(path.perimeter(PERIMETER_ACCURACY), Some(declared));
        if scale != 1. {
            for dash in &mut stroke.dash_array {
                *dash *= scale;
            }
            stroke.dash_offset *= scale;
        }
    }

    // A `<line>` has no interior, so it is never filled however `fill`
    // computes. A `<polyline>` is filled, as if its last point joined its
    // first — an open outline, but not an unfillable one.
    let fill = (*name != local_name!("line"))
        .then(|| fill_paint.color().map(|color| (color, fill_rule)))
        .flatten();

    let shape = SVGShape {
        path,
        transform,
        opacity,
        fill,
        stroke: stroke.is_visible().then_some(stroke),
    };
    (shape.fill.is_some() || shape.stroke.is_some()).then_some(SVGNode::Shape(shape))
}

/// The element's primary computed style, or `None` if the style system never
/// gave it one.
pub(crate) fn primary_style(element: ServoLayoutElement<'_>) -> Option<servo_arc::Arc<ComputedValues>> {
    element
        .style_data()
        .map(|style_data| style_data.element_data.borrow())
        .and_then(|data| data.styles.get_primary().cloned())
}

/// Arc-length accuracy for `pathLength`, in user units. The result only scales
/// a dash pattern, so this is far tighter than it needs to be.
const PERIMETER_ACCURACY: f64 = 0.01;
