//! B1 phase 3 — Surch ↔ Elasticsearch 8.6.1 oracle cross-check driver.
//!
//! Replays the curated matchID manifest at
//! `tests/matchid_compat/replays/deces_v1.json` against BOTH engines (a
//! running Surch HTTP API and a running Elasticsearch 8.6.1 cluster).
//!
//! Compares HTTP and item status, error envelopes, totals, hit IDs,
//! sources, sort tuples and aggregations on _search and every _msearch
//! item. The response count must match the NDJSON request count.
//! --strict-hits adds hit order and exact score bits and JSON tokens.
//! Equal keys permit reordering, and replacement only at a cut page edge.
//! The only named ES exception is documented at SHORT_PREFIX_AXES.
//!
//! Emits surch.bench.b1_oracle.v1 and exits nonzero on any divergence.
//!
//! CLI:
//! ```text
//! b1_oracle --url-surch <URL> --url-es <URL>
//!           [--mapping <PATH>] [--slice <PATH>] [--rewrites <PATH>]
//!           [--replay <PATH>] [--out <PATH>] [--skip-bootstrap]
//!           [--strict-hits] [--force-merge]
//! ```
//!
//! The K8s manifest that actually wires up the two endpoints is a
//! separate lot — this binary is verified locally by build / clippy /
//! fmt + the in-file unit tests (no network I/O).

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, Instant},
};

use chrono::{SecondsFormat, Utc};
use flate2::read::GzDecoder;
use matchid_replay::{load_replay, Replay, Request as ReplayRequest};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};

/// On-disk envelope schema. Bumped whenever the JSON shape changes.
const SCHEMA: &str = "surch.bench.b1_oracle.v1";

/// Default index used by the deces fixture (the slice bakes
/// `_index: "deces"` into every bulk action header).
const DEFAULT_INDEX: &str = "deces";

/// ES 8.6.1 on mapping_real.json (es-oracle 47535237651): a three-digit
/// DATE_NAISSANCE prefix below index_prefixes.min_chars trips Lucene's
/// MultiTermQuery.rewriteMethod. ES provides no hits for comparison. Only
/// waive this exact HTTP error, never a successful pair or a Surch error.
const SHORT_PREFIX_ENTRY: &str = "prefix_date_naissance_short";
const SHORT_PREFIX_AXES: &[&str] = &["http.status", "http.body"];

fn short_prefix_defect(entry: &ReplayRequest, surch: &EngineResponse, es: &EngineResponse) -> bool {
    let error = &es.body["error"];
    let is_rewrite_npe = |cause: &Value| {
        cause["type"] == "null_pointer_exception"
            && cause["reason"]
                .as_str()
                .is_some_and(|msg| msg.contains("rewriteMethod"))
    };
    entry.name == SHORT_PREFIX_ENTRY
        && entry.request.path == "/deces/_search"
        && entry.request.body.as_ref()
            == Some(&json!({"query":{"prefix":{"DATE_NAISSANCE":"194"}},"size":5}))
        && es.status == 500
        && es.body["status"] == 500
        && (is_rewrite_npe(error)
            || is_rewrite_npe(&error["root_cause"][0])
            || is_rewrite_npe(&error["caused_by"]))
        && surch.status == 200
        && surch.body.get("error").is_none()
        && surch.body["hits"]["total"] == json!({"value":2176,"relation":"eq"})
        && surch.body["hits"]["hits"].as_array().is_some_and(|hits| {
            hits.len() == 5
                && HitPage::new(hits).positions.len() == 5
                && hits.iter().all(|hit| {
                    hit["_id"].is_string()
                        && hit["_source"]["DATE_NAISSANCE"]
                            .as_str()
                            .is_some_and(|d| d.starts_with("194"))
                })
        })
}

/// Default paths — all relative to the workspace root. Match the
/// canonical layout under `tests/matchid_compat/`.
const DEFAULT_MAPPING: &str = "tests/matchid_compat/deces/mapping.json";
const DEFAULT_SLICE: &str = "tests/matchid_compat/deces/slice-10000.ndjson.gz";
const DEFAULT_REPLAY: &str = "tests/matchid_compat/replays/deces_v1.json";
const DEFAULT_OUT: &str = "target/bench-reports/b1-oracle.json";

/// HTTP timeouts (kept conservative — the K8s smoke job runs both
/// engines on the same node, so 5s per search is plenty and 30s on
/// the one-shot bulk covers a cold Elasticsearch 8.6.1 JVM warmup).
const BULK_TIMEOUT: Duration = Duration::from_secs(30);
const FORCEMERGE_TIMEOUT: Duration = Duration::from_secs(60);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(5);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(30);
/// Section 3.7: Elasticsearch renews soft-delete retention leases every 30 s.
/// Wait at least 30 s without writes after `_flush` before `_forcemerge`.
const ES_FLUSH_WAIT: Duration = Duration::from_secs(31);
/// Section 3.7: retry `_forcemerge` for at most 120 s until 1 segment and 0 deleted docs.
const ES_CONVERGE_DEADLINE: Duration = Duration::from_secs(120);
const ES_RETRY_SLEEP: Duration = Duration::from_secs(10);

/// Parsed CLI arguments.
struct Cli {
    url_surch: String,
    url_es: String,
    mapping: PathBuf,
    slice: PathBuf,
    rewrites: Option<PathBuf>,
    replay: PathBuf,
    out: PathBuf,
    skip_bootstrap: bool,
    /// MVP L7: compare hit order, `_score` / `max_score` bits and text,
    /// and `_msearch` responses one by one.
    strict_hits: bool,
    /// T3b / section 3.7: force-merge both engines to 1 segment and verify
    /// `docs.deleted = 0` before running the replay.
    force_merge: bool,
}

impl Cli {
    fn parse() -> Result<Self, String> {
        Self::parse_from(env::args().skip(1))
    }

    fn parse_from<I, S>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut url_surch: Option<String> = None;
        let mut url_es: Option<String> = None;
        let mut mapping = PathBuf::from(DEFAULT_MAPPING);
        let mut slice = PathBuf::from(DEFAULT_SLICE);
        let mut rewrites: Option<PathBuf> = None;
        let mut replay = PathBuf::from(DEFAULT_REPLAY);
        let mut out = PathBuf::from(DEFAULT_OUT);
        let mut skip_bootstrap = false;
        let mut strict_hits = false;
        let mut force_merge = false;

        let mut args = args.into_iter().map(Into::into);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--url-surch" => {
                    url_surch = Some(args.next().ok_or("--url-surch expects a value")?);
                }
                "--url-es" => {
                    url_es = Some(args.next().ok_or("--url-es expects a value")?);
                }
                "--mapping" => {
                    mapping = PathBuf::from(args.next().ok_or("--mapping expects a value")?);
                }
                "--slice" => {
                    slice = PathBuf::from(args.next().ok_or("--slice expects a value")?);
                }
                "--rewrites" => {
                    let path = args.next().ok_or("--rewrites expects a value")?;
                    rewrites = Some(PathBuf::from(path));
                }
                "--replay" => {
                    replay = PathBuf::from(args.next().ok_or("--replay expects a value")?);
                }
                "--out" => {
                    out = PathBuf::from(args.next().ok_or("--out expects a value")?);
                }
                "--skip-bootstrap" => skip_bootstrap = true,
                "--strict-hits" => strict_hits = true,
                "--force-merge" => force_merge = true,
                "-h" | "--help" => {
                    print_usage();
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }

        Ok(Cli {
            url_surch: url_surch.ok_or("--url-surch is required")?,
            url_es: url_es.ok_or("--url-es is required")?,
            mapping,
            slice,
            rewrites,
            replay,
            out,
            skip_bootstrap,
            strict_hits,
            force_merge,
        })
    }
}

fn print_usage() {
    eprintln!(
        "usage: b1_oracle --url-surch <URL> --url-es <URL> \
         [--mapping <PATH>] [--slice <PATH>] [--rewrites <PATH>] \
         [--replay <PATH>] [--out <PATH>] [--skip-bootstrap] \
         [--strict-hits] [--force-merge]"
    );
}

