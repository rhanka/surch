//! Segment merges in three steps, so that the long one holds no lock:
//!
//! 1. **plan** ([`DocumentIndex::plan_merge`]), under a read lock: pick a run
//!    of sealed segments and pin what the build reads, all of it immutable;
//! 2. **build** ([`MergePlan::build`]), no lock: write the merged segment. It
//!    gives up soon after its cancel flag is set;
//! 3. **install** ([`DocumentIndex::install_merge`]), under the write lock:
//!    swap the run for the merged segment. A document that died since the plan
//!    is cleared in the merged segment first, which nobody else has seen yet.
//!
//! Deaths are compared on *effective* liveness (segment bits and not in the
//! tombstone overlay), so a commit that folds the overlay into the segments
//! during the build changes nothing. A document carried dead keeps its
//! postings, and its share of the statistics, until its next merge.
//!
//! The run is found again by its document ranges, not by the identity of its
//! segments, which a fold may have copied. [`DocumentIndex::clear`] starts
//! another layout: a merge planned before it is refused.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::integrity_budget::IntegrityShare;
use super::{
    merge_field_stats, merge_live_docs, merge_subfield_values, merge_term_dictionaries_filtered,
    tracing_log_segment_merge, DocumentIndex, LiveDocsBitset, MergeError, MergeResult, MergeRetry,
    Segment, TermDictionary,
};

/// Identity of a segment layout: document ranges only change by merges while
/// it stays the same. Unique in the process.
pub(super) fn next_layout_epoch() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Which merges to look for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeScope {
    /// Only the collapse of the trailing small segments, which takes
    /// milliseconds.
    Small,
    /// Every merge the policy asks for.
    All,
}

/// A run of adjacent sealed segments to merge, and what the build reads.
#[derive(Debug)]
pub struct MergePlan {
    run: Vec<Arc<Segment>>,
    doc_base: u32,
    doc_end: u32,
    pending: Arc<LiveDocsBitset>,
    integrity: IntegrityShare,
    disk_enabled: bool,
    layout_epoch: u64,
}

/// A merged segment nobody else has seen yet.
#[derive(Debug)]
pub struct MergedRun {
    segment: Segment,
    purged: bool,
}

/// What an installed merge replaced. Dropping it may delete files: do so
/// without holding a lock.
#[derive(Debug)]
pub struct ReplacedRun {
    /// Dead documents left the postings, so scores may have changed.
    pub purged: bool,
    _segments: Vec<Arc<Segment>>,
    _plan: Vec<Arc<Segment>>,
}

impl MergePlan {
    /// Document ids the run covers, dead ones included.
    pub fn docs(&self) -> u64 {
        u64::from(self.doc_end - self.doc_base)
    }

    pub(super) fn range(&self) -> (u32, u32) {
        (self.doc_base, self.doc_end)
    }

    /// The document ids themselves.
    pub fn doc_range(&self) -> std::ops::Range<u32> {
        self.doc_base..self.doc_end
    }

    /// One past the last document id of the run.
    pub fn doc_end(&self) -> u32 {
        self.doc_end
    }

    /// Write the merged segment. Reads only what the plan pinned.
    pub fn build(&self, cancel: &AtomicBool) -> MergeResult<MergedRun> {
        let started = Instant::now();
        let run = &self.run[..];
        let (doc_base, doc_end) = (self.doc_base, self.doc_end);
        let cancelled = || match cancel.load(Ordering::Relaxed) {
            true => Err(MergeError::Cancelled),
            false => Ok(()),
        };
        let purged = run.iter().any(|segment| segment.unpurged_dead > 0)
            || self.pending.any_in_range(doc_base, doc_end);
        let live_docs = merge_live_docs(run, doc_base, &self.pending)?;
        let dictionaries: Vec<&TermDictionary> = run.iter().map(|segment| &segment.terms).collect();
        let is_live = |doc_id: u32| {
            doc_id >= doc_base && doc_id < doc_end && live_docs.contains(doc_id - doc_base)
        };
        let (terms, term_stats) = merge_term_dictionaries_filtered(
            &dictionaries,
            self.disk_enabled,
            self.integrity.max_bytes(),
            purged.then_some((
                doc_base,
                doc_end - doc_base,
                &is_live as &dyn Fn(u32) -> bool,
            )),
            cancel,
        )?;
        cancelled()?;
        let field_stats =
            merge_field_stats(run, doc_base, &live_docs, purged.then_some(&term_stats))?;
        cancelled()?;
        let (subfield_values, subfield_segment) =
            merge_subfield_values(run, self.disk_enabled, cancel)?;
        tracing_log_segment_merge(run.len(), doc_end - doc_base, started.elapsed());
        Ok(MergedRun {
            segment: Segment {
                terms,
                field_stats,
                subfield_values,
                live_docs,
                unpurged_dead: 0,
                doc_base,
                doc_count: doc_end - doc_base,
                subfield_segment,
            },
            purged,
        })
    }
}

