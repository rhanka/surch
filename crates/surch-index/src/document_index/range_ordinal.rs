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
//!    bijection: `sorted_values` lists the codes in VALUE order (rank ->
//!    code) and `code_to_rank` is its inverse (code -> rank). The rank
//!    window of a `range` is then two binary searches over `sorted_values`.
//! 2. **A `.raw` column is not automatically the parent field's match set.**
//!    The certificate below admits a column only when the parent's index
//!    holds EXACTLY one term per document for that value — the same value
//!    the column stores. Anything else (a normaliser on the sub-field, a
//!    value the parent analyser splits into several tokens, a document
//!    carrying several values, a calendar-typed parent whose `range` is not
//!    lexical) refuses the certificate and the caller keeps the term walk.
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
//! - `stats(parent).total_terms == stats(parent).doc_count`: every document
//!   that contributed a term contributed exactly ONE, i.e. no document
//!   carries several values (an array would leave the column holding one of
//!   them while the parent indexes all of them);
//! - `stats(column).doc_count == stats(parent).doc_count`: the column covers
//!   exactly the documents the parent indexes.
//!
//! Per value, verified once when the map is built:
//!
//! - `mapping.index_terms(parent, value) == [value]` and the value is not
//!   empty — the parent's indexed term for a document holding `value` is
//!   `value` itself, hence a lexical comparison of `value` (the column's
//!   stored value) against the bounds is exactly the term walk's decision.
//!
//! # Cost
//!
//! `code_to_rank` + `sorted_values` are two `u32` per DISTINCT value: 8 B
//! per value, i.e. ~0.76 MiB per segment and field at 100 000 distinct
//! values ([`RangeOrdinalMap::bytes_for_distinct_values`]). No per-document
//! column is added — the codes are the ones the segment already stores.
//! The map is built at most once per (segment, column) and cached; the
//! fingerprint of the segment lengths that admission depends on invalidates
//! it, so the ACTIVE segment (still being written) caches nothing stale.

use std::ops::Bound;
use std::sync::Arc;

use crate::mapping::{FieldType, IndexMapping};

use super::subfield_segment::SubfieldSegment;
use super::{Segment, SubfieldColumn, SubfieldColumnReadError};

/// The sub-field name the certificate admits. `raw` is the ES/Lucene
/// convention for the keyword twin of an analysed field (matchID's deces
/// mapping declares exactly that).
pub(super) const RAW_SUBFIELD: &str = "raw";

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

    /// Build the map of `column` for `parent`, or `None` when the
    /// certificate refuses it. `values` is the column's dictionary in code
    /// order; the caller has already resolved it (resident slice or one
    /// whole-dict read on a spilled column).
    fn from_values(mapping: &IndexMapping, parent: &str, values: &[Box<str>]) -> Option<Self> {
        if !certificate_holds(mapping, parent, values) {
            return None;
        }
        let mut sorted_values: Vec<u32> = (0..values.len() as u32).collect();
        sorted_values
            .sort_unstable_by(|&left, &right| values[left as usize].cmp(&values[right as usize]));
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
/// `raw` column at all (the static half of the certificate; the per-value
/// and per-segment halves live in [`certificate_holds`] and
/// [`Segment::range_ordinal_map`]).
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

/// The value-level half of the certificate: the parent's index holds exactly
/// the value itself as its single term, so ordering the column's value
/// against the clause's bounds is exactly the term walk's decision.
///
/// An empty value needs no rule of its own: the writer stores no column
/// entry for a value the parent indexes no term for (an empty keyword value
/// has no term, and the column's projection is empty too), so the two sides
/// agree on "no match" by construction —
/// `an_empty_value_is_absent_from_both_sides` guards that.
fn certificate_holds(mapping: &IndexMapping, parent: &str, values: &[Box<str>]) -> bool {
    if !admits_parent(mapping, parent) {
        return false;
    }
    values
        .iter()
        .all(|value| mapping.index_terms(parent, value) == [value.as_ref()])
}

/// Lot 4a.1: the segment lengths the certificate depends on. A change means
/// either the dictionary grew (new codes need their rank), a document was
/// added (the doc counts move), or a document carrying several values
/// arrived (`total_terms` outruns `doc_count`) — all of them require a
/// rebuild, and a rebuild is refused the admission when it no longer holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Fingerprint {
    dict_len: u64,
    codes_len: u64,
    parent_doc_count: u64,
    parent_total_terms: u64,
    column_doc_count: u64,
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

    /// `(distinct values, codes)` lengths whatever the layout.
    fn column_lengths(&self) -> (u64, u64) {
        match self.disk {
            Some(disk) => (u64::from(disk.dict_len), u64::from(disk.codes_len)),
            None => (self.dict.len() as u64, self.codes.len() as u64),
        }
    }

    /// The dictionary of the column in code order, whatever the layout.
    /// A spilled column pays ONE whole-dict read (bounded by its distinct
    /// values), counted as such; it never reads the codes.
    fn dictionary_values(&self, store: Option<&SubfieldSegment>) -> Option<Vec<Box<str>>> {
        match self.disk {
            Some(disk) => Self::read_spilled_dict(disk, store?),
            None => Some(self.dict.clone()),
        }
    }
}