/// Raw HTTP response captured from one engine for one replay entry.
/// We keep both the parsed JSON body (when parseable) and the raw text
/// so the report can surface the exact Elasticsearch error envelope on non-2xx
/// responses without losing fidelity.
#[derive(Debug, Clone)]
struct EngineResponse {
    /// Numeric HTTP status (e.g. 200, 400). Stored as `u16` so the
    /// helpers can be exercised without going through `reqwest`.
    status: u16,
    /// Parsed JSON body, or `Value::Null` when the body was empty or
    /// not valid JSON (in which case `raw_text` holds the original).
    body: Value,
    /// Verbatim response text — used for `http.body` divergences when
    /// the engines disagree on a non-2xx error envelope.
    raw_text: String,
}

impl EngineResponse {
    fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// JSON-friendly snapshot of the response, embedded into divergence
    /// records. Prefers the parsed `body` so the envelope stays valid
    /// JSON; falls back to the raw text on parse failures.
    fn snapshot(&self) -> Value {
        if self.body.is_null() && !self.raw_text.is_empty() {
            json!({ "_raw": self.raw_text })
        } else {
            let mut body = self.body.clone();
            if let Some(error) = body.get_mut("error") {
                normalize_node_ids(error);
            }
            body
        }
    }
}

/// ES writes its random node id in `failed_shards[*].node`; Surch writes a
/// fixed one. Both are replaced by `<node>` before error bodies are
/// compared, so the rest of the envelope is compared byte for byte.
fn normalize_node_ids(error: &mut Value) {
    if let Some(shards) = error.get_mut("failed_shards").and_then(Value::as_array_mut) {
        for shard in shards {
            if let Some(node) = shard.get_mut("node") {
                *node = json!("<node>");
            }
        }
    }
}

/// Returned hits in wire order plus an index for comparing fields by identity.
/// Missing and repeated IDs are invalid even if a tie straddles a page.
struct HitPage<'a> {
    hits: &'a [Value],
    positions: BTreeMap<&'a str, usize>,
}

impl<'a> HitPage<'a> {
    fn new(hits: &'a [Value]) -> Self {
        let positions = hits
            .iter()
            .enumerate()
            .filter_map(|(i, hit)| Some((hit["_id"].as_str()?, i)))
            .collect();
        Self { hits, positions }
    }

    fn ids(&self) -> Value {
        Value::Array(self.hits.iter().map(|hit| hit["_id"].clone()).collect())
    }

    fn unmatched(&self, other: &Self) -> Vec<usize> {
        self.hits
            .iter()
            .enumerate()
            .filter_map(|(i, hit)| {
                (!other.positions.contains_key(hit["_id"].as_str()?)).then_some(i)
            })
            .collect()
    }
}

/// No implicit tie between two missing or null scores. A field sort uses
/// the complete tuple, including secondary keys and null field values.
fn tied(a: &Value, b: &Value, query: &Value) -> bool {
    let score_clause = |v: &Value| v == "_score" || v.get("_score").is_some();
    let sort = &query["sort"];
    let explicit_score = score_clause(sort)
        || sort
            .as_array()
            .is_some_and(|keys| keys.len() == 1 && score_clause(&keys[0]));
    let same_score = || match (a["_score"].as_f64(), b["_score"].as_f64()) {
        (Some(x), Some(y)) => (x as f32).to_bits() == (y as f32).to_bits(),
        _ => false,
    };
    match (a.get("sort"), b.get("sort")) {
        (Some(x), Some(y)) => {
            x.as_array().is_some_and(|keys| !keys.is_empty())
                && x == y
                && (!explicit_score || same_score())
        }
        (None, None) => (sort.is_null() || explicit_score) && same_score(),
        _ => false,
    }
}

/// Pair only unmatched IDs, in page order. Both must belong to the same
/// contiguous boundary group, on an edge actually cut by from or size.
fn same_membership(s: &HitPage, e: &HitPage, query: &Value, total: &Value) -> bool {
    let len = s.hits.len();
    if len != e.hits.len() || s.positions.len() != len || e.positions.len() != len {
        return false;
    }
    let from = query["from"].as_u64().unwrap_or(0);
    let size = query["size"].as_u64().unwrap_or(10);
    let cut_end = len as u64 == size
        && total["value"]
            .as_u64()
            .is_some_and(|n| n > from.saturating_add(size));
    let unmatched = s.unmatched(e);
    if unmatched.is_empty() {
        return true;
    }
    let edges = |page: &HitPage| {
        let start = page
            .hits
            .iter()
            .take_while(|h| tied(h, &page.hits[0], query))
            .count();
        let end = page
            .hits
            .iter()
            .rev()
            .take_while(|h| tied(h, &page.hits[len - 1], query))
            .count();
        (start, len - end)
    };
    let (s_start, s_end) = edges(s);
    let (e_start, e_end) = edges(e);
    unmatched.into_iter().zip(e.unmatched(s)).all(|(i, j)| {
        tied(&s.hits[i], &e.hits[j], query)
            && ((from > 0 && i < s_start && j < e_start) || (cut_end && i >= s_end && j >= e_end))
    })
}

/// Borrow score tokens directly from the wire. A global text scan cannot
/// distinguish one item's scores from another's or exclude _source._score.
#[derive(Default, serde::Deserialize)]
struct ScoreResponse<'a> {
    #[serde(default, borrow)]
    hits: Scores<'a>,
    #[serde(default, borrow)]
    responses: Vec<ScoreResponse<'a>>,
}

#[derive(Default, serde::Deserialize)]
struct Scores<'a> {
    #[serde(default, borrow, deserialize_with = "score_token")]
    max_score: Option<&'a str>,
    #[serde(default, borrow)]
    hits: Vec<ScoreHit<'a>>,
}

#[derive(serde::Deserialize)]
struct ScoreHit<'a> {
    #[serde(default, borrow, deserialize_with = "score_token")]
    _score: Option<&'a str>,
}

// Deserialize explicit null as its literal token. Only an absent field
// should take the default None.
fn score_token<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<&'de str>, D::Error> {
    let value: &'de serde_json::value::RawValue = serde::Deserialize::deserialize(d)?;
    Ok(Some(value.get()))
}

impl Scores<'_> {
    fn token(&self, index: Option<usize>) -> &str {
        let raw = match index {
            Some(i) => self.hits.get(i).and_then(|hit| hit._score),
            None => self.max_score,
        };
        raw.unwrap_or("<missing>")
    }
}

fn token_f32_bits(token: &str) -> Option<u32> {
    token.parse::<f32>().ok().map(f32::to_bits)
}

/// Single divergence record — one per (request_name, axis) pair.
#[derive(Debug)]
struct Divergence {
    request_name: String,
    axis: String,
    surch_value: Value,
    es_value: Value,
}

impl Divergence {
    fn to_json(&self) -> Value {
        json!({
            "request_name": self.request_name,
            "axis": self.axis,
            "surch_value": self.surch_value.clone(),
            "es_value": self.es_value.clone(),
        })
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("b1_oracle: {err}");
            ExitCode::from(1)
        }
    }
}

