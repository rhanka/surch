//! CPU lot 4a.1 guards: the certified ordinal dictionary behind a lexical
//! `range` restriction.
//!
//! A `.raw` keyword column stores one code per document, and nothing makes
//! that code a LEXICAL ordinal: codes follow insertion order. The map this
//! lot builds (`code_to_rank` + `sorted_values`) is the only thing that turns
//! a code into a position in the column's value order, so the guards below
//! exercise it through the query-side entry point
//! ([`DocumentIndex::range_ordinal_candidates`]) instead of poking at the
//! tables:
//!
//! - codes accepted in a non-lexical order still answer a lexical range;
//! - documents without a value never match;
//! - the certificate refuses every column whose values are not the parent
//!   field's own single analysed term (normaliser, multi-token value,
//!   empty value) and every column whose documents may carry several
//!   values (an array value);
//! - a `date` parent is never read as a lexical column;
//! - the resident and the disk-spilled layouts answer identically;
//! - the resident cost of the map stays 8 bytes per distinct value.

use std::collections::BTreeMap;
use std::ops::Bound;

use surch_index::document_index::{DocumentIndex, RangeOrdinalBounds, RangeOrdinalMap};
use surch_index::mapping::{AnalyzerName, FieldMapping, FieldPrefixes, FieldType, IndexMapping};

const PARENT: &str = "DATE_NAISSANCE";

/// matchID deces: `DATE_NAISSANCE` is a `text` field with `index_prefixes`
/// and a `raw` `keyword` sub-field without normaliser (exactly the shape the
/// certificate accepts).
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
    mapping.set_field_mapping(
        "DATE_NAISSANCE_NORM",
        FieldMapping::new(FieldType::Date, None),
    );
    mapping
}

/// `NOM`-like shape: the `raw` sub-field carries the `norm` normaliser, so
/// its stored value is not the parent's value verbatim.
fn normalised_raw_mapping() -> IndexMapping {
    let mut subfields = BTreeMap::new();
    subfields.insert(
        "raw".to_owned(),
        FieldMapping::new(FieldType::Keyword, None).with_normalizer(Some(AnalyzerName::Norm)),
    );
    let parent =
        FieldMapping::new(FieldType::Text, Some(AnalyzerName::Norm)).with_subfields(subfields);
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping("NOM", parent);
    mapping
}

/// A `date` field that also declares a `raw` keyword sub-field: the parent's
/// `range` semantics are calendar-based, never lexical, so the certificate
/// must refuse it (no `_NORM` assimilation).
fn date_with_raw_mapping() -> IndexMapping {
    let mut subfields = BTreeMap::new();
    subfields.insert(
        "raw".to_owned(),
        FieldMapping::new(FieldType::Keyword, None),
    );
    let parent = FieldMapping::new(FieldType::Date, None).with_subfields(subfields);
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping("BIRTH", parent);
    mapping
}

fn bounds<'a>(lower: Bound<&'a [u8]>, upper: Bound<&'a [u8]>) -> RangeOrdinalBounds<'a> {
    RangeOrdinalBounds::new(lower, upper)
}

/// Every live id of `index`, ascending.
fn all_ids(index: &DocumentIndex) -> Vec<u32> {
    index.live_docs()
}

fn build(field: &str, values: &[(u32, Option<&str>)], mapping: &IndexMapping) -> DocumentIndex {
    let mut index = DocumentIndex::new();
    for (id, value) in values {
        match value {
            Some(value) => index
                .add_document_with_mapping(*id, [(field, *value)], mapping)
                .expect("document"),
            None => index
                .add_document_with_mapping(*id, [("UNRELATED", "x")], mapping)
                .expect("document without the field"),
        }
    }
    index.finalize_postings();
    index
}

#[test]
fn codes_accepted_in_a_non_lexical_order_still_answer_a_lexical_range() {
    // Insertion order (= dictionary code order) is the reverse of the value
    // order: code 0 is the LARGEST value. A window read off the codes
    // themselves would keep the wrong documents.
    let mapping = deces_mapping_raw();
    let index = build(
        PARENT,
        &[
            (0, Some("20200101")),
            (1, Some("19900101")),
            (2, Some("19800101")),
            (3, Some("20000101")),
        ],
        &mapping,
    );
    let ids = all_ids(&index);

    let kept = index
        .range_ordinal_candidates(
            &mapping,
            PARENT,
            &bounds(Bound::Included(b"19800101"), Bound::Included(b"19900101")),
            &ids,
        )
        .expect("column reads")
        .expect("the certificate admits the deces shape");
    assert_eq!(kept, vec![1, 2], "19800101 and 19900101, ascending ids");

    // The extreme of that order: only the largest value.
    let kept = index
        .range_ordinal_candidates(
            &mapping,
            PARENT,
            &bounds(Bound::Included(b"20200101"), Bound::Unbounded),
            &ids,
        )
        .expect("column reads")
        .expect("certificate");
    assert_eq!(
        kept,
        vec![0],
        "code 0 is the largest value, not the smallest"
    );
}

