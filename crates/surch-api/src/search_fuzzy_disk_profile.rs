//! Release-only reproduction of the nested fuzzy deces request. The HTTP
//! response cache is bypassed by search_with_test_instrumentation.
use super::*;
use crate::state::{DocumentWriteOperation, DocumentWriteResult};
use std::cell::{Cell, RefCell};
use surch_index::{
    mapping::{FieldMapping, FieldPrefixes},
    postings::PostingsDecodeWork,
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Off,
    Coarse,
    Phases,
    Probes,
    Counts,
}

impl Mode {
    pub(super) fn samples(self, slot: usize) -> bool {
        self == Self::Phases && slot.is_multiple_of(251)
    }

    pub(super) fn counts_all(self) -> bool {
        self == Self::Counts
    }

    pub(super) fn measures_postings(self) -> bool {
        self == Self::Probes
    }
}

#[derive(Clone, Copy)]
pub(super) enum Phase {
    Recall,
    Prepare,
    Documents,
    Window,
    Hydrate,
    Batch,
}

#[derive(Clone, Copy)]
pub(super) enum Sample {
    Clauses,
    MinScore,
    Collect,
    Optional,
}

#[derive(Default)]
struct Work {
    phases: [u64; 6],
    batch_postings_cpu: u64,
    sample: [u64; 4],
    probes: [u64; 2],
    matches: [u64; 2],
    candidates: usize,
    accepted: u64,
    score_decodes: PostingsDecodeWork,
    query_postings: Option<ProbeWork>,
}

struct ProbeWork {
    cpu: u64,
    sample: [u64; 2],
    matches: [u64; 2],
    decodes: PostingsDecodeWork,
}

thread_local! {
    static MODE: Cell<Mode> = const { Cell::new(Mode::Off) };
    static OPTIONAL: Cell<bool> = const { Cell::new(false) };
    static WORK: RefCell<Work> = RefCell::default();
}

pub(super) fn mode() -> Mode {
    MODE.get()
}

#[allow(unsafe_code)] // Linux test only: std does not expose a per-thread CPU clock.
fn cpu_ns() -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the result pointer is valid for the duration of the syscall.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) },
        0
    );
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

pub(super) struct PhaseTimer(Phase, Option<u64>);

impl Phase {
    pub(super) fn start(self) -> PhaseTimer {
        PhaseTimer(self, (mode() != Mode::Off).then(cpu_ns))
    }
}

impl PhaseTimer {
    pub(super) fn finish(self) {
        if let Some(started) = self.1 {
            let elapsed = cpu_ns() - started;
            WORK.with_borrow_mut(|work| work.phases[self.0 as usize] += elapsed);
        }
    }
}

pub(super) fn record_sample(sample: Sample, started: Option<Instant>) -> Option<Instant> {
    let started = started?;
    let now = Instant::now();
    let elapsed = (now - started).as_nanos() as u64;
    WORK.with_borrow_mut(|work| work.sample[sample as usize] += elapsed);
    Some(Instant::now())
}

pub(super) fn start_optional() -> (bool, Option<Instant>) {
    (
        OPTIONAL.replace(true),
        (mode() == Mode::Phases).then(Instant::now),
    )
}

pub(super) fn finish_optional((parent, started): (bool, Option<Instant>)) {
    let _ = record_sample(Sample::Optional, started);
    OPTIONAL.set(parent);
}

pub(super) fn record_frequency(freq: u64) {
    let slot = usize::from(OPTIONAL.get());
    WORK.with_borrow_mut(|work| {
        work.probes[slot] += 1;
        work.matches[slot] += u64::from(freq != 0);
    });
}

