//! In-process `_bulk` ingestion benchmark on the deces mapping.
//!
//! Uses `tests/matchid_compat/deces/mapping_real.json` by default
//! (including the `pattern_replace` char filter `[^\p{L}\d]` -> `" "`),
//! or `--mapping dataprep` with
//! `tests/matchid_compat/deces/mapping_dataprep.json` (hand-translation of
//! the matchID dataprep `.deces_index.yml`: `store.preload`, `geo_point`
//! fields, `index_prefixes` date fields). Documents are purely synthetic
//! deces-shaped (no real data), and `_bulk` bodies of 500 docs with
//! explicit `_id` are driven through
//! `surch_api::bulk::bulk_state_handler`.

use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, RawQuery, State};
use axum::response::IntoResponse;
use surch_api::bulk::bulk_state_handler;
use surch_api::index::create_index_handler;
use surch_api::state::AppState;

const MAPPING_REAL: &str = include_str!("../../../../tests/matchid_compat/deces/mapping_real.json");
const MAPPING_DATAPREP: &str =
    include_str!("../../../../tests/matchid_compat/deces/mapping_dataprep.json");
const INDEX_NAME: &str = "deces";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MappingChoice {
    #[default]
    Real,
    Dataprep,
}

impl MappingChoice {
    /// The definition of the index, with this `refresh_interval` in place of
    /// the one of the fixture: none leaves the default policy.
    fn body(self, refresh_interval: Option<&str>) -> String {
        let definition = match self {
            Self::Real => MAPPING_REAL,
            Self::Dataprep => MAPPING_DATAPREP,
        };
        let mut definition: serde_json::Value =
            serde_json::from_str(definition).expect("fixture definition");
        let settings = definition["settings"]["index"]
            .as_object_mut()
            .expect("fixture index settings");
        settings.remove("refresh_interval");
        if let Some(interval) = refresh_interval {
            settings.insert("refresh_interval".to_owned(), interval.into());
        }
        definition.to_string()
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Real => "real",
            Self::Dataprep => "dataprep",
        }
    }
}

const LAST_NAMES: &[&str] = &[
    "MARTIN",
    "BERNARD-DUPONT",
    "D’ALEMBERT",
    "L’HÉRITIER",
    "SAINT-JEAN",
    "DE LA FONTAINE",
    "LEFÈVRE",
    "MÉTAYER-BOULANGER",
    "CHEVALIER",
    "GAILLARD-MOREAU",
    "ROUSSEAU",
    "PERRIN-BLANC",
];

const FIRST_NAMES: &[&str] = &[
    "JEAN-PIERRE",
    "MARIE-CLAIRE",
    "FRANÇOIS-XAVIER",
    "ANNE-SOPHIE",
    "JACQUES",
    "HÉLÈNE",
    "ÉTIENNE",
    "CÉLINE-LOUISE",
    "NICOLAS",
    "CHARLOTTE",
    "ANDRÉ",
    "STÉPHANIE",
];

const COMMUNES: &[(&str, &str, &str, &str)] = &[
    ("SAINT-ÉTIENNE", "42218", "42000", "42"),
    ("L’HAŸ-LES-ROSES", "94038", "94240", "94"),
    ("AIX-EN-PROVENCE", "13001", "13100", "13"),
    ("CLERMONT-FERRAND", "63113", "63000", "63"),
    ("PARIS 15E ARRONDISSEMENT", "75115", "75015", "75"),
    ("LYON 3E ARRONDISSEMENT", "69383", "69003", "69"),
    ("MARSEILLE 8E ARRONDISSEMENT", "13208", "13008", "13"),
    ("BORDEAUX", "33063", "33000", "33"),
    ("LILLE", "59350", "59000", "59"),
    ("STRASBOURG", "67482", "67000", "67"),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum BenchMode {
    #[default]
    Throughput,
    Raw,
    G1,
    G2,
    G3,
    G4,
    G5,
    G6,
    HttpTimeout,
    All,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ScaleChoice {
    #[default]
    Full,
    Smoke,
}

#[derive(Clone, Debug)]
struct Config {
    mode: BenchMode,
    scale: ScaleChoice,
    docs: usize,
    dup_docs: Option<usize>,
    batch_size: usize,
    writers: Vec<usize>,
    dup_permilles: Vec<usize>,
    data_dir: Option<PathBuf>,
    mapping: MappingChoice,
    searchers: Option<usize>,
    indices: Option<usize>,
    clients: Option<usize>,
    timeout_ms: u64,
    max_tries: usize,
    /// `index.refresh_interval` of the index under load. None: not set.
    refresh_interval: Option<String>,
    /// Send `request_cache=false` with the searches of G1.
    no_request_cache: bool,
    /// Load exactly `--docs` documents, below the floor of a full scale too.
    exact_docs: bool,
    /// Ids of a G2 smoke run, which then follows `--docs` and `--writers`.
    id_set: Option<usize>,
}

impl Config {
    /// Documents of a full scale run.
    fn full_docs(&self, floor: usize) -> usize {
        if self.exact_docs {
            self.docs
        } else {
            self.docs.max(floor)
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: BenchMode::default(),
            scale: ScaleChoice::default(),
            docs: 100_000,
            dup_docs: None,
            batch_size: 500,
            writers: vec![1, 8, 30],
            dup_permilles: vec![0, 100],
            data_dir: None,
            mapping: MappingChoice::default(),
            searchers: None,
            indices: None,
            clients: None,
            timeout_ms: 10_000,
            max_tries: 3,
            refresh_interval: None,
            no_request_cache: false,
            exact_docs: false,
            id_set: None,
        }
    }
}

fn parse_csv_usize(raw: &str) -> Vec<usize> {
    raw.split(',')
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().parse::<usize>().expect("valid usize list"))
        .collect()
}

fn parse_args() -> Config {
    let mut cfg = Config::default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--docs" => {
                i += 1;
                cfg.docs = args[i].parse().expect("valid --docs");
            }
            "--dup-docs" => {
                i += 1;
                cfg.dup_docs = Some(args[i].parse().expect("valid --dup-docs"));
            }
            "--batch-size" => {
                i += 1;
                cfg.batch_size = args[i].parse().expect("valid --batch-size");
            }
            "--writers" => {
                i += 1;
                cfg.writers = parse_csv_usize(&args[i]);
            }
            "--dup-pct" | "--dup-pcts" => {
                i += 1;
                cfg.dup_permilles = parse_csv_usize(&args[i])
                    .into_iter()
                    .map(|p| p * 10)
                    .collect();
            }
            "--dup-permille" | "--dup-permilles" => {
                i += 1;
                cfg.dup_permilles = parse_csv_usize(&args[i]);
            }
            "--data-dir" => {
                i += 1;
                cfg.data_dir = Some(PathBuf::from(&args[i]));
            }
            "--mapping" => {
                i += 1;
                cfg.mapping = match args[i].as_str() {
                    "real" => MappingChoice::Real,
                    "dataprep" => MappingChoice::Dataprep,
                    other => panic!("unknown --mapping value: {other} (expected real|dataprep)"),
                };
            }
            "--mode" => {
                i += 1;
                cfg.mode = match args[i].to_ascii_lowercase().as_str() {
                    "throughput" | "default" => BenchMode::Throughput,
                    "raw" | "read-after-write" => BenchMode::Raw,
                    "g1" => BenchMode::G1,
                    "g2" => BenchMode::G2,
                    "g3" => BenchMode::G3,
                    "g4" => BenchMode::G4,
                    "g5" => BenchMode::G5,
                    "g6" => BenchMode::G6,
                    "http-timeout" | "timeout" => BenchMode::HttpTimeout,
                    "all" => BenchMode::All,
                    other => panic!(
                        "unknown --mode value: {other} (expected throughput|raw|g1|g2|g3|g4|g5|g6|http-timeout|all)"
                    ),
                };
            }
            "--scale" => {
                i += 1;
                cfg.scale = match args[i].to_ascii_lowercase().as_str() {
                    "smoke" => ScaleChoice::Smoke,
                    "full" => ScaleChoice::Full,
                    other => panic!("unknown --scale value: {other} (expected smoke|full)"),
                };
            }
            "--searchers" => {
                i += 1;
                cfg.searchers = Some(args[i].parse().expect("valid --searchers"));
            }
            "--indices" => {
                i += 1;
                cfg.indices = Some(args[i].parse().expect("valid --indices"));
            }
            "--clients" => {
                i += 1;
                cfg.clients = Some(args[i].parse().expect("valid --clients"));
            }
            "--timeout-ms" => {
                i += 1;
                cfg.timeout_ms = args[i].parse().expect("valid --timeout-ms");
            }
            "--max-tries" => {
                i += 1;
                cfg.max_tries = args[i].parse().expect("valid --max-tries");
            }
            "--refresh-interval" => {
                i += 1;
                cfg.refresh_interval = Some(args[i].clone());
            }
            "--no-request-cache" => cfg.no_request_cache = true,
            "--exact-docs" => cfg.exact_docs = true,
            "--id-set" => {
                i += 1;
                cfg.id_set = Some(args[i].parse().expect("valid --id-set"));
            }
            "--help" | "-h" => {
                println!(
                    "Usage: bulk_bench [--mode throughput|raw|g1|g2|g3|g4|g5|g6|http-timeout|all] [--scale smoke|full] [--docs N] [--dup-docs N] [--batch-size B] [--writers 1,8,30] [--dup-pct 0,10 | --dup-permille 0,10] [--data-dir PATH] [--mapping real|dataprep] [--searchers S] [--indices M] [--clients C] [--timeout-ms MS] [--max-tries K] [--refresh-interval 1s] [--no-request-cache] [--exact-docs] [--id-set N]"
                );
                std::process::exit(0);
            }
            other => {
                if let Ok(n) = other.parse::<usize>() {
                    cfg.docs = n;
                } else {
                    panic!("unknown argument: {other}");
                }
            }
        }
        i += 1;
    }
    cfg
}

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }
}

