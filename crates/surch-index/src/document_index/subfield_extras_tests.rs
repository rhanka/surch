//! Lists of the values a sub-field column lacks: content, lifetime, faults.

use std::{
    collections::BTreeMap,
    sync::{Arc, Barrier},
};

use surch_types::execution::{CancelCause, ExecutionContext};

use super::{DocumentIndex, SubfieldColumn, SubfieldExtrasError};
use crate::mapping::{FieldMapping, FieldType, IndexMapping};
use crate::postings::{PostingsDecodeWork, PostingsReadError};

use super::subfield_extras::set_max_list_bytes_for_test;
use super::SubfieldColumnDisk;

const THREE: &[&[&str]] = &[&["C", "B"], &["A", "B", "A"], &["A"]];

const PARENT: &str = "CITY";
const RAW: &str = "CITY.raw";

fn city_mapping() -> IndexMapping {
    let raw = FieldMapping::new(FieldType::Keyword, None);
    let city = FieldMapping::new(FieldType::Text, None)
        .with_subfields(BTreeMap::from([("raw".to_owned(), raw)]));
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping(PARENT, city);
    mapping
}

/// One sealed segment per entry, then the empty one; ids follow each other.
fn index_of(segments: &[&[&[&str]]], disk: bool) -> DocumentIndex {
    let mapping = city_mapping();
    let mut index = DocumentIndex::new();
    index.set_flush_budget_bytes_override(Some(1 << 28));
    index.set_merge_fanin_override(0);
    index.set_postings_disk_enabled(disk);
    let mut id = 0_u32;
    for segment in segments {
        let mut documents = Vec::new();
        for values in segment.iter() {
            let fields: Vec<_> = values.iter().map(|&value| (PARENT, value)).collect();
            documents.push((id, fields));
            id += 1;
        }
        index
            .add_documents_with_mapping_deferred(documents, &mapping)
            .unwrap();
        index.materialize_terms_and_finalize_postings().unwrap();
    }
    index
}

fn column(index: &DocumentIndex, segment: usize) -> &SubfieldColumn {
    &index.segments[segment].subfield_values[RAW]
}

/// Counts of `selected` (ascending), sorted by value.
type ValueCounts = Vec<(String, u64)>;

fn counts(
    index: &DocumentIndex,
    selected: &[u32],
    limit: u32,
) -> Result<Option<ValueCounts>, SubfieldExtrasError> {
    let count_in = |start: u32, end: u32| {
        let inside = selected.iter().filter(|&id| (start..end).contains(id));
        inside.count() as u64
    };
    let Some(lists) = index.subfield_lists(RAW, count_in, limit)? else {
        return Ok(None);
    };
    let mut found = lists.count(
        selected.iter().copied(),
        |id| selected.contains(&id),
        count_in,
    )?;
    found.sort_unstable();
    Ok(Some(found))
}

fn expected(values: &[(&str, u64)]) -> Option<ValueCounts> {
    Some(
        values
            .iter()
            .map(|&(value, count)| (value.to_owned(), count))
            .collect(),
    )
}

#[test]
fn extras_skip_values_complete_in_the_column_and_reuse_the_list() {
    let index = index_of(&[THREE], true);
    let column = column(&index, 0);
    let before = column.memory_bytes();
    let (found, work) = PostingsDecodeWork::measure(|| counts(&index, &[0, 1, 2], 3));
    assert_eq!(found.unwrap(), expected(&[("A", 2), ("B", 2), ("C", 1)]));
    assert_eq!(work.postings, 3);
    let list = column.extras.get().unwrap().as_ref().unwrap();
    assert!(list.terms.is_empty());
    let segment = &index.segments[0];
    let dict = column
        .dictionary_values(segment.subfield_segment.as_deref(), RAW)
        .unwrap();
    let pairs: Vec<_> = list
        .pairs
        .iter()
        .map(|&(doc, code)| (doc, dict[code as usize].as_ref()))
        .collect();
    assert_eq!(pairs, [(1, "B"), (0, "C")]);
    assert_eq!(column.memory_bytes() - before, 16);
    let (found, work) = PostingsDecodeWork::measure(|| counts(&index, &[0, 1, 2], 0));
    assert_eq!(found.unwrap(), expected(&[("A", 2), ("B", 2), ("C", 1)]));
    assert_eq!(work.postings, 0);
}

