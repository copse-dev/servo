/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix};
use stylo_dom::ElementState;

use crate::dom::bindings::inheritance::Castable;
use crate::dom::document::Document;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::bindings::codegen::Bindings::SVGGeometryElementBinding::SVGGeometryElementMethods;
use layout_api::{SVGPointAnswer, SVGPointQuery};

use crate::dom::bindings::codegen::Bindings::DOMPointBinding::DOMPointInit;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::DomRoot;
use crate::dom::geometry::dompoint::DOMPoint;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::svg::svggraphicselement::SVGGraphicsElement;

#[dom_struct]
pub(crate) struct SVGGeometryElement {
    svggraphicselement: SVGGraphicsElement,
}

impl SVGGeometryElement {
    pub(crate) fn new_inherited(
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGGeometryElement {
        SVGGeometryElement::new_inherited_with_state(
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
    ) -> SVGGeometryElement {
        SVGGeometryElement {
            svggraphicselement: SVGGraphicsElement::new_inherited_with_state(
                state, tag_name, prefix, document,
            ),
        }
    }
}

impl SVGGeometryElementMethods<crate::DomTypeHolder> for SVGGeometryElement {
    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGeometryElement__getTotalLength>
    ///
    /// The path's real geometric length in user units.
    ///
    /// `pathLength` deliberately does *not* scale this. It calibrates
    /// distance-along-path for *rendering* — dashes, markers, `textPath` — and
    /// not for the DOM. WPT pins it down:
    /// `svg/types/scripted/SVGGeometryElement.getTotalLength-01.svg` sets
    /// `pathLength="1000"` on a 200-unit path and asserts 200.
    ///
    /// Returns 0 for elements with no geometry. With
    /// `layout.svg.native.enabled` off, only direct children of the `<svg>`
    /// resolve — see `getBBox`.
    fn GetTotalLength(&self) -> Finite<f32> {
        let node = self.upcast::<Node>();
        let length = node
            .owner_window()
            .svg_geometry_query(node)
            .map_or(0., |geometry| geometry.total_length);
        Finite::wrap(if length.is_finite() { length } else { 0. })
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGeometryElement__isPointInFill>
    ///
    /// The point is in the element's own user space, so no transform applies.
    /// Honours `fill-rule`, which is the whole reason this is not a bounding
    /// box test.
    fn IsPointInFill(&self, point: &DOMPointInit) -> bool {
        self.point_query(SVGPointQuery::InFill {
            x: point.x as f32,
            y: point.y as f32,
        })
        .is_some_and(|answer| matches!(answer, SVGPointAnswer::Contains(true)))
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGeometryElement__isPointInStroke>
    ///
    /// Dashes are ignored: a dashed stroke is one region, not a row of them.
    fn IsPointInStroke(&self, point: &DOMPointInit) -> bool {
        self.point_query(SVGPointQuery::InStroke {
            x: point.x as f32,
            y: point.y as f32,
        })
        .is_some_and(|answer| matches!(answer, SVGPointAnswer::Contains(true)))
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGeometryElement__getPointAtLength>
    ///
    /// Distances outside the path clamp to its ends. The distance is in user
    /// units, not `pathLength` units — see `getTotalLength`.
    fn GetPointAtLength(&self, cx: &mut js::context::JSContext, distance: Finite<f32>) -> DomRoot<DOMPoint> {
        let (x, y) = match self.point_query(SVGPointQuery::AtLength(*distance)) {
            Some(SVGPointAnswer::Point { x, y }) => (x as f64, y as f64),
            _ => (0., 0.),
        };
        DOMPoint::new(cx, &self.owner_global(), x, y, 0., 1.)
    }
}

impl SVGGeometryElement {
    fn point_query(&self, query: SVGPointQuery) -> Option<SVGPointAnswer> {
        let node = self.upcast::<Node>();
        node.owner_window().svg_point_query(node, query)
    }
}

impl VirtualMethods for SVGGeometryElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGGraphicsElement>() as &dyn VirtualMethods)
    }
}
