//! CPU lot 6b RED: the reduction of a fuzzy clause's expansions to a doc set
//! is chosen by the work it would do, and every regime returns the set the
//! pre-6b concatenate/sort/dedup reduction returned.
//!
//! The clauses here expand ONE token into four heavily overlapping terms —
//! the measured `fuzziness+rawsort` shape (227 expansions, 6.8 M postings,
//! ~26 ms of `surch_dbg_fuzzy_dedup_us` per request). The oracle is computed
//! from the same rule the fixture writes, never from the index, and the
//! reference is the reduction frozen before 6b
//! ([`super::documents_for_fuzzy_prepared_main_checked`]): unions are equal
//! as sets, ascending and duplicate-free, with and without `within`.

use super::*;
use crate::state::{
    take_union_regimes_for_test, AppState, DocumentWriteOperation, DocumentWriteOutcome,
    DocumentWriteResult,
};
use surch_index::mapping::{FieldMapping, FieldType};
use surch_search::fuzzy::{Fuzziness, FuzzyQueryConfig};

const INDEX: &str = "fuzzy-union";
const DOCS: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Ram,
    Disk,
    MultiSegment,
}

/// `commun` is in 10/11 of the documents, and its three one-edit neighbours
/// in 1/2, 1/3 and 1/5 of them: the expansions of the query `commun` overlap
/// almost entirely, which is exactly the case a concatenate/sort/dedup
/// reduction pays for and a dense bitmap does not.
fn body(id: usize) -> String {
    let mut words: Vec<&str> = Vec::new();
    if !id.is_multiple_of(11) {
        words.push("commun");
    }
    if id.is_multiple_of(2) {
        words.push("commune");
    }
    if id.is_multiple_of(3) {
        words.push("communs");
    }
    if id.is_multiple_of(5) {
        words.push("communa");
    }
    if id % 13 == 1 {
        words.push("quartz");
    }
    words.join(" ")
}

/// The documents holding at least one of the four expansions of `commun` —
/// the oracle, recomputed from [`body`]'s rule.
fn expected_oracle() -> Vec<u32> {
    (0..DOCS)
        .filter(|id| {
            !id.is_multiple_of(11)
                || id.is_multiple_of(2)
                || id.is_multiple_of(3)
                || id.is_multiple_of(5)
        })
        .map(|id| id as u32)
        .collect()
}

fn fixture(layout: Layout) -> AppState {
    let state = AppState::default();
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping("body", FieldMapping::new(FieldType::Text, None));
    state.create_index(INDEX, Some(mapping), json!({}), Default::default());
    state.set_postings_disk_enabled(INDEX, !matches!(layout, Layout::Ram));
    state.set_merge_fanin_override(INDEX, 0);
    state.set_flush_budget_bytes_override(
        INDEX,
        matches!(layout, Layout::MultiSegment).then_some(1),
    );
    let batch = if matches!(layout, Layout::MultiSegment) {
        DOCS.div_ceil(4)
    } else {
        DOCS
    };
    for start in (0..DOCS).step_by(batch) {
        let end = (start + batch).min(DOCS);
        let writes = (start..end)
            .map(|id| DocumentWriteOperation::Index {
                index: INDEX.to_owned(),
                id: format!("doc-{id:05}"),
                source: json!({ "body": body(id) }),
            })
            .collect();
        assert!(
            state
                .apply_document_writes(writes)
                .iter()
                .all(|result| matches!(
                    result,
                    DocumentWriteResult::Applied {
                        outcome: DocumentWriteOutcome::Created,
                        ..
                    }
                )),
            "{layout:?}"
        );
    }
    state.refresh_index(INDEX);
    state
}

fn config() -> FuzzyQueryConfig {
    fuzzy_config(Fuzziness::Edits(1), 0, 50, true)
}

