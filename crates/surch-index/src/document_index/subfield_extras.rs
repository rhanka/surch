//! The values a sub-field column lacks, listed per sealed segment.
//!
//! A column keeps one value per document, the postings keep them all. The
//! list holds the difference, so that a selection is counted without
//! `_source` and without decoding the postings again.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use surch_types::execution::{CancelCause, Stage};
use thiserror::Error;

use super::{
    DocumentIndex, Segment, SelectiveSubfieldColumn, SubfieldColumn, SubfieldColumnReadError,
};
use crate::postings::PostingsReadError;

/// Retained pair and extra-term bytes per segment and field.
const MAX_LIST_BYTES: usize = 4 << 20;

#[cfg(test)]
thread_local! {
    static MAX_LIST_BYTES_FOR_TEST: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

fn max_list_bytes() -> usize {
    #[cfg(test)]
    if let Some(limit) = MAX_LIST_BYTES_FOR_TEST.get() {
        return limit;
    }
    MAX_LIST_BYTES
}

#[cfg(test)]
pub(super) fn set_max_list_bytes_for_test(limit: Option<usize>) {
    MAX_LIST_BYTES_FOR_TEST.set(limit);
}

/// Empty until built; `None` means the list would exceed [`MAX_LIST_BYTES`].
/// Clones share the retained list for the lifetime of the column. N1 has
/// no eviction or process-wide cap. Concurrent cold requests can build
/// temporary duplicates, of which only one is retained. A process budget
/// and coordinated builds are required in N2 before production.
pub(super) type ExtrasSlot = Arc<OnceLock<Option<SubfieldExtras>>>;

#[derive(Debug)]
pub(super) struct SubfieldExtras {
    /// Values the column's dictionary lacks, usually none.
    pub(super) terms: Vec<Box<str>>,
    /// (local document, value): a dictionary code, or the dictionary's
    /// length plus an index in `terms`.
    pub(super) pairs: Vec<(u32, u32)>,
}

/// Why the values of a sub-field could not be counted.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum SubfieldExtrasError {
    #[error(transparent)]
    Column(#[from] SubfieldColumnReadError),
    #[error("postings of [{term}]: {cause:?}")]
    Postings {
        term: String,
        cause: PostingsReadError,
    },
    #[error(transparent)]
    Cancelled(#[from] CancelCause),
}

/// The columns and lists that count one sub-field over a selection.
#[derive(Debug)]
pub struct SubfieldLists<'a> {
    path: String,
    columns: Vec<ListedColumn<'a>>,
}

#[derive(Debug)]
struct ListedColumn<'a> {
    segment: &'a Segment,
    column: &'a SubfieldColumn,
    list: &'a SubfieldExtras,
    /// First global id of the next segment.
    end: u32,
}

struct ReachedColumn<'a> {
    segment: &'a Segment,
    column: &'a SubfieldColumn,
    end: u32,
}

impl SubfieldColumn {
    pub(super) fn extras_bytes(&self) -> u64 {
        let Some(Some(list)) = self.extras.get() else {
            return 0;
        };
        let header = std::mem::size_of::<Box<str>>();
        let terms: usize = list.terms.iter().map(|term| header + term.len()).sum();
        (terms + std::mem::size_of_val(list.pairs.as_slice())) as u64
    }
}

