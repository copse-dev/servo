/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! SVG's `<number>` list grammar.
//!
//! The parser lives in `layout_api` because `SVGElementData::ratio_from_view_box`
//! needs it too; this is only a re-export so the SVG modules can keep saying
//! `super::number::NumberListParser`.

pub(crate) use layout_api::svg_number::NumberListParser;
