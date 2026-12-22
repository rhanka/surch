//! Lot M6 tests of the per-index writer.
//!
//! - Partial updates applied off the sequencer: races with every other write,
//!   chains in one batch, conditions, and a T-stress of updates only.
//! - The background threads all indices share: few of them serve many
//!   indices, one that waits holds none, and the work queued for a deleted
//!   index harms nobody.
//! - The memory budget of unpublished writes, and idle indices.
//! - The disk reserved by small indices, and a full disk.
//! - Closing a state whatever its background work does.

use super::*;
use crate::state::background::{Background, Progress};

/// An app of its own threads, at most `limits` by class.
fn app_with_threads(limits: [usize; 3]) -> AppState {
    AppState {
        background: Background::with_limits(limits),
        ..AppState::default()
    }
}

fn put(app: &AppState, index: &str, ids: std::ops::Range<usize>) {
    let operations = ids.map(|id| DocumentWriteOperation::Index {
        index: index.to_owned(),
        id: format!("d{id}"),
        source: json!({"body": format!("{} w{id}", WORDS[id % 6]), "n": id}),
    });
    for result in app.apply_document_writes(operations.collect()) {
        assert!(
            matches!(result, DocumentWriteResult::Applied { .. }),
            "{result:?}"
        );
    }
}

fn create(app: &AppState, index: &str) -> Arc<IndexWriter> {
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping("body", FieldMapping::new(FieldType::Text, None));
    mapping.set_field_mapping("n", FieldMapping::new(FieldType::Long, None));
    app.create_index(index, Some(mapping), json!({}), BTreeMap::new());
    app.writer_of(index).unwrap()
}

