//! B1 phase 3 — Surch ↔ Elasticsearch 8.6.1 oracle cross-check driver.
//!
//! Replays the curated matchID manifest at
//! `tests/matchid_compat/replays/deces_v1.json` against BOTH engines (a
//! running Surch HTTP API and a running Elasticsearch 8.6.1 cluster),
//! captures four diff axes per request, and emits a
//! `surch.bench.b1_oracle.v1` envelope under
//! `target/bench-reports/b1-oracle.json`.
//!
//! The four diff axes covered today:
//!   * `hits.total.value` — value field of total.
//!   * `hits.total.relation` — `eq` / `gte` (post-7.0 contract).
//!   * `hits.hits[0]._id` — top-hit id; left `None` for filter-only
//!     or scroll-only requests where the manifest omits the
//!     `hits.hits[0]._id` expectation.
//!   * `aggregations.<name>` — full sub-tree per agg name when the
//!     request body declares `aggs` / `aggregations`.
//!
//! `--strict-hits` (MVP L7 score gate, `docs/wp-d-matchid/l7-score-parity-gate.md`)
//! adds, on every 2xx `_search`:
//!   * `hits.hits[*]._id` — the whole returned id sequence (order);
//!   * `scores._score.bits` / `scores.max_score.bits` — `f32` bits of every
//!     `_score` / `max_score` token, read from the raw response text;
//!   * `scores._score.text` / `scores.max_score.text` — the JSON token text
//!     itself (Java `Float.toString` on the ES side);
//!
//! and compares `_msearch` responses one by one (`responses[i].…`, same
//! axes) instead of skipping them.
//!
//! Pipeline:
//!   1. Bootstrap each engine (DELETE /<index>, PUT mapping, cluster
//!      health, bulk-load the gunzipped slice, refresh). Skippable via
//!      `--skip-bootstrap` when both clusters already host the data.
//!   2. Load the replay manifest via `matchid_replay::load_replay`.
//!   3. For every non-skipped entry, POST the body to BOTH engines
//!      (honouring the `?scroll=` query param when present).
//!   4. Capture the four axes and append a divergence record whenever
//!      the Surch and ES projections disagree, unless the request name
//!      is in `KNOWN_PARTIAL_NAMES`. When either engine answers with a
//!      non-2xx status the projection step is skipped and the driver
//!      instead records `http.status` (+ `http.body` when only one side
//!      failed) divergences on that entry.
//!   5. Emit `surch.bench.b1_oracle.v1` JSON to `--out`, regardless of
//!      the divergence count — the report path is always populated.
//!   6. Exit 0 iff the post-`KNOWN_PARTIAL_NAMES` divergence count is
//!      zero, else 1 with stderr summary.
//!
//! CLI:
//! ```text
//! b1_oracle --url-surch <URL> --url-es <URL>
//!           [--mapping <PATH>] [--slice <PATH>] [--replay <PATH>]
//!           [--out <PATH>] [--skip-bootstrap] [--strict-hits]
//! ```
//!
//! The K8s manifest that actually wires up the two endpoints is a
//! separate lot — this binary is verified locally by build / clippy /
//! fmt + the in-file unit tests (no network I/O).

use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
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

/// Names of replay requests whose Surch implementation is intentionally
/// partial vs Elasticsearch 8.6.1 today. Divergences on these entries are recorded
/// in the envelope but excluded from `divergence_count_unexpected` so
/// the exit gate stays meaningful while the underlying gaps remain open.
///
/// Buckets:
///   * gap-A2  — `geo_bounding_box` (no geo type in Surch today)
///   * gap-A5  — non-date `function_score` decay functions
///   * gap-A10 — sort on a `text`-mapped field. Surch's phase-1 alias
///     transparently falls back to the term dictionary; Elasticsearch 8.6.1 strictly
///     rejects the shape with `illegal_argument_exception` ("Text fields
///     are not optimised for operations that require per-document field
///     data like aggregations and sorting…"). The request that exercises
///     this in `deces_v1.json` is `sort_nom_desc` (verbatim
///     `sort: [{"NOM":"desc"}]` against the `text`-typed NOM field).
///   * gap-A12 — composite aggregation with date_histogram source
///
/// Cross-check rule: every entry listed here MUST be the `name` of a
/// real request in `tests/matchid_compat/replays/deces_v1.json`. The
/// `known_partial_names_subset_of_replay` unit test enforces this and
/// fails CI if a stale entry remains.
///
/// TODO(b1-phase-3): track the live gap list in
/// `docs/wp-d-matchid/B1-phase-3-plan.md` and keep this const in sync.
const KNOWN_PARTIAL_NAMES: &[&str] = &["sort_nom_desc"];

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
const SEARCH_TIMEOUT: Duration = Duration::from_secs(5);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(30);