#[test]
fn documents_without_a_value_never_match() {
    let mapping = deces_mapping_raw();
    let index = build(
        PARENT,
        &[(0, Some("19900101")), (1, None), (2, Some("19900102"))],
        &mapping,
    );
    let ids = all_ids(&index);

    // The universal range keeps every document that CARRIES a value.
    let kept = index
        .range_ordinal_candidates(
            &mapping,
            PARENT,
            &bounds(Bound::Unbounded, Bound::Unbounded),
            &ids,
        )
        .expect("column reads")
        .expect("certificate");
    assert_eq!(kept, vec![0, 2], "the absent document (1) is not kept");
}

#[test]
fn multi_valued_documents_refuse_the_certificate() {
    // An array value leaves the column holding one code while the parent
    // field indexes BOTH values, so its postings and its column disagree.
    let mapping = deces_mapping_raw();
    let mut index = DocumentIndex::new();
    index
        .add_document_with_mapping(0, [(PARENT, "19900101"), (PARENT, "19910101")], &mapping)
        .expect("document");
    index
        .add_document_with_mapping(1, [(PARENT, "19920101")], &mapping)
        .expect("document");
    index.finalize_postings();
    let ids = all_ids(&index);

    let kept = index
        .range_ordinal_candidates(
            &mapping,
            PARENT,
            &bounds(Bound::Included(b"19900101"), Bound::Included(b"19900101")),
            &ids,
        )
        .expect("column reads");
    assert!(
        kept.is_none(),
        "a segment with a multi-valued document must keep the term walk, got {kept:?}"
    );
}

#[test]
fn a_normaliser_on_the_raw_column_refuses_the_certificate() {
    let mapping = normalised_raw_mapping();
    let index = build("NOM", &[(0, Some("DUPONT")), (1, Some("MARTIN"))], &mapping);
    let ids = all_ids(&index);

    let kept = index
        .range_ordinal_candidates(
            &mapping,
            "NOM",
            &bounds(Bound::Included(b"DUPONT"), Bound::Unbounded),
            &ids,
        )
        .expect("column reads");
    assert!(
        kept.is_none(),
        "normalised column must decline, got {kept:?}"
    );
}

#[test]
fn a_multi_token_value_refuses_the_certificate() {
    // `1980-01-01` is three tokens under the standard analyzer, so the
    // parent field's index holds more than the column's single value.
    let mapping = deces_mapping_raw();
    let index = build(
        PARENT,
        &[(0, Some("19800101")), (1, Some("1980-01-01"))],
        &mapping,
    );
    let ids = all_ids(&index);

    let kept = index
        .range_ordinal_candidates(
            &mapping,
            PARENT,
            &bounds(Bound::Included(b"19800101"), Bound::Unbounded),
            &ids,
        )
        .expect("column reads");
    assert!(
        kept.is_none(),
        "a multi-token value must decline the certificate, got {kept:?}"
    );
}

