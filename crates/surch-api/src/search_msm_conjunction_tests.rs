//! CPU lot 7 RED: a `bool` whose `should` clauses are ALL required
//! (`minimum_should_match == should.len()`) is a plain conjunction, so its
//! clauses join the eager cost-ordered candidate pool of
//! [`super::bool_generic_candidates`] instead of being resolved one after the
//! other against the same `within`: the cheapest clause materialises first,
//! every later clause resolves with `within = running`, and the expensive
//! fuzzy side therefore reaches lot 6b's selective probes as soon as the cheap
//! side is small.
//!
//! Nothing here is allowed to change observably. Intersection is commutative,
//! so the matched set, the `total`, the hit order and the `_score` bits must
//! equal the pre-lot resolution, which this file drives three times:
//!
//! - with the fold's test kill-switch on (the pre-lot code verbatim),
//! - with the fold on (the production path),
//! - through the frozen `main` resolver ([`super::search_cost_led_main`]), an
//!   independent copy of the pre-lot resolver the Lot 1 differential tests
//!   already use.
//!
//! The fixture mirrors [`super::search_fuzzy_union_tests`]: the same
//! RAM / disk / multi-segment layouts over one synthetic corpus, with the
//! oracle recomputed from the rule that writes the documents, never from the
//! index.

use super::*;
use crate::state::fuzzy_union::UnionRegimeCounts;
use crate::state::{
    take_union_regimes_for_test, DocumentWriteOperation, DocumentWriteOutcome, DocumentWriteResult,
};
use surch_index::mapping::{FieldMapping, FieldPrefixes, FieldType};

const INDEX: &str = "msm-conjunction";
const DOCS: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Ram,
    Disk,
    MultiSegment,
}

const LAYOUTS: [Layout; 3] = [Layout::Ram, Layout::Disk, Layout::MultiSegment];

/// The first-name family: `commun` in 10/11 of the documents and its three
/// one-edit neighbours in 1/2, 1/3 and 1/5 of them, so the fuzzy clause on
/// `PRENOMS` is the expensive side (four expansions, a dense union).
fn prenoms(id: usize) -> String {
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
    words.join(" ")
}

/// The last-name family: one token per document, all three one edit apart, so
/// `match NOM {fuzziness: 1}` is as dense as the first-name family while
/// `NOM.raw` matches one exact value of it.
fn nom(id: usize) -> &'static str {
    if id.is_multiple_of(9) {
        "martini"
    } else if id.is_multiple_of(4) {
        "martine"
    } else {
        "martin"
    }
}

/// The scored first name of the matchID shape (`match PRENOM` boosts).
fn prenom(id: usize) -> &'static str {
    if id.is_multiple_of(13) {
        "jeannine"
    } else if id.is_multiple_of(5) {
        "jeanne"
    } else {
        "jean"
    }
}

fn source(id: usize) -> Value {
    json!({
        "PRENOMS": prenoms(id),
        "PRENOM": prenom(id),
        "NOM": nom(id),
        "tag": if id.is_multiple_of(64) { "keep" } else { "drop" },
        "year": 1950 + (id % 60),
        "date": format!("{}0101", 1950 + (id % 60)),
    })
}

fn mapping() -> IndexMapping {
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping("PRENOMS", FieldMapping::new(FieldType::Text, None));
    mapping.set_field_mapping("PRENOM", FieldMapping::new(FieldType::Text, None));
    let mut nom = FieldMapping::new(FieldType::Text, None);
    nom.fields.insert(
        "raw".to_owned(),
        FieldMapping::new(FieldType::Keyword, None),
    );
    mapping.set_field_mapping("NOM", nom);
    mapping.set_field_mapping("tag", FieldMapping::new(FieldType::Keyword, None));
    mapping.set_field_mapping("year", FieldMapping::new(FieldType::Integer, None));
    let mut date = FieldMapping::new(FieldType::Text, None);
    date.index_prefixes = Some(FieldPrefixes {
        min_chars: 2,
        max_chars: 3,
    });
    mapping.set_field_mapping("date", date);
    mapping
}

fn fixture(layout: Layout) -> AppState {
    let state = AppState::default();
    state.create_index(INDEX, Some(mapping()), json!({}), Default::default());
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
                id: document_id(id),
                source: source(id),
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
    state.refresh_index(INDEX).expect("refresh");
    state
}

fn document_id(id: usize) -> String {
    format!("doc-{id:05}")
}

/// The documents the all-required pair below matches: `tag: keep` (one in 64)
/// intersected with the fuzzy union of `PRENOMS: commun`. Every kept document
/// is even, so it holds `commune` — the intersection is the whole `keep` set.
fn expected_pair_matches() -> Vec<u32> {
    (0..DOCS)
        .filter(|id| id.is_multiple_of(64))
        .map(|id| id as u32)
        .collect()
}

/// `bool{should: [term tag:keep, match PRENOMS fuzziness 1], msm: 2}`: two
/// clauses, both required, one cheap (64 postings) and one expensive (a dense
/// four-term union over ~3.7 k documents).
fn pair_query() -> Value {
    json!({
        "bool": {
            "should": [
                {"term": {"tag": "keep"}},
                {"match": {"PRENOMS": {"query": "commun", "fuzziness": 1}}},
            ],
            "minimum_should_match": 2,
        }
    })
}

