//! The resident integrity proofs of an index, shared between the builds that
//! run at the same time.
//!
//! The digests that prove the postings read from disk stay in memory, up to a
//! limit per index. A build knows how much of it is left when it is planned,
//! and other builds of the index may be planned before it is installed: a
//! seal beside a long merge, two merges of disjoint runs. Each of them
//! reserves what it may add, so that whatever is installed, in any order, the
//! limit holds. A build is given no more than it can use: what it leaves is
//! there for the others.

use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

use super::{DocumentIndex, Segment};
use crate::postings::p2_integrity_bound;

/// Bytes reserved by the builds in progress, on top of what the segments they
/// replace hold.
#[derive(Debug, Default)]
pub(super) struct IntegrityLedger(Mutex<u64>);

impl IntegrityLedger {
    /// A number, valid whatever its last holder was doing.
    fn lock(&self) -> std::sync::MutexGuard<'_, u64> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn reserved(&self) -> u64 {
        *self.lock()
    }
}

/// What one build may spend. To drop once its segment is installed, under the
/// same lock, or when it is given up.
#[derive(Debug)]
pub struct IntegrityShare {
    ledger: Arc<IntegrityLedger>,
    added: u64,
    max_bytes: u64,
}

impl IntegrityShare {
    /// The limit to build under.
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }
}

impl Drop for IntegrityShare {
    fn drop(&mut self) {
        *self.ledger.lock() -= self.added;
    }
}

impl DocumentIndex {
    /// Reserve what a build that replaces the segments `replaced` may spend,
    /// `needed` at most.
    pub(super) fn reserve_integrity(&self, replaced: Range<usize>, needed: u64) -> IntegrityShare {
        let bytes = |segments: &[Arc<Segment>]| {
            let bytes = segments.iter().map(|segment| segment.integrity_bytes());
            bytes.fold(0, u64::saturating_add)
        };
        let segments = &self.segments[..];
        let own = bytes(&segments[replaced.clone()]);
        let others =
            bytes(&segments[..replaced.start]).saturating_add(bytes(&segments[replaced.end..]));
        let available = self.p2_integrity_max_bytes().saturating_sub(others);
        let mut reserved = self.integrity_ledger.lock();
        let free = available.saturating_sub(own).saturating_sub(*reserved);
        let added = needed.saturating_sub(own).min(free);
        *reserved += added;
        drop(reserved);
        IntegrityShare {
            ledger: Arc::clone(&self.integrity_ledger),
            added,
            max_bytes: own.saturating_add(added).min(available),
        }
    }
}

impl Segment {
    fn integrity_bytes(&self) -> u64 {
        self.terms.p2_integrity_metrics().integrity_bytes
    }

