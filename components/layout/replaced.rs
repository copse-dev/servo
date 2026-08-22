/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;

use app_units::{Au, MAX_AU};
use data_url::DataUrl;
use embedder_traits::ViewportDetails;
use euclid::{Scale, Size2D};
use layout_api::{IFrameSize, LayoutElement, LayoutImageDestination, LayoutNode, SVGElementData};
use malloc_size_of_derive::MallocSizeOf;
use net_traits::image_cache::{Image, ImageOrMetadataAvailable, VectorImage};
use net_traits::request::InternalRequest;
use script::layout_dom::ServoLayoutNode;
use servo_arc::Arc as ServoArc;
use servo_base::id::{BrowsingContextId, PipelineId};
use servo_url::ServoUrl;
use style::Zero;
use style_traits::ToCss;
use style::attr::AttrValue;
use style::computed_values::object_fit::T as ObjectFit;
use style::context::TreeCountingCaches;
use style::dom::DummyElementContext;
use style::logical_geometry::{Direction, WritingMode};
use style::properties::{ComputedValues, StyleBuilder};
use style::rule_cache::RuleCacheConditions;
use style::rule_tree::RuleCascadeFlags;
use style::stylesheets::container_rule::ContainerSizeQuery;
use style::url::ComputedUrl;
use style::values::CSSFloat;
use style::values::computed::image::Image as ComputedImage;
use style::values::computed::{Content, Context, ToComputedValue};
use style::values::generics::counters::{GenericContentItem, GenericContentItems};
use url::Url;
use web_atoms::local_name;
use webrender_api::ImageKey;

use crate::context::{LayoutContext, LayoutImageCacheResult};
use crate::dom::NodeExt;
use crate::fragment_tree::{
    BaseFragment, BaseFragmentInfo, CollapsedBlockMargins, Fragment, IFrameFragment, ImageFragment,
};
use crate::geom::{LogicalVec2, PhysicalPoint, PhysicalRect, PhysicalSize};
use crate::layout_box_base::{IndependentFormattingContextLayoutResult, LayoutBoxBase};
use crate::sizing::{
    ComputeInlineContentSizes, InlineContentSizesResult, LazySize, SizeConstraint,
};
use crate::svg::integration::NativeSVG;
use crate::svg::{self, SVGViewport, native_svg_enabled};
use crate::style_ext::{AspectRatio, Clamp, ComputedValuesExt, LayoutStyle};
use crate::{ConstraintSpace, ContainingBlock};

#[derive(Debug, MallocSizeOf)]
pub(crate) struct ReplacedContents {
    pub kind: ReplacedContentKind,
    /// Whether or not this [`ReplacedContents`] is due to content replacement, i.e.
    /// `content: <image>` in style.
    pub is_content_replacement: bool,
    natural_size: NaturalSizes,
    base_fragment_info: BaseFragmentInfo,
}

/// The natural dimensions of a replaced element, including a height, width, and
/// aspect ratio.
///
/// * Raster images always have an natural width and height, with 1 image pixel = 1px.
///   The natural ratio should be based on dividing those.
///   See <https://github.com/w3c/csswg-drafts/issues/4572> for the case where either is zero.
///   PNG specifically disallows this but I (SimonSapin) am not sure about other formats.
///
/// * Form controls have both natural width and height **but no natural ratio**.
///   See <https://github.com/w3c/csswg-drafts/issues/1044> and
///   <https://drafts.csswg.org/css-images/#natural-dimensions> “In general, […]”
///
/// * For SVG, see <https://svgwg.org/svg2-draft/coords.html#SizingSVGInCSS>
///   and again <https://github.com/w3c/csswg-drafts/issues/4572>.
///
/// * IFrames do not have natural width and height or natural ratio according
///   to <https://drafts.csswg.org/css-images/#intrinsic-dimensions>.
#[derive(Debug, MallocSizeOf)]
pub(crate) struct NaturalSizes {
    pub width: Option<Au>,
    pub height: Option<Au>,
    pub ratio: Option<CSSFloat>,
}

impl NaturalSizes {
    pub(crate) fn from_width_and_height(width: f32, height: f32) -> Self {
        // https://drafts.csswg.org/css-images/#natural-aspect-ratio:
        // "If an object has a degenerate natural aspect ratio (at least one part being
        // zero or infinity), it is treated as having no natural aspect ratio.""
        let ratio = if width.is_normal() && height.is_normal() {
            Some(width / height)
        } else {
            None
        };

        Self {
            width: Some(Au::from_f32_px(width)),
            height: Some(Au::from_f32_px(height)),
            ratio,
        }
    }