pub(super) fn score_document(
    ctx: &SearchScoringContext<'_>,
    doc: u32,
    mode: Mode,
) -> Result<f64, OpenSearchError> {
    let plan = ctx.plan.as_ref().expect("scoring plan");
    // The phase-sampling pass needs only the enclosing optional-clause timer.
    // Collect postings counts in a separate pass.
    let score = if mode == Mode::Phases {
        plan_score::<1>(&plan.root, doc, ctx, &plan.weights, None, true)?
    } else {
        plan_score::<2>(&plan.root, doc, ctx, &plan.weights, None, true)?
    };
    Ok(f64::from(score.unwrap_or(0.0)))
}

/// Revisit the same postings lookups with the same per-document term order
/// without interleaving BM25 and boolean scoring. This estimates lookup cost
/// with one CPU timer around the entire pass. A clock read per term probe would
/// cost several times more than a warm miss and serialize those lookups.
pub(super) fn measure_postings(
    ctx: &SearchScoringContext<'_>,
    ids: &[u32],
) -> Result<(), OpenSearchError> {
    if WORK.with_borrow(|work| work.phases[Phase::Batch as usize] > 0) {
        return Ok(());
    }
    fn term_order(node: &ScoreNode, orders: &mut [Vec<usize>; 2], optional: bool) {
        let slot = usize::from(optional);
        match node {
            ScoreNode::FunctionScore {
                inner, functions, ..
            } => {
                assert!(functions.is_empty());
                term_order(inner, orders, optional);
            }
            ScoreNode::Bool(node) => {
                assert!(node.filter.is_empty() && node.must_not.is_empty());
                for child in &node.must {
                    term_order(child, orders, optional);
                }
                let optional = optional || !node.must.is_empty();
                for term in &node.should_terms {
                    orders[usize::from(optional)].push(term.postings.unwrap());
                }
                for child in &node.should {
                    term_order(child, orders, optional);
                }
            }
            ScoreNode::Term(term) => orders[slot].push(term.postings.unwrap()),
            other => panic!("unexpected score plan node {other:?}"),
        }
    }

    let mut orders = [Vec::new(), Vec::new()];
    term_order(&ctx.plan.as_ref().unwrap().root, &mut orders, false);
    assert_eq!(orders.each_ref().map(Vec::len), [150, 150]);
    let mut matches = [0, 0];
    let mut sample = [0, 0];
    let (cpu, decodes) = PostingsDecodeWork::measure(|| -> Result<u64, OpenSearchError> {
        let started = cpu_ns();
        for (i, &id) in ids.iter().enumerate() {
            for (slot, order) in orders.iter().enumerate() {
                let timer = i.is_multiple_of(251).then(Instant::now);
                for &term in order {
                    matches[slot] += u64::from(ctx.term_frequency(&ctx.terms[term], id)? != 0);
                }
                if let Some(timer) = timer {
                    sample[slot] += timer.elapsed().as_nanos() as u64;
                }
            }
        }
        Ok(cpu_ns() - started)
    });
    let cpu = cpu?;
    WORK.with_borrow_mut(|work| {
        work.query_postings = Some(ProbeWork {
            cpu,
            sample,
            matches,
            decodes,
        });
    });
    Ok(())
}

pub(super) fn measure_batch_postings<T>(visit: impl FnOnce() -> T) -> T {
    if !mode().measures_postings() {
        return visit();
    }
    let started = cpu_ns();
    let result = visit();
    let elapsed = cpu_ns() - started;
    WORK.with_borrow_mut(|work| work.batch_postings_cpu += elapsed);
    result
}

pub(super) fn record_documents(candidates: usize, accepted: u64) {
    if mode() != Mode::Off {
        WORK.with_borrow_mut(|work| {
            work.candidates = candidates;
            work.accepted = accepted;
        });
    }
}

pub(super) fn with_score_decode_counts<T>(score: impl FnOnce() -> T) -> T {
    if mode() == Mode::Off {
        return score();
    }
    let (response, counts) = PostingsDecodeWork::measure(score);
    WORK.with_borrow_mut(|work| work.score_decodes = counts);
    response
}

