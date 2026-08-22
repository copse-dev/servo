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
use web_atoms::{local_name, ns};

use super::paint::{self, PercentageBasis};
use super::pservers::PaintServers;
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
pub(crate) fn build(
    svg_root: ServoLayoutNode<'_>,
    user_space_size: (f64, f64),
    font_context: &fonts::FontContext,
) -> SVGTree {
    let basis = PercentageBasis::for_viewport(user_space_size.0, user_space_size.1);
    // One scan of the subtree up front, so a shape referencing a gradient does
    // not have to search for it. Skipped entirely when there are none.
    let paint_servers = PaintServers::collect(svg_root);
    let context = BuildContext {
        basis,
        paint_servers,
        font_context,
    };
    let mut root = SVGGroup {
        transform: Affine::IDENTITY,
        opacity: 1.,
        clip: None,
        children: Vec::new(),
    };
    append_children(svg_root, &context, 0, &mut root.children);
    SVGTree { root }
}

/// What the walk needs at every node.
pub(crate) struct BuildContext<'dom, 'font> {
    pub basis: PercentageBasis,
    pub paint_servers: PaintServers<'dom>,
    pub font_context: &'font fonts::FontContext,
}

/// How deep `<use>` may nest before the walk gives up.
///
/// A `<use>` can reference a group containing another `<use>`, and nothing
/// stops that being circular, which would otherwise hang layout rather than
/// render badly.
const MAX_USE_DEPTH: usize = 8;

fn append_children<'dom>(
    parent: ServoLayoutNode<'dom>,
    context: &BuildContext<'dom, '_>,
    use_depth: usize,
    out: &mut Vec<SVGNode>,
) {
    for child in parent.dom_children() {
        let Some(element) = child.as_element() else {
            // Text nodes only matter inside `<text>`, which is out of scope.
            continue;
        };
        let Some(style) = primary_style(element) else {
            // The style system skipped this element entirely.
            continue;
        };
        if let Some(node) = build_node(child, element, &style, context, use_depth) {
            out.push(node);
        }
    }
}

fn build_node<'dom>(
    node: ServoLayoutNode<'dom>,
    element: ServoLayoutElement<'dom>,
    style: &ComputedValues,
    context: &BuildContext<'dom, '_>,
    use_depth: usize,
) -> Option<SVGNode> {
    let basis = context.basis;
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

    if *name == local_name!("text") {
        return build_text(node, element, style, context);
    }
    // A `<tspan>` contributes its text to the enclosing `<text>`, which
    // measures the run as a whole, so it is not a node of its own.
    if *name == local_name!("tspan") {
        return None;
    }

    if *name == local_name!("use") {
        return build_use(node, element, style, context, use_depth);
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
        // A group's own bounds are not known before its children are built,
        // so an objectBoundingBox clip on a group is resolved against an empty
        // box and therefore hides it — the same answer as a degenerate box,
        // and better than silently ignoring the clip.
        let clip = match resolve::clip_path(style, &context.paint_servers, basis, kurbo::Rect::ZERO)
        {
            Some(resolve::ClipResolution::ClipEverything) => return None,
            Some(resolve::ClipResolution::Path(path)) => Some(path),
            None => None,
        };
        let mut group = SVGGroup {
            transform,
            opacity,
            clip,
            children: Vec::new(),
        };
        append_children(node, context, use_depth, &mut group.children);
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
    let (fill_paint, fill_rule) = resolve::fill(style, &current_color, &context.paint_servers);
    let mut stroke = resolve::stroke(style, &current_color, basis, &context.paint_servers);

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
        .then(|| fill_paint.is_visible().then_some((fill_paint, fill_rule)))
        .flatten();

    let clip = match resolve::clip_path(
        style,
        &context.paint_servers,
        basis,
        path.bounding_box(),
    ) {
        Some(resolve::ClipResolution::ClipEverything) => return None,
        Some(resolve::ClipResolution::Path(path)) => Some(path),
        None => None,
    };
    // Markers apply to the four vertex-bearing shapes only, and they render
    // even when the shape itself paints nothing — an invisible path with an
    // arrowhead is a legitimate way to draw just the arrowhead.
    let markable = *name == local_name!("path") ||
        *name == local_name!("line") ||
        *name == local_name!("polyline") ||
        *name == local_name!("polygon");
    let marker_defs = if markable {
        resolve::markers(style, &context.paint_servers)
    } else {
        [None, None, None]
    };
    let stroke_width = stroke.width;

    let shape = SVGShape {
        path,
        transform,
        opacity,
        fill,
        stroke: stroke.is_visible().then_some(stroke),
        clip,
    };
    let shape_visible = shape.fill.is_some() || shape.stroke.is_some();

    if marker_defs.iter().all(Option::is_none) {
        return shape_visible.then_some(SVGNode::Shape(shape));
    }

    // The markers share the shape's transform, so both go inside one group
    // carrying it; the shape's own transform slot goes back to the identity.
    let group_transform = shape.transform;
    let mut children = Vec::new();
    let positions = super::marker::positions(&shape.path);
    if shape_visible {
        children.push(SVGNode::Shape(SVGShape {
            transform: Affine::IDENTITY,
            ..shape
        }));
    }
    for position in &positions {
        let definition = match position.kind {
            super::marker::MarkerKind::Start => marker_defs[0],
            super::marker::MarkerKind::Mid => marker_defs[1],
            super::marker::MarkerKind::End => marker_defs[2],
        };
        let Some(definition) = definition else {
            continue;
        };
        let Some((placement, clip_rect)) = definition.geometry.place(position, stroke_width)
        else {
            continue;
        };
        let mut content = Vec::new();
        append_children(definition.node, context, use_depth + 1, &mut content);
        if content.is_empty() {
            continue;
        }
        let marker_opacity = definition
            .node
            .as_element()
            .and_then(primary_style)
            .map_or(1., |marker_style| resolve::opacity(&marker_style));
        children.push(SVGNode::Group(SVGGroup {
            transform: placement,
            opacity: marker_opacity,
            clip: Some(clip_rect.to_path(0.1)),
            children: content,
        }));
    }
    (!children.is_empty()).then(|| {
        SVGNode::Group(SVGGroup {
            transform: group_transform,
            opacity: 1.,
            clip: None,
            children,
        })
    })
}

/// `<text>`: a single shaped run, positioned by `x`/`y` and `text-anchor`.
fn build_text<'dom>(
    node: ServoLayoutNode<'dom>,
    element: ServoLayoutElement<'dom>,
    style: &ComputedValues,
    context: &BuildContext<'dom, '_>,
) -> Option<SVGNode> {
    if !resolve::is_visible(style) {
        return None;
    }
    let opacity = resolve::opacity(style);
    if opacity == 0. {
        return None;
    }
    let basis = context.basis;
    let measured = super::text::measure(node, element, style, context.font_context, basis)?;

    let current_color = style.get_inherited_text().clone_color();
    let (fill_paint, fill_rule) = resolve::fill(style, &current_color, &context.paint_servers);
    if !fill_paint.is_visible() {
        return None;
    }
    let hash_key = super::text::hash_key(&measured);
    let bounds = measured.bounds();
    let clip = match resolve::clip_path(style, &context.paint_servers, basis, bounds) {
        Some(resolve::ClipResolution::ClipEverything) => return None,
        Some(resolve::ClipResolution::Path(path)) => Some(path),
        None => None,
    };

    Some(SVGNode::Text(super::scene::SVGTextRun {
        run: std::sync::Arc::new(measured),
        transform: resolve::transform(element, style, basis),
        opacity,
        fill: Some((fill_paint, fill_rule)),
        clip,
        hash_key,
    }))
}

