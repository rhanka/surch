//! Lot L7: `_score` parity with Elasticsearch 8.6.1 on the deces-backend
//! requests whose score depends on `BooleanQuery.rewrite` (Lucene 9.4.2):
//! flattened nested disjunctions, SHOULD clauses merged by boost sum (the
//! exact term and the same term of a fuzzy expansion), and the
//! `BooleanWeight.scorerSupplier` SHOULD => MUST simplification.
//!
//! Every expected value is `es-8.6.1-explain`: the `_score` / explanation
//! node value Elasticsearch 8.6.1 returned in es-oracle run 46489311724
//! (`explain: true` on the top hit of each request), same mapping
//! (`mapping_real.json`), same corpus (`slice-10000-backend.ndjson.gz`),
//! same request bodies (`replays/deces_backend.json`). Total scores were
//! first observed in run 46487836465 (`b1_oracle --strict-hits`).

use std::io::Read;

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request},
    Router,
};
use flate2::read::GzDecoder;
use serde_json::{json, Value};
use surch_api::app_router;
use tower::ServiceExt;

const MAPPING_REAL: &str = include_str!("../../../tests/matchid_compat/deces/mapping_real.json");
const SLICE_GZ: &[u8] =
    include_bytes!("../../../tests/matchid_compat/deces/slice-10000-backend.ndjson.gz");
const REPLAY: &str = include_str!("../../../tests/matchid_compat/replays/deces_backend.json");

async fn execute(router: &Router, method: Method, path: &str, body: String) -> Value {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    assert!(
        response.status().is_success(),
        "{path}: {}",
        response.status()
    );
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body collects");
    serde_json::from_slice(&bytes).expect("body is JSON")
}

async fn deces_router() -> Router {
    let mut slice = String::new();
    GzDecoder::new(SLICE_GZ)
        .read_to_string(&mut slice)
        .expect("slice decodes");
    let router = app_router();
    execute(&router, Method::PUT, "/deces", MAPPING_REAL.to_owned()).await;
    let bulk = execute(&router, Method::POST, "/_bulk", slice).await;
    assert_eq!(bulk["errors"], json!(false), "bulk load");
    execute(&router, Method::POST, "/deces/_refresh", String::new()).await;
    router
}

fn replay() -> Value {
    serde_json::from_str(REPLAY).expect("deces_backend.json")
}

/// The `_search` body of the corpus request `name`.
fn corpus_body(replay: &Value, name: &str) -> Value {
    replay["requests"]
        .as_array()
        .expect("requests")
        .iter()
        .find(|request| request["name"] == name)
        .unwrap_or_else(|| panic!("no request {name}"))["request"]["body"]
        .clone()
}

/// `(_id, _score as f32 bits)` of the top hit.
async fn top_hit(router: &Router, body: &Value) -> (String, u32) {
    let response = execute(router, Method::POST, "/deces/_search", body.to_string()).await;
    let hit = &response["hits"]["hits"][0];
    let score = hit["_score"].as_f64().expect("scored top hit") as f32;
    (
        hit["_id"].as_str().expect("top hit id").to_owned(),
        score.to_bits(),
    )
}