/// The bodies every layout must answer exactly as the pre-lot resolution.
fn parity_bodies() -> Vec<(&'static str, Value)> {
    vec![
        (
            "a cheap term beside a dense fuzzy clause",
            search_body(pair_query()),
        ),
        (
            "a required filter clause scores nothing",
            search_body(json!({
                "bool": {
                    "filter": [{"term": {"tag": "keep"}}],
                    "should": [{"match": {"PRENOMS": {"query": "commun", "fuzziness": 1}}}],
                    "minimum_should_match": 1,
                }
            })),
        ),
        (
            "three required should clauses under one conjunction",
            search_body(json!({
                "bool": {
                    "should": [
                        {"term": {"tag": "keep"}},
                        {"match": {"PRENOMS": {"query": "communs", "fuzziness": 1}}},
                        {"match": {"NOM": {"query": "martin", "fuzziness": 1}}},
                    ],
                    "minimum_should_match": 3,
                }
            })),
        ),
        (
            "the matchID nested shape",
            search_body(matchid_nested_shape()),
        ),
    ]
}

fn search_body(query: Value) -> Value {
    json!({"size": 20, "track_total_hits": true, "query": query})
}

/// matchID's deces shape: `function_score` > `bool.must` > `bool{msm 1}` > a
/// pair of `bool{msm 0}` wrappers, each `must` a fuzzy name and each `should`
/// a pair of boosted scoring clauses — `[must fuzzy PRENOMS + should PRENOM
/// boosts]` and `[must fuzzy NOM + should NOM.raw boosts]`.
fn matchid_nested_shape() -> Value {
    matchid_shape([matchid_prenoms_conjunction(), matchid_nom_conjunction()])
}

/// The same response with the two inner conjunctions listed the other way
/// round: the fold orders the pool by cost, so the written order must not
/// matter, and increment 3's shared `FuzzyClauseKey` question would start
/// here.
fn matchid_nested_shape_swapped() -> Value {
    matchid_shape([matchid_nom_conjunction(), matchid_prenoms_conjunction()])
}

fn matchid_shape(conjunctions: [Value; 2]) -> Value {
    json!({
        "function_score": {
            "query": {
                "bool": {
                    "must": [{
                        "bool": {
                            "should": conjunctions,
                            "minimum_should_match": 1,
                        }
                    }]
                }
            }
        }
    })
}

/// `bool{msm 2}` over `[must fuzzy PRENOMS, should PRENOM boosts]` — the
/// boosted plain `match` clauses are the parser's single-leaf `bool{msm 0}`
/// wrappers, so the fold costs and resolves the inner match of each.
fn matchid_prenoms_conjunction() -> Value {
    json!({
        "bool": {
            "must": [{"match": {"PRENOMS": {"query": "commun", "fuzziness": 1}}}],
            "should": [
                {"match": {"PRENOM": {"query": prenom(0), "boost": 2}}},
                {"match": {"PRENOM": {"query": prenom(0), "boost": 0.5}}},
            ],
            "minimum_should_match": 2,
        }
    })
}

/// `bool{msm 2}` over `[must fuzzy NOM, should NOM.raw boosts]`.
fn matchid_nom_conjunction() -> Value {
    json!({
        "bool": {
            "must": [{"match": {"NOM": {"query": "martin", "fuzziness": 1}}}],
            "should": [
                {"match": {"NOM.raw": {"query": nom(0), "boost": 4}}},
                {"match": {"NOM.raw": {"query": nom(0), "boost": 0.5}}},
            ],
            "minimum_should_match": 2,
        }
    })
}

fn request(body: Value) -> SearchRequest {
    parse_search_request(&body.to_string()).expect("the fixture body parses")
}
fn query_of(body: Value) -> SearchQuery {
    request(body)
        .query
        .expect("the fixture body declares a query")
}

fn hits_of(state: &AppState, body: Value) -> SearchHits {
    run_search(state, &[INDEX.to_owned()], &request(body)).hits
}

/// Resolve the candidates of `query` alone: the recall side of one request,
/// isolated from scoring (which reads the same fuzzy postings again).
fn candidates_of(state: &AppState, query: &SearchQuery) -> Candidates {
    let ctx = CandidateCtx::new(state, INDEX);
    posting_candidates(&ctx, query, None)
        .expect("the fixture postings are readable")
        .expect("an all-required bool of postings leaves resolves its candidates")
}

/// The pre-lot resolution: the fold's test kill-switch on.
fn without_conjunction<T>(run: impl FnOnce() -> T) -> T {
    let previous = MSM_CONJUNCTION_DISABLED.with(std::cell::Cell::get);
    set_msm_conjunction_disabled_for_test(true);
    let result = run();
    set_msm_conjunction_disabled_for_test(previous);
    result
}

/// The frozen pre-lot resolver of [`super::search_cost_led_main`].
fn with_main_candidates<T>(run: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            MAIN_CANDIDATES.set(self.0);
        }
    }
    let _restore = Restore(MAIN_CANDIDATES.replace(true));
    run()
}