async fn run() -> Result<ExitCode, String> {
    let cli = Cli::parse().inspect_err(|_| {
        print_usage();
    })?;

    let search_client = Client::builder()
        .timeout(SEARCH_TIMEOUT)
        .build()
        .map_err(|e| format!("build search client: {e}"))?;
    let bulk_client = Client::builder()
        .timeout(BULK_TIMEOUT)
        .build()
        .map_err(|e| format!("build bulk client: {e}"))?;

    if !cli.skip_bootstrap {
        bootstrap(&bulk_client, EngineKind::Surch, &cli.url_surch, &cli).await?;
        bootstrap(&bulk_client, EngineKind::Es, &cli.url_es, &cli).await?;
    }

    let replay = load_replay(
        cli.replay
            .to_str()
            .ok_or_else(|| format!("non-UTF-8 replay path: {:?}", cli.replay))?,
    )
    .map_err(|e| format!("load replay {:?}: {e}", cli.replay))?;

    let (total, skipped, divergences) = run_replay(
        &search_client,
        &cli.url_surch,
        &cli.url_es,
        &replay,
        cli.strict_hits,
    )
    .await?;

    // The report is always emitted: gate verdict aside, downstream
    // tooling (K8s artefact collector, dashboard ingest) relies on the
    // file being present after every run.
    let report = build_report(&cli, total, skipped, &divergences);
    write_report(&cli.out, &report)?;

    let exit_code = if divergences.is_empty() {
        0
    } else {
        eprintln!(
            "b1_oracle: {} unexpected divergence(s) over {} request(s); see {}",
            divergences.len(),
            total - skipped,
            cli.out.display()
        );
        for div in divergences.iter().take(5) {
            eprintln!(
                "  - {} [{}] surch={} es={}",
                div.request_name, div.axis, div.surch_value, div.es_value
            );
        }
        1
    };
    Ok(ExitCode::from(exit_code))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EngineKind {
    Surch,
    Es,
}

/// Bootstrap one engine: DELETE the index (best-effort), PUT the
/// mapping, wait for cluster health, POST /_bulk with the gunzipped
/// slice, refresh, optionally apply `--rewrites` in a second bulk +
/// refresh, and optionally run the section 3.7 `--force-merge` procedure.
async fn bootstrap(
    client: &Client,
    kind: EngineKind,
    base_url: &str,
    cli: &Cli,
) -> Result<(), String> {
    let mapping_body = fs::read_to_string(&cli.mapping)
        .map_err(|e| format!("read mapping {:?}: {e}", cli.mapping))?;
    let mapping_json: Value = serde_json::from_str(&mapping_body)
        .map_err(|e| format!("parse mapping {:?}: {e}", cli.mapping))?;

    let base = base_url.trim_end_matches('/');
    let index_url = format!("{base}/{DEFAULT_INDEX}");
    let health_url = format!("{base}/_cluster/health?wait_for_status=yellow&timeout=30s");

    // DELETE — swallow 404 and "index_not_found" errors.
    let resp = client.delete(&index_url).send().await;
    if let Ok(resp) = resp {
        let status = resp.status();
        if !status.is_success() && status != StatusCode::NOT_FOUND {
            // Read the body to confirm it's an index_not_found before
            // accepting the failure; otherwise surface it loudly.
            let body = resp.text().await.unwrap_or_default();
            if !body.contains("index_not_found_exception") {
                return Err(format!("DELETE {index_url} returned {status} ({body})"));
            }
        }
    }

    // PUT mapping.
    let resp = client
        .put(&index_url)
        .json(&mapping_json)
        .send()
        .await
        .map_err(|e| format!("PUT {index_url}: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("PUT {index_url} returned {status} ({body})"));
    }

    // Cluster health.
    let resp = client
        .get(&health_url)
        .timeout(HEALTH_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("GET {health_url}: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("GET {health_url} returned {status} ({body})"));
    }

    // Primary bulk load + refresh.
    post_bulk(client, base_url, &cli.slice).await?;
    post_refresh(client, base_url).await?;

    // Optional second bulk (rewrites of existing document IDs) + refresh.
    if let Some(rewrites_path) = cli.rewrites.as_deref() {
        post_bulk(client, base_url, rewrites_path).await?;
        post_refresh(client, base_url).await?;
    }

    // Optional section 3.7 force-merge to 1 segment with docs.deleted = 0.
    if cli.force_merge {
        force_merge_and_verify(client, kind, base_url).await?;
    }

    Ok(())
}

async fn post_bulk(client: &Client, base_url: &str, bulk_path: &Path) -> Result<(), String> {
    let base = base_url.trim_end_matches('/');
    let bulk_url = format!("{base}/_bulk");
    // Gunzip in memory; slices are a few MB so one shot avoids
    // chunked-Transfer-Encoding gotchas in Elasticsearch.
    let bulk_body = read_gzipped(bulk_path)?;
    let resp = client
        .post(&bulk_url)
        .header("Content-Type", "application/x-ndjson")
        .body(bulk_body)
        .send()
        .await
        .map_err(|e| format!("POST {bulk_url}: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("POST {bulk_url} returned {status} ({body})"));
    }
    let bulk_json: Value = resp
        .json()
        .await
        .map_err(|e| format!("parse bulk response: {e}"))?;
    if bulk_json.get("errors").and_then(Value::as_bool) == Some(true) {
        let sample = bulk_json["items"]
            .as_array()
            .and_then(|items| {
                items.iter().find(|item| {
                    item.as_object()
                        .and_then(|obj| obj.values().next())
                        .and_then(|op| op.get("error"))
                        .is_some()
                })
            })
            .cloned()
            .unwrap_or(Value::Null);
        return Err(format!(
            "bulk {bulk_path:?} reported errors against {base_url} (first error: {sample})"
        ));
    }
    Ok(())
}

async fn post_refresh(client: &Client, base_url: &str) -> Result<(), String> {
    let base = base_url.trim_end_matches('/');
    let refresh_url = format!("{base}/{DEFAULT_INDEX}/_refresh");
    let resp = client
        .post(&refresh_url)
        .send()
        .await
        .map_err(|e| format!("POST {refresh_url}: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("POST {refresh_url} returned {status} ({body})"));
    }
    Ok(())
}

async fn post_flush(client: &Client, base_url: &str) -> Result<(), String> {
    let base = base_url.trim_end_matches('/');
    let flush_url = format!("{base}/{DEFAULT_INDEX}/_flush");
    let resp = client
        .post(&flush_url)
        .timeout(FORCEMERGE_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("POST {flush_url}: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("POST {flush_url} returned {status} ({body})"));
    }
    let body: Value = resp
        .json()
        .await
        .map_err(|e| format!("parse flush response: {e}"))?;
    check_shards_ok("POST", &flush_url, &body)
}

async fn post_forcemerge(client: &Client, base_url: &str) -> Result<(), String> {
    let base = base_url.trim_end_matches('/');
    let url = format!("{base}/{DEFAULT_INDEX}/_forcemerge?max_num_segments=1");
    let resp = client
        .post(&url)
        .timeout(FORCEMERGE_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("POST {url}: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("POST {url} returned {status} ({body})"));
    }
    let body: Value = resp
        .json()
        .await
        .map_err(|e| format!("parse forcemerge response: {e}"))?;
    check_shards_ok("POST", &url, &body)
}

fn check_shards_ok(op: &str, url: &str, body: &Value) -> Result<(), String> {
    match body["_shards"]["failed"].as_u64() {
        Some(0) => Ok(()),
        Some(failed) => Err(format!(
            "{op} {url} reported {failed} failed shard(s): {body}"
        )),
        None => Err(format!("{op} {url} missing _shards.failed: {body}")),
    }
}

async fn read_cat_deleted_docs(client: &Client, base_url: &str) -> Result<u64, String> {
    let base = base_url.trim_end_matches('/');
    let url = format!("{base}/_cat/indices/{DEFAULT_INDEX}?format=json&h=docs.deleted");
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("GET {url} returned {status} ({body})"));
    }
    let body: Value = resp
        .json()
        .await
        .map_err(|e| format!("parse {url} response: {e}"))?;
    parse_cat_deleted_docs(&body)
}

fn parse_cat_deleted_docs(body: &Value) -> Result<u64, String> {
    let rows = body
        .as_array()
        .ok_or_else(|| format!("_cat/indices did not return an array: {body}"))?;
    if rows.len() != 1 {
        let count = rows.len();
        return Err(format!("_cat/indices expected 1 row, got {count}: {body}"));
    }
    match &rows[0]["docs.deleted"] {
        Value::String(s) => s
            .trim()
            .parse::<u64>()
            .map_err(|e| format!("invalid docs.deleted {s:?}: {e}")),
        Value::Number(n) => n
            .as_u64()
            .ok_or_else(|| format!("non-u64 docs.deleted: {n}")),
        other => Err(format!("unexpected docs.deleted value: {other}")),
    }
}

async fn read_surch_segment_count(client: &Client, base_url: &str) -> Result<u64, String> {
    let base = base_url.trim_end_matches('/');
    let url = format!("{base}/_prometheus_metrics");
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("GET {url} returned {status} ({body})"));
    }
    let body = resp
        .text()
        .await
        .map_err(|e| format!("read {url} response: {e}"))?;
    let metric = "surch_index_segment_count";
    parse_prometheus_gauge(&body, metric, DEFAULT_INDEX)
        .ok_or_else(|| format!("missing {metric}{{index=\"{DEFAULT_INDEX}\"}} in {url}"))
}

fn parse_prometheus_gauge(body: &str, metric: &str, index: &str) -> Option<u64> {
    let prefix = format!("{metric}{{");
    let label = format!("index=\"{index}\"");
    for line in body.lines() {
        let line = line.trim();
        if !line.starts_with(&prefix) || !line.contains(&label) {
            continue;
        }
        let raw = line.split_whitespace().last()?;
        let normalized = raw.strip_suffix(".0").unwrap_or(raw);
        if let Ok(value) = normalized.parse::<u64>() {
            return Some(value);
        }
    }
    None
}

async fn read_es_segment_count(client: &Client, base_url: &str) -> Result<u64, String> {
    let base = base_url.trim_end_matches('/');
    let url = format!("{base}/{DEFAULT_INDEX}/_stats/segments");
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("GET {url} returned {status} ({body})"));
    }
    let body: Value = resp
        .json()
        .await
        .map_err(|e| format!("parse {url} response: {e}"))?;
    parse_es_segment_count(&body, DEFAULT_INDEX)
}

fn parse_es_segment_count(body: &Value, index: &str) -> Result<u64, String> {
    body["indices"][index]["primaries"]["segments"]["count"]
        .as_u64()
        .or_else(|| body["_all"]["primaries"]["segments"]["count"].as_u64())
        .ok_or_else(|| format!("missing primaries.segments.count in _stats/segments: {body}"))
}

async fn read_engine_merge_state(
    client: &Client,
    kind: EngineKind,
    base_url: &str,
) -> Result<(u64, u64), String> {
    let segments = match kind {
        EngineKind::Surch => read_surch_segment_count(client, base_url).await?,
        EngineKind::Es => read_es_segment_count(client, base_url).await?,
    };
    let deleted = read_cat_deleted_docs(client, base_url).await?;
    Ok((segments, deleted))
}

async fn force_merge_and_verify(
    client: &Client,
    kind: EngineKind,
    base_url: &str,
) -> Result<(), String> {
    match kind {
        EngineKind::Surch => {
            post_refresh(client, base_url).await?;
            let (pre_seg, pre_del) = read_engine_merge_state(client, kind, base_url).await?;
            eprintln!(
                "b1_oracle: [surch] pre-forcemerge: segments={pre_seg}, docs.deleted={pre_del}"
            );
            post_forcemerge(client, base_url).await?;
            let (segments, deleted) = read_engine_merge_state(client, kind, base_url).await?;
            eprintln!(
                "b1_oracle: [surch] post-forcemerge: segments={segments}, docs.deleted={deleted}"
            );
            if segments != 1 || deleted != 0 {
                return Err(format!(
                    "surch post-forcemerge check failed: expected segments=1 and \
                     docs.deleted=0, got segments={segments}, docs.deleted={deleted}"
                ));
            }
            post_refresh(client, base_url).await?;
        }
        EngineKind::Es => {
            post_flush(client, base_url).await?;
            let (pre_seg, pre_del) = read_engine_merge_state(client, kind, base_url).await?;
            let wait_secs = ES_FLUSH_WAIT.as_secs();
            eprintln!(
                "b1_oracle: [es] pre-forcemerge: segments={pre_seg}, \
                 docs.deleted={pre_del}; waiting {wait_secs}s without writes"
            );
            tokio::time::sleep(ES_FLUSH_WAIT).await;
            let started = Instant::now();
            let mut attempt = 0u32;
            loop {
                attempt += 1;
                post_forcemerge(client, base_url).await?;
                post_refresh(client, base_url).await?;
                let (segments, deleted) = read_engine_merge_state(client, kind, base_url).await?;
                let elapsed = started.elapsed().as_secs();
                eprintln!(
                    "b1_oracle: [es] post-forcemerge (attempt {attempt}, elapsed {elapsed}s): \
                     segments={segments}, docs.deleted={deleted}"
                );
                if segments == 1 && deleted == 0 {
                    break;
                }
                if started.elapsed() >= ES_CONVERGE_DEADLINE {
                    return Err(format!(
                        "es post-forcemerge check failed after {elapsed}s ({attempt} \
                         attempt(s)): expected segments=1 and docs.deleted=0, got \
                         segments={segments}, docs.deleted={deleted}"
                    ));
                }
                post_flush(client, base_url).await?;
                let remaining = ES_CONVERGE_DEADLINE.saturating_sub(started.elapsed());
                tokio::time::sleep(ES_RETRY_SLEEP.min(remaining)).await;
            }
        }
    }
    Ok(())
}

fn read_gzipped(path: &Path) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| format!("open {:?}: {e}", path))?;
    let mut decoder = GzDecoder::new(file);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|e| format!("gunzip {:?}: {e}", path))?;
    Ok(out)
}

