//! Emoji sequences of Lucene 9.4.2 `StandardTokenizer` (`<EMOJI>` tokens).
//!
//! `StandardTokenizerImpl.jflex` (`%unicode 12.1`):
//! `EmojiChar = \p{Extended_Pictographic} | [\p{Emoji}--RKAM]`, then
//! `EmojiCharOrPresSeqOrModSeq (ZWJ EmojiCharOrPresSeqOrModSeq)* | ... tag
//! sequence`, `{KeyCapBaseCharEx} \uFE0F? {KeyCapEx}` (keycap) and
//! `{RegionalIndicatorEx}{2}` (flag, where `RegionalIndicatorEx` consumes
//! `{ExtFmtZwj}`). Every `Extended_Pictographic` character starts an emoji
//! token whatever its default presentation (`©`, `®`, `™`, `↔` included),
//! and so does a lone emoji modifier.
//!
//! Surch reuses the UAX#29 word segments of `unicode-segmentation` (16.0)
//! and reconciles the boundary differences with the JFlex grammar:
//! - a word segment joined to an `Extended_Pictographic` by UAX#29 WB3c
//!   (`ZWJ × Extended_Pictographic`) is split right after the ZWJ: JFlex's
//!   `AHLetterEx` / `NumericEx` consume `{ExtFmtZwj}` (WB4), so the ZWJ
//!   belongs to the word token and `<EMOJI>` starts at the pictograph;
//! - digit keycaps (`[0-9] \uFE0F? \u20E3`) adjacent to letters or digits
//!   stay fused in the word/numeric token, matching JFlex longest-match
//!   because `\uFE0F` and `\u20E3` are `\p{WB:Extend}` inside `NumericEx`;
//! - `#`/`*` keycaps and flags split before any following ZWJ-joined
//!   pictograph (keeping the ZWJ on the keycap/flag per `KeyCapEx` /
//!   `RegionalIndicatorEx`);
//! - a dangling trailing ZWJ immediately after `\uFE0F` is trimmed, and a
//!   leading ZWJ before a lone `Emoji_Modifier` is stripped.
//!
//! Known deviations: `U+FE0E` (text presentation selector) stays inside a
//! pictograph token while Lucene ends `EmojiCharEx` before it; the Unicode
//! version is 16.0, not 12.1.

use unicode_segmentation::UnicodeSegmentation;

/// `Extended_Pictographic` ranges, Unicode 16.0 (taken from the
/// `unicode-segmentation` 1.12 grapheme tables, MIT/Apache-2.0).
const EXTENDED_PICTOGRAPHIC: &[(u32, u32)] = &[
    (0xA9, 0xA9),
    (0xAE, 0xAE),
    (0x203C, 0x203C),
    (0x2049, 0x2049),
    (0x2122, 0x2122),
    (0x2139, 0x2139),
    (0x2194, 0x2199),
    (0x21A9, 0x21AA),
    (0x231A, 0x231B),
    (0x2328, 0x2328),
    (0x2388, 0x2388),
    (0x23CF, 0x23CF),
    (0x23E9, 0x23F3),
    (0x23F8, 0x23FA),
    (0x24C2, 0x24C2),
    (0x25AA, 0x25AB),
    (0x25B6, 0x25B6),
    (0x25C0, 0x25C0),
    (0x25FB, 0x25FE),
    (0x2600, 0x2605),
    (0x2607, 0x2612),
    (0x2614, 0x2685),
    (0x2690, 0x2705),
    (0x2708, 0x2712),
    (0x2714, 0x2714),
    (0x2716, 0x2716),
    (0x271D, 0x271D),
    (0x2721, 0x2721),
    (0x2728, 0x2728),
    (0x2733, 0x2734),
    (0x2744, 0x2744),
    (0x2747, 0x2747),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2763, 0x2767),
    (0x2795, 0x2797),
    (0x27A1, 0x27A1),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2934, 0x2935),
    (0x2B05, 0x2B07),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x3030, 0x3030),
    (0x303D, 0x303D),
    (0x3297, 0x3297),
    (0x3299, 0x3299),
    (0x1F000, 0x1F0FF),
    (0x1F10D, 0x1F10F),
    (0x1F12F, 0x1F12F),
    (0x1F16C, 0x1F171),
    (0x1F17E, 0x1F17F),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F1AD, 0x1F1E5),
    (0x1F201, 0x1F20F),
    (0x1F21A, 0x1F21A),
    (0x1F22F, 0x1F22F),
    (0x1F232, 0x1F23A),
    (0x1F23C, 0x1F23F),
    (0x1F249, 0x1F3FA),
    (0x1F400, 0x1F53D),
    (0x1F546, 0x1F64F),
    (0x1F680, 0x1F6FF),
    (0x1F774, 0x1F77F),
    (0x1F7D5, 0x1F7FF),
    (0x1F80C, 0x1F80F),
    (0x1F848, 0x1F84F),
    (0x1F85A, 0x1F85F),
    (0x1F888, 0x1F88F),
    (0x1F8AE, 0x1F8FF),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1FAFF),
    (0x1FC00, 0x1FFFD),
];