const INDEX: &str = "fuzzy-deces";
const NAMES: [&str; 3] = ["marcellin", "aurelien", "montreux"];
const MATCHED: usize = 200_000;
const DOCS: usize = 800_000;
const FIELDS: [&str; 2] = ["PRENOMS_NOM", "PRENOM_NOM"];
const SOURCE: [&str; 29] = [
    "PRENOMS_NOM",
    "PRENOM_NOM",
    "NOM",
    "PRENOM",
    "PRENOMS",
    "SEXE",
    "AGE_DECES",
    "DATE_NAISSANCE",
    "DATE_DECES",
    "LIEU_NAISSANCE",
    "LIEU_DECES",
    "COMMUNE_NAISSANCE",
    "COMMUNE_DECES",
    "PAYS_NAISSANCE",
    "PAYS_DECES",
    "DEP_NAISSANCE",
    "DEP_DECES",
    "REG_NAISSANCE",
    "REG_DECES",
    "ACTE_DECES",
    "CODE_NAISSANCE",
    "CODE_DECES",
    "ANNEE_NAISSANCE",
    "ANNEE_DECES",
    "MOIS_NAISSANCE",
    "MOIS_DECES",
    "JOUR_NAISSANCE",
    "JOUR_DECES",
    "SOURCE",
];

struct Random(u64);

impl Random {
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % end as u64) as usize
    }
}

struct Vocabulary {
    words: Vec<String>,
    cumulative: Vec<usize>,
}

impl Vocabulary {
    fn new(words: Vec<String>) -> Self {
        let mut total = 0;
        let cumulative = (1..=words.len())
            .map(|rank| {
                total += 100_000 / rank;
                total
            })
            .collect();
        Self { words, cumulative }
    }

    fn pick(&self, rng: &mut Random) -> usize {
        let draw = rng.below(*self.cumulative.last().unwrap());
        self.cumulative.partition_point(|&weight| weight <= draw)
    }
}

fn neighbors(name: &str) -> Vocabulary {
    let mut words = vec![name.to_owned()];
    for (i, original) in name.bytes().enumerate() {
        // Vowel-for-vowel and consonant-for-consonant keep the tokens name-like.
        let alphabet = if b"aeiouy".contains(&original) {
            &b"aeiouy"[..]
        } else {
            &b"bcdfghjklmnpqrstvwxyz"[..]
        };
        for &letter in alphabet.iter().filter(|&&letter| letter != original) {
            let mut variant = name.as_bytes().to_vec();
            variant[i] = letter;
            words.push(String::from_utf8(variant).unwrap());
            if words.len() == 50 {
                return Vocabulary::new(words);
            }
        }
    }
    panic!("{name} did not supply 50 terms");
}

fn background() -> Vocabulary {
    let mut words = Vec::new();
    for first in ["bra", "fre", "gro", "kla", "pli", "sne", "tri", "vor"] {
        for middle in ["bal", "del", "fer", "gal", "lin", "mir", "pel", "ver"] {
            for last in ["ano", "but", "cour", "eau", "gin", "ion", "ou", "uin"] {
                words.push(format!("{first}{middle}{last}"));
            }
        }
    }
    Vocabulary::new(words)
}

struct RemoveDir(std::path::PathBuf);

impl Drop for RemoveDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn reopened_fixture() -> (AppState, RemoveDir) {
    let dir = RemoveDir(std::env::temp_dir().join(format!(
        "surch-fuzzy-lot5c-{}-{}",
        std::process::id(),
        std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap().as_nanos(),
    )));
    let state = AppState::open_with_data_dir(&dir.0).unwrap();
    let mut mapping = IndexMapping::new();
    for field in FIELDS {
        let mut text = FieldMapping::new(FieldType::Text, None);
        text.index_prefixes = Some(FieldPrefixes {
            min_chars: 2,
            max_chars: 5,
        });
        mapping.set_field_mapping(field, text);
    }
    state.create_index(INDEX, Some(mapping), json!({}), Default::default());
    state.set_flush_budget_bytes_override(INDEX, None);