/// The production reduction (the regime-adaptive one).
fn adaptive(state: &AppState, value: &str, require_all: bool, within: Option<&[u32]>) -> Vec<u32> {
    state
        .documents_for_fuzzy_prepared_checked(
            INDEX,
            "body",
            value,
            config(),
            require_all,
            within,
            None,
        )
        .expect("the fixture postings are readable")
        .0
}

/// The reduction frozen before 6b (concatenate, sort, dedup), driven by the
/// same expansions.
fn reference(state: &AppState, value: &str, require_all: bool, within: Option<&[u32]>) -> Vec<u32> {
    state
        .documents_for_fuzzy_prepared_main_checked(
            INDEX,
            "body",
            value,
            config(),
            require_all,
            within,
            None,
        )
        .expect("the fixture postings are readable")
        .0
}

/// A `within` whose ids are `step` apart on the fixture.
fn within_of(step: usize) -> Vec<u32> {
    (0..DOCS).step_by(step).map(|id| id as u32).collect()
}

fn intersect(oracle: &[u32], within: &[u32]) -> Vec<u32> {
    oracle
        .iter()
        .copied()
        .filter(|id| within.binary_search(id).is_ok())
        .collect()
}

/// Heavily overlapping expansions, no `within`: the dense bitmap is taken and
/// returns the oracle, the frozen reduction included.
#[test]
fn dense_union_of_heavily_overlapping_expansions_matches_the_reference() {
    let oracle = expected_oracle();
    for layout in [Layout::Ram, Layout::Disk, Layout::MultiSegment] {
        let state = fixture(layout);
        let before = take_union_regimes_for_test();
        let ids = adaptive(&state, "commun", false, None);
        let after = take_union_regimes_for_test();
        assert_eq!(
            ids,
            reference(&state, "commun", false, None),
            "{layout:?}: the dense union must return the frozen reduction's set"
        );
        assert_eq!(ids, oracle, "{layout:?}: expansion union");
        assert_eq!(
            after.dense_bitmap,
            before.dense_bitmap + 1,
            "{layout:?}: one token, {DOCS} docs and {} postings must take the dense bitmap",
            DOCS
        );
        assert_eq!(after.selective_probe, before.selective_probe, "{layout:?}");
        assert_eq!(after.sorted_merge, before.sorted_merge, "{layout:?}");
    }
}

/// The dense bitmap is restricted to the prior candidates exactly like the
/// per-term reads were.
#[test]
fn dense_union_restricted_to_a_broad_within_matches_the_reference() {
    let oracle = expected_oracle();
    let within = within_of(3);
    let expected = intersect(&oracle, &within);
    assert!(expected.len() > DOCS / 4, "the `within` must stay broad");
    for layout in [Layout::Ram, Layout::Disk, Layout::MultiSegment] {
        let state = fixture(layout);
        let before = take_union_regimes_for_test();
        let ids = adaptive(&state, "commun", false, Some(&within));
        let after = take_union_regimes_for_test();
        assert_eq!(
            ids,
            reference(&state, "commun", false, Some(&within)),
            "{layout:?}: restricted dense union"
        );
        assert_eq!(ids, expected, "{layout:?}: restricted expansion union");
        assert_eq!(
            after.dense_bitmap,
            before.dense_bitmap + 1,
            "{layout:?}: a broad `within` must not move the union off the dense bitmap"
        );
    }
}

/// A small `within` next to expansions that dwarf it keeps the existing
/// selective probes: they walk the candidates and seek, they never decode the
/// whole union.
#[test]
fn a_small_within_next_to_frequent_expansions_keeps_the_selective_probes() {
    let oracle = expected_oracle();
    let within = within_of(DOCS / 64);
    let expected = intersect(&oracle, &within);
    for layout in [Layout::Ram, Layout::Disk, Layout::MultiSegment] {
        let state = fixture(layout);
        let before = take_union_regimes_for_test();
        let ids = adaptive(&state, "commun", false, Some(&within));
        let after = take_union_regimes_for_test();
        assert_eq!(
            ids,
            reference(&state, "commun", false, Some(&within)),
            "{layout:?}: the probe regime must return the same set"
        );
        assert_eq!(ids, expected, "{layout:?}: probed expansion union");
        assert_eq!(
            after.selective_probe,
            before.selective_probe + 1,
            "{layout:?}: {} candidates next to {} postings is the probe regime",
            within.len(),
            DOCS
        );
        assert_eq!(
            after.dense_bitmap, before.dense_bitmap,
            "{layout:?}: a selective `within` must not allocate a dense bitmap"
        );
    }
}