/// Close the open generation and leave it to the background threads.
fn rotate(app: &AppState, index: &str) {
    let writer = app.writer_of(index).unwrap();
    writer.freeze(&mut writer.lock_seq());
    app.start_lane(index, &writer);
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(30), "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Generations published, whoever did it.
fn published(app: &AppState, index: &str) -> u64 {
    app.store.read().unwrap().indices[index].generation_ordinal
}

// --- Optimistic updates -----------------------------------------------------

/// An update is prepared, then other writes to its `_id` go first. The answers
/// and the documents are those of a serial engine, and the update is done
/// again when, and only when, its document is another one.
#[test]
fn updates_race_every_other_write() {
    let base = || vec![index_op("x", json!({"body": "alpha", "tag": "red"}))];
    let rival = || index_op("x", json!({"body": "echo", "tag": "green"}));
    let races: [(&str, Vec<DocumentWriteOperation>); 6] = [
        ("nothing", vec![]),
        ("another document", vec![new_version("y")]),
        ("an overwrite", vec![rival()]),
        (
            "an update",
            vec![update_op("x", json!({"body": "delta"}), None)],
        ),
        ("a delete", vec![delete_op("x")]),
        // The document is the same, not its identity.
        ("a new life", vec![delete_op("x"), base().remove(0)]),
    ];
    let upsert = || Some(json!({"body": "foxtrot", "tag": "grey"}));
    let updates: [(&str, DocumentWriteOperation, Option<i64>); 6] = [
        ("plain", update_op("x", json!({"tag": "blue"}), None), None),
        (
            "upsert",
            update_op("x", json!({"tag": "blue"}), upsert()),
            None,
        ),
        ("noop", update_op("x", json!({"tag": "red"}), None), None),
        (
            "missing",
            update_op("z", json!({"tag": "blue"}), None),
            None,
        ),
        (
            "conditional",
            update_op("x", json!({"tag": "blue"}), None),
            Some(0),
        ),
        (
            "stale",
            update_op("x", json!({"tag": "blue"}), upsert()),
            Some(7),
        ),
    ];
    for (race, first) in &races {
        for (kind, update, seq_no) in &updates {
            let condition = seq_no.map(|seq_no| ConditionalWrite {
                seq_no,
                primary_term: 1,
            });
            let write = (update.clone(), condition);
            let (app, serial) = (new_app(), new_app());
            for app in [&app, &serial] {
                app.apply_document_writes(base());
            }

            let mut batch = Batch::prepare(&app, vec![write.clone()]);
            assert!(batch.prepared.documents.is_some(), "{kind}");
            app.apply_document_writes(first.clone());
            let answers = batch.sequence(&app);
            let redone = batch.sequenced.as_ref().unwrap().1.redone;
            batch.insert(&app);

            serial.apply_document_writes(first.clone());
            let expected = {
                let mut batch = Batch::prepare(&serial, vec![write]);
                // Nothing is prepared: the sequencer does it all.
                batch.prepared.documents = None;
                let answers = batch.sequence(&serial);
                batch.insert(&serial);
                answers
            };
            let context = format!("{kind} update after {race}");
            assert_eq!(answers, expected, "{context}");
            let replaced = !matches!(*race, "nothing" | "another document") && *kind != "missing";
            let refused = matches!(
                answers[0],
                DocumentWriteResult::Failed {
                    error: DocumentWriteError::SequenceConflict { .. },
                    ..
                }
            );
            assert_eq!(redone, u64::from(replaced && !refused), "{context}");
            for app in [&app, &serial] {
                app.ensure_terms_ready(DOCS);
            }
            assert_eq!(observe(&app), observe(&serial), "{context}");
        }
    }
}

/// Updates that build on one another inside a batch, and on its other writes.
#[test]
fn update_chains_in_one_batch() {
    let mut rng = Rng(0xC4A1);
    for round in 0..60 {
        let (app, serial) = (new_app(), new_app());
        let seed = vec![old_version("a"), old_version("b")];
        app.apply_document_writes(seed.clone());
        serial.apply_document_writes(seed);
        if round % 2 == 0 {
            app.ensure_terms_ready(DOCS);
        }
        let writes: Vec<DocumentWriteOperation> = (0..24)
            .map(|step| {
                let id = ["a", "b", "c"][rng.below(3)];
                let upsert = (rng.below(2) == 0).then(|| random_source(&mut rng));
                match rng.below(8) {
                    0 => delete_op(id),
                    1 => index_op(id, random_source(&mut rng)),
                    // A field nobody mapped, once in a while.
                    2 if round % 5 == 0 => {
                        let field = format!("new{}", step % 2);
                        update_op(id, json!({field: "bravo"}), upsert)
                    }
                    3 | 4 => update_op(id, json!({"body": rng.pick(&WORDS)}), upsert),
                    _ => update_op(id, json!({"tag": rng.pick(&TAGS)}), upsert),
                }
            })
            .collect();
        let answers = app.apply_document_writes(writes.clone());
        let one_by_one = writes.into_iter().map(|write| {
            let mut answers = serial.apply_document_writes(vec![write]);
            answers.remove(0)
        });
        assert_eq!(answers, one_by_one.collect::<Vec<_>>(), "round {round}");
        app.ensure_terms_ready(DOCS);
        serial.ensure_terms_ready(DOCS);
        assert_eq!(observe(&app), observe(&serial), "round {round}");
    }
}

/// T-stress of partial updates on a hundred documents. Each writer changes a
/// field of its own, so an update applied to an old document would lose the
/// last change of another writer.
#[test]
fn t_stress_updates_only() {
    const WRITERS: usize = 30;
    const BATCHES: usize = 40;
    const IDS: usize = 100;
    let app = new_app();
    app.set_flush_budget_bytes_override(DOCS, Some(48 * 1024));
    app.writer_of(DOCS).unwrap().publish_in_background();
    let blank: serde_json::Map<String, Value> = (0..WRITERS)
        .map(|writer| (format!("f{writer}"), json!(0)))
        .chain([("body".to_owned(), json!("alpha"))])
        .collect();
    let ids = (0..IDS).map(|id| index_op(&format!("u{id}"), Value::Object(blank.clone())));
    app.apply_document_writes(ids.collect());

    let done = AtomicBool::new(false);
    // What each writer wrote last to each document, and how often it wrote.
    let last: Vec<BTreeMap<usize, (u64, u64)>> = std::thread::scope(|scope| {
        for _ in 0..2 {
            let (app, done) = (&app, &done);
            scope.spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    assert_eq!(hits(app, json!({"match_all": {}})).len(), IDS);
                    assert_eq!(app.count(DOCS), IDS as u64);
                }
            });
        }
        let writers: Vec<_> = (0..WRITERS)
            .map(|writer| {
                let app = &app;
                scope.spawn(move || {
                    let mut rng = Rng(0x0DD_B17 + writer as u64);
                    let mut last = BTreeMap::<usize, (u64, u64)>::new();
                    let mut stamp = 0;
                    for _ in 0..BATCHES {
                        let written: Vec<(usize, u64)> = (0..1 + rng.below(16))
                            .map(|_| {
                                stamp += 1;
                                // Now and then a chain.
                                (rng.below(IDS), stamp)
                            })
                            .collect();
                        let updates = written.iter().map(|&(id, stamp)| {
                            let field = format!("f{writer}");
                            update_op(&format!("u{id}"), json!({field: stamp}), None)
                        });
                        let results = app.apply_document_writes(updates.collect());
                        for ((id, stamp), result) in written.into_iter().zip(results) {
                            let updated = matches!(
                                result,
                                DocumentWriteResult::Applied {
                                    outcome: DocumentWriteOutcome::Updated,
                                    ..
                                }
                            );
                            assert!(updated, "{result:?}");
                            let (value, writes) = last.entry(id).or_default();
                            *value = stamp;
                            *writes += 1;
                        }
                    }
                    last
                })
            })
            .collect();
        let last = writers.into_iter().map(|writer| writer.join());
        let last = last.collect::<Vec<_>>();
        done.store(true, Ordering::Relaxed);
        last.into_iter()
            .map(|last| last.expect("a writer"))
            .collect()
    });

    let mut revisions = Vec::new();
    for id in 0..IDS {
        let found = app.get_document_with_revision(DOCS, &format!("u{id}"));
        let (source, revision) = found.expect("never deleted");
        let mut writes = 1;
        for (writer, last) in last.iter().enumerate() {
            let (value, count) = last.get(&id).copied().unwrap_or_default();
            assert_eq!(
                source[format!("f{writer}")],
                value,
                "u{id}, writer {writer}"
            );
            writes += count;
        }
        assert_eq!(revision.version, writes, "u{id}");
        revisions.push(revision.seq_no);
    }
    let total: u64 = last
        .iter()
        .flat_map(|last| last.values())
        .map(|w| w.1)
        .sum();
    let writer = app.writer_of(DOCS).unwrap();
    assert_eq!(writer.next_seq_no(), total + IDS as u64);
    app.refresh_index(DOCS).unwrap();
    assert_eq!(observe(&app).count, IDS as u64);
}

