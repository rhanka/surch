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
