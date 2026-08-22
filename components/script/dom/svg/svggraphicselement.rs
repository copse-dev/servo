/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix};
use stylo_dom::ElementState;

use crate::dom::bindings::inheritance::Castable;
use crate::dom::document::Document;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::bindings::codegen::Bindings::SVGGraphicsElementBinding::{
    SVGBoundingBoxOptions, SVGGraphicsElementMethods,
};
use crate::dom::bindings::root::DomRoot;
use crate::dom::geometry::domrect::DOMRect;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::svg::svgelement::SVGElement;

#[dom_struct]
pub(crate) struct SVGGraphicsElement {
    svgelement: SVGElement,
}

impl SVGGraphicsElement {
    pub(crate) fn new_inherited(
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGGraphicsElement {
        SVGGraphicsElement::new_inherited_with_state(
            ElementState::empty(),
            tag_name,
            prefix,
            document,
        )
    }

    pub(crate) fn new_inherited_with_state(
        state: ElementState,
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGGraphicsElement {
        SVGGraphicsElement {
            svgelement: SVGElement::new_inherited_with_state(state, tag_name, prefix, document),
        }
    }
}

impl SVGGraphicsElementMethods<crate::DomTypeHolder> for SVGGraphicsElement {
    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGraphicsElement__getBBox>
    ///
    /// The *object* bounding box: the geometry's extent in this element's own
    /// user space, before its own `transform`, and excluding stroke, markers
    /// and clipping. The options argument selects between those variants and
    /// is not honoured yet — only the default (fill-only) box is computed, so
    /// a non-default request returns the same box rather than a wrong one.
    ///
    /// Returns an empty rect for elements with no geometry. With
    /// `layout.svg.native.enabled` off, only direct children of the `<svg>`
    /// resolve: `svg > * { display: none }` gives them computed styles but
    /// prunes the traversal below them, so anything inside a `<g>` reports an
    /// empty box rather than a wrong one.
    fn GetBBox(
        &self,
        cx: &mut js::context::JSContext,
        _options: &SVGBoundingBoxOptions,
    ) -> DomRoot<DOMRect> {
        let window = self.upcast::<Node>().owner_window();
        let geometry = window
            .svg_geometry_query(self.upcast::<Node>())
            .unwrap_or_default();
        DOMRect::new(
            cx,
            window.upcast(),
            geometry.x as f64,
            geometry.y as f64,
            geometry.width as f64,
            geometry.height as f64,
        )
    }
}

impl VirtualMethods for SVGGraphicsElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGElement>() as &dyn VirtualMethods)
    }
}