// --- Shared background threads ----------------------------------------------

/// One thread of each class serves every index: all are published, merged and
/// folded, and no thread more is started.
#[test]
fn few_threads_serve_many_indices() {
    const INDICES: usize = 24;
    let app = app_with_threads([1, 1, 1]);
    let names: Vec<String> = (0..INDICES).map(|index| format!("i{index}")).collect();
    for index in &names {
        create(&app, index);
        app.set_flush_budget_bytes_override(index, Some(4 * 1024));
        app.set_densify_budget_docs_override(index, Some(50));
        app.set_merge_fanin_override(index, 3);
        app.writer_of(index).unwrap().publish_in_background();
    }
    std::thread::scope(|scope| {
        for names in names.chunks(INDICES / 6) {
            let app = &app;
            scope.spawn(move || {
                for batch in 0..20 {
                    for index in names {
                        put(app, index, batch * 25..(batch + 1) * 25);
                    }
                    let threads = app.background.threads();
                    assert!(threads.iter().all(|&threads| threads <= 1), "{threads:?}");
                }
            });
        }
    });
    for index in &names {
        let writer = app.writer_of(index).unwrap();
        wait_until("the seals end", || !writer.is_sealing());
        assert!(app.wait_for_lanes(index, MERGES_END));
        assert!(published(&app, index) >= 3, "{index}");
        app.ensure_terms_ready(index);
        assert_eq!(app.count(index), 500);
    }
}

