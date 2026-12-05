//! Emoji sequences of Lucene 9.4.2 `StandardTokenizer` (`<EMOJI>` tokens,
//! `StandardTokenizerImpl.jflex`, UTS #51 emoji core / ZWJ / flag
//! sequences). The standard tokenizer keeps a UAX#29 word segment that holds
//! no letter or digit as one token when it is an emoji sequence.
//!
//! What counts as an emoji sequence here (conservative subset):
//! - a pair of Regional Indicators (a flag);
//! - a segment starting with an `Extended_Pictographic` character that is
//!   presented as emoji by default (`Emoji_Presentation`), or that is
//!   followed by U+FE0F, an emoji modifier (U+1F3FB..U+1F3FF) or a ZWJ.
//!
//! Text-presentation pictographs without U+FE0F (`©`, `®`, `™`, arrows)
//! stay dropped, as before: their Lucene treatment is not verified against
//! ES 8.6.1, and Latin text such as the matchID `deces` corpus holds some.
//! Supplementary-plane pictographs whose default presentation is text
//! (e.g. U+1F321 thermometer alone) are counted as emoji: known deviation.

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

/// Basic Multilingual Plane `Emoji_Presentation` characters (emoji-data.txt).
/// In the supplementary planes, every `Extended_Pictographic` character is
/// taken as emoji-presented (see the module note).
const BMP_EMOJI_PRESENTATION: &[(u32, u32)] = &[
    (0x231A, 0x231B),
    (0x23E9, 0x23EC),
    (0x23F0, 0x23F0),
    (0x23F3, 0x23F3),
    (0x25FD, 0x25FE),
    (0x2614, 0x2615),
    (0x2648, 0x2653),
    (0x267F, 0x267F),
    (0x2693, 0x2693),
    (0x26A1, 0x26A1),
    (0x26AA, 0x26AB),
    (0x26BD, 0x26BE),
    (0x26C4, 0x26C5),
    (0x26CE, 0x26CE),
    (0x26D4, 0x26D4),
    (0x26EA, 0x26EA),
    (0x26F2, 0x26F3),
    (0x26F5, 0x26F5),
    (0x26FA, 0x26FA),
    (0x26FD, 0x26FD),
    (0x2705, 0x2705),
    (0x270A, 0x270B),
    (0x2728, 0x2728),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2795, 0x2797),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
];

const VARIATION_SELECTOR_16: char = '\u{FE0F}';
const ZERO_WIDTH_JOINER: char = '\u{200D}';

fn in_ranges(character: char, ranges: &[(u32, u32)]) -> bool {
    let code = character as u32;
    ranges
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

fn is_extended_pictographic(character: char) -> bool {
    in_ranges(character, EXTENDED_PICTOGRAPHIC)
}

fn is_regional_indicator(character: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&character)
}

fn is_emoji_modifier(character: char) -> bool {
    ('\u{1F3FB}'..='\u{1F3FF}').contains(&character)
}

/// Whether a UAX#29 word segment (holding no letter or digit) is an emoji
/// sequence that Lucene's standard tokenizer emits as one `<EMOJI>` token.
pub(crate) fn is_emoji_segment(segment: &str) -> bool {
    let mut characters = segment.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    if is_regional_indicator(first) {
        return characters.next().is_some_and(is_regional_indicator);
    }
    if !is_extended_pictographic(first) {
        return false;
    }
    if first as u32 >= 0x1_0000 || in_ranges(first, BMP_EMOJI_PRESENTATION) {
        return true;
    }
    characters.next().is_some_and(|next| {
        next == VARIATION_SELECTOR_16 || next == ZERO_WIDTH_JOINER || is_emoji_modifier(next)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_sorted_and_disjoint() {
        for table in [EXTENDED_PICTOGRAPHIC, BMP_EMOJI_PRESENTATION] {
            assert!(table.iter().all(|(low, high)| low <= high));
            assert!(table.windows(2).all(|pair| pair[0].1 < pair[1].0));
        }
    }

    #[test]
    fn emoji_segments() {
        for emoji in [
            "😀",
            "👍🏽",
            "👩\u{200D}❤\u{FE0F}\u{200D}👩",
            "🇫🇷",
            "❤\u{FE0F}",
            "⌚",
        ] {
            assert!(is_emoji_segment(emoji), "{emoji:?}");
        }
        for text in ["©", "®", "™", "↔", "❤", "🇫", "-", " ", "€"] {
            assert!(!is_emoji_segment(text), "{text:?}");
        }
    }
}