    pub(crate) fn from_natural_size_in_dots(natural_size_in_dots: PhysicalSize<f64>) -> Self {
        // FIXME: should 'image-resolution' (when implemented) be used *instead* of
        // `script::dom::htmlimageelement::ImageRequest::current_pixel_density`?
        // https://drafts.csswg.org/css-images-4/#the-image-resolution
        let dppx = 1.0;
        let width = natural_size_in_dots.width as f32 / dppx;
        let height = natural_size_in_dots.height as f32 / dppx;
        Self::from_width_and_height(width, height)
    }

    pub(crate) fn empty() -> Self {
        Self {
            width: None,
            height: None,
            ratio: None,
        }
    }
}

#[derive(Debug, MallocSizeOf)]
pub(crate) struct CanvasInfo {
    pub source: Option<ImageKey>,
}

#[derive(Debug, MallocSizeOf)]
pub(crate) struct IFrameInfo {
    pub pipeline_id: PipelineId,
    pub browsing_context_id: BrowsingContextId,
}

#[derive(Debug, MallocSizeOf)]
pub(crate) struct ImageInfo {
    pub image: Option<Image>,
    pub showing_broken_image_icon: bool,
    pub url: Option<ServoUrl>,
}

#[derive(Debug, MallocSizeOf)]
pub(crate) struct VideoInfo {
    pub image_key: Option<ImageKey>,
}

#[derive(Debug, MallocSizeOf)]
pub(crate) enum ReplacedContentKind {
    Image(ImageInfo),
    IFrame(IFrameInfo),
    Canvas(CanvasInfo),
    Video(VideoInfo),
    SVGElement {
        vector_image: Option<VectorImage>,
        has_viewbox: bool,
        /// The natively painted scene; see [`crate::svg`].
        #[ignore_malloc_size_of = "kurbo outlines behind an Arc"]
        native: Option<Arc<NativeSVG>>,
    },
    Audio,
}

impl ReplacedContents {
    pub fn for_element(node: ServoLayoutNode<'_>, context: &LayoutContext) -> Option<Self> {
        if let Some(ref data_attribute_string) = node.as_typeless_object_with_data_attribute() &&
            let Some(url) = try_to_parse_image_data_url(data_attribute_string)
        {
            return Self::from_image_url(node, context, &ComputedUrl::Valid(ServoArc::new(url)));
        }

        let (kind, natural_size) = {
            if let Some((image_info, natural_size_in_dots)) = node.as_image() {
                if let Some(content_image) = Self::from_content_property(node, context) {
                    return Some(content_image);
                }
                (
                    ReplacedContentKind::Image(image_info),
                    NaturalSizes::from_natural_size_in_dots(natural_size_in_dots),
                )
            } else if let Some((canvas_info, natural_size_in_dots)) = node.as_canvas() {
                (
                    ReplacedContentKind::Canvas(canvas_info),
                    NaturalSizes::from_natural_size_in_dots(natural_size_in_dots),
                )
            } else if let Some(iframe_info) = node.as_iframe() {
                (
                    ReplacedContentKind::IFrame(iframe_info),
                    NaturalSizes::empty(),
                )
            } else if let Some((video_info, natural_size_in_dots)) = node.as_video() {
                (
                    ReplacedContentKind::Video(video_info),
                    natural_size_in_dots
                        .map_or_else(NaturalSizes::empty, NaturalSizes::from_natural_size_in_dots),
                )
            } else if let Some(svg_data) = node.as_svg() {
                Self::svg_kind_size(svg_data, context, node)
            } else if node
                .as_html_element()
                .is_some_and(|element| element.local_name() == &local_name!("audio"))
            {
                let natural_size = NaturalSizes {
                    width: None,
                    // 40px is the height of the controls.
                    // See /components/script/resources/media-controls.css
                    height: Some(Au::from_px(40)),
                    ratio: None,
                };
                (ReplacedContentKind::Audio, natural_size)
            } else {
                return Self::from_content_property(node, context);
            }
        };

        if let ReplacedContentKind::Image(ImageInfo {
            image: Some(Image::Raster(ref image)),
            ..
        }) = kind
        {
            context
                .image_resolver
                .handle_animated_image(node.opaque(), image.clone());
        }

        Some(Self {
            kind,
            is_content_replacement: false,
            natural_size,
            base_fragment_info: node.into(),
        })
    }

