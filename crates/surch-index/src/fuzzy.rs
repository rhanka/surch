//! MVP L1: fuzzy term expansion over the per-field FST term dictionary.
//!
//! [`DamerauLevenshteinAutomaton`] is an [`fst::Automaton`] that accepts
//! every term whose *optimal string alignment* (restricted
//! Damerau-Levenshtein, Lucene's `transpositions: true` default) distance
//! to the query is at most `max_edits` (0..=2, Lucene's limit). The `fst`
//! crate's own `levenshtein` feature has no transpositions, hence this
//! hand-written automaton.
//!
//! Design:
//!
//! * distances are counted in Unicode scalar values (`char`), not bytes —
//!   the FST walks UTF-8 bytes, so the state carries a tiny UTF-8 decoder
//!   and only advances the DP row once a full `char` has been consumed;
//! * the state is a banded DP row: cell `D[i][j]` (term prefix of `i`
//!   chars vs query prefix of `j` chars) can only be `<= k` when
//!   `|i - j| <= k`, so each row stores the `2k + 1 <= 5` cells of that
//!   diagonal band, clamped to `k + 1`. The previous row is kept for the
//!   transposition rule. The whole state is `Copy` and allocation-free;
//! * `can_match` prunes a branch as soon as every band cell exceeds `k`;
//! * `prefix_chars` (Lucene `prefix_length`) requires the first chars of
//!   the term to equal the query's exactly.
//!
//! The reference oracle is `surch_search::fuzzy::bounded_damerau_levenshtein`
//! (property-tested against this automaton in
//! `crates/surch-search/tests/fuzzy_automaton.rs`).

use fst::Automaton;

/// Lucene's fuzzy query accepts edit distances from 0 to 2.
pub const MAX_AUTOMATON_EDITS: u8 = 2;

const BAND_CAPACITY: usize = 2 * MAX_AUTOMATON_EDITS as usize + 1;

/// A term of the dictionary accepted by a fuzzy expansion, with its exact
/// (bounded) edit distance to the query term.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct FuzzyTermHit {
    pub term: String,
    pub edits: u8,
}

/// Optimal-string-alignment Levenshtein automaton over UTF-8 bytes.
#[derive(Debug, Clone)]
pub struct DamerauLevenshteinAutomaton {
    query: Vec<char>,
    max_edits: u8,
    prefix_chars: usize,
    transpositions: bool,
}

/// Automaton state: banded DP rows plus an in-flight UTF-8 decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DamerauLevenshteinState {
    /// Number of complete chars of the term consumed so far (`i`).
    chars: u32,
    /// Band of row `i`: `row[d]` is `D[i][i + d - k]`, clamped to `k + 1`.
    row: [u8; BAND_CAPACITY],
    /// Band of row `i - 1` (for the transposition rule).
    prev_row: [u8; BAND_CAPACITY],
    /// Last complete char of the term (term char `i - 1`).
    last_char: char,
    /// UTF-8 decoder: partial code point and continuation bytes left.
    pending: u32,
    remaining: u8,
    dead: bool,
}

impl DamerauLevenshteinAutomaton {
    /// Builds the automaton. `max_edits` is clamped to
    /// [`MAX_AUTOMATON_EDITS`]; `prefix_chars` is clamped to the query
    /// length (callers implementing Lucene semantics switch to an exact
    /// lookup when `prefix_chars >= query length`, see
    /// `surch_search::fuzzy`).
    pub fn new(query: &str, max_edits: u8, prefix_chars: usize, transpositions: bool) -> Self {
        let query: Vec<char> = query.chars().collect();
        let prefix_chars = prefix_chars.min(query.len());
        Self {
            query,
            max_edits: max_edits.min(MAX_AUTOMATON_EDITS),
            prefix_chars,
            transpositions,
        }
    }

    /// The (clamped) maximum edit distance this automaton accepts.
    pub fn max_edits(&self) -> u8 {
        self.max_edits
    }

