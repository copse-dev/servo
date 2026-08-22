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
            tree: tree::build(node, user_space),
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
        if current.type_id() == Some(LayoutNodeType::Element(LayoutElementType::SVGSVGElement)) {
            return NodeRenderingType::Rendered;
        }
        ancestor = unsafe { current.dangerous_dom_parent() };
    }
    NodeRenderingType::NotRendered
}
