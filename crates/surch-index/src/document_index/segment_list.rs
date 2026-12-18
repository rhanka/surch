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
//!
//! On by default since the 28.9 M replay (unions of 1.2-5.0 MB per name
//! field, ~2 s each to build once after open, bulk-link 26 -> 45-50
//! rows/s); `SURCH_FUZZY_UNION=0` turns it off (or the per-index test
//! override). Concurrency: reads hold
//! `&DocumentIndex` under the API store's read guard; the first reader of
//! a field builds the union under that field's cell lock, concurrent
//! readers of the same field wait for it, later readers reuse it. Fields
//! no segment holds get no cell.
//!
//! Memory: a build reserves process budget progressively while it writes
//! (twice the bytes written, the bound of the doubling output buffer), so
//! concurrent builds of different fields or indices stay within
//! `SURCH_FUZZY_UNION_MAX_TOTAL_BYTES`; the kept union holds a reservation
//! of its final buffer capacity until its last handle drops. The fst
//! builder's own temporary structures are not counted. A union over
//! `SURCH_FUZZY_UNION_MAX_FIELD_BYTES` is refused for good (until the next
//! mutation); a build refused by the process budget is retried once the
//! budget changed. A returned handle is an immutable snapshot of the
//! segments at build time.

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::Segment;

/// Largest merged dictionary kept for one field (bytes of FST).
const DEFAULT_MAX_FIELD_BYTES: usize = 32 << 20;
/// Largest total reserved by merged dictionaries (kept and being built).
const DEFAULT_MAX_TOTAL_BYTES: usize = 96 << 20;
/// Reservation growth step while building.
const RESERVATION_STEP: usize = 1 << 20;

/// Bytes currently reserved by merged dictionaries (process-wide).
static RESERVED_BYTES: AtomicUsize = AtomicUsize::new(0);

fn env_bytes(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

/// Byte budgets of the merged dictionaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UnionBudget {
    pub(crate) max_field: usize,
    pub(crate) max_total: usize,
}

impl UnionBudget {
    fn from_env() -> Self {
        Self {
            max_field: env_bytes("SURCH_FUZZY_UNION_MAX_FIELD_BYTES", DEFAULT_MAX_FIELD_BYTES),
            max_total: env_bytes("SURCH_FUZZY_UNION_MAX_TOTAL_BYTES", DEFAULT_MAX_TOTAL_BYTES),
        }
    }
}

/// A share of [`RESERVED_BYTES`], released on drop.
#[derive(Debug, Default)]
struct Reservation(usize);

impl Reservation {
    /// Grows this share to `bytes`; `false` (unchanged) when the process
    /// total would exceed `max_total`.
    fn grow_to(&mut self, bytes: usize, max_total: usize) -> bool {
        if bytes <= self.0 {
            return true;
        }
        let extra = bytes - self.0;
        // Explicit CAS loop: `fetch_update` is deprecated from Rust 1.100
        // (renamed `try_update`, absent from the 1.91 image toolchain).
        let mut reserved = RESERVED_BYTES.load(Ordering::Acquire);
        let granted = loop {
            let Some(total) = reserved
                .checked_add(extra)
                .filter(|&total| total <= max_total)
            else {
                break false;
            };
            match RESERVED_BYTES.compare_exchange_weak(
                reserved,
                total,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break true,
                Err(current) => reserved = current,
            }
        };
        if granted {
            self.0 = bytes;
        }
        granted
    }

    fn shrink_to(&mut self, bytes: usize) {
        if bytes < self.0 {
            RESERVED_BYTES.fetch_sub(self.0 - bytes, Ordering::AcqRel);
            self.0 = bytes;
        }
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
    /// Held for its `Drop` (releases the budget with the union).
    #[cfg_attr(not(test), allow(dead_code))]
    reservation: Reservation,
}

impl MergedFieldTerms {
    pub(crate) fn fst(&self) -> &fst::raw::Fst<Vec<u8>> {
        self.set.as_fst()
    }

    /// Bytes this union holds reserved (its buffer capacity).
    #[cfg(test)]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.reservation.0
    }
}

#[derive(Debug, Default)]
enum UnionState {
    #[default]
    Unbuilt,
    Ready(Arc<MergedFieldTerms>),
    /// Over the per-field budget: segment walks until the next mutation.
    TooLarge,
    /// Refused by the process budget while `reserved` bytes were held
    /// process-wide under `max_total`: retried once either changed.
    NoBudget {
        reserved: usize,
        max_total: usize,
    },
}

enum BuildOutcome {
    Cancelled,
    Built(MergedFieldTerms),
    TooLarge,
    NoBudget,
}

type UnionCell = Mutex<UnionState>;

#[derive(Debug, Default)]
struct FuzzyUnionCache {
    fields: Mutex<HashMap<String, Arc<UnionCell>>>,
    /// Unions built since creation (tests: one build per field).
    builds: AtomicUsize,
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
    /// Per-index activation / budget override (tests), else the env.
    union_override: Option<(bool, UnionBudget)>,
}

impl Clone for SegmentList {
    fn clone(&self) -> Self {
        Self {
            segments: self.segments.clone(),
            fuzzy_unions: FuzzyUnionCache::default(),
            union_override: self.union_override,
        }
    }
}