/// A job that submits itself again takes turns with the others.
#[test]
fn a_busy_job_leaves_a_turn_to_the_others() {
    fn again(background: &Arc<Background>, left: usize, log: Arc<Mutex<Vec<&'static str>>>) {
        let shared = Arc::clone(background);
        let job = move || {
            log.lock().unwrap().push("busy");
            if left > 0 {
                again(&shared, left - 1, log);
            }
        };
        background.submit(Class::Short, Box::new(job));
    }
    let background = Background::with_limits([1, 1, 1]);
    let log = Arc::new(Mutex::new(Vec::new()));
    let (open, opened) = mpsc::channel::<()>();
    background.submit(Class::Short, Box::new(move || opened.recv().unwrap()));
    again(&background, 50, Arc::clone(&log));
    for _ in 0..3 {
        let log = Arc::clone(&log);
        let job = move || log.lock().unwrap().push("other");
        background.submit(Class::Short, Box::new(job));
    }
    // A panic costs nobody else a turn.
    background.submit(Class::Short, Box::new(|| panic!("on purpose")));
    open.send(()).unwrap();
    wait_until("every job ran", || log.lock().unwrap().len() == 54);
    let log = log.lock().unwrap();
    assert_eq!(log[..5], ["busy", "other", "other", "other", "busy"]);
    assert_eq!(background.threads(), [1, 0, 0]);
}

/// The seal of an index waits for a batch that is not inserted. The only
/// thread there is publishes the other indices meanwhile.
#[test]
fn a_seal_that_waits_for_a_batch_holds_no_thread() {
    let sealers = Arc::new(Mutex::new(Vec::new()));
    let hook = {
        let sealers = Arc::clone(&sealers);
        move |point| {
            if point == PausePoint::Seal {
                let name = std::thread::current().name().map(str::to_owned);
                sealers.lock().unwrap().push(name.unwrap_or_default());
            }
        }
    };
    let app = AppState {
        on_pause_point: Some(Arc::new(hook)),
        ..app_with_threads([1, 1, 1])
    };
    create_docs(&app);
    create(&app, "other");
    let mut batch = Batch::of(&app, vec![old_version("late")]);
    batch.sequence(&app);
    rotate(&app, DOCS);
    for round in 0..3 {
        put(&app, "other", 0..10);
        rotate(&app, "other");
        wait_until("the other index is published", || {
            published(&app, "other") > round
        });
    }
    assert_eq!(published(&app, DOCS), 0);
    batch.insert(&app);
    // Nobody asks: the last insert submitted the seal again, and did not run it.
    wait_until("the late batch is published", || published(&app, DOCS) == 1);
    assert_eq!(*sealers.lock().unwrap(), ["surch-short"; 4]);
    assert_eq!(
        hits(&published_view(&app), json!({"match_all": {}})).len(),
        1
    );
}

/// Work that comes up while a piece of the same lane panics is not forgotten.
#[test]
fn a_panic_forgets_no_work() {
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    static CLAIMED: AtomicBool = AtomicBool::new(false);
    fn step(
        _: &AppState,
        _: &str,
        writer: &Arc<IndexWriter>,
        _: Class,
    ) -> Result<Progress, RefreshError> {
        if RUNS.fetch_add(1, Ordering::Relaxed) == 0 {
            // Checked below: the pool catches what fails here.
            CLAIMED.store(writer.tier_merges.claim_work(), Ordering::Relaxed);
            panic!("on purpose");
        }
        Ok(Progress::Done)
    }
    let app = app_with_threads([1, 1, 1]);
    create_docs(&app);
    let writer = app.writer_of(DOCS).unwrap();
    app.start_work(
        Class::Short,
        DOCS,
        &writer,
        |writer| &writer.tier_merges,
        step,
    );
    wait_until("the lane looks again", || RUNS.load(Ordering::Relaxed) == 2);
    assert!(
        !CLAIMED.load(Ordering::Relaxed),
        "a second job of the lane was started"
    );
}

