//! The `index_prefixes` sets of an index, kept as a stack of immutable layers
//! over disjoint ascending document ranges. A lookup visits every layer, so
//! they are compacted, in the same three steps as segments
//! ([`super::merge_lane`]) and never under a lock:
//!
//! - a small generation is joined to the small layers before it by whoever
//!   publishes it ([`DocumentIndex::plan_prefix_join`]);
//! - runs of layers of similar sizes are merged in the background
//!   ([`DocumentIndex::plan_prefix_merge`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::generation::{merge_prefixes, SealedGeneration};
use super::{DocumentIndex, PrefixMap};

/// Layers up to this many documents are joined by the publish that follows
/// them.
const MAX_JOINED_DOCS: u32 = 1 << 16;

/// Layers up to this many documents are joined whatever their sizes.
const TINY_JOINED_DOCS: u32 = 1 << 10;

/// Layers of similar sizes merged at once in the background.
const STACK_FANIN: usize = 8;

/// Layers a stack holds at most once its merges are done.
pub const MAX_STACK_LAYERS: usize = 16;

/// The prefix sets of the documents from the end of the layer before it.
#[derive(Debug, Clone)]
pub(crate) struct PrefixLayer {
    pub(super) doc_end: u32,
    pub(super) sets: Arc<PrefixMap>,
}

/// The layers a new one replaces, and the new one.
#[derive(Debug, Default)]
pub struct PrefixJoin {
    replaced: Vec<PrefixLayer>,
    joined: Option<Arc<PrefixMap>>,
}

impl PrefixJoin {
    /// Copy the sets of the replaced layers and of `sealed` into one layer.
    /// Holds no lock.
    pub fn build(&mut self, sealed: &SealedGeneration) {
        if self.replaced.is_empty() {
            return;
        }
        let layers = self.replaced.iter().map(|layer| &layer.sets);
        let never = AtomicBool::new(false);
        self.joined = merge_layers(layers.chain([&sealed.prefix_layer]), &never);
    }
}

/// A run of adjacent layers to merge in the background.
#[derive(Debug)]
pub struct PrefixMergePlan {
    layers: Vec<PrefixLayer>,
}

impl PrefixMergePlan {
    /// The merged sets; `None` once `cancel` is set.
    pub fn build(&self, cancel: &AtomicBool) -> Option<Arc<PrefixMap>> {
        merge_layers(self.layers.iter().map(|layer| &layer.sets), cancel)
    }
}

fn merge_layers<'a>(
    mut layers: impl Iterator<Item = &'a Arc<PrefixMap>>,
    cancel: &AtomicBool,
) -> Option<Arc<PrefixMap>> {
    let mut merged = PrefixMap::clone(layers.next()?);
    for layer in layers {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        merge_prefixes(&mut merged, layer);
    }
    Some(Arc::new(merged))
}

/// Where the run starts that a stack of immutable layers, oldest first, merges
/// next: its newest layers, once enough of them are of similar sizes or the
/// stack is too high. Sizes below `floor` count as similar.
pub fn stack_run_due(sizes: &[u64], floor: u64) -> Option<usize> {
    let newest = *sizes.last()?;
    let similar = newest.max(floor).saturating_mul(4);
    let start = sizes
        .iter()
        .rposition(|&size| size > similar)
        .map_or(0, |at| at + 1);
    if sizes.len() - start >= STACK_FANIN {
        return Some(start);
    }
    (sizes.len() > MAX_STACK_LAYERS).then(|| sizes.len() - STACK_FANIN - 1)
}

impl DocumentIndex {
    fn prefix_layer_docs(&self) -> Vec<u32> {
        let mut start = 0;
        let docs = |layer: &PrefixLayer| {
            let docs = layer.doc_end - start;
            start = layer.doc_end;
            docs
        };
        self.frozen_prefixes.iter().map(docs).collect()
    }

