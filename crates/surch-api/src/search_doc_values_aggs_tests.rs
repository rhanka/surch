//! F17 lot O3-a: the values a composite aggregation ranks, above 2 048
//! matched documents.
//!
//! Every page is compared byte for byte (`took` at 0) with the general path,
//! on one and on several segments, from the first page to the empty one. The
//! work of each page is counted (O3-b.0): candidate documents, whole columns
//! read and codes scanned, values examined and ranked by `source_keys`,
//! documents examined by the bounded-page loop, layouts of the per-document
//! ordinals, and the duration of each phase.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};
use surch_index::document_index::take_subfield_whole_column_reads_for_test;
use surch_index::mapping::IndexMapping;

use super::super::l1c_tests::{serialized, INDEX};
use super::super::{parse_search_request, run_search};
use super::{
    set_doc_values_aggs_override_for_test, take_candidate_docs_for_test,
    take_composite_doc_loop_docs_for_test, take_doc_ordinal_layouts_for_test,
    take_doc_values_aggs_served_for_test, take_phase_ns_for_test, take_ranked_values_for_test,
    take_source_keys_values_for_test, DOC_VALUES_MIN_MATCHED,
};
use crate::es_json::parse_es_date_days;
use crate::state::{
    take_subfield_codes_scanned_for_test, AppState, DocumentWriteOperation, DocumentWriteResult,
};
use crate::test_scratch::Scratch;

const DECES_DEFINITION: &str =
    include_str!("../../../tests/matchid_compat/deces/mapping_real.json");

const TOTAL: usize = 2_400;
const PAGE_SIZE: usize = 10;

/// A composite source: its name, then its field.
#[derive(Clone, Copy)]
enum Source {
    Terms(&'static str, &'static str),
    /// By month, with the format of the keys.
    Month(&'static str, &'static str, Option<&'static str>),
}

const NOM: Source = Source::Terms("nom", "NOM.raw");
const PRENOM: Source = Source::Terms("prenom", "PRENOM.raw");
const COMMUNE: Source = Source::Terms("commune", "COMMUNE_DECES.raw");
const NAMES: &[Source] = &[NOM, PRENOM];

impl Source {
    fn field(self) -> &'static str {
        match self {
            Source::Terms(_, field) | Source::Month(_, field, _) => field,
        }
    }

    fn body(self) -> Value {
        match self {
            Source::Terms(name, field) => json!({name: {"terms": {"field": field}}}),
            Source::Month(name, field, format) => {
                let mut month = json!({"field": field, "calendar_interval": "month"});
                if let Some(format) = format {
                    month["format"] = json!(format);
                }
                json!({name: {"date_histogram": month}})
            }
        }
    }