impl From<Vec<Arc<Segment>>> for SegmentList {
    fn from(segments: Vec<Arc<Segment>>) -> Self {
        Self {
            segments,
            fuzzy_unions: FuzzyUnionCache::default(),
            union_override: None,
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
    /// Overrides the env activation and budgets for this index (tests);
    /// clears the cache.
    pub(super) fn set_union_override(&mut self, value: Option<(bool, UnionBudget)>) {
        self.fuzzy_unions.clear();
        self.union_override = value;
    }

    /// Whether `field` has a cache cell (tests: none for absent fields).
    #[cfg(test)]
    pub(super) fn has_union_cell(&self, field: &str) -> bool {
        self.fuzzy_unions
            .fields
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(field)
    }

    /// Unions built by this index since its cache was created.
    #[cfg(test)]
    pub(super) fn union_builds(&self) -> usize {
        self.fuzzy_unions.builds.load(Ordering::Acquire)
    }

    /// The merged term dictionary of `field` over every segment, built on
    /// first use. `None` when the union is off, fewer than two segments hold
    /// the field,
    /// or a budget refused it: the caller then walks the segments one by
    /// one (same hits).
    pub(crate) fn fuzzy_union(&self, field: &str) -> Option<Arc<MergedFieldTerms>> {
        let (enabled, budget) = self.union_override.unwrap_or_else(|| {
            let enabled =
                std::env::var("SURCH_FUZZY_UNION").map_or(true, |value| value.trim() != "0");
            (enabled, UnionBudget::from_env())
        });
        // No union (and no cache cell) unless at least two segments hold
        // the field: with one, its own dictionary is already the union.
        if !enabled
            || self
                .segments
                .iter()
                .filter(|segment| segment.terms.field_fst(field).is_some())
                .take(2)
                .count()
                < 2
        {
            return None;
        }
        let cell = self.fuzzy_unions.cell(field);
        let mut state = cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*state {
            UnionState::Ready(union) => return Some(Arc::clone(union)),
            UnionState::TooLarge => return None,
            UnionState::NoBudget {
                reserved,
                max_total,
            } if RESERVED_BYTES.load(Ordering::Acquire) >= *reserved
                && budget.max_total <= *max_total =>
            {
                return None;
            }
            UnionState::NoBudget { .. } | UnionState::Unbuilt => {}
        }
        match self.build_union(field, budget) {
            BuildOutcome::Cancelled => None,
            BuildOutcome::Built(union) => {
                let union = Arc::new(union);
                *state = UnionState::Ready(Arc::clone(&union));
                Some(union)
            }
            BuildOutcome::TooLarge => {
                *state = UnionState::TooLarge;
                None
            }
            BuildOutcome::NoBudget => {
                *state = UnionState::NoBudget {
                    reserved: RESERVED_BYTES.load(Ordering::Acquire),
                    max_total: budget.max_total,
                };
                None
            }
        }
    }

    fn build_union(&self, field: &str, budget: UnionBudget) -> BuildOutcome {
        self.fuzzy_unions.builds.fetch_add(1, Ordering::AcqRel);
        let fsts: Vec<&fst::raw::Fst<Vec<u8>>> = self
            .segments
            .iter()
            .filter_map(|segment| segment.terms.field_fst(field))
            .collect();
        let mut union = fst::raw::OpBuilder::new();
        for fst in &fsts {
            union.push(fst.stream());
        }
        let mut union = union.union();
        let mut reservation = Reservation::default();
        let mut builder = fst::SetBuilder::memory();
        let mut keys = 0;
        while let Some((key, _)) = fst::Streamer::next(&mut union) {
            if surch_types::execution::Stage::Expansion.at(keys).is_err() {
                return BuildOutcome::Cancelled;
            }
            keys += 1;
            if builder.insert(key).is_err() {
                return BuildOutcome::TooLarge;
            }
            let written = builder.bytes_written() as usize;
            if written > budget.max_field {
                return BuildOutcome::TooLarge;
            }
            // The output Vec doubles: its capacity stays under 2x written.
            let bound = written.saturating_mul(2);
            if bound > reservation.0
                && !reservation.grow_to(bound.saturating_add(RESERVATION_STEP), budget.max_total)
            {
                return BuildOutcome::NoBudget;
            }
        }
        let Ok(mut bytes) = builder.into_inner() else {
            return BuildOutcome::TooLarge;
        };
        if bytes.len() > budget.max_field {
            return BuildOutcome::TooLarge;
        }
        bytes.shrink_to_fit();
        if !reservation.grow_to(bytes.capacity(), budget.max_total) {
            return BuildOutcome::NoBudget;
        }
        reservation.shrink_to(bytes.capacity());
        let Ok(set) = fst::Set::new(bytes) else {
            return BuildOutcome::TooLarge;
        };
        tracing::info!(
            field,
            bytes = set.as_fst().size(),
            terms = set.len(),
            segments = fsts.len(),
            "fuzzy union dictionary built"
        );
        BuildOutcome::Built(MergedFieldTerms { set, reservation })
    }
}
