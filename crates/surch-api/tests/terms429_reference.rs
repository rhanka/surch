//! Lot 0 terms429 : reference memoire rejouable (conception clean
//! §10.1/§11, sonde `11c574c` de la branche `lot/terms429-measure-2712`
//! adaptee, non redemarree).
//!
//! Binaire de test isole (precedent `search_memory_limit_agg.rs`) : il
//! pose son propre allocateur jemalloc de production, contrairement a
//! la sonde de mesure qui l'installait dans `lib.rs` sous cfg(test) —
//! modification volontairement non reprise ici. Aucun server, aucun
//! conteneur : execution synchrone in-process sur le thread du test.
//!
//! Protocole (sonde 11c574c conserve) : a chaque checkpoint memoire
//! (`ExecutionContext::peak_memory` via un meter de sonde qui retourne
//! exactement le compteur thread reel) on enregistre aussi le delta
//! jemalloc `allocated` processus et les deltas VmRSS/VmHWM. Chauffe
//! non mesuree puis run mesure. Parametres : `TERMS429_N` (defaut
//! 100000), `TERMS429_ONLY` (sous-chaine du nom de scenario).
//! Lancer avec `--ignored --nocapture` ; les pics sont imprimes
//! (`TERMS429_REF ...`), seuls les totaux/buckets oracle sont asserts
//! (les octets dependent de la machine, la semantique non).
//!
//! Limite assumee vs la sonde d'origine : le hook d'override force
//! doc-values/general est `pub(crate)`, inaccessible depuis ce
//! binaire. La reference "general a selection constante" est donc
//! l'exclusion inactive (`must_not` qui ne retire aucun document) :
//! elle selectionne exactement les memes documents que le `match_all`
//! doc-values en regard, mais reste servie par le chemin general
//! aujourd'hui (triple refus du `must_not`, conception §2.3). C'est
//! le couple que le lot 2 doit faire passer a selection constante.

#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde_json::{json, Value};
use surch_api::search::{parse_search_request, run_search_with_context};
use surch_api::state::{AppState, DocumentWriteOperation, DocumentWriteResult};
use surch_index::mapping::IndexMapping;
use surch_types::execution::ExecutionContext;

#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

static BASE_ALLOC: AtomicU64 = AtomicU64::new(0);
static MAX_ALLOC_DELTA: AtomicU64 = AtomicU64::new(0);
static BASE_RSS_KB: AtomicU64 = AtomicU64::new(0);
static MAX_RSS_DELTA_KB: AtomicU64 = AtomicU64::new(0);
static METER_CALLS: AtomicU64 = AtomicU64::new(0);

fn vm_field(kb_name: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix(kb_name) {
            return rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        }
    }
    0
}

fn process_allocated() -> u64 {
    let _ = tikv_jemalloc_ctl::epoch::advance();
    tikv_jemalloc_ctl::stats::allocated::read().unwrap_or(0) as u64
}

fn thread_heap_bytes() -> i64 {
    use tikv_jemalloc_ctl::thread::{allocatedp, deallocatedp, ThreadLocal};
    thread_local! {
        static COUNTERS: Option<(ThreadLocal<u64>, ThreadLocal<u64>)> =
            allocatedp::read().ok().zip(deallocatedp::read().ok());
    }
    COUNTERS.with(|counters| {
        counters.map_or(0, |(allocated, freed)| {
            allocated.get().wrapping_sub(freed.get()) as i64
        })
    })
}

/// Meter de sonde : retourne exactement le compteur thread reel et
/// enregistre, au meme instant, les deltas processus/RSS.
fn probe_meter() -> i64 {
    METER_CALLS.fetch_add(1, Ordering::Relaxed);
    let alloc = process_allocated();
    let base = BASE_ALLOC.load(Ordering::Relaxed);
    if alloc > base {
        MAX_ALLOC_DELTA.fetch_max(alloc - base, Ordering::Relaxed);
    }
    let rss = vm_field("VmRSS:");
    let base_rss = BASE_RSS_KB.load(Ordering::Relaxed);
    if rss > base_rss {
        MAX_RSS_DELTA_KB.fetch_max(rss - base_rss, Ordering::Relaxed);
    }
    thread_heap_bytes()
}

