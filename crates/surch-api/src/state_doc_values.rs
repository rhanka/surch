//! MVP L1c: doc-values support for aggregations served without `_source`.
//!
//! Aggregations read, per matched document, the field value as
//! [`crate::search`]'s `FieldValueView` exposes it: the stored multi-field
//! sub-field projection (`NOM.raw`), else the `_source` value passed
//! through the field's keyword normalizer. Serving them from the index
//! instead (term dictionary x postings, sub-field columns) is exact only
//! when every indexed value of the field maps to exactly one index term
//! that rebuilds the same JSON value. [`FieldValueKinds`] records, at index
//! time, which JSON kinds each top-level scalar field carried, so the
//! query side can prove that per field (and otherwise keep the `_source`
//! path).

use std::collections::BTreeMap;

use serde_json::Value;
use surch_index::mapping::{
    coerce_integer, exceeds_ignore_above, CoercedInteger, FieldType, IndexMapping, ResolvedAnalyzer,
};

/// Every value was a JSON string indexed as exactly one term equal to the
/// value the aggregation reads (normalised for a keyword with normalizer,
/// verbatim otherwise).
pub(crate) const KIND_STRING: u8 = 1;
/// Every value was a JSON integer (`|n| <= 2^53`) indexed as exactly one
/// term equal to its decimal text.
pub(crate) const KIND_INTEGER: u8 = 2;
/// Anything else: array, object, boolean, float, a string analysed to zero
/// or several terms, ...
pub(crate) const KIND_OTHER: u8 = 4;

/// Largest integer magnitude a `terms` key keeps distinct: keys compare as
/// `f64` (`TermsKey::Number`), so two integers beyond `2^53` may collide.
const MAX_EXACT_INTEGER: u64 = 1 << 53;

/// How the values of one field rebuild from its index terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocValueKind {
    /// No document carries a non-null value.
    NoValue,
    /// Each term is the JSON string value.
    String,
    /// Each term is the decimal text of the JSON integer value.
    Integer,
}

/// Per top-level field, the union of the value kinds of every indexed
/// document (MVP L1c). Recomputed from scratch by a full rebuild, extended
/// by appends, persisted in the index `META` file (format 3).
#[derive(Debug, Clone, Default)]
pub(crate) struct FieldValueKinds {
    /// `true` when the index was reopened from a data directory written
    /// before the kinds existed (`META` format 2): nothing is known until
    /// the next full rebuild.
    unknown: bool,
    by_field: BTreeMap<String, u8>,
}

impl FieldValueKinds {
    pub(crate) fn unknown() -> Self {
        Self {
            unknown: true,
            by_field: BTreeMap::new(),
        }
    }

    pub(crate) fn from_parts(by_field: BTreeMap<String, u8>) -> Self {
        Self {
            unknown: false,
            by_field,
        }
    }

    pub(crate) fn is_unknown(&self) -> bool {
        self.unknown
    }

    pub(crate) fn by_field(&self) -> &BTreeMap<String, u8> {
        &self.by_field
    }

    /// Whether [`Self::union`] with `other` would change nothing.
    pub(crate) fn includes(&self, other: &Self) -> bool {
        let known = |(field, bits): (&String, &u8)| {
            self.by_field
                .get(field)
                .is_some_and(|known| known & bits == *bits)
        };
        (self.unknown || !other.unknown) && other.by_field.iter().all(known)
    }

    pub(crate) fn union(&mut self, other: &Self) {
        self.unknown |= other.unknown;
        for (field, bits) in &other.by_field {
            *self.by_field.entry(field.clone()).or_insert(0) |= bits;
        }
    }

    /// OR the per-document bits produced by `tracker` into the table.
    pub(crate) fn merge(&mut self, tracker: &KindTracker, bits: &[u8]) {
        for ((field, _, _, _), &bit) in tracker.fields.iter().zip(bits) {
            if bit != 0 {
                *self.by_field.entry((*field).to_owned()).or_insert(0) |= bit;
            }
        }
    }

    /// The kind of `field`'s values when they rebuild exactly from the
    /// index terms; `None` when unknown or mixed.
    pub(crate) fn kind(&self, field: &str) -> Option<DocValueKind> {
        if self.unknown {
            return None;
        }
        match self.by_field.get(field).copied().unwrap_or(0) {
            0 => Some(DocValueKind::NoValue),
            KIND_STRING => Some(DocValueKind::String),
            KIND_INTEGER => Some(DocValueKind::Integer),
            _ => None,
        }
    }
}