/// Iterate the replay, POSTing each request to both engines. Returns
/// `(total_requests, skipped_count, divergences)`.
async fn run_replay(
    client: &Client,
    surch_url: &str,
    es_url: &str,
    replay: &Replay,
    strict: bool,
) -> Result<(usize, usize, Vec<Divergence>), String> {
    let mut skipped = 0usize;
    let mut divergences = Vec::new();

    for entry in &replay.requests {
        if entry.skip.is_some() {
            skipped += 1;
            continue;
        }
        let entry_divs = compare_entry(client, surch_url, es_url, entry, strict).await?;
        divergences.extend(entry_divs);
    }

    Ok((replay.requests.len(), skipped, divergences))
}

/// Hit one entry against both engines and emit zero-or-more
/// `Divergence` records. Pure HTTP plumbing — the diff itself is in
/// [`diff_responses`] so it can be unit-tested without a network.
async fn compare_entry(
    client: &Client,
    surch_url: &str,
    es_url: &str,
    entry: &ReplayRequest,
    strict: bool,
) -> Result<Vec<Divergence>, String> {
    let path = &entry.request.path;
    let surch_target = format!("{}{}", surch_url.trim_end_matches('/'), path);
    let es_target = format!("{}{}", es_url.trim_end_matches('/'), path);

    let surch = post_search(client, &surch_target, &entry.request).await?;
    let es = post_search(client, &es_target, &entry.request).await?;

    Ok(diff_responses(entry, &surch, &es, strict))
}

/// Compare the outer HTTP envelope and every successful search, including
/// index-qualified _msearch paths. Strict mode adds order and score tokens.
fn diff_responses(
    entry: &ReplayRequest,
    surch: &EngineResponse,
    es: &EngineResponse,
    strict: bool,
) -> Vec<Divergence> {
    let mut out = Vec::new();
    let mut push = |axis: &str, surch_value: Value, es_value: Value| {
        out.push(Divergence {
            request_name: entry.name.clone(),
            axis: axis.into(),
            surch_value,
            es_value,
        });
    };
    if surch.status != es.status {
        push("http.status", json!(surch.status), json!(es.status));
    }
    if !surch.is_success() || !es.is_success() {
        let (s, e) = (surch.snapshot(), es.snapshot());
        if s != e {
            push("http.body", s, e);
        }
        if short_prefix_defect(entry, surch, es) {
            out.retain(|d| !SHORT_PREFIX_AXES.contains(&d.axis.as_str()));
        }
        return out;
    }

    let path = entry.request.path.split('?').next().unwrap_or_default();
    if path.trim_end_matches('/').ends_with("/_count") {
        let (s, e) = (surch.body.get("count"), es.body.get("count"));
        if !s.is_some_and(Value::is_u64) || s != e {
            push("count", json!(s), json!(e));
        }
        return out;
    }

    let scores = if strict {
        let s = serde_json::from_str::<ScoreResponse>(&surch.raw_text);
        let e = serde_json::from_str::<ScoreResponse>(&es.raw_text);
        match (s, e) {
            (Ok(s), Ok(e)) => Some((s, e)),
            (s, e) => {
                push("scores.parse", json!(s.is_ok()), json!(e.is_ok()));
                None
            }
        }
    } else {
        None
    };
    if !path.trim_end_matches('/').ends_with("/_msearch") {
        out.extend(diff_projection(
            entry,
            "",
            entry.request.body.as_ref().unwrap_or(&Value::Null),
            &surch.body,
            &es.body,
            scores.as_ref().map(|(s, e)| (&s.hits, &e.hits)),
        ));
        return out;
    }

    let lines = entry.request.body_ndjson.as_deref().unwrap_or_default();
    let expected = lines.len().div_ceil(2);
    let (Some(s), Some(e)) = (
        surch.body["responses"].as_array(),
        es.body["responses"].as_array(),
    ) else {
        push(
            "responses",
            json!(surch.body["responses"].is_array()),
            json!(es.body["responses"].is_array()),
        );
        return out;
    };
    if s.len() != expected || e.len() != expected {
        push("responses.len", json!(s.len()), json!(e.len()));
    }
    for (i, (s, e)) in s.iter().zip(e).enumerate() {
        let prefix = format!("responses[{i}].");
        let query = lines.get(2 * i + 1).unwrap_or(&Value::Null);
        let tokens = scores
            .as_ref()
            .and_then(|(s, e)| Some((&s.responses.get(i)?.hits, &e.responses.get(i)?.hits)));
        out.extend(diff_projection(entry, &prefix, query, s, e, tokens));
    }
    out
}

