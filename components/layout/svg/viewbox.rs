/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Parsing for the `viewBox` and `preserveAspectRatio` attributes.
//!
//! These use SVG's own attribute grammar, not CSS's, so they cannot go through
//! stylo: `viewBox` is a `<list-of-four-numbers>` separated by comma-wsp, and
//! `preserveAspectRatio` is a keyword pair. See
//! <https://svgwg.org/svg2-draft/coords.html#ViewBoxAttribute> and
//! <https://svgwg.org/svg2-draft/coords.html#PreserveAspectRatioAttribute>.
//!
//! Note that `layout_api::SVGElementData::ratio_from_view_box` parses `viewBox`
//! with the *integer* parsers, so `viewBox="0 0 24.5 24"` yields no intrinsic
//! ratio at all. That is a pre-existing bug on the rasterization path; the
//! native path uses the number grammar below instead.

/// A parsed `viewBox`, guaranteed to have non-negative width and height.
///
/// A negative width or height is an error per spec (the element is not
/// rendered); a zero width or height disables rendering of the element. Both
/// cases parse to `None` here, so a `ViewBox` value is always usable.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ViewBox {
    pub min_x: f32,
    pub min_y: f32,
    pub width: f32,
    pub height: f32,
}

impl ViewBox {
    /// <https://svgwg.org/svg2-draft/coords.html#ViewBoxAttribute>
    pub(crate) fn parse(input: &str) -> Option<Self> {
        let mut parser = NumberListParser::new(input);
        let min_x = parser.next_number()?;
        let min_y = parser.next_number()?;
        let width = parser.next_number()?;
        let height = parser.next_number()?;
        if !parser.at_end() {
            return None;
        }
        // Negative is an error, zero disables rendering; neither yields a
        // usable viewport transform.
        if !(width > 0. && height > 0.) {
            return None;
        }
        Some(Self {
            min_x,
            min_y,
            width,
            height,
        })
    }

    pub(crate) fn aspect_ratio(&self) -> f32 {
        self.width / self.height
    }
}

/// The alignment half of `preserveAspectRatio`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum Align {
    /// `none` — scale non-uniformly so the viewBox exactly fills the viewport.
    None,
    XMinYMin,
    XMidYMin,
    XMaxYMin,
    XMinYMid,
    #[default]
    XMidYMid,
    XMaxYMid,
    XMinYMax,
    XMidYMax,
    XMaxYMax,
}

impl Align {
    /// The fraction of the leftover horizontal space placed before the
    /// content: 0 for `xMin`, 0.5 for `xMid`, 1 for `xMax`.
    pub(crate) fn x_fraction(&self) -> f32 {
        match self {
            Align::None => 0.,
            Align::XMinYMin | Align::XMinYMid | Align::XMinYMax => 0.,
            Align::XMidYMin | Align::XMidYMid | Align::XMidYMax => 0.5,
            Align::XMaxYMin | Align::XMaxYMid | Align::XMaxYMax => 1.,
        }
    }

    /// The fraction of the leftover vertical space placed before the content.
    pub(crate) fn y_fraction(&self) -> f32 {
        match self {
            Align::None => 0.,
            Align::XMinYMin | Align::XMidYMin | Align::XMaxYMin => 0.,
            Align::XMinYMid | Align::XMidYMid | Align::XMaxYMid => 0.5,
            Align::XMinYMax | Align::XMidYMax | Align::XMaxYMax => 1.,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum MeetOrSlice {
    /// Scale uniformly to fit the whole viewBox inside the viewport.
    #[default]
    Meet,
    /// Scale uniformly to cover the whole viewport.
    Slice,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PreserveAspectRatio {
    pub align: Align,
    pub meet_or_slice: MeetOrSlice,
}

impl PreserveAspectRatio {
    /// <https://svgwg.org/svg2-draft/coords.html#PreserveAspectRatioAttribute>
    ///
    /// An unparseable value falls back to the initial value, matching the
    /// error-handling other UAs apply to this attribute.
    pub(crate) fn parse_or_default(input: &str) -> Self {
        Self::parse(input).unwrap_or_default()
    }

    fn parse(input: &str) -> Option<Self> {
        let mut tokens = input.split_ascii_whitespace();
        let mut token = tokens.next()?;
        // `defer` is only meaningful on the `<image>` that references content,
        // never on the referenced `<svg>` itself, so it is accepted and
        // ignored here.
        if token == "defer" {
            token = tokens.next()?;
        }
        let align = match token {
            "none" => Align::None,
            "xMinYMin" => Align::XMinYMin,
            "xMidYMin" => Align::XMidYMin,
            "xMaxYMin" => Align::XMaxYMin,
            "xMinYMid" => Align::XMinYMid,
            "xMidYMid" => Align::XMidYMid,
            "xMaxYMid" => Align::XMaxYMid,
            "xMinYMax" => Align::XMinYMax,
            "xMidYMax" => Align::XMidYMax,
            "xMaxYMax" => Align::XMaxYMax,
            _ => return None,
        };
        let meet_or_slice = match tokens.next() {
            None => MeetOrSlice::Meet,
            Some("meet") => MeetOrSlice::Meet,
            Some("slice") => MeetOrSlice::Slice,
            Some(_) => return None,
        };
        if tokens.next().is_some() {
            return None;
        }
        Some(Self {
            align,
            meet_or_slice,
        })
    }
}

/// A comma-wsp separated list of SVG `<number>`s.
///
/// SVG's number grammar is not CSS's: it accepts a leading `+`, a bare `.5`,
/// and an exponent, but not units. `str::parse::<f32>` additionally accepts
/// `inf`, `nan` and hex floats, so the token is scanned by hand first.
struct NumberListParser<'a> {
    input: &'a str,
    position: usize,
    /// Set once a number has been read, after which a separator is required.
    expect_separator: bool,
}

impl<'a> NumberListParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            position: 0,
            expect_separator: false,
        }
    }