fn assert_same_hits(new: &SearchHits, old: &SearchHits, context: &str) {
    assert_eq!(new.total, old.total, "{context}: total");
    assert_eq!(
        new.max_score.map(f64::to_bits),
        old.max_score.map(f64::to_bits),
        "{context}: max_score bits"
    );
    assert_eq!(new.hits.len(), old.hits.len(), "{context}: window size");
    for (new, old) in new.hits.iter().zip(&old.hits) {
        assert_eq!(new["_id"], old["_id"], "{context}: hit order");
        assert_eq!(
            new["_score"].as_f64().map(f64::to_bits),
            old["_score"].as_f64().map(f64::to_bits),
            "{context}: _score bits of {}",
            new["_id"]
        );
    }
}

fn ids_of(hits: &SearchHits) -> Vec<String> {
    hits.hits
        .iter()
        .filter_map(|hit| hit["_id"].as_str().map(str::to_owned))
        .collect()
}

/// The fold is candidate-only work: every body of the battery must answer the
/// same ids, the same `total` and the same `_score` bits as the pre-lot
/// resolution, on every layout and against the frozen `main` resolver.
#[test]
fn the_fold_keeps_ids_totals_and_score_bits() {
    for layout in LAYOUTS {
        let state = fixture(layout);
        for (name, body) in parity_bodies() {
            let folded = hits_of(&state, body.clone());
            let pre_lot = without_conjunction(|| hits_of(&state, body.clone()));
            assert_same_hits(
                &folded,
                &pre_lot,
                &format!("{layout:?}, {name}, kill-switch"),
            );
            let main = with_main_candidates(|| hits_of(&state, body.clone()));
            assert_same_hits(&folded, &main, &format!("{layout:?}, {name}, frozen main"));
            assert_eq!(
                folded
                    .total
                    .as_ref()
                    .map(|total| (total.value, total.relation)),
                pre_lot
                    .total
                    .as_ref()
                    .map(|total| (total.value, total.relation)),
                "{layout:?}, {name}: total{{relation}}"
            );
        }
    }
}

/// Once the cheap side is small, the expensive fuzzy side must reach lot 6b's
/// selective probes instead of decoding its whole union: the fold materialises
/// the 64-document `tag: keep` set first and resolves the fuzzy clause with
/// `within = running`. Before the fold both clauses resolved against the same
/// `within` (`None`), so the fuzzy union was dense.
#[test]
fn the_expensive_side_probes_once_the_cheap_side_is_small() {
    let expected = expected_pair_matches();
    let query = query_of(json!({ "query": pair_query() }));
    for layout in LAYOUTS {
        let state = fixture(layout);
        take_union_regimes_for_test();
        take_msm_conjunction_folds_for_test();
        let folded = candidates_of(&state, &query);
        let regimes = take_union_regimes_for_test();
        assert_eq!(
            take_msm_conjunction_folds_for_test(),
            1,
            "{layout:?}: the bool is one folded conjunction"
        );
        assert!(folded.exact, "{layout:?}: the fold publishes an exact set");
        assert_eq!(folded.ids, expected, "{layout:?}: the conjunction matches");
        assert_eq!(
            regimes.selective_probe,
            1,
            "{layout:?}: {} candidates next to a dense union take the probes",
            expected.len()
        );
        assert_eq!(
            regimes.dense_bitmap, 0,
            "{layout:?}: the restricted fuzzy clause must not decode a bitmap"
        );

        let (unfolded, pre_lot, pre_lot_folds): (Candidates, UnionRegimeCounts, u64) =
            without_conjunction(|| {
                take_union_regimes_for_test();
                take_msm_conjunction_folds_for_test();
                let candidates = candidates_of(&state, &query);
                (
                    candidates,
                    take_union_regimes_for_test(),
                    take_msm_conjunction_folds_for_test(),
                )
            });
        assert_eq!(unfolded.ids, folded.ids, "{layout:?}: same matched set");
        assert_eq!(
            pre_lot_folds, 0,
            "{layout:?}: the pre-lot resolution folds nothing"
        );
        assert_eq!(
            pre_lot.selective_probe, 0,
            "{layout:?}: the pre-lot resolution has no cheap side to probe against"
        );
        assert_eq!(
            pre_lot.dense_bitmap, 1,
            "{layout:?}: the pre-lot resolution decodes the whole fuzzy union"
        );
    }
}

/// A `min_score` equal to a hit's score is a boundary of the `f32` comparison
/// in the untouched top-K loop: the document must stay in on both paths.
#[test]
fn min_score_equal_to_a_hit_score_keeps_it() {
    let body = json!({
        "size": 10,
        "track_total_hits": true,
        "query": pair_query(),
    });
    for layout in LAYOUTS {
        let state = fixture(layout);
        let unfiltered = hits_of(&state, body.clone());
        let best = unfiltered
            .hits
            .first()
            .expect("the conjunction matches documents");
        let best_id = best["_id"].as_str().expect("_id").to_owned();
        let best_score = best["_score"].as_f64().expect("_score");

        let mut bounded = body.clone();
        bounded["min_score"] = json!(best_score);
        let folded = hits_of(&state, bounded.clone());
        let pre_lot = without_conjunction(|| hits_of(&state, bounded.clone()));
        assert_same_hits(&folded, &pre_lot, &format!("{layout:?}, min_score tie"));
        assert!(
            ids_of(&folded).contains(&best_id),
            "{layout:?}: min_score == the hit's own score keeps {best_id}"
        );
        assert_eq!(
            folded.hits.first().map(|hit| hit["_score"].as_f64()),
            Some(Some(best_score)),
            "{layout:?}: the best score is unchanged"
        );
    }
}

