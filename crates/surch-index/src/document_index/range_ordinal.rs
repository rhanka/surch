//! CPU lot 4a.1: the CERTIFIED ordinal dictionary behind a lexical `range`.
//!
//! A `range` on a mapped `text` field is answered today by walking the
//! field's term dictionary and unioning the postings of every accepted term
//! (see `surch-api::search::range_term_plan`). At 28.9 M documents the deces
//! `DATE_NAISSANCE` / `DATE_DECES` family walks ~2 549 terms and reads 2.7 M
//! postings to keep 63 k candidates. Every one of those fields also stores a
//! `.raw` keyword column — one `u32` code per document into a per-segment
//! dictionary — so the same predicate can be answered by READING THE CODES OF
//! THE CANDIDATES: `O(log D + |candidates|)` instead of `Σ df`.
//!
//! Two facts make that possible, and neither is free:
//!
//! 1. **A code is not a lexical ordinal.** Codes follow the order in which
//!    the segment met the values, so `RangeOrdinalMap` carries the missing
//!    bijection: `sorted_values` lists the codes in VALUE order (rank -> code)
//!    and `code_to_rank` is its inverse (code -> rank). The rank
//!    window of a `range` is then two binary searches over `sorted_values`.
//! 2. **A `.raw` column is not automatically the parent field's match set.**
//!    The certificate below admits a column only when the parent's index, the
//!    `.raw` FIELD's index and the column itself all hold the SAME single
//!    value per document. Anything else refuses the certificate and the caller
//!    keeps the term walk.
//!
//! # The certificate
//!
//! Static, from the mapping:
//!
//! - the parent field is `text` or `keyword` (a `date` / numeric / boolean /
//!   geo parent has its own comparator and is NEVER read as a lexical
//!   column: `_NORM` and `yyyyMMdd` are two different semantics);
//! - it declares a `raw` sub-field of type `keyword` with NO normaliser and
//!   no `ignore_above` (otherwise the stored value is not the parent's
//!   value), and the parent itself has no `ignore_above` (otherwise a value
//!   the column keeps is missing from the parent's index);
//! - `index_prefixes` is irrelevant here: Surch keeps its prefix fan-out in
//!   a separate write-time table, so the parent's term dictionary — the one
//!   the term walk reads — holds the analysed values and nothing else.
//!
//! Per segment, from the lengths the index already maintains:
//!
//! - `stats(parent).total_terms == stats(parent).doc_count > 0`: every
//!   document that contributed a term contributed exactly ONE, i.e. no
//!   document carries several analysed values;
//! - `stats(raw).doc_count == stats(parent).doc_count`: the `.raw` FIELD
//!   covers exactly the documents the parent indexes;
//! - `stats(raw).total_terms == stats(raw).doc_count`: the `.raw` field
//!   indexes exactly ONE term per document. This is the
//!   check the parent's own lengths CANNOT make, and the CPU lot 4a review's
//!   P0 finding: a document holding `[" ", "19900101"]` indexes a single
//!   analysed term under the `text` parent (a blank has no token) but TWO
//!   under the `.raw` keyword sub-field, while the column — one code per
//!   document — keeps only one of them.
//!
//! Per value and per code, verified once when the map is built:
//!
//! - `mapping.index_terms(parent, value) == [value]` — the parent's indexed
//!   term for a document holding `value` is `value` itself, hence a lexical
//!   comparison of `value` (the column's stored value) against the bounds is
//!   exactly the term walk's decision. A value the parent does not index
//!   verbatim (an analysed token stream, a normalised twin) refuses;
//! - **the `.raw` field's own dictionary equals the column's**: same distinct
//!   values, and the same number of documents per value. A value the column
//!   dropped (or invented), or a document the column lost, refuses — this is
//!   also what rejects a `""` the column keeps while the `.raw` field indexes
//!   no term for it;
//! - **one code per document**: every local document of the segment whose
//!   `.raw` field indexes a term carries exactly one non-`ABSENT` code, and
//!   no code falls outside the dictionary (that one is corruption, reported
//!   as a [`SubfieldColumnReadError`], never a silent refusal).
//!
//! Residual, documented rather than claimed: a permutation of values among
//! the documents (document A's code holding B's value and vice versa, with
//! the per-value counts still matching) would need the `.raw` postings to
//! detect, i.e. exactly the `Σ df` read this column replaces. The writer
//! derives the code and the posting from the same analysed document
//! (`analyze_document`), so that shape can only come from outside corruption,
//! which the `_source` verification of the sibling small-set arm still
//! catches.
//!
//! # Cache
//!
//! The map is built at most once per (segment, column) and cached on the
//! column behind [`OrdinalSlot`]; the fingerprint of every segment length the
//! admission depends on (dictionary and codes lengths, the parent's and the
//! `.raw` field's `doc_count`/`total_terms`) invalidates it, so the ACTIVE
//! segment (still being written) caches nothing stale. The cache cannot
//! outlive the mapping it was certified under: every mapping change routes
//! through `InMemoryIndex::set_mapping` -> `rebuild_index` ->
//! `DocumentIndex::clear`, which drops or resets the segments and therefore
//! every column and its slot — there is no in-place mapping mutation a cached
//! map could survive.
//!
//! The cache is BOUNDED: a column with more than
//! [`RANGE_ORDINAL_MAX_DISTINCT_VALUES`] distinct values refuses the
//! certificate instead of pinning its map (8 B per value, so 8 MiB per
//! admitted slot at the cap), and a slot holds at most one map.
//!
//! # Cost
//!
//! `code_to_rank` + `sorted_values` are two `u32` per DISTINCT value: 8 B
//! per value, i.e. ~0.76 MiB per segment and field at 100 000 distinct
//! values ([`RangeOrdinalMap::bytes_for_distinct_values`]), counted in
//! [`SubfieldColumn::memory_bytes`]. No per-document column is added — the
//! codes are the ones the segment already stores. Building the certificate
//! reads that column's dictionary once (`O(D)`) and its codes once
//! (`O(documents)` `u32`, one `pread` of the codes region on a spilled
//! column), never the postings: it is the price of a certificate that
//! validates the column rather than the parent's statistics, paid once per
//! (segment, column) and cached.

