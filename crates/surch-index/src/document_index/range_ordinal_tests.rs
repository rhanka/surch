//! CPU lot 4a review guards that need the index's private column descriptors:
//! the distinct-value cap that bounds the cache, and the typed error a column
//! that cannot be read back reports at CONSTRUCTION time.

use std::collections::BTreeMap;
use std::ops::Bound;

use super::range_ordinal::{raw_path, set_range_ordinal_max_distinct_for_test};
use super::{DocumentIndex, RangeOrdinalBounds, SubfieldColumnDisk};
use crate::mapping::{FieldMapping, FieldPrefixes, FieldType, IndexMapping};

const PARENT: &str = "DATE_NAISSANCE";

/// matchID deces: `DATE_NAISSANCE` is a `text` field with `index_prefixes`
/// and a `raw` `keyword` sub-field without normaliser (the shape the
/// certificate admits).
fn deces_mapping_raw() -> IndexMapping {
    let mut subfields = BTreeMap::new();
    subfields.insert(
        "raw".to_owned(),
        FieldMapping::new(FieldType::Keyword, None),
    );
    let parent = FieldMapping::new(FieldType::Text, None)
        .with_index_prefixes(Some(FieldPrefixes {
            min_chars: 4,
            max_chars: 6,
        }))
        .with_subfields(subfields);
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping(PARENT, parent);
    mapping
}

fn everything<'a>() -> RangeOrdinalBounds<'a> {
    RangeOrdinalBounds::new(Bound::Unbounded, Bound::Unbounded)
}

/// Review P2: above the distinct-value cap the certificate refuses instead of
/// pinning an 8 B-per-value map, so the cache is bounded by the cap and never
/// by a column's cardinality.
#[test]
fn a_column_above_the_distinct_value_cap_keeps_the_term_walk() {
    let mapping = deces_mapping_raw();
    let documents = vec![
        (0_u32, vec![(PARENT, "19900101")]),
        (1, vec![(PARENT, "19900102")]),
        (2, vec![(PARENT, "19900103")]),
    ];
    let ids = [0_u32, 1, 2];

    // At the cap the certificate holds and the map is built.
    let mut admitted = DocumentIndex::new();
    admitted
        .add_documents_with_mapping(documents.clone(), &mapping)
        .expect("documents");
    admitted.finalize_postings();
    set_range_ordinal_max_distinct_for_test(Some(3));
    let kept = admitted
        .range_ordinal_candidates(&mapping, PARENT, &everything(), &ids)
        .expect("column reads");
    assert_eq!(kept, Some(vec![0, 1, 2]), "three values, a cap of three");

    // One value over the cap: the COLUMN is refused, whatever it holds.
    let mut over = DocumentIndex::new();
    over.add_documents_with_mapping(documents, &mapping)
        .expect("documents");
    over.finalize_postings();
    set_range_ordinal_max_distinct_for_test(Some(2));
    let kept = over.range_ordinal_candidates(&mapping, PARENT, &everything(), &ids);
    set_range_ordinal_max_distinct_for_test(None);
    assert!(
        matches!(kept, Ok(None)),
        "a column above the distinct-value cap must keep the term walk, got {kept:?}"
    );
}

/// Review P2: a spilled dictionary that cannot be read back fails with the
/// SAME typed error the per-id reader reports once a column has been admitted
/// — construction-time corruption never masquerades as a refusal ("this column
/// has nothing to say"), which would silently fall back to the term walk.
#[test]
fn an_unreadable_spilled_dictionary_is_a_read_error_not_a_refusal() {
    let mapping = deces_mapping_raw();
    let mut index = DocumentIndex::new();
    // Mono-segment pinned: with the code-default flush budget the seal
    // below would append a fresh active segment and `segment_mut()`
    // would land on it instead of the sealed column's segment.
    index.set_flush_budget_bytes_override(None);
    index.set_postings_disk_enabled(true);
    index
        .add_documents_with_mapping(vec![(0_u32, vec![(PARENT, "19900101")])], &mapping)
        .expect("document");
    index.materialize_terms_and_finalize_postings().unwrap();
    let segment = index.segment_mut();
    let column = segment
        .subfield_values
        .get_mut(&raw_path(PARENT))
        .expect("the sealed segment declares the column");
    let disk = column.disk.expect("the seal spills the column");
    assert_eq!(disk.dict_len, 1, "one distinct value");
    // The offsets table no longer lives inside the segment file.
    column.disk = Some(SubfieldColumnDisk {
        dict_offsets_base: 1 << 40,
        ..disk
    });
    let error = index
        .range_ordinal_candidates(&mapping, PARENT, &everything(), &[0])
        .expect_err("an unreadable dictionary is a read error, not a refusal");
    assert_eq!(error.field_path, raw_path(PARENT));
}
