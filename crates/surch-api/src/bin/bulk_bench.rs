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
use std::time::Instant;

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
    fn body(self) -> &'static str {
        match self {
            Self::Real => MAPPING_REAL,
            Self::Dataprep => MAPPING_DATAPREP,
        }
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

#[derive(Clone, Debug)]
struct Config {
    docs: usize,
    dup_docs: Option<usize>,
    batch_size: usize,
    writers: Vec<usize>,
    dup_permilles: Vec<usize>,
    data_dir: Option<PathBuf>,
    mapping: MappingChoice,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            docs: 100_000,
            dup_docs: None,
            batch_size: 500,
            writers: vec![1, 8, 30],
            dup_permilles: vec![0, 100],
            data_dir: None,
            mapping: MappingChoice::default(),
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
            "--help" | "-h" => {
                println!(
                    "Usage: bulk_bench [--docs N] [--dup-docs N] [--batch-size B] [--writers 1,8,30] [--dup-pct 0,10 | --dup-permille 0,10] [--data-dir PATH] [--mapping real|dataprep]"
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
    data_dir: Option<&FsPath>,
    mapping: MappingChoice,
) {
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
        mapping.body().to_owned(),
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
    let final_count = state.count(INDEX_NAME);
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
        counters.terms_materializations,
        counters.flush_firings,
        counters.densify_firings,
        counters.write_lock_hold_percentile_ns(0.50) as f64 / 1_000_000.0,
        counters.write_lock_hold_percentile_ns(0.95) as f64 / 1_000_000.0,
        counters.write_lock_hold_max_ns as f64 / 1_000_000.0,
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

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let cfg = parse_args();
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
        "tmat",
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
                cfg.data_dir.as_deref(),
                cfg.mapping,
            )
            .await;
        }
    }
}