/// Whether a mapped top-level field type is indexed as one verbatim /
/// normalised term per value (the types a `terms` / `date_histogram` /
/// `composite` / `cardinality` aggregation reads as doc values).
pub(crate) fn is_doc_value_type(field_type: FieldType) -> bool {
    matches!(
        field_type,
        FieldType::Keyword
            | FieldType::Integer
            | FieldType::Long
            | FieldType::Short
            | FieldType::Byte
            | FieldType::Float
            | FieldType::Double
            | FieldType::Boolean
            | FieldType::Date
    )
}

/// The fields of one mapping whose value kinds are tracked, with the index
/// analyzer each one is indexed with. Built once per indexing batch.
pub(crate) struct KindTracker<'m> {
    /// `(field, index analyzer, keyword normalizer applies on read,
    /// keyword `ignore_above`)`.
    fields: Vec<(&'m str, ResolvedAnalyzer, bool, Option<i32>)>,
}

impl<'m> KindTracker<'m> {
    pub(crate) fn new(mapping: &'m IndexMapping) -> Self {
        let fields = mapping
            .fields()
            .filter(|(_, field)| is_doc_value_type(field.field_type))
            .map(|(name, field)| {
                let normalized =
                    field.field_type == FieldType::Keyword && field.normalizer_name().is_some();
                let ignore_above = (field.field_type == FieldType::Keyword)
                    .then_some(field.ignore_above)
                    .flatten();
                (
                    name,
                    field.index_analyzer(mapping.analysis()),
                    normalized,
                    ignore_above,
                )
            })
            .collect();
        Self { fields }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// One bit set per tracked field for `source` (aligned with the
    /// tracker's fields).
    pub(crate) fn classify(&self, source: &Value) -> Vec<u8> {
        let Some(object) = source.as_object() else {
            return vec![0; self.fields.len()];
        };
        self.fields
            .iter()
            .map(|(name, analyzer, normalized, ignore_above)| {
                classify_field_value(object.get(*name), analyzer, *normalized, *ignore_above).bits
            })
            .collect()
    }
}

/// Owned counterpart of [`KindTracker`] that can be cached across documents
/// in a bulk batch without borrowing `InMemoryIndex::mapping`.
pub(crate) struct OwnedKindTracker {
    fields: Vec<(String, ResolvedAnalyzer, bool, Option<i32>)>,
    /// Integer sub-fields contribute refusal counts, but their value kinds
    /// come from the stored projection, not the top-level kind table.
    integer_subfields: Vec<(String, String, FieldType)>,
}

impl OwnedKindTracker {
    pub(crate) fn new(mapping: &IndexMapping) -> Self {
        let mut fields = Vec::new();
        let mut integer_subfields = Vec::new();
        for (name, field) in mapping.fields() {
            if is_doc_value_type(field.field_type) {
                let normalized =
                    field.field_type == FieldType::Keyword && field.normalizer_name().is_some();
                let ignore_above = (field.field_type == FieldType::Keyword)
                    .then_some(field.ignore_above)
                    .flatten();
                fields.push((
                    name.to_owned(),
                    field.index_analyzer(mapping.analysis()),
                    normalized,
                    ignore_above,
                ));
            }
            for (sub_name, sub) in field.subfields() {
                if sub.field_type.is_integer() {
                    integer_subfields.push((
                        format!("{name}.{sub_name}"),
                        name.to_owned(),
                        sub.field_type,
                    ));
                }
            }
        }
        Self {
            fields,
            integer_subfields,
        }
    }

    pub(crate) fn classify_values(&self, source: &Value) -> Vec<ValueClassification> {
        let Some(object) = source.as_object() else {
            return vec![
                ValueClassification::default();
                self.fields.len() + self.integer_subfields.len()
            ];
        };
        self.fields
            .iter()
            .map(|(name, analyzer, normalized, ignore_above)| {
                classify_field_value(
                    object.get(name.as_str()),
                    analyzer,
                    *normalized,
                    *ignore_above,
                )
            })
            .chain(self.integer_subfields.iter().map(|(_, parent, kind)| {
                object
                    .get(parent)
                    .map_or_else(ValueClassification::default, |value| {
                        classify_integer_value(*kind, value)
                    })
            }))
            .collect()
    }