    /// The distinct values of `docs` that have a key for this source.
    fn values<'d>(self, docs: impl Iterator<Item = &'d Value>) -> BTreeSet<String> {
        let field = self.field().trim_end_matches(".raw");
        let texts = docs.filter_map(|doc| match &doc[field] {
            Value::String(text) => Some(text.to_lowercase()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        });
        let has_key = |text: &String| match self {
            Source::Terms(..) => true,
            Source::Month(..) => parse_es_date_days(text, "yyyyMMdd").is_some(),
        };
        texts.filter(has_key).collect()
    }

    /// The distinct values of `docs` for this source, unfiltered: the walk
    /// interns every distinct value of a touched segment, parsable or not,
    /// and `source_keys` examines each of them.
    fn all_values<'d>(self, docs: impl Iterator<Item = &'d Value>) -> BTreeSet<String> {
        let field = self.field().trim_end_matches(".raw");
        docs.filter_map(|doc| match &doc[field] {
            Value::String(text) => Some(text.to_lowercase()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
        .collect()
    }
}

/// Seven documents out of eight are matched. They share five last names and
/// three first names. The others have names of their own, which sort before,
/// between and after those.
fn corpus(change: impl Fn(usize, bool, &mut Value)) -> Vec<Value> {
    const NOMS: [&str; 5] = ["DUPONT", "Martin", "BERNARD", "Petit", "ROBERT"];
    const PRENOMS: [&str; 3] = ["Jean", "MARIE", "Pierre"];
    const OTHER_NOMS: [&str; 3] = ["ABEL", "Henry", "ZOLA"];
    const OTHER_PRENOMS: [&str; 3] = ["ALAIN", "Kevin", "ZOE"];
    let person = |n: usize| {
        let matched = n % 8 != 7;
        let (nom, prenom) = if matched {
            (NOMS[n % 5], PRENOMS[n % 3])
        } else {
            (OTHER_NOMS[n / 8 % 3], OTHER_PRENOMS[n / 8 % 3])
        };
        let mut source = json!({
            "UID": format!("p{n:05}"),
            "SEXE": if matched { "F" } else { "M" },
            "NOM": nom,
            "PRENOM": prenom,
        });
        change(n, matched, &mut source);
        source
    };
    (0..TOTAL).map(person).collect()
}

fn is_matched(doc: &Value) -> bool {
    doc["SEXE"] == "F"
}

#[derive(Debug, Default)]
struct Work {
    ranked: u64,
    whole_column_reads: u64,
    /// `(dense, compact)`.
    layouts: (u64, u64),
    /// O3-b.0: codes scanned by the large matched-set column walk.
    codes_scanned: u64,
    /// O3-b.0: live candidate documents before `min_score` filtering.
    candidate_docs: u64,
    /// O3-b.0: values examined by `source_keys`, ranked or not.
    source_keys_values: u64,
    /// O3-b.0: documents examined by the bounded-page loop.
    composite_doc_loop_docs: u64,
    /// O3-b.0 phase durations in nanoseconds (excluded from equality:
    /// counters must match exactly, clock readings cannot).
    candidates_ns: u128,
    walk_ns: u128,
    source_keys_ns: u128,
    doc_loop_ns: u128,
}

impl PartialEq for Work {
    fn eq(&self, other: &Self) -> bool {
        self.ranked == other.ranked
            && self.whole_column_reads == other.whole_column_reads
            && self.layouts == other.layouts
            && self.codes_scanned == other.codes_scanned
            && self.candidate_docs == other.candidate_docs
            && self.source_keys_values == other.source_keys_values
            && self.composite_doc_loop_docs == other.composite_doc_loop_docs
    }
}

fn take_work() -> Work {
    let (candidates_ns, walk_ns, source_keys_ns, doc_loop_ns) = take_phase_ns_for_test();
    Work {
        ranked: take_ranked_values_for_test(),
        whole_column_reads: take_subfield_whole_column_reads_for_test(),
        layouts: take_doc_ordinal_layouts_for_test(),
        codes_scanned: take_subfield_codes_scanned_for_test(),
        candidate_docs: take_candidate_docs_for_test(),
        source_keys_values: take_source_keys_values_for_test(),
        composite_doc_loop_docs: take_composite_doc_loop_docs_for_test(),
        candidates_ns,
        walk_ns,
        source_keys_ns,
        doc_loop_ns,
    }
}

/// Phase durations are clock readings: `Work` equality compares the
/// counters exactly and leaves them out; `check_work` asserts them
/// separately.
#[test]
fn work_equality_excludes_phase_durations() {
    let mut timed = Work {
        candidates_ns: 1,
        walk_ns: 2,
        source_keys_ns: 3,
        doc_loop_ns: 4,
        ..Default::default()
    };
    assert_eq!(timed, Work::default());
    timed.ranked = 1;
    assert_ne!(timed, Work::default());
}

/// An index written on disk, closed and reopened.
struct Fixture {
    state: AppState,
    _dir: Scratch,
    docs: Vec<Value>,
    /// Matched documents deleted since.
    deleted: BTreeSet<String>,
    segments: usize,
}

impl Fixture {
    /// Every segment holds matched documents.
    fn new(docs: &[Value], segments: usize) -> Self {
        let dir = Scratch::new("ranked-values");
        let state = AppState::open_with_data_dir(&dir).expect("data dir");
        let definition: Value = serde_json::from_str(DECES_DEFINITION).expect("json");
        let properties = &definition["mappings"]["properties"];
        let mapping = IndexMapping::from_properties_value(properties).expect("mapping");
        state.create_index(INDEX, Some(mapping), json!({}), Default::default());
        state.set_postings_disk_enabled(INDEX, true);
        state.set_merge_fanin_override(INDEX, 0);
        let budget = (segments > 1).then_some(1);
        state.set_flush_budget_bytes_override(INDEX, budget);
        for batch in docs.chunks(docs.len().div_ceil(segments)) {
            assert!(batch.iter().any(is_matched));
            let writes = batch.iter().map(|doc| DocumentWriteOperation::Index {
                index: INDEX.to_owned(),
                id: doc["UID"].as_str().expect("id").to_owned(),
                source: doc.clone(),
            });
            apply(&state, writes.collect());
        }
        state.refresh_index(INDEX).expect("index refreshes");
        drop(state);
        let state = AppState::open_with_data_dir(&dir).expect("data dir");
        state.set_merge_fanin_override(INDEX, 0);
        Self {
            state,
            _dir: dir,
            docs: docs.to_vec(),
            deleted: BTreeSet::new(),
            segments,
        }
    }

    fn delete(&mut self, ids: &[&str]) {
        let writes = ids.iter().map(|id| DocumentWriteOperation::Delete {
            index: INDEX.to_owned(),
            id: (*id).to_owned(),
        });
        apply(&self.state, writes.collect());
        self.state.refresh_index(INDEX).expect("index refreshes");
        self.deleted.extend(ids.iter().map(|id| (*id).to_owned()));
    }

    fn matched(&self) -> impl Iterator<Item = &Value> {
        self.docs.iter().filter(move |doc| {
            let id = doc["UID"].as_str().expect("id");
            is_matched(doc) && !self.deleted.contains(id)
        })
    }

    /// The buckets of [`NAMES`] in order, computed from the documents.
    fn pairs(&self, kept: impl Fn(&str, &str) -> bool) -> Vec<Value> {
        let mut pairs: BTreeMap<(String, String), u64> = BTreeMap::new();
        for doc in self.matched() {
            if let (Some(nom), Some(prenom)) = (doc["NOM"].as_str(), doc["PRENOM"].as_str()) {
                let pair = (nom.to_lowercase(), prenom.to_lowercase());
                *pairs.entry(pair).or_default() += 1;
            }
        }
        pairs
            .iter()
            .filter(|((nom, prenom), _)| kept(nom, prenom))
            .map(|((nom, prenom), count)| {
                json!({"key": {"nom": nom, "prenom": prenom}, "doc_count": count})
            })
            .collect()
    }

    /// The answer of the doc-values path, equal to the one of the general
    /// path, and the work it took.
    fn answer(&self, body: &Value) -> (String, Work) {
        let request = parse_search_request(&body.to_string()).expect("valid request");
        let indices = [INDEX.to_owned()];
        set_doc_values_aggs_override_for_test(Some(false));
        let general = serialized(run_search(&self.state, &indices, &request));
        set_doc_values_aggs_override_for_test(None);
        take_doc_values_aggs_served_for_test();
        take_work();
        let answer = serialized(run_search(&self.state, &indices, &request));
        let work = take_work();
        assert_eq!(take_doc_values_aggs_served_for_test(), 1, "{body}");
        assert_eq!(answer, general, "{body}");
        (answer, work)
    }

    /// The work of one page of a composite over `sources`.
    fn check_work(&self, work: &Work, sources: &[Source]) {
        assert!(self.matched().count() as u64 > DOC_VALUES_MIN_MATCHED);
        let matched_docs = self.matched().count() as u64;
        let (mut distinct, mut matched, mut columns, mut distinct_raw) = (0, 0, 0, 0);
        for source in sources {
            distinct += source.values(self.docs.iter()).len();
            distinct_raw += source.all_values(self.docs.iter()).len();
            matched += source.values(self.matched()).len();
            columns += usize::from(source.field().contains('.'));
        }
        assert!(matched < distinct, "{matched} of {distinct}");
        let ranked = matched;
        // Codes scanned on every sub-field column: `SubfieldColumn::set`
        // grows `codes` only to the highest local doc id carrying a
        // value, so a segment contributes one code per doc up to its
        // last doc with one — trailing docs without the field (absent
        // or null) add no code. Segments are the chunks `Fixture::new`
        // wrote; deleted docs keep their codes.
        let segment_len = self.docs.len().div_ceil(self.segments);
        let mut codes_scanned = 0_u64;
        for source in sources {
            if !source.field().contains('.') {
                continue;
            }
            let field = source.field().trim_end_matches(".raw");
            for segment in self.docs.chunks(segment_len) {
                let carrying = segment
                    .iter()
                    .rposition(|doc| matches!(&doc[field], Value::String(_) | Value::Number(_)));
                codes_scanned += carrying.map_or(0, |last| last + 1) as u64;
            }
        }
        let expected = Work {
            ranked: ranked as u64,
            whole_column_reads: (columns * self.segments) as u64,
            layouts: (sources.len() as u64, 0),
            codes_scanned,
            candidate_docs: matched_docs,
            // Every distinct value of a touched segment is examined,
            // including those no matched document carries.
            source_keys_values: distinct_raw as u64,
            composite_doc_loop_docs: matched_docs,
            candidates_ns: 0,
            walk_ns: 0,
            source_keys_ns: 0,
            doc_loop_ns: 0,
        };
        assert_eq!(*work, expected);
        assert!(
            work.candidates_ns > 0
                && work.walk_ns > 0
                && work.source_keys_ns > 0
                && work.doc_loop_ns > 0,
            "{work:?}"
        );
    }

    /// The buckets of every page after `after`, up to the empty one. `aggs`
    /// places the composite among the aggregations, under `composite`.
    fn walk_in(
        &self,
        sources: &[Source],
        mut after: Option<Value>,
        aggs: impl Fn(Value) -> Value,
    ) -> Vec<Value> {
        let mut found = Vec::new();
        loop {
            let composite = composite(sources, PAGE_SIZE, after.as_ref());
            let body = json!({
                "query": {"match": {"SEXE": "F"}},
                "track_total_hits": true,
                "size": 0,
                "aggs": aggs(composite),
            });
            let (answer, work) = self.answer(&body);
            self.check_work(&work, sources);
            let answer: Value = serde_json::from_str(&answer).expect("json");
            let total = self.matched().count();
            assert_eq!(answer["hits"]["total"]["value"], json!(total));
            let page = &answer["aggregations"]["composite"];
            let buckets = page["buckets"].as_array().expect("buckets");
            found.extend(buckets.iter().cloned());
            after = page.get("after_key").cloned();
            assert_eq!(after.is_none(), buckets.is_empty(), "{answer}");
            if after.is_none() {
                return found;
            }
            assert!(found.len() <= self.docs.len(), "paging never ended");
        }
    }

    fn walk(&self, sources: &[Source], after: Option<Value>) -> Vec<Value> {
        self.walk_in(sources, after, |composite| json!({"composite": composite}))
    }
}

fn apply(state: &AppState, writes: Vec<DocumentWriteOperation>) {
    for result in state.apply_document_writes(writes) {
        assert!(matches!(result, DocumentWriteResult::Applied { .. }));
    }
}

fn composite(sources: &[Source], size: usize, after: Option<&Value>) -> Value {
    let sources: Vec<Value> = sources.iter().map(|source| source.body()).collect();
    let mut composite = json!({"size": size, "sources": sources});
    if let Some(after) = after {
        composite["after"] = after.clone();
    }
    json!({"composite": composite})
}

/// The same documents in one segment, then in three.
fn fixtures(docs: &[Value]) -> [Fixture; 2] {
    [1, 3].map(|segments| Fixture::new(docs, segments))
}

fn doc_count(buckets: &[Value]) -> u64 {
    let counts = buckets.iter().map(|bucket| bucket["doc_count"].as_u64());
    counts.map(|count| count.expect("count")).sum()
}

#[test]
fn cursor_on_a_name_without_matched_document() {
    for fixture in fixtures(&corpus(|_, _, _| {})) {
        let all = fixture.walk(NAMES, None);
        assert_eq!(all, fixture.pairs(|_, _| true));
        assert_eq!(all.len(), 15);
        for (cursor, left) in [
            // Last names before the first matched one, between two of them,
            // after the last one.
            (("abel", "jean"), 15),
            (("henry", "jean"), 9),
            (("zola", "jean"), 0),
            // First names, under a last name of matched documents.
            (("dupont", "alain"), 12),
            (("dupont", "kevin"), 11),
            (("dupont", "zoe"), 9),
        ] {
            let after = json!({"nom": cursor.0, "prenom": cursor.1});
            let found = fixture.walk(NAMES, Some(after));
            let expected = fixture.pairs(|nom, prenom| (nom, prenom) > cursor);
            assert_eq!(found, expected, "{cursor:?}");
            assert_eq!(found.len(), left, "{cursor:?}");
        }
    }
}

/// A source name absent from the cursor counts as null, which sorts after
/// every string. Numbers and booleans sort before them.
#[test]
fn cursor_without_a_source_name_or_of_another_type() {
    for fixture in fixtures(&corpus(|_, _, _| {})) {
        for (after, left) in [
            (json!({"nom": "dupont"}), 9),
            (json!({"nom": "henry"}), 9),
            (json!({"prenom": "jean"}), 0),
            (json!({}), 0),
            (json!({"nom": 5, "prenom": "jean"}), 15),
            (json!({"nom": true, "prenom": "jean"}), 15),
            (json!({"nom": "dupont", "prenom": 5}), 12),
        ] {
            let found = fixture.walk(NAMES, Some(after.clone()));
            let mut expected = fixture.pairs(|_, _| true);
            let expected = expected.split_off(15 - left);
            assert_eq!(found, expected, "{after}");
        }
    }
}

#[test]
fn deleted_documents_and_the_only_carrier_of_a_name() {
    let docs = corpus(|n, _, source| {
        if n == 1_000 {
            source["NOM"] = json!("Unique");
        }
    });
    for mut fixture in fixtures(&docs) {
        let before = fixture.walk(NAMES, None);
        assert_eq!(before.len(), 16);
        fixture.delete(&["p00000", "p01000", "p02001"]);
        let state = &fixture.state;
        let dead =
            state.with_search_reader(INDEX, |reader| reader.expect("index").has_unpurged_dead());
        assert!(dead, "deleted documents are still in the index");
        let found = fixture.walk(NAMES, None);
        assert_eq!(found, fixture.pairs(|_, _| true));
        assert_eq!(found.len(), 15);
        assert_eq!(doc_count(&found) + 3, doc_count(&before));
        // A cursor on the name that has no document left.
        let after = json!({"nom": "unique", "prenom": "jean"});
        assert!(fixture.walk(NAMES, Some(after)).is_empty());
    }
}

#[test]
fn documents_without_a_last_name_or_a_first_name() {
    let docs = corpus(|n, _, source| {
        let source = source.as_object_mut().expect("object");
        if n % 7 == 3 {
            source.remove("NOM");
        }
        if n % 11 == 5 {
            source.remove("PRENOM");
        }
        if n % 13 == 6 {
            source.insert("NOM".to_owned(), Value::Null);
        }
    });
    for fixture in fixtures(&docs) {
        let found = fixture.walk(NAMES, None);
        assert_eq!(found, fixture.pairs(|_, _| true));
        assert!(doc_count(&found) < fixture.matched().count() as u64);
        for source in NAMES {
            fixture.walk(&[*source], None);
        }
    }
}

/// Top-level fields: every term is a value, read without any column.
#[test]
fn top_level_fields_read_through_their_terms() {
    const SOURCES: &[Source] = &[
        Source::Terms("departement", "DEPARTEMENT_DECES"),
        Source::Terms("age", "AGE_DECES"),
    ];
    let docs = corpus(|n, matched, source| {
        let (departement, age) = if matched {
            (["75", "2A", "69"][n % 3], 60 + n % 4)
        } else {
            (["13", "2B", "99"][n / 8 % 3], [20, 45, 100][n / 8 % 3])
        };
        source["DEPARTEMENT_DECES"] = json!(departement);
        source["AGE_DECES"] = json!(age);
    });
    for fixture in fixtures(&docs) {
        let all = fixture.walk(SOURCES, None);
        assert_eq!(all.len(), 12);
        assert_eq!(doc_count(&all), fixture.matched().count() as u64);
        for (departement, age, left) in [
            ("13", 100, 12),
            ("2a", 45, 12),
            ("2b", 20, 8),
            ("69", 100, 4),
            ("99", 20, 0),
        ] {
            let after = json!({"departement": departement, "age": age});
            let found = fixture.walk(SOURCES, Some(after));
            assert_eq!(found, all[12 - left..], "{departement} {age}");
        }
    }
}

/// Two days of one month share a key: the day without a matched document must
/// not take the bucket of the other away, whichever comes first.
#[test]
fn days_of_one_month_and_dates_that_do_not_parse() {
    const DATE: &str = "DATE_DECES_NORM";
    let docs = corpus(|n, matched, source| {
        let date = match (n, matched) {
            // Matched, but without a key.
            (3, _) => "99999999",
            (_, true) => ["20200105", "20200217", "19991231"][n / 3 % 3],
            (_, false) => ["20200120", "20200203", "00000000", "20300101"][n / 8 % 4],
        };
        source[DATE] = json!(date);
    });
    for fixture in fixtures(&docs) {
        for format in [Some("yyyyMMdd"), None] {
            let sources = [Source::Month("month", DATE, format), PRENOM];
            let all = fixture.walk(&sources, None);
            assert_eq!(all.len(), 9);
            let with_key = fixture.matched().count() as u64 - 1;
            assert_eq!(doc_count(&all), with_key);
        }
        let sources = [Source::Month("month", DATE, Some("yyyyMMdd")), PRENOM];
        let all = fixture.walk(&sources, None);
        for (month, left) in [("20200110", 3), ("20300101", 0)] {
            let after = json!({"month": month, "prenom": "jean"});
            let found = fixture.walk(&sources, Some(after));
            assert_eq!(found, all[9 - left..], "{month}");
        }
    }
}

/// With three segments, the second one holds the name on an unmatched document
/// only.
#[test]
fn one_last_name_in_several_segments() {
    let docs = corpus(|n, _, source| {
        if [0, 8, 807, 1_600].contains(&n) {
            source["NOM"] = json!("Shared");
            source["PRENOM"] = json!("Jean");
        }
    });
    for fixture in fixtures(&docs) {
        let found = fixture.walk(NAMES, None);
        assert_eq!(found, fixture.pairs(|_, _| true));
        let key = json!({"nom": "shared", "prenom": "jean"});
        let shared = json!({"key": key, "doc_count": 3});
        assert_eq!(found.last(), Some(&shared));
    }
}

#[test]
fn source_without_a_value_on_any_matched_document() {
    let docs = corpus(|n, matched, source| {
        if !matched {
            source["COMMUNE_DECES"] = json!(["Paris", "Lyon"][n / 8 % 2]);
        }
    });
    for fixture in fixtures(&docs) {
        for sources in [&[COMMUNE][..], &[NOM, COMMUNE], &[COMMUNE, NOM]] {
            // A single page, without buckets nor `after_key`.
            assert!(fixture.walk(sources, None).is_empty());
        }
        let after = json!({"commune": "lyon"});
        assert!(fixture.walk(&[COMMUNE], Some(after)).is_empty());
    }
}

/// The aggregations of a request share one pass per field.
#[test]
fn composite_cardinality_and_terms_on_one_field_in_both_orders() {
    let cardinality = json!({"cardinality": {"field": "NOM.raw"}});
    let terms = json!({"terms": {"field": "NOM.raw"}});
    for fixture in fixtures(&corpus(|_, _, _| {})) {
        let expected = fixture.pairs(|_, _| true);
        let found = fixture.walk_in(
            NAMES,
            None,
            |composite| json!({"composite": composite, "cardinality": cardinality, "terms": terms}),
        );
        assert_eq!(found, expected);
        let found = fixture.walk_in(
            NAMES,
            None,
            |composite| json!({"terms": terms, "cardinality": cardinality, "composite": composite}),
        );
        assert_eq!(found, expected);
    }
}

/// The sources of the measurement report, in request order.
const MEASUREMENT_SOURCES: &[Source] = &[
    Source::Terms("lastName", "NOM.raw"),
    Source::Terms("firstName", "PRENOM.raw"),
];

/// The 3 400 documents of the measurement report: 3 000 matched on
/// `DEPARTEMENT_NAISSANCE` `"75"`, 400 others.
fn measurement_docs() -> Vec<Value> {
    let person = |n: usize| {
        let matched = n < 3_000;
        let rare = format!("Rare{n}");
        json!({
            "UID": format!("r{n:05}"),
            "SEXE": if matched { "F" } else { "M" },
            "DEPARTEMENT_NAISSANCE": if matched { "75" } else { "69" },
            "NOM": if n.is_multiple_of(2) { "Common" } else { rare.as_str() },
            "PRENOM": format!("First{}", n % 17),
        })
    };
    (0..3_400).map(person).collect()
}

/// One request of the measurement report: 1 000 buckets over the
/// measurement sources, with the two cardinality aggregations on
/// the first page only.
fn measurement_body(departement: &str, after: Option<&Value>) -> Value {
    let mut aggs = json!({"bucketResults": composite(MEASUREMENT_SOURCES, 1_000, after)});
    if after.is_none() {
        aggs["lastName_count"] = json!({"cardinality": {"field": "NOM.raw"}});
        aggs["firstName_count"] = json!({"cardinality": {"field": "PRENOM.raw"}});
    }
    let matched = json!({"match": {"DEPARTEMENT_NAISSANCE": departement}});
    let scored = json!({"function_score": {"query": {"bool": {"must": [matched]}}}});
    json!({
        "min_score": 0,
        "track_total_hits": true,
        "aggs": aggs,
        "query": {"bool": {"must": [scored]}},
        "sort": [{"_score": "desc"}],
        "size": 0,
    })
}

/// The three pages and the negative request of `spec/F17_MEASUREMENT_RESULTS.md`,
/// over the same matched documents and 400 others instead of 1 997 000. An
/// answer depends on the matched documents only, so the bytes are the ones of
/// the report, section 5. Its SHA-256 (`took` at 0) are, in this order,
/// `566cfd49...`, `b3320542...`, `d3e991d1...` and `2fc59694...`; the BLAKE3
/// below were computed on the same archived bytes.
#[test]
fn answers_of_the_measurement_report() {
    const PAGES: [&str; 3] = [
        "d506d4e186a1054936f9711b4250b10f76ebb13b390411edb2216c0eb0bcbc92",
        "1676929b9c02eb6a03945e562e3bc05dfd81dfeff62867e87731bb25d8375313",
        "b9c8f9f5328c9ba9f20b5f8774ae8187f331082f3122ca16a08522f0af596667",
    ];
    const NEGATIVE: &str = "3763631076c76f7d26c0b9719dce8045b2f2384b5cb3fe9401bf435da55e9404";
    let docs = measurement_docs();
    let hash = |answer: &str| blake3::hash(answer.as_bytes()).to_hex().to_string();
    for segments in [1, 4] {
        let fixture = Fixture::new(&docs, segments);
        let mut after: Option<Value> = None;
        for (expected, size) in PAGES.into_iter().zip([1_000, 517, 0]) {
            let (answer, work) = fixture.answer(&measurement_body("75", after.as_ref()));
            fixture.check_work(&work, MEASUREMENT_SOURCES);
            let parsed: Value = serde_json::from_str(&answer).expect("json");
            let page = &parsed["aggregations"]["bucketResults"];
            assert_eq!(page["buckets"].as_array().map(Vec::len), Some(size));
            assert_eq!(hash(&answer), expected, "page of {size} buckets");
            after = page.get("after_key").cloned();
        }
        assert_eq!(after, None);
        let (answer, work) = fixture.answer(&measurement_body("00", None));
        assert_eq!(hash(&answer), NEGATIVE, "{answer}");
        assert_eq!(work, Work::default());
    }
}

/// O3-b.0.1 measurement harness (D5 campaign): prints, without
/// redefining any expectation, the `Work` counters of the three
/// pages of `answers_of_the_measurement_report` on their two
/// segment variants (1 and 4). The only assertions are the ones
/// `Fixture::answer` and `Fixture::check_work` already make on
/// those pages; this test adds output, not a contract.
///
/// Run it (ignored by default). The counters are `#[cfg(test)]`
/// thread-locals drained on the test thread, so this single
/// filtered test measures its own thread only; `--test-threads=1`
/// additionally keeps the `*_ns` durations free of contention
/// with tests running in parallel:
///
/// `cargo test -p surch-api prints_o3b0_work_counters_for_measurement_report -- --ignored --nocapture --test-threads=1`
///
/// One `O3B0MEASURE` line per page is printed to stderr; parse
/// those lines, not the test output around them.
#[test]
#[ignore = "O3-b.0.1 measurement harness (run with --ignored --nocapture)"]
fn prints_o3b0_work_counters_for_measurement_report() {
    let docs = measurement_docs();
    for segments in [1, 4] {
        let fixture = Fixture::new(&docs, segments);
        let mut after: Option<Value> = None;
        for page in 1..=3 {
            let (answer, work) = fixture.answer(&measurement_body("75", after.as_ref()));
            fixture.check_work(&work, MEASUREMENT_SOURCES);
            eprintln!(
                "O3B0MEASURE page={page} segments={segments} ranked={} whole_column_reads={} layouts_dense={} layouts_compact={} codes_scanned={} candidate_docs={} source_keys_values={} composite_doc_loop_docs={} candidates_ns={} walk_ns={} source_keys_ns={} doc_loop_ns={}",
                work.ranked,
                work.whole_column_reads,
                work.layouts.0,
                work.layouts.1,
                work.codes_scanned,
                work.candidate_docs,
                work.source_keys_values,
                work.composite_doc_loop_docs,
                work.candidates_ns,
                work.walk_ns,
                work.source_keys_ns,
                work.doc_loop_ns,
            );
            let parsed: Value = serde_json::from_str(&answer).expect("json");
            let page_body = &parsed["aggregations"]["bucketResults"];
            after = page_body.get("after_key").cloned();
        }
    }
}
