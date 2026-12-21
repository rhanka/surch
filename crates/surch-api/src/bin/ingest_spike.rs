//! Throwaway M0 spike binary for concurrent writer generations (S1-S6).
//!
//! Reuses the real `analyze_document`, `PostingsBuilder`, `SpikeSlotBuilder`
//! (`merge_analyzed` + `seal_slots_for_spike`), `DocumentIndex::merge_segments_run`,
//! `SourceStore::append_block_doc`, and `merge_forward_fst`.
//!
//! Each sub-bench prints a single JSONL machine-readable line with `name`,
//! `params`, `docs_per_s`, `us_per_doc`, `wall_s`, `cpu_s`, and `peak_rss_kib`
//! (plus sub-bench-specific metrics).
//!
//! Use `--scale smoke` for quick verification or `--scale full` for the
//! 32-core host M0 go/no-go matrix.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{Path, State};
use axum::response::IntoResponse;
use fst::{Map, MapBuilder};
use rayon::prelude::*;
use serde_json::json;
use surch_api::index::create_index_handler;
use surch_api::state::spike_hooks::{merge_forward_fst, SpikeSourceStore};
use surch_api::state::AppState;
use surch_index::document_index::spike_hooks::{
    index_from_sealed_segments, merge_run_for_spike, seal_slots_for_spike,
    sealed_segment_doc_counts, SpikeSealedSegment, SpikeSlotBuilder,
};
use surch_index::document_index::{analyze_document, AnalyzedDocument};
use surch_index::mapping::IndexMapping;

const MAPPING_DATAPREP: &str =
    include_str!("../../../../tests/matchid_compat/deces/mapping_dataprep.json");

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scale {
    Smoke,
    Full,
}

impl Scale {
    fn as_str(self) -> &'static str {
        match self {
            Self::Smoke => "smoke",
            Self::Full => "full",
        }
    }
}

#[derive(Clone, Debug)]
struct Config {
    scale: Scale,
    subs: Vec<String>,
    data_dir: Option<PathBuf>,
    disk_enabled: bool,
    s4_gen_docs: Option<usize>,
    s4_cap_docs: Option<usize>,
    s6_docs: Option<usize>,
    s6_writers: Option<Vec<usize>>,
}

fn parse_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_csv_usize(raw: &str) -> Vec<usize> {
    raw.split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<usize>().expect("valid usize list"))
        .collect()
}

fn parse_args() -> Config {
    let mut cfg = Config {
        scale: Scale::Smoke,
        subs: vec![
            "S1".to_owned(),
            "S2".to_owned(),
            "S3".to_owned(),
            "S4".to_owned(),
            "S5".to_owned(),
            "S6".to_owned(),
        ],
        data_dir: None,
        disk_enabled: std::env::var("SURCH_POSTINGS_DISK")
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")),
        s4_gen_docs: None,
        s4_cap_docs: None,
        s6_docs: None,
        s6_writers: None,
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--scale" => {
                i += 1;
                cfg.scale = match args[i].as_str() {
                    "smoke" => Scale::Smoke,
                    "full" => Scale::Full,
                    other => panic!("unknown --scale {other} (expected smoke|full)"),
                };
            }
            "--sub" | "--subs" => {
                i += 1;
                cfg.subs = parse_csv(&args[i]);
            }
            "--data-dir" => {
                i += 1;
                cfg.data_dir = Some(PathBuf::from(&args[i]));
            }
            "--disk" => {
                i += 1;
                cfg.disk_enabled = matches!(args[i].as_str(), "1" | "true");
            }
            "--s4-gen-docs" => {
                i += 1;
                cfg.s4_gen_docs = Some(args[i].parse().expect("valid --s4-gen-docs"));
            }
            "--s4-cap-docs" => {
                i += 1;
                cfg.s4_cap_docs = Some(args[i].parse().expect("valid --s4-cap-docs"));
            }
            "--s6-docs" => {
                i += 1;
                cfg.s6_docs = Some(args[i].parse().expect("valid --s6-docs"));
            }
            "--s6-writers" => {
                i += 1;
                cfg.s6_writers = Some(parse_csv_usize(&args[i]));
            }
            "--help" | "-h" => {
                println!(
                    "Usage: ingest_spike [--scale smoke|full] [--sub S1,S2,S3,S4,S5,S6] [--data-dir PATH] [--disk 0|1] [--s4-gen-docs N] [--s4-cap-docs N] [--s6-docs N] [--s6-writers 1,8,30]"
                );
                std::process::exit(0);
            }
            other => panic!("unknown argument: {other}"),
        }
        i += 1;
    }
    cfg
}

#[derive(Clone)]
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

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e3779b97f4a7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

/// Format a 40-char lowercase hex hash-shaped id from a sorted 64-bit hash.
/// Sorting on the leading 64 bits yields strictly ascending keys with
/// realistic random prefix fanout while holding only 8 B/key during sorting.
#[inline]
fn format_hash_id(h: u64, buf: &mut [u8; 40]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let w0 = h;
    let w1 = splitmix64(h ^ 0xA5A5_5A5A_1234_5678);
    let w2 = splitmix64(h ^ 0x0F0F_F0F0_8765_4321) as u32;
    for i in 0..16 {
        buf[i] = HEX[((w0 >> (60 - i * 4)) & 0xf) as usize];
        buf[16 + i] = HEX[((w1 >> (60 - i * 4)) & 0xf) as usize];
    }
    for i in 0..8 {
        buf[32 + i] = HEX[((w2 >> (28 - i * 4)) & 0xf) as usize];
    }
}

/// Format a 36-char UUID-v4-shaped id from a sorted 64-bit hash.
#[inline]
fn format_uuid_id(h: u64, buf: &mut [u8; 36]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let w0 = h;
    let w1 = splitmix64(h ^ 0x517C_C1B7_2722_0A95);
    // Layout: 8-4-4-4-12
    let put_hex = |dst: &mut [u8], val: u64, digits: usize| {
        for i in 0..digits {
            dst[i] = HEX[((val >> ((digits - 1 - i) * 4)) & 0xf) as usize];
        }
    };
    put_hex(&mut buf[0..8], w0 >> 32, 8);
    buf[8] = b'-';
    put_hex(&mut buf[9..13], (w0 >> 16) & 0xffff, 4);
    buf[13] = b'-';
    buf[14] = b'4';
    put_hex(&mut buf[15..18], (w0 >> 4) & 0x0fff, 3);
    buf[18] = b'-';
    buf[19] = b'a';
    put_hex(&mut buf[20..23], (w1 >> 48) & 0x0fff, 3);
    buf[23] = b'-';
    put_hex(&mut buf[24..36], w1 & 0x0000_ffff_ffff_ffff, 12);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdKind {
    Hash,
    Uuid,
}

impl IdKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Hash => "hash",
            Self::Uuid => "uuid",
        }
    }
}

