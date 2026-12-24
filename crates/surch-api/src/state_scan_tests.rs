//! A filtered scan does not hold the store: writes are applied and published
//! while it runs, and it answers from the documents it started with.

use std::{cell::Cell, sync::mpsc, time::Duration};

use serde_json::json;

use super::*;

const WAIT: Duration = Duration::from_secs(10);
const DOCS: usize = 500;

fn source(version: &str, id: usize) -> Value {
    json!({"version": version, "even": id.is_multiple_of(2)})
}

fn put(id: usize, version: &str) -> DocumentWriteOperation {
    DocumentWriteOperation::Index {
        index: "docs".into(),
        id: id.to_string(),
        source: source(version, id),
    }
}

/// Two published generations, the first one committed, and document 0 deleted.
fn fixture() -> AppState {
    let app = AppState::default();
    app.apply_document_writes((0..DOCS / 2).map(|id| put(id, "old")).collect());
    app.refresh_index("docs").unwrap();
    app.apply_document_writes((DOCS / 2..DOCS).map(|id| put(id, "old")).collect());
    app.delete_document("docs", "0");
    app.ensure_terms_ready("docs");
    app
}

/// Run `scan` on its own thread. Stop it inside its filter, on its tenth
/// document, until `write` returned: a scan that held the store would block
/// the write, and fail the test after `WAIT`.
fn write_during_scan<T: Send>(
    app: &AppState,
    scan: impl FnOnce(&dyn Fn(&Value) -> bool) -> T + Send,
    write: impl FnOnce(&AppState) + Send + 'static,
) -> T {
    let (reached, mid_scan) = mpsc::channel();
    let (resume, resumed) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let scan = scope.spawn(move || {
            let read = Cell::new(0);
            scan(&|source| {
                read.set(read.get() + 1);
                if read.get() == 10 {
                    reached.send(()).unwrap();
                    // An error once the test failed: let the scan end.
                    let _ = resumed.recv();
                }
                source["even"] == true
            })
        });
        mid_scan.recv_timeout(WAIT).expect("the scan starts");
        let (done, written) = mpsc::channel();
        let writer = app.clone();
        std::thread::spawn(move || {
            write(&writer);
            let _ = done.send(());
        });
        let progress = written.recv_timeout(WAIT);
        drop(resume);
        let result = scan.join().unwrap();
        progress.expect("a write completes while the scan runs");
        result
    })
}

/// Change what is before and after the point where the scan stopped, then
/// publish and fold it.
fn rewrite(app: &AppState) {
    app.delete_document("docs", "2");
    app.delete_document("docs", "400");
    app.apply_document_writes(vec![put(4, "new"), put(402, "new"), put(DOCS, "new")]);
    app.refresh_index("docs").unwrap();
    assert_eq!(app.get_document("docs", "402"), Some(source("new", 402)));
}

fn even_ids_before() -> Vec<String> {
    (2..DOCS).step_by(2).map(|id| id.to_string()).collect()
}

fn assert_documents_before(found: &[StoredDocument]) {
    let ids: Vec<&str> = found.iter().map(|found| found.id.as_str()).collect();
    assert_eq!(ids, even_ids_before());
    assert!(found.iter().all(|found| found.source["version"] == "old"));
}

/// The same scan once the writes are published.
fn assert_documents_after(found: &[StoredDocument]) {
    let mut expected = even_ids_before();
    expected.retain(|id| !["2", "4", "400", "402"].contains(&id.as_str()));
    expected.extend(["4", "402", "500"].map(String::from));
    let ids: Vec<&str> = found.iter().map(|found| found.id.as_str()).collect();
    assert_eq!(ids, expected);
}

#[test]
fn writes_progress_during_a_filtered_scan() {
    let app = fixture();
    let scan = |accept: &dyn Fn(&Value) -> bool| app.matching_documents("docs", accept);
    assert_documents_before(&write_during_scan(&app, scan, rewrite));
    assert_documents_after(&scan(&|source| source["even"] == true));
}

#[test]
fn writes_progress_during_a_filtered_count() {
    let app = fixture();
    let count = |accept: &dyn Fn(&Value) -> bool| -> u64 {
        app.count_matching_documents("docs", None, accept)
    };
    let before = even_ids_before().len() as u64;
    assert_eq!(write_during_scan(&app, count, rewrite), before);
    // Two deleted, one added.
    assert_eq!(count(&|source| source["even"] == true), before - 1);
}

#[test]
fn writes_progress_during_a_filtered_candidate_read() {
    let app = fixture();
    let candidates: Vec<u32> = (0..DOCS as u32).collect();
    let read = |accept: &dyn Fn(&Value) -> bool| {
        let found = app.matching_documents_with_internal_ids("docs", &candidates, accept);
        let (ids, documents): (Vec<u32>, Vec<StoredDocument>) = found.into_iter().unzip();
        assert!(ids.is_sorted());
        documents
    };
    assert_documents_before(&write_during_scan(&app, read, rewrite));
}

#[test]
fn a_scan_outlives_its_index() {
    let app = fixture();
    let scan = |accept: &dyn Fn(&Value) -> bool| app.matching_documents("docs", accept);
    let found = write_during_scan(&app, scan, |app| app.delete_index("docs"));
    assert_documents_before(&found);
    assert!(app.documents("docs").is_empty());
}

/// Short and long candidate lists take different paths to the same documents.
#[test]
fn pinned_and_guarded_candidate_reads_agree() {
    let app = fixture();
    let accept = |source: &Value| source["even"] == true;
    let candidates: Vec<u32> = (0..DOCS as u32).collect();
    let pinned = app.matching_documents_with_internal_ids("docs", &candidates, &accept);
    let guarded: Vec<_> = candidates
        .chunks(READ_UNDER_GUARD_DOCS)
        .flat_map(|ids| app.matching_documents_with_internal_ids("docs", ids, &accept))
        .collect();
    assert_eq!(pinned, guarded);
    assert_eq!(pinned.len(), even_ids_before().len());
    assert!(app
        .matching_documents_with_internal_ids("missing", &candidates, &accept)
        .is_empty());
}