const ZERO_WIDTH_JOINER: char = '\u{200D}';
const COMBINING_ENCLOSING_KEYCAP: char = '\u{20E3}';
const TEXT_PRESENTATION_SELECTOR: char = '\u{FE0E}';
const EMOJI_PRESENTATION_SELECTOR: char = '\u{FE0F}';

fn is_extended_pictographic(character: char) -> bool {
    let code = character as u32;
    EXTENDED_PICTOGRAPHIC
        .binary_search_by(|&(low, high)| {
            if high < code {
                std::cmp::Ordering::Less
            } else if low > code {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

fn is_regional_indicator(character: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&character)
}

fn is_emoji_modifier(character: char) -> bool {
    ('\u{1F3FB}'..='\u{1F3FF}').contains(&character)
}

/// Whether `character` has UAX#29 Word_Break property `Extend`, `Format`, or
/// `ZWJ` (`ExtFmtZwj` in Lucene's `StandardTokenizerImpl.jflex`).
///
/// Reuses `unicode-segmentation`'s own tables: `'!'` has `WB=Other`, so WB4
/// merges `"!" + character` into one word-bound segment if and only if
/// `character` is `Extend | Format | ZWJ`.
fn is_wb_ext_fmt_zwj(character: char) -> bool {
    let mut buf = [0u8; 5];
    buf[0] = b'!';
    let len = 1 + character.encode_utf8(&mut buf[1..]).len();
    let probe = std::str::from_utf8(&buf[..len]).expect("ASCII prefix plus valid char is UTF-8");
    probe.split_word_bounds().next() == Some(probe)
}

/// `ExtFmtZwjSansPresSel` in `StandardTokenizerImpl.jflex`:
/// `[\p{WB:Format}\p{WB:Extend}\p{WB:ZWJ}]` minus `\uFE0E` and `\uFE0F`.
fn is_ext_fmt_zwj_sans_pres_sel(character: char) -> bool {
    character != TEXT_PRESENTATION_SELECTOR
        && character != EMOJI_PRESENTATION_SELECTOR
        && is_wb_ext_fmt_zwj(character)
}

/// Whether a UTF-16 split chunk of an already-recognized emoji token still
/// carries an emoji base character (avoids emitting a lone ZWJ or variation
/// selector after a `max_token_length` split, mirroring `is_word_char`).
pub(crate) fn has_emoji_core_char(chunk: &str) -> bool {
    chunk.chars().any(|c| {
        is_extended_pictographic(c)
            || is_emoji_modifier(c)
            || is_regional_indicator(c)
            || matches!(c, '#' | '*')
    })
}

/// Finds the byte offset where a UAX#29 word segment switches from word
/// characters to a ZWJ-joined `Extended_Pictographic` sequence (WB3c).
///
/// In `StandardTokenizerImpl.jflex`, `AHLetterEx`, `NumericEx`, and every
/// other word atom end with `{ExtFmtZwj} = [\p{WB:Format}\p{WB:Extend}\p{WB:ZWJ}]*`
/// (WB4), so longest-match attaches the ZWJ(s) to the preceding word token and
/// starts `<EMOJI>` at the `Extended_Pictographic` character. `Emoji_Modifier`
/// (`U+1F3FB..=U+1F3FF`) has `WB=Extend`, so `{ExtFmtZwj}` consumes it into the
/// word token without splitting.
pub(crate) fn word_emoji_split(segment: &str) -> Option<usize> {
    if !segment.contains(ZERO_WIDTH_JOINER) {
        return None;
    }
    let first_non_zwj = segment
        .trim_start_matches(ZERO_WIDTH_JOINER)
        .chars()
        .next()?;
    if is_extended_pictographic(first_non_zwj) || is_emoji_modifier(first_non_zwj) {
        return None;
    }
    let mut prev_was_zwj = false;
    for (offset, character) in segment.char_indices() {
        if prev_was_zwj && is_extended_pictographic(character) {
            return Some(offset);
        }
        prev_was_zwj = character == ZERO_WIDTH_JOINER;
    }
    None
}

/// Matches a `#`/`*` keycap prefix `{KeyCapBaseCharEx} \uFE0F? {KeyCapEx}`
/// and returns its exclusive byte end offset.
fn keycap_prefix_end(segment: &str) -> Option<usize> {
    let mut chars = segment.char_indices().peekable();
    let (_, first) = chars.next()?;
    if !matches!(first, '#' | '*') {
        return None;
    }
    // KeyCapBaseCharEx = KeyCapBaseChar ExtFmtZwjSansPresSel
    while chars
        .peek()
        .is_some_and(|&(_, c)| is_ext_fmt_zwj_sans_pres_sel(c) && c != COMBINING_ENCLOSING_KEYCAP)
    {
        chars.next();
    }
    // EmojiPresentationSelector?
    if chars
        .peek()
        .is_some_and(|&(_, c)| c == EMOJI_PRESENTATION_SELECTOR)
    {
        chars.next();
    }
    // KeyCap = \u20E3
    let (_, keycap) = chars.next()?;
    if keycap != COMBINING_ENCLOSING_KEYCAP {
        return None;
    }
    // KeyCapEx = KeyCap ExtFmtZwjSansPresSel
    while chars
        .peek()
        .is_some_and(|&(_, c)| is_ext_fmt_zwj_sans_pres_sel(c))
    {
        chars.next();
    }
    Some(chars.peek().map_or(segment.len(), |&(offset, _)| offset))
}

/// Matches a flag prefix `{RegionalIndicatorEx}{2}` (where
/// `RegionalIndicatorEx = \p{WB:Regional_Indicator} {ExtFmtZwj}`,
/// `StandardTokenizerImpl.jflex` line 99) and returns its exclusive byte end.
fn flag_prefix_end(segment: &str) -> Option<usize> {
    let mut chars = segment.char_indices().peekable();
    let (_, first) = chars.next()?;
    if !is_regional_indicator(first) {
        return None;
    }
    while chars.peek().is_some_and(|&(_, c)| is_wb_ext_fmt_zwj(c)) {
        chars.next();
    }
    let (_, second) = chars.next()?;
    if !is_regional_indicator(second) {
        return None;
    }
    while chars.peek().is_some_and(|&(_, c)| is_wb_ext_fmt_zwj(c)) {
        chars.next();
    }
    Some(chars.peek().map_or(segment.len(), |&(offset, _)| offset))
}

/// Matches a pictograph / modifier / ZWJ sequence and returns its `(from, to)`
/// byte span within `segment`, stripping leading ZWJs before a lone
/// `Emoji_Modifier` and trimming dangling trailing ZWJs after `\uFE0F`.
fn pictograph_or_modifier_span(segment: &str) -> Option<(usize, usize)> {
    let after_leading_zwj = segment.trim_start_matches(ZERO_WIDTH_JOINER);
    let first = after_leading_zwj.chars().next()?;
    let start = if is_extended_pictographic(first) {
        0
    } else if is_emoji_modifier(first) {
        segment.len() - after_leading_zwj.len()
    } else {
        return None;
    };
    let mut end = segment.len();
    let trimmed = segment[start..end].trim_end_matches(ZERO_WIDTH_JOINER);
    if trimmed.ends_with(EMOJI_PRESENTATION_SELECTOR) {
        end = start + trimmed.len();
    }
    Some((start, end))
}

/// Calls `emit(from, to)` for each Lucene `<EMOJI>` byte span within a UAX#29
/// segment that holds no letter or digit (or within the emoji suffix split out
/// of a word segment). Emits at most two spans and performs no allocation.
pub(crate) fn for_each_emoji_span(segment: &str, mut emit: impl FnMut(usize, usize)) {
    let Some(first) = segment.chars().next() else {
        return;
    };
    if matches!(first, '#' | '*') {
        if let Some(keycap_end) = keycap_prefix_end(segment) {
            emit(0, keycap_end);
            if keycap_end < segment.len() {
                if let Some((from, to)) = pictograph_or_modifier_span(&segment[keycap_end..]) {
                    emit(keycap_end + from, keycap_end + to);
                }
            }
        }
        return;
    }
    if is_regional_indicator(first) {
        if let Some(flag_end) = flag_prefix_end(segment) {
            emit(0, flag_end);
            if flag_end < segment.len() {
                if let Some((from, to)) = pictograph_or_modifier_span(&segment[flag_end..]) {
                    emit(flag_end + from, flag_end + to);
                }
            }
        }
        return;
    }
    if let Some((from, to)) = pictograph_or_modifier_span(segment) {
        emit(from, to);
    }
}

#[cfg(test)]
fn is_emoji_segment(segment: &str) -> bool {
    let mut found = false;
    for_each_emoji_span(segment, |_, _| found = true);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_sorted_and_disjoint() {
        assert!(EXTENDED_PICTOGRAPHIC.iter().all(|(low, high)| low <= high));
        assert!(EXTENDED_PICTOGRAPHIC
            .windows(2)
            .all(|pair| pair[0].1 < pair[1].0));
    }

    #[test]
    fn emoji_segments_follow_the_lucene_grammar() {
        for emoji in [
            "😀",
            "👍🏽",
            "👩\u{200D}❤\u{FE0F}\u{200D}👩",
            "🇫🇷",
            "❤\u{FE0F}",
            "❤",
            "⌚",
            "©",
            "®",
            "™",
            "↔",
            "🏽",
            "#\u{FE0F}\u{20E3}",
            "#\u{20E3}",
            "🇫\u{0301}🇷",
            "🇫\u{200D}🇷",
            "🇫\u{FE0F}🇷",
        ] {
            assert!(is_emoji_segment(emoji), "{emoji:?}");
        }
        for text in [
            "🇫",
            "🇫\u{0301}",
            "-",
            " ",
            "€",
            "#",
            "*",
            "#\u{FE0E}\u{20E3}",
        ] {
            assert!(!is_emoji_segment(text), "{text:?}");
        }
    }
}