    /// Upper bound of the proofs of a segment that merges `run`.
    pub(super) fn merged_integrity_bound(run: &[Arc<Segment>]) -> u64 {
        let (mut fields, mut terms, mut blocks) = (0, 0, 0);
        for segment in run {
            let layout = segment.terms.p2_integrity_metrics();
            if layout.fields == 0 && segment.doc_count > 0 {
                // Its postings were kept in memory, and nobody measured them.
                return u64::MAX;
            }
            fields += layout.fields;
            terms += layout.term_occurrences;
            blocks += layout.blocks;
        }
        // Terms too rare for a block of their own may get one together.
        p2_integrity_bound(fields, terms, blocks.saturating_add(terms))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;
    use crate::document_index::generation::SlotBuilder;
    use crate::mapping::IndexMapping;
    use crate::postings::{
        publish_integrity_at_size_for_test, TermDictionary, P2_INTEGRITY_MAX_BYTES,
    };

    #[test]
    fn integrity_cap_covers_the_production_index() {
        let index = DocumentIndex::new();
        let run = [Arc::new(Segment {
            doc_count: 1,
            terms: TermDictionary::with_integrity_layout_for_test(5_120, 160_000_000, 170_000_000),
            ..Segment::default()
        })];
        let steady = p2_integrity_bound(5_120, 160_000_000, 170_000_000);
        let merge = Segment::merged_integrity_bound(&run);
        assert_eq!(merge, p2_integrity_bound(5_120, 160_000_000, 330_000_000));
        let seal = p2_integrity_bound(55, 4_000_000, 8_000_000);
        let concurrent = merge + 8 * seal;
        eprintln!(
            "P2 bytes: steady={steady}, merge={merge}, merge+8 seals={concurrent}, cap={P2_INTEGRITY_MAX_BYTES}"
        );
        assert!(steady < merge && merge < concurrent);

        let merge_share = index.reserve_integrity(0..0, merge);
        let seal_shares = std::array::from_fn::<_, 8, _>(|_| index.reserve_integrity(0..0, seal));
        let published_merge = publish_integrity_at_size_for_test(merge_share.max_bytes(), merge);
        let published_seals = seal_shares
            .iter()
            .filter(|share| publish_integrity_at_size_for_test(share.max_bytes(), seal).is_some())
            .count();
        assert!(
            concurrent < P2_INTEGRITY_MAX_BYTES
                && index.integrity_ledger.reserved() == concurrent
                && published_merge == Some(merge)
                && published_seals == seal_shares.len(),
            "P2 publication: merge={published_merge:?}, seals={published_seals}/8, reserved={} bytes",
            index.integrity_ledger.reserved()
        );
    }

    /// Four sealed segments of many terms, built with a limit of `cap`.
    fn four_segments(cap: u64) -> DocumentIndex {
        let mapping = IndexMapping::default();
        let mut index = DocumentIndex::new();
        index.set_postings_disk_enabled(true);
        index.set_flush_budget_bytes_override(Some(1));
        index.set_merge_fanin_override(0);
        index.set_p2_integrity_max_bytes_for_test(cap);
        for segment in 0..4u32 {
            let documents = (0..50).map(|doc| {
                let terms: Vec<String> = (0..100)
                    .map(|term| format!("w{}", segment * 5_000 + doc * 100 + term))
                    .collect();
                (segment * 50 + doc, [("body", terms.join(" "))])
            });
            index
                .add_documents_with_mapping_deferred(documents, &mapping)
                .expect("documents");
            index.maybe_flush_by_budget().expect("a flush");
        }
        index
    }

    fn held(index: &DocumentIndex) -> u64 {
        index.postings_p2_integrity_metrics().integrity_bytes
    }

    /// Two merges of disjoint runs, planned before either is installed, share
    /// what is left with a seal planned beside them.
    #[test]
    fn concurrent_builds_stay_within_the_limit() {
        let whole = held(&four_segments(u64::MAX));
        assert!(whole > 0);
        // Segments with all their proofs, with some, and with none.
        for built in [u64::MAX, whole / 2, 0] {
            for cap in [0, whole / 8, whole / 3, whole / 2, whole, 4 * whole] {
                let mut index = four_segments(built.min(cap));
                index.set_p2_integrity_max_bytes_for_test(cap);
                let context = format!("built under {built}, limit {cap}");
                let first = index.plan_run(0, 2).expect("a plan");
                let second = index.plan_run(2, 4).expect("a plan");
                let (_, seal) = index.reserve_seal(&[SlotBuilder::new()]);
                assert!(seal.max_bytes() <= cap, "{context}");
                let reserved = index.integrity_ledger.reserved();
                assert!(held(&index) + reserved <= cap, "{context}");
                let go = AtomicBool::new(false);
                let merged = [&second, &first].map(|plan| plan.build(&go).expect("a merge"));
                for (plan, merged) in [second, first].into_iter().zip(merged) {
                    assert!(index.install_merge(plan, merged).is_some(), "{context}");
                    assert!(held(&index) <= cap, "{context}: {}", held(&index));
                }
                drop(seal);
                assert_eq!(index.integrity_ledger.reserved(), 0, "{context}");
            }
        }
    }

    /// A plan given up leaves its share to the next one.
    #[test]
    fn a_plan_given_up_reserves_nothing() {
        let whole = held(&four_segments(u64::MAX));
        let mut index = four_segments(0);
        index.set_p2_integrity_max_bytes_for_test(whole);
        let shares: Vec<u64> = (0..3)
            .map(|_| {
                let _given_up = index.plan_run(0, 4).expect("a plan");
                index.integrity_ledger.reserved()
            })
            .collect();
        assert!(shares[0] > 0);
        assert_eq!(shares, [shares[0]; 3]);
        assert_eq!(index.integrity_ledger.reserved(), 0);
    }
}