#[test]
fn an_empty_column_value_refuses_the_certificate() {
    // Postings completion changed the premise, not the outcome. The writer
    // stores "" in the column for a keyword value with no token (Lucene's
    // empty-string term) and now indexes that same "" term under the
    // keyword parent and its `.raw` sub-field, so the column dictionary
    // and the `.raw` field dictionary agree value by value (proof below).
    // The certificate still refuses this segment, for the remaining
    // static reason: its value rule requires
    // `mapping.index_terms(parent, value) == [value]` for every column
    // value, and the parent analyzer emits NO token for "" even though
    // the writer indexes the synthesized empty keyword term. The caller
    // keeps the term walk — which now does match the empty document on
    // an unbounded or `""`-inclusive range, unlike before completion —
    // the same refusal `lot4a_an_empty_value_keeps_the_term_walk` asserts
    // at the API level (there the parent is `text`, whose index holds no
    // term for the empty document at all).
    let mut subfields = BTreeMap::new();
    subfields.insert(
        "raw".to_owned(),
        FieldMapping::new(FieldType::Keyword, None),
    );
    let parent = FieldMapping::new(FieldType::Keyword, None).with_subfields(subfields);
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping("CODE", parent);
    let index = build("CODE", &[(0, Some("")), (1, Some("19900101"))], &mapping);
    let ids = all_ids(&index);

    // Code proof of the new premise: the `.raw` dictionary holds the empty
    // term with its document, exactly the column's pair of values...
    assert_eq!(
        index.term_doc_freqs("CODE.raw"),
        Some(vec![("".to_owned(), 1), ("19900101".to_owned(), 1),]),
        "the .raw field indexes the empty keyword term"
    );
    assert_eq!(
        index.term_doc_freqs("CODE"),
        Some(vec![("".to_owned(), 1), ("19900101".to_owned(), 1),]),
        "the keyword parent indexes the empty term too"
    );
    // ...while the certificate's static value rule still sees no token.
    assert!(
        mapping.index_terms("CODE", "").is_empty(),
        "proof: the parent analyzer emits no token for the empty value"
    );

    let kept = index
        .range_ordinal_candidates(
            &mapping,
            "CODE",
            &bounds(Bound::Unbounded, Bound::Unbounded),
            &ids,
        )
        .expect("column reads");
    assert!(
        kept.is_none(),
        "a column holding the empty value must decline, got {kept:?}"
    );

    let kept = index
        .range_ordinal_candidates(
            &mapping,
            "CODE",
            &bounds(Bound::Included(b""), Bound::Included(b"")),
            &ids,
        )
        .expect("column reads");
    assert!(
        kept.is_none(),
        "an empty range on a refused column must decline, got {kept:?}"
    );
}

#[test]
fn a_date_parent_is_never_read_as_a_lexical_column() {
    let mapping = date_with_raw_mapping();
    let index = build(
        "BIRTH",
        &[(0, Some("19800101")), (1, Some("19900101"))],
        &mapping,
    );
    let ids = all_ids(&index);

    let kept = index
        .range_ordinal_candidates(
            &mapping,
            "BIRTH",
            &bounds(Bound::Included(b"19800101"), Bound::Unbounded),
            &ids,
        )
        .expect("column reads");
    assert!(
        kept.is_none(),
        "a calendar-typed parent keeps its own path, got {kept:?}"
    );
}

#[test]
fn a_parent_without_a_raw_subfield_keeps_the_term_walk() {
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping(PARENT, FieldMapping::new(FieldType::Text, None));
    let index = build(PARENT, &[(0, Some("19800101"))], &mapping);
    let ids = all_ids(&index);

    let kept = index
        .range_ordinal_candidates(
            &mapping,
            PARENT,
            &bounds(Bound::Unbounded, Bound::Unbounded),
            &ids,
        )
        .expect("column reads");
    assert!(kept.is_none(), "no column, no certificate, got {kept:?}");
}

#[test]
fn exclusive_and_unbounded_bounds_pick_the_expected_values() {
    let mapping = deces_mapping_raw();
    let index = build(
        PARENT,
        &[
            (0, Some("19800101")),
            (1, Some("19900101")),
            (2, Some("20000101")),
        ],
        &mapping,
    );
    let ids = all_ids(&index);
    let cases = [
        (
            bounds(Bound::Excluded(b"19800101"), Bound::Excluded(b"20000101")),
            vec![1],
        ),
        (
            bounds(Bound::Included(b"19800101"), Bound::Excluded(b"19900101")),
            vec![0],
        ),
        (
            bounds(Bound::Excluded(b"19900101"), Bound::Included(b"20000101")),
            vec![2],
        ),
        (
            bounds(Bound::Included(b"19900102"), Bound::Included(b"19990101")),
            Vec::new(),
        ),
        (
            bounds(Bound::Unbounded, Bound::Included(b"19800101")),
            vec![0],
        ),
    ];
    for (case, expected) in cases {
        let kept = index
            .range_ordinal_candidates(&mapping, PARENT, &case, &ids)
            .expect("column reads")
            .expect("certificate");
        assert_eq!(kept, expected, "bounds {case:?}");
    }
}

#[test]
fn a_spilled_column_answers_like_the_resident_one() {
    let mapping = deces_mapping_raw();
    let values: Vec<(u32, Option<&str>)> = vec![
        (0, Some("20200101")),
        (1, Some("19900101")),
        (2, Some("19800101")),
        (3, Some("20000101")),
        (4, None),
    ];
    let resident = build(PARENT, &values, &mapping);
    let mut spilled = DocumentIndex::new();
    spilled.set_postings_disk_enabled(true);
    for (id, value) in &values {
        match value {
            Some(value) => spilled
                .add_document_with_mapping(*id, [(PARENT, *value)], &mapping)
                .expect("document"),
            None => spilled
                .add_document_with_mapping(*id, [("UNRELATED", "x")], &mapping)
                .expect("document without the field"),
        }
    }
    spilled.finalize_postings();
    let window = bounds(Bound::Included(b"19800101"), Bound::Included(b"20000101"));
    let ids = all_ids(&resident);
    let expected = resident
        .range_ordinal_candidates(&mapping, PARENT, &window, &ids)
        .expect("resident reads")
        .expect("certificate");
    assert_eq!(expected, vec![1, 2, 3], "resident window");
    assert_eq!(
        spilled
            .range_ordinal_candidates(&mapping, PARENT, &window, &all_ids(&spilled))
            .expect("spilled reads")
            .expect("certificate"),
        expected,
        "the spilled column answers identically"
    );
}