/// Build an in-memory `fst::Map` of `count` strictly ascending random keys
/// (hash-shaped or UUID-shaped) with minimal transient RAM (~8 B/key sort buffer).
fn build_id_fst(count: usize, kind: IdKind, seed: u64) -> Map<Vec<u8>> {
    let mut keys: Vec<u64> = (0..count as u64).map(|i| splitmix64(i ^ seed)).collect();
    keys.sort_unstable();
    keys.dedup();
    // Guarantee exact `count` keys even in the astronomically unlikely collision case.
    let mut extra = count as u64;
    while keys.len() < count {
        let k = splitmix64(extra ^ seed ^ 0xDEAD_BEEF);
        extra += 1;
        if let Err(pos) = keys.binary_search(&k) {
            keys.insert(pos, k);
        }
    }

    let mut builder = MapBuilder::memory();
    let mut hbuf = [0u8; 40];
    let mut ubuf = [0u8; 36];
    for (doc_id, h) in keys.into_iter().enumerate() {
        let key_bytes: &[u8] = match kind {
            IdKind::Hash => {
                format_hash_id(h, &mut hbuf);
                &hbuf
            }
            IdKind::Uuid => {
                format_uuid_id(h, &mut ubuf);
                &ubuf
            }
        };
        builder
            .insert(key_bytes, doc_id as u64)
            .expect("sorted keys insert into fst::MapBuilder");
    }
    let bytes = builder.into_inner().expect("in-memory fst finish");
    Map::new(bytes).expect("valid fst::Map")
}

/// Process CPU time (user + sys) in seconds.
/// Read from `/proc/self/stat` (fields 14 utime + 15 stime in clock ticks)
/// to avoid `unsafe` under `#![deny(unsafe_code)]`.
#[cfg(target_os = "linux")]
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
    // USER_HZ is 100 on Linux x86_64/aarch64.
    (utime + stime) / 100.0
}

#[cfg(not(target_os = "linux"))]
fn process_cpu_s() -> f64 {
    0.0
}

fn read_proc_status_kib(key: &str) -> u64 {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            if let Some(val) = rest.split_whitespace().next() {
                return val.parse().unwrap_or(0);
            }
        }
    }
    0
}

fn peak_rss_kib() -> u64 {
    read_proc_status_kib("VmHWM:")
}