    fn svg_kind_size(
        svg_data: SVGElementData,
        context: &LayoutContext,
        node: ServoLayoutNode<'_>,
    ) -> (ReplacedContentKind, NaturalSizes) {
        let rule_cache_conditions = &mut RuleCacheConditions::default();
        let mut tree_counting_caches = TreeCountingCaches::default();

        let parent_style = node.style(&context.style_context);
        let style_builder = StyleBuilder::new(
            context.style_context.stylist.device(),
            Some(context.style_context.stylist),
            Some(&parent_style),
            None,
            None,
            false,
        );

        // TODO: use the correct element context in order to properly resolve
        // `sibling-index()`, like Blink. Or maybe do it like Gecko, and only
        // accept literals, see https://github.com/w3c/csswg-drafts/issues/14117
        let element_context = &DummyElementContext;

        let to_computed_context = Context::new(
            style_builder,
            context.style_context.quirks_mode(),
            rule_cache_conditions,
            ContainerSizeQuery::none(),
            RuleCascadeFlags::empty(),
            element_context,
            &mut tree_counting_caches,
        );

        let attr_to_computed = |attr_val: &AttrValue| {
            if let AttrValue::LengthPercentage(_, length_percentage) = attr_val {
                length_percentage
                    .to_computed_value(&to_computed_context)?
                    .to_length()
            } else {
                None
            }
        };
        let width = svg_data.width.and_then(attr_to_computed);
        let height = svg_data.height.and_then(attr_to_computed);

        // `SVGElementData::ratio_from_view_box` parses `viewBox` with the
        // integer parsers, so `viewBox="0 0 24.5 12.25"` contributes no
        // intrinsic ratio at all. The native path parses SVG's number grammar
        // instead, via the viewport it will also use to place the subtree.
        let viewport = SVGViewport::new(
            svg_data.view_box.map(|value| &**value),
            svg_data.preserve_aspect_ratio.map(|value| &**value),
        );
        let ratio = match (width, height) {
            (Some(width), Some(height)) if !width.is_zero() && !height.is_zero() => {
                Some(width.px() / height.px())
            },
            _ if native_svg_enabled() => viewport.aspect_ratio(),
            _ => svg_data.ratio_from_view_box(),
        };

        let natural_size = NaturalSizes {
            width: width.map(|w| Au::from_f32_px(w.px())),
            height: height.map(|h| Au::from_f32_px(h.px())),
            ratio,
        };

        let svg_source = match svg_data.source {
            None => {
                // The SVGSVGElement is not yet serialized, so we add it to a list
                // and hand it over to script to peform the serialization.
                context
                    .image_resolver
                    .queue_svg_element_for_serialization(node);
                None
            },
            // If `svg_source_result` is `Err()`, it means that the previous attempt
            // had errored, then don't attempt to serialize again.
            Some(svg_source_result) => svg_source_result.ok(),
        };

        let cached_image = svg_source.and_then(|svg_source| {
            // The serialized copy is rasterized with no CSS context, so
            // `currentColor` inside it would resolve to black instead of the
            // element's computed `color`, and selector-driven styling (class
            // rules for `fill`/`stroke`/…) would be lost entirely. Carry the
            // computed `color` into the document as a root attribute and the
            // subtree's computed SVG paint properties as a generated
            // stylesheet keyed by the `data-servo-style-id` attributes that
            // serialization stamped; the rewritten URL also becomes the cache
            // key, so the same markup rasterizes once per resolved style
            // state and restyles re-rasterize naturally.
            let color = node
                .style(&context.style_context)
                .clone_color()
                .to_css_string();
            let flattened_rules = collect_flattened_svg_style_rules(node);
            let svg_source =
                inject_computed_styles_into_svg_source(&svg_source, &color, &flattened_rules)
                    .unwrap_or(svg_source);
            context
                .image_resolver
                .get_cached_image_for_url(
                    node.opaque(),
                    svg_source,
                    LayoutImageDestination::BoxTreeConstruction,
                    InternalRequest::Yes,
                )
                .ok()
        });

        let vector_image = cached_image.map(|image| match image {
            Image::Vector(mut vector_image) => {
                vector_image.svg_id = Some(svg_data.svg_id);
                vector_image
            },
            _ => unreachable!("SVG element can't contain a raster image."),
        });

        let native =
            svg::integration::build_native(node, viewport, &natural_size, context);

        (
            ReplacedContentKind::SVGElement {
                vector_image,
                native,
                has_viewbox: svg_data.view_box.is_some(),
            },
            natural_size,
        )
    }

    fn from_content_property(node: ServoLayoutNode<'_>, context: &LayoutContext) -> Option<Self> {
        // If the `content` property is a single image URL, non-replaced boxes
        // and images get replaced with the given image.
        if let Content::Items(GenericContentItems { items, .. }) =
            node.style(&context.style_context).clone_content() &&
            let [GenericContentItem::Image(image)] = items.as_slice()
        {
            // Invalid images are treated as zero-sized.
            let mut replaced_contents = Self::from_image(node, context, image)
                .unwrap_or_else(|| Self::zero_sized_invalid_image(node));

            replaced_contents.is_content_replacement = true;
            node.clear_fragments_and_dirty_fragment_caches_of_descendants();
            return Some(replaced_contents);
        }
        None
    }