impl Segment {
    /// `terms`: every value of `path` with its number of postings. `None`
    /// when the list would be too large.
    fn build_extras(
        &self,
        column: &SubfieldColumn,
        path: &str,
        documents: u32,
        terms: &[(String, u64)],
    ) -> Result<Option<SubfieldExtras>, SubfieldExtrasError> {
        let store = self.subfield_segment.as_deref();
        let dict = column.dictionary_values(store, path)?;
        let mut code_of: HashMap<&str, u32> = HashMap::with_capacity(dict.len());
        for (code, value) in dict.iter().enumerate() {
            Stage::Aggregation.at(code)?;
            code_of.insert(value, code as u32);
        }
        let codes_len = column.column_lengths().1 as u32;
        let mut codes: Vec<u32> = Vec::with_capacity(codes_len as usize);
        // Live documents per code: a merge can drop the postings of a dead one.
        let mut held = vec![0_u64; dict.len()];
        let mut reader = SelectiveSubfieldColumn::new(column, store, path, 0);
        for local in 0..codes_len {
            Stage::Aggregation.at(local as usize)?;
            let code = reader.code_at(local)?;
            if let Some(code) = code.filter(|_| self.live_docs.contains(local)) {
                held[code as usize] += 1;
            }
            codes.push(code.unwrap_or(SubfieldColumn::ABSENT));
        }
        let mut list = SubfieldExtras {
            terms: Vec::new(),
            pairs: Vec::new(),
        };
        let mut terms_bytes = 0_usize;
        for (at, (term, frequency)) in terms.iter().enumerate() {
            Stage::Aggregation.at(at)?;
            let code = code_of.get(term.as_str()).copied();
            if code.is_some_and(|code| held[code as usize] == *frequency) {
                continue; // The postings hold nobody else.
            }
            let value = code.unwrap_or((dict.len() + list.terms.len()) as u32);
            if code.is_none() {
                terms_bytes += std::mem::size_of::<Box<str>>() + term.len();
                if terms_bytes + std::mem::size_of_val(list.pairs.as_slice()) > max_list_bytes() {
                    return Ok(None);
                }
                list.terms.push(term.as_str().into());
            }
            let mut outside = false;
            let read = self.visit_term_doc_ids_checked(path, term, |ids| {
                for &id in ids {
                    let local = id.wrapping_sub(self.doc_base);
                    if local >= documents {
                        outside = true;
                    } else if codes.get(local as usize) != Some(&value) {
                        list.pairs.push((local, value));
                    }
                }
            });
            let failed = if outside {
                Some(PostingsReadError::Corrupt)
            } else {
                read.err()
            };
            if let Some(cause) = failed {
                Stage::Aggregation.check()?; // Cancelled, not damaged.
                let term = term.clone();
                return Err(SubfieldExtrasError::Postings { term, cause });
            }
            if terms_bytes + std::mem::size_of_val(list.pairs.as_slice()) > max_list_bytes() {
                return Ok(None);
            }
        }
        list.terms.shrink_to_fit();
        list.pairs.shrink_to_fit();
        tracing::debug!(
            path,
            documents,
            values = terms.len(),
            pairs = list.pairs.len(),
            "sub-field list built"
        );
        Ok(Some(list))
    }
}

impl DocumentIndex {
    /// Whether the selected segments can supply their lists within the build limit.
    /// This preflight reads no columns or postings and does not fill any slot.
    pub fn subfield_lists_servable(
        &self,
        path: &str,
        count_in: impl Fn(u32, u32) -> u64,
        max_build_docs: u32,
    ) -> bool {
        self.reached_columns(path, count_in, max_build_docs)
            .is_some()
    }