    fn rest(&self) -> &'a str {
        &self.input[self.position..]
    }

    /// comma-wsp: at most one comma, surrounded by any amount of whitespace.
    fn skip_comma_wsp(&mut self) -> bool {
        let mut saw_separator = false;
        let mut seen_comma = false;
        for character in self.rest().chars() {
            match character {
                ' ' | '\t' | '\r' | '\n' => {},
                ',' if !seen_comma => seen_comma = true,
                _ => break,
            }
            saw_separator = true;
            self.position += character.len_utf8();
        }
        saw_separator
    }

    fn at_end(&mut self) -> bool {
        self.skip_comma_wsp();
        self.rest().is_empty()
    }

    fn next_number(&mut self) -> Option<f32> {
        let had_separator = self.skip_comma_wsp();
        if self.expect_separator && !had_separator {
            return None;
        }

        let rest = self.rest();
        let mut end = 0;
        let bytes = rest.as_bytes();

        if matches!(bytes.first(), Some(b'+' | b'-')) {
            end += 1;
        }
        let integer_digits = bytes[end..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        end += integer_digits;

        let mut fraction_digits = 0;
        if bytes.get(end) == Some(&b'.') {
            end += 1;
            fraction_digits = bytes[end..]
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            end += fraction_digits;
        }
        if integer_digits == 0 && fraction_digits == 0 {
            return None;
        }

        if matches!(bytes.get(end), Some(b'e' | b'E')) {
            let mut exponent_end = end + 1;
            if matches!(bytes.get(exponent_end), Some(b'+' | b'-')) {
                exponent_end += 1;
            }
            let exponent_digits = bytes[exponent_end..]
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            // A trailing `e` with no digits is not part of the number; leave it
            // for the caller to reject as trailing garbage.
            if exponent_digits > 0 {
                end = exponent_end + exponent_digits;
            }
        }

        let number: f32 = rest[..end].parse().ok()?;
        if !number.is_finite() {
            return None;
        }
        self.position += end;
        self.expect_separator = true;
        Some(number)
    }
}

#[cfg(test)]
mod test {
    use super::{Align, MeetOrSlice, PreserveAspectRatio, ViewBox};

    fn view_box(min_x: f32, min_y: f32, width: f32, height: f32) -> Option<ViewBox> {
        Some(ViewBox {
            min_x,
            min_y,
            width,
            height,
        })
    }

    #[test]
    fn parses_the_number_grammar() {
        assert_eq!(ViewBox::parse("0 0 24 24"), view_box(0., 0., 24., 24.));
        assert_eq!(ViewBox::parse("0,0,24,24"), view_box(0., 0., 24., 24.));
        assert_eq!(
            ViewBox::parse("  0 , 0 , 24 , 24  "),
            view_box(0., 0., 24., 24.)
        );
        // Fractional values, which `ratio_from_view_box` cannot parse.
        assert_eq!(
            ViewBox::parse("0 0 24.5 12.25"),
            view_box(0., 0., 24.5, 12.25)
        );
        assert_eq!(ViewBox::parse("-.5 +.5 1e1 2E+1"), view_box(-0.5, 0.5, 10., 20.));
        assert_eq!(ViewBox::parse("0 0 1e-1 1"), view_box(0., 0., 0.1, 1.));
    }

    #[test]
    fn rejects_malformed_view_boxes() {
        assert_eq!(ViewBox::parse(""), None);
        assert_eq!(ViewBox::parse("0 0 24"), None);
        assert_eq!(ViewBox::parse("0 0 24 24 24"), None);
        // Two commas is not a valid comma-wsp separator.
        assert_eq!(ViewBox::parse("0,,0,24,24"), None);
        // Adjacent numbers need a separator.
        assert_eq!(ViewBox::parse("0 0 24 24px"), None);
        assert_eq!(ViewBox::parse("0 0 24 2e"), None);
        assert_eq!(ViewBox::parse("0 0 inf 24"), None);
        assert_eq!(ViewBox::parse("0 0 nan 24"), None);
        // Negative is an error, zero disables rendering.
        assert_eq!(ViewBox::parse("0 0 -24 24"), None);
        assert_eq!(ViewBox::parse("0 0 24 0"), None);
    }

    #[test]
    fn parses_preserve_aspect_ratio() {
        let parse = PreserveAspectRatio::parse_or_default;
        assert_eq!(parse("xMidYMid meet"), PreserveAspectRatio::default());
        assert_eq!(
            parse("xMinYMax slice"),
            PreserveAspectRatio {
                align: Align::XMinYMax,
                meet_or_slice: MeetOrSlice::Slice,
            }
        );
        // `meet` is the default when omitted; `defer` is ignored.
        assert_eq!(
            parse("defer xMaxYMin"),
            PreserveAspectRatio {
                align: Align::XMaxYMin,
                meet_or_slice: MeetOrSlice::Meet,
            }
        );
        assert_eq!(
            parse("none"),
            PreserveAspectRatio {
                align: Align::None,
                meet_or_slice: MeetOrSlice::Meet,
            }
        );
        // Invalid values fall back to the initial value rather than to `none`.
        assert_eq!(parse("xmidymid"), PreserveAspectRatio::default());
        assert_eq!(parse(""), PreserveAspectRatio::default());
        assert_eq!(parse("xMidYMid fit"), PreserveAspectRatio::default());
    }
}