    /// The query's leading chars that every accepted term must share, as a
    /// UTF-8 string (empty when `prefix_chars == 0`). Lets callers bound
    /// the FST walk with a range.
    pub fn required_prefix(&self) -> String {
        self.query[..self.prefix_chars].iter().collect()
    }

    fn cap(&self) -> u8 {
        self.max_edits + 1
    }

    fn width(&self) -> usize {
        2 * usize::from(self.max_edits) + 1
    }

    /// Edit distance of an accepted state, `None` when the state does not
    /// match (partial char, dead branch, or distance above `max_edits`).
    pub fn distance(&self, state: &DamerauLevenshteinState) -> Option<u8> {
        if state.dead || state.remaining != 0 || (state.chars as usize) < self.prefix_chars {
            return None;
        }
        let k = isize::from(self.max_edits);
        let idx = self.query.len() as isize + k - state.chars as isize;
        if idx < 0 || idx > 2 * k {
            return None;
        }
        let value = state.row[idx as usize];
        (value <= self.max_edits).then_some(value)
    }

    fn dead_state(state: &DamerauLevenshteinState) -> DamerauLevenshteinState {
        DamerauLevenshteinState {
            dead: true,
            ..*state
        }
    }

    /// Advances the DP by one complete term char.
    fn step_char(&self, state: &DamerauLevenshteinState, c: char) -> DamerauLevenshteinState {
        let i = state.chars as usize;
        if i < self.prefix_chars && self.query.get(i) != Some(&c) {
            return Self::dead_state(state);
        }
        let k = isize::from(self.max_edits);
        let cap = self.cap();
        let width = self.width();
        let n = self.query.len() as isize;
        let i1 = i as isize + 1;
        let mut next = [cap; BAND_CAPACITY];
        for idx in 0..width {
            let j = i1 + idx as isize - k;
            if j < 0 || j > n {
                continue;
            }
            if j == 0 {
                next[idx] = u8::try_from(i1).unwrap_or(u8::MAX).min(cap);
                continue;
            }
            let ju = j as usize;
            // Deletion of the term char: D[i][j] + 1 (old band idx + 1).
            let deletion = if idx + 1 < width {
                state.row[idx + 1]
            } else {
                cap
            };
            // Insertion of the query char: D[i+1][j-1] + 1 (new band idx - 1).
            let insertion = if idx == 0 { cap } else { next[idx - 1] };
            // Substitution / match: D[i][j-1] + cost (old band idx).
            let substitution = state.row[idx].saturating_add(u8::from(self.query[ju - 1] != c));
            let mut value = deletion
                .saturating_add(1)
                .min(insertion.saturating_add(1))
                .min(substitution);
            if self.transpositions
                && i1 >= 2
                && ju >= 2
                && c == self.query[ju - 2]
                && state.last_char == self.query[ju - 1]
            {
                // D[i-1][j-2] + 1 sits at the same band idx in row i - 1.
                value = value.min(state.prev_row[idx].saturating_add(1));
            }
            next[idx] = value.min(cap);
        }
        DamerauLevenshteinState {
            chars: state.chars.saturating_add(1),
            row: next,
            prev_row: state.row,
            last_char: c,
            pending: 0,
            remaining: 0,
            dead: false,
        }
    }
}

impl Automaton for DamerauLevenshteinAutomaton {
    type State = DamerauLevenshteinState;

    fn start(&self) -> Self::State {
        let k = isize::from(self.max_edits);
        let cap = self.cap();
        let n = self.query.len() as isize;
        let mut row = [cap; BAND_CAPACITY];
        for (idx, cell) in row.iter_mut().enumerate().take(self.width()) {
            let j = idx as isize - k;
            if (0..=n).contains(&j) {
                *cell = u8::try_from(j).unwrap_or(u8::MAX).min(cap);
            }
        }
        DamerauLevenshteinState {
            chars: 0,
            row,
            prev_row: [cap; BAND_CAPACITY],
            last_char: '\0',
            pending: 0,
            remaining: 0,
            dead: false,
        }
    }

