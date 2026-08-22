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

use super::{SVGViewport, native_svg_enabled, tree};
use crate::context::LayoutContext;
use crate::fragment_tree::{BaseFragment, Fragment, ImageFragment};
use crate::geom::PhysicalRect;
use crate::replaced::NaturalSizes;

/// A natively painted `<svg>`: the scene in user space, plus the viewport that
/// maps it onto the element's content box.
pub(crate) struct NativeSVG {
    pub tree: super::scene::SVGTree,
    pub viewport: SVGViewport,
    /// `<foreignObject>` content, laid out through the normal box tree rather
    /// than painted into the SVG scene. See [`super::foreign`].
    pub foreign_objects: Vec<super::foreign::ForeignObject>,
}

impl std::fmt::Debug for NativeSVG {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeSVG")
            .field("viewport", &self.viewport)
            .field("foreign_objects", &self.foreign_objects.len())
            .finish()
    }
}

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
    layout_context: &LayoutContext,
) -> Option<Arc<NativeSVG>> {
    native_svg_enabled().then(|| {
        let user_space = match viewport.view_box {
            Some(view_box) => (view_box.width as f64, view_box.height as f64),
            None => (
                natural_size.width.map_or(0., |width| width.to_f32_px() as f64),
                natural_size.height.map_or(0., |height| height.to_f32_px() as f64),
            ),
        };
        let basis = super::paint::PercentageBasis::for_viewport(user_space.0, user_space.1);
        Arc::new(NativeSVG {
            tree: tree::build(node, user_space, &layout_context.font_context),
            viewport,
            foreign_objects: super::foreign::collect(
                node,
                layout_context,
                basis,
                Default::default(),
            ),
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

    // The painted scene and the foreign content are independent: an SVG whose
    // only child is a `<foreignObject>` has an empty scene and must still lay
    // its foreign content out, and a scene that cannot get an image key must
    // not take the foreign content down with it.
    let mut fragments = Vec::new();
    let resolver = &layout_context.image_resolver;
    if !native.tree.is_empty() &&
        let Some(image_key) = resolver.native_svg_images.image_key_for(
            node,
            &*resolver.image_cache,
            &resolver.pending_svg_paints,
            &native.tree,
            device_size,
            base_transform,
        )
    {
        fragments.push(Fragment::Image(Arc::new(ImageFragment {
            base,
            clip,
            image_key: Some(image_key),
            showing_broken_image_icon: false,
            url: None,
        })));
    }
    fragments.extend(layout_foreign_objects(
        layout_context,
        native,
        viewport_transform,
        rect,
    ));
    fragments
}

/// Lays out each `<foreignObject>`'s content and places it in the SVG's box.
///
/// The content is laid out against the foreign object's own width and height
/// in device-independent pixels, then wrapped in an anonymous
/// `PositioningFragment` at the rectangle the viewport transform maps it to.
/// From there it paints through the display list like any other HTML.
fn layout_foreign_objects(
    layout_context: &LayoutContext,
    native: &NativeSVG,
    viewport_transform: euclid::default::Transform2D<f32>,
    svg_rect: PhysicalRect<Au>,
) -> Vec<Fragment> {
    use crate::fragment_tree::PositioningFragment;
    use style::Zero as _;

    use crate::geom::{PhysicalPoint, PhysicalSize};
    use crate::positioned::PositioningContext;
    use crate::sizing::{LazySize, SizeConstraint};
    use crate::{ContainingBlock, ContainingBlockSize};

    if native.foreign_objects.is_empty() {
        return vec![];
    }
    let to_viewport = kurbo::Affine::new([
        viewport_transform.m11 as f64,
        viewport_transform.m12 as f64,
        viewport_transform.m21 as f64,
        viewport_transform.m22 as f64,
        viewport_transform.m31 as f64,
        viewport_transform.m32 as f64,
    ]);

    let mut fragments = Vec::new();
    for foreign in &native.foreign_objects {
        // Where the element's rectangle lands in the SVG's content box, and
        // how much the chain scales it. Rotation and skew are not applied to
        // the content; see the module docs.
        let mapped = (to_viewport * foreign.transform).transform_rect_bbox(foreign.rect);
        let scale = ((mapped.width() / foreign.rect.width()).abs()
            + (mapped.height() / foreign.rect.height()).abs()) /
            2.;
        let (inline_size, block_size) = super::foreign::content_size(foreign, scale);
        if inline_size <= Au::zero() || block_size <= Au::zero() {
            continue;
        }

        let containing_block = ContainingBlock {
            size: ContainingBlockSize {
                inline: inline_size,
                block: SizeConstraint::Definite(block_size),
            },
            style: &foreign.style,
        };
        let mut positioning_context = PositioningContext::default();
        let layout = foreign.context.borrow().layout(
            layout_context,
            &mut positioning_context,
            &containing_block,
            &containing_block,
            None,
            &LazySize::intrinsic(),
        );

        let origin = PhysicalPoint::new(
            svg_rect.origin.x + Au::from_f64_px(mapped.x0),
            svg_rect.origin.y + Au::from_f64_px(mapped.y0),
        );
        let content_rect = PhysicalRect::new(
            origin,
            PhysicalSize::new(inline_size, block_size),
        );
        // Per SVG 2 the foreignObject establishes the containing block for
        // its absolutely positioned descendants, and that is also the only
        // correct place to resolve them: hoisting leaves a placeholder in the
        // fragment tree whose target must be laid out by *someone*, or the
        // stacking-context builder panics on the empty slot.
        let mut children = layout.fragments;
        positioning_context.layout_initial_containing_block_children(
            layout_context,
            &crate::DefiniteContainingBlock {
                size: crate::geom::LogicalVec2 {
                    inline: inline_size,
                    block: block_size,
                },
                style: &foreign.style,
            },
            &mut children,
        );
        fragments.push(Fragment::Positioning(PositioningFragment::new_anonymous(
            foreign.style.clone(),
            content_rect,
            children,
            false, /* is_line_box */
        )));
    }
    fragments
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
        return Some((super::resolve::foreign_object_rect(&style, basis), 0., 0.));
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
