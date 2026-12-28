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
use crate::state::{AppState, DocumentWriteOperation, DocumentWriteResult};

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