    let names = NAMES.map(neighbors);
    let background = background();
    let mut rng = Random(0x1a73_593f_6ffa_b918);
    let indexed = Instant::now();
    let mut matches_left = MATCHED;
    for start in (0..DOCS).step_by(10_000) {
        let writes = (start..(start + 10_000).min(DOCS))
            .map(|id| {
                // Sample exactly MATCHED positions without clustering or periodic gaps.
                let matched = rng.below(DOCS - id) < matches_left;
                matches_left -= usize::from(matched);
                let required_slot = rng.below(3);
                let mut full = [""; 3];
                let mut short = [""; 3];
                for slot in 0..3 {
                    if matched && (slot == required_slot || rng.below(5) == 0) {
                        full[slot] = &names[slot].words[names[slot].pick(&mut rng)];
                        short[slot] = if rng.below(4) == 0 {
                            &background.words[background.pick(&mut rng)]
                        } else {
                            full[slot]
                        };
                    } else {
                        full[slot] = &background.words[background.pick(&mut rng)];
                        short[slot] = full[slot];
                    }
                }
                let mut source = json!({
                    "PRENOMS_NOM": full.join(" "),
                    "PRENOM_NOM": short.join(" "),
                    "PRENOM": short[0],
                    "PRENOMS": full[..2].join(" "),
                    "NOM": full[2],
                });
                for field in &SOURCE[5..] {
                    source[field] = json!(id % 10_000);
                }
                DocumentWriteOperation::Index {
                    index: INDEX.to_owned(),
                    id: id.to_string(),
                    source,
                }
            })
            .collect();
        assert!(state
            .apply_document_writes(writes)
            .into_iter()
            .all(|result| { matches!(result, DocumentWriteResult::Applied { .. }) }));
    }
    assert_eq!(matches_left, 0);
    state.refresh_index(INDEX).unwrap();
    drop(state);

    let state = AppState::open_with_data_dir(&dir.0).unwrap();
    assert_eq!(state.count(INDEX), DOCS as u64);
    assert!(state.index_prefix_postings_on_disk(INDEX));
    assert!(state.index_id_maps_on_disk(INDEX));
    assert!(state.index_disk_postings_bytes(INDEX).unwrap() > 0);
    println!(
        "fixture: {DOCS} docs, {} segments, {:.3} s indexed and reopened",
        state.index_segment_count(INDEX),
        indexed.elapsed().as_secs_f64()
    );
    (state, dir)
}

struct Run {
    wall: f64,
    cpu: u64,
    work: Work,
    scrape: String,
    hits: Value,
}

async fn run(state: &AppState, body: &str, mode: Mode) -> Run {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    // Lot 0b: this harness reads the phase attribution, so it arms the switch
    // itself — the suite runs with `SURCH_PHASE_METRICS` off.
    let state = &state.for_phase_metrics(true);
    let _ = WORK.take();
    MODE.set(mode);
    let wall = Instant::now();
    let cpu = cpu_ns();
    let response = metrics::with_local_recorder(&recorder, || {
        search_with_test_instrumentation(state, INDEX, body)
    });
    let cpu = cpu_ns() - cpu;
    let wall = wall.elapsed().as_secs_f64() * 1e3;
    MODE.set(Mode::Off);
    let work = WORK.take();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let payload: Value = serde_json::from_slice(&bytes).unwrap();
    Run {
        wall,
        cpu,
        work,
        scrape: recorder.handle().render(),
        hits: payload["hits"].clone(),
    }
}