    fn is_match(&self, state: &Self::State) -> bool {
        self.distance(state).is_some()
    }

    fn can_match(&self, state: &Self::State) -> bool {
        !state.dead
            && state.row[..self.width()]
                .iter()
                .any(|&cell| cell <= self.max_edits)
    }

    fn accept(&self, state: &Self::State, byte: u8) -> Self::State {
        if state.dead {
            return *state;
        }
        if state.remaining == 0 {
            let (pending, remaining) = match byte {
                0x00..=0x7F => return self.step_char(state, char::from(byte)),
                0xC0..=0xDF => (u32::from(byte & 0x1F), 1),
                0xE0..=0xEF => (u32::from(byte & 0x0F), 2),
                0xF0..=0xF7 => (u32::from(byte & 0x07), 3),
                _ => return Self::dead_state(state),
            };
            return DamerauLevenshteinState {
                pending,
                remaining,
                ..*state
            };
        }
        if byte & 0xC0 != 0x80 {
            return Self::dead_state(state);
        }
        let pending = (state.pending << 6) | u32::from(byte & 0x3F);
        let remaining = state.remaining - 1;
        if remaining > 0 {
            return DamerauLevenshteinState {
                pending,
                remaining,
                ..*state
            };
        }
        match char::from_u32(pending) {
            Some(c) => self.step_char(state, c),
            None => Self::dead_state(state),
        }
    }
}

/// A fuzzy term automaton the dictionary walk can run: an [`Automaton`]
/// that also reports the edit distance of an accepted state and the
/// required literal prefix bounding the walk.
pub trait FuzzyAutomaton: Automaton {
    /// Edit distance of an accepted state, `None` when it does not match.
    fn match_distance(&self, state: &Self::State) -> Option<u8>;
    /// See [`DamerauLevenshteinAutomaton::required_prefix`].
    fn literal_prefix(&self) -> String;
}

impl FuzzyAutomaton for DamerauLevenshteinAutomaton {
    fn match_distance(&self, state: &Self::State) -> Option<u8> {
        self.distance(state)
    }

    fn literal_prefix(&self) -> String {
        self.required_prefix()
    }
}

/// Largest number of distinct query chars [`CompiledFuzzyAutomaton`]
/// handles (the classes are the distinct query chars plus one `OTHER`).
const MAX_COMPILED_QUERY_CHARS: usize = 64;
/// Largest number of char-boundary states compiled before falling back to
/// the interpreted automaton.
const MAX_COMPILED_STATES: usize = 8192;
/// Compiled state id of the dead (non-viable) state.
const DEAD: u32 = 0;
/// `distances` entry of a char-boundary state that does not match.
const NO_MATCH: u8 = u8::MAX;

/// Link lot "fuzzy DFA": [`DamerauLevenshteinAutomaton`] compiled, for one
/// query, into a transition table over char-boundary states.
///
/// The recurrence of [`DamerauLevenshteinAutomaton::step_char`] compares a
/// term char `c` only for equality with query chars (prefix check,
/// substitution cost, transposition test) and keeps it as `last_char`,
/// itself only compared for equality with query chars. Every char absent
/// from the query is therefore interchangeable: the input alphabet splits
/// into the distinct query chars plus one `OTHER` class, and a
/// char-boundary state is canonical once its `last_char` is replaced by
/// the `OTHER` representative when absent from the query. Compilation runs
/// the original `step_char` once per reachable (canonical state, class);
/// the walk then costs one table lookup per term char. Non-viable states
/// (the original `can_match` is false) collapse into [`DEAD`]: the
/// original walk prunes them, and a non-viable row stays non-viable.
/// Acceptance distances come from the original `distance`. The UTF-8
/// decoding is the original one. Hits, edits and their order are thus the
/// interpreted automaton's (`compiled_automaton_matches_the_interpreted_one`).
#[derive(Debug, Clone)]
pub struct CompiledFuzzyAutomaton {
    /// Class of each ASCII byte (`classes - 1` = `OTHER`).
    ascii_class: [u8; 128],
    /// Distinct query chars, class `i` = `alphabet[i]`.
    alphabet: Vec<char>,
    /// `alphabet.len() + 1`.
    classes: usize,
    /// `transitions[state * classes + class]`.
    transitions: Vec<u32>,
    /// Acceptance distance per state, [`NO_MATCH`] when not accepting.
    distances: Vec<u8>,
    start: u32,
    required_prefix: String,
}

