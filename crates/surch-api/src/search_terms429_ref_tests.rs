//! Lot 0 terms429 (conception clean §9 lot 0, relecture P1-2, revision
//! architecte `terms429-revision-astra-2712.md` §P1-2) : references
//! differentielles `must_not` x champ agrege valant `""`.
//!
//! Ces tests FIGENT le comportement actuel, sans le changer :
//! - sous-champ Postings (mapping deces, forme F16) : depuis les fusions
//!   #109 (`3fd48df` sur main, terme vide indexe en postings : `81dd328`)
//!   et #110 (`ec286bb`), les trois voies conservent le bucket `""` —
//!   general, doc-values filtre (colonne) et marche vocabulaire
//!   whole-index (`term_doc_freqs`, dont le dictionnaire contient
//!   desormais la cle `""`). Souvenir historique date : la reference
//!   gelee a `cb48b31` (base `a473fd2`, avant #109) attendait la perte
//!   du bucket par la marche vocabulaire, le terme vide n'entrant alors
//!   jamais dans les postings ; #109 a restaure la parite Lucene (le
//!   terme `""` d'un keyword est indexe), donc cette perte — qui
//!   motivait a l'epoque le declin §P1-2 pour cette forme — n'existe
//!   plus. La politique d'admission du lot 2 ci-dessous reste inchangee.
//! - keyword de premier niveau contenant `""` : `""` classe le champ
//!   `KIND_OTHER`, `doc_value_kind` renvoie `None` et les doc-values
//!   declinent deja aujourd'hui, force compris (general conserve).
//! - sous-champ servi par colonne dans le fixture maison : les
//!   doc-values conservent le bucket (forme que la revision n'admet
//!   pour les requetes migrees qu'au lot 2b certifie).
//!
//! Cible d'admission du lot 2 (revision §P1-2, NON implementee ici) :
//! keyword premier niveau seulement si `doc_value_kind == Some(String)`
//! et couverture postings certifiee ; sous-champ seulement sur colonne
//! certifiee au lot 2b ; Postings/Source : declin vers le general.

use std::collections::BTreeMap;

use serde_json::{json, Value};
use surch_index::mapping::IndexMapping;

use super::doc_values_aggs::{
    set_doc_values_aggs_override_for_test, set_list_build_max_docs_for_test,
    take_doc_values_aggs_served_for_test,
};
use super::l1c_tests::{build, serialized, Layout};
use super::{
    handle_scroll, handle_search, hash_search_body, parse_search_request, run_search_checked,
    run_search_with_context, set_streaming_terms_disabled_for_test,
    take_dbg_general_path_total_for_test, take_full_scan_fallbacks_for_test,
    take_streaming_terms_served_for_test, DISK_SCORE_BATCHES,
};
use crate::state::{
    arm_terms_ready_transition_op_for_test, arm_terms_ready_transitions_for_test,
    inject_term_read_error_for_field_for_test, AppState, DocumentWriteOperation,
    DocumentWriteResult,
};

fn buckets(response: &Value) -> BTreeMap<String, u64> {
    response["aggregations"]["values"]["buckets"]
        .as_array()
        .expect("terms buckets")
        .iter()
        .map(|bucket| {
            (
                bucket["key"].as_str().expect("string key").to_owned(),
                bucket["doc_count"].as_u64().expect("document count"),
            )
        })
        .collect()
}

fn run(state: &AppState, index: &str, body: &Value, mode: Option<bool>) -> (Value, usize) {
    let request = parse_search_request(&body.to_string()).expect("valid request");
    take_doc_values_aggs_served_for_test();
    set_doc_values_aggs_override_for_test(mode);
    let result = run_search_checked(state, &[index.to_owned()], &request);
    set_doc_values_aggs_override_for_test(None);
    let served = take_doc_values_aggs_served_for_test() as usize;
    let response = result.expect("search succeeds");
    assert!(!response.timed_out);
    (
        serde_json::from_str(&serialized(response)).expect("search JSON"),
        served,
    )
}

fn terms_body(query: Value, field: &str) -> Value {
    json!({
        "size": 0,
        "track_total_hits": true,
        "query": query,
        "aggs": {
            "values": {"terms": {"field": field, "size": 10}},
            "distinct": {"cardinality": {"field": field}},
        },
    })
}

fn assert_terms(response: &Value, total: u64, expected: &[(&str, u64)]) {
    assert_eq!(response["hits"]["total"]["value"], total, "{response}");
    assert_eq!(
        buckets(response),
        expected
            .iter()
            .map(|(k, v)| ((*k).to_owned(), *v))
            .collect()
    );
    assert_eq!(
        response["aggregations"]["distinct"]["value"],
        expected.len(),
        "{response}"
    );
}

// ---------------------------------------------------------------------
// Fixture maison (RAM) : ville textuel + ville.raw, ville_kw keyword.
// Selection gardee : must pays=xx + must_not grp=g0 == d1..d4 (total 4).
// ---------------------------------------------------------------------

const REF_INDEX: &str = "ref429";

fn build_ref_state() -> AppState {
    let state = AppState::default();
    let properties = json!({
        "ville": {"type": "text", "fields": {"raw": {"type": "keyword"}}},
        "ville_kw": {"type": "keyword"},
        "grp": {"type": "keyword"},
        "pays": {"type": "keyword"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("mapping");
    state.create_index(REF_INDEX, Some(mapping), json!({}), Default::default());
    let docs = [
        (
            "d0",
            json!({"pays": "xx", "grp": "g0", "ville": "", "ville_kw": ""}),
        ),
        (
            "d1",
            json!({"pays": "xx", "grp": "g1", "ville": "", "ville_kw": ""}),
        ),
        (
            "d2",
            json!({"pays": "xx", "grp": "g1", "ville": "Lyon", "ville_kw": "lyon"}),
        ),
        (
            "d3",
            json!({"pays": "xx", "grp": "g1", "ville": ["Lyon", ""], "ville_kw": ["lyon", ""]}),
        ),
        ("d4", json!({"pays": "xx", "grp": "g1"})),
    ];
    let writes: Vec<DocumentWriteOperation> = docs
        .into_iter()
        .map(|(id, source)| DocumentWriteOperation::Index {
            index: REF_INDEX.to_owned(),
            id: id.to_owned(),
            source,
        })
        .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
    state.refresh_index(REF_INDEX).expect("refresh");
    state
}

fn ref_general_query() -> Value {
    json!({"bool": {
        "must": [{"term": {"pays": "xx"}}],
        "must_not": [{"term": {"grp": "g0"}}],
    }})
}

fn ref_dv_query() -> Value {
    json!({"bool": {
        "must": [{"term": {"pays": "xx"}}, {"term": {"grp": "g1"}}],
    }})
}

/// Exclusion inactive : ne retire aucun document (selection = les 5
/// documents pays=xx). Reference a selection constante du lot 0 : le
/// gain du lot 2 se mesurera must_not inactif (general aujourd'hui)
/// contre la meme selection une fois admise (conception §3a/§10.1).
fn ref_inactive_query() -> Value {
    json!({"bool": {
        "must": [{"term": {"pays": "xx"}}],
        "must_not": [{"term": {"grp": "never"}}],
    }})
}

#[test]
fn top_level_keyword_empty_string_declines_doc_values() {
    let state = build_ref_state();
    // Aujourd'hui : `""` dans le champ le classe KIND_OTHER et
    // `doc_value_kind` declinant, aucune forme (must_not, positive,
    // forcee) n'est servie par les doc-values sur ville_kw.
    for query in [ref_general_query(), ref_dv_query()] {
        for mode in [None, Some(true), Some(false)] {
            let (response, served) = run(
                &state,
                REF_INDEX,
                &terms_body(query.clone(), "ville_kw"),
                mode,
            );
            assert_eq!(served, 0, "mode={mode:?}");
            assert_terms(&response, 4, &[("", 2), ("lyon", 2)]);
        }
    }
    // Exclusion inactive : selection constante (5 documents), toujours
    // le general aujourd'hui.
    let (response, served) = run(
        &state,
        REF_INDEX,
        &terms_body(ref_inactive_query(), "ville_kw"),
        None,
    );
    assert_eq!(served, 0);
    assert_terms(&response, 5, &[("", 3), ("lyon", 2)]);
}

#[test]
fn subfield_column_empty_string_kept_by_doc_values() {
    let state = build_ref_state();
    // must_not : general aujourd'hui, force doc-values compris.
    for mode in [None, Some(true), Some(false)] {
        let (response, served) = run(
            &state,
            REF_INDEX,
            &terms_body(ref_general_query(), "ville.raw"),
            mode,
        );
        assert_eq!(served, 0, "mode={mode:?}");
        assert_terms(&response, 4, &[("", 2), ("Lyon", 2)]);
    }
    // Equivalent positif : doc-values, meme reponse (bucket "" conserve).
    let (response, served) = run(
        &state,
        REF_INDEX,
        &terms_body(ref_dv_query(), "ville.raw"),
        None,
    );
    assert_eq!(served, 1);
    assert_terms(&response, 4, &[("", 2), ("Lyon", 2)]);
    // Exclusion inactive : meme selection (5) que le positif pays=xx,
    // servie par le general aujourd'hui — reference du gain lot 2.
    let (general, served) = run(
        &state,
        REF_INDEX,
        &terms_body(ref_inactive_query(), "ville.raw"),
        None,
    );
    assert_eq!(served, 0);
    assert_terms(&general, 5, &[("", 3), ("Lyon", 2)]);
    let positive = json!({"bool": {"must": [{"term": {"pays": "xx"}}]}});
    let (dv, served) = run(&state, REF_INDEX, &terms_body(positive, "ville.raw"), None);
    assert_eq!(served, 1);
    assert_terms(&dv, 5, &[("", 3), ("Lyon", 2)]);
    assert_eq!(buckets(&general), buckets(&dv));
}

// ---------------------------------------------------------------------
// Sous-champ Postings (mapping deces reel, meme forme que le test F16
// `f16_empty_string_city_value_counts_empty_key_on_all_paths`) : le
// document multivalué route la marche vocabulaire whole-index sur
// Postings. Depuis #109 (main `3fd48df`), la cle vide est dans le
// dictionnaire et la marche la compte comme les deux autres voies ;
// a `cb48b31` (avant #109) elle la perdait — voir l'en-tete du module.
// ---------------------------------------------------------------------

#[tokio::test]
async fn subfield_postings_mustnot_empty_string_pinned_divergence() {
    let docs: [(String, Value); 6] = [
        (
            "excluded".into(),
            json!({"SEXE": "M", "COMMUNE_NAISSANCE": "Excludedville"}),
        ),
        (
            "empty".into(),
            json!({"SEXE": "F", "COMMUNE_NAISSANCE": ""}),
        ),
        (
            "aubelune".into(),
            json!({"SEXE": "F", "COMMUNE_NAISSANCE": "Aubelune"}),
        ),
        (
            "both".into(),
            json!({"SEXE": "F", "COMMUNE_NAISSANCE": ["Belrivage", "Aubelune"]}),
        ),
        (
            "dashes".into(),
            json!({"SEXE": "F", "COMMUNE_NAISSANCE": "--"}),
        ),
        ("absent".into(), json!({"SEXE": "F"})),
    ];
    let field = "COMMUNE_NAISSANCE.raw";
    // Meme selection (les 5 documents F) des deux formes filtrees.
    let general_query = json!({"bool": {"must_not": [{"term": {"SEXE": "M"}}]}});
    let dv_query = json!({"bool": {"must": [{"term": {"SEXE": "F"}}]}});
    let whole_index_body = json!({
        "size": 0,
        "track_total_hits": true,
        "aggs": {
            "values": {"terms": {"field": field, "size": 10}},
            "distinct": {"cardinality": {"field": field}},
        },
    });
    let filtered = [("", 1), ("  ", 1), ("aubelune", 2), ("belrivage", 1)];
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;

        // must_not : general aujourd'hui, force doc-values compris.
        for mode in [None, Some(true)] {
            let (response, served) = run(
                &state,
                "deces",
                &terms_body(general_query.clone(), field),
                mode,
            );
            assert_eq!(served, 0, "{layout:?} mode={mode:?}");
            assert_terms(&response, 5, &filtered);
        }
        // Equivalent positif filtre : doc-values, bucket "" conserve.
        let (response, served) = run(&state, "deces", &terms_body(dv_query.clone(), field), None);
        assert_eq!(served, 1, "{layout:?}");
        assert_terms(&response, 5, &filtered);

        // Marche vocabulaire whole-index (aucune requete) : depuis
        // #109, doc-values conserve le bucket "" comme le general
        // force (parite restauree ; avant #109, la marche le perdait).
        let (dv, served) = run(&state, "deces", &whole_index_body, None);
        assert_eq!(served, 1, "{layout:?}");
        assert_terms(
            &dv,
            6,
            &[
                ("", 1),
                ("  ", 1),
                ("aubelune", 2),
                ("belrivage", 1),
                ("excludedville", 1),
            ],
        );
        let (general, served) = run(&state, "deces", &whole_index_body, Some(false));
        assert_eq!(served, 0, "{layout:?}");
        assert_terms(
            &general,
            6,
            &[
                ("", 1),
                ("  ", 1),
                ("aubelune", 2),
                ("belrivage", 1),
                ("excludedville", 1),
            ],
        );
        // Relations exactes : general whole-index moins le document
        // exclu == reponse must_not actuelle ; doc-values whole-index
        // == general whole-index (parite post-#109, bucket "" compris).
        let mut expected = buckets(&general);
        expected.remove("excludedville");
        assert_eq!(
            expected,
            filtered
                .iter()
                .map(|(k, v)| ((*k).to_owned(), *v))
                .collect()
        );
        assert_eq!(buckets(&general), buckets(&dv), "{layout:?}");
    }
}

// ---------------------------------------------------------------------
// Lot 2a terms429 (revision architecte P1-1/P1-2) : les exclusions
// `term` exactes sur champs certifies sont servies par les doc-values
// sous garde unique (`with_materialized_terms_reader`) ; tout le reste
// decline vers le general sans resultat partiel. Admission par champ
// agrege : keyword top-level `doc_value_kind == Some(String)` seulement
// (un `""` classe le champ KIND_OTHER, donc le bucket "" top-level
// reste conserve par le DECLIN — epingles lot 0 ci-dessus inchangees) ;
// sous-champ (Postings ou colonne) : declin 2a (2b viendra).
// ---------------------------------------------------------------------

const LOT2A_INDEX: &str = "lot2a";

fn lot2a_properties() -> Value {
    json!({
        "ville": {"type": "text", "fields": {"raw": {"type": "keyword"}}},
        "code_kw": {"type": "keyword"},
        "grp": {"type": "keyword"},
        "pays": {"type": "keyword"},
    })
}

fn lot2a_docs() -> Vec<(String, Value)> {
    [
        (
            "a0",
            json!({"pays": "xx", "grp": "g0", "code_kw": "c1", "ville": "Excluded"}),
        ),
        (
            "a1",
            json!({"pays": "xx", "grp": "g1", "code_kw": "c1", "ville": "Alpha"}),
        ),
        (
            "a2",
            json!({"pays": "xx", "grp": "g1", "code_kw": "c2", "ville": "Beta"}),
        ),
        (
            "a3",
            json!({"pays": "xx", "grp": "g1", "code_kw": "c2", "ville": ["Beta", "Gamma"]}),
        ),
        (
            "a4",
            json!({"pays": "yy", "grp": "g1", "code_kw": "c1", "ville": "Alpha"}),
        ),
        ("a5", json!({"pays": "xx", "grp": "g2", "code_kw": "c3"})),
    ]
    .into_iter()
    .map(|(id, source)| (id.to_owned(), source))
    .collect()
}

fn write_lot2a_docs(state: &AppState, docs: Vec<(String, Value)>) {
    let writes: Vec<DocumentWriteOperation> = docs
        .into_iter()
        .map(|(id, source)| DocumentWriteOperation::Index {
            index: LOT2A_INDEX.to_owned(),
            id,
            source,
        })
        .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
    state.refresh_index(LOT2A_INDEX).expect("refresh");
}

fn build_lot2a_state() -> AppState {
    let state = AppState::default();
    let mapping = IndexMapping::from_properties_value(&lot2a_properties()).expect("lot2a mapping");
    state.create_index(LOT2A_INDEX, Some(mapping), json!({}), Default::default());
    write_lot2a_docs(&state, lot2a_docs());
    state
}

fn without_took(mut response: Value) -> Value {
    response
        .as_object_mut()
        .expect("response object")
        .remove("took");
    response
}

fn assert_parity(doc_values: &Value, general: &Value) {
    assert_eq!(
        without_took(doc_values.clone()),
        without_took(general.clone()),
        "full response parity (took aside)"
    );
}

fn sum_other(response: &Value) -> u64 {
    response["aggregations"]["values"]["sum_other_doc_count"]
        .as_u64()
        .expect("sum_other_doc_count")
}

/// must pays=xx + must_not grp=g0 sur le fixture lot2a :
/// selection a1,a2,a3,a5 (total 4) ; code_kw c1:1 c2:2 c3:1.
fn lot2a_query() -> Value {
    json!({"bool": {
        "must": [{"term": {"pays": "xx"}}],
        "must_not": [{"term": {"grp": "g0"}}],
    }})
}

#[test]
fn lot2a_certified_mustnot_served_by_doc_values_with_full_parity() {
    let state = build_lot2a_state();
    let (dv, served) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(lot2a_query(), "code_kw"),
        Some(true),
    );
    assert_eq!(
        served, 1,
        "certified must_not must migrate to doc-values: {dv}"
    );
    assert_terms(&dv, 4, &[("c1", 1), ("c2", 2), ("c3", 1)]);
    assert_eq!(sum_other(&dv), 0);
    let (general, served) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(lot2a_query(), "code_kw"),
        Some(false),
    );
    assert_eq!(served, 0);
    assert_parity(&dv, &general);
    // Petit ensemble en auto : le seuil historique decline toujours
    // (route inchangee), reponse identique.
    let (auto, served) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(lot2a_query(), "code_kw"),
        None,
    );
    assert_eq!(served, 0);
    assert_parity(&auto, &general);
    // sum_other_doc_count sous size borne, des deux routes.
    let small_body = json!({
        "size": 0, "track_total_hits": true, "query": lot2a_query(),
        "aggs": {"values": {"terms": {"field": "code_kw", "size": 2}}},
    });
    let (dv2, served) = run(&state, LOT2A_INDEX, &small_body, Some(true));
    assert_eq!(served, 1);
    assert_eq!(
        buckets(&dv2),
        BTreeMap::from([("c1".to_owned(), 1), ("c2".to_owned(), 2)])
    );
    assert_eq!(sum_other(&dv2), 1, "{dv2}");
    let (gen2, _) = run(&state, LOT2A_INDEX, &small_body, Some(false));
    assert_parity(&dv2, &gen2);
}