fn current_rss_kib() -> u64 {
    read_proc_status_kib("VmRSS:")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn percentile_us(sorted_ns: &[u64], pct: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (((sorted_ns.len() - 1) as f64) * pct).round() as usize;
    sorted_ns[idx.min(sorted_ns.len() - 1)] as f64 / 1_000.0
}

fn emit_line(mut obj: serde_json::Map<String, serde_json::Value>) {
    obj.entry("peak_rss_kib".to_owned())
        .or_insert_with(|| json!(peak_rss_kib()));
    println!("{}", serde_json::Value::Object(obj));
}

async fn load_dataprep_mapping() -> IndexMapping {
    let state = AppState::default();
    let resp = create_index_handler(
        State(state.clone()),
        Path("deces".to_owned()),
        MAPPING_DATAPREP.to_owned(),
    )
    .await
    .into_response();
    assert!(resp.status().is_success(), "create_index failed");
    state.index_mapping("deces").expect("mapping present")
}

/// Generate synthetic dataprep-shaped `(field, value)` pairs and JSON bytes.
fn make_synthetic_doc(seq: usize, rng: &mut Rng) -> (String, Vec<(String, String)>, Vec<u8>) {
    let uid = format!("syn-{seq:09}");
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

    let fields = vec![
        ("UID".to_owned(), uid.clone()),
        ("SOURCE".to_owned(), "synthetic".to_owned()),
        ("SOURCE_LINE".to_owned(), seq.to_string()),
        ("NOM".to_owned(), nom.to_owned()),
        ("PRENOM".to_owned(), p1.to_owned()),
        ("PRENOMS".to_owned(), p1.to_owned()),
        ("PRENOMS".to_owned(), p2.to_owned()),
        ("PRENOM_NOM".to_owned(), format!("{p1} {nom}")),
        ("PRENOMS_NOM".to_owned(), format!("{p1} {p2} {nom}")),
        ("SEXE".to_owned(), sexe.to_owned()),
        ("DATE_NAISSANCE".to_owned(), date_n.clone()),
        ("DATE_NAISSANCE_NORM".to_owned(), date_n),
        ("COMMUNE_NAISSANCE".to_owned(), cn.to_owned()),
        ("CODE_INSEE_NAISSANCE".to_owned(), insee_n.to_owned()),
        ("CODE_POSTAL_NAISSANCE".to_owned(), cp_n.to_owned()),
        ("DEPARTEMENT_NAISSANCE".to_owned(), dept_n.to_owned()),
        ("PAYS_NAISSANCE".to_owned(), "FRANCE".to_owned()),
        ("DATE_DECES".to_owned(), date_d.clone()),
        ("DATE_DECES_NORM".to_owned(), date_d),
        ("AGE_DECES".to_owned(), age.to_string()),
        ("COMMUNE_DECES".to_owned(), cd.to_owned()),
        ("CODE_INSEE_DECES".to_owned(), insee_d.to_owned()),
        ("CODE_POSTAL_DECES".to_owned(), cp_d.to_owned()),
        ("DEPARTEMENT_DECES".to_owned(), dept_d.to_owned()),
        ("PAYS_DECES".to_owned(), "FRANCE".to_owned()),
        (
            "CODE_INSEE_NAISSANCE_HISTORIQUE".to_owned(),
            insee_n.to_owned(),
        ),
        (
            "GEOPOINT_NAISSANCE".to_owned(),
            format!("{lat_n:.2},{lon_n:.2}"),
        ),
        ("CODE_INSEE_DECES_HISTORIQUE".to_owned(), insee_d.to_owned()),
        (
            "GEOPOINT_DECES".to_owned(),
            format!("{lat_d:.2},{lon_d:.2}"),
        ),
    ];

    let raw = format!(
        "{{\"UID\":\"{uid}\",\"SOURCE\":\"synthetic\",\"SOURCE_LINE\":{seq},\
         \"NOM\":\"{nom}\",\"PRENOM\":\"{p1}\",\"PRENOMS\":[\"{p1}\",\"{p2}\"],\
         \"PRENOM_NOM\":\"{p1} {nom}\",\"PRENOMS_NOM\":\"{p1} {p2} {nom}\",\
         \"SEXE\":\"{sexe}\",\"COMMUNE_NAISSANCE\":\"{cn}\",\"AGE_DECES\":{age},\
         \"COMMUNE_DECES\":\"{cd}\",\"PAYS_NAISSANCE\":\"FRANCE\",\"PAYS_DECES\":\"FRANCE\"}}"
    )
    .into_bytes();

    (uid, fields, raw)
}

#[allow(dead_code)]
struct SpikeOpLogEntry {
    doc_id: u32,
    seq_no: u64,
    old_doc: Option<u32>,
    version: u64,
    now_ms: u64,
}

struct S1Sequencer {
    next_doc_id: u32,
    next_seq_no: u64,
    dense_epoch: u64,
    current_layer: HashMap<Arc<str>, u32>,
    source: SpikeSourceStore,
    op_log: Vec<SpikeOpLogEntry>,
    tombstones: Vec<u32>,
}

/// S1 — sequencer-only loop (resolve + mint + source append + op log) on
/// 1 M / 10 M / 29 M preloaded hash-shaped ids, 1 / 8 / 30 threads, with and
/// without FST pre-resolution.
fn run_s1(cfg: &Config) {
    let (preload_sizes, thread_counts, ops_per_run) = match cfg.scale {
        Scale::Smoke => (vec![10_000usize, 50_000], vec![1usize, 4], 10_000usize),
        Scale::Full => (
            vec![1_000_000usize, 10_000_000, 29_000_000],
            vec![1usize, 8, 30],
            200_000usize,
        ),
    };
    let batch_size = 500usize;
    let payload = vec![b'x'; 360];

    for &preload in &preload_sizes {
        let t_build = Instant::now();
        let fst = Arc::new(build_id_fst(preload, IdKind::Hash, 0x1111_2222_3333_4444));
        let fst_bytes = fst.as_fst().size();
        let build_s = t_build.elapsed().as_secs_f64();

        for &threads in &thread_counts {
            for &pre_resolve in &[false, true] {
                let seq = Arc::new(Mutex::new(S1Sequencer {
                    next_doc_id: preload as u32,
                    next_seq_no: preload as u64,
                    dense_epoch: 1,
                    current_layer: HashMap::with_capacity(ops_per_run),
                    source: SpikeSourceStore::new(),
                    op_log: Vec::with_capacity(ops_per_run),
                    tombstones: Vec::new(),
                }));
                let total_batches = ops_per_run.div_ceil(batch_size);
                let next_batch = Arc::new(std::sync::atomic::AtomicUsize::new(0));

                let cpu_before = process_cpu_s();
                let t0 = Instant::now();
                let mut hold_ns_all = Vec::with_capacity(total_batches);

                std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(threads);
                    for tid in 0..threads {
                        let fst = Arc::clone(&fst);
                        let seq = Arc::clone(&seq);
                        let next_batch = Arc::clone(&next_batch);
                        let payload = &payload;
                        handles.push(scope.spawn(move || {
                            let mut hbuf = [0u8; 40];
                            let mut batch_ids: Vec<Arc<str>> = Vec::with_capacity(batch_size);
                            let mut preresolved: Vec<(u64, Option<u32>)> =
                                Vec::with_capacity(batch_size);
                            let mut holds = Vec::new();
                            let mut rng = Rng(0xA000_0000_0001 ^ tid as u64);

                            loop {
                                let b =
                                    next_batch.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                if b >= total_batches {
                                    break;
                                }
                                let start = b * batch_size;
                                let end = (start + batch_size).min(ops_per_run);
                                batch_ids.clear();
                                preresolved.clear();
                                for i in start..end {
                                    let is_dup = (rng.next_u64() % 1000) < 10 && i > 0;
                                    let key_h = if is_dup {
                                        // Duplicate of a recently written fresh id.
                                        splitmix64(
                                            (rng.next_u64() % i as u64) ^ 0x9999_8888_7777_6666,
                                        )
                                    } else {
                                        // Fresh hash-shaped id guaranteed outside preload seed.
                                        splitmix64((i as u64) ^ 0x9999_8888_7777_6666)
                                    };
                                    format_hash_id(key_h, &mut hbuf);
                                    let id_str = std::str::from_utf8(&hbuf).expect("ascii hex");
                                    batch_ids.push(Arc::from(id_str));
                                    if pre_resolve {
                                        let found = fst.get(key_h_bytes(&hbuf)).map(|v| v as u32);
                                        preresolved.push((1, found));
                                    }
                                }

                                let th0 = Instant::now();
                                let mut guard = seq.lock().expect("sequencer lock");
                                let ts = now_ms();
                                let epoch = guard.dense_epoch;
                                for (idx, id) in batch_ids.drain(..).enumerate() {
                                    let old = match guard.current_layer.get(&id).copied() {
                                        Some(d) => Some(d),
                                        None if pre_resolve && preresolved[idx].0 == epoch => {
                                            preresolved[idx].1
                                        }
                                        None => fst.get(id.as_bytes()).map(|v| v as u32),
                                    };
                                    let doc_id = guard.next_doc_id;
                                    guard.next_doc_id += 1;
                                    let seq_no = guard.next_seq_no;
                                    guard.next_seq_no += 1;
                                    let version = if let Some(old_doc) = old {
                                        guard.tombstones.push(old_doc);
                                        2
                                    } else {
                                        1
                                    };
                                    guard.source.append_block_doc(payload);
                                    guard.current_layer.insert(id, doc_id);
                                    guard.op_log.push(SpikeOpLogEntry {
                                        doc_id,
                                        seq_no,
                                        old_doc: old,
                                        version,
                                        now_ms: ts,
                                    });
                                }
                                holds.push(th0.elapsed().as_nanos() as u64);
                            }
                            holds
                        }));
                    }
                    for h in handles {
                        hold_ns_all.extend(h.join().expect("s1 worker"));
                    }
                });

                let wall_s = t0.elapsed().as_secs_f64();
                let cpu_s = (process_cpu_s() - cpu_before).max(0.0);
                hold_ns_all.sort_unstable();
                let docs_per_s = ops_per_run as f64 / wall_s;
                let us_per_doc = wall_s * 1_000_000.0 / ops_per_run as f64;

                let mut obj = serde_json::Map::new();
                obj.insert("name".to_owned(), json!("S1"));
                obj.insert("scale".to_owned(), json!(cfg.scale.as_str()));
                obj.insert(
                    "params".to_owned(),
                    json!({
                        "preload_ids": preload,
                        "threads": threads,
                        "pre_resolve": pre_resolve,
                        "ops": ops_per_run,
                        "batch_size": batch_size,
                        "fst_bytes": fst_bytes,
                        "fst_build_s": (build_s * 1000.0).round() / 1000.0,
                    }),
                );
                obj.insert("docs_per_s".to_owned(), json!(docs_per_s.round()));
                obj.insert(
                    "us_per_doc".to_owned(),
                    json!((us_per_doc * 1000.0).round() / 1000.0),
                );
                obj.insert(
                    "wall_s".to_owned(),
                    json!((wall_s * 10000.0).round() / 10000.0),
                );
                obj.insert("cpu_s".to_owned(), json!((cpu_s * 1000.0).round() / 1000.0));
                obj.insert(
                    "batch_hold_p50_us".to_owned(),
                    json!(percentile_us(&hold_ns_all, 0.50)),
                );
                obj.insert(
                    "batch_hold_p99_us".to_owned(),
                    json!(percentile_us(&hold_ns_all, 0.99)),
                );
                obj.insert(
                    "batch_hold_max_us".to_owned(),
                    json!(percentile_us(&hold_ns_all, 1.0)),
                );
                emit_line(obj);
            }
        }
    }
}