use std::ops::Bound;
use std::sync::Arc;

use crate::mapping::{FieldType, IndexMapping};

use super::SubfieldSegment;
use super::{DocumentIndex, Segment, SubfieldColumn, SubfieldColumnReadError};

/// The sub-field name the certificate admits. `raw` is the ES/Lucene
/// convention for the keyword twin of an analysed field (matchID's deces
/// mapping declares exactly that).
pub(super) const RAW_SUBFIELD: &str = "raw";

/// Lot 4a review (P2): the largest column dictionary a map is built for. Two
/// `u32` per distinct value, so one admitted slot costs at most 8 MiB, and a
/// column above the cap keeps the term walk instead of pinning a map — the
/// cache bound is `segments × columns a restricted range asked for × 8 MiB`,
/// never a function of a column's cardinality.
const RANGE_ORDINAL_MAX_DISTINCT_VALUES: usize = 1_048_576;

#[cfg(test)]
thread_local! {
    /// Test-only cap override, so a guard can cross the bound without
    /// materialising a million distinct values.
    static RANGE_ORDINAL_MAX_DISTINCT_FOR_TEST: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// The distinct-value cap of a column map, [`RANGE_ORDINAL_MAX_DISTINCT_VALUES`]
/// unless a test pinned its own.
fn max_distinct_values() -> usize {
    #[cfg(test)]
    if let Some(cap) = RANGE_ORDINAL_MAX_DISTINCT_FOR_TEST.with(std::cell::Cell::get) {
        return cap;
    }
    RANGE_ORDINAL_MAX_DISTINCT_VALUES
}

/// Test hook: pin the distinct-value cap of the map (see
/// [`RANGE_ORDINAL_MAX_DISTINCT_VALUES`]); `None` restores the production one.
#[cfg(test)]
pub(super) fn set_range_ordinal_max_distinct_for_test(cap: Option<usize>) {
    RANGE_ORDINAL_MAX_DISTINCT_FOR_TEST.with(|cell| cell.set(cap));
}

/// The `parent.raw` column path of `parent`.
pub(super) fn raw_path(parent: &str) -> String {
    format!("{parent}.{RAW_SUBFIELD}")
}

/// Lot 4a.2: the field whose certified `raw` column answers a `range` on
/// `field` — `field` itself when it is the parent (`DATE_DECES`), or that
/// parent when `field` IS the `raw` sub-field (`DATE_DECES.raw`): the column
/// holds exactly the values the sub-field's postings hold, and the
/// certificate's value rule pins both to the parent's own terms.
fn ordinal_parent(field: &str) -> &str {
    field
        .strip_suffix(RAW_SUBFIELD)
        .and_then(|trimmed| trimmed.strip_suffix('.'))
        .unwrap_or(field)
}

/// Lot 4a.1: code <-> lexical rank bijection of ONE segment column.
#[derive(Debug)]
pub struct RangeOrdinalMap {
    /// `rank of each code` — indexed by dictionary code.
    code_to_rank: Vec<u32>,
    /// The codes in VALUE order — the binary-searched table.
    sorted_values: Vec<u32>,
}

impl RangeOrdinalMap {
    /// Distinct values (codes) the column holds.
    pub fn distinct_values(&self) -> usize {
        self.sorted_values.len()
    }

    /// Resident bytes of the map: two `u32` per distinct value.
    pub fn bytes(&self) -> usize {
        Self::bytes_for_distinct_values(self.distinct_values())
    }

    /// The design budget of this lot: 8 B per distinct value, ~0.76 MiB per
    /// segment and field at 100 000 distinct values.
    pub const fn bytes_for_distinct_values(distinct: usize) -> usize {
        distinct.saturating_mul(8)
    }

    /// The codes in value order (rank -> code).
    fn codes_in_value_order(&self) -> &[u32] {
        &self.sorted_values
    }

    /// Lexical rank of `code`, `None` when the code is outside the
    /// dictionary (corruption the caller reports as a read error).
    pub(super) fn rank_of_code(&self, code: u32) -> Option<u32> {
        self.code_to_rank.get(code as usize).copied()
    }

    /// Build the map of a column whose dictionary and per-value document
    /// counts have already been read, or `None` when they do not line up
    /// value by value with the `.raw` field's own dictionary.
    ///
    /// `counts[code]` is how many documents of the segment carry `code`;
    /// `field_terms` is the `.raw` field's `(term, df)` list, sorted by term
    /// bytes. Both sides are compared in VALUE order, so the same sort that
    /// produces the rank table also proves the column says exactly what the
    /// field's index says, value by value and document count by document
    /// count.
    fn from_column(
        values: &[Box<str>],
        counts: &[u64],
        field_terms: &[(String, u64)],
    ) -> Option<Self> {
        if values.len() != counts.len() || values.len() != field_terms.len() {
            return None;
        }
        let mut sorted_values: Vec<u32> = (0..values.len() as u32).collect();
        sorted_values
            .sort_unstable_by(|&left, &right| values[left as usize].cmp(&values[right as usize]));
        for (rank, &code) in sorted_values.iter().enumerate() {
            let (term, documents) = &field_terms[rank];
            if values[code as usize].as_ref() != term.as_str()
                || counts[code as usize] != *documents
            {
                return None;
            }
        }
        let mut code_to_rank = vec![0_u32; values.len()];
        for (rank, &code) in sorted_values.iter().enumerate() {
            code_to_rank[code as usize] = rank as u32;
        }
        Some(Self {
            code_to_rank,
            sorted_values,
        })
    }
}

/// Whether the mapping lets `parent`'s lexical `range` be answered from its
/// `raw` column at all (the static half of the certificate; the lengths,
/// dictionary and code halves live in [`Segment::certify_range_ordinal`]).
fn admits_parent(mapping: &IndexMapping, parent: &str) -> bool {
    let Some(parent_mapping) = mapping.field(parent) else {
        return false;
    };
    // A calendar / numeric / boolean / geo parent has its own comparator:
    // never assimilate it to the column's byte order.
    if !matches!(
        parent_mapping.field_type,
        FieldType::Text | FieldType::Keyword
    ) {
        return false;
    }
    if parent_mapping.ignore_above.is_some() {
        return false;
    }
    let Some(raw) = parent_mapping
        .subfields()
        .find_map(|(name, mapping)| (name == RAW_SUBFIELD).then_some(mapping))
    else {
        return false;
    };
    raw.field_type == FieldType::Keyword
        && raw.normalizer_name().is_none()
        && raw.ignore_above.is_none()
}

/// Lot 4a.1: the segment lengths the certificate depends on. A change means
/// either the dictionary grew (new codes need their rank), a document was
/// added (the doc counts move), or a document carrying several values
/// arrived (`total_terms` outruns `doc_count` in the parent OR in the `.raw`
/// field) — all of them require a rebuild, and a rebuild is refused the
/// admission when it no longer holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Fingerprint {
    dict_len: u64,
    codes_len: u64,
    parent_doc_count: u64,
    parent_total_terms: u64,
    raw_doc_count: u64,
    raw_total_terms: u64,
}