#[test]
fn lot2a_inactive_pure_negative_and_overlapping_exclusions() {
    let state = build_lot2a_state();
    type Case = (Value, u64, Vec<(&'static str, u64)>);
    let cases: Vec<Case> = vec![
        // Exclusion inactive : selection constante (5 documents pays=xx).
        (
            json!({"bool": {
                "must": [{"term": {"pays": "xx"}}],
                "must_not": [{"term": {"grp": "never"}}],
            }}),
            5,
            vec![("c1", 2), ("c2", 2), ("c3", 1)],
        ),
        // Bool purement negatif : depart des documents vivants.
        (
            json!({"bool": {"must_not": [{"term": {"grp": "g0"}}]}}),
            5,
            vec![("c1", 2), ("c2", 2), ("c3", 1)],
        ),
        // Exclusions repetees et recouvrantes.
        (
            json!({"bool": {
                "must": [{"term": {"pays": "xx"}}],
                "must_not": [{"term": {"grp": "g0"}}, {"term": {"grp": "g0"}}, {"term": {"grp": "g1"}}],
            }}),
            1,
            vec![("c3", 1)],
        ),
        // Exclusion totale de la selection positive.
        (
            json!({"bool": {
                "must": [{"term": {"pays": "xx"}}],
                "must_not": [{"term": {"pays": "xx"}}],
            }}),
            0,
            vec![],
        ),
        // filter positif + match_all dans must.
        (
            json!({"bool": {
                "filter": [{"term": {"pays": "xx"}}],
                "must": [{"match_all": {}}],
                "must_not": [{"term": {"grp": "g0"}}],
            }}),
            4,
            vec![("c1", 1), ("c2", 2), ("c3", 1)],
        ),
    ];
    for (query, total, expected) in cases {
        let (dv, served) = run(
            &state,
            LOT2A_INDEX,
            &terms_body(query.clone(), "code_kw"),
            Some(true),
        );
        assert_eq!(served, 1, "query={query}");
        assert_terms(&dv, total, &expected);
        let (general, served) = run(
            &state,
            LOT2A_INDEX,
            &terms_body(query, "code_kw"),
            Some(false),
        );
        assert_eq!(served, 0);
        assert_parity(&dv, &general);
    }
}

#[test]
fn lot2a_decline_matrix_keeps_general_route() {
    let state = build_lot2a_state();
    // (i) Exclusion non-term (match) : non certifiee en 2a.
    let match_exclusion = json!({"bool": {
        "must": [{"term": {"pays": "xx"}}],
        "must_not": [{"match": {"grp": "g0"}}],
    }});
    // (ii) Positif non-term (match) : non resolu en 2a.
    let match_positive = json!({"bool": {
        "must": [{"match": {"pays": "xx"}}],
        "must_not": [{"term": {"grp": "g0"}}],
    }});
    // (iii) should present : hors perimetre 2a (§4.1).
    let with_should = json!({"bool": {
        "must": [{"term": {"pays": "xx"}}],
        "should": [{"term": {"code_kw": "c1"}}],
        "must_not": [{"term": {"grp": "g0"}}],
    }});
    // (iv) Exclusion par valeur vide : postings vides mais _source
    // keyword signerait le "" — declin obligatoire.
    let empty_exclusion = json!({"bool": {
        "must": [{"term": {"pays": "xx"}}],
        "must_not": [{"term": {"grp": ""}}],
    }});
    // Revue 2a P1-1 : clause term sur champ text (`ville`, analyse en
    // tokens), sur sous-champ (`ville.raw`) ou sur champ non mappe
    // (`nope`) — aucune n'est certifiee `doc_value_kind == String`
    // a la discipline du champ agrege, donc declin entier meme si
    // les totaux coincident sur ce fixture.
    let text_exclusion = json!({"bool": {
        "must": [{"term": {"pays": "xx"}}],
        "must_not": [{"term": {"ville": "Alpha"}}],
    }});
    let subfield_exclusion = json!({"bool": {
        "must": [{"term": {"pays": "xx"}}],
        "must_not": [{"term": {"ville.raw": "Alpha"}}],
    }});
    let unmapped_exclusion = json!({"bool": {
        "must": [{"term": {"pays": "xx"}}],
        "must_not": [{"term": {"nope": "x"}}],
    }});
    // (iv) retire aucun document au general (aucun grp="") : total 5.
    // text/subfield : retire a1 (ville Alpha, pays xx) : total 4.
    // unmapped : aucun document au general : total 5.
    for (query, total) in [
        (match_exclusion, 4),
        (match_positive, 4),
        (with_should, 4),
        (empty_exclusion, 5),
        (text_exclusion, 4),
        (subfield_exclusion, 4),
        (unmapped_exclusion, 5),
    ] {
        for mode in [None, Some(true)] {
            let (response, served) = run(
                &state,
                LOT2A_INDEX,
                &terms_body(query.clone(), "code_kw"),
                mode,
            );
            assert_eq!(served, 0, "query={query} mode={mode:?}");
            assert_eq!(response["hits"]["total"]["value"], total, "{response}");
        }
    }
    // Requete mixte : un champ certifie + un sous-champ agrege —
    // le declin est entier (P1-2 : chaque champ doit etre certifie).
    let mixed = json!({
        "size": 0, "track_total_hits": true, "query": lot2a_query(),
        "aggs": {
            "values": {"terms": {"field": "code_kw", "size": 10}},
            "sub": {"terms": {"field": "ville.raw", "size": 10}},
        },
    });
    let (response, served) = run(&state, LOT2A_INDEX, &mixed, Some(true));
    assert_eq!(
        served, 0,
        "mixed request must decline as a whole: {response}"
    );
    let (general, _) = run(&state, LOT2A_INDEX, &mixed, Some(false));
    assert_parity(&response, &general);
}

#[test]
fn lot2a_concurrent_delete_transition_answers_one_generation() {
    let state = build_lot2a_state();
    // Publication concurrente deterministe : la suppression de a2
    // (document retenu) atterrit entre la materialisation du dictionnaire
    // et la garde de lecture. La reponse doit etre integralement celle
    // de la generation apres suppression, servie par la voie migree.
    arm_terms_ready_transitions_for_test(&["a2"]);
    let (dv, served) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(lot2a_query(), "code_kw"),
        Some(true),
    );
    assert_eq!(served, 1, "{dv}");
    assert_eq!(state.count(LOT2A_INDEX), 5, "the transition delete landed");
    assert_terms(&dv, 3, &[("c1", 1), ("c2", 1), ("c3", 1)]);
    let (general, _) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(lot2a_query(), "code_kw"),
        Some(false),
    );
    assert_parity(&dv, &general);
}

#[test]
fn lot2a_index_replacement_transition_answers_one_generation() {
    let state = build_lot2a_state();
    // Remplacement complet de l'index (mêmes ids reutilises, valeurs
    // inversees) entre materialisation et garde : la reponse doit etre
    // integralement celle de la NOUVELLE generation.
    let replacement: Vec<(String, Value)> = [
        (
            "a0",
            json!({"pays": "xx", "grp": "g1", "code_kw": "n1", "ville": "Nova"}),
        ),
        (
            "a1",
            json!({"pays": "xx", "grp": "g0", "code_kw": "n2", "ville": "Nova"}),
        ),
        (
            "a2",
            json!({"pays": "yy", "grp": "g1", "code_kw": "n3", "ville": "Nova"}),
        ),
        (
            "a3",
            json!({"pays": "xx", "grp": "g1", "code_kw": "n3", "ville": "Nova"}),
        ),
        (
            "a4",
            json!({"pays": "xx", "grp": "g2", "code_kw": "n1", "ville": "Nova"}),
        ),
        (
            "a5",
            json!({"pays": "xx", "grp": "g1", "code_kw": "n2", "ville": "Nova"}),
        ),
    ]
    .into_iter()
    .map(|(id, source)| (id.to_owned(), source))
    .collect();
    arm_terms_ready_transition_op_for_test(move |state: &AppState| {
        state.delete_index(LOT2A_INDEX);
        let mapping = IndexMapping::from_properties_value(&lot2a_properties()).expect("mapping");
        state.create_index(LOT2A_INDEX, Some(mapping), json!({}), Default::default());
        write_lot2a_docs(state, replacement);
    });
    let (dv, served) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(lot2a_query(), "code_kw"),
        Some(true),
    );
    assert_eq!(served, 1, "{dv}");
    assert_terms(&dv, 4, &[("n1", 2), ("n2", 1), ("n3", 1)]);
    let (general, _) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(lot2a_query(), "code_kw"),
        Some(false),
    );
    assert_parity(&dv, &general);
}

#[test]
fn lot2a_exhausted_retries_decline_to_general() {
    let state = build_lot2a_state();
    // Trois suppressions armees = la borne de reprises : la voie migree
    // decline proprement, le general repond sur la generation finale.
    arm_terms_ready_transitions_for_test(&["a1", "a2", "a3"]);
    let (response, served) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(lot2a_query(), "code_kw"),
        Some(true),
    );
    assert_eq!(
        served, 0,
        "exhausted retries must decline, never a stale answer: {response}"
    );
    assert_eq!(state.count(LOT2A_INDEX), 3, "all armed deletes landed");
    // Restants a0 (pays=xx grp=g0), a4 (pays=yy), a5 (pays=xx grp=g2) :
    // selection = {a5}.
    assert_terms(&response, 1, &[("c3", 1)]);
}

#[test]
fn lot2a_exclusion_read_error_propagates_never_partial() {
    let state = build_lot2a_state();
    inject_term_read_error_for_field_for_test("grp");
    let request = parse_search_request(&terms_body(lot2a_query(), "code_kw").to_string())
        .expect("valid request");
    set_doc_values_aggs_override_for_test(Some(true));
    let result = run_search_checked(&state, &[LOT2A_INDEX.to_owned()], &request);
    set_doc_values_aggs_override_for_test(None);
    let error = result.expect_err("unreadable exclusion postings must propagate");
    assert_eq!(error.status, 500, "{error:?}");
    assert!(
        format!("{error:?}").contains("failed to read postings for term [grp=g0]"),
        "unexpected error: {error:?}"
    );
}

// ---------------------------------------------------------------------
// Revue 2a P1-1 (contre-exemple reproduit par la relecture) : `meta`
// mappe `object`, `_source.meta = {"x":1}`. L'indexeur ecrit le JSON
// serialise dans les postings (`scalar_values`, state.rs).
// Oracle ES 8.6.1 (releve brut, `.remote/es86-object-term-oracle-2712.md`) :
// negatif 5, positif 0, entier 3 — un champ `object` n'a aucun terme
// indexe sur l'objet entier (seuls ses sous-champs existent), donc un
// `term` sur le champ lui-meme ne matche AUCUN document.
// Le commit cde2252 (#109) a borne a tort cet alignement au predicat :
// il serialisait l'objet mappe comme l'indexeur aussi pour un champ
// TYPE `object`. Correctif lot 3 : la serialisation ne vaut que si le
// champ resolu n'est pas de type `object` — l'alignement #109 reste
// entier pour un objet porte par un champ `keyword` (cas l1c
// `f16_object_value_on_erasing_keyword_*`, inchanges). Fix2 (relecture
// codex 2712) : declins bornes aux entrees gardees — candidats
// exacts (`candidate_term_hits`, `documents_for_term*`), comptages
// `_count`, clause TERM de la conjonction rapide, expansions fuzzy
// et feuilles `term` du scoreur ; le predicat `_source` ne produit
// aucun token pour un champ resolu `object` (toute forme stockee)
// et gate la serialisation d'un sous-champ sur le type du champ
// VISE. `served == 0` ne prouve que le declin de la voie doc-values
// (le repli streaming reste possible) : la preuve est la parite
// des totaux general/migree.
// Une clause `term` sur cette chaine reste neanmoins non certifiable
// sous la discipline du champ agrege (`doc_value_kind == String` :
// type non-doc-value ou valeur objet => `KIND_OTHER`). Decline entier.
// ---------------------------------------------------------------------

fn build_lot2a_object_state() -> AppState {
    let state = AppState::default();
    let properties = json!({
        "meta": {"type": "object"},
        "n": {"type": "integer"},
        "code_kw": {"type": "keyword"},
        "grp": {"type": "keyword"},
        "pays": {"type": "keyword"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("object mapping");
    state.create_index(LOT2A_INDEX, Some(mapping), json!({}), Default::default());
    let docs = [
        (
            "b0",
            json!({"pays": "xx", "grp": "g1", "code_kw": "c1", "n": 5, "meta": {"x": 1}}),
        ),
        (
            "b1",
            json!({"pays": "xx", "grp": "g1", "code_kw": "c1", "n": 5, "meta": {"x": 1}}),
        ),
        (
            "b2",
            json!({"pays": "xx", "grp": "g1", "code_kw": "c2", "n": 7, "meta": {"y": 2}}),
        ),
        (
            "b3",
            json!({"pays": "xx", "grp": "g1", "code_kw": "c2", "n": 7, "meta": {"y": 2}}),
        ),
        (
            "b4",
            json!({"pays": "xx", "grp": "g0", "code_kw": "c3", "n": 7}),
        ),
    ]
    .into_iter()
    .map(|(id, source)| (id.to_owned(), source))
    .collect();
    write_lot2a_docs(&state, docs);
    state
}

#[test]
fn lot2a_object_typed_clauses_decline_whole_migration() {
    let state = build_lot2a_object_state();
    // Negatif : exclusion term sur la chaine serialisee de l'objet.
    // Oracle ES 8.6.1 : le champ `object` n'a aucun terme sur l'objet
    // entier, le `must_not` n'exclut rien — total 5, c1:2 c2:2 c3:1.
    // (Entre cde2252 et le correctif lot 3, le predicat serialisait
    // l'objet mappe et retirait b0,b1 — total 3, non conforme ES.)
    // Le declin entier reste prouve par `served == 0` et la parite
    // general/migree.
    let negative = json!({"bool": {
        "must": [{"term": {"pays": "xx"}}],
        "must_not": [{"term": {"meta": "{\"x\":1}"}}],
    }});
    // Positif : meme clause en positif. Oracle ES 8.6.1 : aucun
    // terme indexe sur l'objet entier — total 0, aucun bucket.
    // (Entre cde2252 et le correctif lot 3 : b0,b1 — total 2.)
    let positive = json!({"bool": {
        "must": [{"term": {"meta": "{\"x\":1}"}}],
        "must_not": [{"term": {"grp": "never"}}],
    }});
    // Entier : clause certifiee en lecture par le type (`Integer`
    // numerique), mais la discipline 2a n'admet que `String` —
    // declin meme si les totaux coincident sur ce fixture.
    let integer_exclusion = json!({"bool": {
        "must": [{"term": {"pays": "xx"}}],
        "must_not": [{"term": {"n": 5}}],
    }});
    for (query, total, expected) in [
        (negative.clone(), 5, vec![("c1", 2), ("c2", 2), ("c3", 1)]),
        (positive.clone(), 0, Vec::new()),
        (integer_exclusion.clone(), 3, vec![("c2", 2), ("c3", 1)]),
    ] {
        let (general, served) = run(
            &state,
            LOT2A_INDEX,
            &terms_body(query.clone(), "code_kw"),
            Some(false),
        );
        assert_eq!(served, 0, "query={query}");
        assert_terms(&general, total, &expected);
        let (migrated, served) = run(
            &state,
            LOT2A_INDEX,
            &terms_body(query.clone(), "code_kw"),
            Some(true),
        );
        assert_eq!(
            served,
            0,
            "non-certified clause must decline the whole migration\
             \n general total={} buckets={:?}\
             \n migrated total={} buckets={:?}\
             \n query={query}\n migrated={migrated}\n general={general}",
            general["hits"]["total"]["value"],
            buckets(&general),
            migrated["hits"]["total"]["value"],
            buckets(&migrated),
        );
        assert_parity(&migrated, &general);
    }
}

// Fix2 P1-1 (relecture codex 2712) : la conjonction rapide sans
// `must_not` declarait l'intersection exacte depuis les postings
// serialises, sans verification `_source`. Meme fixture, clause
// requise sur `meta` en `must` aux cotes de `pays=xx` : ES = 0.
#[test]
fn lot2a_object_term_conjunction_without_must_not_matches_nothing() {
    let state = build_lot2a_object_state();
    let query = json!({"bool": {
        "must": [
            {"term": {"pays": "xx"}},
            {"term": {"meta": "{\"x\":1}"}},
        ],
    }});
    let (general, served) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(query.clone(), "code_kw"),
        Some(false),
    );
    assert_eq!(served, 0, "query={query}");
    assert_terms(&general, 0, &[]);
    let (migrated, _) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(query.clone(), "code_kw"),
        Some(true),
    );
    assert_parity(&migrated, &general);
    // Parite `_count` : le raccourci de conjonction de comptage (la
    // voie `BoolMust` de `_count`) rend deja 0 — celui de la recherche
    // doit converger sur le meme total.
    assert_eq!(
        state.term_conjunction_count(LOT2A_INDEX, &[("pays", "xx"), ("meta", "{\"x\":1}")],),
        0,
        "conjunction _count must stay 0"
    );
    assert_eq!(
        general["hits"]["total"]["value"].as_u64(),
        Some(0),
        "_search/_count parity on the object conjunction"
    );
}

// Fix2 P1-2 : valeur scalaire (ou tableau) stockee sous un champ
// resolu `object`. Le predicat `_source` ne doit produire aucun
// token pour le champ vise, quelle que soit la forme stockee : un
// `must_not` sur `meta="a"` n'exclut rien et `terms` sur `meta` ne
// compte pas `"a"`. Le `term` racine positif rendait deja 0 via la
// garde candidats ; le rouge est le predicat (exclusion + agg).
fn build_lot2a_object_scalar_state() -> AppState {
    let state = AppState::default();
    let properties = json!({
        "meta": {"type": "object"},
        "code_kw": {"type": "keyword"},
        "grp": {"type": "keyword"},
        "pays": {"type": "keyword"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("object mapping");
    state.create_index(LOT2A_INDEX, Some(mapping), json!({}), Default::default());
    let docs = [
        (
            "s0",
            json!({"pays": "xx", "grp": "g1", "code_kw": "c1", "meta": "a"}),
        ),
        (
            "s1",
            json!({"pays": "xx", "grp": "g1", "code_kw": "c1", "meta": {"x": 1}}),
        ),
        (
            "s2",
            json!({"pays": "xx", "grp": "g1", "code_kw": "c2", "meta": ["a", {"y": 2}]}),
        ),
        ("s3", json!({"pays": "xx", "grp": "g0", "code_kw": "c3"})),
    ]
    .into_iter()
    .map(|(id, source)| (id.to_owned(), source))
    .collect();
    write_lot2a_docs(&state, docs);
    state
}

#[test]
fn lot2a_object_scalar_source_predicate_produces_no_token() {
    let state = build_lot2a_object_scalar_state();
    // Exclusion sur le scalaire `"a"` (chaine directe + membre de
    // tableau) : ES ne connait aucun terme `meta="a"` — rien n'est
    // exclu, total 4 (tous les `pays=xx`).
    let exclusion = json!({"bool": {
        "must": [{"term": {"pays": "xx"}}],
        "must_not": [{"term": {"meta": "a"}}],
    }});
    let (general, served) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(exclusion.clone(), "code_kw"),
        Some(false),
    );
    assert_eq!(served, 0, "query={exclusion}");
    assert_terms(&general, 4, &[("c1", 2), ("c2", 1), ("c3", 1)]);
    // Positif : le meme scalaire en `must` ne matche rien.
    let positive = json!({"bool": {
        "must": [{"term": {"meta": "a"}}],
        "must_not": [{"term": {"grp": "never"}}],
    }});
    let (general, _) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(positive, "code_kw"),
        Some(false),
    );
    assert_terms(&general, 0, &[]);
    // Agregation `terms` sur le champ objet lui-meme : aucun bucket,
    // en particulier pas `"a"`.
    let all = json!({"term": {"pays": "xx"}});
    let (general, _) = run(&state, LOT2A_INDEX, &terms_body(all, "meta"), Some(false));
    assert_terms(&general, 4, &[]);
}

// Fix2 P1-3 : `meta` de type `object` AVEC multi-champ `fields.x`
// keyword. L'indexeur ecrit la chaine serialisee du parent dans le
// posting `meta.x` ; le `term` racine sur `meta.x` (champ VISE
// keyword) doit trouver le document ET le predicat `_source` doit
// le conserver — la gate porte sur le type du champ vise, pas du
// parent. Le `term` sur `meta` lui-meme reste sans match.
#[test]
fn lot2a_object_multifield_subfield_parity() {
    let state = AppState::default();
    let properties = json!({
        "meta": {"type": "object", "fields": {"x": {"type": "keyword"}}},
        "code_kw": {"type": "keyword"},
        "grp": {"type": "keyword"},
        "pays": {"type": "keyword"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("object mapping");
    state.create_index(LOT2A_INDEX, Some(mapping), json!({}), Default::default());
    write_lot2a_docs(
        &state,
        [
            (
                "m0",
                json!({"pays": "xx", "grp": "g1", "code_kw": "c1", "meta": {"x": 1}}),
            ),
            (
                "m1",
                json!({"pays": "xx", "grp": "g1", "code_kw": "c2", "meta": {"y": 2}}),
            ),
            ("m2", json!({"pays": "xx", "grp": "g0", "code_kw": "c3"})),
        ]
        .into_iter()
        .map(|(id, source)| (id.to_owned(), source))
        .collect(),
    );
    // Verification `_source` forcee par un `must_not` inactif : sans
    // le correctif, le predicat perd le document trouve par les
    // postings `meta.x` (parent objet => pas de serialisation).
    let verified = json!({"bool": {
        "must": [
            {"term": {"pays": "xx"}},
            {"term": {"meta.x": "{\"x\":1}"}},
        ],
        "must_not": [{"term": {"grp": "never"}}],
    }});
    let (general, served) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(verified.clone(), "code_kw"),
        Some(false),
    );
    assert_eq!(served, 0, "query={verified}");
    assert_terms(&general, 1, &[("c1", 1)]);
    // `term` racine sur le multi-champ vise : meme document.
    let root = json!({"term": {"meta.x": "{\"x\":1}"}});
    let (general, _) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(root, "code_kw"),
        Some(false),
    );
    assert_terms(&general, 1, &[("c1", 1)]);
    // Le parent `meta` (type objet) ne rouvre pas : toujours 0.
    let parent = json!({"bool": {
        "must": [{"term": {"meta": "{\"x\":1}"}}],
        "must_not": [{"term": {"grp": "never"}}],
    }});
    let (general, _) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(parent, "code_kw"),
        Some(false),
    );
    assert_terms(&general, 0, &[]);
}

// Fix3 P1 (relecture fix2 codex 2712) : le scan `_count` ne doit
// produire aucun token pour un champ resolu `object`, comme le
// predicat `_search` — formes `terms` racine et feuille `term`
// dans un `bool.must` mixte (terme + `terms`) qui force le scan.
async fn count_total(state: &AppState, index: &str, body: &Value) -> u64 {
    let response = crate::count::handle_count(state, index, &body.to_string());
    assert_eq!(response.status(), axum::http::StatusCode::OK, "{body}");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("count body readable");
    serde_json::from_slice::<Value>(&bytes).expect("count JSON")["count"]
        .as_u64()
        .expect("count value")
}

#[tokio::test]
async fn lot2a_object_scalar_count_scan_matches_search() {
    let state = build_lot2a_object_scalar_state();
    // `terms` racine sur le scalaire stocke sous `meta:object` :
    // `_search` = 0 (garde predicat), `_count` doit converger.
    let terms_query = json!({"terms": {"meta": ["a"]}});
    let (general, _) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(terms_query.clone(), "code_kw"),
        Some(false),
    );
    assert_terms(&general, 0, &[]);
    assert_eq!(
        count_total(&state, LOT2A_INDEX, &json!({"query": terms_query})).await,
        0,
        "scan _count terms on the object-resolved field must produce no token"
    );
    // Feuille `term meta=a` dans un `bool.must` mixte (avec un
    // `terms` qui force le balayage `_source`) : meme verdict.
    let mixed = json!({"bool": {"must": [
        {"term": {"meta": "a"}},
        {"terms": {"pays": ["xx"]}},
    ]}});
    let (general, _) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(mixed.clone(), "code_kw"),
        Some(false),
    );
    assert_terms(&general, 0, &[]);
    assert_eq!(
        count_total(&state, LOT2A_INDEX, &json!({"query": mixed})).await,
        0,
        "scan _count mixed term leaf on the object-resolved field must match nothing"
    );
}