    pub(crate) fn record_write(
        &self,
        dst: &mut FieldValueKinds,
        values: &[ValueClassification],
        index: &str,
    ) {
        let (top, sub) = values.split_at(self.fields.len());
        for ((name, _, _, _), value) in self.fields.iter().zip(top) {
            if value.bits != 0 {
                *dst.by_field.entry(name.clone()).or_insert(0) |= value.bits;
            }
        }
        let integer_fields =
            self.fields
                .iter()
                .zip(top)
                .filter_map(|((name, analyzer, _, _), value)| {
                    matches!(analyzer, ResolvedAnalyzer::Integer(_)).then_some((name, value))
                });
        let integer_subfields = self
            .integer_subfields
            .iter()
            .zip(sub)
            .map(|((name, _, _), value)| (name, value));
        for (name, value) in integer_fields.chain(integer_subfields) {
            metrics::counter!(
                "surch_integer_values_refused_total", "index" => index.to_owned(), "field" => name.clone()
            )
            .increment(value.refused);
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ValueClassification {
    bits: u8,
    refused: u64,
}

pub(crate) fn merge_classifications(
    dst: &mut Vec<ValueClassification>,
    src: &[ValueClassification],
) {
    if dst.is_empty() {
        dst.extend_from_slice(src);
    } else {
        for (all, value) in dst.iter_mut().zip(src) {
            all.bits |= value.bits;
            all.refused += value.refused;
        }
    }
}

pub(crate) fn coerce_integer_value(kind: FieldType, value: &Value) -> CoercedInteger {
    match value {
        Value::Null => CoercedInteger::Absent,
        Value::String(text) => coerce_integer(kind, text),
        Value::Number(number) => coerce_integer(kind, &number.to_string()),
        _ => CoercedInteger::Refused,
    }
}

fn classify_integer_value(kind: FieldType, value: &Value) -> ValueClassification {
    if let Value::Array(values) = value {
        return ValueClassification {
            bits: KIND_OTHER,
            refused: values
                .iter()
                .map(|item| classify_integer_value(kind, item).refused)
                .sum(),
        };
    }
    match coerce_integer_value(kind, value) {
        CoercedInteger::Absent => ValueClassification::default(),
        CoercedInteger::Value(value) if value.unsigned_abs() <= MAX_EXACT_INTEGER => {
            ValueClassification {
                bits: KIND_INTEGER,
                refused: 0,
            }
        }
        CoercedInteger::Value(_) => ValueClassification {
            bits: KIND_OTHER,
            refused: 0,
        },
        CoercedInteger::Refused => ValueClassification {
            bits: KIND_OTHER,
            refused: 1,
        },
    }
}

fn classify_field_value(
    value: Option<&Value>,
    analyzer: &ResolvedAnalyzer,
    normalized: bool,
    ignore_above: Option<i32>,
) -> ValueClassification {
    if let ResolvedAnalyzer::Integer(kind) = analyzer {
        return value.map_or_else(ValueClassification::default, |value| {
            classify_integer_value(*kind, value)
        });
    }
    ValueClassification {
        bits: classify_non_integer_value(value, analyzer, normalized, ignore_above),
        refused: 0,
    }
}

fn classify_non_integer_value(
    value: Option<&Value>,
    analyzer: &ResolvedAnalyzer,
    normalized: bool,
    ignore_above: Option<i32>,
) -> u8 {
    match value {
        None | Some(Value::Null) => 0,
        // A value above `ignore_above` is not indexed: the document
        // has no term, i.e. no doc value, for the field.
        Some(Value::String(text))
            if ignore_above.is_some_and(|limit| exceeds_ignore_above(text, limit)) =>
        {
            0
        }
        Some(Value::Number(number))
            if ignore_above
                .is_some_and(|limit| exceeds_ignore_above(&number.to_string(), limit)) =>
        {
            0
        }
        Some(Value::String(text)) => {
            let terms = analyzer.terms(text);
            // A blank term is never indexed (`PostingsBuilder::add`
            // rejects `term.trim().is_empty()`; ES indexes `""`), so a
            // value normalised to blanks has no term to read.
            let indexed = terms.len() == 1 && !terms[0].trim().is_empty();
            if indexed && (normalized || terms[0] == *text) {
                KIND_STRING
            } else {
                KIND_OTHER
            }
        }
        Some(Value::Number(number)) => {
            let exact = number
                .as_u64()
                .map(|n| n <= MAX_EXACT_INTEGER)
                .or_else(|| {
                    number
                        .as_i64()
                        .map(|n| n.unsigned_abs() <= MAX_EXACT_INTEGER)
                })
                .unwrap_or(false);
            if !exact {
                return KIND_OTHER;
            }
            let text = number.to_string();
            let terms = analyzer.terms(&text);
            if terms.len() == 1 && terms[0] == text {
                KIND_INTEGER
            } else {
                KIND_OTHER
            }
        }
        Some(_) => KIND_OTHER,
    }
}

/// Rebuild the JSON value an aggregation reads from one index term of a
/// field of `kind`. `None` when the term does not parse back (never for a
/// term written under that kind).
pub(crate) fn value_from_term(term: &str, kind: DocValueKind) -> Option<Value> {
    match kind {
        DocValueKind::String => Some(Value::String(term.to_owned())),
        DocValueKind::Integer => serde_json::from_str::<serde_json::Number>(term)
            .ok()
            .filter(|number| number.is_i64() || number.is_u64())
            .map(Value::Number),
        DocValueKind::NoValue => None,
    }
}

/// A dense set of internal doc ids `[0, len)`.
#[derive(Clone, Debug)]
pub struct DocBitSet {
    words: Vec<u64>,
    len: u32,
    count: u64,
    /// First and last word index that can hold a member, `[first_word,
    /// last_word]`; `first_word > last_word` when the set holds none (CPU lot
    /// 6b.4). Every walk over the words is bounded by it, so a bitmap over a
    /// 28.9 M-doc range whose members sit in the first tenth of the range is
    /// never cleared nor enumerated over the other nine tenths.
    first_word: usize,
    last_word: usize,
}

impl Default for DocBitSet {
    fn default() -> Self {
        Self {
            words: Vec::new(),
            len: 0,
            count: 0,
            first_word: usize::MAX,
            last_word: 0,
        }
    }
}

impl DocBitSet {
    pub fn with_len(len: u32) -> Self {
        Self {
            words: vec![0; (len as usize).div_ceil(64)],
            len,
            count: 0,
            ..Self::default()
        }
    }

    /// The word indices `[start, end)` that can hold a member — empty when the
    /// set holds none, so both the walks and the clears of a reused bitmap are
    /// bounded by what it really holds.
    fn word_bounds(&self) -> (usize, usize) {
        if self.first_word > self.last_word {
            (0, 0)
        } else {
            (self.first_word, self.last_word + 1)
        }
    }

    /// Record that `word` may now hold a member.
    fn touch_word(&mut self, word: usize) {
        self.first_word = self.first_word.min(word);
        self.last_word = self.last_word.max(word);
    }

    /// Recompute the count and the word span from the words in `words`, which
    /// must cover every non-zero word left in the set.
    fn refresh_span_and_count(&mut self, words: std::ops::RangeInclusive<usize>) {
        let mut first = usize::MAX;
        let mut last = 0;
        let mut count = 0u64;
        for word in words {
            let bits = self.words[word];
            if bits != 0 {
                first = first.min(word);
                last = word;
                count += u64::from(bits.count_ones());
            }
        }
        self.first_word = first;
        self.last_word = last;
        self.count = count;
    }

    /// Number of slots (`next_doc_id` of the index).
    pub fn len(&self) -> u32 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Number of members.
    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn insert(&mut self, doc: u32) {
        if doc >= self.len {
            return;
        }
        let index = (doc / 64) as usize;
        let word = &mut self.words[index];
        let bit = 1u64 << (doc % 64);
        if *word & bit == 0 {
            *word |= bit;
            self.count += 1;
            self.touch_word(index);
        }
    }

    #[inline]
    pub fn contains(&self, doc: u32) -> bool {
        doc < self.len && self.words[(doc / 64) as usize] & (1u64 << (doc % 64)) != 0
    }

    /// Whether any member lies in `[start, end)`.
    pub fn any_in(&self, start: u32, end: u32) -> bool {
        let end = end.min(self.len);
        if start >= end {
            return false;
        }
        let (first, last) = ((start / 64) as usize, ((end - 1) / 64) as usize);
        (first..=last).any(|index| {
            let mut word = self.words[index];
            if index == first {
                word &= u64::MAX << (start % 64);
            }
            if index == last {
                let top = (end - 1) % 64;
                if top < 63 {
                    word &= (1u64 << (top + 1)) - 1;
                }
            }
            word != 0
        })
    }

    /// Number of members in `[start, end)` (word popcounts over the
    /// range only — the selective column reader asks this per segment
    /// before streaming the members of that segment).
    pub fn count_in(&self, start: u32, end: u32) -> u64 {
        let end = end.min(self.len);
        if start >= end {
            return 0;
        }
        let (first, last) = ((start / 64) as usize, ((end - 1) / 64) as usize);
        (first..=last)
            .map(|index| {
                let mut word = self.words[index];
                if index == first {
                    word &= u64::MAX << (start % 64);
                }
                if index == last {
                    let top = (end - 1) % 64;
                    if top < 63 {
                        word &= (1u64 << (top + 1)) - 1;
                    }
                }
                word.count_ones() as u64
            })
            .sum()
    }

    /// Prefix popcounts over the words: `prefix[w]` is the number of
    /// members in words `[0, w)`, of length `words.len() + 1`
    /// (8 bytes per 64 slots — the same order as the bitset itself).
    /// Built on demand by the composite ordinal filler when visits
    /// arrive out of ascending order (the term-dictionary walk) and a
    /// member's slot must be ranked in O(1) without materialising the
    /// matched ids.
    pub(crate) fn prefix_counts(&self) -> Vec<u64> {
        let mut prefix = Vec::with_capacity(self.words.len() + 1);
        let mut total = 0u64;
        prefix.push(0);
        for &word in &self.words {
            total += word.count_ones() as u64;
            prefix.push(total);
        }
        prefix
    }

    /// Slot (0-based, ascending) of member `doc` under `prefix`
    /// ([`Self::prefix_counts`]). `doc` must be a member (callers only
    /// rank visited — hence matched — documents).
    pub(crate) fn rank_with_prefix(&self, prefix: &[u64], doc: u32) -> usize {
        let word_index = (doc / 64) as usize;
        let below = if doc.is_multiple_of(64) {
            0
        } else {
            self.words[word_index] & ((1u64 << (doc % 64)) - 1)
        };
        (prefix[word_index] + below.count_ones() as u64) as usize
    }

    /// Members in ascending order, over the words that can hold one.
    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        let (start, end) = self.word_bounds();
        self.words[start..end]
            .iter()
            .enumerate()
            .flat_map(move |(index, &word)| {
                let base = ((start + index) as u32) * 64;
                let mut rest = word;
                std::iter::from_fn(move || {
                    if rest == 0 {
                        return None;
                    }
                    let bit = rest.trailing_zeros();
                    rest &= rest - 1;
                    Some(base + bit)
                })
            })
    }

    /// OR a block of doc ids into the set (CPU lot 6b).
    ///
    /// The blocks of a checked term visit arrive ascending, so the bits of one
    /// 64-slot word are built once instead of one `insert` per posting. Any
    /// order is still correct (the OR is idempotent, the count is raised only
    /// by the bits that were absent); ascending is the order the visitor
    /// guarantees and the one the grouping exploits.
    ///
    /// Ids at or past `len` are DROPPED, word by word as [`Self::insert`]
    /// drops them: `len` is the index's `next_doc_id`, so such an id names no
    /// document and has no bit to set. A dense fuzzy union is therefore the
    /// only reduction that filters them — the id vectors of the sparse
    /// regimes keep whatever the postings or the `within` list held, and lose
    /// it only when a bitmap takes them over (the bound `state::fuzzy_union`
    /// states from the search side).
    pub fn insert_block(&mut self, docs: &[u32]) {
        let mut start = 0;
        while start < docs.len() {
            if docs[start] >= self.len {
                start += 1;
                continue;
            }
            let word_index = docs[start] / 64;
            let mut bits = 0u64;
            let mut end = start;
            while end < docs.len() && docs[end] < self.len && docs[end] / 64 == word_index {
                bits |= 1u64 << (docs[end] % 64);
                end += 1;
            }
            let word = &mut self.words[word_index as usize];
            let added = !*word & bits;
            *word |= bits;
            self.count += u64::from(added.count_ones());
            self.touch_word(word_index as usize);
            start = end;
        }
    }

    /// Empty every word that can hold a member, keeping the allocation (CPU
    /// lot 6b.4: one accumulation bitmap per search reuses the buffer of the
    /// previous clause, and only the words it really set are zeroed).
    pub fn clear(&mut self) {
        let (start, end) = self.word_bounds();
        self.words[start..end].fill(0);
        self.first_word = usize::MAX;
        self.last_word = 0;
        self.count = 0;
    }

    /// Resize the set to `len` slots and empty it, keeping the allocation when
    /// the range did not change — the call a search makes to reuse its dense
    /// fuzzy bitmap for the next clause.
    pub fn reuse_for(&mut self, len: u32) {
        if self.len == len {
            self.clear();
        } else {
            *self = Self::with_len(len);
        }
    }

    /// OR `other` into the set word by word (`other` must have the same
    /// length).
    pub fn union_with(&mut self, other: &Self) {
        let (start, end) = self.word_bounds();
        let (other_start, other_end) = other.word_bounds();
        if other_start >= other_end {
            return;
        }
        let (first, last) = if start >= end {
            (other_start, other_end)
        } else {
            (start.min(other_start), end.max(other_end))
        };
        for word in first..last {
            self.words[word] |= other.words[word];
        }
        self.refresh_span_and_count(first..=last - 1);
    }

    /// AND the set with `other` word by word (`other` must have the same
    /// length). A word `other` does not hold counts as 0, so the AND empties
    /// it — `other.words` shorter than the span leaves members nowhere.
    pub fn intersect_with(&mut self, other: &Self) {
        let (start, end) = self.word_bounds();
        // Walk the span and `other` together: past the last word `other`
        // holds, the cursor yields nothing and the word is AND-ed with the
        // same 0 the indexed `get(word).unwrap_or(0)` substituted for it.
        let mut other_words = other.words.iter().skip(start);
        for word in &mut self.words[start..end] {
            *word &= other_words.next().copied().unwrap_or(0);
        }
        if start < end {
            self.refresh_span_and_count(start..=end - 1);
        } else {
            self.first_word = usize::MAX;
            self.last_word = 0;
            self.count = 0;
        }
    }

    /// AND-NOT the set with `other` word by word (`other` must have the
    /// same length): every member of `other` leaves the set. The
    /// subtraction of the terms429 lot 2a exact `must_not` resolution
    /// runs on it — `other` is one exclusion's certified postings.
    pub fn difference_with(&mut self, other: &Self) {
        let (start, end) = self.word_bounds();
        let mut other_words = other.words.iter().skip(start);
        for word in &mut self.words[start..end] {
            *word &= !other_words.next().copied().unwrap_or(0);
        }
        if start < end {
            self.refresh_span_and_count(start..=end - 1);
        } else {
            self.first_word = usize::MAX;
            self.last_word = 0;
            self.count = 0;
        }
    }

    /// Bytes the words occupy — the temporary buffer a dense fuzzy union
    /// materialises.
    pub fn bytes(&self) -> u64 {
        (self.words.len() as u64).saturating_mul(std::mem::size_of::<u64>() as u64)
    }

    /// The word indices `[start, end)` every walk and every clear of the set is
    /// bounded by (CPU lot 6b.4) — for the tests that pin that bound.
    #[cfg(test)]
    pub(crate) fn word_bounds_for_test(&self) -> (usize, usize) {
        self.word_bounds()
    }

    /// Append the members of `within` (ascending, unique ids) that belong to
    /// the set — `bitmap ∩ within`, ascending.
    ///
    /// Either side drives the walk: iterating `within` and testing each slot
    /// is `O(within)`, materialising the members and galloping them into
    /// `within` is `O(members · log within)`. The first is cheaper as soon as
    /// the candidate set is not much larger than the result. Both walks are
    /// bounded by the slot range the set really covers ([`Self::word_bounds`]),
    /// so a `within` spread over the whole address range costs what it costs
    /// inside the set's own range (CPU lot 6b.4).
    pub fn restricted_members(&self, within: &[u32]) -> Vec<u32> {
        if within.is_empty() || self.count == 0 {
            return Vec::new();
        }
        let (start, end) = self.word_bounds();
        // In `u64`: the end of the word range rounds the slot range up to 64.
        let low = ((start as u64) * 64).min(self.len as u64) as u32;
        let high = ((end as u64) * 64).min(self.len as u64) as u32;
        let low_index = within.partition_point(|&candidate| candidate < low);
        let within = &within[low_index..];
        let high_index = within.partition_point(|&candidate| candidate < high);
        let within = &within[..high_index];
        if within.is_empty() {
            return Vec::new();
        }
        if within.len() <= self.count as usize {
            return within
                .iter()
                .copied()
                .filter(|&doc| self.contains(doc))
                .collect();
        }
        let mut members = Vec::with_capacity(within.len().min(self.count as usize));
        let mut rest = within;
        for doc in self.iter() {
            let position = rest.partition_point(|&candidate| candidate < doc);
            rest = &rest[position..];
            match rest.first() {
                Some(&candidate) if candidate == doc => {
                    members.push(doc);
                    rest = &rest[1..];
                }
                Some(_) => {}
                None => break,
            }
        }
        members
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bitset_ranges_and_iteration() {
        let mut set = DocBitSet::with_len(200);
        for doc in [0, 63, 64, 130, 199, 250] {
            set.insert(doc);
        }
        set.insert(64);
        assert_eq!(set.count(), 5);
        assert_eq!(set.iter().collect::<Vec<_>>(), vec![0, 63, 64, 130, 199]);
        assert!(set.any_in(60, 64));
        assert!(!set.any_in(1, 63));
        assert!(set.any_in(65, 131));
        assert!(!set.any_in(131, 199));
        assert!(set.any_in(131, 300));
        assert!(!set.contains(250));
        assert_eq!(set.count_in(0, 200), 5);
        assert_eq!(set.count_in(60, 130), 2);
        assert_eq!(set.count_in(131, 199), 0);
        assert_eq!(set.count_in(131, 300), 1);
        assert_eq!(set.count_in(200, 100), 0);
        let prefix = set.prefix_counts();
        for (slot, doc) in [0, 63, 64, 130, 199].iter().enumerate() {
            assert_eq!(set.rank_with_prefix(&prefix, *doc), slot, "doc {doc}");
        }
    }

    /// CPU lot 6b: the block feed, the word-wise combination and the
    /// `within` restriction the dense fuzzy union is built on.
    #[test]
    fn bitset_block_feed_combination_and_restriction() {
        let mut set = DocBitSet::with_len(300);
        // Ascending blocks as the postings visitor emits them, including a
        // repeat and a slot past the end.
        set.insert_block(&[0, 1, 64, 65, 290]);
        set.insert_block(&[65, 66, 300]);
        assert_eq!(set.count(), 6);
        assert_eq!(set.iter().collect::<Vec<_>>(), vec![0, 1, 64, 65, 66, 290]);
        assert_eq!(set.bytes(), 5 * 8);

        let mut other = DocBitSet::with_len(300);
        other.insert_block(&[1, 2, 290, 299]);
        let mut union = set.clone();
        union.union_with(&other);
        assert_eq!(
            union.iter().collect::<Vec<_>>(),
            vec![0, 1, 2, 64, 65, 66, 290, 299]
        );
        assert_eq!(union.count(), 8);
        let mut intersection = set.clone();
        intersection.intersect_with(&other);
        assert_eq!(intersection.iter().collect::<Vec<_>>(), vec![1, 290]);
        assert_eq!(intersection.count(), 2);

        // `within` drives the walk when it is the smaller side…
        assert_eq!(
            set.restricted_members(&[0, 64, 65, 290]),
            vec![0, 64, 65, 290]
        );
        assert_eq!(set.restricted_members(&[3, 64, 200]), vec![64]);
        assert!(set.restricted_members(&[]).is_empty());
        // …and the members drive it when they are.
        let dense: Vec<u32> = (0..300).collect();
        assert_eq!(
            set.restricted_members(&dense),
            set.iter().collect::<Vec<_>>()
        );

        set.clear();
        assert_eq!(set.count(), 0);
        assert!(set.iter().next().is_none());
        assert!(set.bytes() > 0, "clearing keeps the allocation");
    }

    /// The word-wise AND counts a word `other` does not hold as 0 — the
    /// `unwrap_or(0)` of the index loop it is written with — so a right-hand
    /// set shorter than this set's span empties the words it does not reach.
    #[test]
    fn intersecting_a_shorter_set_clears_the_words_it_does_not_hold() {
        // `other` holds word 0 only: the members of words 1.. are AND-ed with
        // 0 and the set keeps the bit of the one word both share.
        let mut set = DocBitSet::with_len(300);
        set.insert_block(&[0, 63, 64, 65, 200, 299]);
        let mut shorter = DocBitSet::with_len(64);
        shorter.insert_block(&[0, 63]);
        set.intersect_with(&shorter);
        assert_eq!(set.iter().collect::<Vec<_>>(), vec![0, 63]);
        assert_eq!(set.count(), 2);
        assert_eq!(set.word_bounds_for_test(), (0, 1));

        // `other` ends before the span starts: every word of the span is
        // AND-ed with a word `other` does not have, so the set empties.
        let mut set = DocBitSet::with_len(300);
        set.insert_block(&[128, 200]);
        set.intersect_with(&shorter);
        assert_eq!(set.count(), 0);
        assert!(set.iter().next().is_none());
        assert_eq!(set.word_bounds_for_test(), (0, 0));
    }

    /// Terms429 lot 2a: the AND-NOT subtraction drops exactly the
    /// exclusion's members, refreshes count and span, and a shorter
    /// right-hand set leaves the words it does not reach untouched.
    #[test]
    fn difference_drops_exactly_the_other_members() {
        let mut set = DocBitSet::with_len(300);
        set.insert_block(&[0, 1, 64, 65, 200, 299]);
        let mut exclusion = DocBitSet::with_len(300);
        exclusion.insert_block(&[1, 65, 299, 42]);
        set.difference_with(&exclusion);
        assert_eq!(set.iter().collect::<Vec<_>>(), vec![0, 64, 200]);
        assert_eq!(set.count(), 3);

        // Subtracting everything empties the set and its span.
        let mut all = DocBitSet::with_len(300);
        all.insert_block(&[0, 64, 200]);
        set.difference_with(&all);
        assert_eq!(set.count(), 0);
        assert!(set.iter().next().is_none());
        assert_eq!(set.word_bounds_for_test(), (0, 0));

        // A shorter right-hand set covers only the words it holds.
        let mut set = DocBitSet::with_len(300);
        set.insert_block(&[0, 63, 64, 200]);
        let mut shorter = DocBitSet::with_len(64);
        shorter.insert_block(&[63]);
        set.difference_with(&shorter);
        assert_eq!(set.iter().collect::<Vec<_>>(), vec![0, 64, 200]);
        assert_eq!(set.count(), 3);
    }

    /// CPU lot 6b.4: a bitmap over a 28.9 M-doc range that holds a handful of
    /// ids away from the start is walked, restricted and cleared only over the
    /// words it set — the per-request cost of reusing one dense fuzzy bitmap
    /// instead of allocating `max_doc / 8` bytes per token.
    #[test]
    fn a_reused_bitmap_walks_and_clears_only_the_words_it_set() {
        let len = 28_900_000u32;
        let full_width = (len as usize).div_ceil(64);
        let mut set = DocBitSet::with_len(len);
        assert_eq!(
            set.word_bounds_for_test(),
            (0, 0),
            "an empty set has nothing to walk"
        );
        set.insert_block(&[1_000_000, 1_000_001]);
        let (start, end) = set.word_bounds_for_test();
        assert_eq!((start, end), (15_625, 15_626), "one word holds both ids");
        assert!(
            end < full_width / 10,
            "the walk covers the set's words ({start}..{end}), not the range's \
             ({full_width} words)"
        );
        set.insert(len - 1);
        assert_eq!(set.word_bounds_for_test(), (start, full_width));
        assert_eq!(
            set.iter().collect::<Vec<_>>(),
            vec![1_000_000, 1_000_001, len - 1]
        );
        // `within` is read only inside the span: the ids before it are dropped
        // by a binary search, never tested one by one.
        let within: Vec<u32> = vec![0, 500, 1_000_000, len - 1];
        assert_eq!(
            set.restricted_members(&within),
            vec![1_000_000, len - 1],
            "the restriction keeps the members inside the span"
        );

        set.clear();
        assert_eq!(set.word_bounds_for_test(), (0, 0), "cleared over the span");
        assert_eq!(set.count(), 0);
        assert!(set.iter().next().is_none());
        assert!(set.bytes() > 0, "clearing keeps the allocation");

        set.insert_block(&[7, 8]);
        let bytes = set.bytes();
        set.reuse_for(len);
        assert_eq!(set.bytes(), bytes, "the reuse keeps the allocation");
        assert_eq!(set.count(), 0, "and empties the set");
        assert!(set.iter().next().is_none());
    }

    #[test]
    fn kinds_classify_strings_integers_and_the_rest() {
        let mapping = IndexMapping::from_properties_value(&json!({
            "SEXE": {"type": "keyword"},
            "AGE": {"type": "short"},
            "RATE": {"type": "double"},
            "TITLE": {"type": "text"},
        }))
        .expect("mapping");
        let tracker = KindTracker::new(&mapping);
        let mut kinds = FieldValueKinds::default();
        for source in [
            json!({"SEXE": "M", "AGE": 85, "TITLE": "a b"}),
            json!({"SEXE": null, "AGE": 7}),
            json!({"AGE": 87.0}),
            json!({"AGE": 8.5}),
            json!({"AGE": "85"}),
            json!({"AGE": ""}),
        ] {
            kinds.merge(&tracker, &tracker.classify(&source));
        }
        assert_eq!(kinds.kind("SEXE"), Some(DocValueKind::String));
        assert_eq!(kinds.kind("AGE"), Some(DocValueKind::Integer));
        assert_eq!(kinds.kind("TITLE"), Some(DocValueKind::NoValue));
        for (source, field) in [
            (json!({"SEXE": ""}), "SEXE"),
            (json!({"SEXE": ["M"]}), "SEXE"),
            (json!({"SEXE": 1}), "SEXE"),
            (json!({"AGE": [85]}), "AGE"),
            (json!({"AGE": 40000}), "AGE"),
            (json!({"AGE": "abc"}), "AGE"),
            (json!({"AGE": "   "}), "AGE"),
            (json!({"RATE": 8.5}), "RATE"),
        ] {
            let mut kinds = FieldValueKinds::default();
            kinds.merge(
                &tracker,
                &tracker.classify(&json!({"SEXE": "F", "AGE": 1, "RATE": 1})),
            );
            kinds.merge(&tracker, &tracker.classify(&source));
            assert_eq!(kinds.kind(field), None, "{source}");
        }
        assert_eq!(FieldValueKinds::unknown().kind("SEXE"), None);
        assert_eq!(
            value_from_term("85", DocValueKind::Integer),
            Some(json!(85))
        );
        assert_eq!(value_from_term("8.5", DocValueKind::Integer), None);
    }
}