impl Segment {
    /// Lot 4a.1: the certified map of `parent.raw` in this segment, built
    /// once and cached — `None` when the certificate refuses the column
    /// (the caller then keeps the existing term walk).
    pub(super) fn range_ordinal_map(
        &self,
        mapping: &IndexMapping,
        parent: &str,
    ) -> Option<Arc<RangeOrdinalMap>> {
        let path = raw_path(parent);
        let column = self.subfield_values.get(&path)?;
        let (dict_len, codes_len) = column.column_lengths();
        let parent_stats = self.field_stats.get(parent);
        let column_stats = self.field_stats.get(&path);
        let fingerprint = Fingerprint {
            dict_len,
            codes_len,
            parent_doc_count: parent_stats.map_or(0, |stats| stats.doc_count),
            parent_total_terms: parent_stats.map_or(0, |stats| stats.total_terms),
            column_doc_count: column_stats.map_or(0, |stats| stats.doc_count),
        };
        if let Ok(cached) = column.ordinal_slot().lock() {
            if let Some(cached) = cached.as_ref() {
                if cached.fingerprint == fingerprint {
                    return cached.map.clone();
                }
            }
        }
        // The segment half of the certificate: one indexed term per
        // contributing document, and the column covering exactly those
        // documents.
        let single_valued = parent_stats
            .is_some_and(|stats| stats.doc_count > 0 && stats.total_terms == stats.doc_count);
        let covered = parent_stats
            .zip(column_stats)
            .is_some_and(|(parent, column)| column.doc_count == parent.doc_count);
        let map = if single_valued && covered {
            column
                .dictionary_values(self.subfield_segment.as_deref())
                .and_then(|values| RangeOrdinalMap::from_values(mapping, parent, &values))
                .map(Arc::new)
        } else {
            None
        };
        if let Ok(mut slot) = column.ordinal_slot().lock() {
            *slot = Some(CachedOrdinal {
                fingerprint,
                map: map.clone(),
            });
        }
        map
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
        let Some(map) = self.range_ordinal_map(mapping, parent) else {
            return Ok(None);
        };
        let Some(column) = self.subfield_values.get(&path) else {
            // No column in this segment: none of its documents carries a
            // value, so none can match a range.
            return Ok(Some(Vec::new()));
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
/// `sorted` is in value order).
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

impl super::DocumentIndex {
    /// Lot 4a.1: the certified map of `field.raw` in every segment that
    /// declares the column (`None` = the certificate refuses that segment).
    /// Diagnostics and guards only — the query path goes through
    /// [`Self::range_ordinal_candidates`].
    pub fn range_ordinal_maps(
        &self,
        mapping: &IndexMapping,
        field: &str,
    ) -> Vec<Option<Arc<RangeOrdinalMap>>> {
        let parent = ordinal_parent(field);
        let path = raw_path(parent);
        self.segments
            .iter()
            .filter(|segment| segment.subfield_values.contains_key(&path))
            .map(|segment| segment.range_ordinal_map(mapping, parent))
            .collect()
    }

    /// Lot 4a.2: the members of `ids` (ascending internal ids, typically a
    /// selective sibling clause's candidate set) whose `field` value lies in
    /// `bounds`, read from the segment's certified ordinal column instead of
    /// the term dictionary. `Ok(None)` means the certificate refuses at
    /// least one segment `ids` reaches into: the caller keeps the term walk.
    /// A declined call never yields a partial set, and an unreadable code is
    /// a [`SubfieldColumnReadError`], never a silently missing document.
    pub fn range_ordinal_candidates(
        &self,
        mapping: &IndexMapping,
        field: &str,
        bounds: &RangeOrdinalBounds<'_>,
        ids: &[u32],
    ) -> Result<Option<Vec<u32>>, SubfieldColumnReadError> {
        let parent = ordinal_parent(field);
        let path = raw_path(parent);
        if !self.has_subfield_values(&path) {
            return Ok(None);
        }
        let mut kept = Vec::new();
        for (position, segment) in self.segments.iter().enumerate() {
            let end = self
                .segments
                .get(position + 1)
                .map_or(u32::MAX, |next| next.doc_base);
            let start = ids.partition_point(|&id| id < segment.doc_base);
            let stop = ids.partition_point(|&id| id < end);
            if start >= stop {
                continue;
            }
            if !segment.subfield_values.contains_key(&path) {
                // This segment holds no value for the column: none of its
                // documents can match a range.
                continue;
            }
            match segment.range_ordinal_keep(mapping, parent, bounds, &ids[start..stop])? {
                Some(kept_here) => kept.extend(kept_here),
                None => return Ok(None),
            }
        }
        Ok(Some(kept))
    }
}