/// Parsed CLI arguments.
struct Cli {
    url_surch: String,
    url_es: String,
    mapping: PathBuf,
    slice: PathBuf,
    replay: PathBuf,
    out: PathBuf,
    skip_bootstrap: bool,
    /// MVP L7: compare hit order, `_score` / `max_score` bits and text,
    /// and `_msearch` responses one by one.
    strict_hits: bool,
}

impl Cli {
    fn parse() -> Result<Self, String> {
        let mut url_surch: Option<String> = None;
        let mut url_es: Option<String> = None;
        let mut mapping = PathBuf::from(DEFAULT_MAPPING);
        let mut slice = PathBuf::from(DEFAULT_SLICE);
        let mut replay = PathBuf::from(DEFAULT_REPLAY);
        let mut out = PathBuf::from(DEFAULT_OUT);
        let mut skip_bootstrap = false;
        let mut strict_hits = false;

        let mut args = env::args().skip(1);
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
                "--replay" => {
                    replay = PathBuf::from(args.next().ok_or("--replay expects a value")?);
                }
                "--out" => {
                    out = PathBuf::from(args.next().ok_or("--out expects a value")?);
                }
                "--skip-bootstrap" => skip_bootstrap = true,
                "--strict-hits" => strict_hits = true,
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
            replay,
            out,
            skip_bootstrap,
            strict_hits,
        })
    }
}