#[derive(Debug)]
pub(super) struct CachedOrdinal {
    fingerprint: Fingerprint,
    map: Option<Arc<RangeOrdinalMap>>,
}

/// Per-column cache slot: the map (or the refusal) of the last certificate
/// attempt, valid while the segment's [`Fingerprint`] is unchanged.
pub(super) type OrdinalSlot = Arc<std::sync::Mutex<Option<CachedOrdinal>>>;

impl SubfieldColumn {
    /// The cache slot of this column's ordinal map. `pub(super)` so the
    /// cache survives a cloned column (a request snapshot) without a second
    /// build.
    pub(super) fn ordinal_slot(&self) -> &OrdinalSlot {
        &self.ordinal
    }

    /// Lot 4a review (P2): resident bytes of this column's cached ordinal map
    /// — nothing while no restricted `range` asked for it — counted in
    /// [`Self::memory_bytes`].
    pub(super) fn ordinal_map_bytes(&self) -> u64 {
        self.ordinal
            .lock()
            .ok()
            .and_then(|slot| {
                slot.as_ref()
                    .and_then(|cached| cached.map.as_ref())
                    .map(|map| map.bytes() as u64)
            })
            .unwrap_or(0)
    }

    /// `(distinct values, codes)` lengths whatever the layout.
    pub(super) fn column_lengths(&self) -> (u64, u64) {
        match self.disk {
            Some(disk) => (u64::from(disk.dict_len), u64::from(disk.codes_len)),
            None => (self.dict.len() as u64, self.codes.len() as u64),
        }
    }