impl MergedRun {
    pub(super) fn into_segment(self) -> Arc<Segment> {
        Arc::new(self.segment)
    }

    /// Clear the documents of the run that died since the plan.
    fn carry_deaths(&mut self, plan: &MergePlan, run: &[Arc<Segment>], pending: &LiveDocsBitset) {
        let base = plan.doc_base;
        let segment = &mut self.segment;
        for_each_cleared(pending, &plan.pending, base..plan.doc_end, |doc_id| {
            segment.remove_live_document(doc_id - base);
        });
        for (now, before) in run.iter().zip(&plan.run) {
            if !Arc::ptr_eq(now, before) {
                let covered = 0..now.doc_count;
                for_each_cleared(&before.live_docs, &now.live_docs, covered, |local| {
                    segment.remove_live_document(now.doc_base - base + local);
                });
            }
        }
    }
}

/// Visit the bits of `range` set in `left` and not in `right`.
fn for_each_cleared(
    left: &LiveDocsBitset,
    right: &LiveDocsBitset,
    range: std::ops::Range<u32>,
    mut visit: impl FnMut(u32),
) {
    if range.is_empty() {
        return;
    }
    let words = range.start / 64..=(range.end - 1) / 64;
    for word in words {
        let of = |bits: &LiveDocsBitset| bits.bits.get(word as usize).copied().unwrap_or(0);
        let mut found = of(left) & !of(right);
        while found != 0 {
            let bit = word * 64 + found.trailing_zeros();
            found &= found - 1;
            if range.contains(&bit) {
                visit(bit);
            }
        }
    }
}

impl DocumentIndex {
    /// Pin the sealed segments `start..end`.
    pub(super) fn plan_run(&self, start: usize, end: usize) -> MergeResult<MergePlan> {
        let run = &self.segments[start..end];
        let doc_base = run[0].doc_base;
        let mut doc_end = doc_base;
        for segment in run {
            if segment.doc_base != doc_end {
                return Err(MergeError::InvalidRun);
            }
            doc_end = doc_end
                .checked_add(segment.doc_count)
                .ok_or(MergeError::InvalidRun)?;
        }
        Ok(MergePlan {
            run: run.to_vec(),
            doc_base,
            doc_end,
            pending: Arc::clone(&self.pending_tombstones),
            integrity: self.reserve_integrity(start..end, Segment::merged_integrity_bound(run)),
            disk_enabled: self.resolved_postings_disk_enabled(),
            layout_epoch: self.layout_epoch,
        })
    }

    /// The next merge the policy asks for, if any. The error of the last
    /// failed merge while its retry is not due.
    pub fn plan_merge(&self, scope: MergeScope) -> MergeResult<Option<MergePlan>> {
        self.merge_run_due(scope)?
            .map(|(start, end)| self.plan_run(start, end))
            .transpose()
    }

    /// Whether [`Self::plan_merge`] has one to plan. Reserves nothing.
    pub fn merge_due(&self, scope: MergeScope) -> MergeResult<bool> {
        Ok(self.merge_run_due(scope)?.is_some())
    }

    fn merge_run_due(&self, scope: MergeScope) -> MergeResult<Option<(usize, usize)>> {
        if let Some(retry) = &self.merge_retry {
            if retry.deferred() || self.merge_fanin_due() < 2 {
                return Err(retry.error.clone());
            }
        }
        // As in the serial cascade, the small collapse waits for the merge
        // that failed.
        let small = match self.merge_retry {
            None => self.small_run_due(),
            Some(_) => None,
        };
        Ok(match scope {
            MergeScope::Small => small,
            MergeScope::All => small.or_else(|| self.tiered_run_due()),
        })
    }

