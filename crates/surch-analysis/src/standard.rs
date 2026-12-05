//! Lucene `StandardTokenizer` semantics (Unicode text segmentation, UAX#29
//! word boundaries), as used by Elasticsearch's `standard` tokenizer and
//! `standard` analyzer.
//!
//! What is reproduced:
//! - word boundaries from UAX#29 (`unicode-segmentation`): letters joined
//!   across `'` / `.` / `:` (MidLetter, MidNumLet, Single_Quote), digits
//!   across `.` / `,` / `;` (MidNum), letter-digit runs joined, `_`
//!   (ExtendNumLet) joining, hyphens and whitespace breaking;
//! - only segments holding at least one letter or digit become tokens
//!   (punctuation and whitespace segments are dropped);
//! - `max_token_length` (ES default 255): a longer token is split at
//!   `max_token_length` intervals, counted in UTF-16 code units like Java.
//!
//! Known deviations from Lucene 9.4 (ES 8.6.1), none hit by the matchID
//! `deces` corpus (Latin script, digits, punctuation):
//! - emoji sequences become one token each like Lucene `<EMOJI>` (see
//!   `emoji.rs` for the U+FE0E and Unicode-version deviations);
//! - South-East Asian scripts (Thai, Lao, Myanmar, Khmer) are split per
//!   UAX#29 default rules (Lucene emits whole `<SOUTHEAST_ASIAN>` runs);
//! - the Unicode version is the one of `unicode-segmentation` (16.0), not
//!   the one Lucene's JFlex grammar was generated from;
//! - a split long token resumes as a fresh chunk of the same segment
//!   instead of re-running the grammar on the remainder.

use unicode_segmentation::UnicodeSegmentation;

use crate::Token;

/// ES default `max_token_length` for the `standard` tokenizer.
pub const DEFAULT_MAX_TOKEN_LENGTH: usize = 255;

/// UAX#29 word tokenizer. Emits tokens verbatim (no case folding).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StandardTokenizer {
    pub max_token_length: usize,
}

impl Default for StandardTokenizer {
    fn default() -> Self {
        Self {
            max_token_length: DEFAULT_MAX_TOKEN_LENGTH,
        }
    }
}

fn is_word_char(character: char) -> bool {
    character.is_alphanumeric()
}

fn has_word_char(chunk: &str) -> bool {
    chunk.chars().any(is_word_char)
}

impl StandardTokenizer {
    pub fn new(max_token_length: usize) -> Self {
        Self {
            max_token_length: max_token_length.max(1),
        }
    }

    /// Tokenizes `text`; offsets are byte offsets into `text`.
    pub fn tokenize(&self, text: &str) -> Vec<Token> {
        let mut tokens = Vec::new();
        let max = self.max_token_length.max(1);
        for (start, segment) in text.split_word_bound_indices() {
            if !has_word_char(segment) {
                // Lucene `<EMOJI>`: emit each emoji span, split at `max` UTF-16
                // code units just like word tokens.
                if !segment.is_ascii() {
                    crate::emoji::for_each_emoji_span(segment, |from, to| {
                        emit_utf16_chunks(
                            &mut tokens,
                            &segment[from..to],
                            start + from,
                            max,
                            crate::emoji::has_emoji_core_char,
                        );
                    });
                }
                continue;
            }
            // UAX#29 WB3c (`ZWJ × Extended_Pictographic`) can join a trailing
            // emoji sequence onto a word segment. In Lucene's jflex, the ZWJ
            // attaches to the word token via `{ExtFmtZwj}` (WB4) and the
            // pictograph starts a separate `<EMOJI>` token.
            if !segment.is_ascii() {
                if let Some(split) = crate::emoji::word_emoji_split(segment) {
                    emit_utf16_chunks(&mut tokens, &segment[..split], start, max, has_word_char);
                    crate::emoji::for_each_emoji_span(&segment[split..], |from, to| {
                        emit_utf16_chunks(
                            &mut tokens,
                            &segment[split + from..split + to],
                            start + split + from,
                            max,
                            crate::emoji::has_emoji_core_char,
                        );
                    });
                    continue;
                }
            }
            emit_utf16_chunks(&mut tokens, segment, start, max, has_word_char);
        }
        tokens
    }
}