    /// The dictionary of the column in code order, whatever the layout.
    /// A spilled column pays ONE whole-dict read (bounded by its distinct
    /// values), counted as such; it never reads the codes. An unreadable
    /// spilled dictionary is a [`SubfieldColumnReadError`] — the same typed
    /// error the per-id reader reports once a column has been admitted, so
    /// construction-time corruption never masquerades as a refusal.
    pub(super) fn dictionary_values(
        &self,
        store: Option<&SubfieldSegment>,
        path: &str,
    ) -> Result<Vec<Box<str>>, SubfieldColumnReadError> {
        let unreadable = || SubfieldColumnReadError {
            field_path: path.to_owned(),
        };
        match self.disk {
            Some(disk) => {
                let store = store.ok_or_else(unreadable)?;
                Self::read_spilled_dict(disk, store).ok_or_else(unreadable)
            }
            None => Ok(self.dict.clone()),
        }
    }

    /// How many documents of this column carry each dictionary code,
    /// `ABSENT` holes excluded (the per-code population the certificate
    /// compares with the `.raw` field's per-term document frequencies).
    /// Reads the codes region once — the only whole-column read the
    /// certificate pays — and reports a code outside the dictionary as
    /// corruption, never as a refusal.
    fn code_counts(
        &self,
        store: Option<&SubfieldSegment>,
        path: &str,
    ) -> Result<Vec<u64>, SubfieldColumnReadError> {
        let mut counts = vec![0_u64; self.column_lengths().0 as usize];
        let unreadable = || SubfieldColumnReadError {
            field_path: path.to_owned(),
        };
        let mut count = |code: u32| -> Result<(), SubfieldColumnReadError> {
            if code == Self::ABSENT {
                return Ok(());
            }
            let Some(slot) = counts.get_mut(code as usize) else {
                return Err(unreadable());
            };
            *slot = slot.saturating_add(1);
            Ok(())
        };
        match self.disk {
            Some(disk) => {
                let store = store.ok_or_else(unreadable)?;
                let codes = Self::read_spilled_codes(disk, store).ok_or_else(unreadable)?;
                for &code in &codes {
                    count(code)?;
                }
            }
            None => {
                for &code in &self.codes {
                    count(code)?;
                }
            }
        }
        Ok(counts)
    }
}