    pub fn from_image_url(
        node: ServoLayoutNode<'_>,
        context: &LayoutContext,
        image_url: &ComputedUrl,
    ) -> Option<Self> {
        let ComputedUrl::Valid(image_url) = image_url else {
            return None;
        };
        let (image, width, height) = match context.image_resolver.get_or_request_image_or_meta(
            node.opaque(),
            image_url.clone().into(),
            LayoutImageDestination::BoxTreeConstruction,
            InternalRequest::No,
        ) {
            LayoutImageCacheResult::DataAvailable(img_or_meta) => match img_or_meta {
                ImageOrMetadataAvailable::ImageAvailable { image, .. } => {
                    if let Image::Raster(image) = &image {
                        context
                            .image_resolver
                            .handle_animated_image(node.opaque(), image.clone());
                    }
                    let metadata = image.metadata();
                    (Some(image), metadata.width as f32, metadata.height as f32)
                },
                ImageOrMetadataAvailable::MetadataAvailable(metadata, _id) => {
                    (None, metadata.width as f32, metadata.height as f32)
                },
            },
            LayoutImageCacheResult::Pending | LayoutImageCacheResult::LoadError => return None,
        };
        Some(Self {
            kind: ReplacedContentKind::Image(ImageInfo {
                image,
                showing_broken_image_icon: false,
                url: Some(image_url.clone().into()),
            }),
            is_content_replacement: false,
            natural_size: NaturalSizes::from_width_and_height(width, height),
            base_fragment_info: node.into(),
        })
    }

    pub fn from_image(
        element: ServoLayoutNode<'_>,
        context: &LayoutContext,
        image: &ComputedImage,
    ) -> Option<Self> {
        match image {
            ComputedImage::Url(image_url) => Self::from_image_url(element, context, image_url),
            _ => None, // TODO
        }
    }

    pub(crate) fn zero_sized_invalid_image(node: ServoLayoutNode<'_>) -> Self {
        Self {
            kind: ReplacedContentKind::Image(ImageInfo {
                image: None,
                showing_broken_image_icon: false,
                url: None,
            }),
            is_content_replacement: false,
            natural_size: NaturalSizes::from_width_and_height(0., 0.),
            base_fragment_info: node.into(),
        }
    }

    #[inline]
    fn is_broken_image(&self) -> bool {
        matches!(&self.kind, ReplacedContentKind::Image(image_info) if image_info.showing_broken_image_icon)
    }

    #[inline]
    fn content_size(
        &self,
        axis: Direction,
        preferred_aspect_ratio: Option<AspectRatio>,
        get_size_in_opposite_axis: &dyn Fn() -> SizeConstraint,
        get_fallback_size: &dyn Fn() -> Au,
    ) -> Au {
        let Some(ratio) = preferred_aspect_ratio else {
            return get_fallback_size();
        };
        let transfer = |size| ratio.compute_dependent_size(axis, size);
        match get_size_in_opposite_axis() {
            SizeConstraint::Definite(size) => transfer(size),
            SizeConstraint::MinMax(min_size, max_size) => get_fallback_size()
                .clamp_between_extremums(transfer(min_size), max_size.map(transfer)),
        }
    }

    fn calculate_fragment_rect(
        &self,
        style: &ServoArc<ComputedValues>,
        size: PhysicalSize<Au>,
    ) -> (PhysicalSize<Au>, PhysicalRect<Au>) {
        if let ReplacedContentKind::Image(ImageInfo {
            image: Some(Image::Raster(image)),
            showing_broken_image_icon: true,
            url: _,
        }) = &self.kind
        {
            let size = Size2D::new(
                Au::from_f32_px(image.metadata.width as f32),
                Au::from_f32_px(image.metadata.height as f32),
            )
            .min(size);
            return (PhysicalSize::zero(), size.into());
        }

        let natural_size = PhysicalSize::new(
            self.natural_size.width.unwrap_or(size.width),
            self.natural_size.height.unwrap_or(size.height),
        );

        let object_fit_size = self.natural_size.ratio.map_or(size, |width_over_height| {
            let preserve_aspect_ratio_with_comparison =
                |size: PhysicalSize<Au>, comparison: fn(&Au, &Au) -> bool| {
                    let candidate_width = size.height.scale_by(width_over_height);
                    if comparison(&candidate_width, &size.width) {
                        return PhysicalSize::new(candidate_width, size.height);
                    }

                    let candidate_height = size.width.scale_by(1. / width_over_height);
                    debug_assert!(comparison(&candidate_height, &size.height));
                    PhysicalSize::new(size.width, candidate_height)
                };

            match style.clone_object_fit() {
                ObjectFit::Fill => size,
                ObjectFit::Contain => preserve_aspect_ratio_with_comparison(size, PartialOrd::le),
                ObjectFit::Cover => preserve_aspect_ratio_with_comparison(size, PartialOrd::ge),
                ObjectFit::None => natural_size,
                ObjectFit::ScaleDown => {
                    preserve_aspect_ratio_with_comparison(size.min(natural_size), PartialOrd::le)
                },
            }
        });

        let object_position = style.clone_object_position();
        let horizontal_position = object_position
            .horizontal
            .to_used_value(size.width - object_fit_size.width);
        let vertical_position = object_position
            .vertical
            .to_used_value(size.height - object_fit_size.height);

        let object_position = PhysicalPoint::new(horizontal_position, vertical_position);
        (
            object_fit_size,
            PhysicalRect::new(object_position, object_fit_size),
        )
    }