#[test]
fn a_cached_map_is_invalidated_when_the_segment_grows_a_second_value() {
    // The map is cached on the column; the fingerprint of the segment
    // lengths that admission depends on must notice a later multi-valued
    // document, or a warmed segment would keep serving a stale admission.
    let mapping = deces_mapping_raw();
    let mut index = DocumentIndex::new();
    index
        .add_documents_with_mapping(vec![(0, vec![(PARENT, "19900101")])], &mapping)
        .expect("first document");
    let window = bounds(Bound::Unbounded, Bound::Unbounded);
    let before = index
        .range_ordinal_candidates(&mapping, PARENT, &window, &all_ids(&index))
        .expect("column reads")
        .expect("certificate before");
    assert_eq!(before, vec![0]);

    index
        .add_documents_with_mapping(
            vec![(1, vec![(PARENT, "19800101"), (PARENT, "19910101")])],
            &mapping,
        )
        .expect("multi-valued document");
    let after = index
        .range_ordinal_candidates(&mapping, PARENT, &window, &all_ids(&index))
        .expect("column reads");
    assert!(
        after.is_none(),
        "the warmed cache must be invalidated by the array value, got {after:?}"
    );
}

#[test]
fn the_map_costs_eight_bytes_per_distinct_value() {
    let mapping = deces_mapping_raw();
    let mut index = DocumentIndex::new();
    let distinct = 1_000_u32;
    let documents: Vec<(u32, [(&str, String); 1])> = (0..distinct)
        .map(|n| (n, [(PARENT, format!("{:08}", 19_000_000 + n))]))
        .collect();
    index
        .add_documents_with_mapping(documents, &mapping)
        .expect("documents");
    index.finalize_postings();

    let maps = index.range_ordinal_maps(&mapping, PARENT);
    assert_eq!(maps.len(), 1, "one segment declares the column");
    let map = maps[0].as_ref().expect("certificate");
    assert_eq!(map.distinct_values(), distinct as usize);
    assert_eq!(
        map.bytes(),
        8 * distinct as usize,
        "code_to_rank + sorted_values, two u32 per distinct value"
    );
    // The design budget: ~0.76 MiB per segment and field at 100 k values.
    assert_eq!(RangeOrdinalMap::bytes_for_distinct_values(100_000), 800_000);
}

/// Review P2: the cached map is resident memory the column pins for an index
/// that answered one restricted `range`, so the column's own accounting must
/// include it — 8 B per distinct value, per segment and field. Without it the
/// memory gauge under-reports by exactly the cache the lot adds.
#[test]
fn the_cached_map_is_counted_in_the_column_memory_bytes() {
    let mapping = deces_mapping_raw();
    let distinct = 1_000_u32;
    let mut index = DocumentIndex::new();
    let documents: Vec<(u32, [(&str, String); 1])> = (0..distinct)
        .map(|n| (n, [(PARENT, format!("{:08}", 19_000_000 + n))]))
        .collect();
    index
        .add_documents_with_mapping(documents, &mapping)
        .expect("documents");
    index.finalize_postings();
    let path = format!("{PARENT}.raw");
    let column_bytes = |index: &DocumentIndex| {
        index
            .subfield_values_map()
            .get(&path)
            .expect("the segment declares the column")
            .memory_bytes()
    };
    let before = column_bytes(&index);
    let maps = index.range_ordinal_maps(&mapping, PARENT);
    let map = maps[0].as_ref().expect("certificate");
    assert_eq!(map.distinct_values(), distinct as usize);
    let after = column_bytes(&index);
    assert_eq!(
        after.saturating_sub(before),
        RangeOrdinalMap::bytes_for_distinct_values(distinct as usize) as u64,
        "the cached map must be counted in the column's resident bytes"
    );
    // Built once: a second certificate walk adds nothing.
    assert!(index.range_ordinal_maps(&mapping, PARENT)[0].is_some());
    assert_eq!(
        column_bytes(&index),
        after,
        "the map is cached, not rebuilt per call"
    );
}
