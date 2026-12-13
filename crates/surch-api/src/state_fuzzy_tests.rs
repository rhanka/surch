use super::*;
use crate::search::{parse_search_request, run_search_checked};
use serde_json::json;
use surch_search::fuzzy::{select_top_fuzzy_terms, Fuzziness, FuzzyTermMatch};

thread_local! {
    static MAIN_FUZZY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn use_main_fuzzy() -> bool {
    MAIN_FUZZY.get()
}

fn with_main_fuzzy<T>(run: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            MAIN_FUZZY.set(self.0);
        }
    }
    let _restore = Restore(MAIN_FUZZY.replace(true));
    run()
}

pub(super) fn main_top_terms(
    token: &str,
    hits: Vec<surch_index::fuzzy::FuzzyTermHit>,
    limit: usize,
) -> Vec<ScoredFuzzyTerm> {
    select_top_fuzzy_terms(
        token,
        hits.into_iter().map(|hit| FuzzyTermMatch {
            term: hit.term,
            edits: hit.edits,
        }),
        limit,
    )
}

pub(super) fn main_postings_union(lists: Vec<Vec<u32>>) -> Vec<u32> {
    let mut ids = Vec::new();
    for list in lists {
        ids.extend(list);
    }
    ids.sort_unstable();
    ids.dedup();
    ids
}

#[test]
fn bounded_fuzzy_matches_main_on_randomized_terms_and_postings() {
    const INDEX: &str = "names";
    let state = AppState::default();
    state.create_index(
        INDEX,
        Some(IndexMapping::default()),
        json!({}),
        BTreeMap::new(),
    );
    state.set_postings_disk_enabled(INDEX, true);
    state.set_merge_fanin_override(INDEX, 0);
    state.set_merge_max_docs_override(INDEX, None);
    state.set_flush_budget_bytes_override(INDEX, Some(1));
    let mut seed = 0x5eeda11u64;
    for segment in 0..4 {
        let writes = (0..256)
            .map(|i| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let letter = |shift: u32| (b'a' + ((seed >> shift) % 26) as u8) as char;
                let name = match (segment, i, i % 16) {
                    (0, 0, _) => "martyn".to_owned(),
                    (_, _, 0) => "martin".to_owned(),
                    (_, _, 1) => "matrin".to_owned(),
                    (_, _, 2) => "martine".to_owned(),
                    (_, _, 3) => "mártin".to_owned(),
                    (_, _, 4) => "durand".to_owned(),
                    (_, _, 5) => "maurice".to_owned(),
                    (_, _, 6) => "aa".to_owned(),
                    _ => format!("ma{}{}in", letter(0), letter(10)),
                };
                let name = match i % 10 {
                    0 => format!("{name} durand"),
                    5 => format!("{name} martin"),
                    _ => name,
                };
                DocumentWriteOperation::Index {
                    index: INDEX.to_owned(),
                    id: format!("doc-{}", segment * 256 + i),
                    source: json!({"name": name}),
                    status: 201,
                }
            })
            .collect();
        assert!(state
            .apply_document_writes(writes)
            .iter()
            .all(|result| { matches!(result, DocumentWriteResult::Applied { status: 201, .. }) }));
    }
    assert!(state.index_segment_count(INDEX) >= 4);
    let set_union = |enabled| {
        let mut store = state.store.write().unwrap();
        store
            .indices
            .get_mut(INDEX)
            .unwrap()
            .index
            .set_fuzzy_union_override(Some((enabled, 32 << 20, usize::MAX)));
    };
    let expands_martyn = || {
        state.with_search_reader(INDEX, |reader| {
            let config = FuzzyQueryConfig::new(Fuzziness::Edits(1), 0, 4096, true).unwrap();
            reader
                .unwrap()
                .fuzzy_expansions("name", "martin", config)
                .unwrap()[0]
                .terms
                .iter()
                .any(|hit| hit.term == "martyn")
        })
    };
    set_union(true);
    assert!(expands_martyn());
    let within: Vec<_> = (0..1024).step_by(7).collect();
    let restricted = || {
        let config = FuzzyQueryConfig::new(Fuzziness::Edits(2), 1, 50, true).unwrap();
        state
            .documents_for_fuzzy_prepared_checked(
                INDEX,
                "name",
                "martin",
                config,
                false,
                Some(&within),
                None,
            )
            .unwrap()
            .0
    };
    assert_eq!(restricted(), with_main_fuzzy(restricted));
    let before_merge = check_fuzzy_parity(&state, INDEX);
    set_union(false);
    assert_eq!(check_fuzzy_parity(&state, INDEX), before_merge);

    state.set_merge_fanin_override(INDEX, 4);
    let segments_before_merge = state.index_segment_count(INDEX);
    state.refresh_index(INDEX);
    assert!(state.index_segment_count(INDEX) < segments_before_merge);
    set_union(true);
    assert_eq!(check_fuzzy_parity(&state, INDEX), before_merge);

    let deletes = (0..1024)
        .step_by(3)
        .map(|i| DocumentWriteOperation::Delete {
            index: INDEX.to_owned(),
            id: format!("doc-{i}"),
        })
        .collect();
    assert!(state
        .apply_document_writes(deletes)
        .iter()
        .all(|result| { matches!(result, DocumentWriteResult::Applied { status: 200, .. }) }));
    state.refresh_index(INDEX);
    let after_deletes = check_fuzzy_parity(&state, INDEX);
    assert!(!expands_martyn());
    assert!(
        after_deletes[0] < before_merge[0],
        "deletions must affect recall"
    );
}