    pub fn make_fragments(
        &self,
        layout_context: &LayoutContext,
        style: &ServoArc<ComputedValues>,
        size: PhysicalSize<Au>,
    ) -> Vec<Fragment> {
        let (object_fit_size, rect) = self.calculate_fragment_rect(style, size);
        let clip = PhysicalRect::new(PhysicalPoint::origin(), size);

        let base = BaseFragment::new(self.base_fragment_info, style.clone().into(), rect);
        match &self.kind {
            ReplacedContentKind::Image(image_info) => image_info
                .image
                .as_ref()
                .and_then(|image| match image {
                    Image::Raster(raster_image) => raster_image.id,
                    Image::Vector(vector_image) => {
                        let scale = layout_context.style_context.device_pixel_ratio();
                        let width = object_fit_size.width.scale_by(scale.0).to_px();
                        let height = object_fit_size.height.scale_by(scale.0).to_px();
                        let size = Size2D::new(width, height);
                        let tag = self.base_fragment_info.tag?;
                        layout_context
                            .image_resolver
                            .rasterize_vector_image(
                                vector_image.id,
                                size,
                                tag.node,
                                vector_image.svg_id,
                            )
                            .and_then(|i| i.id)
                    },
                })
                .map(|image_key| {
                    Fragment::Image(Arc::new(ImageFragment {
                        base,
                        clip,
                        image_key: Some(image_key),
                        showing_broken_image_icon: image_info.showing_broken_image_icon,
                        url: image_info.url.clone(),
                    }))
                })
                .into_iter()
                .collect(),
            ReplacedContentKind::Video(video_info) => {
                vec![Fragment::Image(Arc::new(ImageFragment {
                    base,
                    clip,
                    image_key: video_info.image_key,
                    showing_broken_image_icon: false,
                    url: None,
                }))]
            },
            ReplacedContentKind::IFrame(iframe) => {
                let size = Size2D::new(rect.size.width.to_f32_px(), rect.size.height.to_f32_px());
                let hidpi_scale_factor = layout_context.style_context.device_pixel_ratio();

                layout_context.iframe_sizes.lock().insert(
                    iframe.browsing_context_id,
                    IFrameSize {
                        browsing_context_id: iframe.browsing_context_id,
                        pipeline_id: iframe.pipeline_id,
                        viewport_details: ViewportDetails {
                            size,
                            hidpi_scale_factor: Scale::new(hidpi_scale_factor.0),
                            device_size: layout_context.device_size.cast_unit(),
                        },
                    },
                );
                vec![Fragment::IFrame(Arc::new(IFrameFragment {
                    base,
                    pipeline_id: iframe.pipeline_id,
                }))]
            },
            ReplacedContentKind::Canvas(canvas_info) => {
                if self.natural_size.width == Some(Au::zero()) ||
                    self.natural_size.height == Some(Au::zero())
                {
                    return vec![];
                }

                let Some(image_key) = canvas_info.source else {
                    return vec![];
                };

                vec![Fragment::Image(Arc::new(ImageFragment {
                    base,
                    clip,
                    image_key: Some(image_key),
                    showing_broken_image_icon: false,
                    url: None,
                }))]
            },
            ReplacedContentKind::SVGElement {
                vector_image,
                has_viewbox,
                native,
            } => {
                if let Some(native) = native {
                    return svg::integration::make_fragments(layout_context, native, base, clip);
                }

                let Some(vector_image) = vector_image else {
                    return vec![];
                };

                if !has_viewbox {
                    base.set_rect(
                        PhysicalSize::new(
                            vector_image
                                .metadata
                                .width
                                .try_into()
                                .map_or(MAX_AU, Au::from_px),
                            vector_image
                                .metadata
                                .height
                                .try_into()
                                .map_or(MAX_AU, Au::from_px),
                        )
                        .into(),
                    );
                }

                let scale = layout_context.style_context.device_pixel_ratio();
                let content_size = base.rect().size;
                let raster_size = Size2D::new(
                    content_size.width.scale_by(scale.0).to_px(),
                    content_size.height.scale_by(scale.0).to_px(),
                );

                let tag = self.base_fragment_info.tag.unwrap();
                layout_context
                    .image_resolver
                    .rasterize_vector_image(
                        vector_image.id,
                        raster_size,
                        tag.node,
                        vector_image.svg_id,
                    )
                    .and_then(|image| image.id)
                    .map(|image_key| {
                        Fragment::Image(Arc::new(ImageFragment {
                            base,
                            clip,
                            image_key: Some(image_key),
                            showing_broken_image_icon: false,
                            url: None,
                        }))
                    })
                    .into_iter()
                    .collect()
            },
            ReplacedContentKind::Audio => vec![],
        }
    }

