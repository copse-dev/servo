/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The `transform` attribute's transform-list grammar.
//!
//! This has to be parsed here rather than read off the computed style: Servo
//! does not map `transform` as an SVG presentation attribute (see
//! `SVGElement::synthesize_presentational_hints`, which covers the paint and
//! geometry properties but not this one), so `<g transform="translate(10,10)">`
//! contributes nothing to `style.get_box().transform`.
//!
//! Mapping it would not be enough on its own anyway. SVG's grammar is not
//! CSS's: values are unitless numbers rather than `<length>`s, angles are bare
//! degrees, and `rotate(a cx cy)` takes an origin argument that CSS's `rotate()`
//! has no equivalent for.
//!
//! <https://svgwg.org/svg2-draft/coords.html#TransformProperty>

use kurbo::{Affine, Point};

use super::number::NumberListParser;

/// Parses a transform-list into a single affine matrix.
///
/// Returns `None` for a malformed list. SVG's error handling for the
/// `transform` attribute is to render the element with no transform at all
/// rather than with a partially-applied one, which is what `None` means to
/// callers.
pub(crate) fn parse_transform_list(input: &str) -> Option<Affine> {
    let mut transform = Affine::IDENTITY;
    let mut rest = input.trim();
    if rest.is_empty() {
        return Some(transform);
    }

    while !rest.is_empty() {
        let open = rest.find('(')?;
        let name = rest[..open].trim();
        let close = rest[open..].find(')')? + open;
        let arguments = parse_numbers(&rest[open + 1..close])?;

        transform *= match (name, arguments.as_slice()) {
            ("matrix", &[a, b, c, d, e, f]) => Affine::new([a, b, c, d, e, f]),
            ("translate", &[tx]) => Affine::translate((tx, 0.)),
            ("translate", &[tx, ty]) => Affine::translate((tx, ty)),
            ("scale", &[s]) => Affine::scale(s),
            ("scale", &[sx, sy]) => Affine::scale_non_uniform(sx, sy),
            ("rotate", &[degrees]) => Affine::rotate(degrees.to_radians()),
            ("rotate", &[degrees, cx, cy]) => {
                Affine::rotate_about(degrees.to_radians(), Point::new(cx, cy))
            },
            ("skewX", &[degrees]) => skew(degrees.to_radians(), 0.),
            ("skewY", &[degrees]) => skew(0., degrees.to_radians()),
            _ => return None,
        };

        // Transform functions are separated by optional comma-wsp.
        rest = rest[close + 1..].trim_start_matches([' ', '\t', '\r', '\n']);
        rest = rest.strip_prefix(',').unwrap_or(rest);
        rest = rest.trim_start();
    }
    Some(transform)
}

/// `skewX`/`skewY` as a shear matrix. kurbo has no skew constructor.
fn skew(x_radians: f64, y_radians: f64) -> Affine {
    Affine::new([1., y_radians.tan(), x_radians.tan(), 1., 0., 0.])
}

/// The complete argument list, or `None` if anything in it is not a number.
fn parse_numbers(input: &str) -> Option<Vec<f64>> {
    let mut parser = NumberListParser::new(input);
    let mut numbers = Vec::new();
    while let Some(number) = parser.next_number() {
        numbers.push(number as f64);
    }
    parser.at_end().then_some(numbers)
}

#[cfg(test)]
mod test {
    use kurbo::{Affine, Point};

    use super::parse_transform_list;

    fn apply(list: &str, point: (f64, f64)) -> (f64, f64) {
        let transform = parse_transform_list(list).expect("parses");
        let mapped = transform * Point::new(point.0, point.1);
        ((mapped.x * 1e6).round() / 1e6, (mapped.y * 1e6).round() / 1e6)
    }

    #[test]
    fn empty_and_absent_lists_are_the_identity() {
        assert_eq!(parse_transform_list(""), Some(Affine::IDENTITY));
        assert_eq!(parse_transform_list("   "), Some(Affine::IDENTITY));
    }

    #[test]
    fn individual_functions() {
        assert_eq!(apply("translate(10, 20)", (1., 2.)), (11., 22.));
        // A single translate argument leaves y alone.
        assert_eq!(apply("translate(10)", (1., 2.)), (11., 2.));
        assert_eq!(apply("scale(2)", (3., 4.)), (6., 8.));
        assert_eq!(apply("scale(2, 3)", (3., 4.)), (6., 12.));
        assert_eq!(apply("rotate(90)", (1., 0.)), (0., 1.));
        // rotate with an origin rotates about that point, leaving it fixed.
        assert_eq!(apply("rotate(90, 5, 5)", (5., 5.)), (5., 5.));
        assert_eq!(apply("rotate(180, 5, 5)", (6., 5.)), (4., 5.));
        assert_eq!(apply("matrix(1, 0, 0, 1, 7, 8)", (0., 0.)), (7., 8.));
        // skewX shifts x by y*tan(a); at 45 degrees that is y itself.
        assert_eq!(apply("skewX(45)", (0., 3.)), (3., 3.));
        assert_eq!(apply("skewY(45)", (3., 0.)), (3., 3.));
    }

    #[test]
    fn lists_compose_left_to_right() {
        // The leftmost function is applied last to the coordinate system,
        // i.e. outermost: translate-then-scale scales the offset too.
        assert_eq!(apply("translate(10, 0) scale(2)", (1., 0.)), (12., 0.));
        assert_eq!(apply("scale(2) translate(10, 0)", (1., 0.)), (22., 0.));
        // Separators are optional and comma-wsp.
        assert_eq!(apply("translate(10,0),scale(2)", (1., 0.)), (12., 0.));
        assert_eq!(apply("translate(10 0)  scale(2)", (1., 0.)), (12., 0.));
    }

    #[test]
    fn malformed_lists_are_rejected_whole() {
        // An unknown function invalidates the attribute, it is not skipped.
        assert_eq!(parse_transform_list("wobble(2)"), None);
        // So does a wrong argument count.
        assert_eq!(parse_transform_list("matrix(1, 2, 3)"), None);
        assert_eq!(parse_transform_list("rotate(1, 2)"), None);
        assert_eq!(parse_transform_list("translate()"), None);
        // Or a non-numeric argument, or unbalanced parentheses.
        assert_eq!(parse_transform_list("scale(2px)"), None);
        assert_eq!(parse_transform_list("scale(2"), None);
        assert_eq!(parse_transform_list("translate(1,2) garbage"), None);
    }
}