    /// The next collapse of small segments among those at or past document
    /// `from`: what can be merged behind a long merge that ends there.
    pub fn plan_small_merge_from(&self, from: u32) -> MergeResult<Option<MergePlan>> {
        if self.merge_retry.is_some() {
            return Ok(None);
        }
        let start = self
            .segments
            .partition_point(|segment| segment.doc_base < from)
            .max(self.first_mergeable());
        self.small_run_due_from(start)
            .map(|(start, end)| self.plan_run(start, end))
            .transpose()
    }

    fn segment_needs_expunge(&self, segment: &Segment) -> bool {
        let end = segment.doc_base + segment.doc_count;
        segment.unpurged_dead > 0 || self.pending_tombstones.any_in_range(segment.doc_base, end)
    }

    /// An unstamped historical base can remain readable beside sealed
    /// segments, but cannot participate in a full merge.
    pub fn has_unmergeable_base(&self) -> bool {
        self.first_mergeable() != 0
    }

    /// Seal the data of an old index whose only segment was still active.
    pub fn seal_legacy_active_segment(&mut self) {
        if self.segments.len() == 1
            && self.active_segment().doc_count == 0
            && self.next_doc_id_hint > self.active_segment().doc_base
        {
            self.seal_trailing_segment_doc_count();
            self.push_empty_active_segment(self.next_doc_id_hint);
        }
    }

    /// Plan a full merge of the sealed range, including a single segment
    /// if its postings still contain deaths.
    pub fn plan_forcemerge(&self) -> MergeResult<Option<MergePlan>> {
        let first = self.first_mergeable();
        let sealed = self.segments.len().saturating_sub(1);
        let count = sealed.saturating_sub(first);
        if count == 0 || (count == 1 && !self.segment_needs_expunge(&self.segments[first])) {
            return Ok(None);
        }
        self.plan_run(first, sealed).map(Some)
    }

    /// The first mergeable segment at or past document `from` with a death
    /// still counted in its postings.
    pub fn plan_expunge(&self, from: u32) -> MergeResult<Option<MergePlan>> {
        let sealed = self.segments.len().saturating_sub(1);
        (self.first_mergeable()..sealed)
            .find(|&at| {
                let segment = &self.segments[at];
                segment.doc_base >= from && self.segment_needs_expunge(segment)
            })
            .map(|at| self.plan_run(at, at + 1))
            .transpose()
    }

    /// Replace the run of `plan` by `merged`. `None`, and the index is left
    /// alone, when its layout is no longer the one the plan saw.
    pub fn install_merge(
        &mut self,
        mut plan: MergePlan,
        mut merged: MergedRun,
    ) -> Option<ReplacedRun> {
        if self.layout_epoch != plan.layout_epoch {
            return None;
        }
        let start = self
            .segments
            .iter()
            .position(|segment| segment.doc_base == plan.doc_base)?;
        let end = start + plan.run.len();
        let same_ranges = self.segments.get(start..end).is_some_and(|run| {
            run.iter().zip(&plan.run).all(|(now, before)| {
                (now.doc_base, now.doc_count) == (before.doc_base, before.doc_count)
            })
        });
        // The last segment is the active one, never merged.
        if !same_ranges || end >= self.segments.len() {
            return None;
        }
        merged.carry_deaths(&plan, &self.segments[start..end], &self.pending_tombstones);
        let segments: Vec<_> = self
            .segments
            .splice(start..end, std::iter::once(Arc::new(merged.segment)))
            .collect();
        // Released first, so that clearing the overlay copies it only when a
        // scroll reads it.
        plan.pending = Arc::default();
        self.clear_merged_tombstones(&[(plan.doc_base, plan.doc_end)]);
        if merged.purged {
            self.tombstone_epoch = self.tombstone_epoch.wrapping_add(1);
        }
        Some(ReplacedRun {
            purged: merged.purged,
            _segments: segments,
            _plan: plan.run,
        })
    }

    /// The tombstones of merged ranges are now in the segment bits.
    pub(super) fn clear_merged_tombstones(&mut self, ranges: &[(u32, u32)]) {
        let holds = |&(lo, hi): &(u32, u32)| self.pending_tombstones.any_in_range(lo, hi);
        if ranges.iter().any(holds) {
            let pending = Arc::make_mut(&mut self.pending_tombstones);
            for &(lo, hi) in ranges {
                pending.clear_range(lo, hi);
            }
            self.tombstone_epoch = self.tombstone_epoch.wrapping_add(1);
        }
        self.recompute_has_tombstones();
    }

