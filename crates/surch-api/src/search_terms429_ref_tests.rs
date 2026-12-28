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
    set_doc_values_aggs_override_for_test, take_doc_values_aggs_served_for_test,
};
use super::l1c_tests::{build, serialized, Layout};
use super::{parse_search_request, run_search_checked};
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
// serialise dans les postings (`scalar_values`, state.rs) tandis que
// le predicat `_source` ignore l'objet (`scalars`, search.rs). Une
// clause `term` — positive OU negative — sur cette chaine diverge
// donc entre postings et predicat : elle ne peut pas etre certifiee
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
    // General (reference forcee) : le predicat ignore l'objet, aucun
    // document n'est retire — total 5, c1:2 c2:2 c3:1. Voie migree
    // non corrigee : les postings retirent b0,b1 — total 3.
    let negative = json!({"bool": {
        "must": [{"term": {"pays": "xx"}}],
        "must_not": [{"term": {"meta": "{\"x\":1}"}}],
    }});
    // Positif : meme clause en positif. General : predicat faux
    // partout — total 0, aucun bucket. Non corrigee : b0,b1 — total 2.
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