/// Low summed df takes the ordered merge: the same ascending unique set,
/// without concatenating and re-sorting every expansion.
#[test]
fn the_ordered_merge_returns_the_same_set_when_the_dense_path_is_off() {
    let oracle = expected_oracle();
    for layout in [Layout::Ram, Layout::Disk, Layout::MultiSegment] {
        let state = fixture(layout);
        // `u64::MAX` is "never dense": this pins the merge regime on a corpus
        // whose df would otherwise take the bitmap.
        state.set_fuzzy_union_dense_postings_override(INDEX, Some(u64::MAX));
        let before = take_union_regimes_for_test();
        let ids = adaptive(&state, "commun", false, None);
        let after = take_union_regimes_for_test();
        assert_eq!(ids, oracle, "{layout:?}: merged expansion union");
        assert_eq!(
            after.sorted_merge,
            before.sorted_merge + 1,
            "{layout:?}: the merge regime must be the one that ran"
        );
        assert_eq!(after.dense_bitmap, before.dense_bitmap, "{layout:?}");
        // And the same restriction under `within`.
        let within = within_of(5);
        let before = take_union_regimes_for_test();
        assert_eq!(
            adaptive(&state, "commun", false, Some(&within)),
            intersect(&oracle, &within),
            "{layout:?}: merged union restricted to `within`"
        );
        assert_eq!(
            take_union_regimes_for_test().sorted_merge,
            before.sorted_merge + 1,
            "{layout:?}: the merge regime must be the one that ran under `within`"
        );
    }
}

/// The dense bitmap is a temporary buffer of this request: it is reported in
/// `surch_dbg_temp_bytes`, and the four fuzzy step series keep being recorded
/// under `SURCH_PHASE_METRICS=1` (the switch itself is pinned by the Lot 0b
/// tests).
#[tokio::test]
async fn the_dense_union_reports_its_bitmap_and_keeps_the_fuzzy_steps() {
    let state = fixture(Layout::Ram).for_phase_metrics(true);
    let indices = [INDEX.to_owned()];
    let request = parse_search_request(
        &json!({
            "size": 10,
            "track_total_hits": true,
            "query": {"match": {"body": {"query": "commun", "fuzziness": 1, "operator": "or"}}},
        })
        .to_string(),
    )
    .expect("valid");
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let response =
        metrics::with_local_recorder(&recorder, || run_search(&state, &indices, &request));
    let scrape = handle.render();
    // One bitmap over `max_doc` slots: at least `max_doc / 8` bytes.
    let bitmap_bytes = (DOCS as f64) / 8.0;
    let peak = scrape
        .lines()
        .find_map(|line| {
            let (series, value) = line.rsplit_once(' ')?;
            (series.starts_with("surch_dbg_temp_bytes_sum")).then(|| value.parse::<f64>().ok())?
        })
        .unwrap_or_else(|| panic!("the dense union must report a temporary buffer: {scrape}"));
    assert!(
        peak >= bitmap_bytes,
        "the dense bitmap ({bitmap_bytes} B) must be part of the peak ({peak} B)"
    );
    for series in [
        "surch_dbg_fuzzy_postings_union_us",
        "surch_dbg_fuzzy_dedup_us",
    ] {
        assert!(
            scrape.contains(series),
            "{series} must still be recorded by the dense regime: {scrape}"
        );
    }
    assert_eq!(
        response.hits.total.expect("tracked total").value,
        expected_oracle().len() as u64
    );
}
