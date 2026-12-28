//! One write batch of analysed documents, grouped by field.
//!
//! The grouping is pure work on the batch alone, so the writer does it before
//! it takes the store lock ([`AnalyzedBatch::new`]). Under the lock,
//! [`AnalyzedBatch::insert_into`] merges each field's sorted run into the
//! slot: one dictionary lookup per distinct term of the batch, in term order,
//! instead of one per posting. Fields share no state, so a large batch merges
//! them in parallel ([`index_build_pool`]); the result does not depend on it.
//!
//! Documents are named by their position in the batch until insertion, because
//! doc ids are only minted under the lock.

use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use rayon::prelude::*;

use super::{AnalyzedDocument, DocumentIndexError, FieldLengthStats, PrefixMap, SubfieldColumn};
use crate::postings::{FieldTerms, Posting, PostingsBuilder};

/// Doc id given to a document of the batch that must not be inserted: its
/// write failed, or a later write of the same batch superseded it.
pub const NOT_INSERTED: u32 = u32::MAX;

/// Entries (postings, prefixes, column values) under which a batch is merged
/// by the calling thread alone: waking the pool costs more than it saves.
const PARALLEL_MIN_ENTRIES: usize = 4_096;

/// Most threads [`index_build_pool`] may have.
const MAX_INDEX_BUILD_THREADS: usize = 8;

/// Run the parallel work of building an index: the merge of a batch into a
/// slot and the encoding of a dictionary. In the server the store write lock
/// waits for both; a caller that uses a [`super::DocumentIndex`] directly
/// encodes its dictionaries here too, without that lock. The pool has its own
/// few threads for two reasons. The global rayon pool is busy with the batches
/// other writers prepare, which the lock holder would queue behind while they
/// queue behind the lock. And the memory of a slot is allocated by whoever
/// merges into it: spread over every core, it is spread over as many allocator
/// arenas, none of which gives back what the others could use.
pub(crate) fn index_build_pool<R: Send>(work: impl FnOnce() -> R + Send) -> R {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    let pool = POOL.get_or_init(|| {
        // Not the size of the pool the first caller happens to run in: this
        // one is sized once.
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        rayon::ThreadPoolBuilder::new()
            .num_threads(cores.min(MAX_INDEX_BUILD_THREADS))
            .thread_name(|n| format!("surch-index-build-{n}"))
            .build()
            .inspect_err(
                |error| tracing::warn!(%error, "no index build pool, using the global one"),
            )
            .ok()
    });
    match pool {
        Some(pool) => pool.install(work),
        None => work(),
    }
}

/// See the [module documentation](self).
#[derive(Default)]
pub struct AnalyzedBatch {
    /// Positions of the accepted documents, ascending.
    docs: Vec<u32>,
    rejected: Vec<(u32, DocumentIndexError)>,
    postings: BTreeMap<String, FieldTerms>,
    prefixes: BTreeMap<String, FieldTerms>,
    /// `field -> (position, length, norms enabled)`, ascending.
    lengths: BTreeMap<String, Vec<(u32, u64, bool)>>,
    /// `sub-field path -> (position, stored value)` in the order the
    /// documents carry them: the last value of a document wins, and every
    /// value is interned (S-eq).
    values: BTreeMap<String, Vec<(u32, String)>>,
    entries: usize,
    /// See [`Self::merge_on_this_thread`].
    serial: bool,
}

/// The slot state a batch is merged into.
pub(super) struct BatchTarget<'a> {
    pub postings: &'a mut PostingsBuilder,
    pub prefixes: &'a mut PrefixMap,
    pub field_stats: &'a mut BTreeMap<String, FieldLengthStats>,
    pub subfield_values: &'a mut BTreeMap<String, SubfieldColumn>,
    /// First doc id of the column block the batch goes to.
    pub block_base: u32,
}

/// The merge of one field of the batch into the slot.
enum FieldMerge<'a> {
    Postings(&'a mut BTreeMap<String, Vec<Posting>>, &'a mut FieldTerms),
    Prefixes(
        &'a mut BTreeMap<String, crate::roaring::RoaringDocSet>,
        &'a mut FieldTerms,
    ),
    Lengths(&'a mut FieldLengthStats, &'a Vec<(u32, u64, bool)>),
    Values(&'a mut SubfieldColumn, &'a mut Vec<(u32, String)>),
}

