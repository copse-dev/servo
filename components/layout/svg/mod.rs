/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native layout for inline `<svg>`.
//!
//! Today an inline `<svg>` is XML-serialized to a `data:` URL and rasterized by
//! the image cache (see [`crate::replaced`]), so nothing inside it is a layout
//! participant. This module is the beginning of the replacement: the subtree
//! keeps its computed styles and is laid out and painted in-process.
//!
//! The whole path is gated on the `layout.svg.native.enabled` preference,
//! which is off by default, so the rasterization path stays live and each
//! piece is landable while the rest is incomplete.
//!
//! Currently implemented: the SVG viewport, i.e. the `viewBox` /
//! `preserveAspectRatio` transform from user space to the CSS box the element
//! occupies. Geometry traversal and painting are not yet here.

// Phase 1 establishes the viewport; the transform it computes is consumed by
// the geometry traversal in the next phase, so parts of this module have no
// caller yet. Remove this once that lands.
#![expect(dead_code)]

use euclid::default::{Size2D, Transform2D};
use servo_config::pref;

pub(crate) mod geometry;
pub(crate) mod hittest;
pub(crate) mod integration;
pub(crate) mod image;
pub(crate) mod number;
pub(crate) mod paint;
pub(crate) mod pservers;
pub(crate) mod render;
pub(crate) mod resolve;
pub(crate) mod scene;
pub(crate) mod text;
pub(crate) mod transform;
pub(crate) mod tree;
pub(crate) mod viewbox;

use viewbox::{MeetOrSlice, PreserveAspectRatio, ViewBox};

/// Whether inline `<svg>` should be laid out natively rather than rasterized.
pub(crate) fn native_svg_enabled() -> bool {
    pref!(layout_svg_native_enabled)
}

/// The SVG viewport established by an `<svg>` element: everything needed to map
/// the subtree's user coordinates onto the CSS box the element was given.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct SVGViewport {
    /// `None` when the attribute is absent or invalid, in which case user space
    /// is the viewport's own coordinate system.
    pub view_box: Option<ViewBox>,
    pub preserve_aspect_ratio: PreserveAspectRatio,
}

impl SVGViewport {
    pub(crate) fn new(view_box: Option<&str>, preserve_aspect_ratio: Option<&str>) -> Self {
        Self {
            view_box: view_box.and_then(ViewBox::parse),
            preserve_aspect_ratio: preserve_aspect_ratio
                .map(PreserveAspectRatio::parse_or_default)
                .unwrap_or_default(),
        }
    }

    /// The intrinsic aspect ratio contributed by `viewBox`, used when the
    /// element has no `width`/`height` of its own.
    pub(crate) fn aspect_ratio(&self) -> Option<f32> {
        self.view_box.map(|view_box| view_box.aspect_ratio())
    }

    /// The transform from SVG user space to the viewport's coordinate system,
    /// whose origin is the top-left of the element's content box.
    ///
    /// <https://svgwg.org/svg2-draft/coords.html#ComputingAViewportsTransform>
    pub(crate) fn transform(&self, viewport_size: Size2D<f32>) -> Transform2D<f32> {
        let Some(view_box) = self.view_box else {
            return Transform2D::identity();
        };

        let mut scale_x = viewport_size.width / view_box.width;
        let mut scale_y = viewport_size.height / view_box.height;

        // `none` is the only value that scales non-uniformly.
        let align = self.preserve_aspect_ratio.align;
        if align != viewbox::Align::None {
            let uniform_scale = match self.preserve_aspect_ratio.meet_or_slice {
                MeetOrSlice::Meet => scale_x.min(scale_y),
                MeetOrSlice::Slice => scale_x.max(scale_y),
            };
            scale_x = uniform_scale;
            scale_y = uniform_scale;
        }

        // Whatever the uniform scale left over (negative under `slice`) is
        // distributed according to the alignment.
        let leftover_x = viewport_size.width - view_box.width * scale_x;
        let leftover_y = viewport_size.height - view_box.height * scale_y;
        let translate_x = leftover_x * align.x_fraction() - view_box.min_x * scale_x;
        let translate_y = leftover_y * align.y_fraction() - view_box.min_y * scale_y;

        Transform2D::scale(scale_x, scale_y).then_translate(euclid::vec2(translate_x, translate_y))
    }
}