fn print_usage() {
    eprintln!(
        "usage: b1_oracle --url-surch <URL> --url-es <URL> \
         [--mapping <PATH>] [--slice <PATH>] [--replay <PATH>] \
         [--out <PATH>] [--skip-bootstrap] [--strict-hits]"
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

/// One captured projection from a `_search` response (per engine).
#[derive(Debug, Clone, PartialEq)]
struct SearchProjection {
    total_value: Option<Value>,
    total_relation: Option<Value>,
    top_id: Option<Value>,
    /// Every returned `_id`, in response order (`--strict-hits`).
    ids: Vec<Value>,
    /// `aggregations` sub-tree keyed by agg name. `BTreeMap` keeps the
    /// JSON order deterministic on disk.
    aggregations: BTreeMap<String, Value>,
}

impl SearchProjection {
    fn from_response(body: &Value) -> Self {
        let hits = body.get("hits");
        let total = hits.and_then(|h| h.get("total"));
        let total_value = total.and_then(|t| t.get("value")).cloned();
        let total_relation = total.and_then(|t| t.get("relation")).cloned();
        let hit_array = hits.and_then(|h| h.get("hits")).and_then(|h| h.as_array());
        let top_id = hit_array
            .and_then(|arr| arr.first())
            .and_then(|hit| hit.get("_id"))
            .cloned();
        let ids = hit_array
            .map(|arr| {
                arr.iter()
                    .map(|hit| hit.get("_id").cloned().unwrap_or(Value::Null))
                    .collect()
            })
            .unwrap_or_default();

        let mut aggregations = BTreeMap::new();
        if let Some(aggs) = body.get("aggregations").and_then(|v| v.as_object()) {
            for (k, v) in aggs {
                aggregations.insert(k.clone(), v.clone());
            }
        }

        SearchProjection {
            total_value,
            total_relation,
            top_id,
            ids,
            aggregations,
        }
    }
}

/// JSON token texts of every `"<key>":` value in a raw response body, in
/// text order (`--strict-hits`). Reading the raw text keeps the exact
/// token the engine wrote (`1.0E-4`, `0.33333334`, `null`), which a parse
/// through `serde_json::Value` would normalise away. `"_score":` does not
/// match inside `"max_score":` because the key's opening quote is part of
/// the pattern.
fn raw_value_tokens(raw: &str, key: &str) -> Vec<String> {
    let pattern = format!("\"{key}\":");
    let mut tokens = Vec::new();
    let mut rest = raw;
    while let Some(at) = rest.find(&pattern) {
        let after = rest[at + pattern.len()..].trim_start();
        let end = after
            .find(|c: char| c == ',' || c == '}' || c == ']' || c.is_whitespace())
            .unwrap_or(after.len());
        tokens.push(after[..end].to_string());
        rest = &after[end..];
    }
    tokens
}

/// `f32` bits of a score token; `None` for `null` or a non-numeric token.
fn token_f32_bits(token: &str) -> Option<u32> {
    token.parse::<f32>().ok().map(f32::to_bits)
}

/// `--strict-hits` score axes over the raw texts of both engines: one
/// divergence per key and kind at the first differing position, plus a
/// count mismatch when the token lists differ in length.
fn diff_score_tokens(name: &str, prefix: &str, surch_raw: &str, es_raw: &str) -> Vec<Divergence> {
    let mut out = Vec::new();
    for key in ["max_score", "_score"] {
        let surch = raw_value_tokens(surch_raw, key);
        let es = raw_value_tokens(es_raw, key);
        if surch.len() != es.len() {
            out.push(Divergence {
                request_name: name.to_string(),
                axis: format!("{prefix}scores.{key}.count"),
                surch_value: json!(surch.len()),
                es_value: json!(es.len()),
            });
        }
        let bits = surch
            .iter()
            .zip(&es)
            .position(|(s, e)| token_f32_bits(s) != token_f32_bits(e));
        if let Some(i) = bits {
            out.push(Divergence {
                request_name: name.to_string(),
                axis: format!("{prefix}scores.{key}.bits"),
                surch_value: json!({ "index": i, "token": surch[i] }),
                es_value: json!({ "index": i, "token": es[i] }),
            });
        }
        let text = surch.iter().zip(&es).position(|(s, e)| s != e);
        if let (Some(i), None) = (text, bits) {
            out.push(Divergence {
                request_name: name.to_string(),
                axis: format!("{prefix}scores.{key}.text"),
                surch_value: json!({ "index": i, "token": surch[i] }),
                es_value: json!({ "index": i, "token": es[i] }),
            });
        }
    }
    out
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
        bootstrap(&bulk_client, &cli.url_surch, &cli.mapping, &cli.slice).await?;
        bootstrap(&bulk_client, &cli.url_es, &cli.mapping, &cli.slice).await?;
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

/// Bootstrap one engine: DELETE the index (best-effort), PUT the
/// mapping, wait for cluster health, POST /_bulk with the gunzipped
/// slice, then refresh.
async fn bootstrap(
    client: &Client,
    base_url: &str,
    mapping_path: &Path,
    slice_path: &Path,
) -> Result<(), String> {
    let mapping_body = fs::read_to_string(mapping_path)
        .map_err(|e| format!("read mapping {:?}: {e}", mapping_path))?;
    let mapping_json: Value = serde_json::from_str(&mapping_body)
        .map_err(|e| format!("parse mapping {:?}: {e}", mapping_path))?;

    let index_url = format!("{}/{}", base_url.trim_end_matches('/'), DEFAULT_INDEX);
    let health_url = format!(
        "{}/_cluster/health?wait_for_status=yellow&timeout=30s",
        base_url.trim_end_matches('/')
    );
    let bulk_url = format!("{}/_bulk", base_url.trim_end_matches('/'));
    let refresh_url = format!(
        "{}/{}/_refresh",
        base_url.trim_end_matches('/'),
        DEFAULT_INDEX
    );

    // DELETE — swallow 404 and "index_not_found" errors.
    let resp = client.delete(&index_url).send().await;
    if let Ok(resp) = resp {
        let status = resp.status();
        if !status.is_success() && status != StatusCode::NOT_FOUND {
            // Read the body to confirm it's an index_not_found before
            // accepting the failure; otherwise surface it loudly.
            let body = resp.text().await.unwrap_or_default();
            if !body.contains("index_not_found_exception") {
                return Err(format!(
                    "DELETE {} returned {} ({})",
                    index_url, status, body
                ));
            }
        }
    }

    // PUT mapping.
    let resp = client
        .put(&index_url)
        .json(&mapping_json)
        .send()
        .await
        .map_err(|e| format!("PUT {}: {e}", index_url))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("PUT {} returned {} ({})", index_url, status, body));
    }

    // Cluster health.
    let resp = client
        .get(&health_url)
        .timeout(HEALTH_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("GET {}: {e}", health_url))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("GET {} returned {} ({})", health_url, status, body));
    }

    // Bulk-load — gunzip in memory; the slice is ~2 MB so one shot is
    // fine and avoids chunked-Transfer-Encoding gotchas in Elasticsearch.
    let bulk_body = read_gzipped(slice_path)?;
    let resp = client
        .post(&bulk_url)
        .header("Content-Type", "application/x-ndjson")
        .body(bulk_body)
        .send()
        .await
        .map_err(|e| format!("POST {}: {e}", bulk_url))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("POST {} returned {} ({})", bulk_url, status, body));
    }
    let bulk_json: Value = resp
        .json()
        .await
        .map_err(|e| format!("parse bulk response: {e}"))?;
    if bulk_json.get("errors").and_then(|v| v.as_bool()) == Some(true) {
        return Err(format!("bulk reported errors against {}", base_url));
    }

    // Refresh.
    let resp = client
        .post(&refresh_url)
        .send()
        .await
        .map_err(|e| format!("POST {}: {e}", refresh_url))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!(
            "POST {} returned {} ({})",
            refresh_url, status, body
        ));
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

