//! Fuzzy union lot: the segment list of a [`super::DocumentIndex`] together
//! with a per-field cache of the merged term dictionary used by the fuzzy
//! expansion walk (one walk of the sorted union of every segment's keys
//! instead of one walk per segment; postings are still read per segment).
//!
//! Invalidation is structural: the only way to reach the segments mutably
//! is [`DerefMut`] (or `&mut` iteration), and both clear the cache first.
//! No mutable access to the segments can therefore coexist with a merged
//! dictionary built from an earlier state of them; every write path of
//! `DocumentIndex` (flush `push`, `merge_segments_run`, `materialize_terms`
//! through `Arc::make_mut`, reset by assignment) goes through it. A clone
//! starts with an empty cache.
//!
//! Concurrency: reads hold `&DocumentIndex` under the API store's read
//! guard; the first reader of a field builds the union inside a
//! [`OnceLock`], concurrent readers of the same field wait for it, later
//! readers reuse it. A build refused by the memory budget is cached as
//! unavailable (the caller then walks the segments) until the next
//! mutation.

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::Segment;

/// Largest merged dictionary kept for one field (bytes of FST).
const DEFAULT_MAX_FIELD_BYTES: usize = 32 << 20;
/// Largest total of merged dictionaries kept by the process.
const DEFAULT_MAX_TOTAL_BYTES: usize = 64 << 20;

/// Bytes of merged dictionaries currently reserved by the process.
static RESERVED_BYTES: AtomicUsize = AtomicUsize::new(0);

fn env_bytes(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

/// `SURCH_FUZZY_UNION=0` turns the merged dictionary off (segment walks).
fn union_enabled() -> bool {
    std::env::var("SURCH_FUZZY_UNION").map_or(true, |value| value.trim() != "0")
}

/// A share of [`RESERVED_BYTES`], released on drop.
#[derive(Debug)]
struct Reservation(usize);

impl Reservation {
    fn try_new(bytes: usize) -> Option<Self> {
        let max_total = env_bytes("SURCH_FUZZY_UNION_MAX_TOTAL_BYTES", DEFAULT_MAX_TOTAL_BYTES);
        RESERVED_BYTES
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |reserved| {
                reserved
                    .checked_add(bytes)
                    .filter(|&total| total <= max_total)
            })
            .ok()
            .map(|_| Self(bytes))
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        RESERVED_BYTES.fetch_sub(self.0, Ordering::AcqRel);
    }
}

/// The merged term dictionary of one field, holding its memory reservation.
#[derive(Debug)]
pub(crate) struct MergedFieldTerms {
    set: fst::Set<Vec<u8>>,
    _reservation: Reservation,
}

impl MergedFieldTerms {
    pub(crate) fn fst(&self) -> &fst::raw::Fst<Vec<u8>> {
        self.set.as_fst()
    }
}

/// `None` once a build was refused (budget) — reset by the next mutation.
type UnionCell = OnceLock<Option<Arc<MergedFieldTerms>>>;

#[derive(Debug, Default)]
struct FuzzyUnionCache {
    fields: Mutex<HashMap<String, Arc<UnionCell>>>,
}

impl FuzzyUnionCache {
    fn clear(&mut self) {
        self.fields
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    fn cell(&self, field: &str) -> Arc<UnionCell> {
        let mut fields = self
            .fields
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(fields.entry(field.to_owned()).or_default())
    }
}

/// The segments of a `DocumentIndex` plus the fuzzy union cache (see the
/// module documentation for the invalidation contract).
#[derive(Debug, Default)]
pub(super) struct SegmentList {
    segments: Vec<Arc<Segment>>,
    fuzzy_unions: FuzzyUnionCache,
}

impl Clone for SegmentList {
    fn clone(&self) -> Self {
        Self {
            segments: self.segments.clone(),
            fuzzy_unions: FuzzyUnionCache::default(),
        }
    }
}

impl From<Vec<Arc<Segment>>> for SegmentList {
    fn from(segments: Vec<Arc<Segment>>) -> Self {
        Self {
            segments,
            fuzzy_unions: FuzzyUnionCache::default(),
        }
    }
}

impl Deref for SegmentList {
    type Target = Vec<Arc<Segment>>;

    fn deref(&self) -> &Self::Target {
        &self.segments
    }
}

impl DerefMut for SegmentList {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.fuzzy_unions.clear();
        &mut self.segments
    }
}

impl<'a> IntoIterator for &'a SegmentList {
    type Item = &'a Arc<Segment>;
    type IntoIter = std::slice::Iter<'a, Arc<Segment>>;

    fn into_iter(self) -> Self::IntoIter {
        self.segments.iter()
    }
}

impl<'a> IntoIterator for &'a mut SegmentList {
    type Item = &'a mut Arc<Segment>;
    type IntoIter = std::slice::IterMut<'a, Arc<Segment>>;

    fn into_iter(self) -> Self::IntoIter {
        self.deref_mut().iter_mut()
    }
}

impl SegmentList {
    /// The merged term dictionary of `field` over every segment, built on
    /// first use. `None` when the union is off, the field is absent from
    /// every segment, or the memory budget refused it: the caller then
    /// walks the segments one by one (same hits).
    pub(crate) fn fuzzy_union(&self, field: &str) -> Option<Arc<MergedFieldTerms>> {
        if !union_enabled() {
            return None;
        }
        self.fuzzy_unions
            .cell(field)
            .get_or_init(|| self.build_union(field).map(Arc::new))
            .clone()
    }

    fn build_union(&self, field: &str) -> Option<MergedFieldTerms> {
        let fsts: Vec<&fst::raw::Fst<Vec<u8>>> = self
            .segments
            .iter()
            .filter_map(|segment| segment.terms.field_fst(field))
            .collect();
        if fsts.is_empty() {
            return None;
        }
        let max_field = env_bytes("SURCH_FUZZY_UNION_MAX_FIELD_BYTES", DEFAULT_MAX_FIELD_BYTES);
        let mut union = fst::raw::OpBuilder::new();
        for fst in &fsts {
            union.push(fst.stream());
        }
        let mut union = union.union();
        let mut builder = fst::SetBuilder::memory();
        while let Some((key, _)) = fst::Streamer::next(&mut union) {
            builder.insert(key).ok()?;
            if builder.bytes_written() as usize > max_field {
                return None;
            }
        }
        let bytes = builder.into_inner().ok()?;
        if bytes.len() > max_field {
            return None;
        }
        let reservation = Reservation::try_new(bytes.len())?;
        let set = fst::Set::new(bytes).ok()?;
        tracing::info!(
            field,
            bytes = set.as_fst().size(),
            terms = set.len(),
            segments = fsts.len(),
            "fuzzy union dictionary built"
        );
        Some(MergedFieldTerms {
            set,
            _reservation: reservation,
        })
    }
}