fn check_fuzzy_parity(state: &AppState, index: &str) -> Vec<usize> {
    let indices = [index.to_owned()];
    let mut counts = Vec::new();
    for (value, edits, prefix_length) in [
        ("martin", 2, 0),
        ("martin", 1, 1),
        ("mártin", 2, 2),
        ("martin durand", 2, 2),
        ("aa", 2, 0),
        ("durand", 2, 9),
    ] {
        for transpositions in [false, true] {
            for max_expansions in [1, 50, 4096] {
                let config = FuzzyQueryConfig {
                    fuzziness: Fuzziness::Edits(edits),
                    prefix_length,
                    max_expansions,
                    transpositions,
                };
                let expand = || {
                    state.with_search_reader(index, |reader| {
                        reader
                            .unwrap()
                            .fuzzy_expansions("name", value, config)
                            .unwrap()
                    })
                };
                let expected = with_main_fuzzy(expand);
                let actual = expand();
                assert_eq!(actual, expected, "{value} {config:?}");
                for (actual, expected) in actual.iter().zip(&expected) {
                    for (actual, expected) in actual.terms.iter().zip(&expected.terms) {
                        assert_eq!(actual.boost.to_bits(), expected.boost.to_bits());
                    }
                }
                if value == "martin" && edits == 2 && max_expansions == 4096 {
                    assert!(
                        actual[0].terms.len() > 50,
                        "the fixture must exercise truncation"
                    );
                }
                if value == "martin" && edits == 1 && max_expansions == 4096 {
                    assert_eq!(
                        actual[0].terms.iter().any(|hit| hit.term == "matrin"),
                        transpositions
                    );
                }
                for operator in ["or", "and"] {
                    let body = json!({
                        "query": {"match": {"name": {
                            "query": value, "fuzziness": edits, "prefix_length": prefix_length,
                            "max_expansions": max_expansions, "fuzzy_transpositions": transpositions,
                            "operator": operator,
                        }}},
                        "track_total_hits": true, "size": 1024, "_source": false,
                    });
                    let request = parse_search_request(&body.to_string()).unwrap();
                    let search = || run_search_checked(state, &indices, &request).unwrap().hits;
                    let expected = with_main_fuzzy(search);
                    let actual = search();
                    assert_eq!(actual, expected, "{body}");
                    assert_eq!(
                        actual.max_score.map(f64::to_bits),
                        expected.max_score.map(f64::to_bits)
                    );
                    for (actual, expected) in actual.hits.iter().zip(&expected.hits) {
                        assert_eq!(
                            actual["_score"].as_f64().map(f64::to_bits),
                            expected["_score"].as_f64().map(f64::to_bits)
                        );
                    }
                    counts.push(actual.hits.len());
                }
            }
        }
    }
    counts
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn thread_cpu() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: time is a writable timespec for the duration of the call.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) },
        0
    );
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

