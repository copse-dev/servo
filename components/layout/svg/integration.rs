/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Where native SVG meets the rest of layout.
//!
//! Everything in this module touches `LayoutContext`, the fragment tree or the
//! DOM, which is why it is not in [`super`]: the rest of the SVG code is pure
//! and testable without building Servo, and keeping that true means the
//! coupling lives in one place. See `scripts/servo-svg-unit-tests.sh`.

use std::sync::Arc;

use app_units::Au;
use kurbo::Affine;
use script::layout_dom::ServoLayoutNode;
use webrender_api::units::DeviceIntSize;

use web_atoms::{LocalName, local_name, ns};

use super::{NativeSVG, SVGViewport, native_svg_enabled, tree};
use crate::context::LayoutContext;
use crate::fragment_tree::{BaseFragment, Fragment, ImageFragment};
use crate::geom::PhysicalRect;
use crate::replaced::NaturalSizes;

/// Builds the native scene for an `<svg>`, or `None` when the pref is off.
///
/// Inside a `viewBox`, percentages resolve against the viewBox rather than
/// against the CSS box — that is what establishing a viewport means — so the
/// scene can be built here, before the used size is known. Without one, user
/// space is the CSS box and the natural size is the best basis available at
/// box construction.
pub(crate) fn build_native(
    node: ServoLayoutNode<'_>,
    viewport: SVGViewport,
    natural_size: &NaturalSizes,
    font_context: &fonts::FontContext,
) -> Option<Arc<NativeSVG>> {
    native_svg_enabled().then(|| {
        let user_space = match viewport.view_box {
            Some(view_box) => (view_box.width as f64, view_box.height as f64),
            None => (
                natural_size.width.map_or(0., |width| width.to_f32_px() as f64),
                natural_size.height.map_or(0., |height| height.to_f32_px() as f64),
            ),
        };
        Arc::new(NativeSVG {
            tree: tree::build(node, user_space, font_context),
            viewport,
        })
    })
}

/// Paints `native` at the element's used size and returns the fragment that
/// references the result.
///
/// Returns no fragments when the scene is empty, when the box has collapsed to
/// nothing, or when no image key could be obtained — in each case painting
/// nothing is right, and better than showing a stale frame at the wrong size.
pub(crate) fn make_fragments(
    layout_context: &LayoutContext,
    native: &NativeSVG,
    base: BaseFragment,
    clip: PhysicalRect<Au>,
) -> Vec<Fragment> {
    // The tag is the identity the image key is cached against; a fragment
    // without one is not a DOM node and cannot own a key.
    let Some(node) = base.tag.map(|tag| tag.node) else {
        return vec![];
    };
    let rect = base.rect();
    if native.tree.is_empty() {
        return vec![];
    }

    let device_pixel_ratio = layout_context.style_context.device_pixel_ratio().0;
    let device_size = DeviceIntSize::new(
        rect.size.width.scale_by(device_pixel_ratio).to_px(),
        rect.size.height.scale_by(device_pixel_ratio).to_px(),
    );

    // User space -> content box -> device pixels. The viewport transform is
    // applied here rather than baked into the tree because it depends on the
    // used size, which is only known now.
    let viewport_transform = native.viewport.transform(euclid::default::Size2D::new(
        rect.size.width.to_f32_px(),
        rect.size.height.to_f32_px(),
    ));
    let base_transform = Affine::scale(device_pixel_ratio as f64) *
        Affine::new([
            viewport_transform.m11 as f64,
            viewport_transform.m12 as f64,
            viewport_transform.m21 as f64,
            viewport_transform.m22 as f64,
            viewport_transform.m31 as f64,
            viewport_transform.m32 as f64,
        ]);

    let resolver = &layout_context.image_resolver;
    let Some(image_key) = resolver.native_svg_images.image_key_for(
        node,
        &*resolver.image_cache,
        &resolver.pending_svg_paints,
        &native.tree,
        device_size,
        base_transform,
    ) else {
        return vec![];
    };

    vec![Fragment::Image(Arc::new(ImageFragment {
        base,
        clip,
        image_key: Some(image_key),
        showing_broken_image_icon: false,
        url: None,
    }))]
}

