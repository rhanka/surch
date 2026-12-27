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
//! after resolution, before streaming. The replacer thread arms and
//! then waits on a gate BEFORE its first lock-taking call
//! (`try_delete_index` reaches store read guards through the
//! `writer_of` admin path), so while gated it holds no store guard
//! and cannot be what blocks a writer. The test thread — itself
//! holding no guard between channel operations — then probes
//! `store_write_blocked_for_test` while both other threads are
//! parked: the only reader that can block that independent write
//! attempt is the search's published view. Only after the probe are
//! the replacer gate and the search resume opened, replacer first.
//! Every wait is bounded by [`WAIT`]: on the correct interleaving
//! each completes in milliseconds, and a deadlock regression fails
//! the test instead of hanging it.

use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use surch_index::mapping::IndexMapping;

use super::l1c_tests::serialized;
use super::{parse_search_request, run_search};
use crate::state::{AppState, DocumentWriteOperation, DocumentWriteResult};

/// Bound for every wait in the race test (channel receives in the
/// test thread, the parked hook, the gated replacer): the correct
/// interleaving completes each wait in milliseconds, so this only
/// fires on a deadlock regression, which then fails promptly
/// instead of hanging the test binary.
const WAIT: Duration = Duration::from_secs(30);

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
            // Bounded park: if the test thread died before resuming,
            // proceed (releasing any view guard) instead of hanging.
            let _ = resume.recv_timeout(WAIT);
        }
    }));

    let body_text = general_body().to_string();
    let (result_tx, result_rx) = mpsc::channel::<String>();
    let _searcher = std::thread::spawn(move || {
        let request = parse_search_request(&body_text).expect("valid request");
        let response = run_search(&racing, &[INDEX.to_owned()], &request);
        let _ = result_tx.send(serialized(response));
    });

    reached_rx
        .recv_timeout(WAIT)
        .expect("search reaches streaming after resolving ids");

    // Replace the index: delete, recreate, and write `b` into internal
    // slot 0 with sort value "000" — the value a mixed read would
    // label with `a`'s public id. The replacer arms, then waits on a
    // gate BEFORE `try_delete_index`: that call reaches the store
    // through `admin_write`/`writer_of`, which take transient read
    // guards, so a replacer left free to run could itself make a
    // `try_write` probe fail and be mistaken for the search's view
    // (the Codex P2 on the previous orchestration). Gated, it has
    // made no lock-taking call and holds no guard.
    let (attempting_tx, attempting_rx) = mpsc::channel::<()>();
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let (replaced_tx, replaced_rx) = mpsc::channel::<()>();
    let replacer_state = state.clone();
    let _replacer = std::thread::spawn(move || {
        let _ = attempting_tx.send(());
        // Bounded gate wait: if the test thread died before opening
        // it, proceed with the replacement instead of hanging.
        let _ = gate_rx.recv_timeout(WAIT);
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
        let _ = replaced_tx.send(());
    });
    attempting_rx
        .recv_timeout(WAIT)
        .expect("replacer arms its replacement attempt");

    // Independent write attempt, made by this thread while the search
    // is parked in the hook and the replacer is gated before its
    // first lock-taking call. This thread holds no store guard
    // between channel operations, so the only reader that can block
    // the probe is the search's published view guard: on the
    // single-view collection it is held across the hook; under the
    // former two-lock collection the resolution guard was already
    // dropped and the streaming guard not yet taken, so the probe
    // deterministically succeeds there. Recorded, not asserted yet,
    // so both parked threads are released and collected first.
    let blocked_while_parked = state.store_write_blocked_for_test();

    // Release the replacer first, then the search: on the single
    // view the delete's store write lock waits for the collection;
    // on the former two-lock code the replacement lands while the
    // search is parked between its guards, which is exactly the
    // mix this test exists to catch.
    let _ = gate_tx.send(());
    resume_tx.send(()).expect("resume the search");

    let response_text = result_rx
        .recv_timeout(WAIT)
        .expect("search completes after resume");
    replaced_rx
        .recv_timeout(WAIT)
        .expect("replacement completes after the search");

    assert!(
        blocked_while_parked,
        "search must hold its published view across streaming: a store \
         writer is blocked while it is parked, with the replacer gated \
         before delete (holding no guard) and this thread holding none"
    );

    let body: Value = serde_json::from_str(&response_text).expect("json");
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
