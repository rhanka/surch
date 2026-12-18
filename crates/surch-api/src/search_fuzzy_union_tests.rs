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
    DocumentWriteResult, UnionScratch,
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
    // A second, disjoint token family: `garnet` expands to `garnot`, never to
    // a `commun` term, so a two-token clause has an OR and an AND that differ.
    if id.is_multiple_of(4) {
        words.push("garnet");
    }
    if id.is_multiple_of(6) {
        words.push("garnot");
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

/// The documents holding an expansion of `garnet` (`garnet` or its one-edit
/// neighbour `garnot`) — the oracle of the second token.
fn garnet_oracle() -> Vec<u32> {
    (0..DOCS)
        .filter(|id| id.is_multiple_of(4) || id.is_multiple_of(6))
        .map(|id| id as u32)
        .collect()
}

/// `a ∪ b` of two ascending id lists, computed without the code under test.
fn oracle_union(left: &[u32], right: &[u32]) -> Vec<u32> {
    let mut ids: Vec<u32> = left.iter().chain(right).copied().collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// `a ∩ b` of two ascending id lists, computed without the code under test.
fn oracle_intersection(left: &[u32], right: &[u32]) -> Vec<u32> {
    left.iter()
        .copied()
        .filter(|id| right.binary_search(id).is_ok())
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
    state.refresh_index(INDEX).unwrap();
    state
}

fn config() -> FuzzyQueryConfig {
    fuzzy_config(Fuzziness::Edits(1), 0, 50, true)
}

/// The production reduction (the regime-adaptive one), on a scratch of its
/// own — one clause, one search.
fn adaptive(state: &AppState, value: &str, require_all: bool, within: Option<&[u32]>) -> Vec<u32> {
    let mut scratch = UnionScratch::default();
    adaptive_on(state, value, require_all, within, &mut scratch)
}

/// The production reduction on the SEARCH's scratch: several calls through the
/// same one are the fuzzy clauses of one request (CPU lot 6b.4).
fn adaptive_on(
    state: &AppState,
    value: &str,
    require_all: bool,
    within: Option<&[u32]>,
    scratch: &mut UnionScratch,
) -> Vec<u32> {
    state
        .documents_for_fuzzy_prepared_checked(
            INDEX,
            "body",
            value,
            config(),
            require_all,
            within,
            None,
            scratch,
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
        assert_eq!(after.sparse_append, before.sparse_append, "{layout:?}");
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

/// Low summed df takes the sparse append: the same ascending unique set, and
/// every posting handed to the accumulator exactly once — the work invariant
/// CPU lot 6b.3 restored (a per-block merge multiplied it by the block count).
#[test]
fn the_sparse_append_returns_the_same_set_when_the_dense_path_is_off() {
    let oracle = expected_oracle();
    let postings = postings_expected();
    for layout in [Layout::Ram, Layout::Disk, Layout::MultiSegment] {
        let state = fixture(layout);
        // The dense regime first: it visits the same blocks, so it pins the
        // run sequence the sparse regime must be fed with.
        take_union_regimes_for_test();
        assert_eq!(
            adaptive(&state, "commun", false, None),
            oracle,
            "{layout:?}"
        );
        let dense = take_union_regimes_for_test();
        assert_eq!(
            dense.postings, postings,
            "{layout:?}: the bitmap is fed every posting once"
        );
        // `u64::MAX` is "never dense": this pins the sparse regime on a corpus
        // whose df would otherwise take the bitmap.
        state.set_fuzzy_union_dense_postings_override(INDEX, Some(u64::MAX));
        let ids = adaptive(&state, "commun", false, None);
        let sparse = take_union_regimes_for_test();
        assert_eq!(ids, oracle, "{layout:?}: appended expansion union");
        assert_eq!(sparse.sparse_append, 1, "{layout:?}: the sparse regime ran");
        assert_eq!(sparse.dense_bitmap, 0, "{layout:?}");
        assert_eq!(
            sparse.postings, postings,
            "{layout:?}: every posting appended once, never once per block"
        );
        assert_eq!(
            sparse.runs, dense.runs,
            "{layout:?}: one run per block the visitor emits, no re-feed"
        );
        assert!(
            sparse.sorted <= sparse.postings,
            "{layout:?}: at most one sort of the token's own ids ({} sorted for {} postings)",
            sparse.sorted,
            sparse.postings
        );
        // And the same restriction under `within`: one pass over the union and
        // the candidates, never a candidate cursor restarted per block.
        let within = within_of(5);
        take_union_regimes_for_test();
        assert_eq!(
            adaptive(&state, "commun", false, Some(&within)),
            intersect(&oracle, &within),
            "{layout:?}: appended union restricted to `within`"
        );
        let restricted = take_union_regimes_for_test();
        assert_eq!(
            restricted.sparse_append, 1,
            "{layout:?}: the sparse regime must be the one that ran under `within`"
        );
        assert!(
            restricted.scanned <= restricted.postings + within.len() as u64,
            "{layout:?}: the `within` restriction is one pass ({} scanned), not one per block",
            restricted.scanned
        );
    }
}

/// The postings the expansions of `commun` hold on the fixture, recomputed
/// from [`body`]'s rule: `commun` (not a multiple of 11), `commune` (2),
/// `communs` (3), `communa` (5) — what every regime must hand its accumulator,
/// once each.
fn postings_expected() -> u64 {
    (0..DOCS)
        .map(|id| {
            u64::from(!id.is_multiple_of(11))
                + u64::from(id.is_multiple_of(2))
                + u64::from(id.is_multiple_of(3))
                + u64::from(id.is_multiple_of(5))
        })
        .sum()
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

// ---------------------------------------------------------------------------
// Lot 6b.2: several tokens per clause — OR or AND between them, in bitmap
// space, at most two accumulation bitmaps at once.
// ---------------------------------------------------------------------------

/// Two dense tokens: one bitmap per token, one word-wise combination, and the
/// same union/intersection as the frozen reduction.
#[test]
fn two_dense_tokens_combine_on_bitmaps_under_both_operators() {
    let commun = expected_oracle();
    let garnet = garnet_oracle();
    let or_expected = oracle_union(&commun, &garnet);
    let and_expected = oracle_intersection(&commun, &garnet);
    assert!(
        and_expected.len() < or_expected.len(),
        "the two token families must not collapse: {} vs {}",
        and_expected.len(),
        or_expected.len()
    );
    for layout in [Layout::Ram, Layout::Disk, Layout::MultiSegment] {
        let state = fixture(layout);
        for (require_all, expected) in [(false, &or_expected), (true, &and_expected)] {
            let before = take_union_regimes_for_test();
            let ids = adaptive(&state, "commun garnet", require_all, None);
            let counts = take_union_regimes_for_test();
            assert_eq!(
                ids,
                reference(&state, "commun garnet", require_all, None),
                "{layout:?}: require_all={require_all} must match the frozen reduction"
            );
            assert_eq!(
                &ids, expected,
                "{layout:?}: require_all={require_all} oracle"
            );
            assert_eq!(
                counts.dense_bitmap,
                before.dense_bitmap + 2,
                "{layout:?}: one accumulation bitmap per dense token"
            );
            assert_eq!(
                counts.dense_combinations,
                before.dense_combinations + 1,
                "{layout:?}: the two tokens must be combined in bitmap words"
            );
        }
    }
}

/// A clause whose two tokens take DIFFERENT regimes — the dense bitmap for
/// `commun`, the sparse append for the rarer `garnet` — folds through the mixed
/// arms whatever the token order, and returns the frozen reduction's set.
#[test]
fn a_dense_and_a_sparse_token_fold_in_either_order() {
    let or_expected = oracle_union(&expected_oracle(), &garnet_oracle());
    let and_expected = oracle_intersection(&expected_oracle(), &garnet_oracle());
    assert!(!and_expected.is_empty(), "the conjunction must keep hits");
    for layout in [Layout::Ram, Layout::Disk, Layout::MultiSegment] {
        let state = fixture(layout);
        // A threshold between the two summed dfs (`commun` 7 956, `garnet`
        // 1 707): the frequent family stays on the bitmap, the rare one falls
        // back to the sparse append.
        state.set_fuzzy_union_dense_postings_override(INDEX, Some(4_000));
        for (value, require_all, expected) in [
            ("commun garnet", false, &or_expected),
            ("commun garnet", true, &and_expected),
            ("garnet commun", false, &or_expected),
            ("garnet commun", true, &and_expected),
        ] {
            let before = take_union_regimes_for_test();
            let ids = adaptive(&state, value, require_all, None);
            let counts = take_union_regimes_for_test();
            assert_eq!(
                ids,
                reference(&state, value, require_all, None),
                "{layout:?}: `{value}` require_all={require_all} must match the frozen reduction"
            );
            assert_eq!(&ids, expected, "{layout:?}: `{value}` oracle");
            assert_eq!(
                (
                    counts.dense_bitmap - before.dense_bitmap,
                    counts.sparse_append - before.sparse_append
                ),
                (1, 1),
                "{layout:?}: `{value}` is one dense and one sparse token"
            );
            assert_eq!(
                counts.dense_combinations, before.dense_combinations,
                "{layout:?}: mixed shapes never combine word by word"
            );
        }
    }
}

/// An empty expansion set is the empty set: OR keeps the other token's docs,
/// AND empties the clause (and stops the walk there).
#[test]
fn an_absent_token_leaves_the_union_and_empties_the_conjunction() {
    let oracle = expected_oracle();
    for layout in [Layout::Ram, Layout::Disk, Layout::MultiSegment] {
        let state = fixture(layout);
        // Nothing in the corpus is one edit away from `zzzzzz`.
        assert_eq!(
            adaptive(&state, "commun zzzzzz", false, None),
            oracle,
            "{layout:?}: OR with an empty token"
        );
        assert_eq!(
            reference(&state, "commun zzzzzz", false, None),
            oracle,
            "{layout:?}: the reference agrees on the OR"
        );
        assert!(
            adaptive(&state, "commun zzzzzz", true, None).is_empty(),
            "{layout:?}: AND with an empty token must be empty"
        );
        assert!(
            reference(&state, "commun zzzzzz", true, None).is_empty(),
            "{layout:?}: the reference agrees on the AND"
        );
    }
}

/// The same token twice is the same set under both operators — never a
/// duplicated member, never an empty conjunction.
#[test]
fn a_repeated_token_is_the_same_set_under_both_operators() {
    let oracle = expected_oracle();
    for layout in [Layout::Ram, Layout::Disk, Layout::MultiSegment] {
        let state = fixture(layout);
        let before = take_union_regimes_for_test();
        assert_eq!(
            adaptive(&state, "commun commun", false, None),
            oracle,
            "{layout:?}: OR of a token with itself"
        );
        assert_eq!(
            adaptive(&state, "commun commun", true, None),
            oracle,
            "{layout:?}: AND of a token with itself"
        );
        let counts = take_union_regimes_for_test();
        assert_eq!(
            counts.dense_bitmap,
            before.dense_bitmap + 4,
            "{layout:?}: two clauses of two tokens, each on a bitmap"
        );
        assert_eq!(
            counts.dense_combinations,
            before.dense_combinations + 2,
            "{layout:?}: one combination per clause"
        );
    }
}

/// A rare `within` next to two frequent token families keeps the selective
/// probes for both tokens, and restricts both.
#[test]
fn a_rare_within_restricts_every_token_of_the_clause() {
    let commun = expected_oracle();
    let garnet = garnet_oracle();
    let within = within_of(DOCS / 32);
    let or_expected = oracle_intersection(&oracle_union(&commun, &garnet), &within);
    let and_expected = oracle_intersection(&oracle_intersection(&commun, &garnet), &within);
    assert!(!and_expected.is_empty(), "the rare `within` must keep hits");
    for layout in [Layout::Ram, Layout::Disk, Layout::MultiSegment] {
        let state = fixture(layout);
        for (require_all, expected) in [(false, &or_expected), (true, &and_expected)] {
            let before = take_union_regimes_for_test();
            let ids = adaptive(&state, "commun garnet", require_all, Some(&within));
            let counts = take_union_regimes_for_test();
            assert_eq!(
                ids,
                reference(&state, "commun garnet", require_all, Some(&within)),
                "{layout:?}: require_all={require_all}, rare `within`"
            );
            assert_eq!(
                &ids, expected,
                "{layout:?}: require_all={require_all}, rare `within` oracle"
            );
            assert_eq!(
                counts.selective_probe,
                before.selective_probe + 2,
                "{layout:?}: {} candidates next to two frequent families probe both",
                within.len()
            );
            assert_eq!(counts.dense_bitmap, before.dense_bitmap, "{layout:?}");
        }
    }
}

/// `minimum_should_match` counts the two `should` clauses, never the
/// expansions of one token: `2` needs BOTH families, not two expansions.
#[tokio::test]
async fn minimum_should_match_counts_clauses_not_expansions() {
    let state = fixture(Layout::Ram);
    let indices = [INDEX.to_owned()];
    let commun = expected_oracle();
    let garnet = garnet_oracle();
    let union = oracle_union(&commun, &garnet);
    let intersection = oracle_intersection(&commun, &garnet);
    assert!(
        intersection.len() < union.len(),
        "the two totals must differ"
    );
    let body = |minimum_should_match: u32| {
        json!({
            "size": 0,
            "track_total_hits": true,
            "query": {"bool": {
                "should": [
                    {"match": {"body": {"query": "commun", "fuzziness": 1}}},
                    {"match": {"body": {"query": "garnet", "fuzziness": 1}}}
                ],
                "minimum_should_match": minimum_should_match
            }}
        })
    };
    let total = |minimum_should_match: u32| {
        let request = parse_search_request(&body(minimum_should_match).to_string())
            .expect("the request is valid");
        run_search(&state, &indices, &request)
            .hits
            .total
            .expect("tracked total")
            .value
    };
    assert_eq!(
        total(1),
        union.len() as u64,
        "one should clause matches: either family"
    );
    assert_eq!(
        total(2),
        intersection.len() as u64,
        "two should clauses match: both families, not two expansions of one"
    );
}

// ---------------------------------------------------------------------------
// CPU lot 6b.4: below the dense threshold, no N-sized temporary.
//
// The measured mixed sample (`fuzziness+prefix(+rawsort)(+deep)`, 28.9 M docs)
// summed 434 024 postings, `max_doc / 66`, and lot 6b.3's threshold
// (`max_doc / 512`) sent it to a dense bitmap anyway: 3 615 000 bytes of
// `surch_dbg_temp_bytes` where 6a reported 71 100, 14 535 µs of
// `surch_dbg_fuzzy_dedup_us` for the walk, and +13 ms of CPU on the request.
// The clause below is that shape at its own scale: 66 postings over 8 192
// documents, `max_doc / 124`, and the design's `max_doc / 32` threshold.
// ---------------------------------------------------------------------------

const RARE_DOCS: usize = 8192;
/// The four one-edit neighbours of `quasar` on [`rare_fixture`], each in one
/// document out of its modulus.
const RARE_TERMS: [usize; 4] = [251, 503, 701, 1103];

fn rare_body(id: usize) -> String {
    let mut words: Vec<&str> = Vec::new();
    for (term, modulus) in ["quasar", "quasars", "quasaf", "quasarz"]
        .into_iter()
        .zip(RARE_TERMS)
    {
        if id.is_multiple_of(modulus) {
            words.push(term);
        }
    }
    if words.is_empty() {
        words.push("filler");
    }
    words.join(" ")
}

/// The postings the expansions of `quasar` hold on [`rare_fixture`],
/// recomputed from [`rare_body`]'s rule.
fn rare_postings() -> u64 {
    RARE_TERMS
        .iter()
        .map(|modulus| {
            (0..RARE_DOCS)
                .filter(|id| id.is_multiple_of(*modulus))
                .count() as u64
        })
        .sum()
}

/// The documents holding at least one expansion of `quasar`.
fn rare_oracle() -> Vec<u32> {
    (0..RARE_DOCS)
        .filter(|id| RARE_TERMS.iter().any(|modulus| id.is_multiple_of(*modulus)))
        .map(|id| id as u32)
        .collect()
}

/// A corpus whose fuzzy clause stays BELOW the dense threshold — the shape the
/// mixed sample must serve without a bitmap — plus the `bucket` keyword field
/// a `prefix` clause restricts it with.
fn rare_fixture() -> AppState {
    let state = AppState::default();
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping("body", FieldMapping::new(FieldType::Text, None));
    mapping.set_field_mapping("bucket", FieldMapping::new(FieldType::Keyword, None));
    state.create_index(INDEX, Some(mapping), json!({}), Default::default());
    state.set_merge_fanin_override(INDEX, 0);
    let writes = (0..RARE_DOCS)
        .map(|id| DocumentWriteOperation::Index {
            index: INDEX.to_owned(),
            id: format!("rare-{id:05}"),
            source: json!({ "body": rare_body(id), "bucket": format!("b{}", id % 8) }),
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
        "the rare fixture indexes"
    );
    state.refresh_index(INDEX).unwrap();
    state
}

/// The peak temporary buffer the answering path reported.
fn peak_temp_bytes(scrape: &str) -> Option<f64> {
    scrape.lines().find_map(|line| {
        let (series, value) = line.rsplit_once(' ')?;
        (series.starts_with("surch_dbg_temp_bytes_sum")).then(|| value.parse::<f64>().ok())?
    })
}

/// Below the threshold the clause is `6a`'s work — one appended id vector and
/// one sort — and NOTHING proportional to `max_doc` is materialised.
#[test]
fn a_below_threshold_fuzzy_clause_materialises_no_dense_bitmap() {
    let state = rare_fixture();
    let postings = rare_postings();
    assert!(
        postings < (RARE_DOCS as u64) / 32,
        "the fixture sums {postings} postings, under the design's {}/32 threshold",
        RARE_DOCS
    );
    let mut scratch = UnionScratch::default();
    take_union_regimes_for_test();
    let ids = adaptive_on(&state, "quasar", false, None, &mut scratch);
    let counts = take_union_regimes_for_test();
    assert_eq!(ids, rare_oracle(), "the expansion union");
    assert_eq!(
        ids,
        reference(&state, "quasar", false, None),
        "the frozen reduction's set"
    );
    assert_eq!(
        counts.sparse_append, 1,
        "the sparse append served the token"
    );
    assert_eq!(
        counts.dense_bitmap, 0,
        "below the threshold no token takes the bitmap"
    );
    assert_eq!(
        counts.dense_bitmap_bytes, 0,
        "no max_doc / 8 temporary: the counter a dense clause raises"
    );
    assert_eq!(counts.dense_bitmap_allocations, 0, "nothing was allocated");
    assert_eq!(counts.postings, postings, "every posting appended once");
}

/// The prefix shape of the mixed sample: the fuzzy clause is resolved behind a
/// `within` of prior candidates, which must not move it onto the bitmap either.
#[test]
fn a_prefix_within_does_not_move_a_below_threshold_clause_onto_the_bitmap() {
    let state = rare_fixture();
    let oracle = rare_oracle();
    // The `prefix` clause of the measured shape: 1 024 candidates for the
    // fuzzy clause to restrict to.
    let within: Vec<u32> = (0..RARE_DOCS)
        .filter(|id| id % 8 == 1)
        .map(|id| id as u32)
        .collect();
    let expected = intersect(&oracle, &within);
    assert!(!expected.is_empty(), "the prefix must keep candidates");
    let mut scratch = UnionScratch::default();
    take_union_regimes_for_test();
    let ids = adaptive_on(&state, "quasar", false, Some(&within), &mut scratch);
    let counts = take_union_regimes_for_test();
    assert_eq!(ids, expected, "the restricted expansion union");
    assert_eq!(
        ids,
        reference(&state, "quasar", false, Some(&within)),
        "the frozen reduction's set"
    );
    assert_eq!(
        counts.sparse_append, 1,
        "66 postings are cheaper than 1 024 seeks: the append, not the probes"
    );
    assert_eq!(counts.dense_bitmap, 0, "and never the bitmap");
    assert_eq!(
        counts.dense_bitmap_bytes, 0,
        "a below-threshold clause allocates nothing proportional to max_doc"
    );
}

/// The two dense bitmaps of ONE search are the search's, not the token's: a
/// second clause reuses the allocation the first one handed back, whatever the
/// number of tokens.
#[test]
fn a_search_allocates_its_dense_bitmaps_once() {
    let state = fixture(Layout::Ram);
    let oracle = expected_oracle();
    let mut scratch = UnionScratch::default();
    let bitmap_bytes = (DOCS as u64) / 8;
    take_union_regimes_for_test();
    // Two clauses of one token, then a clause of two tokens — four dense
    // tokens, three clauses, one search.
    assert_eq!(
        adaptive_on(&state, "commun", false, None, &mut scratch),
        oracle,
        "first clause"
    );
    assert_eq!(
        adaptive_on(&state, "commun", false, None, &mut scratch),
        oracle,
        "second clause"
    );
    let oracle_two = oracle_union(&oracle, &garnet_oracle());
    assert_eq!(
        adaptive_on(&state, "commun garnet", false, None, &mut scratch),
        oracle_two,
        "third clause, two tokens"
    );
    let counts = take_union_regimes_for_test();
    assert_eq!(counts.dense_bitmap, 4, "four dense tokens");
    assert_eq!(
        counts.dense_bitmap_allocations, 2,
        "at most the two bitmaps a fold can hold are ever allocated"
    );
    assert_eq!(
        counts.dense_bitmap_bytes, bitmap_bytes,
        "the recycled bitmap keeps the width of the range ({bitmap_bytes} B)"
    );
}

/// What the conductor measured, through the counter it measured: a
/// below-threshold search reports no `max_doc / 8` buffer, and the same search
/// with the regime forced dense reports exactly that buffer — so the assertion
/// above is not vacuous.
#[tokio::test]
async fn a_below_threshold_search_reports_no_n_sized_temporary() {
    let bitmap_bytes = (RARE_DOCS as f64) / 8.0;
    let body = json!({
        "size": 10,
        "track_total_hits": true,
        "query": {"match": {"body": {"query": "quasar", "fuzziness": 1, "operator": "or"}}},
    });
    let request = parse_search_request(&body.to_string()).expect("valid");
    let indices = [INDEX.to_owned()];
    let scrape = |state: &AppState| {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let response =
            metrics::with_local_recorder(&recorder, || run_search(state, &indices, &request));
        (handle.render(), response)
    };

    let state = rare_fixture().for_phase_metrics(true);
    let (sparse_scrape, response) = scrape(&state);
    let peak = peak_temp_bytes(&sparse_scrape)
        .unwrap_or_else(|| panic!("the search must report a temporary: {sparse_scrape}"));
    assert!(
        peak > 0.0,
        "the appended id vector is a temporary of this request: {sparse_scrape}"
    );
    assert!(
        peak < bitmap_bytes,
        "a {bitmap_bytes} B bitmap over {RARE_DOCS} slots must not be materialised: peak {peak} B"
    );
    assert_eq!(
        response.hits.total.expect("tracked total").value,
        rare_oracle().len() as u64
    );

    // The same clause, forced dense: the buffer the counter looks for.
    state.set_fuzzy_union_dense_postings_override(INDEX, Some(1));
    let (dense_scrape, _) = scrape(&state);
    let peak = peak_temp_bytes(&dense_scrape)
        .unwrap_or_else(|| panic!("the dense search must report a temporary: {dense_scrape}"));
    assert!(
        peak >= bitmap_bytes,
        "the dense regime's bitmap is {bitmap_bytes} B: peak {peak} B"
    );
}