// Fix3 P1 (relecture fix2 codex 2712) : `meta.fields.x=keyword`
// avec la cle litterale `meta.x=object` (prioritaire dans
// `resolve_field`). La colonne du multi-champ ne doit pas etre
// servie pour `meta.x` : `size:0` (doc-values) et `size:10`
// (general) rendent tous deux zero bucket.
#[test]
fn lot2a_object_literal_masks_multifield_doc_values() {
    let state = AppState::default();
    let properties = json!({
        "meta": {"type": "object", "fields": {"x": {"type": "keyword"}}},
        "meta.x": {"type": "object"},
        "code_kw": {"type": "keyword"},
        "grp": {"type": "keyword"},
        "pays": {"type": "keyword"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("masking mapping");
    state.create_index(LOT2A_INDEX, Some(mapping), json!({}), Default::default());
    write_lot2a_docs(
        &state,
        [(
            "d0",
            json!({"pays": "xx", "grp": "g1", "code_kw": "c1", "meta": "a"}),
        )]
        .into_iter()
        .map(|(id, source)| (id.to_owned(), source))
        .collect(),
    );
    let query = json!({"term": {"pays": "xx"}});
    // `size: 0` : la voie doc-values forcait la colonne du
    // multi-champ (`a:1`) malgre la litterale `object`.
    let (general, _) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(query.clone(), "meta.x"),
        Some(false),
    );
    assert_terms(&general, 1, &[]);
    let (migrated, _) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(query.clone(), "meta.x"),
        Some(true),
    );
    assert_terms(&migrated, 1, &[]);
    assert_parity(&migrated, &general);
    // `size: 10` : meme verdict zero bucket sur les deux routes.
    let sized = json!({
        "size": 10,
        "track_total_hits": true,
        "query": query,
        "aggs": {"values": {"terms": {"field": "meta.x", "size": 10}}},
    });
    for mode in [Some(false), Some(true)] {
        let (response, _) = run(&state, LOT2A_INDEX, &sized, mode);
        assert_eq!(response["hits"]["total"]["value"], 1, "{response}");
        assert!(
            buckets(&response).is_empty(),
            "size:10 must render zero buckets: {response}"
        );
    }
}

// Fix3 P1 (relecture fix2 codex 2712) : collision inverse —
// `meta.fields.x=object` avec la litterale `meta.x=keyword`
// (prioritaire). Le champ VISE se resout `keyword` : la
// contribution scalaire du parent, ecrite par l'indexeur dans le
// posting `meta.x`, est conservee par le predicat. Le `term`
// racine et la forme `bool.must` + `must_not` inactif (verification
// `_source`) rendent tous deux 1 hit.
#[test]
fn lot2a_object_subfield_literal_keyword_parent_contribution() {
    let state = AppState::default();
    let properties = json!({
        "meta": {"type": "object", "fields": {"x": {"type": "object"}}},
        "meta.x": {"type": "keyword"},
        "code_kw": {"type": "keyword"},
        "grp": {"type": "keyword"},
        "pays": {"type": "keyword"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("collision mapping");
    state.create_index(LOT2A_INDEX, Some(mapping), json!({}), Default::default());
    write_lot2a_docs(
        &state,
        [(
            "d0",
            json!({"pays": "xx", "grp": "g1", "code_kw": "c1", "meta": "a"}),
        )]
        .into_iter()
        .map(|(id, source)| (id.to_owned(), source))
        .collect(),
    );
    let root = json!({"term": {"meta.x": "a"}});
    let (general, _) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(root, "code_kw"),
        Some(false),
    );
    assert_terms(&general, 1, &[("c1", 1)]);
    let verified = json!({"bool": {
        "must": [
            {"term": {"pays": "xx"}},
            {"term": {"meta.x": "a"}},
        ],
        "must_not": [{"term": {"grp": "never"}}],
    }});
    let (general, served) = run(
        &state,
        LOT2A_INDEX,
        &terms_body(verified.clone(), "code_kw"),
        Some(false),
    );
    assert_eq!(served, 0, "query={verified}");
    assert_terms(&general, 1, &[("c1", 1)]);
}

// Fix2 P1-4 : un `should` facultatif sur champ objet ne doit
// construire aucun terme BM25 lu depuis le posting objet. Filtre
// seul = score nul : avec un `min_score` positif, b0/b1 ne passent
// pas (avant correctif, le `term` should les faisait depasser).
#[test]
fn lot2a_object_term_optional_should_scores_nothing() {
    let state = build_lot2a_object_state();
    let body = json!({
        "size": 10,
        "track_total_hits": true,
        "min_score": 0.1,
        "query": {"bool": {
            "filter": [{"term": {"pays": "xx"}}],
            "should": [{"term": {"meta": "{\"x\":1}"}}],
        }},
    });
    let (general, _) = run(&state, LOT2A_INDEX, &body, Some(false));
    assert_eq!(general["hits"]["total"]["value"], 0, "{general}");
    assert_eq!(
        general["hits"]["hits"]
            .as_array()
            .expect("hits array")
            .len(),
        0,
        "{general}"
    );
}

// ---------------------------------------------------------------------
// Revue 2a P1-2 (volet RAM, complement du fixture disque dans
// search_unreadable_column_tests.rs) : un tri sur sous-champ a colonne
// (`ville.raw`) exige une validation de colonne que la voie migree
// (size 0, hits vides) ne preserve pas — declin entier. Un tri sur
// champ top-level ou sans colonne reste admis.
// ---------------------------------------------------------------------

#[test]
fn lot2a_sort_on_subfield_column_declines_migration() {
    let state = build_lot2a_state();
    let general_body = {
        let mut body = terms_body(lot2a_query(), "code_kw");
        body["sort"] = json!([{"ville.raw": "asc"}]);
        body
    };
    let (general, served) = run(&state, LOT2A_INDEX, &general_body, Some(false));
    assert_eq!(served, 0);
    assert_terms(&general, 4, &[("c1", 1), ("c2", 2), ("c3", 1)]);
    let (migrated, served) = run(&state, LOT2A_INDEX, &general_body, Some(true));
    assert_eq!(
        served, 0,
        "sort on a subfield column must decline the migration\
         \n general total={} migrated total={} served={migrated}\n general={general}",
        general["hits"]["total"]["value"], migrated["hits"]["total"]["value"],
    );
    assert_parity(&migrated, &general);
    // Tri top-level : aucune colonne exige, la voie migree reste servie.
    let mut top_level = terms_body(lot2a_query(), "code_kw");
    top_level["sort"] = json!([{"code_kw": "asc"}]);
    let (dv, served) = run(&state, LOT2A_INDEX, &top_level, Some(true));
    assert_eq!(served, 1, "top-level sort must stay admitted: {dv}");
    assert_terms(&dv, 4, &[("c1", 1), ("c2", 2), ("c3", 1)]);
}

// ---------------------------------------------------------------------
// Revue 2a P2 : un ecrivain concurrent REEL (thread separe) supprime
// un document retenu pendant la resolution + le comptage de la voie
// migree, sur disque multi-segments (layout l1c DiskMultiSegment,
// mapping deces, `SEXE` keyword certifie). La reponse doit etre
// integralement celle d'UNE generation (5 documents F avant la
// suppression, 4 apres), sans interblocage, sous borne de temps :
// l'ecrivain rejoint dans les 30 s suivant la reuse de la garde.
// ---------------------------------------------------------------------

#[tokio::test]
async fn lot2a_concurrent_writer_on_disk_during_resolution_one_generation() {
    let docs: [(String, Value); 6] = [
        (
            "victim".into(),
            json!({"SEXE": "F", "COMMUNE_NAISSANCE": "Victimeville"}),
        ),
        (
            "f1".into(),
            json!({"SEXE": "F", "COMMUNE_NAISSANCE": "Alpha"}),
        ),
        (
            "f2".into(),
            json!({"SEXE": "F", "COMMUNE_NAISSANCE": "Beta"}),
        ),
        (
            "f3".into(),
            json!({"SEXE": "F", "COMMUNE_NAISSANCE": "Gamma"}),
        ),
        (
            "f4".into(),
            json!({"SEXE": "F", "COMMUNE_NAISSANCE": "Delta"}),
        ),
        (
            "m1".into(),
            json!({"SEXE": "M", "COMMUNE_NAISSANCE": "Exclu"}),
        ),
    ];
    let state = build(Layout::DiskMultiSegment, &docs, &[]).await;
    let query = json!({"bool": {"must_not": [{"term": {"SEXE": "M"}}]}});
    let body = terms_body(query, "SEXE");

    let writer_state = state.clone();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let writer = std::thread::spawn(move || {
        writer_state.apply_document_writes(vec![DocumentWriteOperation::Delete {
            index: "deces".to_owned(),
            id: "victim".to_owned(),
        }]);
        let _ = tx.send(());
    });

    let started = std::time::Instant::now();
    let (response, served) = run(&state, "deces", &body, Some(true));
    let search_elapsed = started.elapsed();
    assert!(
        search_elapsed < std::time::Duration::from_secs(30),
        "search must stay bounded under a concurrent writer: {search_elapsed:?}"
    );
    // Generation coherente : soit les 5 F (suppression apres la
    // garde), soit les 4 F restants (suppression publiee avant).
    let total = response["hits"]["total"]["value"].as_u64().expect("total");
    let found = buckets(&response);
    assert!(
        (total == 5 && found == BTreeMap::from([("F".to_owned(), 5)]))
            || (total == 4 && found == BTreeMap::from([("F".to_owned(), 4)])),
        "response must be one whole generation: total={total} buckets={found:?} served={served}\n{response}"
    );
    assert_eq!(sum_other(&response), 0, "{response}");

    rx.recv_timeout(std::time::Duration::from_secs(30))
        .expect("concurrent writer must complete once the guard is released");
    writer.join().expect("writer thread");

    // Generation finale : la suppression du document retenu est en
    // place, le general force repond sur les 4 F restants.
    state.refresh_index("deces").expect("refresh");
    let (general, served) = run(&state, "deces", &body, Some(false));
    assert_eq!(served, 0);
    assert_terms(&general, 4, &[("F", 4)]);
}

// ---------------------------------------------------------------------
// Lot 3 terms429 (conception clean §6) : collecteur streaming sur le
// chemin GENERAL pour les agregations `terms`/`cardinality` sans hits
// (`size: 0`) que les doc-values ont declinees. Reference de parite :
// le chemin general historique, obtenu en desactivant le collecteur
// (`set_streaming_terms_disabled_for_test`) — jamais les doc-values.
// Perimetre declin explicite : hits demandes, tri de champ, autre
// agregation (date_histogram, composite), multi-index, champ agrege
// en pointille non declare comme sous-champ a doc values.
// ---------------------------------------------------------------------

/// `(response, doc_values_served, streaming_served)` : compteurs par
/// thread remis a zero avant la requete.
fn run_routes(
    state: &AppState,
    index: &str,
    body: &Value,
    streaming_disabled: bool,
) -> (Value, usize, usize) {
    let request = parse_search_request(&body.to_string()).expect("valid request");
    take_doc_values_aggs_served_for_test();
    take_streaming_terms_served_for_test();
    set_streaming_terms_disabled_for_test(streaming_disabled);
    let result = run_search_checked(state, &[index.to_owned()], &request);
    set_streaming_terms_disabled_for_test(false);
    let dv = take_doc_values_aggs_served_for_test() as usize;
    let streaming = take_streaming_terms_served_for_test() as usize;
    let response = result.expect("search succeeds");
    assert!(!response.timed_out, "{response:?}");
    (
        serde_json::from_str(&serialized(response)).expect("search JSON"),
        dv,
        streaming,
    )
}

fn assert_streaming_parity(state: &AppState, index: &str, body: &Value) -> (Value, usize, usize) {
    let (streamed, dv, streaming) = run_routes(state, index, body, false);
    let (general, dv_general, streaming_general) = run_routes(state, index, body, true);
    assert_eq!(
        (dv, streaming),
        (0, 1),
        "expected a streaming general answer, not doc-values: {streamed}"
    );
    assert_eq!(
        (dv_general, streaming_general),
        (0, 0),
        "the disabled reference must be the historical general path"
    );
    assert_parity(&streamed, &general);
    (streamed, dv, streaming)
}

#[test]
fn lot3_declined_mustnot_shapes_stream_with_full_general_parity() {
    let state = build_lot2a_state();
    // (i) must_not term + agregat sous-champ ville.raw : le lot 2a
    // decline (champ agrege en pointille ; 2b viendra) et les
    // doc-values historiques declinent le must_not ; la valeur ""
    // comme les collisions de normalisation restent celles du
    // general (cles recalculees depuis _source).
    let (response, _, _) =
        assert_streaming_parity(&state, LOT2A_INDEX, &terms_body(lot2a_query(), "ville.raw"));
    assert_terms(&response, 4, &[("Alpha", 1), ("Beta", 2), ("Gamma", 1)]);
    assert_eq!(sum_other(&response), 0);
    // (ii) Exclusion non-term (match) : non certifiee en 2a, mais le
    // streaming la verifie par _source comme le general.
    let match_exclusion = json!({"bool": {
        "must": [{"term": {"pays": "xx"}}],
        "must_not": [{"match": {"grp": "g0"}}],
    }});
    let (response, _, _) = assert_streaming_parity(
        &state,
        LOT2A_INDEX,
        &terms_body(match_exclusion.clone(), "code_kw"),
    );
    assert_terms(&response, 4, &[("c1", 1), ("c2", 2), ("c3", 1)]);
    // (iii) Bool purement negatif sur le sous-champ.
    let pure_negative = json!({"bool": {"must_not": [{"term": {"grp": "g0"}}]}});
    let (response, _, _) =
        assert_streaming_parity(&state, LOT2A_INDEX, &terms_body(pure_negative, "ville.raw"));
    assert_terms(&response, 5, &[("Alpha", 2), ("Beta", 2), ("Gamma", 1)]);
    // (iv) Cardinality seule sur un champ top-level decline du lot 2a
    // par l'exclusion match (meme mecanisme de cles que terms).
    let cardinality_only = json!({
        "size": 0, "track_total_hits": true, "query": match_exclusion,
        "aggs": {"distinct": {"cardinality": {"field": "code_kw"}}},
    });
    let (response, _, _) = assert_streaming_parity(&state, LOT2A_INDEX, &cardinality_only);
    assert_eq!(response["hits"]["total"]["value"], 4, "{response}");
    assert_eq!(
        response["aggregations"]["distinct"]["value"], 3,
        "{response}"
    );
}

#[test]
fn lot3_preserves_empty_string_bucket_served_from_source() {
    // Meme fixture que le lot 0 : ville.raw "" conserve par le general
    // ; le collecteur lit _source, donc meme bucket, sans jamais
    // passer par la marche vocabulaire des doc-values.
    let state = build_ref_state();
    let (response, _, _) = assert_streaming_parity(
        &state,
        REF_INDEX,
        &terms_body(ref_general_query(), "ville.raw"),
    );
    assert_terms(&response, 4, &[("", 2), ("Lyon", 2)]);
    let (response, _, _) = assert_streaming_parity(
        &state,
        REF_INDEX,
        &terms_body(ref_general_query(), "ville_kw"),
    );
    assert_terms(&response, 4, &[("", 2), ("lyon", 2)]);
}

#[test]
fn lot3_scoring_min_score_and_query_arms_match_general() {
    let state = build_lot2a_state();
    // match (scoring BM25) + min_score positif, puis tout filtrant.
    for min_score in [0.5_f64, 100.0] {
        let body = json!({
            "size": 0, "track_total_hits": true, "min_score": min_score,
            "query": {"match": {"ville": "beta"}},
            "aggs": {"values": {"terms": {"field": "code_kw", "size": 10}}},
        });
        // Le declin des doc-values vient du min_score sur une requete
        // filtree par match : si les doc-values servaient, le compteur
        // le dirait dans assert_streaming_parity.
        let (response, _, _) = assert_streaming_parity(&state, LOT2A_INDEX, &body);
        if min_score > 50.0 {
            assert_eq!(response["hits"]["total"]["value"], 0, "{response}");
            assert_eq!(
                response["aggregations"]["values"]["buckets"],
                json!([]),
                "{response}"
            );
        }
    }
    // fuzzy dans un bool avec must_not : verification _source avec les
    // expansions fuzzy et scoring par blocs (remise a zero du lot).
    let fuzzy_body = json!({
        "size": 0, "track_total_hits": true,
        "query": {"bool": {
            "must": [{"fuzzy": {"ville": {"value": "betta", "fuzziness": 1}}}],
            "must_not": [{"term": {"grp": "g0"}}],
        }},
        "aggs": {
            "values": {"terms": {"field": "code_kw", "size": 10}},
            "distinct": {"cardinality": {"field": "code_kw"}},
        },
    });
    let (response, _, _) = assert_streaming_parity(&state, LOT2A_INDEX, &fuzzy_body);
    assert!(
        response["hits"]["total"]["value"].as_u64().unwrap_or(0) >= 2,
        "{response}"
    );
}

#[test]
fn lot3_root_term_arm_matches_general_when_doc_values_lists_declined() {
    let state = build_lot2a_state();
    // Terme racine (bras dedie du chemin general) sur pays=xx, agregat
    // ville.raw multivalue (Postings) : listes doc-values interdites
    // par le hook, donc declin des doc-values ; le collecteur sert le
    // bras racine.
    let body = json!({
        "size": 0, "track_total_hits": true,
        "query": {"term": {"pays": "xx"}},
        "aggs": {
            "values": {"terms": {"field": "ville.raw", "size": 10}},
            "distinct": {"cardinality": {"field": "ville.raw"}},
        },
    });
    set_list_build_max_docs_for_test(Some(0));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_streaming_parity(&state, LOT2A_INDEX, &body)
    }));
    set_list_build_max_docs_for_test(None);
    let (response, _, _) = outcome.expect("streaming parity holds");
    assert_terms(
        &response,
        5,
        &[("Alpha", 1), ("Beta", 2), ("Excluded", 1), ("Gamma", 1)],
    );
}