#[cfg(test)]
mod test {
    use euclid::default::{Point2D, Size2D};

    use super::SVGViewport;

    /// The viewport used by the worked examples in the SVG 2 spec's
    /// `preserveAspectRatio` section: a 300x200 viewBox shown in boxes that do
    /// not match its ratio.
    fn map(view_box: &str, preserve_aspect_ratio: &str, size: (f32, f32), point: (f32, f32)) -> (f32, f32) {
        let viewport = SVGViewport::new(Some(view_box), Some(preserve_aspect_ratio));
        let mapped = viewport
            .transform(Size2D::new(size.0, size.1))
            .transform_point(Point2D::new(point.0, point.1));
        ((mapped.x * 1e4).round() / 1e4, (mapped.y * 1e4).round() / 1e4)
    }

    #[test]
    fn no_view_box_is_the_identity() {
        let viewport = SVGViewport::new(None, None);
        assert_eq!(
            viewport.transform(Size2D::new(100., 50.)),
            euclid::default::Transform2D::identity()
        );
        assert_eq!(viewport.aspect_ratio(), None);
    }

    #[test]
    fn align_none_scales_non_uniformly() {
        // 300x200 viewBox into a 150x200 viewport: 0.5 across, 1.0 down.
        assert_eq!(map("0 0 300 200", "none", (150., 200.), (300., 200.)), (150., 200.));
        assert_eq!(map("0 0 300 200", "none", (150., 200.), (150., 100.)), (75., 100.));
    }

    #[test]
    fn meet_fits_and_centres() {
        // Uniform scale is min(150/300, 200/200) = 0.5, so the content is
        // 150x100 in a 150x200 box and xMidYMid centres it vertically.
        assert_eq!(map("0 0 300 200", "xMidYMid meet", (150., 200.), (0., 0.)), (0., 50.));
        assert_eq!(
            map("0 0 300 200", "xMidYMid meet", (150., 200.), (300., 200.)),
            (150., 150.)
        );
        // xMinYMin pins to the top-left instead.
        assert_eq!(map("0 0 300 200", "xMinYMin meet", (150., 200.), (0., 0.)), (0., 0.));
        // xMaxYMax pushes the leftover space before the content.
        assert_eq!(map("0 0 300 200", "xMaxYMax meet", (150., 200.), (0., 0.)), (0., 100.));
    }

    #[test]
    fn slice_covers_and_overflows() {
        // Uniform scale is max(150/300, 200/200) = 1.0, so the content is
        // 300x200 in a 150x200 box; centring pushes it 75 to the left.
        assert_eq!(map("0 0 300 200", "xMidYMid slice", (150., 200.), (0., 0.)), (-75., 0.));
        assert_eq!(map("0 0 300 200", "xMinYMin slice", (150., 200.), (0., 0.)), (0., 0.));
        assert_eq!(map("0 0 300 200", "xMaxYMax slice", (150., 200.), (0., 0.)), (-150., 0.));
    }

    #[test]
    fn min_x_and_min_y_offset_the_origin() {
        // A viewBox origin of (10, 20) at scale 2 puts user-space (10, 20) at
        // the top-left of the viewport.
        assert_eq!(map("10 20 50 50", "xMidYMid meet", (100., 100.), (10., 20.)), (0., 0.));
        assert_eq!(map("10 20 50 50", "xMidYMid meet", (100., 100.), (60., 70.)), (100., 100.));
    }

    #[test]
    fn view_box_supplies_the_aspect_ratio() {
        assert_eq!(SVGViewport::new(Some("0 0 24.5 49"), None).aspect_ratio(), Some(0.5));
        // Invalid viewBoxes contribute nothing.
        assert_eq!(SVGViewport::new(Some("0 0 -1 1"), None).aspect_ratio(), None);
    }
}

/// A natively painted `<svg>`: the scene in user space, plus the viewport that
/// maps it onto the element's content box.
#[derive(Debug)]
pub(crate) struct NativeSVG {
    pub tree: scene::SVGTree,
    pub viewport: SVGViewport,
}