impl AnalyzedBatch {
    /// Group `documents`, each with its position in the batch, ascending. A
    /// document the postings would refuse is set aside whole
    /// ([`Self::rejected`]) and never reaches the slot.
    pub fn new(documents: impl IntoIterator<Item = (u32, AnalyzedDocument)>) -> Self {
        let mut batch = Self::default();
        for (position, document) in documents {
            debug_assert!(batch.docs.last().is_none_or(|&last| last < position));
            if let Err(error) = PostingsBuilder::validate(&document.postings) {
                batch.rejected.push((position, error.into()));
                continue;
            }
            batch.docs.push(position);
            batch.entries += document.postings.len()
                + document.empty_keyword_values.len()
                + document.prefixes.len()
                + document.field_lengths.len()
                + document.subfield_values.len();
            for (field, term, positions) in document.postings {
                // An empty term produced by tokenization is still not
                // indexed; skipping it keeps one odd value from losing the
                // rest of the document. The synthesized empty KEYWORD
                // value arrives apart (`empty_keyword_values`) and is
                // grouped below — no silent skip.
                if !term.is_empty() {
                    let freq = Posting::freq_from_positions(&positions);
                    group(&mut batch.postings, field).push(term, position, freq);
                }
            }
            for field in document.empty_keyword_values {
                group(&mut batch.postings, field).push(String::new(), position, 1);
            }
            for (field, prefix) in document.prefixes {
                group(&mut batch.prefixes, field).push(prefix, position, 1);
            }
            for (field, length, norms_enabled) in document.field_lengths {
                group(&mut batch.lengths, field).push((position, length, norms_enabled));
            }
            for (path, value) in document.subfield_values {
                group(&mut batch.values, path).push((position, value));
            }
        }
        let runs = batch.postings.values_mut();
        runs.chain(batch.prefixes.values_mut())
            .for_each(FieldTerms::sort);
        batch
    }

    /// Forget what the batch says of the documents at `positions` and take
    /// what `newer` says of them. It holds no other document.
    pub fn replace_documents(&mut self, positions: &[u32], newer: Self) {
        let replaced: HashSet<u32> = positions.iter().copied().collect();
        debug_assert!(newer
            .positions()
            .all(|position| replaced.contains(&position)));
        let kept = |position: u32| !replaced.contains(&position);
        if self.positions().any(|position| !kept(position)) {
            self.docs.retain(|&position| kept(position));
            self.rejected.retain(|&(position, _)| kept(position));
            self.retain_entries(kept);
        }
        self.docs.extend(newer.docs);
        self.docs.sort_unstable();
        self.rejected.extend(newer.rejected);
        self.entries += newer.entries;
        for (runs, others) in [
            (&mut self.postings, newer.postings),
            (&mut self.prefixes, newer.prefixes),
        ] {
            for (field, other) in others {
                group(runs, field).absorb(other);
            }
        }
        // Stable sorts: the entries of one document keep their order.
        for (field, other) in newer.lengths {
            let run = group(&mut self.lengths, field);
            run.extend(other);
            run.sort_by_key(|&(position, ..)| position);
        }
        for (path, other) in newer.values {
            let run = group(&mut self.values, path);
            run.extend(other);
            run.sort_by_key(|&(position, _)| position);
        }
    }

    /// Drop the entries of the documents `keep` refuses, with the fields,
    /// terms and values only they carry.
    fn retain_entries(&mut self, keep: impl Fn(u32) -> bool) {
        for runs in [&mut self.postings, &mut self.prefixes] {
            runs.retain(|_, run| {
                run.retain(&keep);
                !run.is_empty()
            });
        }
        self.lengths.retain(|_, run| {
            run.retain(|&(position, ..)| keep(position));
            !run.is_empty()
        });
        self.values.retain(|_, run| {
            run.retain(|&(position, _)| keep(position));
            !run.is_empty()
        });
    }

    /// Merge the batch without the pool, whatever its size: when several
    /// writers insert at once, each in its own slot, they already keep the
    /// cores busy and would only queue behind one another in the pool.
    pub fn merge_on_this_thread(&mut self) {
        self.serial = true;
    }

    /// Positions of the documents that can be inserted, ascending.
    pub fn docs(&self) -> &[u32] {
        &self.docs
    }

    /// Positions of the documents the postings would refuse, with the reason.
    pub fn rejected(&self) -> &[(u32, DocumentIndexError)] {
        &self.rejected
    }