#[test]
fn extras_rebuild_after_purged_merge() {
    for disk in [false, true] {
        let mut index = index_of(&[&THREE[..1], &THREE[1..2], &[THREE[2], &["B", "D"]]], disk);
        index.tombstone_docs(&[3]);
        let cases: [(&[u32], _); 3] = [
            (&[0], expected(&[("B", 1), ("C", 1)])),
            (&[1, 2], expected(&[("A", 2), ("B", 1)])),
            (&[0, 1, 2], expected(&[("A", 2), ("B", 2), ("C", 1)])),
        ];
        for (ids, expected) in &cases {
            assert_eq!(&counts(&index, ids, 4).unwrap(), expected);
        }
        index.set_merge_floor_docs_override(4_096);
        index.set_merge_max_docs_override(None);
        index.set_merge_fanin_override(2);
        index.merge_on_publish().unwrap();
        assert_eq!(index.sealed_segment_sizes(), [(4, 1)]);
        let column = column(&index, 0);
        let before = column.memory_bytes();
        assert!(column.extras.get().is_none());
        for (ids, expected) in &cases {
            assert_eq!(&counts(&index, ids, 4).unwrap(), expected);
        }
        let list = column.extras.get().unwrap().as_ref().unwrap();
        if disk {
            assert!(list.terms.is_empty());
            assert_eq!(column.memory_bytes() - before, 16);
        } else {
            assert_eq!(list.terms, [Box::<str>::from("C")]);
            assert_eq!(
                column.memory_bytes() - before,
                16 + std::mem::size_of::<Box<str>>() as u64 + 1
            );
        }
    }
}

#[test]
fn extras_are_shared_across_folded_deaths() {
    let mut index = index_of(&[THREE], true);
    let all = expected(&[("A", 2), ("B", 2), ("C", 1)]);
    assert_eq!(counts(&index, &[0, 1, 2], 3).unwrap(), all);
    let before = index.clone();
    index.tombstone_docs(&[1]);
    index.fold_pending_tombstones();
    assert!(Arc::ptr_eq(
        &column(&before, 0).extras,
        &column(&index, 0).extras
    ));
    let ((), work) = PostingsDecodeWork::measure(|| {
        assert_eq!(counts(&before, &[0, 1, 2], 0).unwrap(), all);
        assert_eq!(
            counts(&index, &[0, 2], 0).unwrap(),
            expected(&[("A", 1), ("B", 1), ("C", 1)])
        );
    });
    assert_eq!(work.postings, 0);
}

#[test]
fn extras_persist_a_refusal_at_the_byte_limit() {
    let index = index_of(&[THREE], true);
    set_max_list_bytes_for_test(Some(8));
    let refused = counts(&index, &[0], 3);
    set_max_list_bytes_for_test(None);
    assert!(refused.unwrap().is_none());
    assert!(matches!(column(&index, 0).extras.get(), Some(None)));
    let (found, work) = PostingsDecodeWork::measure(|| counts(&index, &[0], 3));
    assert!(found.unwrap().is_none());
    assert_eq!(work.postings, 0);
}

#[test]
fn extras_recover_after_a_dictionary_read_error() {
    let mut index = index_of(&[THREE], true);
    let disk = column(&index, 0).disk.unwrap();
    Arc::make_mut(&mut index.segments[0])
        .subfield_values
        .get_mut(RAW)
        .unwrap()
        .disk = Some(SubfieldColumnDisk {
        dict_offsets_base: 1 << 40,
        ..disk
    });
    assert!(matches!(
        counts(&index, &[0], 3),
        Err(SubfieldExtrasError::Column(_))
    ));
    assert!(column(&index, 0).extras.get().is_none());
    Arc::make_mut(&mut index.segments[0])
        .subfield_values
        .get_mut(RAW)
        .unwrap()
        .disk = Some(disk);
    assert_eq!(
        counts(&index, &[0], 3).unwrap(),
        expected(&[("B", 1), ("C", 1)])
    );
}

#[cfg(unix)]
#[test]
fn extras_recover_after_a_late_postings_read_error() {
    let docs = vec![&["dense", "other"][..]; 4 * crate::postings::BLOCK_SIZE];
    let index = index_of(&[&docs], true);
    let terms = &index.segments[0].terms;
    terms.test_corrupt_last_block_padding(RAW, "dense");
    assert!(matches!(counts(&index, &[0], docs.len() as u32),
        Err(SubfieldExtrasError::Postings { term, cause: PostingsReadError::Corrupt }) if term == "dense"
    ));
    assert!(column(&index, 0).extras.get().is_none());
    terms.test_corrupt_last_block_padding(RAW, "dense");
    assert_eq!(
        counts(&index, &[0], docs.len() as u32).unwrap(),
        expected(&[("dense", 1), ("other", 1)])
    );
}