fn build_batches(
    total_docs: usize,
    batch_size: usize,
    dup_permille: usize,
    mapping: MappingChoice,
) -> (Vec<String>, usize) {
    let num_batches = total_docs.div_ceil(batch_size);
    let mut batches = Vec::with_capacity(num_batches);
    let mut rng = Rng(0xDECE_5EED_0000_0001 ^ (dup_permille as u64));
    let mut written_ids = 0usize;

    for batch_idx in 0..num_batches {
        let start = batch_idx * batch_size;
        let end = (start + batch_size).min(total_docs);
        let mut body = String::with_capacity((end - start) * 520);
        let dups_in_batch = if batch_idx > 0 && dup_permille > 0 {
            ((end - start) * dup_permille) / 1000
        } else {
            0
        };
        let batch_base_ids = written_ids;

        for local in 0..(end - start) {
            let seq = start + local;
            let doc_num = if local < dups_in_batch && batch_base_ids > 0 {
                (rng.next_u64() as usize) % batch_base_ids
            } else {
                let id = written_ids;
                written_ids += 1;
                id
            };
            let uid = format!("syn-{doc_num:09}");
            let nom = LAST_NAMES[(rng.next_u64() as usize) % LAST_NAMES.len()];
            let p1 = FIRST_NAMES[(rng.next_u64() as usize) % FIRST_NAMES.len()];
            let p2 = FIRST_NAMES[(rng.next_u64() as usize) % FIRST_NAMES.len()];
            let (cn, insee_n, cp_n, dept_n) = COMMUNES[(rng.next_u64() as usize) % COMMUNES.len()];
            let (cd, insee_d, cp_d, dept_d) = COMMUNES[(rng.next_u64() as usize) % COMMUNES.len()];
            let birth_year = 1910 + (seq % 70);
            let birth_month = 1 + (seq % 12);
            let birth_day = 1 + ((seq / 12) % 28);
            let death_year = 1985 + (seq % 40);
            let death_month = 1 + ((seq * 7) % 12);
            let death_day = 1 + ((seq * 3) % 28);
            let age = death_year - birth_year;
            let sexe = if seq.is_multiple_of(2) { "M" } else { "F" };
            let date_n = format!("{birth_year:04}{birth_month:02}{birth_day:02}");
            let date_d = format!("{death_year:04}{death_month:02}{death_day:02}");

            // Synthetic coordinates near the chosen communes (no real
            // data): plausible mainland-France lat/lon pairs derived from
            // the doc sequence.
            let lat_n = 42.0 + (seq % 900) as f64 / 100.0;
            let lon_n = -4.0 + ((seq / 7) % 800) as f64 / 100.0;
            let lat_d = 43.0 + ((seq / 3) % 700) as f64 / 100.0;
            let lon_d = 1.0 + ((seq / 11) % 600) as f64 / 100.0;

            body.push_str(&format!(
                "{{\"index\":{{\"_index\":\"{INDEX_NAME}\",\"_id\":\"{uid}\"}}}}\n"
            ));
            let mut doc = format!(
                "{{\"UID\":\"{uid}\",\"SOURCE\":\"synthetic\",\"SOURCE_LINE\":{seq},\
                 \"NOM\":\"{nom}\",\"PRENOM\":\"{p1}\",\"PRENOMS\":[\"{p1}\",\"{p2}\"],\
                 \"PRENOM_NOM\":\"{p1} {nom}\",\"PRENOMS_NOM\":\"{p1} {p2} {nom}\",\
                 \"SEXE\":\"{sexe}\",\"DATE_NAISSANCE\":\"{date_n}\",\"DATE_NAISSANCE_NORM\":\"{date_n}\",\
                 \"COMMUNE_NAISSANCE\":\"{cn}\",\"CODE_INSEE_NAISSANCE\":\"{insee_n}\",\
                 \"CODE_POSTAL_NAISSANCE\":\"{cp_n}\",\"DEPARTEMENT_NAISSANCE\":\"{dept_n}\",\
                 \"PAYS_NAISSANCE\":\"FRANCE\",\
                 \"DATE_DECES\":\"{date_d}\",\"DATE_DECES_NORM\":\"{date_d}\",\"AGE_DECES\":{age},\
                 \"COMMUNE_DECES\":\"{cd}\",\"CODE_INSEE_DECES\":\"{insee_d}\",\
                 \"CODE_POSTAL_DECES\":\"{cp_d}\",\"DEPARTEMENT_DECES\":\"{dept_d}\",\
                 \"PAYS_DECES\":\"FRANCE\""
            );
            if mapping == MappingChoice::Dataprep {
                // Every field the dataprep mapping indexes that the base
                // document above does not already carry. Geo points
                // alternate between the `"lat,lon"` string form and the
                // `{"lat":..,"lon":..}` object form; the historique codes
                // reuse plausible synthetic INSEE codes.
                let geopoint_n = if seq.is_multiple_of(2) {
                    format!("\"{lat_n:.2},{lon_n:.2}\"")
                } else {
                    format!("{{\"lat\":{lat_n:.2},\"lon\":{lon_n:.2}}}")
                };
                let geopoint_d = if seq.is_multiple_of(2) {
                    format!("{{\"lat\":{lat_d:.2},\"lon\":{lon_d:.2}}}")
                } else {
                    format!("\"{lat_d:.2},{lon_d:.2}\"")
                };
                doc.push_str(&format!(
                    ",\"CODE_INSEE_NAISSANCE_HISTORIQUE\":\"{insee_n}\",\
                     \"GEOPOINT_NAISSANCE\":{geopoint_n},\
                     \"CODE_INSEE_DECES_HISTORIQUE\":\"{insee_d}\",\
                     \"GEOPOINT_DECES\":{geopoint_d}"
                ));
            }
            doc.push_str("}\n");
            body.push_str(&doc);
        }
        batches.push(body);
    }

    (batches, written_ids)
}

fn percentile_ms(sorted_ns: &[u64], pct: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (((sorted_ns.len() - 1) as f64) * pct).round() as usize;
    sorted_ns[idx.min(sorted_ns.len() - 1)] as f64 / 1_000_000.0
}

/// Env flags that steer the disk-backed ingestion paths, printed at start so
/// a run's numbers can be attributed to the flags the process actually saw.
const REPORTED_ENV_VARS: &[&str] = &[
    "SURCH_POSTINGS_DISK",
    "SURCH_PREFIX_DISK",
    "SURCH_IDMAP_DISK",
    "SURCH_SOURCE_COMPRESS",
    "SURCH_DENSIFY_BUDGET_DOCS",
    "SURCH_FLUSH_BUDGET_BYTES",
    "SURCH_MERGE_FLOOR_DOCS",
    "SURCH_MERGE_MAX_DOCS",
    "SURCH_MERGE_FANIN",
];

fn print_env_report(data_dir: Option<&FsPath>) {
    println!("bulk_bench env:");
    for name in REPORTED_ENV_VARS {
        let value = std::env::var(name).unwrap_or_else(|_| "unset".to_owned());
        println!("  {name}={value}");
    }
    match data_dir {
        Some(root) => println!("  data_dir={}", root.display()),
        None => println!("  data_dir=unset (in-memory AppState::default())"),
    }
}

/// Fresh empty subdirectory for one scenario. Fails if it exists and is
/// non-empty: reusing a previous run's data dir would silently benchmark a
/// reopen instead of a fresh ingestion.
fn prepare_scenario_dir(root: &FsPath, label: &str) -> PathBuf {
    let subdir = root.join(label);
    if subdir.exists() {
        let non_empty = std::fs::read_dir(&subdir)
            .expect("read scenario subdir")
            .next()
            .is_some();
        assert!(
            !non_empty,
            "scenario subdir {} exists and is non-empty; remove it or pick another --data-dir",
            subdir.display()
        );
    } else {
        std::fs::create_dir_all(&subdir).expect("create scenario subdir");
    }
    subdir
}

/// Sum of file sizes under `dir`, recursively (symlinks not followed).
fn dir_size_bytes(dir: &FsPath) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            total += dir_size_bytes(&path);
        } else if meta.is_file() {
            total += meta.len();
        }
    }
    total
}