    /// Positions of every document of the batch, in no particular order.
    pub fn positions(&self) -> impl Iterator<Item = u32> + '_ {
        let rejected = self.rejected.iter().map(|&(position, _)| position);
        self.docs.iter().copied().chain(rejected)
    }

    pub(super) fn take_rejected(&mut self) -> Vec<(u32, DocumentIndexError)> {
        std::mem::take(&mut self.rejected)
    }

    /// Merge every document whose `doc_ids` entry is not [`NOT_INSERTED`].
    /// `doc_ids` maps positions to doc ids and ascends with them. What the
    /// slot does not keep stays in the batch, for the caller to drop once the
    /// lock is released.
    pub(super) fn insert_into(&mut self, doc_ids: &[u32], target: BatchTarget<'_>) {
        let inserted = |position: u32| doc_ids[position as usize] != NOT_INSERTED;
        let everything = self.docs.iter().all(|&position| inserted(position));
        if !everything {
            // A field, term or value only dead documents carry must leave no
            // empty entry behind.
            self.retain_entries(inserted);
        }
        let BatchTarget {
            postings,
            prefixes,
            field_stats,
            subfield_values,
            block_base,
        } = target;

        let mut merges: Vec<FieldMerge<'_>> = Vec::new();
        let new_field_bytes: u64 = self
            .postings
            .keys()
            .filter(|field| !postings.fields_mut().contains_key(*field))
            .map(|field| PostingsBuilder::field_entry_bytes(field))
            .sum();
        ensure_keys(postings.fields_mut(), self.postings.keys());
        merges.extend(
            matching(postings.fields_mut(), &mut self.postings)
                .map(|(terms, run)| FieldMerge::Postings(terms, run)),
        );
        ensure_keys(prefixes, self.prefixes.keys());
        merges.extend(
            matching(prefixes, &mut self.prefixes)
                .map(|(sets, run)| FieldMerge::Prefixes(sets, run)),
        );
        ensure_keys(field_stats, self.lengths.keys());
        merges.extend(
            matching(field_stats, &mut self.lengths)
                .map(|(stats, run)| FieldMerge::Lengths(stats, run)),
        );
        ensure_keys(subfield_values, self.values.keys());
        merges.extend(
            matching(subfield_values, &mut self.values)
                .map(|(column, run)| FieldMerge::Values(column, run)),
        );

        let run = |merge: &mut FieldMerge<'_>| merge.run(doc_ids, block_base);
        let added_bytes: u64 = if self.serial || self.entries < PARALLEL_MIN_ENTRIES {
            merges.iter_mut().map(run).sum()
        } else {
            index_build_pool(|| merges.par_iter_mut().with_max_len(1).map(run).sum())
        };
        drop(merges);
        postings.add_memory_bytes(new_field_bytes + added_bytes);
    }
}

impl FieldMerge<'_> {
    /// Returns the bytes added to the postings builder.
    fn run(&mut self, doc_ids: &[u32], block_base: u32) -> u64 {
        match self {
            Self::Postings(terms, run) => return run.merge_into(terms, doc_ids),
            Self::Prefixes(sets, run) => {
                run.for_each_term(|prefix, postings| {
                    let set = sets.entry(prefix).or_default();
                    for posting in postings {
                        set.insert(doc_ids[posting.doc_id as usize]);
                    }
                });
            }
            Self::Lengths(stats, run) => {
                for &(position, length, norms_enabled) in run.iter() {
                    let local = doc_ids[position as usize] - block_base;
                    stats.record_doc_len(local, length, norms_enabled);
                }
            }
            Self::Values(column, run) => {
                for (position, value) in run.iter_mut() {
                    let local = doc_ids[*position as usize] - block_base;
                    column.set(local, std::mem::take(value));
                }
            }
        }
        0
    }
}

/// The run of `field`, created on its first entry.
fn group<T: Default>(groups: &mut BTreeMap<String, T>, field: String) -> &mut T {
    if !groups.contains_key(field.as_str()) {
        groups.insert(field.clone(), T::default());
    }
    groups.get_mut(field.as_str()).expect("inserted above")
}

fn ensure_keys<'a, T: Default>(
    map: &mut BTreeMap<String, T>,
    keys: impl Iterator<Item = &'a String>,
) {
    for key in keys {
        if !map.contains_key(key) {
            map.insert(key.clone(), T::default());
        }
    }
}

/// The entries of `target` whose key is in `source`, side by side. Every key
/// of `source` must be in `target`.
fn matching<'a, T, S>(
    target: &'a mut BTreeMap<String, T>,
    source: &'a mut BTreeMap<String, S>,
) -> impl Iterator<Item = (&'a mut T, &'a mut S)> {
    let mut source = source.iter_mut().peekable();
    target.iter_mut().filter_map(move |(key, value)| {
        source
            .next_if(|(wanted, _)| *wanted == key)
            .map(|(_, run)| (value, run))
    })
}