/// Duplicate required clauses collapse without double counting, and documents
/// whose scores tie are ordered by ascending id — both decisions belong to the
/// untouched top-K loop, so the fold must not disturb either.
#[test]
fn tied_scores_order_by_ascending_id_and_duplicates_count_once() {
    let body = json!({
        "size": 100,
        "track_total_hits": true,
        "query": {
            "bool": {
                "should": [
                    {"term": {"tag": "keep"}},
                    {"term": {"tag": "keep"}},
                ],
                "minimum_should_match": 2,
            }
        },
    });
    let expected: Vec<String> = (0..DOCS)
        .filter(|id| id.is_multiple_of(64))
        .map(document_id)
        .collect();
    for layout in LAYOUTS {
        let state = fixture(layout);
        let folded = hits_of(&state, body.clone());
        let pre_lot = without_conjunction(|| hits_of(&state, body.clone()));
        assert_same_hits(&folded, &pre_lot, &format!("{layout:?}, duplicate should"));
        assert_eq!(ids_of(&folded), expected, "{layout:?}: ascending ids, once");
        assert_eq!(
            folded.total.as_ref().map(|total| total.value),
            Some(expected.len() as u64),
            "{layout:?}: a duplicated clause is one required clause"
        );
        let scores: Vec<_> = folded
            .hits
            .iter()
            .filter_map(|hit| hit["_score"].as_f64().map(f64::to_bits))
            .collect();
        assert!(
            scores.windows(2).all(|pair| pair[0] == pair[1]),
            "{layout:?}: this shape ties every hit, so ids decide the order"
        );
    }
}

/// Boosts 2, 0.5 and 4 on the required `should` clauses: a boosted plain match
/// is a single-leaf `bool{boost}` wrapper and a boosted fuzzy match carries its
/// own `boost`, so the fold costs the inner leaf of each and scores are
/// untouched. Compared against both references.
#[test]
fn boosted_should_clauses_score_like_the_general_path() {
    let body = search_body(json!({
        "bool": {
            "should": [
                {"term": {"tag": "keep"}},
                {"match": {"PRENOMS": {"query": "commun", "fuzziness": 1, "boost": 2}}},
                {"match": {"PRENOMS": {"query": "commune", "boost": 0.5}}},
                {"match": {"PRENOMS": {"query": "commune", "boost": 4}}},
            ],
            "minimum_should_match": 4,
        }
    }));
    let expected: Vec<String> = (0..DOCS)
        .filter(|id| id.is_multiple_of(64))
        .map(document_id)
        .collect();
    for layout in LAYOUTS {
        let state = fixture(layout);
        let mut body = body.clone();
        body["size"] = json!(expected.len());
        let folded = hits_of(&state, body.clone());
        let mut matched = ids_of(&folded);
        matched.sort();
        assert_eq!(
            matched, expected,
            "{layout:?}: the boosted conjunction matches the cheap side"
        );
        let pre_lot = without_conjunction(|| hits_of(&state, body.clone()));
        assert_same_hits(
            &folded,
            &pre_lot,
            &format!("{layout:?}, boosts, kill-switch"),
        );
        let main = with_main_candidates(|| hits_of(&state, body.clone()));
        assert_same_hits(&folded, &main, &format!("{layout:?}, boosts, frozen main"));
    }
}

/// The whole shape matchID sends: the outer `msm 1` union is untouched
/// (increment 3), but each `msm 2` conjunction inside it is folded. The
/// swapped variant lists the two conjunctions the other way round.
#[test]
fn the_matchid_nested_shape_is_unchanged() {
    for (name, shape) in [
        ("matchID", matchid_nested_shape()),
        (
            "matchID, conjunctions swapped",
            matchid_nested_shape_swapped(),
        ),
    ] {
        let body = json!({
            "size": 20,
            "track_total_hits": true,
            "query": shape.clone(),
        });
        let query = query_of(json!({ "query": shape }));
        for layout in LAYOUTS {
            let state = fixture(layout);
            let folded = hits_of(&state, body.clone());
            let pre_lot = without_conjunction(|| hits_of(&state, body.clone()));
            assert_same_hits(
                &folded,
                &pre_lot,
                &format!("{layout:?}, {name}, kill-switch"),
            );
            let main = with_main_candidates(|| hits_of(&state, body.clone()));
            assert_same_hits(&folded, &main, &format!("{layout:?}, {name}, frozen main"));
            assert!(
                !folded.hits.is_empty(),
                "{layout:?}, {name}: the shape matches documents"
            );
            take_msm_conjunction_folds_for_test();
            let candidates = candidates_of(&state, &query);
            assert_eq!(
                take_msm_conjunction_folds_for_test(),
                2,
                "{layout:?}, {name}: both inner msm-2 bools fold"
            );
            assert_eq!(
                candidates.ids,
                without_conjunction(|| candidates_of(&state, &query).ids),
                "{layout:?}, {name}: the nested conjunctions keep the candidate set"
            );
        }
    }
}