impl Segment {
    /// Lot 4a.1: the certified map of `parent.raw` in this segment, built
    /// once and cached — `Ok(None)` when the certificate refuses the column
    /// (the caller then keeps the existing term walk), and a
    /// [`SubfieldColumnReadError`] when the column itself cannot be read back.
    pub(super) fn range_ordinal_map(
        &self,
        mapping: &IndexMapping,
        parent: &str,
    ) -> Result<Option<Arc<RangeOrdinalMap>>, SubfieldColumnReadError> {
        let path = raw_path(parent);
        let Some(column) = self.subfield_values.get(&path) else {
            return Ok(None);
        };
        let (dict_len, codes_len) = column.column_lengths();
        let parent_stats = self.field_stats.get(parent);
        let raw_stats = self.field_stats.get(&path);
        let fingerprint = Fingerprint {
            dict_len,
            codes_len,
            parent_doc_count: parent_stats.map_or(0, |stats| stats.doc_count),
            parent_total_terms: parent_stats.map_or(0, |stats| stats.total_terms),
            raw_doc_count: raw_stats.map_or(0, |stats| stats.doc_count),
            raw_total_terms: raw_stats.map_or(0, |stats| stats.total_terms),
        };
        if let Ok(cached) = column.ordinal_slot().lock() {
            if let Some(cached) = cached.as_ref() {
                if cached.fingerprint == fingerprint {
                    return Ok(cached.map.clone());
                }
            }
        }
        let map = self
            .certify_range_ordinal(mapping, parent, &path, dict_len, parent_stats, raw_stats)?
            .map(Arc::new);
        if let Ok(mut slot) = column.ordinal_slot().lock() {
            *slot = Some(CachedOrdinal {
                fingerprint,
                map: map.clone(),
            });
        }
        Ok(map)
    }

    /// The per-segment half of the certificate: every length, dictionary and
    /// code check the module doc lists, in the cheapest-first order. `Ok(None)`
    /// refuses (the term walk answers), `Err` reports a column that cannot be
    /// read back.
    fn certify_range_ordinal(
        &self,
        mapping: &IndexMapping,
        parent: &str,
        path: &str,
        dict_len: u64,
        parent_stats: Option<&super::FieldLengthStats>,
        raw_stats: Option<&super::FieldLengthStats>,
    ) -> Result<Option<RangeOrdinalMap>, SubfieldColumnReadError> {
        if !admits_parent(mapping, parent) {
            return Ok(None);
        }
        // One analysed term per contributing document, and at least one.
        let Some(parent_stats) = parent_stats
            .filter(|stats| stats.doc_count > 0 && stats.total_terms == stats.doc_count)
        else {
            return Ok(None);
        };
        // The `.raw` FIELD: the same documents, and exactly one indexed term
        // per document (the case the parent's own lengths cannot show).
        let Some(raw_stats) = raw_stats else {
            return Ok(None);
        };
        if raw_stats.doc_count != parent_stats.doc_count
            || raw_stats.total_terms != raw_stats.doc_count
        {
            return Ok(None);
        }
        if dict_len > max_distinct_values() as u64 {
            return Ok(None);
        }
        let column = self
            .subfield_values
            .get(path)
            .expect("the caller resolved the column before fingerprinting it");
        // The column's dictionary: the parent's own single term per value.
        let values = column.dictionary_values(self.subfield_segment.as_deref(), path)?;
        if values.is_empty()
            || !values
                .iter()
                .all(|value| mapping.index_terms(parent, value) == [value.as_ref()])
        {
            return Ok(None);
        }
        // The column's codes: one non-`ABSENT` entry per document, every code
        // inside the dictionary (an outside code is corruption).
        let counts = column.code_counts(self.subfield_segment.as_deref(), path)?;
        // The `.raw` field's own dictionary, compared value by value.
        let Some(mut field_terms) = self.terms.term_doc_freqs(path) else {
            return Ok(None);
        };
        field_terms.sort_unstable_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
        Ok(RangeOrdinalMap::from_column(&values, &counts, &field_terms))
    }
}

