//! Full Unicode case mapping for `toLowerCase` and `toUpperCase` past their
//! ASCII pass, from the tables of `quickjs-oxide-regexp`, including the final-sigma
//! rule and the multi-unit expansions.

use oxide_regexp::unicode::CodeUnitBuf;
use oxide_regexp::unicode::case::convert_case_with_limit;

/// `String.prototype.toLowerCase` (`upper` false) or `toUpperCase` of
/// UTF-16 text, as Latin-1 bytes when every mapped unit fits in one; `None`
/// past `most` units.
pub(crate) fn convert(text: &[u16], upper: bool, most: usize) -> Option<CodeUnitBuf> {
    convert_case_with_limit(text, upper, most).ok()
}
