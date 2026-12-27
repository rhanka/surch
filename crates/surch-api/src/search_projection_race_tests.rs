//! Agg429 replacement race (Codex P1 review of the 429 delta): a
//! concurrent delete/recreate of the projected index must never pair
//! one document's public id with another document's stored sort value.
//!
//! The general path (> [`super::SMALL_MATCHED_SET_MAX`] matched) used
//! to resolve public ids to internal ids under one store read lock,
//! then reopen the index by name under another lock to stream values:
//! internal slot 0 of a recreated index can belong to a different
//! document. The collection now runs under one published view, so a
//! replacement attempted between resolution and streaming waits for
//! the view and the search answers from its own generation.
//!
//! Deterministic orchestration, no sleeps: the
//! `before_subfield_streaming_for_test` hook parks the search thread
//! after resolution, still holding its view; the replacer thread
//! signals it is about to replace the index; the test then proves a
//! store writer is blocked (the search holds the view) before
//! resuming the search.

use std::sync::{mpsc, Arc, Mutex};

use serde_json::{json, Value};
use surch_index::mapping::IndexMapping;

use super::l1c_tests::serialized;
use super::{parse_search_request, run_search};
use crate::state::{AppState, DocumentWriteOperation, DocumentWriteResult};

const INDEX: &str = "deces";
const DECES_DEFINITION: &str =
    include_str!("../../../tests/matchid_compat/deces/mapping_real.json");

fn deces_mapping() -> IndexMapping {
    let definition: Value = serde_json::from_str(DECES_DEFINITION).expect("json");
    let properties = &definition["mappings"]["properties"];
    IndexMapping::from_properties_value(properties).expect("mapping")
}

fn write(state: &AppState, id: &str, nom: &str) {
    let writes = vec![DocumentWriteOperation::Index {
        index: INDEX.to_owned(),
        id: id.to_owned(),
        source: json!({
            "UID": id,
            "NOM": nom,
            "PRENOM": "P",
            "SEXE": "F",
        }),
    }];
    for result in state.apply_document_writes(writes) {
        assert!(matches!(result, DocumentWriteResult::Applied { .. }));
    }
}

/// The unreadable-column general form (hits + sort + aggregations):
/// with more than `SMALL_MATCHED_SET_MAX` matches it is served by the
/// general path behind the validation probe.
fn general_body() -> Value {
    json!({
        "query": {"match": {"SEXE": "F"}},
        "track_total_hits": true,
        "size": 10,
        "sort": [{"NOM.raw": "asc"}],
        "aggs": {
            "composite": {"composite": {"size": 100, "sources": [
                {"nom": {"terms": {"field": "NOM.raw"}}},
                {"prenom": {"terms": {"field": "PRENOM.raw"}}},
            ]}},
            "distinct_nom": {"cardinality": {"field": "NOM.raw"}},
        },
    })
}

#[test]
fn index_replacement_between_resolution_and_streaming_never_mixes_sort_values() {
    let state = AppState::default();
    state.create_index(INDEX, Some(deces_mapping()), json!({}), Default::default());
    state.set_merge_fanin_override(INDEX, 0);
    // `a` takes internal slot 0 with sort value "aaa"; 2,049 matched
    // fillers push the set over the general-path threshold.
    write(&state, "a", "AAA");
    let mut writes = Vec::new();
    for n in 0..2_049 {
        let id = format!("f{n:04}");
        writes.push(DocumentWriteOperation::Index {
            index: INDEX.to_owned(),
            id: id.clone(),
            source: json!({
                "UID": id,
                "NOM": "ZZZ",
                "PRENOM": "P",
                "SEXE": "F",
            }),
        });
    }
    for chunk in writes.chunks(512) {
        for result in state.apply_document_writes(chunk.to_vec()) {
            assert!(matches!(result, DocumentWriteResult::Applied { .. }));
        }
    }
    state.refresh_index(INDEX).expect("index refreshes");

    // Park the search after id resolution, before streaming.
    let (reached_tx, reached_rx) = mpsc::channel::<()>();
    let (resume_tx, resume_rx) = mpsc::channel::<()>();
    // Channels are not `Sync`; the hook must be, so they wait behind a
    // mutex taken once (the `pause_app` pattern of the writer tests).
    let hold = Mutex::new(Some((reached_tx, resume_rx)));
    let mut racing = state.clone();
    racing.before_subfield_streaming_for_test = Some(Arc::new(move || {
        if let Some((reached, resume)) = hold.lock().expect("hook lock").take() {
            let _ = reached.send(());
            let _ = resume.recv();
        }
    }));

    let body_text = general_body().to_string();
    let searcher = std::thread::spawn(move || {
        let request = parse_search_request(&body_text).expect("valid request");
        run_search(&racing, &[INDEX.to_owned()], &request)
    });

    reached_rx
        .recv()
        .expect("search reaches streaming after resolving ids");

    // Replace the index: delete, recreate, and write `b` into internal
    // slot 0 with sort value "000" — the value a mixed read would
    // label with `a`'s public id.
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let replacer_state = state.clone();
    let replacer = std::thread::spawn(move || {
        let _ = started_tx.send(());
        replacer_state
            .try_delete_index(INDEX)
            .expect("replacement deletes the old index");
        replacer_state.create_index(INDEX, Some(deces_mapping()), json!({}), Default::default());
        replacer_state.index_document(
            INDEX,
            "b",
            json!({"UID": "b", "NOM": "000", "PRENOM": "P", "SEXE": "F"}),
        );
        replacer_state
            .refresh_index(INDEX)
            .expect("replacement refreshes");
    });
    started_rx
        .recv()
        .expect("replacer attempts the replacement");

    // The search holds its published view across the attempt: a store
    // writer cannot land until the collection is done.
    assert!(
        state.store_write_blocked_for_test(),
        "replacement must wait for the search's published view"
    );
    resume_tx.send(()).expect("resume the search");

    let response = searcher.join().expect("search thread panicked");
    replacer.join().expect("replacer thread panicked");

    let body: Value = serde_json::from_str(&serialized(response)).expect("json");
    assert_eq!(
        body["hits"]["total"],
        json!({"value": 2_050, "relation": "eq"}),
        "{body}"
    );
    let hits = body["hits"]["hits"].as_array().expect("hits");
    assert_eq!(hits[0]["_id"], "a", "{body}");
    assert_eq!(
        hits[0]["sort"],
        json!(["aaa"]),
        "a must keep its own sort value, never b's: {body}"
    );
    assert!(
        hits.iter().all(|hit| hit["_id"] != "b"),
        "the answer comes from the searched generation: {body}"
    );

    // The replacement landed only after the search: the index now
    // holds just `b`.
    assert!(state.index_exists(INDEX));
    assert_eq!(state.count(INDEX), 1);
}