/// The same when a reader seals the oldest generation: the next ones are
/// published in the background once it is done.
#[test]
fn a_seal_in_other_hands_holds_no_thread() {
    let (app, pause) = pause_app(app_with_threads([1, 1, 1]), PausePoint::Seal);
    app.apply_document_writes(vec![old_version("first")]);
    let writer = app.writer_of(DOCS).unwrap();
    let through = writer.freeze(&mut writer.lock_seq());
    let reader = std::thread::spawn({
        let (app, writer) = (app.clone(), Arc::clone(&writer));
        move || app.drain_through(DOCS, &writer, through).unwrap()
    });
    pause.reached.recv().unwrap();
    app.apply_document_writes(vec![old_version("second")]);
    rotate(&app, DOCS);
    create(&app, "other");
    put(&app, "other", 0..10);
    rotate(&app, "other");
    wait_until("the other index is published", || {
        published(&app, "other") == 1
    });
    assert_eq!(published(&app, DOCS), 0);
    pause.resume.send(()).unwrap();
    reader.join().unwrap();
    wait_until("both generations are published", || {
        published(&app, DOCS) == 2
    });
}

/// The index is deleted, and created again, while its seal, its merges and its
/// folds are queued behind the work of others: none of it reaches the new one,
/// and the old writer goes away.
#[test]
fn delete_and_recreate_with_queued_jobs() {
    let app = app_with_threads([1, 1, 1]);
    create_docs(&app);
    app.set_densify_budget_docs_override(DOCS, Some(1));
    app.set_merge_fanin_override(DOCS, 2);
    let hold = |class| {
        let (open, opened) = mpsc::channel::<()>();
        app.background
            .submit(class, Box::new(move || while opened.recv().is_ok() {}));
        open
    };
    let held = [Class::Short, Class::Long, Class::Disk].map(hold);
    // Published by hand, which leaves the folds and the merges to the threads.
    for id in ["a", "b", "c", "d"] {
        app.apply_document_writes(vec![old_version(id)]);
        publish_only(&app);
    }
    app.apply_document_writes(vec![old_version("e")]);
    rotate(&app, DOCS);
    let old = app.writer_of(DOCS).unwrap();
    assert!(!old.folds.is_idle() && old.is_sealing());

    app.try_delete_index(DOCS).unwrap();
    create_docs(&app);
    app.apply_document_writes(vec![new_version("a"), new_version("f")]);
    drop(held);
    let old = {
        let weak = Arc::downgrade(&old);
        drop(old);
        weak
    };
    wait_until("the old writer goes away", || old.strong_count() == 0);
    rotate(&app, DOCS);
    wait_until("the new index is published", || published(&app, DOCS) == 1);
    assert!(app.wait_for_lanes(DOCS, MERGES_END));
    let expected = BTreeSet::from(["a".to_owned(), "f".to_owned()]);
    assert_eq!(hits(&app, json!({"term": {"body": "bravo"}})), expected);
    assert_eq!(observe(&app).count, 2);
}

// --- Memory -----------------------------------------------------------------

/// Past the budget the largest generations are closed first, and the small
/// ones are left open.
#[test]
fn the_largest_generations_make_room() {
    let mut app = AppState::default();
    for index in ["small0", "small1", "small2", "large"] {
        create(&app, index);
        put(&app, index, 0..5);
    }
    let held = app.held_bytes();
    assert!(held > 0);
    app.indexing_budget = 8 * held;
    let mut written = 5;
    while published(&app, "large") == 0 {
        put(&app, "large", written..written + 50);
        written += 50;
        assert!(written < 100_000, "the budget closed nothing");
        // A seal may still be on its way.
        if app.writer_of("large").unwrap().is_sealing() {
            wait_until("a publish", || published(&app, "large") > 0);
        }
    }
    for index in ["small0", "small1", "small2"] {
        assert_eq!(published(&app, index), 0, "{index}");
        assert_eq!(app.count(index), 5);
    }
    app.ensure_terms_ready("large");
    assert_eq!(app.count("large"), written as u64);
}