    pub(crate) fn preferred_aspect_ratio(
        &self,
        style: &ComputedValues,
        padding_border_sums: &LogicalVec2<Au>,
    ) -> Option<AspectRatio> {
        if matches!(self.kind, ReplacedContentKind::Audio) {
            // This isn't specified, but other browsers don't support `aspect-ratio` on `<audio>`.
            // See <https://phabricator.services.mozilla.com/D118245>
            return None;
        }
        if self.is_broken_image() {
            // This isn't specified, but when an image is broken, we should prefer to the aspect
            // ratio from the style, rather than the aspect ratio from the broken image icon.
            // Note that the broken image icon *does* affect the content size of the image
            // though as we want the image to be as big as the icon if the size was not specified
            // in the style.
            style.preferred_aspect_ratio(None, padding_border_sums)
        } else {
            style.preferred_aspect_ratio(self.natural_size.ratio, padding_border_sums)
        }
    }

    /// The inline size that would result from combining the natural size
    /// and the default object size, but disregarding the specified size.
    /// <https://drafts.csswg.org/css-images-3/#natural-dimensions>
    /// <https://drafts.csswg.org/css-images-3/#default-object-size>
    /// <https://drafts.csswg.org/css-images-3/#specified-size>
    pub(crate) fn fallback_inline_size(&self, writing_mode: WritingMode) -> Au {
        if writing_mode.is_horizontal() {
            self.natural_size.width.unwrap_or_else(|| Au::from_px(300))
        } else {
            self.natural_size.height.unwrap_or_else(|| Au::from_px(150))
        }
    }

    /// The block size that would result from combining the natural size
    /// and the default object size, but disregarding the specified size.
    /// <https://drafts.csswg.org/css-images-3/#natural-dimensions>
    /// <https://drafts.csswg.org/css-images-3/#default-object-size>
    /// <https://drafts.csswg.org/css-images-3/#specified-size>
    pub(crate) fn fallback_block_size(&self, writing_mode: WritingMode) -> Au {
        if writing_mode.is_horizontal() {
            self.natural_size.height.unwrap_or_else(|| Au::from_px(150))
        } else {
            self.natural_size.width.unwrap_or_else(|| Au::from_px(300))
        }
    }

    pub(crate) fn logical_natural_sizes(
        &self,
        writing_mode: WritingMode,
    ) -> LogicalVec2<Option<Au>> {
        if writing_mode.is_horizontal() {
            LogicalVec2 {
                inline: self.natural_size.width,
                block: self.natural_size.height,
            }
        } else {
            LogicalVec2 {
                inline: self.natural_size.height,
                block: self.natural_size.width,
            }
        }
    }

    #[inline]
    pub(crate) fn layout_style<'a>(&self, base: &'a LayoutBoxBase) -> LayoutStyle<'a> {
        LayoutStyle::Default(&base.style)
    }

    pub(crate) fn layout(
        &self,
        layout_context: &LayoutContext,
        containing_block_for_children: &ContainingBlock,
        preferred_aspect_ratio: Option<AspectRatio>,
        base: &LayoutBoxBase,
        lazy_block_size: &LazySize,
    ) -> IndependentFormattingContextLayoutResult {
        let writing_mode = base.style.writing_mode;
        let inline_size = containing_block_for_children.size.inline;
        let content_block_size = self.content_size(
            Direction::Block,
            preferred_aspect_ratio,
            &|| SizeConstraint::Definite(inline_size),
            &|| self.fallback_block_size(writing_mode),
        );
        let size = LogicalVec2 {
            inline: inline_size,
            block: lazy_block_size.resolve(|| content_block_size),
        }
        .to_physical_size(writing_mode);
        IndependentFormattingContextLayoutResult {
            baselines: Default::default(),
            collapsible_margins_in_children: CollapsedBlockMargins::zero(),
            content_block_size,
            content_inline_size_for_table: None,
            // The result doesn't depend on `containing_block_for_children.size.block`,
            // but it depends on `lazy_block_size`, which is probably tied to that.
            depends_on_block_constraints: true,
            fragments: self.make_fragments(layout_context, &base.style, size),
            specific_layout_info: None,
        }
    }
}