/// `_score` bits of document `id` for `query` alone.
async fn score_of(router: &Router, id: &str, query: Value) -> u32 {
    let body = json!({"size": 10_000, "_source": false, "query": query});
    let response = execute(router, Method::POST, "/deces/_search", body.to_string()).await;
    let hit = response["hits"]["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .find(|hit| hit["_id"] == id)
        .unwrap_or_else(|| panic!("{id} does not match"));
    (hit["_score"].as_f64().expect("scored hit") as f32).to_bits()
}

fn es(id: &str, score: f32) -> (String, u32) {
    (id.to_owned(), score.to_bits())
}

#[tokio::test]
async fn deces_backend_scores_follow_the_lucene_boolean_rewrite() {
    let router = deces_router().await;
    let replay = replay();

    // es-8.6.1-explain (run 46489311724) q_last_name_only: `should: [match
    // PRENOM_NOM "SOLQUES", match PRENOM_NOM fuzzy]` is ONE leaf
    // `weight(PRENOM_NOM:solques)`, boost 4.4, n = 1 (17.895584), plus the
    // MUST fuzzy leaf `weight(PRENOMS_NOM:solques)`, n = 10 (6.3113832).
    assert_eq!(
        top_hit(&router, &corpus_body(&replay, "q_last_name_only")).await,
        es("ins_0002451", 24.206_966)
    );
    assert_eq!(
        score_of(
            &router,
            "ins_0002451",
            json!({"bool": {"should": [
                {"match": {"PRENOM_NOM": "SOLQUES"}},
                {"match": {"PRENOM_NOM": {"query": "SOLQUES", "fuzziness": "auto"}}}
            ]}})
        )
        .await,
        17.895_584_f32.to_bits()
    );

    // es-8.6.1-explain (run 46489311724) q_name: `PRENOM_NOM:gerard` boost
    // 4.4 n = 95 (exact instance first) and `PRENOM:gerard` boost 4.4
    // n = 117 (fuzzy instance first, blended document frequency).
    assert_eq!(
        top_hit(&router, &corpus_body(&replay, "q_name")).await,
        es("ins_0000018", 67.003_48)
    );
    assert_eq!(
        score_of(
            &router,
            "ins_0000018",
            json!({"bool": {
                "must": [{"match": {"PRENOMS": {"query": "GERARD", "fuzziness": "auto"}}}],
                "should": [
                    {"match": {"PRENOM": {"query": "GERARD", "fuzziness": "auto"}}},
                    {"match": {"PRENOM": "GERARD"}}
                ]
            }})
        )
        .await,
        12.563_635_f32.to_bits()
    );

    // es-8.6.1-explain (run 46489311724) q_name_birthdate and q_name_typo.
    assert_eq!(
        top_hit(&router, &corpus_body(&replay, "q_name_birthdate")).await,
        es("ins_0000829", 84.063_89)
    );
    assert_eq!(
        top_hit(&router, &corpus_body(&replay, "q_name_typo")).await,
        es("ins_0001640", 63.542_69)
    );

    // es-8.6.1-explain (run 46489311724) bulk_link_chunk_50, search 9: the
    // SHOULD clause `match NOM "CORUZET"` has no scorer (term absent), the
    // one left equals `minimum_should_match` and joins the conjunction:
    // `(float) (9.448158 + 8.706363 + 7.7063627)`.
    let chunk = replay["requests"]
        .as_array()
        .expect("requests")
        .iter()
        .find(|request| request["name"] == "bulk_link_chunk_50")
        .expect("bulk_link_chunk_50")["request"]["body_ndjson"][19]
        .clone();
    assert_eq!(
        top_hit(&router, &chunk).await,
        es("ins_0001875", 25.860_884)
    );

    // es-8.6.1-explain (run 46489311724) adv_name_birthcity_sex, node
    // 99.80296: `PRENOM:andree` stays two leaves, boost 17.6 n = 83 (`match`
    // boost 4) and boost 8.8 n = 163 (boosted fuzzy `match`: a `BoostQuery`,
    // not flattened); `PRENOMS:andree` n = 341 (MUST, blended) and n = 205.
    assert_eq!(
        score_of(
            &router,
            "ins_0006506",
            json!({"bool": {"minimum_should_match": 2, "boost": 2, "should": [
                {"bool": {
                    "must": [{"match": {"PRENOMS": {"query": "ANDREE", "fuzziness": "auto"}}}],
                    "should": [
                        {"match": {"PRENOM": {"query": "ANDREE", "boost": 4}}},
                        {"match": {"PRENOM": {"query": "ANDREE", "fuzziness": "auto",
                                              "boost": 2}}},
                        {"match": {"PRENOMS": "ANDREE"}}
                    ]
                }},
                {"bool": {
                    "must": [{"match": {"NOM": {"query": "JULIEN", "fuzziness": "auto"}}}],
                    "should": [{"match": {"NOM.raw": "JULIEN"}}]
                }}
            ]}})
        )
        .await,
        99.802_96_f32.to_bits()
    );
    // Same request, node 15.43001: the five per-token fuzzy disjunctions of
    // `COMMUNE_NAISSANCE` are one flat disjunction.
    assert_eq!(
        score_of(
            &router,
            "ins_0006506",
            json!({"match": {"COMMUNE_NAISSANCE": {"query": "PORT-SAINT-LOUIS-DU-RHONE",
                                                   "fuzziness": "auto"}}})
        )
        .await,
        15.430_01_f32.to_bits()
    );
    // Whole request: `weight(COMMUNE_NAISSANCE.raw:port)` uses N = 10000
    // (idf 7.3386383) because Lucene counts the 14 documents whose keyword
    // value is the empty string in the field's document count; Surch counts
    // them since `keyword_value_count` (surch-index document_index.rs).
    assert_eq!(
        top_hit(&router, &corpus_body(&replay, "adv_name_birthcity_sex")).await,
        es("ins_0006506", 123.237_144)
    );
    assert_eq!(
        score_of(
            &router,
            "ins_0006506",
            json!({"match": {"COMMUNE_NAISSANCE.raw": "PORT-SAINT-LOUIS-DU-RHONE"}})
        )
        .await,
        7.338_638_3_f32.to_bits()
    );
}