fn reset_probe() {
    BASE_ALLOC.store(process_allocated(), Ordering::Relaxed);
    BASE_RSS_KB.store(vm_field("VmRSS:"), Ordering::Relaxed);
    MAX_ALLOC_DELTA.store(0, Ordering::Relaxed);
    MAX_RSS_DELTA_KB.store(0, Ordering::Relaxed);
    METER_CALLS.store(0, Ordering::Relaxed);
}

fn grp_of(i: usize, g0_end: usize, g1_end: usize) -> &'static str {
    if i < g0_end {
        "g0"
    } else if i < g1_end {
        "g1"
    } else {
        "g2"
    }
}

fn write_all(state: &AppState, index: &str, writes: Vec<DocumentWriteOperation>) {
    assert!(
        state
            .apply_document_writes(writes)
            .iter()
            .all(|item| matches!(item, DocumentWriteResult::Applied { .. })),
        "write chunk into {index}"
    );
}

/// Index `thin` : documents fins (6 champs courts). `code_hi = i/2`
/// (50 000 distincts a 100k), `ville_kw` cardinalite 100.
fn build_thin_index(state: &AppState, n: usize) {
    let properties = json!({
        "ville": {"type": "text", "fields": {"raw": {"type": "keyword"}}},
        "ville_kw": {"type": "keyword"},
        "code_hi": {"type": "keyword"},
        "pays": {"type": "keyword"},
        "grp": {"type": "keyword"},
        "nom": {"type": "keyword"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("thin mapping");
    state.create_index("thin", Some(mapping), json!({}), Default::default());
    let g0_end = n * 7_778 / 10_000;
    let g1_end = n * 8_889 / 10_000;
    for chunk_start in (0..n).step_by(1_000) {
        let chunk_end = (chunk_start + 1_000).min(n);
        let writes = (chunk_start..chunk_end)
            .map(|i| DocumentWriteOperation::Index {
                index: "thin".to_owned(),
                id: format!("d{i:06}"),
                source: json!({
                    "ville": format!("ville-{}", grp_of(i, g0_end, g1_end)),
                    "ville_kw": format!("ville-{:03}", i % 100),
                    "code_hi": format!("code-{:06}-abcd", i / 2),
                    "pays": "xx",
                    "grp": grp_of(i, g0_end, g1_end),
                    "nom": format!("NOM{:05}", i % 5_000),
                }),
            })
            .collect();
        write_all(state, "thin", writes);
    }
    state.refresh_index("thin").expect("thin refresh");
}

/// Index `fat` : documents au format deces (~24 champs, champ `ville`
/// de 512 o herite de la sonde 11c574c). Le chemin general reparse
/// chaque `_source` en arbre `Value` retenu pendant toute la requete :
/// c'est ce volume qui dimensionne le pic de reference.
fn build_fat_index(state: &AppState, n: usize) {
    let properties = json!({
        "COMMUNE_NAISSANCE": {"type": "text", "fields": {"raw": {"type": "keyword"}}},
        "code_hi": {"type": "keyword"},
        "ville_kw": {"type": "keyword"},
        "pays": {"type": "keyword"},
        "grp": {"type": "keyword"},
        "NOM": {"type": "text", "fields": {"raw": {"type": "keyword"}}},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("fat mapping");
    state.create_index("fat", Some(mapping), json!({}), Default::default());
    let g0_end = n * 7_778 / 10_000;
    let g1_end = n * 8_889 / 10_000;
    for chunk_start in (0..n).step_by(1_000) {
        let chunk_end = (chunk_start + 1_000).min(n);
        let writes = (chunk_start..chunk_end)
            .map(|i| {
                let grp = grp_of(i, g0_end, g1_end);
                let year = 1920 + (i % 100);
                DocumentWriteOperation::Index {
                    index: "fat".to_owned(),
                    id: format!("f{i:06}"),
                    source: json!({
                        "SOURCE": format!("deces-{}", i % 97),
                        "PRENOM": format!("Prenom{:03}", i % 400),
                        "NOM": format!("NOM{:05}", i % 5_000),
                        "PRENOMS": format!("Prenom{:03} Autre{:03} Trois{:03}", i % 400, i % 300, i % 200),
                        "SEXE": if i % 2 == 0 { "M" } else { "F" },
                        "DATE_NAISSANCE_NORM": format!("{year}0307"),
                        "DATE_NAISSANCE": format!("07/03/{year}"),
                        "COMMUNE_NAISSANCE": format!("Commune{:03}", i % 100),
                        "DEPARTEMENT_NAISSANCE": format!("{:02}", i % 95 + 1),
                        "PAYS_NAISSANCE": "FRANCE",
                        "DATE_DECES_NORM": "20150102",
                        "DATE_DECES": "02/01/2015",
                        "COMMUNE_DECES": format!("Commune{:03}", (i * 7) % 100),
                        "DEPARTEMENT_DECES": format!("{:02}", i % 95 + 1),
                        "PAYS_DECES": "FRANCE",
                        "AGE_DECES": 20 + (i % 80),
                        "LIEU_DECES": format!("Lieu{:04}", i % 2_000),
                        "DATE_MAJ": "20240101",
                        "ETAT": "VALIDE",
                        "code_hi": format!("code-{:06}-abcd", i / 2),
                        "ville_kw": format!("ville-{:03}", i % 100),
                        "pays": "xx",
                        "grp": grp,
                        "ville": format!("ville-{grp}-{}", "x".repeat(503)),
                    }),
                }
            })
            .collect();
        write_all(state, "fat", writes);
    }
    state.refresh_index("fat").expect("fat refresh");
}

/// Oracle independant construit depuis la generation synthetique :
/// coupes sur les valeurs du champ agrege pour la selection donnee.
/// Retourne `(total, buckets_a_size_10, sum_other_doc_count)`.
fn oracle(values: impl Iterator<Item = String>) -> (u64, usize, u64) {
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut total = 0_u64;
    for value in values {
        *counts.entry(value).or_default() += 1;
        total += 1;
    }
    let mut sorted: Vec<u64> = counts.values().copied().collect();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    let returned: usize = sorted.len().min(10);
    let mass_returned: u64 = sorted[..returned].iter().sum();
    (total, returned, total - mass_returned)
}

fn code_hi(i: usize) -> String {
    format!("code-{:06}-abcd", i / 2)
}

fn terms_body(query: Value, field: &str) -> Value {
    json!({
        "size": 0,
        "track_total_hits": true,
        "query": query,
        "aggs": {"v": {"terms": {"field": field, "size": 10}}},
    })
}

struct Scenario {
    name: &'static str,
    index: &'static str,
    body: Value,
    expected: (u64, usize, u64),
}

fn run_once(state: &AppState, scenario: &Scenario, measured: bool) -> (u64, u64, u64, u64, u64) {
    let request = parse_search_request(&scenario.body.to_string()).expect("valid request");
    let hwm_before = vm_field("VmHWM:");
    let context = if measured {
        reset_probe();
        ExecutionContext::cancellable().with_memory_limit(u64::MAX, probe_meter)
    } else {
        ExecutionContext::cancellable().with_memory_limit(u64::MAX, thread_heap_bytes)
    };
    let started = Instant::now();
    let result = run_search_with_context(
        state,
        &[scenario.index.to_owned()],
        &request,
        Some(&context),
    );
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let response = result.expect("search ok");
    let answer = serde_json::to_value(&response).expect("response serializes");
    let terms = &answer["aggregations"]["v"];
    let total = answer["hits"]["total"]["value"].as_u64().unwrap_or(0);
    let buckets = terms["buckets"].as_array().map_or(0, Vec::len) as u64;
    let sum_other = terms["sum_other_doc_count"].as_u64().unwrap_or(u64::MAX);
    let (exp_total, exp_buckets, exp_sum_other) = scenario.expected;
    assert_eq!(
        (total, buckets as usize, sum_other),
        (exp_total, exp_buckets, exp_sum_other),
        "{}: frozen semantics drifted",
        scenario.name
    );
    assert_eq!(answer["timed_out"], false, "{}", scenario.name);
    eprintln!(
        "TERMS429_REF scenario={} measured={measured} total={total} buckets={buckets} sum_other={sum_other} elapsed_ms={elapsed_ms} peak_thread={} peak_alloc_delta={} peak_rss_delta_kb={} meter_calls={} hwm_delta_kb={}",
        scenario.name,
        context.peak_memory(),
        MAX_ALLOC_DELTA.load(Ordering::Relaxed),
        MAX_RSS_DELTA_KB.load(Ordering::Relaxed),
        METER_CALLS.load(Ordering::Relaxed),
        vm_field("VmHWM:").saturating_sub(hwm_before),
    );
    (
        context.peak_memory(),
        MAX_ALLOC_DELTA.load(Ordering::Relaxed),
        MAX_RSS_DELTA_KB.load(Ordering::Relaxed),
        vm_field("VmHWM:").saturating_sub(hwm_before),
        elapsed_ms,
    )
}

#[test]
#[ignore = "heavy lot-0 reference probe: builds TERMS429_N docs in two indexes; run with --ignored --nocapture"]
fn terms429_memory_reference() {
    let n: usize = std::env::var("TERMS429_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100_000);
    let only = std::env::var("TERMS429_ONLY").unwrap_or_default();
    let started = Instant::now();
    let state = AppState::default();
    build_thin_index(&state, n);
    build_fat_index(&state, n);
    eprintln!(
        "TERMS429_REF_INDEX n={n} build_ms={} rss_kb={} hwm_kb={} alloc={}",
        started.elapsed().as_millis(),
        vm_field("VmRSS:"),
        vm_field("VmHWM:"),
        process_allocated(),
    );

    let g0_end = n * 7_778 / 10_000;
    let match_all = json!({"match_all": {}});
    // Exclusion inactive : meme selection que match_all (les documents
    // pays=xx sont tous les documents), mais servie par le general
    // aujourd'hui — le couple a selection constante du lot 2.
    let inactive = json!({"bool": {
        "must": [{"term": {"pays": "xx"}}],
        "must_not": [{"term": {"grp": "never"}}],
    }});
    let mustnot_g0 = json!({"bool": {
        "must": [{"term": {"pays": "xx"}}],
        "must_not": [{"term": {"grp": "g0"}}],
    }});
    let all_code_hi = oracle((0..n).map(code_hi));
    let kept_code_hi = oracle((g0_end..n).map(code_hi));
    let all_ville_kw = oracle((0..n).map(|i| format!("ville-{:03}", i % 100)));
    let kept_commune = oracle((g0_end..n).map(|i| format!("Commune{:03}", i % 100)));
    // Lot 3 : meme selection constante (100 000 conserves) que
    // `fat_gen_inactive_codehi_s10`, mais le champ agrege
    // `COMMUNE_NAISSANCE.raw` (sous-champ) declinerait la voie
    // doc-values migree du lot 2a : avant le lot 3, ce scenario
    // retenait donc les arbres _source gras sur le chemin general
    // (pic de la classe 482 276 216 o du lot 0) ; apres, il mesure
    // le collecteur en streaming sur la meme selection.
    let all_commune = oracle((0..n).map(|i| format!("Commune{:03}", i % 100)));
    let scenarios = vec![
        Scenario {
            name: "thin_dv_matchall_codehi_s10",
            index: "thin",
            body: terms_body(match_all.clone(), "code_hi"),
            expected: all_code_hi,
        },
        Scenario {
            name: "thin_gen_inactive_codehi_s10",
            index: "thin",
            body: terms_body(inactive.clone(), "code_hi"),
            expected: all_code_hi,
        },
        Scenario {
            name: "thin_gen_mustnot_g0_codehi_s10",
            index: "thin",
            body: terms_body(mustnot_g0.clone(), "code_hi"),
            expected: kept_code_hi,
        },
        Scenario {
            name: "thin_dv_matchall_villekw_s10",
            index: "thin",
            body: terms_body(match_all.clone(), "ville_kw"),
            expected: all_ville_kw,
        },
        Scenario {
            name: "fat_dv_matchall_codehi_s10",
            index: "fat",
            body: terms_body(match_all.clone(), "code_hi"),
            expected: all_code_hi,
        },
        Scenario {
            name: "fat_gen_inactive_codehi_s10",
            index: "fat",
            body: terms_body(inactive.clone(), "code_hi"),
            expected: all_code_hi,
        },
        Scenario {
            name: "fat_gen_mustnot_g0_codehi_s10",
            index: "fat",
            body: terms_body(mustnot_g0.clone(), "code_hi"),
            expected: kept_code_hi,
        },
        Scenario {
            name: "fat_gen_mustnot_g0_commune_raw_s10",
            index: "fat",
            body: terms_body(mustnot_g0.clone(), "COMMUNE_NAISSANCE.raw"),
            expected: kept_commune,
        },
        Scenario {
            name: "fat_gen_inactive_villekw_s10",
            index: "fat",
            body: terms_body(inactive.clone(), "ville_kw"),
            expected: all_ville_kw,
        },
        Scenario {
            name: "fat_gen_inactive_commune_raw_s10",
            index: "fat",
            body: terms_body(inactive, "COMMUNE_NAISSANCE.raw"),
            expected: all_commune,
        },
    ];
    for scenario in scenarios
        .iter()
        .filter(|s| only.is_empty() || s.name.contains(&only))
    {
        // Chauffe non mesuree (init paresseuse du worker + caches).
        run_once(&state, scenario, false);
        let (peak_thread, peak_alloc, peak_rss_kb, hwm_delta_kb, elapsed_ms) =
            run_once(&state, scenario, true);
        println!(
            "TERMS429_REF n={} scenario={} peak_thread_bytes={} peak_alloc_delta_bytes={} peak_rss_delta_kb={} hwm_delta_kb={} elapsed_ms={}",
            n, scenario.name, peak_thread, peak_alloc, peak_rss_kb, hwm_delta_kb, elapsed_ms,
        );
    }
}

/// Terms429 lot 3 re-review2 P1-3: the intermediate peak between
/// checkpoints. The streaming walk holds only the per-key counts map
/// (99_000 distinct keys); the finalization then reconstructs a
/// second map, rebuilds a 99_000-entry vector and stable-sorts it
/// (scratch buffer included) — all freed again before the old
/// post-finalization poll, which therefore passed a budget the sort
/// had blown through. Post-fix the reconstruction and the sort poll /
/// sample the high-water mark, and the next checkpoint refuses
/// against that sampled peak.
///
/// `PEAK_LIMIT` sits between the walk peak (counts map + candidate
/// ids, sampled at the pre-finalization poll) and the intermediate
/// peak (reconstruction + vector + sort scratch, sampled during
/// finalization): a limit in that band is refused typed 429 only
/// because of the intermediate peak, while the final state
/// (10 buckets) fits it comfortably. Measured on the reference
/// machine: unlimited sampled peak 48_238_528 o; a 32_000_000 o cap
/// refuses during the walk itself (sampled 32_124_352 o at refusal),
/// a 36_000_000 o cap already refuses at finalization with the full
/// intermediate peak sampled — the walk peak lies in (32M, 36M], so
/// 40_000_000 o sits in the band with margin on both sides. Env
/// `TERMS429_PEAK_LIMIT` overrides the constant for re-derivation on
/// another machine; `0` is probe-only and prints the unlimited peak.
const PEAK_LIMIT: u64 = 40_000_000;

#[test]
#[ignore = "heavy lot-3 intermediate-peak probe: builds 100k docs; run with --ignored --nocapture"]
fn terms429_intermediate_sort_peak_refused() {
    let state = AppState::default();
    let properties = json!({
        "pays": {"type": "keyword"},
        "grp": {"type": "keyword"},
        "code_kw": {"type": "keyword"},
        "nom": {"type": "keyword"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("peak mapping");
    state.create_index("peak429", Some(mapping), json!({}), Default::default());
    for chunk_start in (0..100_000).step_by(1_000) {
        let writes = (chunk_start..chunk_start + 1_000)
            .map(|i| DocumentWriteOperation::Index {
                index: "peak429".to_owned(),
                id: format!("d{i:06}"),
                source: json!({
                    "pays": "xx",
                    "grp": if i < 1_000 { "g0" } else { "g1" },
                    "code_kw": format!("c{i:06}"),
                    "nom": format!("n{}", i % 100),
                }),
            })
            .collect();
        write_all(&state, "peak429", writes);
    }
    state.refresh_index("peak429").expect("peak refresh");

    let body = terms_body(
        json!({"bool": {
            "must": [{"term": {"pays": "xx"}}],
            "must_not": [{"term": {"grp": "g0"}}],
        }}),
        "code_kw",
    );
    let request = parse_search_request(&body.to_string()).expect("valid request");
    let run = |limit: u64| {
        let context = ExecutionContext::cancellable().with_memory_limit(limit, thread_heap_bytes);
        let result =
            run_search_with_context(&state, &["peak429".to_owned()], &request, Some(&context));
        (context.peak_memory(), result)
    };
    let assert_buckets = |response: &surch_api::search::SearchResponse| {
        let answer = serde_json::to_value(response).expect("response serializes");
        assert_eq!(answer["hits"]["total"]["value"], 99_000, "{answer}");
        let buckets = answer["aggregations"]["v"]["buckets"]
            .as_array()
            .expect("terms buckets");
        assert_eq!(buckets.len(), 10, "{answer}");
        assert_eq!(buckets[0]["key"], "c001000", "{answer}");
        assert_eq!(buckets[9]["key"], "c001009", "{answer}");
        assert_eq!(
            answer["aggregations"]["v"]["sum_other_doc_count"], 98_990,
            "{answer}"
        );
        assert_eq!(answer["timed_out"], false, "{answer}");
    };

    // Warm-up (lazy init), then the unlimited sampled peak: with the
    // re-review2 sampling this is the intermediate finalization peak.
    let (_, warm) = run(u64::MAX);
    assert_buckets(&warm.expect("warm-up search"));
    let (peak_unlimited, measured) = run(u64::MAX);
    assert_buckets(&measured.expect("measured search"));
    eprintln!("TERMS429_PEAK unlimited_peak={peak_unlimited}");

    let limit: u64 = std::env::var("TERMS429_PEAK_LIMIT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(PEAK_LIMIT);
    if limit == 0 {
        eprintln!("TERMS429_PEAK probe-only: set TERMS429_PEAK_LIMIT to re-derive the band");
        return;
    }
    assert!(
        limit < peak_unlimited,
        "limit {limit} must sit below the intermediate peak {peak_unlimited}"
    );

    // Refused typed 429, with the sampled high-water mark over the
    // budget even though the final state (10 buckets) fits it.
    let (peak_limited, refused) = run(limit);
    let error = refused.expect_err("the intermediate peak must be refused");
    eprintln!(
        "TERMS429_PEAK limit={limit} refused_status={} peak_sampled={peak_limited} error={error:?}",
        error.status
    );
    assert_eq!(error.status, 429, "{error:?}");
    assert!(
        peak_limited > limit,
        "high-water {peak_limited} must exceed the budget {limit}"
    );

    // At the unlimited peak the same request serves exactly, and the
    // heap it retains afterwards is a small fraction of the budget:
    // the refusal above is the intermediate peak alone.
    let heap_before = thread_heap_bytes();
    let (peak_ok, served) = run(peak_unlimited);
    let served_response = served.expect("search at the measured peak");
    assert_buckets(&served_response);
    drop(served_response);
    let heap_after = thread_heap_bytes();
    eprintln!(
        "TERMS429_PEAK final_state_heap_delta={} limit={limit} peak_ok={peak_ok}",
        heap_after.saturating_sub(heap_before),
    );
    assert!(
        heap_after.saturating_sub(heap_before) < i64::try_from(limit / 4).unwrap_or(i64::MAX),
        "the final state fits well inside the refused budget"
    );
}

/// Design revision D3: jemalloc observation of the real sort scratch
/// on an isolated sorted input (512 distinct keys, count 1, `size`
/// 10 — the unit twin `lot3_sorted_512_scratch_is_sampled` pins the
/// sampling; this pins that the stable sort really allocates its
/// scratch buffer before the first comparison on this toolchain).
/// The inactive-`must_not` selection keeps the historical general
/// selection (the streaming collector serves it and shares the same
/// finalizer, so the scratch observation holds either way). The
/// process-allocated delta also carries the counts map / vector
/// coexistence; only the semantics (total, buckets, sum_other) are
/// asserted, the bytes are printed for the record.
#[test]
#[ignore = "heavy lot-3 sorted-512 scratch probe: run with --ignored --nocapture"]
fn terms429_sorted512_scratch_observed() {
    let state = AppState::default();
    let properties = json!({
        "code_kw": {"type": "keyword"},
        "pays": {"type": "keyword"},
        "grp": {"type": "keyword"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("sorted512 mapping");
    state.create_index("sorted512", Some(mapping), json!({}), Default::default());
    let writes: Vec<DocumentWriteOperation> = (0..512)
        .map(|i| DocumentWriteOperation::Index {
            index: "sorted512".to_owned(),
            id: format!("d{i:04}"),
            source: json!({"pays": "xx", "grp": "g1", "code_kw": format!("k{i:03}")}),
        })
        .collect();
    write_all(&state, "sorted512", writes);
    state.refresh_index("sorted512").expect("sorted512 refresh");

    let scenario = Scenario {
        name: "sorted512_inactive_codekw_s10",
        index: "sorted512",
        body: terms_body(
            json!({"bool": {
                "must": [{"term": {"pays": "xx"}}],
                "must_not": [{"term": {"grp": "never"}}],
            }}),
            "code_kw",
        ),
        expected: (512, 10, 502),
    };
    // Warm-up (unmeasured meter), then the measured run.
    run_once(&state, &scenario, false);
    let (peak_thread, peak_alloc, _rss, _hwm, _elapsed) = run_once(&state, &scenario, true);
    eprintln!(
        "TERMS429_SORTED512 peak_thread_bytes={peak_thread} peak_alloc_delta_bytes={peak_alloc} meter_calls={}",
        METER_CALLS.load(Ordering::Relaxed)
    );
}

/// Design revision D3 (re-review): isolated attribution of the stable
/// sort scratch. A pre-sorted vector of 512 keys (same shape as the
/// finalizer: count ties broken by ascending key) is sorted alone —
/// no index, no request — while the comparator records the thread
/// heap at the first comparison. Rust allocates the scratch before
/// the first comparison, so the during-comparisons reading must
/// exceed the pre-sort reading by the scratch, and fall back after
/// the sort frees it. This isolates the buffer the whole-request
/// probe above cannot attribute (counts map / vector coexistence).
#[test]
#[ignore = "heavy lot-3 sorted-512 isolated scratch probe: run with --ignored --nocapture"]
fn terms429_sorted512_scratch_isolated() {
    use std::sync::atomic::AtomicI64;

    fn sort_once() -> (i64, i64, i64, usize) {
        let mut entries: Vec<(u32, String, u64)> = (0..512)
            .map(|i| (i, format!("k{i:03}"), 1_u64))
            .collect();
        let before = thread_heap_bytes();
        let during = AtomicI64::new(i64::MIN);
        let mut comparisons = 0_usize;
        entries.sort_by(|left, right| {
            if comparisons == 0 {
                during.store(thread_heap_bytes(), Ordering::Relaxed);
            }
            comparisons += 1;
            right.2.cmp(&left.2).then_with(|| left.0.cmp(&right.0))
        });
        let after = thread_heap_bytes();
        assert!(
            entries.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "the isolated sort must leave the keys ordered"
        );
        (
            during.load(Ordering::Relaxed),
            before,
            after,
            comparisons,
        )
    }

    // Warm-up (prime the thread counters / allocator bins), then the
    // measured window: sort alone, nothing else allocated inside it.
    let _ = sort_once();
    let (during, before, after, comparisons) = sort_once();
    eprintln!(
        "TERMS429_SORTED512_ISOLATED before={before} during={during} after={after} scratch_delta={} comparisons={comparisons}",
        during - before
    );
    assert_eq!(comparisons, 511, "sorted 512 keys on Rust 1.96");
    assert!(
        during > before,
        "the sort scratch must be live during the comparisons: before={before} during={during}"
    );
    assert!(
        after <= during,
        "the scratch is freed when the sort returns: during={during} after={after}"
    );
}