fn emit_utf16_chunks(
    tokens: &mut Vec<Token>,
    segment: &str,
    base: usize,
    max: usize,
    keep: fn(&str) -> bool,
) {
    let mut chunk_start = 0_usize;
    let mut chunk_units = 0_usize;
    for (offset, character) in segment.char_indices() {
        let units = character.len_utf16();
        if chunk_units + units > max && offset > chunk_start {
            push_chunk(tokens, segment, base, chunk_start, offset, keep);
            chunk_start = offset;
            chunk_units = 0;
        }
        chunk_units += units;
    }
    push_chunk(tokens, segment, base, chunk_start, segment.len(), keep);
}

fn push_chunk(
    tokens: &mut Vec<Token>,
    segment: &str,
    base: usize,
    from: usize,
    to: usize,
    keep: fn(&str) -> bool,
) {
    let chunk = &segment[from..to];
    if chunk.is_empty() || !keep(chunk) {
        return;
    }
    tokens.push(Token {
        term: chunk.to_owned(),
        start_offset: base + from,
        end_offset: base + to,
        position_increment: 1,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms(tokenizer: StandardTokenizer, text: &str) -> Vec<String> {
        tokenizer
            .tokenize(text)
            .into_iter()
            .map(|token| token.term)
            .collect()
    }

    #[test]
    fn es_reference_example_default_length() {
        // ES reference, `standard` tokenizer example (tokenizer only, no
        // lowercase).
        assert_eq!(
            terms(
                StandardTokenizer::default(),
                "The 2 QUICK Brown-Foxes jumped over the lazy dog's bone."
            ),
            vec![
                "The", "2", "QUICK", "Brown", "Foxes", "jumped", "over", "the", "lazy", "dog's",
                "bone"
            ]
        );
    }

    #[test]
    fn es_reference_example_max_token_length_5() {
        assert_eq!(
            terms(
                StandardTokenizer::new(5),
                "The 2 QUICK Brown-Foxes jumped over the lazy dog's bone."
            ),
            vec![
                "The", "2", "QUICK", "Brown", "Foxes", "jumpe", "d", "over", "the", "lazy",
                "dog's", "bone"
            ]
        );
    }

    #[test]
    fn keeps_digits_and_byte_offsets() {
        let tokens = StandardTokenizer::default().tokenize("né le 19290107");
        assert_eq!(tokens.len(), 3);
        assert_eq!(tokens[0].term, "né");
        assert_eq!((tokens[0].start_offset, tokens[0].end_offset), (0, 3));
        assert_eq!(tokens[2].term, "19290107");
        assert_eq!((tokens[2].start_offset, tokens[2].end_offset), (7, 15));
    }

    #[test]
    fn splits_ideographs_one_per_token() {
        assert_eq!(
            terms(StandardTokenizer::default(), "北京"),
            vec!["北", "京"]
        );
    }

    #[test]
    fn emoji_sequences_are_tokens_like_lucene_emoji_type() {
        // Each emoji is its own UAX#29 segment, so 129 emojis are 129
        // tokens (es-oracle `match_long_note_text`: ES 8.6.1 counts them in
        // the field length statistics). ZWJ and flag sequences stay whole;
        // every Extended_Pictographic symbol is one, like `©` and `™`.
        assert_eq!(
            terms(StandardTokenizer::default(), "a 😀😀 b 🇫🇷 👩\u{200D}💻 © ™"),
            vec!["a", "😀", "😀", "b", "🇫🇷", "👩\u{200D}💻", "©", "™"]
        );
        assert_eq!(
            StandardTokenizer::default()
                .tokenize(&"😀".repeat(129))
                .len(),
            129
        );
    }

    #[test]
    fn word_zwj_pictograph_splits_with_zwj_on_word_token() {
        // Lucene 9.4.2 StandardTokenizerImpl.jflex:
        //   ExtFmtZwj  = [\p{WB:Format}\p{WB:Extend}\p{WB:ZWJ}]*        (line 85)
        //   AHLetterEx = [\p{WB:ALetter}\p{WB:Hebrew_Letter}] {ExtFmtZwj} (line 88)
        //   NumericEx  = [\p{WB:Numeric}] {ExtFmtZwj}                     (line 89)
        // Longest-match at `'a'`/`'1'` consumes the trailing `\u{200D}` via
        // `ExtFmtZwj` (`<ALPHANUM>` / `<NUM>`), then `EMOJI_TYPE` matches the
        // following `Extended_Pictographic` (`'👩'` / `'😀'`).
        let word_tokens = StandardTokenizer::default().tokenize("a\u{200D}👩");
        assert_eq!(
            word_tokens
                .iter()
                .map(|t| (t.term.as_str(), t.start_offset, t.end_offset))
                .collect::<Vec<_>>(),
            vec![("a\u{200D}", 0, 4), ("👩", 4, 8)]
        );

        let num_tokens = StandardTokenizer::default().tokenize("1\u{200D}😀");
        assert_eq!(
            num_tokens
                .iter()
                .map(|t| (t.term.as_str(), t.start_offset, t.end_offset))
                .collect::<Vec<_>>(),
            vec![("1\u{200D}", 0, 4), ("😀", 4, 8)]
        );

        // Chained emoji ZWJ sequence after a word keeps the emoji sequence whole.
        assert_eq!(
            terms(StandardTokenizer::default(), "a\u{200D}👩\u{200D}💻"),
            vec!["a\u{200D}", "👩\u{200D}💻"]
        );

        // `Emoji_Modifier` (U+1F3FB..U+1F3FF) has `WB=Extend`, so `AHLetterEx`
        // consumes `"a\u{200D}🏽"` as a single `<ALPHANUM>` token in JFlex.
        assert_eq!(
            terms(StandardTokenizer::default(), "a\u{200D}🏽"),
            vec!["a\u{200D}🏽"]
        );
    }

    #[test]
    fn digit_keycaps_adjacent_to_word_chars_follow_jflex_longest_match() {
        // Lucene 9.4.2 StandardTokenizerImpl.jflex:
        // Both `\uFE0F` and `\u20E3` are `\p{WB:Extend}`, so `NumericEx`
        // (`[\p{WB:Numeric}] {ExtFmtZwj}`, line 89) matches `1\uFE0F\u20E3`.
        // JFlex selects the longest match (earliest rule only on a length tie):
        // - `"12\uFE0F\u20E3"`: NUMERIC_TYPE (line 216) matches 4 UTF-16 chars;
        //   EMOJI_TYPE cannot match at `'1'` -> single token `"12\uFE0F\u20E3"`.
        // - `"a1\uFE0F\u20E3"`: WORD_TYPE (line 238) matches 4 chars; EMOJI_TYPE
        //   cannot match at `'a'` -> single token `"a1\uFE0F\u20E3"`.
        // - `"1\uFE0F\u20E3a"`: WORD_TYPE matches 4 chars, beating EMOJI_TYPE
        //   (3 chars, line 206) by longest-match -> single token `"1\uFE0F\u20E3a"`.
        // - Standalone `"1\uFE0F\u20E3"`: EMOJI_TYPE and NUMERIC_TYPE tie at
        //   3 chars -> EMOJI_TYPE wins, same term `"1\uFE0F\u20E3"`.
        // - `"1\uFE0F\u20E3"` with `max_token_length = 2`: JFlex's 2-char buffer
        //   matches `"1\uFE0F"` (`NUMERIC_TYPE`), then `"\u20E3"` hits `[^]`
        //   and is dropped -> `["1\uFE0F"]`.
        assert_eq!(
            terms(StandardTokenizer::default(), "12\u{FE0F}\u{20E3}"),
            vec!["12\u{FE0F}\u{20E3}"]
        );
        assert_eq!(
            terms(StandardTokenizer::default(), "a1\u{FE0F}\u{20E3}"),
            vec!["a1\u{FE0F}\u{20E3}"]
        );
        assert_eq!(
            terms(StandardTokenizer::default(), "1\u{FE0F}\u{20E3}a"),
            vec!["1\u{FE0F}\u{20E3}a"]
        );
        assert_eq!(
            terms(StandardTokenizer::default(), "1\u{FE0F}\u{20E3}"),
            vec!["1\u{FE0F}\u{20E3}"]
        );
        assert_eq!(
            terms(StandardTokenizer::new(2), "1\u{FE0F}\u{20E3}"),
            vec!["1\u{FE0F}"]
        );
    }

    #[test]
    fn emoji_tokens_split_at_max_token_length_in_utf16_units() {
        // Lucene 9.4.2 StandardTokenizerImpl.jflex (`setBufferSize`, line 151):
        // The scanner buffer is `max_token_length` UTF-16 code units; long
        // emoji sequences split at buffer boundaries and are never dropped.
        //
        // `"👩\u{200D}❤\u{FE0F}\u{200D}👩"` has UTF-16 lengths 2+1+1+1+1+2 = 8.
        // At `max_token_length = 5`:
        // - chunk 1: `"👩\u{200D}❤\u{FE0F}"` (5 UTF-16 units, bytes 0..13)
        // - chunk 2: `"\u{200D}👩"` (3 UTF-16 units, bytes 13..20; matches
        //   `\p{WB:ZWJ}* {EmojiCharEx}`)
        let short = StandardTokenizer::new(5).tokenize("👩\u{200D}❤\u{FE0F}\u{200D}👩");
        assert_eq!(
            short
                .iter()
                .map(|t| (t.term.as_str(), t.start_offset, t.end_offset))
                .collect::<Vec<_>>(),
            vec![("👩\u{200D}❤\u{FE0F}", 0, 13), ("\u{200D}👩", 13, 20)]
        );

        // `"😀" + "\u{200D}😀".repeat(128)` has 2 + 128 * 3 = 386 UTF-16 units.
        // At default `max_token_length = 255`:
        // - chunk 1: `"😀" + "\u{200D}😀".repeat(84) + "\u{200D}"` (255 UTF-16
        //   units; trailing `\u{200D}` consumed by `EmojiCharEx` line 70)
        // - chunk 2: `"😀" + "\u{200D}😀".repeat(43)` (131 UTF-16 units)
        let long_input = format!("😀{}", "\u{200D}😀".repeat(128));
        let long_tokens = StandardTokenizer::default().tokenize(&long_input);
        assert_eq!(long_tokens.len(), 2);
        assert_eq!(long_tokens[0].term.encode_utf16().count(), 255);
        assert_eq!(long_tokens[1].term.encode_utf16().count(), 131);
        assert_eq!(
            format!("{}{}", long_tokens[0].term, long_tokens[1].term),
            long_input
        );
        assert_eq!(long_tokens[0].start_offset, 0);
        assert_eq!(long_tokens[0].end_offset, long_tokens[0].term.len());
        assert_eq!(long_tokens[1].start_offset, long_tokens[0].end_offset);
        assert_eq!(long_tokens[1].end_offset, long_input.len());
    }

    #[test]
    fn regional_indicator_pairs_with_intervening_ext_fmt_zwj_are_flags() {
        // Lucene 9.4.2 StandardTokenizerImpl.jflex:
        //   ExtFmtZwj           = [\p{WB:Format}\p{WB:Extend}\p{WB:ZWJ}]* (line 85)
        //   RegionalIndicatorEx = \p{WB:Regional_Indicator} {ExtFmtZwj}   (line 99)
        //   {RegionalIndicatorEx}{2} { return EMOJI_TYPE; }               (line 207)
        // Every WB:Extend / WB:Format / WB:ZWJ char (including `\u0301`,
        // `\u200D`, and `\uFE0F`) attaches to the first regional indicator,
        // so the pair still matches `{RegionalIndicatorEx}{2}`.
        assert_eq!(
            terms(StandardTokenizer::default(), "🇫\u{0301}🇷"),
            vec!["🇫\u{0301}🇷"]
        );
        assert_eq!(
            terms(StandardTokenizer::default(), "🇫\u{200D}🇷"),
            vec!["🇫\u{200D}🇷"]
        );
        assert_eq!(
            terms(StandardTokenizer::default(), "🇫\u{FE0F}🇷"),
            vec!["🇫\u{FE0F}🇷"]
        );
    }

    #[test]
    fn keycap_zwj_split_dangling_zwj_after_fe0f_and_leading_zwj_modifier() {
        // Lucene 9.4.2 StandardTokenizerImpl.jflex:
        //
        // 1. `"#\u{FE0F}\u{20E3}\u{200D}😀"`:
        //    Line 61: `KeyCapEx = \u20E3 {ExtFmtZwjSansPresSel}` consumes the
        //    `\u{200D}` (`WB:ZWJ` is in `ExtFmtZwjSansPresSel`), and line 206's
        //    keycap branch has no `(ZWJ ...)*` continuation. Token 1 is
        //    `"#\u{FE0F}\u{20E3}\u{200D}"`, Token 2 is `"😀"`.
        let keycap_zwj = StandardTokenizer::default().tokenize("#\u{FE0F}\u{20E3}\u{200D}😀");
        assert_eq!(
            keycap_zwj
                .iter()
                .map(|t| (t.term.as_str(), t.start_offset, t.end_offset))
                .collect::<Vec<_>>(),
            vec![("#\u{FE0F}\u{20E3}\u{200D}", 0, 10), ("😀", 10, 14)]
        );

        // 2. `"😀\u{FE0F}\u{200D}!"`:
        //    Line 75: `EmojiCharOrPresSeqOrModSeq` ends at
        //    `{EmojiPresentationSelector}?` (`\uFE0F`) with no trailing
        //    `ExtFmtZwj`. Because `'!'` cannot start another emoji element, the
        //    dangling `\u{200D}` is dropped -> `"😀\u{FE0F}"` (bytes 0..7).
        let dangling = StandardTokenizer::default().tokenize("😀\u{FE0F}\u{200D}!");
        assert_eq!(
            dangling
                .iter()
                .map(|t| (t.term.as_str(), t.start_offset, t.end_offset))
                .collect::<Vec<_>>(),
            vec![("😀\u{FE0F}", 0, 7)]
        );
        // Contrast: without `\u{FE0F}`, `EmojiCharEx` (line 70) consumes the
        // trailing `\u{200D}` via `ExtFmtZwjSansPresSel`.
        assert_eq!(
            terms(StandardTokenizer::default(), "😀\u{200D}!"),
            vec!["😀\u{200D}"]
        );

        // 3. `"\u{200D}🏽"`:
        //    Line 75: `( \p{WB:ZWJ}* {EmojiModifierBaseEx} )? {EmojiModifierEx}`
        //    does not allow a leading ZWJ without an `Emoji_Modifier_Base`.
        //    `\u{200D}` falls through to `[^]` (ignored, bytes 0..3) and `"🏽"`
        //    matches `{EmojiModifierEx}` (bytes 3..7).
        let lone_mod = StandardTokenizer::default().tokenize("\u{200D}🏽");
        assert_eq!(
            lone_mod
                .iter()
                .map(|t| (t.term.as_str(), t.start_offset, t.end_offset))
                .collect::<Vec<_>>(),
            vec![("🏽", 3, 7)]
        );
        // Contrast: before an `Extended_Pictographic`, line 75's
        // `\p{WB:ZWJ}* {EmojiCharEx}` keeps the leading ZWJ.
        assert_eq!(
            terms(StandardTokenizer::default(), "\u{200D}😀"),
            vec!["\u{200D}😀"]
        );
    }
}