/// Check the decision separately from parity. Both paths must return the
/// same candidates and scores even when the fold is required to decline.
fn assert_fold_decision(state: &AppState, query: Value, expected: bool) {
    let body = search_body(query);
    let parsed = query_of(body.clone());
    take_msm_conjunction_folds_for_test();
    let candidates = candidates_of(state, &parsed);
    assert_eq!(
        take_msm_conjunction_folds_for_test(),
        u64::from(expected),
        "{body}"
    );
    assert!(candidates.exact && !candidates.ids.is_empty(), "{body}");
    assert_eq!(
        candidates.ids,
        without_conjunction(|| candidates_of(state, &parsed).ids),
        "{body}"
    );
    let context = body.to_string();
    let hits = hits_of(state, body.clone());
    assert_same_hits(
        &hits,
        &without_conjunction(|| hits_of(state, body.clone())),
        &context,
    );
    assert_same_hits(
        &hits,
        &with_main_candidates(|| hits_of(state, body)),
        &context,
    );
}

#[test]
fn fold_decision_respects_prefix_window_through_function_score() {
    for layout in LAYOUTS {
        let state = fixture(layout);
        for (value, expected) in [("195", true), ("1950", false)] {
            let prefix = json!({"prefix": {"date": value}});
            let wrapped = json!({"function_score": {"query": prefix, "boost": 2}});
            for clause in [prefix, wrapped] {
                let mut query = pair_query();
                query["bool"]["should"][1] = clause;
                assert_fold_decision(&state, query, expected);
            }
        }
    }
}

#[test]
fn fold_decision_uses_the_parsed_minimum_should_match() {
    let state = fixture(Layout::Disk);
    for (raw, effective) in [
        (json!("100%"), 2),
        (json!("50%"), 1),
        (json!(-1), 1),
        (json!("-50%"), 1),
        // A strictly negative integer always drops at least one clause.
        // This negative percentage is small enough that the parser's f64
        // subtraction rounds back to two before it takes the floor.
        (json!("-0.000000000000001%"), 2),
    ] {
        let mut query = pair_query();
        query["bool"]["minimum_should_match"] = raw;
        let SearchQuery::Bool {
            minimum_should_match,
            should,
            ..
        } = query_of(search_body(query.clone()))
        else {
            panic!("expected a bool query");
        };
        assert_eq!(minimum_should_match, effective, "{query}");
        assert_fold_decision(&state, query, effective as usize == should.len());
    }
}

/// Every precondition of the fold that can be reached from the wire: the shape
/// keeps the pre-lot resolution verbatim, which the fold count proves (parity
/// alone would also hold if the fold had answered). Each body answers the same
/// ids, `total` and `_score` bits with the switch on and off.
#[test]
fn a_failed_precondition_keeps_the_pre_lot_resolution() {
    let shapes = [
        (
            "minimum_should_match below should.len()",
            json!({
                "bool": {
                    "should": [{"term": {"tag": "keep"}}, {"match": {"NOM": {"query": "martin", "fuzziness": 1}}}],
                    "minimum_should_match": 1,
                }
            }),
        ),
        (
            "must_not present",
            json!({
                "bool": {
                    "should": [{"term": {"tag": "keep"}}, {"match": {"NOM": {"query": "martin", "fuzziness": 1}}}],
                    "must_not": [{"term": {"NOM.raw": "martini"}}],
                    "minimum_should_match": 2,
                }
            }),
        ),
        (
            "a term-scan clause (range)",
            json!({
                "bool": {
                    "should": [{"term": {"tag": "keep"}}, {"range": {"year": {"gte": 1950}}}],
                    "minimum_should_match": 2,
                }
            }),
        ),
        (
            "a fuzzy clause with operator AND",
            json!({
                "bool": {
                    "should": [
                        {"term": {"tag": "keep"}},
                        {"match": {"PRENOMS": {"query": "commun commune", "fuzziness": 1, "operator": "and"}}},
                    ],
                    "minimum_should_match": 2,
                }
            }),
        ),
        (
            "a required match_all",
            json!({
                "bool": {
                    "must": [{"match_all": {}}],
                    "should": [{"term": {"tag": "keep"}}, {"match": {"NOM": {"query": "martin", "fuzziness": 1}}}],
                    "minimum_should_match": 2,
                }
            }),
        ),
        (
            "a single required should clause is no conjunction",
            json!({
                "bool": {
                    "should": [{"match": {"NOM": {"query": "martin", "fuzziness": 1}}}],
                    "minimum_should_match": 1,
                }
            }),
        ),
        (
            "a clause with no cost estimate (multi_match)",
            json!({
                "bool": {
                    "should": [
                        {"multi_match": {"query": "martin", "fields": ["NOM", "PRENOM"]}},
                        {"term": {"tag": "keep"}},
                    ],
                    "minimum_should_match": 2,
                }
            }),
        ),
    ];
    for layout in LAYOUTS {
        let state = fixture(layout);
        for (name, query) in &shapes {
            let body = search_body(query.clone());
            let folded = hits_of(&state, body.clone());
            take_msm_conjunction_folds_for_test();
            candidates_of(&state, &query_of(body.clone()));
            assert_eq!(
                take_msm_conjunction_folds_for_test(),
                0,
                "{layout:?}, {name}: the fold must decline"
            );
            let pre_lot = without_conjunction(|| hits_of(&state, body.clone()));
            assert_same_hits(&folded, &pre_lot, &format!("{layout:?}, {name}"));
        }
    }
}