#[test]
fn lot3_full_scan_arm_matches_general_and_keeps_counter() {
    let state = build_lot2a_state();
    // match_phrase : aucun ensemble de candidats postings — le chemin
    // general scanne la vue publiee. Le collecteur doit compter le
    // meme repli et repondre a l'identique.
    let body = json!({
        "size": 0, "track_total_hits": true,
        "query": {"match_phrase": {"ville": "beta"}},
        "aggs": {
            "values": {"terms": {"field": "code_kw", "size": 10}},
            "distinct": {"cardinality": {"field": "code_kw"}},
        },
    });
    for disabled in [false, true] {
        take_full_scan_fallbacks_for_test();
        let (response, dv, streaming) = run_routes(&state, LOT2A_INDEX, &body, disabled);
        assert_eq!(
            (dv, streaming),
            (0, usize::from(!disabled)),
            "disabled={disabled}: {response}"
        );
        assert_eq!(
            take_full_scan_fallbacks_for_test(),
            1,
            "disabled={disabled}: the full-scan fallback must be counted once"
        );
        assert_terms(&response, 2, &[("c2", 2)]);
    }
}

#[test]
fn lot3_numeric_representative_follows_historical_score_order() {
    // [1, 1.0] sur des documents distincts : une seule cle TermsKey,
    // le representant JSON est celui du premier document dans l'ordre
    // historique (tri _score stable du general). Le collecteur doit
    // reproduire ce choix sans retenir les documents.
    let state = AppState::default();
    let properties = json!({
        "txt": {"type": "text"},
        "n": {"type": "integer"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("mapping");
    state.create_index("num429", Some(mapping), json!({}), Default::default());
    let docs = [
        ("low", json!({"txt": "common", "n": 1})),
        ("high", json!({"txt": "common common rare", "n": 1.0})),
        ("other", json!({"txt": "common", "n": 2})),
    ];
    let writes: Vec<DocumentWriteOperation> = docs
        .into_iter()
        .map(|(id, source)| DocumentWriteOperation::Index {
            index: "num429".to_owned(),
            id: id.to_owned(),
            source,
        })
        .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
    state.refresh_index("num429").expect("refresh");
    let body = json!({
        "size": 0, "track_total_hits": true,
        "query": {"match": {"txt": "common"}},
        "aggs": {"values": {"terms": {"field": "n", "size": 10}}},
    });
    let (streamed, _, _) = run_routes(&state, "num429", &body, false);
    let (general, _, _) = run_routes(&state, "num429", &body, true);
    assert_parity(&streamed, &general);
    let general_key = general["aggregations"]["values"]["buckets"]
        .as_array()
        .expect("buckets")
        .iter()
        .find(|bucket| bucket["doc_count"] == 2)
        .map(|bucket| bucket["key"].to_string())
        .expect("the merged 1/1.0 bucket");
    let streamed_key = streamed["aggregations"]["values"]["buckets"]
        .as_array()
        .expect("buckets")
        .iter()
        .find(|bucket| bucket["doc_count"] == 2)
        .map(|bucket| bucket["key"].to_string())
        .expect("the merged 1/1.0 bucket");
    assert_eq!(
        streamed_key, general_key,
        "representative must be identical"
    );
    eprintln!("lot3 numeric representative (historical order): {general_key}");
}

#[test]
fn lot3_out_of_perimeter_shapes_decline_to_general_unchanged() {
    let state = build_lot2a_state();
    let composite_body = json!({
        "size": 0, "track_total_hits": true, "query": lot2a_query(),
        "aggs": {"comp": {"composite": {"size": 10, "sources": [
            {"v": {"terms": {"field": "ville.raw"}}},
        ]}}},
    });
    let datehist_body = json!({
        "size": 0, "track_total_hits": true, "query": lot2a_query(),
        "aggs": {"h": {"date_histogram": {"field": "ville.raw", "calendar_interval": "day"}}},
    });
    let hits_body = {
        let mut body = terms_body(lot2a_query(), "ville.raw");
        body["size"] = json!(10);
        body
    };
    let sort_body = {
        let mut body = terms_body(lot2a_query(), "code_kw");
        body["sort"] = json!([{"ville.raw": "asc"}]);
        body
    };
    let undeclared_dotted = terms_body(lot2a_query(), "ville.nope");
    for body in [
        composite_body,
        datehist_body,
        hits_body,
        sort_body,
        undeclared_dotted,
    ] {
        let (response, dv, streaming) = run_routes(&state, LOT2A_INDEX, &body, false);
        assert_eq!(
            (dv, streaming),
            (0, 0),
            "out-of-perimeter shapes keep the historical general path: {body}\n{response}"
        );
    }
    // Multi-index : declin explicite (le general multi-index reste
    // en place, ses projections premier-index comprises).
    let (response, dv, streaming): (Value, usize, usize) = {
        let request = parse_search_request(&terms_body(lot2a_query(), "code_kw").to_string())
            .expect("valid request");
        take_doc_values_aggs_served_for_test();
        take_streaming_terms_served_for_test();
        let result = run_search_checked(
            &state,
            &[LOT2A_INDEX.to_owned(), LOT2A_INDEX.to_owned()],
            &request,
        );
        let response = result.expect("multi-index search succeeds");
        (
            serde_json::from_str(&serialized(response)).expect("search JSON"),
            take_doc_values_aggs_served_for_test() as usize,
            take_streaming_terms_served_for_test() as usize,
        )
    };
    assert_eq!(
        (dv, streaming),
        (0, 0),
        "multi-index must decline: {response}"
    );
}

#[test]
fn lot3_cancellation_mid_stream_is_a_clean_stop() {
    use std::cell::Cell;
    use std::rc::Rc;

    use surch_types::execution::{test_checkpoints, CancelCause, ExecutionContext, Stage};

    // 1 000 documents, agregat sous-champ (declin lot 2a) : le flux
    // couvre plusieurs blocs ; l'observateur annule au 3e poll de
    // scoring. Aucune reponse complete ne peut sortir, et le compteur
    // de service reste a zero (collecte abandonee, pas servie).
    let state = AppState::default();
    let mapping = IndexMapping::from_properties_value(&lot2a_properties()).expect("lot2a mapping");
    state.create_index(LOT2A_INDEX, Some(mapping), json!({}), Default::default());
    let writes: Vec<DocumentWriteOperation> = (0..1_000)
        .map(|i| DocumentWriteOperation::Index {
            index: LOT2A_INDEX.to_owned(),
            id: format!("s{i:04}"),
            source: json!({
                "pays": "xx", "grp": "g1",
                "code_kw": format!("c{}", i % 7),
                "ville": format!("Ville{}", i % 50),
            }),
        })
        .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
    state.refresh_index(LOT2A_INDEX).expect("refresh");

    let body = terms_body(
        json!({"bool": {
            "must": [{"term": {"pays": "xx"}}],
            "must_not": [{"term": {"grp": "never"}}],
        }}),
        "ville.raw",
    );
    let request = parse_search_request(&body.to_string()).expect("valid request");
    let indices = [LOT2A_INDEX.to_owned()];
    let context = ExecutionContext::cancellable();
    let token = context.clone();
    let polls = Rc::new(Cell::new(0_u64));
    let seen = Rc::clone(&polls);
    take_streaming_terms_served_for_test();
    let result = test_checkpoints::observe(
        move |stage, _| {
            if stage == Stage::Scoring {
                seen.set(seen.get() + 1);
                if seen.get() >= 3 {
                    token.cancel(CancelCause::ClientDisconnected);
                }
            }
        },
        || run_search_with_context(&state, &indices, &request, Some(&context)),
    );
    assert!(context.is_cancelled(), "the observer must have cancelled");
    let cancelled = result.as_ref().map_or(true, |response| response.timed_out);
    assert!(
        result.is_err() || cancelled,
        "a cancelled stream must never answer as a complete 200: {result:?}"
    );
    assert_eq!(
        take_streaming_terms_served_for_test(),
        0,
        "an abandoned collection is not a served request"
    );
    // L'etat n'est pas laisse dans un residu : la meme requete non
    // annulee repond ensuite integralement, en parite avec le general.
    let (response, _, _) = assert_streaming_parity(&state, LOT2A_INDEX, &body);
    assert_eq!(response["hits"]["total"]["value"], 1_000, "{response}");
}

// ---------------------------------------------------------------------
// Relecture Codex PR #113 (4 P1 + 1 P2). Chaque test P1 affiche les
// deux voies (streaming et general force) avant d'asserter la parite :
// en rouge, l'ecart est visible dans la sortie du test.
// ---------------------------------------------------------------------

#[test]
fn lot3_p1_scoring_generation_pinned_across_blocks() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex};

    // 600 documents identiques pour le champ score (`ville` = "common") :
    // un meme score observe S1 en generation 1.
    let mut state = AppState::default();
    let mapping = IndexMapping::from_properties_value(&lot2a_properties()).expect("lot2a mapping");
    state.create_index(LOT2A_INDEX, Some(mapping), json!({}), Default::default());
    let writes: Vec<DocumentWriteOperation> = (0..600)
        .map(|i| DocumentWriteOperation::Index {
            index: LOT2A_INDEX.to_owned(),
            id: format!("s{i:04}"),
            source: json!({"pays": "xx", "grp": "g1", "code_kw": "c1", "ville": "common"}),
        })
        .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
    state.refresh_index(LOT2A_INDEX).expect("refresh");

    let probe = json!({"size": 1, "query": {"match": {"ville": "common"}}});
    let probe_request = parse_search_request(&probe.to_string()).expect("probe request");
    let probe_response = run_search_checked(&state, &[LOT2A_INDEX.to_owned()], &probe_request)
        .expect("probe search");
    let probe_json: Value = serde_json::from_str(&serialized(probe_response)).expect("probe JSON");
    let score_gen1 = probe_json["hits"]["hits"][0]["_score"]
        .as_f64()
        .expect("observed generation-1 score");
    eprintln!("lot3 P1-1: generation-1 score = {score_gen1}");

    let body = json!({
        "size": 0, "track_total_hits": true, "min_score": score_gen1,
        "query": {"match": {"ville": "common"}},
        "aggs": {"values": {"terms": {"field": "code_kw", "size": 10}}},
    });
    let (general, dv_g, streaming_g) = run_routes(&state, LOT2A_INDEX, &body, true);
    assert_eq!((dv_g, streaming_g), (0, 0), "general reference counters");
    assert_eq!(general["hits"]["total"]["value"], 600, "{general}");

    // Ecrivain concurrent : apres le PREMIER bloc scoré (rendez-vous par
    // le hook, aucune temporisation), il publie 20 000 longs documents
    // contenant aussi "common" — df et longueur moyenne changent donc,
    // et le score des documents epingles chute sous `min_score`.
    let (start_tx, start_rx) = mpsc::channel::<()>();
    let (ack_tx, ack_rx) = mpsc::channel::<()>();
    let writer_state = state.clone();
    let landed = Arc::new(AtomicBool::new(false));
    let writer_landed = Arc::clone(&landed);
    let writer = std::thread::spawn(move || {
        if start_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .is_err()
        {
            return;
        }
        let long = vec!["common"; 20].join(" ");
        let writes: Vec<DocumentWriteOperation> = (0..20_000)
            .map(|i| DocumentWriteOperation::Index {
                index: LOT2A_INDEX.to_owned(),
                id: format!("bulk{i:05}"),
                source: json!({"pays": "xx", "grp": "g1", "code_kw": "bulk", "ville": long}),
            })
            .collect();
        let _ = writer_state.apply_document_writes(writes);
        let _ = writer_state.refresh_index(LOT2A_INDEX);
        writer_landed.store(true, Ordering::SeqCst);
        let _ = ack_tx.send(());
    });
    let armed = Arc::new(AtomicBool::new(true));
    let ack_rx = Arc::new(Mutex::new(ack_rx));
    state.after_streaming_block_for_test = Some(Arc::new(move || {
        if armed.swap(false, Ordering::SeqCst) {
            let _ = start_tx.send(());
            let ack = ack_rx
                .lock()
                .expect("ack lock")
                .recv_timeout(std::time::Duration::from_secs(30));
            assert!(
                ack.is_ok(),
                "concurrent publish must complete between blocks"
            );
        }
    }));
    let (streamed, dv, streaming) = run_routes(&state, LOT2A_INDEX, &body, false);
    state.after_streaming_block_for_test = None;
    writer.join().expect("writer thread");
    assert!(
        landed.load(Ordering::SeqCst),
        "publish landed between blocks"
    );
    eprintln!(
        "lot3 P1-1: streamed total={} buckets={:?} (dv={dv} streaming={streaming})\n\
         lot3 P1-1: general  total={} buckets={:?}",
        streamed["hits"]["total"]["value"],
        buckets(&streamed),
        general["hits"]["total"]["value"],
        buckets(&general),
    );
    assert_eq!((dv, streaming), (0, 1), "{streamed}");
    assert_parity(&streamed, &general);
}

#[test]
fn lot3_p1_zero_match_scoring_context_error_parity() {
    let state = build_lot2a_state();
    // `match_phrase` sans aucun match verifie dans `_source` : le bras
    // full-scan ne consomme aucun bloc (zero document accepte).
    let body = json!({
        "size": 0, "track_total_hits": true,
        "query": {"match_phrase": {"ville": "alpha beta"}},
        "aggs": {"values": {"terms": {"field": "code_kw", "size": 10}}},
    });
    for disabled in [true, false] {
        let (response, dv, streaming) = run_routes(&state, LOT2A_INDEX, &body, disabled);
        assert_eq!(
            (dv, streaming),
            (0, usize::from(!disabled)),
            "disabled={disabled}: {response}"
        );
        assert_eq!(response["hits"]["total"]["value"], 0, "{response}");
    }

    // Postings du champ score illisibles des l'ouverture du scorer
    // (injection consommee par les lectures de scoring) : le general
    // construit son contexte faillible meme a zero document et repond
    // le 500 type ; le flux doit faire de meme.
    let run_injected = |streaming_disabled: bool| {
        let request = parse_search_request(&body.to_string()).expect("valid request");
        take_doc_values_aggs_served_for_test();
        take_streaming_terms_served_for_test();
        set_doc_values_aggs_override_for_test(Some(false));
        set_streaming_terms_disabled_for_test(streaming_disabled);
        inject_term_read_error_for_field_for_test("ville");
        let result = run_search_checked(&state, &[LOT2A_INDEX.to_owned()], &request);
        set_streaming_terms_disabled_for_test(false);
        set_doc_values_aggs_override_for_test(None);
        let streaming = take_streaming_terms_served_for_test();
        (result, streaming)
    };
    let (general, general_served) = run_injected(true);
    let general_error = general
        .as_ref()
        .expect_err("general must answer the typed scoring 500 at zero matches");
    eprintln!(
        "lot3 P1-2: general status={} streaming_served={general_served} error={general_error:?}",
        general_error.status
    );
    assert_eq!(general_error.status, 500, "{general_error:?}");

    let (streamed, streamed_served) = run_injected(false);
    if let Ok(response) = &streamed {
        eprintln!(
            "lot3 P1-2: STREAMING answered Ok (200) streaming_served={streamed_served}: {response:?}"
        );
    }
    let streamed_error =
        streamed.expect_err("streaming must surface the same scoring 500 at zero matches");
    eprintln!(
        "lot3 P1-2: streaming status={} streaming_served={streamed_served} error={streamed_error:?}",
        streamed_error.status
    );
    assert_eq!(streamed_error.status, 500, "{streamed_error:?}");
    assert!(
        format!("{streamed_error:?}").contains("failed to read postings for term [ville=alpha]"),
        "streaming error must name the unreadable scoring term: {streamed_error:?}"
    );
    assert_eq!(streamed_served, 0, "a failed scoring context is not served");
}

#[test]
fn lot3_p1_nan_representative_declines_to_general() {
    // Sequence d'entree de scores 3, NaN, 4 (trois function_score :
    // le document "b" vaut +infini en score interne — somme de deux
    // facteurs plafonnes a Float.MAX_VALUE — puis infini x 0 = NaN au
    // niveau externe, a parametres JSON finis). Le tri stable
    // historique (comparaisons NaN = egalites) garde le document "x"
    // (`n: 1`) comme representant du bucket ; la comparaison directe
    // du flux le remplace par "y" (`n: 1.0`). Meme cle TermsKey, JSON
    // divergent. Le flux doit decliner vers le general des qu'un score
    // NaN est rencontre.
    let state = AppState::default();
    let properties = json!({
        "code_kw": {"type": "keyword"},
        "n": {"type": "integer"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("mapping");
    state.create_index("nan429", Some(mapping), json!({}), Default::default());
    let docs = [
        ("x", json!({"code_kw": "x", "n": 1})),
        ("b", json!({"code_kw": "b", "n": 1})),
        ("y", json!({"code_kw": "y", "n": 1.0})),
    ];
    let writes: Vec<DocumentWriteOperation> = docs
        .into_iter()
        .map(|(id, source)| DocumentWriteOperation::Index {
            index: "nan429".to_owned(),
            id: id.to_owned(),
            source,
        })
        .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
    state.refresh_index("nan429").expect("refresh");

    let huge = serde_json::Number::from_f64(1e300).expect("finite JSON weight");
    let weighted = |code: &str, weight: serde_json::Number| {
        json!({"function_score": {
            "query": {"match_all": {}},
            "functions": [{"filter": {"term": {"code_kw": code}}, "weight": weight}],
        }})
    };
    let query = json!({"function_score": {
        "query": {"bool": {"must": [
            weighted("b", huge.clone()),
            weighted("b", huge),
            weighted("y", serde_json::Number::from(2)),
        ]}},
        "functions": [{"filter": {"term": {"code_kw": "b"}}, "weight": 0}],
    }});
    let body = json!({
        "size": 0, "track_total_hits": true, "min_score": 0.5,
        "query": query,
        "aggs": {"values": {"terms": {"field": "n", "size": 10}}},
    });
    take_dbg_general_path_total_for_test();
    let (streamed, dv, streaming) = run_routes(&state, "nan429", &body, false);
    let streamed_general_paths = take_dbg_general_path_total_for_test();
    take_dbg_general_path_total_for_test();
    let (general, dv_g, streaming_g) = run_routes(&state, "nan429", &body, true);
    let general_general_paths = take_dbg_general_path_total_for_test();
    let key_of = |response: &Value| {
        response["aggregations"]["values"]["buckets"]
            .as_array()
            .expect("buckets")
            .first()
            .expect("the merged bucket")["key"]
            .to_string()
    };
    eprintln!(
        "lot3 P1-3: streamed key={} (dv={dv} streaming={streaming})\n\
         lot3 P1-3: general  key={} (dv={dv_g} streaming={streaming_g})",
        key_of(&streamed),
        key_of(&general),
    );
    assert_eq!(general["hits"]["total"]["value"], 3, "{general}");
    assert_parity(&streamed, &general);
    assert_eq!(
        (dv, streaming),
        (0, 0),
        "a NaN score must decline the streaming collector to the general path: {streamed}"
    );
    eprintln!(
        "lot3 P2 counter: streamed general_path_total={streamed_general_paths} \
         general general_path_total={general_general_paths}"
    );
    assert_eq!(
        (streamed_general_paths, general_general_paths),
        (1, 1),
        "one general-family traversal per request, however it is served"
    );
}

#[test]
fn lot3_p1_cancellation_after_last_scoring_poll() {
    use std::cell::Cell;
    use std::rc::Rc;

    use surch_types::execution::{test_checkpoints, CancelCause, ExecutionContext, Stage};

    // Meme fixture que `lot3_cancellation_mid_stream_is_a_clean_stop`
    // (1 000 documents, agregat sous-champ ville.raw), mais
    // l'observateur annule au poll de scoring du DERNIER bloc
    // (1 000 documents / blocs de 256 = 4 polls de scoring, un par
    // bloc a l'offset 0). L'extraction, le comptage et la finalisation
    // du dernier bloc ne pollent pas aujourd'hui : le compteur de
    // service est incremente avant l'arbitrage terminal.
    let state = AppState::default();
    let mapping = IndexMapping::from_properties_value(&lot2a_properties()).expect("lot2a mapping");
    state.create_index(LOT2A_INDEX, Some(mapping), json!({}), Default::default());
    let writes: Vec<DocumentWriteOperation> = (0..1_000)
        .map(|i| DocumentWriteOperation::Index {
            index: LOT2A_INDEX.to_owned(),
            id: format!("s{i:04}"),
            source: json!({
                "pays": "xx", "grp": "g1",
                "code_kw": format!("c{}", i % 7),
                "ville": format!("Ville{}", i % 50),
            }),
        })
        .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
    state.refresh_index(LOT2A_INDEX).expect("refresh");

    let body = terms_body(
        json!({"bool": {
            "must": [{"term": {"pays": "xx"}}],
            "must_not": [{"term": {"grp": "never"}}],
        }}),
        "ville.raw",
    );
    let request = parse_search_request(&body.to_string()).expect("valid request");
    let indices = [LOT2A_INDEX.to_owned()];
    let context = ExecutionContext::cancellable();
    let token = context.clone();
    let polls = Rc::new(Cell::new(0_u64));
    let seen = Rc::clone(&polls);
    take_streaming_terms_served_for_test();
    let result = test_checkpoints::observe(
        move |stage, _| {
            if stage == Stage::Scoring {
                seen.set(seen.get() + 1);
                if seen.get() >= 4 {
                    token.cancel(CancelCause::ClientDisconnected);
                }
            }
        },
        || run_search_with_context(&state, &indices, &request, Some(&context)),
    );
    let served = take_streaming_terms_served_for_test();
    eprintln!(
        "lot3 P1-4: scoring polls={} streaming_served={served} result_err={}",
        polls.get(),
        result.is_err()
    );
    assert!(context.is_cancelled(), "the observer must have cancelled");
    let error = result.expect_err("cancellation after the last scoring poll must be a typed error");
    eprintln!("lot3 P1-4: cancellation error = {error:?}");
    assert_eq!(
        served, 0,
        "served must not be incremented before the counting/finalization checkpoints arbitrate"
    );
}

#[tokio::test]
async fn lot3_p2_fuzzy_disk_differential_across_blocks() {
    // Differentiel disque : 600 matches fuzzy franchissant deux
    // frontieres de bloc (256) et un dernier bloc court (88),
    // `min_score` exactement sur le score observe (documents
    // identiques, scores egaux des deux voies). Couvre les branches
    // de remise a zero du batch fuzzy disque par bloc.
    let docs: Vec<(String, Value)> = (0..600)
        .map(|i| {
            (
                format!("d{i:04}"),
                json!({"SEXE": "F", "COMMUNE_NAISSANCE": "Beta", "PRENOM": "Jean"}),
            )
        })
        .collect();
    let state = build(Layout::DiskMultiSegment, &docs, &[]).await;

    let fuzzy = json!({"fuzzy": {"COMMUNE_NAISSANCE": {"value": "betta", "fuzziness": 1}}});
    let probe = json!({"size": 1, "query": fuzzy.clone()});
    let probe_request = parse_search_request(&probe.to_string()).expect("probe request");
    let probe_response =
        run_search_checked(&state, &["deces".to_owned()], &probe_request).expect("probe search");
    let probe_json: Value = serde_json::from_str(&serialized(probe_response)).expect("probe JSON");
    let observed = probe_json["hits"]["hits"][0]["_score"]
        .as_f64()
        .expect("observed fuzzy score");
    eprintln!("lot3 P2: observed fuzzy score = {observed}");

    let body = json!({
        "size": 0, "track_total_hits": true, "min_score": observed,
        "query": {"bool": {
            "must": [fuzzy],
            "must_not": [{"term": {"SEXE": "never"}}],
        }},
        "aggs": {
            "values": {"terms": {"field": "COMMUNE_NAISSANCE.raw", "size": 10}},
            "distinct": {"cardinality": {"field": "COMMUNE_NAISSANCE.raw"}},
        },
    });
    let (response, _, _) = assert_streaming_parity(&state, "deces", &body);
    assert_terms(&response, 600, &[("beta", 600)]);
}

// ---------------------------------------------------------------------
// Re-revue Codex PR #113 (2 P1 + 2 P2 residuels sur 3ba2701).
// ---------------------------------------------------------------------

#[test]
fn lot3_rereview_p1_selection_resolved_after_publish_is_one_generation() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex};

    // G1 matche {a1, b1} (pays=xx, grp != never). Le hook avant le pin
    // laisse une publication G2 atterrir APRES la resolution des IDs
    // (positifs et negatifs) et AVANT le parcours epingle : b1 passe
    // pays=yy, c1 (pays=xx) apparait. G2 matche {a1, c1}. Un parcours
    // des ids G1 sur la vue G2 compterait {a1} seul — absent des deux
    // generations. Le flux doit repondre integralement d'une
    // generation : ici G2, en parite avec le general post-publication.
    let mut state = AppState::default();
    let properties = json!({
        "pays": {"type": "keyword"},
        "grp": {"type": "keyword"},
        "code_kw": {"type": "keyword"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("mapping");
    state.create_index("sel429", Some(mapping), json!({}), Default::default());
    let writes: Vec<DocumentWriteOperation> = [
        ("a1", json!({"pays": "xx", "grp": "g1", "code_kw": "a"})),
        ("b1", json!({"pays": "xx", "grp": "g1", "code_kw": "b"})),
    ]
    .into_iter()
    .map(|(id, source)| DocumentWriteOperation::Index {
        index: "sel429".to_owned(),
        id: id.to_owned(),
        source,
    })
    .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
    state.refresh_index("sel429").expect("refresh G1");

    let body = terms_body(
        json!({"bool": {
            "must": [{"term": {"pays": "xx"}}],
            "must_not": [{"term": {"grp": "never"}}],
        }}),
        "code_kw",
    );
    // Reference G1 (avant publication) : total 2, buckets a/b.
    let (gen1, _, _) = run_routes(&state, "sel429", &body, true);
    assert_terms(&gen1, 2, &[("a", 1), ("b", 1)]);

    let (start_tx, start_rx) = mpsc::channel::<()>();
    let (ack_tx, ack_rx) = mpsc::channel::<()>();
    let writer_state = state.clone();
    let landed = Arc::new(AtomicBool::new(false));
    let writer_landed = Arc::clone(&landed);
    let writer = std::thread::spawn(move || {
        if start_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .is_err()
        {
            return;
        }
        let writes: Vec<DocumentWriteOperation> = vec![
            DocumentWriteOperation::Index {
                index: "sel429".to_owned(),
                id: "b1".to_owned(),
                source: json!({"pays": "yy", "grp": "g1", "code_kw": "b"}),
            },
            DocumentWriteOperation::Index {
                index: "sel429".to_owned(),
                id: "c1".to_owned(),
                source: json!({"pays": "xx", "grp": "g1", "code_kw": "c"}),
            },
        ];
        let _ = writer_state.apply_document_writes(writes);
        let _ = writer_state.refresh_index("sel429");
        writer_landed.store(true, Ordering::SeqCst);
        let _ = ack_tx.send(());
    });
    let armed = Arc::new(AtomicBool::new(true));
    let ack_rx = Arc::new(Mutex::new(ack_rx));
    state.before_streaming_pin_for_test = Some(Arc::new(move || {
        if armed.swap(false, Ordering::SeqCst) {
            let _ = start_tx.send(());
            let ack = ack_rx
                .lock()
                .expect("ack lock")
                .recv_timeout(std::time::Duration::from_secs(30));
            assert!(
                ack.is_ok(),
                "concurrent publish must complete before the pin"
            );
        }
    }));
    let (streamed, dv, streaming) = run_routes(&state, "sel429", &body, false);
    state.before_streaming_pin_for_test = None;
    writer.join().expect("writer thread");
    assert!(
        landed.load(Ordering::SeqCst),
        "publish landed before the pin"
    );
    // Reference G2 : le general apres publication.
    let (general_g2, _, _) = run_routes(&state, "sel429", &body, true);
    eprintln!(
        "lot3 rereview P1-1: streamed total={} buckets={:?} (dv={dv} streaming={streaming})\n\
         lot3 rereview P1-1: general-G2 total={} buckets={:?}\n\
         lot3 rereview P1-1: general-G1 total={} buckets={:?}",
        streamed["hits"]["total"]["value"],
        buckets(&streamed),
        general_g2["hits"]["total"]["value"],
        buckets(&general_g2),
        gen1["hits"]["total"]["value"],
        buckets(&gen1),
    );
    assert_terms(&general_g2, 2, &[("a", 1), ("c", 1)]);
    assert_parity(&streamed, &general_g2);
    assert_eq!(
        (dv, streaming),
        (0, 1),
        "the retried selection is served by the streaming collector: {streamed}"
    );
}

#[test]
fn lot3_rereview_p1_cancel_during_selective_f17_is_not_served() {
    use std::sync::Arc;

    use surch_types::execution::{CancelCause, ExecutionContext};

    // Meme fixture que `lot3_p1_cancellation_after_last_scoring_poll`
    // (1 000 documents, agregat sous-champ ville.raw, branche F17
    // SELECTIVE car kept <= SMALL_MATCHED_SET_MAX), mais la
    // deconnexion est injectee PENDANT la validation F17 selective
    // (hook), apres le dernier poll de scoring et de comptage. La
    // validation rend Ok : le compteur de service ne doit pas monter
    // et la requete doit porter l'erreur typee 408.
    let state = AppState::default();
    let mapping = IndexMapping::from_properties_value(&lot2a_properties()).expect("lot2a mapping");
    state.create_index(LOT2A_INDEX, Some(mapping), json!({}), Default::default());
    let writes: Vec<DocumentWriteOperation> = (0..1_000)
        .map(|i| DocumentWriteOperation::Index {
            index: LOT2A_INDEX.to_owned(),
            id: format!("s{i:04}"),
            source: json!({
                "pays": "xx", "grp": "g1",
                "code_kw": format!("c{}", i % 7),
                "ville": format!("Ville{}", i % 50),
            }),
        })
        .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
    state.refresh_index(LOT2A_INDEX).expect("refresh");

    let body = terms_body(
        json!({"bool": {
            "must": [{"term": {"pays": "xx"}}],
            "must_not": [{"term": {"grp": "never"}}],
        }}),
        "ville.raw",
    );
    let request = parse_search_request(&body.to_string()).expect("valid request");
    let indices = [LOT2A_INDEX.to_owned()];
    let context = ExecutionContext::cancellable();
    let token = context.clone();
    let mut state = state;
    state.before_subfield_streaming_for_test = Some(Arc::new(move || {
        token.cancel(CancelCause::ClientDisconnected);
    }));
    take_streaming_terms_served_for_test();
    let result = run_search_with_context(&state, &indices, &request, Some(&context));
    state.before_subfield_streaming_for_test = None;
    let served = take_streaming_terms_served_for_test();
    let error = result.expect_err("disconnect during selective F17 must be a typed error");
    eprintln!(
        "lot3 rereview P1-2: status={} streaming_served={served} error={error:?}",
        error.status
    );
    assert!(context.is_cancelled(), "the hook must have cancelled");
    assert_eq!(error.status, 408, "{error:?}");
    assert_eq!(
        served, 0,
        "a disconnect during selective F17 validation is not a served request"
    );
    // L'etat n'est pas laisse dans un residu : la meme requete non
    // annulee repond ensuite integralement, en parite avec le general.
    let (response, _, _) = assert_streaming_parity(&state, LOT2A_INDEX, &body);
    assert_eq!(response["hits"]["total"]["value"], 1_000, "{response}");
}

#[tokio::test]
async fn lot3_rereview_p2_fuzzy_disk_tail_of_63() {
    // Re-revue2 P2: the previous differential held a single dictionary
    // term (`beta`), so the fuzzy expansion produced ONE should term and
    // the scorer never assigned a batch group (a group requires >= 2
    // should terms): the disk batch path stayed unexercised. This
    // fixture carries two dictionary terms within fuzziness 2 of
    // `betta` (`beta` at distance 1, `beth` at distance 2), interleaved
    // over 575 matches = two collector blocks of 256 then a tail of 63
    // (< `FUZZY_BATCH_MIN_IDS` = 64). The streaming run must therefore
    // fill exactly 2 disk batches and score the tail with the
    // per-document scorer, at `min_score` exactly on the minimum score
    // observed over the probe hits (every document survives).
    let docs: Vec<(String, Value)> = (0..575)
        .map(|i| {
            (
                format!("d{i:04}"),
                json!({
                    "SEXE": "F",
                    "COMMUNE_NAISSANCE": if i % 2 == 0 { "beta" } else { "beth" },
                    "PRENOM": "Jean",
                }),
            )
        })
        .collect();
    let state = build(Layout::DiskMultiSegment, &docs, &[]).await;

    let fuzzy = json!({"fuzzy": {"COMMUNE_NAISSANCE": {"value": "betta", "fuzziness": 2}}});
    let probe = json!({"size": 600, "query": fuzzy.clone()});
    let probe_request = parse_search_request(&probe.to_string()).expect("probe request");
    let probe_response =
        run_search_checked(&state, &["deces".to_owned()], &probe_request).expect("probe search");
    let probe_json: Value = serde_json::from_str(&serialized(probe_response)).expect("probe JSON");
    let hits = probe_json["hits"]["hits"].as_array().expect("probe hits");
    assert_eq!(hits.len(), 575, "probe matches beta+beth: {probe_json}");
    let observed = hits
        .iter()
        .map(|hit| hit["_score"].as_f64().expect("observed fuzzy score"))
        .fold(f64::INFINITY, f64::min);
    eprintln!("lot3 rereview2 P2 fuzzy63: observed min fuzzy score = {observed}");

    let body = json!({
        "size": 0, "track_total_hits": true, "min_score": observed,
        "query": {"bool": {
            "must": [fuzzy],
            "must_not": [{"term": {"SEXE": "never"}}],
        }},
        "aggs": {
            "values": {"terms": {"field": "COMMUNE_NAISSANCE.raw", "size": 10}},
            "distinct": {"cardinality": {"field": "COMMUNE_NAISSANCE.raw"}},
        },
    });
    DISK_SCORE_BATCHES.set(0);
    let (response, dv, streaming) = run_routes(&state, "deces", &body, false);
    let batches = DISK_SCORE_BATCHES.get();
    eprintln!("lot3 rereview2 P2 fuzzy63: disk batches on streaming run = {batches}");
    assert_eq!(
        (dv, streaming),
        (0, 1),
        "expected a streaming answer: {response}"
    );
    assert_eq!(
        batches, 2,
        "two full 256 blocks scored via the disk batch, the 63 tail via \
         the per-document scorer: {response}"
    );
    assert_terms(&response, 575, &[("beta", 288), ("beth", 287)]);
    let (general, dv_general, streaming_general) = run_routes(&state, "deces", &body, true);
    assert_eq!((dv_general, streaming_general), (0, 0));
    assert_parity(&response, &general);
}

// ---------------------------------------------------------------------
// Re-revue2 Codex PR #113 (3 P1 + 1 P2 residuels sur 051ba03).
// ---------------------------------------------------------------------

#[test]
fn lot3_rereview2_p1_pinned_general_fallback_after_three_stale_selections() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    fn publish(state: &AppState, ops: Vec<(&str, Value)>) {
        let writes: Vec<DocumentWriteOperation> = ops
            .into_iter()
            .map(|(id, source)| DocumentWriteOperation::Index {
                index: "fallback429".to_owned(),
                id: id.to_owned(),
                source,
            })
            .collect();
        assert!(state
            .apply_document_writes(writes)
            .iter()
            .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
        state.refresh_index("fallback429").expect("publish refresh");
    }

    // Generations (query: pays=xx AND grp != never, agg code_kw):
    //   G1 {a,b} --pin1--> G2 {a,c} --pin2--> G3 {a,c,d} --pin3--> G4 {a,c,d,e}
    //   G4 --after candidate resolution--> G5 {a,c,d,f}
    // The pin hook publishes before each of the three streaming pins, so
    // every selection fingerprint is stale at its pin. The repli general
    // must then answer ONE whole generation (G4 here, pinned before any
    // resolution): on the pre-fix code it re-resolved candidates under
    // G4, the after-resolution hook published G5, hydration by internal
    // id under G5 with the _source re-check dropped `e` and missed `f`:
    // {a,c,d}, a generation that never existed.
    let mut state = AppState::default();
    let properties = json!({
        "pays": {"type": "keyword"},
        "grp": {"type": "keyword"},
        "code_kw": {"type": "keyword"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("mapping");
    state.create_index("fallback429", Some(mapping), json!({}), Default::default());
    publish(
        &state,
        vec![
            ("a1", json!({"pays": "xx", "grp": "g1", "code_kw": "a"})),
            ("b1", json!({"pays": "xx", "grp": "g1", "code_kw": "b"})),
        ],
    );
    let body = terms_body(
        json!({"bool": {
            "must": [{"term": {"pays": "xx"}}],
            "must_not": [{"term": {"grp": "never"}}],
        }}),
        "code_kw",
    );
    let pin_calls = Arc::new(AtomicUsize::new(0));
    let pin_state = state.clone();
    let pin_calls_hook = Arc::clone(&pin_calls);
    state.before_streaming_pin_for_test = Some(Arc::new(move || {
        match pin_calls_hook.fetch_add(1, Ordering::SeqCst) {
            0 => publish(
                &pin_state,
                vec![
                    ("b1", json!({"pays": "yy", "grp": "g1", "code_kw": "b"})),
                    ("c1", json!({"pays": "xx", "grp": "g1", "code_kw": "c"})),
                ],
            ),
            1 => publish(
                &pin_state,
                vec![("d1", json!({"pays": "xx", "grp": "g1", "code_kw": "d"}))],
            ),
            2 => publish(
                &pin_state,
                vec![("e1", json!({"pays": "xx", "grp": "g1", "code_kw": "e"}))],
            ),
            _ => {}
        }
    }));
    let landed = Arc::new(AtomicBool::new(false));
    let landed_hook = Arc::clone(&landed);
    let resolve_state = state.clone();
    state.after_candidate_resolution_for_test = Some(Arc::new(move || {
        if !landed_hook.swap(true, Ordering::SeqCst) {
            publish(
                &resolve_state,
                vec![
                    ("e1", json!({"pays": "yy", "grp": "g1", "code_kw": "e"})),
                    ("f1", json!({"pays": "xx", "grp": "g1", "code_kw": "f"})),
                ],
            );
        }
    }));

    let request = parse_search_request(&body.to_string()).expect("valid request");
    take_doc_values_aggs_served_for_test();
    take_streaming_terms_served_for_test();
    let result = run_search_checked(&state, &["fallback429".to_owned()], &request);
    state.before_streaming_pin_for_test = None;
    state.after_candidate_resolution_for_test = None;
    let dv = take_doc_values_aggs_served_for_test() as usize;
    let streaming = take_streaming_terms_served_for_test() as usize;
    let streamed: Value =
        serde_json::from_str(&serialized(result.expect("fallback search succeeds")))
            .expect("search JSON");
    eprintln!(
        "lot3 rereview2 P1-1: pins={} landed_between_resolution_and_hydration={} \
         dv={dv} streaming={streaming} streamed_total={} streamed_buckets={:?}",
        pin_calls.load(Ordering::SeqCst),
        landed.load(Ordering::SeqCst),
        streamed["hits"]["total"]["value"],
        buckets(&streamed),
    );
    assert_eq!(pin_calls.load(Ordering::SeqCst), 3, "three stale pins");
    // Design revision D1: the hook is transmitted to the pinned private
    // view, so candidate resolution inside the fallback lands G5 on the
    // LIVE store while the fallback still answers the pinned G4.
    assert!(
        landed.load(Ordering::SeqCst),
        "the candidate-resolution hook must land during the pinned fallback: \
         transmitted to the private view, executed against the live store"
    );
    assert_eq!(
        (dv, streaming),
        (0, 0),
        "the pinned general fallback is not a streaming serve: {streamed}"
    );
    assert_terms(&streamed, 4, &[("a", 1), ("c", 1), ("d", 1), ("e", 1)]);
    let (general, _, _) = run_routes(&state, "fallback429", &body, true);
    assert_terms(&general, 4, &[("a", 1), ("c", 1), ("d", 1), ("f", 1)]);
}

fn scroll429_setup() -> (AppState, String) {
    let state = AppState::default();
    let properties = json!({
        "pays": {"type": "keyword"},
        "grp": {"type": "keyword"},
        "code_kw": {"type": "keyword"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("mapping");
    state.create_index("scroll429", Some(mapping), json!({}), Default::default());
    let writes: Vec<DocumentWriteOperation> = (0..30)
        .map(|i| DocumentWriteOperation::Index {
            index: "scroll429".to_owned(),
            id: format!("s{i:02}"),
            source: json!({"pays": "xx", "grp": "g1", "code_kw": format!("c{}", i % 3)}),
        })
        .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
    state.refresh_index("scroll429").expect("refresh");
    let body = terms_body(
        json!({"bool": {
            "must": [{"term": {"pays": "xx"}}],
            "must_not": [{"term": {"grp": "never"}}],
        }}),
        "code_kw",
    );
    (state, body.to_string())
}

async fn axum_status_json(response: axum::response::Response) -> (u16, Value) {
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");
    let value: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, value)
}

#[tokio::test]
async fn lot3_rereview2_p1_scroll_disconnect_before_advance_replays_old_id() {
    use std::collections::HashMap;
    use std::sync::Arc;

    use surch_types::execution::{CancelCause, ExecutionContext};

    // Initial scroll (size 0 streaming shape) publishes scroll id1. On
    // the next page, the hook disconnects AFTER the search ran and
    // BEFORE the cursor advances: pre-fix, `finish()` had already won
    // the CAS inside the collector, so the advance replaced id1 anyway
    // and a reconnect with id1 got 404 (replay impossible). Post-fix
    // the advance arbitrates the terminal completion itself: the
    // disconnect wins, the page rolls back under id1, and replaying id1
    // answers the same page again. The cancelled page is not served.
    let (mut state, body) = scroll429_setup();
    let params: HashMap<String, String> = HashMap::from([
        ("scroll".to_owned(), "1m".to_owned()),
        ("request_cache".to_owned(), "false".to_owned()),
    ]);
    take_streaming_terms_served_for_test();
    let initial_context = ExecutionContext::cancellable();
    let (status, initial) = axum_status_json(handle_search(
        &state,
        "scroll429",
        &params,
        &body,
        &initial_context,
        std::time::Instant::now(),
    ))
    .await;
    assert_eq!(status, 200, "{initial}");
    assert_eq!(take_streaming_terms_served_for_test(), 1, "{initial}");
    let scroll_id = initial["_scroll_id"]
        .as_str()
        .expect("scroll id")
        .to_owned();

    let context = ExecutionContext::cancellable();
    let token = context.clone();
    state.before_scroll_advance_for_test = Some(Arc::new(move || {
        token.cancel(CancelCause::ClientDisconnected);
    }));
    let page_body = json!({"scroll": "1m", "scroll_id": scroll_id}).to_string();
    take_streaming_terms_served_for_test();
    let (status, page) = axum_status_json(handle_scroll(
        &state,
        &page_body,
        &context,
        std::time::Instant::now(),
    ))
    .await;
    let served = take_streaming_terms_served_for_test();
    state.before_scroll_advance_for_test = None;
    eprintln!("lot3 rereview2 P1-2 scroll-disconnect: status={status} served={served} page={page}");
    assert_eq!(status, 408, "{page}");
    assert_eq!(served, 0, "a page lost to disconnect is not served");

    let replay_context = ExecutionContext::cancellable();
    take_streaming_terms_served_for_test();
    let (status, replay) = axum_status_json(handle_scroll(
        &state,
        &page_body,
        &replay_context,
        std::time::Instant::now(),
    ))
    .await;
    let served = take_streaming_terms_served_for_test();
    eprintln!("lot3 rereview2 P1-2 scroll-replay: status={status} served={served} replay={replay}");
    assert_eq!(status, 200, "old scroll id must replay: {replay}");
    assert_eq!(served, 1, "{replay}");
    assert_terms(&replay, 30, &[("c0", 10), ("c1", 10), ("c2", 10)]);
    let new_id = replay["_scroll_id"].as_str().expect("next scroll id");
    assert_ne!(new_id, scroll_id, "the replay advances to a fresh id");
}

#[tokio::test]
async fn lot3_rereview2_p1_scroll_clear_before_advance_not_served() {
    use std::collections::HashMap;
    use std::sync::Arc;

    use surch_types::execution::ExecutionContext;

    // Concurrent clear between the search and the cursor advance:
    // pre-fix the advance answered 404 AFTER the collector had already
    // counted the request served. Post-fix the 404 stands (the clear
    // wins) but nothing was served.
    let (mut state, body) = scroll429_setup();
    let params: HashMap<String, String> = HashMap::from([
        ("scroll".to_owned(), "1m".to_owned()),
        ("request_cache".to_owned(), "false".to_owned()),
    ]);
    let (status, initial) = axum_status_json(handle_search(
        &state,
        "scroll429",
        &params,
        &body,
        &ExecutionContext::cancellable(),
        std::time::Instant::now(),
    ))
    .await;
    assert_eq!(status, 200, "{initial}");
    let scroll_id = initial["_scroll_id"]
        .as_str()
        .expect("scroll id")
        .to_owned();

    let clearer = state.clone();
    let cleared_id = scroll_id.clone();
    state.before_scroll_advance_for_test = Some(Arc::new(move || {
        clearer.scroll_table.clear(&[&cleared_id]);
    }));
    let page_body = json!({"scroll": "1m", "scroll_id": scroll_id}).to_string();
    take_streaming_terms_served_for_test();
    let (status, page) = axum_status_json(handle_scroll(
        &state,
        &page_body,
        &ExecutionContext::cancellable(),
        std::time::Instant::now(),
    ))
    .await;
    let served = take_streaming_terms_served_for_test();
    state.before_scroll_advance_for_test = None;
    eprintln!("lot3 rereview2 P1-2 scroll-clear: status={status} served={served} page={page}");
    assert_eq!(status, 404, "the clear wins over the advance: {page}");
    assert_eq!(served, 0, "no 404-after-served");
}

#[test]
fn lot3_rereview2_p1_cache_disconnect_before_put_not_published() {
    use std::collections::HashMap;
    use std::sync::Arc;

    use surch_types::execution::{CancelCause, ExecutionContext};

    // Disconnect landing during serialization (before_cache_put hook),
    // before the cache publication arbitrates: pre-fix the collector's
    // early `finish` had already completed the context, so both the
    // checkpoint gate and the publish-time finish read Ok and the
    // entry was published (and counted served) for a disconnected
    // client. Post-fix neither the publication nor the served count
    // happens; a clean retry publishes normally.
    let (mut state, body) = scroll429_setup();
    let context = ExecutionContext::cancellable();
    let token = context.clone();
    state.before_cache_put = Some(Arc::new(move || {
        token.cancel(CancelCause::ClientDisconnected);
    }));
    take_streaming_terms_served_for_test();
    let response = handle_search(
        &state,
        "scroll429",
        &HashMap::new(),
        &body,
        &context,
        std::time::Instant::now(),
    );
    let served = take_streaming_terms_served_for_test();
    let cached = state.search_cache_get("scroll429", hash_search_body(&body));
    eprintln!(
        "lot3 rereview2 P1-2 cache-disconnect: status={} served={served} cached={}",
        response.status().as_u16(),
        cached.is_some(),
    );
    assert_eq!(response.status().as_u16(), 408);
    assert_eq!(served, 0, "a disconnected request is not served");
    assert!(cached.is_none(), "cache must not publish on disconnect");

    state.before_cache_put = None;
    let retry = handle_search(
        &state,
        "scroll429",
        &HashMap::new(),
        &body,
        &ExecutionContext::cancellable(),
        std::time::Instant::now(),
    );
    assert_eq!(retry.status().as_u16(), 200);
    assert!(
        state
            .search_cache_get("scroll429", hash_search_body(&body))
            .is_some(),
        "a clean retry publishes the cache entry"
    );
}

// ---------------------------------------------------------------------
// Design revision D1-D5 (terms429-lot3-design-revision-astra-2712).
// Deterministic memory refusals ride a thread-local meter; phase
// witnesses ride `TermsFinishPhase` windows. Each test names its
// window and must fail on 89b9ec0 for the reason stated there.
// ---------------------------------------------------------------------

use std::cell::Cell as Lot3Cell;

thread_local! {
    static LOT3_METER: Lot3Cell<i64> = const { Lot3Cell::new(0) };
}

fn lot3_meter() -> i64 {
    LOT3_METER.with(Lot3Cell::get)
}

fn lot3_meter_set(value: i64) {
    LOT3_METER.with(|cell| cell.set(value));
}

struct FinishHookGuard;

impl FinishHookGuard {
    fn install(hook: super::TermsFinishHook) -> Self {
        super::set_terms_finish_hook_for_test(Some(hook));
        Self
    }
}

impl Drop for FinishHookGuard {
    fn drop(&mut self) {
        super::set_terms_finish_hook_for_test(None);
        lot3_meter_set(0);
    }
}

fn assert_circuit_breaking(error: &crate::OpenSearchError) {
    assert_eq!(error.status, 429, "{error:?}");
    assert_eq!(
        error.error.error_type, "circuit_breaking_exception",
        "{error:?}"
    );
}

#[test]
fn lot3_fallback_exact_prefix_numeric_postings() {
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    fn build(docs: Vec<(&str, &str)>) -> AppState {
        let state = AppState::default();
        let properties = json!({
            "code": {"type": "text", "index_prefixes": {"min_chars": 2, "max_chars": 5}},
        });
        let mapping = IndexMapping::from_properties_value(&properties).expect("mapping");
        state.create_index("prefix429", Some(mapping), json!({}), Default::default());
        let writes: Vec<DocumentWriteOperation> = docs
            .into_iter()
            .map(|(id, code)| DocumentWriteOperation::Index {
                index: "prefix429".to_owned(),
                id: id.to_owned(),
                source: json!({"code": code}),
            })
            .collect();
        assert!(state
            .apply_document_writes(writes)
            .iter()
            .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
        state.refresh_index("prefix429").expect("refresh");
        state
    }

    // Window AFTER_THREE_STALE_PINS: the pin hook publishes a fresh
    // generation before each streaming pin, so all three selections
    // diverge and the pinned general fallback serves. Historical
    // general selection (postings, exact numeric prefix) admits only
    // "1940"; the pre-fix fallback re-checked `_source` and also
    // admitted "1.194".
    fn run_fallback(state: &AppState, body: &Value) -> Value {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        let pins = Arc::new(AtomicUsize::new(0));
        let pins_hook = Arc::clone(&pins);
        let hook_state = state.clone();
        let mut state_mut = state.clone();
        state_mut.before_streaming_pin_for_test = Some(Arc::new(move || {
            let n = pins_hook.fetch_add(1, AtomicOrdering::SeqCst);
            if n < 3 {
                let writes = vec![DocumentWriteOperation::Index {
                    index: "prefix429".to_owned(),
                    id: format!("dummy{n}"),
                    source: json!({"code": format!("dummy{n}")}),
                }];
                assert!(hook_state
                    .apply_document_writes(writes)
                    .iter()
                    .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
                hook_state.refresh_index("prefix429").expect("refresh");
            }
        }));
        let request = parse_search_request(&body.to_string()).expect("valid request");
        take_doc_values_aggs_served_for_test();
        take_streaming_terms_served_for_test();
        let result = run_search_checked(&state_mut, &["prefix429".to_owned()], &request);
        state_mut.before_streaming_pin_for_test = None;
        assert_eq!(pins.load(Ordering::SeqCst), 3, "three stale pins");
        let (dv, streaming) = (
            take_doc_values_aggs_served_for_test() as usize,
            take_streaming_terms_served_for_test() as usize,
        );
        assert_eq!((dv, streaming), (0, 0), "fallback is not a served route");
        serde_json::from_str(&serialized(result.expect("fallback search succeeds")))
            .expect("search JSON")
    }

    let body = terms_body(json!({"prefix": {"code": "194"}}), "code");

    let state = build(vec![("d1", "1.194"), ("d2", "1940")]);
    let streamed = run_fallback(&state, &body);
    assert_terms(&streamed, 1, &[("1940", 1)]);
    let (general, _, _) = run_routes(&state, "prefix429", &body, true);
    assert_terms(&general, 1, &[("1940", 1)]);

    // Variant without the positive witness: zero buckets.
    let state = build(vec![("d1", "1.194")]);
    let streamed = run_fallback(&state, &body);
    assert_eq!(streamed["hits"]["total"]["value"], 0, "{streamed}");
    assert_eq!(
        streamed["aggregations"]["values"]["buckets"],
        json!([]),
        "{streamed}"
    );
    let (general, _, _) = run_routes(&state, "prefix429", &body, true);
    assert_eq!(general["hits"]["total"]["value"], 0, "{general}");
    assert_eq!(
        general["aggregations"]["values"]["buckets"],
        json!([]),
        "{general}"
    );
}

#[test]
fn lot3_fallback_missing_pin_then_recreate() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    fn publish(state: &AppState, ops: Vec<(&str, Value)>) {
        let writes: Vec<DocumentWriteOperation> = ops
            .into_iter()
            .map(|(id, source)| DocumentWriteOperation::Index {
                index: "missing429".to_owned(),
                id: id.to_owned(),
                source,
            })
            .collect();
        assert!(state
            .apply_document_writes(writes)
            .iter()
            .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
        state.refresh_index("missing429").expect("publish refresh");
    }

    let mut state = AppState::default();
    let properties = json!({
        "pays": {"type": "keyword"},
        "grp": {"type": "keyword"},
        "code_kw": {"type": "keyword"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("mapping");
    state.create_index(
        "missing429",
        Some(mapping.clone()),
        json!({}),
        Default::default(),
    );
    publish(
        &state,
        vec![
            ("a1", json!({"pays": "xx", "grp": "g1", "code_kw": "a"})),
            ("b1", json!({"pays": "xx", "grp": "g1", "code_kw": "b"})),
        ],
    );
    let body = terms_body(
        json!({"bool": {
            "must": [{"term": {"pays": "xx"}}],
            "must_not": [{"term": {"grp": "never"}}],
        }}),
        "code_kw",
    );
    let pins = Arc::new(AtomicUsize::new(0));
    let pins_hook = Arc::clone(&pins);
    let pin_state = state.clone();
    state.before_streaming_pin_for_test = Some(Arc::new(move || {
        match pins_hook.fetch_add(1, Ordering::SeqCst) {
            0 => publish(
                &pin_state,
                vec![
                    ("b1", json!({"pays": "yy", "grp": "g1", "code_kw": "b"})),
                    ("c1", json!({"pays": "xx", "grp": "g1", "code_kw": "c"})),
                ],
            ),
            1 => publish(
                &pin_state,
                vec![("d1", json!({"pays": "xx", "grp": "g1", "code_kw": "d"}))],
            ),
            2 => publish(
                &pin_state,
                vec![("e1", json!({"pays": "xx", "grp": "g1", "code_kw": "e"}))],
            ),
            _ => {}
        }
    }));
    // Window AFTER_MISSING_PIN_BEFORE_RETURN: the fallback entry hook
    // deletes the index (the terminal pin then misses); the
    // after-missing-pin hook recreates the name with a sentinel before
    // the fallback returns. D2: the 404 propagates — the recreated
    // index must not be read by this request.
    let deleted = Arc::new(AtomicBool::new(false));
    let deleted_hook = Arc::clone(&deleted);
    let delete_state = state.clone();
    state.before_pinned_fallback_for_test = Some(Arc::new(move || {
        if !deleted_hook.swap(true, Ordering::SeqCst) {
            delete_state.delete_index("missing429");
        }
    }));
    let recreated = Arc::new(AtomicBool::new(false));
    let recreated_hook = Arc::clone(&recreated);
    let recreate_state = state.clone();
    let recreate_mapping = mapping.clone();
    state.after_missing_pin_for_test = Some(Arc::new(move || {
        if !recreated_hook.swap(true, Ordering::SeqCst) {
            recreate_state.create_index(
                "missing429",
                Some(recreate_mapping.clone()),
                json!({}),
                Default::default(),
            );
            publish(
                &recreate_state,
                vec![(
                    "s1",
                    json!({"pays": "xx", "grp": "g1", "code_kw": "sentinel"}),
                )],
            );
        }
    }));

    let request = parse_search_request(&body.to_string()).expect("valid request");
    take_doc_values_aggs_served_for_test();
    take_streaming_terms_served_for_test();
    let result = run_search_checked(&state, &["missing429".to_owned()], &request);
    state.before_streaming_pin_for_test = None;
    state.before_pinned_fallback_for_test = None;
    state.after_missing_pin_for_test = None;
    eprintln!(
        "lot3 D2: pins={} deleted={} recreated={} result={result:?}",
        pins.load(Ordering::SeqCst),
        deleted.load(Ordering::SeqCst),
        recreated.load(Ordering::SeqCst),
    );
    assert_eq!(pins.load(Ordering::SeqCst), 3, "three stale pins");
    assert!(
        deleted.load(Ordering::SeqCst),
        "index deleted before the pin"
    );
    assert!(
        recreated.load(Ordering::SeqCst),
        "index recreated before return"
    );
    let error = result.expect_err("the terminal pin miss must propagate as 404");
    assert_eq!(error.status, 404, "{error:?}");
    assert_eq!(
        error.error.error_type, "index_not_found_exception",
        "{error:?}"
    );
    assert_eq!(
        (
            take_doc_values_aggs_served_for_test(),
            take_streaming_terms_served_for_test()
        ),
        (0, 0),
        "no served counter on a missing-pin refusal"
    );

    // A new independent request finds the sentinel.
    let (response, _, _) = run_routes(&state, "missing429", &body, true);
    assert_terms(&response, 1, &[("sentinel", 1)]);
}

#[test]
fn lot3_sorted_512_scratch_is_sampled() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use surch_types::execution::ExecutionContext;

    use super::TermsFinishPhase;

    // 512 distinct keys, count 1 each: the counts map iterates in key
    // order, so the finalizer's stable sort sees an already-sorted
    // input (511 comparisons on Rust 1.96). Window
    // FIRST_SORT_COMPARISON: an independent meter reads 101 during the
    // comparisons and 0 outside the sort. Sampling from comparison 0
    // latches peak=101; the pre-fix mask (every 1024th) never samples.
    let state = AppState::default();
    let properties = json!({"code_kw": {"type": "keyword"}});
    let mapping = IndexMapping::from_properties_value(&properties).expect("mapping");
    state.create_index("sorted512", Some(mapping), json!({}), Default::default());
    let writes: Vec<DocumentWriteOperation> = (0..512)
        .map(|i| DocumentWriteOperation::Index {
            index: "sorted512".to_owned(),
            id: format!("d{i:04}"),
            source: json!({"code_kw": format!("k{i:03}")}),
        })
        .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
    state.refresh_index("sorted512").expect("refresh");
    let body = json!({
        "size": 0,
        "track_total_hits": true,
        "query": {"match_all": {}},
        "aggs": {"values": {"terms": {"field": "code_kw", "size": 10}}},
    });
    let request = parse_search_request(&body.to_string()).expect("valid request");
    let indices = ["sorted512".to_owned()];

    set_doc_values_aggs_override_for_test(Some(false));
    set_streaming_terms_disabled_for_test(true);
    let run_limited = |limit: u64| {
        let comparisons = Arc::new(AtomicUsize::new(0));
        let comparisons_hook = Arc::clone(&comparisons);
        lot3_meter_set(0);
        take_doc_values_aggs_served_for_test();
        take_streaming_terms_served_for_test();
        let result = {
            let _guard = FinishHookGuard::install(Arc::new(move |phase| match phase {
                TermsFinishPhase::SortComparison(_) => {
                    comparisons_hook.fetch_add(1, Ordering::SeqCst);
                    lot3_meter_set(101);
                }
                TermsFinishPhase::AfterSort => lot3_meter_set(0),
                _ => {}
            }));
            let context = ExecutionContext::cancellable().with_memory_limit(limit, lot3_meter);
            let result = run_search_with_context(&state, &indices, &request, Some(&context));
            (result, context.peak_memory())
        };
        let served = (
            take_doc_values_aggs_served_for_test(),
            take_streaming_terms_served_for_test(),
        );
        (comparisons.load(Ordering::SeqCst), result, served)
    };

    let (comparisons, (result, _peak), served) = run_limited(100);
    eprintln!("lot3 D3 limit100: comparisons={comparisons} served={served:?} result={result:?}");
    assert_eq!(comparisons, 511, "sorted 512 keys on Rust 1.96");
    let error = result.expect_err("peak 101 over limit 100 must refuse");
    assert_circuit_breaking(&error);
    assert_eq!(served, (0, 0), "a refused sort serves nothing");

    let (comparisons, (result, peak), served) = run_limited(101);
    assert_eq!(comparisons, 511, "sorted 512 keys on Rust 1.96");
    let response = result.expect("peak == limit stays admissible");
    assert_eq!(peak, 101, "the sampled peak is the sort-time meter");
    assert_eq!(served, (0, 0), "general route serves no counted route");
    let value: Value = serde_json::from_str(&serialized(response)).expect("search JSON");
    assert_eq!(value["hits"]["total"]["value"], 512, "{value}");
    assert_eq!(
        value["aggregations"]["values"]["buckets"]
            .as_array()
            .expect("buckets")
            .len(),
        10,
        "{value}"
    );
    assert_eq!(
        value["aggregations"]["values"]["sum_other_doc_count"], 502,
        "{value}"
    );
    set_doc_values_aggs_override_for_test(None);
    set_streaming_terms_disabled_for_test(false);
    lot3_meter_set(0);
}

fn lot3_d4_fixture() -> (AppState, String) {
    let state = AppState::default();
    let mapping = IndexMapping::from_properties_value(&lot2a_properties()).expect("lot2a mapping");
    state.create_index(LOT2A_INDEX, Some(mapping), json!({}), Default::default());
    let writes: Vec<DocumentWriteOperation> = (0..60)
        .map(|i| DocumentWriteOperation::Index {
            index: LOT2A_INDEX.to_owned(),
            id: format!("s{i:02}"),
            source: json!({
                "pays": "xx", "grp": "g1",
                "code_kw": format!("c{}", i % 5),
                "ville": format!("Ville{}", i % 13),
            }),
        })
        .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
    state.refresh_index(LOT2A_INDEX).expect("refresh");
    let body = terms_body(
        json!({"bool": {
            "must": [{"term": {"pays": "xx"}}],
            "must_not": [{"term": {"grp": "never"}}],
        }}),
        "ville.raw",
    );
    (state, body.to_string())
}

#[test]
fn lot3_rebuild_map_refusal_stops_before_vector() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use surch_types::execution::ExecutionContext;

    use super::TermsFinishPhase;

    // Window AFTER_REBUILT_INSERT_0 (streaming counts reconstruction):
    // the injected memory refusal must stop the pipeline before the
    // finalizer vector sees a single entry.
    let (state, body) = lot3_d4_fixture();
    let request = parse_search_request(&body).expect("valid request");
    let indices = [LOT2A_INDEX.to_owned()];
    let rebuilt = Arc::new(AtomicUsize::new(0));
    let pushed = Arc::new(AtomicUsize::new(0));
    let comparisons = Arc::new(AtomicUsize::new(0));
    let built = Arc::new(AtomicUsize::new(0));
    let (rebuilt_h, pushed_h, comparisons_h, built_h) = (
        Arc::clone(&rebuilt),
        Arc::clone(&pushed),
        Arc::clone(&comparisons),
        Arc::clone(&built),
    );
    lot3_meter_set(0);
    take_streaming_terms_served_for_test();
    take_doc_values_aggs_served_for_test();
    let result = {
        let _guard = FinishHookGuard::install(Arc::new(move |phase| match phase {
            TermsFinishPhase::RebuiltInserted(i) => {
                rebuilt_h.fetch_add(1, Ordering::SeqCst);
                if i == 0 {
                    lot3_meter_set(101);
                }
            }
            TermsFinishPhase::SortedPushed(_) => {
                pushed_h.fetch_add(1, Ordering::SeqCst);
            }
            TermsFinishPhase::SortComparison(_) => {
                comparisons_h.fetch_add(1, Ordering::SeqCst);
            }
            TermsFinishPhase::ResultBuilt => {
                built_h.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }));
        let context = ExecutionContext::cancellable().with_memory_limit(100, lot3_meter);
        run_search_with_context(&state, &indices, &request, Some(&context))
    };
    eprintln!(
        "lot3 D4 map: rebuilt={} pushed={} comparisons={} built={} result={result:?}",
        rebuilt.load(Ordering::SeqCst),
        pushed.load(Ordering::SeqCst),
        comparisons.load(Ordering::SeqCst),
        built.load(Ordering::SeqCst),
    );
    assert_eq!(
        rebuilt.load(Ordering::SeqCst),
        1,
        "refusal fires after insert 0"
    );
    assert_eq!(
        pushed.load(Ordering::SeqCst),
        0,
        "zero entries in the vector"
    );
    assert_eq!(comparisons.load(Ordering::SeqCst), 0, "zero comparisons");
    assert_eq!(built.load(Ordering::SeqCst), 0, "zero results built");
    assert_circuit_breaking(&result.expect_err("the refusal must surface as 429"));
    assert_eq!(
        (
            take_doc_values_aggs_served_for_test(),
            take_streaming_terms_served_for_test()
        ),
        (0, 0),
        "a refused reconstruction serves nothing"
    );
    lot3_meter_set(0);
    let replay = run_search_checked(&state, &indices, &request).expect("healthy replay");
    assert_eq!(replay.hits.total.as_ref().expect("total").value, 60);
    assert_eq!(
        take_streaming_terms_served_for_test(),
        1,
        "the replay serves"
    );
}

#[test]
fn lot3_rebuild_vec_refusal_stops_before_sort() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use surch_types::execution::ExecutionContext;

    use super::TermsFinishPhase;

    // Window AFTER_SORTED_PUSH_0 (finalizer vector reconstruction):
    // the injected refusal must stop before the sort compares once.
    let (state, body) = lot3_d4_fixture();
    let request = parse_search_request(&body).expect("valid request");
    let indices = [LOT2A_INDEX.to_owned()];
    let pushed = Arc::new(AtomicUsize::new(0));
    let comparisons = Arc::new(AtomicUsize::new(0));
    let built = Arc::new(AtomicUsize::new(0));
    let (pushed_h, comparisons_h, built_h) = (
        Arc::clone(&pushed),
        Arc::clone(&comparisons),
        Arc::clone(&built),
    );
    lot3_meter_set(0);
    take_streaming_terms_served_for_test();
    take_doc_values_aggs_served_for_test();
    let result = {
        let _guard = FinishHookGuard::install(Arc::new(move |phase| match phase {
            TermsFinishPhase::SortedPushed(i) => {
                pushed_h.fetch_add(1, Ordering::SeqCst);
                if i == 0 {
                    lot3_meter_set(101);
                }
            }
            TermsFinishPhase::SortComparison(_) => {
                comparisons_h.fetch_add(1, Ordering::SeqCst);
            }
            TermsFinishPhase::ResultBuilt => {
                built_h.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }));
        let context = ExecutionContext::cancellable().with_memory_limit(100, lot3_meter);
        run_search_with_context(&state, &indices, &request, Some(&context))
    };
    eprintln!(
        "lot3 D4 vec: pushed={} comparisons={} built={} result={result:?}",
        pushed.load(Ordering::SeqCst),
        comparisons.load(Ordering::SeqCst),
        built.load(Ordering::SeqCst),
    );
    assert_eq!(
        pushed.load(Ordering::SeqCst),
        1,
        "refusal fires after push 0"
    );
    assert_eq!(comparisons.load(Ordering::SeqCst), 0, "zero comparisons");
    assert_eq!(built.load(Ordering::SeqCst), 0, "zero results built");
    assert_circuit_breaking(&result.expect_err("the refusal must surface as 429"));
    assert_eq!(
        (
            take_doc_values_aggs_served_for_test(),
            take_streaming_terms_served_for_test()
        ),
        (0, 0),
        "a refused reconstruction serves nothing"
    );
    lot3_meter_set(0);
    let replay = run_search_checked(&state, &indices, &request).expect("healthy replay");
    assert_eq!(replay.hits.total.as_ref().expect("total").value, 60);
    assert_eq!(
        take_streaming_terms_served_for_test(),
        1,
        "the replay serves"
    );
}

#[test]
fn lot3_post_sort_refusal_stops_before_buckets() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use surch_types::execution::ExecutionContext;

    use super::TermsFinishPhase;

    // Window AFTER_SORT_BEFORE_BUCKETS: the injected refusal lands
    // right after the sort returns; no bucket/result may be built.
    let (state, body) = lot3_d4_fixture();
    let request = parse_search_request(&body).expect("valid request");
    let indices = [LOT2A_INDEX.to_owned()];
    let comparisons = Arc::new(AtomicUsize::new(0));
    let built = Arc::new(AtomicUsize::new(0));
    let (comparisons_h, built_h) = (Arc::clone(&comparisons), Arc::clone(&built));
    lot3_meter_set(0);
    take_streaming_terms_served_for_test();
    take_doc_values_aggs_served_for_test();
    let result = {
        let _guard = FinishHookGuard::install(Arc::new(move |phase| match phase {
            TermsFinishPhase::SortComparison(_) => {
                comparisons_h.fetch_add(1, Ordering::SeqCst);
            }
            TermsFinishPhase::AfterSort => lot3_meter_set(101),
            TermsFinishPhase::ResultBuilt => {
                built_h.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }));
        let context = ExecutionContext::cancellable().with_memory_limit(100, lot3_meter);
        run_search_with_context(&state, &indices, &request, Some(&context))
    };
    eprintln!(
        "lot3 D4 post-sort: comparisons={} built={} result={result:?}",
        comparisons.load(Ordering::SeqCst),
        built.load(Ordering::SeqCst),
    );
    assert!(comparisons.load(Ordering::SeqCst) > 0, "the sort did run");
    assert_eq!(built.load(Ordering::SeqCst), 0, "zero buckets built");
    assert_circuit_breaking(&result.expect_err("the refusal must surface as 429"));
    assert_eq!(
        (
            take_doc_values_aggs_served_for_test(),
            take_streaming_terms_served_for_test()
        ),
        (0, 0),
        "a refused finalization serves nothing"
    );
    lot3_meter_set(0);
    let replay = run_search_checked(&state, &indices, &request).expect("healthy replay");
    assert_eq!(replay.hits.total.as_ref().expect("total").value, 60);
    assert_eq!(
        take_streaming_terms_served_for_test(),
        1,
        "the replay serves"
    );
}

fn lot3_dv_refusal_case(state: &AppState, body: &Value) {
    use std::sync::Arc;

    use surch_types::execution::ExecutionContext;

    use super::doc_values_aggs::take_whole_index_shortcut_served_for_test;
    use super::TermsFinishPhase;

    let request = parse_search_request(&body.to_string()).expect("valid request");
    let indices = [LOT2A_INDEX.to_owned()];
    lot3_meter_set(0);
    take_doc_values_aggs_served_for_test();
    take_whole_index_shortcut_served_for_test();
    take_streaming_terms_served_for_test();
    set_doc_values_aggs_override_for_test(Some(true));
    let result = {
        let _guard = FinishHookGuard::install(Arc::new(move |phase| {
            if phase == TermsFinishPhase::LastTermsPostSort {
                lot3_meter_set(101);
            }
        }));
        let context = ExecutionContext::cancellable().with_memory_limit(100, lot3_meter);
        run_search_with_context(state, &indices, &request, Some(&context))
    };
    set_doc_values_aggs_override_for_test(None);
    let served = (
        take_doc_values_aggs_served_for_test(),
        take_whole_index_shortcut_served_for_test(),
        take_streaming_terms_served_for_test(),
    );
    eprintln!("lot3 D5 refusal: served={served:?} result={result:?}");
    assert_circuit_breaking(&result.expect_err("the last-terms refusal must surface as 429"));
    assert_eq!(
        served,
        (0, 0, 0),
        "no served counter after a last-terms refusal"
    );
    lot3_meter_set(0);
}

#[test]
fn lot3_dv_last_terms_memory_refusal_not_served() {
    // Window LAST_TERMS_POST_SORT, historical branch (`match_all` on
    // `code_kw`, doc-values forced): `terms` alone, then in last
    // position after `cardinality`. Pre-fix the branches recorded
    // served before the outer arbitration rendered the 429.
    let state = build_lot2a_state();
    let terms_only = json!({
        "size": 0,
        "track_total_hits": true,
        "query": {"match_all": {}},
        "aggs": {"values": {"terms": {"field": "code_kw", "size": 10}}},
    });
    let terms_last = json!({
        "size": 0,
        "track_total_hits": true,
        "query": {"match_all": {}},
        "aggs": {
            "distinct": {"cardinality": {"field": "code_kw"}},
            "values": {"terms": {"field": "code_kw", "size": 10}},
        },
    });
    for body in [&terms_only, &terms_last] {
        lot3_dv_refusal_case(&state, body);
        let (response, served) = run(&state, LOT2A_INDEX, body, Some(true));
        assert_eq!(served, 1, "{response}");
        assert_terms_minimal(&response, 6, &[("c1", 3), ("c2", 2), ("c3", 1)]);
    }
}

#[test]
fn lot3_mustnot_last_terms_memory_refusal_not_served() {
    // Window LAST_TERMS_POST_SORT, `run_mustnot_doc_values` branch:
    // same shapes over the certified must_not selection (4 retained).
    let state = build_lot2a_state();
    let terms_only = json!({
        "size": 0,
        "track_total_hits": true,
        "query": lot2a_query(),
        "aggs": {"values": {"terms": {"field": "code_kw", "size": 10}}},
    });
    let terms_last = json!({
        "size": 0,
        "track_total_hits": true,
        "query": lot2a_query(),
        "aggs": {
            "distinct": {"cardinality": {"field": "code_kw"}},
            "values": {"terms": {"field": "code_kw", "size": 10}},
        },
    });
    for body in [&terms_only, &terms_last] {
        lot3_dv_refusal_case(&state, body);
        let (response, served) = run(&state, LOT2A_INDEX, body, Some(true));
        assert_eq!(served, 1, "{response}");
        assert_terms_minimal(&response, 4, &[("c1", 1), ("c2", 2), ("c3", 1)]);
        if body["aggs"].get("distinct").is_some() {
            assert_eq!(
                response["aggregations"]["distinct"]["value"], 3,
                "{response}"
            );
        }
    }
}

#[test]
fn lot3_streaming_pre_finalization_timeout_never_reenters_checkpoint() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    use surch_types::execution::{CancelCause, ExecutionContext};

    use super::TermsFinishPhase;

    // D4 arm A: the pre-finalization checkpoint constates QueryTimeout
    // (`timed_out_partial` set) with a NON-empty first terms. The loop
    // must then build the partial payload without any further fallible
    // checkpoint. Rouge on 321deac: the rebuild inserts entry 0 and
    // recalls `at(0)` into the cancelled checkpoint (counted here as
    // phases firing after the recorded cause).
    let (mut state, body) = lot3_d4_fixture();
    let request = parse_search_request(&body).expect("valid request");
    let indices = [LOT2A_INDEX.to_owned()];
    let cause_seen = Arc::new(AtomicBool::new(false));
    let post_cause = Arc::new(AtomicUsize::new(0));
    let context = ExecutionContext::cancellable();
    let (block_cause, block_token) = (Arc::clone(&cause_seen), context.clone());
    state.after_streaming_block_for_test = Some(Arc::new(move || {
        if !block_cause.swap(true, Ordering::SeqCst) {
            block_token.cancel(CancelCause::QueryTimeout);
        }
    }));
    let walk_timeout = Arc::new(AtomicBool::new(false));
    let (phase_cause, phase_post, phase_walk) = (
        Arc::clone(&cause_seen),
        Arc::clone(&post_cause),
        Arc::clone(&walk_timeout),
    );
    take_streaming_terms_served_for_test();
    take_doc_values_aggs_served_for_test();
    let result = {
        let _guard = FinishHookGuard::install(Arc::new(move |phase: TermsFinishPhase| {
            // Re-review5 D4: the pre-validation checkpoint (:5028)
            // records the timeout; the pre-finalization checkpoint
            // (:5076) must then never run — its phase counts as a
            // post-cause recall like any checkpoint-bearing phase.
            match phase {
                TermsFinishPhase::WalkValidationTimeout => {
                    phase_walk.store(true, Ordering::SeqCst);
                }
                TermsFinishPhase::PreFinalizationCheckpoint => {
                    if phase_walk.load(Ordering::SeqCst) {
                        phase_post.fetch_add(1, Ordering::SeqCst);
                    }
                }
                _ if phase_cause.load(Ordering::SeqCst) => {
                    phase_post.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }
        }));
        run_search_with_context(&state, &indices, &request, Some(&context))
    };
    eprintln!(
        "lot3 D4 arm A: post_cause_phases={} walk_timeout={} result={result:?}",
        post_cause.load(Ordering::SeqCst),
        walk_timeout.load(Ordering::SeqCst)
    );
    assert!(cause_seen.load(Ordering::SeqCst), "the injection must land");
    assert!(
        walk_timeout.load(Ordering::SeqCst),
        "the pre-validation checkpoint must constated the timeout"
    );
    assert_eq!(
        post_cause.load(Ordering::SeqCst),
        0,
        "zero checkpoint-bearing phase after the recorded timeout"
    );
    let response = result.expect("a timeout keeps the partial answer");
    assert!(response.timed_out, "{response:?}");
    let value: Value = serde_json::from_str(&serialized(response)).expect("search JSON");
    assert_eq!(value["hits"]["total"]["relation"], "gte", "{value}");
    assert_eq!(
        value["aggregations"]["values"]["buckets"],
        json!([]),
        "{value}"
    );
    assert_eq!(
        (
            take_doc_values_aggs_served_for_test(),
            take_streaming_terms_served_for_test()
        ),
        (0, 0),
        "a timed-out partial serves nothing"
    );
    state.after_streaming_block_for_test = None;
    let replay = run_search_checked(&state, &indices, &request).expect("healthy replay");
    assert_eq!(replay.hits.total.as_ref().expect("total").value, 60);
    assert_eq!(
        take_streaming_terms_served_for_test(),
        1,
        "the replay serves"
    );
}

#[test]
fn lot3_streaming_empty_terms_timeout_skips_finish_entry() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    use surch_types::execution::{CancelCause, ExecutionContext};

    use super::TermsFinishPhase;

    // D4 arm B: timed-out-partial is already recorded when the loop
    // reaches an EMPTY terms (matched documents carry no `ville`):
    // the finalizer must not be entered at all. Rouge on 321deac:
    // `finish_terms_aggregation` is called and its entry checkpoint
    // re-enters the cancelled context.
    let mut state = AppState::default();
    let mapping = IndexMapping::from_properties_value(&lot2a_properties()).expect("lot2a mapping");
    state.create_index(LOT2A_INDEX, Some(mapping), json!({}), Default::default());
    let writes: Vec<DocumentWriteOperation> = (0..60)
        .map(|i| DocumentWriteOperation::Index {
            index: LOT2A_INDEX.to_owned(),
            id: format!("s{i:02}"),
            source: json!({"pays": "xx", "grp": "g1", "code_kw": format!("c{}", i % 5)}),
        })
        .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
    state.refresh_index(LOT2A_INDEX).expect("refresh");
    let body = terms_body(
        json!({"bool": {
            "must": [{"term": {"pays": "xx"}}],
            "must_not": [{"term": {"grp": "never"}}],
        }}),
        "ville.raw",
    );
    let request = parse_search_request(&body.to_string()).expect("valid request");
    let indices = [LOT2A_INDEX.to_owned()];
    let cause_seen = Arc::new(AtomicBool::new(false));
    let post_cause = Arc::new(AtomicUsize::new(0));
    let finish_entered = Arc::new(AtomicUsize::new(0));
    let context = ExecutionContext::cancellable();
    let (block_cause, block_token) = (Arc::clone(&cause_seen), context.clone());
    state.after_streaming_block_for_test = Some(Arc::new(move || {
        if !block_cause.swap(true, Ordering::SeqCst) {
            block_token.cancel(CancelCause::QueryTimeout);
        }
    }));
    let walk_timeout = Arc::new(AtomicBool::new(false));
    let (phase_cause, phase_post, phase_finish, phase_walk) = (
        Arc::clone(&cause_seen),
        Arc::clone(&post_cause),
        Arc::clone(&finish_entered),
        Arc::clone(&walk_timeout),
    );
    take_streaming_terms_served_for_test();
    take_doc_values_aggs_served_for_test();
    let result = {
        let _guard = FinishHookGuard::install(Arc::new(move |phase: TermsFinishPhase| {
            // Re-review5 D4: same witness as arm A — once the
            // pre-validation checkpoint records the timeout, the
            // pre-finalization checkpoint phase is a post-cause
            // recall and counts into `post_cause`.
            match phase {
                TermsFinishPhase::WalkValidationTimeout => {
                    phase_walk.store(true, Ordering::SeqCst);
                }
                TermsFinishPhase::PreFinalizationCheckpoint => {
                    if phase_walk.load(Ordering::SeqCst) {
                        phase_post.fetch_add(1, Ordering::SeqCst);
                    }
                }
                _ => {
                    if phase == TermsFinishPhase::FinishEntered {
                        phase_finish.fetch_add(1, Ordering::SeqCst);
                    }
                    if phase_cause.load(Ordering::SeqCst) {
                        phase_post.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        }));
        run_search_with_context(&state, &indices, &request, Some(&context))
    };
    eprintln!(
        "lot3 D4 arm B: post_cause_phases={} finish_entered={} walk_timeout={} result={result:?}",
        post_cause.load(Ordering::SeqCst),
        finish_entered.load(Ordering::SeqCst),
        walk_timeout.load(Ordering::SeqCst)
    );
    assert!(cause_seen.load(Ordering::SeqCst), "the injection must land");
    assert!(
        walk_timeout.load(Ordering::SeqCst),
        "the pre-validation checkpoint must constated the timeout"
    );
    assert_eq!(
        finish_entered.load(Ordering::SeqCst),
        0,
        "the finalizer is never entered after the recorded timeout"
    );
    assert_eq!(
        post_cause.load(Ordering::SeqCst),
        0,
        "zero checkpoint-bearing phase after the recorded timeout"
    );
    let response = result.expect("a timeout keeps the partial answer");
    assert!(response.timed_out, "{response:?}");
    let value: Value = serde_json::from_str(&serialized(response)).expect("search JSON");
    assert_eq!(value["hits"]["total"]["relation"], "gte", "{value}");
    assert_eq!(
        value["aggregations"]["values"]["buckets"],
        json!([]),
        "{value}"
    );
    assert_eq!(
        (
            take_doc_values_aggs_served_for_test(),
            take_streaming_terms_served_for_test()
        ),
        (0, 0),
        "a timed-out partial serves nothing"
    );
    state.after_streaming_block_for_test = None;
    let replay = run_search_checked(&state, &indices, &request).expect("healthy replay");
    assert_eq!(replay.hits.total.as_ref().expect("total").value, 60);
    assert_eq!(
        take_streaming_terms_served_for_test(),
        1,
        "the replay serves"
    );
}

#[test]
fn lot3_streaming_first_terms_timeout_skips_second_terms() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    use surch_types::execution::{CancelCause, ExecutionContext};

    use super::TermsFinishPhase;

    // D4 arm C: the timeout is constated DURING the first terms
    // finalization (injected at its first sorted push; the following
    // `at(0)` returns QueryTimeout). The loop must not start the second
    // terms on the success path. Rouge on 321deac: the second terms
    // rebuild fires RebuiltInserted phases into the cancelled context.
    let (state, _) = lot3_d4_fixture();
    let body = json!({
        "size": 0,
        "track_total_hits": true,
        "query": {"bool": {
            "must": [{"term": {"pays": "xx"}}],
            "must_not": [{"term": {"grp": "never"}}],
        }},
        "aggs": {
            "values": {"terms": {"field": "ville.raw", "size": 10}},
            "again": {"terms": {"field": "ville.raw", "size": 10}},
        },
    });
    let request = parse_search_request(&body.to_string()).expect("valid request");
    let indices = [LOT2A_INDEX.to_owned()];
    let cause_seen = Arc::new(AtomicBool::new(false));
    let post_cause = Arc::new(AtomicUsize::new(0));
    let finish_entered = Arc::new(AtomicUsize::new(0));
    let context = ExecutionContext::cancellable();
    let (phase_cause, phase_post, phase_finish, phase_token) = (
        Arc::clone(&cause_seen),
        Arc::clone(&post_cause),
        Arc::clone(&finish_entered),
        context.clone(),
    );
    take_streaming_terms_served_for_test();
    take_doc_values_aggs_served_for_test();
    let result = {
        let _guard = FinishHookGuard::install(Arc::new(move |phase: TermsFinishPhase| {
            if phase == TermsFinishPhase::FinishEntered {
                phase_finish.fetch_add(1, Ordering::SeqCst);
            }
            if phase_cause.load(Ordering::SeqCst) {
                phase_post.fetch_add(1, Ordering::SeqCst);
                return;
            }
            if phase == TermsFinishPhase::SortedPushed(0) {
                phase_cause.store(true, Ordering::SeqCst);
                phase_token.cancel(CancelCause::QueryTimeout);
            }
        }));
        run_search_with_context(&state, &indices, &request, Some(&context))
    };
    eprintln!(
        "lot3 D4 arm C: post_cause_phases={} finish_entered={} result={result:?}",
        post_cause.load(Ordering::SeqCst),
        finish_entered.load(Ordering::SeqCst)
    );
    assert!(cause_seen.load(Ordering::SeqCst), "the injection must land");
    assert_eq!(
        finish_entered.load(Ordering::SeqCst),
        1,
        "only the first terms finalizer is entered"
    );
    assert_eq!(
        post_cause.load(Ordering::SeqCst),
        0,
        "the second terms never starts after the recorded timeout"
    );
    let response = result.expect("a timeout keeps the partial answer");
    assert!(response.timed_out, "{response:?}");
    let value: Value = serde_json::from_str(&serialized(response)).expect("search JSON");
    assert_eq!(value["hits"]["total"]["relation"], "gte", "{value}");
    assert_eq!(
        value["aggregations"]["values"]["buckets"],
        json!([]),
        "{value}"
    );
    assert_eq!(
        value["aggregations"]["again"]["buckets"],
        json!([]),
        "{value}"
    );
    assert_eq!(
        (
            take_doc_values_aggs_served_for_test(),
            take_streaming_terms_served_for_test()
        ),
        (0, 0),
        "a timed-out partial serves nothing"
    );
    let replay = run_search_checked(&state, &indices, &request).expect("healthy replay");
    assert_eq!(replay.hits.total.as_ref().expect("total").value, 60);
    assert_eq!(
        take_streaming_terms_served_for_test(),
        1,
        "the replay serves"
    );
}

/// Healthy Aggregation-poll count of one doc-values run (the observer
/// fires just after each successful poll, so the count identifies the
/// LAST poll — the one immediately before the served counters).
fn lot3_count_aggregation_polls(state: &AppState, request: &super::SearchRequest) -> u64 {
    use std::cell::Cell;
    use std::rc::Rc;

    use surch_types::execution::{test_checkpoints, ExecutionContext, Stage};

    let polls = Rc::new(Cell::new(0_u64));
    let seen = Rc::clone(&polls);
    set_doc_values_aggs_override_for_test(Some(true));
    let _healthy = test_checkpoints::observe(
        move |stage, _| {
            if stage == Stage::Aggregation {
                seen.set(seen.get() + 1);
            }
        },
        || {
            run_search_with_context(
                state,
                &[LOT2A_INDEX.to_owned()],
                request,
                Some(&ExecutionContext::cancellable()),
            )
        },
    );
    set_doc_values_aggs_override_for_test(None);
    polls.get()
}

/// Cancel `cause` at the very last Aggregation poll of the run: the
/// observer runs inside that poll after its cause read, so the cancel
/// lands in the window between the checkpoint and the served increment.
fn lot3_cancel_at_last_aggregation_poll(
    state: &AppState,
    request: &super::SearchRequest,
    target: u64,
    cause: surch_types::execution::CancelCause,
) -> Result<super::SearchResponse, crate::OpenSearchError> {
    use std::cell::Cell;
    use std::rc::Rc;

    use surch_types::execution::{test_checkpoints, ExecutionContext, Stage};

    let context = ExecutionContext::cancellable();
    let token = context.clone();
    let polls = Rc::new(Cell::new(0_u64));
    let seen = Rc::clone(&polls);
    set_doc_values_aggs_override_for_test(Some(true));
    let result = test_checkpoints::observe(
        move |stage, _| {
            if stage == Stage::Aggregation {
                let count = seen.get() + 1;
                seen.set(count);
                if count == target {
                    token.cancel(cause);
                }
            }
        },
        || run_search_with_context(state, &[LOT2A_INDEX.to_owned()], request, Some(&context)),
    );
    set_doc_values_aggs_override_for_test(None);
    result
}

#[test]
fn lot3_dv_cancel_at_last_check_not_served() {
    use surch_types::execution::CancelCause;

    use super::doc_values_aggs::take_whole_index_shortcut_served_for_test;

    // D5 rouge: a cancellation winning between the last checkpoint's
    // cause read and the served increment must leave every counter at
    // zero. Rouge on 321deac: the check precedes response assembly and
    // hits hydration, the cancel lands after it, both counters move,
    // and only the outer arbitration refuses the counted request.
    // The shape (`bool.must[match_all]`, size > 0, default sort, no
    // highlight) really exercises the shortcut counter.
    let state = build_lot2a_state();
    let body = json!({
        "size": 10,
        "track_total_hits": true,
        "query": {"bool": {"must": [{"match_all": {}}]}},
        "aggs": {"values": {"terms": {"field": "code_kw", "size": 10}}},
    });
    let request = parse_search_request(&body.to_string()).expect("valid request");
    let target = lot3_count_aggregation_polls(&state, &request);
    assert!(target > 0, "the historical branch must poll Aggregation");
    eprintln!("lot3 D5 historical: healthy Aggregation polls = {target}");
    // Healthy control: both counters really move on this shape.
    {
        take_doc_values_aggs_served_for_test();
        take_whole_index_shortcut_served_for_test();
        take_streaming_terms_served_for_test();
        set_doc_values_aggs_override_for_test(Some(true));
        let healthy = run_search_with_context(
            &state,
            &[LOT2A_INDEX.to_owned()],
            &request,
            Some(&surch_types::execution::ExecutionContext::cancellable()),
        )
        .expect("healthy control");
        set_doc_values_aggs_override_for_test(None);
        assert!(!healthy.timed_out);
        assert_eq!(
            (
                take_doc_values_aggs_served_for_test(),
                take_whole_index_shortcut_served_for_test(),
                take_streaming_terms_served_for_test()
            ),
            (1, 1, 0),
            "healthy control exercises the shortcut branch"
        );
    }
    for cause in [CancelCause::ClientDisconnected, CancelCause::QueryTimeout] {
        take_doc_values_aggs_served_for_test();
        take_whole_index_shortcut_served_for_test();
        take_streaming_terms_served_for_test();
        let result = lot3_cancel_at_last_aggregation_poll(&state, &request, target, cause);
        let served = (
            take_doc_values_aggs_served_for_test(),
            take_whole_index_shortcut_served_for_test(),
            take_streaming_terms_served_for_test(),
        );
        eprintln!(
            "lot3 D5 historical {cause:?}: served={served:?} result_is_err={}",
            result.is_err()
        );
        assert_eq!(
            served,
            (0, 0, 0),
            "{cause:?}: no counter after the last-check refusal"
        );
        match cause {
            CancelCause::ClientDisconnected => {
                assert!(result.is_err(), "the external refusal must surface");
            }
            CancelCause::QueryTimeout => {
                let response = result.expect("a timeout keeps the partial answer");
                assert!(response.timed_out, "{response:?}");
            }
            _ => unreachable!(),
        }
    }
    let replay =
        run_search_checked(&state, &[LOT2A_INDEX.to_owned()], &request).expect("healthy replay");
    assert!(!replay.timed_out);
}

#[test]
fn lot3_mustnot_cancel_at_last_check_not_served() {
    use surch_types::execution::CancelCause;

    use super::doc_values_aggs::take_whole_index_shortcut_served_for_test;

    // D5 rouge, `run_mustnot_doc_values` branch: same last-poll window
    // as the historical branch. Rouge on 321deac: served = 1 despite
    // the external refusal.
    let state = build_lot2a_state();
    let body = json!({
        "size": 0,
        "track_total_hits": true,
        "query": lot2a_query(),
        "aggs": {"values": {"terms": {"field": "code_kw", "size": 10}}},
    });
    let request = parse_search_request(&body.to_string()).expect("valid request");
    let target = lot3_count_aggregation_polls(&state, &request);
    assert!(target > 0, "the must_not branch must poll Aggregation");
    eprintln!("lot3 D5 must_not: healthy Aggregation polls = {target}");
    for cause in [CancelCause::ClientDisconnected, CancelCause::QueryTimeout] {
        take_doc_values_aggs_served_for_test();
        take_whole_index_shortcut_served_for_test();
        take_streaming_terms_served_for_test();
        let result = lot3_cancel_at_last_aggregation_poll(&state, &request, target, cause);
        let served = (
            take_doc_values_aggs_served_for_test(),
            take_whole_index_shortcut_served_for_test(),
            take_streaming_terms_served_for_test(),
        );
        eprintln!(
            "lot3 D5 must_not {cause:?}: served={served:?} result_is_err={}",
            result.is_err()
        );
        assert_eq!(
            served,
            (0, 0, 0),
            "{cause:?}: no counter after the last-check refusal"
        );
        match cause {
            CancelCause::ClientDisconnected => {
                assert!(result.is_err(), "the external refusal must surface");
            }
            CancelCause::QueryTimeout => {
                let response = result.expect("a timeout keeps the partial answer");
                assert!(response.timed_out, "{response:?}");
            }
            _ => unreachable!(),
        }
    }
    let replay =
        run_search_checked(&state, &[LOT2A_INDEX.to_owned()], &request).expect("healthy replay");
    assert!(!replay.timed_out);
}

#[test]
fn lot3_dv_shortcut_memory_refusal_at_last_terms_not_served() {
    use super::doc_values_aggs::take_whole_index_shortcut_served_for_test;

    // D5 shortcut coverage with a memory refusal at the last check:
    // the `bool.must[match_all]` + size > 0 shape really increments
    // the shortcut counter when healthy (1), and must leave it at 0
    // when the last-terms refusal lands.
    let state = build_lot2a_state();
    let body = json!({
        "size": 10,
        "track_total_hits": true,
        "query": {"bool": {"must": [{"match_all": {}}]}},
        "aggs": {"values": {"terms": {"field": "code_kw", "size": 10}}},
    });
    lot3_dv_refusal_case(&state, &body);
    let (response, served) = run(&state, LOT2A_INDEX, &body, Some(true));
    assert_eq!(served, 1, "{response}");
    assert_eq!(
        take_whole_index_shortcut_served_for_test(),
        1,
        "healthy replay exercises the shortcut branch: {response}"
    );
}

fn assert_terms_minimal(response: &Value, total: u64, expected: &[(&str, u64)]) {
    assert_eq!(response["hits"]["total"]["value"], total, "{response}");
    assert_eq!(
        buckets(response),
        expected
            .iter()
            .map(|(k, v)| ((*k).to_owned(), *v))
            .collect::<BTreeMap<_, _>>()
    );
}