fn metric(run: &Run, key: &str) -> f64 {
    // Lot 0b: `surch_dbg_generic_recall_us` carries a `path` label now, so the
    // series key ends at the label set instead of the name.
    let unlabelled = format!("{key}_sum ");
    let labelled = format!("{key}_sum{{");
    run.scrape
        .lines()
        .find_map(|line| {
            if let Some(rest) = line.strip_prefix(&unlabelled) {
                return Some(rest.to_owned());
            }
            let rest = line.strip_prefix(&labelled)?;
            rest.rsplit_once(' ').map(|(_, value)| value.to_owned())
        })
        .unwrap_or_else(|| panic!("missing {key}: {}", run.scrape))
        .parse()
        .unwrap()
}

fn ms(ns: u64) -> f64 {
    ns as f64 / 1e6
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "release CPU benchmark with an 800k-document disk corpus"]
async fn profile_nested_fuzzy_disk_lot5c() {
    assert!(
        !std::hint::black_box(cfg!(debug_assertions)),
        "use --release"
    );
    for flag in [
        "SURCH_POSTINGS_DISK",
        "SURCH_IDMAP_DISK",
        "SURCH_PREFIX_DISK",
    ] {
        assert_eq!(std::env::var(flag).as_deref(), Ok("1"), "set {flag}=1");
    }
    let (state, _dir) = reopened_fixture();
    let names = NAMES.join(" ");
    assert_eq!(names.len(), 27);
    state.with_search_reader(INDEX, |reader| {
        let reader = reader.unwrap();
        assert!(reader.postings_disk_backed());
        for field in FIELDS {
            let tokens = reader
                .fuzzy_expansions(
                    field,
                    &names,
                    fuzzy_config(
                        parse_fuzzy_query_fuzziness(&json!("auto")).unwrap(),
                        0,
                        50,
                        true,
                    ),
                )
                .unwrap();
            assert_eq!(tokens.len(), 3);
            assert!(
                tokens.iter().all(|token| token.terms.len() == 50),
                "{field}"
            );
        }
    });
    let body = json!({
        "query": {"bool": {"must": [{"function_score": {"query": {"bool": {
            "must": [{"match": {"PRENOMS_NOM": {"query": names, "fuzziness": "auto"}}}],
            "should": [
                {"match": {"PRENOM_NOM": names}},
                {"match": {"PRENOM_NOM": {"query": names, "fuzziness": "auto"}}}
            ]
        }}}}]}},
        "min_score": 5, "track_total_hits": true, "size": 20, "from": 0,
        "sort": [{"_score": "desc"}], "_source": SOURCE,
    })
    .to_string();

    let warm = run(&state, &body, Mode::Coarse).await;
    let mut coarse = Vec::new();
    let mut phases = Vec::new();
    let mut probes = Vec::new();
    for _ in 0..7 {
        coarse.push(run(&state, &body, Mode::Coarse).await);
        phases.push(run(&state, &body, Mode::Phases).await);
        probes.push(run(&state, &body, Mode::Probes).await);
    }
    let counts = run(&state, &body, Mode::Counts).await;
    if warm.work.phases[Phase::Batch as usize] > 0 {
        set_fuzzy_batch_disabled_for_test(true);
        let reference = run(&state, &body, Mode::Off).await;
        set_fuzzy_batch_disabled_for_test(false);
        assert_eq!(warm.hits, reference.hits);
    }
    for measured in coarse
        .iter()
        .chain(&phases)
        .chain(&probes)
        .chain([&warm, &counts])
    {
        assert_eq!(measured.work.candidates, MATCHED);
        assert!((20..MATCHED as u64).contains(&measured.work.accepted));
        assert_eq!(measured.hits, warm.hits);
    }
    assert_eq!(warm.hits["total"]["relation"], "eq");
    assert_eq!(warm.hits["hits"].as_array().unwrap().len(), 20);
    assert_eq!(
        warm.hits["hits"][0]["_source"].as_object().unwrap().len(),
        SOURCE.len()
    );

    coarse.sort_by_key(|run| run.cpu);
    phases.sort_by_key(|run| run.work.sample[Sample::Clauses as usize]);
    probes.sort_by_key(|run| {
        run.work
            .query_postings
            .as_ref()
            .map_or(run.work.batch_postings_cpu, |probe| probe.cpu)
    });
    let base = &coarse[coarse.len() / 2];
    let p = &phases[phases.len() / 2].work;
    let q = &probes[probes.len() / 2].work;
    let w = &base.work;
    if let Some(replay) = &q.query_postings {
        assert_eq!(replay.matches, counts.work.matches);
        assert_eq!(replay.decodes.postings, w.score_decodes.postings);
        assert_eq!(replay.decodes.blocks, w.score_decodes.blocks);
    }
    let mut wall: Vec<_> = coarse.iter().map(|run| run.wall).collect();
    wall.sort_by(f64::total_cmp);
    println!(
        "warm n={} wall p50/p95/p99/max {:.3}/{:.3}/{:.3}/{:.3} ms (nearest rank)",
        wall.len(),
        wall[wall.len() / 2],
        wall[wall.len() - 1],
        wall[wall.len() - 1],
        wall[wall.len() - 1]
    );
    println!(
        "thread CPU median {:.3} ms, min {:.3}, max {:.3}",
        ms(base.cpu),
        ms(coarse[0].cpu),
        ms(coarse.last().unwrap().cpu)
    );
    for key in [
        "surch_dbg_generic_recall_us",
        "surch_fuzzy_expand_us",
        "surch_dbg_generic_score_us",
    ] {
        println!("{key} = {:.1}", metric(base, key));
    }
    let [recall, prepare, documents, window, hydrate, batch] = w.phases;
    let documents = documents - batch;
    let phases = [recall, prepare, batch, documents, window, hydrate];
    println!(
        "CPU recall/prepare/batch/documents/window/hydrate/other ms = {:?}/{:.3}",
        phases.map(ms),
        ms(base.cpu - phases.iter().sum::<u64>())
    );
    println!(
        "scored={}, accepted={}, postings decoded scoring={}/{} blocks, whole={}/{} blocks",
        w.candidates,
        w.accepted,
        w.score_decodes.postings,
        w.score_decodes.blocks,
        metric(base, "surch_postings_decoded"),
        metric(base, "surch_blocks_decoded")
    );
    println!(
        "mandatory/optional probes {:?}, hits {:?}, probes/doc {:.2}",
        counts.work.probes,
        counts.work.matches,
        counts.work.probes.iter().sum::<u64>() as f64 / w.candidates as f64
    );

    let timer_floor = (0..10_000)
        .map(|_| {
            let started = Instant::now();
            std::hint::black_box(started).elapsed().as_nanos() as u64
        })
        .min()
        .unwrap();
    let sample_docs = MATCHED.div_ceil(251) as f64;
    let loop_ms = ms(documents);
    let [clauses, filter, collect, optional] = p.sample.map(ms);
    let scale = loop_ms / (clauses + filter + collect);
    println!("sampled {sample_docs} docs per pass, timer floor {timer_floor} ns");
    println!(
        "estimated loop CPU ms: clauses {:.3} (optional {:.3}), min_score {:.3}, collect {:.3}",
        clauses * scale,
        optional * scale,
        filter * scale,
        collect * scale
    );
    if let Some(replay) = &q.query_postings {
        let postings_ms = replay
            .sample
            .map(|ns| ms(replay.cpu) * ns as f64 / replay.sample.iter().sum::<u64>() as f64);
        println!(
            "postings-only replay CPU ms: {:.3} (estimated required {:.3}, optional {:.3})",
            ms(replay.cpu),
            postings_ms[0],
            postings_ms[1]
        );
    } else {
        println!(
            "checked postings merge CPU ms, including scoring callbacks: {:.3}",
            ms(q.batch_postings_cpu),
        );
    }
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    for line in status
        .lines()
        .filter(|line| line.starts_with("VmHWM:") || line.starts_with("VmRSS:"))
    {
        println!("{line}");
    }
}
