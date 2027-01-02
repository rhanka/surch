//! Characterization tests for keyword field statistics (S3 audit T2/T3,
//! distinct-values correctif).
//!
//! For norms-less fields, [`DocumentIndex::analyze_document`] emits
//! the cardinal of the per-document distinct-term set (normalized
//! forms; the empty keyword term `""` counted once) — Lucene `DOCS`
//! semantics (`sumTotalTermFreq == Σdf`). `record_doc_len` adds one
//! `doc_count` and that distinct count to `total_terms`, and
//! `field_stats_aggregated` sums both counters across segments;
//! a filtered merge recomputes `total_terms` as Σdf of the surviving
//! terms. Postings are unchanged: duplicated entries are still pushed
//! and keep their occurrence frequency internally. A document without
//! the field creates no entry and counts nowhere. These tests pin the
//! distinct semantics (the pre-correctif occurrence pin was inverted
//! deliberately; see the audit trail below).
//!
//! Audit trail (local notes, not published): `tmp/ANALYSE-S3-STATS-20270102.md`
//! sections B/C (mechanism C1, predicted counts),
//! `tmp/ANALYSE-S3-FEUILLE-20270102.md` section 4 (tests T2/T3), and
//! `tmp/ANALYSE-S3-CORRECTIF-20270102.md` sections B/C/D (normalized-form
//! collision mechanism, distinct-values fix C.1/C.2, test T2b). The
//! corpus is 100% synthetic.
//!
//! A failure here is the signal that the pinned semantics changed,
//! not noise to silence.

use surch_index::document_index::DocumentIndex;
use surch_index::mapping::{FieldMapping, FieldType, IndexMapping};

fn keyword_mapping() -> IndexMapping {
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping("c_raw", FieldMapping::new(FieldType::Keyword, None));
    mapping.set_field_mapping("other", FieldMapping::new(FieldType::Keyword, None));
    mapping
}

fn counts(index: &DocumentIndex, field: &str) -> (u64, u64) {
    let stats = index
        .field_stats_aggregated(field)
        .unwrap_or_else(|| panic!("{field} stats recorded"));
    (stats.doc_count, stats.total_terms)
}

/// Docs exercising every per-document case on `c_raw`:
/// single, duplicated-identical, two distinct, absent, empty, mixed.
fn small_corpus() -> Vec<(u32, Vec<(&'static str, &'static str)>)> {
    vec![
        (0, vec![("c_raw", "v1")]),
        (1, vec![("c_raw", "v1"), ("c_raw", "v1")]),
        (2, vec![("c_raw", "v1"), ("c_raw", "v2")]),
        (3, vec![("other", "x")]),
        (4, vec![("c_raw", "")]),
        (5, vec![("c_raw", "v1"), ("c_raw", "v2"), ("c_raw", "v1")]),
    ]
}

/// T2 at scale (mirrors the audit ratios): 10,000 present documents --
/// 8,100 single-valued, 1,600 two-distinct-values, 300 same-value-twice.
/// Distinct semantics: `total_terms = 8100*1 + 1600*2 + 300*1 = 11600`
/// (`avgdl` 1.16; the 300 literal duplicates collapse in the per-document
/// distinct-term set). Occurrence semantics (pre-correctif) gave 11,900.
#[test]
fn keyword_field_stats_count_distinct_characterization() {
    let mapping = keyword_mapping();
    let mut index = DocumentIndex::new();
    index.set_postings_disk_enabled(false);
    index.set_flush_budget_bytes_override(None);
    index.set_merge_fanin_override(0);

    let mut docs: Vec<(u32, Vec<(&str, &str)>)> = Vec::with_capacity(10_000);
    let mut doc_id = 0u32;
    for _ in 0..8_100 {
        docs.push((doc_id, vec![("c_raw", "v1")]));
        doc_id += 1;
    }
    for _ in 0..1_600 {
        docs.push((doc_id, vec![("c_raw", "v1"), ("c_raw", "v2")]));
        doc_id += 1;
    }
    for _ in 0..300 {
        docs.push((doc_id, vec![("c_raw", "v1"), ("c_raw", "v1")]));
        doc_id += 1;
    }
    index
        .add_documents_with_mapping(docs, &mapping)
        .expect("synthetic corpus indexes");

    let stats = index
        .field_stats_aggregated("c_raw")
        .expect("c_raw stats recorded");
    assert_eq!(stats.doc_count, 10_000);
    assert_eq!(stats.total_terms, 11_600);
    assert_eq!(stats.avg_doc_len(), Some(11_600.0 / 10_000.0));
}