/// Whether `node` is painted by an enclosing native SVG viewport.
///
/// Boxless nodes are normally "not being rendered", and `Animations`
/// (`do_post_reflow_update`) cancels every animation on a node that reports
/// that — which is why a CSS animation on an SVG descendant registers for a
/// single tick and is then dropped. Inside a natively painted `<svg>` the
/// descendant genuinely is rendered, it just has no CSS box of its own, so it
/// has to say so or it can never animate.
///
/// # Safety
///
/// Walks DOM parents, so it may only be called from the script thread with no
/// layout workers running. The one caller, `Layout::node_rendering_type`, is a
/// synchronous script query and satisfies that.
#[expect(unsafe_code)]
pub(crate) unsafe fn rendering_type_in_native_subtree(
    node: ServoLayoutNode<'_>,
) -> layout_api::NodeRenderingType {
    use layout_api::{LayoutElementType, LayoutNode as _, LayoutNodeType, NodeRenderingType};

    if !native_svg_enabled() {
        return NodeRenderingType::NotRendered;
    }

    // The walk is short in practice and only runs for nodes with no box.
    let mut ancestor = unsafe { node.dangerous_dom_parent() };
    while let Some(current) = ancestor {
        // `type_id` panics on a Document, which every walk reaches if it does
        // not find an `<svg>` first, so stop at the first non-element.
        if current.as_element().is_none() {
            break;
        }
        if current.type_id() == Some(LayoutNodeType::Element(LayoutElementType::SVGSVGElement)) {
            return NodeRenderingType::Rendered;
        }
        ancestor = unsafe { current.dangerous_dom_parent() };
    }
    NodeRenderingType::NotRendered
}

/// The geometry of an SVG shape in its own user space, for `getBBox` and
/// `getTotalLength`.
///
/// Resolved on demand from computed style rather than read off the painted
/// tree: the tree does not record which DOM node each shape came from, and
/// recomputing one shape is cheap next to keeping that mapping alive.
///
/// # Safety
///
/// Walks DOM parents to find the enclosing viewport, so it may only be called
/// from the script thread with no layout workers running. `Layout::query_*`
/// satisfies that.
#[expect(unsafe_code)]
pub(crate) unsafe fn svg_geometry(
    node: ServoLayoutNode<'_>,
    font_context: &fonts::FontContext,
) -> Option<layout_api::SVGGeometry> {
    // Percentage geometry resolves against the nearest viewport, so the basis
    // has to come from the enclosing `<svg>`, not from this element.
    let basis = unsafe { enclosing_viewport_basis(node) }?;
    let (bounds, total_length, text_length) =
        unsafe { bounds_of(node, basis, font_context) }?;
    Some(layout_api::SVGGeometry {
        x: bounds.x0 as f32,
        y: bounds.y0 as f32,
        width: bounds.width() as f32,
        height: bounds.height() as f32,
        total_length: total_length as f32,
        text_length: text_length as f32,
    })
}

/// The union of a subtree's geometry, in `node`'s own user space, and the path
/// length of `node` itself.
///
/// A container has no geometry of its own; `getBBox` on it is the union of its
/// children's boxes, each mapped through that child's transform. Returning an
/// empty rect instead would be silently wrong for the commonest case in real
/// content, a shape wrapped in a `<g>`.
///
/// # Safety
///
/// As [`svg_geometry`].
#[expect(unsafe_code)]
unsafe fn bounds_of(
    node: ServoLayoutNode<'_>,
    basis: super::paint::PercentageBasis,
    font_context: &fonts::FontContext,
) -> Option<(kurbo::Rect, f64, f64)> {
    use kurbo::Shape as _;
    use layout_api::{LayoutElement as _, LayoutNode as _};
    use web_atoms::local_name;

    let element = node.as_element()?;
    let style = tree::primary_style(element)?;

    let name = element.local_name();
    // `getBBox` on a `<foreignObject>` is defined as its declared rectangle,
    // not as a measurement of the content inside it, so this is the spec
    // answer rather than a placeholder for one.
    if *name == local_name!("foreignObject") {
        let svg = style.get_svg();
        let position = style.get_position();
        let resolve = |length: &style::values::computed::LengthPercentage, basis: f64| {
            length
                .resolve(style::values::computed::Length::new(basis as f32))
                .px() as f64
        };
        let size = |size: &style::values::generics::length::GenericSize<
            style::values::generics::NonNegative<style::values::computed::LengthPercentage>,
        >,
                    basis: f64| match size {
            style::values::generics::length::GenericSize::LengthPercentage(length) => {
                resolve(&length.0, basis)
            },
            _ => 0.,
        };
        let x = resolve(&svg.x, basis.width);
        let y = resolve(&svg.y, basis.height);
        let width = size(&position.width, basis.width);
        let height = size(&position.height, basis.height);
        return Some((kurbo::Rect::new(x, y, x + width, y + height), 0., 0.));
    }
    if *name == local_name!("text") || *name == local_name!("tspan") {
        let measured = super::text::measure(node, element, &style, font_context, basis)?;
        return Some((measured.bounds(), 0., measured.advance));
    }

    if let Some(path) = super::resolve::shape(element, &style, basis) {
        // `getTotalLength` is only defined on geometry elements, but the
        // perimeter of any shape is well defined, so it is always reported.
        return Some((path.bounding_box(), path.perimeter(0.01), 0.));
    }

    let mut union: Option<kurbo::Rect> = None;
    for child in node.dom_children() {
        let Some((child_bounds, _, _)) = (unsafe { bounds_of(child, basis, font_context) })
        else {
            continue;
        };
        // Each child's box is reported in the child's space; bring it into
        // this element's by its own transform.
        let Some(child_element) = child.as_element() else {
            continue;
        };
        let Some(child_style) = tree::primary_style(child_element) else {
            continue;
        };
        let transformed = (super::resolve::transform(child_element, &child_style, basis) *
            child_bounds.to_path(0.01))
        .bounding_box();
        union = Some(match union {
            Some(existing) => existing.union(transformed),
            None => transformed,
        });
    }
    union.map(|bounds| (bounds, 0., 0.))
}

