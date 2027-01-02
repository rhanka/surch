//! Integration tests for the distinct-values field-stats recompute
//! (`recompute_distinct_field_stats`, S3 window tooling).
//!
//! A synthetic index is persisted with a tombstoned document whose
//! statistics are still counted in the persisted segment counters (the
//! same shape an occurrence-era segment presents: persisted totals that
//! no longer match the live postings). The recompute must rewrite
//! `total_terms` to the live Σdf, preserve `doc_count`, leave every
//! other field untouched, be a no-op under `--dry-run` semantics, be
//! idempotent, and refuse fields outside the keyword/no-norms guard.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use surch_index::document_index::{
    recompute_distinct_field_stats, DistinctStatsError, DocumentIndex, PersistedSegment,
    SegmentPersistCache,
};
use surch_index::mapping::{AnalyzerName, FieldMapping, FieldType, IndexMapping};
use surch_store::persist::{atomic_replace_framed, FramedReader};

fn scratch(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "surch-recompute-{}-{tag}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn entries(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(field, value)| ((*field).to_owned(), (*value).to_owned()))
        .collect()
}

fn mapping() -> IndexMapping {
    let mut subfields = BTreeMap::new();
    subfields.insert(
        "raw".to_owned(),
        FieldMapping::new(FieldType::Keyword, None).with_normalizer(Some(AnalyzerName::Norm)),
    );
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping("c_raw", FieldMapping::new(FieldType::Keyword, None));
    mapping.set_field_mapping(
        "CODE",
        FieldMapping::with_norms(FieldType::Keyword, None, Some(true)),
    );
    mapping.set_field_mapping("title", FieldMapping::new(FieldType::Text, None));
    mapping.set_field_mapping(
        "COMMUNE",
        FieldMapping::new(FieldType::Text, Some(AnalyzerName::Norm)).with_subfields(subfields),
    );
    mapping.set_field_mapping("ghost", FieldMapping::new(FieldType::Keyword, None));
    mapping
}

fn persist_index(dir: &Path, mapping: &IndexMapping) -> (Vec<PersistedSegment>, u64) {
    let mut index = DocumentIndex::new();
    index.set_postings_disk_enabled(false);
    index.set_flush_budget_bytes_override(None);
    index.set_merge_fanin_override(0);
    let docs = vec![
        (
            0,
            entries(&[
                ("c_raw", "v1"),
                ("COMMUNE", "Nordville"),
                ("CODE", "a1"),
                ("title", "hello world"),
            ]),
        ),
        (
            1,
            entries(&[("c_raw", "v1"), ("c_raw", "v1"), ("COMMUNE", "Alpha-Ville")]),
        ),
        (2, entries(&[("c_raw", "v1"), ("c_raw", "v2")])),
        (3, entries(&[("c_raw", "v2"), ("COMMUNE", "Lille-Exemple")])),
        (4, entries(&[("title", "onlytitle")])),
    ];
    index
        .add_documents_with_mapping(docs, mapping)
        .expect("synthetic corpus indexes");
    index.tombstone_docs(&[3]);
    index
        .materialize_terms_and_finalize_postings()
        .expect("index seals");
    let mut next = 1u64;
    let (segments, _) = index
        .persist_segments(dir, &SegmentPersistCache::default(), &mut next)
        .expect("persist segments");
    atomic_replace_framed(dir, "STATE", *b"TIDX", 1, |out| {
        index.encode_index_state(out)
    })
    .expect("write STATE");
    (segments, next)
}

fn reopen(dir: &Path, segments: &[PersistedSegment]) -> DocumentIndex {
    let mut state = FramedReader::open(&dir.join("STATE"), *b"TIDX", 1).expect("STATE opens");
    let (index, _) = DocumentIndex::open_persisted(dir, segments, &mut state).expect("reopen");
    state.finish().expect("STATE fully read");
    index
}

fn counts(index: &DocumentIndex, field: &str) -> (u64, u64) {
    let stats = index
        .field_stats_aggregated(field)
        .unwrap_or_else(|| panic!("{field} stats recorded"));
    (stats.doc_count, stats.total_terms)
}

fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(dir).expect("read dir") {
        let entry = entry.expect("dir entry");
        if entry.path().is_file() {
            files.insert(
                entry.file_name().to_string_lossy().into_owned(),
                std::fs::read(entry.path()).expect("read file"),
            );
        }
    }
    files
}