#[inline]
fn key_h_bytes(buf: &[u8; 40]) -> &[u8] {
    buf
}

fn preanalyze_corpus(mapping: &IndexMapping, count: usize) -> Vec<AnalyzedDocument> {
    (0..count)
        .into_par_iter()
        .map(|i| {
            let mut rng = Rng(0xD3C3_5EED_0000_0001 ^ i as u64);
            let (_, fields, _) = make_synthetic_doc(i, &mut rng);
            analyze_document(&fields, mapping).expect("analyze synthetic doc")
        })
        .collect()
}

/// S2 — slot insertion scaling for P in {1, 2, 4, 8}.
fn run_s2(cfg: &Config, mapping: &IndexMapping) {
    let docs_total = match cfg.scale {
        Scale::Smoke => 20_000usize,
        Scale::Full => 400_000usize,
    };
    let batch_size = 500usize;
    let corpus_size = docs_total.min(50_000);
    let corpus = preanalyze_corpus(mapping, corpus_size);
    let corpus = Arc::new(corpus);

    for &p in &[1usize, 2, 4, 8] {
        let total_batches = docs_total.div_ceil(batch_size);
        let next_batch = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rss_before = current_rss_kib();
        let cpu_before = process_cpu_s();
        let t0 = Instant::now();

        let slots: Vec<SpikeSlotBuilder> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(p);
            for _ in 0..p {
                let corpus = Arc::clone(&corpus);
                let next_batch = Arc::clone(&next_batch);
                handles.push(scope.spawn(move || {
                    let mut slot = SpikeSlotBuilder::new();
                    loop {
                        let b = next_batch.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if b >= total_batches {
                            break;
                        }
                        let start = b * batch_size;
                        let end = (start + batch_size).min(docs_total);
                        for doc_id in start..end {
                            let analyzed = corpus[doc_id % corpus.len()].clone();
                            slot.merge_analyzed(doc_id as u32, doc_id as u32, analyzed)
                                .expect("slot merge_analyzed");
                        }
                    }
                    slot
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().expect("s2 worker"))
                .collect()
        });

        let wall_s = t0.elapsed().as_secs_f64();
        let cpu_s = (process_cpu_s() - cpu_before).max(0.0);
        let rss_after = current_rss_kib();
        let builder_bytes: u64 = slots.iter().map(SpikeSlotBuilder::memory_bytes).sum();
        let sum_slot_terms: usize = slots.iter().map(SpikeSlotBuilder::term_count).sum();
        // Seal (untimed) to measure exact unique_terms for term-key duplication factor.
        let sealed = seal_slots_for_spike(slots, 0, docs_total as u32, false);
        let dup_factor = if sealed.unique_terms > 0 {
            sum_slot_terms as f64 / sealed.unique_terms as f64
        } else {
            1.0
        };

        let mut obj = serde_json::Map::new();
        obj.insert("name".to_owned(), json!("S2"));
        obj.insert("scale".to_owned(), json!(cfg.scale.as_str()));
        obj.insert(
            "params".to_owned(),
            json!({
                "slots": p,
                "docs": docs_total,
                "batch_size": batch_size,
            }),
        );
        obj.insert(
            "docs_per_s".to_owned(),
            json!((docs_total as f64 / wall_s).round()),
        );
        obj.insert(
            "us_per_doc".to_owned(),
            json!(((wall_s * 1_000_000.0 / docs_total as f64) * 1000.0).round() / 1000.0),
        );
        obj.insert(
            "wall_s".to_owned(),
            json!((wall_s * 10000.0).round() / 10000.0),
        );
        obj.insert("cpu_s".to_owned(), json!((cpu_s * 1000.0).round() / 1000.0));
        obj.insert("builder_bytes".to_owned(), json!(builder_bytes));
        obj.insert(
            "extra_rss_kib".to_owned(),
            json!(rss_after.saturating_sub(rss_before)),
        );
        obj.insert("unique_terms".to_owned(), json!(sealed.unique_terms));
        obj.insert("sum_slot_terms".to_owned(), json!(sum_slot_terms));
        obj.insert(
            "term_dup_factor".to_owned(),
            json!((dup_factor * 1000.0).round() / 1000.0),
        );
        emit_line(obj);
    }
}

/// S3 — seal throughput of one 256 MiB generation from P builders (smoke: 16 MiB).
fn run_s3(cfg: &Config, mapping: &IndexMapping) {
    let (target_bytes, p_values) = match cfg.scale {
        Scale::Smoke => (16u64 * 1024 * 1024, vec![1usize, 4]),
        Scale::Full => (256u64 * 1024 * 1024, vec![1usize, 4, 8]),
    };
    let corpus = Arc::new(preanalyze_corpus(mapping, 50_000));
    let batch_size = 500usize;

    for &p in &p_values {
        let mut slots: Vec<SpikeSlotBuilder> = (0..p).map(|_| SpikeSlotBuilder::new()).collect();
        let mut next_doc_id = 0u32;
        let mut total_bytes = 0u64;
        let mut batch_idx = 0usize;
        while total_bytes < target_bytes {
            let slot_idx = batch_idx % p;
            let before = slots[slot_idx].memory_bytes();
            for _ in 0..batch_size {
                let doc_id = next_doc_id;
                next_doc_id += 1;
                let analyzed = corpus[(doc_id as usize) % corpus.len()].clone();
                slots[slot_idx]
                    .merge_analyzed(doc_id, doc_id, analyzed)
                    .expect("s3 slot insert");
            }
            let after = slots[slot_idx].memory_bytes();
            total_bytes = total_bytes.saturating_add(after.saturating_sub(before));
            batch_idx += 1;
        }
        let doc_count = next_doc_id;

        let cpu_before = process_cpu_s();
        let t0 = Instant::now();
        let sealed = seal_slots_for_spike(slots, 0, doc_count, cfg.disk_enabled);
        let wall_s = t0.elapsed().as_secs_f64();
        let cpu_s = (process_cpu_s() - cpu_before).max(0.0);
        let dup_factor = if sealed.unique_terms > 0 {
            sealed.sum_slot_terms as f64 / sealed.unique_terms as f64
        } else {
            1.0
        };

        let mut obj = serde_json::Map::new();
        obj.insert("name".to_owned(), json!("S3"));
        obj.insert("scale".to_owned(), json!(cfg.scale.as_str()));
        obj.insert(
            "params".to_owned(),
            json!({
                "slots": p,
                "target_bytes": target_bytes,
                "actual_builder_bytes": total_bytes,
                "docs": doc_count,
                "disk_enabled": cfg.disk_enabled,
            }),
        );
        obj.insert(
            "docs_per_s".to_owned(),
            json!((doc_count as f64 / wall_s).round()),
        );
        obj.insert(
            "us_per_doc".to_owned(),
            json!(((wall_s * 1_000_000.0 / doc_count as f64) * 1000.0).round() / 1000.0),
        );
        obj.insert(
            "wall_s".to_owned(),
            json!((wall_s * 10000.0).round() / 10000.0),
        );
        obj.insert("cpu_s".to_owned(), json!((cpu_s * 1000.0).round() / 1000.0));
        obj.insert("unique_terms".to_owned(), json!(sealed.unique_terms));
        obj.insert("sum_slot_terms".to_owned(), json!(sealed.sum_slot_terms));
        obj.insert(
            "term_dup_factor".to_owned(),
            json!((dup_factor * 1000.0).round() / 1000.0),
        );
        emit_line(obj);
    }
}

fn build_sealed_segment(
    doc_base: u32,
    doc_count: u32,
    corpus: &[AnalyzedDocument],
    disk_enabled: bool,
) -> SpikeSealedSegment {
    let mut slot = SpikeSlotBuilder::new();
    for local in 0..doc_count {
        let global = doc_base + local;
        let analyzed = corpus[(global as usize) % corpus.len()].clone();
        slot.merge_analyzed(global, local, analyzed)
            .expect("s4 build slot");
    }
    seal_slots_for_spike(vec![slot], doc_base, doc_count, disk_enabled).segment
}

/// S4 — merge throughput: one fan-in-8 generation merge and one 7 M-cap merge
/// on one lane.
fn run_s4(cfg: &Config, mapping: &IndexMapping) {
    let (gen_docs, cap_total_docs) = match cfg.scale {
        Scale::Smoke => (
            cfg.s4_gen_docs.unwrap_or(2_000),
            cfg.s4_cap_docs.unwrap_or(40_000),
        ),
        Scale::Full => (
            cfg.s4_gen_docs.unwrap_or(250_000),
            cfg.s4_cap_docs.unwrap_or(7_000_000),
        ),
    };
    let fanin = 8usize;
    let corpus = Arc::new(preanalyze_corpus(mapping, 25_000));

    let cases = [
        ("fanin8_gen", gen_docs, fanin),
        ("cap_7m", (cap_total_docs / fanin).max(1), fanin),
    ];
    for (label, seg_docs, count) in cases {
        let total_docs = seg_docs * count;
        let segments: Vec<SpikeSealedSegment> = (0..count)
            .into_par_iter()
            .map(|i| {
                let doc_base = (i * seg_docs) as u32;
                build_sealed_segment(doc_base, seg_docs as u32, &corpus, cfg.disk_enabled)
            })
            .collect();
        let mut idx = index_from_sealed_segments(segments, cfg.disk_enabled);
        let before_counts = sealed_segment_doc_counts(&idx);
        let cpu_before = process_cpu_s();
        let t0 = Instant::now();
        let res = merge_run_for_spike(&mut idx, 0, count).expect("s4 merge_segments_run");
        let wall_s = t0.elapsed().as_secs_f64();
        let cpu_s = (process_cpu_s() - cpu_before).max(0.0);
        let after_counts = sealed_segment_doc_counts(&idx);

        let mut obj = serde_json::Map::new();
        obj.insert("name".to_owned(), json!("S4"));
        obj.insert("scale".to_owned(), json!(cfg.scale.as_str()));
        obj.insert(
            "params".to_owned(),
            json!({
                "case": label,
                "fanin": count,
                "seg_docs": seg_docs,
                "total_docs": total_docs,
                "disk_enabled": cfg.disk_enabled,
                "merged_range": [res.0, res.1],
                "segs_before": before_counts.len(),
                "segs_after": after_counts.len(),
            }),
        );
        obj.insert(
            "docs_per_s".to_owned(),
            json!((total_docs as f64 / wall_s).round()),
        );
        obj.insert(
            "us_per_doc".to_owned(),
            json!(((wall_s * 1_000_000.0 / total_docs as f64) * 1000.0).round() / 1000.0),
        );
        obj.insert(
            "wall_s".to_owned(),
            json!((wall_s * 10000.0).round() / 10000.0),
        );
        obj.insert("cpu_s".to_owned(), json!((cpu_s * 1000.0).round() / 1000.0));
        emit_line(obj);
    }
}

/// S5 — densify at full size: wall time and peak extra RSS of one
/// `merge_forward_fst` rebuild at 29 M hash ids (plus UUID ids as generic worst case).
fn run_s5(cfg: &Config) {
    let (base_count, tranche_count) = match cfg.scale {
        Scale::Smoke => (50_000usize, 5_000usize),
        Scale::Full => (29_000_000usize, 1_000_000usize),
    };
    let overwrite_count = (tranche_count / 200).max(1); // 0.5% overwrites

    for kind in [IdKind::Hash, IdKind::Uuid] {
        let t_build = Instant::now();
        let old_fst = build_id_fst(base_count, kind, 0x5555_6666_7777_8888);
        let old_bytes = old_fst.as_fst().size();
        let build_s = t_build.elapsed().as_secs_f64();

        // Prepare sorted tranche of new (uid, doc_id) entries, including overwrites.
        let mut new_hashes: Vec<u64> = (0..tranche_count as u64)
            .map(|i| splitmix64(i ^ 0xAAAA_BBBB_CCCC_DDDD))
            .collect();
        new_hashes.sort_unstable();
        new_hashes.dedup();
        let mut hbuf = [0u8; 40];
        let mut ubuf = [0u8; 36];
        let mut new_entries: Vec<(Arc<str>, u32)> = Vec::with_capacity(new_hashes.len());
        let mut deleted: HashSet<u32> = HashSet::with_capacity(overwrite_count);
        for (i, h) in new_hashes.into_iter().enumerate() {
            let s: &str = match kind {
                IdKind::Hash => {
                    format_hash_id(h, &mut hbuf);
                    std::str::from_utf8(&hbuf).expect("ascii")
                }
                IdKind::Uuid => {
                    format_uuid_id(h, &mut ubuf);
                    std::str::from_utf8(&ubuf).expect("ascii")
                }
            };
            new_entries.push((Arc::from(s), (base_count + i) as u32));
        }
        // Mark `overwrite_count` existing doc_ids as deleted so merge_forward_fst filters them.
        for i in 0..overwrite_count {
            deleted.insert((i * (base_count / overwrite_count).max(1)) as u32);
        }
        // Satisfy merge_forward_fst's debug_assert if any random key happens to collide with old.
        for (uid, _) in &new_entries {
            if let Some(old_doc_id) = old_fst.get(uid.as_bytes()) {
                deleted.insert(old_doc_id as u32);
            }
        }

        let rss_before = current_rss_kib();
        let cpu_before = process_cpu_s();
        let t0 = Instant::now();
        let merged = merge_forward_fst(Some(&old_fst), &new_entries, &deleted).expect("merged fst");
        let wall_s = t0.elapsed().as_secs_f64();
        let cpu_s = (process_cpu_s() - cpu_before).max(0.0);
        let rss_after = current_rss_kib();
        let new_bytes = merged.as_fst().size();
        let total_keys = base_count + new_entries.len();

        let mut obj = serde_json::Map::new();
        obj.insert("name".to_owned(), json!("S5"));
        obj.insert("scale".to_owned(), json!(cfg.scale.as_str()));
        obj.insert(
            "params".to_owned(),
            json!({
                "id_kind": kind.as_str(),
                "base_ids": base_count,
                "tranche_ids": new_entries.len(),
                "deleted_ids": deleted.len(),
                "old_fst_bytes": old_bytes,
                "new_fst_bytes": new_bytes,
                "old_build_s": (build_s * 1000.0).round() / 1000.0,
            }),
        );
        obj.insert(
            "docs_per_s".to_owned(),
            json!((new_entries.len() as f64 / wall_s).round()),
        );
        obj.insert(
            "us_per_doc".to_owned(),
            json!(((wall_s * 1_000_000.0 / total_keys as f64) * 1000.0).round() / 1000.0),
        );
        obj.insert(
            "wall_s".to_owned(),
            json!((wall_s * 10000.0).round() / 10000.0),
        );
        obj.insert("cpu_s".to_owned(), json!((cpu_s * 1000.0).round() / 1000.0));
        obj.insert("rss_before_kib".to_owned(), json!(rss_before));
        obj.insert("rss_after_kib".to_owned(), json!(rss_after));
        obj.insert(
            "extra_rss_kib".to_owned(),
            json!(rss_after.saturating_sub(rss_before)),
        );
        emit_line(obj);
    }
}

struct S6Sequencer {
    next_doc_id: u32,
    next_seq_no: u64,
    current_layer: HashMap<Arc<str>, u32>,
    frozen_layers: Vec<Arc<HashMap<Arc<str>, u32>>>,
    source: SpikeSourceStore,
    op_log_len: usize,
    tombstones: Vec<u32>,
    generation: u64,
}

struct S6Generation {
    doc_base: u32,
    doc_end: u32,
    slots: Vec<SpikeSlotBuilder>,
}

struct S6Writer {
    gate: RwLock<()>,
    seq: Mutex<S6Sequencer>,
    slots: Mutex<Vec<SpikeSlotBuilder>>,
    slot_free: Condvar,
    slots_checked_out: Mutex<usize>,
    max_slots: usize,
    active_bytes: std::sync::atomic::AtomicU64,
    flush_budget: u64,
    frozen: Mutex<VecDeque<S6Generation>>,
    frozen_cv: Condvar,
    max_frozen: usize,
    rotations: std::sync::atomic::AtomicU64,
    sealed_docs: std::sync::atomic::AtomicU64,
    disk_enabled: bool,
}

impl S6Writer {
    fn new(max_slots: usize, flush_budget: u64, disk_enabled: bool) -> Self {
        Self {
            gate: RwLock::new(()),
            seq: Mutex::new(S6Sequencer {
                next_doc_id: 0,
                next_seq_no: 0,
                current_layer: HashMap::new(),
                frozen_layers: Vec::new(),
                source: SpikeSourceStore::new(),
                op_log_len: 0,
                tombstones: Vec::new(),
                generation: 0,
            }),
            slots: Mutex::new(Vec::with_capacity(max_slots)),
            slot_free: Condvar::new(),
            slots_checked_out: Mutex::new(0),
            max_slots,
            active_bytes: std::sync::atomic::AtomicU64::new(0),
            flush_budget,
            frozen: Mutex::new(VecDeque::new()),
            frozen_cv: Condvar::new(),
            max_frozen: 2,
            rotations: std::sync::atomic::AtomicU64::new(0),
            sealed_docs: std::sync::atomic::AtomicU64::new(0),
            disk_enabled,
        }
    }

    fn checkout_slot(&self) -> SpikeSlotBuilder {
        let mut free = self.slots.lock().expect("slots lock");
        loop {
            if let Some(slot) = free.pop() {
                *self.slots_checked_out.lock().expect("checked_out") += 1;
                return slot;
            }
            let mut out = self.slots_checked_out.lock().expect("checked_out");
            if *out < self.max_slots {
                *out += 1;
                return SpikeSlotBuilder::new();
            }
            drop(out);
            free = self.slot_free.wait(free).expect("slot_free wait");
        }
    }

    fn return_slot(&self, slot: SpikeSlotBuilder, byte_delta: u64) -> bool {
        let mut free = self.slots.lock().expect("slots lock");
        free.push(slot);
        *self.slots_checked_out.lock().expect("checked_out") -= 1;
        self.slot_free.notify_one();
        drop(free);
        let total = self
            .active_bytes
            .fetch_add(byte_delta, std::sync::atomic::Ordering::Relaxed)
            + byte_delta;
        total >= self.flush_budget
    }

    fn maybe_rotate(&self, force: bool) {
        let _gate = self.gate.write().expect("gate write");
        if !force
            && self.active_bytes.load(std::sync::atomic::Ordering::Relaxed) < self.flush_budget
        {
            return;
        }
        let (doc_base, doc_end, slots) = {
            let mut seq = self.seq.lock().expect("seq lock");
            let mut free = self.slots.lock().expect("slots lock");
            let slots: Vec<SpikeSlotBuilder> = free.drain(..).collect();
            drop(free);
            if slots.is_empty() {
                return;
            }
            seq.source.flush_pending_block();
            let frozen_layer = Arc::new(std::mem::take(&mut seq.current_layer));
            seq.frozen_layers.push(frozen_layer);
            // Keep layer stack bounded in the spike (no densify lane in S6).
            if seq.frozen_layers.len() > 16 {
                seq.frozen_layers.remove(0);
            }
            let doc_end = seq.next_doc_id;
            let doc_base = seq.generation as u32;
            seq.generation = doc_end as u64;
            (doc_base, doc_end, slots)
        };
        self.active_bytes
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.rotations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let gen = S6Generation {
            doc_base,
            doc_end,
            slots,
        };
        let mut q = self.frozen.lock().expect("frozen lock");
        if q.len() >= self.max_frozen {
            // Bounded writer-assisted sealing (amendment 4).
            drop(q);
            drop(_gate);
            let sealed = seal_slots_for_spike(
                gen.slots,
                gen.doc_base,
                gen.doc_end.saturating_sub(gen.doc_base),
                self.disk_enabled,
            );
            self.sealed_docs.fetch_add(
                sealed.doc_count as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        } else {
            q.push_back(gen);
            self.frozen_cv.notify_one();
        }
    }

    fn drain_one_frozen(&self, stop: bool) -> bool {
        let mut q = self.frozen.lock().expect("frozen lock");
        loop {
            if let Some(gen) = q.pop_front() {
                drop(q);
                let sealed = seal_slots_for_spike(
                    gen.slots,
                    gen.doc_base,
                    gen.doc_end.saturating_sub(gen.doc_base),
                    self.disk_enabled,
                );
                self.sealed_docs.fetch_add(
                    sealed.doc_count as u64,
                    std::sync::atomic::Ordering::Relaxed,
                );
                return true;
            }
            if stop {
                return false;
            }
            q = self.frozen_cv.wait(q).expect("frozen wait");
        }
    }
}

/// S6 — end-to-end prepare -> sequencer -> insert -> rotate -> seal without
/// publish/merge. Reports docs/s and CPU/doc.
fn run_s6(cfg: &Config, mapping: &Arc<IndexMapping>) {
    let default_slots = std::thread::available_parallelism()
        .map(|n| (n.get() / 4).clamp(1, 8))
        .unwrap_or(2);
    let (default_writers, default_docs, flush_budget) = match cfg.scale {
        Scale::Smoke => (vec![1usize, 4], 20_000usize, 16u64 * 1024 * 1024),
        Scale::Full => (vec![1usize, 8, 30], 1_000_000usize, 256u64 * 1024 * 1024),
    };
    let writers_list = cfg.s6_writers.clone().unwrap_or(default_writers);
    let docs_total = cfg.s6_docs.unwrap_or(default_docs);
    let batch_size = 500usize;
    let dup_permille = 10usize;

    for writers in writers_list {
        let writer = Arc::new(S6Writer::new(default_slots, flush_budget, cfg.disk_enabled));
        let stop_seal = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seal_writer = Arc::clone(&writer);
        let seal_stop = Arc::clone(&stop_seal);
        let seal_thread = std::thread::spawn(move || loop {
            let stop = seal_stop.load(std::sync::atomic::Ordering::Acquire);
            if !seal_writer.drain_one_frozen(stop) && stop {
                break;
            }
        });

        let total_batches = docs_total.div_ceil(batch_size);
        let next_batch = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cpu_before = process_cpu_s();
        let t0 = Instant::now();
        let mut seq_holds_ns = Vec::with_capacity(total_batches);

        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(writers);
            for tid in 0..writers {
                let writer = Arc::clone(&writer);
                let mapping = Arc::clone(mapping);
                let next_batch = Arc::clone(&next_batch);
                handles.push(scope.spawn(move || {
                    let mut rng = Rng(0x56_0000_0001 ^ tid as u64);
                    let mut holds = Vec::new();
                    loop {
                        let b = next_batch.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if b >= total_batches {
                            break;
                        }
                        let start = b * batch_size;
                        let end = (start + batch_size).min(docs_total);

                        // 1. Prepare (outside locks): generate + analyze + serialize.
                        let mut prepared: Vec<(Arc<str>, AnalyzedDocument, Vec<u8>)> =
                            Vec::with_capacity(end - start);
                        for i in start..end {
                            let is_dup = i > 0 && (rng.next_u64() % 1000) < dup_permille as u64;
                            let doc_num = if is_dup {
                                (rng.next_u64() as usize) % i
                            } else {
                                i
                            };
                            let (uid, fields, raw) = make_synthetic_doc(doc_num, &mut rng);
                            let analyzed = analyze_document(&fields, &mapping).expect("s6 analyze");
                            prepared.push((Arc::from(uid), analyzed, raw));
                        }

                        // 2. Enter gate + checkout slot.
                        let _gate = writer.gate.read().expect("gate read");
                        let mut slot = writer.checkout_slot();
                        let before_bytes = slot.memory_bytes();

                        // 3. Sequence (short mutex hold, no postings).
                        let th0 = Instant::now();
                        let mut assigned: Vec<(u32, u32, AnalyzedDocument)> =
                            Vec::with_capacity(prepared.len());
                        {
                            let mut seq = writer.seq.lock().expect("seq lock");
                            let gen_base = seq.generation as u32;
                            for (id, analyzed, raw) in prepared {
                                let old = seq.current_layer.get(&id).copied().or_else(|| {
                                    seq.frozen_layers
                                        .iter()
                                        .rev()
                                        .find_map(|l| l.get(&id).copied())
                                });
                                let doc_id = seq.next_doc_id;
                                seq.next_doc_id += 1;
                                seq.next_seq_no += 1;
                                if let Some(old_doc) = old {
                                    seq.tombstones.push(old_doc);
                                }
                                seq.source.append_block_doc(&raw);
                                seq.current_layer.insert(id, doc_id);
                                seq.op_log_len += 1;
                                let local_id = doc_id.saturating_sub(gen_base);
                                assigned.push((doc_id, local_id, analyzed));
                            }
                        }
                        holds.push(th0.elapsed().as_nanos() as u64);

                        // 4. Insert into slot-private builder (no shared lock).
                        for (doc_id, local_id, analyzed) in assigned {
                            slot.merge_analyzed(doc_id, local_id, analyzed)
                                .expect("s6 slot insert");
                        }

                        // 5. Return slot before releasing gate so rotation always captures it.
                        let byte_delta = slot.memory_bytes().saturating_sub(before_bytes);
                        let should_rotate = writer.return_slot(slot, byte_delta);
                        drop(_gate);
                        if should_rotate {
                            writer.maybe_rotate(false);
                        }
                    }
                    holds
                }));
            }
            for h in handles {
                seq_holds_ns.extend(h.join().expect("s6 worker"));
            }
        });

        // Final rotation + seal drain.
        writer.maybe_rotate(true);
        stop_seal.store(true, std::sync::atomic::Ordering::Release);
        writer.frozen_cv.notify_all();
        seal_thread.join().expect("seal thread");

        let wall_s = t0.elapsed().as_secs_f64();
        let cpu_s = (process_cpu_s() - cpu_before).max(0.0);
        seq_holds_ns.sort_unstable();
        let docs_per_s = docs_total as f64 / wall_s;
        let cpu_s_per_1m = cpu_s * 1_000_000.0 / docs_total as f64;
        let cpu_cores_avg = if wall_s > 0.0 { cpu_s / wall_s } else { 0.0 };

        let mut obj = serde_json::Map::new();
        obj.insert("name".to_owned(), json!("S6"));
        obj.insert("scale".to_owned(), json!(cfg.scale.as_str()));
        obj.insert(
            "params".to_owned(),
            json!({
                "writers": writers,
                "slots": default_slots,
                "docs": docs_total,
                "batch_size": batch_size,
                "dup_permille": dup_permille,
                "flush_budget_bytes": flush_budget,
                "disk_enabled": cfg.disk_enabled,
                "rotations": writer.rotations.load(std::sync::atomic::Ordering::Relaxed),
                "sealed_docs": writer.sealed_docs.load(std::sync::atomic::Ordering::Relaxed),
            }),
        );
        obj.insert("docs_per_s".to_owned(), json!(docs_per_s.round()));
        obj.insert(
            "us_per_doc".to_owned(),
            json!(((wall_s * 1_000_000.0 / docs_total as f64) * 1000.0).round() / 1000.0),
        );
        obj.insert(
            "wall_s".to_owned(),
            json!((wall_s * 10000.0).round() / 10000.0),
        );
        obj.insert("cpu_s".to_owned(), json!((cpu_s * 1000.0).round() / 1000.0));
        obj.insert(
            "cpu_s_per_1m".to_owned(),
            json!((cpu_s_per_1m * 100.0).round() / 100.0),
        );
        obj.insert(
            "cpu_cores_avg".to_owned(),
            json!((cpu_cores_avg * 100.0).round() / 100.0),
        );
        obj.insert(
            "seq_hold_p50_ms".to_owned(),
            json!(percentile_us(&seq_holds_ns, 0.50) / 1000.0),
        );
        obj.insert(
            "seq_hold_p99_ms".to_owned(),
            json!(percentile_us(&seq_holds_ns, 0.99) / 1000.0),
        );
        obj.insert(
            "seq_hold_max_ms".to_owned(),
            json!(percentile_us(&seq_holds_ns, 1.0) / 1000.0),
        );
        emit_line(obj);
    }
}

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let cfg = parse_args();
    if let Some(dir) = &cfg.data_dir {
        let spill = dir.join("spike-tmp");
        std::fs::create_dir_all(&spill).expect("create spike spill dir");
        surch_index::postings::set_spill_dir(Some(spill));
    }

    let mapping = Arc::new(load_dataprep_mapping().await);
    for sub in &cfg.subs {
        match sub.as_str() {
            "S1" => run_s1(&cfg),
            "S2" => run_s2(&cfg, &mapping),
            "S3" => run_s3(&cfg, &mapping),
            "S4" => run_s4(&cfg, &mapping),
            "S5" => run_s5(&cfg),
            "S6" => run_s6(&cfg, &mapping),
            other => panic!("unknown sub-bench: {other} (expected S1..S6)"),
        }
    }

    if let Some(dir) = &cfg.data_dir {
        let _ = std::fs::remove_dir_all(dir.join("spike-tmp"));
    }
}