/// `<use>`: renders the element its `href` names, as if it had been placed
/// here.
///
/// <https://svgwg.org/svg2-draft/struct.html#UseElement>
///
/// Two departures from the spec, both deliberate. The referenced element keeps
/// the computed style it has where it is *defined*, not where it is *used*, so
/// inheritance through the `<use>` — most visibly `fill="currentColor"` on the
/// `<use>` itself — does not reach it; doing that properly needs a second
/// styling of the subtree in the use's inherited context, which is a shadow
/// tree, which Servo's `SVGUseElement` does not build. And `<symbol>` is
/// treated as a plain group, so a `viewBox` on it is ignored.
fn build_use<'dom>(
    node: ServoLayoutNode<'dom>,
    element: ServoLayoutElement<'dom>,
    style: &ComputedValues,
    context: &BuildContext<'dom, '_>,
    use_depth: usize,
) -> Option<SVGNode> {
    if use_depth >= MAX_USE_DEPTH {
        return None;
    }
    let href = element
        .attribute_as_str(&ns!(), &local_name!("href"))
        .or_else(|| element.attribute_as_str(&ns!(xlink), &local_name!("href")))?;
    let target = context.paint_servers.element(href)?;
    // A `<use>` may not reference itself, directly or through its own subtree.
    if target.opaque() == node.opaque() {
        return None;
    }
    let target_element = target.as_element()?;
    let target_style = primary_style(target_element)?;

    let basis = context.basis;
    // `x` and `y` are an extra translation on top of the use's own transform.
    let x = attribute_number(element, &local_name!("x"));
    let y = attribute_number(element, &local_name!("y"));
    let transform =
        resolve::transform(element, style, basis) * kurbo::Affine::translate((x, y));

    let opacity = resolve::opacity(style);
    if opacity == 0. {
        return None;
    }

    // The referenced element is rendered as though it were a child here, so it
    // is built at one greater depth and wrapped in the use's own transform.
    let name = target_element.local_name();
    let mut children = Vec::new();
    if *name == local_name!("symbol") || *name == local_name!("svg") {
        // `<symbol>` only renders through a `<use>`, so its children are
        // walked directly rather than going through `build_node`, which
        // deliberately refuses to render one.
        append_children(target, context, use_depth + 1, &mut children);
    } else if let Some(built) =
        build_node(target, target_element, &target_style, context, use_depth + 1)
    {
        children.push(built);
    }

    (!children.is_empty()).then(|| {
        SVGNode::Group(SVGGroup {
            transform,
            opacity,
            clip: None,
            children,
        })
    })
}

/// A bare number attribute, defaulting to 0 as SVG's geometry attributes do.
fn attribute_number(element: ServoLayoutElement<'_>, name: &web_atoms::LocalName) -> f64 {
    element
        .attribute_as_str(&ns!(), name)
        .and_then(|value| {
            let mut parser = super::number::NumberListParser::new(value);
            parser.next_number()
        })
        .unwrap_or(0.) as f64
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