impl ComputeInlineContentSizes for ReplacedContents {
    fn compute_inline_content_sizes(
        &self,
        _: &LayoutContext,
        constraint_space: &ConstraintSpace,
    ) -> InlineContentSizesResult {
        let inline_content_size = self.content_size(
            Direction::Inline,
            constraint_space.preferred_aspect_ratio,
            &|| constraint_space.block_size,
            &|| self.fallback_inline_size(constraint_space.style.writing_mode),
        );
        InlineContentSizesResult {
            sizes: inline_content_size.into(),
            depends_on_block_constraints: constraint_space.preferred_aspect_ratio.is_some(),
        }
    }
}

fn try_to_parse_image_data_url(string: &str) -> Option<Url> {
    if !string.starts_with("data:") {
        return None;
    }
    let data_url = DataUrl::process(string).ok()?;
    let mime_type = data_url.mime_type();
    if mime_type.type_ != "image" {
        return None;
    }

    // TODO: Find a better way to test for supported image formats. Currently this type of check is
    // repeated several places in Servo, but should be centralized somehow.
    if !matches!(
        mime_type.subtype.as_str(),
        "png" | "jpeg" | "gif" | "webp" | "bmp" | "ico"
    ) {
        return None;
    }

    Url::parse(string).ok()
}

/// Generates a stylesheet flattening each subtree element's computed SVG
/// paint properties into rules keyed by the `data-servo-style-id` attributes
/// that `SVGSVGElement` serialization stamped, walking the DOM subtree in the
/// same preorder. Declarations are `!important` so they take precedence over
/// presentation attributes and inline `style` in the serialized markup —
/// computed values already reflect the full cascade. Elements the style
/// system skipped (e.g. inside a `display: none` subtree) contribute no rule.
fn collect_flattened_svg_style_rules(node: ServoLayoutNode<'_>) -> String {
    fn visit(node: ServoLayoutNode<'_>, index: &mut u32, rules: &mut String) {
        if node.as_element().is_none() {
            return;
        }
        let id = *index;
        *index += 1;
        if let Some(style) = node
            .as_element()
            .and_then(|element| element.style_data())
            .map(|style_data| style_data.element_data.borrow())
            .and_then(|data| data.styles.get_primary().cloned())
        {
            append_flattened_svg_style_rule(id, &style, id == 0, rules);
        }
        for child in node.dom_children() {
            visit(child, index, rules);
        }
    }

    let mut rules = String::new();
    let mut index = 0;
    visit(node, &mut index, &mut rules);
    rules
}

fn append_flattened_svg_style_rule(
    id: u32,
    style: &ComputedValues,
    is_root: bool,
    rules: &mut String,
) {
    use std::fmt::Write as _;

    let mut declarations = String::new();
    let mut push = |name: &str, value: String| {
        let _ = write!(declarations, "{name}:{value}!important;");
    };

    // Resolve `currentcolor` here rather than relying on the rasterizer:
    // svgtypes parses the keyword case-sensitively as `currentColor`, so
    // stylo's lowercase computed serialization would fail to parse, and the
    // computed `color` is on hand anyway.
    let color = style.clone_color().to_css_string();
    let resolve_current_color = |paint_css: String| {
        if paint_css == "currentcolor" {
            color.clone()
        } else {
            paint_css
        }
    };

    // Computed url() values are absolutized against the document base, but
    // the rasterizer resolves paint-server references only as local
    // fragments (`url(#id)`) within the serialized document — reduce them
    // back to their fragment.
    let relativize_paint_server = |paint_css: String| {
        let Some(start) = paint_css.find("url(") else {
            return paint_css;
        };
        let Some(relative_end) = paint_css[start..].find(')') else {
            return paint_css;
        };
        let end = start + relative_end;
        let inner = paint_css[start + 4..end].trim_matches(['"', '\'']);
        let Some(hash) = inner.rfind('#') else {
            return paint_css;
        };
        let fragment = &inner[hash..];
        if fragment.len() <= 1 {
            return paint_css;
        }
        format!(
            "{}url({}){}",
            &paint_css[..start],
            fragment,
            &paint_css[end + 1..]
        )
    };
    let flatten_paint =
        |paint_css: String| relativize_paint_server(resolve_current_color(paint_css));

    let svg = style.get_inherited_svg();
    push("fill", flatten_paint(svg.fill.to_css_string()));
    push("fill-opacity", svg.fill_opacity.to_css_string());
    push("fill-rule", svg.fill_rule.to_css_string());
    push("stroke", flatten_paint(svg.stroke.to_css_string()));
    push("stroke-width", svg.stroke_width.to_css_string());
    push("stroke-linecap", svg.stroke_linecap.to_css_string());
    push("stroke-linejoin", svg.stroke_linejoin.to_css_string());
    push("stroke-miterlimit", svg.stroke_miterlimit.to_css_string());
    push("stroke-dasharray", svg.stroke_dasharray.to_css_string());
    push("stroke-dashoffset", svg.stroke_dashoffset.to_css_string());
    push("stroke-opacity", svg.stroke_opacity.to_css_string());
    push("color", color.clone());
    push(
        "visibility",
        style.get_inherited_box().visibility.to_css_string(),
    );
    // Text styling: without these the rasterizer falls back to its default
    // font family, and if that family is absent from the system the whole
    // text span is dropped rather than substituted. Computed `font-size` is
    // already absolute, so em/rem-based sizes arrive resolved.
    let font = style.get_font();
    push("font-family", font.font_family.to_css_string());
    push("font-size", font.font_size.to_css_string());
    push("font-weight", font.font_weight.to_css_string());
    push("font-style", font.font_style.to_css_string());
    // The root `<svg>` generates a real box, so Servo applies its `opacity`
    // and `transform` natively during painting — flattening them into the
    // rasterization as well would apply them twice. Boxless descendants get
    // both here, with `transform` converted to the unitless `matrix()` form
    // (svgtypes rejects CSS functional forms with units, and non-matrix 2D
    // transforms all reduce to one); transforms needing a reference box
    // (percentages) or a third dimension are skipped. `transform-origin` is
    // not carried over — SVG's attribute semantics (origin at 0 0) apply.
    if !is_root {
        push("opacity", style.get_effects().opacity.to_string());

        let transform = &style.get_box().transform;
        if !transform.0.is_empty() &&
            let Ok((matrix, is_3d)) = transform.to_transform_3d_matrix(None) &&
            !is_3d
        {
            push(
                "transform",
                format!(
                    "matrix({}, {}, {}, {}, {}, {})",
                    matrix.m11, matrix.m12, matrix.m21, matrix.m22, matrix.m41, matrix.m42
                ),
            );
        }
    }
    // `display` is deliberately not flattened: Servo computes `display: none`
    // for elements inside a replaced `<svg>` subtree (they generate no boxes),
    // which says nothing about author intent — emitting it would hide every
    // shape. CSS-driven `display: none` on SVG descendants therefore still
    // isn't honored by rasterization; `visibility: hidden` is.

    let _ = write!(rules, "[data-servo-style-id=\"{id}\"]{{{declarations}}}");
}