/// State of a [`CompiledFuzzyAutomaton`]: a char-boundary state id plus
/// the in-flight UTF-8 decoder of the interpreted automaton.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompiledFuzzyState {
    id: u32,
    pending: u32,
    remaining: u8,
}

impl DamerauLevenshteinAutomaton {
    /// Compiles this automaton (see [`CompiledFuzzyAutomaton`]). `None`
    /// when the query has more than [`MAX_COMPILED_QUERY_CHARS`] distinct
    /// chars or more than [`MAX_COMPILED_STATES`] states are reachable: the
    /// caller then walks with the interpreted automaton.
    pub fn compile(&self) -> Option<CompiledFuzzyAutomaton> {
        let mut alphabet: Vec<char> = Vec::new();
        for &c in &self.query {
            if !alphabet.contains(&c) {
                // Review F1: give up at the first char over budget, not
                // after a quadratic scan of the whole query.
                if alphabet.len() == MAX_COMPILED_QUERY_CHARS {
                    return None;
                }
                alphabet.push(c);
            }
        }
        // Review F2: an ASCII char absent from the query always exists (at
        // most 64 distinct query chars out of 128).
        let other = (0u8..0x80)
            .map(char::from)
            .find(|c| !alphabet.contains(c))?;
        let classes = alphabet.len() + 1;
        let canonical = |mut state: DamerauLevenshteinState| {
            if !alphabet.contains(&state.last_char) {
                state.last_char = other;
            }
            state
        };
        let mut ids: std::collections::HashMap<DamerauLevenshteinState, u32> =
            std::collections::HashMap::new();
        // Index 0 is DEAD; its representative is never stepped.
        let mut states: Vec<DamerauLevenshteinState> = vec![Self::dead_state(&self.start())];
        let mut transitions: Vec<u32> = vec![DEAD; classes];
        let mut distances: Vec<u8> = vec![NO_MATCH];
        let start_state = canonical(self.start());
        let start = if self.can_match(&start_state) {
            ids.insert(start_state, 1);
            states.push(start_state);
            transitions.extend(std::iter::repeat_n(DEAD, classes));
            distances.push(self.distance(&start_state).unwrap_or(NO_MATCH));
            1
        } else {
            DEAD
        };
        let mut next_to_expand = 1usize;
        while next_to_expand < states.len() {
            if next_to_expand.is_multiple_of(128) {
                surch_types::execution::Stage::Expansion.check().ok()?;
            }
            let state = states[next_to_expand];
            for class in 0..classes {
                let c = alphabet.get(class).copied().unwrap_or(other);
                let stepped = canonical(self.step_char(&state, c));
                let target = if stepped.dead || !self.can_match(&stepped) {
                    DEAD
                } else if let Some(&id) = ids.get(&stepped) {
                    id
                } else {
                    if states.len() >= MAX_COMPILED_STATES {
                        return None;
                    }
                    let id = u32::try_from(states.len()).ok()?;
                    ids.insert(stepped, id);
                    states.push(stepped);
                    transitions.extend(std::iter::repeat_n(DEAD, classes));
                    distances.push(self.distance(&stepped).unwrap_or(NO_MATCH));
                    id
                };
                transitions[next_to_expand * classes + class] = target;
            }
            next_to_expand += 1;
        }
        let other_class = u8::try_from(classes - 1).ok()?;
        let mut ascii_class = [other_class; 128];
        for (class, &c) in alphabet.iter().enumerate() {
            if c.is_ascii() {
                ascii_class[c as usize] = u8::try_from(class).ok()?;
            }
        }
        Some(CompiledFuzzyAutomaton {
            ascii_class,
            alphabet,
            classes,
            transitions,
            distances,
            start,
            required_prefix: self.required_prefix(),
        })
    }
}