    /// Which small layers the generation `sealed` is joined to, so that each
    /// set is copied a logarithmic number of times however many publishes
    /// reads trigger. The first `pinned` layers stay as they are.
    pub fn plan_prefix_join(&self, sealed: &SealedGeneration, pinned: usize) -> PrefixJoin {
        // Sets a reopen left apart are frozen by the install, after which
        // nothing before them may be joined.
        if sealed.prefix_layer.is_empty() || !self.prefix_postings.is_empty() {
            return PrefixJoin::default();
        }
        let sizes = self.prefix_layer_docs();
        let mut docs = sealed.doc_end - sealed.doc_base;
        let mut from = sizes.len();
        while from > pinned {
            let previous = sizes[from - 1];
            let total = previous.saturating_add(docs);
            if total > TINY_JOINED_DOCS && (previous / 2 > docs || total > MAX_JOINED_DOCS) {
                break;
            }
            docs = total;
            from -= 1;
        }
        PrefixJoin {
            replaced: self.frozen_prefixes[from..].to_vec(),
            joined: None,
        }
    }

    /// Add the layer of a new generation. The layers it was joined to must
    /// still be the last ones, or it stays apart.
    pub(super) fn push_prefix_layer(
        &mut self,
        doc_end: u32,
        own: &Arc<PrefixMap>,
        PrefixJoin { replaced, joined }: PrefixJoin,
    ) {
        let kept = self.frozen_prefixes.len().checked_sub(replaced.len());
        let sets = match (joined, kept) {
            (Some(joined), Some(kept)) if same_layers(&self.frozen_prefixes[kept..], &replaced) => {
                self.frozen_prefixes.truncate(kept);
                joined
            }
            _ => Arc::clone(own),
        };
        self.frozen_prefixes.push(PrefixLayer { doc_end, sets });
    }

    /// The next background merge of prefix layers, if one is due.
    pub fn plan_prefix_merge(&self) -> Option<PrefixMergePlan> {
        let sizes: Vec<u64> = self
            .prefix_layer_docs()
            .into_iter()
            .map(u64::from)
            .collect();
        let start = stack_run_due(&sizes, u64::from(MAX_JOINED_DOCS))?;
        Some(PrefixMergePlan {
            layers: self.frozen_prefixes[start..].to_vec(),
        })
    }

    /// Swap the layers of `plan` for `merged`. `false`, and nothing changes,
    /// when they are no longer there. The caller drops `plan` off the lock.
    pub fn install_prefix_merge(&mut self, plan: &PrefixMergePlan, merged: Arc<PrefixMap>) -> bool {
        let run = &plan.layers;
        let Some(at) = self
            .frozen_prefixes
            .windows(run.len())
            .position(|layers| same_layers(layers, run))
        else {
            return false;
        };
        let doc_end = run.last().expect("a run of layers").doc_end;
        let layer = PrefixLayer {
            doc_end,
            sets: merged,
        };
        self.frozen_prefixes.splice(at..at + run.len(), [layer]);
        true
    }
}