/// Escapes text for embedding in XML character data, so CSS values that
/// happen to contain markup-significant characters can't derail parsing.
fn escape_xml_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

/// Rewrites a serialized inline-SVG data URL so its root carries the
/// element's computed CSS `color` as a presentation attribute (unless the
/// markup already declares one) and, when `flattened_rules` is non-empty, a
/// `<style>` child carrying the subtree's flattened computed styles. Returns
/// `None` (leaving the source untouched) for anything unexpected.
fn inject_computed_styles_into_svg_source(
    source: &ServoUrl,
    color_css: &str,
    flattened_rules: &str,
) -> Option<ServoUrl> {
    use base64::Engine as _;

    let base64_payload = source
        .as_str()
        .strip_prefix("data:image/svg+xml;base64,")?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(base64_payload)
        .ok()?;
    let mut xml = String::from_utf8(decoded).ok()?;

    let tag_start = xml.find("<svg")?;
    // Require a real `<svg` tag boundary, not e.g. `<svgfoo`.
    let after_name = tag_start + "<svg".len();
    if !xml[after_name..]
        .chars()
        .next()
        .is_some_and(|next| next.is_ascii_whitespace() || next == '>' || next == '/')
    {
        return None;
    }
    let tag_end = tag_start + xml[tag_start..].find('>')?;
    let open_tag = &xml[tag_start..tag_end];
    let root_is_self_closing = open_tag.ends_with('/');

    // A `color` attribute already present on the root wins. The whitespace
    // check keeps `stop-color=` and friends from matching.
    let has_color_attribute = open_tag.match_indices("color=").any(|(index, _)| {
        open_tag[..index]
            .chars()
            .next_back()
            .is_some_and(|preceding| preceding.is_ascii_whitespace())
    });

    let inject_color = !has_color_attribute &&
        // Attribute values are CSS color serializations like `rgb(1, 2, 3)`;
        // refuse anything that could break out of the quoted attribute.
        !color_css.contains(['"', '<', '>', '&']);

    // A self-closing root has no children to style (and nowhere to put the
    // stylesheet); the root `<svg>` container itself paints nothing.
    let inject_rules = !flattened_rules.is_empty() && !root_is_self_closing;

    if !inject_color && !inject_rules {
        return None;
    }

    // Insert at the later position first so the earlier one stays valid.
    if inject_rules {
        xml.insert_str(
            tag_end + 1,
            &format!("<style>{}</style>", escape_xml_text(flattened_rules)),
        );
    }
    if inject_color {
        xml.insert_str(after_name, &format!(" color=\"{color_css}\""));
    }

    let reencoded = base64::engine::general_purpose::STANDARD.encode(xml);
    ServoUrl::parse(&format!("data:image/svg+xml;base64,{reencoded}")).ok()
}