/// Lot 4a.2: the lexical window of a `range` clause, as the byte bounds the
/// term walk already uses (verbatim bound bytes for `text`, the normalised
/// term for `keyword`).
#[derive(Clone, Copy, Debug)]
pub struct RangeOrdinalBounds<'a> {
    lower: Bound<&'a [u8]>,
    upper: Bound<&'a [u8]>,
}

impl<'a> RangeOrdinalBounds<'a> {
    pub fn new(lower: Bound<&'a [u8]>, upper: Bound<&'a [u8]>) -> Self {
        Self { lower, upper }
    }
}

impl Segment {
    /// Lot 4a.2: keep the members of `ids` (ascending, all inside this
    /// segment) whose value rank falls in the clause's window.
    fn range_ordinal_keep(
        &self,
        mapping: &IndexMapping,
        parent: &str,
        bounds: &RangeOrdinalBounds<'_>,
        ids: &[u32],
    ) -> Result<Option<Vec<u32>>, SubfieldColumnReadError> {
        let path = raw_path(parent);
        let Some(map) = self.range_ordinal_map(mapping, parent)? else {
            return Ok(None);
        };
        let Some(column) = self.subfield_values.get(&path) else {
            // Lot 4a review (P1): fail closed. A segment the caller reached
            // and that declares no column can still index `.raw` terms, so
            // answering `[]` here would drop its documents from the result.
            return Ok(None);
        };
        let mut reader = super::SelectiveSubfieldColumn::new(
            column,
            self.subfield_segment.as_deref(),
            &path,
            ids.len(),
        );
        let Some((low, high)) = rank_window(&mut reader, &map, bounds)? else {
            return Ok(Some(Vec::new()));
        };
        let mut kept = Vec::new();
        for &id in ids {
            let Some(code) = reader.code_at(id - self.doc_base)? else {
                continue;
            };
            let Some(rank) = map.rank_of_code(code) else {
                return Err(reader.error());
            };
            if rank >= low && rank < high {
                kept.push(id);
            }
        }
        Ok(Some(kept))
    }
}

/// The half-open rank window `[low, high)` of `bounds` over the map's value
/// order: two binary searches, `O(log D)` dictionary reads.
fn rank_window(
    reader: &mut super::SelectiveSubfieldColumn<'_>,
    map: &RangeOrdinalMap,
    bounds: &RangeOrdinalBounds<'_>,
) -> Result<Option<(u32, u32)>, SubfieldColumnReadError> {
    let sorted = map.codes_in_value_order();
    let low = match bounds.lower {
        Bound::Included(lower) => partition_point(sorted, |code| {
            Ok(reader.value_for_code(code)?.as_bytes() < lower)
        })?,
        Bound::Excluded(lower) => partition_point(sorted, |code| {
            Ok(reader.value_for_code(code)?.as_bytes() <= lower)
        })?,
        Bound::Unbounded => 0,
    };
    let high = match bounds.upper {
        Bound::Included(upper) => partition_point(sorted, |code| {
            Ok(reader.value_for_code(code)?.as_bytes() <= upper)
        })?,
        Bound::Excluded(upper) => partition_point(sorted, |code| {
            Ok(reader.value_for_code(code)?.as_bytes() < upper)
        })?,
        Bound::Unbounded => sorted.len() as u32,
    };
    Ok((low < high).then_some((low, high)))
}