fn same_layers(left: &[PrefixLayer], right: &[PrefixLayer]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| Arc::ptr_eq(&left.sets, &right.sets))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document_index::analyze_document;
    use crate::document_index::generation::{seal_generation, FrozenGeneration, SlotBuilder};
    use crate::mapping::{FieldMapping, FieldPrefixes, FieldType, IndexMapping};

    fn generation(mapping: &IndexMapping, docs: std::ops::Range<u32>) -> SealedGeneration {
        let mut slot = SlotBuilder::new();
        for doc_id in docs.clone() {
            let name = ["marie", "marion", "paul"][doc_id as usize % 3];
            let fields = [("name".to_owned(), name.to_owned())];
            let document = analyze_document(&fields, mapping).unwrap();
            slot.insert_one(doc_id, document).unwrap();
        }
        seal_generation(FrozenGeneration {
            slots: vec![slot],
            doc_base: docs.start,
            doc_end: docs.end,
            intra_tombstones: Vec::new(),
            disk_enabled: false,
            p2_integrity_max_bytes: crate::postings::P2_INTEGRITY_MAX_BYTES,
        })
        .expect("documents to seal")
    }

    fn mapping() -> IndexMapping {
        let mut mapping = IndexMapping::new();
        let prefixes = FieldPrefixes {
            min_chars: 2,
            max_chars: 4,
        };
        mapping.set_field_mapping(
            "name",
            FieldMapping::new(FieldType::Text, None).with_index_prefixes(Some(prefixes)),
        );
        mapping
    }

    fn install(index: &mut DocumentIndex, sealed: &SealedGeneration, join: PrefixJoin) {
        index.install_joined_segment(sealed, join);
        index.push_empty_active_segment(sealed.doc_end);
    }

    /// Every lookup answers what a plain scan of the documents does.
    fn check(index: &DocumentIndex, docs: u32) {
        for (prefix, kinds) in [("mar", &[0, 1][..]), ("mari", &[0, 1]), ("pau", &[2])] {
            let expected: Vec<u32> = (0..docs)
                .filter(|doc_id| kinds.contains(&(doc_id % 3)))
                .collect();
            let found = index.prefix_postings("name", prefix).unwrap();
            assert_eq!(found.iter().collect::<Vec<_>>(), expected, "{prefix}");
        }
    }

    #[test]
    fn small_generations_join_and_keep_every_prefix() {
        let mapping = mapping();
        let mut index = DocumentIndex::new();
        for n in 0..400 {
            let sealed = generation(&mapping, n * 5..(n + 1) * 5);
            let mut join = index.plan_prefix_join(&sealed, 0);
            join.build(&sealed);
            install(&mut index, &sealed, join);
            assert!(index.prefix_layer_count() <= 4, "generation {n}");
        }
        check(&index, 2_000);
    }

    /// Two compactions of the same layers: the first to install wins, the
    /// other changes nothing.
    #[test]
    fn overtaken_joins_and_merges_leave_the_layers_alone() {
        let mapping = mapping();
        let mut index = DocumentIndex::new();
        for n in 0..8 {
            let sealed = generation(&mapping, n * 5..(n + 1) * 5);
            install(&mut index, &sealed, PrefixJoin::default());
        }
        assert_eq!(index.prefix_layer_count(), 8);
        let next = generation(&mapping, 40..45);
        let mut overtaken = index.plan_prefix_join(&next, 0);
        overtaken.build(&next);
        let never = AtomicBool::new(false);
        let plan = index.plan_prefix_merge().expect("eight layers are due");
        let late = index.plan_prefix_merge().unwrap();
        let merged = plan.build(&never).unwrap();
        assert!(index.install_prefix_merge(&plan, merged));
        assert_eq!(index.prefix_layer_count(), 1);
        check(&index, 40);
        assert!(!index.install_prefix_merge(&late, late.build(&never).unwrap()));
        assert!(late.build(&AtomicBool::new(true)).is_none());
        install(&mut index, &next, overtaken);
        assert_eq!(index.prefix_layer_count(), 2);
        check(&index, 45);
    }

    #[test]
    fn a_stack_stays_low_and_rewrites_little() {
        for floor in [0, 64] {
            let (mut stack, mut written) = (Vec::<u64>::new(), 0);
            for _ in 0..4_096 {
                stack.push(16);
                while let Some(start) = stack_run_due(&stack, floor) {
                    let merged = stack.drain(start..).sum();
                    written += merged;
                    stack.push(merged);
                }
                assert!(stack.len() <= 24, "{stack:?}");
            }
            assert_eq!(stack.iter().sum::<u64>(), 4_096 * 16);
            // A layer joins a run of eight whose newest one is a quarter of
            // its size at least: each copy makes it 2.75 times larger or more,
            // hence nine copies at most from 16 to 65 536.
            assert!(written <= 9 * 4_096 * 16, "{written}");
        }
    }
}