async fn run_scenario(
    writers: usize,
    dup_permille: usize,
    total_docs: usize,
    expected_count: usize,
    batches: Arc<Vec<String>>,
    cfg: &Config,
) {
    let (data_dir, mapping) = (cfg.data_dir.as_deref(), cfg.mapping);
    let scenario_label = format!("w{writers}-duppm{dup_permille}");
    let scenario_dir = data_dir.map(|root| prepare_scenario_dir(root, &scenario_label));
    // Same pairing as the server (main.rs): with a data dir, spill tempfiles
    // (_source segments, sealed postings) must live on the data directory's
    // filesystem so sealing hard-links them into the index directory.
    surch_index::postings::set_spill_dir(scenario_dir.as_ref().map(|dir| dir.join("tmp")));
    let state = match &scenario_dir {
        Some(dir) => AppState::open_with_data_dir(dir).expect("open scenario data dir"),
        None => AppState::default(),
    };
    let create_resp = create_index_handler(
        State(state.clone()),
        Path(INDEX_NAME.to_owned()),
        mapping.body(cfg.refresh_interval.as_deref()),
    )
    .await
    .into_response();
    assert!(
        create_resp.status().is_success(),
        "create_index failed: {}",
        create_resp.status()
    );

    AppState::reset_bulk_perf_counters();

    let next_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let started = Instant::now();
    let mut handles = Vec::with_capacity(writers);

    for _ in 0..writers {
        let state = state.clone();
        let batches = Arc::clone(&batches);
        let next_idx = Arc::clone(&next_idx);
        handles.push(tokio::spawn(async move {
            let mut lats = Vec::new();
            loop {
                let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if idx >= batches.len() {
                    break;
                }
                let body = batches[idx].clone();
                let t0 = Instant::now();
                let resp = bulk_state_handler(State(state.clone()), RawQuery(None), body)
                    .await
                    .into_response();
                assert!(
                    resp.status().is_success(),
                    "bulk failed with status {}",
                    resp.status()
                );
                lats.push(t0.elapsed().as_nanos() as u64);
            }
            lats
        }));
    }

    let mut all_lats = Vec::with_capacity(batches.len());
    for handle in handles {
        all_lats.extend(handle.await.expect("writer task panicked"));
    }
    let elapsed = started.elapsed();
    all_lats.sort_unstable();

    let counters = AppState::bulk_perf_counters();
    let docs_per_s = total_docs as f64 / elapsed.as_secs_f64();
    let final_count = exact_count(&state, cfg);
    assert_eq!(
        final_count, expected_count as u64,
        "exact _count mismatch for {scenario_label}: got {final_count}, expected {expected_count}"
    );

    // Retry-of-committed-500 vs fresh-500 probe (pre- and post-refresh/seal)
    // for single-writer runs where there is no background queueing noise.
    let retry_ratio_str = if writers == 1 && batches.len() >= 10 {
        let (fresh_batches, _) = build_batches(500 * 5, 500, 0, mapping);
        let stride = (batches.len() / 10).max(1);
        let mut retry_pre = Vec::with_capacity(5);
        for i in 0..5 {
            let probe_batch = batches[i * stride].clone();
            let t0 = Instant::now();
            let resp = bulk_state_handler(State(state.clone()), RawQuery(None), probe_batch)
                .await
                .into_response();
            assert!(resp.status().is_success());
            retry_pre.push(t0.elapsed().as_nanos() as u64);
        }
        let mut fresh_pre = Vec::with_capacity(5);
        for (idx, b) in fresh_batches.iter().enumerate() {
            let fresh_body = b.replace("syn-", &format!("fp{idx}-"));
            let t0 = Instant::now();
            let resp = bulk_state_handler(State(state.clone()), RawQuery(None), fresh_body)
                .await
                .into_response();
            assert!(resp.status().is_success());
            fresh_pre.push(t0.elapsed().as_nanos() as u64);
        }
        retry_pre.sort_unstable();
        fresh_pre.sort_unstable();
        state
            .refresh_index(INDEX_NAME)
            .expect("refresh before post-seal retry probe");
        let mut retry_post = Vec::with_capacity(5);
        for i in 5..10 {
            let probe_batch = batches[i * stride].clone();
            let t0 = Instant::now();
            let resp = bulk_state_handler(State(state.clone()), RawQuery(None), probe_batch)
                .await
                .into_response();
            assert!(resp.status().is_success());
            retry_post.push(t0.elapsed().as_nanos() as u64);
        }
        retry_post.sort_unstable();
        let mut fresh_post = Vec::with_capacity(fresh_batches.len());
        for (idx, b) in fresh_batches.into_iter().enumerate() {
            // Re-tag IDs so they are genuinely fresh against the existing corpus.
            let fresh_body = b.replace("syn-", &format!("fr{idx}-"));
            let t0 = Instant::now();
            let resp = bulk_state_handler(State(state.clone()), RawQuery(None), fresh_body)
                .await
                .into_response();
            assert!(resp.status().is_success());
            fresh_post.push(t0.elapsed().as_nanos() as u64);
        }
        fresh_post.sort_unstable();
        let fresh_pre_p50 = percentile_ms(&fresh_pre, 0.50).max(0.01);
        let fresh_post_p50 = percentile_ms(&fresh_post, 0.50).max(0.01);
        format!(
            "pre={:.2}x({:.1}/{:.1}ms) post={:.2}x({:.1}/{:.1}ms) [raw pre={:?} post={:?} fpost={:?}]",
            percentile_ms(&retry_pre, 0.50) / fresh_pre_p50,
            percentile_ms(&retry_pre, 0.50),
            fresh_pre_p50,
            percentile_ms(&retry_post, 0.50) / fresh_post_p50,
            percentile_ms(&retry_post, 0.50),
            fresh_post_p50,
            retry_pre.iter().map(|&n| (n as f64 / 1e5).round() / 10.0).collect::<Vec<_>>(),
            retry_post.iter().map(|&n| (n as f64 / 1e5).round() / 10.0).collect::<Vec<_>>(),
            fresh_post.iter().map(|&n| (n as f64 / 1e5).round() / 10.0).collect::<Vec<_>>(),
        )
    } else {
        "-".to_owned()
    };

    println!(
        "{:>7} {:>5.1}% {:>9} {:>9.0} {:>7.2} {:>7.2} {:>7.2} {:>6} {:>7.1} {:>5} {:>5} {:>5} {:>7.2} {:>7.2} {:>7.2}",
        writers,
        dup_permille as f64 / 10.0,
        final_count,
        docs_per_s,
        percentile_ms(&all_lats, 0.50),
        percentile_ms(&all_lats, 0.95),
        percentile_ms(&all_lats, 0.99),
        counters.rebuild_index_calls,
        counters.rebuild_index_ns as f64 / 1_000_000.0,
        counters.publishes,
        counters.flush_firings,
        counters.densify_firings,
        counters.write_lock_holds.percentile_ns(0.50) as f64 / 1_000_000.0,
        counters.write_lock_holds.percentile_ns(0.95) as f64 / 1_000_000.0,
        counters.write_lock_holds.max_ns as f64 / 1_000_000.0,
    );
    println!(
        "  publish ({scenario_label}): {}",
        publish_report(&counters)
    );
    if retry_ratio_str != "-" {
        println!("  retry/fresh p50 ({scenario_label}): {retry_ratio_str}");
    }

    if let Some(dir) = &scenario_dir {
        // Drop the state first: its `Drop` unlinks non-persistent spill
        // tempfiles, so the size reflects what a committed scenario leaves
        // on disk, not transient files still held open.
        drop(state);
        println!(
            "  scenario {scenario_label}: data dir {} on-disk size {} bytes",
            dir.display(),
            dir_size_bytes(dir)
        );
    }
}

/// The locks of the write path, then the steps of a publish (milliseconds):
/// `hold` is its store-lock section, entry to exit, densify included; `seal`
/// and `replay` run before it, off that lock. `merge_build` holds no lock
/// either, `merge_install` holds the store lock.
fn publish_report(counters: &surch_api::state::BulkPerfCounters) -> serde_json::Value {
    holds_report([
        ("gate_wait", &counters.gate_waits),
        ("sequencer", &counters.sequencer_holds),
        ("hold", &counters.publish_holds),
        ("seal", &counters.publish_seals),
        ("replay", &counters.publish_replays),
        ("merge_build", &counters.merge_builds),
        ("merge_install", &counters.merge_installs),
        ("densify", &counters.publish_densifies),
        ("fold_build", &counters.fold_builds),
        ("fold_install", &counters.fold_installs),
        ("tier_merge", &counters.tier_merges),
        ("sync", &counters.syncs),
    ])
}

/// The steps of the commits so far (milliseconds); `blocked` is the time each
/// one kept the writes of its index out.
fn commit_report() -> serde_json::Value {
    let counters = AppState::bulk_perf_counters();
    holds_report(
        counters
            .commit_steps
            .iter()
            .map(|(name, holds)| (*name, holds)),
    )
}

/// The count of the index. Under a refresh policy it is the count of the last
/// publish, so that a refresh comes first.
fn exact_count(state: &AppState, cfg: &Config) -> u64 {
    if cfg.refresh_interval.is_some() {
        state.refresh_index(INDEX_NAME).expect("refresh");
    }
    state.count(INDEX_NAME)
}

fn holds_report<'a>(
    stats: impl IntoIterator<Item = (&'a str, &'a surch_api::state::HoldSnapshot)>,
) -> serde_json::Value {
    let mut report = serde_json::Map::new();
    for (name, holds) in stats {
        let ms = |ns: u64| (ns as f64 / 1_000.0).round() / 1_000.0;
        report.insert(
            name.to_owned(),
            serde_json::json!({
                "n": holds.count,
                "mean": ms(holds.sum_ns.checked_div(holds.count).unwrap_or(0)),
                "p50": ms(holds.percentile_ns(0.50)),
                "p99": ms(holds.percentile_ns(0.99)),
                "max": ms(holds.max_ns),
            }),
        );
    }
    report.into()
}

async fn open_bench_state(
    cfg: &Config,
    label: &str,
    index_name: &str,
) -> (AppState, Option<PathBuf>) {
    let data_dir = cfg.data_dir.as_deref();
    let scenario_dir = data_dir.map(|root| prepare_scenario_dir(root, label));
    surch_index::postings::set_spill_dir(scenario_dir.as_ref().map(|dir| dir.join("tmp")));
    let state = match &scenario_dir {
        Some(dir) => AppState::open_with_data_dir(dir).expect("open scenario data dir"),
        None => AppState::default(),
    };
    let create_resp = create_index_handler(
        State(state.clone()),
        Path(index_name.to_owned()),
        cfg.mapping.body(cfg.refresh_interval.as_deref()),
    )
    .await
    .into_response();
    assert!(
        create_resp.status().is_success(),
        "create_index failed: {}",
        create_resp.status()
    );
    (state, scenario_dir)
}

fn read_proc_status_u64(key: &str) -> u64 {
    // Never 0 for want of a file descriptor: that reads as a good result.
    let status = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            if let Some(val) = rest.split_whitespace().next() {
                return val.parse().unwrap_or(0);
            }
        }
    }
    0
}

fn process_cpu_s() -> f64 {
    let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else {
        return 0.0;
    };
    let Some(end_comm) = stat.rfind(')') else {
        return 0.0;
    };
    let fields: Vec<&str> = stat[end_comm + 2..].split_whitespace().collect();
    if fields.len() < 13 {
        return 0.0;
    }
    let utime: f64 = fields[11].parse().unwrap_or(0.0);
    let stime: f64 = fields[12].parse().unwrap_or(0.0);
    (utime + stime) / 100.0
}

fn build_doc_json(seq: usize, uid: &str, rng: &mut Rng, mapping: MappingChoice) -> String {
    let nom = LAST_NAMES[(rng.next_u64() as usize) % LAST_NAMES.len()];
    let p1 = FIRST_NAMES[(rng.next_u64() as usize) % FIRST_NAMES.len()];
    let p2 = FIRST_NAMES[(rng.next_u64() as usize) % FIRST_NAMES.len()];
    let (cn, insee_n, cp_n, dept_n) = COMMUNES[(rng.next_u64() as usize) % COMMUNES.len()];
    let (cd, insee_d, cp_d, dept_d) = COMMUNES[(rng.next_u64() as usize) % COMMUNES.len()];
    let birth_year = 1910 + (seq % 70);
    let birth_month = 1 + (seq % 12);
    let birth_day = 1 + ((seq / 12) % 28);
    let death_year = 1985 + (seq % 40);
    let death_month = 1 + ((seq * 7) % 12);
    let death_day = 1 + ((seq * 3) % 28);
    let age = death_year - birth_year;
    let sexe = if seq.is_multiple_of(2) { "M" } else { "F" };
    let date_n = format!("{birth_year:04}{birth_month:02}{birth_day:02}");
    let date_d = format!("{death_year:04}{death_month:02}{death_day:02}");
    let lat_n = 42.0 + (seq % 900) as f64 / 100.0;
    let lon_n = -4.0 + ((seq / 7) % 800) as f64 / 100.0;
    let lat_d = 43.0 + ((seq / 3) % 700) as f64 / 100.0;
    let lon_d = 1.0 + ((seq / 11) % 600) as f64 / 100.0;

    let mut doc = format!(
        "{{\"UID\":\"{uid}\",\"SOURCE\":\"synthetic\",\"SOURCE_LINE\":{seq},\
         \"NOM\":\"{nom}\",\"PRENOM\":\"{p1}\",\"PRENOMS\":[\"{p1}\",\"{p2}\"],\
         \"PRENOM_NOM\":\"{p1} {nom}\",\"PRENOMS_NOM\":\"{p1} {p2} {nom}\",\
         \"SEXE\":\"{sexe}\",\"DATE_NAISSANCE\":\"{date_n}\",\"DATE_NAISSANCE_NORM\":\"{date_n}\",\
         \"COMMUNE_NAISSANCE\":\"{cn}\",\"CODE_INSEE_NAISSANCE\":\"{insee_n}\",\
         \"CODE_POSTAL_NAISSANCE\":\"{cp_n}\",\"DEPARTEMENT_NAISSANCE\":\"{dept_n}\",\
         \"PAYS_NAISSANCE\":\"FRANCE\",\
         \"DATE_DECES\":\"{date_d}\",\"DATE_DECES_NORM\":\"{date_d}\",\"AGE_DECES\":{age},\
         \"COMMUNE_DECES\":\"{cd}\",\"CODE_INSEE_DECES\":\"{insee_d}\",\
         \"CODE_POSTAL_DECES\":\"{cp_d}\",\"DEPARTEMENT_DECES\":\"{dept_d}\",\
         \"PAYS_DECES\":\"FRANCE\""
    );
    if mapping == MappingChoice::Dataprep {
        let geopoint_n = if seq.is_multiple_of(2) {
            format!("\"{lat_n:.2},{lon_n:.2}\"")
        } else {
            format!("{{\"lat\":{lat_n:.2},\"lon\":{lon_n:.2}}}")
        };
        let geopoint_d = if seq.is_multiple_of(2) {
            format!("{{\"lat\":{lat_d:.2},\"lon\":{lon_d:.2}}}")
        } else {
            format!("\"{lat_d:.2},{lon_d:.2}\"")
        };
        doc.push_str(&format!(
            ",\"CODE_INSEE_NAISSANCE_HISTORIQUE\":\"{insee_n}\",\
             \"GEOPOINT_NAISSANCE\":{geopoint_n},\
             \"CODE_INSEE_DECES_HISTORIQUE\":\"{insee_d}\",\
             \"GEOPOINT_DECES\":{geopoint_d}"
        ));
    }
    doc.push('}');
    doc
}