/// The percentage basis of the `<svg>` viewport enclosing `node`.
///
/// # Safety
///
/// As [`svg_geometry`].
#[expect(unsafe_code)]
unsafe fn enclosing_viewport_basis(
    node: ServoLayoutNode<'_>,
) -> Option<super::paint::PercentageBasis> {
    use layout_api::{LayoutElementType, LayoutNode as _, LayoutNodeType};

    use crate::dom::NodeExt as _;

    // `getBBox` is defined on the `<svg>` element too, and there the viewport
    // it establishes is its own.
    let mut ancestor = Some(node);
    while let Some(current) = ancestor {
        let Some(element) = current.as_element() else {
            // A Document, which `type_id` panics on. Nothing above it can be
            // an SVG viewport.
            break;
        };
        if current.type_id() == Some(LayoutNodeType::Element(LayoutElementType::SVGSVGElement)) {
            let svg_data = current.as_svg()?;
            let viewport = SVGViewport::new(
                svg_data.view_box.map(|value| &**value),
                svg_data.preserve_aspect_ratio.map(|value| &**value),
            );
            // Inside a viewBox, percentages resolve against it. Without one
            // the CSS box decides, and the used size is not available from a
            // script query, so fall back to the attribute-declared size.
            let (width, height) = match viewport.view_box {
                Some(view_box) => (view_box.width as f64, view_box.height as f64),
                None => (
                    attribute_length(element, &local_name!("width")),
                    attribute_length(element, &local_name!("height")),
                ),
            };
            return Some(super::paint::PercentageBasis::for_viewport(width, height));
        }
        ancestor = unsafe { current.dangerous_dom_parent() };
    }
    None
}

fn attribute_length(element: script::layout_dom::ServoLayoutElement<'_>, name: &LocalName) -> f64 {
    use layout_api::LayoutElement as _;

    element
        .attribute_as_str(&ns!(), name)
        .and_then(|value| {
            let mut parser = super::number::NumberListParser::new(value);
            parser.next_number()
        })
        .unwrap_or(0.) as f64
}

/// Answers a point query against an SVG shape.
///
/// Like [`svg_geometry`], resolved on demand from computed style.
///
/// # Safety
///
/// As [`svg_geometry`].
#[expect(unsafe_code)]
pub(crate) unsafe fn svg_point_query(
    node: ServoLayoutNode<'_>,
    query: layout_api::SVGPointQuery,
) -> Option<layout_api::SVGPointAnswer> {
    use kurbo::Point;
    use layout_api::{LayoutNode as _, SVGPointAnswer, SVGPointQuery};

    use super::hittest;

    let element = node.as_element()?;
    let style = tree::primary_style(element)?;
    let basis = unsafe { enclosing_viewport_basis(node) }?;
    let path = super::resolve::shape(element, &style, basis)?;

    Some(match query {
        SVGPointQuery::InFill { x, y } => {
            let current_color = style.get_inherited_text().clone_color();
            // The paint servers are irrelevant to whether a point is inside,
            // so an empty set is enough to get at the fill rule.
            let (_, rule) = super::resolve::fill(
                &style,
                &current_color,
                &super::pservers::PaintServers::default(),
            );
            SVGPointAnswer::Contains(hittest::point_in_fill(
                &path,
                Point::new(x as f64, y as f64),
                rule,
            ))
        },
        SVGPointQuery::InStroke { x, y } => {
            let current_color = style.get_inherited_text().clone_color();
            let stroke = super::resolve::stroke(
                &style,
                &current_color,
                basis,
                &super::pservers::PaintServers::default(),
            );
            SVGPointAnswer::Contains(hittest::point_in_stroke(
                &path,
                Point::new(x as f64, y as f64),
                &stroke,
            ))
        },
        SVGPointQuery::AtLength(distance) => {
            let point = hittest::point_at_length(&path, distance as f64)?;
            SVGPointAnswer::Point {
                x: point.x as f32,
                y: point.y as f32,
            }
        },
    })
}