/// `partition_point` over a table whose predicate can fail: the first index
/// for which `predicate` returns `false`, assuming it is monotone (it is:
/// `sorted` is in value order, see [`RangeOrdinalMap::from_column`]).
fn partition_point(
    sorted: &[u32],
    mut predicate: impl FnMut(u32) -> Result<bool, SubfieldColumnReadError>,
) -> Result<u32, SubfieldColumnReadError> {
    let (mut low, mut high) = (0_usize, sorted.len());
    while low < high {
        let middle = low + (high - low) / 2;
        if predicate(sorted[middle])? {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    Ok(low as u32)
}

impl DocumentIndex {
    /// Lot 4a.1: the certified map of `field.raw` in every segment that
    /// declares the column (`None` = the certificate refuses that segment, a
    /// column that cannot be read back reading as refused). Diagnostics and
    /// guards only — the query path goes through
    /// [`Self::range_ordinal_candidates`].
    pub fn range_ordinal_maps(
        &self,
        mapping: &IndexMapping,
        field: &str,
    ) -> Vec<Option<Arc<RangeOrdinalMap>>> {
        let parent = ordinal_parent(field);
        let path = raw_path(parent);
        if !self.certified_column_readable(field) {
            return Vec::new();
        }
        self.segments
            .iter()
            .filter(|segment| segment.subfield_values.contains_key(&path))
            .map(|segment| segment.range_ordinal_map(mapping, parent).ok().flatten())
            .collect()
    }

    /// Lot 4a review (P2): whether the certificate admits EVERY segment `ids`
    /// reaches — the gate the caller asks BEFORE it prices the term walk, so
    /// a clause no column can serve pays nothing extra. `Ok(false)` also
    /// covers the index that declares no such column at all.
    pub fn certifies_range_ordinal(
        &self,
        mapping: &IndexMapping,
        field: &str,
        ids: &[u32],
    ) -> Result<bool, SubfieldColumnReadError> {
        if !self.certified_column_readable(field) {
            return Ok(false);
        }
        let parent = ordinal_parent(field);
        for (position, _, _) in self.range_ordinal_reached(ids) {
            let segment = &self.segments[position];
            if segment.range_ordinal_map(mapping, parent)?.is_none() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether a certified column can be consulted at all: the index must
    /// declare `field`'s column somewhere, and its term dictionaries must
    /// reflect every write — a deferred bulk leaves them stale, and the
    /// certificate compares the column with the `.raw` field's dictionary.
    fn certified_column_readable(&self, field: &str) -> bool {
        !self.terms_dirty() && self.has_subfield_values(&raw_path(ordinal_parent(field)))
    }

    /// The segment slices `ids` reaches, `(segment index, start, stop)`.
    fn range_ordinal_reached(&self, ids: &[u32]) -> Vec<(usize, usize, usize)> {
        debug_assert!(
            ids.windows(2).all(|pair| pair[0] <= pair[1]),
            "the restricted range slices `ids` with partition_point, which \
             assumes ascending ids"
        );
        let mut reached = Vec::new();
        for (position, segment) in self.segments.iter().enumerate() {
            let end = self
                .segments
                .get(position + 1)
                .map_or(u32::MAX, |next| next.doc_base);
            let start = ids.partition_point(|&id| id < segment.doc_base);
            let stop = ids.partition_point(|&id| id < end);
            if start < stop {
                reached.push((position, start, stop));
            }
        }
        reached
    }

    /// Lot 4a.2: the members of `ids` (ascending internal ids, typically a
    /// selective sibling clause's candidate set) whose `field` value lies in
    /// `bounds`, read from the segment's certified ordinal column instead of
    /// the term dictionary. `Ok(None)` means the certificate refuses at
    /// least one segment `ids` reaches: the caller keeps the term walk.
    /// A declined call never yields a partial set, and an unreadable code is
    /// a [`SubfieldColumnReadError`], never a silently missing document.
    pub fn range_ordinal_candidates(
        &self,
        mapping: &IndexMapping,
        field: &str,
        bounds: &RangeOrdinalBounds<'_>,
        ids: &[u32],
    ) -> Result<Option<Vec<u32>>, SubfieldColumnReadError> {
        if !self.certified_column_readable(field) {
            return Ok(None);
        }
        let parent = ordinal_parent(field);
        let mut kept = Vec::new();
        for (position, start, stop) in self.range_ordinal_reached(ids) {
            let segment = &self.segments[position];
            match segment.range_ordinal_keep(mapping, parent, bounds, &ids[start..stop])? {
                Some(kept_here) => kept.extend(kept_here),
                None => return Ok(None),
            }
        }
        Ok(Some(kept))
    }
}