impl CompiledFuzzyAutomaton {
    /// Number of compiled char-boundary states, [`DEAD`] included.
    pub fn state_count(&self) -> usize {
        self.distances.len()
    }

    fn class_of(&self, c: char) -> usize {
        if c.is_ascii() {
            return usize::from(self.ascii_class[c as usize]);
        }
        self.alphabet
            .iter()
            .position(|&a| a == c)
            .unwrap_or(self.classes - 1)
    }

    fn step(&self, id: u32, c: char) -> CompiledFuzzyState {
        CompiledFuzzyState {
            id: self.transitions[id as usize * self.classes + self.class_of(c)],
            pending: 0,
            remaining: 0,
        }
    }

    const fn dead() -> CompiledFuzzyState {
        CompiledFuzzyState {
            id: DEAD,
            pending: 0,
            remaining: 0,
        }
    }
}

impl Automaton for CompiledFuzzyAutomaton {
    type State = CompiledFuzzyState;

    fn start(&self) -> Self::State {
        CompiledFuzzyState {
            id: self.start,
            pending: 0,
            remaining: 0,
        }
    }

    fn is_match(&self, state: &Self::State) -> bool {
        self.match_distance(state).is_some()
    }

    fn can_match(&self, state: &Self::State) -> bool {
        state.id != DEAD
    }

    fn accept(&self, state: &Self::State, byte: u8) -> Self::State {
        if state.id == DEAD {
            return *state;
        }
        if state.remaining == 0 {
            let (pending, remaining) = match byte {
                0x00..=0x7F => {
                    return CompiledFuzzyState {
                        id: self.transitions[state.id as usize * self.classes
                            + usize::from(self.ascii_class[usize::from(byte)])],
                        pending: 0,
                        remaining: 0,
                    }
                }
                0xC0..=0xDF => (u32::from(byte & 0x1F), 1),
                0xE0..=0xEF => (u32::from(byte & 0x0F), 2),
                0xF0..=0xF7 => (u32::from(byte & 0x07), 3),
                _ => return Self::dead(),
            };
            return CompiledFuzzyState {
                id: state.id,
                pending,
                remaining,
            };
        }
        if byte & 0xC0 != 0x80 {
            return Self::dead();
        }
        let pending = (state.pending << 6) | u32::from(byte & 0x3F);
        let remaining = state.remaining - 1;
        if remaining > 0 {
            return CompiledFuzzyState {
                id: state.id,
                pending,
                remaining,
            };
        }
        match char::from_u32(pending) {
            Some(c) => self.step(state.id, c),
            None => Self::dead(),
        }
    }
}

impl FuzzyAutomaton for CompiledFuzzyAutomaton {
    fn match_distance(&self, state: &Self::State) -> Option<u8> {
        if state.remaining != 0 {
            return None;
        }
        let distance = self.distances[state.id as usize];
        (distance != NO_MATCH).then_some(distance)
    }

    fn literal_prefix(&self) -> String {
        self.required_prefix.clone()
    }
}