/// T2 discriminants on the small corpus: absent counts nowhere, `""`
/// counts (+1/+1, distinct-set member), duplicates collapse.
/// Expected {5, 7} (avgdl 1.4): occurrence semantics (pre-correctif)
/// would give {5, 9}, excluding the empty value {4, 6}, counting the
/// absent doc doc_count 6.
#[test]
fn keyword_field_stats_absent_and_empty_values_characterization() {
    let mapping = keyword_mapping();
    let mut index = DocumentIndex::new();
    index.set_postings_disk_enabled(false);
    index.set_flush_budget_bytes_override(None);
    index.set_merge_fanin_override(0);

    index
        .add_documents_with_mapping(small_corpus(), &mapping)
        .expect("small corpus indexes");

    let stats = index
        .field_stats_aggregated("c_raw")
        .expect("c_raw stats recorded");
    assert_eq!(stats.doc_count, 5);
    assert_eq!(stats.total_terms, 7);
    assert_eq!(stats.avg_doc_len(), Some(7.0 / 5.0));
    assert_eq!(counts(&index, "c_raw"), (5, 7));
}

/// T3 invariance: the same small corpus must aggregate to {5, 7} as a
/// single segment, flushed per document, and flushed with tiered
/// merges enabled (unfiltered merges sum the counters directly, so
/// the totals cannot depend on when a run fires).
#[test]
fn keyword_field_stats_segmentation_invariance_characterization() {
    let mapping = keyword_mapping();

    // (a) Mono-segment.
    let mut mono = DocumentIndex::new();
    mono.set_postings_disk_enabled(false);
    mono.set_flush_budget_bytes_override(None);
    mono.set_merge_fanin_override(0);
    mono.add_documents_with_mapping(small_corpus(), &mapping)
        .expect("mono-segment corpus indexes");
    assert_eq!(counts(&mono, "c_raw"), (5, 7), "mono-segment");

    // (b) One flush per document, merges disabled: aggregation must
    // sum the per-segment counters to the same totals.
    let mut flushed = DocumentIndex::new();
    flushed.set_postings_disk_enabled(false);
    flushed.set_flush_budget_bytes_override(Some(1));
    flushed.set_merge_fanin_override(0);
    for (doc_id, fields) in small_corpus() {
        flushed
            .add_documents_with_mapping_deferred([(doc_id, fields)], &mapping)
            .expect("deferred add");
        flushed.maybe_flush_by_budget().expect("flush by budget");
    }
    assert!(
        flushed.segment_count() > 1,
        "budget=1 must have sealed several segments, got {}",
        flushed.segment_count()
    );
    assert_eq!(counts(&flushed, "c_raw"), (5, 7), "flush per document");

    // (c) Flushed per document with fan-in 2: tiered merges may fire
    // during the flushes; the aggregated counters stay invariant.
    let mut merged = DocumentIndex::new();
    merged.set_postings_disk_enabled(false);
    merged.set_flush_budget_bytes_override(Some(1));
    merged.set_merge_fanin_override(2);
    for (doc_id, fields) in small_corpus() {
        merged
            .add_documents_with_mapping_deferred([(doc_id, fields)], &mapping)
            .expect("deferred add");
        merged.maybe_flush_by_budget().expect("flush by budget");
    }
    assert_eq!(
        counts(&merged, "c_raw"),
        (5, 7),
        "flush + merges ({} segments)",
        merged.segment_count()
    );
}