    fn reached_columns(
        &self,
        path: &str,
        count_in: impl Fn(u32, u32) -> u64,
        max_build_docs: u32,
    ) -> Option<Vec<ReachedColumn<'_>>> {
        if self.postings_segment_skipped_terms() != 0 {
            return None;
        }
        let mut reached = Vec::new();
        let mut to_build = 0_u32;
        for (position, segment) in self.segments.iter().enumerate() {
            let segment: &Segment = segment;
            let next = self.segments.get(position + 1);
            let end = next.map_or(u32::MAX, |next| next.doc_base);
            if count_in(segment.doc_base, end) == 0 {
                continue;
            }
            if next.is_none() {
                return None; // The last segment can still be written.
            }
            let Some(column) = segment.subfield_values.get(path) else {
                if segment.terms.field_fst(path).is_some() {
                    return None;
                }
                continue; // No document of the segment has a value.
            };
            match column.extras.get() {
                Some(None) => return None,
                Some(Some(_)) => {}
                None => to_build = to_build.saturating_add(end - segment.doc_base),
            }
            reached.push(ReachedColumn {
                segment,
                column,
                end,
            });
        }
        (to_build <= max_build_docs).then_some(reached)
    }

    /// The columns and lists of `path` in every segment a selection reaches;
    /// `count_in(start, end)` counts its documents in `[start, end)`. Missing
    /// lists are built unless they cover more than `max_build_docs` documents.
    /// `None` when the field must be counted another way. A failed or
    /// cancelled build leaves nothing behind.
    pub fn subfield_lists(
        &self,
        path: &str,
        count_in: impl Fn(u32, u32) -> u64,
        max_build_docs: u32,
    ) -> Result<Option<SubfieldLists<'_>>, SubfieldExtrasError> {
        let Some(reached) = self.reached_columns(path, count_in, max_build_docs) else {
            return Ok(None);
        };
        let mut columns = Vec::with_capacity(reached.len());
        for ReachedColumn {
            segment,
            column,
            end,
        } in reached
        {
            let list = match column.extras.get() {
                Some(list) => list,
                None => {
                    let Some(terms) = segment.terms.term_doc_freqs(path) else {
                        Stage::Aggregation.check()?; // Cancelled, or unreadable table.
                        return Ok(None);
                    };
                    let documents = end - segment.doc_base;
                    let built = segment.build_extras(column, path, documents, &terms)?;
                    column.extras.get_or_init(|| built)
                }
            };
            let Some(list) = list else {
                return Ok(None);
            };
            columns.push(ListedColumn {
                segment,
                column,
                list,
                end,
            });
        }
        Ok(Some(SubfieldLists {
            path: path.to_owned(),
            columns,
        }))
    }
}

impl SubfieldLists<'_> {
    /// Each value of the selection once, with its number of documents. `ids`
    /// are ascending and unique. `contains` and `count_in` refer to that
    /// same selection.
    pub fn count(
        &self,
        ids: impl Iterator<Item = u32>,
        contains: impl Fn(u32) -> bool,
        count_in: impl Fn(u32, u32) -> u64,
    ) -> Result<Vec<(String, u64)>, SubfieldExtrasError> {
        let mut found: Vec<(String, u64)> = Vec::new();
        let mut ids = ids.enumerate().peekable();
        for listed in &self.columns {
            let doc_base = listed.segment.doc_base;
            let matched = count_in(doc_base, listed.end) as usize;
            if matched == 0 {
                continue;
            }
            let dict_len = listed.column.column_lengths().0 as usize;
            let mut counts = vec![0_u64; dict_len + listed.list.terms.len()];
            let store = listed.segment.subfield_segment.as_deref();
            let mut column =
                SelectiveSubfieldColumn::new(listed.column, store, &self.path, matched);
            while let Some((at, id)) = ids.next_if(|&(_, id)| id < listed.end) {
                Stage::Aggregation.at(at)?;
                // An id below this segment belongs to one without values.
                let Some(local) = id.checked_sub(doc_base) else {
                    continue;
                };
                if let Some(code) = column.code_at(local)? {
                    counts[code as usize] += 1;
                }
            }
            for (at, &(local, value)) in listed.list.pairs.iter().enumerate() {
                Stage::Aggregation.at(at)?;
                if contains(doc_base + local) {
                    counts[value as usize] += 1;
                }
            }
            for (value, &count) in counts.iter().enumerate() {
                Stage::Aggregation.at(value)?;
                if count > 0 {
                    let text = match value.checked_sub(dict_len) {
                        Some(at) => &*listed.list.terms[at],
                        None => column.value_for_code(value as u32)?,
                    };
                    found.push((text.to_owned(), count));
                }
            }
        }
        if self.columns.len() > 1 {
            found.sort_unstable();
            found.dedup_by(|next, kept| {
                let same = next.0 == kept.0;
                if same {
                    kept.1 += next.1;
                }
                same
            });
        }
        Ok(found)
    }
}