/// What one load of G1 measured. Latencies are sorted, in nanoseconds.
struct MixedLoad {
    bulk_docs_per_s: f64,
    wall_s: f64,
    cpu_s: f64,
    bulk: Vec<u64>,
    search: Vec<u64>,
    /// Searches once the load is over and refreshed, by as many searchers.
    idle: Vec<u64>,
    /// From the answer to the write of a probe document to the first search
    /// that finds it.
    lag: Vec<u64>,
    stats_polls: u64,
    count: u64,
    counters: surch_api::state::BulkPerfCounters,
    commit: serde_json::Value,
}

/// Time between two probe documents.
const PROBE_PAUSE: std::time::Duration = std::time::Duration::from_millis(150);
/// Length of the searches measured without a load.
const IDLE_SEARCHES: std::time::Duration = std::time::Duration::from_secs(3);

fn g1_queries() -> Vec<String> {
    [
        serde_json::json!({"query":{"term":{"CODE_POSTAL_NAISSANCE":"42000"}},"size":10}),
        serde_json::json!({"query":{"match":{"NOM":"MARTIN"}},"size":10}),
        serde_json::json!({"query":{"prefix":{"DATE_NAISSANCE":"1950"}},"size":10}),
        serde_json::json!({"query":{"fuzzy":{"NOM":{"value":"MARTN","fuzziness":1}}},"size":10}),
        serde_json::json!({"size":0,"aggs":{"depts":{"terms":{"field":"DEPARTEMENT_NAISSANCE","size":10}}}}),
    ]
    .map(|query| query.to_string())
    .to_vec()
}

async fn g1_search(state: &AppState, body: String, cached: bool) -> String {
    let params = match cached {
        true => std::collections::HashMap::new(),
        false => [("request_cache".to_owned(), "false".to_owned())].into(),
    };
    let resp = surch_api::search::search_handler(
        State(state.clone()),
        Path(INDEX_NAME.to_owned()),
        axum::extract::Query(params),
        body,
    )
    .await
    .into_response();
    assert!(
        resp.status().is_success(),
        "G1 search failed: {}",
        resp.status()
    );
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX);
    String::from_utf8_lossy(&body.await.expect("search body")).into_owned()
}

/// `searchers` tasks in a closed loop until `done`: their latencies, sorted.
async fn g1_searches(
    state: &AppState,
    searchers: usize,
    cached: bool,
    done: Arc<std::sync::atomic::AtomicBool>,
) -> Vec<u64> {
    let mut handles = Vec::with_capacity(searchers);
    for sid in 0..searchers {
        let (state, done) = (state.clone(), Arc::clone(&done));
        handles.push(tokio::spawn(async move {
            let queries = g1_queries();
            let mut lats = Vec::new();
            let mut q = sid;
            while !done.load(std::sync::atomic::Ordering::Acquire) {
                let body = queries[q % queries.len()].clone();
                q += 1;
                let t0 = Instant::now();
                g1_search(&state, body, cached).await;
                lats.push(t0.elapsed().as_nanos() as u64);
            }
            lats
        }));
    }
    let mut lats = Vec::new();
    for handle in handles {
        lats.extend(handle.await.expect("g1 searcher"));
    }
    lats.sort_unstable();
    lats
}

/// Write a document, search for it until it is found, and again: the lags.
async fn g1_visibility(state: AppState, done: Arc<std::sync::atomic::AtomicBool>) -> Vec<u64> {
    let mut lags = Vec::new();
    while !done.load(std::sync::atomic::Ordering::Acquire) {
        let uid = format!("probe-{}", lags.len());
        let body = format!(
            "{{\"index\":{{\"_index\":\"{INDEX_NAME}\",\"_id\":\"{uid}\"}}}}\n{{\"UID\":\"{uid}\"}}\n"
        );
        let resp = bulk_state_handler(State(state.clone()), RawQuery(None), body)
            .await
            .into_response();
        assert!(resp.status().is_success());
        let written = Instant::now();
        let query = serde_json::json!({"query":{"term":{"UID":uid}},"size":1}).to_string();
        while !g1_search(&state, query.clone(), false)
            .await
            .contains(&format!("\"_id\":\"{uid}\""))
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        lags.push(written.elapsed().as_nanos() as u64);
        tokio::time::sleep(PROBE_PAUSE).await;
    }
    lags.sort_unstable();
    lags
}

