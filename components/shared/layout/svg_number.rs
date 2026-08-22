/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! SVG's `<number>` list grammar, used by `viewBox` and by the `points`
//! attribute of `<polyline>` and `<polygon>`.
//!
//! Lives in `layout_api` rather than in layout because both the native SVG
//! code and `SVGElementData::ratio_from_view_box` need it.
//!
//! This is not CSS's number grammar, so it cannot go through stylo: it accepts
//! a leading `+`, a bare `.5` and an exponent, but no units, and separates
//! items with "comma-wsp" — any amount of whitespace around at most one comma.
//! `str::parse::<f32>` is not a substitute either; it accepts `inf`, `nan` and
//! hex floats, so each token is scanned by hand before being handed to it.

/// A comma-wsp separated list of SVG `<number>`s.
pub struct NumberListParser<'a> {
    input: &'a str,
    position: usize,
    /// Set once a number has been read, after which a separator is required
    /// before the next one. Without this, `24 24px` and `1 2e` would parse as
    /// two numbers with trailing garbage silently dropped.
    expect_separator: bool,
}

impl<'a> NumberListParser<'a> {
    pub fn new(input: &'a str) -> Self {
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

    pub fn at_end(&mut self) -> bool {
        self.skip_comma_wsp();
        self.rest().is_empty()
    }

    pub fn next_number(&mut self) -> Option<f32> {
        let had_separator = self.skip_comma_wsp();
        if self.expect_separator && !had_separator {
            return None;
        }

        let rest = self.rest();
        let bytes = rest.as_bytes();
        let mut end = 0;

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
