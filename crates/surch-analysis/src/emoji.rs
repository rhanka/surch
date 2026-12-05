//! Emoji sequences of Lucene 9.4.2 `StandardTokenizer` (`<EMOJI>` tokens).
//!
//! `StandardTokenizerImpl.jflex` (`%unicode 12.1`):
//! `EmojiChar = \p{Extended_Pictographic} | [\p{Emoji}--RKAM]`, then
//! `EmojiCharOrPresSeqOrModSeq (ZWJ EmojiCharOrPresSeqOrModSeq)* | ... tag
//! sequence`, `[0-9#*] FE0F? 20E3` (keycap) and `RI RI` (flag). Every
//! `Extended_Pictographic` character starts an emoji token whatever its
//! default presentation (`©`, `®`, `™`, `↔` included), and so does a lone
//! emoji modifier.
//!
//! Surch reuses the UAX#29 word segments of `unicode-segmentation` (16.0):
//! a segment holding no letter or digit is one token when it starts like
//! one of the rules above. Known deviations: U+FE0E (text presentation
//! selector) stays inside the Surch token while Lucene ends the token
//! before it; the Unicode version is 16.0, not 12.1.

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

/// Whether a UAX#29 word segment (holding no letter or digit) is an emoji
/// sequence that Lucene's standard tokenizer emits as one `<EMOJI>` token.
pub(crate) fn is_emoji_segment(segment: &str) -> bool {
    let mut characters = segment.chars().skip_while(|&c| c == ZERO_WIDTH_JOINER);
    let Some(first) = characters.next() else {
        return false;
    };
    if is_extended_pictographic(first) || is_emoji_modifier(first) {
        return true;
    }
    if is_regional_indicator(first) {
        return characters.next().is_some_and(is_regional_indicator);
    }
    // Keycap: `#` / `*` (digits are word characters, kept by the word path).
    matches!(first, '#' | '*') && segment.contains(COMBINING_ENCLOSING_KEYCAP)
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
        ] {
            assert!(is_emoji_segment(emoji), "{emoji:?}");
        }
        for text in ["🇫", "-", " ", "€", "#", "*"] {
            assert!(!is_emoji_segment(text), "{text:?}");
        }
    }
}