    /// Whether `plan` still describes this index.
    pub fn same_layout(&self, plan: &MergePlan) -> bool {
        self.layout_epoch == plan.layout_epoch
    }

    /// Keep the inputs of a failed merge and refuse to commit until a retry
    /// succeeds. Each failure doubles the delay, up to a minute.
    pub fn defer_merge(&mut self, error: &MergeError) {
        let delay = self
            .merge_retry
            .as_ref()
            .map_or(Duration::from_secs(1), |last| {
                (last.delay * 2).min(Duration::from_secs(60))
            });
        self.merge_retry = Some(MergeRetry {
            error: error.clone(),
            retry_at: Instant::now() + delay,
            delay,
        });
        let reason = error.reason();
        metrics::counter!("surch_merge_aborted_total", "reason" => reason).increment(1);
        tracing::error!(%error, reason, retry_in_secs = delay.as_secs(),
            "segment merge aborted, retaining sealed inputs");
    }

    /// Every merge the policy asks for is done: a commit may go on.
    pub fn merges_settled(&mut self) {
        self.merge_retry = None;
    }

    /// Make the next attempt of a failed merge due now.
    #[doc(hidden)]
    pub fn retry_merge_now(&mut self) {
        if let Some(retry) = &mut self.merge_retry {
            retry.retry_at = Instant::now();
        }
    }

    /// Documents and dead documents of each sealed segment.
    #[doc(hidden)]
    pub fn sealed_segment_sizes(&self) -> Vec<(u32, u32)> {
        let sealed = self.segments.len().saturating_sub(1);
        self.segments[..sealed]
            .iter()
            .map(|segment| {
                let live = segment.live_docs.count() as u32;
                (segment.doc_count, segment.doc_count.saturating_sub(live))
            })
            .collect()
    }

    /// Whether so many unmerged segments wait that writers should let the
    /// merges catch up.
    pub fn merges_lag(&self) -> bool {
        let fanin = self.resolved_merge_fanin();
        if fanin < 2 || self.merge_retry.is_some() {
            return false;
        }
        let sealed = &self.segments[..self.segments.len().saturating_sub(1)];
        let Some(newest) = sealed.last() else {
            return false;
        };
        // Segments of the newest one's tier, from the end.
        let tier = u64::from(newest.doc_count)
            .max(self.resolved_merge_floor_docs())
            .saturating_mul(10);
        let waiting = sealed
            .iter()
            .rev()
            .take_while(|segment| u64::from(segment.doc_count) < tier)
            .count();
        waiting >= 4 * fanin
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpurged_dead_counts_only_new_deaths_when_installing_a_merge() {
        let mapping = crate::mapping::IndexMapping::from_properties_value(&serde_json::json!({
            "name": {"type": "keyword"}
        }))
        .unwrap();
        let mut index = DocumentIndex::new();
        for id in 0..4 {
            index
                .add_document_with_mapping(
                    id,
                    vec![("name".to_owned(), "alpha".to_owned())],
                    &mapping,
                )
                .unwrap();
        }
        index.materialize_terms_and_finalize_postings().unwrap();
        index.seal_legacy_active_segment();
        assert!(index.plan_forcemerge().unwrap().is_none());
        index.tombstone_docs(&[0]);
        let plan = index.plan_forcemerge().unwrap().unwrap();
        let cancel = AtomicBool::new(false);
        let built = plan.build(&cancel).unwrap();
        index.tombstone_docs(&[1]);
        index.fold_pending_tombstones();
        index.tombstone_docs(&[2]);
        assert_eq!(index.deleted_docs(), 3);
        index.install_merge(plan, built).unwrap();
        assert_eq!(index.deleted_docs(), 2);
        assert!(index.has_unpurged_dead());
        assert_eq!(index.term_doc_ids("name", "alpha"), vec![3]);

        let plan = index.plan_expunge(0).unwrap().unwrap();
        let built = plan.build(&cancel).unwrap();
        index.install_merge(plan, built).unwrap();
        assert!(index.has_tombstones());
        assert!(!index.has_unpurged_dead());
        assert_eq!(index.deleted_docs(), 0);
        assert_eq!(index.term_doc_ids("name", "alpha"), vec![3]);
        assert!(index.plan_expunge(0).unwrap().is_none());
    }
}