/// Shared axes for one _search or one numbered _msearch response.
fn diff_projection(
    entry: &ReplayRequest,
    prefix: &str,
    query: &Value,
    s: &Value,
    e: &Value,
    scores: Option<(&Scores, &Scores)>,
) -> Vec<Divergence> {
    let mut out = Vec::new();
    let mut push = |axis: &str, surch_value: Value, es_value: Value| {
        out.push(Divergence {
            request_name: entry.name.clone(),
            axis: format!("{prefix}{axis}"),
            surch_value,
            es_value,
        });
    };
    if s.get("status") != e.get("status") {
        push("status", s["status"].clone(), e["status"].clone());
    }
    if s.get("error").is_some() || e.get("error").is_some() {
        let normalized = |side: &Value| {
            side.get("error").cloned().map(|mut err| {
                normalize_node_ids(&mut err);
                err
            })
        };
        let (a, b) = (normalized(s), normalized(e));
        if a != b {
            push("error", json!(a), json!(b));
        }
        return out;
    }
    for key in ["value", "relation"] {
        let (a, b) = (s["hits"]["total"].get(key), e["hits"]["total"].get(key));
        if a != b {
            push(&format!("hits.total.{key}"), json!(a), json!(b));
        }
    }
    let names = [s, e]
        .into_iter()
        .filter_map(|body| body["aggregations"].as_object())
        .flat_map(|aggs| aggs.keys())
        .collect::<BTreeSet<_>>();
    for name in names {
        let (a, b) = (s["aggregations"].get(name), e["aggregations"].get(name));
        if a != b {
            push(&format!("aggregations.{name}"), json!(a), json!(b));
        }
    }

    let (Some(a), Some(b)) = (s["hits"]["hits"].as_array(), e["hits"]["hits"].as_array()) else {
        push(
            "hits.hits",
            json!(s["hits"]["hits"].is_array()),
            json!(e["hits"]["hits"].is_array()),
        );
        return out;
    };
    let (left, right) = (HitPage::new(a), HitPage::new(b));
    // A replay top ID describes the first item of a batch.
    let check_top = (prefix.is_empty() || prefix == "responses[0].")
        && entry
            .expected
            .as_ref()
            .is_some_and(|exp| exp.top_id.is_some());
    let strict = scores.is_some();
    let ordered = |(x, y): (&Value, &Value)| x["_id"] == y["_id"] || tied(x, y, query);
    if !same_membership(&left, &right, query, &e["hits"]["total"])
        || (strict && !a.iter().zip(b).all(ordered))
    {
        push("hits.hits[*]._id", left.ids(), right.ids());
    } else if !strict && check_top && !a.iter().zip(b).take(1).all(ordered) {
        push("hits.hits[0]._id", a[0]["_id"].clone(), b[0]["_id"].clone());
    }

    for (&id, &i) in &left.positions {
        let Some(&j) = right.positions.get(id) else {
            continue;
        };
        for field in ["_source", "sort"] {
            if a[i].get(field) != b[j].get(field) {
                push(
                    &format!("hits.hits[{i}].{field}"),
                    a[i][field].clone(),
                    b[j][field].clone(),
                );
            }
        }
    }

    if let Some((s, e)) = scores {
        diff_scores(s, e, &left, &right, push);
    }
    out
}

/// Match score tokens by ID, including when a field tie changes the
/// ordering of distinct scores. Pair replacements in boundary order.
fn diff_scores(
    s: &Scores,
    e: &Scores,
    left: &HitPage,
    right: &HitPage,
    mut push: impl FnMut(&str, Value, Value),
) {
    // Keep the first example per axis, even when many scores drift.
    let mut reported = BTreeSet::new();
    let mut compare = |key: &'static str, i: Option<usize>, j: Option<usize>| {
        let (x, y) = (s.token(i), e.token(j));
        if x == y {
            return;
        }
        let axis = if token_f32_bits(x) != token_f32_bits(y) {
            "bits"
        } else {
            "text"
        };
        if reported.insert((key, axis)) {
            push(
                &format!("scores.{key}.{axis}"),
                json!({"index":i,"token":x}),
                json!({"index":j,"token":y}),
            );
        }
    };
    compare("max_score", None, None);
    let mut replacements = right.unmatched(left).into_iter();
    for (i, hit) in left.hits.iter().enumerate() {
        let j = hit["_id"]
            .as_str()
            .and_then(|id| right.positions.get(id).copied())
            .or_else(|| replacements.next());
        if let Some(j) = j {
            compare("_score", Some(i), Some(j));
        }
    }
    if s.hits.len() != e.hits.len() {
        push(
            "scores._score.count",
            json!(s.hits.len()),
            json!(e.hits.len()),
        );
    }
}