#[test]
#[ignore = "builds a 300k-term disk-backed dictionary for fuzzy CPU timing"]
#[cfg(target_os = "linux")]
fn fuzzy_phase_cpu() {
    const SYLLABLES: [&str; 20] = [
        "ar", "an", "ba", "be", "bo", "ca", "da", "de", "du", "el", "er", "in", "la", "le", "lo",
        "ma", "mi", "on", "ra", "te",
    ];
    let names = ["martin", "moreau", "durand", "maurice"];
    let mapping = IndexMapping::default();
    let mut index = DocumentIndex::new();
    index.set_postings_disk_enabled(true);
    index.set_flush_budget_bytes_override(Some(1));
    index.set_merge_fanin_override(0);
    index.set_fuzzy_union_override(Some((true, 32 << 20, usize::MAX)));
    let mut next_id = 0u32;
    for segment in 0..4 {
        let background = (0..75_000).map(|n| {
            // A permutation before base-20 syllable encoding, with mixed name lengths.
            let mut key = ((segment * 75_000 + n) * 2_099_999) % 3_200_000usize;
            let mut name = String::new();
            for _ in 0..(3 + n % 3) {
                name.push_str(SYLLABLES[key % SYLLABLES.len()]);
                key /= SYLLABLES.len();
            }
            name
        });
        let variants = names.into_iter().flat_map(|name| {
            let frequent = std::iter::repeat_n(name.to_owned(), 4_500);
            let variants = (b'a'..=b'z').flat_map(move |a| {
                (b'a'..=b'z').map(move |b| {
                    format!(
                        "{}{a}{b}{}",
                        &name[..2],
                        &name[4..],
                        a = a as char,
                        b = b as char
                    )
                })
            });
            frequent.chain(variants)
        });
        let docs = background.chain(variants).map(|name| {
            let id = next_id;
            next_id += 1;
            (id, [("name", name)])
        });
        index
            .add_documents_with_mapping_deferred(docs, &mapping)
            .unwrap();
        index.maybe_flush_by_budget();
    }
    index.materialize_terms_and_finalize_postings();
    let dictionary_size = index
        .range_terms(
            "name",
            std::ops::Bound::Unbounded,
            std::ops::Bound::Unbounded,
        )
        .len();
    assert!(dictionary_size > 120_000 && index.postings_disk_backed());
    let within: Vec<_> = (0..next_id).step_by(73).collect();
    eprintln!(
        "{dictionary_size} terms, {next_id} docs, {} segments, {} restricted IDs",
        index.segment_count(),
        within.len()
    );
    for (name, prefix, restricted) in [
        ("martin", 0, true),
        ("moreau", 1, true),
        ("durand", 0, false),
        ("maurice", 1, false),
    ] {
        let mut elapsed = [Duration::ZERO; 6];
        let automaton = DamerauLevenshteinAutomaton::new(name, 2, prefix, true);
        let mut counts = (0, 0);
        const SAMPLES: u32 = 40;
        for iteration in 0..=SAMPLES {
            let start = thread_cpu();
            let hits = index.fuzzy_terms("name", &automaton);
            let walked = thread_cpu();
            let raw = hits.len();
            let terms = main_top_terms(name, hits, 50);
            let selected = thread_cpu();
            let lists: Vec<_> = terms
                .iter()
                .map(|term| {
                    let ids = index.term_doc_ids_checked("name", &term.term).unwrap();
                    if restricted {
                        sorted_intersection(&ids, &within)
                    } else {
                        ids
                    }
                })
                .collect();
            let decoded = thread_cpu();
            let old_lists = lists.clone();
            let union_start = thread_cpu();
            let ids = main_postings_union(old_lists);
            let merged = thread_cpu();
            let new_terms = top_fuzzy_terms(&index, "name", name, &automaton, 50);
            let streamed = thread_cpu();
            let new_ids = fuzzy_postings_union(lists);
            let merged_new = thread_cpu();
            assert_eq!(new_terms, terms);
            assert_eq!(new_ids, ids);
            counts = (raw, ids.len());
            if iteration > 0 {
                for (total, sample) in elapsed.iter_mut().zip([
                    walked - start,
                    selected - walked,
                    decoded - selected,
                    merged - union_start,
                    streamed - merged,
                    merged_new - streamed,
                ]) {
                    *total += sample;
                }
            }
        }
        let [walk, select, decode, union, expand_new, union_new] =
            elapsed.map(|time| time.as_secs_f64() * 1_000_000.0 / f64::from(SAMPLES));
        eprintln!("{name:7} prefix={prefix} restricted={restricted:5} raw={} docs={} CPU µs: walk={walk:.1} select={select:.1} read/filter={decode:.1} union={union:.1} new_expand={expand_new:.1} new_union={union_new:.1}", counts.0, counts.1);
    }
}