/// Many writers on many indices with a tiny budget: the memory stays bounded,
/// every write is accepted and found, and what is held ends at zero.
#[test]
fn a_tiny_budget_delays_writes_and_refuses_none() {
    let mut app = app_with_threads([2, 1, 1]);
    app.indexing_budget = 64 * 1024;
    let names: Vec<String> = (0..12).map(|index| format!("i{index}")).collect();
    for index in &names {
        create(&app, index);
    }
    std::thread::scope(|scope| {
        for writer in 0..12 {
            let (app, names) = (&app, &names);
            scope.spawn(move || {
                for batch in 0..15 {
                    let index = &names[(writer + batch) % names.len()];
                    let first = (writer * 15 + batch) * 40;
                    put(app, index, first..first + 40);
                }
            });
        }
    });
    for index in &names {
        app.ensure_terms_ready(index);
        assert_eq!(app.count(index), 600, "{index}");
    }
    let generations: u64 = names.iter().map(|index| published(&app, index)).sum();
    assert!(
        generations > names.len() as u64,
        "the budget closed nothing"
    );
    assert_eq!(app.held_bytes(), 0);
}

/// An idle index publishes what it holds, then keeps neither the state of its
/// sequencer nor a reserve on the disk, and writes go on where they were.
#[test]
fn an_idle_index_holds_nothing() {
    let app = new_app();
    let writer = app.writer_of(DOCS).unwrap();
    app.apply_document_writes(OLD_IDS.map(old_version).to_vec());
    assert!(writer.is_active() && writer.held.get() > 0);
    // Not idle yet.
    assert!(app.release_idle_indices(Duration::from_secs(60)));
    assert!(writer.is_active() && published(&app, DOCS) == 0);
    wait_until("the index is let go", || {
        !app.release_idle_indices(Duration::ZERO)
    });
    assert_eq!(published(&app, DOCS), 1);
    assert!(!writer.is_active());
    assert_eq!(writer.held.get(), 0);
    let source = |writer: &IndexWriter| {
        let source = writer.source();
        (source.segment.disk_bytes(), source.segment.bytes_written())
    };
    // At most the last block of the file, and the room of a `_source` block
    // that is not full.
    let (disk, written) = source(&writer);
    assert!(disk <= written + (8 << 10), "{disk} for {written}");

    // The next writes find the documents and their revisions.
    change_old_versions(&app);
    assert_changed_realtime(&app);
    assert_changed_after_every_fold(&app);
    assert_eq!(writer.next_seq_no(), 8);
}

/// Only a request shows the writes of an index with `refresh_interval: -1`,
/// however long it is idle.
#[test]
fn an_idle_index_keeps_the_writes_nobody_may_see() {
    let app = new_app();
    set_refresh_interval(&app, json!("-1"));
    app.apply_document_writes(vec![old_version("hidden")]);
    for _ in 0..3 {
        assert!(app.release_idle_indices(Duration::ZERO));
    }
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(app.count(DOCS), 0);
    app.refresh_index(DOCS).unwrap();
    wait_until("the index is let go", || {
        !app.release_idle_indices(Duration::ZERO)
    });
    assert_eq!(app.count(DOCS), 1);
}