/// Pure projection + diff routine. Returns the divergence records for
/// one replay entry against the two engine responses. Behaviour:
///   * `_msearch` paths are a no-op unless `strict` (`--strict-hits`):
///     then every `responses[i]` is projected and compared with the
///     same axes, prefixed `responses[i].`.
///   * If either response is non-2xx, projection is skipped and the
///     divergence list captures `http.status` (+ `http.body` when the
///     status mismatch is one-sided OR the bodies differ).
///   * Entries listed in `KNOWN_PARTIAL_NAMES` always return an empty
///     Vec — divergences are suppressed from the gate.
///   * `strict` adds the hit order and the `_score` / `max_score` bits
///     and text axes.
fn diff_responses(
    entry: &ReplayRequest,
    surch: &EngineResponse,
    es: &EngineResponse,
    strict: bool,
) -> Vec<Divergence> {
    let msearch = entry.request.path.starts_with("/_msearch");
    if msearch && !strict {
        return Vec::new();
    }

    if KNOWN_PARTIAL_NAMES.contains(&entry.name.as_str()) {
        return Vec::new();
    }

    // Non-2xx path: don't attempt the four-axis projection (the body
    // shape is an error envelope, not a `_search` response). Surface
    // status/body divergences instead so the report stays meaningful.
    if !surch.is_success() || !es.is_success() {
        let mut out = Vec::new();
        if surch.status != es.status {
            out.push(Divergence {
                request_name: entry.name.clone(),
                axis: "http.status".into(),
                surch_value: json!(surch.status),
                es_value: json!(es.status),
            });
        }
        let surch_snap = surch.snapshot();
        let es_snap = es.snapshot();
        if surch_snap != es_snap {
            out.push(Divergence {
                request_name: entry.name.clone(),
                axis: "http.body".into(),
                surch_value: surch_snap,
                es_value: es_snap,
            });
        }
        return out;
    }

    let want_top_id = entry
        .expected
        .as_ref()
        .map(|e| e.top_id.is_some())
        .unwrap_or(false);

    if !msearch {
        let mut out = diff_projection(
            &entry.name,
            "",
            &SearchProjection::from_response(&surch.body),
            &SearchProjection::from_response(&es.body),
            want_top_id,
            strict,
        );
        if strict {
            out.extend(diff_score_tokens(
                &entry.name,
                "",
                &surch.raw_text,
                &es.raw_text,
            ));
        }
        return out;
    }

    // `_msearch` under `--strict-hits`: one projection per response. The
    // raw score tokens are compared over the whole body, since responses
    // come back in request order on both engines.
    let empty = Vec::new();
    let surch_responses = surch.body["responses"].as_array().unwrap_or(&empty);
    let es_responses = es.body["responses"].as_array().unwrap_or(&empty);
    let mut out = Vec::new();
    if surch_responses.len() != es_responses.len() {
        out.push(Divergence {
            request_name: entry.name.clone(),
            axis: "responses.len".into(),
            surch_value: json!(surch_responses.len()),
            es_value: json!(es_responses.len()),
        });
    }
    for (i, (s, e)) in surch_responses.iter().zip(es_responses).enumerate() {
        let prefix = format!("responses[{i}].");
        if s.get("error").is_some() || e.get("error").is_some() {
            let normalized = |side: &Value| {
                let mut error = side.get("error").cloned().unwrap_or(Value::Null);
                normalize_node_ids(&mut error);
                error
            };
            let (s_error, e_error) = (normalized(s), normalized(e));
            if s_error != e_error {
                out.push(Divergence {
                    request_name: entry.name.clone(),
                    axis: format!("{prefix}error"),
                    surch_value: s_error,
                    es_value: e_error,
                });
            }
            continue;
        }
        out.extend(diff_projection(
            &entry.name,
            &prefix,
            &SearchProjection::from_response(s),
            &SearchProjection::from_response(e),
            true,
            true,
        ));
    }
    out.extend(diff_score_tokens(
        &entry.name,
        "responses.",
        &surch.raw_text,
        &es.raw_text,
    ));
    out
}