#[test]
fn recompute_rewrites_totals_to_live_distinct_df_and_preserves_doc_count() {
    let dir = scratch("live-df");
    let mapping = mapping();
    let (segments, mut next) = persist_index(&dir, &mapping);
    assert_eq!(segments.len(), 1);
    assert_eq!(next, 2);

    let before = reopen(&dir, &segments);
    // Persisted counters still include the tombstoned document 3:
    // c_raw {doc_count 4, total 1+1+2+1=5}, COMMUNE.raw {3, 3}.
    assert_eq!(counts(&before, "c_raw"), (4, 5));
    assert_eq!(counts(&before, "COMMUNE.raw"), (3, 3));
    let code_before = counts(&before, "CODE");
    let title_before = counts(&before, "title");

    // Dry run: report only — descriptors and every file byte unchanged,
    // no file ids consumed.
    let files_before = snapshot(&dir);
    let fields = vec!["c_raw".to_owned()];
    let (dry_segments, dry_report) =
        recompute_distinct_field_stats(&dir, &segments, &mapping, &fields, &mut next, true)
            .expect("dry run succeeds");
    assert_eq!(dry_segments, segments);
    assert_eq!(next, 2, "dry run consumes no file ids");
    assert!(dry_report.dry_run);
    let dry_field = &dry_report.fields[0];
    assert_eq!(
        (
            dry_field.old_total_terms,
            dry_field.new_total_terms,
            dry_field.doc_count,
            dry_field.distinct_terms_scanned
        ),
        (5, 4, 4, 2)
    );
    assert!(!dry_field.segments[0].rewritten);
    assert_eq!(snapshot(&dir), files_before, "dry run writes nothing");

    // Real run: total drops the dead document's distinct term, doc_count
    // is preserved, postings/subfields descriptors are reused verbatim.
    let (updated, report) =
        recompute_distinct_field_stats(&dir, &segments, &mapping, &fields, &mut next, false)
            .expect("recompute succeeds");
    assert_eq!(next, 3, "one rewritten segment consumes one id");
    assert!(report.fields[0].segments[0].rewritten);
    assert_eq!(updated[0].postings, segments[0].postings);
    assert_eq!(updated[0].subfields, segments[0].subfields);
    assert_ne!(updated[0].meta, segments[0].meta);
    assert!(
        dir.join(&segments[0].meta.name).exists(),
        "old file stays until commit"
    );

    let after = reopen(&dir, &updated);
    assert_eq!(
        counts(&after, "c_raw"),
        (4, 4),
        "live Σdf, doc_count preserved"
    );
    assert_eq!(
        counts(&after, "CODE"),
        code_before,
        "untargeted field untouched"
    );
    assert_eq!(
        counts(&after, "title"),
        title_before,
        "untargeted field untouched"
    );

    // Idempotent: a second pass produces the same descriptors and files.
    let files_after_first = snapshot(&dir);
    let (again, report2) =
        recompute_distinct_field_stats(&dir, &updated, &mapping, &fields, &mut next, false)
            .expect("second run succeeds");
    assert_eq!(again, updated);
    assert_eq!(next, 3, "idempotent run consumes no ids");
    assert_eq!(report2.fields[0].old_total_terms, 4);
    assert!(!report2.fields[0].segments[0].rewritten);
    assert_eq!(snapshot(&dir), files_after_first);

    // The keyword sub-field path passes the same guard and recomputes.
    let sub_fields = vec!["COMMUNE.raw".to_owned()];
    let (updated2, report3) =
        recompute_distinct_field_stats(&dir, &updated, &mapping, &sub_fields, &mut next, false)
            .expect("sub-field recompute succeeds");
    assert_eq!(
        (
            report3.fields[0].old_total_terms,
            report3.fields[0].new_total_terms,
            report3.fields[0].doc_count
        ),
        (3, 2, 3)
    );
    let after_sub = reopen(&dir, &updated2);
    assert_eq!(counts(&after_sub, "COMMUNE.raw"), (3, 2));
    assert_eq!(
        counts(&after_sub, "c_raw"),
        (4, 4),
        "earlier rewrite survives"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn recompute_refuses_fields_outside_the_guard_without_writing() {
    let dir = scratch("guard");
    let mapping = mapping();
    let (segments, mut next) = persist_index(&dir, &mapping);
    let files_before = snapshot(&dir);

    let refusal = |fields: &[&str]| {
        let fields: Vec<String> = fields.iter().map(|f| (*f).to_owned()).collect();
        recompute_distinct_field_stats(&dir, &segments, &mapping, &fields, &mut next, false)
            .expect_err("guard must refuse")
    };

    assert!(
        matches!(refusal(&["nope"]), DistinctStatsError::UnknownField(ref f) if f == "nope"),
        "unknown field is refused by name"
    );
    assert!(
        matches!(refusal(&["title"]), DistinctStatsError::OutOfGuard { field, .. } if field == "title"),
        "text field is refused"
    );
    assert!(
        matches!(refusal(&["COMMUNE"]), DistinctStatsError::OutOfGuard { .. }),
        "text parent is refused (its .raw sub-field is the target)"
    );
    assert!(
        matches!(refusal(&["CODE"]), DistinctStatsError::OutOfGuard { field, .. } if field == "CODE"),
        "keyword with norms enabled is refused"
    );
    assert!(
        matches!(refusal(&["ghost"]), DistinctStatsError::NoStatsRecorded(ref f) if f == "ghost"),
        "mapped but never-indexed field is refused"
    );
    // All-or-nothing validation: a mixed list refuses before any write.
    assert!(matches!(
        refusal(&["c_raw", "title"]),
        DistinctStatsError::OutOfGuard { .. }
    ));

    assert_eq!(snapshot(&dir), files_before, "refusals write nothing");
    assert_eq!(next, 2, "refusals consume no ids");
    std::fs::remove_dir_all(&dir).ok();
}