/// Writers that come back while the index is being let go lose nothing.
#[test]
fn letting_go_races_writes() {
    let app = new_app();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                app.release_idle_indices(Duration::ZERO);
            }
        });
        let writers: Vec<_> = (0..4)
            .map(|writer| {
                let app = &app;
                scope.spawn(move || {
                    for step in 0..150 {
                        let id = format!("w{writer}");
                        let update = json!({"body": format!("s{step}")});
                        let operation = update_op(&id, update.clone(), Some(update.clone()));
                        app.apply_document_writes(vec![operation]);
                        assert_eq!(app.get_document(DOCS, &id), Some(update));
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        done.store(true, Ordering::Relaxed);
    });
    for writer in 0..4 {
        let found = app.get_document_with_revision(DOCS, &format!("w{writer}"));
        assert_eq!(found.unwrap().1.version, 150);
    }
    assert_eq!(app.writer_of(DOCS).unwrap().next_seq_no(), 600);
}

// --- Disk -------------------------------------------------------------------

/// An index reserves disk as it grows: nothing when it is created, little for
/// a few documents, and no more than it holds once it is idle.
#[test]
fn small_indices_reserve_little_disk() {
    const INDICES: usize = 200;
    let app = AppState::default();
    let names: Vec<String> = (0..INDICES).map(|index| format!("i{index}")).collect();
    let writers: Vec<_> = names.iter().map(|index| create(&app, index)).collect();
    let disk = || -> u64 {
        let disks = writers.iter().map(|w| w.source().segment.disk_bytes());
        disks.sum()
    };
    assert_eq!(disk(), 0, "an empty index reserves nothing");
    for index in &names {
        put(&app, index, 0..3);
    }
    let reserved = disk();
    assert!(reserved <= (INDICES as u64) * (128 << 10), "{reserved}");
    wait_until("the indices are let go", || {
        !app.release_idle_indices(Duration::ZERO)
    });
    let kept = disk();
    assert!(kept <= (INDICES as u64) * (8 << 10), "{kept}");
    for index in &names {
        assert_eq!(app.count(index), 3);
        assert_eq!(app.get_document(index, "d1").unwrap()["n"], 1);
    }
}

/// The disk fills up. Writes that find no room are refused and change nothing,
/// those acknowledged stay, a commit that fails leaves the last one, and
/// everything goes on once there is room.
#[test]
fn a_full_disk_refuses_writes_and_loses_none() {
    let root = DataRoot::new();
    let app = root.open();
    create_docs(&app);
    // Hardly compressible.
    let mut rng = Rng(0xD15C);
    let mut source = |tag: &str| {
        let noise: Vec<String> = (0..64).map(|_| format!("{:x}", rng.next())).collect();
        json!({"body": noise.join(" "), "tag": tag})
    };
    let mut kept: BTreeMap<String, Value> = BTreeMap::new();
    for id in 0..20 {
        let (id, document) = (format!("k{id}"), source("red"));
        app.apply_document_writes(vec![index_op(&id, document.clone())]);
        kept.insert(id, document);
    }
    app.refresh_index(DOCS).unwrap();
    let writer = app.writer_of(DOCS).unwrap();
    let limit = Arc::clone(&writer.source().segment.disk_limit);
    let full = writer.source().segment.bytes_written() + (256 << 10);
    limit.store(full, Ordering::Relaxed);

    let mut refused = 0;
    let mut next_seq_no = writer.next_seq_no();
    for step in 0..4_000 {
        // Overwrites too: a refused one leaves the old document.
        let id = format!("k{}", step % 1_000);
        let document = source("blue");
        let result = app
            .apply_document_writes(vec![index_op(&id, document.clone())])
            .remove(0);
        match result {
            DocumentWriteResult::Applied { .. } => {
                kept.insert(id, document);
                next_seq_no += 1;
            }
            DocumentWriteResult::Failed {
                error: DocumentWriteError::Storage { .. },
                ..
            } => refused += 1,
            failed => panic!("{failed:?}"),
        }
        assert_eq!(writer.next_seq_no(), next_seq_no);
        if refused == 20 {
            break;
        }
    }
    assert_eq!(refused, 20, "the disk never filled up");
    let check = |app: &AppState| {
        for (id, document) in &kept {
            assert_eq!(app.get_document(DOCS, id).as_ref(), Some(document), "{id}");
        }
        assert_eq!(app.count(DOCS), kept.len() as u64);
    };
    check(&app);
    // With or without room for it: what it says is what a restart finds.
    let committed = app.refresh_index(DOCS).is_ok();
    check(&app);
    let crashed = crash_image(&root).open();
    let count = if committed { kept.len() } else { 20 };
    assert_eq!(crashed.count(DOCS), count as u64);
    drop(crashed);

    limit.store(u64::MAX, Ordering::Relaxed);
    let document = source("green");
    app.apply_document_writes(vec![index_op("late", document.clone())]);
    kept.insert("late".into(), document);
    app.refresh_index(DOCS).unwrap();
    let check = |app: &AppState| {
        for (id, document) in &kept {
            assert_eq!(app.get_document(DOCS, id).as_ref(), Some(document), "{id}");
        }
        assert_eq!(app.count(DOCS), kept.len() as u64);
    };
    check(&app);
    drop((app, writer));
    check(&root.open());
}

// --- Closing ----------------------------------------------------------------

/// A state is dropped while its seals, folds, merges and syncs are due, and its
/// directory is opened again at once: nothing holds it any more, and what was
/// committed is there.
#[test]
fn a_closed_state_gives_its_directory_back() {
    let root = DataRoot::new();
    let mut committed = 0;
    for round in 0..40 {
        let app = AppState {
            background: Background::with_limits([1 + round % 2, 1, 1]),
            ..root.open()
        };
        if round == 0 {
            create_docs(&app);
        }
        assert_eq!(app.count(DOCS), committed, "round {round}");
        app.set_postings_disk_enabled(DOCS, true);
        app.set_densify_budget_docs_override(DOCS, Some(1));
        app.set_merge_fanin_override(DOCS, 2);
        let writer = app.writer_of(DOCS).unwrap();
        for batch in 0..4 {
            let first = round * 80 + batch * 20;
            app.apply_document_writes(numbered(first..first + 20));
            rotate(&app, DOCS);
            if batch == round % 4 {
                app.refresh_index(DOCS).unwrap();
                committed += 20 * (batch as u64 + 1);
            }
        }
        // Not committed: closing loses them, as it always did.
        for batch in 0..4 {
            let first = 1_000_000 + batch * 20;
            app.apply_document_writes(numbered(first..first + 20));
            rotate(&app, DOCS);
        }
        std::thread::sleep(Duration::from_micros(round as u64 % 8 * 500));
        let (store, old) = (Arc::downgrade(&app.store), Arc::downgrade(&writer));
        drop(writer);
        drop(app);
        assert_eq!((store.strong_count(), old.strong_count()), (0, 0));
    }
    // The last batches of each round went the same way, but for those a commit
    // took: the ids of a round are its own.
    assert_eq!(root.open().count(DOCS), committed);
}

/// The last handle waits for the piece of work in progress, and the work queued
/// behind it never starts.
#[test]
fn closing_waits_for_the_work_in_progress() {
    let root = DataRoot::new();
    let (app, pause) = pause_app(
        AppState {
            background: Background::with_limits([1, 1, 1]),
            ..root.open()
        },
        PausePoint::Seal,
    );
    app.apply_document_writes(vec![old_version("first")]);
    rotate(&app, DOCS);
    pause.reached.recv().unwrap();
    create(&app, "other");
    put(&app, "other", 0..10);
    rotate(&app, "other");
    let (other, background) = (app.clone(), Arc::clone(&app.background));
    let closing = std::thread::spawn(move || drop(app));
    // Not the last one.
    closing.join().unwrap();
    let writer = Arc::downgrade(&other.writer_of("other").unwrap());
    let closing = std::thread::spawn(move || drop(other));
    std::thread::sleep(Duration::from_millis(100));
    assert!(!closing.is_finished(), "it did not wait");
    pause.resume.send(()).unwrap();
    closing.join().unwrap();
    assert_eq!(writer.strong_count(), 0);
    assert_eq!(root.open().index_names().len(), 2);
    // The thread goes on for the other states.
    let (done, finished) = mpsc::channel();
    background.submit(Class::Short, Box::new(move || done.send(()).unwrap()));
    finished.recv_timeout(Duration::from_secs(30)).unwrap();
}