#[test]
fn extras_reject_postings_outside_the_segment() {
    let mut index = index_of(&[&[THREE[0], THREE[1], &["C", "A"]]], true);
    Arc::make_mut(&mut index.segments[1]).doc_base = 2;
    assert!(matches!(counts(&index, &[0, 1], 3),
        Err(SubfieldExtrasError::Postings { term, cause: PostingsReadError::Corrupt }) if term == "C"
    ));
    assert!(column(&index, 0).extras.get().is_none());
}

#[test]
fn extras_decline_without_a_term_table() {
    let mut index = index_of(&[THREE], true);
    Arc::make_mut(&mut index.segments[0])
        .terms
        .test_remove_postings_segment();
    assert!(counts(&index, &[0], 3).unwrap().is_none());
    assert!(column(&index, 0).extras.get().is_none());
}

#[test]
fn extras_never_use_the_active_segment() {
    let mut index = index_of(&[THREE], false);
    index
        .add_documents_with_mapping_deferred(vec![(3, vec![(PARENT, "X")])], &city_mapping())
        .unwrap();
    assert_eq!(
        counts(&index, &[0, 1, 2], 3).unwrap(),
        expected(&[("A", 2), ("B", 2), ("C", 1)])
    );
    assert!(counts(&index, &[0, 3], 3).unwrap().is_none());
}

#[test]
fn extras_precheck_the_cumulative_build_limit() {
    let index = index_of(&[THREE, THREE], true);
    let ids = [0, 1, 2, 3, 4, 5];
    let (found, work) = PostingsDecodeWork::measure(|| counts(&index, &ids, 5));
    assert!(found.unwrap().is_none());
    assert_eq!(work.postings, 0);
    assert!(column(&index, 0).extras.get().is_none());
    assert!(column(&index, 1).extras.get().is_none());
    let exact = expected(&[("A", 4), ("B", 4), ("C", 2)]);
    assert_eq!(counts(&index, &ids, 6).unwrap(), exact);
    assert_eq!(counts(&index, &ids, 0).unwrap(), exact);
}

#[test]
fn extras_skip_segments_without_the_field() {
    for disk in [false, true] {
        let index = index_of(&[&[&["B", "A"]], &[&[]], &[&["A"]]], disk);
        assert_eq!(
            counts(&index, &[0, 1, 2], 3).unwrap(),
            expected(&[("A", 2), ("B", 1)])
        );
        assert_eq!(counts(&index, &[1], 0).unwrap(), expected(&[]));
    }
}

#[test]
fn extras_concurrent_first_requests_are_exact() {
    let index = index_of(&[THREE], true);
    let barrier = Barrier::new(2);
    let exact = expected(&[("A", 2), ("B", 2), ("C", 1)]);
    let query = || {
        barrier.wait();
        assert_eq!(counts(&index, &[0, 1, 2], 3).unwrap(), exact);
    };
    std::thread::scope(|scope| {
        scope.spawn(query);
        query();
    });
}

#[test]
fn extras_cancelled_build_keeps_the_slot_empty() {
    let index = index_of(&[THREE], true);
    let context = ExecutionContext::cancellable();
    assert!(context.cancel(CancelCause::ClientDisconnected));
    assert!(matches!(
        context.enter(|| counts(&index, &[0], 3)),
        Err(SubfieldExtrasError::Cancelled(
            CancelCause::ClientDisconnected
        ))
    ));
    assert!(column(&index, 0).extras.get().is_none());
    assert_eq!(
        counts(&index, &[0], 3).unwrap(),
        expected(&[("B", 1), ("C", 1)])
    );
}

#[test]
fn extras_do_not_store_pairs_for_folded_single_values() {
    let mut index = index_of(&[&[&["A"], &["A"], &["B"]]], true);
    index.tombstone_docs(&[1]);
    index.fold_pending_tombstones();
    let column = column(&index, 0);
    let before = column.memory_bytes();
    assert_eq!(
        counts(&index, &[0, 2], 3).unwrap(),
        expected(&[("A", 1), ("B", 1)])
    );
    assert_eq!(column.memory_bytes(), before);
}