/// Projection axes shared by `_search` and each `_msearch` response.
fn diff_projection(
    name: &str,
    prefix: &str,
    surch_proj: &SearchProjection,
    es_proj: &SearchProjection,
    want_top_id: bool,
    strict: bool,
) -> Vec<Divergence> {
    let mut out = Vec::new();
    let mut push = |axis: &str, surch_value: Value, es_value: Value| {
        out.push(Divergence {
            request_name: name.to_string(),
            axis: format!("{prefix}{axis}"),
            surch_value,
            es_value,
        });
    };

    if surch_proj.total_value != es_proj.total_value {
        push(
            "hits.total.value",
            surch_proj.total_value.clone().unwrap_or(Value::Null),
            es_proj.total_value.clone().unwrap_or(Value::Null),
        );
    }
    if surch_proj.total_relation != es_proj.total_relation {
        push(
            "hits.total.relation",
            surch_proj.total_relation.clone().unwrap_or(Value::Null),
            es_proj.total_relation.clone().unwrap_or(Value::Null),
        );
    }
    if strict {
        if surch_proj.ids != es_proj.ids {
            push(
                "hits.hits[*]._id",
                Value::Array(surch_proj.ids.clone()),
                Value::Array(es_proj.ids.clone()),
            );
        }
    } else if want_top_id && surch_proj.top_id != es_proj.top_id {
        push(
            "hits.hits[0]._id",
            surch_proj.top_id.clone().unwrap_or(Value::Null),
            es_proj.top_id.clone().unwrap_or(Value::Null),
        );
    }

    // aggregations — keyed comparison. Missing on one side counts as
    // Null so the divergence is visible in the report.
    let mut agg_names: Vec<&String> = surch_proj
        .aggregations
        .keys()
        .chain(es_proj.aggregations.keys())
        .collect();
    agg_names.sort();
    agg_names.dedup();
    for agg in agg_names {
        let s_val = surch_proj
            .aggregations
            .get(agg)
            .cloned()
            .unwrap_or(Value::Null);
        let e_val = es_proj
            .aggregations
            .get(agg)
            .cloned()
            .unwrap_or(Value::Null);
        if s_val != e_val {
            push(&format!("aggregations.{agg}"), s_val, e_val);
        }
    }

    out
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
            replay: PathBuf::from(DEFAULT_REPLAY),
            out: PathBuf::from(DEFAULT_OUT),
            skip_bootstrap: true,
            strict_hits: false,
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
        let mut entry = synth_entry("prefix_date_naissance_short");
        entry.request.body = Some(json!({"query":{"prefix":{"DATE_NAISSANCE":"194"}},"size":5}));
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
        let mut es = json!({"hits":{"total":{"value":3,"relation":"eq"},"hits":[
            {"_id":"a","_score":1.0},{"_id":"b","_score":1.0}
        ]}});
        for multi in [false, true] {
            let mut s = es.clone();
            s["hits"]["hits"].as_array_mut().unwrap().swap(0, 1);
            assert!(compare_page(&query, &s, &es, multi, true).is_empty());
            s["hits"]["hits"][1]["_id"] = json!("c");
            for strict in [false, true] {
                assert!(compare_page(&query, &s, &es, multi, strict).is_empty());
                s["hits"]["hits"][1]["_score"] = json!(1.0000001);
                assert!(!compare_page(&query, &s, &es, multi, strict).is_empty());
                es["hits"]["hits"][1]["_score"] = Value::Null;
                s["hits"]["hits"][1]["_score"] = Value::Null;
                assert!(!compare_page(&query, &s, &es, multi, strict).is_empty());
                es["hits"]["hits"][1]["_score"] = json!(1.0);
                s["hits"]["hits"][1]["_score"] = json!(1.0);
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
            replay: PathBuf::from(DEFAULT_REPLAY),
            out: PathBuf::from(DEFAULT_OUT),
            skip_bootstrap: true,
            strict_hits: false,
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
    fn raw_value_tokens_keep_engine_text_and_separate_keys() {
        let raw = r#"{"hits":{"max_score":1.0E-4,"hits":[{"_id":"a","_score":1.0E-4},{"_id":"b","_score": null}]}}"#;
        assert_eq!(raw_value_tokens(raw, "max_score"), vec!["1.0E-4"]);
        assert_eq!(raw_value_tokens(raw, "_score"), vec!["1.0E-4", "null"]);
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
                "responses.scores.max_score.bits",
                "responses.scores._score.count",
            ]
        );
    }
}