// ---------------------------------------------------------------------------
// CPU lot 7.2 — the per-conjunction counters of `SURCH_PHASE_METRICS`.
// ---------------------------------------------------------------------------

/// The documents `bool{msm 2, should: [fuzzy PRENOMS commun, fuzzy NOM
/// martin]}` matches: the NOM clause covers every document (one of `martin`,
/// `martine`, `martini` each), so the pair is the `commun` family.
fn expected_dense_pair_matches() -> Vec<u32> {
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

/// Both sides dense: `PRENOMS: commun` expands over four common terms and
/// `NOM: martin` over the three names every document carries, so the dead
/// centre of this lot — no cheap side to probe against, and the answer must
/// stay a bounded decode rather than a probe storm.
fn dense_pair_query() -> Value {
    json!({
        "bool": {
            "should": [
                {"match": {"PRENOMS": {"query": "commun", "fuzziness": 1}}},
                {"match": {"NOM": {"query": "martin", "fuzziness": 1}}},
            ],
            "minimum_should_match": 2,
        }
    })
}

/// The value of the series rendered under exactly `name` (`{}` labels or
/// none), for the classic-histogram `_sum`/`_count` series of the counters.
fn metric_value(scrape: &str, name: &str) -> Option<f64> {
    scrape.lines().find_map(|line| {
        let (series, value) = line.rsplit_once(' ')?;
        if series.split('{').next() != Some(name) {
            return None;
        }
        value.parse::<f64>().ok()
    })
}

/// A counter's request total, whether the exporter kept the `_total` suffix it
/// was given or appended its own.
fn counter_value(scrape: &str, name: &str) -> Option<f64> {
    scrape.lines().find_map(|line| {
        let (series, value) = line.rsplit_once(' ')?;
        let metric = series.split('{').next().unwrap_or(series);
        if metric != name && metric != format!("{name}_total") {
            return None;
        }
        value.parse::<f64>().ok()
    })
}

/// Run `body` on an attributed copy of `state`, returning the scrape of the
/// request. The recorder is local: the switch is one `AppState` flag, so the
/// neighbouring tests are untouched.
fn attributed_scrape(state: &AppState, body: Value) -> String {
    scrape_with(state.for_phase_metrics(true), body)
}

/// [`attributed_scrape`] with the switch in its production state: the request
/// pays no accumulator, so it publishes no series.
fn unattributed_scrape(state: &AppState, body: Value) -> String {
    scrape_with(state.for_phase_metrics(false), body)
}

fn scrape_with(state: AppState, body: Value) -> String {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let indices = [INDEX.to_owned()];
    let request = request(body);
    metrics::with_local_recorder(&recorder, || {
        run_search(&state, &indices, &request);
    });
    handle.render()
}

/// Compare shares from the same request, never elapsed times across runs.
/// The dense visitor validates inline. Two checked scoring reads exercise
/// the separate validation clock in count-only scopes like pooled clauses.
#[test]
fn folded_decode_time_is_part_of_the_request_total() {
    let state = fixture(Layout::Disk);
    let query = query_of(search_body(dense_pair_query()));
    let measure = || {
        let _scope = search_phases::begin(true);
        take_msm_conjunction_folds_for_test();
        let ((recall, scoring), total, timing) = PostingsDecodeWork::measure_profiled(true, || {
            let (candidates, work, recall) =
                PostingsDecodeWork::measure_profiled(true, || candidates_of(&state, &query));
            assert_eq!(candidates.ids, expected_dense_pair_matches());
            assert!(work.blocks > 0 && recall.decode_ns > 0);
            let scoring = ["commun", "commune"].map(|term| {
                let (_, _, share) = PostingsDecodeWork::measure_profiled(false, || {
                    state.with_search_reader(INDEX, |reader| {
                        reader
                            .unwrap()
                            .decode_term_for_scoring_checked("PRENOMS", term)
                            .unwrap()
                            .unwrap()
                    })
                });
                assert!(share.decode_ns > 0 && share.validate_ns > 0);
                share
            });
            (recall, scoring)
        });
        let [a, b] = scoring;
        assert_eq!(
            timing.decode_ns,
            recall.decode_ns + a.decode_ns + b.decode_ns
        );
        assert_eq!(
            timing.validate_ns,
            recall.validate_ns + a.validate_ns + b.validate_ns
        );
        (
            take_msm_conjunction_folds_for_test(),
            total.blocks,
            total.postings,
        )
    };
    let (folds, blocks, postings) = measure();
    assert_eq!(folds, 1);
    assert_eq!(without_conjunction(measure), (0, blocks, postings));
}

/// One fold, five counters: the cheap side's price, the expensive side's, the
/// set the cheap side left in play, the expansion terms the restricted side
/// walked and the postings blocks the conjunction decoded. With the switch OFF
/// (the default state) none of them exists.
#[test]
fn conjunction_counters_report_the_fold_under_the_switch() {
    let state = fixture(Layout::Ram);
    let scrape = attributed_scrape(&state, search_body(pair_query()));
    assert_eq!(
        counter_value(&scrape, "surch_dbg_msm_conjunction_total"),
        Some(1.0),
        "{scrape}"
    );
    // `term tag:keep` is 64 postings; `commun` expands over 3 723 + 2 048 +
    // 1 366 + 820 = 7 957 postings.
    for (name, expected) in [
        ("surch_dbg_msm_cheap_df_sum", 64.0),
        ("surch_dbg_msm_expensive_df_sum", 7957.0),
        ("surch_dbg_msm_cheap_ids_sum", 64.0),
        ("surch_dbg_msm_probe_terms_sum", 4.0),
    ] {
        assert_eq!(
            metric_value(&scrape, name),
            Some(expected),
            "{name}: {scrape}"
        );
    }

    // The matchID shape folds twice per request; the request totals add up.
    let nested = attributed_scrape(&state, search_body(matchid_nested_shape()));
    assert_eq!(
        counter_value(&nested, "surch_dbg_msm_conjunction_total"),
        Some(2.0),
        "{nested}"
    );

    // The dense pair is still one fold, and its append/dense regime reads
    // whole postings payloads — the work the RAM layout above never decodes
    // and the selective probes never do.
    let dense_state = fixture(Layout::Disk);
    let dense = attributed_scrape(&dense_state, search_body(dense_pair_query()));
    assert_eq!(
        counter_value(&dense, "surch_dbg_msm_conjunction_total"),
        Some(1.0),
        "{dense}"
    );
    let blocks = metric_value(&dense, "surch_dbg_msm_blocks_sum")
        .unwrap_or_else(|| panic!("the append/dense regime decodes payloads: {dense}"));
    assert!(
        blocks > 0.0,
        "the append/dense regime decodes payloads: {dense}"
    );
}

#[test]
fn probe_terms_include_the_first_clause_restricted_by_the_parent() {
    let state = fixture(Layout::Ram);
    let standalone = attributed_scrape(&state, search_body(dense_pair_query()));
    // Only the four PRENOMS expansions have a restriction at the top level.
    assert_eq!(
        metric_value(&standalone, "surch_dbg_msm_probe_terms_sum"),
        Some(4.0)
    );

    // The parent supplies 64 ids before the inner bool visits any of its
    // clauses, so even the cheaper NOM clause probes its three expansions.
    let body = search_body(json!({
        "bool": {"must": [{"term": {"tag": "keep"}}, dense_pair_query()]}
    }));
    let nested = attributed_scrape(&state, body.clone());
    assert_eq!(
        counter_value(&nested, "surch_dbg_msm_conjunction_total"),
        Some(1.0)
    );
    assert_eq!(
        metric_value(&nested, "surch_dbg_msm_cheap_ids_sum"),
        Some(64.0)
    );
    assert_eq!(
        metric_value(&nested, "surch_dbg_msm_probe_terms_sum"),
        Some(7.0)
    );
    assert_same_hits(
        &hits_of(&state, body.clone()),
        &without_conjunction(|| hits_of(&state, body)),
        "inherited restriction",
    );
}

/// `SURCH_PHASE_METRICS` off is the production default: the fold is measured
/// by nothing and publishes no series — the kill-switch tests above already
/// pin that it still answers.
#[test]
fn conjunction_counters_stay_dark_without_the_switch() {
    let state = fixture(Layout::Ram);
    let scrape = unattributed_scrape(&state, search_body(pair_query()));
    assert!(
        !scrape.contains("surch_dbg_msm_"),
        "the switch off must publish no conjunction series: {scrape}"
    );
}

/// Dense on both sides: the fold still materialises the cheaper clause first,
/// but the restricted fuzzy clause is now too large for lot 6b's selective
/// probes and takes its append/dense regime. Postings stay bounded by one
/// decode of each expansion, never one probe per term and candidate.
#[test]
fn the_dense_pair_takes_the_append_or_dense_regime() {
    let expected = expected_dense_pair_matches();
    let query = query_of(search_body(dense_pair_query()));
    for layout in LAYOUTS {
        let state = fixture(layout);
        take_union_regimes_for_test();
        take_msm_conjunction_folds_for_test();
        let folded = candidates_of(&state, &query);
        let regimes = take_union_regimes_for_test();
        assert_eq!(
            take_msm_conjunction_folds_for_test(),
            1,
            "{layout:?}: the dense pair is one folded conjunction"
        );
        assert_eq!(folded.ids, expected, "{layout:?}: the dense pair matches");
        assert_eq!(
            regimes.selective_probe, 0,
            "{layout:?}: a dense cheap side leaves nothing to probe: {regimes:?}"
        );
        assert!(
            regimes.dense_bitmap + regimes.sparse_append >= 1,
            "{layout:?}: the restricted clause takes the append/dense regime: {regimes:?}"
        );
        // Every expansion term of both clauses is decoded at most once:
        // 3 723 + 2 048 + 1 366 + 820 = 7 957 for `commun`, 4 096 for `martin`.
        assert!(
            regimes.postings > 0 && regimes.postings <= 12_053,
            "{layout:?}: {} postings decoded, bounded by one decode of each expansion",
            regimes.postings
        );
        assert_eq!(
            folded.ids,
            without_conjunction(|| candidates_of(&state, &query).ids),
            "{layout:?}: same matched set as the pre-lot resolution"
        );
    }
}

/// The shapes the fold must keep on the pre-lot path, and the two edge shapes
/// it does answer: a fallback publishes no conjunction counter at all, while
/// the empty-expansion and duplicated-clause pairs are one fold each.
#[test]
fn conjunction_counters_follow_the_edge_shapes() {
    let state = fixture(Layout::Ram);
    let falls_back = [
        (
            "must_not present",
            json!({
                "bool": {
                    "should": [
                        {"match": {"PRENOMS": {"query": "commun", "fuzziness": 1}}},
                        {"match": {"NOM": {"query": "martin", "fuzziness": 1}}},
                    ],
                    "must_not": [{"term": {"NOM.raw": "martini"}}],
                    "minimum_should_match": 2,
                }
            }),
        ),
        (
            "a fuzzy clause with operator AND",
            json!({
                "bool": {
                    "should": [
                        {"match": {"PRENOMS": {"query": "commun commune", "fuzziness": 1, "operator": "and"}}},
                        {"match": {"NOM": {"query": "martin", "fuzziness": 1}}},
                    ],
                    "minimum_should_match": 2,
                }
            }),
        ),
        (
            "a term-scan clause (range)",
            json!({
                "bool": {
                    "should": [
                        {"match": {"PRENOMS": {"query": "commun", "fuzziness": 1}}},
                        {"range": {"year": {"gte": 1950}}},
                    ],
                    "minimum_should_match": 2,
                }
            }),
        ),
    ];
    for (name, query) in &falls_back {
        let body = search_body(query.clone());
        let scrape = attributed_scrape(&state, body.clone());
        assert!(
            !scrape.contains("surch_dbg_msm_"),
            "{name}: the fold declines, so no counter is published: {scrape}"
        );
        assert_same_hits(
            &hits_of(&state, body.clone()),
            &without_conjunction(|| hits_of(&state, body.clone())),
            name,
        );
    }

    // One side expands to nothing: the fold materialises the empty set first
    // and answers empty without decoding the other side at all.
    let empty_side = search_body(json!({
        "bool": {
            "should": [
                {"match": {"PRENOMS": {"query": "commun", "fuzziness": 1}}},
                {"match": {"PRENOMS": {"query": "zzzz", "fuzziness": 1}}},
            ],
            "minimum_should_match": 2,
        }
    }));
    let scrape = attributed_scrape(&state, empty_side.clone());
    assert_eq!(
        counter_value(&scrape, "surch_dbg_msm_conjunction_total"),
        Some(1.0),
        "{scrape}"
    );
    assert_eq!(
        metric_value(&scrape, "surch_dbg_msm_cheap_df_sum"),
        None,
        "the empty side costs nothing, so its histogram records no sample: {scrape}"
    );
    let empty = candidates_of(&state, &query_of(empty_side.clone()));
    assert!(empty.ids.is_empty(), "an empty expansion matches nothing");
    assert!(empty.exact, "the empty conjunction is exact");
    assert_same_hits(
        &hits_of(&state, empty_side.clone()),
        &without_conjunction(|| hits_of(&state, empty_side.clone())),
        "one side with empty expansions",
    );

    // The same required clause twice: still one conjunction, priced once.
    let duplicate = search_body(json!({
        "bool": {
            "should": [
                {"match": {"NOM": {"query": "martin", "fuzziness": 1}}},
                {"match": {"NOM": {"query": "martin", "fuzziness": 1}}},
            ],
            "minimum_should_match": 2,
        }
    }));
    let scrape = attributed_scrape(&state, duplicate.clone());
    assert_eq!(
        counter_value(&scrape, "surch_dbg_msm_conjunction_total"),
        Some(1.0),
        "{scrape}"
    );
    assert_eq!(
        metric_value(&scrape, "surch_dbg_msm_cheap_df_sum"),
        metric_value(&scrape, "surch_dbg_msm_expensive_df_sum"),
        "two identical clauses cost the same: {scrape}"
    );
    let duplicated = candidates_of(&state, &query_of(duplicate.clone()));
    let single = candidates_of(
        &state,
        &query_of(search_body(
            json!({ "match": {"NOM": {"query": "martin", "fuzziness": 1}} }),
        )),
    );
    assert_eq!(
        duplicated.ids, single.ids,
        "a duplicated required clause is one required clause"
    );
    assert_same_hits(
        &hits_of(&state, duplicate.clone()),
        &without_conjunction(|| hits_of(&state, duplicate.clone())),
        "duplicate fuzzy clauses",
    );
}