/// Runs the automaton over a whole string (test/diagnostic helper and the
/// reference for per-term distance checks): `Some(distance)` when `term`
/// is accepted.
pub fn automaton_distance(automaton: &DamerauLevenshteinAutomaton, term: &str) -> Option<u8> {
    let mut state = automaton.start();
    for &byte in term.as_bytes() {
        if !automaton.can_match(&state) {
            return None;
        }
        state = automaton.accept(&state, byte);
    }
    automaton.distance(&state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dist(query: &str, term: &str, k: u8) -> Option<u8> {
        automaton_distance(&DamerauLevenshteinAutomaton::new(query, k, 0, true), term)
    }

    #[test]
    fn exact_and_single_edits() {
        assert_eq!(dist("dupont", "dupont", 0), Some(0));
        assert_eq!(dist("dupont", "dupond", 0), None);
        assert_eq!(dist("dupont", "dupond", 1), Some(1));
        assert_eq!(dist("dupont", "dupontt", 1), Some(1));
        assert_eq!(dist("dupont", "dupon", 1), Some(1));
        assert_eq!(dist("dupont", "dpuont", 1), Some(1));
        assert_eq!(dist("dupont", "dpuont", 2), Some(1));
        assert_eq!(dist("dupont", "martin", 2), None);
    }

    #[test]
    fn transpositions_can_be_disabled() {
        let plain = DamerauLevenshteinAutomaton::new("jean", 1, 0, false);
        assert_eq!(automaton_distance(&plain, "jaen"), None);
        let plain2 = DamerauLevenshteinAutomaton::new("jean", 2, 0, false);
        assert_eq!(automaton_distance(&plain2, "jaen"), Some(2));
    }

    #[test]
    fn distances_count_chars_not_bytes() {
        assert_eq!(dist("helene", "hélène", 2), Some(2));
        assert_eq!(dist("hélène", "hélèn", 1), Some(1));
        assert_eq!(dist("éloïse", "éolïse", 1), Some(1));
    }

    #[test]
    fn prefix_chars_must_match_exactly() {
        let automaton = DamerauLevenshteinAutomaton::new("martin", 1, 2, true);
        assert_eq!(automaton_distance(&automaton, "martyn"), Some(1));
        assert_eq!(automaton_distance(&automaton, "mratin"), None);
        assert_eq!(automaton_distance(&automaton, "m"), None);
    }

    /// Every string over `alphabet` of length `0..=max_len`.
    fn all_strings(alphabet: &[char], max_len: usize) -> Vec<String> {
        let mut out = vec![String::new()];
        let mut frontier = vec![String::new()];
        for _ in 0..max_len {
            let mut next = Vec::new();
            for prefix in &frontier {
                for &c in alphabet {
                    let mut s = prefix.clone();
                    s.push(c);
                    next.push(s);
                }
            }
            out.extend(next.iter().cloned());
            frontier = next;
        }
        out
    }

    /// Byte-by-byte walk of both automata, as the FST stream drives them:
    /// same viability before each byte, same match distance after it.
    fn assert_same_walk(
        interpreted: &DamerauLevenshteinAutomaton,
        compiled: &CompiledFuzzyAutomaton,
        term: &str,
    ) {
        assert_same_bytes(interpreted, compiled, term.as_bytes());
    }

    /// Review F3: viability, match and distance compared on the start state
    /// and after every byte, the last one included.
    fn assert_same_bytes(
        interpreted: &DamerauLevenshteinAutomaton,
        compiled: &CompiledFuzzyAutomaton,
        bytes: &[u8],
    ) {
        let term = String::from_utf8_lossy(bytes);
        let mut a = interpreted.start();
        let mut b = compiled.start();
        let same = |a: &DamerauLevenshteinState, b: &CompiledFuzzyState| {
            assert_eq!(
                interpreted.can_match(a),
                compiled.can_match(b),
                "viability {term:?}"
            );
            assert_eq!(
                interpreted.is_match(a),
                compiled.is_match(b),
                "match {term:?}"
            );
            assert_eq!(
                interpreted.distance(a),
                compiled.match_distance(b),
                "distance {term:?}"
            );
        };
        same(&a, &b);
        for &byte in bytes {
            assert_eq!(
                interpreted.can_match(&a),
                compiled.can_match(&b),
                "viability {term:?}"
            );
            if !interpreted.can_match(&a) {
                return;
            }
            a = interpreted.accept(&a, byte);
            b = compiled.accept(&b, byte);
            same(&a, &b);
        }
    }

    #[test]
    fn compiled_automaton_matches_on_the_review_edge_cases() {
        let cases: &[(&str, &str, u8, usize)] = &[
            ("", "", 0, 0),
            ("a", "b", 0, 0),
            ("a", "a", 0, 0),
            ("aaaaaaaaab", "aaaaaaaaba", 2, 0),
            ("abcdefghijklmnop", "abcdefghijkmlnop", 1, 0),
            ("abcdef", "abxyef", 2, 0),
            ("漢😀a", "😀漢a", 2, 0),
            ("\0ab", "a\0b", 2, 0),
            ("éa", "éa", 1, usize::MAX),
            ("éa", "éb", 1, usize::MAX),
            ("é😀martin", "é😀martyn", 2, 2),
        ];
        for &(query, term, k, prefix) in cases {
            for transpositions in [true, false] {
                let interpreted =
                    DamerauLevenshteinAutomaton::new(query, k, prefix, transpositions);
                let compiled = interpreted.compile().expect("compiles");
                assert_same_walk(&interpreted, &compiled, term);
            }
        }
        // Overlong UTF-8 and an out-of-range scalar: whatever the
        // interpreted decoder does, the compiled one does the same.
        for (query, bytes) in [("/", &[0xC0u8, 0xAF][..]), ("a", &[0xF4, 0x90, 0x80, 0x80])] {
            let interpreted = DamerauLevenshteinAutomaton::new(query, 0, 0, true);
            let compiled = interpreted.compile().expect("compiles");
            assert_same_bytes(&interpreted, &compiled, bytes);
        }
    }

    #[test]
    fn compile_budgets_fall_back_at_their_exact_limits() {
        let distinct =
            |n: u32| -> String { (0..n).map(|i| char::from_u32(0x100 + i).unwrap()).collect() };
        assert!(DamerauLevenshteinAutomaton::new(&distinct(64), 0, 0, true)
            .compile()
            .is_some());
        assert!(DamerauLevenshteinAutomaton::new(&distinct(65), 0, 0, true)
            .compile()
            .is_none());
        let at_limit = DamerauLevenshteinAutomaton::new(&"a".repeat(8190), 0, 0, true)
            .compile()
            .expect("8192 states fit");
        assert_eq!(at_limit.state_count(), 8192);
        assert!(
            DamerauLevenshteinAutomaton::new(&"a".repeat(8191), 0, 0, true)
                .compile()
                .is_none()
        );
        // The query holding the former OTHER candidates still compiles.
        assert!(
            DamerauLevenshteinAutomaton::new("\u{FFFF}\u{FFFE}\u{10FFFF}", 1, 0, true)
                .compile()
                .is_some()
        );
    }

    #[test]
    fn compiled_walk_matches_inside_a_prefix_bounded_range() {
        use fst::IntoStreamer;
        let mut words: Vec<String> = [
            "a",
            "é",
            "é😀",
            "é😀martin",
            "é😀martyn",
            "é😀mrtin",
            "é😀z",
            "é😁martin",
            "éa",
            "f",
        ]
        .map(String::from)
        .to_vec();
        words.extend(all_strings(&['é', '😀', 'm'], 4));
        words.sort();
        words.dedup();
        let set = fst::Set::from_iter(words.iter()).expect("sorted");
        for (query, k, prefix) in [("é😀martin", 2, 2), ("é😀m", 1, 1), ("é😀", 2, 2)] {
            let interpreted = DamerauLevenshteinAutomaton::new(query, k, prefix, true);
            let compiled = interpreted.compile().expect("compiles");
            let bounds = interpreted.required_prefix();
            let upper = crate::postings::prefix_upper_bound(bounds.as_bytes());
            let mut left = Vec::new();
            let mut builder = set.search_with_state(&interpreted).ge(bounds.as_bytes());
            if let Some(upper) = &upper {
                builder = builder.lt(upper);
            }
            let mut stream = builder.into_stream();
            while let Some((bytes, state)) = fst::Streamer::next(&mut stream) {
                left.push((bytes.to_vec(), interpreted.distance(&state)));
            }
            let mut right = Vec::new();
            let mut builder = set.search_with_state(&compiled).ge(bounds.as_bytes());
            if let Some(upper) = &upper {
                builder = builder.lt(upper);
            }
            let mut stream = builder.into_stream();
            while let Some((bytes, state)) = fst::Streamer::next(&mut stream) {
                right.push((bytes.to_vec(), compiled.match_distance(&state)));
            }
            assert_eq!(left, right, "{query} k={k} prefix={prefix}");
            assert!(left.iter().any(|(_, d)| d.is_some()), "{query}");
        }
    }

    #[test]
    fn compiled_automaton_matches_the_interpreted_one() {
        let queries = all_strings(&['a', 'b', 'é'], 4);
        let terms = all_strings(&['a', 'b', 'é', 'x'], 5);
        for query in &queries {
            for k in 0..=2 {
                for prefix in 0..=2 {
                    for transpositions in [true, false] {
                        let interpreted =
                            DamerauLevenshteinAutomaton::new(query, k, prefix, transpositions);
                        let compiled = interpreted.compile().expect("small query compiles");
                        for term in &terms {
                            assert_same_walk(&interpreted, &compiled, term);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn compiled_automaton_rejects_invalid_utf8_like_the_interpreted_one() {
        let interpreted = DamerauLevenshteinAutomaton::new("éa", 2, 0, true);
        let compiled = interpreted.compile().expect("compiles");
        for bytes in [
            &[0xC3u8, 0x41][..],
            &[0x80],
            &[0xF8],
            &[0xED, 0xA0, 0x80],
            &[0xC3],
        ] {
            let mut a = interpreted.start();
            let mut b = compiled.start();
            for &byte in bytes {
                a = interpreted.accept(&a, byte);
                b = compiled.accept(&b, byte);
                assert_eq!(interpreted.can_match(&a), compiled.can_match(&b));
                assert_eq!(interpreted.distance(&a), compiled.match_distance(&b));
            }
        }
    }

    #[test]
    fn compiled_dictionary_walk_returns_the_same_hits_in_order() {
        use fst::IntoStreamer;
        let mut words: Vec<String> = all_strings(&['m', 'a', 'r', 'é'], 5);
        words
            .extend(["martin", "martine", "marton", "matrin", "mrtin", "zartin"].map(String::from));
        words.sort();
        words.dedup();
        let set = fst::Set::from_iter(words.iter()).expect("sorted");
        for (query, k, prefix) in [
            ("martin", 2, 0),
            ("marie", 2, 1),
            ("mar", 1, 0),
            ("éa", 2, 0),
        ] {
            let interpreted = DamerauLevenshteinAutomaton::new(query, k, prefix, true);
            let compiled = interpreted.compile().expect("compiles");
            let mut left = Vec::new();
            let mut stream = set.search_with_state(&interpreted).into_stream();
            while let Some((bytes, state)) = fst::Streamer::next(&mut stream) {
                left.push((bytes.to_vec(), interpreted.distance(&state)));
            }
            let mut right = Vec::new();
            let mut stream = set.search_with_state(&compiled).into_stream();
            while let Some((bytes, state)) = fst::Streamer::next(&mut stream) {
                right.push((bytes.to_vec(), compiled.match_distance(&state)));
            }
            assert_eq!(left, right, "{query} k={k} prefix={prefix}");
            assert!(!left.is_empty());
        }
    }

    #[test]
    fn empty_query_accepts_short_terms() {
        assert_eq!(dist("", "", 1), Some(0));
        assert_eq!(dist("", "a", 1), Some(1));
        assert_eq!(dist("", "ab", 1), None);
    }
}