/// Load `batches` with `writers` tasks beside `searchers`, a 1 Hz poll of the
/// statistics, and visibility probes when there are searchers.
async fn g1_load(
    cfg: &Config,
    batches: Arc<Vec<String>>,
    docs: usize,
    expected_count: usize,
    writers: usize,
    searchers: usize,
) -> MixedLoad {
    let (state, dir) = open_bench_state(cfg, "g1", INDEX_NAME).await;
    AppState::reset_bulk_perf_counters();
    let cached = !cfg.no_request_cache;
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let next_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cpu_before = process_cpu_s();
    let started = Instant::now();

    let search_handle = tokio::spawn({
        let (state, done) = (state.clone(), Arc::clone(&done));
        async move { g1_searches(&state, searchers, cached, done).await }
    });
    let probe_handle =
        (searchers > 0).then(|| tokio::spawn(g1_visibility(state.clone(), Arc::clone(&done))));

    let stats_state = state.clone();
    let stats_done = Arc::clone(&done);
    let stats_handle = tokio::spawn(async move {
        let mut polls = 0u64;
        while !stats_done.load(std::sync::atomic::Ordering::Acquire) {
            let _ = surch_api::stats::stats_handler(
                State(stats_state.clone()),
                axum::extract::Query(surch_api::stats::StatsParams {
                    index: Some(INDEX_NAME.to_owned()),
                }),
            )
            .await;
            polls += 1;
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        polls
    });

    let mut writer_handles = Vec::with_capacity(writers);
    for _ in 0..writers {
        let state = state.clone();
        let batches = Arc::clone(&batches);
        let next_idx = Arc::clone(&next_idx);
        writer_handles.push(tokio::spawn(async move {
            let mut lats = Vec::new();
            loop {
                let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if idx >= batches.len() {
                    break;
                }
                let body = batches[idx].clone();
                let t0 = Instant::now();
                let resp = bulk_state_handler(State(state.clone()), RawQuery(None), body)
                    .await
                    .into_response();
                assert!(resp.status().is_success());
                lats.push(t0.elapsed().as_nanos() as u64);
            }
            lats
        }));
    }

    let mut bulk = Vec::with_capacity(batches.len());
    for h in writer_handles {
        bulk.extend(h.await.expect("g1 writer"));
    }
    bulk.sort_unstable();
    let wall_s = started.elapsed().as_secs_f64();
    let cpu_s = (process_cpu_s() - cpu_before).max(0.0);
    done.store(true, std::sync::atomic::Ordering::Release);
    let search = search_handle.await.expect("g1 searchers");
    let lag = match probe_handle {
        Some(probes) => probes.await.expect("g1 probes"),
        None => Vec::new(),
    };
    let stats_polls = stats_handle.await.expect("g1 stats");
    let counters = AppState::bulk_perf_counters();
    AppState::reset_bulk_perf_counters();
    let count = exact_count(&state, cfg);
    assert_eq!(
        count,
        (expected_count + lag.len()) as u64,
        "G1 exact _count mismatch"
    );
    state.refresh_index(INDEX_NAME).expect("refresh after G1");
    let commit = commit_report();
    let mut idle = Vec::new();
    if searchers > 0 {
        state.wait_for_lanes(INDEX_NAME, std::time::Duration::from_secs(300));
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = Arc::clone(&done);
        tokio::spawn(async move {
            tokio::time::sleep(IDLE_SEARCHES).await;
            stop.store(true, std::sync::atomic::Ordering::Release);
        });
        idle = g1_searches(&state, searchers, cached, done).await;
    }
    drop(state);
    if let Some(d) = dir {
        let _ = std::fs::remove_dir_all(d);
    }
    MixedLoad {
        bulk_docs_per_s: docs as f64 / wall_s,
        wall_s,
        cpu_s,
        bulk,
        search,
        idle,
        lag,
        stats_polls,
        count,
        counters,
        commit,
    }
}

/// G1 — Mixed read/write: W writers + S searchers (term/match/prefix/fuzzy/agg)
/// + 1 Hz stats polling, against the same load without a searcher.
async fn run_g1(cfg: &Config) {
    let (docs, writers, searchers) = match cfg.scale {
        ScaleChoice::Smoke => (20_000usize, 2usize, 2usize),
        ScaleChoice::Full => (
            cfg.full_docs(500_000),
            *cfg.writers.last().unwrap_or(&16),
            cfg.searchers.unwrap_or(16),
        ),
    };
    let (batches, expected_count) = build_batches(docs, cfg.batch_size, 10, cfg.mapping);
    let batches = Arc::new(batches);
    let alone = g1_load(cfg, Arc::clone(&batches), docs, expected_count, writers, 0).await;
    let mixed = g1_load(cfg, batches, docs, expected_count, writers, searchers).await;
    let ratio = |a: f64, b: f64| (a / b.max(f64::MIN_POSITIVE) * 1_000.0).round() / 1_000.0;
    let counters = &mixed.counters;

    println!(
        "{}",
        serde_json::json!({
            "mode": "G1",
            "scale": match cfg.scale { ScaleChoice::Smoke => "smoke", ScaleChoice::Full => "full" },
            "docs": docs,
            "writers": writers,
            "searchers": searchers,
            "refresh_interval": cfg.refresh_interval,
            "request_cache": !cfg.no_request_cache,
            "bulk_docs_per_s": mixed.bulk_docs_per_s.round(),
            "bulk_alone_docs_per_s": alone.bulk_docs_per_s.round(),
            "bulk_ratio": ratio(mixed.bulk_docs_per_s, alone.bulk_docs_per_s),
            "bulk_p50_ms": percentile_ms(&mixed.bulk, 0.50),
            "bulk_p95_ms": percentile_ms(&mixed.bulk, 0.95),
            "bulk_p99_ms": percentile_ms(&mixed.bulk, 0.99),
            "bulk_max_ms": percentile_ms(&mixed.bulk, 1.0),
            "search_queries": mixed.search.len(),
            "search_qps": (mixed.search.len() as f64 / mixed.wall_s).round(),
            "search_p50_ms": percentile_ms(&mixed.search, 0.50),
            "search_p95_ms": percentile_ms(&mixed.search, 0.95),
            "search_p99_ms": percentile_ms(&mixed.search, 0.99),
            "search_max_ms": percentile_ms(&mixed.search, 1.0),
            "idle_search_queries": mixed.idle.len(),
            "idle_search_p50_ms": percentile_ms(&mixed.idle, 0.50),
            "idle_search_p95_ms": percentile_ms(&mixed.idle, 0.95),
            "idle_search_max_ms": percentile_ms(&mixed.idle, 1.0),
            "search_p95_ratio": ratio(
                percentile_ms(&mixed.search, 0.95),
                percentile_ms(&mixed.idle, 0.95),
            ),
            "visibility_probes": mixed.lag.len(),
            "visibility_lag_p50_ms": percentile_ms(&mixed.lag, 0.50),
            "visibility_lag_p99_ms": percentile_ms(&mixed.lag, 0.99),
            "visibility_lag_max_ms": percentile_ms(&mixed.lag, 1.0),
            "stats_polls": mixed.stats_polls,
            "lkp95_ms": counters.write_lock_holds.percentile_ns(0.95) as f64 / 1_000_000.0,
            "publish": publish_report(counters),
            "commit": mixed.commit,
            "wall_s": mixed.wall_s,
            "cpu_s": mixed.cpu_s,
            "peak_rss_kib": read_proc_status_u64("VmHWM:"),
            "count": mixed.count,
        })
    );
}

/// G2 — Update-heavy: partial `_update` and overwrites over a fixed id set (50% and 100%).
async fn run_g2(cfg: &Config) {
    let (id_set_size, total_ops, writers) = match cfg.scale {
        ScaleChoice::Smoke if cfg.id_set.is_some() => (
            cfg.id_set.unwrap_or_default(),
            cfg.docs,
            *cfg.writers.last().unwrap_or(&30),
        ),
        ScaleChoice::Smoke => (2_000usize, 10_000usize, 4usize),
        ScaleChoice::Full => (
            50_000usize,
            cfg.docs.max(200_000),
            *cfg.writers.last().unwrap_or(&30),
        ),
    };

    for &partial_pct in &[50usize, 100usize] {
        let label = format!("g2-p{partial_pct}");
        let (state, dir) = open_bench_state(cfg, &label, INDEX_NAME).await;
        // Preload fixed id set.
        let (seed_batches, _) = build_batches(id_set_size, cfg.batch_size, 0, cfg.mapping);
        for b in seed_batches {
            let resp = bulk_state_handler(State(state.clone()), RawQuery(None), b)
                .await
                .into_response();
            assert!(resp.status().is_success());
        }

        // Build mixed partial _update / index-overwrite batches over [0, id_set_size).
        let num_batches = total_ops.div_ceil(cfg.batch_size);
        let mut rng = Rng(0x6200_0001 ^ partial_pct as u64);
        let mut batches = Vec::with_capacity(num_batches);
        for b in 0..num_batches {
            let start = b * cfg.batch_size;
            let end = (start + cfg.batch_size).min(total_ops);
            let mut body = String::with_capacity((end - start) * 260);
            for seq in start..end {
                let id_num = (rng.next_u64() as usize) % id_set_size;
                let uid = format!("syn-{id_num:09}");
                let is_partial = (rng.next_u64() % 100) < partial_pct as u64;
                if is_partial {
                    let age = 20 + (seq % 80);
                    body.push_str(&format!(
                        "{{\"update\":{{\"_index\":\"{INDEX_NAME}\",\"_id\":\"{uid}\"}}}}\n\
                         {{\"doc\":{{\"AGE_DECES\":{age},\"SOURCE_LINE\":{seq}}}}}\n"
                    ));
                } else {
                    body.push_str(&format!(
                        "{{\"index\":{{\"_index\":\"{INDEX_NAME}\",\"_id\":\"{uid}\"}}}}\n"
                    ));
                    body.push_str(&build_doc_json(seq, &uid, &mut rng, cfg.mapping));
                    body.push('\n');
                }
            }
            batches.push(body);
        }
        let batches = Arc::new(batches);
        AppState::reset_bulk_perf_counters();
        let next_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cpu_before = process_cpu_s();
        let started = Instant::now();
        let mut handles = Vec::with_capacity(writers);
        for _ in 0..writers {
            let state = state.clone();
            let batches = Arc::clone(&batches);
            let next_idx = Arc::clone(&next_idx);
            handles.push(tokio::spawn(async move {
                let mut lats = Vec::new();
                loop {
                    let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if idx >= batches.len() {
                        break;
                    }
                    let body = batches[idx].clone();
                    let t0 = Instant::now();
                    let resp = bulk_state_handler(State(state.clone()), RawQuery(None), body)
                        .await
                        .into_response();
                    assert!(resp.status().is_success());
                    lats.push(t0.elapsed().as_nanos() as u64);
                }
                lats
            }));
        }
        let mut all_lats = Vec::with_capacity(batches.len());
        for h in handles {
            all_lats.extend(h.await.expect("g2 writer"));
        }
        let wall_s = started.elapsed().as_secs_f64();
        let cpu_s = (process_cpu_s() - cpu_before).max(0.0);
        all_lats.sort_unstable();
        let count = exact_count(&state, cfg);
        assert_eq!(count, id_set_size as u64, "G2 exact _count mismatch");
        let counters = AppState::bulk_perf_counters();

        println!(
            "{}",
            serde_json::json!({
                "mode": "G2",
                "scale": match cfg.scale { ScaleChoice::Smoke => "smoke", ScaleChoice::Full => "full" },
                "partial_update_pct": partial_pct,
                "updates_redone": counters.updates_redone,
                "id_set_size": id_set_size,
                "ops": total_ops,
                "writers": writers,
                "docs_per_s": (total_ops as f64 / wall_s).round(),
                "p50_ms": percentile_ms(&all_lats, 0.50),
                "p95_ms": percentile_ms(&all_lats, 0.95),
                "p99_ms": percentile_ms(&all_lats, 0.99),
                "max_ms": percentile_ms(&all_lats, 1.0),
                "lkp50_ms": counters.write_lock_holds.percentile_ns(0.50) as f64 / 1_000_000.0,
                "lkp95_ms": counters.write_lock_holds.percentile_ns(0.95) as f64 / 1_000_000.0,
                "lkmax_ms": counters.write_lock_holds.max_ns as f64 / 1_000_000.0,
                "publish": publish_report(&counters),
                "flsh": counters.flush_firings,
                "dnsf": counters.densify_firings,
                "rebld": counters.rebuild_index_calls,
                "wall_s": wall_s,
                "cpu_s": cpu_s,
                "peak_rss_kib": read_proc_status_u64("VmHWM:"),
                "count": count,
            })
        );
        drop(state);
        if let Some(d) = dir {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

/// G3 — Delete-heavy: index, then interleaved deletes of 50%.
async fn run_g3(cfg: &Config) {
    let (seed_docs, mix_ops, writers) = match cfg.scale {
        ScaleChoice::Smoke => (10_000usize, 10_000usize, 4usize),
        ScaleChoice::Full => (
            cfg.docs.max(200_000),
            cfg.docs.max(200_000),
            *cfg.writers.last().unwrap_or(&30),
        ),
    };
    let (state, dir) = open_bench_state(cfg, "g3", INDEX_NAME).await;
    let (seed_batches, _) = build_batches(seed_docs, cfg.batch_size, 0, cfg.mapping);
    for b in seed_batches {
        let resp = bulk_state_handler(State(state.clone()), RawQuery(None), b)
            .await
            .into_response();
        assert!(resp.status().is_success());
    }

    let num_batches = mix_ops.div_ceil(cfg.batch_size);
    let mut rng = Rng(0x6300_0001);
    let mut batches = Vec::with_capacity(num_batches);
    let mut next_fresh = seed_docs;
    let mut del_cursor = 0usize;
    let mut deleted_unique = 0usize;
    for b in 0..num_batches {
        let start = b * cfg.batch_size;
        let end = (start + cfg.batch_size).min(mix_ops);
        let mut body = String::with_capacity((end - start) * 320);
        for local in 0..(end - start) {
            if local % 2 == 0 && del_cursor < seed_docs {
                let uid = format!("syn-{del_cursor:09}");
                del_cursor += 1;
                deleted_unique += 1;
                body.push_str(&format!(
                    "{{\"delete\":{{\"_index\":\"{INDEX_NAME}\",\"_id\":\"{uid}\"}}}}\n"
                ));
            } else {
                let seq = next_fresh;
                next_fresh += 1;
                let uid = format!("syn-{seq:09}");
                body.push_str(&format!(
                    "{{\"index\":{{\"_index\":\"{INDEX_NAME}\",\"_id\":\"{uid}\"}}}}\n"
                ));
                body.push_str(&build_doc_json(seq, &uid, &mut rng, cfg.mapping));
                body.push('\n');
            }
        }
        batches.push(body);
    }
    let expected_count = next_fresh - deleted_unique;
    let batches = Arc::new(batches);
    AppState::reset_bulk_perf_counters();
    let next_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cpu_before = process_cpu_s();
    let started = Instant::now();
    let mut handles = Vec::with_capacity(writers);
    for _ in 0..writers {
        let state = state.clone();
        let batches = Arc::clone(&batches);
        let next_idx = Arc::clone(&next_idx);
        handles.push(tokio::spawn(async move {
            let mut lats = Vec::new();
            loop {
                let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if idx >= batches.len() {
                    break;
                }
                let body = batches[idx].clone();
                let t0 = Instant::now();
                let resp = bulk_state_handler(State(state.clone()), RawQuery(None), body)
                    .await
                    .into_response();
                assert!(resp.status().is_success());
                lats.push(t0.elapsed().as_nanos() as u64);
            }
            lats
        }));
    }
    let mut all_lats = Vec::with_capacity(batches.len());
    for h in handles {
        all_lats.extend(h.await.expect("g3 writer"));
    }
    let wall_s = started.elapsed().as_secs_f64();
    let cpu_s = (process_cpu_s() - cpu_before).max(0.0);
    all_lats.sort_unstable();
    let count = exact_count(&state, cfg);
    assert_eq!(count, expected_count as u64, "G3 exact _count mismatch");

    println!(
        "{}",
        serde_json::json!({
            "mode": "G3",
            "scale": match cfg.scale { ScaleChoice::Smoke => "smoke", ScaleChoice::Full => "full" },
            "seed_docs": seed_docs,
            "ops": mix_ops,
            "writers": writers,
            "docs_per_s": (mix_ops as f64 / wall_s).round(),
            "p50_ms": percentile_ms(&all_lats, 0.50),
            "p95_ms": percentile_ms(&all_lats, 0.95),
            "p99_ms": percentile_ms(&all_lats, 0.99),
            "max_ms": percentile_ms(&all_lats, 1.0),
            "segment_count": state.index_segment_count(INDEX_NAME),
            "wall_s": wall_s,
            "cpu_s": cpu_s,
            "peak_rss_kib": read_proc_status_u64("VmHWM:"),
            "count": count,
        })
    );
    drop(state);
    if let Some(d) = dir {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// How long the indices of G4 stay idle before the second reading.
const G4_IDLE: Duration = Duration::from_secs(15);

/// Disk the files under `dir` take, reserved space included.
fn disk_kib(dir: &FsPath) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let size = |entry: std::fs::DirEntry| match entry.metadata() {
        Ok(metadata) if metadata.is_dir() => disk_kib(&entry.path()),
        Ok(metadata) => metadata.blocks() / 2,
        Err(_) => 0,
    };
    entries.flatten().map(size).sum()
}

/// Files the process has open. The bench stops if it cannot tell: a process at
/// its limit cannot list them, nor read its memory.
fn open_files() -> usize {
    let entries = std::fs::read_dir("/proc/self/fd").expect("list /proc/self/fd");
    // The listing has one open too.
    entries.count() - 1
}

/// G4 — Many small indices (1 000 indices full / 20 smoke), round-robin small batches.
async fn run_g4(cfg: &Config) {
    let (index_count, batches_per_index, batch_docs) = match cfg.scale {
        ScaleChoice::Smoke => (cfg.indices.unwrap_or(20), 4usize, 50usize),
        ScaleChoice::Full => (cfg.indices.unwrap_or(1_000), 4usize, 50usize),
    };
    let scenario_dir = cfg
        .data_dir
        .as_deref()
        .map(|root| prepare_scenario_dir(root, "g4"));
    surch_index::postings::set_spill_dir(scenario_dir.as_ref().map(|d| d.join("tmp")));
    let state = match &scenario_dir {
        Some(d) => AppState::open_with_data_dir(d).expect("open g4 dir"),
        None => AppState::default(),
    };
    let rss_before = read_proc_status_u64("VmRSS:");
    let threads_before = read_proc_status_u64("Threads:");

    for idx in 0..index_count {
        let name = format!("idx-{idx:04}");
        let resp = create_index_handler(
            State(state.clone()),
            Path(name),
            cfg.mapping.body(cfg.refresh_interval.as_deref()),
        )
        .await
        .into_response();
        assert!(resp.status().is_success(), "G4 create_index {idx} failed");
    }

    let total_docs = index_count * batches_per_index * batch_docs;
    let mut rng = Rng(0x6400_0001);
    let mut lats = Vec::with_capacity(index_count * batches_per_index);
    let cpu_before = process_cpu_s();
    let started = Instant::now();
    for round in 0..batches_per_index {
        for idx in 0..index_count {
            let name = format!("idx-{idx:04}");
            let mut body = String::with_capacity(batch_docs * 520);
            for local in 0..batch_docs {
                let seq = round * batch_docs + local;
                let uid = format!("syn-{seq:09}");
                body.push_str(&format!(
                    "{{\"index\":{{\"_index\":\"{name}\",\"_id\":\"{uid}\"}}}}\n"
                ));
                body.push_str(&build_doc_json(seq, &uid, &mut rng, cfg.mapping));
                body.push('\n');
            }
            let t0 = Instant::now();
            let resp = bulk_state_handler(State(state.clone()), RawQuery(None), body)
                .await
                .into_response();
            lats.push(t0.elapsed().as_nanos() as u64);
            assert!(resp.status().is_success());
            let answer = axum::body::to_bytes(resp.into_body(), usize::MAX);
            let answer = answer.await.expect("answer");
            let answer: serde_json::Value = serde_json::from_slice(&answer).expect("a bulk answer");
            assert_eq!(answer["errors"], false, "G4 {name}: refused documents");
        }
    }
    let wall_s = started.elapsed().as_secs_f64();
    let cpu_s = (process_cpu_s() - cpu_before).max(0.0);
    lats.sort_unstable();
    let files_after = open_files();
    let rss_after = read_proc_status_u64("VmRSS:");
    let threads_after = read_proc_status_u64("Threads:");
    let disk_after = scenario_dir.as_deref().map(disk_kib);
    // Lot M6: what the indices keep once nobody writes to them.
    tokio::time::sleep(G4_IDLE).await;
    let rss_idle = read_proc_status_u64("VmRSS:");
    let threads_idle = read_proc_status_u64("Threads:");
    let files_idle = open_files();
    for idx in 0..index_count {
        let count = state.count(&format!("idx-{idx:04}"));
        assert_eq!(
            count,
            (batches_per_index * batch_docs) as u64,
            "G4 idx-{idx:04}"
        );
    }
    let disk_idle = scenario_dir.as_deref().map(disk_kib);

    println!(
        "{}",
        serde_json::json!({
            "mode": "G4",
            "scale": match cfg.scale { ScaleChoice::Smoke => "smoke", ScaleChoice::Full => "full" },
            "indices": index_count,
            "batches_per_index": batches_per_index,
            "batch_docs": batch_docs,
            "total_docs": total_docs,
            "docs_per_s": (total_docs as f64 / wall_s).round(),
            "p50_ms": percentile_ms(&lats, 0.50),
            "p95_ms": percentile_ms(&lats, 0.95),
            "p99_ms": percentile_ms(&lats, 0.99),
            "max_ms": percentile_ms(&lats, 1.0),
            "rss_kib": rss_after,
            "rss_delta_kib": rss_after.saturating_sub(rss_before),
            "rss_per_index_kib": (rss_after.saturating_sub(rss_before)) as f64 / index_count.max(1) as f64,
            "threads_before": threads_before,
            "threads_after": threads_after,
            "disk_kib": disk_after,
            "idle_rss_kib": rss_idle,
            "idle_rss_per_index_kib": (rss_idle.saturating_sub(rss_before)) as f64 / index_count.max(1) as f64,
            "idle_threads": threads_idle,
            "open_files": files_after,
            "idle_open_files": files_idle,
            "idle_disk_kib": disk_idle,
            "wall_s": wall_s,
            "cpu_s": cpu_s,
            "peak_rss_kib": read_proc_status_u64("VmHWM:"),
        })
    );
    drop(state);
    if let Some(d) = scenario_dir {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// G5 — Auto-generated ids vs explicit ids.
async fn run_g5(cfg: &Config) {
    let (docs, writers) = match cfg.scale {
        ScaleChoice::Smoke => (10_000usize, 4usize),
        ScaleChoice::Full => (cfg.docs.max(200_000), *cfg.writers.last().unwrap_or(&30)),
    };
    let mut rates = [0.0f64; 2];
    for (slot, auto_id) in [false, true].into_iter().enumerate() {
        let label = if auto_id { "g5-auto" } else { "g5-explicit" };
        let (state, dir) = open_bench_state(cfg, label, INDEX_NAME).await;
        let num_batches = docs.div_ceil(cfg.batch_size);
        let mut rng = Rng(0x6500_0001);
        let mut batches = Vec::with_capacity(num_batches);
        for b in 0..num_batches {
            let start = b * cfg.batch_size;
            let end = (start + cfg.batch_size).min(docs);
            let mut body = String::with_capacity((end - start) * 520);
            for seq in start..end {
                let uid = format!("syn-{seq:09}");
                if auto_id {
                    body.push_str(&format!("{{\"index\":{{\"_index\":\"{INDEX_NAME}\"}}}}\n"));
                } else {
                    body.push_str(&format!(
                        "{{\"index\":{{\"_index\":\"{INDEX_NAME}\",\"_id\":\"{uid}\"}}}}\n"
                    ));
                }
                body.push_str(&build_doc_json(seq, &uid, &mut rng, cfg.mapping));
                body.push('\n');
            }
            batches.push(body);
        }
        let batches = Arc::new(batches);
        let next_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cpu_before = process_cpu_s();
        let started = Instant::now();
        let mut handles = Vec::with_capacity(writers);
        for _ in 0..writers {
            let state = state.clone();
            let batches = Arc::clone(&batches);
            let next_idx = Arc::clone(&next_idx);
            handles.push(tokio::spawn(async move {
                let mut lats = Vec::new();
                loop {
                    let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if idx >= batches.len() {
                        break;
                    }
                    let body = batches[idx].clone();
                    let t0 = Instant::now();
                    let resp = bulk_state_handler(State(state.clone()), RawQuery(None), body)
                        .await
                        .into_response();
                    assert!(resp.status().is_success());
                    lats.push(t0.elapsed().as_nanos() as u64);
                }
                lats
            }));
        }
        let mut all_lats = Vec::with_capacity(batches.len());
        for h in handles {
            all_lats.extend(h.await.expect("g5 writer"));
        }
        let wall_s = started.elapsed().as_secs_f64();
        let cpu_s = (process_cpu_s() - cpu_before).max(0.0);
        all_lats.sort_unstable();
        let docs_per_s = docs as f64 / wall_s;
        rates[slot] = docs_per_s;
        let count = exact_count(&state, cfg);
        assert_eq!(count, docs as u64, "G5 exact _count mismatch");

        println!(
            "{}",
            serde_json::json!({
                "mode": "G5",
                "scale": match cfg.scale { ScaleChoice::Smoke => "smoke", ScaleChoice::Full => "full" },
                "auto_id": auto_id,
                "docs": docs,
                "writers": writers,
                "docs_per_s": docs_per_s.round(),
                "p50_ms": percentile_ms(&all_lats, 0.50),
                "p95_ms": percentile_ms(&all_lats, 0.95),
                "p99_ms": percentile_ms(&all_lats, 0.99),
                "max_ms": percentile_ms(&all_lats, 1.0),
                "ratio_vs_explicit": if slot == 1 && rates[0] > 0.0 { rates[1] / rates[0] } else { 1.0 },
                "wall_s": wall_s,
                "cpu_s": cpu_s,
                "peak_rss_kib": read_proc_status_u64("VmHWM:"),
                "count": count,
            })
        );
        drop(state);
        if let Some(d) = dir {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

/// G6 — Single-document storm: 64 clients (8 smoke), PUT / GET / DELETE by id.
async fn run_g6(cfg: &Config) {
    let (clients, ops_per_client, id_space) = match cfg.scale {
        ScaleChoice::Smoke => (cfg.clients.unwrap_or(8), 200usize, 2_000usize),
        ScaleChoice::Full => (cfg.clients.unwrap_or(64), 1_000usize, 50_000usize),
    };
    let (state, dir) = open_bench_state(cfg, "g6", INDEX_NAME).await;
    // Seed a fraction of ids so GET/DELETE hit live docs immediately.
    let (seed_batches, _) = build_batches(id_space.min(5_000), cfg.batch_size, 0, cfg.mapping);
    for b in seed_batches {
        let resp = bulk_state_handler(State(state.clone()), RawQuery(None), b)
            .await
            .into_response();
        assert!(resp.status().is_success());
    }

    let cpu_before = process_cpu_s();
    let started = Instant::now();
    let mut handles = Vec::with_capacity(clients);
    for cid in 0..clients {
        let state = state.clone();
        let mapping = cfg.mapping;
        handles.push(tokio::spawn(async move {
            let mut rng = Rng(0x6600_0001 ^ cid as u64);
            let mut put_lats = Vec::new();
            let mut get_lats = Vec::new();
            let mut del_lats = Vec::new();
            for step in 0..ops_per_client {
                let id_num = (rng.next_u64() as usize) % id_space;
                let uid = format!("syn-{id_num:09}");
                let pick = rng.next_u64() % 100;
                if pick < 50 {
                    let body = build_doc_json(step, &uid, &mut rng, mapping);
                    let t0 = Instant::now();
                    let resp = surch_api::document::document_handler(
                        State(state.clone()),
                        Path((INDEX_NAME.to_owned(), uid)),
                        RawQuery(None),
                        body,
                    )
                    .await;
                    assert!(
                        resp.status().is_success(),
                        "G6 PUT failed: {}",
                        resp.status()
                    );
                    put_lats.push(t0.elapsed().as_nanos() as u64);
                } else if pick < 85 {
                    let t0 = Instant::now();
                    let resp = surch_api::document::get_document_handler(
                        State(state.clone()),
                        Path((INDEX_NAME.to_owned(), uid)),
                    )
                    .await
                    .into_response();
                    assert!(
                        resp.status().is_success() || resp.status().as_u16() == 404,
                        "G6 GET unexpected status: {}",
                        resp.status()
                    );
                    get_lats.push(t0.elapsed().as_nanos() as u64);
                } else {
                    let t0 = Instant::now();
                    let resp = surch_api::document::delete_document_handler(
                        State(state.clone()),
                        Path((INDEX_NAME.to_owned(), uid)),
                        RawQuery(None),
                    )
                    .await;
                    assert!(
                        resp.status().is_success() || resp.status().as_u16() == 404,
                        "G6 DELETE unexpected status: {}",
                        resp.status()
                    );
                    del_lats.push(t0.elapsed().as_nanos() as u64);
                }
            }
            (put_lats, get_lats, del_lats)
        }));
    }
    let mut put_all = Vec::new();
    let mut get_all = Vec::new();
    let mut del_all = Vec::new();
    for h in handles {
        let (p, g, d) = h.await.expect("g6 client");
        put_all.extend(p);
        get_all.extend(g);
        del_all.extend(d);
    }
    let wall_s = started.elapsed().as_secs_f64();
    let cpu_s = (process_cpu_s() - cpu_before).max(0.0);
    put_all.sort_unstable();
    get_all.sort_unstable();
    del_all.sort_unstable();
    let total_ops = put_all.len() + get_all.len() + del_all.len();

    println!(
        "{}",
        serde_json::json!({
            "mode": "G6",
            "scale": match cfg.scale { ScaleChoice::Smoke => "smoke", ScaleChoice::Full => "full" },
            "clients": clients,
            "total_ops": total_ops,
            "ops_per_s": (total_ops as f64 / wall_s).round(),
            "put": {"n": put_all.len(), "p50_ms": percentile_ms(&put_all, 0.50), "p99_ms": percentile_ms(&put_all, 0.99), "max_ms": percentile_ms(&put_all, 1.0)},
            "get": {"n": get_all.len(), "p50_ms": percentile_ms(&get_all, 0.50), "p99_ms": percentile_ms(&get_all, 0.99), "max_ms": percentile_ms(&get_all, 1.0)},
            "delete": {"n": del_all.len(), "p50_ms": percentile_ms(&del_all, 0.50), "p99_ms": percentile_ms(&del_all, 0.99), "max_ms": percentile_ms(&del_all, 1.0)},
            "wall_s": wall_s,
            "cpu_s": cpu_s,
            "peak_rss_kib": read_proc_status_u64("VmHWM:"),
        })
    );
    drop(state);
    if let Some(d) = dir {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// Minimal HTTP/1.1 POST helper over raw `tokio::net::TcpStream` (no extra deps).
async fn http_post(
    addr: std::net::SocketAddr,
    path: &str,
    content_type: &str,
    body: &str,
) -> std::io::Result<(u16, String)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).await?;
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await?;
    let text = String::from_utf8_lossy(&resp);
    let mut lines = text.splitn(2, "\r\n\r\n");
    let head = lines.next().unwrap_or("");
    let resp_body = lines.next().unwrap_or("").to_owned();
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    Ok((status, resp_body))
}

/// Client-timeout harness: real HTTP over loopback, configurable client timeout
/// (default 10 s), dataprep retry/drop semantics (max_tries = 3).
async fn run_http_timeout(cfg: &Config) {
    let (docs, writers, dup_permille) = match cfg.scale {
        ScaleChoice::Smoke => (10_000usize, 4usize, 10usize),
        ScaleChoice::Full => (
            cfg.full_docs(1_000_000),
            *cfg.writers.last().unwrap_or(&30),
            *cfg.dup_permilles.last().unwrap_or(&10),
        ),
    };
    let (batches, expected_count) = build_batches(docs, cfg.batch_size, dup_permille, cfg.mapping);
    let batches = Arc::new(batches);
    let (state, dir) = open_bench_state(cfg, "http-timeout", INDEX_NAME).await;
    let router = surch_api::app_router_with_state(surch_api::AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let timeout = std::time::Duration::from_millis(cfg.timeout_ms);
    let max_tries = cfg.max_tries.max(1);
    let next_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let retried = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let lost_batches = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let lost_docs = Arc::new(std::sync::atomic::AtomicU64::new(0));

    AppState::reset_bulk_perf_counters();
    let cpu_before = process_cpu_s();
    let started = Instant::now();
    let mut handles = Vec::with_capacity(writers);
    for _ in 0..writers {
        let batches = Arc::clone(&batches);
        let next_idx = Arc::clone(&next_idx);
        let retried = Arc::clone(&retried);
        let lost_batches = Arc::clone(&lost_batches);
        let lost_docs = Arc::clone(&lost_docs);
        handles.push(tokio::spawn(async move {
            let mut lats = Vec::new();
            let mut ends = Vec::new();
            loop {
                let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if idx >= batches.len() {
                    break;
                }
                let body = &batches[idx];
                let docs_in_batch = body.lines().count() / 2;
                let mut ok = false;
                for attempt in 0..max_tries {
                    if attempt > 0 {
                        retried.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    let t0 = Instant::now();
                    let res = tokio::time::timeout(
                        timeout,
                        http_post(addr, "/_bulk", "application/x-ndjson", body),
                    )
                    .await;
                    lats.push(t0.elapsed().as_nanos() as u64);
                    if let Ok(Ok((status, answer))) = res {
                        // A bulk past the queue is a 200 whose items are 429.
                        if (200..300).contains(&status) && !answer.contains("\"errors\":true") {
                            ok = true;
                            break;
                        }
                    }
                }
                if !ok {
                    lost_batches.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    lost_docs.fetch_add(docs_in_batch as u64, std::sync::atomic::Ordering::Relaxed);
                }
                ends.push(started.elapsed().as_secs_f64());
            }
            (lats, ends)
        }));
    }

    let mut all_lats = Vec::with_capacity(batches.len());
    let mut ends = Vec::with_capacity(batches.len());
    for h in handles {
        let (lats, writer_ends) = h.await.expect("http-timeout writer");
        all_lats.extend(lats);
        ends.extend(writer_ends);
    }
    let wall_s = started.elapsed().as_secs_f64();
    let thirds = docs_per_s_by_third(ends, cfg.batch_size);
    let counters = AppState::bulk_perf_counters();
    let segments_at_end = state.index_segment_count(INDEX_NAME);
    let cpu_s = (process_cpu_s() - cpu_before).max(0.0);
    all_lats.sort_unstable();

    AppState::reset_bulk_perf_counters();
    let t_ref = Instant::now();
    let (ref_status, _) = http_post(
        addr,
        &format!("/{INDEX_NAME}/_refresh"),
        "application/json",
        "",
    )
    .await
    .expect("http refresh");
    let refresh_s = t_ref.elapsed().as_secs_f64();
    let commit = commit_report();
    let refresh_publish = publish_report(&AppState::bulk_perf_counters());
    assert!(
        (200..300).contains(&ref_status),
        "refresh failed: {ref_status}"
    );

    let lost_b = lost_batches.load(std::sync::atomic::Ordering::Relaxed);
    let lost_d = lost_docs.load(std::sync::atomic::Ordering::Relaxed);
    let retried_b = retried.load(std::sync::atomic::Ordering::Relaxed);
    let final_count = exact_count(&state, cfg);
    if lost_b == 0 {
        assert_eq!(
            final_count, expected_count as u64,
            "http-timeout exact _count mismatch with 0 lost batches"
        );
    }
    // Time until no merge or fold runs or is due, from the end of the refresh.
    let t_settle = Instant::now();
    let settled = state.wait_for_lanes(INDEX_NAME, std::time::Duration::from_secs(300));
    let settle_s = t_settle.elapsed().as_secs_f64();
    let segments_settled = state.index_segment_count(INDEX_NAME);
    server.abort();
    let _ = server.await;
    let peak_rss_kib = read_proc_status_u64("VmHWM:");
    drop(state);
    let reopened = match &dir {
        Some(dir) => Some(reopen_and_write(dir, &batches[0]).await),
        None => None,
    };

    println!(
        "{}",
        serde_json::json!({
            "mode": "http-timeout",
            "scale": match cfg.scale { ScaleChoice::Smoke => "smoke", ScaleChoice::Full => "full" },
            "docs": docs,
            "writers": writers,
            "dup_permille": dup_permille,
            "timeout_ms": cfg.timeout_ms,
            "max_tries": max_tries,
            "docs_per_s": (docs as f64 / wall_s).round(),
            "p50_ms": percentile_ms(&all_lats, 0.50),
            "p95_ms": percentile_ms(&all_lats, 0.95),
            "p99_ms": percentile_ms(&all_lats, 0.99),
            "max_ms": percentile_ms(&all_lats, 1.0),
            "retried_batches": retried_b,
            "lost_batches": lost_b,
            "lost_docs": lost_d,
            "refresh_s": refresh_s,
            "commit": commit,
            "refresh_publish": refresh_publish,
            "wall_s": wall_s,
            "cpu_s": cpu_s,
            "docs_per_s_by_third": thirds,
            "publish": publish_report(&counters),
            "segments_at_end": segments_at_end,
            "segments_settled": segments_settled,
            "settled": settled,
            "settle_s": settle_s,
            "reopen_ms": reopened.map(|(open_ms, _)| open_ms),
            "first_write_ms": reopened.map(|(_, write_ms)| write_ms),
            "peak_rss_kib": peak_rss_kib,
            "count": final_count,
            "expected_count": expected_count,
            "verdict": if lost_b == 0 { "PASS" } else { "FAIL" },
        })
    );
    if let Some(d) = dir {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// Rate of each third of the batches, in the order they were answered, given
/// when each one was, in seconds.
fn docs_per_s_by_third(mut ends: Vec<f64>, batch_size: usize) -> Vec<f64> {
    ends.sort_unstable_by(f64::total_cmp);
    let third = ends.len() / 3;
    if third == 0 {
        return Vec::new();
    }
    let bounds = [
        0.0,
        ends[third - 1],
        ends[2 * third - 1],
        ends[3 * third - 1],
    ];
    let docs = (third * batch_size) as f64;
    bounds
        .windows(2)
        .map(|bounds| (docs / (bounds[1] - bounds[0])).round())
        .collect()
}

/// Milliseconds to open `dir` again, then to answer a first bulk.
async fn reopen_and_write(dir: &FsPath, batch: &str) -> (f64, f64) {
    let deadline = Instant::now() + std::time::Duration::from_secs(30);
    let (state, open_ms) = loop {
        let started = Instant::now();
        match AppState::open_with_data_dir(dir) {
            Ok(state) => break (state, started.elapsed().as_secs_f64() * 1_000.0),
            // The last request may still hold the state, and its lock.
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(error) => panic!("reopen {}: {error}", dir.display()),
        }
    };
    let started = Instant::now();
    let response = bulk_state_handler(State(state), RawQuery(None), batch.to_owned())
        .await
        .into_response();
    assert!(response.status().is_success(), "first write after a reopen");
    (open_ms, started.elapsed().as_secs_f64() * 1_000.0)
}

/// Read-after-write probe (M2 gate): seed an index (1 M docs full / 20 k smoke),
/// then run cycles of bulk 500 + immediate search, measuring read-after-write
/// search latency (which triggers delta publish) and publish-hold duration.
async fn run_raw(cfg: &Config) {
    let (seed_docs, cycles) = match cfg.scale {
        ScaleChoice::Smoke => (20_000usize, 10usize),
        ScaleChoice::Full => (cfg.full_docs(1_000_000), 20usize),
    };
    let (state, dir) = open_bench_state(cfg, "raw", INDEX_NAME).await;

    let seed_started = Instant::now();
    let (seed_batches, expected_seed) = build_batches(seed_docs, cfg.batch_size, 0, cfg.mapping);
    for b in seed_batches {
        let resp = bulk_state_handler(State(state.clone()), RawQuery(None), b)
            .await
            .into_response();
        assert!(
            resp.status().is_success(),
            "raw seed bulk failed: {}",
            resp.status()
        );
    }
    let seed_wall_s = seed_started.elapsed().as_secs_f64();

    let t_ref = Instant::now();
    state
        .refresh_index(INDEX_NAME)
        .expect("refresh after raw seed");
    let seed_refresh_ms = t_ref.elapsed().as_secs_f64() * 1_000.0;
    let seed_commit = commit_report();

    // Pre-build the delta 500-doc batches so generation time is outside the probe loop.
    let mut rng = Rng(0x5241_5700_0001);
    let mut probe_batches = Vec::with_capacity(cycles);
    let mut probe_uids = Vec::with_capacity(cycles);
    for cycle in 0..cycles {
        let mut body = String::with_capacity(cfg.batch_size * 520);
        let mut last_uid = String::new();
        for local in 0..cfg.batch_size {
            let seq = seed_docs + cycle * cfg.batch_size + local;
            let uid = format!("raw-{cycle:04}-{local:04}");
            body.push_str(&format!(
                "{{\"index\":{{\"_index\":\"{INDEX_NAME}\",\"_id\":\"{uid}\"}}}}\n"
            ));
            body.push_str(&build_doc_json(seq, &uid, &mut rng, cfg.mapping));
            body.push('\n');
            last_uid = uid;
        }
        probe_batches.push(body);
        probe_uids.push(last_uid);
    }

    let match_query = serde_json::json!({
        "query": { "match": { "NOM": "MARTIN" } },
        "size": 10
    })
    .to_string();

    AppState::reset_bulk_perf_counters();
    let mut bulk_lats = Vec::with_capacity(cycles);
    let mut raw_search_lats = Vec::with_capacity(cycles);
    let mut warm_search_lats = Vec::with_capacity(cycles);

    for (batch, check_uid) in probe_batches.into_iter().zip(probe_uids.into_iter()) {
        let t_bulk = Instant::now();
        let resp = bulk_state_handler(State(state.clone()), RawQuery(None), batch)
            .await
            .into_response();
        assert!(
            resp.status().is_success(),
            "raw probe bulk failed: {}",
            resp.status()
        );
        bulk_lats.push(t_bulk.elapsed().as_nanos() as u64);

        let t_raw = Instant::now();
        let search_resp = surch_api::search::search_handler(
            State(state.clone()),
            Path(INDEX_NAME.to_owned()),
            axum::extract::Query(std::collections::HashMap::new()),
            match_query.clone(),
        )
        .await
        .into_response();
        assert!(
            search_resp.status().is_success(),
            "raw probe search failed: {}",
            search_resp.status()
        );
        raw_search_lats.push(t_raw.elapsed().as_nanos() as u64);

        let uid_query = serde_json::json!({
            "query": { "term": { "UID": check_uid } },
            "size": 1
        })
        .to_string();
        let t_warm = Instant::now();
        let check_resp = surch_api::search::search_handler(
            State(state.clone()),
            Path(INDEX_NAME.to_owned()),
            axum::extract::Query(std::collections::HashMap::new()),
            uid_query,
        )
        .await
        .into_response();
        assert!(check_resp.status().is_success());
        warm_search_lats.push(t_warm.elapsed().as_nanos() as u64);
        let bytes = axum::body::to_bytes(check_resp.into_body(), 1024 * 1024)
            .await
            .expect("read check search body");
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).expect("json check body");
        let hits = parsed["hits"]["hits"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0);
        assert_eq!(
            hits, 1,
            "read-after-write search missed just-indexed uid {check_uid}"
        );
    }

    bulk_lats.sort_unstable();
    raw_search_lats.sort_unstable();
    warm_search_lats.sort_unstable();
    let counters = AppState::bulk_perf_counters();
    let expected_total = (expected_seed + cycles * cfg.batch_size) as u64;
    let count = exact_count(&state, cfg);
    assert_eq!(count, expected_total, "raw exact _count mismatch");

    println!(
        "{}",
        serde_json::json!({
            "mode": "raw",
            "scale": match cfg.scale { ScaleChoice::Smoke => "smoke", ScaleChoice::Full => "full" },
            "seed_docs": seed_docs,
            "batch_size": cfg.batch_size,
            "cycles": cycles,
            "seed_wall_s": seed_wall_s,
            "seed_refresh_ms": seed_refresh_ms,
            "seed_commit": seed_commit,
            "bulk_p50_ms": percentile_ms(&bulk_lats, 0.50),
            "bulk_p95_ms": percentile_ms(&bulk_lats, 0.95),
            "bulk_p99_ms": percentile_ms(&bulk_lats, 0.99),
            "bulk_max_ms": percentile_ms(&bulk_lats, 1.0),
            "search_raw_p50_ms": percentile_ms(&raw_search_lats, 0.50),
            "search_raw_p95_ms": percentile_ms(&raw_search_lats, 0.95),
            "search_raw_p99_ms": percentile_ms(&raw_search_lats, 0.99),
            "search_raw_max_ms": percentile_ms(&raw_search_lats, 1.0),
            "search_warm_p50_ms": percentile_ms(&warm_search_lats, 0.50),
            "search_warm_p99_ms": percentile_ms(&warm_search_lats, 0.99),
            "publishes": counters.publishes,
            "publishes_mean_ms": if counters.publishes > 0 {
                counters.publishes_ns as f64 / counters.publishes as f64 / 1_000_000.0
            } else {
                0.0
            },
            "publish": publish_report(&counters),
            "segment_count": state.index_segment_count(INDEX_NAME),
            "peak_rss_kib": read_proc_status_u64("VmHWM:"),
            "count": count,
        })
    );
    drop(state);
    if let Some(d) = dir {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let cfg = parse_args();
    match cfg.mode {
        BenchMode::Raw => {
            run_raw(&cfg).await;
            return;
        }
        BenchMode::G1 => {
            run_g1(&cfg).await;
            return;
        }
        BenchMode::G2 => {
            run_g2(&cfg).await;
            return;
        }
        BenchMode::G3 => {
            run_g3(&cfg).await;
            return;
        }
        BenchMode::G4 => {
            run_g4(&cfg).await;
            return;
        }
        BenchMode::G5 => {
            run_g5(&cfg).await;
            return;
        }
        BenchMode::G6 => {
            run_g6(&cfg).await;
            return;
        }
        BenchMode::HttpTimeout => {
            run_http_timeout(&cfg).await;
            return;
        }
        BenchMode::All => {
            run_g1(&cfg).await;
            run_g2(&cfg).await;
            run_g3(&cfg).await;
            run_g4(&cfg).await;
            run_g5(&cfg).await;
            run_g6(&cfg).await;
            run_http_timeout(&cfg).await;
            return;
        }
        BenchMode::Throughput => {}
    }

    println!(
        "bulk_bench: docs={} dup_docs={} batch_size={} writers={:?} dup_permilles={:?} data_dir={:?} mapping={}",
        cfg.docs,
        cfg.dup_docs.unwrap_or(cfg.docs),
        cfg.batch_size,
        cfg.writers,
        cfg.dup_permilles,
        cfg.data_dir,
        cfg.mapping.as_str()
    );
    print_env_report(cfg.data_dir.as_deref());
    println!(
        "{:>7} {:>6} {:>9} {:>9} {:>7} {:>7} {:>7} {:>6} {:>7} {:>5} {:>5} {:>5} {:>7} {:>7} {:>7}",
        "writers",
        "dup%",
        "count",
        "docs/s",
        "p50ms",
        "p95ms",
        "p99ms",
        "rebld",
        "rbldms",
        "publ",
        "flsh",
        "dnsf",
        "lkp50",
        "lkp95",
        "lkmax"
    );

    for &dup_permille in &cfg.dup_permilles {
        let total_docs = if dup_permille > 0 {
            cfg.dup_docs.unwrap_or(cfg.docs)
        } else {
            cfg.docs
        };
        let (batches, expected_count) =
            build_batches(total_docs, cfg.batch_size, dup_permille, cfg.mapping);
        let batches = Arc::new(batches);
        for &writers in &cfg.writers {
            run_scenario(
                writers,
                dup_permille,
                total_docs,
                expected_count,
                Arc::clone(&batches),
                &cfg,
            )
            .await;
        }
    }
}