/// POST one replay entry to a single engine and return the captured
/// [`EngineResponse`]. Handles both the `body` (single JSON document)
/// and `body_ndjson` (line-delimited; used by `_msearch`) forms. The
/// `?scroll=…` query param is part of `entry.request.path` already and
/// flows through unchanged.
///
/// Non-2xx responses are NOT errors — they are recorded as a normal
/// `EngineResponse` so [`diff_responses`] can surface them as divergence
/// records. Only transport-level failures (timeouts, DNS, body read)
/// bubble up as `Err`.
async fn post_search(
    client: &Client,
    url: &str,
    spec: &matchid_replay::RequestSpec,
) -> Result<EngineResponse, String> {
    let method = spec.method.to_uppercase();
    let method = match method.as_str() {
        "POST" => reqwest::Method::POST,
        "GET" => reqwest::Method::GET,
        _ => return Err(format!("unsupported method: {}", spec.method)),
    };

    let req = if let Some(body) = &spec.body {
        client
            .request(method.clone(), url)
            .header("Content-Type", "application/json")
            .json(body)
    } else if let Some(ndjson) = &spec.body_ndjson {
        let mut buf = String::new();
        for line in ndjson {
            buf.push_str(&serde_json::to_string(line).map_err(|e| format!("ndjson encode: {e}"))?);
            buf.push('\n');
        }
        client
            .request(method.clone(), url)
            .header("Content-Type", "application/x-ndjson")
            .body(buf)
    } else {
        // The request's own method: a body-less GET is a get, not an index.
        client.request(method.clone(), url)
    };

    let resp = req
        .send()
        .await
        .map_err(|e| format!("{method} {url}: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("read body {url}: {e}"))?;
    // Best-effort parse: Elasticsearch error envelopes are valid JSON, so the
    // common case still gives a structured body for the report.
    let body = serde_json::from_str(&text).unwrap_or(Value::Null);
    Ok(EngineResponse {
        status,
        body,
        raw_text: text,
    })
}

/// Assemble the `surch.bench.b1_oracle.v1` envelope.
fn build_report(cli: &Cli, total: usize, skipped: usize, divergences: &[Divergence]) -> Value {
    let generated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    json!({
        "schema": SCHEMA,
        "generated_at": generated_at,
        "surch_url": cli.url_surch,
        "es_url": cli.url_es,
        "total_requests": total,
        "skipped_count": skipped,
        "divergence_count": divergences.len(),
        "divergences": divergences.iter().map(Divergence::to_json).collect::<Vec<_>>(),
    })
}

fn write_report(path: &Path, report: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("create_dir_all {:?}: {e}", parent))?;
        }
    }
    let serialized =
        serde_json::to_string_pretty(report).map_err(|e| format!("serialise report: {e}"))?;
    fs::write(path, serialized).map_err(|e| format!("write {:?}: {e}", path))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `surch.bench.b1_oracle.v1` envelope must round-trip through
    /// `serde_json::Value` without loss — this guards the schema
    /// against accidental non-JSON insertions (e.g. NaN floats).
    #[test]
    fn envelope_round_trips() {
        let cli = Cli {
            url_surch: "http://surch:9200".into(),
            url_es: "http://es:9200".into(),
            mapping: PathBuf::from(DEFAULT_MAPPING),
            slice: PathBuf::from(DEFAULT_SLICE),
            rewrites: None,
            replay: PathBuf::from(DEFAULT_REPLAY),
            out: PathBuf::from(DEFAULT_OUT),
            skip_bootstrap: true,
            strict_hits: false,
            force_merge: false,
        };
        let divs = vec![Divergence {
            request_name: "adv_nom_prenoms_date".into(),
            axis: "hits.total.value".into(),
            surch_value: json!(1),
            es_value: json!(2),
        }];
        let report = build_report(&cli, 30, 0, &divs);
        let serialized = serde_json::to_string(&report).expect("envelope must serialise");
        let parsed: Value = serde_json::from_str(&serialized).expect("envelope must round-trip");
        assert_eq!(parsed["schema"], SCHEMA);
        assert_eq!(parsed["total_requests"], 30);
        assert_eq!(parsed["divergence_count"], 1);
        assert_eq!(
            parsed["divergences"][0]["request_name"],
            "adv_nom_prenoms_date"
        );
    }

    #[test]
    fn only_the_short_date_prefix_rewrite_failure_is_exempt() {
        let replay: Replay = serde_json::from_str(include_str!(
            "../../../../tests/matchid_compat/replays/deces_v1.json"
        ))
        .unwrap();
        let entry = replay
            .requests
            .into_iter()
            .find(|entry| entry.name == SHORT_PREFIX_ENTRY)
            .unwrap();
        let surch = ok_response(&json!({"hits":{"total":{"value":2176,"relation":"eq"},
            "hits": (1..=5).map(|id| json!({"_id":id.to_string(),"_source":{"DATE_NAISSANCE":"19400101"}})).collect::<Vec<_>>()
        }}).to_string());
        let mut es = ok_response(
            r#"{"status":500,"error":{"root_cause":[{"type":"null_pointer_exception","reason":"MultiTermQuery.rewriteMethod is null"}]}}"#,
        );
        es.status = 500;
        assert!(diff_responses(&entry, &surch, &es, false).is_empty());
        assert!(!diff_responses(&entry, &ok_response("{}"), &es, false).is_empty());
        assert!(!diff_responses(&entry, &es, &surch, false).is_empty());
        assert!(!diff_responses(&synth_entry("sort_nom_desc"), &surch, &es, false).is_empty());
        let mut changed = surch.clone();
        changed.body["hits"]["total"]["value"] = json!(0);
        assert!(!diff_responses(&entry, &changed, &surch, false).is_empty());
        assert!(!diff_responses(&entry, &changed, &es, false).is_empty());
        es.body["error"]["root_cause"][0]["reason"] = json!("unrelated");
        assert!(!diff_responses(&entry, &surch, &es, false).is_empty());
    }

    fn page() -> Value {
        json!({"hits":{"total":{"value":3,"relation":"eq"},"hits":[
            {"_id":"a","sort":["Z",1],"_source":{"nom":"Z"}},
            {"_id":"b","sort":["A",2],"_source":{"nom":"A"}},
            {"_id":"c","sort":["A",2],"_source":{"nom":"A"}}
        ]}})
    }

    // Exercise a non-first item, with different pagination in the first body.
    fn compare_page(
        query: &Value,
        s: &Value,
        e: &Value,
        multi: bool,
        strict: bool,
    ) -> Vec<Divergence> {
        let mut entry = synth_entry("sort_nom_desc");
        if multi {
            entry.request.path = "/_msearch".into();
            entry.request.body = None;
            entry.request.body_ndjson = Some(vec![json!({}), json!({}), json!({}), query.clone()]);
        } else {
            entry.request.body = Some(query.clone());
        }
        let wrap = |body: &Value| {
            let mut response = ok_response(&body.to_string());
            if multi {
                let mut item = body.clone();
                if item.get("status").is_none() {
                    item["status"] = json!(200);
                }
                ok_response(
                    &json!({"responses":[{"status":200,"hits":{"hits":[]}}, item]}).to_string(),
                )
            } else {
                response.status = body["status"].as_u64().unwrap_or(200) as u16;
                response
            }
        };
        diff_responses(&entry, &wrap(s), &wrap(e), strict)
    }

    #[test]
    fn search_and_msearch_catch_single_axis_mutations_in_both_modes() {
        let es = page();
        let query = json!({"size":3,"sort":["NOM","rank"]});
        let mut missed = Vec::new();
        for multi in [false, true] {
            for strict in [false, true] {
                assert!(compare_page(&query, &es, &es, multi, strict).is_empty());
                for (axis, path, value) in [
                    ("sort", "/hits/hits/2/sort/1", json!(3)),
                    ("source", "/hits/hits/1/_source/nom", json!("wrong")),
                    ("membership in uncut tie", "/hits/hits/2/_id", json!("d")),
                    ("duplicate", "/hits/hits/2/_id", json!("b")),
                    ("value", "/hits/total/value", json!(4)),
                    ("relation", "/hits/total/relation", json!("gte")),
                    ("status", "/status", json!(201)),
                    ("hit count", "/hits/hits", json!([])),
                ] {
                    let mut s = es.clone();
                    if path == "/status" {
                        s["status"] = value;
                    } else {
                        *s.pointer_mut(path).unwrap() = value;
                    }
                    let diffs = compare_page(&query, &s, &es, multi, strict);
                    if diffs.is_empty()
                        || (multi && !diffs.iter().any(|d| d.axis.starts_with("responses[1].")))
                    {
                        missed.push((axis, multi, strict));
                    }
                }
            }
        }
        assert!(missed.is_empty(), "missed (axis, multi, strict) {missed:?}");
    }

    #[test]
    fn msearch_checks_cardinality_and_error_items_even_on_index_paths() {
        let mut entry = synth_entry("bulk");
        entry.request.path = "/deces/_msearch?typed_keys=true".into();
        entry.request.body = None;
        entry.request.body_ndjson = Some(vec![json!({}), json!({})]);
        let array = |items: Value| ok_response(&json!({"responses":items}).to_string());
        let es = array(json!([{"status":400,"error":{"type":"bad"}}]));
        for strict in [false, true] {
            for items in [
                json!([]),
                json!([es.body["responses"][0], {}]),
                json!([{"status":400}]),
                json!([{"status":500,"error":{"type":"bad"}}]),
                json!([{"status":400,"error":{"type":"other"}}]),
            ] {
                assert!(!diff_responses(&entry, &array(items), &es, strict).is_empty());
            }
            let empty = array(json!([]));
            assert!(!diff_responses(&entry, &empty, &empty, strict).is_empty());
            assert!(!diff_responses(&entry, &ok_response("{}"), &empty, strict).is_empty());
            assert!(diff_responses(&entry, &es, &es, strict).is_empty());
        }
    }

    #[test]
    fn strict_order_only_allows_permutations_within_a_tie() {
        let es = page();
        let query = json!({"size":3,"sort":["NOM","rank"]});
        for multi in [false, true] {
            let mut s = es.clone();
            s["hits"]["hits"].as_array_mut().unwrap().swap(1, 2);
            assert!(compare_page(&query, &s, &es, multi, true).is_empty());
            s["hits"]["hits"].as_array_mut().unwrap().swap(0, 1);
            assert!(!compare_page(&query, &s, &es, multi, true).is_empty());
            assert!(compare_page(&query, &s, &es, multi, false).is_empty());
        }
    }

    #[test]
    fn membership_requires_a_cut_at_the_matching_edge_with_the_same_full_key() {
        for multi in [false, true] {
            for strict in [false, true] {
                let mut es = page();
                es["hits"]["total"]["value"] = json!(4);
                let end = json!({"size":3,"sort":["NOM","rank"]});
                let start = json!({"from":1,"size":3,"sort":["NOM","rank"]});
                let mut s = es.clone();
                s["hits"]["hits"][1]["_id"] = json!("d");
                assert!(compare_page(&end, &s, &es, multi, strict).is_empty());
                assert!(!compare_page(&start, &s, &es, multi, strict).is_empty());
                s["hits"]["hits"][1]["sort"][1] = json!(3);
                assert!(!compare_page(&end, &s, &es, multi, strict).is_empty());
                let mut s = es.clone();
                s["hits"]["hits"][0]["_id"] = json!("d");
                assert!(compare_page(&start, &s, &es, multi, strict).is_empty());
                assert!(!compare_page(&end, &s, &es, multi, strict).is_empty());
            }
        }
    }

    #[test]
    fn score_ties_need_present_bit_identical_scores() {
        let query = json!({"size":2});
        let es = json!({"hits":{"total":{"value":3,"relation":"eq"},"hits":[
            {"_id":"a","_score":1.0},{"_id":"b","_score":1.0}
        ]}});
        for multi in [false, true] {
            let mut s = es.clone();
            s["hits"]["hits"].as_array_mut().unwrap().swap(0, 1);
            assert!(compare_page(&query, &s, &es, multi, true).is_empty());
            s["hits"]["hits"][1]["_id"] = json!("c");
            for strict in [false, true] {
                assert!(compare_page(&query, &s, &es, multi, strict).is_empty());
                let mut different = s.clone();
                different["hits"]["hits"][1]["_score"] = json!(1.0000001);
                assert!(!compare_page(&query, &different, &es, multi, strict).is_empty());
                let mut no_score = es.clone();
                no_score["hits"]["hits"][1]["_score"] = Value::Null;
                different["hits"]["hits"][1]["_score"] = Value::Null;
                assert!(!compare_page(&query, &different, &no_score, multi, strict).is_empty());
            }
        }
    }

    /// Helper: synthesise a `ReplayRequest` with the given name and a
    /// trivial `_search` POST body. Used by the non-2xx unit test.
    fn synth_entry(name: &str) -> ReplayRequest {
        let json_str = format!(
            r#"{{
                "name": "{name}",
                "request": {{
                    "method": "POST",
                    "path": "/deces/_search",
                    "body": {{ "query": {{ "match_all": {{}} }} }}
                }}
            }}"#
        );
        serde_json::from_str(&json_str).expect("synthetic replay entry must parse")
    }

    /// A non-2xx response from ES (with a 2xx from Surch) must be
    /// surfaced as `http.status` + `http.body` divergences rather than
    /// panicking. The report must still be emittable, and the gate
    /// must also catch regressions on sort_nom_desc.
    #[test]
    fn non_2xx_response_emits_divergence_and_report() {
        let entry = synth_entry("sort_nom_desc_test_only");
        let surch_ok = EngineResponse {
            status: 200,
            body: json!({
                "hits": { "total": { "value": 1000, "relation": "eq" }, "hits": [] }
            }),
            raw_text: String::new(),
        };
        let es_400_body = json!({
            "error": {
                "type": "illegal_argument_exception",
                "reason": "Text fields are not optimised for sorting"
            },
            "status": 400
        });
        let es_err = EngineResponse {
            status: 400,
            body: es_400_body.clone(),
            raw_text: es_400_body.to_string(),
        };

        let divs = diff_responses(&entry, &surch_ok, &es_err, false);
        assert_eq!(divs.len(), 2, "expected status + body divergences");
        let axes: Vec<&str> = divs.iter().map(|d| d.axis.as_str()).collect();
        assert!(axes.contains(&"http.status"));
        assert!(axes.contains(&"http.body"));
        let status_div = divs.iter().find(|d| d.axis == "http.status").unwrap();
        assert_eq!(status_div.surch_value, json!(200));
        assert_eq!(status_div.es_value, json!(400));

        assert_eq!(
            diff_responses(&synth_entry("sort_nom_desc"), &surch_ok, &es_err, false).len(),
            2
        );

        // The report-emission contract: build + write must succeed
        // even when the divergence list is non-empty, and the JSON on
        // disk must round-trip with the right divergence count.
        let cli = Cli {
            url_surch: "http://surch:9200".into(),
            url_es: "http://es:9200".into(),
            mapping: PathBuf::from(DEFAULT_MAPPING),
            slice: PathBuf::from(DEFAULT_SLICE),
            rewrites: None,
            replay: PathBuf::from(DEFAULT_REPLAY),
            out: PathBuf::from(DEFAULT_OUT),
            skip_bootstrap: true,
            strict_hits: false,
            force_merge: false,
        };
        let report = build_report(&cli, 30, 0, &divs);
        assert_eq!(report["divergence_count"], 2);
        assert_eq!(report["schema"], SCHEMA);

        let tmp = std::env::temp_dir().join(format!(
            "b1_oracle_test_{}_{}.json",
            std::process::id(),
            // crude per-test salt so concurrent test runs do not clash
            line!()
        ));
        write_report(&tmp, &report).expect("report must write");
        let on_disk = fs::read_to_string(&tmp).expect("report must be readable");
        let parsed: Value = serde_json::from_str(&on_disk).expect("report must be valid JSON");
        assert_eq!(parsed["divergence_count"], 2);
        let _ = fs::remove_file(&tmp);
    }

    fn ok_response(raw: &str) -> EngineResponse {
        EngineResponse {
            status: 200,
            body: serde_json::from_str(raw).expect("test body must be JSON"),
            raw_text: raw.to_string(),
        }
    }

    #[test]
    fn strict_scores_follow_ids_in_field_ties_and_distinguish_missing_from_null() {
        let mut es = page();
        let query = json!({"size":3,"sort":["NOM","rank"],"track_scores":true});
        es["hits"]["hits"][1]["_score"] = json!(2.0);
        es["hits"]["hits"][2]["_score"] = json!(1.0);
        es["hits"]["hits"][0]["_score"] = Value::Null;
        for multi in [false, true] {
            let mut s = es.clone();
            s["hits"]["hits"].as_array_mut().unwrap().swap(1, 2);
            assert!(compare_page(&query, &s, &es, multi, true).is_empty());
            s["hits"]["hits"][1]["_score"] = json!(1.0000001);
            assert!(compare_page(&query, &s, &es, multi, false).is_empty());
            assert!(compare_page(&query, &s, &es, multi, true)
                .iter()
                .any(|d| d.axis.ends_with("scores._score.bits")));
            let mut missing = es.clone();
            missing["hits"]["hits"][0]
                .as_object_mut()
                .unwrap()
                .remove("_score");
            assert!(!compare_page(&query, &missing, &es, multi, true).is_empty());
        }
    }

    #[test]
    fn transport_status_and_item_status_are_independent() {
        let mut entry = synth_entry("bulk");
        entry.request.path = "/_msearch".into();
        entry.request.body = None;
        entry.request.body_ndjson = Some(vec![json!({}), json!({})]);
        let es = ok_response(r#"{"responses":[{"status":200,"hits":{"hits":[]}}]}"#);
        let mut surch = es.clone();
        surch.status = 201;
        for strict in [false, true] {
            let diffs = diff_responses(&entry, &surch, &es, strict);
            assert_eq!(diffs.len(), 1);
            assert_eq!(diffs[0].axis, "http.status");
        }
    }

    #[test]
    fn raw_value_tokens_keep_engine_text_and_separate_keys() {
        let raw = r#"{"hits":{"max_score":1.0E-4,"hits":[{"_id":"a","_score":1.0E-4},{"_id":"b","_score": null}]}}"#;
        let response: ScoreResponse = serde_json::from_str(raw).unwrap();
        assert_eq!(response.hits.token(None), "1.0E-4");
        assert_eq!(response.hits.token(Some(0)), "1.0E-4");
        assert_eq!(response.hits.token(Some(1)), "null");
        assert_eq!(token_f32_bits("1.0E-4"), Some(1.0e-4f32.to_bits()));
        assert_eq!(token_f32_bits("null"), None);
    }

    #[test]
    fn strict_hits_reports_order_bits_and_text() {
        let entry = synth_entry("strict_probe");
        let es = ok_response(
            r#"{"hits":{"total":{"value":2,"relation":"eq"},"max_score":0.33333334,"hits":[{"_id":"a","_score":0.33333334},{"_id":"b","_score":1.0E-4}]}}"#,
        );
        // Same totals, swapped order, one score one ulp off, one score
        // written with another text for the same float.
        let surch = ok_response(
            r#"{"hits":{"total":{"value":2,"relation":"eq"},"max_score":0.33333334,"hits":[{"_id":"b","_score":0.33333337},{"_id":"a","_score":0.0001}]}}"#,
        );
        assert!(diff_responses(&entry, &surch, &es, false).is_empty());
        let axes: Vec<String> = diff_responses(&entry, &surch, &es, true)
            .into_iter()
            .map(|d| d.axis)
            .collect();
        assert_eq!(axes, vec!["hits.hits[*]._id", "scores._score.bits"]);

        let surch_text_only = ok_response(
            r#"{"hits":{"total":{"value":2,"relation":"eq"},"max_score":0.33333334,"hits":[{"_id":"a","_score":0.33333334},{"_id":"b","_score":0.0001}]}}"#,
        );
        let axes: Vec<String> = diff_responses(&entry, &surch_text_only, &es, true)
            .into_iter()
            .map(|d| d.axis)
            .collect();
        assert_eq!(axes, vec!["scores._score.text"]);
        assert!(diff_responses(&entry, &es, &es, true).is_empty());
    }

    #[test]
    fn strict_hits_compares_msearch_responses_one_by_one() {
        let entry: ReplayRequest = serde_json::from_str(
            r#"{"name":"msearch_probe","request":{"method":"POST","path":"/_msearch","body_ndjson":[{},{},{},{}]}}"#,
        )
        .expect("synthetic msearch entry must parse");
        let es = ok_response(
            r#"{"responses":[{"hits":{"total":{"value":1,"relation":"eq"},"max_score":2.0,"hits":[{"_id":"a","_score":2.0}]}},{"hits":{"total":{"value":0,"relation":"eq"},"max_score":null,"hits":[]}}]}"#,
        );
        let surch = ok_response(
            r#"{"responses":[{"hits":{"total":{"value":1,"relation":"eq"},"max_score":2.0,"hits":[{"_id":"a","_score":2.0}]}},{"hits":{"total":{"value":1,"relation":"eq"},"max_score":1.5,"hits":[{"_id":"c","_score":1.5}]}}]}"#,
        );
        assert!(!diff_responses(&entry, &surch, &es, false).is_empty());
        let axes: Vec<String> = diff_responses(&entry, &surch, &es, true)
            .into_iter()
            .map(|d| d.axis)
            .collect();
        assert_eq!(
            axes,
            vec![
                "responses[1].hits.total.value",
                "responses[1].hits.hits[*]._id",
                "responses[1].scores.max_score.bits",
                "responses[1].scores._score.count",
            ]
        );
    }

    #[test]
    fn cli_parses_rewrites_and_force_merge() {
        let cli = Cli::parse_from([
            "--strict-hits",
            "--force-merge",
            "--url-surch",
            "http://127.0.0.1:7706",
            "--url-es",
            "http://127.0.0.1:9200",
            "--mapping",
            "tests/matchid_compat/deces/mapping_real.json",
            "--slice",
            "tests/matchid_compat/deces/slice-10000-backend.ndjson.gz",
            "--rewrites",
            "tests/matchid_compat/deces/slice-54-rewrites.ndjson.gz",
            "--replay",
            "tests/matchid_compat/replays/deces_backend.json",
            "--out",
            "reports/b1-oracle-rewrites.json",
        ])
        .expect("target invocation must parse");
        assert!(cli.strict_hits);
        assert!(cli.force_merge);
        assert_eq!(
            cli.rewrites,
            Some(PathBuf::from(
                "tests/matchid_compat/deces/slice-54-rewrites.ndjson.gz"
            ))
        );
        assert!(Cli::parse_from([
            "--url-surch",
            "http://a",
            "--url-es",
            "http://b",
            "--rewrites"
        ])
        .is_err());
    }

    #[test]
    fn merge_state_parsers_read_surch_and_es_payloads() {
        assert_eq!(
            parse_cat_deleted_docs(&json!([{"docs.deleted": "0"}])).unwrap(),
            0
        );
        assert_eq!(
            parse_cat_deleted_docs(&json!([{"docs.deleted": "54"}])).unwrap(),
            54
        );
        assert_eq!(
            parse_cat_deleted_docs(&json!([{"docs.deleted": 0}])).unwrap(),
            0
        );
        assert!(parse_cat_deleted_docs(&json!([])).is_err());
        assert!(parse_cat_deleted_docs(&json!([{"docs.deleted": "nope"}])).is_err());

        let metrics = concat!(
            "surch_index_segment_count{index=\"other\"} 3\n",
            "surch_index_segment_count{index=\"deces\"} 1\n",
        );
        assert_eq!(
            parse_prometheus_gauge(metrics, "surch_index_segment_count", "deces"),
            Some(1)
        );
        assert_eq!(
            parse_prometheus_gauge(
                "surch_index_segment_count{index=\"deces\"} 2.0\n",
                "surch_index_segment_count",
                "deces",
            ),
            Some(2)
        );
        assert_eq!(
            parse_prometheus_gauge(metrics, "surch_index_segment_count", "missing"),
            None
        );

        let es_stats = json!({
            "_all": {"primaries": {"segments": {"count": 1}}},
            "indices": {"deces": {"primaries": {"segments": {"count": 1}}}}
        });
        assert_eq!(parse_es_segment_count(&es_stats, "deces").unwrap(), 1);
        assert!(parse_es_segment_count(&json!({}), "deces").is_err());
        assert!(check_shards_ok(
            "POST",
            "/deces/_forcemerge",
            &json!({"_shards": {"failed": 0}})
        )
        .is_ok());
        assert!(check_shards_ok(
            "POST",
            "/deces/_forcemerge",
            &json!({"_shards": {"failed": 1}})
        )
        .is_err());
    }

    #[test]
    fn count_endpoint_compares_numeric_count_in_both_modes() {
        let entry: ReplayRequest = serde_json::from_str(
            r#"{"name":"count_age","request":{"method":"POST","path":"/deces/_count","body":{"query":{"term":{"AGE_DECES":87}}}}}"#,
        )
        .expect("synthetic count entry must parse");
        let c3 = ok_response(
            r#"{"count":3,"_shards":{"total":1,"successful":1,"skipped":0,"failed":0}}"#,
        );
        let c2 = ok_response(
            r#"{"count":2,"_shards":{"total":1,"successful":1,"skipped":0,"failed":0}}"#,
        );
        let missing =
            ok_response(r#"{"_shards":{"total":1,"successful":1,"skipped":0,"failed":0}}"#);
        for strict in [false, true] {
            assert!(diff_responses(&entry, &c3, &c3, strict).is_empty());
            let diffs = diff_responses(&entry, &c2, &c3, strict);
            assert_eq!(diffs.len(), 1);
            assert_eq!(diffs[0].axis, "count");
            assert_eq!(diffs[0].surch_value, json!(2));
            assert_eq!(diffs[0].es_value, json!(3));
            let missing_diffs = diff_responses(&entry, &missing, &missing, strict);
            assert_eq!(missing_diffs.len(), 1);
            assert_eq!(missing_diffs[0].axis, "count");
        }
    }
}
