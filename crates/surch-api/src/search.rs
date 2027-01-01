use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
};
use chrono::{Duration, Months, NaiveDate, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap};
use std::time::Instant;
use surch_index::document_index::{SubfieldValuesSnapshot, TermFrequencyCursor};
use surch_index::mapping::{
    exceeds_ignore_above, CoercedInteger, FieldMapping, FieldType, IndexMapping, ResolvedAnalyzer,
};
use surch_index::postings::{
    for_each_common_doc, BlockMeta, PostingsDecodeWork, PostingsReadError, BLOCK_SIZE,
};
use surch_index::roaring::RoaringDocSet;
use surch_search::fuzzy::{
    bounded_damerau_levenshtein, edits_for_term_len, fuzzy_token_plan, parse_fuzziness, Fuzziness,
    FuzzyQueryConfig, DEFAULT_MAX_EXPANSIONS,
};
use surch_search::lucene_rewrite::{rewrite, BoolQuery, LuceneQuery};
use surch_search::maxscore::{MaxScoreExecutor, MaxScoreToken};
use surch_search::scoring::{lucene_double_sum, lucene_req_opt_sum, Bm25Config, Bm25TermScorer};
use surch_types::execution::{CancelCause, ExecutionContext, Stage};

use crate::{
    index::validate_index_name,
    scroll::{parse_scroll_ttl, ScrollContext},
    search_executor::{execute, Endpoint},
    state::{
        distinct_subfield_values, intersect_prefix, prefix_in_window, prefix_is_exact,
        sorted_intersection, AppState, ColumnWalkError, DocValueKind, FieldScoringStats,
        FuzzyTokenExpansion, IndexGenerationFingerprint, IndexReader, ScoringPostingsSnapshot,
        StoredDocument, TermScoringView, UnionScratch,
    },
    topn::TopN,
    OpenSearchError,
};

/// OpenSearch-compatible `_search` request body for the P0 bootstrap surface.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchRequest {
    /// Per-search budget, independent of the server ceiling and queue wait.
    pub timeout: Option<std::time::Duration>,
    pub query: Option<SearchQuery>,
    pub from: Option<u64>,
    pub size: Option<u64>,
    pub source: Option<SourceFilter>,
    pub track_total_hits: Option<TrackTotalHits>,
    pub sort: Vec<SortClause>,
    pub highlight: Option<HighlightRequest>,
    pub min_score: Option<f64>,
    /// CPU Lot 3a: ES `track_scores`. Accepted by
    /// [`ES_SEARCH_BODY_KEYS`] and then dropped until Lot 3a. With a field
    /// sort ES computes no score, so `_score` and `max_score` are `null`
    /// unless this is `true` (`TopDocsCollectorContext.java:278-292`).
    pub track_scores: Option<bool>,

    /// A12.1: declared aggregations. Today only `terms` aggs are
    /// honoured; the parser rejects every other type with an explicit
    /// "phase 2" error so the wire shape stays diagnosable.
    pub aggs: Vec<(String, AggSpec)>,
}

/// A12.1+A12.2+A12.3+A12.4: aggregation specification subset supported
/// by Surch today. matchID's wire shape uses `terms`, `date_histogram`,
/// `composite` and `cardinality` (intake §2.10). `terms` ships under
/// A12.1, `date_histogram` under A12.2, `cardinality` under A12.3, and
/// `composite` (with `after_key` round-trip) under A12.4.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AggSpec {
    /// `terms` aggregation: bucket documents by the distinct values of
    /// `field` and return the top `size` buckets ordered by descending
    /// `doc_count` (with ascending key as the deterministic tiebreak).
    Terms { field: String, size: usize },
    /// A12.2: `date_histogram` aggregation. matchID emits this against
    /// `DATE_NAISSANCE` / `DATE_NAISSANCE_NORM` keyword-encoded
    /// `YYYYMMDD` dates. Each matched doc is truncated according to
    /// `calendar_interval` (day → `YYYYMMDD`, month → `YYYYMM01`,
    /// year → `YYYY0101`, week → ISO week-monday `YYYYMMDD`) and
    /// counted into the bucket. Buckets are returned sorted by key
    /// ascending. `format` is forwarded to `key_as_string` when set.
    DateHistogram {
        field: String,
        calendar_interval: CalendarInterval,
        format: Option<String>,
    },
    /// A12.3: `cardinality` aggregation. Counts the number of distinct
    /// values of `field` over the matched documents. MVP: exact count
    /// (no HyperLogLog estimation); the wire shape is the ES-7.x
    /// `{ "value": N }` payload.
    Cardinality { field: String },
    /// A12.4: `composite` aggregation — bucket documents by the
    /// cartesian product of `sources`. Phase 1 shipped `terms`
    /// sources; phase 2 (this change) accepts `date_histogram`
    /// sources too, matching matchID's wire shape (intake §2.10).
    /// Remaining source kinds (`histogram`, `geotile_grid`, …) are
    /// still rejected at parse time with an "A12.4 phase 3" hint.
    /// Buckets are emitted sorted lexicographically by their
    /// composite key (source-by-source, ascending — parity with ES),
    /// capped to `size` (default 10). When `after` is present, every
    /// bucket whose key is lexicographically less-than-or-equal to
    /// `after` is skipped (cursor round-trip). The response carries
    /// `after_key` set to the key of the last emitted bucket on every
    /// non-empty page (Elasticsearch semantics; omitted only when the
    /// page is empty, marking the end of the stream).
    Composite {
        sources: Vec<CompositeSource>,
        size: usize,
        after: Option<BTreeMap<String, Value>>,
    },
}

/// A12.4: one composite-source definition. `name` is the user-supplied
/// key under which the source's value lands in each bucket's `key`
/// object (and in the `after` / `after_key` cursors); `kind` describes
/// how the per-document value is projected from `_source`. Phase 1
/// shipped the `terms` variant; phase 2 added `date_histogram`.
/// Remaining ES source kinds (`histogram`, `geotile_grid`, …) are
/// rejected at parse time with an "A12.4 phase 3" hint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompositeSource {
    pub name: String,
    pub kind: CompositeSourceKind,
}

/// A12.4: how a composite source projects a per-document value.
///
/// - `Terms` reads `_source[field]` verbatim (honours the `.raw` /
///   `.norm` sub-field alias via `lookup_sort_value`).
/// - `DateHistogram` reads `_source[field]` as a `YYYYMMDD` keyword
///   and truncates it to `calendar_interval` (same bucketing logic as
///   the standalone `date_histogram` agg). `format`, when set, is
///   echoed back as the per-source value — matchID currently only
///   emits `yyyyMMdd` which already matches the storage shape, so no
///   reformatting takes place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompositeSourceKind {
    Terms {
        field: String,
    },
    DateHistogram {
        field: String,
        calendar_interval: CalendarInterval,
        format: Option<String>,
    },
}

/// PR #32 round 3: matched-set size at and below which the matched-only
/// (selective) aggregation and sort-projection readers run without the
/// disposable validation probe. Above it, the remaining whole-column
/// readers (doc-values walks, per-id sort readers) keep main's
/// behaviour, while the general path's projections stream the matched
/// documents behind the probe (429 lot). This is the pre-existing
/// `DOC_VALUES_MIN_MATCHED` threshold of the doc-values aggregation
/// path, now the single small-set gate for rounds 1-2 code.
pub(crate) const SMALL_MATCHED_SET_MAX: u64 = 2_048;

const DEFAULT_COMPOSITE_AGG_SIZE: usize = 10;

/// A12.2: calendar bucketing unit for `date_histogram`. matchID emits
/// `month` for the analytics tab and occasionally `day` / `year` for
/// the per-decade drill-down. `week` is included for parity with ES
/// 7.x (ISO week, Monday-anchored) even though deces-backend does not
/// emit it today.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalendarInterval {
    Day,
    Week,
    Month,
    Year,
}

const DEFAULT_TERMS_AGG_SIZE: usize = 10;

/// Single OpenSearch `sort` clause.
///
/// CPU Lot 3a: the clause keeps every option Surch honours instead of
/// re-deriving it later. `missing`, `mode` and `unmapped_type` were
/// parsed away (or silently ignored), which made "no score consumer"
/// claims unsound: an option thrown away at parse time cannot be proven
/// unobservable.
#[derive(Clone, Debug, PartialEq)]
pub struct SortClause {
    pub field: String,
    pub order: SortOrder,
    /// ES `missing`: how a document without a value for the field sorts.
    /// `_last` unless the request says otherwise.
    pub missing: SortMissing,
    /// ES `mode`: how a multi-valued field reduces to its sort key.
    /// Absent means ES's per-order default (`min` ascending, `max`
    /// descending).
    pub mode: Option<SortMode>,
    /// ES `unmapped_type`: the type the clause sorts as when the index
    /// does not map the field.
    pub unmapped_type: Option<String>,
    pub numeric_type: Option<String>,
    pub format: Option<String>,
}

/// Direction component of a `sort` clause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortOrder {
    Asc,
    Desc,
}

/// ES `missing` (`SortBuilder.MISSING_FIELD`): the two sentinels keep a
/// document without a value on one side whatever the order, and a custom
/// value is compared as if the document carried it.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum SortMissing {
    /// `_first`: before every document with a value, in both directions.
    First,
    /// `_last`: after every document with a value, in both directions
    /// (ES's default).
    #[default]
    Last,
    /// A JSON value the absent document is ordered and reported as.
    Value(Value),
}

/// ES `sort.mode`: the reduction of a multi-valued field to its sort key.
/// The aggregate modes (`avg`, `sum`, `median`) are refused at parse time
/// — Surch computes no such key, and answering the default order for them
/// would be a silent wrong order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortMode {
    Min,
    Max,
}

impl SortMode {
    /// The reduction ES applies when the clause declares no `mode`.
    fn default_for(order: SortOrder) -> Self {
        match order {
            SortOrder::Asc => SortMode::Min,
            SortOrder::Desc => SortMode::Max,
        }
    }
}

/// Boolean combination of analyzed query tokens for `match`/`multi_match`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MatchOperator {
    #[default]
    Or,
    And,
}

/// OpenSearch-compatible `track_total_hits` request mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackTotalHits {
    Disabled,
    Exact,
    UpTo(u64),
}

/// OpenSearch-compatible `_source` filter request mode.
#[derive(Clone, Debug, PartialEq)]
pub enum SourceFilter {
    Disabled,
    Includes(Vec<String>),
    IncludesExcludes {
        includes: Vec<String>,
        excludes: Vec<String>,
    },
}

/// OpenSearch-compatible highlight request subset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HighlightRequest {
    pub fields: Vec<String>,
    pub pre_tag: String,
    pub post_tag: String,
    pub fragment_size: Option<usize>,
    pub number_of_fragments: Option<usize>,
}

/// Supported P0 `_search` queries.
#[derive(Clone, Debug, PartialEq)]
pub enum SearchQuery {
    /// Matches every document. `boost` multiplies the constant
    /// `_score = 1.0`; OpenSearch defaults `boost` to `1.0` when the
    /// query body is `{}` and accepts `{ "boost": <number> }` to scale.
    MatchAll {
        boost: f64,
    },
    Match {
        field: String,
        value: String,
        operator: MatchOperator,
    },
    MatchPhrase {
        field: String,
        value: String,
    },
    Term {
        field: String,
        value: String,
    },
    SpanTerm {
        field: String,
        value: String,
        boost: f64,
    },
    SpanFirst {
        field: String,
        value: String,
        end: u32,
        boost: f64,
    },
    /// Compound `bool` query carrying every clause-bucket used by
    /// matchID's deces-backend (`must` + `filter` + `should`) plus
    /// `minimum_should_match` and a clause-level multiplicative `boost`.
    ///
    /// Semantics (mirroring ES 7.x):
    /// - a document matches when **all** `must` and `filter` clauses match,
    ///   **none** of the `must_not` clauses match, **and** at least
    ///   `minimum_should_match` of the `should` clauses match (if
    ///   `should` is non-empty). The stored value is already effective: it
    ///   is at least 1 when `should` is not empty and there is no `must`
    ///   or `filter` clause,
    /// - `filter` and `must_not` clauses do **not** contribute to `_score`,
    /// - `must` and matching `should` clauses sum into `_score`,
    /// - the result `_score` is multiplied by `boost`.
    Bool {
        must: Vec<SearchQuery>,
        filter: Vec<SearchQuery>,
        must_not: Vec<SearchQuery>,
        should: Vec<SearchQuery>,
        minimum_should_match: u32,
        /// PR #33: the DSL declared `minimum_should_match` at all. The field
        /// above is the EFFECTIVE value Surch resolves (clamped to `0` when
        /// there is no `should` clause, so a declared `1` is
        /// indistinguishable from the default there, and raised to `1` when
        /// `should` clauses come without a `must` or `filter` clause) and
        /// stays the only one any existing decision reads. Only
        /// [`whole_index_shortcut_score`] reads this flag, to stay out of a
        /// shape Lucene resolves to no document at all.
        minimum_should_match_declared: bool,
        boost: f64,
    },
    /// `function_score` wrapper around an inner query. matchID's
    /// deces-backend uses this shape today as a no-op (empty
    /// `functions`) but the intake (§2.2 — future work note) flags
    /// `weight`, `field_value_factor` and `gauss` decay as the next
    /// scoring functions to wire. A5 phase 2 implements those three:
    ///
    /// - the inner `_score` (multiplied by the top-level `boost`) is
    ///   the BM25 driver,
    /// - each function in `functions` produces a per-document factor
    ///   from the doc's `_source`; an optional clause-level `filter`
    ///   restricts the function to docs that match it (non-matching
    ///   docs contribute the score-mode identity for that function),
    /// - the function factors are combined with `score_mode`
    ///   (Multiply / Sum / Avg / First / Min / Max — default
    ///   `Multiply`),
    /// - the combined factor is composed with the inner `_score` via
    ///   `boost_mode` (Multiply / Sum / Avg / Replace / Min / Max —
    ///   default `Multiply`).
    ///
    /// Empty `functions` collapses to the phase-1 no-op shape: inner
    /// score multiplied by `boost`, no scoring-function machinery
    /// touched, so the SciFact NDCG@10 baseline is preserved.
    FunctionScore {
        inner: Box<SearchQuery>,
        boost: f64,
        functions: Vec<ScoringFunctionClause>,
        score_mode: ScoreMode,
        boost_mode: BoostMode,
        /// PR #33: `function_score.min_score` was declared. Surch accepts the
        /// option as a no-op (phase 3), so it drops no document; only
        /// [`whole_index_shortcut_score`] reads this flag, declining a
        /// wrapper whose score ES would filter on instead of vouching for
        /// it. The general path still scores the sub-query score, as on
        /// every `function_score` without functions.
        min_score_declared: bool,
    },
    /// `fuzzy` query or `match` + `fuzziness` (MVP L1). Served from the
    /// term dictionary: each analysed token of `value` is expanded with a
    /// Damerau-Levenshtein FST walk, the `max_expansions` best terms are
    /// kept (Lucene top-terms order), and the clause matches the union of
    /// their postings; tokens are combined with `operator` (ES `match`
    /// default OR; Surch's `fuzzy` query keeps AND over its analysed
    /// tokens). Scored with BM25 over the expanded terms (blended doc freq,
    /// per-term Lucene similarity boost), times `boost`.
    Fuzzy {
        field: String,
        value: String,
        fuzziness: Fuzziness,
        operator: MatchOperator,
        prefix_length: usize,
        max_expansions: usize,
        transpositions: bool,
        boost: f64,
    },
    Range {
        field: String,
        bounds: RangeBounds,
    },
    Exists {
        field: String,
    },
    Terms {
        field: String,
        values: Vec<String>,
    },
    Prefix {
        field: String,
        value: String,
    },
    Wildcard {
        field: String,
        pattern: String,
    },
    MultiMatch {
        query: String,
        fields: Vec<String>,
        operator: MatchOperator,
    },
    /// `geo_distance` filter (matchID intake §2.6). Matches documents
    /// whose `field` (a `geo_point`) is within `distance_meters` of the
    /// `(lat, lon)` target, measured with the haversine formula. The
    /// clause is non-scoring (constant `_score = 1.0`) — matchID always
    /// uses it inside `bool.filter`.
    GeoDistance {
        field: String,
        lat: f64,
        lon: f64,
        distance_meters: f64,
    },
    /// A2: `geo_bounding_box` filter — matches documents whose `field`
    /// (`geo_point`) lies inside the axis-aligned box defined by its
    /// `top_left` / `bottom_right` corners. Non-scoring like `geo_distance`
    /// (constant `_score = 1.0`; falls into the filter catch-alls).
    /// Antimeridian-crossing boxes (`left_lon > right_lon`) are not handled
    /// yet — matchID boxes stay within a single hemisphere.
    GeoBoundingBox {
        field: String,
        top_lat: f64,
        bottom_lat: f64,
        left_lon: f64,
        right_lon: f64,
    },
    /// A2: `geo_polygon` filter — matches documents whose `field`
    /// (`geo_point`) lies inside the polygon defined by `points` (≥ 3
    /// `(lat, lon)` vertices), tested by ray casting. Non-scoring like the
    /// other geo filters. Antimeridian-crossing polygons are out of scope.
    GeoPolygon {
        field: String,
        points: Vec<(f64, f64)>,
    },
}

/// A5 phase 2: one `function_score.functions[]` entry. Bundles the
/// scoring function itself with an optional clause-level `filter`
/// (only the function applies when the doc matches the filter) and an
/// optional `weight` multiplier (applied on top of the function's
/// own output — same semantics as ES 7.x).
#[derive(Clone, Debug, PartialEq)]
pub struct ScoringFunctionClause {
    pub function: ScoringFunction,
    pub filter: Option<Box<SearchQuery>>,
    pub weight: Option<f64>,
}

/// A5 phase 2: declarative scoring function variants honoured today.
/// MVP scope (from `docs/wp-d-matchid/incoming/...`) is `weight`,
/// `field_value_factor` and `gauss` decay over keyword-encoded
/// `YYYYMMDD` date fields. Other modifiers (`exp`/`linear` decay,
/// geo decay, `script_score`) are tracked under "function_score
/// phase 3" in gap-analysis.
#[derive(Clone, Debug, PartialEq)]
pub enum ScoringFunction {
    /// Bare `{ "weight": <num> }` entry — emits a constant factor.
    /// matchID uses it on the third entry of the §2.2 sample
    /// (filter on `SOURCE`).
    Weight { value: f64 },
    /// `field_value_factor`: read a numeric field from `_source`,
    /// scale by `factor`, optionally pipe through `modifier`. When
    /// the field is absent or non-numeric, `missing` is substituted
    /// (defaults to 0.0 to mirror ES 7.x).
    FieldValueFactor {
        field: String,
        factor: f64,
        modifier: FieldValueModifier,
        missing: f64,
    },
    /// `gauss` / `exp` / `linear` decay over a keyword-encoded `YYYYMMDD`
    /// date field. `origin` and `scale_days` are pre-parsed at request time
    /// so scoring stays branch-light per doc. Per-kind score formulas (ES
    /// 7.x, `offset = 0` MVP), with `dist = |doc_days - origin_days|`:
    /// - gauss:  `exp(- dist^2 * ln(1/decay) / scale^2)`
    /// - exp:    `exp(- dist * ln(1/decay) / scale)` (= `decay^(dist/scale)`)
    /// - linear: `max(0, 1 - dist * (1 - decay) / scale)`
    Decay {
        field: String,
        origin_days: i64,
        scale_days: f64,
        decay: f64,
        kind: DecayKind,
    },
}

/// A5: decay-function family selector. All three share the
/// `origin`/`scale`/`decay` parameters and differ only in the per-document
/// score curve (see [`ScoringFunction::Decay`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DecayKind {
    Gauss,
    Exp,
    Linear,
}

/// A5 phase 2: numeric pipe for `field_value_factor.modifier`. MVP
/// covers the four modifiers matchID is most likely to wire first
/// (intake §2.2 names `log1p` explicitly); `ln`, `ln1p`, `log`,
/// `log2p`, `square`, `none` and friends are deferred to phase 3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldValueModifier {
    None,
    Log1p,
    Sqrt,
    Reciprocal,
}

/// A5 phase 2: how to combine the per-function factors of a
/// `function_score`. Default in ES 7.x is `Multiply`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScoreMode {
    Multiply,
    Sum,
    Avg,
    First,
    Min,
    Max,
}

/// A5 phase 2: how to combine the combined function factor with the
/// inner BM25 `_score`. Default in ES 7.x is `Multiply`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoostMode {
    Multiply,
    Sum,
    Avg,
    Replace,
    Min,
    Max,
}

/// Inclusive/exclusive numeric or lexicographic bounds for `range` queries.
#[derive(Clone, Debug, PartialEq)]
pub struct RangeBounds {
    pub gt: Option<RangeValue>,
    pub gte: Option<RangeValue>,
    pub lt: Option<RangeValue>,
    pub lte: Option<RangeValue>,
    /// The query's own `format` (not applied by Surch; it only keeps the
    /// field's format from rejecting a bound).
    pub format: Option<String>,
    /// Java's text of each numeric bound (`gt`, `gte`, `lt`, `lte`), the
    /// one ES parses as `epoch_millis` on a `date` field
    /// ([`crate::es_json::java_number_text`]).
    /// Boxed (`None` without a numeric bound) to keep query nodes small.
    pub number_texts: Option<Box<[Option<String>; 4]>>,
}

/// Scalar bound for a `range` query (numeric or string).
#[derive(Clone, Debug, PartialEq)]
pub enum RangeValue {
    Number(f64),
    Text(String),
}

/// OpenSearch-compatible `_search` response for the bootstrap engine-less API.
///
/// L2b: fields are declared in the ES 8.6.1 emission order
/// (`SearchResponse.innerToXContent`, server/.../action/search/
/// SearchResponse.java:274-301): `_scroll_id` first, then `took`,
/// `timed_out`, `_shards`, `hits`, `aggregations`. serde serializes struct
/// fields in declaration order, so the byte order follows ES.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SearchResponse {
    /// Opaque cursor for `POST /_search/scroll`. Only present when the
    /// caller passed `?scroll=…` on the initial `_search` request and on
    /// each page returned by `scroll_handler`.
    #[serde(rename = "_scroll_id", skip_serializing_if = "Option::is_none")]
    pub scroll_id: Option<String>,
    pub took: u64,
    pub timed_out: bool,
    #[serde(rename = "_shards")]
    pub shards: SearchShards,
    pub hits: SearchHits,
    /// A12.1: per-aggregation result, in the order the request declared
    /// the aggregations (ES `AggregatorFactories.Builder` keeps a
    /// `LinkedHashSet`; `Aggregations.toXContentInternal`,
    /// Aggregations.java:117-122, writes them in that order). Omitted when
    /// the request carries no `aggs` block.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aggregations: Option<AggregationResults>,
    /// Provenance interne, absente du contrat HTTP. Elle est transférée au
    /// cache afin de conserver le compteur du chemin direct P1a.
    #[serde(skip)]
    direct_must_fused: bool,
}

/// L2b: aggregation results in request order, serialized as one JSON
/// object (`{"<name>": <result>, ...}`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AggregationResults(pub Vec<(String, AggResult)>);

impl AggregationResults {
    /// The result of the aggregation named `name`.
    pub fn get(&self, name: &str) -> Option<&AggResult> {
        self.0
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, result)| result)
    }
}

impl Serialize for AggregationResults {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, result) in &self.0 {
            map.serialize_entry(name, result)?;
        }
        map.end()
    }
}

/// A12.1+A12.2+A12.3+A12.4: shape of the per-aggregation payload,
/// serialized untagged. L2b: each variant declares its fields in the
/// ES 8.6.1 emission order:
/// - `terms`: `doc_count_error_upper_bound`, `sum_other_doc_count`,
///   `buckets` (`AbstractInternalTerms.doXContentCommon`,
///   AbstractInternalTerms.java:365-380);
/// - `date_histogram`: `buckets` (`InternalDateHistogram.doXContentBody`,
///   InternalDateHistogram.java:535-550);
/// - `cardinality`: `value` (`InternalCardinality.doXContentBody`,
///   InternalCardinality.java:96-100);
/// - `composite`: `after_key` BEFORE `buckets`
///   (`CompositeAggregation.toXContentFragment`,
///   CompositeAggregation.java:41-51).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum AggResult {
    Terms {
        doc_count_error_upper_bound: u64,
        sum_other_doc_count: u64,
        buckets: Vec<AggBucket>,
    },
    Buckets {
        buckets: Vec<AggBucket>,
    },
    Value {
        value: Value,
    },
    /// A12.4: composite payload. `after_key` is `None` when the page
    /// is empty (the cursor stream has reached its end), and
    /// `Some(<last bucket's key>)` on every non-empty page so
    /// the caller can round-trip it into the next request's
    /// `composite.after`. Keys follow the declared source order.
    Composite {
        #[serde(skip_serializing_if = "Option::is_none")]
        after_key: Option<serde_json::Map<String, Value>>,
        buckets: Vec<AggBucket>,
    },
}

/// A12.1+A12.2: bucket payload. L2b: ES 8.6.1 order. A `date_histogram`
/// bucket writes `key_as_string`, `key`, `doc_count`
/// (`InternalDateHistogram.Bucket.toXContent`,
/// InternalDateHistogram.java:119-134); a `terms` bucket writes `key`,
/// `doc_count` (`InternalTerms.Bucket.toXContent`, InternalTerms.java:
/// 125-135, `StringTerms.keyToXContent` / `LongTerms.keyToXContent` with
/// the RAW format); a composite bucket writes `key` (object, source order)
/// and `doc_count` (`CompositeAggregation.bucketToXContent`,
/// CompositeAggregation.java:31-39). `key` carries the verbatim JSON type
/// so numeric / string keys round-trip unchanged.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AggBucket {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_as_string: Option<String>,
    pub key: Value,
    pub doc_count: u64,
}

/// OpenSearch-compatible shard summary for `_search`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SearchShards {
    pub total: u64,
    pub successful: u64,
    pub skipped: u64,
    pub failed: u64,
}

/// OpenSearch-compatible hit summary for `_search`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SearchHits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<SearchHitsTotal>,
    pub max_score: Option<f64>,
    pub hits: Vec<Value>,
}

/// OpenSearch-compatible total hit count metadata.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SearchHitsTotal {
    pub value: u64,
    pub relation: &'static str,
}

const DEFAULT_HIGHLIGHT_FRAGMENT_SIZE: usize = 100;
const DEFAULT_HIGHLIGHT_FRAGMENT_COUNT: usize = 5;
const MAX_HIGHLIGHT_FRAGMENT_SIZE: usize = 50_000;
const MAX_HIGHLIGHT_FRAGMENT_COUNT: usize = 1_000;

pub fn build_search_response(hits: Vec<Value>, total: u64, took: u64) -> SearchResponse {
    build_search_response_with_total(
        hits,
        Some(SearchHitsTotal {
            value: total,
            relation: "eq",
        }),
        took,
    )
}

pub fn build_search_response_with_total(
    hits: Vec<Value>,
    total: Option<SearchHitsTotal>,
    took: u64,
) -> SearchResponse {
    SearchResponse {
        took,
        timed_out: false,
        shards: SearchShards {
            total: 1,
            successful: 1,
            skipped: 0,
            failed: 0,
        },
        hits: SearchHits {
            total,
            max_score: None,
            hits,
        },
        scroll_id: None,
        aggregations: None,
        direct_must_fused: false,
    }
}

/// OpenSearch 7+ default cap: a `_search` request that does not specify
/// `track_total_hits` reports an exact total only up to this number of
/// hits, otherwise it returns `relation = "gte"`.
const DEFAULT_TRACK_TOTAL_HITS_CAP: u64 = 10_000;

/// Mirrors ES 7.x `index.max_result_window` default: `from + size` must not
/// exceed this value or the search fails fast with HTTP 400.
const MAX_RESULT_WINDOW: u64 = 10_000;

/// Resolve the OpenSearch `hits.total` field shape from a `track_total_hits` mode.
pub fn resolve_total_hits(total: u64, mode: Option<&TrackTotalHits>) -> Option<SearchHitsTotal> {
    match mode {
        None => {
            if total <= DEFAULT_TRACK_TOTAL_HITS_CAP {
                Some(SearchHitsTotal {
                    value: total,
                    relation: "eq",
                })
            } else {
                Some(SearchHitsTotal {
                    value: DEFAULT_TRACK_TOTAL_HITS_CAP,
                    relation: "gte",
                })
            }
        }
        Some(TrackTotalHits::Exact) => Some(SearchHitsTotal {
            value: total,
            relation: "eq",
        }),
        Some(TrackTotalHits::Disabled) => None,
        Some(TrackTotalHits::UpTo(limit)) => {
            if total <= *limit {
                Some(SearchHitsTotal {
                    value: total,
                    relation: "eq",
                })
            } else {
                Some(SearchHitsTotal {
                    value: *limit,
                    relation: "gte",
                })
            }
        }
    }
}

/// MVP L1: runtime fuzzy configuration of a parsed `SearchQuery::Fuzzy`
/// (values already validated at parse time).
fn fuzzy_config(
    fuzziness: Fuzziness,
    prefix_length: usize,
    max_expansions: usize,
    transpositions: bool,
) -> FuzzyQueryConfig {
    FuzzyQueryConfig {
        fuzziness,
        prefix_length,
        max_expansions,
        transpositions,
    }
}

/// MVP L1b: a postings-backed candidate set, and whether it is EXACTLY the
/// clause's match set (no `_source` re-check needed). Exactness is decided
/// during resolution, so a sub-clause skipped as unresolvable can never be
/// reported exact.
///
/// Contract with `within` (see [`posting_candidates`]): for the documents of
/// `within`, `ids` contains every match (superset) and, when `exact`, only
/// matches. Outside `within` the set is unspecified — callers intersect
/// with `within` anyway.
struct Candidates {
    /// Ascending, unique internal document ids.
    ids: Vec<u32>,
    exact: bool,
}

impl Candidates {
    fn exact(ids: Vec<u32>) -> Self {
        Self { ids, exact: true }
    }
}

/// PR #29 re-review (P1-4): an exact `prefix` whose postings read failed,
/// as the ES-shaped 500 of the request (`search_phase_execution_exception`,
/// all shards failed). The detail names the clause and the failure kind —
/// no file path. Propagated instead of declining to the unbounded
/// `_source` scan, which is what OOM-killed the process on 28.9 M
/// documents.
pub(crate) fn prefix_read_error(
    index: &str,
    field: &str,
    value: &str,
    error: PostingsReadError,
) -> OpenSearchError {
    OpenSearchError::query_shard_failure(
        StatusCode::INTERNAL_SERVER_ERROR,
        index,
        "exception",
        &format!("failed to read postings for exact prefix [{field}={value}]: {error:?}"),
    )
}

/// PR #29 review #13.92 (P0-1/P1-4): a `term`/`match`/term-scan clause
/// taking part in an exact intersection whose postings read failed, as
/// the same ES-shaped 500. Never a partial result answered with 200.
pub(crate) fn term_read_error(
    index: &str,
    field: &str,
    value: &str,
    error: PostingsReadError,
) -> OpenSearchError {
    OpenSearchError::query_shard_failure(
        StatusCode::INTERNAL_SERVER_ERROR,
        index,
        "exception",
        &format!("failed to read postings for term [{field}={value}]: {error:?}"),
    )
}

/// Per-request candidate resolution context. The index mapping is cloned
/// lazily, only when a `range` / geo clause needs its field type.
struct CandidateCtx<'a> {
    state: &'a AppState,
    index: &'a str,
    mapping: std::cell::OnceCell<Option<IndexMapping>>,
    /// Link lot 3: the fuzzy expansions candidate resolution computed, per
    /// [`fuzzy_clause_key`], handed to the scoring context so each clause
    /// is expanded once per query (the expansion was ~56 of ~72 ms of CPU
    /// per bulk-link row, computed twice).
    fuzzy_expansions: std::cell::RefCell<PreparedFuzzyExpansions>,
    /// PR #29 review (P1): the out-of-window exact prefix sets candidate
    /// resolution built, per `(field, value)` clause, handed to the
    /// scoring context so the (potentially wide) term-dictionary union is
    /// built once per query instead of once per phase — modelled on
    /// `fuzzy_expansions` above.
    exact_prefix_terms: std::cell::RefCell<PreparedExactPrefixes>,
    /// PR #29 re-review (P2-1): failed exact-prefix builds, remembered per
    /// clause so an identical repeated clause reuses the failure instead
    /// of re-reading the term dictionary for every occurrence.
    exact_prefix_failures: std::cell::RefCell<HashMap<(String, String), PostingsReadError>>,
    /// CPU lot 6b.4: the dense bitmaps of this request's fuzzy clauses. One
    /// pair of `next_doc_id / 8`-byte buffers for the whole search, so a dense
    /// `fuzziness+prefix` clause reuses the allocation of the previous one —
    /// and zeroes only the words it set — instead of materialising 3.6 MB per
    /// token at 28.9 M documents.
    fuzzy_union_scratch: std::cell::RefCell<UnionScratch>,
}

/// Link lot 3: fuzzy expansions per [`fuzzy_clause_key`].
type PreparedFuzzyExpansions = HashMap<FuzzyClauseKey, std::sync::Arc<Vec<FuzzyTokenExpansion>>>;

/// PR #29 review (P1): out-of-window exact prefix sets per clause
/// `(field, value)`, shared between candidate resolution and scoring.
type PreparedExactPrefixes = HashMap<(String, String), std::sync::Arc<RoaringDocSet>>;

/// Candidate set already resolved by the doc-values aggregation path,
/// with the exact prefix sets that resolution built (shared onward to
/// scoring instead of rebuilt).
type ResolvedCandidates = (Candidates, PreparedExactPrefixes);

impl<'a> CandidateCtx<'a> {
    fn new(state: &'a AppState, index: &'a str) -> Self {
        Self {
            state,
            index,
            mapping: std::cell::OnceCell::new(),
            fuzzy_expansions: std::cell::RefCell::default(),
            exact_prefix_terms: std::cell::RefCell::default(),
            exact_prefix_failures: std::cell::RefCell::default(),
            fuzzy_union_scratch: std::cell::RefCell::default(),
        }
    }

    fn mapping(&self) -> Option<&IndexMapping> {
        self.mapping
            .get_or_init(|| self.state.index_mapping(self.index))
            .as_ref()
    }

    /// Link lot 2: [`prefix_is_exact`] against this index's mapping (read
    /// once, and only when a `prefix` clause asks).
    fn prefix_is_exact(&self, field: &str, value: &str) -> bool {
        self.mapping()
            .is_some_and(|mapping| prefix_is_exact(mapping, field, value))
    }

    /// Source verification must use the same fuzzy rewrite as candidate
    /// resolution, including for clauses skipped by the postings resolver.
    fn fuzzy_expansions_for_verification(
        &self,
        query: &SearchQuery,
    ) -> Result<std::cell::Ref<'_, PreparedFuzzyExpansions>, OpenSearchError> {
        let mut clauses = Vec::new();
        collect_fuzzy_clauses(query, &mut clauses);
        let mut prepared = self.fuzzy_expansions.borrow_mut();
        let missing: Vec<_> = clauses
            .into_iter()
            .filter_map(fuzzy_clause_key)
            .filter(|key| !prepared.contains_key(key))
            .collect();
        if !missing.is_empty() {
            self.state.with_search_reader(self.index, |reader| {
                if let Some(reader) = reader {
                    for key in missing {
                        if let std::collections::hash_map::Entry::Vacant(entry) =
                            prepared.entry(key)
                        {
                            let expansions = entry.key().expand(&reader)?;
                            entry.insert(std::sync::Arc::new(expansions));
                        }
                    }
                }
                Ok::<(), OpenSearchError>(())
            })?;
        }
        drop(prepared);
        Ok(self.fuzzy_expansions.borrow())
    }

    /// PR #29 review (P1): the shared out-of-window exact set of this
    /// clause — built once per query (repeat clauses reuse it) and kept
    /// for the scoring context. `Ok(None)` for an in-window or inexact
    /// prefix (served by the borrowed index postings / the re-checked
    /// path). A failed postings read is `Err` (P1-4: never a partial set,
    /// and never a silent decline to the unbounded `_source` scan); the
    /// failure is remembered per clause so identical repeats do not
    /// re-read (P2-1).
    fn exact_term_prefix_set(
        &self,
        field: &str,
        value: &str,
    ) -> Result<Option<std::sync::Arc<RoaringDocSet>>, OpenSearchError> {
        let key = (field.to_owned(), value.to_owned());
        if let Some(set) = self.exact_prefix_terms.borrow().get(&key) {
            return Ok(Some(std::sync::Arc::clone(set)));
        }
        if let Some(error) = self.exact_prefix_failures.borrow().get(&key) {
            return Err(prefix_read_error(self.index, field, value, *error));
        }
        match self
            .state
            .exact_term_prefix_set_checked(self.index, field, value)
        {
            Ok(Some(set)) => {
                self.exact_prefix_terms
                    .borrow_mut()
                    .insert(key, std::sync::Arc::clone(&set));
                Ok(Some(set))
            }
            Ok(None) => Ok(None),
            Err(error) => {
                self.exact_prefix_failures.borrow_mut().insert(key, error);
                Err(prefix_read_error(self.index, field, value, error))
            }
        }
    }
}

/// Whether resolving `query` walks a term dictionary with a predicate
/// (`range`, geo filters) — cheaper once a smaller candidate set from the
/// sibling clauses can restrict it (`within`), so such clauses resolve last.
fn contains_term_scan(query: &SearchQuery) -> bool {
    match query {
        SearchQuery::Range { .. }
        | SearchQuery::GeoDistance { .. }
        | SearchQuery::GeoBoundingBox { .. }
        | SearchQuery::GeoPolygon { .. } => true,
        SearchQuery::Bool {
            must,
            filter,
            should,
            ..
        } => must
            .iter()
            .chain(filter.iter())
            .chain(should.iter())
            .any(contains_term_scan),
        SearchQuery::FunctionScore { inner, .. } => contains_term_scan(inner),
        _ => false,
    }
}

/// PR #29 re-review (P1-1): whether `clause` is an out-of-window exact
/// `prefix` — its set can hold millions of ids, so in a conjunction it
/// resolves AFTER the selective clauses, intersected directly (roaring
/// membership) with the candidates still in play instead of materialising
/// its whole match set first.
fn is_out_of_window_exact_prefix(ctx: &CandidateCtx<'_>, clause: &SearchQuery) -> bool {
    let SearchQuery::Prefix { field, value } = clause else {
        return false;
    };
    ctx.mapping().is_some_and(|mapping| {
        prefix_is_exact(mapping, field, value) && !prefix_in_window(mapping, field, value)
    })
}

/// MVP L1b: whether `query` matches every live document of the index
/// (`match_all`, an empty `bool`, `bool.must:[match_all]`, a
/// `function_score` over one of those, …). Such a query has no candidate
/// set to resolve: callers serve it as `match_all` instead of a `_source`
/// full scan.
fn matches_every_document(query: &SearchQuery) -> bool {
    match query {
        SearchQuery::MatchAll { .. } => true,
        SearchQuery::Bool {
            must,
            filter,
            must_not,
            should,
            minimum_should_match,
            ..
        } => {
            must_not.is_empty()
                && must.iter().chain(filter.iter()).all(matches_every_document)
                && (should.is_empty()
                    || should
                        .iter()
                        .filter(|clause| matches_every_document(clause))
                        .count()
                        >= *minimum_should_match as usize)
        }
        SearchQuery::FunctionScore { inner, .. } => matches_every_document(inner),
        _ => false,
    }
}

/// MVP L1b: the constant `_score` of a query that matches every document
/// and scores them all alike (no `should` clause, no scoring function), as
/// `score_for_query` computes it; `None` when the score may vary per
/// document.
fn constant_match_all_score(query: &SearchQuery) -> Option<f64> {
    constant_match_all_score_f32(query, 1.0).map(f64::from)
}

/// L7: [`constant_match_all_score`] with the Lucene semantics of
/// [`plan_score`]: `MatchAllDocsQuery` scores its boost, an empty `bool`
/// is a `MatchAllDocsQuery`, a FILTER-only `bool` scores `0`, MUST clauses
/// sum in `double` then cast, boosts multiply top-down.
fn constant_match_all_score_f32(query: &SearchQuery, boost: f32) -> Option<f32> {
    match query {
        SearchQuery::MatchAll { boost: own } => Some(clause_boost(*own) * boost),
        SearchQuery::Bool {
            must,
            filter,
            must_not,
            should,
            boost: own,
            ..
        } => {
            if !must_not.is_empty() || !should.is_empty() {
                return None;
            }
            if !filter.iter().all(matches_every_document) {
                return None;
            }
            let boost = clause_boost(*own) * boost;
            if must.is_empty() && filter.is_empty() {
                return Some(boost);
            }
            let mut scores = Vec::with_capacity(must.len());
            for clause in must {
                scores.push(constant_match_all_score_f32(clause, boost)?);
            }
            Some(if scores.is_empty() {
                0.0
            } else {
                lucene_double_sum(scores)
            })
        }
        SearchQuery::FunctionScore {
            inner,
            boost: own,
            functions,
            ..
        } => {
            if !functions.is_empty() {
                return None;
            }
            constant_match_all_score_f32(inner, clause_boost(*own) * boost)
        }
        _ => None,
    }
}

/// PR #33 (additive): the one constant `_score` this branch PRICES, for a
/// whole-index request the general path would hydrate — or `None` for every
/// other query, which then keeps main's path exactly.
///
/// Main's [`constant_match_all_score`] stays what the general path and the
/// constant top-K use, unchanged; this is a stricter, separate gate used
/// only by the doc-values aggregation path when a request returns hits. The
/// accepted shapes are structurally exact:
///
/// * `match_all`;
/// * `bool` with at most ONE `must` clause and no `filter` / `should` /
///   `must_not` clause and no declared `minimum_should_match` — i.e.
///   `bool.must[match_all]` and the deces-backend
///   `bool.must[function_score.query.bool.must[]]`;
/// * `function_score` without `functions` and without a declared
///   `function_score.min_score`, around one of those.
///
/// Everything else declines, on purpose: a FILTER clause scores `0` and may
/// narrow the match set (`bool.filter[:[match_all]]`, the review's P1-6
/// shape); a `should` clause, or a `minimum_should_match` the DSL declared,
/// changes the score or the match set (P1-7); `BooleanQuery.rewrite`
/// deduplicates equal `must` clauses, so two `match_all` clauses are not
/// twice one; a scoring function reads `_source`; `function_score.min_score`
/// filters documents in ES (P1-5).
///
/// The value is the general scorer's, bit for bit: the accepted shapes need
/// no term statistic and no mapping, so [`whole_index_lucene_query`] builds
/// the same plan [`lucene_query`] would, and [`whole_index_plan_score`]
/// folds it through Lucene's own rewrite ([`surch_search::lucene_rewrite`])
/// exactly as [`PlanBuilder::weigh`] then [`plan_score`] do. That matters:
/// main's price multiplies the boosts top-down, and `f32` multiplication is
/// not associative — nested `bool` boosts 0.7 / 0.8 around a `match_all`
/// boost 0.9 give 0.5040000081062317 top-down but 0.5039999485015869
/// folded, and the folded one is what the general path reports as `_score`
/// and `max_score`. The one wrapper main prices itself (`function_score`
/// chains over `match_all`: the only accepted root `is_scoring_query` does
/// not send to the scorer) never reaches this price: a caller consults it
/// only where main priced nothing, so main's own value — top-down, `-0.0`
/// and `NaN` included — stays the answer.
fn whole_index_shortcut_score(query: &SearchQuery) -> Option<f64> {
    // A root `match_all` is a shape main already prices
    // ([`constant_match_all_score`], `constant_score` in
    // [`run_search_paths`]), so it keeps main's path untouched: this branch
    // only claims the wrappers main left to the scorer. Inside a wrapper the
    // same clause is accepted (the deces-backend `bool.must[]` parses to
    // `match_all`).
    if matches!(query, SearchQuery::MatchAll { .. }) {
        return None;
    }
    let plan = rewrite(whole_index_lucene_query(query)?);
    whole_index_plan_score(&plan, 1.0).map(f64::from)
}

/// PR #33: the Lucene query [`lucene_query`] builds for the shapes
/// [`whole_index_shortcut_score`] accepts — the same nodes, in the same
/// order, without a scoring context (none of those clauses reads a term
/// statistic or a mapping). `None` for every other query, so the accepted
/// set is decided here, structurally.
fn whole_index_lucene_query(query: &SearchQuery) -> Option<PlanQuery> {
    match query {
        SearchQuery::MatchAll { boost } => {
            Some(boosted(LuceneQuery::MatchAll, clause_boost(*boost)))
        }
        SearchQuery::Bool {
            must,
            filter,
            must_not,
            should,
            minimum_should_match,
            minimum_should_match_declared,
            boost,
        } if filter.is_empty()
            && must_not.is_empty()
            && should.is_empty()
            && *minimum_should_match == 0
            && !*minimum_should_match_declared
            && must.len() <= 1 =>
        {
            // `BoolQueryBuilder.doToQuery` builds a `MatchAllDocsQuery` for a
            // clause-less `bool`; the parser folds that shape into `MatchAll`
            // already, so `must` holds the single clause here.
            let Some(clause) = must.first() else {
                return Some(boosted(LuceneQuery::MatchAll, clause_boost(*boost)));
            };
            Some(boosted(
                LuceneQuery::Bool(BoolQuery {
                    must: vec![whole_index_lucene_query(clause)?],
                    should: Vec::new(),
                    filter: Vec::new(),
                    must_not: Vec::new(),
                    minimum_should_match: 0,
                }),
                clause_boost(*boost),
            ))
        }
        SearchQuery::FunctionScore {
            inner,
            boost,
            functions,
            score_mode,
            boost_mode,
            min_score_declared,
        } if functions.is_empty() && !*min_score_declared => Some(boosted(
            LuceneQuery::Opaque {
                payload: PlanLeaf::FunctionScore {
                    functions: Vec::new(),
                    score_mode: *score_mode,
                    boost_mode: *boost_mode,
                },
                inner: Some(Box::new(whole_index_lucene_query(inner)?)),
            },
            clause_boost(*boost),
        )),
        _ => None,
    }
}

/// PR #33: the score [`plan_score`] gives every document of an already
/// rewritten whole-index plan, or `None` when the plan is not that one
/// value. `boost` accumulates exactly as [`PlanBuilder::weigh`] accumulates
/// it (a `Boost` folds `own * boost` top-down from `1.0`), so the result is
/// the general scorer's, bit for bit.
fn whole_index_plan_score(plan: &PlanQuery, boost: f32) -> Option<f32> {
    match plan {
        // `MatchAllDocsQuery` scores the product of its enclosing boosts.
        LuceneQuery::MatchAll => Some(boost),
        LuceneQuery::Boost { query, boost: own } => whole_index_plan_score(query, own * boost),
        // `new BoostQuery(new ConstantScoreQuery(query), 0f)`
        // (BoostQuery.java:94-97), what a `boost: 0` wrapper rewrites to:
        // every document scores `0`.
        LuceneQuery::ConstantZero(query) => whole_index_plan_score(query, boost).map(|_| 0.0),
        // `FunctionScoreQuery.createWeight` passes the incoming boost to the
        // sub-weight, and with no function `CustomBoostFactorScorer.score`
        // returns the sub-query score.
        LuceneQuery::Opaque {
            payload: PlanLeaf::FunctionScore { functions, .. },
            inner,
        } => {
            if !functions.is_empty() {
                return None;
            }
            whole_index_plan_score(inner.as_deref()?, boost)
        }
        // Unreachable for the plans [`whole_index_lucene_query`] builds (the
        // rewrite collapses every accepted `bool` into its single clause),
        // kept so the fold covers the whole tree it can receive: `must`
        // clauses sum in `double` then cast (WANDScorer / ConjunctionScorer).
        LuceneQuery::Bool(bool_query) => {
            if !bool_query.should.is_empty()
                || !bool_query.must_not.is_empty()
                || !bool_query.filter.is_empty()
                || bool_query.minimum_should_match != 0
            {
                return None;
            }
            let scores = bool_query
                .must
                .iter()
                .map(|clause| whole_index_plan_score(clause, boost))
                .collect::<Option<Vec<f32>>>()?;
            Some(if scores.is_empty() {
                0.0
            } else {
                lucene_double_sum(scores)
            })
        }
        _ => None,
    }
}

/// MVP L1b: largest sibling candidate set (`within`) for which a `range` /
/// geo clause is checked on the candidates' `_source` instead of walking
/// its term dictionary (hydrating ~2 k documents costs a few ms; a geo
/// walk over ~40 k distinct points or a broad date range over millions of
/// postings costs more at 29 M documents).
const TERM_SCAN_SOURCE_CHECK_MAX: usize = 2_048;

#[cfg(test)]
thread_local! {
    /// Test-only override of [`TERM_SCAN_SOURCE_CHECK_MAX`] (per thread), so
    /// the guard exercises both the `_source` check and the restricted walk
    /// on a small fixture.
    static TERM_SCAN_SOURCE_CHECK_OVERRIDE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_term_scan_source_check_max_for_test(max: Option<usize>) {
    TERM_SCAN_SOURCE_CHECK_OVERRIDE.with(|cell| cell.set(max));
}

fn term_scan_source_check_max() -> usize {
    #[cfg(test)]
    if let Some(max) = TERM_SCAN_SOURCE_CHECK_OVERRIDE.with(std::cell::Cell::get) {
        return max;
    }
    TERM_SCAN_SOURCE_CHECK_MAX
}

/// CPU lot 4a.2: largest sibling candidate set for which a restricted
/// `range` reads the certified lexical column instead of walking the term
/// dictionary. The read is one code per candidate id plus two binary
/// searches per segment, so it stays bounded by the set; above this, a
/// candidate set larger than the range's own postings is walked the old way
/// whatever the estimate says. 65 536 ids: the deces `within` sets the
/// measured family keeps (63 k) fit, a whole-index restriction does not.
const RANGE_ORDINAL_MAX_IDS: usize = 65_536;

#[cfg(test)]
thread_local! {
    /// Test-only switch (per thread) that turns the Lot 4a.2 restricted
    /// column read off, so a test can compare both regimes on one index.
    static RANGE_ORDINAL_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test-only count of `range` clauses the certified column answered.
    static RANGE_ORDINAL_SERVED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Test-only count of posting estimates the restricted range regime
    /// walked the term dictionary for.
    static RANGE_ORDINAL_ESTIMATES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn set_range_ordinal_disabled_for_test(disabled: bool) {
    RANGE_ORDINAL_DISABLED.with(|cell| cell.set(disabled));
}

/// Test-only: how many `range` clauses the certified column answered since
/// the last call (thread-local).
#[cfg(test)]
pub(crate) fn take_range_ordinal_served_for_test() -> u64 {
    RANGE_ORDINAL_SERVED.with(|cell| cell.replace(0))
}

/// Test-only: how many posting estimates the restricted range regime walked
/// the term dictionary for since the last call (thread-local). An
/// uncertified clause must never be counted here.
#[cfg(test)]
pub(crate) fn take_range_ordinal_estimates_for_test() -> u64 {
    RANGE_ORDINAL_ESTIMATES.with(|cell| cell.replace(0))
}

fn range_ordinal_disabled() -> bool {
    #[cfg(test)]
    {
        RANGE_ORDINAL_DISABLED.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

#[cfg(test)]
thread_local! {
    /// CPU lot 7: test-only switch (per thread) that turns the fold of an
    /// all-required `should` pool into the eager cost-ordered pool off, so a
    /// test can compare one index against the pre-lot resolution.
    static MSM_CONJUNCTION_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// CPU lot 7: test-only count of the bools the fold answered (thread
    /// local). A shape the preconditions reject resolves exactly as main did,
    /// so parity alone cannot prove the fold declined — this can.
    static MSM_CONJUNCTION_FOLDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn set_msm_conjunction_disabled_for_test(disabled: bool) {
    MSM_CONJUNCTION_DISABLED.with(|cell| cell.set(disabled));
}

/// Test-only: how many bools the fold answered since the last call (thread
/// local).
#[cfg(test)]
pub(crate) fn take_msm_conjunction_folds_for_test() -> u64 {
    MSM_CONJUNCTION_FOLDS.with(|cell| cell.replace(0))
}

fn msm_conjunction_disabled() -> bool {
    #[cfg(test)]
    {
        MSM_CONJUNCTION_DISABLED.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

#[cfg(test)]
#[path = "search_cost_led_main.rs"]
mod search_cost_led_main;

#[cfg(test)]
thread_local! {
    static MAIN_CANDIDATES: std::cell::Cell<bool> = const {
        std::cell::Cell::new(false)
    };
}

fn candidate_term_hits(
    ctx: &CandidateCtx<'_>,
    field: &str,
    value: &str,
    operator: Option<MatchOperator>,
    within: Option<&[u32]>,
) -> Result<Vec<u32>, OpenSearchError> {
    ctx.state
        .with_search_reader(ctx.index, |reader| {
            reader.map_or_else(
                || Ok(Vec::new()),
                |reader| {
                    reader.candidate_term_hits(
                        field,
                        value,
                        operator.map(|operator| operator == MatchOperator::And),
                        within,
                    )
                },
            )
        })
        .map_err(|error| term_read_error(ctx.index, field, value, error))
}

/// Resolve the postings-backed candidate set of `query` (see
/// [`Candidates`]). `None` means "no candidate set" (the caller falls back
/// to a scan, or skips the clause inside a `bool`). `within`, when given,
/// lets a term-scan clause (`range`, geo) keep only those documents instead
/// of materialising its whole match set.
fn posting_candidates(
    ctx: &CandidateCtx<'_>,
    query: &SearchQuery,
    within: Option<&[u32]>,
) -> Result<Option<Candidates>, OpenSearchError> {
    #[cfg(test)]
    if MAIN_CANDIDATES.get() {
        return search_cost_led_main::resolve(ctx, query, within);
    }

    // Lot 0b: recall is timed HERE, by the resolver every top-K path calls,
    // so the path that really ran it owns `surch_dbg_generic_recall_us{path}`.
    // A nested resolution (`function_score` unwrap, bool arms) is part of its
    // parent and is neither timed nor counted twice.
    let recall = search_phases::start_recall();
    let outermost = recall.outermost();
    let candidates = posting_candidates_inner(ctx, query, within);
    if outermost {
        if let Ok(Some(candidates)) = &candidates {
            let count = candidates.ids.len() as u64;
            search_phases::add_candidates(count);
            search_phases::record_temp_bytes(search_phases::id_vector_bytes(count));
        }
    }
    drop(recall);
    if outermost {
        Stage::Expansion.check()?;
    }
    candidates
}

fn posting_candidates_inner(
    ctx: &CandidateCtx<'_>,
    query: &SearchQuery,
    within: Option<&[u32]>,
) -> Result<Option<Candidates>, OpenSearchError> {
    let (state, index) = (ctx.state, ctx.index);
    // Link lot 1: a postings-backed leaf given `within` returns only its
    // matches inside `within` (the contract term-scan clauses already
    // follow): every caller intersects the result with a subset of `within`,
    // so the final candidate set is unchanged, but nothing larger than
    // `within` is materialised. The `exact` flag is relative to `within`:
    // a sub-query whose candidates are exact inside `within` (possibly an
    // empty set) makes the enclosing intersection exact, even where the
    // unrestricted resolution would have been a superset (review of
    // 28a19e4, F1: a valid promotion, not a parity change).
    // Optimisation #10 (beat-ES): candidate resolution + intersection works on
    // internal `u32` doc-ids (cheap integer compares, no allocation) instead of
    // public `_id` `BTreeSet<String>` (which clones a `String` per matching doc
    // — tens of thousands per clause per query on common name terms, the deces
    // 87 ms residual). Public ids are resolved only for the final top-K window.
    match query {
        SearchQuery::SpanFirst { end: 0, .. } => Ok(Some(Candidates::exact(Vec::new()))),
        SearchQuery::SpanTerm { field, value, .. }
        | SearchQuery::SpanFirst { field, value, .. } => {
            let ids = state
                .with_search_reader(index, |reader| {
                    reader.map_or_else(
                        || Ok(Vec::new()),
                        |reader| {
                            if crate::state::term_field_is_object(reader.mapping(), field) {
                                return Ok(Vec::new());
                            }
                            let term = reader.mapping().span_term_lookup_value(field, value);
                            reader.restricted_term_ids(field, &term, within)
                        },
                    )
                })
                .map_err(|error| term_read_error(index, field, value, error))?;
            Ok(Some(Candidates {
                exact: ids.is_empty() || matches!(query, SearchQuery::SpanTerm { .. }),
                ids,
            }))
        }
        SearchQuery::Term { field, value } => {
            let ids = candidate_term_hits(ctx, field, value, None, within)?;
            Ok(Some(Candidates::exact(ids)))
        }
        SearchQuery::Match {
            field,
            value,
            operator,
        } => {
            let ids = candidate_term_hits(ctx, field, value, Some(*operator), within)?;
            Ok(Some(Candidates::exact(ids)))
        }
        // A6 phase 2 / out-of-bounds prefix lot: an exact `prefix`
        // resolves from postings — inside the `index_prefixes` window
        // from the write-time table, outside it from the base field's
        // terms as one shared roaring set (built once per query by
        // `ctx`, reused by scoring; walk the smaller side against
        // `within` so a wide prefix next to a selective clause never
        // materialises its whole match set). Declared exact only where
        // [`prefix_is_exact`] proves the postings hold the ES match set;
        // otherwise `prefix_field_matches` re-checks the `_source`. A
        // failed postings read on an exact prefix propagates as a server
        // error (PR #29 re-review, P1-4) — never a partial set declared
        // exact (P0), and never a silent decline to the unbounded scan.
        SearchQuery::Prefix { field, value } => {
            if let Some(set) = ctx.exact_term_prefix_set(field, value)? {
                Ok(Some(Candidates::exact(intersect_prefix(&set, within))))
            } else {
                let ids = state
                    .with_search_reader(index, |reader| {
                        reader.map_or(Ok(None), |reader| {
                            reader.candidate_prefix_hits(field, value, within)
                        })
                    })
                    .map_err(|error| prefix_read_error(index, field, value, error))?;
                Ok(ids.map(|ids| Candidates {
                    ids,
                    exact: ctx.prefix_is_exact(field, value),
                }))
            }
        }
        SearchQuery::MultiMatch {
            query,
            fields,
            operator,
        } => {
            let mut matches = RoaringDocSet::default();
            for field in fields {
                // Main resolves all fields before intersecting with siblings.
                for id in candidate_term_hits(ctx, field, query, Some(*operator), None)? {
                    matches.insert(id);
                }
            }
            Ok(Some(Candidates::exact(matches.iter().collect())))
        }
        // MVP L1: fuzzy clauses (`fuzzy`, `match`+`fuzziness`) resolve from
        // the postings of their FST-expanded terms — never a `_source` scan.
        // Always `Some` (possibly empty) and exact.
        SearchQuery::Fuzzy {
            field,
            value,
            fuzziness,
            operator,
            prefix_length,
            max_expansions,
            transpositions,
            ..
        } => {
            let Some(key) = fuzzy_clause_key(query) else {
                return Ok(None);
            };
            let prepared = ctx.fuzzy_expansions.borrow().get(&key).cloned();
            let (ids, expansions) = state
                .documents_for_fuzzy_prepared_checked(
                    index,
                    field,
                    value,
                    fuzzy_config(*fuzziness, *prefix_length, *max_expansions, *transpositions),
                    *operator == MatchOperator::And,
                    within,
                    prepared,
                    &mut ctx.fuzzy_union_scratch.borrow_mut(),
                )
                .map_err(|error| term_read_error(index, field, value, error))?;
            if let Some(expansions) = expansions {
                ctx.fuzzy_expansions.borrow_mut().insert(key, expansions);
            }
            Ok(Some(Candidates::exact(ids)))
        }
        // MVP L1b: a term-scan filter restricted to a SMALL sibling candidate
        // set is cheaper checked on those documents' `_source` (the
        // reference semantics, hence exact) than by walking a whole term
        // dictionary — e.g. a geo filter next to a name clause.
        SearchQuery::Range { .. }
        | SearchQuery::GeoDistance { .. }
        | SearchQuery::GeoBoundingBox { .. }
        | SearchQuery::GeoPolygon { .. }
            if within.is_some_and(|within| within.len() <= term_scan_source_check_max()) =>
        {
            let within = within.expect("the arm guard requires `within`");
            let Some(mapping) = ctx.mapping() else {
                return Ok(refuse(FallbackReason::CandidatesUnresolved));
            };
            // Lot 0b: the `_source` verification reads of this arm are what
            // the deces range family pays when a sibling clause is selective.
            let verify_timer = PhaseTimer::start(Phase::SourceVerify);
            let kept: Vec<u32> = state
                .sources_with_internal_ids(index, within)
                .into_iter()
                .filter(|(_, source)| query_matches(query, source, mapping))
                .map(|(id, _)| id)
                .collect();
            drop(verify_timer);
            search_phases::add_source_verify(within.len() as u64);
            search_phases::add_restriction(within.len() as u64, kept.len() as u64);
            if let SearchQuery::Range { .. } = query {
                search_phases::add_range_regime(search_phases::RangeRegime::SourceVerify);
            }
            Ok(Some(Candidates::exact(kept)))
        }
        // MVP L1b: `range` on a mapped text / keyword / numeric field walks
        // the term dictionary (FST byte range, or every term filtered
        // numerically) and unions the postings — exact by construction
        // (`range_field_matches` applies the same `RangeTermPlan`).
        SearchQuery::Range { field, bounds } => {
            let Some(mapping) = ctx.mapping() else {
                return Ok(None);
            };
            // A `date` range has no byte-range plan (its bounds are calendar
            // values), but its dictionary is small (one term per distinct
            // day): evaluate the `_source` predicate once per term rather
            // than once per document of the index.
            // P1-3 (6th cross-review of 710c89b): under a name collision —
            // a literal `date` field that is also the write path of a
            // declared sub-field (`p.raw` beside `p.fields.raw`) — the
            // postings of `field` are the UNION of both writings, so a
            // term rebuilt by the shortcut need not be a value of the
            // literal date field at all (the keyword sub-field's `""`
            // term passed the lexical fallback). The shortcut's
            // certificate is void there: decline it and let the
            // `_source` predicate (the literal reading `_count`
            // applies) answer. Without a collision the shortcut
            // serves exactly as before.
            if mapping
                .field(field)
                .is_some_and(|mapped| mapped.field_type == FieldType::Date)
                && subfield_readings(mapping, field).is_empty()
            {
                let ids = state
                    .documents_for_date_values_checked(
                        index,
                        field,
                        &|value| range_value_matches(value, field, bounds, mapping),
                        within,
                    )
                    .map_err(|error| term_read_error(index, field, "", error))?;
                let Some(ids) = ids else {
                    return Ok(refuse(FallbackReason::CandidatesUnresolved));
                };
                if let Some(within) = within {
                    search_phases::add_restriction(within.len() as u64, ids.len() as u64);
                }
                search_phases::add_range_regime(search_phases::RangeRegime::TermWalk);
                return Ok(Some(Candidates::exact(ids)));
            }
            let Some(plan) = range_term_plan(mapping, field, bounds) else {
                return Ok(None);
            };
            if matches!(plan, RangeTermPlan::Nothing) {
                return Ok(Some(Candidates::exact(Vec::new())));
            }
            let (lower, upper) = plan.fst_bounds();
            // CPU lot 4a.2: a range clause already restricted by a selective
            // sibling clause reads those candidates' certified lexical
            // column instead of unioning the postings of every term in its
            // window (the deces family: 2.7 M postings visited to keep 63 k).
            if let Some(served) =
                restricted_range_ordinal_candidates(state, index, field, &plan, within)?
            {
                return Ok(Some(served));
            }
            let Some(ids) = state
                .documents_for_term_scan_internal_checked(
                    index,
                    field,
                    lower,
                    upper,
                    &mut |term| Some(plan.accepts(term)),
                    within,
                )
                .map_err(|error| term_read_error(index, field, "", error))?
            else {
                return Ok(refuse(FallbackReason::CandidatesUnresolved));
            };
            // Lot 0b: the term scan narrowed its union to `within`.
            if let Some(within) = within {
                search_phases::add_restriction(within.len() as u64, ids.len() as u64);
            }
            search_phases::add_range_regime(search_phases::RangeRegime::TermWalk);
            Ok(Some(Candidates::exact(ids)))
        }
        // MVP L1b: geo filters on a `geo_point` field walk the field's term
        // dictionary (one term per distinct indexed point) with the same
        // point predicate as the `_source` check.
        SearchQuery::GeoDistance {
            field,
            lat,
            lon,
            distance_meters,
        } => geo_candidates(ctx, field, within, |p_lat, p_lon| {
            geo_distance_point_matches(p_lat, p_lon, *lat, *lon, *distance_meters)
        }),
        SearchQuery::GeoBoundingBox {
            field,
            top_lat,
            bottom_lat,
            left_lon,
            right_lon,
        } => geo_candidates(ctx, field, within, |p_lat, p_lon| {
            geo_bounding_box_point_matches(
                p_lat,
                p_lon,
                *top_lat,
                *bottom_lat,
                *left_lon,
                *right_lon,
            )
        }),
        SearchQuery::GeoPolygon { field, points } => {
            geo_candidates(ctx, field, within, |p_lat, p_lon| {
                geo_polygon_point_matches(p_lat, p_lon, points)
            })
        }
        SearchQuery::Bool {
            must,
            filter,
            should,
            must_not,
            minimum_should_match,
            ..
        } => {
            // Optimisation #11 (beat-ES): when the bool is a pure conjunction of
            // single-term clauses, intersect via a leapfrog/galloping walk over
            // the posting skip-lists instead of materialising every clause's
            // full posting list (O(df) each) then BTreeSet-intersecting. This is
            // the deces residual — `bool{minimum_should_match:2, should:[match
            // PRENOM, match NOM]}`: drive the rarer name's postings and
            // `advance_to` the other. `should` is included only when it is NOT a
            // disjunction (MSM == n_should → every should required); otherwise
            // its union restricts the candidate space and a must/filter-only
            // intersection would drop true matches, so we fall back. Parity-safe:
            // the leapfrog result is exactly the intersection of the same
            // clauses (a superset of true matches; `query_matches` still
            // enforces must_not / MSM downstream).
            let should_all_required =
                !should.is_empty() && *minimum_should_match as usize == should.len();
            if should.is_empty() || should_all_required {
                let mut required: Vec<&SearchQuery> = must.iter().chain(filter.iter()).collect();
                if should_all_required {
                    required.extend(should.iter());
                }
                // (field, value, is_term) for the leapfrog: the unified
                // guard applies to TERM clauses only, never to `match`.
                let mut pairs: Vec<(&str, &str, bool)> = Vec::with_capacity(required.len());
                // (field, value, require_all_terms) for the multi-token fallback,
                // collected only while every required clause is a `match`.
                let mut match_clauses: Vec<(&str, &str, bool)> = Vec::with_capacity(required.len());
                let mut flat = true;
                let mut all_match = true;
                for q in &required {
                    match q {
                        SearchQuery::Match {
                            field,
                            value,
                            operator,
                        } => {
                            pairs.push((field.as_str(), value.as_str(), false));
                            match_clauses.push((
                                field.as_str(),
                                value.as_str(),
                                *operator == MatchOperator::And,
                            ));
                        }
                        SearchQuery::Term { field, value } => {
                            pairs.push((field.as_str(), value.as_str(), true));
                            all_match = false;
                        }
                        _ => {
                            flat = false;
                            break;
                        }
                    }
                }
                if flat && pairs.len() >= 2 {
                    // Both shortcuts return the full conjunction as on main.
                    // An enclosing bool may use that set's cardinality to
                    // choose between a term scan and a source check.
                    // Single-token conjunction: the galloping leapfrog. Declines
                    // (None) when any clause is multi-token (a compound name).
                    // Exact unless a `must_not` (never applied here) remains.
                    if let Some(ids) = state.conjunction_leapfrog(index, &pairs) {
                        return Ok(Some(Candidates {
                            ids,
                            exact: must_not.is_empty(),
                        }));
                    }
                    // #20 fix: a multi-token clause (e.g. prénom "JEAN PIERRE")
                    // made the leapfrog decline; the old fallback materialised
                    // the full `jean ∪ pierre` union (~7.5ms p95) only to
                    // intersect down to ≤10 docs. Drive the smallest clause +
                    // membership-check instead — no union allocation.
                    if all_match {
                        if let Some(ids) = state.conjunction_of_matches(index, &match_clauses) {
                            return Ok(Some(Candidates {
                                ids,
                                exact: must_not.is_empty(),
                            }));
                        }
                    }
                }
            }

            bool_generic_candidates(
                ctx,
                must,
                filter,
                must_not,
                should,
                *minimum_should_match,
                within,
            )
        }
        // Optimisation #1 (beat-ES): a `function_score` matches EXACTLY the
        // docs its inner query matches — the scoring functions only re-rank,
        // they never filter. So resolve candidates from the inner query (and
        // let scoring apply the functions later). Without this, the matchID
        // deces query `bool.must[function_score{ bool{should…} }]` failed
        // candidate resolution at the wrapper (`_ => None`) and fell back to a
        // full 1.36M-doc scan. Parity-safe: same matched set.
        SearchQuery::FunctionScore { inner, .. } => posting_candidates(ctx, inner, within),
        _ => Ok(None),
    }
}

/// A required clause that always resolves to an exact postings set
/// intersected with its input. A single required leaf wrapped with optional
/// scoring clauses follows the same candidate path. In particular, a bool
/// eligible for the fast conjunctions cannot qualify here.
fn orderable_postings_leaf<'a>(
    ctx: &CandidateCtx<'_>,
    query: &'a SearchQuery,
) -> Option<&'a SearchQuery> {
    match query {
        SearchQuery::Term { .. }
        | SearchQuery::SpanTerm { .. }
        | SearchQuery::Match { .. }
        | SearchQuery::Fuzzy {
            operator: MatchOperator::Or,
            ..
        } => Some(query),
        SearchQuery::Prefix { field, value }
            if !field.trim().is_empty() && ctx.prefix_is_exact(field, value) =>
        {
            Some(query)
        }
        SearchQuery::FunctionScore { inner, .. } => orderable_postings_leaf(ctx, inner),
        SearchQuery::Bool {
            must,
            filter,
            minimum_should_match: 0,
            must_not,
            ..
        } if must_not.is_empty() => {
            let mut required = must.iter().chain(filter);
            let leaf = required.next()?;
            if required.next().is_some() {
                return None;
            }
            orderable_postings_leaf(ctx, leaf)
        }
        _ => None,
    }
}

fn estimate_clause_cost(
    ctx: &CandidateCtx<'_>,
    reader: &IndexReader<'_>,
    query: &SearchQuery,
) -> Option<u64> {
    let estimate_terms = |field: &str, value: &str, operator: Option<MatchOperator>| {
        let terms = reader.candidate_tokens(field, value, operator.is_some());
        let mut cost = None::<u64>;
        for term in terms {
            let df = reader.candidate_term_cost(field, &term).ok()?;
            cost = Some(match cost {
                Some(previous) if operator == Some(MatchOperator::And) => previous.min(df),
                Some(previous) => previous.saturating_add(df),
                None => df,
            });
        }
        Some(cost.unwrap_or(0))
    };
    match query {
        SearchQuery::SpanTerm { field, value, .. } => {
            let term = reader.mapping().span_term_lookup_value(field, value);
            reader.candidate_term_cost(field, &term).ok()
        }
        SearchQuery::Term { field, value } => estimate_terms(field, value, None),
        SearchQuery::Match {
            field,
            value,
            operator,
        } => estimate_terms(field, value, Some(*operator)),
        SearchQuery::Prefix { field, value } => reader.candidate_prefix_cost(field, value),
        SearchQuery::Fuzzy {
            field,
            value,
            fuzziness,
            prefix_length,
            max_expansions,
            transpositions,
            ..
        } => {
            let key = fuzzy_clause_key(query)?;
            let prepared = ctx.fuzzy_expansions.borrow().get(&key).cloned();
            let expansions = match prepared {
                Some(expansions) => expansions,
                None => {
                    let config =
                        fuzzy_config(*fuzziness, *prefix_length, *max_expansions, *transpositions);
                    let expansions =
                        std::sync::Arc::new(reader.fuzzy_expansions(field, value, config).ok()?);
                    ctx.fuzzy_expansions
                        .borrow_mut()
                        .insert(key, std::sync::Arc::clone(&expansions));
                    expansions
                }
            };
            expansions
                .iter()
                .flat_map(|token| &token.terms)
                .try_fold(0u64, |total, term| {
                    Some(total.saturating_add(reader.candidate_term_cost(field, &term.term).ok()?))
                })
        }
        _ => None,
    }
}

/// CPU lot 7 — fold an all-required `should` pool into the eager pool.
///
/// A `bool` whose `minimum_should_match` equals `should.len()` requires every
/// `should` clause, so its candidate set IS the intersection of those clauses —
/// exactly what the eager loop of [`bool_generic_candidates`] already computes
/// for `must`/`filter`: order the clauses by [`estimate_clause_cost`],
/// materialise the cheapest against the incoming `within`, then resolve each
/// later clause with `within = running`. Folding the all-required `should`
/// clauses into that pool is what makes the expensive side of matchID's
/// `bool{minimum_should_match: 2, should: [fuzzy, match]}` cheap: the rare
/// sibling materialises first, and lot 6b then serves the fuzzy clause from its
/// selective probes instead of decoding a dense union.
///
/// The preconditions are strict, and any of them failing returns `Ok(None)` so
/// the caller runs the pre-lot resolution verbatim:
///
/// - `should` is non-empty, `minimum_should_match == should.len()` (the
///   EFFECTIVE value the parser clamps) and `must_not` is empty, whose clauses
///   this resolver never applies;
/// - no pooled clause is a term scan or an out-of-window exact prefix, so the
///   scan-last ordering of the eager loop keeps its invariants;
/// - every pooled clause is orderable ([`orderable_postings_leaf`]: a `term`,
///   `match` or `fuzzy{or}` leaf, an exact prefix, a `function_score` unwrap, or
///   the `bool{minimum_should_match: 0, must_not: []}` wrapper the parser puts
///   around a boosted clause — the matchID sub-bool), has a provably exact
///   match set ([`candidate_set_is_exact`]) and a known cost
///   ([`estimate_clause_cost`] of its LEAF: the wrapper itself costs nothing);
/// - at least two clauses are pooled.
///
/// Exactness holds because intersection is commutative and every restricted
/// resolution returns exactly its clause's matches inside `within`: the ids,
/// the `total`, the hit order and every `_score` bit are the pre-lot ones.
/// Scoring is untouched — the expansions costing caches are the ones the
/// scoring context reuses.
#[allow(clippy::too_many_arguments)]
fn msm_conjunction_candidates(
    ctx: &CandidateCtx<'_>,
    must: &[SearchQuery],
    filter: &[SearchQuery],
    must_not: &[SearchQuery],
    should: &[SearchQuery],
    minimum_should_match: u32,
    within: Option<&[u32]>,
) -> Result<Option<Candidates>, OpenSearchError> {
    if msm_conjunction_disabled()
        || should.is_empty()
        || minimum_should_match as usize != should.len()
        || !must_not.is_empty()
    {
        return Ok(None);
    }
    let mut pool: Vec<&SearchQuery> = Vec::with_capacity(must.len() + filter.len() + should.len());
    for clause in must.iter().chain(filter).chain(should) {
        // A `match_all` required clause restricts nothing and is not orderable:
        // it keeps the pre-lot resolution, which skips it.
        if matches!(clause, SearchQuery::MatchAll { .. })
            || contains_term_scan(clause)
            || is_out_of_window_exact_prefix(ctx, clause)
            || !candidate_set_is_exact(clause, ctx)
        {
            return Ok(None);
        }
        pool.push(clause);
    }
    if pool.len() < 2 {
        return Ok(None);
    }
    // Cost every pooled clause from its orderable leaf — dictionary counts
    // only, never a postings decode. One clause without a price keeps the
    // pre-lot resolution.
    let costs = ctx.state.with_search_reader(ctx.index, |reader| {
        let reader = reader?;
        pool.iter()
            .map(|clause| {
                let leaf = orderable_postings_leaf(ctx, clause)?;
                estimate_clause_cost(ctx, &reader, leaf)
            })
            .collect::<Option<Vec<u64>>>()
    });
    let Some(costs) = costs else {
        return Ok(None);
    };
    // Cheapest first, written order on a tie — the order the eager loop's
    // `sort_by_cached_key` gives its group.
    let mut order: Vec<usize> = (0..pool.len()).collect();
    order.sort_by_key(|&index| (costs[index], index));

    let mut exact = true;
    let mut running: Option<Vec<u32>> = None;
    // CPU lot 7.2: one observation per conjunction, and only when the request
    // asked for attribution. The production path reads the flag once and keeps
    // no counter.
    let attributed = search_phases::counting();
    let mut cheap_ids = 0u64;
    let mut probe_terms = 0u64;
    let mut blocks = 0u64;
    for (position, &index) in order.iter().enumerate() {
        let restricted = running.as_deref().or(within);
        let Some((candidates, terms, decoded)) =
            resolve_pooled_clause(ctx, pool[index], restricted, attributed)?
        else {
            // Every pooled clause is orderable, so this cannot happen; decline
            // to the pre-lot resolution rather than publish a partial
            // intersection.
            return Ok(None);
        };
        probe_terms = probe_terms.saturating_add(terms);
        blocks = blocks.saturating_add(decoded);
        exact &= candidates.exact;
        running = Some(match running.take() {
            Some(previous) => sorted_intersection(&previous, &candidates.ids),
            None => candidates.ids,
        });
        if position == 0 {
            cheap_ids = running.as_ref().map_or(0, |ids| ids.len() as u64);
        }
        if running.as_ref().is_some_and(Vec::is_empty) {
            // Every pooled clause is a superset of its matches inside
            // `within`: an empty intersection is exact.
            break;
        }
    }
    search_phases::add_msm_conjunction(search_phases::MsmConjunctionWork {
        cheap_df: costs[order[0]],
        expensive_df: costs[order[order.len() - 1]],
        cheap_ids,
        probe_terms,
        blocks,
    });
    // Every pooled clause resolved (or the intersection emptied, which is
    // exact too), so `running` is the set the pre-lot resolution computed
    // clause by clause.
    let ids = running.unwrap_or_default();
    let exact = exact || ids.is_empty();
    Ok(Some(folded_conjunction(ids, exact)))
}

/// One pooled clause of a folded conjunction, plus the work CPU lot 7.2
/// attributes to the conjunction when the request asked for it: `terms` is the
/// number of fuzzy expansion terms resolved with a restriction, including
/// the first clause when it inherits `within` from its parent. `blocks` counts
/// the postings blocks the clause decoded.
fn resolve_pooled_clause(
    ctx: &CandidateCtx<'_>,
    clause: &SearchQuery,
    within: Option<&[u32]>,
    attributed: bool,
) -> Result<Option<(Candidates, u64, u64)>, OpenSearchError> {
    if !attributed {
        return Ok(posting_candidates(ctx, clause, within)?.map(|candidates| (candidates, 0, 0)));
    }
    let terms = if within.is_some() {
        fuzzy_leaf_terms(ctx, clause)
    } else {
        0
    };
    let (resolved, work) = PostingsDecodeWork::measure(|| posting_candidates(ctx, clause, within));
    Ok(resolved?.map(|candidates| (candidates, terms, work.blocks)))
}

/// CPU lot 7.2: the fuzzy expansion terms `clause` resolves — one probed term
/// list each where lot 6b picks the selective regime, the same terms read
/// whole where it does not. A non-fuzzy clause walks none.
fn fuzzy_leaf_terms(ctx: &CandidateCtx<'_>, clause: &SearchQuery) -> u64 {
    let Some(leaf) = orderable_postings_leaf(ctx, clause) else {
        return 0;
    };
    let Some(key) = fuzzy_clause_key(leaf) else {
        return 0;
    };
    // Costing priced every pooled clause already, so its expansions are the
    // ones this resolution reads.
    let prepared = ctx.fuzzy_expansions.borrow().get(&key).cloned();
    prepared.as_ref().map_or(0, |expansions| {
        expansions
            .iter()
            .map(|expansion| expansion.terms.len() as u64)
            .sum()
    })
}

/// The candidate set the all-required `should` fold publishes, counted for the
/// tests and a plain construction in production.
fn folded_conjunction(ids: Vec<u32>, exact: bool) -> Candidates {
    #[cfg(test)]
    MSM_CONJUNCTION_FOLDS.with(|cell| cell.set(cell.get().saturating_add(1)));
    Candidates { ids, exact }
}

/// Sort consecutive exact postings clauses by estimated cardinality. Their
/// final intersection supplies the same input to the next clause as written
/// order. Keep main's phase ordering and inputs for all other resolutions,
/// including scans that choose their path based on the input cardinality.
#[allow(clippy::too_many_arguments)]
fn bool_generic_candidates(
    ctx: &CandidateCtx<'_>,
    must: &[SearchQuery],
    filter: &[SearchQuery],
    must_not: &[SearchQuery],
    should: &[SearchQuery],
    minimum_should_match: u32,
    within: Option<&[u32]>,
) -> Result<Option<Candidates>, OpenSearchError> {
    // CPU lot 7: an all-required `should` pool is a conjunction, so it joins
    // the eager pool below instead of being resolved clause by clause against
    // the same `within`.
    if let Some(candidates) = msm_conjunction_candidates(
        ctx,
        must,
        filter,
        must_not,
        should,
        minimum_should_match,
        within,
    )? {
        return Ok(Some(candidates));
    }
    let mut exact = must_not.is_empty();
    let mut used_postings = false;
    let should_restricts = !should.is_empty() && minimum_should_match >= 1;
    let mut eager = Vec::new();
    let mut deferred_prefixes = Vec::new();
    let mut scans = Vec::new();
    for clause in must
        .iter()
        .chain(filter.iter())
        .filter(|clause| !matches!(clause, SearchQuery::MatchAll { .. }))
    {
        if contains_term_scan(clause) {
            scans.push(clause);
        } else if is_out_of_window_exact_prefix(ctx, clause) {
            deferred_prefixes.push(clause);
        } else {
            eager.push((clause, orderable_postings_leaf(ctx, clause)));
        }
    }
    let should_scans = should_restricts && should.iter().any(contains_term_scan);

    // Each direct `should` contributes one set, even if its own query has
    // several matching leaves. Unresolvable clauses leave MSM to verification.
    let resolve_should = |within: Option<&[u32]>,
                          exact: &mut bool|
     -> Result<Option<Vec<Vec<u32>>>, OpenSearchError> {
        let all_required = minimum_should_match as usize == should.len();
        let mut sets = Vec::new();
        let mut union = RoaringDocSet::default();
        for clause in should {
            let Some(candidates) = posting_candidates(ctx, clause, within)? else {
                *exact = false;
                return Ok(None);
            };
            *exact &= candidates.exact;
            if !all_required && minimum_should_match == 1 {
                for (slot, id) in candidates.ids.into_iter().enumerate() {
                    Stage::Scoring.at(slot)?;
                    union.insert(id);
                }
            } else {
                sets.push(candidates.ids);
            }
        }
        Ok(Some(if all_required {
            sets
        } else if minimum_should_match == 1 {
            vec![union.iter().collect()]
        } else {
            vec![minimum_should_match_ids(
                sets,
                minimum_should_match as usize,
            )]
        }))
    };

    // Link lot 1: the required sets are resolved one after the other, each
    // restricted to the intersection so far (`posting_candidates` with
    // `within`), so a broad clause (a fuzzy frequent first name, a year
    // prefix) only tests membership against the documents still in play
    // instead of materialising its whole match set. A `minimum_should_match:
    // 1` disjunction of plain `term`/`match` clauses (the deces link
    // `should: [NOM, DATE_NAISSANCE]`, typically far smaller than the
    // required fuzzy clauses) drives. The intersection of the same sets is
    // unchanged; only the order and the size of the intermediates change.
    let should_drives = should_restricts
        && !should_scans
        && minimum_should_match == 1
        && should
            .iter()
            .all(|clause| matches!(clause, SearchQuery::Term { .. } | SearchQuery::Match { .. }));
    let mut running: Option<Vec<u32>> = None;
    let absorb = |running: &mut Option<Vec<u32>>, current: Vec<u32>| -> bool {
        *running = Some(match running.take() {
            Some(previous) => sorted_intersection(&previous, &current),
            None => current,
        });
        running.as_ref().is_some_and(Vec::is_empty)
    };
    if should_drives {
        if let Some(should_sets) = resolve_should(within, &mut exact)? {
            used_postings = true;
            for current in should_sets {
                if absorb(&mut running, current) {
                    // Every required set is a superset of the matches
                    // within `within`: an empty intersection is exact.
                    return Ok(Some(Candidates::exact(Vec::new())));
                }
            }
        }
    }
    eager.extend(deferred_prefixes.into_iter().map(|clause| (clause, None)));
    for group in eager.chunk_by_mut(|(_, left), (_, right)| left.is_some() && right.is_some()) {
        if group.len() > 1 {
            ctx.state.with_search_reader(ctx.index, |reader| {
                if let Some(reader) = reader {
                    group.sort_by_cached_key(|&(_, leaf)| {
                        leaf.and_then(|leaf| estimate_clause_cost(ctx, &reader, leaf))
                            .unwrap_or(u64::MAX)
                    });
                }
            });
        }
        for &(clause, _) in group.iter() {
            match posting_candidates(ctx, clause, running.as_deref().or(within)) {
                Ok(Some(candidates)) => {
                    exact &= candidates.exact;
                    used_postings = true;
                    if absorb(&mut running, candidates.ids) {
                        return Ok(Some(Candidates::exact(Vec::new())));
                    }
                }
                Ok(None) => exact = false,
                Err(error) => return Err(error),
            }
        }
    }
    if should_restricts && !should_scans && !should_drives {
        if let Some(should_sets) = resolve_should(running.as_deref().or(within), &mut exact)? {
            used_postings = true;
            for current in should_sets {
                if absorb(&mut running, current) {
                    return Ok(Some(Candidates::exact(Vec::new())));
                }
            }
        }
    }

    for clause in scans {
        let restrict = running.as_deref().or(within);
        match posting_candidates(ctx, clause, restrict) {
            Ok(Some(candidates)) => {
                exact &= candidates.exact;
                used_postings = true;
                if absorb(&mut running, candidates.ids) {
                    return Ok(Some(Candidates::exact(Vec::new())));
                }
            }
            Ok(None) => exact = false,
            Err(error) => return Err(error),
        }
    }
    if should_scans {
        let should_sets = resolve_should(running.as_deref().or(within), &mut exact)?;
        if let Some(should_sets) = should_sets {
            used_postings = true;
            for current in should_sets {
                absorb(&mut running, current);
            }
        }
    }

    if !used_postings {
        return Ok(None);
    }
    Ok(running.map(|ids| Candidates { ids, exact }))
}

/// Merge the sorted, unique ids of the direct clauses. Only one id per
/// clause can contribute to a document's count.
fn minimum_should_match_ids(sets: Vec<Vec<u32>>, minimum: usize) -> Vec<u32> {
    let mut sets: Vec<_> = sets.into_iter().map(Vec::into_iter).collect();
    let mut pending: BinaryHeap<_> = sets
        .iter_mut()
        .enumerate()
        .filter_map(|(clause, ids)| ids.next().map(|id| Reverse((id, clause))))
        .collect();
    let mut matches = Vec::new();
    let mut previous = None;
    let mut count = 0;
    let mut visited = 0;
    while let Some(Reverse((id, clause))) = pending.pop() {
        if Stage::Scoring.at(visited).is_err() {
            return Vec::new();
        }
        visited += 1;
        if previous != Some(id) {
            previous = Some(id);
            count = 0;
        }
        count += 1;
        if count == minimum {
            matches.push(id);
        }
        if let Some(next) = sets[clause].next() {
            pending.push(Reverse((next, clause)));
        }
    }
    matches
}

/// CPU lot 4a.2: answer a `range` clause from the certified lexical column
/// of the sibling candidate set `within` instead of the term walk.
///
/// The cost choice compares the two sides of the same restriction: the walk
/// reads the postings of every accepted dictionary term (`estimate`, the
/// exact sum of their document frequencies), the column read costs one code
/// per candidate id plus two `O(log D)` binary searches per segment. The
/// column wins only when the estimate is strictly larger than the set, and
/// the set is at most [`RANGE_ORDINAL_MAX_IDS`]. `Ok(None)` = keep the walk:
/// no `within`, a plan that is not a lexical byte window (a numeric plan
/// parses every term, `Nothing` never reaches here), no certificate — in
/// which case the index refuses before returning any document, so the
/// fallback is never a partial answer — or a set the walk serves cheaper.
fn restricted_range_ordinal_candidates(
    state: &AppState,
    index: &str,
    field: &str,
    plan: &RangeTermPlan,
    within: Option<&[u32]>,
) -> Result<Option<Candidates>, OpenSearchError> {
    let Some(within) = within else {
        return Ok(None);
    };
    if range_ordinal_disabled()
        || !matches!(plan, RangeTermPlan::Bytes { .. })
        || within.len() > RANGE_ORDINAL_MAX_IDS
    {
        return Ok(None);
    }
    // CPU lot 4a review (P2): the certificate FIRST. Pricing the term walk
    // below walks the field's dictionary and sums its per-term document
    // frequencies, which a clause no column can serve (a normalised `.raw`
    // twin, a `date` parent, a multi-valued column) must not pay at all.
    let certified = state
        .certifies_range_ordinal(index, field, within)
        .map_err(|error| keyword_column_error(index, &error))?;
    if !certified {
        return Ok(None);
    }
    let (lower, upper) = plan.fst_bounds();
    #[cfg(test)]
    RANGE_ORDINAL_ESTIMATES.with(|cell| cell.set(cell.get().saturating_add(1)));
    let estimate = state
        .estimated_range_postings(index, field, lower, upper, &mut |term| plan.accepts(term))
        .map_err(|error| term_read_error(index, field, "", error))?
        .unwrap_or(0);
    if estimate <= within.len() as u64 {
        return Ok(None);
    }
    let Some(ids) = state
        .candidates_for_range_ordinal(index, field, lower, upper, within)
        .map_err(|error| keyword_column_error(index, &error))?
    else {
        return Ok(None);
    };
    search_phases::add_restriction(within.len() as u64, ids.len() as u64);
    search_phases::add_range_regime(search_phases::RangeRegime::Ordinal);
    #[cfg(test)]
    RANGE_ORDINAL_SERVED.with(|cell| cell.set(cell.get().saturating_add(1)));
    Ok(Some(Candidates::exact(ids)))
}

/// MVP L1b: candidate set of a geo filter on a `geo_point` field, from a
/// walk of the field's term dictionary (one term per distinct indexed
/// point: ~40 k communes for matchID's `GEOPOINT_*`, versus 29 M documents)
/// with the same point predicate as the `_source` check — exact. Declines
/// (`None`) on a non-`geo_point` field or when a term is a bare number (the
/// `[lon, lat]` array form, whose two coordinates the indexer flattened).
fn geo_candidates(
    ctx: &CandidateCtx<'_>,
    field: &str,
    within: Option<&[u32]>,
    inside: impl Fn(f64, f64) -> bool,
) -> Result<Option<Candidates>, OpenSearchError> {
    use std::ops::Bound;
    let is_geo_point = ctx
        .mapping()
        .and_then(|mapping| mapping.resolve_field(field))
        .is_some_and(|resolved| resolved.field_type == FieldType::GeoPoint);
    if !is_geo_point {
        return Ok(None);
    }
    let Some(ids) = ctx
        .state
        .documents_for_term_scan_internal_checked(
            ctx.index,
            field,
            Bound::Unbounded,
            Bound::Unbounded,
            &mut |term| match geo_term_point(term) {
                GeoTerm::Point(lat, lon) => Some(inside(lat, lon)),
                GeoTerm::Invalid => Some(false),
                GeoTerm::Ambiguous => None,
            },
            within,
        )
        .map_err(|error| term_read_error(ctx.index, field, "", error))?
    else {
        return Ok(None);
    };
    Ok(Some(Candidates::exact(ids)))
}

/// Whether `id` has the shape of the scroll ids Surch issues (32 lowercase
/// hex digits, `Uuid::simple`): only those can name an expired context.
pub(crate) fn is_surch_scroll_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// ES 8.6.1 answer to a scroll id it cannot decode
/// (`TransportSearchHelper.parseScrollId`): 400
/// `illegal_argument_exception` "Cannot parse scroll id", caused by what
/// the URL-safe base64 decoder or the first `readString` length check
/// raised; `None` for the failures not reproduced (padding, later reads).
pub(crate) fn scroll_id_parse_cause(id: &str) -> Option<(&'static str, String)> {
    // Java `Base64.getUrlDecoder().decode(String)` (ISO-8859-1 bytes):
    // `decodedOutLength` first refuses a single byte.
    if id.chars().count() == 1 {
        return Some((
            "illegal_argument_exception",
            "Input byte[] should at least have 2 bytes for base64 bytes".to_owned(),
        ));
    }
    let mut sextets = Vec::with_capacity(id.len());
    for ch in id.chars() {
        let byte = u32::from(ch);
        let byte = if byte > 0xff { u32::from(b'?') } else { byte };
        let value = match byte {
            0x41..=0x5a => byte - 0x41,
            0x61..=0x7a => byte - 0x61 + 26,
            0x30..=0x39 => byte - 0x30 + 52,
            0x2d => 62,
            0x5f => 63,
            // Padding has its own rules: no cause written.
            0x3d => return None,
            // `Integer.toString(src[sp - 1], 16)` of a signed byte.
            other => {
                let hex = if other >= 0x80 {
                    format!("-{:x}", 0x100 - other)
                } else {
                    format!("{other:x}")
                };
                return Some((
                    "illegal_argument_exception",
                    format!("Illegal base64 character {hex}"),
                ));
            }
        };
        sextets.push(value);
    }
    if sextets.len() % 4 == 1 {
        return Some((
            "illegal_argument_exception",
            "Last unit does not have enough valid bits".to_owned(),
        ));
    }
    let mut bytes = Vec::with_capacity(sextets.len() * 3 / 4);
    for chunk in sextets.chunks(4) {
        let mut bits: u32 = 0;
        for (position, sextet) in chunk.iter().enumerate() {
            bits |= sextet << (18 - 6 * position);
        }
        let len = match chunk.len() {
            4 => 3,
            3 => 2,
            _ => 1,
        };
        bytes.extend_from_slice(&bits.to_be_bytes()[1..=len]);
    }
    // `readString` -> `readArraySize` -> `readVInt`, then
    // `ensureCanReadBytes(size)`.
    let mut size: u32 = 0;
    let mut read = 0;
    loop {
        // A truncated vint or more than 5 bytes: other exceptions.
        let byte = *bytes.get(read)?;
        if read == 5 {
            return None;
        }
        size |= u32::from(byte & 0x7f) << (7 * read);
        read += 1;
        if byte & 0x80 == 0 {
            break;
        }
    }
    let size = i32::from_ne_bytes(size.to_ne_bytes());
    let remaining = bytes.len() - read;
    (size >= 0 && usize::try_from(size).ok()? > remaining).then(|| {
        (
            "e_o_f_exception",
            format!("tried to read: {size} bytes but only {remaining} remaining"),
        )
    })
}

/// Axum handler for the OpenSearch-compatible `/{index}/_search` endpoint.
pub async fn search_handler(
    State(state): State<AppState>,
    Path(target): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    body: String,
) -> impl IntoResponse {
    let received_at = Instant::now();
    execute(
        state,
        Endpoint::Search,
        body.len(),
        move |state, context| handle_search(&state, &target, &params, &body, context, received_at),
    )
    .await
}

fn handle_search(
    state: &AppState,
    target: &str,
    params: &HashMap<String, String>,
    body: &str,
    context: &ExecutionContext,
    received_at: Instant,
) -> axum::response::Response {
    if let Err(error) = validate_index_name(target) {
        return error.into_response();
    }
    let indices = state.resolve_index(target);
    if indices.is_empty() {
        return OpenSearchError::index_not_found(target).into_response();
    }

    // `?scroll=1m` triggers the stateful scan path: skip the search
    // cache (each scroll session is logically unique), install a
    // ScrollContext, and decorate the response with `_scroll_id`.
    // Le harnais L2 emploie aussi `request_cache=false` : ce paramètre
    // OpenSearch conserve la sémantique de recherche, mais interdit qu'une
    // réponse mémorisée masque l'hydratation `_source` mesurée.
    let scroll_keepalive = params.get("scroll").map(String::as_str);
    let request_cache = params.get("request_cache").map(String::as_str);
    let cache_eligible = !params.contains_key("timeout")
        && search_response_cache_eligible(indices.len(), scroll_keepalive, request_cache)
        && !body_has_timeout(body);
    let cache_key = if cache_eligible {
        Some(hash_search_body(body))
    } else {
        None
    };

    if let (Some(key), Some(index)) = (cache_key, indices.first()) {
        if let Some((mut bytes, direct_must_fused)) = state.search_cache_get(index, key) {
            metrics::counter!("surch_search_cache_hit_total").increment(1);
            // Une réponse P1a directe reste directe quand le cache évite de
            // rejouer le scorer. La provenance est écrite à l'insertion :
            // une réponse saine RAM, disque ou multi-segment peut donc
            // incrémenter ce compteur depuis le cache.
            if direct_must_fused {
                metrics::counter!("surch_bool_direct_must_fused_total").increment(1);
            }
            let query_type = classify_search_body(body);
            metrics::counter!(
                "surch_search_total",
                "index" => target.to_owned(),
                "query_type" => query_type,
            )
            .increment(1);
            metrics::histogram!("surch_search_duration_seconds")
                .record(received_at.elapsed().as_secs_f64());
            let took = received_at.elapsed().as_millis();
            if took != 0 {
                // Cached responses have no scroll ID, so `took` comes first.
                const TOOK_PREFIX: &[u8] = br#"{"took":"#;
                debug_assert!(bytes.starts_with(br#"{"took":0,"#));
                let offset = TOOK_PREFIX.len();
                bytes.splice(offset..offset + 1, took.to_string().bytes());
            }
            return axum::http::Response::builder()
                .status(StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(bytes))
                .expect("cached response should build")
                .into_response();
        }
    }

    let publication = cache_key
        .zip(indices.first())
        .map(|(key, index)| (key, index, state.search_cache_generation(index)));
    // #20 instrumentation: split the server-side request envelope into parse /
    // run / serialize, since the search core measured ~0.1ms p95 while the
    // bool/full round-trip is ~10ms — the time is OUTSIDE the search.
    let t_parse = std::time::Instant::now();
    let parsed = parse_search_request(body).map_err(|error| error.for_shard_index(&indices[0]));
    metrics::histogram!("surch_dbg_parse_us").record(t_parse.elapsed().as_micros() as f64);
    match parsed {
        Ok(mut request) => {
            if let Some(value) = params.get("timeout") {
                request.timeout = match parse_search_timeout(value) {
                    Ok(timeout) => timeout,
                    Err(error) => return error.into_response(),
                };
            }
            // ES QueryPhase only installs a query timeout when there is
            // no scroll context. Still validate the supplied TimeValue.
            if scroll_keepalive.is_some() {
                request.timeout = None;
            }
            let scroll = if let Some(keepalive) = scroll_keepalive {
                let slot = match state.scroll_table.reserve(&indices[0]) {
                    Ok(slot) => slot,
                    Err(error) => return error.into_response(),
                };
                let snapshot = match state.scroll_snapshot(&indices) {
                    Ok(snapshot) => snapshot,
                    Err(error) => return error.into_response(),
                };
                if let Err(error) = snapshot.charge_scroll(state, &indices[0], body.len()) {
                    return error.into_response();
                }
                Some((slot, snapshot, parse_scroll_ttl(keepalive)))
            } else {
                None
            };
            let reader = scroll.as_ref().map_or(state, |(_, snapshot, _)| snapshot);
            if let Err(error) = validate_sort_fields(reader, &indices, &request) {
                return error.into_response();
            }
            let query_type = classify_query(request.query.as_ref());
            let t_run = std::time::Instant::now();
            // Re-review2 P1-2: hold the streaming served flush across
            // this handler's scroll publication and cache publication
            // below; flushed at the end of the handler, discarded by
            // the guard on every early return.
            let _served_hold = StreamingServedHold::new(context);
            let mut response =
                match run_search_with_context(reader, &indices, &request, Some(context)) {
                    Ok(response) => response,
                    Err(error) => return error.into_response(),
                };
            metrics::histogram!("surch_dbg_run_us").record(t_run.elapsed().as_micros() as f64);
            if let Some((slot, snapshot, ttl)) = scroll.filter(|_| !response.timed_out) {
                let from = usize::try_from(request.from.unwrap_or(0)).unwrap_or(usize::MAX);
                let size = usize::try_from(request.size.unwrap_or(10)).unwrap_or(usize::MAX);
                let ctx = ScrollContext {
                    indices: indices.clone(),
                    snapshot,
                    request,
                    cursor: from.saturating_add(size),
                    size,
                    expires_at: Instant::now() + ttl,
                };
                // Re-review2 P1-2: the publication arbitrates the
                // terminal completion under the registry lock — a
                // disconnect landing before it wins here, publishes
                // nothing, and (via the hold guard) counts nothing
                // served. No early `finish` completes the context
                // before this point any more.
                match slot.publish_arbitrated(ctx, context) {
                    Ok(Some(scroll_id)) => response.scroll_id = Some(scroll_id),
                    Ok(None) => return missing_scroll("cleared"),
                    Err(error) => return error.into_response(),
                }
            }
            response.took = received_at.elapsed().as_millis() as u64;
            let t_ser = std::time::Instant::now();
            let serialized = crate::es_json::to_es_json_vec(&response);
            metrics::histogram!("surch_dbg_serialize_us")
                .record(t_ser.elapsed().as_micros() as f64);
            let bytes = match serialized {
                Ok(bytes) => bytes,
                Err(_) => {
                    metrics::counter!(
                        "surch_search_total",
                        "index" => target.to_owned(),
                        "query_type" => query_type,
                    )
                    .increment(1);
                    metrics::histogram!("surch_search_duration_seconds")
                        .record(received_at.elapsed().as_secs_f64());
                    return crate::es_json::es_json_response(&response);
                }
            };
            if let Some((key, index, generation)) =
                publication.filter(|_| !response.timed_out && context.checkpoint().is_ok())
            {
                // Cache a placeholder for each hit's own elapsed time.
                let mut cached = response.clone();
                cached.took = 0;
                if let Ok(cache_bytes) = crate::es_json::to_es_json_vec(&cached) {
                    #[cfg(test)]
                    if let Some(hook) = &state.before_cache_put {
                        hook();
                    }
                    state.search_cache_put(
                        index,
                        &generation,
                        key,
                        cache_bytes,
                        response.direct_must_fused,
                        context,
                    );
                }
            }
            // Re-review2 P1-2: every service arbitration of this
            // request is behind us (scroll publication arbitrated
            // above, cache publication arbitrated inside
            // `search_cache_put`'s finish). Flush the deferred
            // streaming served mark now: a disconnect that landed
            // during serialization wins the finish here and the
            // request answers the typed cancellation unserved. A
            // query timeout keeps the response (executor semantics),
            // also unserved.
            match flush_streaming_terms_served(context) {
                Ok(()) | Err(CancelCause::QueryTimeout) => {}
                Err(cause) => return OpenSearchError::from(cause).into_response(),
            }
            metrics::counter!(
                "surch_search_total",
                "index" => target.to_owned(),
                "query_type" => query_type,
            )
            .increment(1);
            metrics::histogram!("surch_search_duration_seconds")
                .record(received_at.elapsed().as_secs_f64());
            axum::http::Response::builder()
                .status(StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(bytes))
                .expect("response should build")
                .into_response()
        }
        Err(error) => error.into_response(),
    }
}

/// Engine guards arm and observe thread-local diagnostics on the same
/// thread as the synchronous request body, including its HTTP response.
#[cfg(test)]
fn search_with_test_instrumentation(
    state: &AppState,
    target: &str,
    body: &str,
) -> axum::response::Response {
    let started_at = Instant::now();
    handle_search(
        &state.for_bounded_search(),
        target,
        &HashMap::from([("request_cache".to_owned(), "false".to_owned())]),
        body,
        &ExecutionContext::new(started_at + std::time::Duration::from_secs(60), None),
        started_at,
    )
}

/// Axum handler for `POST /_search/scroll`. Looks up a scroll context
/// by id, returns the next page (offset `cursor`, length `size`),
/// advances the cursor, and reinstalls the context unless the cursor
/// has caught up to the total. Unknown scroll ids return HTTP 404
/// with an OpenSearch-shaped error envelope.
pub async fn scroll_handler(
    State(state): State<AppState>,
    body: String,
) -> axum::response::Response {
    let received_at = Instant::now();
    execute(
        state,
        Endpoint::Scroll,
        body.len(),
        move |state, context| handle_scroll(&state, &body, context, received_at),
    )
    .await
}

fn missing_scroll(id: &str) -> axum::response::Response {
    // ES 8.6.1 SearchScrollAsyncAction.onShardFailure has no shard
    // target during the first phase. Even DirectResponseChannel wraps
    // the cause in RemoteTransportException, so ES also emits caused_by.
    let cause = serde_json::json!({
        "type":"search_context_missing_exception",
        "reason":format!("No search context found for id [{id}]")
    });
    (
        StatusCode::NOT_FOUND,
        axum::Json(serde_json::json!({
            "error":{
                "root_cause":[cause],"type":"search_phase_execution_exception",
                "reason":"all shards failed","phase":"query","grouped":true,
                "failed_shards":[{"shard":-1,"index":null,"reason":cause}],"caused_by":cause
            },"status":404
        })),
    )
        .into_response()
}

fn handle_scroll(
    state: &AppState,
    body: &str,
    context: &ExecutionContext,
    received_at: Instant,
) -> axum::response::Response {
    let request = match parse_scroll_request(body) {
        Ok(req) => req,
        Err(error) => return error.into_response(),
    };

    // 400 only when the decoding failure is reproduced: any other id
    // (one ES might parse) keeps the missing-context 404.
    if !is_surch_scroll_id(&request.scroll_id) {
        if let Some(cause) = scroll_id_parse_cause(&request.scroll_id) {
            return OpenSearchError::request(
                StatusCode::BAD_REQUEST,
                "illegal_argument_exception",
                "Cannot parse scroll id",
                Some(cause),
            )
            .into_response();
        }
    }
    let Some(page) = state.scroll_table.page(&request.scroll_id) else {
        return missing_scroll(&request.scroll_id);
    };

    // Build a one-shot SearchRequest at offset `cursor` and size
    // `ctx.size`. We deliberately keep every other knob from the
    // original request (query, source, sort, …) so the scrolled
    // pages stay consistent with the initial `_search`.
    let ctx = page.context();
    let mut paged = ctx.request.clone();
    paged.timeout = None;
    paged.from = Some(ctx.cursor as u64);
    paged.size = Some(ctx.size as u64);
    // Re-review2 P1-2: hold the deferred streaming served flush across
    // the cursor advance below (discarded by the guard on the error
    // and clear paths, flushed after a successful advance).
    let _served_hold = StreamingServedHold::new(context);
    let mut response =
        match run_search_with_context(&ctx.snapshot, &ctx.indices, &paged, Some(context)) {
            // A truncated candidate set cannot establish the next offset.
            Ok(response) if response.timed_out => {
                return OpenSearchError::from(CancelCause::QueryTimeout).into_response();
            }
            Ok(response) => response,
            Err(error) => return error.into_response(),
        };

    // Advance the cursor by the number of hits actually returned (the
    // scoring path may filter via `min_score`, so `size` is an upper
    // bound, not an exact count).
    let returned = response.hits.hits.len();
    // L2b: a scroll page collects only the documents after the previous
    // page (`ScrollingTopDocsCollectorContext`), so ES's `max_score` is the
    // best score OF THIS PAGE, `null` once the page is empty
    // (TopDocsCollectorContext.java:278-286).
    if response.hits.max_score.is_some() {
        response.hits.max_score = response
            .hits
            .hits
            .iter()
            .filter_map(|hit| hit.get("_score").and_then(Value::as_f64))
            .reduce(f64::max);
    }

    // L2b: ES keeps the scroll context alive until its keep-alive expires
    // or `DELETE _search/scroll`, and every scroll page — the empty one
    // that ends the stream included — carries `_scroll_id` first
    // (SearchResponse.java:275-277). Re-install the context with a fresh
    // expiry on every page; an exhausted context answers empty pages.
    let ttl = parse_scroll_ttl(&request.scroll);
    #[cfg(test)]
    if let Some(hook) = &state.before_scroll_advance_for_test {
        hook();
    }
    // Re-review2 P1-2: the advance arbitrates the terminal completion
    // under the registry lock. A disconnect winning there rolls the
    // page back under the old id (replayable) instead of replacing it;
    // a clear winning answers 404 unserved. No early `finish` here.
    match page.advance_arbitrated(returned, ttl, context) {
        Ok(Some(scroll_id)) => response.scroll_id = Some(scroll_id),
        Ok(None) => return missing_scroll(&request.scroll_id),
        Err(error) => return error.into_response(),
    }
    match flush_streaming_terms_served(context) {
        Ok(()) | Err(CancelCause::QueryTimeout) => {}
        Err(cause) => return OpenSearchError::from(cause).into_response(),
    }
    response.took = received_at.elapsed().as_millis() as u64;
    crate::es_json::es_json_response(&response)
}

/// Body of a `POST /_search/scroll` request.
#[derive(Clone, Debug)]
struct ScrollRequestBody {
    scroll: String,
    scroll_id: String,
}

fn parse_scroll_request(body: &str) -> Result<ScrollRequestBody, OpenSearchError> {
    let value: Value = serde_json::from_str(body).map_err(|error| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            error.to_string(),
        )
    })?;
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "scroll request body must be an object",
        )
    })?;
    let scroll_id = object
        .get("scroll_id")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "scroll request requires `scroll_id`",
            )
        })?
        .to_string();
    let scroll = object
        .get("scroll")
        .and_then(Value::as_str)
        .unwrap_or("1m")
        .to_string();
    Ok(ScrollRequestBody { scroll, scroll_id })
}

/// Stable label value for the `query_type` dimension of
/// `surch_search_total`. Anything outside the explicit set folds into
/// `"other"` so the cardinality of the metric stays bounded.
fn classify_query(query: Option<&SearchQuery>) -> &'static str {
    match query {
        Some(SearchQuery::Match { .. }) => "match",
        Some(SearchQuery::MultiMatch { .. }) => "multi_match",
        Some(SearchQuery::Term { .. }) => "term",
        Some(SearchQuery::Bool { .. }) => "bool",
        _ => "other",
    }
}

/// Best-effort classification of a raw search body for the cache-hit
/// path, where the body has not been parsed yet. Falls back to
/// `"other"` whenever the JSON is missing or malformed.
fn classify_search_body(body: &str) -> &'static str {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return "other";
    };
    let Some(query) = value.get("query").and_then(Value::as_object) else {
        return "other";
    };
    if query.contains_key("match") {
        "match"
    } else if query.contains_key("multi_match") {
        "multi_match"
    } else if query.contains_key("term") {
        "term"
    } else if query.contains_key("bool") {
        "bool"
    } else {
        "other"
    }
}

fn body_has_timeout(body: &str) -> bool {
    // Most requests need no JSON decoding before the cache lookup. Check
    // the root only for possible matches, including escaped key names.
    (body.contains(r#""timeout""#) || body.contains(r"\u"))
        && serde_json::from_str::<Value>(body).is_ok_and(|root| root.get("timeout").is_some())
}

pub(crate) fn hash_search_body(body: &str) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    hasher.finish()
}

/// Le cache de réponses Surch est indexé sur le corps seul. Une variation de
/// query string ne pourrait donc pas forcer un miss; `request_cache=false`
/// doit désactiver explicitement ce cache, comme pour les sondes L2.
fn search_response_cache_eligible(
    indices_len: usize,
    scroll_keepalive: Option<&str>,
    request_cache: Option<&str>,
) -> bool {
    indices_len == 1 && scroll_keepalive.is_none() && request_cache != Some("false")
}

/// `size:0` calcule toujours le total, mais ne demande aucune fenêtre de
/// résultats. Le garde est placé avant tout TopN afin que `from>0,size:0`
/// ne transforme pas le décalage en hydratation inutile.
fn requested_hit_window_limit(from: usize, size: usize) -> usize {
    if size != 0 {
        from.saturating_add(size)
    } else {
        0
    }
}

#[cfg(test)]
mod l2_search_guards_tests {
    use super::{requested_hit_window_limit, search_response_cache_eligible};

    #[test]
    fn request_cache_false_bypasses_the_response_cache_without_a_body_nonce() {
        assert!(!search_response_cache_eligible(1, None, Some("false")));
        assert!(search_response_cache_eligible(1, None, None));
        assert!(!search_response_cache_eligible(1, Some("1m"), None));
    }

    #[test]
    fn size_zero_never_builds_a_topk_window_even_with_a_from_offset() {
        assert_eq!(requested_hit_window_limit(0, 0), 0);
        assert_eq!(requested_hit_window_limit(37, 0), 0);
        assert_eq!(requested_hit_window_limit(37, 10), 47);
    }
}

#[cfg(test)]
mod p1a_direct_must_tests {
    use super::{reduce_direct_must_conjunction, MatchOperator, SearchQuery};

    fn leaf(field: &str, value: &str) -> SearchQuery {
        SearchQuery::Match {
            field: field.to_owned(),
            value: value.to_owned(),
            operator: MatchOperator::Or,
        }
    }

    fn direct_must(must: Vec<SearchQuery>) -> SearchQuery {
        SearchQuery::Bool {
            must,
            filter: Vec::new(),
            must_not: Vec::new(),
            should: Vec::new(),
            minimum_should_match: 0,
            minimum_should_match_declared: false,
            boost: 1.0,
        }
    }

    #[test]
    fn accepte_exactement_deux_match_must() {
        assert_eq!(
            reduce_direct_must_conjunction(&direct_must(vec![
                leaf("NOM", "DUPONT"),
                leaf("PRENOMS", "JEAN"),
            ])),
            Some([("NOM", "DUPONT"), ("PRENOMS", "JEAN")])
        );
    }

    #[test]
    fn decliner_les_formes_hors_contrat() {
        assert!(reduce_direct_must_conjunction(&direct_must(vec![
            leaf("NOM", "DUPONT"),
            leaf("PRENOMS", "JEAN"),
            leaf("COMMUNE", "PARIS"),
        ]))
        .is_none());

        let mut with_filter = direct_must(vec![leaf("NOM", "DUPONT"), leaf("PRENOMS", "JEAN")]);
        if let SearchQuery::Bool { filter, .. } = &mut with_filter {
            filter.push(leaf("COMMUNE", "PARIS"));
        }
        assert!(reduce_direct_must_conjunction(&with_filter).is_none());
    }
}

#[cfg(test)]
#[path = "search_l1b_guard_tests.rs"]
mod l1b_build_request_guard_tests;

#[cfg(test)]
#[path = "search_l7_score_tests.rs"]
mod l7_score_tests;

#[cfg(test)]
#[path = "search_span_first_tests.rs"]
mod span_first_tests;

#[cfg(test)]
#[path = "search_timeout_tests.rs"]
mod timeout_tests;

#[cfg(test)]
#[path = "search_l2b_tests.rs"]
mod l2b_sorted_top_tests;

#[path = "search_doc_values_aggs.rs"]
mod doc_values_aggs;

#[cfg(test)]
#[path = "search_l1c_tests.rs"]
mod l1c_tests;

#[cfg(all(test, unix))]
#[path = "search_unreadable_column_tests.rs"]
mod unreadable_column_tests;

#[cfg(test)]
#[path = "search_terms429_ref_tests.rs"]
mod terms429_ref_tests;

#[cfg(test)]
#[path = "search_projection_race_tests.rs"]
mod projection_race_tests;

#[cfg(test)]
#[path = "search_range_ordinal_tests.rs"]
mod range_ordinal_tests;

#[cfg(test)]
#[path = "search_date_range_tests.rs"]
mod date_range_tests;

#[cfg(test)]
#[path = "search_cost_led_tests.rs"]
mod cost_led_tests;

#[cfg(test)]
#[path = "search_score_demand_tests.rs"]
mod score_demand_tests;

#[cfg(test)]
#[path = "search_fuzzy_union_tests.rs"]
mod fuzzy_union_tests;

#[cfg(test)]
#[path = "search_msm_conjunction_tests.rs"]
mod msm_conjunction_tests;

#[cfg(test)]
#[path = "search_should_threshold_tests.rs"]
mod should_threshold_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "search_fuzzy_disk_profile.rs"]
mod fuzzy_disk_profile;

#[cfg(test)]
mod l1_fuzzy_full_scan_guard_tests {
    //! MVP L1 guard: no fuzzy / bool-of-fuzzy shape reaches the `_source`
    //! full scan (`full_scan_documents`, counted per thread).
    use serde_json::json;

    use super::{parse_search_request, run_search, take_full_scan_fallbacks_for_test};
    use crate::state::AppState;

    fn fixture(disk: bool) -> (AppState, String) {
        let index = format!("l1-guard-{disk}");
        let state = AppState::default();
        state.create_index(&index, None, json!({}), Default::default());
        state.set_postings_disk_enabled(&index, disk);
        let names = [
            ("dupont", "jean pierre", "M"),
            ("dupond", "jean", "F"),
            ("martin", "marie", "F"),
            ("matrin", "pierre", "M"),
            ("durand", "louis", "M"),
        ];
        for (doc, (nom, prenoms, sexe)) in names.iter().enumerate() {
            state.index_document(
                &index,
                &doc.to_string(),
                json!({"nom": nom, "prenoms": prenoms, "sexe": sexe}),
            );
        }
        state.refresh_index(&index).unwrap();
        (state, index)
    }

    fn run(state: &AppState, index: &str, body: serde_json::Value) -> (u64, u64) {
        let request = parse_search_request(&body.to_string()).expect("valid request");
        take_full_scan_fallbacks_for_test();
        let response = run_search(state, &[index.to_owned()], &request);
        let total = response.hits.total.map_or(0, |total| total.value);
        (take_full_scan_fallbacks_for_test(), total)
    }

    #[test]
    fn fuzzy_shapes_never_take_the_full_scan() {
        let fuzzy_nom = json!({"match": {"nom": {"query": "dupont", "fuzziness": "auto"}}});
        let fuzzy_prenoms = json!({"match": {"prenoms": {"query": "jean", "fuzziness": "auto"}}});
        let shapes = vec![
            ("root match+fuzziness", fuzzy_nom.clone(), 2),
            (
                "root fuzzy query",
                json!({"fuzzy": {"nom": {"value": "martin", "fuzziness": 1}}}),
                2,
            ),
            (
                "bool must fuzzy + filter term",
                json!({"bool": {"must": [fuzzy_nom.clone()], "filter": [{"term": {"sexe": "M"}}]}}),
                1,
            ),
            (
                "bool should fuzzy msm 1",
                json!({"bool": {"should": [fuzzy_nom.clone(), fuzzy_prenoms.clone()],
                                 "minimum_should_match": 1}}),
                2,
            ),
            (
                "bool should fuzzy msm 2",
                json!({"bool": {"should": [fuzzy_nom.clone(), fuzzy_prenoms.clone()],
                                 "minimum_should_match": 2}}),
                2,
            ),
            (
                "bool must fuzzy must_not fuzzy",
                json!({"bool": {"must": [fuzzy_nom.clone()],
                                 "must_not": [{"match": {"prenoms": {"query": "pierre", "fuzziness": "auto"}}}]}}),
                1,
            ),
            (
                "function_score over bool of fuzzy",
                json!({"function_score": {"query": {"bool": {"should": [fuzzy_nom.clone()],
                                                              "minimum_should_match": 1}}}}),
                2,
            ),
        ];
        for disk in [false, true] {
            let (state, index) = fixture(disk);
            for (label, query, expected_total) in &shapes {
                for with_aggs in [false, true] {
                    // MVP L1b: root `function_score` + aggregations is now
                    // pushed down to its inner query too.
                    let mut body = json!({"query": query, "track_total_hits": true});
                    if with_aggs {
                        // Aggregations force the general path
                        // (`match_documents_for_index`).
                        body["aggs"] = json!({"by_sex": {"terms": {"field": "sexe"}}});
                    }
                    let (full_scans, total) = run(&state, &index, body);
                    assert_eq!(
                        full_scans, 0,
                        "{label} (disk={disk}, aggs={with_aggs}) hit the full scan"
                    );
                    assert_eq!(
                        total, *expected_total,
                        "{label} (disk={disk}, aggs={with_aggs})"
                    );
                }
            }
        }
    }

    #[test]
    fn span_shapes_never_take_the_full_scan() {
        for disk in [false, true] {
            let (state, index) = fixture(disk);
            let term = json!({"span_term": {"nom": "martin"}});
            for clause in [
                term.clone(),
                json!({"span_first": {"match": term, "end": 1}}),
            ] {
                for query in [
                    clause.clone(),
                    json!({"bool": {"must": clause.clone()}}),
                    json!({"bool": {"filter": clause.clone()}}),
                    json!({"bool": {"should": clause, "minimum_should_match": 1}}),
                ] {
                    assert_eq!(run(&state, &index, json!({"query": query})), (0, 1));
                }
            }
        }
    }

    #[test]
    fn the_counter_sees_a_shape_that_still_full_scans() {
        let (state, index) = fixture(false);
        let body = json!({"query": {"wildcard": {"nom": "dup*"}}, "track_total_hits": true});
        let (full_scans, total) = run(&state, &index, body);
        assert_eq!(full_scans, 1);
        assert_eq!(total, 2);
    }
}

#[cfg(test)]
mod p2_erreur_tardive_tests {
    use serde_json::json;

    use super::{parse_search_request, run_topk_exact_bool};
    use crate::state::{injecter_erreur_p2_tardive_pour_test, AppState};

    #[test]
    fn erreur_p2_tardive_decline_avant_compteur_et_finalisation_directe() {
        let index = "p2-erreur-tardive";
        let state = AppState::default();
        state.create_index(index, None, json!({}), Default::default());
        state.set_postings_disk_enabled(index, true);
        for doc_id in 0..4 {
            state.index_document(
                index,
                &doc_id.to_string(),
                json!({"title":"anchor", "category":"shared"}),
            );
        }
        state.refresh_index(index).unwrap();
        let request = parse_search_request(
            r#"{"query":{"bool":{"must":[{"match":{"title":"anchor"}},{"match":{"category":"shared"}}]}}}"#,
        )
        .expect("la requête P1a doit être valide");

        injecter_erreur_p2_tardive_pour_test();
        let response = run_topk_exact_bool(
            &state,
            &[index.to_owned()],
            &request,
            true,
            std::time::Instant::now(),
            &[],
            None,
        )
        .expect("aucune erreur de lecture")
        .expect("le chemin générique doit reprendre la requête");

        assert!(
            !response.direct_must_fused,
            "une erreur tardive ne doit ni finaliser ni marquer la réponse directe"
        );
        assert_eq!(
            response.hits.hits.len(),
            4,
            "le chemin générique doit remplacer, jamais publier, le préfixe P2"
        );
    }
}

/// A matched document paired with its `_score`.
#[derive(Clone, Debug)]
struct ScoredDocument {
    doc: StoredDocument,
    score: f64,
}

/// ES 8.6.1 refuses to sort or aggregate on a `text` field: fielddata is
/// disabled by default and Surch does not support enabling it
/// (`fielddata: true` is rejected at mapping time). The answer is ES's
/// query-phase shard failure, HTTP 400, naming the first concrete index
/// whose mapping declares the path as `text`
/// (`TextFieldMapper.fielddataBuilder`). Sort fields are checked first.
pub fn validate_sort_fields(
    state: &AppState,
    indices: &[String],
    request: &SearchRequest,
) -> Result<(), OpenSearchError> {
    // Aggregations resolve their values source through the same
    // `fielddataBuilder`, so a `terms` / `date_histogram` / `cardinality` /
    // `composite` source on a `text` field fails the same way (matchID API
    // replay, divergence C: `terms` on `NOM`).
    let agg_fields = request.aggs.iter().flat_map(|(_, spec)| match spec {
        AggSpec::Terms { field, .. }
        | AggSpec::DateHistogram { field, .. }
        | AggSpec::Cardinality { field } => vec![field.as_str()],
        AggSpec::Composite { sources, .. } => sources
            .iter()
            .map(|source| match &source.kind {
                CompositeSourceKind::Terms { field }
                | CompositeSourceKind::DateHistogram { field, .. } => field.as_str(),
            })
            .collect(),
    });
    let sort_fields = request
        .sort
        .iter()
        .filter(|clause| !matches!(clause.field.as_str(), "_score" | "_doc"))
        .map(|clause| (clause.field.as_str(), Some(clause)));
    for (field, clause) in sort_fields.chain(agg_fields.map(|field| (field, None))) {
        for index in indices {
            let mapped = state
                .index_mapping(index)
                .and_then(|mapping| mapping.resolve_field(field).map(|f| f.field_type));
            let mut ty = mapped;
            if ty.is_none() {
                if let Some(name) = clause.and_then(|c| c.unmapped_type.as_deref()) {
                    ty = Some(
                        unmapped_sort_type(name).ok_or_else(|| unmapped_sort_error(index, name))?,
                    );
                }
            }
            // FieldSortBuilder.build obtains fielddata before resolving
            // numeric_type or constructing the sort value formatter.
            if ty == Some(FieldType::Text) {
                // ES 7 builds the unmapped fallback under this synthetic name.
                let (prefix, name) = if mapped.is_some() {
                    (
                        format!("Fielddata is disabled on [{field}] in [{index}]. "),
                        field,
                    )
                } else {
                    (String::new(), "__anonymous_")
                };
                return Err(OpenSearchError::query_shard_failure(
                    StatusCode::BAD_REQUEST,
                    index,
                    "illegal_argument_exception",
                    &format!(
                        "{prefix}Text fields are not \
                         optimised for operations that require per-document field data like \
                         aggregations and sorting, so these operations are disabled by default. \
                         Please use a keyword field instead. Alternatively, set fielddata=true on \
                         [{name}] in order to load field data by uninverting the inverted index. \
                         Note that this can use significant memory."
                    ),
                ));
            }
            if let Some(clause) = clause {
                validate_sort_conversion(clause, ty, mapped.is_none())?;
            }
        }
    }
    // One index only: across several, ES fails the shards whose mapping
    // refuses the bound and may still answer from the others (partial
    // results), which Surch does not represent.
    if let (Some(query), [index]) = (&request.query, indices) {
        if query_has_range(query) {
            if let Some(mapping) = state.index_mapping(index) {
                let has_values = |field: &str| state.index_field_has_values(index, field);
                validate_range_dates(&mapping, index, query, &has_values)?;
            }
        }
    }
    Ok(())
}

/// Whether `query` holds a `range` clause [`validate_range_dates`] reads
/// (no mapping lookup for the requests without one).
fn query_has_range(query: &SearchQuery) -> bool {
    match query {
        SearchQuery::Range { .. } => true,
        SearchQuery::Bool {
            must,
            filter,
            must_not,
            should,
            ..
        } => must
            .iter()
            .chain(filter)
            .chain(must_not)
            .chain(should)
            .any(query_has_range),
        SearchQuery::FunctionScore {
            inner, functions, ..
        } => {
            query_has_range(inner)
                || functions
                    .iter()
                    .filter_map(|function| function.filter.as_deref())
                    .any(query_has_range)
        }
        _ => false,
    }
}

/// ES 8.6.1 refuses a `range` bound on a `date` field that the field's
/// format cannot parse (es-oracle pass 6, `range_unparsable_date`):
/// 400 instead of an empty result. Only the bounds Surch surely knows ES
/// rejects ([`crate::es_json::date_bound_rejection`]) are refused; ES
/// parses the lower bound first.
///
/// ES rewrites the range first (`DateFieldType.isFieldWithinQuery`): a
/// field without indexed values, or a `gt` lower bound at
/// `Long.MAX_VALUE`, is `DISJOINT` (no document) before any later bound
/// is parsed, so neither is refused.
fn validate_range_dates(
    mapping: &IndexMapping,
    index: &str,
    query: &SearchQuery,
    has_values: &dyn Fn(&str) -> bool,
) -> Result<(), OpenSearchError> {
    match query {
        SearchQuery::Range { field, .. }
            if mapping
                .resolve_field(field)
                .is_some_and(|fm| fm.field_type == FieldType::Date)
                && !has_values(field) =>
        {
            Ok(())
        }
        SearchQuery::Range { field, bounds }
            if bounds.format.is_none() && range_bounds_are_epoch_millis(bounds) =>
        {
            // ES forces `epoch_millis` on both bounds of a `date` field
            // whatever its format: a text it cannot parse is a certain
            // refusal (`JavaDateFormatter` with two parsers), lower first.
            let is_date = mapping
                .resolve_field(field)
                .is_some_and(|fm| fm.field_type == FieldType::Date);
            if !is_date {
                return Ok(());
            }
            for (slot, bound) in [&bounds.gt, &bounds.gte, &bounds.lt, &bounds.lte]
                .into_iter()
                .enumerate()
            {
                let Some(value) = bound else { continue };
                let text = range_bound_text(bounds, slot, value);
                if text.is_empty() {
                    return Err(OpenSearchError::empty_date_failure(index));
                }
                if text.trim_start().starts_with("now") || text.contains("||") {
                    if slot == 0 {
                        // Date math may reach `Long.MAX_VALUE` (review 5):
                        // the upper bound may never be parsed.
                        return Ok(());
                    }
                    continue;
                }
                let Some(millis) = crate::es_json::parse_epoch_millis(&text, slot == 0) else {
                    return Err(OpenSearchError::date_bound_failure(
                        index,
                        &text,
                        "epoch_millis",
                        Some("Failed to parse with all enclosed parsers".to_owned()),
                    ));
                };
                if slot == 0 && millis == i64::MAX {
                    // `DISJOINT` before the upper bound is parsed.
                    return Ok(());
                }
            }
            Ok(())
        }
        SearchQuery::Range { field, bounds }
            if bounds.format.is_some()
                || mapping.resolve_field(field).is_some_and(|fm| {
                    fm.field_type == FieldType::Date && fm.date_format.is_none()
                }) =>
        {
            // A query `format` or no declared format: only the empty bound
            // is a certain refusal (`JavaDateMathParser.parseDateTime`).
            let is_date = mapping
                .resolve_field(field)
                .is_some_and(|fm| fm.field_type == FieldType::Date);
            let is_empty = |bound: &Option<RangeValue>| matches!(bound, Some(RangeValue::Text(text)) if text.is_empty());
            // The lower bound is parsed first. An empty upper bound is only
            // a certain refusal without a `gt` lower bound: under any format
            // (date math included, review 5) one may be `Long.MAX_VALUE`,
            // `DISJOINT` before the upper bound is parsed.
            let lower_empty = is_empty(&bounds.gt) || is_empty(&bounds.gte);
            let gt_may_be_disjoint = bounds.gt.is_some();
            let upper_empty = is_empty(&bounds.lt) || is_empty(&bounds.lte);
            if is_date && (lower_empty || (upper_empty && !gt_may_be_disjoint)) {
                return Err(OpenSearchError::empty_date_failure(index));
            }
            Ok(())
        }
        SearchQuery::Range { field, bounds } => {
            let Some(format) = mapping
                .resolve_field(field)
                .filter(|fm| fm.field_type == FieldType::Date)
                // Only a declared format: without one ES reads
                // `strict_date_optional_time||epoch_millis`, not Surch's default.
                .and_then(|fm| fm.date_format.as_deref())
            else {
                return Ok(());
            };
            for bound in [&bounds.gt, &bounds.gte, &bounds.lt, &bounds.lte]
                .into_iter()
                .flatten()
            {
                // A number is epoch milliseconds for ES: never refused.
                let RangeValue::Text(text) = bound else {
                    continue;
                };
                if text.is_empty() {
                    return Err(OpenSearchError::empty_date_failure(index));
                }
                if let Some(cause) = crate::es_json::date_bound_rejection(text, format) {
                    return Err(OpenSearchError::date_bound_failure(
                        index, text, format, cause,
                    ));
                }
                // A date-only declared format never reaches
                // `Long.MAX_VALUE` (`...T07:12:55.807Z`), date math may
                // (review 5): then the upper bound may never be parsed.
                let is_gt = bounds.gt.as_ref().is_some_and(|gt| std::ptr::eq(gt, bound));
                if is_gt && (text.trim_start().starts_with("now") || text.contains("||")) {
                    return Ok(());
                }
            }
            Ok(())
        }
        SearchQuery::Bool {
            must,
            filter,
            must_not,
            should,
            ..
        } => must
            .iter()
            .chain(filter)
            .chain(must_not)
            .chain(should)
            .try_for_each(|clause| validate_range_dates(mapping, index, clause, has_values)),
        SearchQuery::FunctionScore {
            inner, functions, ..
        } => {
            validate_range_dates(mapping, index, inner, has_values)?;
            functions
                .iter()
                .filter_map(|function| function.filter.as_deref())
                .try_for_each(|clause| validate_range_dates(mapping, index, clause, has_values))
        }
        _ => Ok(()),
    }
}

/// Execute a parsed search request against a set of physical indices and build the response.
pub fn run_search(state: &AppState, indices: &[String], request: &SearchRequest) -> SearchResponse {
    run_search_checked(state, indices, request)
        .expect("search execution fails only on a storage read fault")
}

/// Checked form of [`run_search`]: a failed exact-prefix postings read
/// (P1-4) or a stored keyword column that cannot be read back is an
/// `Err` the HTTP layer answers as an explicit ES-shaped 500, instead
/// of declining into an unbounded `_source` scan or a partial 200.
/// [`run_search`] keeps the historical infallible signature for
/// in-process callers (tests, benches), which panic on that fault as
/// any other storage fault does.
pub fn run_search_checked(
    state: &AppState,
    indices: &[String],
    request: &SearchRequest,
) -> Result<SearchResponse, OpenSearchError> {
    run_search_with_context(state, indices, request, None)
}

/// Run one search with the worker's cancellation token. Give each request
/// its own token, including when benchmarking in-process.
pub fn run_search_with_context(
    state: &AppState,
    indices: &[String],
    request: &SearchRequest,
    execution: Option<&ExecutionContext>,
) -> Result<SearchResponse, OpenSearchError> {
    if execution.is_none() && request.timeout.is_none() {
        return measure_search(state, indices, request);
    }
    let started = Instant::now();
    let deadline = request
        .timeout
        .and_then(|timeout| started.checked_add(timeout));
    let query = deadline.map(|deadline| match execution {
        Some(parent) => parent.with_query_deadline(deadline),
        // In-process searches have no executor ceiling.
        None => ExecutionContext::query_only(deadline),
    });
    let Some(context) = query.as_ref().or(execution) else {
        return measure_search(state, indices, request);
    };

    // Every shortcut, fallback and infallible collector passes this gate.
    // An interrupted reader may have produced no usable shard result.
    let result = context
        .checkpoint()
        .map_err(OpenSearchError::from)
        .and_then(|()| context.enter(|| measure_search(state, indices, request)));
    // Terms429 lot 3 re-review2 P1-2: a streaming collector marks its
    // served counter pending instead of completing the context. Flush
    // it here (terminal arbitration, then increment) only when no
    // handler holds it (`StreamingServedHold`): handlers with scroll /
    // cache arbitrations of their own flush after those, so a
    // disconnect landing anywhere before them is never counted served.
    let flushed = if streaming_served_flush_held() {
        Ok(())
    } else {
        flush_streaming_terms_served(context)
    };
    match (context.checkpoint(), flushed) {
        (Ok(()), Ok(())) => result,
        (Ok(()), Err(CancelCause::QueryTimeout)) | (Err(CancelCause::QueryTimeout), _) => {
            let mut response = result.unwrap_or_else(|_| {
                build_search_response_with_total(
                    Vec::new(),
                    resolve_total_hits(0, request.track_total_hits.as_ref()),
                    started.elapsed().as_millis() as u64,
                )
            });
            response.timed_out = true;
            // Neither a truncated collector nor an empty fallback can
            // establish an exact total. Respect track_total_hits: false.
            if let Some(total) = &mut response.hits.total {
                total.relation = "gte";
            }
            // Preserve partial buckets. If scoring stopped before collection,
            // finalize the requested aggregations over zero documents.
            // Design revision D4: that finalization may itself refuse on
            // the cancelled checkpoint; the empty payloads are then built
            // directly, without re-entering it.
            if response.aggregations.is_none() && !request.aggs.is_empty() {
                response.aggregations = empty_aggregation_results(&request.aggs);
            }
            Ok(response)
        }
        (Ok(()), Err(cause)) => Err(cause.into()),
        (Err(cause), _) => Err(cause.into()),
    }
}

/// Terms429 lot 3 re-review2 P1-2: flush a streaming collector's
/// deferred served mark — terminal `finish` arbitration first, the
/// service increment only when it wins. No mark (non-streaming or
/// timed-out partial answers) is a no-op.
fn flush_streaming_terms_served(context: &ExecutionContext) -> Result<(), CancelCause> {
    if !context.take_pending_served() {
        return Ok(());
    }
    match context.finish() {
        Ok(()) => {
            // Executor path: winning `finish()` is not delivery — the
            // handler future may still be dropped before any poll
            // reads the response. Defer the record to the deferred
            // settlement (run at poll, discarded on abandonment) so a
            // lost response counts nothing served. In-process calls
            // settle here as before.
            if context.deferred_delivery_armed() {
                context.defer_on_delivered(record_streaming_terms_served);
            } else {
                record_streaming_terms_served();
            }
            Ok(())
        }
        Err(cause) => Err(cause),
    }
}

thread_local! {
    /// Handler hold on the deferred served flush: while held, the
    /// flush inside `run_search_with_context` stands down and the
    /// handler flushes after its own scroll/cache arbitrations. The
    /// search thread is synchronous, so a plain counter is exact.
    static STREAMING_SERVED_FLUSH_HOLD: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn streaming_served_flush_held() -> bool {
    STREAMING_SERVED_FLUSH_HOLD.with(std::cell::Cell::get) > 0
}

/// Holds the deferred served flush for one handler-shaped search and
/// discards the mark on drop when the handler never flushed it (every
/// early return after the search: error, cleared scroll, timed-out
/// serialization fallback). A flushed mark is already taken, so the
/// drop discard is then a no-op.
struct StreamingServedHold<'a> {
    context: &'a ExecutionContext,
}

impl<'a> StreamingServedHold<'a> {
    fn new(context: &'a ExecutionContext) -> Self {
        STREAMING_SERVED_FLUSH_HOLD.with(|hold| hold.set(hold.get().saturating_add(1)));
        Self { context }
    }
}

impl Drop for StreamingServedHold<'_> {
    fn drop(&mut self) {
        STREAMING_SERVED_FLUSH_HOLD.with(|hold| hold.set(hold.get().saturating_sub(1)));
        let _ = self.context.take_pending_served();
    }
}

fn measure_search(
    state: &AppState,
    indices: &[String],
    request: &SearchRequest,
) -> Result<SearchResponse, OpenSearchError> {
    struct RestorePhases(Option<SearchWork>);
    impl Drop for RestorePhases {
        fn drop(&mut self) {
            SEARCH_PHASES.set(self.0);
        }
    }
    // The legacy accumulator of `surch_score_ctx_load_us` and
    // `surch_fuzzy_expand_us`: unchanged from main, armed and recorded on
    // every request whatever `SURCH_PHASE_METRICS` says.
    let restore = RestorePhases(SEARCH_PHASES.replace(Some(SearchWork::default())));
    // Lot 0b attribution: armed ONLY when the request asked for it, so the
    // production path reads no clock and accumulates nothing.
    let attribution = state.phase_metrics();
    let scope = search_phases::begin(attribution);
    let (response, decoded, timing) =
        surch_index::postings::PostingsDecodeWork::measure_profiled(attribution, || {
            run_search_paths(state, indices, request)
        });
    let legacy = SEARCH_PHASES.get().unwrap_or_default();
    drop(restore);
    metrics::histogram!("surch_score_ctx_load_us").record(legacy.score_ctx_load_us);
    metrics::histogram!("surch_fuzzy_expand_us").record(legacy.fuzzy_expand_us);
    metrics::histogram!("surch_postings_decoded").record(decoded.postings as f64);
    metrics::histogram!("surch_blocks_decoded").record(decoded.blocks as f64);
    // `surch_search_path_total` is counted here, before `response?`, so a
    // request that failed still names the path that did not answer.
    search_phases::finish(timing);
    drop(scope);
    let mut response = response?;
    // L2b: `size: 0` runs ES's `EmptyTopDocsCollectorContext`, whose max
    // score is `NaN` -> `"max_score":null` whatever matched
    // (TopDocsCollectorContext.java:447-455, 154).
    if request.size == Some(0) {
        response.hits.max_score = None;
    }
    Ok(response)
}

/// The two legacy phase timings of the campaign, `f64` microseconds, exactly
/// as on main: `SearchPhaseTimer` is armed whenever a search runs, so these
/// keep their unconditional recording and their cost.
#[derive(Clone, Copy, Default)]
struct SearchWork {
    score_ctx_load_us: f64,
    fuzzy_expand_us: f64,
}

thread_local! {
    static SEARCH_PHASES: std::cell::Cell<Option<SearchWork>> = const {
        std::cell::Cell::new(None)
    };
}

pub(crate) struct SearchPhaseTimer {
    start: Option<Instant>,
    field: fn(&mut SearchWork) -> &mut f64,
}

impl SearchPhaseTimer {
    fn start(field: fn(&mut SearchWork) -> &mut f64) -> Self {
        Self {
            start: SEARCH_PHASES.get().map(|_| Instant::now()),
            field,
        }
    }

    pub(crate) fn fuzzy_expand() -> Self {
        Self::start(|work| &mut work.fuzzy_expand_us)
    }
}

impl Drop for SearchPhaseTimer {
    fn drop(&mut self) {
        if let (Some(start), Some(mut work)) = (self.start, SEARCH_PHASES.get()) {
            *(self.field)(&mut work) += start.elapsed().as_secs_f64() * 1e6;
            SEARCH_PHASES.set(Some(work));
        }
    }
}

// Lot 0b: the phase accumulators and their timers live in
// [`crate::search_phases`]; the frozen scorer (`search_score_main`) and the
// fuzzy resolver (`state`) name their counters through `super::*` /
// `crate::search`.
pub(crate) use crate::search_phases::{FallbackReason, SearchPath};

use crate::search_phases::{
    refuse, Phase, PhaseTimer, SpanFirstMetrics, SpanFirstReads, SpanFirstRegime,
};

use crate::search_phases;

fn collect_spans<'a>(
    query: &'a SearchQuery,
    allowed: bool,
    spans: &mut Vec<(&'a SearchQuery, bool)>,
) {
    match query {
        SearchQuery::SpanTerm { .. } | SearchQuery::SpanFirst { .. } => {
            spans.push((query, allowed))
        }
        SearchQuery::Bool {
            must,
            filter,
            should,
            must_not,
            ..
        } => {
            for clause in must.iter().chain(filter).chain(should) {
                collect_spans(clause, allowed, spans);
            }
            for clause in must_not {
                collect_spans(clause, false, spans);
            }
        }
        SearchQuery::FunctionScore {
            inner, functions, ..
        } => {
            collect_spans(inner, allowed && functions.is_empty(), spans);
            for filter in functions.iter().filter_map(|clause| clause.filter.as_ref()) {
                collect_spans(filter, false, spans);
            }
        }
        _ => {}
    }
}

fn validate_span_fields(
    state: &AppState,
    indices: &[String],
    query: &SearchQuery,
    clauses: &[(&SearchQuery, bool)],
) -> Result<(), OpenSearchError> {
    if clauses.is_empty() {
        return Ok(());
    }
    let spans = || {
        clauses.iter().map(|(query, _)| match query {
            SearchQuery::SpanTerm { field, value, .. }
            | SearchQuery::SpanFirst { field, value, .. } => (field.as_str(), value.as_str()),
            _ => unreachable!("collected span clauses"),
        })
    };
    for index in indices {
        state.with_search_reader(index, |reader| {
            let Some(reader) = reader else { return Ok(()) };
            let mapping = reader.mapping();
            for (field, _) in spans() {
                if let Some(mapped) = mapping.resolve_field(field) {
                    if matches!(
                        mapped.field_type,
                        FieldType::Byte | FieldType::Short | FieldType::Integer | FieldType::Long
                            | FieldType::Float | FieldType::Double | FieldType::Date | FieldType::GeoPoint
                    ) {
                        return Err(OpenSearchError::query_shard_failure(
                            StatusCode::BAD_REQUEST, index, "query_shard_exception",
                            &format!("Can only use span_term queries on text and keyword fields - not on [{field}] which is of type [{}]", mapped.field_type.as_str()),
                        ));
                    }
                }
            }
            Ok(())
        })?;
    }
    for index in indices {
        state.with_search_reader(index, |reader| -> Result<(), OpenSearchError> {
            let Some(reader) = reader else { return Ok(()) };
            let mapping = reader.mapping();
            for (field, raw) in spans() {
                if !crate::state::term_field_is_object(mapping, field)
                    && mapping
                        .resolve_field(field)
                        .is_some_and(|mapped| !mapped.has_positions())
                {
                    let term = mapping.span_term_lookup_value(field, raw);
                    let df = reader
                        .candidate_term_cost(field, &term)
                        .map_err(|error| term_read_error(index, field, &term, error))?;
                    validate_span_positions(&reader, query, field, &term, df)?;
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn validate_span_positions(
    reader: &IndexReader<'_>,
    query: &SearchQuery,
    field: &str,
    term: &str,
    df: u64,
) -> Result<(), OpenSearchError> {
    let mapping = reader.mapping();
    if df != 0
        && !crate::state::term_field_is_object(mapping, field)
        && mapping
            .resolve_field(field)
            .is_some_and(|mapped| !mapped.has_positions())
    {
        // Lucene stops building the Boolean scorer when a required term has
        // no postings. In that case it never opens the optional span's positions.
        if let SearchQuery::Bool { must, .. } = query {
            for clause in must {
                if let SearchQuery::Term { field, value } = clause {
                    if let Some(term) = crate::state::accepted_term_token(field, value, mapping) {
                        let df = reader.candidate_term_cost(field, &term).map_err(|error| {
                            term_read_error(reader.index_name(), field, &term, error)
                        })?;
                        if df == 0 {
                            return Ok(());
                        }
                    }
                }
            }
        }
        return Err(OpenSearchError::query_shard_failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            reader.index_name(),
            "illegal_state_exception",
            &format!("field \"{field}\" was indexed without position data; cannot run SpanTermQuery (term={term})"),
        ));
    }
    Ok(())
}

fn run_search_paths(
    state: &AppState,
    indices: &[String],
    request: &SearchRequest,
) -> Result<SearchResponse, OpenSearchError> {
    let request_with_missing = request
        .sort
        .iter()
        .any(|clause| matches!(clause.missing, SortMissing::Value(_)))
        .then(|| {
            let mut request = request.clone();
            for clause in &mut request.sort {
                let SortMissing::Value(value) = &mut clause.missing else {
                    continue;
                };
                // An alias shares one missing value per clause. Use the first
                // index in search order that maps this field to an integer type.
                if let Some(kind) = indices.iter().find_map(|index| {
                    let mapping = state.index_mapping(index)?;
                    mapped_integer_type(Some(&mapping), &clause.field)
                }) {
                    let Some(converted) = integer_read_value(value, kind, false) else {
                        clause.missing = SortMissing::Last;
                        continue;
                    };
                    *value = converted;
                }
            }
            request
        });
    let request = request_with_missing.as_ref().unwrap_or(request);
    let mut spans = Vec::new();
    if let Some(query) = &request.query {
        collect_spans(query, true, &mut spans);
    }
    let mut span_metrics = spans
        .iter()
        .any(|(span, _)| matches!(span, SearchQuery::SpanFirst { .. }))
        .then(|| SpanFirstMetrics(SpanFirstRegime::GeneralFallback));
    if let Some(query) = &request.query {
        validate_span_fields(state, indices, query, &spans)?;
    }
    let started_at = Instant::now();
    // L2b: ES scores a request without `query` as `match_all` (1.0) and a
    // root `match_all` (or any shape matching every document with one
    // constant score) with its boost, so `_score` / `max_score` are numbers
    // there, not absent (`MatchAllDocsQuery` + `ConstantScoreScorer`).
    let constant_score = match request.query.as_ref() {
        None => Some(1.0),
        Some(query) if !is_scoring_query(query) && matches_every_document(query) => {
            constant_match_all_score(query)
        }
        Some(_) => None,
    };
    let scoring_enabled =
        constant_score.is_some() || request.query.as_ref().is_some_and(is_scoring_query);

    // L2b: `/version` shape (no query, sort on keyword / date fields,
    // size 1) served from the term dictionaries instead of hydrating and
    // sorting the whole index.
    if request.aggs.is_empty() {
        search_phases::enter_path(SearchPath::SortedMatchAllTop);
        if let Some(response) = run_sorted_match_all_top(state, indices, request, started_at)? {
            search_phases::served(SearchPath::SortedMatchAllTop);
            return Ok(response);
        }
    }

    // Terms429 lot 3 re-review P1-1: identity of the published
    // generation BEFORE any candidate resolution below (the doc-values
    // path's reuse included), so the streaming collector can validate
    // its selection against the generation it pins. Captured only on
    // the streaming gate's prescreen perimeter (single index, hitsless,
    // default sort, no highlight, aggregations present); the outer
    // `None` means "not applicable", the inner one "index absent".
    let selection_fingerprint: Option<Option<IndexGenerationFingerprint>> = (indices.len() == 1
        && request.size == Some(0)
        && is_default_score_sort(&request.sort)
        && request.highlight.is_none()
        && !request.aggs.is_empty())
    .then(|| state.index_generation_fingerprint(&indices[0]));

    // MVP L1c: `size: 0` aggregations (deces-backend `/agg`) counted from
    // the index (sub-field columns, term dictionary x postings) over the
    // matched ids, without hydrating a single `_source`. A candidate set it
    // resolved before declining is reused below (single index only).
    let mut resolved_candidates: Option<ResolvedCandidates> = None;
    if !request.aggs.is_empty() {
        search_phases::enter_path(SearchPath::DocValuesAggs);
        if let Some(response) = doc_values_aggs::run_doc_values_aggregations(
            state,
            indices,
            request,
            constant_score,
            scoring_enabled,
            started_at,
            &mut resolved_candidates,
        )? {
            search_phases::served(SearchPath::DocValuesAggs);
            return Ok(response);
        }
    }

    // Terms429 lot 3 (§6): `size: 0` terms/cardinality shapes the
    // doc-values path declined are counted by the streaming collector
    // over the general path's candidate resolution — same matched set,
    // same keys, same F17 validation, but no `_source` retention. The
    // gate admits only that perimeter; everything else keeps the
    // historical general path below untouched.
    // Re-review P2: the streaming entry already recorded this request's
    // one general-family traversal; a decline falling through to the
    // historical general path below must not record it a second time.
    let mut streaming_recorded_general = false;
    if streaming_terms_gate(state, indices, request) {
        search_phases::enter_path(SearchPath::General);
        search_phases::served(SearchPath::General);
        streaming_recorded_general = true;
        if let Some(response) = run_streaming_terms_aggs(
            state,
            indices,
            request,
            constant_score,
            scoring_enabled,
            started_at,
            resolved_candidates.take(),
            selection_fingerprint,
        )? {
            return Ok(response);
        }
        // Review P1-3: the collector declined mid-stream (NaN score) —
        // fall through to the historical general path below, unchanged.
    }

    // A12.1: when aggregations are requested we must walk every matched
    // document (not just the top-K window) so the bucket counts cover
    // the full match set. Skip the top-K shortcut in that case.
    if request.aggs.is_empty() {
        // PR #29 review (P1): a root exact `prefix` (in- or out-of-window)
        // takes its own top-K path straight off the roaring set — the
        // general path hydrated every matching `_source` before
        // pagination, which OOM-killed a wide root prefix (`19`, size 10)
        // on 28.9 M documents. `size: 0` counts from the set alone.
        #[cfg(test)]
        let exact_prefix_topk = !EXACT_PREFIX_TOPK_DISABLED.with(std::cell::Cell::get);
        #[cfg(not(test))]
        let exact_prefix_topk = true;
        if exact_prefix_topk {
            search_phases::enter_path(SearchPath::TopkExactPrefix);
            if let Some(response) = run_topk_exact_prefix(state, indices, request, started_at)? {
                #[cfg(test)]
                EXACT_PREFIX_TOPK_SERVED.with(|cell| cell.set(cell.get().saturating_add(1)));
                search_phases::served(SearchPath::TopkExactPrefix);
                return Ok(response);
            }
        }
        search_phases::enter_path(SearchPath::TopkSearch);
        if let Some(response) =
            run_topk_search(state, indices, request, scoring_enabled, started_at)?
        {
            search_phases::served(SearchPath::TopkSearch);
            return Ok(response);
        }
        search_phases::enter_path(SearchPath::TopkConstantMatchAll);
        if let Some(response) =
            run_topk_constant_match_all(state, indices, request, scoring_enabled, started_at)
        {
            search_phases::served(SearchPath::TopkConstantMatchAll);
            return Ok(response);
        }
        // Exact bool/function_score top-K (source-independent scoring): the deces
        // shape run_topk_search declines. Avoids hydrating the whole candidate
        // intersection — hydrates only the result window. Falls through to the
        // full path when its gates do not hold.
        #[cfg(test)]
        let exact_bool_topk = !EXACT_BOOL_TOPK_DISABLED.with(std::cell::Cell::get);
        #[cfg(not(test))]
        let exact_bool_topk = true;
        if exact_bool_topk {
            search_phases::enter_path(SearchPath::TopkExactBool);
            if let Some(response) = run_topk_exact_bool(
                state,
                indices,
                request,
                scoring_enabled,
                started_at,
                &spans,
                span_metrics.as_mut(),
            )? {
                #[cfg(test)]
                EXACT_BOOL_TOPK_SERVED.with(|cell| cell.set(cell.get().saturating_add(1)));
                search_phases::served(SearchPath::TopkExactBool);
                return Ok(response);
            }
        }
        // Bounded keyword field sort: the exact candidate set is resolved
        // FIRST (an empty conjunction answers at once, building no sort
        // structure for its broad clauses), then sort keys stream from
        // the write-time keyword columns into a `from + size` collector —
        // never a whole-index projection map, never a full `_source`
        // hydration. A column that cannot be read back is the ES-shaped
        // 500, never a partial 200. Requests without a keyword sort
        // clause (default `_score`, date or numeric sorts) decline
        // inside and keep main's paths exactly.
        search_phases::enter_path(SearchPath::TopkKeywordSort);
        if let Some(response) =
            run_topk_keyword_sort(state, indices, request, constant_score, started_at)?
        {
            search_phases::served(SearchPath::TopkKeywordSort);
            return Ok(response);
        }
        // Field-sorted search on an exact candidate set: sort keys read in
        // bounded chunks, only the window hydrated (falls through when its
        // gates do not hold).
        search_phases::enter_path(SearchPath::TopkFieldSort);
        if let Some(response) =
            run_topk_field_sort(state, indices, request, scoring_enabled, started_at)?
        {
            search_phases::served(SearchPath::TopkFieldSort);
            return Ok(response);
        }
        search_phases::enter_path(SearchPath::TopkRootRange);
        if let Some(response) = run_topk_root_range(state, indices, request, started_at)? {
            search_phases::served(SearchPath::TopkRootRange);
            return Ok(response);
        }
    }

    search_phases::enter_path(SearchPath::General);
    search_phases::served(SearchPath::General);

    // #20: the general full-scan fallback (both top-K paths declined). The
    // bool/full tail (~10ms) is suspected to land here — count it, time the
    // match materialisation, and record how many docs it scans, to confirm
    // before fixing (the 5 conjunction levers all missed because the tail
    // never reached them). Re-review P2: a streaming decline already
    // recorded this request's traversal at the collector entry.
    if !streaming_recorded_general {
        record_general_path_traversal();
    }
    run_general_on_view(
        state,
        indices,
        request,
        constant_score,
        scoring_enabled,
        started_at,
        resolved_candidates,
    )
}

/// Terms429 lot 3 design revision D1: the historical general path over
/// one view of the state (the live store, or the pinned private view
/// of the streaming fallback). Candidate resolution
/// ([`match_documents_for_index_reusing`]), scoring, `min_score`,
/// stored projections (F17), sort and aggregations all read this one
/// view, so the answer is one whole generation. The caller owns the
/// traversal accounting (`record_general_path_traversal`, phase
/// entry); this function records none.
#[allow(clippy::too_many_arguments)]
fn run_general_on_view(
    state: &AppState,
    indices: &[String],
    request: &SearchRequest,
    constant_score: Option<f64>,
    scoring_enabled: bool,
    started_at: Instant,
    mut resolved_candidates: Option<ResolvedCandidates>,
) -> Result<SearchResponse, OpenSearchError> {
    let t_general = std::time::Instant::now();
    let mut matched_documents: Vec<ScoredDocument> = Vec::new();
    for index in indices {
        Stage::Scoring.check()?;
        matched_documents.extend(match_documents_for_index_reusing(
            state,
            index,
            request.query.as_ref(),
            resolved_candidates.take(),
        )?);
    }
    if let Some(constant) = constant_score {
        for (slot, document) in matched_documents.iter_mut().enumerate() {
            Stage::Scoring.at(slot)?;
            document.score = constant;
        }
    }
    metrics::histogram!("surch_dbg_general_match_us")
        .record(t_general.elapsed().as_micros() as f64);
    metrics::histogram!("surch_dbg_general_matched").record(matched_documents.len() as f64);
    if scoring_enabled {
        if let Some(min) = request.min_score {
            matched_documents.retain(|doc| !below_min_score(doc.score, min));
        }
    }
    let first_index = indices.first().map(String::as_str);
    let mut mappings = BTreeMap::new();
    let sort_only_mapping = if request.aggs.is_empty() {
        first_index.and_then(|index| state.index_mapping(index))
    } else {
        mappings.extend(indices.iter().filter_map(|index| {
            state
                .index_mapping(index)
                .map(|mapping| (index.as_str(), mapping))
        }));
        None
    };
    let sort_mapping = first_index
        .and_then(|index| mappings.get(index))
        .or(sort_only_mapping.as_ref());
    // Resolve stored projections against the first index. Terms and
    // cardinality recompute declared sub-fields from each document's source.
    // Keep the projection reads and propagate column read failures as before.
    // An empty match set needs no per-document sort structure at all:
    // building the whole-index projection maps for it was the matchID
    // replay OOM (an empty conjunction sorting by `NOM.raw`).
    // PR #32 round 3 gate: small matched sets read only the matched
    // documents (one selective reader per segment and field for the
    // whole projection). Large sets stream the matched documents the
    // same way, preceded by the disposable validation probe (429
    // lot): every segment declaring a projected field is read whole
    // and discarded, so an unreadable column still fails the request
    // (decision D3) without retaining the whole-index projection
    // maps whose O(index) cost tripped the memory limit.
    let subfield_projections = if matched_documents.is_empty() {
        SubfieldProjections::default()
    } else if (matched_documents.len() as u64) <= SMALL_MATCHED_SET_MAX {
        collect_matched_subfield_projections(
            state,
            indices.first().map(String::as_str),
            request,
            &matched_documents,
            false,
        )?
    } else {
        collect_matched_subfield_projections(
            state,
            indices.first().map(String::as_str),
            request,
            &matched_documents,
            true,
        )?
    };
    Stage::Scoring.check()?;
    sort_scored_documents(
        &mut matched_documents,
        &request.sort,
        scoring_enabled,
        sort_mapping,
        &subfield_projections,
    );
    // L2b: with a field sort ES does not track `max_score` (`NaN` -> `null`)
    // unless `track_scores` (TopDocsCollectorContext.java:278-292).
    let default_sort = is_default_score_sort(&request.sort);
    let max_score = if default_sort {
        compute_max_score(&matched_documents, scoring_enabled)
    } else {
        let from = usize::try_from(request.from.unwrap_or(0)).unwrap_or(usize::MAX);
        let size = usize::try_from(request.size.unwrap_or(10)).unwrap_or(usize::MAX);
        let page = matched_documents
            .iter()
            .skip(from)
            .take(size)
            .map(|document| document.score);
        tracked_max_score(request, page)
    };
    let total = matched_documents.len() as u64;
    // Design revision D4: a finalizer refusal propagates out of the
    // general path (the outer arbitration keeps the timeout partial).
    let aggregations = compute_aggregations(
        &request.aggs,
        &matched_documents,
        &subfield_projections,
        &mappings,
        first_index,
    )?;
    let sort_values = (!default_sort)
        .then(|| SortValueContext::new(&request.sort, sort_mapping, &subfield_projections));
    let hits = paginate_hits(
        request,
        &matched_documents,
        scoring_enabled,
        sort_values.as_ref(),
    );
    let total_summary = resolve_total_hits(total, request.track_total_hits.as_ref());

    let mut response = build_search_response_with_total(
        hits,
        total_summary,
        started_at.elapsed().as_millis() as u64,
    );
    response.hits.max_score = max_score;
    response.aggregations = aggregations;
    Ok(response)
}

/// A10 → A12 (Phase 4): per-query cache of write-time stored sub-field
/// projections, keyed by qualified field path (`"NOM.raw"`). Each inner
/// map is `public _id -> stored value` (the sub-field's analysed token,
/// already lowercased/asciifolded for a `.norm`/`.raw` keyword), built
/// once per query over the matched documents only
/// ([`collect_matched_subfield_projections`], PR #32 round 3; large
/// sets add the disposable validation probe described there).
///
/// A path absent from the map (or whose lookup returned `None`) is NOT a
/// stored sub-field, so sort/agg fall back to the legacy `_source` alias
/// via `lookup_sort_value`. This keeps non-mapped indices (the auto-infer
/// `index_product` tests) on the existing behaviour untouched.
#[derive(Debug, Default)]
struct SubfieldProjections {
    by_field: BTreeMap<String, BTreeMap<String, String>>,
}

impl SubfieldProjections {
    /// Whether `field_path` resolved to a stored sub-field projection.
    fn is_stored_subfield(&self, field_path: &str) -> bool {
        self.by_field.contains_key(field_path)
    }

    /// The stored sub-field value for `(field_path, public_id)` wrapped as
    /// a JSON string, ready to feed the sort comparator / agg bucketing
    /// path. Returns `None` when the path is not a stored sub-field or the
    /// document carried no value for it (the parent field was absent).
    fn value(&self, field_path: &str, public_id: &str) -> Option<Value> {
        self.by_field
            .get(field_path)?
            .get(public_id)
            .map(|stored| Value::String(stored.clone()))
    }
}

/// A10 → A12 (Phase 4): gather the stored projection for every sub-field
/// path referenced by the request's `sort` clauses or aggregations, over
/// the MATCHED documents only (PR #32 round 3).
///
/// Fed directly by the streaming bounded reader
/// ([`IndexReader::for_each_subfield_value_streaming`]), ONE pass per
/// distinct dotted path over ALL matched documents, so each path's
/// reader is built once per segment for the whole projection (no
/// per-chunk rebuild of readers or dictionary caches — the dense-set
/// regression of round 2) and the id temporaries stay O(matched)
/// with a small constant at any size. The only other O(matched)
/// structure is the returned map itself — one entry per matched
/// document carrying a value. The whole-index map it replaces OOMed
/// a 509-document matchID `/agg` request on the 28.9 M deces index
/// at 4608 MiB (the fewer documents match, the more it cost), and
/// tripped the per-request memory limit on large filtered
/// aggregations (429 lot).
/// Paths that are not stored sub-fields (top-level fields, or
/// sub-fields on an index without an explicit multi-field mapping)
/// contribute nothing, so the resulting map only holds the paths the
/// query side should resolve against the A10 storage — and a stored
/// path whose matched documents carry no value still gets its (empty)
/// entry, preserving the "stored sub-field, no `_source` fallback"
/// distinction the whole-index map had. A column that cannot be read
/// back is the ES-shaped 500 ([`keyword_column_error`]), never a
/// partial 200.
///
/// When `validate_unmatched_segments` holds (matched sets above
/// [`SMALL_MATCHED_SET_MAX`], the sets the whole-index collection
/// used to serve), every stored path is FIRST validated over ALL
/// segments declaring it by the disposable probe
/// ([`IndexReader::validate_subfield_column`]): each column is read
/// whole and discarded, so an unreadable segment fails the request
/// exactly as the whole-index collection failed it — decision D3,
/// including a segment holding no matched document — while no
/// O(index) map is ever retained. Small sets skip the probe, as
/// before: a segment no matched document reaches is never read.
///
/// The projection is resolved against the first index. Sort, composite
/// and date histograms keep their first-index public-id lookup. Terms
/// and cardinality resolve values using each document's own index.
///
/// Column detection, the probe, public→internal id resolution and
/// streaming all read through ONE published view
/// ([`AppState::with_search_reader`]): a concurrent delete/recreate of
/// the index waits for that guard, so an internal id can never be
/// paired with a column value of a different index generation — the
/// same single-guard discipline the whole-index projection translated
/// ids under before this streaming form existed.
fn collect_matched_subfield_projections(
    state: &AppState,
    index: Option<&str>,
    request: &SearchRequest,
    matched_documents: &[ScoredDocument],
    validate_unmatched_segments: bool,
) -> Result<SubfieldProjections, OpenSearchError> {
    let Some(index) = index else {
        return Ok(SubfieldProjections::default());
    };

    let mut paths: BTreeSet<&str> = BTreeSet::new();
    for clause in &request.sort {
        if clause.field != "_score" {
            paths.insert(clause.field.as_str());
        }
    }
    for (_, spec) in &request.aggs {
        match spec {
            AggSpec::Terms { field, .. }
            | AggSpec::DateHistogram { field, .. }
            | AggSpec::Cardinality { field } => {
                paths.insert(field.as_str());
            }
            AggSpec::Composite { sources, .. } => {
                for source in sources {
                    let field = match &source.kind {
                        CompositeSourceKind::Terms { field } => field,
                        CompositeSourceKind::DateHistogram { field, .. } => field,
                    };
                    paths.insert(field.as_str());
                }
            }
        }
    }

    // Only dotted paths can be multi-field sub-fields (the rest keep
    // the legacy parent `_source` alias). The stored-column check is
    // part of the single published view below and comes before any
    // column read.
    let dotted_paths: Vec<&str> = paths
        .into_iter()
        .filter(|path| path.contains('.'))
        .collect();
    if dotted_paths.is_empty() {
        return Ok(SubfieldProjections::default());
    }
    // One published view for the whole collection: detection, probe,
    // id resolution and streaming read through the same guard, so a
    // concurrent replacement of the index cannot split them across
    // generations. The closure must not call back into `AppState`
    // lock-taking methods — it reads only through the reader.
    state.with_search_reader(
        index,
        |reader| -> Result<SubfieldProjections, OpenSearchError> {
            let Some(reader) = reader else {
                return Ok(SubfieldProjections::default());
            };
            let paths: Vec<&str> = dotted_paths
                .into_iter()
                .filter(|path| reader.has_subfield_column(path))
                .collect();
            if paths.is_empty() {
                return Ok(SubfieldProjections::default());
            }
            let mut projections = SubfieldProjections::default();
            // Every stored path gets its entry up front, even when no matched
            // document carries a value (the empty-entry distinction above).
            for path in &paths {
                projections
                    .by_field
                    .insert((*path).to_owned(), BTreeMap::new());
            }
            if validate_unmatched_segments {
                for path in &paths {
                    // Terms429 lot 1 (§5.3): a cancellation observed by
                    // the probe's checkpoints is not the column 500 —
                    // it propagates as its own cause for
                    // `run_search_with_context` to arbitrate.
                    reader
                        .validate_subfield_column(path)
                        .map_err(|error| match error {
                            ColumnWalkError::Read(error) => keyword_column_error(index, &error),
                            ColumnWalkError::Cancelled(cause) => cause.into(),
                        })?;
                }
            }
            // One pass over the whole matched set — no
            // chunking, so each path's streaming call below builds exactly one
            // selective reader per segment for the entire projection.
            // `(internal id, public id)` pairs are sorted (and deduplicated:
            // two matched documents sharing a public id resolve to one
            // internal id and one map entry, exactly as the map-keyed
            // predecessors behaved) and each path streams its values over
            // them in ascending order, inserted into the map as they arrive —
            // no per-path value vector. The streaming reader pulls ids in
            // blocks and bounds each segment's dictionary decision by the
            // matched count in that segment, so this serves any set size;
            // the caller gate only selects whether the probe above runs.
            let public_ids: Vec<&str> = matched_documents
                .iter()
                .map(|document| document.doc.id.as_str())
                .collect();
            let internal_ids = reader.internal_doc_ids(&public_ids);
            let mut pairs: Vec<(u32, &str)> = public_ids
                .iter()
                .zip(&internal_ids)
                .filter_map(|(&public_id, internal_id)| internal_id.map(|id| (id, public_id)))
                .collect();
            if pairs.is_empty() {
                return Ok(projections);
            }
            pairs.sort_unstable_by_key(|pair| pair.0);
            pairs.dedup_by_key(|pair| pair.0);
            let ids: Vec<u32> = pairs.iter().map(|pair| pair.0).collect();
            #[cfg(test)]
            if let Some(hook) = &state.before_subfield_streaming_for_test {
                hook();
            }
            for path in &paths {
                let mut slot = 0_usize;
                let by_public_id = projections
                    .by_field
                    .get_mut(*path)
                    .expect("stored paths were inserted above");
                reader
                    .for_each_subfield_value_streaming(path, &ids, |doc, value| {
                        while slot < pairs.len() && pairs[slot].0 < doc {
                            slot += 1;
                        }
                        if slot < pairs.len() && pairs[slot].0 == doc {
                            by_public_id.insert(pairs[slot].1.to_owned(), value.to_owned());
                            slot += 1;
                        }
                    })
                    .map_err(|error| keyword_column_error(index, &error))?;
            }
            Ok(projections)
        },
    )
}

/// Terms429 lot 3 (§6): documents held at once by the streaming
/// collector — one bounded block of parsed `_source` trees, freed
/// before the next block is read (§6.2 initial block).
const STREAMING_TERMS_BLOCK_SIZE: usize = 256;

/// Terms429 lot 3 re-review P1-1: bounded re-resolutions when a
/// publication lands between the selection fingerprint and the pin
/// (then the pinned general fallback serves this request, never a
/// mixed generation — re-review2 P1-1).
const STREAMING_SELECTION_ATTEMPTS: usize = 3;

/// Terms429 lot 3 gate: the exact perimeter in which the general path
/// can be replaced by the streaming collector without changing the
/// response. Single index, no hits (`size: 0`), default `_score`
/// sort, no highlight, only `terms` / `cardinality` aggregations, and
/// every dotted aggregated field a declared doc-values sub-field (so
/// its keys are recomputed from `_source` by
/// [`document_keys_from`]'s `distinct_subfield_values` branch exactly
/// as on the general path — a dotted field without that proof keeps
/// the historical path, §6.5). Everything else declines here, before
/// any candidate is consumed, and keeps today's behaviour.
fn streaming_terms_gate(state: &AppState, indices: &[String], request: &SearchRequest) -> bool {
    if streaming_terms_disabled()
        || indices.len() != 1
        || request.size != Some(0)
        || !is_default_score_sort(&request.sort)
        || request.highlight.is_some()
        || request.aggs.is_empty()
    {
        return false;
    }
    let mut dotted_fields: Vec<&str> = Vec::new();
    for (_, spec) in &request.aggs {
        match spec {
            AggSpec::Terms { field, .. } | AggSpec::Cardinality { field } => {
                if field.contains('.') {
                    dotted_fields.push(field.as_str());
                }
            }
            AggSpec::DateHistogram { .. } | AggSpec::Composite { .. } => return false,
        }
    }
    if dotted_fields.is_empty() {
        return true;
    }
    let Some(mapping) = state.index_mapping(&indices[0]) else {
        return false;
    };
    dotted_fields
        .iter()
        .all(|field| mapping.doc_values_subfield(field).is_some())
}

/// Per-aggregation state of the streaming collector: the same counts
/// the general path builds over its retained documents, plus the
/// winning score per `terms` key (see [`StreamingTermsCollector`]).
enum StreamingAggKind {
    Terms {
        size: usize,
        counts: BTreeMap<TermsKey, (Value, u64, f64)>,
    },
    Cardinality {
        distinct: BTreeSet<TermsKey>,
    },
}

struct StreamingAgg<'a> {
    view: FieldValueView<'a>,
    kind: StreamingAggKind,
}

/// The streaming collector (terms429 lot 3, §6): counts `terms` /
/// `cardinality` keys over the matched documents one bounded block at
/// a time, freeing each document's `_source` tree before the next.
/// Retained across the walk: the per-key counts (the response itself),
/// the kept total / max score, and — only when a dotted aggregated
/// field exists — the kept internal ids capped at the small-set gate
/// (the selective F17 validation below needs them only at or below
/// [`SMALL_MATCHED_SET_MAX`], §6.5). The candidate ids themselves stay
/// with the caller: that O(ids) residue is the honest bound of §6.6.
struct StreamingTermsCollector<'a> {
    query: Option<&'a SearchQuery>,
    prepared_prefixes: Option<&'a PreparedExactPrefixes>,
    snapshot: Option<ScoringPostingsSnapshot>,
    constant_score: Option<f64>,
    scoring_enabled: bool,
    /// Whether the historical order feeding the aggregations is the
    /// `_score`-descending stable sort (empty sort with scoring, or an
    /// explicit `_score desc` clause): the first representative of a
    /// key in that order — highest score, earliest position on ties —
    /// is the bucket key the general path emits (§6.4).
    score_order_desc: bool,
    min_score: Option<f64>,
    mapping: Option<&'a IndexMapping>,
    aggs: Vec<StreamingAgg<'a>>,
    /// Documents scored (before `min_score`), for the general path's
    /// `surch_dbg_general_matched` histogram, recorded pre-filter.
    seen: u64,
    total: u64,
    max_score: Option<f64>,
    kept_ids: Vec<u32>,
    collect_kept_ids: bool,
    error: Option<OpenSearchError>,
    /// Review P1-3: a NaN effective score was met — the whole stream
    /// declines to the general path (see `consume`).
    saw_nan: bool,
    /// Review P1-4: dense offset of the counting polls below.
    counted: usize,
    /// Review P1-4: counting stopped on a cancellation poll; the
    /// partial counts stand but nothing is validated or served.
    incomplete: bool,
}

impl StreamingTermsCollector<'_> {
    /// Score and count one pinned block. Returns `false` when scoring
    /// failed (the error is recorded and the walk stops): a failed
    /// scoring read is the typed 500 / cancellation cause, never a
    /// partial count presented as complete.
    fn consume(&mut self, reader: &IndexReader<'_>, block: &[(u32, Value)]) -> bool {
        let scores = match streaming_block_scores(
            reader,
            self.query,
            self.prepared_prefixes,
            self.snapshot,
            block,
        ) {
            Ok(scores) => scores,
            Err(error) => {
                self.error = Some(error);
                return false;
            }
        };
        for ((doc_id, source), score) in block.iter().zip(scores) {
            // Review P1-4: extraction and counting poll like the general
            // path's `Stage::Aggregation` walk, so a cancellation after
            // the last scoring poll still stops the counting here.
            if Stage::Aggregation.at(self.counted).is_err() {
                self.incomplete = true;
                return false;
            }
            self.counted += 1;
            self.seen += 1;
            let effective = self.constant_score.unwrap_or(score);
            // Review P1-3: NaN cannot be ordered — the historical stable
            // sort treats its comparisons as equalities and keeps the
            // first representative, which no per-document champion rule
            // reproduces. Decline the whole stream to the general path,
            // whose answer is unchanged (`min_score` also lets NaN
            // through there, so the counted set is the same either way).
            if effective.is_nan() {
                self.saw_nan = true;
                return false;
            }
            if let Some(min) = self.min_score {
                if below_min_score(effective, min) {
                    continue;
                }
            }
            self.total += 1;
            if self.scoring_enabled {
                self.max_score = Some(match self.max_score {
                    None => effective,
                    Some(current) if effective > current => effective,
                    Some(current) => current,
                });
            }
            if self.collect_kept_ids && self.kept_ids.len() <= SMALL_MATCHED_SET_MAX as usize {
                self.kept_ids.push(*doc_id);
            }
            for agg in &mut self.aggs {
                let keys = document_keys_from(source, "", self.mapping, &agg.view);
                match &mut agg.kind {
                    StreamingAggKind::Terms { counts, .. } => {
                        for (key, value) in keys {
                            match counts.get_mut(&key) {
                                Some(entry) => {
                                    entry.1 += 1;
                                    if self.score_order_desc
                                        && effective.partial_cmp(&entry.2)
                                            == Some(std::cmp::Ordering::Greater)
                                    {
                                        entry.0 = value;
                                        entry.2 = effective;
                                    }
                                }
                                None => {
                                    counts.insert(key, (value, 1, effective));
                                }
                            }
                        }
                    }
                    StreamingAggKind::Cardinality { distinct } => {
                        distinct.extend(keys.into_keys());
                    }
                }
            }
        }
        true
    }
}

/// Score one pinned block exactly as `score_documents` scores the
/// whole matched set on its known-ids branch: a FRESH
/// [`SearchScoringContext`] per block (the fuzzy/disk batch state is
/// never carried across blocks — §6.3's reset contract), the batch
/// announced over this block's ascending ids, then per-document
/// scoring with the document's own `_source`. Review P1-1: `reader`
/// is the ONE pinned generation shared by every block of the walk —
/// statistics never move under the pinned documents.
fn streaming_block_scores(
    reader: &IndexReader<'_>,
    query: Option<&SearchQuery>,
    prepared_prefixes: Option<&PreparedExactPrefixes>,
    snapshot: Option<ScoringPostingsSnapshot>,
    block: &[(u32, Value)],
) -> Result<Vec<f64>, OpenSearchError> {
    let Some(query) = query else {
        return Ok(vec![1.0; block.len()]);
    };
    let mut context = SearchScoringContext::new_prepared(
        reader,
        query,
        None,
        prepared_prefixes,
        snapshot.is_some_and(|before| reader.scoring_postings_snapshot() == Some(before)),
    )?;
    let ids: Vec<u32> = block.iter().map(|(id, _)| *id).collect();
    context.prepare_batch(query, &ids);
    block
        .iter()
        .enumerate()
        .map(|(slot, (id, source))| {
            context.set_batch_slot(&ids, slot)?;
            score_for_query(query, *id, &context, Some(source))
        })
        .collect()
}

/// Terms429 lot 3 F17 inheritance (§5, §6.5): after counting, validate
/// the stored columns of the dotted aggregated fields exactly as the
/// general path's [`collect_matched_subfield_projections`] does —
/// above the small-set gate the disposable probe over EVERY segment
/// declaring the column (decision D3), at or below it the selective
/// streaming read over the kept ids. No kept document: no column is
/// read. A cancellation keeps its own cause; an unreadable column is
/// the same typed 500, and the counted buckets are discarded with it.
fn validate_streaming_subfields(
    state: &AppState,
    reader: &IndexReader<'_>,
    request: &SearchRequest,
    kept: u64,
    kept_ids: &[u32],
) -> Result<(), OpenSearchError> {
    // `state` carries only the test hook below; the pinned `reader`
    // (review P1-1) is the generation the documents were counted from.
    let _ = state;
    let index = reader.index_name();
    if kept == 0 {
        return Ok(());
    }
    let dotted: BTreeSet<&str> = request
        .aggs
        .iter()
        .filter_map(|(_, spec)| match spec {
            AggSpec::Terms { field, .. } | AggSpec::Cardinality { field }
                if field.contains('.') =>
            {
                Some(field.as_str())
            }
            _ => None,
        })
        .collect();
    if dotted.is_empty() {
        return Ok(());
    }
    let stored: Vec<&str> = dotted
        .iter()
        .copied()
        .filter(|path| reader.has_subfield_column(path))
        .collect();
    if stored.is_empty() {
        return Ok(());
    }
    if kept > SMALL_MATCHED_SET_MAX {
        for path in &stored {
            reader
                .validate_subfield_column(path)
                .map_err(|error| match error {
                    ColumnWalkError::Read(error) => keyword_column_error(index, &error),
                    ColumnWalkError::Cancelled(cause) => cause.into(),
                })?;
        }
    } else {
        #[cfg(test)]
        if let Some(hook) = &state.before_subfield_streaming_for_test {
            hook();
        }
        let mut ids: Vec<u32> = kept_ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        for path in &stored {
            reader
                .for_each_subfield_value_streaming(path, &ids, |_, _| {})
                .map_err(|error| keyword_column_error(index, &error))?;
        }
    }
    Ok(())
}

/// Terms429 lot 3 (§6): serve a `size: 0` `terms` / `cardinality`
/// request the doc-values path declined, over the general path's own
/// candidate resolution (mirroring
/// [`match_documents_for_index_reusing`] arm by arm: root `term`,
/// whole-index shapes, exact/inexact postings candidates with the
/// `_source` re-check, and the full-scan fallback) — but streaming
/// the pinned documents in bounded blocks instead of retaining every
/// `_source` tree until the aggregations run. Scoring (`min_score`
/// included), key extraction, totals and the F17 column validation
/// are the general path's; only the retention changes. The caller
/// (the gate) has already admitted the perimeter, so every arm here
/// either serves or propagates its error — with one deliberate
/// exception (review P1-3): a NaN score met mid-stream declines the
/// whole collector (`Ok(None)`) and the caller falls through to the
/// historical general path, whose ordering of NaN it cannot reproduce.
///
/// Re-review P1-1: the selection itself (positive/negative ids,
/// fuzzy verification expansions, prepared prefixes, mapping) is
/// resolved under the generation fingerprint captured before any
/// resolution (`selection_fingerprint`, the doc-values reuse
/// included) and validated against the pinned reader before the walk
/// consumes a block: a publication in between restarts the resolution
/// on the new generation (bounded attempts) — the walk can never count
/// ids of one generation over the documents of another. When every
/// attempt diverges, the repli general for THIS request serves from
/// one pinned private view ([`run_pinned_general_fallback`]): the
/// historical general path over that view, so resolution, hydration,
/// scoring and aggregations share one generation by construction
/// (design revision D1, superseding re-review2 P1-1's own walk).
///
/// Re-review P1-2: `surch_aggs_streaming_terms_total` is recorded only
/// after the terminal arbitration wins — memory/cancellation
/// checkpoints bracket the finalization (counts reconstruction and
/// sort), and the service increment follows the atomic `finish` on
/// the active execution context, on every arm (absent index included).
/// Re-review2 P1-2: that finish no longer happens here — the collector
/// only marks the served counter pending on the active context (or
/// records it at once for a context-less in-process search); the
/// flush (finish, then increment) waits for the enclosing handler's
/// scroll/cache arbitrations (`flush_streaming_terms_served`).
#[allow(clippy::too_many_arguments)]
fn run_streaming_terms_aggs(
    state: &AppState,
    indices: &[String],
    request: &SearchRequest,
    constant_score: Option<f64>,
    scoring_enabled: bool,
    started_at: Instant,
    resolved_candidates: Option<ResolvedCandidates>,
    selection_fingerprint: Option<Option<IndexGenerationFingerprint>>,
) -> Result<Option<SearchResponse>, OpenSearchError> {
    let index = indices[0].as_str();
    let query = request.query.as_ref();
    record_general_path_traversal();
    let t_general = std::time::Instant::now();
    let mut resolved_candidates = resolved_candidates;
    for attempt in 0..STREAMING_SELECTION_ATTEMPTS {
        // First attempt: the generation captured before the doc-values
        // resolution (its reused candidates are bound to it). Retries:
        // a fresh fingerprint and a fresh resolution.
        let fingerprint = match selection_fingerprint {
            Some(fingerprint) if attempt == 0 => fingerprint,
            _ => state.index_generation_fingerprint(index),
        };
        // The verification mapping of `match_documents_for_index_reusing`.
        let mapping_default = state.index_mapping(index).unwrap_or_default();
        let mapping_opt = state.index_mapping(index);
        let has_dotted = request.aggs.iter().any(|(_, spec)| {
            matches!(
                spec,
                AggSpec::Terms { field, .. } | AggSpec::Cardinality { field }
                if field.contains('.')
            )
        });
        // The gate's dotted-field proof, revalidated against THIS
        // attempt's mapping (a retry's generation may differ from the
        // gate's): without it the historical general path serves.
        if has_dotted
            && !mapping_opt.as_ref().is_some_and(|mapping| {
                request.aggs.iter().all(|(_, spec)| match spec {
                    AggSpec::Terms { field, .. } | AggSpec::Cardinality { field } => {
                        !field.contains('.') || mapping.doc_values_subfield(field).is_some()
                    }
                    AggSpec::DateHistogram { .. } | AggSpec::Composite { .. } => true,
                })
            })
        {
            return Ok(None);
        }

        // Candidate plan, arm by arm as in `match_documents_for_index_reusing`:
        // `ids = None` walks the whole pinned view (match_all / no query /
        // full-scan fallback); verification expansions are owned clones of
        // the candidate context's prepared fuzzy expansions.
        let mut snapshot: Option<ScoringPostingsSnapshot> = None;
        let mut prepared: Option<PreparedExactPrefixes> = None;
        let mut ids: Option<Vec<u32>> = None;
        let mut filter_expansions: Option<PreparedFuzzyExpansions> = None;
        match query {
            None => {}
            Some(SearchQuery::Term { field, value }) => {
                snapshot = state.scoring_postings_snapshot(index);
                ids = Some(
                    state
                        .documents_for_term_internal_checked(index, field, value)
                        .map_err(|error| term_read_error(index, field, value, error))?,
                );
            }
            Some(q) if matches_every_document(q) => {}
            Some(q) => {
                let ctx = CandidateCtx::new(state, index);
                let (candidates, prepared_prefixes) = match resolved_candidates.take() {
                    Some((candidates, prepared)) => (Some(candidates), Some(prepared)),
                    None => {
                        let before_recall = state.scoring_postings_snapshot(index);
                        let candidates = posting_candidates(&ctx, q, None)?;
                        if candidates
                            .as_ref()
                            .is_some_and(|candidates| candidates.exact)
                        {
                            snapshot = before_recall;
                        }
                        (candidates, Some(ctx.exact_prefix_terms.borrow().clone()))
                    }
                };
                prepared = prepared_prefixes;
                match candidates {
                    Some(candidates) => {
                        let candidate_ids = candidates.ids;
                        if !(candidates.exact || candidate_ids.is_empty()) {
                            filter_expansions =
                                Some(ctx.fuzzy_expansions_for_verification(q)?.clone());
                        }
                        ids = Some(candidate_ids);
                    }
                    None => {
                        metrics::counter!(
                            "surch_dbg_full_scan_fallback_total",
                            "query_type" => query_kind(q),
                        )
                        .increment(1);
                        #[cfg(test)]
                        FULL_SCAN_FALLBACKS.with(|count| count.set(count.get().saturating_add(1)));
                        filter_expansions = Some(ctx.fuzzy_expansions_for_verification(q)?.clone());
                    }
                }
            }
        }

        let no_projections = SubfieldProjections::default();
        // The gate admits only the default sort: empty (the `_score` sort
        // applies only when scoring is enabled) or explicit `_score desc`.
        let score_order_desc = if request.sort.is_empty() {
            scoring_enabled
        } else {
            true
        };
        let mut collector = StreamingTermsCollector {
            query,
            prepared_prefixes: prepared.as_ref(),
            snapshot,
            constant_score,
            scoring_enabled,
            score_order_desc,
            min_score: if scoring_enabled {
                request.min_score
            } else {
                None
            },
            mapping: mapping_opt.as_ref(),
            aggs: request
                .aggs
                .iter()
                .map(|(_, spec)| match spec {
                    AggSpec::Terms { field, size } => StreamingAgg {
                        view: FieldValueView::new(field, mapping_opt.as_ref(), &no_projections),
                        kind: StreamingAggKind::Terms {
                            size: *size,
                            counts: BTreeMap::new(),
                        },
                    },
                    AggSpec::Cardinality { field } => StreamingAgg {
                        view: FieldValueView::new(field, mapping_opt.as_ref(), &no_projections),
                        kind: StreamingAggKind::Cardinality {
                            distinct: BTreeSet::new(),
                        },
                    },
                    // The gate admitted only Terms / Cardinality.
                    AggSpec::DateHistogram { .. } | AggSpec::Composite { .. } => {
                        unreachable!(
                            "streaming_terms_gate admits only terms/cardinality aggregations"
                        )
                    }
                })
                .collect(),
            seen: 0,
            total: 0,
            max_score: None,
            kept_ids: Vec::new(),
            collect_kept_ids: has_dotted,
            error: None,
            saw_nan: false,
            counted: 0,
            incomplete: false,
        };
        let accept = |source: &Value| -> bool {
            match (&filter_expansions, query) {
                (Some(expansions), Some(q)) => {
                    query_matches_with_expansions(q, source, &mapping_default, Some(expansions))
                }
                _ => true,
            }
        };
        // Review P1-1/P1-2/P1-4: the whole walk — scoring-context
        // construction, block scoring, counting and F17 validation — reads
        // ONE pinned generation (`with_pinned_reader`). The context is
        // built up front even if no block is ever consumed, exactly as
        // `score_documents` builds it over the whole matched set. Counting
        // polls per document (`consume`) and a terminal checkpoint below
        // arbitrates before validation, service and finalization.
        enum StreamedWalk {
            Complete,
            Declined,
            /// Re-review P1-1: the pinned generation is not the generation
            /// the selection was resolved under — discard and retry.
            StaleSelection,
            /// Re-review5 D4: the pre-validation checkpoint constated a
            /// query timeout — validation is skipped and the partial
            /// answer is built with no further checkpoint on this
            /// path (the outer terminal checkpoint arbitrates).
            TimedOut,
        }
        #[cfg(test)]
        if let Some(hook) = &state.before_streaming_pin_for_test {
            hook();
        }
        let walk = state.with_pinned_reader(
            index,
            |reader, view| -> Result<StreamedWalk, OpenSearchError> {
                // Re-review P1-1: the selection above (ids, expansions,
                // prepared prefixes, mapping) is valid only for the
                // generation it was resolved under. A publication between
                // that fingerprint and this pin discards the attempt
                // before any block is consumed.
                if Some(reader.generation_fingerprint()) != fingerprint {
                    return Ok(StreamedWalk::StaleSelection);
                }
                if query.is_some() {
                    streaming_block_scores(reader, query, prepared.as_ref(), snapshot, &[])?;
                }
                let stopped_early = view.for_each_block(
                    ids.as_deref(),
                    STREAMING_TERMS_BLOCK_SIZE,
                    &accept,
                    &mut |block| {
                        let continuing = collector.consume(reader, block);
                        #[cfg(test)]
                        if continuing {
                            if let Some(hook) = &state.after_streaming_block_for_test {
                                hook();
                            }
                        }
                        continuing
                    },
                );
                if collector.saw_nan {
                    return Ok(StreamedWalk::Declined);
                }
                if let Some(error) = collector.error.take() {
                    return Err(error);
                }
                if !stopped_early && !collector.incomplete {
                    match Stage::Aggregation.check() {
                        Ok(()) => {
                            validate_streaming_subfields(
                                state,
                                reader,
                                request,
                                collector.total,
                                &collector.kept_ids,
                            )?;
                        }
                        // Re-review5 D4: partial buckets stand. The
                        // timeout is propagated as-is — no later
                        // checkpoint on this path recalls it; the
                        // terminal checkpoint in `run_search_with_context`
                        // arbitrates, as for a hydration-stopped walk.
                        Err(CancelCause::QueryTimeout) => {
                            #[cfg(test)]
                            terms_finish_phase_for_test(TermsFinishPhase::WalkValidationTimeout);
                            return Ok(StreamedWalk::TimedOut);
                        }
                        Err(cause) => return Err(OpenSearchError::from(cause)),
                    }
                }
                Ok(StreamedWalk::Complete)
            },
        );
        let mut walk_timed_out = false;
        match walk {
            // Absent index: the pin-less empty answer (validation over
            // zero kept documents is a no-op); it arbitrates below
            // exactly like a present-index walk.
            None => {}
            Some(Ok(StreamedWalk::Declined)) => return Ok(None),
            Some(Ok(StreamedWalk::StaleSelection)) => {
                // Re-review P1-1: a publication landed between the
                // fingerprint and the pin. The doc-values reuse is bound
                // to the stale generation; re-resolve from scratch.
                resolved_candidates = None;
                continue;
            }
            Some(Ok(StreamedWalk::Complete)) => {}
            Some(Ok(StreamedWalk::TimedOut)) => walk_timed_out = true,
            Some(Err(error)) => return Err(error),
        }
        metrics::histogram!("surch_dbg_general_match_us")
            .record(t_general.elapsed().as_micros() as f64);
        metrics::histogram!("surch_dbg_general_matched").record(collector.seen as f64);
        // Re-review P1-2: memory/cancellation checkpoint BEFORE the
        // finalization below allocates the counts reconstruction and its
        // sort (the terminal `checkpoint` in `run_search_with_context`
        // verifies cause and deadline only, never the heap). A query
        // timeout keeps the historical partial-buckets answer (the outer
        // arbitration flags it timed_out); any other cause is the typed
        // error and nothing is served. The absent-index arm arbitrates
        // identically. Re-review5 D4: when the walk already recorded
        // the timeout, this checkpoint is skipped entirely — recalling
        // it would re-enter the cancelled context after the cause.
        let mut timed_out_partial = walk_timed_out;
        if !timed_out_partial {
            #[cfg(test)]
            terms_finish_phase_for_test(TermsFinishPhase::PreFinalizationCheckpoint);
            match Stage::Aggregation.check() {
                Ok(()) => {}
                Err(CancelCause::QueryTimeout) => timed_out_partial = true,
                Err(cause) => return Err(OpenSearchError::from(cause)),
            }
        }
        let total = collector.total;
        let max_score = collector.max_score;
        let mut results: Vec<(String, AggResult)> = Vec::with_capacity(request.aggs.len());
        for ((name, _), agg) in request.aggs.iter().zip(collector.aggs) {
            let result = match agg.kind {
                StreamingAggKind::Terms { size, counts } => {
                    // Re-review D4: once the terminal cause is recorded
                    // (`timed_out_partial`), no rebuild insert, `at(i)`
                    // poll or finalizer entry may re-enter the cancelled
                    // checkpoint — the partial payload is built directly
                    // and the outer arbitration flags the timeout. The
                    // first recorded cause (the timeout) is preserved.
                    if timed_out_partial {
                        empty_terms_result()
                    } else {
                        // Re-review2 P1-3: poll during the reconstruction
                        // itself — the collector's map and this rebuilt map
                        // are both live here, and that intermediate peak
                        // must reach the memory budget before either is
                        // freed (the pre/post-finalization polls bracket
                        // states that no longer hold it).
                        // Design revision D4: the first refusal stops the
                        // reconstruction and propagates; only a query
                        // timeout keeps the partial answer (empty buckets,
                        // unserved), exactly as the pre-finalization poll
                        // above arbitrates it.
                        let mut rebuilt: BTreeMap<TermsKey, (Value, u64)> = BTreeMap::new();
                        let mut refusal: Option<CancelCause> = None;
                        for (i, (key, (value, count, _))) in counts.into_iter().enumerate() {
                            rebuilt.insert(key, (value, count));
                            #[cfg(test)]
                            terms_finish_phase_for_test(TermsFinishPhase::RebuiltInserted(i));
                            if let Err(cause) = Stage::Aggregation.at(i) {
                                refusal = Some(cause);
                                break;
                            }
                        }
                        match refusal {
                            Some(CancelCause::QueryTimeout) => {
                                timed_out_partial = true;
                                empty_terms_result()
                            }
                            Some(cause) => return Err(OpenSearchError::from(cause)),
                            None => match finish_terms_aggregation(rebuilt, size) {
                                Ok(result) => result,
                                Err(CancelCause::QueryTimeout) => {
                                    timed_out_partial = true;
                                    empty_terms_result()
                                }
                                Err(cause) => return Err(OpenSearchError::from(cause)),
                            },
                        }
                    }
                }
                StreamingAggKind::Cardinality { distinct } => AggResult::Value {
                    value: Value::from(distinct.len() as u64),
                },
            };
            results.push((name.clone(), result));
        }
        let mut response = build_search_response_with_total(
            Vec::new(),
            resolve_total_hits(total, request.track_total_hits.as_ref()),
            started_at.elapsed().as_millis() as u64,
        );
        response.hits.max_score = max_score;
        response.aggregations = Some(AggregationResults(results));
        if !timed_out_partial {
            // Re-review P1-2: post-finalization memory checkpoint (the
            // reconstruction above allocated after the pre-finalization
            // poll), then the atomic terminal arbitration. The service
            // counter (`terms` and `cardinality` share it) increments
            // only once the finish wins — a disconnect landing during
            // finalization, or after the last poll, answers the typed
            // cancellation with the counter still at zero. A recorded
            // query timeout keeps the partial answer unserved, exactly
            // as the outer checkpoint flags it.
            // Re-review2 P1-2: the terminal arbitration itself is
            // DEFERRED past this collector (scroll advance / cache
            // publication / handler exit arbitrate and flush), so here
            // a non-terminal check marks the served counter pending on
            // the active context instead of completing it. With no
            // active context (in-process search nothing can cancel)
            // the increment happens at once, as `finish_active` did.
            match Stage::Aggregation.check() {
                Ok(()) => {}
                Err(CancelCause::QueryTimeout) => timed_out_partial = true,
                Err(cause) => return Err(OpenSearchError::from(cause)),
            }
            if !timed_out_partial {
                match ExecutionContext::check_active() {
                    None => record_streaming_terms_served(),
                    Some(Ok(())) => {
                        ExecutionContext::mark_active_pending_served();
                    }
                    // A query timeout keeps the partial answer
                    // unserved; the outer checkpoint flags it
                    // timed_out (the status already carries the cause).
                    Some(Err(CancelCause::QueryTimeout)) => {}
                    Some(Err(cause)) => return Err(OpenSearchError::from(cause)),
                }
            }
        }
        return Ok(Some(response));
    }
    // Every attempt met a publication between fingerprint and pin.
    // Design revision D1/D2: the terminal pinned general fallback
    // serves this request from one private view (or propagates the
    // pin's 404 if the index vanished) — never a decline back to the
    // live general path below.
    run_pinned_general_fallback(
        state,
        index,
        request,
        constant_score,
        scoring_enabled,
        started_at,
    )
    .map(Some)
}

/// Terms429 lot 3 design revision D1/D2: the terminal fallback for a
/// request whose three streaming selections all diverged on
/// fingerprint. Every candidate, prefix, expansion, mapping and
/// scoring snapshot of the failed attempts is abandoned here: the
/// historical general path ([`run_general_on_view`]) runs over a
/// private pinned view of the published generation
/// ([`AppState::pinned_general_view`], the live store lock released
/// before resolution, `resolved_candidates = None`), so its
/// selection is [`match_documents_for_index_reusing`]'s unchanged —
/// postings decide where they decide, `_source` re-checks only where
/// the historical path re-checks. No user scroll reservation is made.
/// The answer is one whole generation with full general parity —
/// including the NaN representative the streaming collector declines
/// — counted as a general traversal, never as streaming-served.
///
/// D2: terminal, including a vanished index. A pin that misses
/// propagates its 404 `index_not_found_exception`; there is no
/// `Ok(None)` after the three attempts (the legitimate earlier
/// declines — NaN, mapping outside the gate perimeter — stay
/// distinct in the caller). After the pin miss, nothing re-resolves
/// on the live store, nothing is published and no counter moves.
fn run_pinned_general_fallback(
    state: &AppState,
    index: &str,
    request: &SearchRequest,
    constant_score: Option<f64>,
    scoring_enabled: bool,
    started_at: Instant,
) -> Result<SearchResponse, OpenSearchError> {
    #[cfg(test)]
    if let Some(hook) = &state.before_pinned_fallback_for_test {
        hook();
    }
    state.ensure_terms_ready(index);
    // `mut` only for the #[cfg(test)] hook transmission below.
    #[allow(unused_mut)]
    let mut view = match state.pinned_general_view(&[index.to_owned()]) {
        Ok(view) => view,
        Err(error) => {
            #[cfg(test)]
            if let Some(hook) = &state.after_missing_pin_for_test {
                hook();
            }
            return Err(error);
        }
    };
    // Transmit the candidate-resolution test window to the private
    // view explicitly: a publication it lands still hits the LIVE
    // store (the hook closes over it), while this view stays pinned.
    #[cfg(test)]
    {
        view.after_candidate_resolution_for_test =
            state.after_candidate_resolution_for_test.clone();
    }
    run_general_on_view(
        &view,
        &[index.to_owned()],
        request,
        constant_score,
        scoring_enabled,
        started_at,
        None,
    )
}

/// A12.1+A12.2+A12.3+A12.4: dispatch every declared aggregation against
/// the post-filter matched-document set. Returns `None` when no aggs
/// are declared so the response stays shape-compatible with zero-agg
/// callers. L2b: results keep the request order and read field values
/// through the field's mapping (keyword normalizer, date format).
fn compute_aggregations(
    specs: &[(String, AggSpec)],
    matched_documents: &[ScoredDocument],
    subfield_projections: &SubfieldProjections,
    mappings: &BTreeMap<&str, IndexMapping>,
    first_index: Option<&str>,
) -> Result<Option<AggregationResults>, OpenSearchError> {
    if specs.is_empty() {
        return Ok(None);
    }
    let mapping = first_index.and_then(|index| mappings.get(index));
    let no_projections = SubfieldProjections::default();
    let mut out: Vec<(String, AggResult)> = Vec::with_capacity(specs.len());
    for (name, spec) in specs {
        let result = match spec {
            AggSpec::Terms { field, .. } | AggSpec::Cardinality { field } => {
                let views = mappings
                    .iter()
                    .map(|(&index, mapping)| {
                        let projections = if Some(index) == first_index {
                            subfield_projections
                        } else {
                            &no_projections
                        };
                        (
                            index,
                            FieldValueView::new(field, Some(mapping), projections),
                        )
                    })
                    .collect();
                let unmapped = FieldValueView::new(field, None, &no_projections);
                let keys =
                    |scored: &ScoredDocument| document_keys(scored, mappings, &views, &unmapped);
                if let AggSpec::Terms { size, .. } = spec {
                    // Design revision D4: a finalizer refusal stops the
                    // dispatch here; no later aggregation is computed.
                    compute_terms_aggregation(matched_documents, keys, *size)?
                } else {
                    compute_cardinality_aggregation(matched_documents, keys)
                }
            }
            AggSpec::DateHistogram {
                field,
                calendar_interval,
                format,
            } => {
                let view = FieldValueView::new(field, mapping, subfield_projections);
                compute_date_histogram_aggregation(
                    matched_documents,
                    &view,
                    *calendar_interval,
                    format.as_deref(),
                )
            }
            AggSpec::Composite {
                sources,
                size,
                after,
            } => compute_composite_aggregation(
                matched_documents,
                sources,
                *size,
                after.as_ref(),
                subfield_projections,
                mapping,
            ),
        };
        out.push((name.clone(), result));
    }
    Ok(Some(AggregationResults(out)))
}

/// The empty payloads [`compute_aggregations`] returns over zero
/// documents, built without entering any checkpoint: the
/// timeout-partial answer's aggregations when the finalization itself
/// refused (design revision D4 — the cancelled checkpoint must not be
/// re-entered to build them).
fn empty_aggregation_results(specs: &[(String, AggSpec)]) -> Option<AggregationResults> {
    if specs.is_empty() {
        return None;
    }
    Some(AggregationResults(
        specs
            .iter()
            .map(|(name, spec)| {
                let result = match spec {
                    AggSpec::Terms { .. } => empty_terms_result(),
                    AggSpec::Cardinality { .. } => AggResult::Value {
                        value: Value::from(0_u64),
                    },
                    AggSpec::DateHistogram { .. } => AggResult::Buckets {
                        buckets: Vec::new(),
                    },
                    AggSpec::Composite { .. } => AggResult::Composite {
                        after_key: None,
                        buckets: Vec::new(),
                    },
                };
                (name.clone(), result)
            })
            .collect(),
    ))
}

/// L2b: how an aggregation / sort reads one field of a matched document,
/// resolved once per request against the index mapping.
///
/// ES reads doc values, which hold the value AFTER the field's
/// normalizer for a `keyword` (so a `terms` key on
/// `DEPARTEMENT_NAISSANCE` with `normalizer: norm` is `"2a"`, not `"2A"`)
/// and the epoch-millis long for a `date`. Surch reads the stored
/// sub-field projection when there is one (already normalised at write
/// time), otherwise `_source` through the legacy `.raw` alias, then
/// applies the keyword normalizer of the resolved field.
struct FieldValueView<'a> {
    field: &'a str,
    projections: &'a SubfieldProjections,
    normalizer: Option<ResolvedAnalyzer>,
    /// `ignore_above` of the resolved `keyword` field: a longer value has
    /// no doc value in ES, so it is not read from `_source` either.
    ignore_above: Option<i32>,
    field_type: Option<FieldType>,
    unmapped: bool,
    /// Declared `format` of a `date` field (ES default
    /// `strict_date_optional_time||epoch_millis` when absent).
    date_format: Option<String>,
}

impl<'a> FieldValueView<'a> {
    fn new(
        field: &'a str,
        mapping: Option<&IndexMapping>,
        projections: &'a SubfieldProjections,
    ) -> Self {
        let resolved = mapping.and_then(|m| m.resolve_field(field));
        let normalizer = mapping.and_then(|m| keyword_normalizer(m, field));
        Self {
            field,
            projections,
            normalizer,
            ignore_above: mapping.and_then(|m| keyword_ignore_above(m, field)),
            field_type: resolved.map(|f| f.field_type),
            unmapped: resolved.is_none(),
            date_format: resolved.and_then(|f| f.date_format().map(str::to_owned)),
        }
    }

    /// The document's value for the field, as ES doc values expose it for
    /// keyword fields (normalised), else the `_source` JSON value.
    fn value(&self, scored: &ScoredDocument) -> Option<Value> {
        self.value_from(&scored.doc.source, &scored.doc.id)
    }

    /// [`Self::value`] over a bare `(source, public id)` pair, for the
    /// streaming collector (terms429 lot 3), whose documents never
    /// become [`ScoredDocument`]s. The public id is consulted only for
    /// a stored sub-field projection lookup.
    fn value_from(&self, source: &Value, public_id: &str) -> Option<Value> {
        if self.projections.is_stored_subfield(self.field) {
            return self.projections.value(self.field, public_id);
        }
        let raw = lookup_sort_value(source, self.field)?;
        if let Some(kind) = self.field_type.filter(|kind| kind.is_integer()) {
            return integer_read_value(raw, kind, true);
        }
        let kept;
        let raw = match self.ignore_above {
            Some(limit) => {
                kept = drop_ignored_values(raw, limit)?;
                &kept
            }
            None => raw,
        };
        Some(match &self.normalizer {
            Some(analyzer) => match raw {
                Value::Array(items) => Value::Array(
                    items
                        .iter()
                        .map(|item| normalize_sort_value(item, analyzer))
                        .collect(),
                ),
                other => normalize_sort_value(other, analyzer),
            },
            None => raw.clone(),
        })
    }

    /// The format date values of this field are parsed and printed with:
    /// the declared format of a `date` field, ES's default date format for
    /// a `date` field without one. A field that is not mapped as `date`
    /// (ES rejects `date_histogram` on it) keeps Surch's legacy reading of
    /// `YYYYMMDD` keyword dates.
    fn date_format_or_default(&self) -> &str {
        match (self.field_type, self.date_format.as_deref()) {
            (Some(FieldType::Date), Some(format)) => format,
            (Some(FieldType::Date), None) => crate::es_json::ES_DEFAULT_DATE_FORMAT,
            _ => "yyyyMMdd",
        }
    }
}

/// Read the mapped integer value. Aggregations retain refused inputs as
/// bucket keys, while numerical readers treat them as missing.
fn integer_read_value(raw: &Value, kind: FieldType, keep_refused: bool) -> Option<Value> {
    if let Value::Array(items) = raw {
        let mut kept = Vec::new();
        for item in items {
            match integer_read_value(item, kind, keep_refused) {
                Some(Value::Array(items)) => kept.extend(items),
                Some(value) => kept.push(value),
                None => {}
            }
        }
        return (!kept.is_empty()).then_some(Value::Array(kept));
    }
    match crate::state::doc_values::coerce_integer_value(kind, raw) {
        CoercedInteger::Value(value) => Some(Value::from(value)),
        CoercedInteger::Refused if keep_refused => Some(raw.clone()),
        CoercedInteger::Absent | CoercedInteger::Refused => None,
    }
}

fn mapped_integer_type(mapping: Option<&IndexMapping>, field: &str) -> Option<FieldType> {
    mapping?
        .resolve_field(field)
        .map(|field| field.field_type)
        .filter(|kind| kind.is_integer())
}

fn integer_sort_key(
    source: &Value,
    field: &str,
    kind: FieldType,
    clause: &SortClause,
) -> Option<Value> {
    let value = integer_read_value(lookup_sort_value(source, field)?, kind, false)?;
    reduce_sort_key(&value, clause)
}

/// L2b: the normalizer of a `keyword` field (top-level or multi-field
/// sub-field) when it declares one.
fn keyword_normalizer(mapping: &IndexMapping, path: &str) -> Option<ResolvedAnalyzer> {
    let field = mapping.resolve_field(path)?;
    if field.field_type != FieldType::Keyword {
        return None;
    }
    field.normalizer_name()?;
    Some(field.index_analyzer(mapping.analysis()))
}

/// The `ignore_above` of a `keyword` field (top-level or multi-field
/// sub-field) when it declares one.
fn keyword_ignore_above(mapping: &IndexMapping, path: &str) -> Option<i32> {
    let field = mapping.resolve_field(path)?;
    if field.field_type != FieldType::Keyword {
        return None;
    }
    field.ignore_above
}

/// The doc values a `keyword` field with `ignore_above: limit` holds for
/// the `_source` value `raw`: every scalar longer than the limit is
/// dropped (ES `KeywordFieldMapper.java:988` never indexes it). `None` when
/// nothing is left, i.e. the document has no value for the field.
fn drop_ignored_values(raw: &Value, limit: i32) -> Option<Value> {
    let ignored = |item: &Value| match item {
        Value::String(text) => exceeds_ignore_above(text, limit),
        Value::Number(number) => exceeds_ignore_above(&number.to_string(), limit),
        Value::Bool(flag) => exceeds_ignore_above(&flag.to_string(), limit),
        _ => false,
    };
    match raw {
        Value::Array(items) => {
            let kept: Vec<Value> = items
                .iter()
                .filter(|item| !ignored(item))
                .cloned()
                .collect();
            (!kept.is_empty() || items.is_empty()).then_some(Value::Array(kept))
        }
        other => (!ignored(other)).then(|| other.clone()),
    }
}

/// Resolve the distinct keys of one document against its own index.
fn document_keys(
    scored: &ScoredDocument,
    mappings: &BTreeMap<&str, IndexMapping>,
    views: &BTreeMap<&str, FieldValueView<'_>>,
    unmapped: &FieldValueView<'_>,
) -> BTreeMap<TermsKey, Value> {
    let index = scored.doc.index.as_str();
    let view = views.get(index).unwrap_or(unmapped);
    document_keys_from(
        &scored.doc.source,
        &scored.doc.id,
        mappings.get(index),
        view,
    )
}

/// [`document_keys`] over a bare `(source, public id)` pair: the
/// streaming collector (terms429 lot 3) feeds it one document at a
/// time. The public id is consulted only through `view`'s stored
/// sub-field projection, which the collector leaves empty (its gate
/// admits only declared doc-values sub-fields, whose keys the
/// `distinct_subfield_values` branch below recomputes from `_source`
/// exactly as the general path does).
fn document_keys_from(
    source: &Value,
    public_id: &str,
    mapping: Option<&IndexMapping>,
    view: &FieldValueView<'_>,
) -> BTreeMap<TermsKey, Value> {
    // Fix2 P1-2: a terms/cardinality agg on a field resolving to
    // `object` has no values — whatever `_source` shape is stored
    // under it (scalar included). The gate is the resolved type of
    // the agg field itself, mirroring `index_terms_for_source`.
    if view.field_type == Some(FieldType::Object) {
        return BTreeMap::new();
    }
    if let Some(values) =
        mapping.and_then(|mapping| distinct_subfield_values(source, view.field, mapping))
    {
        return values
            .into_iter()
            .map(|value| (TermsKey::String(value.clone()), Value::String(value)))
            .collect();
    }

    let mut keys = BTreeMap::new();
    if let Some(value) = view.value_from(source, public_id) {
        let items = match &value {
            Value::Array(items) => items.as_slice(),
            other => std::slice::from_ref(other),
        };
        for item in items.iter().filter(|item| !item.is_null()) {
            let key = TermsKey::from_value(item);
            keys.entry(key).or_insert_with(|| item.clone());
        }
    }
    keys
}

/// Terms429 lot 3 design revision (D3/D4/D5): phase windows inside the
/// `terms` finalization, observed by tests to prove a refusal stops the
/// pipeline at the phase that raised it (zero entries at the next phase)
/// and that the sort scratch is sampled from the first comparison.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TermsFinishPhase {
    /// Finalizer entered; its entry checkpoint has not run yet.
    FinishEntered,
    /// Streaming counts reconstruction: entry `i` just inserted.
    RebuiltInserted(usize),
    /// Finalizer vector reconstruction: entry `i` just pushed.
    SortedPushed(usize),
    /// Finalizer sort: comparison `i` (0-based) is about to run.
    SortComparison(usize),
    /// Finalizer sort returned; buckets not built yet.
    AfterSort,
    /// Finalizer result built.
    ResultBuilt,
    /// Doc-values branches: the response is fully assembled (hits
    /// hydration included), counters not yet incremented — the last
    /// checkpoint arbitrates right after this phase.
    LastTermsPostSort,
    /// Streaming walk: the pre-validation checkpoint constated a
    /// query timeout; the walk timeout is recorded and validation
    /// is skipped.
    WalkValidationTimeout,
    /// Streaming walk: the pre-finalization checkpoint is about to
    /// run. Fires only while no walk timeout is recorded.
    PreFinalizationCheckpoint,
}

#[cfg(test)]
pub(crate) type TermsFinishHook = std::sync::Arc<dyn Fn(TermsFinishPhase) + Send + Sync>;

#[cfg(test)]
thread_local! {
    static TERMS_FINISH_HOOK: std::cell::RefCell<Option<TermsFinishHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_terms_finish_hook_for_test(hook: Option<TermsFinishHook>) {
    TERMS_FINISH_HOOK.with(|cell| *cell.borrow_mut() = hook);
}

#[cfg(test)]
pub(crate) fn terms_finish_phase_for_test(phase: TermsFinishPhase) {
    let hook = TERMS_FINISH_HOOK.with(|cell| cell.borrow().clone());
    if let Some(hook) = hook {
        hook(phase);
    }
}

/// A12.1: `terms` aggregation executor. Counts the distinct values of the
/// field over the matched documents and returns the top `size` buckets
/// ordered by `doc_count` desc, key asc (ES default `BucketOrder`
/// `_count desc, _key asc`).
///
/// L2b: the payload carries `doc_count_error_upper_bound` (0: one shard,
/// every term counted exactly) and `sum_other_doc_count` (the doc counts
/// of the terms beyond `size`), as ES 8.6.1 `InternalMappedTerms` emits
/// them for a single-shard index.
///
/// Behaviour notes:
/// - `null` and missing values are skipped,
/// - array-valued fields contribute one increment per distinct key,
/// - `size = 0` returns an empty bucket list (ES rejects it with 400).
fn compute_terms_aggregation(
    matched_documents: &[ScoredDocument],
    document_keys: impl Fn(&ScoredDocument) -> BTreeMap<TermsKey, Value>,
    size: usize,
) -> Result<AggResult, OpenSearchError> {
    let mut counts: BTreeMap<TermsKey, (Value, u64)> = BTreeMap::new();
    for scored in matched_documents
        .iter()
        .take_while(Stage::Aggregation.continuing())
    {
        for (key, value) in document_keys(scored) {
            counts.entry(key).or_insert((value, 0)).1 += 1;
        }
    }
    // Design revision D4: a refusal raised by the finalization
    // propagates — the counting truncation above is arbitrated by the
    // finalizer's own checkpoints, never presented as a complete count.
    finish_terms_aggregation(counts, size).map_err(OpenSearchError::from)
}

/// A12.1 / L1c: the `terms` payload from the per-key counts (shared by the
/// `_source` path above and the doc-values path).
///
/// Design revision D3/D4: every checkpoint here propagates. The vector
/// reconstruction polls per entry from `i = 0`; the stable sort samples
/// the heap high-water mark at comparisons 0, 1024, 2048… (Rust 1.96
/// allocates the sort scratch before the first comparison, so sampling
/// from comparison 0 observes every sort that compares at all); the
/// checkpoint right after the sort arbitrates on the sampled peak
/// (`peak > limit` refuses, `peak == limit` is admissible) before any
/// bucket is built, and a last check after the result is built keeps a
/// refusal raised by the final allocation from escaping as success.
fn finish_terms_aggregation(
    counts: BTreeMap<TermsKey, (Value, u64)>,
    size: usize,
) -> Result<AggResult, CancelCause> {
    #[cfg(test)]
    terms_finish_phase_for_test(TermsFinishPhase::FinishEntered);
    Stage::Aggregation.check()?;
    let mut sorted: Vec<(TermsKey, Value, u64)> = Vec::with_capacity(counts.len());
    for (i, (key, (value, count))) in counts.into_iter().enumerate() {
        sorted.push((key, value, count));
        #[cfg(test)]
        terms_finish_phase_for_test(TermsFinishPhase::SortedPushed(i));
        Stage::Aggregation.at(i)?;
    }
    Stage::Aggregation.check()?;
    let mut comparisons = 0_usize;
    sorted.sort_by(|left, right| {
        #[cfg(test)]
        terms_finish_phase_for_test(TermsFinishPhase::SortComparison(comparisons));
        if comparisons & 1023 == 0 {
            ExecutionContext::sample_active_memory();
        }
        comparisons += 1;
        right.2.cmp(&left.2).then_with(|| left.0.cmp(&right.0))
    });
    #[cfg(test)]
    terms_finish_phase_for_test(TermsFinishPhase::AfterSort);
    Stage::Aggregation.check()?;

    let total: u64 = sorted.iter().map(|(_, _, count)| *count).sum();
    let buckets: Vec<AggBucket> = sorted
        .into_iter()
        .take(size)
        .map(|(_, key, doc_count)| AggBucket {
            key_as_string: None,
            key,
            doc_count,
        })
        .collect();
    let returned: u64 = buckets.iter().map(|bucket| bucket.doc_count).sum();
    let result = AggResult::Terms {
        doc_count_error_upper_bound: 0,
        sum_other_doc_count: total - returned,
        buckets,
    };
    #[cfg(test)]
    terms_finish_phase_for_test(TermsFinishPhase::ResultBuilt);
    Stage::Aggregation.check()?;
    Ok(result)
}

/// The empty `terms` payload (no buckets): the timeout-partial answer
/// of a finalization that itself refused (design revision D4).
fn empty_terms_result() -> AggResult {
    AggResult::Terms {
        doc_count_error_upper_bound: 0,
        sum_other_doc_count: 0,
        buckets: Vec::new(),
    }
}

/// A12.2: `date_histogram` aggregation executor, ES 8.6.1 semantics:
///
/// - each value is read as a date (field format, or epoch millis for a
///   JSON number) and rounded down to the calendar interval in UTC;
/// - `key` is the bucket start in epoch milliseconds (a JSON integer),
///   `key_as_string` that instant printed with the request `format`, else
///   the field's format (a `date` field never uses the RAW format, so
///   `key_as_string` is always written: `InternalDateHistogram.Bucket.
///   toXContent`, InternalDateHistogram.java:119-134);
/// - `min_doc_count` defaults to 0, so empty buckets fill every gap
///   between the first and the last non-empty bucket
///   (`InternalDateHistogram.addEmptyBuckets`); no bucket at all when no
///   document has a value.
fn compute_date_histogram_aggregation(
    matched_documents: &[ScoredDocument],
    view: &FieldValueView<'_>,
    calendar_interval: CalendarInterval,
    format: Option<&str>,
) -> AggResult {
    let field_format = view.date_format_or_default().to_owned();
    let mut counts: BTreeMap<i64, u64> = BTreeMap::new();
    for scored in matched_documents
        .iter()
        .take_while(Stage::Aggregation.continuing())
    {
        let Some(value) = view.value(scored) else {
            continue;
        };
        let mut record = |item: &Value| {
            if let Some(days) = date_value_epoch_days(item, &field_format) {
                *counts
                    .entry(round_days_to_interval(days, calendar_interval))
                    .or_insert(0) += 1;
            }
        };
        match &value {
            Value::Array(items) => items.iter().for_each(&mut record),
            other => record(other),
        }
    }
    finish_date_histogram_aggregation(&counts, calendar_interval, format.unwrap_or(&field_format))
}

/// A12.2 / L1c: the `date_histogram` payload from the per-bucket counts
/// (bucket start in days since the epoch), shared by the `_source` and the
/// doc-values paths.
fn finish_date_histogram_aggregation(
    counts: &BTreeMap<i64, u64>,
    calendar_interval: CalendarInterval,
    print_format: &str,
) -> AggResult {
    let mut buckets = Vec::with_capacity(counts.len());
    if let (Some(&first), Some(&last)) = (counts.keys().next(), counts.keys().next_back()) {
        let mut day = first;
        while day <= last {
            if Stage::Aggregation.at(buckets.len()).is_err() {
                break;
            }
            let millis = day * MILLIS_PER_DAY;
            buckets.push(AggBucket {
                key_as_string: Some(crate::es_json::format_es_date(millis, print_format)),
                key: Value::from(millis),
                doc_count: counts.get(&day).copied().unwrap_or(0),
            });
            day = next_interval_start(day, calendar_interval);
        }
    }
    AggResult::Buckets { buckets }
}

const MILLIS_PER_DAY: i64 = 86_400_000;

/// L2b: a date value as days since 1970-01-01 (UTC). A JSON number is
/// epoch milliseconds; a string is parsed with each `||` alternative of
/// the field `format` (ES `DateFormatter` tries them in order). A bare
/// 8-digit string falls back to `yyyyMMdd` (legacy keyword-typed date
/// fields of the matchID fixtures).
fn date_value_epoch_days(value: &Value, field_format: &str) -> Option<i64> {
    match value {
        Value::Number(number) => {
            let millis = number
                .as_i64()
                .or_else(|| number.as_f64().map(|f| f as i64))?;
            Some(millis.div_euclid(MILLIS_PER_DAY))
        }
        Value::String(text) => {
            let text = text.trim();
            field_format
                .split("||")
                .find_map(|format| crate::es_json::parse_es_date_days(text, format.trim()))
                .or_else(|| crate::es_json::parse_es_date_days(text, "yyyyMMdd"))
        }
        _ => None,
    }
}

/// A12.2: round a day number down to the start of its calendar interval
/// (UTC; `week` starts on Monday as ES's ISO week rounding).
fn round_days_to_interval(days: i64, interval: CalendarInterval) -> i64 {
    match interval {
        CalendarInterval::Day => days,
        CalendarInterval::Week => days - (days + 3).rem_euclid(7),
        CalendarInterval::Month => {
            let (year, month, _) = crate::es_json::civil_from_days(days);
            crate::es_json::days_from_civil(year, month, 1)
        }
        CalendarInterval::Year => {
            let (year, _, _) = crate::es_json::civil_from_days(days);
            crate::es_json::days_from_civil(year, 1, 1)
        }
    }
}

/// A12.2: the start of the interval following the one starting at `days`.
fn next_interval_start(days: i64, interval: CalendarInterval) -> i64 {
    match interval {
        CalendarInterval::Day => days + 1,
        CalendarInterval::Week => days + 7,
        CalendarInterval::Month => {
            let (year, month, _) = crate::es_json::civil_from_days(days);
            if month == 12 {
                crate::es_json::days_from_civil(year + 1, 1, 1)
            } else {
                crate::es_json::days_from_civil(year, month + 1, 1)
            }
        }
        CalendarInterval::Year => {
            let (year, _, _) = crate::es_json::civil_from_days(days);
            crate::es_json::days_from_civil(year + 1, 1, 1)
        }
    }
}

/// A12.3: `cardinality` aggregation executor. Counts the number of
/// distinct values of the field across the matched-document set. MVP:
/// exact count. ES 8.6.1 uses HyperLogLog++ (`precision_threshold`
/// default 3000): counts below the threshold are exact in practice, above
/// it ES returns an estimate this exact count does not reproduce.
fn compute_cardinality_aggregation(
    matched_documents: &[ScoredDocument],
    document_keys: impl Fn(&ScoredDocument) -> BTreeMap<TermsKey, Value>,
) -> AggResult {
    let mut distinct: BTreeSet<TermsKey> = BTreeSet::new();
    for scored in matched_documents
        .iter()
        .take_while(Stage::Aggregation.continuing())
    {
        distinct.extend(document_keys(scored).into_keys());
    }
    AggResult::Value {
        value: Value::from(distinct.len() as u64),
    }
}

/// L1c: `count` occurrences of `value` (the doc-values path counts each
/// distinct value once with its document count). The first recorded value
/// of a key is the bucket key, as in the per-document path.
fn record_terms_count(counts: &mut BTreeMap<TermsKey, (Value, u64)>, value: &Value, count: u64) {
    if matches!(value, Value::Null) {
        return;
    }
    let key = TermsKey::from_value(value);
    let entry = counts.entry(key).or_insert_with(|| (value.clone(), 0));
    entry.1 += count;
}

/// A12.4: `composite` aggregation executor.
///
/// For each matched document, project the composite key by applying
/// each source's projection (`terms` reads the field value as doc values
/// expose it, `date_histogram` rounds the date down to the requested
/// `calendar_interval`). Documents that miss any source value are
/// dropped (ES `missing_bucket` default `false`). Identical composite
/// keys accumulate `doc_count`. Buckets are sorted source by source,
/// ascending (numbers numerically, dates by instant, strings by bytes).
///
/// L2b: a `date_histogram` source key is the bucket start formatted with
/// the source `format` when one is given, else the epoch-millis long
/// (`InternalComposite.formatObject` with `DocValueFormat.RAW`,
/// InternalComposite.java:494-530). `after` values are parsed back with
/// the same format. `after_key` is set to the key of the last emitted
/// bucket on every non-empty page and omitted on an empty one; keys follow
/// the declared source order.
fn compute_composite_aggregation(
    matched_documents: &[ScoredDocument],
    sources: &[CompositeSource],
    size: usize,
    after: Option<&BTreeMap<String, Value>>,
    subfield_projections: &SubfieldProjections,
    mapping: Option<&IndexMapping>,
) -> AggResult {
    let views: Vec<FieldValueView<'_>> = sources
        .iter()
        .map(|source| {
            let field = match &source.kind {
                CompositeSourceKind::Terms { field } => field,
                CompositeSourceKind::DateHistogram { field, .. } => field,
            };
            FieldValueView::new(field, mapping, subfield_projections)
        })
        .collect();

    // Bounded page: only the `size` smallest composite keys strictly
    // greater than `after` are kept (the BTreeMap holds at most `size`
    // entries; its greatest key is the admission threshold). A key
    // evicted or refused is greater than the threshold, which never
    // grows once the map is full, so it can never enter the page later
    // and every kept key is counted from its first occurrence: the
    // counts are exact with one pass over the documents.
    let after_key_terms = composite_after_terms(sources, &views, after);
    let mut counts: BTreeMap<Vec<TermsKey>, (Vec<Value>, u64)> = BTreeMap::new();
    if size == 0 {
        return finish_composite_aggregation(counts, sources, &views, size, after);
    }
    for scored in matched_documents
        .iter()
        .take_while(Stage::Aggregation.continuing())
    {
        let mut composite_key: Vec<TermsKey> = Vec::with_capacity(sources.len());
        let mut composite_values: Vec<Value> = Vec::with_capacity(sources.len());
        let mut all_present = true;
        for (source, view) in sources.iter().zip(&views) {
            let Some(value) = view.value(scored) else {
                all_present = false;
                break;
            };
            // Array-valued fields: ES expands the cartesian product
            // across array elements per source. The MVP collapses to
            // the first element (matchID only emits composite over
            // scalar keyword / date fields).
            let scalar = match value {
                Value::Array(items) => {
                    match items.into_iter().find(|v| !matches!(v, Value::Null)) {
                        Some(item) => item,
                        None => {
                            all_present = false;
                            break;
                        }
                    }
                }
                Value::Null => {
                    all_present = false;
                    break;
                }
                other => other,
            };
            match &source.kind {
                CompositeSourceKind::Terms { .. } => {
                    composite_key.push(TermsKey::from_value(&scalar));
                    composite_values.push(scalar);
                }
                CompositeSourceKind::DateHistogram {
                    calendar_interval,
                    format,
                    ..
                } => {
                    let field_format = view.date_format_or_default();
                    let Some(days) = date_value_epoch_days(&scalar, field_format) else {
                        all_present = false;
                        break;
                    };
                    let millis = round_days_to_interval(days, *calendar_interval) * MILLIS_PER_DAY;
                    composite_key.push(TermsKey::number(millis as f64));
                    composite_values.push(match format {
                        Some(format) => {
                            Value::String(crate::es_json::format_es_date(millis, format))
                        }
                        None => Value::from(millis),
                    });
                }
            }
        }
        if !all_present {
            continue;
        }
        if let Some(cursor) = &after_key_terms {
            if composite_key.as_slice() <= cursor.as_slice() {
                continue;
            }
        }
        // A key above the full map's greatest key is neither kept nor
        // admittable: refuse it without the tree lookup.
        if counts.len() >= size {
            if let Some((max_key, _)) = counts.last_key_value() {
                if composite_key.as_slice() > max_key.as_slice() {
                    continue;
                }
            }
        }
        if let Some(entry) = counts.get_mut(&composite_key) {
            entry.1 += 1;
            continue;
        }
        if counts.len() < size {
            counts.insert(composite_key, (composite_values, 1));
        } else if let Some((max_key, _)) = counts.last_key_value() {
            if composite_key.as_slice() < max_key.as_slice() {
                counts.pop_last();
                counts.insert(composite_key, (composite_values, 1));
            }
        }
    }
    finish_composite_aggregation(counts, sources, &views, size, after)
}

/// Per composite key (one `TermsKey` per source), the per-source response
/// values and the document count.
type CompositeCounts = BTreeMap<Vec<TermsKey>, (Vec<Value>, u64)>;

/// The `after` cursor as one `TermsKey` per source (strict `>` filter on
/// the composite key). A missing source name lex-compares as JSON `null`.
/// Shared by the `_source` and doc-values composite executors.
fn composite_after_terms(
    sources: &[CompositeSource],
    views: &[FieldValueView<'_>],
    after: Option<&BTreeMap<String, Value>>,
) -> Option<Vec<TermsKey>> {
    after.map(|cursor| {
        sources
            .iter()
            .zip(views)
            .map(|(source, view)| {
                let Some(value) = cursor.get(&source.name) else {
                    return TermsKey::from_value(&Value::Null);
                };
                match &source.kind {
                    CompositeSourceKind::Terms { .. } => TermsKey::from_value(value),
                    CompositeSourceKind::DateHistogram { format, .. } => {
                        let parse_format = format
                            .as_deref()
                            .unwrap_or_else(|| view.date_format_or_default());
                        let millis = match value {
                            Value::Number(number) => number.as_i64(),
                            _ => date_value_epoch_days(value, parse_format)
                                .map(|days| days * MILLIS_PER_DAY),
                        };
                        millis.map_or_else(
                            || TermsKey::from_value(value),
                            |millis| TermsKey::number(millis as f64),
                        )
                    }
                }
            })
            .collect()
    })
}

/// A12.4 / L1c: the `composite` page (`after` cursor, `size`, `after_key`)
/// from the per-key counts, shared by the `_source` and the doc-values
/// paths.
fn finish_composite_aggregation(
    counts: CompositeCounts,
    sources: &[CompositeSource],
    views: &[FieldValueView<'_>],
    size: usize,
    after: Option<&BTreeMap<String, Value>>,
) -> AggResult {
    // Apply `after` as a strict `>` filter on the composite key.
    let after_key_terms = composite_after_terms(sources, views, after);

    let buckets: Vec<AggBucket> = counts
        .into_iter()
        .filter(|(key, _)| match &after_key_terms {
            Some(cursor) => key.as_slice() > cursor.as_slice(),
            None => true,
        })
        .take(size)
        .map(|(_, (values, doc_count))| {
            let mut key_obj = serde_json::Map::new();
            for (source, value) in sources.iter().zip(values) {
                key_obj.insert(source.name.clone(), value);
            }
            AggBucket {
                key_as_string: None,
                key: Value::Object(key_obj),
                doc_count,
            }
        })
        .collect();

    // Elasticsearch emits `after_key` (the last bucket key) on EVERY
    // non-empty page and omits it only once a page comes back empty.
    // Clients such as matchID deces-backend page until `buckets` is
    // empty and re-send `after_key`; omitting it on the last non-empty
    // page makes them restart from page 1 forever.
    let after_key = buckets.last().and_then(|bucket| match &bucket.key {
        Value::Object(map) => Some(map.clone()),
        _ => None,
    });

    AggResult::Composite { after_key, buckets }
}

/// A12.1: dedup / order key for `terms`, `cardinality` and `composite`.
/// We cannot hash a `serde_json::Value` directly (NaN poisons `Number`
/// equality), so we project to a totally ordered shape. L2b: numbers
/// compare numerically (ES sorts long / double keys by value; the former
/// decimal-string key put `100` before `65`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum TermsKey {
    Bool(bool),
    Number(OrderedNumber),
    String(String),
    Other(String),
}

/// A JSON number ordered by value (`f64::total_cmp`).
#[derive(Clone, Copy, Debug)]
struct OrderedNumber(f64);

impl PartialEq for OrderedNumber {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0).is_eq()
    }
}

impl Eq for OrderedNumber {}

impl PartialOrd for OrderedNumber {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedNumber {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

impl TermsKey {
    fn number(value: f64) -> Self {
        TermsKey::Number(OrderedNumber(value))
    }

    fn from_value(value: &Value) -> Self {
        match value {
            Value::Bool(b) => TermsKey::Bool(*b),
            Value::Number(n) => match n.as_f64() {
                Some(value) => TermsKey::number(value),
                None => TermsKey::Other(n.to_string()),
            },
            Value::String(s) => TermsKey::String(s.clone()),
            other => TermsKey::Other(other.to_string()),
        }
    }
}

/// L2b: largest `from + size` the sorted `match_all` walk serves; larger
/// windows take the general path.
const SORTED_TOP_MAX_WINDOW: usize = 1_000;

/// L2b: the deces-backend `/version` shape — no `query` (or a root
/// `match_all`), a sort made only of `keyword` fields (`[{SOURCE: desc},
/// {"DATE_DECES.raw": desc}]`), a small window — served by walking each
/// sort field's term dictionary in sort order and intersecting postings,
/// instead of hydrating and sorting every document (29 M on matchID).
///
/// Same result as the general path and as ES: hits in sort order, ties on
/// ascending internal id (Lucene doc id), a document without a value for a
/// clause sorts after every document with one (`missing: _last`), sort
/// values are the keyword terms (normalised by the field normalizer, `null`
/// when missing), `_score` and `max_score` are `null` (field sort, no
/// `track_scores`). Returns `None` (general path) for any other shape, or
/// when fewer than `from + size` documents carry the first sort field.
fn run_sorted_match_all_top(
    state: &AppState,
    indices: &[String],
    request: &SearchRequest,
    started_at: Instant,
) -> Result<Option<SearchResponse>, OpenSearchError> {
    #[cfg(test)]
    if SORTED_MATCH_ALL_TOP_DISABLED.with(std::cell::Cell::get) {
        return Ok(refuse(FallbackReason::TestDisabled));
    }
    if indices.len() != 1 {
        return Ok(refuse(FallbackReason::MultipleIndices));
    }
    if is_default_score_sort(&request.sort) {
        return Ok(refuse(FallbackReason::ScoreSort));
    }
    if request.highlight.is_some() {
        return Ok(refuse(FallbackReason::Highlight));
    }
    if request.min_score.is_some() {
        return Ok(refuse(FallbackReason::MinScore));
    }
    match request.query.as_ref() {
        None | Some(SearchQuery::MatchAll { .. }) => {}
        Some(_) => return Ok(refuse(FallbackReason::UnsupportedShape)),
    }
    let index = &indices[0];
    let Some(mapping) = state.index_mapping(index) else {
        return Ok(refuse(FallbackReason::SortFieldUnsupported));
    };
    for clause in &request.sort {
        let Some(resolved) = mapping.resolve_field(&clause.field) else {
            return Ok(refuse(FallbackReason::SortFieldUnsupported));
        };
        if clause.field == "_score" || resolved.field_type != FieldType::Keyword {
            return Ok(refuse(FallbackReason::SortFieldUnsupported));
        }
        // CPU Lot 3a: the walk emits a document after every document that
        // has a term, and orders a multi-valued field by its ascending
        // term (`mode: min`). Any other `missing` or `mode` is the
        // keyword-sort path's or the reference path's job.
        if clause.missing != SortMissing::Last || clause.mode.is_some() {
            return Ok(refuse(FallbackReason::SortOptionUnsupported));
        }
    }
    let Ok(from) = usize::try_from(request.from.unwrap_or(0)) else {
        return Ok(refuse(FallbackReason::WindowTooLarge));
    };
    let Ok(size) = usize::try_from(request.size.unwrap_or(10)) else {
        return Ok(refuse(FallbackReason::WindowTooLarge));
    };
    let Some(window) = from.checked_add(size) else {
        return Ok(refuse(FallbackReason::WindowTooLarge));
    };
    if window > SORTED_TOP_MAX_WINDOW {
        return Ok(refuse(FallbackReason::WindowTooLarge));
    }

    let mut walk = SortedTermWalk {
        state,
        index,
        clauses: &request.sort,
        terms: Vec::with_capacity(request.sort.len()),
        window,
        prefix: Vec::with_capacity(request.sort.len()),
        out: Vec::with_capacity(window),
        read_error: None,
    };
    for clause in &request.sort {
        let mut terms = Vec::new();
        state.documents_for_term_scan_internal(
            index,
            &clause.field,
            std::ops::Bound::Unbounded,
            std::ops::Bound::Unbounded,
            &mut |term| {
                terms.push(term.to_owned());
                Some(false)
            },
            None,
        );
        walk.terms.push(terms);
    }
    if window > 0 {
        let descended = walk.descend(0, None);
        // P0-1: a failed postings read mid-walk is the explicit 500,
        // never a window built on an empty posting list.
        if let Some(error) = walk.read_error {
            return Err(error);
        }
        if descended.is_none() {
            return Ok(refuse(FallbackReason::UnsupportedShape));
        }
    }

    // `match_all` (or no query) scores every document the same constant
    // (`MatchAllDocsQuery` + `ConstantScoreScorer`), so a `track_scores`
    // request is answered without scoring anything: hits and `max_score`
    // carry that constant.
    let tracked_score = request.track_scores == Some(true);
    let constant_score = match request.query.as_ref() {
        Some(query) => constant_match_all_score(query).unwrap_or(1.0),
        None => 1.0,
    };
    let hits: Vec<Value> = walk
        .out
        .into_iter()
        .skip(from)
        .take(size)
        .map(|(document, values)| {
            let mut hit = build_hit(
                &document,
                request.source.as_ref(),
                tracked_score.then_some(constant_score),
                None,
                None,
            );
            append_sort_values(&mut hit, values);
            hit
        })
        .collect();
    let total = state.document_count(index);
    let total_summary = resolve_total_hits(total, request.track_total_hits.as_ref());
    let max_score = tracked_max_score(request, hits.iter().map(|_| constant_score));
    let mut response = build_search_response_with_total(
        hits,
        total_summary,
        started_at.elapsed().as_millis() as u64,
    );
    response.hits.max_score = max_score;
    Ok(Some(response))
}

/// State of [`run_sorted_match_all_top`]'s depth-first term walk.
struct SortedTermWalk<'a> {
    state: &'a AppState,
    index: &'a str,
    clauses: &'a [SortClause],
    /// Terms of each sort field, ascending bytes (FST order).
    terms: Vec<Vec<String>>,
    window: usize,
    /// Sort values of the enclosing levels.
    prefix: Vec<Value>,
    out: Vec<(StoredDocument, Vec<Value>)>,
    /// P0-1: the first failed postings read of the walk, if any.
    read_error: Option<OpenSearchError>,
}

impl SortedTermWalk<'_> {
    /// Emit, in sort order, the documents of `candidates` (every document
    /// when `None`) at sort level `level`. `None` = decline.
    fn descend(&mut self, level: usize, candidates: Option<&[u32]>) -> Option<()> {
        let Some(mut rest) = candidates.filter(|_| level == self.clauses.len()) else {
            return self.descend_terms(level, candidates);
        };
        // Leaf: every candidate shares the full sort key; ascending
        // internal id breaks the tie. Deleted ids hydrate to nothing, so
        // hydrate at most the missing count per round.
        while !rest.is_empty() && self.out.len() < self.window {
            let need = self.window - self.out.len();
            let (batch, tail) = rest.split_at(need.min(rest.len()));
            for (_, document) in self.state.documents_with_internal_ids(self.index, batch) {
                self.out.push((document, self.prefix.clone()));
            }
            rest = tail;
        }
        Some(())
    }

    fn descend_terms(&mut self, level: usize, candidates: Option<&[u32]>) -> Option<()> {
        let clause = &self.clauses[level];
        let count = self.terms[level].len();
        let mut with_value: Vec<u32> = Vec::new();
        for step in 0..count {
            Stage::Scoring.at(step).ok()?;
            let position = match clause.order {
                SortOrder::Asc => step,
                SortOrder::Desc => count - 1 - step,
            };
            let term = self.terms[level][position].clone();
            let postings = match self.state.documents_for_term_internal_checked(
                self.index,
                &clause.field,
                &term,
            ) {
                Ok(postings) => postings,
                Err(error) => {
                    self.read_error =
                        Some(term_read_error(self.index, &clause.field, &term, error));
                    return None;
                }
            };
            let matched = match candidates {
                None => postings,
                Some(candidates) => intersect_sorted_ids(candidates, &postings),
            };
            if matched.is_empty() {
                continue;
            }
            if candidates.is_some() {
                with_value.extend_from_slice(&matched);
            }
            self.prefix.push(Value::String(term));
            let result = self.descend(level + 1, Some(&matched));
            self.prefix.pop();
            result?;
            if self.out.len() >= self.window {
                return Some(());
            }
        }
        // Documents without a value for this clause sort last. At the top
        // level every live document carrying the field has been emitted
        // (the walk is exhausted below the window): done when that is every
        // live document, otherwise "live documents minus the term union" is
        // not worth computing here — decline to the general path.
        let Some(candidates) = candidates else {
            let emitted = self.out.len() as u64;
            return (emitted == self.state.document_count(self.index)).then_some(());
        };
        with_value.sort_unstable();
        let missing: Vec<u32> = candidates
            .iter()
            .copied()
            .filter(|id| with_value.binary_search(id).is_err())
            .collect();
        if missing.is_empty() {
            return Some(());
        }
        self.prefix.push(Value::Null);
        let result = self.descend(level + 1, Some(&missing));
        self.prefix.pop();
        result
    }
}

/// Intersection of two ascending doc-id lists.
fn intersect_sorted_ids(left: &[u32], right: &[u32]) -> Vec<u32> {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < left.len() && j < right.len() {
        match left[i].cmp(&right[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(left[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out
}

fn run_topk_search(
    state: &AppState,
    indices: &[String],
    request: &SearchRequest,
    scoring_enabled: bool,
    started_at: Instant,
) -> Result<Option<SearchResponse>, OpenSearchError> {
    if indices.len() != 1 {
        return Ok(refuse(FallbackReason::MultipleIndices));
    }
    if !is_default_score_sort(&request.sort) {
        return Ok(refuse(FallbackReason::NonScoreSort));
    }
    if request.highlight.is_some() {
        return Ok(refuse(FallbackReason::Highlight));
    }
    // min_score requires scoring every candidate to know the post-filter
    // total; the top-K shortcut can't deliver that cheaply, so we hand
    // off to the full-scan path.
    if request.min_score.is_some() {
        return Ok(refuse(FallbackReason::MinScore));
    }
    let Some(query) = request.query.as_ref() else {
        return Ok(refuse(FallbackReason::MissingQuery));
    };

    // `match_all` is a non-scoring query whose result set is the whole
    // index in stable order — no candidate resolution, no scoring loop,
    // no full-corpus sort. The general `run_search` path used to clone
    // every `_source` to compute a 5 000-entry `Vec<ScoredDocument>` and
    // then `paginate_hits` would discard all but the requested K, which
    // dominated the bench wall clock (~7 ms on 5 k docs). Short-circuit
    // here so we only clone the `from..from+size` window.
    if let SearchQuery::MatchAll { .. } = query {
        return Ok(Some(run_topk_match_all(
            state,
            &indices[0],
            request,
            scoring_enabled,
            constant_match_all_score(query).unwrap_or(1.0),
            started_at,
        )));
    }

    if !scoring_enabled {
        return Ok(refuse(FallbackReason::ScoringDisabled));
    }
    if !matches!(
        query,
        SearchQuery::Match { .. } | SearchQuery::MultiMatch { .. }
    ) {
        return Ok(refuse(FallbackReason::UnsupportedShape));
    }

    let from = usize::try_from(request.from.unwrap_or(0)).unwrap_or(usize::MAX);
    let size = usize::try_from(request.size.unwrap_or(10)).unwrap_or(usize::MAX);
    let limit = requested_hit_window_limit(from, size);

    let Some((scored, total)) = topk_scored_documents(state, &indices[0], query, limit)? else {
        return Ok(refuse(FallbackReason::CandidatesUnresolved));
    };

    let max_score = compute_max_score(&scored, scoring_enabled);
    let hits = scored
        .iter()
        .skip(from)
        .take(size)
        .map(|doc| {
            build_hit(
                &doc.doc,
                request.source.as_ref(),
                scoring_enabled.then_some(doc.score),
                request.highlight.as_ref(),
                request.query.as_ref(),
            )
        })
        .collect::<Vec<_>>();
    let total_summary = resolve_total_hits(total, request.track_total_hits.as_ref());

    let mut response = build_search_response_with_total(
        hits,
        total_summary,
        started_at.elapsed().as_millis() as u64,
    );
    response.hits.max_score = max_score;
    Ok(Some(response))
}

fn is_default_score_sort(sort: &[SortClause]) -> bool {
    sort.is_empty()
        || (sort.len() == 1 && sort[0].field == "_score" && sort[0].order == SortOrder::Desc)
}

/// Whether a field-sorted request reports its scores (CPU Lot 3a): ES
/// computes none for a field sort, so `_score` is written only when a
/// `_score` clause is part of the sort or the request sets
/// `track_scores: true` (`SearchPhaseController.java:384-392, 421-428`).
fn reports_field_sort_score(request: &SearchRequest) -> bool {
    request.track_scores == Some(true) || request.sort.iter().any(|clause| clause.field == "_score")
}

/// `max_score` of a field-sorted answer whose scores are tracked: the best
/// score of the page it returned, the rule
/// `docs/wp-d-matchid/l2b-response-shapes.md` already applies to a scroll
/// page. `None` when nothing is tracked — ES leaves `max_score` `NaN` ->
/// `null` for a field sort without `track_scores`
/// (TopDocsCollectorContext.java:278-292).
fn tracked_max_score(request: &SearchRequest, page: impl Iterator<Item = f64>) -> Option<f64> {
    if request.track_scores != Some(true) || is_default_score_sort(&request.sort) {
        return None;
    }
    page.reduce(|best, score| if score > best { score } else { best })
}

/// What a request asks the scorer for (CPU Lot 3b), decided once per
/// request so every path agrees on who reads the score:
///
/// - [`ScoreDemand::RequiredForSelection`]: the score decides which
///   documents are returned or in what order — a score sort, a `_score`
///   clause among the sort clauses, or `min_score` (ES drops the documents
///   below it before the sort, so every candidate is scored).
/// - [`ScoreDemand::Returned`]: nobody selects on the score, but the
///   returned hits report it (`track_scores: true` on a field sort). Only
///   the page is scored.
/// - [`ScoreDemand::None`]: a field sort with no consumer at all. No
///   scorer is prepared, no score buffer is filled, and `_score` /
///   `max_score` stay `null` (ES's shape, `TopDocsCollectorContext.java:
///   278-292`).
///
/// A new consumer of the score MUST be added here; a consumer this
/// decision does not know about would silently read a score that was
/// never computed. Unsupported consumers are rejected by the parser
/// before any scoring path is selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScoreDemand {
    None,
    Returned,
    RequiredForSelection,
}

fn score_demand(request: &SearchRequest) -> ScoreDemand {
    if is_default_score_sort(&request.sort) {
        return ScoreDemand::RequiredForSelection;
    }
    if request.min_score.is_some() || request.sort.iter().any(|clause| clause.field == "_score") {
        return ScoreDemand::RequiredForSelection;
    }
    if request.track_scores == Some(true) {
        return ScoreDemand::Returned;
    }
    ScoreDemand::None
}

/// The score of every id, aligned with `ids` (ascending internal id).
/// `None` when the reader cannot answer for this request — the caller
/// declines to the reference path, which reads the index once and scores
/// everything.
fn score_internal_ids(
    state: &AppState,
    index: &str,
    query: &SearchQuery,
    ctx: &CandidateCtx<'_>,
    snapshot: Option<ScoringPostingsSnapshot>,
    ids: &[u32],
) -> Result<Option<Vec<f64>>, OpenSearchError> {
    if ids.is_empty() {
        return Ok(Some(Vec::new()));
    }
    state.with_search_reader(
        index,
        |reader| -> Result<Option<Vec<f64>>, OpenSearchError> {
            let Some(reader) = reader else {
                return Ok(None);
            };
            // P1-4: a failed exact-prefix read propagates as the 500.
            let mut scoring_context = SearchScoringContext::new_prepared(
                &reader,
                query,
                Some(&ctx.fuzzy_expansions.borrow()),
                Some(&ctx.exact_prefix_terms.borrow()),
                snapshot.is_some_and(|before| reader.scoring_postings_snapshot() == Some(before)),
            )?;
            // Link lot 2 (review F3): `ctx` and the reader each read the
            // mapping; decline unless every prefix `ctx` declared exact is
            // scorable here.
            if !scoring_context.holds_exact_prefixes(query, ctx) {
                return Ok(None);
            }
            scoring_context.prepare_batch(query, ids);
            let mut scores = Vec::with_capacity(ids.len());
            for (slot, &id) in ids.iter().enumerate() {
                scoring_context.set_batch_slot(ids, slot)?;
                #[cfg(test)]
                count_scored_document();
                scores.push(score_for_query(query, id, &scoring_context, None)?);
            }
            Ok(Some(scores))
        },
    )
}

/// Score the page a [`ScoreDemand::Returned`] request returns, under the
/// `Scoring` phase. `constant` short-circuits a `match_every_document`
/// query, whose score every document shares. `false` when the reader
/// cannot answer: the caller declines to the reference path.
fn score_page(
    state: &AppState,
    index: &str,
    query: Option<&SearchQuery>,
    constant: Option<f64>,
    ctx: &CandidateCtx<'_>,
    snapshot: Option<ScoringPostingsSnapshot>,
    page: &mut [FieldSortRanked],
) -> Result<bool, OpenSearchError> {
    if page.is_empty() {
        return Ok(true);
    }
    let _scoring = PhaseTimer::start(Phase::Scoring);
    if let Some(constant) = constant {
        for ranked in page.iter_mut() {
            ranked.score = constant;
        }
        return Ok(true);
    }
    let Some(query) = query else {
        return Ok(false);
    };
    if !is_scoring_query(query) || scoring_needs_source(query, ctx) {
        return Ok(false);
    }
    let ids: Vec<u32> = page.iter().map(|ranked| ranked.id).collect();
    let Some(scores) = score_internal_ids(state, index, query, ctx, snapshot, &ids)? else {
        return Ok(false);
    };
    for (ranked, score) in page.iter_mut().zip(scores) {
        ranked.score = score;
    }
    Ok(true)
}

/// Whether scoring `query` reads `_source` — only a `function_score` with
/// non-empty `functions` does (they evaluate against field values). BM25
/// (match/term/multi_match/bool/empty-`function_score`) scores from the term
/// stats in the scoring context, so scoring can run from internal doc-ids
/// WITHOUT hydrating the candidate's `_source`.
fn scoring_needs_source(query: &SearchQuery, ctx: &CandidateCtx<'_>) -> bool {
    clause_needs_source(query, true, ctx) != SourceNeed::No
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SourceNeed {
    No,
    TieBreakOnly,
    Yes,
}

impl From<bool> for SourceNeed {
    fn from(needs_source: bool) -> Self {
        if needs_source {
            Self::Yes
        } else {
            Self::No
        }
    }
}

/// L7: whether scoring `query` at a position that is (`required`) or is not
/// known to match needs `_source`: scoring functions read field values, and a
/// clause the term statistics cannot evaluate (constant-score `prefix`,
/// `range`, geo, `exists`, ..., or a phrase) must be checked with
/// `query_matches` when its match status is not implied by the candidate set
/// (`should`, or anything under a `should`).
fn clause_needs_source(query: &SearchQuery, required: bool, ctx: &CandidateCtx<'_>) -> SourceNeed {
    match query {
        SearchQuery::FunctionScore {
            inner, functions, ..
        } if functions.is_empty() => clause_needs_source(inner, required, ctx),
        SearchQuery::FunctionScore { .. } => SourceNeed::Yes,
        SearchQuery::Bool {
            must,
            filter,
            must_not,
            should,
            minimum_should_match,
            ..
        } => {
            let has_required = !must.is_empty() || !filter.is_empty();
            let effective_msm = if !has_required && *minimum_should_match == 0 {
                1
            } else {
                *minimum_should_match as usize
            };
            let should_required = required && !should.is_empty() && effective_msm == should.len();
            let clauses = must
                .iter()
                .map(|clause| (clause, required))
                .chain(
                    filter
                        .iter()
                        .chain(must_not)
                        .filter(|_| !required)
                        .map(|clause| (clause, false)),
                )
                .chain(should.iter().map(|clause| (clause, should_required)));
            let mut need = SourceNeed::No;
            for (clause, required) in clauses {
                need = need.max(clause_needs_source(clause, required, ctx));
                if need == SourceNeed::Yes {
                    break;
                }
            }
            need
        }
        SearchQuery::SpanFirst { end: 1, .. } => SourceNeed::TieBreakOnly,
        SearchQuery::SpanFirst { end: 0, .. }
        | SearchQuery::SpanTerm { .. }
        | SearchQuery::Match { .. }
        | SearchQuery::Term { .. }
        | SearchQuery::MultiMatch { .. }
        | SearchQuery::Fuzzy { .. }
        | SearchQuery::MatchAll { .. } => SourceNeed::No,
        SearchQuery::SpanFirst { .. } => SourceNeed::Yes,
        // Link lot 2: an exact prefix scores by posting membership
        // (`SearchScoringContext::exact_prefixes`), never `query_matches`.
        SearchQuery::Prefix { field, value } => {
            (!required && !ctx.prefix_is_exact(field, value)).into()
        }
        SearchQuery::MatchPhrase { .. }
        | SearchQuery::Range { .. }
        | SearchQuery::Exists { .. }
        | SearchQuery::Terms { .. }
        | SearchQuery::Wildcard { .. }
        | SearchQuery::GeoDistance { .. }
        | SearchQuery::GeoBoundingBox { .. }
        | SearchQuery::GeoPolygon { .. } => (!required).into(),
    }
}

/// PR #29 review (P1): top-K for a ROOT exact `prefix` at the default
/// score sort, served straight off the prefix's roaring set. The
/// specialised top-K paths decline a root `Prefix` (`run_topk_search`
/// takes only `match`, [`run_topk_exact_bool`] only
/// `bool`/`function_score`/`fuzzy`), so the general path hydrated EVERY
/// matching `_source` before paginating — millions of documents for
/// `prefix DATE_NAISSANCE=19` with `size: 10`, OOM-killed at 4608 MiB on
/// 28.9 M documents. A field-sorted root prefix takes
/// [`run_topk_field_sort`], which accepts `Prefix` (P1-2).
///
/// Parity with the general path: the window is the same ascending-id
/// order (every score is the prefix constant, so the stable score sort
/// keeps candidate order), `total` is the full match count through
/// [`resolve_total_hits`], and `size: 0` hydrates nothing. Only the
/// `from..from+size` window is hydrated. Declines (general path) on a
/// non-exact prefix; a failed postings read is an explicit error
/// (P1-4), never a partial set. P2-2: the root prefix scores its ES
/// constant 1.0, so hits carry `_score: 1.0`, `max_score` tracks it
/// (the `size: 0` wrapper nulls it), and `min_score` filters the whole
/// set (all scores are equal).
fn run_topk_exact_prefix(
    state: &AppState,
    indices: &[String],
    request: &SearchRequest,
    started_at: Instant,
) -> Result<Option<SearchResponse>, OpenSearchError> {
    if indices.len() != 1 {
        return Ok(refuse(FallbackReason::MultipleIndices));
    }
    if !is_default_score_sort(&request.sort) {
        return Ok(refuse(FallbackReason::NonScoreSort));
    }
    if request.highlight.is_some() {
        return Ok(refuse(FallbackReason::Highlight));
    }
    let Some(query) = request.query.as_ref() else {
        return Ok(refuse(FallbackReason::MissingQuery));
    };
    let SearchQuery::Prefix { field, value } = query else {
        return Ok(refuse(FallbackReason::UnsupportedShape));
    };
    let ctx = CandidateCtx::new(state, &indices[0]);
    if !ctx.prefix_is_exact(field, value) {
        return Ok(refuse(FallbackReason::CandidatesNotExact));
    }
    let from = usize::try_from(request.from.unwrap_or(0)).unwrap_or(usize::MAX);
    let size = usize::try_from(request.size.unwrap_or(10)).unwrap_or(usize::MAX);
    // PR #29 review #14.28 (P1): the prefix set is a term dictionary union
    // out of the `index_prefixes` window, so it is read through the guard
    // that OBSERVED the materialised dictionary — a write landing between
    // the materialisation and the guard would otherwise make `total` 0.
    let response = state.with_materialized_terms_reader(&indices[0], |reader| {
        let Some(reader) = reader else {
            return Ok(refuse(FallbackReason::ReadUnavailable));
        };
        // Outer `None` = not exact here: decline. `Err` = failed read (P1-4).
        let postings = match reader.exact_prefix_postings_checked(field, value) {
            Ok(postings) => postings,
            Err(error) => {
                return Err(prefix_read_error(&indices[0], field, value, error));
            }
        };
        let Some(postings) = postings else {
            return Ok(refuse(FallbackReason::CandidatesNotExact));
        };
        let score = 1.0;
        let below_min = request
            .min_score
            .is_some_and(|min| below_min_score(score, min));
        let total = if below_min {
            0
        } else {
            postings.as_ref().map_or(0, |set| set.len() as u64)
        };
        let window_ids: Vec<u32> = if below_min {
            Vec::new()
        } else {
            postings
                .as_ref()
                .map_or_else(Vec::new, |set| set.iter().skip(from).take(size).collect())
        };
        let hydrated = if window_ids.is_empty() {
            Vec::new()
        } else {
            reader.documents_by_internal_ids(&window_ids)
        };
        let hits: Vec<_> = hydrated
            .iter()
            .map(|doc| {
                build_hit(
                    doc,
                    request.source.as_ref(),
                    Some(score),
                    request.highlight.as_ref(),
                    request.query.as_ref(),
                )
            })
            .collect();
        let total_summary = resolve_total_hits(total, request.track_total_hits.as_ref());
        let mut response = build_search_response_with_total(
            hits,
            total_summary,
            started_at.elapsed().as_millis() as u64,
        );
        response.hits.max_score = (total > 0).then_some(score);
        Ok(Some(response))
    });
    match response {
        Some(response) => response,
        // Every round lost the race against a write: decline the shortcut.
        // The general path re-reads the prefix through its own checked guard
        // (`CandidateCtx::exact_term_prefix_set`), so it answers the exact
        // total instead of this path's stale one.
        None => Ok(refuse(FallbackReason::WriteRace)),
    }
}

/// A ROOT `range` at the default score sort, served off its exact id set: the
/// general path hydrates EVERY matching `_source` before paginating (hundreds
/// of thousands of documents for one birth year at 29 M). Same answer as that
/// path: ascending internal ids, constant ES score `1.0` (`_score: 1.0`,
/// `max_score` tracks it and the `size: 0` wrapper nulls it, `min_score`
/// filters the whole set), exact total.
fn run_topk_root_range(
    state: &AppState,
    indices: &[String],
    request: &SearchRequest,
    started_at: Instant,
) -> Result<Option<SearchResponse>, OpenSearchError> {
    #[cfg(test)]
    if ROOT_RANGE_TOPK_DISABLED.with(std::cell::Cell::get) {
        return Ok(refuse(FallbackReason::TestDisabled));
    }
    let [index] = indices else {
        return Ok(refuse(FallbackReason::MultipleIndices));
    };
    if !is_default_score_sort(&request.sort) {
        return Ok(refuse(FallbackReason::NonScoreSort));
    }
    if request.highlight.is_some() {
        return Ok(refuse(FallbackReason::Highlight));
    }
    let Some(query @ SearchQuery::Range { .. }) = request.query.as_ref() else {
        return Ok(refuse(FallbackReason::UnsupportedShape));
    };
    let ctx = CandidateCtx::new(state, index);
    let Some(candidates) = posting_candidates(&ctx, query, None)? else {
        return Ok(refuse(FallbackReason::CandidatesUnresolved));
    };
    if !candidates.exact {
        return Ok(refuse(FallbackReason::CandidatesNotExact));
    }
    let from = usize::try_from(request.from.unwrap_or(0)).unwrap_or(usize::MAX);
    let size = usize::try_from(request.size.unwrap_or(10)).unwrap_or(usize::MAX);
    let ids = candidates.ids;
    let score = 1.0;
    let below_min = request
        .min_score
        .is_some_and(|min| below_min_score(score, min));
    let total = if below_min { 0 } else { ids.len() as u64 };
    let window: Vec<u32> = if below_min {
        Vec::new()
    } else {
        ids.iter().copied().skip(from).take(size).collect()
    };
    let hydration = PhaseTimer::start(Phase::Hydration);
    let documents = if window.is_empty() {
        Vec::new()
    } else {
        state.documents_with_internal_ids(index, &window)
    };
    drop(hydration);
    // A document deleted since the ids were read: let the general path answer.
    if documents.len() != window.len() {
        return Ok(refuse(FallbackReason::DeletedSinceRanking));
    }
    let hits = documents
        .iter()
        .map(|(_, doc)| build_hit(doc, request.source.as_ref(), Some(score), None, Some(query)))
        .collect();
    let total_summary = resolve_total_hits(total, request.track_total_hits.as_ref());
    let mut response = build_search_response_with_total(
        hits,
        total_summary,
        started_at.elapsed().as_millis() as u64,
    );
    response.hits.max_score = (total > 0).then_some(score);
    Ok(Some(response))
}

fn eligible_span_first<'a>(
    spans: &[(&'a SearchQuery, bool)],
    source_need: SourceNeed,
    request: &SearchRequest,
) -> Option<(&'a str, &'a str)> {
    if source_need != SourceNeed::TieBreakOnly || request.min_score.is_some() {
        return None;
    }
    let mut firsts = spans
        .iter()
        .filter(|(clause, _)| matches!(clause, SearchQuery::SpanFirst { .. }));
    let (
        SearchQuery::SpanFirst {
            field,
            value,
            end: 1,
            ..
        },
        true,
    ) = firsts.next()?
    else {
        return None;
    };
    firsts.next().is_none().then_some((field, value))
}

fn span_first_frequency_is_binary(mapping: &IndexMapping, field: &str) -> bool {
    // A literal dotted field and a multi-field may both contribute position
    // zero. A folding filter that preserves originals can stack two terms
    // that later filters then fold to the same spelling.
    let subfields = subfield_readings(mapping, field);
    let analyzer = match subfields.as_slice() {
        [] => mapping.index_analyzer(field),
        [(_, subfield)] if mapping.field(field).is_none() => {
            subfield.index_analyzer(mapping.analysis())
        }
        _ => return false,
    };
    !matches!(analyzer, ResolvedAnalyzer::Custom(chain) if chain.filters.iter().any(|filter| {
        matches!(filter, surch_analysis::TokenFilter::AsciiFolding { preserve_original: true })
    }))
}

struct SpanScoreBound {
    upper: f64,
    lower: f64,
    id: u32,
}

impl Ord for SpanScoreBound {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // BinaryHeap pops the maximum. The common comparator puts the best
        // score and smallest ID first when sorting in ascending order.
        scored_pair_ordering(&(other.upper, other.id), &(self.upper, self.id))
    }
}

impl PartialOrd for SpanScoreBound {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for SpanScoreBound {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for SpanScoreBound {}

struct SpanRank {
    max_score: f64,
    sources: HashMap<u32, std::sync::Arc<Value>>,
    skipped: usize,
}

fn rank_span_first(
    reader: &IndexReader<'_>,
    query: &SearchQuery,
    ctx: &mut SearchScoringContext<'_>,
    ids: &[u32],
    term_slot: usize,
    topn: &mut TopN<(f64, u32), impl Fn(&(f64, u32), &(f64, u32)) -> std::cmp::Ordering>,
) -> Result<Option<SpanRank>, OpenSearchError> {
    let mut bounds = Vec::with_capacity(ids.len());
    let mut uncertain = 0;
    for (slot, &id) in ids.iter().enumerate() {
        Stage::Scoring.at(slot)?;
        #[cfg(test)]
        count_scored_document();
        ctx.set_batch_slot(ids, slot)?;
        let frequency = ctx.term_frequency(&ctx.terms[term_slot], id)?.min(1);
        ctx.span_first_frequency = Some(frequency);
        let upper = score_for_query(query, id, ctx, None)?;
        let lower = if frequency == 0 {
            upper
        } else {
            ctx.span_first_frequency = Some(0);
            score_for_query(query, id, ctx, None)?
        };
        if !upper.is_finite() || !lower.is_finite() {
            return Ok(None);
        }
        uncertain += usize::from(upper != lower);
        bounds.push(SpanScoreBound { upper, lower, id });
    }
    ctx.span_first_frequency = None;
    let mut pending = BinaryHeap::from(bounds);
    let mut rank = SpanRank {
        max_score: f64::NEG_INFINITY,
        sources: HashMap::new(),
        skipped: uncertain,
    };
    let term = &ctx.terms[term_slot];
    for slot in 0..ids.len() {
        Stage::Scoring.at(slot)?;
        let Some(SpanScoreBound { upper, lower, id }) = pending.pop() else {
            break;
        };
        if topn
            .worst_when_full()
            .is_some_and(|worst| scored_pair_ordering(worst, &(upper, id)).is_lt())
        {
            break;
        }
        let score = if upper == lower {
            upper
        } else {
            let source = reader
                .span_source(id)
                .ok_or_else(|| span_source_error(ctx.index, id))?;
            let found =
                span_accepted_frequency(&source, ctx.mapping(), &term.field, &term.token, 1) != 0;
            rank.sources.insert(id, source);
            rank.skipped -= 1;
            if found {
                upper
            } else {
                lower
            }
        };
        rank.max_score = rank.max_score.max(score);
        topn.push((score, id));
    }
    Ok(Some(rank))
}

/// Top-K shortcut for an EXACT `bool`/`function_score` query whose scoring does
/// not read `_source`. This is the deces `function_score{bool{should msm:2}}`
/// shape, which `run_topk_search` declines (it carries `min_score` /
/// `function_score` / `track_total_hits` / a non-`Match` root). The `run_search`
/// fallback HYDRATES every candidate over the high-`df` intersection (2 hashmap
/// lookups + 2 `String` allocations per doc) before sorting + paginating to the
/// window — the deces p95/p99 tail. This scores STRAIGHT FROM internal ids,
/// keeps a K-sized heap, and hydrates ONLY the result window, mirroring the
/// bare-`match` `maxscore` path that already beats ES on the tail.
///
/// Parity: the candidate set is exact (`candidate_set_is_exact` -> no
/// `query_matches`), scores are source-independent (`scoring_needs_source` ->
/// identical to the full path), `total` is the post-`min_score` match count
/// (mirroring `run_search`, which counts after its `min_score` retain), and
/// equal scores break on ascending internal id — exactly the stable order the
/// full path yields (its candidate ids are ascending and its score-sort is
/// stable). Gated by the b1/b2 deces oracles.
fn run_topk_exact_bool(
    state: &AppState,
    indices: &[String],
    request: &SearchRequest,
    scoring_enabled: bool,
    started_at: Instant,
    spans: &[(&SearchQuery, bool)],
    span_metrics: Option<&mut SpanFirstMetrics>,
) -> Result<Option<SearchResponse>, OpenSearchError> {
    if indices.len() != 1 {
        return Ok(refuse(FallbackReason::MultipleIndices));
    }
    if !is_default_score_sort(&request.sort) {
        return Ok(refuse(FallbackReason::NonScoreSort));
    }
    if request.highlight.is_some() {
        return Ok(refuse(FallbackReason::Highlight));
    }
    if !scoring_enabled {
        return Ok(refuse(FallbackReason::ScoringDisabled));
    }
    let Some(query) = request.query.as_ref() else {
        return Ok(refuse(FallbackReason::MissingQuery));
    };
    let ctx = CandidateCtx::new(state, &indices[0]);
    // MVP L1: a root `Fuzzy` (deces `match`+`fuzziness`) takes the same
    // generic exact top-K: exact candidate set from the expanded postings,
    // source-independent BM25, only the window hydrated.
    if !matches!(
        query,
        SearchQuery::Bool { .. }
            | SearchQuery::FunctionScore { .. }
            | SearchQuery::Fuzzy { .. }
            | SearchQuery::SpanTerm { .. }
    ) {
        return Ok(refuse(FallbackReason::UnsupportedShape));
    }
    if !candidate_set_is_exact(query, &ctx) {
        return Ok(refuse(FallbackReason::CandidatesNotExact));
    }
    let source_need = clause_needs_source(query, true, &ctx);
    let span = eligible_span_first(spans, source_need, request);
    if source_need != SourceNeed::No && span.is_none() {
        return Ok(refuse(FallbackReason::ScoringNeedsSource));
    }

    let from = usize::try_from(request.from.unwrap_or(0)).unwrap_or(usize::MAX);
    let size = usize::try_from(request.size.unwrap_or(10)).unwrap_or(usize::MAX);
    let limit = requested_hit_window_limit(from, size);

    if let Some(clauses) = span
        .is_none()
        .then(|| reduce_direct_must_conjunction(query))
        .flatten()
    {
        let t_recall = std::time::Instant::now();
        if let Some(scored) = state.fused_must_scores(&indices[0], &clauses) {
            metrics::counter!("surch_bool_direct_must_fused_total").increment(1);
            metrics::histogram!("surch_bool_recall_score_us")
                .record(t_recall.elapsed().as_micros() as f64);
            metrics::histogram!("surch_bool_candidates").record(scored.len() as f64);
            let t_fin = std::time::Instant::now();
            let mut resp =
                finalize_fused_topk(state, &indices[0], request, scored, from, size, started_at);
            if let Some(response) = resp.as_mut() {
                response.direct_must_fused = true;
            }
            metrics::histogram!("surch_bool_finalize_us")
                .record(t_fin.elapsed().as_micros() as f64);
            return Ok(resp);
        }
    }

    // Fused fast path (campaign #18): the deces `bool`/`full` shape reduces to a
    // single-token conjunction scored by a plain BM25 sum. Score it in ONE
    // intersection walk with the `freq` captured O(1) at each matched position,
    // instead of the generic path's per-candidate-per-term `term_freq`
    // `binary_search` (the measured CPU tail). `fused_conjunction_scores`
    // returns `None` to decline on any other shape, so the generic
    // (oracle-equivalent) path below stays the parity reference.
    if let Some(clauses) = span
        .is_none()
        .then(|| reduce_deces_conjunction(query))
        .flatten()
    {
        let t_recall = std::time::Instant::now();
        let fused = state.fused_conjunction_scores(&indices[0], &clauses);
        if let Some(scored) = fused {
            // Instrumentation (#20 — locate the bool/full ~10ms tail after 5
            // neutral conjunction levers): split recall+score from
            // finalize+hydrate, plus the intersection size, as Prometheus
            // histograms so /_prometheus_metrics exposes per-stage QUANTILES
            // (the p95 tail, not just the mean).
            metrics::histogram!("surch_bool_recall_score_us")
                .record(t_recall.elapsed().as_micros() as f64);
            metrics::histogram!("surch_bool_candidates").record(scored.len() as f64);
            let t_fin = std::time::Instant::now();
            let resp =
                finalize_fused_topk(state, &indices[0], request, scored, from, size, started_at);
            metrics::histogram!("surch_bool_finalize_us")
                .record(t_fin.elapsed().as_micros() as f64);
            return Ok(resp);
        }
    }

    // Candidate resolution takes its own read locks (recursive
    // documents_for_*_internal), so it runs OUTSIDE the scoped scoring guard,
    // exactly as the `run_search` Bool arm does.
    // #20: the GENERIC bool/full path (fused declined — e.g. a multi-token
    // compound-name `should`). Suspected home of the ~10ms tail: a large union
    // candidate set + per-candidate `score_for_query`. Confirm directly.
    metrics::counter!("surch_dbg_generic_total").increment(1);
    #[cfg(all(test, target_os = "linux"))]
    let profile = fuzzy_disk_profile::mode();
    #[cfg(all(test, target_os = "linux"))]
    let recall_timer = fuzzy_disk_profile::Phase::Recall.start();
    let snapshot = state.scoring_postings_snapshot(&indices[0]);
    let Some(candidates) = posting_candidates(&ctx, query, None)? else {
        return Ok(refuse(FallbackReason::CandidatesUnresolved));
    };
    let candidates_exact = candidates.exact;
    if span.is_some() && !candidates_exact {
        return Ok(refuse(FallbackReason::CandidatesNotExact));
    }
    let ids: Vec<u32> = if candidates_exact || candidates.ids.is_empty() {
        candidates.ids
    } else {
        // MVP L1b: the static gate is optimistic for `range` / geo clauses
        // (their exactness depends on the field mapping); when resolution
        // reports a superset, re-check the candidates on `_source` here
        // rather than resolving the whole query again in the general path.
        let mapping = ctx.mapping().cloned().unwrap_or_default();
        let expansions = ctx.fuzzy_expansions_for_verification(query)?;
        let ids: Vec<u32> = candidates.ids;
        let before = ids.len() as u64;
        let verify_timer = PhaseTimer::start(Phase::SourceVerify);
        let kept: Vec<u32> = state
            .sources_with_internal_ids(&indices[0], &ids)
            .into_iter()
            .take_while(Stage::Scoring.continuing())
            .filter(|(_, source)| {
                query_matches_with_expansions(query, source, &mapping, Some(&expansions))
            })
            .map(|(id, _)| id)
            .collect();
        drop(verify_timer);
        search_phases::add_source_verify(before);
        search_phases::add_restriction(before, kept.len() as u64);
        kept
    };
    // Lot 0b: the recall time of THIS shape is recorded by the resolver that
    // ran it (`surch_dbg_generic_recall_us{path="topk_exact_bool"}`), so a
    // `.raw` sort served elsewhere can no longer be attributed here.
    metrics::histogram!("surch_dbg_generic_ids").record(ids.len() as f64);
    let t_gscore = std::time::Instant::now();
    #[cfg(all(test, target_os = "linux"))]
    recall_timer.finish();
    #[cfg(test)]
    if span.is_some() {
        if let Some(hook) = &state.after_candidate_resolution_for_test {
            hook();
        }
    }

    let score = move || {
        let mut span_metrics = span_metrics;
        state.with_search_reader(
            &indices[0],
            |reader| -> Result<Option<SearchResponse>, OpenSearchError> {
                #[cfg(all(test, target_os = "linux"))]
                let prepare_timer = fuzzy_disk_profile::Phase::Prepare.start();
                let Some(reader) = reader else {
                    return Ok(refuse(FallbackReason::ReadUnavailable));
                };
                let mut ids = ids;
                let span_key = span.map(|(field, raw)| {
                    (field, reader.mapping().span_term_lookup_value(field, raw))
                });
                if let Some((field, term)) = &span_key {
                    ids.retain(|&id| reader.is_live_document(id));
                    if limit == 0 {
                        let df = reader.candidate_term_cost(field, term).map_err(|error| {
                            term_read_error(reader.index_name(), field, term, error)
                        })?;
                        validate_span_positions(&reader, query, field, term, df)?;
                        if let Some(metrics) = span_metrics.as_deref_mut() {
                            metrics.0 = if df == 0 {
                                SpanFirstRegime::DictMissNoop
                            } else {
                                SpanFirstRegime::LazyTopk { reads: None }
                            };
                        }
                        let total =
                            resolve_total_hits(ids.len() as u64, request.track_total_hits.as_ref());
                        return Ok(Some(build_search_response_with_total(
                            Vec::new(),
                            total,
                            started_at.elapsed().as_millis() as u64,
                        )));
                    }
                }
                // Review F3: the borrow ends with the constructor (it clones).
                // P1-4: a failed exact-prefix read here is the explicit 500,
                // propagated — never a decline into hydration + retry.
                let mut scoring_context = SearchScoringContext::new_prepared(
                    &reader,
                    query,
                    Some(&ctx.fuzzy_expansions.borrow()),
                    Some(&ctx.exact_prefix_terms.borrow()),
                    candidates_exact
                        && snapshot.is_some_and(|before| {
                            reader.scoring_postings_snapshot() == Some(before)
                        }),
                )?;
                #[cfg(test)]
                if span_key.is_some() && scoring_context.reference.is_some() {
                    return Ok(refuse(FallbackReason::TestDisabled));
                }
                let mut span_slot = None;
                if let Some((field, term)) = &span_key {
                    let slot = scoring_context.term_slot(field, term);
                    let df = slot.map_or(0, |slot| scoring_context.terms[slot].doc_freq);
                    validate_span_positions(&reader, query, field, term, df)?;
                    span_slot = slot.filter(|_| df != 0);
                    if span_slot.is_some()
                        && !span_first_frequency_is_binary(reader.mapping(), field)
                    {
                        return Ok(refuse(FallbackReason::ScoringNeedsSource));
                    }
                }
                // Link lot 2 (review F3): `ctx` and the reader each read the mapping;
                // decline unless every prefix `ctx` declared exact is scorable here.
                if !scoring_context.holds_exact_prefixes(query, &ctx) {
                    return Ok(refuse(FallbackReason::CandidatesNotExact));
                }
                // MVP L1c: fuzzy clauses scored in one merged pass over the batch.
                scoring_context.prepare_batch(query, &ids);
                #[cfg(all(test, target_os = "linux"))]
                prepare_timer.finish();
                // Chantier C1 : cette closure recopiait mot pour mot
                // `scored_pair_ordering`. Une seule définition de l'ordre dans tout
                // le dépôt — une dérive silencieuse entre chemins était possible.
                let mut topn = TopN::new(limit, scored_pair_ordering);
                let mut total: u64 = 0;
                let mut max_score = f64::NEG_INFINITY;
                let scoring_timer = PhaseTimer::start(Phase::Scoring);
                #[cfg(all(test, target_os = "linux"))]
                let loop_timer = fuzzy_disk_profile::Phase::Documents.start();
                let mut span_rank = if let Some(term_slot) = span_slot {
                    #[cfg(test)]
                    span_first_tests::on_ranking_started();
                    let Some(rank) = rank_span_first(
                        &reader,
                        query,
                        &mut scoring_context,
                        &ids,
                        term_slot,
                        &mut topn,
                    )?
                    else {
                        return Ok(refuse(FallbackReason::ScoringNeedsSource));
                    };
                    total = ids.len() as u64;
                    max_score = rank.max_score;
                    Some(rank)
                } else {
                    None
                };
                let scoring_ids = if span_rank.is_some() {
                    &[][..]
                } else {
                    ids.as_slice()
                };
                for (slot, &id) in scoring_ids.iter().enumerate() {
                    scoring_context.set_batch_slot(&ids, slot)?;
                    #[cfg(test)]
                    if span_key.is_some() {
                        count_scored_document();
                    }
                    #[cfg(all(test, target_os = "linux"))]
                    let sample = profile.samples(slot);
                    #[cfg(all(test, target_os = "linux"))]
                    let doc_timer = sample.then(Instant::now);
                    #[cfg(not(all(test, target_os = "linux")))]
                    let score = score_for_query(query, id, &scoring_context, None)?;
                    #[cfg(all(test, target_os = "linux"))]
                    let score = if sample || profile.counts_all() {
                        fuzzy_disk_profile::score_document(&scoring_context, id, profile)?
                    } else {
                        score_for_query(query, id, &scoring_context, None)?
                    };
                    #[cfg(all(test, target_os = "linux"))]
                    let min_timer = fuzzy_disk_profile::record_sample(
                        fuzzy_disk_profile::Sample::Clauses,
                        doc_timer,
                    );
                    let rejected = request
                        .min_score
                        .is_some_and(|min| below_min_score(score, min));
                    #[cfg(all(test, target_os = "linux"))]
                    let top_timer = fuzzy_disk_profile::record_sample(
                        fuzzy_disk_profile::Sample::MinScore,
                        min_timer,
                    );
                    if rejected {
                        continue;
                    }
                    total += 1;
                    if score > max_score {
                        max_score = score;
                    }
                    topn.push((score, id));
                    #[cfg(all(test, target_os = "linux"))]
                    fuzzy_disk_profile::record_sample(
                        fuzzy_disk_profile::Sample::Collect,
                        top_timer,
                    );
                }
                #[cfg(all(test, target_os = "linux"))]
                {
                    loop_timer.finish();
                    fuzzy_disk_profile::record_documents(ids.len(), total);
                }
                drop(scoring_timer);
                let selection_timer = PhaseTimer::start(Phase::Selection);
                #[cfg(all(test, target_os = "linux"))]
                let window_timer = fuzzy_disk_profile::Phase::Window.start();
                let window: Vec<(f64, u32)> = topn
                    .into_sorted_vec()
                    .into_iter()
                    .skip(from)
                    .take(size)
                    .collect();
                let winner_ids: Vec<u32> = window.iter().map(|(_, id)| *id).collect();
                #[cfg(all(test, target_os = "linux"))]
                window_timer.finish();
                drop(selection_timer);
                let hydration_timer = PhaseTimer::start(Phase::Hydration);
                #[cfg(all(test, target_os = "linux"))]
                let hydrate_timer = fuzzy_disk_profile::Phase::Hydrate.start();
                let hits = if span_key.is_some() {
                    let mut window_hits = 0;
                    let mut hits = Vec::with_capacity(window.len());
                    for (slot, &(score, id)) in window.iter().enumerate() {
                        Stage::Hydration.at(slot)?;
                        let source = span_rank.as_mut().and_then(|rank| rank.sources.remove(&id));
                        window_hits += usize::from(source.is_some());
                        let source = match source {
                            Some(source) => source,
                            None if !reader.is_live_document(id) => {
                                return Ok(refuse(FallbackReason::DeletedSinceRanking));
                            }
                            None => reader
                                .span_source(id)
                                .ok_or_else(|| span_source_error(reader.index_name(), id))?,
                        };
                        let Some(doc) = reader.document_with_source(id, source) else {
                            return Ok(refuse(FallbackReason::DeletedSinceRanking));
                        };
                        hits.push(build_hit(
                            &doc,
                            request.source.as_ref(),
                            Some(score),
                            None,
                            request.query.as_ref(),
                        ));
                    }
                    if let Some(metrics) = span_metrics {
                        metrics.0 = match span_rank {
                            Some(rank) => SpanFirstRegime::LazyTopk {
                                reads: Some(SpanFirstReads {
                                    window_hits,
                                    discarded: rank.sources.len(),
                                    skipped: rank.skipped,
                                }),
                            },
                            None => SpanFirstRegime::DictMissNoop,
                        };
                    }
                    hits
                } else {
                    let hydrated = reader.documents_by_internal_ids(&winner_ids);
                    window
                        .iter()
                        .zip(hydrated)
                        .map(|((score, _), doc)| {
                            build_hit(
                                &doc,
                                request.source.as_ref(),
                                Some(*score),
                                request.highlight.as_ref(),
                                request.query.as_ref(),
                            )
                        })
                        .collect()
                };
                drop(hydration_timer);
                let total_summary = resolve_total_hits(total, request.track_total_hits.as_ref());
                let mut response = build_search_response_with_total(
                    hits,
                    total_summary,
                    started_at.elapsed().as_millis() as u64,
                );
                response.hits.max_score = (total > 0).then_some(max_score);
                #[cfg(all(test, target_os = "linux"))]
                hydrate_timer.finish();
                metrics::histogram!("surch_dbg_generic_score_us")
                    .record(t_gscore.elapsed().as_micros() as f64);
                #[cfg(all(test, target_os = "linux"))]
                if profile.measures_postings() {
                    fuzzy_disk_profile::measure_postings(&scoring_context, &ids)?;
                }
                Ok(Some(response))
            },
        )
    };
    #[cfg(all(test, target_os = "linux"))]
    return fuzzy_disk_profile::with_score_decode_counts(score);
    #[cfg(not(all(test, target_os = "linux")))]
    score()
}

#[cfg(test)]
thread_local! {
    /// Test-only switch of [`run_topk_root_range`]: the general path then
    /// answers as the parity reference.
    static ROOT_RANGE_TOPK_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    /// CPU Lot 3b: what a request really asked the scorers for — the number
    /// of scoring contexts it prepared and the number of documents it
    /// scored. A request whose score demand is [`ScoreDemand::None`] leaves
    /// both at zero.
    static SCORERS_PREPARED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static SCORED_DOCUMENTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn take_scorers_prepared_for_test() -> u64 {
    SCORERS_PREPARED.with(|cell| cell.replace(0))
}

#[cfg(test)]
pub(crate) fn take_scored_documents_for_test() -> u64 {
    SCORED_DOCUMENTS.with(|cell| cell.replace(0))
}

#[cfg(test)]
fn count_scored_document() {
    SCORED_DOCUMENTS.with(|cell| cell.set(cell.get().saturating_add(1)));
}

#[cfg(test)]
thread_local! {
    /// Test-only switches of [`run_topk_field_sort`]: disable it (to get the
    /// general-path reference) and count the requests it served.
    static FIELD_SORT_TOPK_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FIELD_SORT_TOPK_SERVED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static FIELD_SORT_KEY_CHUNK_OVERRIDE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    /// Sort lot 1: disable the ordered term walk (the `_source` key path
    /// becomes the reference) and count the requests it served.
    static ORDERED_SORT_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ORDERED_SORT_SERVED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static ORDERED_SORT_MAX_POSTINGS: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    /// Bounded keyword sort: disable it (the general path becomes the
    /// reference) and count the requests it served.
    static KEYWORD_SORT_TOPK_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static KEYWORD_SORT_TOPK_SERVED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Disable the sorted `match_all` term walk (test only).
    static SORTED_MATCH_ALL_TOP_DISABLED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn set_ordered_sort_max_postings_for_test(max: Option<usize>) {
    ORDERED_SORT_MAX_POSTINGS.with(|cell| cell.set(max));
}

#[cfg(test)]
pub(crate) fn set_ordered_sort_disabled_for_test(disabled: bool) {
    ORDERED_SORT_DISABLED.with(|cell| cell.set(disabled));
}

#[cfg(test)]
pub(crate) fn take_ordered_sort_served_for_test() -> u64 {
    ORDERED_SORT_SERVED.with(|cell| cell.replace(0))
}

#[cfg(test)]
thread_local! {
    /// Link lot 2: test-only switches of [`run_topk_exact_bool`] as called
    /// by `run_search`: disable it (general-path reference) and count the
    /// requests it served.
    static EXACT_BOOL_TOPK_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static EXACT_BOOL_TOPK_SERVED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    /// PR #29 review (P1): test-only switches of [`run_topk_exact_prefix`]
    /// as called by `run_search`: disable it (general-path reference) and
    /// count the requests it served.
    static EXACT_PREFIX_TOPK_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static EXACT_PREFIX_TOPK_SERVED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn set_exact_prefix_topk_disabled_for_test(disabled: bool) {
    EXACT_PREFIX_TOPK_DISABLED.with(|cell| cell.set(disabled));
}

#[cfg(test)]
pub(crate) fn take_exact_prefix_topk_served_for_test() -> u64 {
    EXACT_PREFIX_TOPK_SERVED.with(|cell| cell.replace(0))
}

#[cfg(test)]
pub(crate) fn set_exact_bool_topk_disabled_for_test(disabled: bool) {
    EXACT_BOOL_TOPK_DISABLED.with(|cell| cell.set(disabled));
}

#[cfg(test)]
pub(crate) fn take_exact_bool_topk_served_for_test() -> u64 {
    EXACT_BOOL_TOPK_SERVED.with(|cell| cell.replace(0))
}

// Terms429 lot 3: test switches of the streaming general `terms` /
// `cardinality` collector (`run_streaming_terms_aggs`): disable it
// (historical general path as parity reference) and count the
// requests it served (a completed, non-cancelled collection).
#[cfg(test)]
thread_local! {
    static STREAMING_TERMS_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static STREAMING_TERMS_SERVED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn set_streaming_terms_disabled_for_test(disabled: bool) {
    STREAMING_TERMS_DISABLED.with(|cell| cell.set(disabled));
}

#[cfg(test)]
pub(crate) fn take_streaming_terms_served_for_test() -> u64 {
    STREAMING_TERMS_SERVED.with(|cell| cell.replace(0))
}

fn streaming_terms_disabled() -> bool {
    #[cfg(test)]
    {
        STREAMING_TERMS_DISABLED.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

fn record_streaming_terms_served() {
    metrics::counter!("surch_aggs_streaming_terms_total").increment(1);
    #[cfg(test)]
    STREAMING_TERMS_SERVED.with(|cell| cell.set(cell.get() + 1));
}

/// One general-family traversal of a request (`surch_dbg_general_path_total`):
/// the streaming entry and the historical general fallback both record
/// through here so a request is counted exactly once however it is served.
fn record_general_path_traversal() {
    metrics::counter!("surch_dbg_general_path_total").increment(1);
    #[cfg(test)]
    DBG_GENERAL_PATH_TOTAL.with(|cell| cell.set(cell.get() + 1));
}

#[cfg(test)]
thread_local! {
    static DBG_GENERAL_PATH_TOTAL: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn take_dbg_general_path_total_for_test() -> u64 {
    DBG_GENERAL_PATH_TOTAL.with(|cell| cell.replace(0))
}

#[cfg(test)]
pub(crate) fn set_field_sort_topk_disabled_for_test(disabled: bool) {
    FIELD_SORT_TOPK_DISABLED.with(|cell| cell.set(disabled));
}

#[cfg(test)]
pub(crate) fn set_field_sort_key_chunk_for_test(chunk: Option<usize>) {
    FIELD_SORT_KEY_CHUNK_OVERRIDE.with(|cell| cell.set(chunk));
}

#[cfg(test)]
pub(crate) fn take_field_sort_topk_served_for_test() -> u64 {
    FIELD_SORT_TOPK_SERVED.with(|cell| cell.replace(0))
}

#[cfg(test)]
pub(crate) fn set_keyword_sort_topk_disabled_for_test(disabled: bool) {
    KEYWORD_SORT_TOPK_DISABLED.with(|cell| cell.set(disabled));
}

#[cfg(test)]
pub(crate) fn take_keyword_sort_topk_served_for_test() -> u64 {
    KEYWORD_SORT_TOPK_SERVED.with(|cell| cell.replace(0))
}

#[cfg(test)]
pub(crate) fn set_sorted_match_all_top_disabled_for_test(disabled: bool) {
    SORTED_MATCH_ALL_TOP_DISABLED.with(|cell| cell.set(disabled));
}

/// Number of matches whose `_source` is read at a time by
/// [`run_topk_field_sort`] to extract sort keys; bounds the transient memory
/// of a field-sorted search to one chunk of sources plus the `from + size`
/// window, whatever the match count.
const FIELD_SORT_KEY_CHUNK: usize = 4096;

fn field_sort_key_chunk() -> usize {
    #[cfg(test)]
    if let Some(chunk) = FIELD_SORT_KEY_CHUNK_OVERRIDE.with(std::cell::Cell::get) {
        return chunk;
    }
    FIELD_SORT_KEY_CHUNK
}

/// The sort key of one document for one `sort` clause, extracted exactly as
/// [`compare_sort_clause`] reads it, so that comparing keys with
/// [`compare_sort_keys`] orders documents as `compare_sort_clause` does.
#[derive(Clone, Debug)]
enum SortKey {
    Score(f64),
    Field(Option<Value>),
}

fn sort_key_for_clause(
    document: &ScoredDocument,
    clause: &SortClause,
    normalizer: Option<&ResolvedAnalyzer>,
    ignore_above: Option<i32>,
    integer_type: Option<FieldType>,
    // `Some(stored)` iff the clause field is a stored sub-field, whose
    // already-analysed column value is `stored` (`None` = the document
    // carries no value); `None` reads the key from `_source`. Read from
    // the once-per-request column snapshot by internal id — never a
    // whole-index projection map, never a re-read per chunk.
    stored_value: Option<Option<&str>>,
) -> SortKey {
    if clause.field == "_score" {
        return SortKey::Score(document.score);
    }
    if let Some(kind) = integer_type {
        return SortKey::Field(integer_sort_key(
            &document.doc.source,
            &clause.field,
            kind,
            clause,
        ));
    }
    if let Some(stored) = stored_value {
        return SortKey::Field(stored.map(|text| Value::String(text.to_owned())));
    }
    let value = lookup_sort_value(&document.doc.source, &clause.field);
    let kept = ignore_above.map(|limit| value.and_then(|value| drop_ignored_values(value, limit)));
    let value = match &kept {
        Some(kept) => kept.as_ref(),
        None => value,
    };
    let normalized = normalizer.and_then(|name| value.map(|v| normalize_sort_value(v, name)));
    SortKey::Field(normalized.or_else(|| value.cloned()))
}

fn compare_sort_keys(left: &SortKey, right: &SortKey, clause: &SortClause) -> std::cmp::Ordering {
    match (left, right) {
        (SortKey::Score(left), SortKey::Score(right)) => compare_score(*left, *right, clause.order),
        (SortKey::Field(left), SortKey::Field(right)) => {
            compare_sort_position(left.as_ref(), right.as_ref(), clause)
        }
        // One clause always yields keys of one kind.
        _ => std::cmp::Ordering::Equal,
    }
}

/// One match kept by [`run_topk_field_sort`]: its sort keys (one per clause),
/// internal id and score; the `_source` it was read from is already dropped.
struct FieldSortRanked {
    keys: Vec<SortKey>,
    id: u32,
    score: f64,
}

/// Field-sorted search on an exact candidate set (deces-backend
/// `adv_last_sort_birthdate`: a fuzzy name search sorted by
/// `DATE_NAISSANCE_NORM`). The general path hydrates the whole `_source` of
/// EVERY match, keeps them all, then sorts: on the 28.9 M deces index one
/// such request held +1.5 GiB of anon for 30-100 s and two of them OOM-killed
/// the engine at a 4608 MiB cap under the deces-backend load.
///
/// This path scores from internal ids (source-independent scoring, as
/// [`run_topk_exact_bool`]), applies `min_score`, then reads the `_source` of
/// the matches FIELD_SORT_KEY_CHUNK at a time only to extract their sort keys
/// (same extraction as `compare_sort_clause`), keeps the `from + size` best
/// in a [`TopN`] and hydrates only the window. Parity with the general path:
/// same candidate set and scores, same `total` (after `min_score`), same key
/// comparison, and ties broken on ascending internal id — the order the
/// general path's stable sort keeps, its exact candidates being
/// id-ascending. `max_score` is `null`, `_score` and `sort` are written by
/// the same rules as `paginate_hits`.
/// The ES-shaped 500 of a stored keyword column that cannot be read
/// back (bounded and whole-column readers): a query-phase shard failure, never a
/// partial 200 with silently emptied sort keys.
pub(crate) fn keyword_column_error(
    index: &str,
    error: &surch_index::document_index::SubfieldColumnReadError,
) -> OpenSearchError {
    OpenSearchError::query_shard_failure(
        StatusCode::INTERNAL_SERVER_ERROR,
        index,
        "io_exception",
        &format!("failed to read keyword column [{}]", error.field_path),
    )
}

fn run_topk_field_sort(
    state: &AppState,
    indices: &[String],
    request: &SearchRequest,
    scoring_enabled: bool,
    started_at: Instant,
) -> Result<Option<SearchResponse>, OpenSearchError> {
    #[cfg(test)]
    if FIELD_SORT_TOPK_DISABLED.with(std::cell::Cell::get) {
        return Ok(refuse(FallbackReason::TestDisabled));
    }
    if indices.len() != 1 {
        return Ok(refuse(FallbackReason::MultipleIndices));
    }
    if request.sort.is_empty() || is_default_score_sort(&request.sort) {
        return Ok(refuse(FallbackReason::NonScoreSort));
    }
    if request.highlight.is_some() {
        return Ok(refuse(FallbackReason::Highlight));
    }
    let Some(query) = request.query.as_ref() else {
        return Ok(refuse(FallbackReason::MissingQuery));
    };
    if !scoring_enabled {
        return Ok(refuse(FallbackReason::ScoringDisabled));
    }
    let ctx = CandidateCtx::new(state, &indices[0]);
    // P1-2: a ROOT exact `prefix` or `range` takes this path too (its
    // constant score comes from the scoring plan, its sort keys are read in
    // bounded chunks) — the bool-wrapped form already passed this way, the
    // bare one fell to the general path and hydrated every matching `_source`.
    if !matches!(
        query,
        SearchQuery::Bool { .. }
            | SearchQuery::FunctionScore { .. }
            | SearchQuery::Fuzzy { .. }
            | SearchQuery::Prefix { .. }
            | SearchQuery::Range { .. }
    ) {
        return Ok(refuse(FallbackReason::UnsupportedShape));
    }
    if !candidate_set_is_exact(query, &ctx) {
        return Ok(refuse(FallbackReason::CandidatesNotExact));
    }
    if scoring_needs_source(query, &ctx) {
        return Ok(refuse(FallbackReason::ScoringNeedsSource));
    }
    if !is_scoring_query(query) {
        return Ok(refuse(FallbackReason::UnsupportedShape));
    }
    let index = &indices[0];
    let from = usize::try_from(request.from.unwrap_or(0)).unwrap_or(usize::MAX);
    let size = usize::try_from(request.size.unwrap_or(10)).unwrap_or(usize::MAX);
    let limit = requested_hit_window_limit(from, size);

    // Sort lot 0: per-phase cost of this path (candidates, scoring, sort
    // keys from `_source`, window hydration), as `surch_dbg_fsort_*`.
    let t_phase = Instant::now();
    let snapshot = state.scoring_postings_snapshot(index);
    let Some(candidates) = posting_candidates(&ctx, query, None)? else {
        return Ok(refuse(FallbackReason::CandidatesUnresolved));
    };
    if !candidates.exact {
        return Ok(refuse(FallbackReason::CandidatesNotExact));
    }
    let ids: Vec<u32> = candidates.ids;
    metrics::histogram!("surch_dbg_fsort_candidates_us")
        .record(t_phase.elapsed().as_micros() as f64);
    metrics::histogram!("surch_dbg_fsort_matched").record(ids.len() as f64);
    let t_phase = Instant::now();

    // Scores of every match, aligned with `ids` (ascending internal id).
    // Two parallel vectors, 12 bytes per match, instead of `(u32, f64)`
    // pairs (16 bytes with padding) next to `ids`. CPU Lot 3b: only a
    // request whose score decides the selection fills the score vector —
    // `min_score` filters on it, a `_score` clause sorts on it. A field
    // sort that merely reports its scores (`track_scores`) scores the page
    // below; one that reads none prepares no scorer at all.
    let demand = score_demand(request);
    let mut ids = ids;
    let mut scores: Option<Vec<f64>> = if demand == ScoreDemand::RequiredForSelection {
        let Some(scores) = score_internal_ids(state, index, query, &ctx, snapshot, &ids)? else {
            return Ok(None);
        };
        let elapsed = t_phase.elapsed();
        metrics::histogram!("surch_dbg_fsort_score_us").record(elapsed.as_micros() as f64);
        // Lot 0b: the same region, under the path label (`fsort_score_us`
        // stays the unlabelled series of this path only).
        search_phases::add_phase_elapsed(Phase::Scoring, elapsed);
        Some(scores)
    } else {
        None
    };
    // `min_score`, applied in place (the general path retains after scoring,
    // before sorting).
    if let Some(min) = request.min_score {
        // `score_demand` makes `min_score` a selection consumer, so the
        // scores are there.
        let scores = scores.as_mut().expect("min_score reads every score");
        let mut kept = 0;
        for position in 0..ids.len() {
            Stage::Scoring.at(position)?;
            if !below_min_score(scores[position], min) {
                ids[kept] = ids[position];
                scores[kept] = scores[position];
                kept += 1;
            }
        }
        ids.truncate(kept);
        scores.truncate(kept);
        ids.shrink_to_fit();
        scores.shrink_to_fit();
    }

    let t_phase = Instant::now();
    let mapping = state.index_mapping(index);
    // Stored sub-field clauses read their key from the write-time column
    // (once per request, by internal id) instead of a whole-index projection
    // map keyed by public id: the map cost O(index) per query and was
    // the matchID replay OOM even for an empty conjunction.
    let stored_clauses: Vec<bool> = request
        .sort
        .iter()
        .map(|clause| {
            clause.field != "_score"
                && mapped_integer_type(mapping.as_ref(), &clause.field).is_none()
                && state.has_subfield_column(index, &clause.field)
        })
        .collect();
    let normalizers: Vec<_> = request
        .sort
        .iter()
        .map(|clause| {
            (
                mapping
                    .as_ref()
                    .and_then(|m| keyword_normalizer(m, &clause.field)),
                mapping
                    .as_ref()
                    .and_then(|m| keyword_ignore_above(m, &clause.field)),
                mapped_integer_type(mapping.as_ref(), &clause.field),
            )
        })
        .collect();
    let clauses = &request.sort;
    let ordering = |left: &FieldSortRanked, right: &FieldSortRanked| {
        for ((clause, left), right) in clauses.iter().zip(&left.keys).zip(&right.keys) {
            let ordering = compare_sort_keys(left, right, clause);
            if ordering != std::cmp::Ordering::Equal {
                return ordering;
            }
        }
        left.id.cmp(&right.id)
    };
    // Sort lot 1: a single clause on a field whose every value is one
    // verbatim term is ordered by walking its terms (no `_source` read
    // per match); otherwise every match's key is read from `_source`.
    let walked = match ordered_sort_field(state, index, request) {
        Some((field, descending)) => {
            #[allow(unused_mut)]
            let mut max_postings = ids
                .len()
                .saturating_mul(ORDERED_SORT_POSTINGS_PER_MATCH)
                .max(1 << 20);
            #[cfg(test)]
            if let Some(max) = ORDERED_SORT_MAX_POSTINGS.with(std::cell::Cell::get) {
                max_postings = max;
            }
            // Round-4 P2: a failed read during the ordered walk is the
            // 500 (propagated by `ordered_term_window`), not a decline
            // to the `_source` sort-key path below.
            state.ordered_term_window(index, field, descending, &ids, limit, max_postings)?
        }
        None => None,
    };
    if let Some(order) = walked {
        // Every walked id is one of `ids`; otherwise keep the key path.
        let window: Option<Vec<FieldSortRanked>> = {
            let _selection = PhaseTimer::start(Phase::Selection);
            order
                .into_iter()
                .skip(from)
                .take(size)
                .map(|id| {
                    let position = ids.binary_search(&id).ok()?;
                    Some(FieldSortRanked {
                        keys: Vec::new(),
                        id,
                        score: scores.as_ref().map_or(0.0, |scores| scores[position]),
                    })
                })
                .collect()
        };
        let Some(mut window) = window else {
            return Ok(None);
        };
        let total = ids.len() as u64;
        drop(ids);
        drop(scores);
        let elapsed = t_phase.elapsed();
        metrics::histogram!("surch_dbg_fsort_keys_us").record(elapsed.as_micros() as f64);
        search_phases::add_phase_elapsed(Phase::SortKeys, elapsed);
        let t_phase = Instant::now();
        // CPU Lot 3b: `track_scores` scores the page, nothing before it.
        // That cost is the `Scoring` phase's; it is subtracted from the
        // legacy `fsort_window_us` below so one measurement is not
        // recorded twice (review P2).
        let t_scoring = Instant::now();
        if demand == ScoreDemand::Returned
            && !score_page(state, index, Some(query), None, &ctx, snapshot, &mut window)?
        {
            return Ok(None);
        }
        let scoring_elapsed = t_scoring.elapsed();
        let Some(response) = field_sort_response(
            state,
            index,
            request,
            mapping.as_ref(),
            window,
            total,
            started_at,
        )?
        else {
            return Ok(None);
        };
        metrics::histogram!("surch_dbg_fsort_window_us").record(
            t_phase
                .elapsed()
                .saturating_sub(scoring_elapsed)
                .as_micros() as f64,
        );
        metrics::counter!("surch_field_sort_ordered_terms_total").increment(1);
        #[cfg(test)]
        ORDERED_SORT_SERVED.with(|cell| cell.set(cell.get().saturating_add(1)));
        return Ok(Some(response));
    }
    let mut topn = TopN::new(limit, ordering);
    // A match whose document can no longer be read is dropped, as the
    // general path drops it at hydration; it then does not count either.
    let mut total: u64 = 0;
    // `compare_values` is a total order only between scalars of one kind
    // (numbers, strings or booleans); between an array and a scalar, or two
    // scalar kinds, it answers `Equal`, which with the id tie-break is not
    // transitive. The general path's stable sort and this `TopN` can then
    // disagree, so such a field declines this path (per clause: the scalar
    // kind seen first).
    let mut clause_kinds: Vec<Option<u8>> = vec![None; clauses.len()];
    let chunk_len = field_sort_key_chunk();
    // `_source` is read only when a non-stored clause needs it; stored
    // sub-field keys and `_score` keys come from the column / the scores.
    let sources_needed = clauses
        .iter()
        .zip(&stored_clauses)
        .any(|(clause, stored)| clause.field != "_score" && !stored);
    // P1: each stored column is materialised at most once per request
    // (one codes+dict snapshot), however many chunks follow — never one
    // whole-column read per chunk. A column that cannot be read back is
    // the ES-shaped 500, never a decline to a path that would answer
    // from silently emptied values. `size: 0` reads no column at all.
    let mut stored_snapshots: Vec<Option<SubfieldValuesSnapshot>> =
        Vec::with_capacity(clauses.len());
    if size != 0 {
        for (clause, stored) in clauses.iter().zip(&stored_clauses) {
            if !stored {
                stored_snapshots.push(None);
                continue;
            }
            match state
                .subfield_snapshot_for_ids(index, &clause.field, &ids)
                .map_err(|error| keyword_column_error(index, &error))?
            {
                Some(snapshot) => stored_snapshots.push(Some(snapshot)),
                None => return Ok(None),
            }
        }
    }
    for (chunk_index, chunk_ids) in ids.chunks(chunk_len).enumerate() {
        Stage::Scoring.check()?;
        // `size: 0` (empty window) still owes the total — counted over
        // the exact candidate chunk, with no key extraction, no column
        // snapshot and no `_source` hydration.
        if size == 0 {
            total += chunk_ids.len() as u64;
            continue;
        }
        let hydrated: Vec<(u32, StoredDocument)> = if sources_needed {
            state
                .sources_with_internal_ids(index, chunk_ids)
                .into_iter()
                .map(|(id, source)| {
                    let doc = StoredDocument {
                        index: index.to_owned(),
                        id: String::new(),
                        source,
                    };
                    (id, doc)
                })
                .collect()
        } else {
            chunk_ids
                .iter()
                .map(|&id| {
                    (
                        id,
                        StoredDocument {
                            index: index.to_owned(),
                            id: String::new(),
                            source: std::sync::Arc::new(Value::Null),
                        },
                    )
                })
                .collect()
        };
        for (id, doc) in hydrated {
            let Ok(position) = chunk_ids.binary_search(&id) else {
                continue;
            };
            let score = scores.as_ref().map_or(0.0, |scores| {
                scores
                    .get(
                        chunk_index
                            .saturating_mul(chunk_len)
                            .saturating_add(position),
                    )
                    .copied()
                    .unwrap_or(0.0)
            });
            let document = ScoredDocument { doc, score };
            let mut keys = Vec::with_capacity(clauses.len());
            for (((clause, (normalizer, ignore_above, integer_type)), seen), stored) in clauses
                .iter()
                .zip(&normalizers)
                .zip(&mut clause_kinds)
                .zip(&stored_snapshots)
            {
                let key = sort_key_for_clause(
                    &document,
                    clause,
                    normalizer.as_ref(),
                    *ignore_above,
                    *integer_type,
                    stored.as_ref().map(|snapshot| snapshot.value_for_id(id)),
                );
                if let SortKey::Field(Some(value)) = &key {
                    let kind = match value {
                        Value::Number(_) => 0,
                        Value::String(_) => 1,
                        Value::Bool(_) => 2,
                        _ => return Ok(None),
                    };
                    if *seen.get_or_insert(kind) != kind {
                        return Ok(None);
                    }
                }
                keys.push(key);
            }
            total += 1;
            topn.push(FieldSortRanked {
                keys,
                id,
                score: document.score,
            });
        }
    }
    drop(ids);
    drop(scores);
    let elapsed = t_phase.elapsed();
    metrics::histogram!("surch_dbg_fsort_keys_us").record(elapsed.as_micros() as f64);
    search_phases::add_phase_elapsed(Phase::SortKeys, elapsed);
    let t_phase = Instant::now();

    let mut window: Vec<FieldSortRanked> = {
        let _selection = PhaseTimer::start(Phase::Selection);
        topn.into_sorted_vec()
            .into_iter()
            .skip(from)
            .take(size)
            .collect()
    };
    // CPU Lot 3b: `track_scores` scores the page, nothing before it. That
    // cost is the `Scoring` phase's; it is subtracted from the legacy
    // `fsort_window_us` below so one measurement is not recorded twice
    // (review P2).
    let t_scoring = Instant::now();
    if demand == ScoreDemand::Returned
        && !score_page(state, index, Some(query), None, &ctx, snapshot, &mut window)?
    {
        return Ok(None);
    }
    let scoring_elapsed = t_scoring.elapsed();
    let response = field_sort_response(
        state,
        index,
        request,
        mapping.as_ref(),
        window,
        total,
        started_at,
    )?;
    metrics::histogram!("surch_dbg_fsort_window_us").record(
        t_phase
            .elapsed()
            .saturating_sub(scoring_elapsed)
            .as_micros() as f64,
    );
    Ok(response)
}

/// Sort lot 1: posting entries the ordered term walk may read per match
/// before it gives way to the `_source` path (one `_source` read costs
/// about as much as decoding a few hundred posting entries).
const ORDERED_SORT_POSTINGS_PER_MATCH: usize = 256;

/// Sort lot 1: the field and direction of a sort the ordered term walk
/// reproduces exactly: one clause, on a top-level (undotted) `keyword` or
/// `date` field without normalizer or `ignore_above`, whose every indexed
/// value is one JSON string indexed verbatim as its single term
/// (`DocValueKind::String`, recorded at index time). Then a document's
/// `_source` sort key is its term, documents without a term have no key
/// (missing sorts last), and ties fall to the ascending id, as in
/// [`run_topk_field_sort`]'s comparator.
fn ordered_sort_field<'r>(
    state: &AppState,
    index: &str,
    request: &'r SearchRequest,
) -> Option<(&'r str, bool)> {
    #[cfg(test)]
    if ORDERED_SORT_DISABLED.with(std::cell::Cell::get) {
        return None;
    }
    // Production switch: `SURCH_ORDERED_SORT=0` keeps the `_source` key path.
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ENABLED.get_or_init(|| {
        std::env::var("SURCH_ORDERED_SORT").map_or(true, |value| value.trim() != "0")
    }) {
        return None;
    }
    let [clause] = request.sort.as_slice() else {
        return None;
    };
    let field = clause.field.as_str();
    if field == "_score" || field.contains('.') {
        return None;
    }
    // CPU Lot 3a: the walk appends the documents without a term after the
    // others, and reads one term per document (`mode: min`). Any other
    // `missing` / `mode` keeps the `_source` key path, which compares the
    // clause itself.
    if clause.missing != SortMissing::Last || clause.mode.is_some() {
        return None;
    }
    let mapping = state.index_mapping(index)?;
    let mapped = mapping.resolve_field(field)?;
    if !matches!(mapped.field_type, FieldType::Keyword | FieldType::Date)
        || mapped.normalizer_name().is_some()
        || mapped.ignore_above.is_some()
    {
        return None;
    }
    let certified = state.with_search_reader(index, |reader| {
        reader.is_some_and(|reader| reader.doc_value_kind(field) == Some(DocValueKind::String))
    });
    certified.then_some((field, clause.order == SortOrder::Desc))
}

/// The page of a field-sorted top-K: hydrates only the window documents and
/// builds the hits (sort values from `_source`, as the general path).
/// `None` when a window document was deleted since it was ranked; a
/// stored column that cannot be read back is the ES-shaped 500.
fn field_sort_response(
    state: &AppState,
    index: &str,
    request: &SearchRequest,
    mapping: Option<&IndexMapping>,
    window: Vec<FieldSortRanked>,
    total: u64,
    started_at: Instant,
) -> Result<Option<SearchResponse>, OpenSearchError> {
    // Lot 0b: `_source` reads and hit building of the window, under the
    // path label; the caller's `fsort_window_us` covers this plus selection.
    let _hydration = PhaseTimer::start(Phase::Hydration);
    let window_ids: Vec<u32> = window.iter().map(|ranked| ranked.id).collect();
    let mut documents: HashMap<u32, StoredDocument> = if window_ids.is_empty() {
        HashMap::new()
    } else {
        state
            .documents_with_internal_ids(index, &window_ids)
            .into_iter()
            .collect()
    };
    // A window document deleted since its sort key was read: the ranking no
    // longer reflects one state of the index; let the general path answer
    // from a single read instead.
    if documents.len() != window_ids.len() {
        return Ok(refuse(FallbackReason::DeletedSinceRanking));
    }
    // Sort values read the stored sub-field projection of the WINDOW
    // only (fetched by internal id, keyed back by public id for
    // `SortValueContext`) — never a whole-index projection map.
    let projections = window_subfield_projections(state, index, request, &window_ids, &documents)?;
    // CPU Lot 3a: a `_score` clause or `track_scores` makes the score
    // observable; `max_score` is then the best score of the page.
    let show_score = reports_field_sort_score(request);
    let max_score = tracked_max_score(request, window.iter().map(|ranked| ranked.score));
    let sort_values = SortValueContext::new(&request.sort, mapping, &projections);
    let hits: Vec<Value> = window
        .iter()
        .filter_map(|ranked| {
            let scored = ScoredDocument {
                doc: documents.remove(&ranked.id)?,
                score: ranked.score,
            };
            let mut hit = build_hit(
                &scored.doc,
                request.source.as_ref(),
                show_score.then_some(scored.score),
                request.highlight.as_ref(),
                request.query.as_ref(),
            );
            append_sort_values(&mut hit, sort_values.values(&scored));
            Some(hit)
        })
        .collect();
    metrics::counter!("surch_field_sort_topk_total").increment(1);
    #[cfg(test)]
    FIELD_SORT_TOPK_SERVED.with(|cell| cell.set(cell.get().saturating_add(1)));
    let total_summary = resolve_total_hits(total, request.track_total_hits.as_ref());
    let mut response = build_search_response_with_total(
        hits,
        total_summary,
        started_at.elapsed().as_millis() as u64,
    );
    response.hits.max_score = max_score;
    Ok(Some(response))
}

/// The stored sub-field values of the hydrated window documents only,
/// as a [`SubfieldProjections`] keyed by public id (the shape
/// `SortValueContext` reads). One bounded column read per distinct
/// dotted sort field; a read failure is the ES-shaped 500.
fn window_subfield_projections(
    state: &AppState,
    index: &str,
    request: &SearchRequest,
    window_ids: &[u32],
    documents: &HashMap<u32, StoredDocument>,
) -> Result<SubfieldProjections, OpenSearchError> {
    let mut projections = SubfieldProjections::default();
    if window_ids.is_empty() {
        return Ok(projections);
    }
    let mut fields: Vec<&str> = Vec::new();
    for clause in &request.sort {
        if clause.field != "_score"
            && clause.field.contains('.')
            && !fields.contains(&clause.field.as_str())
        {
            fields.push(clause.field.as_str());
        }
    }
    for field in fields {
        if !state.has_subfield_column(index, field) {
            continue;
        }
        let values = state
            .subfield_values_for_ids(index, field, window_ids)
            .map_err(|error| keyword_column_error(index, &error))?;
        if let Some(values) = values {
            let mut by_public_id = BTreeMap::new();
            for (id, value) in window_ids.iter().zip(values) {
                if let Some(value) = value {
                    if let Some(document) = documents.get(id) {
                        by_public_id.insert(document.id.clone(), value);
                    }
                }
            }
            projections.by_field.insert(field.to_owned(), by_public_id);
        }
    }
    Ok(projections)
}

/// Where one sort clause of [`run_topk_keyword_sort`] reads its key.
enum KeywordClauseSource {
    Score,
    /// Index into the request's distinct stored column fields.
    Column(usize),
    /// Top-level keyword field: key read from `_source` (chunked),
    /// normaliser and `ignore_above` applied, arrays reduced to the
    /// ES min (asc) / max (desc).
    Source {
        normalizer: Option<ResolvedAnalyzer>,
        ignore_above: Option<i32>,
    },
}

/// The scalar key of a top-level keyword clause: `null` and empty
/// arrays are missing, an array reduces to its minimum ascending /
/// maximum descending (ES default `sort.mode`), every element passing
/// the field normalizer first (the doc-value reading).
fn picked_keyword_value(
    raw: Option<&Value>,
    order: SortOrder,
    normalizer: Option<&ResolvedAnalyzer>,
) -> Option<Value> {
    let normalize = |value: &Value| match normalizer {
        Some(analyzer) => normalize_sort_value(value, analyzer),
        None => value.clone(),
    };
    match raw? {
        Value::Null => None,
        Value::Array(items) => items
            .iter()
            .filter(|item| !item.is_null())
            .map(normalize)
            .reduce(|best, item| {
                let ordering = compare_values(&item, &best);
                let better = match order {
                    SortOrder::Asc => ordering.is_lt(),
                    SortOrder::Desc => ordering.is_gt(),
                };
                if better {
                    item
                } else {
                    best
                }
            }),
        other => Some(normalize(other)),
    }
}

fn empty_field_sort_response(
    request: &SearchRequest,
    total: u64,
    started_at: Instant,
) -> SearchResponse {
    build_search_response_with_total(
        Vec::new(),
        resolve_total_hits(total, request.track_total_hits.as_ref()),
        started_at.elapsed().as_millis() as u64,
    )
}

/// Bounded top-K for a keyword field sort (the deces-backend
/// `[{NOM.raw: asc}, {PRENOM.raw: asc}]` shape).
///
/// Root cause it fixes (matchID replay, run D): the sort used to build
/// whole-index per-document structures — the stored sub-field
/// projection maps (one `BTreeMap<String, String>` over every document
/// per sort field; the general path builds them over the matched
/// documents only for small matched sets, PR #32 round 3) and,
/// on the general path, a full `_source` hydration of every match —
/// before or regardless of the query's own candidate intersection. A
/// conjunction whose result is EMPTY therefore still materialised the
/// broad clause's world and OOMed at 4608 MiB, where ES answers 0 hits
/// in 28 ms.
///
/// This path inverts the order: the exact candidate set is resolved
/// FIRST (postings intersection; an empty set answers at once, no
/// column is read, no score is computed for sorting), `min_score` is
/// applied, then sort keys stream into a `from + size` [`TopN`]: from
/// the write-time keyword columns segment by segment when every
/// clause is a stored sub-field (each touched column read exactly
/// once, no `_source` hydration), or in bounded chunks (column values
/// and the chunk's `_source`) for a mixed sort. Memory is
/// O(from + size + per-key column) plus the candidate id set itself.
///
/// Ties break on the next clause, then ascending internal id (Lucene
/// doc order); missing values sort last in both orders; a
/// multi-valued top-level keyword reduces to its min/max. Scoring is
/// computed only when a `_score` clause or `min_score` needs it, and
/// only from internal ids exactly as [`run_topk_field_sort`] does. A
/// column that cannot be read back is the ES-shaped 500.
fn run_topk_keyword_sort(
    state: &AppState,
    indices: &[String],
    request: &SearchRequest,
    constant_score: Option<f64>,
    started_at: Instant,
) -> Result<Option<SearchResponse>, OpenSearchError> {
    #[cfg(test)]
    if KEYWORD_SORT_TOPK_DISABLED.with(std::cell::Cell::get) {
        return Ok(refuse(FallbackReason::TestDisabled));
    }
    if indices.len() != 1 {
        return Ok(refuse(FallbackReason::MultipleIndices));
    }
    if request.sort.is_empty() || is_default_score_sort(&request.sort) {
        return Ok(refuse(FallbackReason::NonScoreSort));
    }
    if request.highlight.is_some() {
        return Ok(refuse(FallbackReason::Highlight));
    }
    if !request.aggs.is_empty() {
        return Ok(refuse(FallbackReason::Aggregations));
    }
    let index = &indices[0];
    let Some(mapping) = state.index_mapping(index) else {
        return Ok(refuse(FallbackReason::SortFieldUnsupported));
    };
    let mut column_fields: Vec<String> = Vec::new();
    let mut sources: Vec<KeywordClauseSource> = Vec::with_capacity(request.sort.len());
    let mut has_column = false;
    let mut has_score = false;
    let mut has_source = false;
    let mut has_keyword = false;
    // CPU Lot 3a: an explicit `sort.mode` is a reduction this path does not
    // redo (a stored column was already reduced at index time), so the
    // reference path answers instead of this path's own default order.
    if request.sort.iter().any(|clause| clause.mode.is_some()) {
        return Ok(refuse(FallbackReason::SortOptionUnsupported));
    }
    for clause in &request.sort {
        if clause.field == "_score" {
            sources.push(KeywordClauseSource::Score);
            has_score = true;
            continue;
        }
        let Some(resolved) = mapping.resolve_field(&clause.field) else {
            return Ok(refuse(FallbackReason::SortFieldUnsupported));
        };
        if resolved.field_type != FieldType::Keyword {
            return Ok(refuse(FallbackReason::SortFieldUnsupported));
        }
        has_keyword = true;
        if state.has_subfield_column(index, &clause.field) {
            let slot = match column_fields
                .iter()
                .position(|field| field == &clause.field)
            {
                Some(slot) => slot,
                None => {
                    column_fields.push(clause.field.clone());
                    column_fields.len() - 1
                }
            };
            sources.push(KeywordClauseSource::Column(slot));
            has_column = true;
        } else {
            sources.push(KeywordClauseSource::Source {
                normalizer: keyword_normalizer(&mapping, &clause.field),
                ignore_above: keyword_ignore_above(&mapping, &clause.field),
            });
            has_source = true;
        }
    }
    // A request without a keyword sort clause keeps main's path
    // exactly: the default `_score` sort already declined above, and a
    // pure `_score` sort (ascending, or several `_score` clauses) must
    // not be intercepted here either — main's score paths
    // (`run_topk_search` / exact-bool / exact-prefix / general, with
    // their prefix-aware scoring) own it. Date and numeric clauses
    // already declined per clause above, so date sorts keep
    // [`run_topk_field_sort`]'s path as on main.
    if !has_keyword {
        return Ok(refuse(FallbackReason::NonKeywordSort));
    }
    let query = request.query.as_ref();
    // A top-level-only sort under a bool/function_score/fuzzy root is
    // [`run_topk_field_sort`]'s territory (ordered term walk, then
    // chunked keys): this path serves it only for the query shapes
    // that path declines, and every shape carrying a stored column.
    if !has_column
        && matches!(
            query,
            Some(
                SearchQuery::Bool { .. }
                    | SearchQuery::FunctionScore { .. }
                    | SearchQuery::Fuzzy { .. }
            )
        )
    {
        return Ok(refuse(FallbackReason::NotColumnBacked));
    }
    // CPU Lot 3b: the score demand decides who reads the score. Only a
    // score-clause sort, a `_score` clause or `min_score` scores every
    // candidate (the score decides the selection); `track_scores` scores
    // the page after selection (3a); anything else scores nothing.
    let demand = score_demand(request);
    let scoring_needed = demand == ScoreDemand::RequiredForSelection;
    let ctx = CandidateCtx::new(state, index);
    let effective_constant = constant_score
        .or_else(|| query.and_then(constant_match_all_score))
        .or_else(|| query.is_none().then_some(1.0));

    // The matching set FIRST: postings intersection (or every live
    // document for a match-everything query). Nothing per-document
    // for sorting exists before this point.
    let all_live = query.is_none() || query.is_some_and(matches_every_document);
    let snapshot = if demand != ScoreDemand::None && !all_live {
        state.scoring_postings_snapshot(index)
    } else {
        None
    };
    let mut ids: Vec<u32> = if all_live {
        state.with_search_reader(index, |reader| {
            reader.map_or_else(Vec::new, |reader| reader.live_doc_bitset().iter().collect())
        })
    } else {
        let Some(query) = query else {
            return Ok(refuse(FallbackReason::MissingQuery));
        };
        if !candidate_set_is_exact(query, &ctx) {
            return Ok(refuse(FallbackReason::CandidatesNotExact));
        }
        let Some(candidates) = posting_candidates(&ctx, query, None)? else {
            return Ok(refuse(FallbackReason::CandidatesUnresolved));
        };
        if !candidates.exact {
            return Ok(refuse(FallbackReason::CandidatesNotExact));
        }
        candidates.ids
    };
    if ids.is_empty() {
        #[cfg(test)]
        KEYWORD_SORT_TOPK_SERVED.with(|cell| cell.set(cell.get().saturating_add(1)));
        return Ok(Some(empty_field_sort_response(request, 0, started_at)));
    }

    // Scores only when the sort or `min_score` actually reads them.
    let mut scores: Option<Vec<f64>> = if !scoring_needed {
        None
    } else if let Some(constant) = effective_constant.filter(|_| all_live) {
        Some(vec![constant; ids.len()])
    } else {
        let Some(query) = query else {
            return Ok(refuse(FallbackReason::MissingQuery));
        };
        if !is_scoring_query(query) {
            return Ok(refuse(FallbackReason::UnsupportedShape));
        }
        if scoring_needs_source(query, &ctx) {
            return Ok(refuse(FallbackReason::ScoringNeedsSource));
        }
        let scoring_timer = PhaseTimer::start(Phase::Scoring);
        let Some(scored) = score_internal_ids(state, index, query, &ctx, snapshot, &ids)? else {
            return Ok(None);
        };
        drop(scoring_timer);
        Some(scored)
    };
    if let Some(min) = request.min_score {
        let scores = scores.as_mut().expect("min_score needs scores");
        let mut kept = 0;
        for position in 0..ids.len() {
            Stage::Scoring.at(position)?;
            if !below_min_score(scores[position], min) {
                ids[kept] = ids[position];
                scores[kept] = scores[position];
                kept += 1;
            }
        }
        ids.truncate(kept);
        scores.truncate(kept);
        ids.shrink_to_fit();
        scores.shrink_to_fit();
        if ids.is_empty() {
            #[cfg(test)]
            KEYWORD_SORT_TOPK_SERVED.with(|cell| cell.set(cell.get().saturating_add(1)));
            return Ok(Some(empty_field_sort_response(request, 0, started_at)));
        }
    }
    // `size: 0`: no key extraction, no column read, no `_source`
    // hydration — the exact match count (after `min_score`) is the
    // whole answer.
    if request.size == Some(0) {
        #[cfg(test)]
        KEYWORD_SORT_TOPK_SERVED.with(|cell| cell.set(cell.get().saturating_add(1)));
        return Ok(Some(empty_field_sort_response(
            request,
            ids.len() as u64,
            started_at,
        )));
    }
    let scores_ref: &[f64] = scores.as_deref().unwrap_or(&[]);
    let score_at = |position: usize| scores_ref.get(position).copied().unwrap_or(0.0);

    let from = usize::try_from(request.from.unwrap_or(0)).unwrap_or(usize::MAX);
    let size = usize::try_from(request.size.unwrap_or(10)).unwrap_or(usize::MAX);
    let limit = requested_hit_window_limit(from, size);
    let clauses = &request.sort;
    let ordering = |left: &FieldSortRanked, right: &FieldSortRanked| {
        for ((clause, left), right) in clauses.iter().zip(&left.keys).zip(&right.keys) {
            let ordering = compare_sort_keys(left, right, clause);
            if ordering != std::cmp::Ordering::Equal {
                return ordering;
            }
        }
        left.id.cmp(&right.id)
    };
    let mut topn = TopN::new(limit, ordering);
    // Lot 0b: key extraction owns its own phase, separate from selection and
    // hydration — the three costs the CPU campaign needs to tell apart.
    let sort_keys_timer = PhaseTimer::start(Phase::SortKeys);
    let total: u64;
    if has_source {
        // Mixed sort: chunked `_source` keys, stored values from the
        // columns. P1: each column is materialised at most once per
        // request (one codes+dict snapshot before the chunk loop) —
        // never one whole-column read per chunk.
        let mut snapshots: Vec<SubfieldValuesSnapshot> = Vec::with_capacity(column_fields.len());
        for field in &column_fields {
            match state
                .subfield_snapshot_for_ids(index, field, &ids)
                .map_err(|error| keyword_column_error(index, &error))?
            {
                Some(snapshot) => snapshots.push(snapshot),
                None => return Ok(refuse(FallbackReason::ColumnUnavailable)),
            }
        }
        let mut clause_kinds: Vec<Option<u8>> = vec![None; clauses.len()];
        let chunk_len = field_sort_key_chunk();
        for (start, chunk_ids) in ids
            .chunks(chunk_len)
            .enumerate()
            .map(|(index, chunk)| (index.saturating_mul(chunk_len), chunk))
        {
            Stage::Scoring.check()?;
            for (id, source) in state.sources_with_internal_ids(index, chunk_ids) {
                let Ok(position) = chunk_ids.binary_search(&id) else {
                    continue;
                };
                let mut keys = Vec::with_capacity(clauses.len());
                for (slot, (clause, source_kind)) in clauses.iter().zip(&sources).enumerate() {
                    let key = match source_kind {
                        KeywordClauseSource::Score => SortKey::Score(score_at(start + position)),
                        KeywordClauseSource::Column(column) => SortKey::Field(
                            snapshots[*column]
                                .value_for_id(id)
                                .map(|text| Value::String(text.to_owned())),
                        ),
                        KeywordClauseSource::Source {
                            normalizer,
                            ignore_above,
                        } => {
                            let raw = lookup_sort_value(&source, &clause.field);
                            let kept = ignore_above.map(|limit| {
                                raw.and_then(|value| drop_ignored_values(value, limit))
                            });
                            let raw = match &kept {
                                Some(kept) => kept.as_ref(),
                                None => raw,
                            };
                            let picked =
                                picked_keyword_value(raw, clause.order, normalizer.as_ref());
                            if let Some(value) = &picked {
                                let kind = match value {
                                    Value::Number(_) => 0,
                                    Value::String(_) => 1,
                                    Value::Bool(_) => 2,
                                    _ => return Ok(refuse(FallbackReason::SourceKindMixed)),
                                };
                                if *clause_kinds[slot].get_or_insert(kind) != kind {
                                    return Ok(refuse(FallbackReason::SourceKindMixed));
                                }
                            }
                            SortKey::Field(picked)
                        }
                    };
                    keys.push(key);
                }
                topn.push(FieldSortRanked {
                    keys,
                    id,
                    score: score_at(start + position),
                });
            }
        }
        // `total` counts every match (after `min_score`), not only the
        // documents whose `_source` could be re-read for a key.
        total = ids.len() as u64;
    } else {
        // Every clause is `_score` or a stored column: one streaming
        // pass over the candidates, each touched segment column read
        // exactly once, no `_source` hydration at all.
        total = ids.len() as u64;
        let column_refs: Vec<&str> = column_fields.iter().map(String::as_str).collect();
        let mut position = 0_usize;
        let found = state
            .for_each_subfield_values(index, &column_refs, &ids, |id, values| {
                let mut keys = Vec::with_capacity(sources.len());
                for source_kind in &sources {
                    keys.push(match source_kind {
                        KeywordClauseSource::Score => SortKey::Score(score_at(position)),
                        KeywordClauseSource::Column(column) => SortKey::Field(
                            values[*column].map(|text| Value::String(text.to_owned())),
                        ),
                        KeywordClauseSource::Source { .. } => {
                            unreachable!("the streaming pass has no _source clause")
                        }
                    });
                }
                topn.push(FieldSortRanked {
                    keys,
                    id,
                    score: score_at(position),
                });
                position += 1;
            })
            .map_err(|error| keyword_column_error(index, &error))?;
        if found.iter().any(|present| !present) {
            return Ok(refuse(FallbackReason::ColumnUnavailable));
        }
    }
    drop(sort_keys_timer);

    let selection_timer = PhaseTimer::start(Phase::Selection);
    let mut window: Vec<FieldSortRanked> = topn
        .into_sorted_vec()
        .into_iter()
        .skip(from)
        .take(size)
        .collect();
    let window_ids: Vec<u32> = window.iter().map(|ranked| ranked.id).collect();
    drop(selection_timer);
    // CPU Lot 3b: `track_scores` scores the page after the sort, nothing
    // before it — the score never decides the order here.
    if demand == ScoreDemand::Returned {
        let constant = if all_live { effective_constant } else { None };
        if !score_page(state, index, query, constant, &ctx, snapshot, &mut window)? {
            return Ok(None);
        }
    }
    search_phases::record_temp_bytes(search_phases::id_vector_bytes(window.len() as u64));
    let hydration_timer = PhaseTimer::start(Phase::Hydration);
    let mut documents: HashMap<u32, StoredDocument> = if window_ids.is_empty() {
        HashMap::new()
    } else {
        state
            .documents_with_internal_ids(index, &window_ids)
            .into_iter()
            .collect()
    };
    drop(hydration_timer);
    if documents.len() != window_ids.len() {
        // Deleted since ranking: let the general path answer from one
        // read of the index.
        return Ok(refuse(FallbackReason::DeletedSinceRanking));
    }
    // CPU Lot 3a: a `_score` clause or `track_scores` makes the score
    // observable, and then `max_score` is the best score of the page.
    let show_score = has_score || request.track_scores == Some(true);
    let max_score = tracked_max_score(request, window.iter().map(|ranked| ranked.score));
    let hits: Vec<Value> = window
        .iter()
        .map(|ranked| {
            let document = documents
                .remove(&ranked.id)
                .expect("window documents checked above");
            let mut hit = build_hit(
                &document,
                request.source.as_ref(),
                show_score.then_some(ranked.score),
                None,
                query,
            );
            let sort_values: Vec<Value> = ranked
                .keys
                .iter()
                .zip(clauses)
                .map(|(key, clause)| match key {
                    SortKey::Score(score) => Value::from(*score),
                    // CPU Lot 3a review (P1-3): a document without a value
                    // reports the clause's `missing`, as the reference path
                    // renders it — never a bare `null` beside the declared
                    // value the ordering used.
                    SortKey::Field(value) => keyword_sort_value(value.as_ref(), clause),
                })
                .collect();
            append_sort_values(&mut hit, sort_values);
            hit
        })
        .collect();
    metrics::counter!("surch_keyword_sort_topk_total").increment(1);
    #[cfg(test)]
    KEYWORD_SORT_TOPK_SERVED.with(|cell| cell.set(cell.get().saturating_add(1)));
    let mut response = build_search_response_with_total(
        hits,
        resolve_total_hits(total, request.track_total_hits.as_ref()),
        started_at.elapsed().as_millis() as u64,
    );
    response.hits.max_score = max_score;
    Ok(Some(response))
}

/// Réduit seulement une racine `bool.must` de deux `match` sans autre clause;
/// tout écart doit garder le scorer générique comme référence.
fn reduce_direct_must_conjunction(query: &SearchQuery) -> Option<[(&str, &str); 2]> {
    let SearchQuery::Bool {
        must,
        filter,
        must_not,
        should,
        boost,
        ..
    } = query
    else {
        return None;
    };
    if *boost != 1.0 || !filter.is_empty() || !must_not.is_empty() || !should.is_empty() {
        return None;
    }
    let [first, second] = must.as_slice() else {
        return None;
    };
    let (
        SearchQuery::Match {
            field: first_field,
            value: first_value,
            ..
        },
        SearchQuery::Match {
            field: second_field,
            value: second_value,
            ..
        },
    ) = (first, second)
    else {
        return None;
    };
    if first_field == second_field && first_value == second_value {
        // L7: one Lucene clause with a summed boost (BooleanQuery.java:429-459).
        return None;
    }
    Some([
        (first_field.as_str(), first_value.as_str()),
        (second_field.as_str(), second_value.as_str()),
    ])
}

/// Reduce the deces `bool`/`function_score` shape to its required single-clause
/// `(field, value)` leaves (every leaf must match — a conjunction), or `None`
/// when the query is not that exact shape. Used by [`run_topk_exact_bool`] to
/// take the fused-scoring fast path (#18); anything it does not recognise falls
/// back to the generic per-candidate scorer, so this only needs to RECOGNISE
/// the shape — never to be exhaustive, and never to change a result.
///
/// Recognised: `function_score{}` (no functions, boost 1) and `bool` wrappers
/// (boost 1, no `filter`/`must_not`) collapsing either a single `must` child or
/// a terminal `should`-conjunction (`minimum_should_match == n_should`, no
/// `must`) down to single-token `match` leaves. The single-token / custom-field
/// checks live in `fused_conjunction_scores`, which declines (so the generic
/// path runs) when they do not hold.
fn reduce_deces_conjunction(query: &SearchQuery) -> Option<Vec<(&str, &str)>> {
    let mut out = Vec::new();
    if !reduce_deces_conjunction_into(query, &mut out, true) || out.is_empty() {
        return None;
    }
    // L7: two identical leaves are ONE Lucene clause with a summed boost
    // ("Deduplicate MUST clauses", BooleanQuery.java:429-459), which the
    // fused per-leaf sum does not model: the generic scorer handles it.
    let duplicated = out
        .iter()
        .enumerate()
        .any(|(index, leaf)| out[..index].contains(leaf));
    (!duplicated).then_some(out)
}

fn reduce_deces_conjunction_into<'q>(
    query: &'q SearchQuery,
    out: &mut Vec<(&'q str, &'q str)>,
    allow_group: bool,
) -> bool {
    match query {
        SearchQuery::FunctionScore {
            inner,
            boost,
            functions,
            ..
        } => {
            functions.is_empty()
                && *boost == 1.0
                && reduce_deces_conjunction_into(inner, out, allow_group)
        }
        SearchQuery::Bool {
            must,
            filter,
            must_not,
            should,
            minimum_should_match,
            boost,
            ..
        } => {
            if *boost != 1.0 || !must_not.is_empty() || !filter.is_empty() {
                return false;
            }
            if should.is_empty() {
                // Pure single-child `must` wrapper (e.g. `function_score`'s
                // `bool.must[inner_bool]`).
                // A single-clause `BooleanQuery` rewrites to its clause
                // (BooleanQuery.rewrite 9.4.2): no extra rounding.
                must.len() == 1 && reduce_deces_conjunction_into(&must[0], out, allow_group)
            } else {
                // Terminal `should`-conjunction: every `should` required, no
                // `must`. L7: exactly ONE such group, of direct leaves — its
                // score is `(float)` of the `double` sum of the leaves
                // (WANDScorer / ConjunctionScorer), computed once by the
                // fused walk. A nested group would round its own sum first
                // (`(float)(a + b) + c`), which a flat fused sum cannot
                // reproduce, so it declines to the generic scorer.
                let single = should.len() == 1;
                (allow_group || single)
                    && must.is_empty()
                    && *minimum_should_match as usize == should.len()
                    && should.iter().all(|clause| {
                        reduce_deces_conjunction_into(clause, out, single && allow_group)
                    })
            }
        }
        SearchQuery::Match { field, value, .. } => {
            out.push((field.as_str(), value.as_str()));
            true
        }
        _ => false,
    }
}

/// Finalize the fused fast path: apply `min_score`, collect the top-K window,
/// hydrate the winners and build the response — the exact tail of
/// [`run_topk_exact_bool`], but fed the pre-computed `(score, doc_id)` pairs
/// from [`AppState::fused_conjunction_scores`] and hydrating through the state's
/// own read lock (the scores need no scoring guard).
fn finalize_fused_topk(
    state: &AppState,
    index: &str,
    request: &SearchRequest,
    scored: Vec<(f64, u32)>,
    from: usize,
    size: usize,
    started_at: Instant,
) -> Option<SearchResponse> {
    let limit = requested_hit_window_limit(from, size);
    // Chantier C1 : troisième recopie mot pour mot du comparateur, remplacée
    // par l'unique définition partagée.
    let mut topn = TopN::new(limit, scored_pair_ordering);
    let mut total: u64 = 0;
    let mut max_score = f64::NEG_INFINITY;
    for (slot, (score, id)) in scored.into_iter().enumerate() {
        Stage::Scoring.at(slot).ok()?;
        if request
            .min_score
            .is_some_and(|min| below_min_score(score, min))
        {
            continue;
        }
        total += 1;
        if score > max_score {
            max_score = score;
        }
        topn.push((score, id));
    }
    let window: Vec<(f64, u32)> = topn
        .into_sorted_vec()
        .into_iter()
        .skip(from)
        .take(size)
        .collect();
    let winner_ids: Vec<u32> = window.iter().map(|(_, id)| *id).collect();
    // Instrumentation (#20): isolate hydration + hit-building (the top-K
    // _source fetch / source-filter / serialise) from the top-K collection
    // loop above, to see whether the bool/full tail is the per-candidate
    // scoring or the per-query response build. Le temoin benchmark `size:0`
    // ne doit pas seulement donner une liste vide : il ne doit jamais appeler
    // `documents_by_internal_ids`, donc aucune lecture/decode de `_source`.
    let t_hydrate = std::time::Instant::now();
    let hydrated = if winner_ids.is_empty() {
        Vec::new()
    } else {
        state.documents_by_internal_ids(index, &winner_ids)
    };
    let hits: Vec<_> = window
        .iter()
        .zip(hydrated)
        .map(|((score, _), doc)| {
            build_hit(
                &doc,
                request.source.as_ref(),
                Some(*score),
                request.highlight.as_ref(),
                request.query.as_ref(),
            )
        })
        .collect();
    metrics::histogram!("surch_bool_hydrate_us").record(t_hydrate.elapsed().as_micros() as f64);
    let total_summary = resolve_total_hits(total, request.track_total_hits.as_ref());
    let mut response = build_search_response_with_total(
        hits,
        total_summary,
        started_at.elapsed().as_millis() as u64,
    );
    response.hits.max_score = (total > 0).then_some(max_score);
    Some(response)
}

/// `match_all` top-K shortcut. Since the query has no candidate filter
/// and assigns a constant score (`boost`, default 1.0), we only need
/// the `[from..from+size)` window of the index's natural document
/// order and the cheap document-count for `total`. No clones outside
/// the window, no full-corpus sort, no scoring loop.
///
/// L2b: `run_search` passes `scoring_enabled = true` for `match_all` (and
/// for a request without `query`): ES 8.6.1 reports the constant score
/// (`boost`, 1.0 by default) as `_score` and `max_score`.
fn run_topk_match_all(
    state: &AppState,
    index: &str,
    request: &SearchRequest,
    scoring_enabled: bool,
    constant_score: f64,
    started_at: Instant,
) -> SearchResponse {
    let from = usize::try_from(request.from.unwrap_or(0)).unwrap_or(usize::MAX);
    let size = usize::try_from(request.size.unwrap_or(10)).unwrap_or(usize::MAX);

    let total = state.document_count(index);
    let page = state.documents_paginated(index, from, size);
    let hits: Vec<Value> = page
        .iter()
        .map(|doc| {
            build_hit(
                doc,
                request.source.as_ref(),
                // match_all is non-scoring, but keep the conditional so a
                // future wrapper (e.g. function_score on match_all) sees
                // a uniform code path.
                scoring_enabled.then_some(constant_score),
                request.highlight.as_ref(),
                request.query.as_ref(),
            )
        })
        .collect();

    let total_summary = resolve_total_hits(total, request.track_total_hits.as_ref());
    let mut response = build_search_response_with_total(
        hits,
        total_summary,
        started_at.elapsed().as_millis() as u64,
    );
    // `max_score` mirrors the general path: `None` when scoring is
    // disabled, otherwise the constant boost. `compute_max_score` would
    // return `None` for an empty top-K window even when `total > 0`, so
    // we set it explicitly to stay consistent with the full-scan path.
    response.hits.max_score = if scoring_enabled && total > 0 {
        Some(constant_score)
    } else {
        None
    };
    response
}

/// MVP L1b: top-K for a query that matches every document with one
/// constant score (deces-backend wraps `match_all` as
/// `bool.must:[match_all]` or `bool.must:[function_score{bool{}}]`): only
/// the `[from, from+size)` window is hydrated, as for a root `match_all`,
/// instead of materialising and sorting the whole index. Same hits, scores,
/// order (natural doc order: all scores tie) and total as the general path;
/// a `min_score` above the constant score yields no hit.
fn run_topk_constant_match_all(
    state: &AppState,
    indices: &[String],
    request: &SearchRequest,
    scoring_enabled: bool,
    started_at: Instant,
) -> Option<SearchResponse> {
    if indices.len() != 1 {
        return refuse(FallbackReason::MultipleIndices);
    }
    if !is_default_score_sort(&request.sort) {
        return refuse(FallbackReason::NonScoreSort);
    }
    if request.highlight.is_some() {
        return refuse(FallbackReason::Highlight);
    }
    // L2b: no `query` is ES `match_all` (score 1.0), served the same way.
    let constant_score = match request.query.as_ref() {
        None => 1.0,
        Some(query) => {
            if !matches_every_document(query) {
                return refuse(FallbackReason::UnsupportedShape);
            }
            match constant_match_all_score(query) {
                Some(score) => score,
                None => return refuse(FallbackReason::UnsupportedShape),
            }
        }
    };
    if scoring_enabled
        && request
            .min_score
            .is_some_and(|min| below_min_score(constant_score, min))
    {
        let total_summary = resolve_total_hits(0, request.track_total_hits.as_ref());
        return Some(build_search_response_with_total(
            Vec::new(),
            total_summary,
            started_at.elapsed().as_millis() as u64,
        ));
    }
    Some(run_topk_match_all(
        state,
        &indices[0],
        request,
        scoring_enabled,
        constant_score,
        started_at,
    ))
}

fn topk_scored_documents(
    state: &AppState,
    index: &str,
    query: &SearchQuery,
    limit: usize,
) -> Result<Option<(Vec<ScoredDocument>, u64)>, OpenSearchError> {
    // Optimisations #7 + #8: the entire top-K query — candidate
    // resolution, scoring-context construction (with zero-copy borrowed
    // term stats), the scoring loop, and `_source` hydration — runs under
    // ONE scoped read guard. `ensure_terms_ready` is run up front by
    // `with_search_reader` (it may write-lock) so the read guard never
    // races a deferred-build write, and nothing inside the closure takes a
    // second lock.
    state.with_search_reader(index, |reader| {
        let Some(reader) = reader else {
            return Ok(None);
        };
        topk_scored_documents_inner(&reader, query, limit)
    })
}

/// Chantier C2 : le `match` mono-terme (moitié de la sonde aléatoire deces)
/// est servi par une seule lecture streamée des postings, qui alimente
/// directement un TopN borné à `limit` — aucune structure de taille `df`.
/// Tout le reste, et tout déclin, retombe INTÉGRALEMENT sur
/// [`topk_scored_documents_reference`], le chemin historique inchangé.
fn topk_scored_documents_inner(
    reader: &IndexReader<'_>,
    query: &SearchQuery,
    limit: usize,
) -> Result<Option<(Vec<ScoredDocument>, u64)>, OpenSearchError> {
    // `AND` mono-champ ne passe pas par `maxscore_match` mais par la boucle
    // générique `score_for_query` : hors périmètre, on n'y touche pas.
    let streame = match query {
        SearchQuery::Match {
            field,
            value,
            operator,
        } if *operator != MatchOperator::And => reader.single_term_match_topk(field, value, limit),
        _ => None,
    };
    if let Some((fenetre, total)) = streame {
        metrics::counter!("surch_dbg_c2_single_term_stream_total").increment(1);
        return Ok(hydrate_topk(reader, fenetre, total));
    }
    topk_scored_documents_reference(reader, query, limit)
}

/// Chemin historique, mot pour mot : rappel matérialisé, contexte de
/// scoring, MaxScore, puis top-K. Il reste la RÉFÉRENCE d'équivalence du
/// chantier C2 et le seul chemin pour toutes les formes que le streamé
/// décline.
fn topk_scored_documents_reference(
    reader: &IndexReader<'_>,
    query: &SearchQuery,
    limit: usize,
) -> Result<Option<(Vec<ScoredDocument>, u64)>, OpenSearchError> {
    let candidates: Vec<u32> = match query {
        SearchQuery::Match {
            field,
            value,
            operator,
        } => reader
            .match_hits_internal_checked(field, value, *operator == MatchOperator::And)
            .map_err(|error| term_read_error(reader.index_name(), field, value, error))?,
        SearchQuery::MultiMatch {
            query,
            fields,
            operator,
        } => {
            let mut matches = BTreeSet::new();
            for field in fields {
                matches.extend(
                    reader
                        .match_hits_internal_checked(field, query, *operator == MatchOperator::And)
                        .map_err(|error| {
                            term_read_error(reader.index_name(), field, query, error)
                        })?,
                );
            }
            matches.into_iter().collect()
        }
        _ => return Ok(None),
    };

    let total = candidates.len() as u64;
    if limit == 0 || candidates.is_empty() {
        return Ok(Some((Vec::new(), total)));
    }

    let mut scoring_context = SearchScoringContext::new_prepared(reader, query, None, None, true)?;
    if matches!(
        query,
        SearchQuery::Match {
            operator: MatchOperator::Or,
            ..
        } | SearchQuery::MultiMatch {
            operator: MatchOperator::Or,
            ..
        }
    ) {
        scoring_context.prepare_maxscore()?;
    }

    // MaxScore-style skipping for OR-Match queries: iterate tokens from
    // highest to lowest max BM25 contribution. Once the top-K threshold
    // exceeds a token's max contribution, only docs already scored from
    // a rarer token can still make it; new docs from that token are
    // skipped. For BAN-style queries where one query token is rare and
    // the other is common, this collapses scoring work from "all
    // candidates" to "candidates of the rare token(s)".
    match query {
        SearchQuery::Match {
            field,
            value,
            operator,
        } if *operator != MatchOperator::And => {
            if let Some(scored_pairs) =
                maxscore_match(field, value, limit, &scoring_context, total, true)
            {
                return Ok(finalize_topk(reader, scored_pairs, total, limit));
            }
        }
        SearchQuery::MultiMatch {
            query: value,
            fields,
            operator,
        } if *operator != MatchOperator::And => {
            if let Some(scored_pairs) = maxscore_multi_match(fields, value, limit, &scoring_context)
            {
                return Ok(finalize_topk(reader, scored_pairs, total, limit));
            }
        }
        _ => {}
    }

    let scored = candidates
        .iter()
        .enumerate()
        .map(|(slot, internal_id)| {
            Stage::Scoring.at(slot)?;
            // `topk_scored_documents` only kicks in for Match / MultiMatch
            // (candidate resolution returns `None` for FunctionScore), so
            // we never need the doc source on this path — function-score
            // scoring goes through `score_documents` which threads it in.
            let score = score_for_query(query, *internal_id, &scoring_context, None)?;
            Ok((score, *internal_id))
        })
        .collect::<Result<Vec<_>, OpenSearchError>>()?;

    Ok(finalize_topk(reader, scored, total, limit))
}

/// LE comparateur du top-K scoré : score décroissant, puis `doc_id`
/// croissant pour départager les ex æquo. Sur le corpus deces presque tous
/// les documents d'un terme ont le MÊME score (`tf = 1`, `doc_len = 1`), le
/// départage par `doc_id` est donc la règle NOMINALE, pas un cas limite.
///
/// Chantier C1 : la définition a migré dans `surch_search::topk`, aux côtés
/// de `MinCompetitiveScore` — le seuil compétitif n'est rien d'autre qu'un
/// COROLLAIRE de cet ordre, et les deux doivent être impossibles à faire
/// dériver l'un de l'autre. Ce `use` garde le chemin d'accès historique
/// (`crate::search::scored_pair_ordering`) tout en ne laissant qu'UNE
/// définition dans le dépôt.
pub(crate) use surch_search::topk::scored_pair_ordering;

fn finalize_topk(
    reader: &IndexReader<'_>,
    scored: Vec<(f64, u32)>,
    total: u64,
    limit: usize,
) -> Option<(Vec<ScoredDocument>, u64)> {
    // Scalar top-K: K-sized sorted array, O(1) compare against the
    // current worst on the hot path. Replaces the prior
    // select_nth_unstable_by + sort_by pair (Tantivy 0.22 optim #2).
    let mut topn = TopN::new(limit, scored_pair_ordering);
    for (slot, entry) in scored.into_iter().enumerate() {
        Stage::Scoring.at(slot).ok()?;
        topn.push(entry);
    }
    hydrate_topk(reader, topn.into_sorted_vec(), total)
}

/// Hydratation `_source` de la fenêtre top-K DÉJÀ triée. Extrait de
/// [`finalize_topk`] pour que le chemin streamé mono-terme, qui produit sa
/// fenêtre directement, partage exactement la même finalisation.
fn hydrate_topk(
    reader: &IndexReader<'_>,
    scored: Vec<(f64, u32)>,
    total: u64,
) -> Option<(Vec<ScoredDocument>, u64)> {
    let winner_ids: Vec<u32> = scored.iter().map(|(_, id)| *id).collect();
    // Le temoin `size:0` du protocole L2 garde le calcul du total, mais
    // court-circuite reellement l'hydratation `_source`.
    if winner_ids.is_empty() {
        return Some((Vec::new(), total));
    }
    // Hydrate through the same scoped guard — no extra lock acquisition.
    let hydrated = reader.documents_by_internal_ids(&winner_ids);

    let result = scored
        .into_iter()
        .zip(hydrated)
        .map(|((score, _), doc)| ScoredDocument { doc, score })
        .collect();

    Some((result, total))
}

/// MaxScore-style top-K scoring for a `MultiMatch` over several fields
/// (OR semantics across fields and across tokens within each field). The
/// per-doc score follows the existing fallback semantics: take the max
/// across fields, then floor at `1e-9`. Each field runs the same
/// `maxscore_match` path independently — a doc that ends up in overall
/// top-K is necessarily in at least one field's scored set, because the
/// field giving it its final score must have scored it.
fn maxscore_multi_match(
    fields: &[String],
    value: &str,
    limit: usize,
    ctx: &SearchScoringContext<'_>,
) -> Option<Vec<(f64, u32)>> {
    if fields.is_empty() {
        return None;
    }

    let mut combined: BTreeMap<u32, f64> = BTreeMap::new();
    for field in fields {
        // L7: a field this path cannot score (no statistics, constant-score
        // field) would silently lose its matches here; decline so the
        // generic scorer (`plan_score`, dis_max over every field) runs.
        let field_scores = maxscore_match(field, value, limit, ctx, 0, false)?;
        for (score, doc_id) in field_scores {
            let entry = combined.entry(doc_id).or_insert(0.0);
            if score > *entry {
                *entry = score;
            }
        }
    }

    // ES `best_fields` => `DisjunctionMaxQuery` with tie breaker 0: the max
    // of the per-field `f32` scores (DisjunctionMaxScorer 9.4.2).
    Some(
        combined
            .into_iter()
            .map(|(id, score)| (score, id))
            .collect(),
    )
}

/// MaxScore-style top-K scoring for a single-field `Match` (OR semantics):
/// iterate query tokens from highest to lowest max BM25 contribution, and
/// once the running top-K threshold exceeds a token's max contribution,
/// only update docs already scored from a rarer token. Returns the full
/// list of scored (score, internal doc id) pairs, or `None` if the path
/// cannot be used (no field stats, no scorable tokens, etc.).
/// `terminaison_anticipee` : chantier C1. `true` uniquement quand la sortie
/// de cet appel EST la fenêtre top-K rendue au client — donc pas pour le
/// `multi_match`, qui combine un run par champ avant de couper la fenêtre.
fn maxscore_match(
    field: &str,
    value: &str,
    limit: usize,
    ctx: &SearchScoringContext<'_>,
    total_hint: u64,
    terminaison_anticipee: bool,
) -> Option<Vec<(f64, u32)>> {
    let field_stats = ctx.field_stats(field)?;
    if field_stats.doc_count == 0 {
        return None;
    }
    let tokens = ctx.mapping().search_terms(field, value);
    if tokens.is_empty() {
        return None;
    }

    // L7: numeric / date fields are constant-score in ES (generic path);
    // keyword fields score with `freq = 1`.
    let docs_only = match field_scoring_kind(ctx.mapping(), field) {
        FieldScoringKind::Constant => return None,
        FieldScoringKind::Bm25 { docs_only } => docs_only,
    };
    let effective_tf = |tf: u64| if docs_only { 1 } else { tf };

    let avg_doc_len = field_stats.avg_doc_len;
    let config = Bm25Config::default();
    let norms_enabled = field_stats.norms_enabled;

    let min_doc_len: u64 = if norms_enabled {
        field_stats.min_doc_len().unwrap_or(1)
    } else {
        1
    };

    // Deduplicate repeated tokens (e.g. analyzer-emitted duplicates from
    // queries like "Paris Paris Paris") and turn the count into a boost:
    // Lucene `BooleanQuery.rewrite` merges duplicate SHOULD clauses into
    // `BoostQuery(term, count)`, so the count multiplies the BM25 WEIGHT
    // (`Bm25TermScorer::with_boost`), not the final score. Each posting list
    // is walked once per distinct token.
    let mut token_boosts: BTreeMap<String, u32> = BTreeMap::new();
    for token in tokens {
        *token_boosts.entry(token).or_insert(0) += 1;
    }

    struct TokenInfo<'a> {
        stats: TermScoringView<'a>,
        scorer: Bm25TermScorer,
        max_contrib: f64,
    }

    let mut token_infos: Vec<TokenInfo<'_>> = token_boosts
        .iter()
        .filter_map(|(token, count)| {
            let stats = ctx.term_stats(field, token)?;
            if stats.doc_freq == 0 || stats.doc_freq > field_stats.doc_count {
                return None;
            }
            // Optimisation #6: validate config/corpus and precompute idf ONCE
            // per token; the block + per-doc loops below then call the
            // branch-free, ln()-free `scorer.score(tf, doc_len)`.
            let scorer = Bm25TermScorer::with_boost(
                config,
                field_stats.doc_count,
                stats.doc_freq,
                avg_doc_len,
                *count as f32,
            )
            .ok()?;
            let max_tf = effective_tf(stats.max_term_freq().max(1));
            // Lucene's BM25 rewrite is monotone in `freq` and in the norm
            // (BM25Similarity.java:241-249), so this is a valid upper bound.
            let max_contrib = scorer.score(max_tf, min_doc_len);
            Some(TokenInfo {
                stats,
                scorer,
                max_contrib,
            })
        })
        .collect();

    if token_infos.is_empty() {
        return None;
    }
    token_infos.sort_by(|a, b| {
        b.max_contrib
            .partial_cmp(&a.max_contrib)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    // Precompute the per-block upper bound contribution for every token
    // (Block-Max WAND, à la Tantivy `BlockWAND` and Lucene block-max
    // postings). Per-block max term frequency is read directly from
    // `BlockMeta::max_term_freq`, which was computed once at
    // `PostingsBuilder::build()` time when the postings were folded
    // into 128-entry chunks — so this loop is O(num_blocks) BM25 calls
    // and no longer iterates the postings themselves. The block max
    // contrib is `bm25(max_tf_in_block, min_doc_len, …)` (the repeat
    // boost lives in the scorer weight).
    let block_max_contribs: Vec<Vec<f64>> = token_infos
        .iter()
        .map(|token| {
            token
                .stats
                .block_metas
                .iter()
                .map(|meta| {
                    let block_max_tf = effective_tf(u64::from(meta.max_term_freq).max(1));
                    token.scorer.score(block_max_tf, min_doc_len)
                })
                .collect()
        })
        .collect();

    // Lot 3: delegate the OR-match MaxScore loop to the surch-search
    // skip-list executor, which leapfrogs whole 128-blocks via the Lot 2
    // codec BlockSkipList cursors instead of walking every block
    // linearly. The skip *decision* is byte-for-byte identical to the
    // prior linear path (Lot 1), so the scored (doc_id, score) set is
    // unchanged — only the iteration over skippable blocks is cheaper.
    // The per-doc BM25 contribution is computed by the closure below,
    // keeping all scoring specifics (norms, boost, doc_freq) here.
    let tokens: Vec<MaxScoreToken<'_>> = token_infos
        .iter()
        .enumerate()
        .map(|(token_idx, token)| MaxScoreToken {
            // Zero-copy: borrow the live SoA slices from the term
            // dictionary (optimisation #7, Lot C Phase 1 levier 5) —
            // `MaxScoreExecutor` now reads `doc_id` from `doc_ids` and
            // `freq` from the index-aligned `freqs` slice.
            doc_ids: token.stats.doc_ids,
            freqs: token.stats.freqs,
            block_max_contribs: block_max_contribs[token_idx].as_slice(),
            max_contrib: token.max_contrib,
        })
        .collect();

    let executeur = if terminaison_anticipee {
        MaxScoreExecutor::new(limit)
    } else {
        MaxScoreExecutor::new(limit).without_early_termination()
    };
    let outcome = executeur
        .run(&tokens, |token_idx, doc_id, tf| {
            let token = &token_infos[token_idx];
            let doc_len = if norms_enabled {
                match field_stats.doc_len(doc_id) {
                    Some(len) if len > 0 => len,
                    _ => return None,
                }
            } else {
                1
            };
            Some(token.scorer.score(effective_tf(tf), doc_len))
        })
        .ok()?;

    // Chantier C1 — preuve scrapable que le chemin de RÉFÉRENCE (celui que
    // sert toute requête que le chemin streamé décline, et toute requête si
    // le plafond d'intégrité P2 se referme) saute réellement des blocs.
    // Volontairement distincts de `surch_postings_disk_blocks_read_total` /
    // `_blocks_total`, qui attestent le routage P2 et dont il ne faut pas
    // changer le sens.
    if outcome.early_terminated {
        metrics::counter!("surch_dbg_c1_maxscore_early_stop_total").increment(1);
    }
    metrics::counter!("surch_dbg_c1_maxscore_blocks_skipped_total")
        .increment(u64::try_from(outcome.blocks_skipped).unwrap_or(u64::MAX));

    let _ = total_hint;
    // L7: a multi-token `match` is a SHOULD `BooleanQuery` whose
    // `DisjunctionSumScorer` returns `(float)` of the `double` sum of the
    // matching term scores; one token is the `TermQuery` score itself.
    Some(
        outcome
            .scored
            .into_iter()
            .map(|(id, score)| (f64::from(score as f32), id))
            .collect(),
    )
}

fn is_scoring_query(query: &SearchQuery) -> bool {
    match query {
        // ES 8.6.1 `TermQueryBuilder` builds a BM25-scored Lucene `TermQuery`
        // (es-oracle run 46537078858: root `term` on `NOM.keyword` scores
        // 3.5867815).
        // PR #29 re-review (P2-2), PR #131 (es-oracle pass 8), and PR #133
        // (es-oracle pass 9, RED run 53146542845): root `prefix`, `range`,
        // `exists`, `terms`, `wildcard`, `geo_distance`, `geo_bounding_box`,
        // and `geo_polygon` are constant-score queries in ES
        // (`ConstantScoreQuery` of their boost, 1.0 here) — their hits carry
        // `_score: 1.0` under the default score sort, `max_score` tracks it,
        // and `min_score` filters on it, matching their bool-wrapped forms.
        SearchQuery::Match { .. }
        | SearchQuery::MatchPhrase { .. }
        | SearchQuery::MultiMatch { .. }
        | SearchQuery::Fuzzy { .. }
        | SearchQuery::Term { .. }
        | SearchQuery::Terms { .. }
        | SearchQuery::SpanTerm { .. }
        | SearchQuery::SpanFirst { .. }
        | SearchQuery::Prefix { .. }
        | SearchQuery::Wildcard { .. }
        | SearchQuery::Range { .. }
        | SearchQuery::Exists { .. }
        | SearchQuery::GeoDistance { .. }
        | SearchQuery::GeoBoundingBox { .. }
        | SearchQuery::GeoPolygon { .. }
        | SearchQuery::Bool { .. } => true,
        // A filtered weight can vary even when the inner query is match_all.
        SearchQuery::FunctionScore {
            inner, functions, ..
        } => !functions.is_empty() || is_scoring_query(inner),
        _ => false,
    }
}

/// L7: ES `MinimumScoreCollector.collect` (ES 8.6.1, l.45) keeps a hit when
/// `scorer.score() >= minimumScore`, both `float` (`min_score` parsed as a
/// Java `float`). Surch scores are `f32` values carried in `f64`.
fn below_min_score(score: f64, min_score: f64) -> bool {
    (score as f32) < (min_score as f32)
}

fn compute_max_score(documents: &[ScoredDocument], scoring_enabled: bool) -> Option<f64> {
    if !scoring_enabled || documents.is_empty() {
        return None;
    }
    documents
        .iter()
        .map(|d| d.score)
        .fold(None, |acc, score| match acc {
            None => Some(score),
            Some(current) if score > current => Some(score),
            other => other,
        })
}

/// Static pre-check: whether `posting_candidates(query)` MAY return the
/// EXACT match set (no false positives). Used only by `run_topk_exact_bool`
/// to decline early; the authoritative flag is `Candidates::exact`, decided
/// during resolution. Conservative for every clause whose exactness does not
/// depend on the mapping; optimistic for `range` / geo (exact whenever they
/// resolve, which depends on the field type) and for a `match_all` required
/// clause (restricts nothing).
fn candidate_set_is_exact(query: &SearchQuery, ctx: &CandidateCtx<'_>) -> bool {
    let exact = |clause: &SearchQuery| candidate_set_is_exact(clause, ctx);
    match query {
        // Link lot 2: exact where the prefix postings provably hold the ES
        // match set; outside its gate a prefix may be a superset.
        SearchQuery::Prefix { field, value } => ctx.prefix_is_exact(field, value),
        // term / match / multi_match resolve to exactly their match set.
        SearchQuery::SpanTerm { .. } | SearchQuery::SpanFirst { end: 0, .. } => true,
        SearchQuery::Term { .. } | SearchQuery::Match { .. } | SearchQuery::MultiMatch { .. } => {
            true
        }
        // MVP L1: the fuzzy candidate set IS the clause's match set (union
        // of the postings of the kept expansions, per-token OR/AND), so the
        // `_source` re-check is skipped.
        SearchQuery::Fuzzy { .. } => true,
        // MVP L1b: see the doc comment above.
        SearchQuery::Range { .. }
        | SearchQuery::GeoDistance { .. }
        | SearchQuery::GeoBoundingBox { .. }
        | SearchQuery::GeoPolygon { .. }
        | SearchQuery::MatchAll { .. } => true,
        SearchQuery::FunctionScore { inner, .. } => exact(inner),
        SearchQuery::Bool {
            must,
            filter,
            should,
            must_not,
            minimum_should_match,
            ..
        } => {
            // must_not is never applied during candidate resolution -> superset.
            // must/filter must all be exact (a non-postings clause is skipped by
            // candidate resolution -> superset).
            if !must_not.is_empty() || !must.iter().all(exact) || !filter.iter().all(exact) {
                return false;
            }
            // A positive MSM is exact when every direct should set is exact.
            // Optional should clauses do not restrict the candidate set.
            should.is_empty() || *minimum_should_match == 0 || should.iter().all(exact)
        }
        // Everything else is not postings-backed (skipped -> superset) or
        // needs the `_source` filter.
        _ => false,
    }
}

/// MVP L1c: `resolved` is the candidate set of `query` when
/// `posting_candidates` already ran for it (the doc-values aggregation path
/// declined after resolving it), so it is not resolved twice.
fn match_documents_for_index_reusing(
    state: &AppState,
    index: &str,
    query: Option<&SearchQuery>,
    resolved: Option<ResolvedCandidates>,
) -> Result<Vec<ScoredDocument>, OpenSearchError> {
    let mapping = state.index_mapping(index).unwrap_or_default();
    let mut snapshot = None;
    // Each arm yields the candidate documents plus, when candidate resolution
    // already produced internal `u32` doc-ids, those ids ALIGNED with the
    // documents — so `score_documents` scores by internal id without the
    // per-doc public-`_id` hashmap round-trip. `None` means "derive them"
    // (full-scan / match_all fallbacks).
    let (plain, known_ids, prepared_prefixes): (
        Vec<StoredDocument>,
        Option<Vec<u32>>,
        Option<PreparedExactPrefixes>,
    ) = match query {
        None => (state.documents(index), None, None),
        Some(query) => match query {
            SearchQuery::Term { field, value } => {
                // P0-1: the root `term` set is exact — a failed postings
                // read is the 500, never an empty result with 200.
                snapshot = state.scoring_postings_snapshot(index);
                let ids = state
                    .documents_for_term_internal_checked(index, field, value)
                    .map_err(|error| term_read_error(index, field, value, error))?;
                let docs = state
                    .documents_with_internal_ids(index, &ids)
                    .into_iter()
                    .map(|(_, document)| document)
                    .collect();
                (docs, None, None)
            }
            // MVP L1b: `match_all` and every shape equivalent to it (empty
            // `bool`, `bool.must:[match_all]`, `function_score` over one of
            // those — deces-backend's `/agg` without criteria) select every
            // live document; nothing to evaluate per document.
            _ if matches_every_document(query) => (state.documents(index), None, None),
            // Every other clause resolves from the postings when it can
            // (MVP L1b: root `function_score`, `range`, geo filters, `prefix`
            // and `bool` alike). When the candidate set is PROVABLY the exact
            // match set the per-doc `query_matches` re-evaluation is a no-op —
            // and on the deces tail it is the dominant cost (2 field
            // re-analyses per candidate over a high-`df` intersection). Skip it
            // then; otherwise (superset: must_not, should-disjunction, a
            // non-postings clause, …) the filter still enforces correctness.
            // Validated by the b1/b2 oracles (they assert exact result sets vs
            // ES).
            _ => {
                let ctx = CandidateCtx::new(state, index);
                // PR #29 review (P1): candidate resolution's built prefix
                // sets (or the doc-values path's, when reusing its set)
                // are handed to scoring so the union is built once.
                let (candidates, prepared) = match resolved {
                    Some((candidates, prepared)) => (Some(candidates), Some(prepared)),
                    None => {
                        let before_recall = state.scoring_postings_snapshot(index);
                        let candidates = posting_candidates(&ctx, query, None)?;
                        if candidates
                            .as_ref()
                            .is_some_and(|candidates| candidates.exact)
                        {
                            snapshot = before_recall;
                        }
                        (candidates, Some(ctx.exact_prefix_terms.borrow().clone()))
                    }
                };
                #[cfg(test)]
                if candidates.is_some() {
                    // Terms429 lot 3 re-review2 P1-1 test window: a publication
                    // landing between candidate resolution and hydration.
                    if let Some(hook) = &state.after_candidate_resolution_for_test {
                        hook();
                    }
                }
                if let Some(candidates) = candidates {
                    let ids = candidates.ids;
                    let pairs = if candidates.exact || ids.is_empty() {
                        state.documents_with_internal_ids(index, &ids)
                    } else {
                        let expansions = ctx.fuzzy_expansions_for_verification(query)?;
                        state.matching_documents_with_internal_ids(index, &ids, &|source| {
                            query_matches_with_expansions(
                                query,
                                source,
                                &mapping,
                                Some(&expansions),
                            )
                        })
                    };
                    let (docs, kept): (Vec<StoredDocument>, Vec<u32>) = pairs
                        .into_iter()
                        .map(|(id, document)| (document, id))
                        .unzip();
                    (docs, Some(kept), prepared)
                } else {
                    (full_scan_documents(&ctx, query, &mapping)?, None, prepared)
                }
            }
        },
    };
    score_documents(
        state,
        index,
        query,
        plain,
        known_ids,
        prepared_prefixes.as_ref(),
        snapshot,
    )
}

#[cfg(test)]
thread_local! {
    /// Per-thread mirror of `surch_dbg_full_scan_fallback_total` (the
    /// `metrics` recorder is process-global and tests run in parallel), so a
    /// unit test can assert that THIS query never reached the full scan.
    static FULL_SCAN_FALLBACKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Resets and returns the number of full-scan fallbacks taken on this
/// thread since the last call.
#[cfg(test)]
pub(crate) fn take_full_scan_fallbacks_for_test() -> u64 {
    FULL_SCAN_FALLBACKS.with(|count| count.replace(0))
}

/// MVP L1 guard: the `_source` full scan — every stored document hydrated
/// and filtered by `query_matches` — taken when no postings-backed candidate
/// set exists for `query`. On the 29 M-doc matchID index this is the
/// blocker, so every hit is counted in
/// `surch_dbg_full_scan_fallback_total{query_type}` (root clause kind).
fn full_scan_documents(
    ctx: &CandidateCtx<'_>,
    query: &SearchQuery,
    mapping: &IndexMapping,
) -> Result<Vec<StoredDocument>, OpenSearchError> {
    metrics::counter!(
        "surch_dbg_full_scan_fallback_total",
        "query_type" => query_kind(query),
    )
    .increment(1);
    #[cfg(test)]
    FULL_SCAN_FALLBACKS.with(|count| count.set(count.get().saturating_add(1)));
    let expansions = ctx.fuzzy_expansions_for_verification(query)?;
    Ok(ctx.state.matching_documents(ctx.index, &|source| {
        query_matches_with_expansions(query, source, mapping, Some(&expansions))
    }))
}

/// Root clause kind, for the full-scan fallback counter label.
fn query_kind(query: &SearchQuery) -> &'static str {
    match query {
        SearchQuery::MatchAll { .. } => "match_all",
        SearchQuery::Match { .. } => "match",
        SearchQuery::MatchPhrase { .. } => "match_phrase",
        SearchQuery::SpanTerm { .. } => "span_term",
        SearchQuery::SpanFirst { .. } => "span_first",
        SearchQuery::Term { .. } => "term",
        SearchQuery::Bool { .. } => "bool",
        SearchQuery::FunctionScore { .. } => "function_score",
        SearchQuery::Fuzzy { .. } => "fuzzy",
        SearchQuery::Range { .. } => "range",
        SearchQuery::Exists { .. } => "exists",
        SearchQuery::Terms { .. } => "terms",
        SearchQuery::Prefix { .. } => "prefix",
        SearchQuery::Wildcard { .. } => "wildcard",
        SearchQuery::MultiMatch { .. } => "multi_match",
        SearchQuery::GeoDistance { .. } => "geo_distance",
        SearchQuery::GeoBoundingBox { .. } => "geo_bounding_box",
        SearchQuery::GeoPolygon { .. } => "geo_polygon",
    }
}

fn score_documents(
    state: &AppState,
    index: &str,
    query: Option<&SearchQuery>,
    documents: Vec<StoredDocument>,
    known_ids: Option<Vec<u32>>,
    prepared_prefixes: Option<&PreparedExactPrefixes>,
    snapshot: Option<ScoringPostingsSnapshot>,
) -> Result<Vec<ScoredDocument>, OpenSearchError> {
    let Some(query) = query else {
        return Ok(documents
            .into_iter()
            .map(|doc| ScoredDocument { doc, score: 1.0 })
            .collect());
    };

    // Optimisations #7 + #8: build the scoring context (zero-copy borrowed
    // term stats) and resolve internal ids under ONE scoped read guard, so
    // the per-token term-stats lookups no longer take a lock each (and no
    // longer re-run `ensure_terms_ready`) and no longer copy posting lists.
    // `documents` are already hydrated by the caller's candidate resolution;
    // an absent index yields a `None` reader and the all-1.0 fallback
    // (matching the prior `internal_doc_ids` → `vec![None; …]` behaviour).
    state.with_search_reader(
        index,
        |reader| -> Result<Vec<ScoredDocument>, OpenSearchError> {
            let Some(reader) = reader else {
                return Ok(documents
                    .into_iter()
                    .map(|doc| ScoredDocument { doc, score: 1.0 })
                    .collect());
            };

            // P1-4: fallible — a failed exact-prefix read is the 500,
            // never a rescore of the hydrated candidates without it.
            let mut scoring_context = SearchScoringContext::new_prepared(
                &reader,
                query,
                None,
                prepared_prefixes,
                snapshot.is_some_and(|before| reader.scoring_postings_snapshot() == Some(before)),
            )?;

            // When candidate resolution already produced the internal ids (Bool /
            // Match candidate paths), they are aligned with `documents` — score
            // straight from them. The internal id equals what a public-`_id`
            // round-trip would derive (the id↔public_id map is bijective), so the
            // score is bit-identical, without the per-doc String-hashmap lookup
            // that dominated the high-`df` deces `bool`/`function_score` tail.
            if let Some(ids) = known_ids {
                // MVP L1c: fuzzy clauses scored in one merged pass over the batch.
                scoring_context.prepare_batch(query, &ids);
                return documents
                    .into_iter()
                    .zip(&ids)
                    .enumerate()
                    .map(|(slot, (doc, &id))| {
                        scoring_context.set_batch_slot(&ids, slot)?;
                        let score = score_for_query(
                            query,
                            id,
                            &scoring_context,
                            Some(doc.source.as_ref()),
                        )?;
                        Ok(ScoredDocument { doc, score })
                    })
                    .collect();
            }

            let public_ids = documents
                .iter()
                .map(|doc| doc.id.as_str())
                .collect::<Vec<_>>();
            let internal_ids = reader.internal_doc_ids(&public_ids);

            if !scoring_context.disk_backed || internal_ids.iter().flatten().is_sorted() {
                return documents
                    .into_iter()
                    .zip(internal_ids)
                    .enumerate()
                    .map(|(slot, (doc, id))| {
                        Stage::Scoring.at(slot)?;
                        let score = match id {
                            Some(id) => score_for_query(
                                query,
                                id,
                                &scoring_context,
                                Some(doc.source.as_ref()),
                            )?,
                            None => 1.0,
                        };
                        Ok(ScoredDocument { doc, score })
                    })
                    .collect();
            }

            // Full scans can return documents in public-id order. Walk
            // postings in internal-id order and restore the input order.
            let mut positions: Vec<_> = internal_ids
                .into_iter()
                .enumerate()
                .filter_map(|(position, id)| Some((id?, position)))
                .collect();
            positions.sort_unstable();
            let mut scores = vec![1.0; documents.len()];
            for (slot, (id, position)) in positions.into_iter().enumerate() {
                Stage::Scoring.at(slot)?;
                scores[position] = score_for_query(
                    query,
                    id,
                    &scoring_context,
                    Some(documents[position].source.as_ref()),
                )?;
            }
            Ok(documents
                .into_iter()
                .zip(scores)
                .map(|(doc, score)| ScoredDocument { doc, score })
                .collect())
        },
    )
}

/// Score a matching candidate with the query's compiled weights.
fn score_for_query(
    query: &SearchQuery,
    internal_doc_id: u32,
    ctx: &SearchScoringContext<'_>,
    source: Option<&Value>,
) -> Result<f64, OpenSearchError> {
    #[cfg(test)]
    if let Some(reference) = &ctx.reference {
        return Ok(search_score_main::score_for_query(
            query,
            internal_doc_id,
            reference,
            source,
        ));
    }
    let _ = query;
    let plan = ctx.plan.as_ref().expect("scoring plan");
    Ok(f64::from(
        plan_score::<0>(
            &plan.root,
            internal_doc_id,
            ctx,
            &plan.weights,
            source,
            true,
        )?
        .unwrap_or(0.0),
    ))
}

/// L7: how ES 8.6.1 scores a full-text / term query on `field`, from the
/// field's mapping type.
///
/// * `text` (and unmapped fields, Surch's dynamic default): BM25 with norms
///   and term frequencies.
/// * `keyword` / `boolean`: BM25 with `IndexOptions.DOCS` (term frequency
///   always 1) and, by default, no norms (`LeafSimScorer` norm `1L`).
/// * numeric / `date`: `NumberFieldType` / `DateFieldType.termQuery` build
///   point queries scored as a `ConstantScoreWeight` (score = boost).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FieldScoringKind {
    Bm25 { docs_only: bool },
    Constant,
}

pub(crate) fn field_scoring_kind(mapping: &IndexMapping, field: &str) -> FieldScoringKind {
    match mapping.resolve_field(field).map(|field| field.field_type) {
        Some(
            FieldType::Integer
            | FieldType::Long
            | FieldType::Short
            | FieldType::Byte
            | FieldType::Float
            | FieldType::Double
            | FieldType::Date,
        ) => FieldScoringKind::Constant,
        Some(FieldType::Keyword | FieldType::Boolean) => FieldScoringKind::Bm25 { docs_only: true },
        _ => FieldScoringKind::Bm25 { docs_only: false },
    }
}

/// `f64` clause boost as the Java `float` ES parses it (Jackson
/// `getFloatValue()` casts the parsed `double`).
#[inline]
fn clause_boost(boost: f64) -> f32 {
    boost as f32
}

/// L7: payload of the queries [`surch_search::lucene_rewrite`] does not look
/// into (none of them is a Lucene `BooleanQuery`).
#[derive(Clone, Debug, PartialEq)]
enum PlanLeaf {
    /// Constant-score query (`ConstantScoreWeight`: score = boost):
    /// multi-term rewrites (`CONSTANT_SCORE_REWRITE`), `TermInSetQuery`,
    /// point / doc-values ranges, geo and `exists` queries.
    Constant(SearchQuery),
    SpanTerm {
        field: String,
        term: String,
    },
    SpanFirst {
        field: String,
        term: String,
        end: u32,
    },
    /// ES `FunctionScoreQuery` around the wrapped sub-query.
    FunctionScore {
        functions: Vec<ScoringFunctionClause>,
        score_mode: ScoreMode,
        boost_mode: BoostMode,
    },
    /// A clause the scoring context holds no statistics for. Unlike a
    /// `MatchNoDocsQuery` it is not propagated by the rewrite: the clause
    /// simply contributes no score.
    Unscorable,
}

type PlanQuery = LuceneQuery<PlanLeaf>;

/// `BoostQuery(query, boost)` as `AbstractQueryBuilder.toQuery` (ES 8.6.1
/// l.114-121) wraps a query whose `boost` is not `1`.
fn boosted(query: PlanQuery, boost: f32) -> PlanQuery {
    LuceneQuery::Boost {
        query: Box::new(query),
        boost,
    }
}

/// L7: the Lucene query ES 8.6.1 builds for `query`, before any rewrite.
///
/// * `match` (`MatchQueryParser`): one `TermQuery` per analysed token in a
///   `BooleanQuery` (SHOULD for `OR`, MUST for `AND`); no token =>
///   `MatchNoDocsQuery`.
/// * `match`+`fuzziness` / `fuzzy`: one `FuzzyQuery` per analysed token, see
///   [`fuzzy_lucene_query`].
/// * `multi_match` `best_fields`: `DisjunctionMaxQuery(tie_breaker 0)`.
/// * `bool` (`BoolQueryBuilder.doToQuery`): no clause => `MatchAllDocsQuery`.
/// * `function_score`: `FunctionScoreQuery` around the sub-query, the
///   `function_score` boost being a `BoostQuery` around it.
fn lucene_query(query: &SearchQuery, ctx: &SearchScoringContext<'_>) -> PlanQuery {
    match query {
        SearchQuery::Match {
            field,
            value,
            operator,
        } => match_lucene_query(ctx, field, value, *operator),
        // Not a phrase scorer: bag-of-words approximation (AND over the
        // tokens). Lucene `PhraseQuery` scores the phrase frequency with
        // the sum of the term idfs — not covered by L7.
        SearchQuery::MatchPhrase { field, value } => {
            match_lucene_query(ctx, field, value, MatchOperator::And)
        }
        // Unified term guard in the scorer: a raw-empty term leaf
        // contributes NOTHING (unscorable, dropped from SHOULD clauses,
        // 0 in a required sum), while a raw non-empty value normalized
        // to `""` contributes once via the empty posting — exactly the
        // candidate-path semantics of `accepted_term_token`.
        // Fix2 P1-4: a term leaf on an object-typed field is likewise
        // unscorable — it builds no BM25 term from the serialized-
        // object posting, so an optional `should` cannot reach a
        // positive `min_score` through it.
        SearchQuery::Term { field, .. }
            if crate::state::term_field_is_object(ctx.mapping(), field) =>
        {
            LuceneQuery::Opaque {
                payload: PlanLeaf::Unscorable,
                inner: None,
            }
        }
        SearchQuery::Term { field, value } => {
            match crate::state::accepted_term_token(field, value, ctx.mapping()) {
                Some(term) => LuceneQuery::Term {
                    field: field.clone(),
                    term,
                    doc_freq: None,
                },
                None => LuceneQuery::Opaque {
                    payload: PlanLeaf::Unscorable,
                    inner: None,
                },
            }
        }
        SearchQuery::MultiMatch {
            query: text,
            fields,
            operator,
        } => LuceneQuery::DisMax(
            fields
                .iter()
                .map(|field| match_lucene_query(ctx, field, text, *operator))
                .collect(),
        ),
        SearchQuery::Fuzzy { .. } => fuzzy_lucene_query(ctx, query),
        SearchQuery::MatchAll { boost } => boosted(LuceneQuery::MatchAll, clause_boost(*boost)),
        SearchQuery::Bool {
            must,
            filter,
            must_not,
            should,
            minimum_should_match,
            boost,
            ..
        } => {
            if must.is_empty() && filter.is_empty() && must_not.is_empty() && should.is_empty() {
                return boosted(LuceneQuery::MatchAll, clause_boost(*boost));
            }
            let clauses = |clauses: &[SearchQuery]| -> Vec<PlanQuery> {
                clauses
                    .iter()
                    .map(|clause| lucene_query(clause, ctx))
                    .collect()
            };
            boosted(
                LuceneQuery::Bool(BoolQuery {
                    must: clauses(must),
                    should: clauses(should),
                    filter: clauses(filter),
                    must_not: clauses(must_not),
                    minimum_should_match: *minimum_should_match,
                }),
                clause_boost(*boost),
            )
        }
        SearchQuery::FunctionScore {
            inner,
            boost,
            functions,
            score_mode,
            boost_mode,
            ..
        } => boosted(
            LuceneQuery::Opaque {
                payload: PlanLeaf::FunctionScore {
                    functions: functions.clone(),
                    score_mode: *score_mode,
                    boost_mode: *boost_mode,
                },
                inner: Some(Box::new(lucene_query(inner, ctx))),
            },
            clause_boost(*boost),
        ),
        SearchQuery::SpanTerm { field, .. } | SearchQuery::SpanFirst { field, .. }
            if crate::state::term_field_is_object(ctx.mapping(), field) =>
        {
            LuceneQuery::MatchNone
        }
        SearchQuery::SpanTerm {
            field,
            value,
            boost,
        } => boosted(
            LuceneQuery::Opaque {
                payload: PlanLeaf::SpanTerm {
                    field: field.clone(),
                    term: ctx
                        .mapping()
                        .span_term_lookup_value(field, value)
                        .into_owned(),
                },
                inner: None,
            },
            clause_boost(*boost),
        ),
        SearchQuery::SpanFirst {
            field,
            value,
            end,
            boost,
        } => boosted(
            LuceneQuery::Opaque {
                payload: PlanLeaf::SpanFirst {
                    field: field.clone(),
                    term: ctx
                        .mapping()
                        .span_term_lookup_value(field, value)
                        .into_owned(),
                    end: *end,
                },
                inner: None,
            },
            clause_boost(*boost),
        ),
        SearchQuery::Range { .. }
        | SearchQuery::Exists { .. }
        | SearchQuery::Terms { .. }
        | SearchQuery::Prefix { .. }
        | SearchQuery::Wildcard { .. }
        | SearchQuery::GeoDistance { .. }
        | SearchQuery::GeoBoundingBox { .. }
        | SearchQuery::GeoPolygon { .. } => LuceneQuery::Opaque {
            payload: PlanLeaf::Constant(query.clone()),
            inner: None,
        },
    }
}

fn match_lucene_query(
    ctx: &SearchScoringContext<'_>,
    field: &str,
    value: &str,
    operator: MatchOperator,
) -> PlanQuery {
    let terms: Vec<PlanQuery> = ctx
        .mapping()
        .search_terms(field, value)
        .into_iter()
        .map(|term| LuceneQuery::Term {
            field: field.to_owned(),
            term,
            doc_freq: None,
        })
        .collect();
    token_bool_query(terms, operator)
}

/// The `BooleanQuery` of per-token queries of a `match`; the rewrite turns
/// an empty one into `MatchNoDocsQuery` and a single clause into the clause.
fn token_bool_query(tokens: Vec<PlanQuery>, operator: MatchOperator) -> PlanQuery {
    let (must, should) = if operator == MatchOperator::And {
        (tokens, Vec::new())
    } else {
        (Vec::new(), tokens)
    };
    LuceneQuery::Bool(BoolQuery {
        must,
        should,
        filter: Vec::new(),
        must_not: Vec::new(),
        minimum_should_match: 0,
    })
}

/// L7: ES `match`+`fuzziness` / `fuzzy`. Per analysed token, Lucene
/// `FuzzyQuery` rewritten by `TopTermsBlendedFreqScoringRewrite`
/// (`FuzzyQuery.defaultRewriteMethod`, FuzzyQuery.java 9.4.2 l.60-62):
/// `TopTermsRewrite.rewrite` keeps the `max_expansions` best terms
/// (TopTermsRewrite.java l.64-175, boost clamped `Math.max(0f, boost)`), then
/// `BlendedTermQuery.rewrite` (BlendedTermQuery.java l.271-301) gives every
/// kept term the MAX document frequency of the group (and the summed total
/// term frequency, unused by BM25) and builds `BOOLEAN_REWRITE` (l.138-148):
/// a SHOULD `BooleanQuery` of `TermQuery(term, blended states)`, wrapped in
/// `BoostQuery(similarity)` unless the similarity is `1f`. The per-term
/// boost comes from `FuzzyTermsEnum.next` (l.248-255): `1f` for the exact
/// term, otherwise
/// `1.0f - (float) ed / (float) Math.min(codePointCount(term), termLength)`.
/// The tokens then combine like a `match` query. Being plain `BooleanQuery`
/// disjunctions, the expansions are subject to the flattening and the
/// deduplication of `BooleanQuery.rewrite`
/// ([`surch_search::lucene_rewrite`]).
fn fuzzy_lucene_query(ctx: &SearchScoringContext<'_>, query: &SearchQuery) -> PlanQuery {
    let unscorable = || LuceneQuery::Opaque {
        payload: PlanLeaf::Unscorable,
        inner: None,
    };
    let SearchQuery::Fuzzy {
        field,
        operator,
        boost,
        ..
    } = query
    else {
        return unscorable();
    };
    let Some(expansions) = fuzzy_clause_key(query).and_then(|key| ctx.fuzzy_expansions.get(&key))
    else {
        return unscorable();
    };
    let Some(field_stats) = ctx.field_stats(field) else {
        return unscorable();
    };
    let tokens: Vec<PlanQuery> = expansions
        .iter()
        .map(|expansion| {
            let blended_df = expansion
                .terms
                .iter()
                .filter_map(|scored| ctx.term_slot(field, &scored.term))
                .map(|slot| ctx.terms[slot].doc_freq)
                .max()
                .unwrap_or(0)
                .min(field_stats.doc_count);
            let terms = if blended_df == 0 {
                Vec::new()
            } else {
                expansion
                    .terms
                    .iter()
                    .map(|scored| {
                        boosted(
                            LuceneQuery::Term {
                                field: field.clone(),
                                term: scored.term.clone(),
                                doc_freq: Some(blended_df),
                            },
                            scored.boost.max(0.0),
                        )
                    })
                    .collect()
            };
            token_bool_query(terms, MatchOperator::Or)
        })
        .collect();
    boosted(token_bool_query(tokens, *operator), clause_boost(*boost))
}

/// L7: a Lucene `Weight` tree — the rewritten query with every boost
/// multiplied top-down the way `createWeight(searcher, scoreMode, boost)`
/// threads it (`BoostQuery.createWeight` passes `this.boost * boost`,
/// BoostQuery.java:122-125; `BooleanWeight` forwards it to every clause).
#[derive(Debug)]
enum ScoreNode {
    Term(TermNode),
    Span {
        term: TermNode,
        end: Option<u32>,
    },
    Bool(BoolNode),
    /// `DisjunctionMaxScorer.score` with a `0` tie breaker: the max.
    DisMax(Vec<ScoreNode>),
    /// `BoostQuery(ConstantScoreQuery(inner), 0f)`.
    Zero(Box<ScoreNode>),
    MatchAll {
        boost: f32,
    },
    MatchNone,
    Constant {
        query: SearchQuery,
        boost: f32,
    },
    FunctionScore {
        inner: Box<ScoreNode>,
        functions: Vec<ScoringFunctionClause>,
        score_mode: ScoreMode,
        boost_mode: BoostMode,
    },
}

#[derive(Debug)]
struct TermNode {
    postings: Option<usize>,
    weight: Option<usize>,
    has_scorer: bool,
}

/// Different effective boosts or blended document frequencies need
/// different weights, even when they share the same postings cursor.
#[derive(Debug)]
enum TermWeight {
    Point(f32),
    FixedBm25(f32),
    Bm25 {
        scorer: Bm25TermScorer,
        field: usize,
        docs_only: bool,
    },
}

impl TermWeight {
    fn score(&self, ctx: &SearchScoringContext<'_>, freq: u64, doc: u32) -> Option<f32> {
        if freq == 0 {
            return None;
        }
        match self {
            Self::Point(score) | Self::FixedBm25(score) => Some(*score),
            Self::Bm25 {
                scorer,
                field,
                docs_only,
            } => {
                let stats = &ctx.fields[*field];
                let doc_len = if stats.norms_enabled {
                    stats.doc_len(doc)?
                } else {
                    1
                };
                Some(scorer.score_f32(if *docs_only { 1 } else { freq }, doc_len))
            }
        }
    }
}

#[derive(Debug)]
struct BoolNode {
    must: Vec<ScoreNode>,
    filter: Vec<ScoreNode>,
    must_not: Vec<ScoreNode>,
    /// SHOULD clauses that are term leaves, in clause order.
    should_terms: Vec<TermNode>,
    /// The other SHOULD clauses, in clause order.
    should: Vec<ScoreNode>,
    minimum_should_match: usize,
    /// MVP L1c: index of the merged pass over `should_terms`
    /// ([`batch_term_group`]) in [`SearchScoringContext::group_batch`].
    group: Option<usize>,
}

/// L7: the scoring plan of one query: [`lucene_query`], then the Lucene
/// rewrite ([`surch_search::lucene_rewrite::rewrite`]), then the weights.
#[derive(Debug)]
struct ScorePlan {
    root: ScoreNode,
    weights: Vec<TermWeight>,
    /// Number of `BoolNode::group` slots.
    groups: usize,
}

impl ScorePlan {
    fn build(query: &SearchQuery, ctx: &SearchScoringContext<'_>) -> Self {
        let mut builder = PlanBuilder {
            ctx,
            groups: 0,
            weights: Vec::new(),
            weight_slots: HashMap::new(),
        };
        let root = builder.weigh(rewrite(lucene_query(query, ctx)), 1.0);
        Self {
            root,
            weights: builder.weights,
            groups: builder.groups,
        }
    }
}

struct PlanBuilder<'c, 'a> {
    ctx: &'c SearchScoringContext<'a>,
    groups: usize,
    weights: Vec<TermWeight>,
    weight_slots: HashMap<(usize, u64, u32), usize>,
}

impl PlanBuilder<'_, '_> {
    fn weigh(&mut self, query: PlanQuery, boost: f32) -> ScoreNode {
        match query {
            LuceneQuery::Term {
                field,
                term,
                doc_freq,
            } => ScoreNode::Term(self.weigh_term(&field, &term, doc_freq, boost)),
            LuceneQuery::Boost { query, boost: own } => self.weigh(*query, own * boost),
            LuceneQuery::ConstantZero(query) => {
                ScoreNode::Zero(Box::new(self.weigh(*query, boost)))
            }
            LuceneQuery::DisMax(disjuncts) => ScoreNode::DisMax(self.weigh_all(disjuncts, boost)),
            LuceneQuery::MatchAll => ScoreNode::MatchAll { boost },
            LuceneQuery::MatchNone => ScoreNode::MatchNone,
            LuceneQuery::Opaque { payload, inner } => match payload {
                PlanLeaf::SpanTerm { field, term } => ScoreNode::Span {
                    term: self.weigh_term(&field, &term, None, boost),
                    end: None,
                },
                PlanLeaf::SpanFirst { field, term, end } => ScoreNode::Span {
                    term: self.weigh_term(&field, &term, None, boost),
                    end: Some(end),
                },
                PlanLeaf::Constant(query) => ScoreNode::Constant { query, boost },
                // `FunctionScoreQuery.createWeight` (ES 8.6.1, l.223-246)
                // passes the incoming boost to the sub-query weight.
                PlanLeaf::FunctionScore {
                    functions,
                    score_mode,
                    boost_mode,
                } => ScoreNode::FunctionScore {
                    inner: Box::new(match inner {
                        Some(inner) => self.weigh(*inner, boost),
                        None => ScoreNode::MatchNone,
                    }),
                    functions,
                    score_mode,
                    boost_mode,
                },
                PlanLeaf::Unscorable => ScoreNode::MatchNone,
            },
            LuceneQuery::Bool(bool_query) => self.weigh_bool(bool_query, boost),
        }
    }

    fn weigh_term(
        &mut self,
        field: &str,
        token: &str,
        doc_freq: Option<u64>,
        boost: f32,
    ) -> TermNode {
        let kind = field_scoring_kind(self.ctx.mapping(), field);
        let postings = self.ctx.term_slot(field, token);
        let actual_df = postings.map_or(0, |slot| self.ctx.terms[slot].doc_freq);
        let has_scorer = kind == FieldScoringKind::Constant || actual_df != 0;
        let df = doc_freq.unwrap_or(actual_df);
        let weight = postings.and_then(|slot| {
            let key = (slot, df, boost.to_bits());
            if let Some(&weight) = self.weight_slots.get(&key) {
                return Some(weight);
            }
            let weight = match kind {
                FieldScoringKind::Constant => TermWeight::Point(boost),
                FieldScoringKind::Bm25 { docs_only } => {
                    let field = *self.ctx.field_slots.get(field)?;
                    let stats = &self.ctx.fields[field];
                    if df == 0 || df > stats.doc_count {
                        return None;
                    }
                    let scorer = Bm25TermScorer::with_boost(
                        Bm25Config::default(),
                        stats.doc_count,
                        df,
                        stats.avg_doc_len,
                        boost,
                    )
                    .ok()?;
                    if docs_only && !stats.norms_enabled {
                        TermWeight::FixedBm25(scorer.score_f32(1, 1))
                    } else {
                        TermWeight::Bm25 {
                            scorer,
                            field,
                            docs_only,
                        }
                    }
                }
            };
            let index = self.weights.len();
            self.weights.push(weight);
            self.weight_slots.insert(key, index);
            Some(index)
        });
        TermNode {
            postings,
            weight,
            has_scorer,
        }
    }

    fn weigh_all(&mut self, clauses: Vec<PlanQuery>, boost: f32) -> Vec<ScoreNode> {
        clauses
            .into_iter()
            .map(|clause| self.weigh(clause, boost))
            .collect()
    }

    /// `BooleanWeight` plus the per-segment simplification of
    /// `BooleanWeight.scorerSupplier` (BooleanWeight.java:530-550): a SHOULD
    /// clause without a scorer (its term is not in the index) is skipped,
    /// and when the remaining SHOULD scorers are exactly
    /// `minimumNumberShouldMatch` they all become MUST scorers, i.e. part of
    /// the one `ConjunctionScorer` `double` sum.
    fn weigh_bool(&mut self, bool_query: BoolQuery<PlanLeaf>, boost: f32) -> ScoreNode {
        let mut must = self.weigh_all(bool_query.must, boost);
        let filter = self.weigh_all(bool_query.filter, boost);
        let must_not = self.weigh_all(bool_query.must_not, boost);
        let mut live_should = self.weigh_all(bool_query.should, boost);
        live_should.retain(has_scorer);
        let mut minimum_should_match = bool_query.minimum_should_match as usize;
        if minimum_should_match > 0 && live_should.len() == minimum_should_match {
            must.append(&mut live_should);
            minimum_should_match = 0;
        }
        let mut should_terms = Vec::new();
        let mut should = Vec::new();
        for clause in live_should {
            match clause {
                ScoreNode::Term(term) => should_terms.push(term),
                clause => should.push(clause),
            }
        }
        // The RAM pass records any match. The cursor-backed pass also
        // counts matching leaves, so it can serve a higher threshold.
        let group = (should_terms.len() >= 2
            && (self.ctx.disk_backed || minimum_should_match <= 1))
            .then(|| {
                self.groups += 1;
                self.groups - 1
            });
        ScoreNode::Bool(BoolNode {
            must,
            filter,
            must_not,
            should_terms,
            should,
            minimum_should_match,
            group,
        })
    }
}

/// Whether `Weight.scorerSupplier` returns a scorer on the (single) segment:
/// `TermWeight` returns `null` for a term missing from the dictionary
/// (TermQuery.java:107-110, 133-143), `BooleanWeight` when a required clause has
/// none, when no clause has one, or when fewer SHOULD clauses than
/// `minimumNumberShouldMatch` have one (BooleanWeight.java:530-562).
/// Constant-score clauses (point, prefix, range, geo queries) are assumed to
/// have one.
fn has_scorer(node: &ScoreNode) -> bool {
    match node {
        ScoreNode::Span { term, .. } => term.has_scorer,
        ScoreNode::Term(term) => term.has_scorer,
        ScoreNode::Bool(bool_node) => {
            let should_count = bool_node.should_terms.len() + bool_node.should.len();
            bool_node
                .must
                .iter()
                .chain(bool_node.filter.iter())
                .all(has_scorer)
                && (!bool_node.must.is_empty() || !bool_node.filter.is_empty() || should_count > 0)
                && should_count >= bool_node.minimum_should_match
        }
        ScoreNode::DisMax(disjuncts) => disjuncts.iter().any(has_scorer),
        ScoreNode::Zero(inner) | ScoreNode::FunctionScore { inner, .. } => has_scorer(inner),
        ScoreNode::MatchAll { .. } | ScoreNode::Constant { .. } => true,
        ScoreNode::MatchNone => false,
    }
}

fn term_node_score<const PROFILE: u8>(
    ctx: &SearchScoringContext<'_>,
    weights: &[TermWeight],
    term: &TermNode,
    doc: u32,
    required: bool,
) -> Result<Option<f32>, OpenSearchError> {
    let Some(slot) = term.postings else {
        return Ok(None);
    };
    let postings = &ctx.terms[slot];
    let weight = term.weight.map(|slot| &weights[slot]);
    if required && postings.guaranteed_match && postings.doc_freq != 0 {
        return Ok(weight.and_then(|weight| weight.score(ctx, 1, doc)));
    }
    let freq = ctx.term_frequency(postings, doc)?;
    #[cfg(all(test, target_os = "linux"))]
    if PROFILE == 2 {
        fuzzy_disk_profile::record_frequency(freq);
    }
    Ok(weight.and_then(|weight| weight.score(ctx, freq, doc)))
}

/// L7: ES 8.6.1 / Lucene 9.4.2 score of the plan node `node` for `doc`.
///
/// `None` means the clause does not match the document (as far as the
/// scoring context can tell); `Some(score)` is the clause's `f32` score.
/// `required` is true when the document is known to match this clause
/// (every clause on the root's required path); it lets constant-score
/// clauses that the scoring context cannot evaluate (prefix, range, geo,
/// ...) count as matching without `_source`.
///
/// Combination follows the Lucene 9.4.2 scorers ES builds
/// (`Boolean2ScorerSupplier.getInternal` l.161-205):
/// * required part `req()` = `ConjunctionScorer` over the scoring MUST
///   clauses: `(float)` of the `double` sum (ConjunctionScorer.java:58-63);
///   FILTER-only => `FilterScorer` score `0f` (l.226-241);
/// * optional part `opt()` = the single SHOULD scorer, or
///   `DisjunctionSumScorer` / `WANDScorer` (msm > 1): `(float)` of the
///   `double` sum of the matching clauses;
/// * MUST + SHOULD: msm > 0 => `ConjunctionScorer([req, opt])` (double sum of
///   two floats), msm == 0 => `ReqOptSumScorer` (`float` addition). Both are
///   the correctly rounded `req + opt`.
fn plan_score<const PROFILE: u8>(
    node: &ScoreNode,
    doc: u32,
    ctx: &SearchScoringContext<'_>,
    weights: &[TermWeight],
    source: Option<&Value>,
    required: bool,
) -> Result<Option<f32>, OpenSearchError> {
    match node {
        ScoreNode::Term(term) => term_node_score::<PROFILE>(ctx, weights, term, doc, required),
        ScoreNode::Span { term, end } => {
            let (Some(postings), Some(weight)) = (term.postings, term.weight) else {
                return Ok(None);
            };
            let postings = &ctx.terms[postings];
            let freq = match (end, ctx.span_first_frequency) {
                (None, _) => ctx.term_frequency(postings, doc)?,
                (Some(0), _) => 0,
                (Some(1), Some(freq)) => freq,
                (Some(end), _) => {
                    if ctx.term_frequency(postings, doc)? == 0 {
                        return Ok(None);
                    }
                    let source = source.ok_or_else(|| span_source_error(ctx.index, doc))?;
                    span_accepted_frequency(
                        source,
                        ctx.mapping(),
                        &postings.field,
                        &postings.token,
                        *end,
                    )
                }
            };
            Ok(weights[weight].score(ctx, freq, doc))
        }
        ScoreNode::DisMax(disjuncts) => {
            let mut best = None;
            for clause in disjuncts {
                if let Some(score) =
                    plan_score::<PROFILE>(clause, doc, ctx, weights, source, false)?
                {
                    best = Some(best.map_or(score, |previous| f32::max(previous, score)));
                }
            }
            Ok(best)
        }
        ScoreNode::Zero(inner) => {
            if required {
                return Ok(Some(0.0));
            }
            Ok(plan_score::<PROFILE>(inner, doc, ctx, weights, source, false)?.map(|_| 0.0))
        }
        ScoreNode::MatchAll { boost } => Ok(Some(*boost)),
        ScoreNode::MatchNone => Ok(None),
        ScoreNode::Bool(bool_node) => {
            bool_node_score::<PROFILE>(bool_node, doc, ctx, weights, source, required)
        }
        ScoreNode::FunctionScore {
            inner,
            functions,
            score_mode,
            boost_mode,
        } => {
            let Some(sub_score) =
                plan_score::<PROFILE>(inner, doc, ctx, weights, source, required)?
            else {
                return Ok(None);
            };
            if functions.is_empty() {
                // `CustomBoostFactorScorer.score` l.408-410: no function =>
                // the sub-query score.
                return Ok(Some(sub_score));
            }
            let factor = combine_scoring_functions(
                functions,
                *score_mode,
                source,
                ctx.mapping(),
                &ctx.fuzzy_expansions,
            );
            Ok(Some(combine_with_boost_mode(
                sub_score,
                factor,
                *boost_mode,
            )))
        }
        ScoreNode::Constant { query, boost } => {
            if required {
                return Ok(Some(*boost));
            }
            // Link lot 2: an exact prefix matches iff its postings hold the
            // document (the ES predicate), with or without `_source`.
            if let SearchQuery::Prefix { field, value } = query {
                if let Some(postings) = ctx.exact_prefixes.get(&prefix_clause_key(field, value)) {
                    return Ok(postings
                        .as_ref()
                        .is_some_and(|set| set.contains(doc))
                        .then_some(*boost));
                }
            }
            match source {
                Some(source) => Ok(query_matches(query, source, ctx.mapping()).then_some(*boost)),
                // Unknown without `_source`: `scoring_needs_source` routes
                // every query with such a clause to a `_source`-backed path.
                None => Ok(Some(*boost)),
            }
        }
    }
}

fn bool_node_score<const PROFILE: u8>(
    node: &BoolNode,
    doc: u32,
    ctx: &SearchScoringContext<'_>,
    weights: &[TermWeight],
    source: Option<&Value>,
    required: bool,
) -> Result<Option<f32>, OpenSearchError> {
    let mut must_sum = 0.0_f64;
    for clause in &node.must {
        match plan_score::<PROFILE>(clause, doc, ctx, weights, source, required)? {
            Some(score) => must_sum += f64::from(score),
            None if required => must_sum += 0.0,
            None => return Ok(None),
        }
    }
    if !required {
        for clause in &node.filter {
            if plan_score::<PROFILE>(clause, doc, ctx, weights, source, false)?.is_none() {
                return Ok(None);
            }
        }
        for clause in &node.must_not {
            if plan_score::<PROFILE>(clause, doc, ctx, weights, source, false)?.is_some() {
                return Ok(None);
            }
        }
    }
    let has_required = !node.must.is_empty() || !node.filter.is_empty();
    let should_count = node.should_terms.len() + node.should.len();
    let effective_msm = if !has_required && node.minimum_should_match == 0 {
        1
    } else {
        node.minimum_should_match
    };
    let should_required = required && should_count > 0 && effective_msm == should_count;
    #[cfg(all(test, target_os = "linux"))]
    let optional_timer =
        (PROFILE != 0 && has_required && should_count > 0).then(fuzzy_disk_profile::start_optional);
    // Optional part: one `double` accumulator over the matching SHOULD
    // clauses (DisjunctionSumScorer.java:38-43, WANDScorer.java:522-529).
    let (mut should_sum, mut should_matches) =
        match node.group.and_then(|group| ctx.batched_group(group, doc)) {
            // MVP L1c: the term leaves were summed for the whole candidate
            // batch in one walk of their postings (same order).
            Some(batch) => batch,
            None => {
                let mut sum = 0.0_f64;
                let mut matches = 0_usize;
                for term in &node.should_terms {
                    if let Some(score) =
                        term_node_score::<PROFILE>(ctx, weights, term, doc, should_required)?
                    {
                        sum += f64::from(score);
                        matches += 1;
                    }
                }
                (sum, matches)
            }
        };
    for clause in &node.should {
        if let Some(score) =
            plan_score::<PROFILE>(clause, doc, ctx, weights, source, should_required)?
        {
            should_sum += f64::from(score);
            should_matches += 1;
        }
    }
    #[cfg(all(test, target_os = "linux"))]
    if let Some(timer) = optional_timer {
        fuzzy_disk_profile::finish_optional(timer);
    }
    if !required && should_matches < effective_msm {
        return Ok(None);
    }
    let required_score = must_sum as f32;
    let optional_score = (should_matches > 0).then_some(should_sum as f32);
    if should_count == 0 {
        // Pure conjunction (or FILTER / MUST_NOT only: score 0).
        return Ok(Some(required_score));
    }
    if !has_required {
        // Pure disjunction.
        return Ok(Some(optional_score.unwrap_or(0.0)));
    }
    Ok(Some(lucene_req_opt_sum(required_score, optional_score)))
}

/// MVP L1c: smallest candidate batch scored with the merged fuzzy pass
/// (below it the per-document lookups are cheaper than the setup).
const FUZZY_BATCH_MIN_IDS: usize = 64;

#[cfg(test)]
thread_local! {
    static DISK_SCORE_BATCH_TEST_CHUNK: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static DISK_SCORE_BATCH_TEST_DECLINE_AFTER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static DISK_SCORE_BATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static DISK_SCORE_BATCH_CURSORS_RELEASED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Test hook: disable the merged fuzzy pass (per-document reference).
    static FUZZY_BATCH_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn set_fuzzy_batch_disabled_for_test(disabled: bool) {
    FUZZY_BATCH_DISABLED.with(|cell| cell.set(disabled));
}

fn fuzzy_batch_disabled() -> bool {
    #[cfg(test)]
    {
        FUZZY_BATCH_DISABLED.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// MVP L1c: per document of a candidate batch, the `double` sum of the
/// matching term leaves of one disjunction and its membership.
#[derive(Debug, Default)]
struct GroupBatch {
    sums: Vec<f64>,
    hits: Vec<bool>,
    counts: Vec<u32>,
}

const DISK_SCORE_BATCH_MAX_IDS: usize = 64 * 1024;
const DISK_SCORE_BATCH_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug)]
struct DiskScoreBatch {
    group_count: usize,
    repeated: HashMap<usize, RepeatedPostings>,
    chunk_size: usize,
    end: usize,
}

#[derive(Debug)]
struct RepeatedPostings {
    matches: Vec<(u32, u32)>,
    ready: bool,
}

impl DiskScoreBatch {
    fn new(groups: &[(usize, &[TermNode])], term_count: usize) -> Self {
        let mut uses = vec![0u32; term_count];
        for (_, terms) in groups {
            for slot in terms.iter().filter_map(|term| term.postings) {
                uses[slot] += 1;
            }
        }
        let repeated = uses.iter().filter(|&&count| count > 1).count();
        // 12 bytes per candidate per group (sum and match count), 8 per
        // repeated term (candidate slot and frequency), and 4 for the id.
        let bytes_per_id = 12 * groups.len() + 8 * repeated + 4;
        let chunk_size = (DISK_SCORE_BATCH_BYTES / bytes_per_id).clamp(1, DISK_SCORE_BATCH_MAX_IDS);
        #[cfg(test)]
        let chunk_size = DISK_SCORE_BATCH_TEST_CHUNK.get().unwrap_or(chunk_size);
        Self {
            group_count: groups.len(),
            repeated: uses
                .iter()
                .enumerate()
                .filter(|&(_, &count)| count > 1)
                .map(|(slot, _)| {
                    (
                        slot,
                        RepeatedPostings {
                            matches: Vec::with_capacity(chunk_size),
                            ready: false,
                        },
                    )
                })
                .collect(),
            chunk_size,
            end: 0,
        }
    }

    fn reset(&mut self) {
        for term in self.repeated.values_mut() {
            term.matches.clear();
            term.ready = false;
        }
    }

    fn visit_term(
        &mut self,
        ctx: &SearchScoringContext<'_>,
        slot: usize,
        ids: &[u32],
        mut add: impl FnMut(usize, u32),
    ) -> Result<bool, OpenSearchError> {
        let Some(repeated) = self.repeated.get_mut(&slot) else {
            return ctx.visit_batch_term(slot, ids, add);
        };
        if !repeated.ready {
            let verified = ctx.visit_batch_term(slot, ids, |candidate, freq| {
                repeated.matches.push((candidate as u32, freq));
                add(candidate, freq);
            })?;
            repeated.ready = verified;
            return Ok(verified);
        }
        for &(candidate, freq) in &repeated.matches {
            add(candidate as usize, freq);
        }
        Ok(true)
    }
}

/// MVP L1c: [`term_node_score`] of every term of a disjunction for every
/// document of `ids` (ascending) at once. Each term's postings are walked
/// once against the batch, accumulating per document in clause order (the
/// order [`bool_node_score`] sums them in): bit-identical to the
/// per-document scorer, without its per-document `binary_search` x terms.
fn batch_term_group(
    ctx: &SearchScoringContext<'_>,
    plan: &ScorePlan,
    terms: &[TermNode],
    ids: &[u32],
) -> GroupBatch {
    let mut sums = vec![0.0_f64; ids.len()];
    let mut hits = vec![false; ids.len()];
    for term in terms {
        let (Some(postings), Some(weight)) = (term.postings, term.weight) else {
            continue;
        };
        let Some(view) = ctx.terms[postings].ram else {
            continue;
        };
        let weight = &plan.weights[weight];
        for_each_common_doc(ids, view.doc_ids, |slot, posting| {
            if let Some(score) = weight.score(ctx, u64::from(view.freqs[posting]), ids[slot]) {
                sums[slot] += f64::from(score);
                hits[slot] = true;
            }
        });
    }
    GroupBatch {
        sums,
        hits,
        counts: Vec::new(),
    }
}

/// MVP L1c: every merged-pass slot of the plan with its term leaves.
fn collect_term_groups<'p>(
    node: &'p ScoreNode,
    out: &mut Vec<(usize, &'p [TermNode])>,
    scoring_only: bool,
) {
    match node {
        ScoreNode::Bool(bool_node) => {
            if let Some(group) = bool_node.group {
                out.push((group, bool_node.should_terms.as_slice()));
            }
            for clause in bool_node.must.iter().chain(&bool_node.should) {
                collect_term_groups(clause, out, scoring_only);
            }
            if !scoring_only {
                for clause in bool_node.filter.iter().chain(&bool_node.must_not) {
                    collect_term_groups(clause, out, scoring_only);
                }
            }
        }
        ScoreNode::DisMax(disjuncts) => {
            for clause in disjuncts {
                collect_term_groups(clause, out, scoring_only);
            }
        }
        ScoreNode::FunctionScore { inner, .. } => {
            collect_term_groups(inner, out, scoring_only);
        }
        ScoreNode::Zero(inner) if !scoring_only => {
            collect_term_groups(inner, out, scoring_only);
        }
        ScoreNode::Term(_)
        | ScoreNode::Span { .. }
        | ScoreNode::Zero(_)
        | ScoreNode::MatchAll { .. }
        | ScoreNode::MatchNone
        | ScoreNode::Constant { .. } => {}
    }
}

/// L7: `FunctionScoreQuery.FunctionFactorScorer.computeScore` (ES 8.6.1
/// FunctionScoreQuery.java l.420-480): every function in `double`, combined
/// with `score_mode`; a function whose filter does not match the document is
/// skipped; no applicable function => factor `1d`. `AVG` divides the total by
/// the sum of the applied functions' weights (`ScoreFunction.getWeight`, 1
/// for an unweighted function), `SUM` keeps the total.
fn combine_scoring_functions(
    functions: &[ScoringFunctionClause],
    mode: ScoreMode,
    source: Option<&Value>,
    mapping: &IndexMapping,
    expansions: &PreparedFuzzyExpansions,
) -> f64 {
    let mut applied: Vec<(f64, f64)> = Vec::with_capacity(functions.len());
    for clause in functions {
        let applies = match (&clause.filter, source) {
            (Some(filter), Some(src)) => {
                query_matches_with_expansions(filter, src, mapping, Some(expansions))
            }
            (Some(_), None) => false,
            (None, _) => true,
        };
        if !applies {
            continue;
        }
        let raw = evaluate_scoring_function(&clause.function, source, mapping);
        // `WeightFactorFunction`: `leafFunction.score(..) * getWeight()`, the
        // weight being a `float`.
        let weight = clause.weight.map_or(1.0, |w| f64::from(w as f32));
        let score = match clause.weight {
            Some(_) => raw * weight,
            None => raw,
        };
        applied.push((score, weight));
        if mode == ScoreMode::First {
            break;
        }
    }
    if applied.is_empty() {
        return 1.0;
    }
    match mode {
        ScoreMode::First => applied[0].0,
        ScoreMode::Multiply => applied
            .iter()
            .fold(1.0, |factor, (score, _)| factor * score),
        ScoreMode::Max => applied
            .iter()
            .fold(f64::NEG_INFINITY, |max, (score, _)| max.max(*score)),
        ScoreMode::Min => applied
            .iter()
            .fold(f64::INFINITY, |min, (score, _)| min.min(*score)),
        ScoreMode::Sum | ScoreMode::Avg => {
            let mut total = 0.0_f64;
            let mut weight_sum = 0.0_f64;
            for (score, weight) in &applied {
                total += score;
                weight_sum += weight;
            }
            if weight_sum == 0.0 {
                1.0
            } else if mode == ScoreMode::Avg {
                total / weight_sum
            } else {
                total
            }
        }
    }
}

/// L7: ES 8.6.1 `CombineFunction.combine(double queryScore, double funcScore,
/// double maxBoost)` (CombineFunction.java), `maxBoost` at its default
/// `Float.MAX_VALUE`, result cast to `float`.
fn combine_with_boost_mode(inner: f32, factor: f64, mode: BoostMode) -> f32 {
    let query_score = f64::from(inner);
    let func = factor.min(f64::from(f32::MAX));
    match mode {
        BoostMode::Multiply => (query_score * func) as f32,
        BoostMode::Replace => func as f32,
        BoostMode::Sum => (query_score + func) as f32,
        BoostMode::Avg => ((func + query_score) / 2.0) as f32,
        BoostMode::Min => query_score.min(func) as f32,
        BoostMode::Max => query_score.max(func) as f32,
    }
}

/// A5 phase 2: evaluate one scoring function against a document's
/// `_source`. Missing / non-numeric field values fall back to the
/// `missing` value (for `field_value_factor`) or to a neutral factor
/// (1.0 for `Weight`, the `decay` floor for `GaussDecay`).
fn evaluate_scoring_function(
    function: &ScoringFunction,
    source: Option<&Value>,
    mapping: &IndexMapping,
) -> f64 {
    match function {
        // `WeightFactorFunction` over `ScoreOne`: `1.0 * weight` (float).
        ScoringFunction::Weight { value } => f64::from(*value as f32),
        ScoringFunction::FieldValueFactor {
            field,
            factor,
            modifier,
            missing,
        } => {
            let raw = source
                .and_then(|src| lookup_numeric_field(src, field, mapping))
                .unwrap_or(*missing);
            // `FieldValueFactorFunction`: `value * boostFactor` with a float
            // `boostFactor`.
            let scaled = raw * f64::from(*factor as f32);
            apply_field_value_modifier(scaled, *modifier)
        }
        ScoringFunction::Decay {
            field,
            origin_days,
            scale_days,
            decay,
            kind,
        } => {
            let Some(doc_text) = source.and_then(|src| lookup_text_field(src, field)) else {
                // Missing field — return the decay floor so the doc is
                // still rankable but penalised the same way ES does.
                return *decay;
            };
            let Some(doc_days) = parse_yyyymmdd_to_days(&doc_text) else {
                return *decay;
            };
            let distance = (origin_days - doc_days).abs() as f64;
            // ES 7.x decay curves (no offset in MVP). Not bit-aligned with
            // ES's millisecond date decay (L7: not used by deces-backend).
            match kind {
                DecayKind::Gauss => {
                    let sigma_sq = scale_days * scale_days;
                    (-distance * distance * (1.0_f64 / *decay).ln() / sigma_sq).exp()
                }
                DecayKind::Exp => (-distance * (1.0_f64 / *decay).ln() / *scale_days).exp(),
                DecayKind::Linear => (1.0 - distance * (1.0 - *decay) / *scale_days).max(0.0),
            }
        }
    }
}

/// ES 8.6.1 `FieldValueFactorFunction.Modifier` (l.140-199): `LOG1P` is
/// `Math.log10(n + 1)`, `SQRT` `Math.sqrt(n)`, `RECIPROCAL` `1.0 / n`. The
/// negative / zero guards are Surch's (ES rejects a negative result).
fn apply_field_value_modifier(value: f64, modifier: FieldValueModifier) -> f64 {
    match modifier {
        FieldValueModifier::None => value,
        FieldValueModifier::Log1p => (value + 1.0).log10(),
        FieldValueModifier::Sqrt => {
            if value < 0.0 {
                0.0
            } else {
                value.sqrt()
            }
        }
        FieldValueModifier::Reciprocal => {
            if value == 0.0 {
                0.0
            } else {
                1.0 / value
            }
        }
    }
}

/// Read a numeric field from `_source`. Honours integers, floats and
/// numeric strings (matchID emits `AGE_DECES` as integer JSON, but
/// keyword indexes serialise dates as strings; numeric strings are
/// permissive here so the same helper handles both shapes).
fn lookup_numeric_field(source: &Value, field: &str, mapping: &IndexMapping) -> Option<f64> {
    if let Some(kind) = mapped_integer_type(Some(mapping), field) {
        return integer_read_value(lookup_sort_value(source, field)?, kind, false)?.as_f64();
    }
    let value = source.get(field)?;
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse::<f64>().ok(),
        _ => None,
    }
}

/// Read a text field from `_source`. Used by `GaussDecay` to pick
/// up `YYYYMMDD` keyword fields.
fn lookup_text_field(source: &Value, field: &str) -> Option<String> {
    match source.get(field)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// A term has one postings slot even when different rewrites give it
/// different boosts or blended frequencies.
#[derive(Debug)]
struct ScoringTerm<'a> {
    field: String,
    token: String,
    doc_freq: u64,
    ram: Option<TermScoringView<'a>>,
    cursor: Option<std::cell::RefCell<TermFrequencyCursor<'a>>>,
    guaranteed_match: bool,
    maxscore: Option<MaxScorePostings>,
}

/// The separate legacy MaxScore executor needs complete posting slices.
#[derive(Debug)]
struct MaxScorePostings {
    doc_ids: Vec<u32>,
    freqs: Vec<u32>,
    block_metas: Vec<BlockMeta>,
}

impl ScoringTerm<'_> {
    fn postings_view(&self) -> Option<TermScoringView<'_>> {
        if let Some(owned) = &self.maxscore {
            return Some(TermScoringView {
                doc_freq: self.doc_freq,
                doc_ids: &owned.doc_ids,
                freqs: &owned.freqs,
                block_metas: &owned.block_metas,
            });
        }
        self.ram
    }
}

#[cfg(test)]
#[path = "search_score_main.rs"]
mod search_score_main;

#[cfg(test)]
thread_local! {
    static MAIN_SCORING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Query-local field and term statistics, borrowed under one index read
/// guard. String keys are used during setup; the scoring loop uses slots.
#[derive(Debug, Default)]
struct SearchScoringContext<'a> {
    mapping: Option<&'a IndexMapping>,
    index: &'a str,
    disk_backed: bool,
    field_slots: BTreeMap<String, usize>,
    fields: Vec<FieldScoringStats<'a>>,
    term_slots: BTreeMap<String, BTreeMap<String, usize>>,
    terms: Vec<ScoringTerm<'a>>,
    #[cfg(test)]
    reference: Option<search_score_main::SearchScoringContext<'a>>,
    /// MVP L1: per fuzzy clause (keyed by [`fuzzy_clause_key`]), the
    /// expansions of each analysed token, resolved once per query. Their
    /// terms have slots like any other token.
    fuzzy_expansions: PreparedFuzzyExpansions,
    /// Link lot 2: per `prefix` clause that [`prefix_is_exact`] accepts
    /// (keyed by [`prefix_clause_key`]), its postings (`None`: no document
    /// holds the prefix). A non-required such clause scores by membership.
    exact_prefixes: HashMap<String, Option<surch_index::document_index::PrefixSet<'a>>>,
    plan: Option<ScorePlan>,
    // Set only by the exact top-K bound passes. The ordinary scorer checks
    // positions from the document source.
    span_first_frequency: Option<u64>,
    /// Per `BoolNode::group`, the merged sum and membership of its term
    /// leaves for each candidate in the current batch.
    group_batch: Vec<GroupBatch>,
    disk_batch: Option<DiskScoreBatch>,
    /// MVP L1c: the ascending ids the batch was computed for.
    batch_ids: Vec<u32>,
    /// Position in the current chunk of the document being scored,
    /// set by the scoring loop ([`Self::set_batch_slot`]).
    batch_slot: usize,
}

impl<'a> SearchScoringContext<'a> {
    #[cfg(test)]
    fn new(reader: &IndexReader<'a>, query: &SearchQuery) -> Result<Self, OpenSearchError> {
        Self::new_prepared(reader, query, None, None, false)
    }

    /// Construct scoring weights, reusing the fuzzy expansions candidate
    /// resolution already computed for this query (`prepared`, keyed by
    /// [`fuzzy_clause_key`]); a clause missing from it is expanded here.
    /// PR #29 review (P1): likewise `prepared_prefixes` carries the
    /// out-of-window exact prefix sets candidate resolution built, so
    /// scoring reuses the one shared `Arc` instead of rebuilding the
    /// union; a clause missing from it reads through
    /// [`IndexReader::exact_prefix_postings_checked`].
    ///
    /// PR #29 review #13.92 (P1-4): construction is FALLIBLE. An exact
    /// prefix (or scoring term) whose postings read fails propagates
    /// as the ES-shaped 500 ([`prefix_read_error`] /
    /// [`term_read_error`]) — never `.ok()`/`.flatten()` into an
    /// unexact clause, and never a decline that hydrates the
    /// candidates and retries the same read.
    fn new_prepared(
        reader: &IndexReader<'a>,
        query: &SearchQuery,
        prepared: Option<&PreparedFuzzyExpansions>,
        prepared_prefixes: Option<&PreparedExactPrefixes>,
        required_terms_known: bool,
    ) -> Result<Self, OpenSearchError> {
        #[cfg(test)]
        SCORERS_PREPARED.with(|cell| cell.set(cell.get().saturating_add(1)));
        #[cfg(test)]
        if MAIN_SCORING.get() {
            return Ok(Self {
                reference: Some(search_score_main::SearchScoringContext::new_prepared(
                    reader,
                    query,
                    prepared,
                    prepared_prefixes,
                )?),
                ..Self::default()
            });
        }
        let mut context = Self::load(reader, query, prepared)?;
        if context.disk_backed && required_terms_known {
            context.mark_required_terms(query);
        }
        let mut prefixes = Vec::new();
        collect_prefix_clauses(query, &mut prefixes);
        // P2-1: identical clauses load once (a repeated optional `should`
        // prefix rebuilt the term-dictionary union per occurrence when the
        // candidate phase had not prepared it).
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        for (field, value) in prefixes {
            if !seen.insert((field.to_owned(), value.to_owned())) {
                continue;
            }
            if let Some(set) = prepared_prefixes
                .and_then(|prepared| prepared.get(&(field.to_owned(), value.to_owned())))
            {
                context.exact_prefixes.insert(
                    prefix_clause_key(field, value),
                    Some(surch_index::document_index::PrefixSet::Terms(
                        std::sync::Arc::clone(set),
                    )),
                );
                continue;
            }
            match reader.exact_prefix_postings_checked(field, value) {
                Ok(Some(postings)) => {
                    context
                        .exact_prefixes
                        .insert(prefix_clause_key(field, value), postings);
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(prefix_read_error(reader.index_name(), field, value, error));
                }
            }
        }
        // L7: compile the query once (Lucene rewrite + weights).
        context.plan = Some(ScorePlan::build(query, &context));
        Ok(context)
    }

    /// Load field statistics, verified term counts and fuzzy expansions.
    /// Attested disk lists are opened only when needed for scoring.
    fn load(
        reader: &IndexReader<'a>,
        query: &SearchQuery,
        prepared: Option<&PreparedFuzzyExpansions>,
    ) -> Result<Self, OpenSearchError> {
        let _timer = SearchPhaseTimer::start(|work| &mut work.score_ctx_load_us);
        let mapping = reader.mapping();
        let mut field_tokens = BTreeMap::<String, BTreeSet<String>>::new();
        collect_scoring_field_tokens(query, mapping, &mut field_tokens);
        // MVP L1: fuzzy clauses score over their EXPANDED terms, so expand
        // them once here (same FST walk + top-terms selection as candidate
        // resolution) and register every kept term for stats loading.
        let mut fuzzy_expansions = HashMap::new();
        let mut fuzzy_clauses = Vec::new();
        collect_fuzzy_clauses(query, &mut fuzzy_clauses);
        for key in fuzzy_clauses.into_iter().filter_map(fuzzy_clause_key) {
            if fuzzy_expansions.contains_key(&key) {
                continue;
            }
            let expansions = match prepared.and_then(|prepared| prepared.get(&key)) {
                Some(expansions) => std::sync::Arc::clone(expansions),
                None => std::sync::Arc::new(key.expand(reader)?),
            };
            let terms = field_tokens.entry(key.field.clone()).or_default();
            for expansion in expansions.iter() {
                terms.extend(expansion.terms.iter().map(|scored| scored.term.clone()));
            }
            fuzzy_expansions.insert(key, expansions);
        }
        let mut context = Self {
            mapping: Some(mapping),
            index: reader.index_name(),
            fuzzy_expansions,
            disk_backed: reader.postings_disk_backed(),
            ..Self::default()
        };
        for (field, tokens) in field_tokens {
            if let Some(stats) = reader.field_scoring_stats(&field) {
                context
                    .field_slots
                    .insert(field.clone(), context.fields.len());
                context.fields.push(stats);
            }
            let mut slots = BTreeMap::new();
            for token in tokens {
                let read_error =
                    |error| term_read_error(reader.index_name(), &field, &token, error);
                let (doc_freq, ram, cursor) = if context.disk_backed {
                    let cursor = reader
                        .term_frequency_cursor(&field, &token)
                        .map_err(read_error)?;
                    let df = cursor.doc_freq();
                    let cursor = (df != 0).then(|| std::cell::RefCell::new(cursor));
                    (df, None, cursor)
                } else {
                    let view = reader
                        .term_scoring_view_checked(&field, &token)
                        .map_err(read_error)?;
                    (view.doc_freq, Some(view), None)
                };
                slots.insert(token.clone(), context.terms.len());
                context.terms.push(ScoringTerm {
                    field: field.clone(),
                    token,
                    doc_freq,
                    ram,
                    cursor,
                    guaranteed_match: false,
                    maxscore: None,
                });
            }
            context.term_slots.insert(field, slots);
        }
        Ok(context)
    }

    /// For an exact candidate set on the same snapshot, the original
    /// conjunction proves these terms match. In particular a rewrite can
    /// promote a SHOULD to MUST, which alone is not a membership proof.
    fn mark_required_terms(&mut self, query: &SearchQuery) {
        let (field, tokens) = match query {
            SearchQuery::Bool { must, .. } => {
                for clause in must {
                    self.mark_required_terms(clause);
                }
                return;
            }
            SearchQuery::FunctionScore { inner, .. } => {
                self.mark_required_terms(inner);
                return;
            }
            SearchQuery::Term { field, value } => {
                let Some(token) = crate::state::accepted_term_token(field, value, self.mapping())
                else {
                    return;
                };
                (field, vec![token])
            }
            SearchQuery::Match {
                field,
                value,
                operator,
            } => {
                let tokens = self.mapping().search_terms(field, value);
                if *operator != MatchOperator::And && tokens.len() != 1 {
                    return;
                }
                (field, tokens)
            }
            _ => return,
        };
        let Some(stats) = self.field_stats(field) else {
            return;
        };
        if stats.norms_enabled
            || field_scoring_kind(self.mapping(), field)
                != (FieldScoringKind::Bm25 { docs_only: true })
        {
            return;
        }
        for token in tokens {
            if let Some(slot) = self.term_slot(field, &token) {
                self.terms[slot].guaranteed_match = true;
            }
        }
    }

    /// Materialize slices solely for the existing Match/MultiMatch MaxScore
    /// executor, which owns candidate traversal and block-max pruning.
    fn prepare_maxscore(&mut self) -> Result<(), OpenSearchError> {
        for term in &mut self.terms {
            let Some(cursor) = term.cursor.take() else {
                continue;
            };
            if let Some((doc_ids, freqs)) = cursor
                .into_inner()
                .into_postings()
                .map_err(|error| term_read_error(self.index, &term.field, &term.token, error))?
            {
                let block_metas = freqs
                    .chunks(BLOCK_SIZE)
                    .map(|chunk| BlockMeta {
                        max_term_freq: chunk.iter().copied().max().unwrap_or(0),
                    })
                    .collect();
                term.maxscore = Some(MaxScorePostings {
                    doc_ids,
                    freqs,
                    block_metas,
                });
            }
        }
        Ok(())
    }

    /// MVP L1c: sum the term leaves of every disjunction of the plan (the
    /// fuzzy expansions, flattened or not) for all of `ids` (ascending,
    /// the order the caller then scores them in) in one merged pass each.
    /// The caller announces each document's position with
    /// [`Self::set_batch_slot`]; a document scored out of that order falls
    /// back to the per-document scorer (same result).
    fn prepare_batch(&mut self, query: &SearchQuery, ids: &[u32]) {
        #[cfg(test)]
        if let Some(reference) = &mut self.reference {
            reference.prepare_batch(query, ids);
            return;
        }
        let _ = query;
        if fuzzy_batch_disabled()
            || ids.len() < FUZZY_BATCH_MIN_IDS
            || !ids.windows(2).all(|pair| pair[0] < pair[1])
        {
            return;
        }
        let Some(plan) = self.plan.as_ref() else {
            return;
        };
        if plan.groups == 0 {
            return;
        }
        let mut groups = Vec::with_capacity(plan.groups);
        collect_term_groups(&plan.root, &mut groups, self.disk_backed);
        if groups.is_empty() {
            return;
        }
        let mut batch = Vec::new();
        batch.resize_with(plan.groups, GroupBatch::default);
        if self.disk_backed {
            self.disk_batch = Some(DiskScoreBatch::new(&groups, self.terms.len()));
            self.group_batch = batch;
            return;
        }
        for (group, terms) in groups {
            batch[group] = batch_term_group(self, plan, terms, ids);
        }
        self.group_batch = batch;
        self.batch_ids = ids.to_vec();
        self.batch_slot = 0;
    }

    /// Announce the next candidate, filling the next disk batch on demand.
    fn set_batch_slot(&mut self, ids: &[u32], slot: usize) -> Result<(), OpenSearchError> {
        Stage::Scoring.at(slot)?;
        #[cfg(test)]
        if let Some(reference) = &self.reference {
            reference.set_batch_slot(slot);
        }
        if self
            .disk_batch
            .as_ref()
            .is_some_and(|batch| slot == batch.end)
        {
            #[cfg(all(test, target_os = "linux"))]
            let timer = fuzzy_disk_profile::Phase::Batch.start();
            let mut batch = self.disk_batch.take().unwrap();
            batch.end = (slot + batch.chunk_size).min(ids.len());
            let chunk = &ids[slot..batch.end];
            let mut scores = std::mem::take(&mut self.group_batch);
            self.batch_ids.clear();
            if self.fill_disk_batch(chunk, &mut batch, &mut scores)? {
                #[cfg(test)]
                DISK_SCORE_BATCHES.set(DISK_SCORE_BATCHES.get() + 1);
                self.batch_ids.extend_from_slice(chunk);
                self.group_batch = scores;
                self.disk_batch = Some(batch);
            } else {
                self.batch_ids = Vec::new();
                for cursor in self
                    .terms
                    .iter_mut()
                    .filter_map(|term| term.cursor.as_mut())
                {
                    let _released = cursor.get_mut().clear_batch_postings();
                    #[cfg(test)]
                    DISK_SCORE_BATCH_CURSORS_RELEASED
                        .set(DISK_SCORE_BATCH_CURSORS_RELEASED.get() + usize::from(_released));
                }
            }
            #[cfg(all(test, target_os = "linux"))]
            timer.finish();
        }
        let offset = self
            .disk_batch
            .as_ref()
            .map_or(0, |batch| batch.end - self.batch_ids.len());
        self.batch_slot = slot.checked_sub(offset).unwrap_or(usize::MAX);
        Ok(())
    }

    fn fill_disk_batch(
        &self,
        ids: &[u32],
        batch: &mut DiskScoreBatch,
        scores: &mut [GroupBatch],
    ) -> Result<bool, OpenSearchError> {
        let plan = self.plan.as_ref().unwrap();
        let mut groups = Vec::with_capacity(batch.group_count);
        collect_term_groups(&plan.root, &mut groups, true);
        batch.reset();
        for (group, terms) in groups {
            let scores = &mut scores[group];
            scores.sums.clear();
            scores.sums.resize(ids.len(), 0.0);
            scores.counts.clear();
            scores.counts.resize(ids.len(), 0);
            for term in terms {
                let Some(postings) = term.postings else {
                    continue;
                };
                #[cfg(test)]
                if let Some(remaining) = DISK_SCORE_BATCH_TEST_DECLINE_AFTER.get() {
                    if remaining == 0 {
                        return Ok(false);
                    }
                    DISK_SCORE_BATCH_TEST_DECLINE_AFTER.set(Some(remaining - 1));
                }
                let weight = term.weight.map(|slot| &plan.weights[slot]);
                // Add each leaf in precisely the score plan's clause order.
                // The enclosing bool still combines its sub-scorers.
                if !batch.visit_term(self, postings, ids, |slot, freq| {
                    if let Some(score) =
                        weight.and_then(|weight| weight.score(self, u64::from(freq), ids[slot]))
                    {
                        scores.sums[slot] += f64::from(score);
                        scores.counts[slot] += 1;
                    }
                })? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn visit_batch_term(
        &self,
        slot: usize,
        ids: &[u32],
        visit: impl FnMut(usize, u32),
    ) -> Result<bool, OpenSearchError> {
        let term = &self.terms[slot];
        let Some(cursor) = &term.cursor else {
            return Ok(true);
        };
        let read_error = |error| term_read_error(self.index, &term.field, &term.token, error);
        #[cfg(test)]
        if crate::state::consume_term_read_error_injection_for_field(&term.field) {
            return Err(read_error(PostingsReadError::Io));
        }
        let scan = || cursor.borrow_mut().visit_matches(ids, visit);
        #[cfg(all(test, target_os = "linux"))]
        let scan = || fuzzy_disk_profile::measure_batch_postings(scan);
        scan().map_err(read_error)
    }

    /// The merged sum and match count for the announced candidate.
    fn batched_group(&self, group: usize, doc: u32) -> Option<(f64, usize)> {
        let batch = self.group_batch.get(group)?;
        let slot = self.batch_slot;
        if self.batch_ids.get(slot) != Some(&doc) {
            return None;
        }
        let sum = *batch.sums.get(slot)?;
        let matches = batch
            .counts
            .get(slot)
            .map_or_else(|| usize::from(batch.hits[slot]), |&count| count as usize);
        Some((sum, matches))
    }

    /// The index mapping. Empty/default mapping when the index was absent
    /// (mirrors the old `state.index_mapping(index).unwrap_or_default()`).
    fn mapping(&self) -> &IndexMapping {
        #[cfg(test)]
        if let Some(reference) = &self.reference {
            return reference.mapping();
        }
        self.mapping.unwrap_or(&EMPTY_MAPPING)
    }

    fn field_stats(&self, field: &str) -> Option<&FieldScoringStats<'a>> {
        #[cfg(test)]
        if let Some(reference) = &self.reference {
            return reference.field_stats(field);
        }
        self.field_slots.get(field).map(|&slot| &self.fields[slot])
    }

    fn term_slot(&self, field: &str, token: &str) -> Option<usize> {
        self.term_slots.get(field)?.get(token).copied()
    }

    fn term_stats(&self, field: &str, token: &str) -> Option<TermScoringView<'_>> {
        #[cfg(test)]
        if let Some(reference) = &self.reference {
            return reference.term_stats(field, token);
        }
        self.terms[self.term_slot(field, token)?].postings_view()
    }

    fn term_frequency(&self, term: &ScoringTerm<'_>, doc: u32) -> Result<u64, OpenSearchError> {
        #[cfg(test)]
        if term.cursor.is_some()
            && crate::state::consume_term_read_error_injection_for_field(&term.field)
        {
            return Err(term_read_error(
                self.index,
                &term.field,
                &term.token,
                PostingsReadError::Io,
            ));
        }
        match (term.postings_view(), &term.cursor) {
            (Some(view), _) => Ok(view.term_freq(doc)),
            (_, Some(cursor)) => cursor
                .borrow_mut()
                .frequency(doc)
                .map_err(|error| term_read_error(self.index, &term.field, &term.token, error)),
            _ => Ok(0),
        }
    }
}

/// Shared empty mapping so [`SearchScoringContext::mapping`] can hand out
/// a `&IndexMapping` even when the index does not exist, matching the old
/// `unwrap_or_default()` behaviour without allocating per call.
static EMPTY_MAPPING: std::sync::LazyLock<IndexMapping> =
    std::sync::LazyLock::new(IndexMapping::default);

fn collect_scoring_field_tokens(
    query: &SearchQuery,
    mapping: &IndexMapping,
    field_tokens: &mut BTreeMap<String, BTreeSet<String>>,
) {
    match query {
        SearchQuery::Match { field, value, .. } | SearchQuery::MatchPhrase { field, value } => {
            insert_scoring_tokens(field_tokens, mapping, field, value);
        }
        // MVP L1: fuzzy clauses register their EXPANDED terms instead (see
        // `SearchScoringContext::new` / `collect_fuzzy_clauses`).
        SearchQuery::Fuzzy { .. } => {}
        // L7: a `term` query scores with BM25 on its normalised term —
        // under the unified guard, so a raw-empty leaf registers no
        // scoring token at all. Fix2 P1-4: an object-typed field
        // registers none either — no stats/posting read for its
        // serialized-object term.
        SearchQuery::Term { field, .. } if crate::state::term_field_is_object(mapping, field) => {}
        SearchQuery::Term { field, value } => {
            if let Some(token) = crate::state::accepted_term_token(field, value, mapping) {
                field_tokens.entry(field.clone()).or_default().insert(token);
            }
        }
        SearchQuery::SpanTerm { field, .. } | SearchQuery::SpanFirst { field, .. }
            if crate::state::term_field_is_object(mapping, field) => {}
        SearchQuery::SpanTerm { field, value, .. }
        | SearchQuery::SpanFirst { field, value, .. } => {
            let term = mapping.span_term_lookup_value(field, value);
            field_tokens
                .entry(field.clone())
                .or_default()
                .insert(term.into_owned());
        }
        SearchQuery::MultiMatch { query, fields, .. } => {
            for field in fields {
                insert_scoring_tokens(field_tokens, mapping, field, query);
            }
        }
        SearchQuery::Bool {
            must,
            filter,
            must_not,
            should,
            ..
        } => {
            // `filter` clauses do not score but we still need their term
            // statistics for correct posting candidate evaluation when
            // they wrap scoring sub-queries indirectly (cheap, idempotent).
            for clause in must
                .iter()
                .chain(filter.iter())
                .chain(must_not.iter())
                .chain(should.iter())
            {
                collect_scoring_field_tokens(clause, mapping, field_tokens);
            }
        }
        SearchQuery::FunctionScore { inner, .. } => {
            collect_scoring_field_tokens(inner, mapping, field_tokens);
        }
        // `geo_distance` does not contribute term statistics.
        SearchQuery::GeoDistance { .. } => {}
        _ => {}
    }
}

fn insert_scoring_tokens(
    field_tokens: &mut BTreeMap<String, BTreeSet<String>>,
    mapping: &IndexMapping,
    field: &str,
    query: &str,
) {
    let tokens = mapping.search_terms(field, query);
    if tokens.is_empty() {
        return;
    }
    field_tokens
        .entry(field.to_owned())
        .or_default()
        .extend(tokens);
}

/// MVP L1: the fuzzy clauses the scoring plan expands. L7: `filter` and
/// `must_not` clauses are included — they never score, but under a
/// non-required (`should`) branch their match status decides whether the
/// branch matches.
fn collect_fuzzy_clauses<'q>(query: &'q SearchQuery, out: &mut Vec<&'q SearchQuery>) {
    match query {
        SearchQuery::Fuzzy { .. } => out.push(query),
        SearchQuery::Bool {
            must,
            filter,
            must_not,
            should,
            ..
        } => {
            for clause in must
                .iter()
                .chain(filter.iter())
                .chain(must_not.iter())
                .chain(should.iter())
            {
                collect_fuzzy_clauses(clause, out);
            }
        }
        SearchQuery::FunctionScore {
            inner, functions, ..
        } => {
            collect_fuzzy_clauses(inner, out);
            // Filters do not narrow the inner hit set. They still need the same
            // dictionary rewrite to decide which weights apply to each hit.
            for filter in functions
                .iter()
                .filter_map(|function| function.filter.as_ref())
            {
                collect_fuzzy_clauses(filter, out);
            }
        }
        _ => {}
    }
}

/// Link lot 2: the `(field, value)` of every `prefix` clause of `query`,
/// at any depth (same walk as [`collect_fuzzy_clauses`]).
fn collect_prefix_clauses<'q>(query: &'q SearchQuery, out: &mut Vec<(&'q str, &'q str)>) {
    match query {
        SearchQuery::Prefix { field, value } => out.push((field, value)),
        SearchQuery::Bool {
            must,
            filter,
            must_not,
            should,
            ..
        } => {
            for clause in must
                .iter()
                .chain(filter.iter())
                .chain(must_not.iter())
                .chain(should.iter())
            {
                collect_prefix_clauses(clause, out);
            }
        }
        SearchQuery::FunctionScore { inner, .. } => collect_prefix_clauses(inner, out),
        _ => {}
    }
}

impl SearchScoringContext<'_> {
    /// Link lot 2 (review F3): whether every `prefix` clause of `query`
    /// that `ctx` declares exact has its postings in
    /// [`Self::exact_prefixes`]. Both read the index mapping, at different
    /// times; a mapping change in between must not let a clause score
    /// without `_source` and without postings.
    fn holds_exact_prefixes(&self, query: &SearchQuery, ctx: &CandidateCtx<'_>) -> bool {
        #[cfg(test)]
        let exact_prefixes = self
            .reference
            .as_ref()
            .map_or(&self.exact_prefixes, |ctx| &ctx.exact_prefixes);
        #[cfg(not(test))]
        let exact_prefixes = &self.exact_prefixes;
        let mut prefixes = Vec::new();
        collect_prefix_clauses(query, &mut prefixes);
        prefixes.into_iter().all(|(field, value)| {
            !ctx.prefix_is_exact(field, value)
                || exact_prefixes.contains_key(&prefix_clause_key(field, value))
        })
    }
}

/// Link lot 2: key of a `prefix` clause in
/// [`SearchScoringContext::exact_prefixes`].
fn prefix_clause_key(field: &str, value: &str) -> String {
    format!("{field}\u{0}{value}")
}

/// MVP L1: identity of a fuzzy clause's expansion inside one query (two
/// clauses with the same field, text and expansion parameters share it).
/// Every parameter a fuzzy clause's expansion depends on (link lot 3
/// review F2: a typed key, so two distinct clauses never share one — the
/// former `\u{1f}`-joined string collided when a field or value held the
/// separator).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FuzzyClauseKey {
    field: String,
    value: String,
    fuzziness: surch_search::fuzzy::Fuzziness,
    prefix_length: usize,
    max_expansions: usize,
    transpositions: bool,
}

impl FuzzyClauseKey {
    fn expand(
        &self,
        reader: &IndexReader<'_>,
    ) -> Result<Vec<FuzzyTokenExpansion>, OpenSearchError> {
        let config = fuzzy_config(
            self.fuzziness,
            self.prefix_length,
            self.max_expansions,
            self.transpositions,
        );
        reader
            .fuzzy_expansions(&self.field, &self.value, config)
            .map_err(|error| term_read_error(reader.index_name(), &self.field, &self.value, error))
    }
}

/// The [`FuzzyClauseKey`] of a fuzzy clause, `None` for any other query.
fn fuzzy_clause_key(query: &SearchQuery) -> Option<FuzzyClauseKey> {
    match query {
        SearchQuery::Fuzzy {
            field,
            value,
            fuzziness,
            prefix_length,
            max_expansions,
            transpositions,
            ..
        } => Some(FuzzyClauseKey {
            field: field.clone(),
            value: value.clone(),
            fuzziness: *fuzziness,
            prefix_length: *prefix_length,
            max_expansions: *max_expansions,
            transpositions: *transpositions,
        }),
        _ => None,
    }
}

pub(crate) fn field_tokens_for_source(
    source: &Value,
    field: &str,
    mapping: &IndexMapping,
) -> Vec<String> {
    // A1/A13: a derived sub-field (`parent.sub`, e.g. `NOM.autocomplete` or
    // `NOM.raw`) does not exist in `_source` — it is materialised only in the
    // postings at index time. The bool / source-scan match path must analyze
    // the PARENT value with the sub-field's own chain (mirroring
    // `DocumentIndex::index_subfields`), otherwise a `match`/`term` on a
    // sub-field inside a bool always sees zero tokens and fails.
    //
    // L2: every value is analysed with the field's index-time ES chain
    // (`IndexMapping::index_terms`), array values one by one, exactly like
    // the postings.
    index_terms_for_source(source, field, mapping)
}

/// The top-level keys of an ES 8.6.1 search body
/// (`SearchSourceBuilder.parseXContent`). Known but unsupported features
/// can have a more specific refusal than the generic unknown-key error.
const ES_SEARCH_BODY_KEYS: &[&str] = &[
    "from",
    "size",
    "timeout",
    "terminate_after",
    "min_score",
    "version",
    "seq_no_primary_term",
    "explain",
    "track_scores",
    "track_total_hits",
    "_source",
    "stored_fields",
    "docvalue_fields",
    "fields",
    "script_fields",
    "runtime_mappings",
    "indices_boost",
    "query",
    "post_filter",
    "knn",
    "aggregations",
    "aggs",
    "highlight",
    "suggest",
    "rescore",
    "ext",
    "slice",
    "sort",
    "stats",
    "collapse",
    "search_after",
    "profile",
    "pit",
];

const UNKNOWN_SEARCH_KEY: &str = "unknown search body key";
const BOOL_CLAUSE_NOT_QUERY: &str = "must be an object or an array of objects";

/// Parse a `_search` body. The refusals ES words with a token location
/// (an unknown top-level key, a scalar `bool` clause) are reworded from
/// the raw body, the first in document order as ES parses it.
pub fn parse_search_request(body: &str) -> Result<SearchRequest, OpenSearchError> {
    parse_search_body(body).map_err(|error| {
        if let Some(name) = error.error.reason.strip_prefix(UNKNOWN_QUERY_PREFIX) {
            return es_unknown_query_error(body, name);
        }
        let located = error.error.reason == UNKNOWN_SEARCH_KEY
            || error.error.reason.ends_with(BOOL_CLAUSE_NOT_QUERY);
        if located {
            es_located_body_error(body).unwrap_or(error)
        } else {
            error
        }
    })
}

fn es_located_body_error(body: &str) -> Option<OpenSearchError> {
    crate::json_locate::members(body)?
        .into_iter()
        .find_map(|member| {
            if member.depth == 1 && !ES_SEARCH_BODY_KEYS.contains(&member.key.as_str()) {
                return Some(OpenSearchError::located(
                    "parsing_exception",
                    format!(
                        "Unknown key for a {} in [{}].",
                        member.kind.es_name(),
                        member.key
                    ),
                    member.line,
                    member.col,
                ));
            }
            let bool_clause = member.parent_key.as_deref() == Some("bool")
                && matches!(
                    member.key.as_str(),
                    "must" | "filter" | "must_not" | "should"
                );
            // `ObjectParser`: an object or an array is a query; a scalar is
            // refused with its token type (`null` is left as Surch words it).
            (bool_clause
                && member.kind.is_scalar()
                && member.kind != crate::json_locate::TokenKind::Null)
                .then(|| {
                    OpenSearchError::request(
                        StatusCode::BAD_REQUEST,
                        "x_content_parse_exception",
                        format!(
                            "[{}:{}] [bool] {} doesn't support values of type: {}",
                            member.line,
                            member.col,
                            member.key,
                            member.kind.es_name()
                        ),
                        None,
                    )
                })
        })
}

fn parse_search_timeout(text: &str) -> Result<Option<std::time::Duration>, OpenSearchError> {
    let invalid = || {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "illegal_argument_exception",
            format!("failed to parse setting [timeout] with value [{text}] as a time value: unit is missing or unrecognized"),
        )
    };
    // SearchSourceBuilder passes scalar text to ES 8.6.1 TimeValue.
    // Unlike the cluster parser it requires integral values and checks
    // the original case of the minute suffix (M would mean months).
    let normalized = text.trim().to_ascii_lowercase();
    let (number, unit) = normalized.split_at(
        normalized
            .find(|c: char| c.is_ascii_alphabetic())
            .unwrap_or(normalized.len()),
    );
    if unit.is_empty() {
        return match number.trim_start_matches('0') {
            "" if !number.is_empty() => Ok(Some(std::time::Duration::ZERO)),
            _ if number
                .strip_prefix('-')
                .is_some_and(|n| n.trim_start_matches('0') == "1") =>
            {
                Ok(None)
            }
            _ => Err(invalid()),
        };
    }
    if unit == "m" && !text.ends_with('m') {
        return Err(invalid());
    }
    let number = number.trim_end();
    let magnitude = number.strip_prefix(['+', '-']).unwrap_or(number);
    let duration =
        crate::cluster::parse_time_value(&format!("{magnitude}{unit}")).ok_or_else(invalid)?;
    if magnitude.contains('.') {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "illegal_argument_exception",
            format!("failed to parse [{text}], fractional time values are not supported"),
        ));
    }
    match number.parse::<i64>().map_err(|_| invalid())? {
        -1 => return Ok(None),
        n if n < 0 => return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "illegal_argument_exception",
            format!("failed to parse setting [timeout] with value [{text}] as a time value: negative durations are not supported"),
        )),
        _ => {}
    }
    Instant::now().checked_add(duration).ok_or_else(invalid)?;
    Ok(Some(duration))
}

fn parse_search_body(body: &str) -> Result<SearchRequest, OpenSearchError> {
    if body.trim().is_empty() {
        return Ok(SearchRequest {
            timeout: None,
            query: None,
            from: None,
            size: None,
            source: None,
            track_total_hits: None,
            sort: Vec::new(),
            highlight: None,
            min_score: None,
            track_scores: None,
            aggs: Vec::new(),
        });
    }

    let value: Value = serde_json::from_str(body).map_err(|error| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            error.to_string(),
        )
    })?;

    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "search request body must be an object",
        )
    })?;
    if object
        .keys()
        .any(|key| !ES_SEARCH_BODY_KEYS.contains(&key.as_str()))
    {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            UNKNOWN_SEARCH_KEY,
        ));
    }

    // Fixed precedence, independent of the JSON map implementation. ES
    // SearchSourceBuilder accepts empty collections of scripts, suggestions
    // and rescorers. SearchAfterBuilder requires at least one value.
    for key in [
        "search_after",
        "collapse",
        "rescore",
        "explain",
        "profile",
        "suggest",
        "script_fields",
    ] {
        let Some(value) = object.get(key) else {
            continue;
        };
        match key {
            "explain" | "profile" if value == false => continue,
            "script_fields" | "suggest" if value.as_object().is_some_and(|v| v.is_empty()) => {
                continue
            }
            "rescore" if value.as_array().is_some_and(Vec::is_empty) => continue,
            "search_after" if value.as_array().is_some_and(Vec::is_empty) => {
                return Err(OpenSearchError::request(
                    StatusCode::BAD_REQUEST,
                    "illegal_argument_exception",
                    "Values must contains at least one value.",
                    None,
                ));
            }
            "collapse" if value.is_null() => {
                let reason = "Unknown key for a VALUE_NULL in [collapse].";
                if let Some(member) = crate::json_locate::members(body)
                    .and_then(|members| members.into_iter().find(|m| m.depth == 1 && m.key == key))
                {
                    return Err(OpenSearchError::located(
                        "parsing_exception",
                        reason,
                        member.line,
                        member.col,
                    ));
                }
                return Err(OpenSearchError::request(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    reason,
                    None,
                ));
            }
            _ => {
                return Err(OpenSearchError::request(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    format!("{key} is not supported by Surch"),
                    None,
                ))
            }
        }
    }
    let query = object.get("query").map(parse_search_query).transpose()?;
    let from = object
        .get("from")
        .map(|value| parse_non_negative_integer("from", value))
        .transpose()?;
    let size = object
        .get("size")
        .map(|value| parse_non_negative_integer("size", value))
        .transpose()?;
    let source = object.get("_source").map(parse_source_filter).transpose()?;
    let track_total_hits = object
        .get("track_total_hits")
        .map(parse_track_total_hits)
        .transpose()?;
    let sort = object
        .get("sort")
        .map(|sort| parse_sort(sort, body))
        .transpose()?
        .unwrap_or_default();
    let highlight = object.get("highlight").map(parse_highlight).transpose()?;
    let min_score = object.get("min_score").map(parse_min_score).transpose()?;
    let track_scores = object
        .get("track_scores")
        .map(parse_track_scores)
        .transpose()?;

    // ES accepts both `aggs` and `aggregations` — matchID's UI emits
    // the short form, the analytics tab emits the long form.
    let aggs_value = object.get("aggs").or_else(|| object.get("aggregations"));
    let aggs = aggs_value.map(parse_aggs).transpose()?.unwrap_or_default();

    // ES 7.x `index.max_result_window` defaults to 10 000. Surch refuses
    // pagination requests that would force scoring beyond that window —
    // matches what deces-backend sees today.
    let window = from.unwrap_or(0).saturating_add(size.unwrap_or(0));
    if window > MAX_RESULT_WINDOW {
        // ES 8.6.1 shard failure; the handler fills in the index.
        return Err(OpenSearchError::query_shard_failure(
            StatusCode::BAD_REQUEST,
            "",
            "illegal_argument_exception",
            &format!(
                "Result window is too large, from + size must be less than or equal to: [{MAX_RESULT_WINDOW}] but was [{window}]. See the scroll api for a more efficient way to request large data sets. This limit can be set by changing the [index.max_result_window] index level setting."
            ),
        ));
    }

    // SearchSourceBuilder.parseXContent passes parser.text() to TimeValue
    // for numeric tokens too. Only bare 0 and -1 need no time unit.
    let timeout = match object.get("timeout") {
        None => None,
        Some(Value::String(value)) => parse_search_timeout(value)?,
        Some(value) => parse_search_timeout(&value.to_string())?,
    };
    Ok(SearchRequest {
        timeout,
        query,
        from,
        size,
        source,
        track_total_hits,
        sort,
        highlight,
        min_score,
        track_scores,
        aggs,
    })
}

/// A12.1: parse the top-level `aggs` / `aggregations` block. Only `terms`
/// is honoured today — every other agg type returns a deterministic
/// "phase 2" parse error so matchID's analytics tab sees a parseable
/// 400 instead of a silent zero-bucket response.
fn parse_aggs(value: &Value) -> Result<Vec<(String, AggSpec)>, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`aggs` must be an object",
        )
    })?;
    let mut aggs: Vec<(String, AggSpec)> = Vec::new();
    for (name, body) in object {
        if name.is_empty() {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "`aggs` entries must have non-empty names",
            ));
        }
        let agg_body = body.as_object().ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("`aggs.{name}` must be an object"),
            )
        })?;
        // Reject sub-aggregations (`aggs` nested inside an agg body) —
        // composite already implies sub-source semantics and we only
        // ship terms here.
        if agg_body.contains_key("aggs") || agg_body.contains_key("aggregations") {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!(
                    "agg `{name}`: nested sub-aggregations not implemented yet, tracked in A12 phase 2"
                ),
            ));
        }
        let mut spec: Option<AggSpec> = None;
        for (agg_type, agg_options) in agg_body {
            let parsed = match agg_type.as_str() {
                "terms" => parse_terms_agg(name, agg_options)?,
                "date_histogram" => parse_date_histogram_agg(name, agg_options)?,
                "cardinality" => parse_cardinality_agg(name, agg_options)?,
                "composite" => parse_composite_agg(name, agg_options)?,
                other => {
                    return Err(OpenSearchError::new(
                        StatusCode::BAD_REQUEST,
                        "parsing_exception",
                        format!("agg type `{other}` not implemented yet, tracked in A12 phase 2"),
                    ));
                }
            };
            if spec.is_some() {
                return Err(OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    format!("agg `{name}` must declare exactly one agg type"),
                ));
            }
            spec = Some(parsed);
        }
        let spec = spec.ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("agg `{name}` must declare an agg type"),
            )
        })?;
        aggs.push((name.clone(), spec));
    }
    Ok(aggs)
}

fn parse_terms_agg(name: &str, value: &Value) -> Result<AggSpec, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("agg `{name}`: `terms` body must be an object"),
        )
    })?;
    let field = object
        .get("field")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("agg `{name}`: `terms.field` is required"),
            )
        })?
        .to_string();
    let size = match object.get("size") {
        None => DEFAULT_TERMS_AGG_SIZE,
        Some(v) => {
            let n = v.as_u64().ok_or_else(|| {
                OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    format!("agg `{name}`: `terms.size` must be a non-negative integer"),
                )
            })?;
            usize::try_from(n).unwrap_or(usize::MAX)
        }
    };
    Ok(AggSpec::Terms { field, size })
}

/// A12.2: parse a `date_histogram` agg body. `calendar_interval` is
/// mandatory (matchID always sets it); `format` is optional and gets
/// echoed back into the bucket's `key_as_string` when set.
fn parse_date_histogram_agg(name: &str, value: &Value) -> Result<AggSpec, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("agg `{name}`: `date_histogram` body must be an object"),
        )
    })?;
    let field = object
        .get("field")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("agg `{name}`: `date_histogram.field` is required"),
            )
        })?
        .to_string();
    let interval_str = object
        .get("calendar_interval")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("agg `{name}`: `date_histogram.calendar_interval` is required"),
            )
        })?;
    let calendar_interval = match interval_str {
        "day" | "1d" => CalendarInterval::Day,
        "week" | "1w" => CalendarInterval::Week,
        "month" | "1M" => CalendarInterval::Month,
        "year" | "1y" => CalendarInterval::Year,
        other => {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!(
                    "agg `{name}`: unsupported `date_histogram.calendar_interval` `{other}` \
                     (day|week|month|year only, tracked in A12 phase 2)"
                ),
            ));
        }
    };
    let format = match object.get("format") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| {
                    OpenSearchError::new(
                        StatusCode::BAD_REQUEST,
                        "parsing_exception",
                        format!("agg `{name}`: `date_histogram.format` must be a string"),
                    )
                })?
                .to_string(),
        ),
    };
    Ok(AggSpec::DateHistogram {
        field,
        calendar_interval,
        format,
    })
}

/// A12.3: parse a `cardinality` agg body. `field` is the only
/// required option; `precision_threshold` (HLL knob) is accepted and
/// silently ignored because the MVP returns the exact count.
fn parse_cardinality_agg(name: &str, value: &Value) -> Result<AggSpec, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("agg `{name}`: `cardinality` body must be an object"),
        )
    })?;
    let field = object
        .get("field")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("agg `{name}`: `cardinality.field` is required"),
            )
        })?
        .to_string();
    Ok(AggSpec::Cardinality { field })
}

/// A12.4: parse a `composite` agg body. Phase 1 accepted `terms`
/// sources; phase 2 (this change) additionally accepts
/// `date_histogram` sources (matchID intake §2.10). `sources` is an
/// ordered array of single-key objects
/// `{ "<sourceName>": { "terms"|"date_histogram": { … } } }`. Other
/// source kinds (`histogram`, `geotile_grid`, …) are rejected with
/// an explicit "A12.4 phase 3" hint. `size` defaults to
/// `DEFAULT_COMPOSITE_AGG_SIZE`; `after` is captured verbatim as a
/// `{ <sourceName>: <Value> }` cursor.
fn parse_composite_agg(name: &str, value: &Value) -> Result<AggSpec, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("agg `{name}`: `composite` body must be an object"),
        )
    })?;
    let sources_value = object.get("sources").ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("agg `{name}`: `composite.sources` is required"),
        )
    })?;
    let sources_array = sources_value.as_array().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("agg `{name}`: `composite.sources` must be an array"),
        )
    })?;
    if sources_array.is_empty() {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("agg `{name}`: `composite.sources` must not be empty"),
        ));
    }

    let mut sources: Vec<CompositeSource> = Vec::with_capacity(sources_array.len());
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for (idx, entry) in sources_array.iter().enumerate() {
        let entry_object = entry.as_object().ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!(
                    "agg `{name}`: `composite.sources[{idx}]` must be an object \
                     with a single source name"
                ),
            )
        })?;
        if entry_object.len() != 1 {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!(
                    "agg `{name}`: `composite.sources[{idx}]` must declare exactly \
                     one source name"
                ),
            ));
        }
        let (source_name, source_body) = entry_object
            .iter()
            .next()
            .expect("len()==1 guarantees one entry");
        if source_name.is_empty() {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!(
                    "agg `{name}`: `composite.sources[{idx}]` source name must be \
                     non-empty"
                ),
            ));
        }
        if !seen.insert(source_name.clone()) {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("agg `{name}`: duplicate composite source name `{source_name}`"),
            ));
        }
        let source_body = source_body.as_object().ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!(
                    "agg `{name}`: composite source `{source_name}` body must be \
                     an object"
                ),
            )
        })?;
        if source_body.len() != 1 {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!(
                    "agg `{name}`: composite source `{source_name}` must declare \
                     exactly one source kind"
                ),
            ));
        }
        let (kind, kind_body) = source_body
            .iter()
            .next()
            .expect("len()==1 guarantees one entry");
        match kind.as_str() {
            "terms" => {
                let kind_object = kind_body.as_object().ok_or_else(|| {
                    OpenSearchError::new(
                        StatusCode::BAD_REQUEST,
                        "parsing_exception",
                        format!(
                            "agg `{name}`: composite source `{source_name}.terms` \
                             body must be an object"
                        ),
                    )
                })?;
                let field = kind_object
                    .get("field")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        OpenSearchError::new(
                            StatusCode::BAD_REQUEST,
                            "parsing_exception",
                            format!(
                                "agg `{name}`: composite source \
                                 `{source_name}.terms.field` is required"
                            ),
                        )
                    })?
                    .to_string();
                sources.push(CompositeSource {
                    name: source_name.clone(),
                    kind: CompositeSourceKind::Terms { field },
                });
            }
            "date_histogram" => {
                // A12.4 phase 2: composite `date_histogram` source —
                // same option surface as the standalone agg
                // (`field` + `calendar_interval` required, `format`
                // optional), bucketing logic shared via
                // `bucket_key_for_date` at execution time.
                let kind_object = kind_body.as_object().ok_or_else(|| {
                    OpenSearchError::new(
                        StatusCode::BAD_REQUEST,
                        "parsing_exception",
                        format!(
                            "agg `{name}`: composite source \
                             `{source_name}.date_histogram` body must be an object"
                        ),
                    )
                })?;
                let field = kind_object
                    .get("field")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        OpenSearchError::new(
                            StatusCode::BAD_REQUEST,
                            "parsing_exception",
                            format!(
                                "agg `{name}`: composite source \
                                 `{source_name}.date_histogram.field` is required"
                            ),
                        )
                    })?
                    .to_string();
                let interval_str = kind_object
                    .get("calendar_interval")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        OpenSearchError::new(
                            StatusCode::BAD_REQUEST,
                            "parsing_exception",
                            format!(
                                "agg `{name}`: composite source \
                                 `{source_name}.date_histogram.calendar_interval` is required"
                            ),
                        )
                    })?;
                let calendar_interval = match interval_str {
                    "day" | "1d" => CalendarInterval::Day,
                    "week" | "1w" => CalendarInterval::Week,
                    "month" | "1M" => CalendarInterval::Month,
                    "year" | "1y" => CalendarInterval::Year,
                    other => {
                        return Err(OpenSearchError::new(
                            StatusCode::BAD_REQUEST,
                            "parsing_exception",
                            format!(
                                "agg `{name}`: composite source \
                                 `{source_name}.date_histogram.calendar_interval` \
                                 `{other}` not supported (day|week|month|year only)"
                            ),
                        ));
                    }
                };
                let format = match kind_object.get("format") {
                    None => None,
                    Some(v) => Some(
                        v.as_str()
                            .ok_or_else(|| {
                                OpenSearchError::new(
                                    StatusCode::BAD_REQUEST,
                                    "parsing_exception",
                                    format!(
                                        "agg `{name}`: composite source \
                                         `{source_name}.date_histogram.format` must be \
                                         a string"
                                    ),
                                )
                            })?
                            .to_string(),
                    ),
                };
                sources.push(CompositeSource {
                    name: source_name.clone(),
                    kind: CompositeSourceKind::DateHistogram {
                        field,
                        calendar_interval,
                        format,
                    },
                });
            }
            other => {
                return Err(OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    format!(
                        "agg `{name}`: composite source `{source_name}` kind \
                         `{other}` not implemented yet, tracked in A12.4 phase 3"
                    ),
                ));
            }
        }
    }

    let size = match object.get("size") {
        None => DEFAULT_COMPOSITE_AGG_SIZE,
        Some(v) => {
            let n = v.as_u64().ok_or_else(|| {
                OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    format!("agg `{name}`: `composite.size` must be a non-negative integer"),
                )
            })?;
            usize::try_from(n).unwrap_or(usize::MAX)
        }
    };

    let after = match object.get("after") {
        None => None,
        Some(v) => {
            let cursor = v.as_object().ok_or_else(|| {
                OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    format!("agg `{name}`: `composite.after` must be an object"),
                )
            })?;
            let mut map: BTreeMap<String, Value> = BTreeMap::new();
            for (k, val) in cursor {
                map.insert(k.clone(), val.clone());
            }
            Some(map)
        }
    };

    Ok(AggSpec::Composite {
        sources,
        size,
        after,
    })
}

fn parse_min_score(value: &Value) -> Result<f64, OpenSearchError> {
    // ES reads `min_score` with `floatValue()`: a numeric string parses,
    // anything else fails like `Float.parseFloat`.
    let n = match value {
        Value::String(text) => text.trim().parse::<f64>().map_err(|_| {
            OpenSearchError::request(
                StatusCode::BAD_REQUEST,
                "number_format_exception",
                format!("For input string: \"{text}\""),
                None,
            )
        })?,
        other => other.as_f64().ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "`min_score` must be a number",
            )
        })?,
    };
    if !n.is_finite() || n.is_sign_negative() {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`min_score` must be a non-negative finite number",
        ));
    }
    // ES reads the threshold with `parser.floatValue()`: compare scores
    // against its `float`.
    Ok(f64::from(n as f32))
}

fn parse_highlight(value: &Value) -> Result<HighlightRequest, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`highlight` must be an object",
        )
    })?;

    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "fields" | "pre_tags" | "post_tags" | "fragment_size" | "number_of_fragments"
        ) {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("unsupported `highlight` field `{key}`"),
            ));
        }
    }

    let fields_value = object.get("fields").ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`highlight` must contain `fields`",
        )
    })?;
    let fields_object = fields_value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`highlight.fields` must be an object",
        )
    })?;
    if fields_object.is_empty() {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`highlight.fields` must not be empty",
        ));
    }

    let mut fields = Vec::with_capacity(fields_object.len());
    for (field, config) in fields_object {
        if field.is_empty() {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "`highlight.fields` entries must not be empty",
            ));
        }
        if !config.is_object() && !config.is_null() {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("`highlight.fields.{field}` must be an object or null"),
            ));
        }
        fields.push(field.clone());
    }

    let pre_tag = object
        .get("pre_tags")
        .map(|value| parse_highlight_tag(value, "pre_tags"))
        .transpose()?
        .unwrap_or_else(|| "<em>".to_owned());
    let post_tag = object
        .get("post_tags")
        .map(|value| parse_highlight_tag(value, "post_tags"))
        .transpose()?
        .unwrap_or_else(|| "</em>".to_owned());
    let fragment_size = object
        .get("fragment_size")
        .map(|value| {
            parse_highlight_positive_integer(value, "fragment_size", MAX_HIGHLIGHT_FRAGMENT_SIZE)
        })
        .transpose()?;
    let number_of_fragments = object
        .get("number_of_fragments")
        .map(|value| {
            parse_highlight_positive_integer(
                value,
                "number_of_fragments",
                MAX_HIGHLIGHT_FRAGMENT_COUNT,
            )
        })
        .transpose()?;

    Ok(HighlightRequest {
        fields,
        pre_tag,
        post_tag,
        fragment_size,
        number_of_fragments,
    })
}

fn parse_highlight_tag(value: &Value, field: &str) -> Result<String, OpenSearchError> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Array(items) if !items.is_empty() => {
            let mut tags = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(text) => tags.push(text.clone()),
                    _ => {
                        return Err(OpenSearchError::new(
                            StatusCode::BAD_REQUEST,
                            "parsing_exception",
                            format!("`highlight.{field}` entries must be strings"),
                        ));
                    }
                }
            }
            Ok(tags[0].clone())
        }
        Value::Array(_) => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("`highlight.{field}` must not be empty"),
        )),
        _ => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("`highlight.{field}` must be a string or array of strings"),
        )),
    }
}

fn parse_highlight_positive_integer(
    value: &Value,
    field: &str,
    max_value: usize,
) -> Result<usize, OpenSearchError> {
    let value = value.as_u64().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("`highlight.{field}` must be a positive integer"),
        )
    })?;
    if value == 0 {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("`highlight.{field}` must be greater than zero"),
        ));
    }
    if value > max_value as u64 {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("`highlight.{field}` must not exceed {max_value}"),
        ));
    }
    usize::try_from(value).map_err(|_| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("`highlight.{field}` must be a positive integer"),
        )
    })
}

fn parse_sort(value: &Value, raw: &str) -> Result<Vec<SortClause>, OpenSearchError> {
    let entries = match value {
        Value::Array(items) => items.as_slice(),
        Value::String(_) | Value::Object(_) => std::slice::from_ref(value),
        _ => {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "`sort` must be a string, object, or array",
            ))
        }
    };
    // json_locate counts object members, so scalar sort entries do not
    // advance this ordinal. Scan the raw body only on an error.
    let mut object_number = 0;
    let mut clauses = Vec::with_capacity(entries.len());
    for entry in entries {
        let (field, body) = match entry {
            Value::String(field) => (field, None),
            Value::Object(object) if object.len() == 1 => {
                object_number += 1;
                let (field, body) = object.iter().next().expect("one field");
                (field, Some(body))
            }
            Value::Object(_) => {
                return Err(OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    "`sort` object must contain exactly one field",
                ))
            }
            _ => {
                return Err(OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    "`sort` entries must be strings or objects",
                ))
            }
        };
        let mut clause = SortClause {
            field: parse_sort_field_name(field)?,
            order: SortOrder::Asc,
            missing: SortMissing::Last,
            mode: None,
            unmapped_type: None,
            numeric_type: None,
            format: None,
        };
        match body {
            Some(Value::Object(options)) => {
                // serde_json/preserve_order is enabled workspace-wide. Parse
                // each value before looking at the next option name.
                for (key, value) in options {
                    validate_sort_option(field, key, raw, object_number)?;
                    // Valid reductions unsupported by Surch have a capability
                    // error, not a malformed token with a source location.
                    if key == "mode" {
                        if let Some(mode @ ("avg" | "sum" | "median")) = value.as_str() {
                            return Err(OpenSearchError::request(
                                StatusCode::BAD_REQUEST,
                                "parsing_exception",
                                format!("sort mode [{mode}] is not supported by Surch"),
                                None,
                            ));
                        }
                    }
                    apply_sort_option(&mut clause, key, value).map_err(|error| {
                        match sort_option_member(raw, object_number, key) {
                            Some(m) => OpenSearchError::located(
                                &error.error.error_type,
                                error.error.reason,
                                m.line,
                                m.col,
                            ),
                            None => error,
                        }
                    })?;
                }
            }
            Some(value) => clause.order = parse_sort_order(value)?,
            None => {}
        }
        clauses.push(clause);
    }
    Ok(clauses)
}

fn apply_sort_option(
    clause: &mut SortClause,
    key: &str,
    value: &Value,
) -> Result<(), OpenSearchError> {
    match key {
        "order" => clause.order = parse_sort_order(value)?,
        "mode" => clause.mode = Some(parse_sort_mode(value)?),
        "missing" => clause.missing = parse_sort_missing(value)?,
        "unmapped_type" => clause.unmapped_type = Some(sort_string(value, key)?.to_owned()),
        "numeric_type" => clause.numeric_type = Some(parse_numeric_type(value)?),
        "format" => clause.format = Some(sort_string(value, key)?.to_owned()),
        _ => unreachable!("validated sort option"),
    }
    Ok(())
}

fn sort_option_member(
    raw: &str,
    object_number: usize,
    key: &str,
) -> Option<crate::json_locate::Member> {
    let mut in_sort = false;
    let mut current = 0;
    for member in crate::json_locate::members(raw)? {
        match member.depth {
            1 => in_sort = member.key == "sort",
            2 if in_sort => current += 1,
            3 if in_sort && current == object_number && member.key == key => return Some(member),
            _ => {}
        }
    }
    None
}

fn sort_string<'a>(value: &'a Value, option: &str) -> Result<&'a str, OpenSearchError> {
    value.as_str().ok_or_else(|| {
        OpenSearchError::request(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("[{option}] must be a string"),
            None,
        )
    })
}

fn parse_numeric_type(value: &Value) -> Result<String, OpenSearchError> {
    let kind = sort_string(value, "numeric_type")?.to_ascii_lowercase();
    match kind.as_str() {
        "long" | "double" | "date" | "date_nanos" => Ok(kind),
        _ => Err(OpenSearchError::request(
            StatusCode::BAD_REQUEST,
            "illegal_argument_exception",
            format!("invalid value for [numeric_type], must be [long, double, date, date_nanos], got {kind}"),
            None,
        )),
    }
}

fn validate_sort_conversion(
    clause: &SortClause,
    ty: Option<FieldType>,
    unmapped: bool,
) -> Result<(), OpenSearchError> {
    let unsupported = |option: &str, value: &str| {
        OpenSearchError::request(
            StatusCode::BAD_REQUEST,
            "illegal_argument_exception",
            format!(
                "[{option}] [{value}] on [{}] is not supported by Surch",
                clause.field
            ),
            None,
        )
    };
    if let Some(target) = clause.numeric_type.as_deref() {
        // SortedNumericIndexFieldData uses numeric values in the target
        // units directly. Only a mapped date needs a checked millis-to-nanos
        // conversion on every candidate, including those outside the page.
        let supported = match ty {
            Some(
                FieldType::Integer
                | FieldType::Long
                | FieldType::Short
                | FieldType::Byte
                | FieldType::Float
                | FieldType::Double,
            ) => true,
            Some(FieldType::Date) => {
                matches!(target, "long" | "date")
                    || (unmapped
                        && target == "date_nanos"
                        && clause.unmapped_type.as_deref() == Some("date_nanos"))
            }
            _ => false,
        };
        if !supported {
            return Err(unsupported("numeric_type", target));
        }
    }
    if let Some(format) = &clause.format {
        if !(ty == Some(FieldType::Date) || is_date_target(clause))
            || !crate::es_json::supports_sort_date_format(format)
        {
            return Err(unsupported("format", format));
        }
    }
    Ok(())
}

/// ES 7.17 FieldSortBuilder and ScoreSortBuilder register separate ObjectParsers.
fn validate_sort_option(
    field: &str,
    key: &str,
    raw: &str,
    object_number: usize,
) -> Result<(), OpenSearchError> {
    let (parser, supported): (_, &[&str]) = if field == "_score" {
        ("_score", &["order"])
    } else {
        (
            "field_sort",
            &[
                "order",
                "missing",
                "mode",
                "unmapped_type",
                "numeric_type",
                "format",
            ],
        )
    };
    if supported.contains(&key) {
        return Ok(());
    }
    if field != "_score" && matches!(key, "nested" | "nested_filter" | "nested_path") {
        return Err(OpenSearchError::request(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "nested sort is not supported by Surch",
            None,
        ));
    }
    let location = sort_option_member(raw, object_number, key).map(|member| member.key_location);
    let prefix = location.map_or_else(String::new, |(line, col)| format!("[{line}:{col}] "));
    let suggestion = es_did_you_mean(key, supported);
    Err(OpenSearchError::request(
        StatusCode::BAD_REQUEST,
        "x_content_parse_exception",
        format!("{prefix}[{parser}] unknown field [{key}]{suggestion}"),
        None,
    ))
}

fn parse_sort_field_name(field: &str) -> Result<String, OpenSearchError> {
    if matches!(field, "_geo_distance" | "_script") {
        return Err(OpenSearchError::request(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("{field} sort is not supported by Surch"),
            None,
        ));
    }
    if field.is_empty() {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`sort` field name must not be empty",
        ));
    }
    Ok(field.to_owned())
}

fn parse_sort_order(value: &Value) -> Result<SortOrder, OpenSearchError> {
    match sort_string(value, "order")? {
        "asc" => Ok(SortOrder::Asc),
        "desc" => Ok(SortOrder::Desc),
        // ES `SortOrder.fromString`: `valueOf(op.toUpperCase(Locale.ROOT))`.
        unknown => Err(OpenSearchError::request(
            StatusCode::BAD_REQUEST,
            "illegal_argument_exception",
            format!(
                "No enum constant org.elasticsearch.search.sort.SortOrder.{}",
                unknown.to_uppercase()
            ),
            None,
        )),
    }
}

/// ES `track_scores` (`SearchSourceBuilder.fromXContent`: a boolean
/// token). A scalar of another kind is a parse error, never a silent
/// `false` — the field-sort paths decide from this value whether the
/// answer reports a score at all.
fn parse_track_scores(value: &Value) -> Result<bool, OpenSearchError> {
    value.as_bool().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`track_scores` must be a boolean",
        )
    })
}

/// ES `sort.missing`: the `_first` / `_last` sentinels, or a custom value
/// the absent document is ordered as (ES reads it with the field's doc
/// value format, i.e. a JSON scalar).
fn parse_sort_missing(missing: &Value) -> Result<SortMissing, OpenSearchError> {
    match missing {
        Value::String(text) if text == "_first" => Ok(SortMissing::First),
        Value::String(text) if text == "_last" => Ok(SortMissing::Last),
        Value::Number(_) | Value::String(_) | Value::Bool(_) => {
            Ok(SortMissing::Value(missing.clone()))
        }
        _ => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`sort.missing` must be `_first`, `_last` or a value",
        )),
    }
}

/// ES `sort.mode` (`SortMode.fromString`): `min` and `max` are the two
/// Surch reduces a multi-valued key with; the aggregate modes are refused
/// instead of silently answered with the default order.
fn parse_sort_mode(mode: &Value) -> Result<SortMode, OpenSearchError> {
    let text = mode.as_str().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`sort.mode` must be a string",
        )
    })?;
    match text {
        "min" => Ok(SortMode::Min),
        "max" => Ok(SortMode::Max),
        // `SortMode.fromString`: `IllegalArgumentException: Unsupported
        // sort mode: [x]`.
        unknown => Err(OpenSearchError::request(
            StatusCode::BAD_REQUEST,
            "illegal_argument_exception",
            format!("Unsupported sort mode: [{unknown}]"),
            None,
        )),
    }
}

/// SearchExecutionContext builds an empty "__anonymous_" mapper before
/// FieldSortBuilder asks for fielddata and finally constructs the sort.
fn unmapped_sort_error(index: &str, name: &str) -> OpenSearchError {
    let failure = |kind, reason| {
        OpenSearchError::query_shard_failure(StatusCode::BAD_REQUEST, index, kind, reason)
    };
    let mapper_error = |reason| failure("mapper_parsing_exception", reason);
    let reason = match name {
        "object" | "nested" => format!("Mapper for type [{name}] must be a leaf field"),
        "dense_vector" => return mapper_error("Missing required parameter [dims] for field [__anonymous_]"),
        "alias" => return mapper_error("The [path] property must be specified for field [__anonymous_]."),
        "token_count" => return mapper_error("Analyzer must be set for field [__anonymous_] but wasn't."),
        "sparse_vector" => "The [sparse_vector] field type is no longer supported.".to_owned(),
        "geo_shape" => "can't sort on geo_shape field without using specific sorting feature, like geo_distance".to_owned(),
        "shape" => "can't sort on shape field without using specific sorting feature, like cartesian_distance".to_owned(),
        "geo_point" | "point" => "can't sort on geo_point or point field without using specific sorting feature, like geo_distance".to_owned(),
        "rank_feature" | "rank_features" => format!("[{name}] fields do not support sorting, scripting or aggregating"),
        "match_only_text" => "match_only_text fields do not support sorting and aggregations".to_owned(),
        "binary" => "Can't load fielddata on [__anonymous_] because fielddata is unsupported on fields of type [binary]. Use doc values instead.".to_owned(),
        "histogram" => return OpenSearchError::query_shard_failure(
            StatusCode::INTERNAL_SERVER_ERROR, index, "unsupported_operation_exception", "can't sort on the [histogram] field",
        ),
        "percolator" | "completion" | "search_as_you_type" | "join" | "aggregate_metric_double" =>
            format!("Fielddata is not supported on field [__anonymous_] of type [{name}]"),
        _ => format!("No mapper found for type [{name}]"),
    };
    failure("illegal_argument_exception", &reason)
}

/// ES builds the anonymous mapper only if the concrete index has no
/// mapping. With no values to read, only the missing-value family matters.
/// Keep the ES 7 string alias and exclude internal aliases (int, bool, array).
fn unmapped_sort_type(name: &str) -> Option<FieldType> {
    match name {
        "date_nanos" => Some(FieldType::Date),
        "unsigned_long" | "murmur3" => Some(FieldType::Long),
        "half_float" | "scaled_float" => Some(FieldType::Double),
        "annotated-text" => Some(FieldType::Text),
        "string" | "constant_keyword" | "wildcard" | "ip" | "version" | "keyword" | "flattened"
        | "integer_range" | "float_range" | "long_range" | "double_range" | "date_range"
        | "ip_range" => Some(FieldType::Keyword),
        _ => FieldType::from_name(name).filter(|ty| {
            ty.as_str() == name
                && !matches!(
                    ty,
                    FieldType::Array | FieldType::Object | FieldType::GeoPoint
                )
        }),
    }
}

fn parse_track_total_hits(value: &Value) -> Result<TrackTotalHits, OpenSearchError> {
    match value {
        Value::Bool(true) => Ok(TrackTotalHits::Exact),
        Value::Bool(false) => Ok(TrackTotalHits::Disabled),
        Value::Number(number) => {
            let limit = number.as_u64().ok_or_else(|| {
                OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    "`track_total_hits` must be a non-negative integer or boolean",
                )
            })?;
            Ok(TrackTotalHits::UpTo(limit))
        }
        _ => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`track_total_hits` must be a boolean or non-negative integer",
        )),
    }
}

pub fn parse_source_filter(value: &Value) -> Result<SourceFilter, OpenSearchError> {
    match value {
        Value::Bool(false) => Ok(SourceFilter::Disabled),
        Value::Bool(true) => Ok(SourceFilter::IncludesExcludes {
            includes: Vec::new(),
            excludes: Vec::new(),
        }),
        Value::String(text) => Ok(SourceFilter::Includes(vec![text.clone()])),
        Value::Array(items) => Ok(SourceFilter::Includes(parse_source_field_array(
            items, "_source",
        )?)),
        Value::Object(object) => {
            for key in object.keys() {
                if !matches!(key.as_str(), "includes" | "excludes") {
                    return Err(OpenSearchError::new(
                        StatusCode::BAD_REQUEST,
                        "parsing_exception",
                        format!("unsupported `_source` field `{key}`"),
                    ));
                }
            }
            let includes = match object.get("includes") {
                Some(Value::Array(items)) => parse_source_field_array(items, "_source.includes")?,
                Some(Value::String(text)) => vec![text.clone()],
                Some(_) => {
                    return Err(OpenSearchError::new(
                        StatusCode::BAD_REQUEST,
                        "parsing_exception",
                        "`_source.includes` must be a string or array of strings",
                    ));
                }
                None => Vec::new(),
            };
            let excludes = match object.get("excludes") {
                Some(Value::Array(items)) => parse_source_field_array(items, "_source.excludes")?,
                Some(Value::String(text)) => vec![text.clone()],
                Some(_) => {
                    return Err(OpenSearchError::new(
                        StatusCode::BAD_REQUEST,
                        "parsing_exception",
                        "`_source.excludes` must be a string or array of strings",
                    ));
                }
                None => Vec::new(),
            };
            Ok(SourceFilter::IncludesExcludes { includes, excludes })
        }
        _ => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`_source` must be a boolean, string, array, or object",
        )),
    }
}

fn parse_source_field_array(
    items: &[Value],
    context: &str,
) -> Result<Vec<String>, OpenSearchError> {
    items
        .iter()
        .map(|item| match item {
            Value::String(text) if !text.is_empty() => Ok(text.clone()),
            Value::String(_) => Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("`{context}` field name must not be empty"),
            )),
            _ => Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("`{context}` entries must be strings"),
            )),
        })
        .collect()
}

fn parse_search_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "search query must be an object",
        )
    })?;

    if object.len() != 1 {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "search query must contain exactly one query type",
        ));
    }

    let (query_type, query_body) = object.iter().next().expect("object has one query type");
    match query_type.as_str() {
        "match_all" => parse_match_all_query(query_body),
        "match" => parse_match_query(query_body),
        "match_phrase" => parse_match_phrase_query(query_body),
        "term" => parse_term_query(query_body),
        "span_term" => parse_span_term(query_body),
        "span_first" => parse_span_first(query_body),
        "bool" => parse_bool_query(query_body),
        "fuzzy" => parse_fuzzy_query(query_body),
        "range" => parse_range_query(query_body),
        "exists" => parse_exists_query(query_body),
        "terms" => parse_terms_query(query_body),
        "prefix" => parse_prefix_query(query_body),
        "wildcard" => parse_wildcard_query(query_body),
        "multi_match" => parse_multi_match_query(query_body),
        "function_score" => parse_function_score_query(query_body),
        "geo_distance" => parse_geo_distance_query(query_body),
        "geo_bounding_box" => parse_geo_bounding_box_query(query_body),
        "geo_polygon" => parse_geo_polygon_query(query_body),
        // A query ES knows but Surch does not serve keeps Surch's own
        // refusal; a name ES does not know either is ES's unknown query.
        unknown if ES_QUERY_NAMES.contains(&unknown) => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("unsupported search query `{unknown}`"),
        )),
        unknown => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("{UNKNOWN_QUERY_PREFIX}{unknown}"),
        )),
    }
}

fn span_parse_error(reason: impl Into<String>) -> OpenSearchError {
    OpenSearchError::new(StatusCode::BAD_REQUEST, "parsing_exception", reason)
}

fn parse_span_term(body: &Value) -> Result<SearchQuery, OpenSearchError> {
    let (field, body) = parse_single_field_query("span_term", body)?;
    let (value, boost) = match body {
        Value::Object(object) => {
            if let Some(key) = object
                .keys()
                .find(|key| !matches!(key.as_str(), "value" | "term" | "boost" | "_name"))
            {
                return Err(span_parse_error(format!(
                    "[span_term] query does not support [{key}]"
                )));
            }
            let boost = object
                .get("boost")
                .map(|value| parse_boost_value("span_term", value))
                .transpose()?
                .unwrap_or(1.0);
            (object.get("value").or_else(|| object.get("term")), boost)
        }
        _ => (Some(body), 1.0),
    };
    let value = value.ok_or_else(|| span_parse_error("[span_term] requires a value"))?;
    let value = parse_scalar_query_text(value, "[span_term] value")?;
    Ok(SearchQuery::SpanTerm {
        field,
        value,
        boost,
    })
}

fn parse_span_first(body: &Value) -> Result<SearchQuery, OpenSearchError> {
    let object = body
        .as_object()
        .ok_or_else(|| span_parse_error("[span_first] must be an object"))?;
    if let Some(key) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "match" | "end" | "boost"))
    {
        return Err(span_parse_error(format!(
            "[span_first] query does not support [{key}]"
        )));
    }
    let nested = object
        .get("match")
        .ok_or_else(|| span_parse_error("span_first must have [match] set for it"))?;
    let (field, value, inner_end, inner_boost) = match parse_search_query(nested)? {
        SearchQuery::SpanTerm {
            field,
            value,
            boost,
        } => (field, value, u32::MAX, boost),
        SearchQuery::SpanFirst {
            field,
            value,
            end,
            boost,
        } => (field, value, end, boost),
        _ => {
            return Err(span_parse_error(
                "span_first [match] must be of type span query",
            ))
        }
    };
    if clause_boost(inner_boost) != 1.0 {
        return Err(span_parse_error(format!(
            "span_first [match] as a nested span clause can't have non-default boost value [{:?}]",
            clause_boost(inner_boost),
        )));
    }
    let raw_end = object
        .get("end")
        .ok_or_else(|| span_parse_error("span_first must have [end] set for it"))?;
    let end = if let Some(text) = raw_end.as_str() {
        let value = text.trim().parse::<f64>().map_err(|_| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "number_format_exception",
                format!("For input string: \"{text}\""),
            )
        })?;
        if value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
            return Err(OpenSearchError::request(
                StatusCode::BAD_REQUEST,
                "illegal_argument_exception",
                format!("Value [{text}] is out of range for an integer"),
                None,
            ));
        }
        value as i32
    } else {
        let value = raw_end
            .as_f64()
            .ok_or_else(|| span_parse_error("span_first [end] must be an integer"))?;
        if value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "x_content_parse_exception",
                format!("Numeric value ({raw_end}) out of range of int (-2147483648 - 2147483647)"),
            ));
        }
        value as i32
    };
    if end < 0 {
        return Err(OpenSearchError::request(
            StatusCode::BAD_REQUEST,
            "illegal_argument_exception",
            "parameter [end] needs to be positive.",
            None,
        ));
    }
    let boost = object
        .get("boost")
        .map(|value| parse_boost_value("span_first", value))
        .transpose()?
        .unwrap_or(1.0);
    // Nested end constraints are intersected on the same unit-width span.
    Ok(SearchQuery::SpanFirst {
        field,
        value,
        end: (end as u32).min(inner_end),
        boost,
    })
}

/// The query names an ES 8.6.1 default distribution registers for REST
/// API v8 (`NamedXContentRegistry` keys, deprecated names included, v7
/// compatibility names `common` / `type` excluded): `SearchModule`, then
/// the `percolator`, `parent-join`, `mapper-extras` modules and the
/// x-pack `spatial` / `search-business-rules` plugins (es-source-derived,
/// tag v8.6.1). The candidates of ES's "did you mean".
const ES_QUERY_NAMES: &[&str] = &[
    "bool",
    "boosting",
    "combined_fields",
    "constant_score",
    "dis_max",
    "distance_feature",
    "exists",
    "span_field_masking",
    "field_masking_span",
    "function_score",
    "fuzzy",
    "geo_bounding_box",
    "geo_distance",
    "geo_shape",
    "ids",
    "intervals",
    "knn_score_doc",
    "knn",
    "match_all",
    "match_bool_prefix",
    "match_none",
    "match_phrase_prefix",
    "match_phrase",
    "match",
    "more_like_this",
    "multi_match",
    "nested",
    "prefix",
    "query_string",
    "range",
    "regexp",
    "script",
    "script_score",
    "simple_query_string",
    "span_containing",
    "span_first",
    "span_gap",
    "span_multi",
    "span_near",
    "span_not",
    "span_or",
    "span_term",
    "span_within",
    "term",
    "terms",
    "terms_set",
    "wildcard",
    "wrapper",
    "percolate",
    "has_child",
    "has_parent",
    "parent_id",
    "rank_feature",
    "shape",
    "geo_grid",
    "pinned",
];

const UNKNOWN_QUERY_PREFIX: &str = "unknown query name: ";

/// ES 8.6.1 `SuggestingErrorOnUnknown.suggest`: the candidates whose
/// Lucene `LevenshteinDistance` similarity to `unknown` is above 0.5,
/// most similar first, then by name.
fn es_did_you_mean(unknown: &str, candidates: &[&str]) -> String {
    let mut scored: Vec<(f32, &str)> = candidates
        .iter()
        .map(|candidate| (lucene_levenshtein(unknown, candidate), *candidate))
        .filter(|(distance, _)| *distance > 0.5)
        .collect();
    if scored.is_empty() {
        return String::new();
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    let keys: Vec<&str> = scored.into_iter().map(|(_, key)| key).collect();
    match keys.as_slice() {
        [single] => format!(" did you mean [{single}]?"),
        _ => format!(" did you mean any of [{}]?", keys.join(", ")),
    }
}

/// Lucene `LevenshteinDistance.getDistance`: `1 - edits / max(len)` over
/// UTF-16 units, as a float.
fn lucene_levenshtein(target: &str, other: &str) -> f32 {
    let sa: Vec<u16> = target.encode_utf16().collect();
    let other: Vec<u16> = other.encode_utf16().collect();
    let (n, m) = (sa.len(), other.len());
    if n == 0 || m == 0 {
        return if n == m { 1.0 } else { 0.0 };
    }
    let mut previous: Vec<usize> = (0..=n).collect();
    let mut current = vec![0; n + 1];
    for j in 1..=m {
        current[0] = j;
        for i in 1..=n {
            let cost = usize::from(sa[i - 1] != other[j - 1]);
            current[i] = (current[i - 1] + 1)
                .min(previous[i] + 1)
                .min(previous[i - 1] + cost);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    1.0 - (previous[n] as f32 / n.max(m) as f32)
}

/// ES 8.6.1 `AbstractQueryBuilder.parseInnerQueryBuilder` on a query name
/// no parser is registered for: `parsing_exception` at the location of
/// the query body, caused by `named_object_not_found_exception`.
fn es_unknown_query_error(body: &str, name: &str) -> OpenSearchError {
    let reason = format!(
        "unknown query [{name}]{}",
        es_did_you_mean(name, ES_QUERY_NAMES)
    );
    let location = crate::json_locate::members(body).and_then(|members| {
        // A query object sits under `query`, a `bool` clause or a
        // function-score / filter wrapper: not a homonymous field.
        members.into_iter().find(|member| {
            member.key == name
                && member.kind == crate::json_locate::TokenKind::StartObject
                && matches!(
                    member.parent_key.as_deref(),
                    Some("query" | "must" | "filter" | "must_not" | "should" | "post_filter")
                )
        })
    });
    let Some(member) = location else {
        return OpenSearchError::request(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            reason,
            None,
        );
    };
    let mut error = OpenSearchError::located("parsing_exception", reason, member.line, member.col);
    if let Some(fields) = error.error.fields.as_mut() {
        fields.insert(
            "caused_by".to_owned(),
            json!({
                "type": "named_object_not_found_exception",
                "reason": format!("[{}:{}] unknown field [{name}]", member.line, member.col),
            }),
        );
    }
    error
}

/// Parse `match_all` query body. Accepts `{}` (boost=1.0) and
/// `{ "boost": <number> }`. Boost must be a finite non-negative
/// number — OpenSearch rejects negative boosts at parse time.
fn parse_match_all_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "match_all query body must be an object",
        )
    })?;

    let mut boost: f64 = 1.0;
    for (key, raw) in object {
        match key.as_str() {
            "boost" => {
                boost = parse_boost_value("match_all", raw)?;
            }
            unknown => {
                return Err(OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    format!("match_all query does not support `{unknown}`"),
                ));
            }
        }
    }

    Ok(SearchQuery::MatchAll { boost })
}

fn parse_boost_value(context: &str, value: &Value) -> Result<f64, OpenSearchError> {
    let number = value.as_f64().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("{context} `boost` must be a number"),
        )
    })?;
    if !number.is_finite() || number < 0.0 {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("{context} `boost` must be a finite, non-negative number"),
        ));
    }
    Ok(number)
}

fn parse_match_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let (field, body) = parse_single_field_query("match", value)?;
    let query_text = parse_query_text(body, "match query")?;
    let operator = parse_match_operator(body, "match")?;

    // MVP L1: `boost` inside the match object scales the clause score
    // (ES `BoostQuery`). Absent / 1.0 keeps the historical shape.
    let boost = match body.as_object().and_then(|object| object.get("boost")) {
        Some(raw) => parse_boost_value("match", raw)?,
        None => 1.0,
    };

    // Object form: `{ "match": { "F": { "query": "…", "fuzziness": "AUTO|N" } } }`.
    // When `fuzziness` is present, route to the fuzzy executor: each
    // analysed token is expanded over the term dictionary (Lucene
    // `FuzzyQuery` per token) and tokens combine with `operator` (ES
    // default OR).
    if let Some(object) = body.as_object() {
        if let Some(raw) = object.get("fuzziness") {
            let fuzziness = parse_fuzzy_query_fuzziness(raw)?;
            let (prefix_length, max_expansions) = parse_fuzzy_expansion_options(object, "match")?;
            let transpositions =
                parse_optional_bool(object, "fuzzy_transpositions", "match")?.unwrap_or(true);
            return Ok(SearchQuery::Fuzzy {
                field,
                value: query_text,
                fuzziness,
                operator,
                prefix_length,
                max_expansions,
                transpositions,
                boost,
            });
        }
    }

    let query = SearchQuery::Match {
        field,
        value: query_text,
        operator,
    };
    if boost == 1.0 {
        return Ok(query);
    }
    // A boosted plain `match` is carried by a single-clause `bool` whose
    // `boost` multiplies the clause score: same match set, score × boost.
    Ok(SearchQuery::Bool {
        must: vec![query],
        filter: Vec::new(),
        must_not: Vec::new(),
        should: Vec::new(),
        minimum_should_match: 0,
        minimum_should_match_declared: false,
        boost,
    })
}

/// MVP L1: `prefix_length` (default 0) and `max_expansions` (default 50,
/// must be > 0 like ES) of a `fuzzy` / `match`+`fuzziness` body.
fn parse_fuzzy_expansion_options(
    object: &serde_json::Map<String, Value>,
    context: &str,
) -> Result<(usize, usize), OpenSearchError> {
    let integer = |key: &str| -> Result<Option<usize>, OpenSearchError> {
        object
            .get(key)
            .map(|raw| {
                raw.as_u64()
                    .and_then(|number| usize::try_from(number).ok())
                    .ok_or_else(|| {
                        OpenSearchError::new(
                            StatusCode::BAD_REQUEST,
                            "parsing_exception",
                            format!("{context} `{key}` must be a non-negative integer"),
                        )
                    })
            })
            .transpose()
    };
    let prefix_length = integer("prefix_length")?.unwrap_or(0);
    let max_expansions = integer("max_expansions")?.unwrap_or(DEFAULT_MAX_EXPANSIONS);
    if max_expansions == 0 {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("{context} `max_expansions` must be positive"),
        ));
    }
    Ok((prefix_length, max_expansions))
}

fn parse_optional_bool(
    object: &serde_json::Map<String, Value>,
    key: &str,
    context: &str,
) -> Result<Option<bool>, OpenSearchError> {
    object
        .get(key)
        .map(|raw| {
            raw.as_bool().ok_or_else(|| {
                OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    format!("{context} `{key}` must be a boolean"),
                )
            })
        })
        .transpose()
}

fn parse_match_operator(body: &Value, context: &str) -> Result<MatchOperator, OpenSearchError> {
    let Value::Object(object) = body else {
        return Ok(MatchOperator::default());
    };
    let Some(raw) = object.get("operator") else {
        return Ok(MatchOperator::default());
    };
    match raw {
        Value::String(text) => match text.to_ascii_lowercase().as_str() {
            "or" => Ok(MatchOperator::Or),
            "and" => Ok(MatchOperator::And),
            unknown => Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("{context} `operator` must be `OR` or `AND`, got `{unknown}`"),
            )),
        },
        _ => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("{context} `operator` must be a string"),
        )),
    }
}

fn parse_match_phrase_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let (field, value) = parse_single_field_query("match_phrase", value)?;
    let value = parse_query_text(value, "match_phrase query")?;

    Ok(SearchQuery::MatchPhrase { field, value })
}

fn parse_term_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let (field, value) = parse_single_field_query("term", value)?;
    let value = parse_term_query_value(value)?;

    Ok(SearchQuery::Term { field, value })
}

fn parse_term_query_value(value: &Value) -> Result<String, OpenSearchError> {
    match value {
        Value::Object(object) => {
            let query_value = object.get("value").ok_or_else(|| {
                OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    "term field query object must contain `value`",
                )
            })?;

            parse_scalar_query_text(query_value, "term query value")
        }
        _ => parse_scalar_query_text(value, "term query"),
    }
}

fn parse_bool_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "bool query body must be an object",
        )
    })?;

    for key in object.keys() {
        match key.as_str() {
            "must" | "filter" | "must_not" | "should" | "minimum_should_match" | "boost" => {}
            unknown => {
                return Err(OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    format!("unsupported bool query field `{unknown}`"),
                ));
            }
        }
    }

    let must = parse_bool_clause_bucket(object, "must")?;
    let filter = parse_bool_clause_bucket(object, "filter")?;
    let must_not = parse_bool_clause_bucket(object, "must_not")?;
    let should = parse_bool_clause_bucket(object, "should")?;

    // Elasticsearch rewrites a clause-less `bool` (`{}`, `{"should":[]}`)
    // to `match_all`; matchID deces-backend sends it for `/agg` without
    // criteria and for link rows with no mapped column.
    if must.is_empty() && filter.is_empty() && must_not.is_empty() && should.is_empty() {
        let boost = match object.get("boost") {
            Some(raw) => parse_boost(raw)?,
            None => 1.0,
        };
        return Ok(SearchQuery::MatchAll { boost });
    }

    let resolved = match object.get("minimum_should_match") {
        Some(raw) => parse_minimum_should_match(raw, should.len())?,
        None => 0,
    };
    let has_required = !must.is_empty() || !filter.is_empty();
    let minimum_should_match = effective_minimum_should_match(resolved, has_required, should.len());
    // PR #33: recorded for [`whole_index_shortcut_score`] only.
    let minimum_should_match_declared = object.contains_key("minimum_should_match");

    let boost = match object.get("boost") {
        Some(raw) => parse_boost(raw)?,
        None => 1.0,
    };

    Ok(SearchQuery::Bool {
        must,
        filter,
        must_not,
        should,
        minimum_should_match,
        minimum_should_match_declared,
        boost,
    })
}

/// Parse one of `must` / `filter` / `should` from a `bool` body. Each
/// bucket accepts a single object **or** an array of objects per ES 7.x
/// conventions; missing keys yield an empty `Vec`.
fn parse_bool_clause_bucket(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Vec<SearchQuery>, OpenSearchError> {
    let Some(raw) = object.get(key) else {
        return Ok(Vec::new());
    };
    match raw {
        Value::Array(items) => {
            let mut clauses = Vec::with_capacity(items.len());
            for item in items {
                clauses.push(parse_search_query(item)?);
            }
            Ok(clauses)
        }
        Value::Object(_) => Ok(vec![parse_search_query(raw)?]),
        _ => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("bool query `{key}` {BOOL_CLAUSE_NOT_QUERY}"),
        )),
    }
}

/// Parse a `minimum_should_match` token. Supports the integer form
/// (positive or negative; negative means `should.len() - |n|`) and the
/// simple percentage form `"N%"` (`"50%"` → `floor(0.5 * should.len())`).
/// `should_len == 0` clamps the result to 0.
fn parse_minimum_should_match(value: &Value, should_len: usize) -> Result<u32, OpenSearchError> {
    match value {
        Value::Number(num) => {
            let signed = num.as_i64().ok_or_else(|| {
                OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    "`minimum_should_match` must be an integer",
                )
            })?;
            Ok(resolve_msm_integer(signed, should_len))
        }
        Value::String(text) => parse_msm_string(text, should_len),
        _ => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`minimum_should_match` must be an integer or a percentage string",
        )),
    }
}

fn resolve_msm_integer(signed: i64, should_len: usize) -> u32 {
    if should_len == 0 {
        return 0;
    }
    let len_i = should_len as i64;
    let resolved = if signed < 0 {
        (len_i + signed).max(0)
    } else {
        signed.min(len_i)
    };
    resolved.max(0) as u32
}

/// The threshold that every search path reads. Lucene's `BooleanQuery` needs
/// at least one matching `should` clause when it has no required clause,
/// whatever `minimum_should_match` says. `must` and `filter` clauses are
/// required, even when they match everything. `must_not` clauses are not.
fn effective_minimum_should_match(resolved: u32, has_required: bool, should_len: usize) -> u32 {
    if has_required || should_len == 0 {
        resolved
    } else {
        resolved.max(1)
    }
}

fn parse_msm_string(text: &str, should_len: usize) -> Result<u32, OpenSearchError> {
    let trimmed = text.trim();
    if let Some(percent_str) = trimmed.strip_suffix('%') {
        let percent: f64 = percent_str.trim().parse().map_err(|_| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("`minimum_should_match` percentage `{text}` must be numeric"),
            )
        })?;
        if should_len == 0 {
            return Ok(0);
        }
        let raw = (percent / 100.0) * should_len as f64;
        // ES rounds toward zero on negative percentages (`-25%` means
        // "drop 25 % of clauses"); we follow that convention.
        let resolved = if percent < 0.0 {
            should_len as f64 + raw
        } else {
            raw
        };
        let clamped = resolved.floor().clamp(0.0, should_len as f64) as i64;
        return Ok(clamped.max(0) as u32);
    }
    let signed: i64 = trimmed.parse().map_err(|_| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("`minimum_should_match` value `{text}` is not a supported form"),
        )
    })?;
    Ok(resolve_msm_integer(signed, should_len))
}

fn parse_boost(value: &Value) -> Result<f64, OpenSearchError> {
    let raw = value.as_f64().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`boost` must be a number",
        )
    })?;
    if !raw.is_finite() || raw < 0.0 {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`boost` must be a finite non-negative number",
        ));
    }
    Ok(raw)
}

fn parse_fuzzy_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let (field, value) = parse_single_field_query("fuzzy", value)?;
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "fuzzy field query body must be an object",
        )
    })?;
    let query_value = object.get("value").ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "fuzzy field query must contain `value`",
        )
    })?;
    let value = parse_query_text(query_value, "fuzzy query value")?;
    let fuzziness = object
        .get("fuzziness")
        .map(parse_fuzzy_query_fuzziness)
        .transpose()?
        // ES `fuzzy` query default: `fuzziness: AUTO` (was a fixed 2 before L1).
        .unwrap_or(Fuzziness::Auto { low: 3, high: 6 });
    let (prefix_length, max_expansions) = parse_fuzzy_expansion_options(object, "fuzzy")?;
    let transpositions = parse_optional_bool(object, "transpositions", "fuzzy")?.unwrap_or(true);
    let boost = match object.get("boost") {
        Some(raw) => parse_boost_value("fuzzy", raw)?,
        None => 1.0,
    };

    // Deviation (kept from the pre-L1 behaviour, documented in
    // plan/mvp-matchid.md L1): ES does not analyse a `fuzzy` query value
    // (one raw term). Surch analyses it with the field analyzer and
    // requires EVERY token to match (AND), so a multi-word `value` still
    // behaves like the BAN demo expects.
    Ok(SearchQuery::Fuzzy {
        field,
        value,
        fuzziness,
        operator: MatchOperator::And,
        prefix_length,
        max_expansions,
        transpositions,
        boost,
    })
}

/// Parse the body of a `range` query into typed bounds.
pub fn parse_range_bounds(value: &Value) -> Result<RangeBounds, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "range field query body must be an object",
        )
    })?;

    let mut bounds = RangeBounds {
        gt: None,
        gte: None,
        lt: None,
        lte: None,
        format: None,
        number_texts: Default::default(),
    };

    for (key, raw) in object {
        if key == "format" {
            // Same value check as before the query format was kept.
            parse_range_bound_value(raw)?;
            bounds.format = raw.as_str().map(str::to_owned);
            continue;
        }
        let parsed = parse_range_bound_value(raw)?;
        if let (Value::Number(number), Some(slot)) = (
            raw,
            ["gt", "gte", "lt", "lte"]
                .iter()
                .position(|name| name == key),
        ) {
            bounds.number_texts.get_or_insert_with(Default::default)[slot] =
                Some(crate::es_json::java_number_text(number));
        }
        // ES `RangeQueryBuilder.fromXContent`: `gt` / `gte` both set the
        // lower bound (`lt` / `lte` the upper one); the last read wins.
        let mut clear = |slot: usize| {
            if let Some(texts) = bounds.number_texts.as_mut() {
                texts[slot] = None;
            }
        };
        match key.as_str() {
            "gt" => {
                clear(1);
                bounds.gte = None;
                bounds.gt = Some(parsed);
            }
            "gte" => {
                clear(0);
                bounds.gt = None;
                bounds.gte = Some(parsed);
            }
            "lt" => {
                clear(3);
                bounds.lte = None;
                bounds.lt = Some(parsed);
            }
            "lte" => {
                clear(2);
                bounds.lt = None;
                bounds.lte = Some(parsed);
            }
            "boost" | "relation" | "time_zone" => {}
            unknown => {
                return Err(OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    format!("unsupported range query field `{unknown}`"),
                ));
            }
        }
    }

    if bounds.gt.is_none() && bounds.gte.is_none() && bounds.lt.is_none() && bounds.lte.is_none() {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "range query must contain at least one of `gt`, `gte`, `lt`, `lte`",
        ));
    }

    Ok(bounds)
}

fn parse_range_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let (field, body) = parse_single_field_query("range", value)?;
    let bounds = parse_range_bounds(body)?;
    Ok(SearchQuery::Range { field, bounds })
}

/// Parse a `terms` query body and return `(field, values)`.
pub fn parse_terms_clause(value: &Value) -> Result<(String, Vec<String>), OpenSearchError> {
    let (field, body) = parse_single_field_query("terms", value)?;
    let array = body.as_array().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "terms query value must be an array",
        )
    })?;
    if array.is_empty() {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "terms query value array must not be empty",
        ));
    }
    let values = array
        .iter()
        .map(|item| parse_scalar_query_text(item, "terms query value"))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((field, values))
}

fn parse_terms_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let (field, values) = parse_terms_clause(value)?;
    Ok(SearchQuery::Terms { field, values })
}

/// Parse an `exists` query body and return the target field name.
pub fn parse_exists_clause(value: &Value) -> Result<String, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "exists query body must be an object",
        )
    })?;
    let field = object.get("field").ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "exists query must contain `field`",
        )
    })?;
    match field {
        Value::String(text) if !text.is_empty() => Ok(text.clone()),
        Value::String(_) => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "exists query `field` must not be empty",
        )),
        _ => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "exists query `field` must be a string",
        )),
    }
}

fn parse_exists_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let field = parse_exists_clause(value)?;
    Ok(SearchQuery::Exists { field })
}

/// Parse a `function_score` query body.
///
/// matchID's deces-backend uses `function_score` today as a pure
/// wrapper (no `functions` declared) — A5 phase 1 shipped that
/// no-op shape. A5 phase 2 (this code) honours non-empty `functions`
/// for the three function types matchID will wire next per intake
/// §2.2: `weight`, `field_value_factor` and `gauss` decay.
///
/// Accepted fields:
///
/// - `query` (required) — the inner query to wrap;
/// - `boost` (optional, non-negative finite) — multiplicative scaling
///   applied to the inner `_score` before combination;
/// - `functions: [...]` (optional) — declarative scoring functions,
///   each entry exactly one of `{ weight }`, `{ field_value_factor }`,
///   `{ gauss }` (optionally combined with `filter` and a top-level
///   `weight` multiplier);
/// - `score_mode` (optional) — how to combine per-function factors
///   (`multiply` | `sum` | `avg` | `first` | `min` | `max`);
/// - `boost_mode` (optional) — how to combine the combined factor
///   with the inner `_score` (`multiply` | `sum` | `avg` | `replace`
///   | `min` | `max`);
/// - `max_boost` / `min_score` — currently accepted as no-ops for
///   forward-compat (the intake never sets them today; tracked as
///   phase 3);
/// - any unknown top-level key returns HTTP 400 so wire-shape drift
///   is caught early.
fn parse_function_score_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`function_score` must be an object",
        )
    })?;

    let mut inner: Option<SearchQuery> = None;
    let mut boost: f64 = 1.0;
    let mut functions: Vec<ScoringFunctionClause> = Vec::new();
    let mut score_mode = ScoreMode::Multiply;
    let mut boost_mode = BoostMode::Multiply;
    let mut min_score_declared = false;

    for (key, body) in object {
        match key.as_str() {
            "query" => {
                inner = Some(parse_search_query(body)?);
            }
            "boost" => boost = parse_boost(body)?,
            "functions" => {
                let arr = body.as_array().ok_or_else(|| {
                    OpenSearchError::new(
                        StatusCode::BAD_REQUEST,
                        "parsing_exception",
                        "`function_score.functions` must be an array",
                    )
                })?;
                for entry in arr {
                    functions.push(parse_scoring_function_clause(entry)?);
                }
            }
            "score_mode" => {
                score_mode = parse_score_mode(body)?;
            }
            "boost_mode" => {
                boost_mode = parse_boost_mode(body)?;
            }
            "max_boost" | "min_score" => {
                // Accepted no-op for forward-compat — matchID does not
                // emit these today; tracked under function_score phase 3.
                // PR #33: `min_score` filters documents in ES, so the
                // whole-index shortcut must see it was declared.
                min_score_declared |= key == "min_score";
            }
            unknown => {
                return Err(OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    format!("unsupported `function_score` field `{unknown}`"),
                ));
            }
        }
    }

    let inner = inner.ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`function_score` must contain a `query`",
        )
    })?;

    Ok(SearchQuery::FunctionScore {
        inner: Box::new(inner),
        boost,
        functions,
        score_mode,
        boost_mode,
        min_score_declared,
    })
}

/// Parse `function_score.score_mode`. Default is `multiply`.
fn parse_score_mode(value: &Value) -> Result<ScoreMode, OpenSearchError> {
    let text = value.as_str().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`function_score.score_mode` must be a string",
        )
    })?;
    match text {
        "multiply" => Ok(ScoreMode::Multiply),
        "sum" => Ok(ScoreMode::Sum),
        "avg" => Ok(ScoreMode::Avg),
        "first" => Ok(ScoreMode::First),
        "min" => Ok(ScoreMode::Min),
        "max" => Ok(ScoreMode::Max),
        unknown => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("unsupported `function_score.score_mode` `{unknown}`"),
        )),
    }
}

/// Parse `function_score.boost_mode`. Default is `multiply`.
fn parse_boost_mode(value: &Value) -> Result<BoostMode, OpenSearchError> {
    let text = value.as_str().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`function_score.boost_mode` must be a string",
        )
    })?;
    match text {
        "multiply" => Ok(BoostMode::Multiply),
        "sum" => Ok(BoostMode::Sum),
        "avg" => Ok(BoostMode::Avg),
        "replace" => Ok(BoostMode::Replace),
        "min" => Ok(BoostMode::Min),
        "max" => Ok(BoostMode::Max),
        unknown => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("unsupported `function_score.boost_mode` `{unknown}`"),
        )),
    }
}

/// Parse one entry of `function_score.functions`. Each entry must
/// declare exactly one scoring function key (`weight`,
/// `field_value_factor`, `gauss`), optionally paired with `filter`
/// (a sub-query) and an outer `weight` multiplier. Bare
/// `{ "weight": <num> }` is allowed (matchID intake §2.2 sample).
fn parse_scoring_function_clause(value: &Value) -> Result<ScoringFunctionClause, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`function_score.functions[]` entry must be an object",
        )
    })?;

    let mut function: Option<ScoringFunction> = None;
    let mut outer_weight: Option<f64> = None;
    let mut filter: Option<Box<SearchQuery>> = None;
    let mut bare_weight: Option<f64> = None;

    for (key, body) in object {
        match key.as_str() {
            "weight" => {
                let number = parse_finite_number(body, "`function_score.functions[].weight`")?;
                if number < 0.0 {
                    return Err(OpenSearchError::new(
                        StatusCode::BAD_REQUEST,
                        "parsing_exception",
                        "`function_score.functions[].weight` must be non-negative",
                    ));
                }
                // The same key acts as the function body when no other
                // function key is supplied (bare-weight shape); otherwise
                // it is the outer multiplier. Resolve after the loop.
                bare_weight = Some(number);
                outer_weight = Some(number);
            }
            "filter" => {
                filter = Some(Box::new(parse_search_query(body)?));
            }
            "field_value_factor" => {
                function = Some(parse_field_value_factor_function(body)?);
            }
            "gauss" => {
                function = Some(parse_decay_function(body, DecayKind::Gauss)?);
            }
            "exp" => {
                function = Some(parse_decay_function(body, DecayKind::Exp)?);
            }
            "linear" => {
                function = Some(parse_decay_function(body, DecayKind::Linear)?);
            }
            "script_score" | "random_score" => {
                return Err(OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    format!(
                        "`function_score.functions[].{key}` is parsed but not implemented yet (tracked under function_score phase 3)"
                    ),
                ));
            }
            unknown => {
                return Err(OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    format!("unsupported `function_score.functions[]` field `{unknown}`"),
                ));
            }
        }
    }

    let (function, outer_weight) = match function {
        Some(fn_) => (fn_, outer_weight),
        None => match bare_weight {
            Some(value) => (ScoringFunction::Weight { value }, None),
            None => {
                return Err(OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    "`function_score.functions[]` entry must declare a scoring function (`weight`, `field_value_factor`, `gauss`, `exp` or `linear`)",
                ));
            }
        },
    };

    Ok(ScoringFunctionClause {
        function,
        filter,
        weight: outer_weight,
    })
}

/// Parse a `field_value_factor` function body.
fn parse_field_value_factor_function(value: &Value) -> Result<ScoringFunction, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`field_value_factor` body must be an object",
        )
    })?;

    let mut field: Option<String> = None;
    let mut factor: f64 = 1.0;
    let mut modifier = FieldValueModifier::None;
    let mut missing: f64 = 0.0;

    for (key, body) in object {
        match key.as_str() {
            "field" => {
                field = Some(
                    body.as_str()
                        .ok_or_else(|| {
                            OpenSearchError::new(
                                StatusCode::BAD_REQUEST,
                                "parsing_exception",
                                "`field_value_factor.field` must be a string",
                            )
                        })?
                        .to_string(),
                );
            }
            "factor" => {
                factor = parse_finite_number(body, "`field_value_factor.factor`")?;
            }
            "modifier" => {
                let text = body.as_str().ok_or_else(|| {
                    OpenSearchError::new(
                        StatusCode::BAD_REQUEST,
                        "parsing_exception",
                        "`field_value_factor.modifier` must be a string",
                    )
                })?;
                modifier = match text {
                    "none" => FieldValueModifier::None,
                    "log1p" => FieldValueModifier::Log1p,
                    "sqrt" => FieldValueModifier::Sqrt,
                    "reciprocal" => FieldValueModifier::Reciprocal,
                    unknown => {
                        return Err(OpenSearchError::new(
                            StatusCode::BAD_REQUEST,
                            "parsing_exception",
                            format!(
                                "`field_value_factor.modifier` `{unknown}` is parsed but not implemented yet (tracked under function_score phase 3)"
                            ),
                        ));
                    }
                };
            }
            "missing" => {
                missing = parse_finite_number(body, "`field_value_factor.missing`")?;
            }
            unknown => {
                return Err(OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    format!("unsupported `field_value_factor` field `{unknown}`"),
                ));
            }
        }
    }

    let field = field.ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`field_value_factor` must declare `field`",
        )
    })?;

    Ok(ScoringFunction::FieldValueFactor {
        field,
        factor,
        modifier,
        missing,
    })
}

/// Parse a decay function body (`gauss` / `exp` / `linear`). MVP:
/// keyword-encoded `YYYYMMDD` date fields with `origin` and `scale`
/// interpretable as dates and a day-count duration; `decay` defaults to
/// 0.5. All three kinds share this grammar (validation messages say
/// `gauss.<field>` generically). The `kind` selects the per-doc curve in
/// `evaluate_scoring_function`.
fn parse_decay_function(
    value: &Value,
    kind: DecayKind,
) -> Result<ScoringFunction, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`gauss` body must be an object",
        )
    })?;
    if object.len() != 1 {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`gauss` must wrap exactly one field",
        ));
    }
    let (field, params_value) = object.iter().next().expect("object has one field");
    let params = params_value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`gauss.<field>` body must be an object",
        )
    })?;

    let mut origin_text: Option<String> = None;
    let mut scale_text: Option<String> = None;
    let mut decay: f64 = 0.5;

    for (key, body) in params {
        match key.as_str() {
            "origin" => {
                origin_text = Some(
                    body.as_str()
                        .ok_or_else(|| {
                            OpenSearchError::new(
                                StatusCode::BAD_REQUEST,
                                "parsing_exception",
                                "`gauss.<field>.origin` must be a string (YYYYMMDD)",
                            )
                        })?
                        .to_string(),
                );
            }
            "scale" => {
                scale_text = Some(
                    body.as_str()
                        .ok_or_else(|| {
                            OpenSearchError::new(
                                StatusCode::BAD_REQUEST,
                                "parsing_exception",
                                "`gauss.<field>.scale` must be a string (e.g. \"365d\")",
                            )
                        })?
                        .to_string(),
                );
            }
            "decay" => {
                decay = parse_finite_number(body, "`gauss.<field>.decay`")?;
                if !(decay > 0.0 && decay < 1.0) {
                    return Err(OpenSearchError::new(
                        StatusCode::BAD_REQUEST,
                        "parsing_exception",
                        "`gauss.<field>.decay` must be strictly between 0 and 1",
                    ));
                }
            }
            "offset" => {
                // MVP: offset accepted only as "0d" / "0" for parity.
                let text = body.as_str().unwrap_or("0");
                if text != "0" && text != "0d" {
                    return Err(OpenSearchError::new(
                        StatusCode::BAD_REQUEST,
                        "parsing_exception",
                        "`gauss.<field>.offset` is parsed but only `\"0d\"` is honoured today (tracked under function_score phase 3)",
                    ));
                }
            }
            unknown => {
                return Err(OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    format!("unsupported `gauss.<field>` field `{unknown}`"),
                ));
            }
        }
    }

    let origin_text = origin_text.ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`gauss.<field>` must declare `origin`",
        )
    })?;
    let scale_text = scale_text.ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`gauss.<field>` must declare `scale`",
        )
    })?;

    let origin_days = parse_yyyymmdd_to_days(&origin_text).ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("`gauss.<field>.origin` `{origin_text}` is not a YYYYMMDD date"),
        )
    })?;
    let scale_days = parse_day_duration(&scale_text).ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!(
                "`gauss.<field>.scale` `{scale_text}` must be a day-count duration (e.g. \"365d\")"
            ),
        )
    })?;
    if scale_days <= 0.0 || scale_days.is_nan() {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`gauss.<field>.scale` must be strictly positive",
        ));
    }

    Ok(ScoringFunction::Decay {
        field: field.clone(),
        origin_days,
        scale_days,
        decay,
        kind,
    })
}

/// Parse a strict finite f64 number (used by scoring-function params).
fn parse_finite_number(value: &Value, context: &str) -> Result<f64, OpenSearchError> {
    let number = value.as_f64().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("{context} must be a number"),
        )
    })?;
    if !number.is_finite() {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("{context} must be a finite number"),
        ));
    }
    Ok(number)
}

/// Convert a `YYYYMMDD` string to a day-count since `0001-01-01` so
/// distance arithmetic is a plain integer diff. Returns `None` for
/// unparseable input. Uses a leap-year-aware accumulator to keep the
/// dependency surface zero (no chrono call needed here).
fn parse_yyyymmdd_to_days(text: &str) -> Option<i64> {
    if text.len() != 8 || !text.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let year: i64 = text[0..4].parse().ok()?;
    let month: u32 = text[4..6].parse().ok()?;
    let day: u32 = text[6..8].parse().ok()?;
    if !(1..=12).contains(&month) || day == 0 {
        return None;
    }
    let max_day = days_in_month(year, month)?;
    if day > max_day {
        return None;
    }

    let mut days: i64 = 0;
    let start_year: i64 = 1;
    for y in start_year..year {
        days += if is_leap_year(y) { 366 } else { 365 };
    }
    for m in 1..month {
        days += days_in_month(year, m)? as i64;
    }
    days += (day - 1) as i64;
    Some(days)
}

fn is_leap_year(year: i64) -> bool {
    // Garde-fou CI P3 : sur `i64`, `is_multiple_of` est fourni par le trait
    // `num_integer::Integer`, pas par une méthode inhérente ni une dépendance
    // directe de ce crate. Conserver `rem_euclid` (pas `%`, refusé par
    // `clippy::manual_is_multiple_of`) ; revue sans compilation :
    // `rg -n '\\.is_multiple_of\\(' crates/surch-api`, puis vérifier que
    // chaque receveur est explicitement non signé.
    (year.rem_euclid(4_i64) == 0_i64 && year.rem_euclid(100_i64) != 0_i64)
        || year.rem_euclid(400_i64) == 0_i64
}

fn days_in_month(year: i64, month: u32) -> Option<u32> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if is_leap_year(year) { 29 } else { 28 }),
        _ => None,
    }
}

/// Parse a day-count duration string. Accepts `"<N>d"` (days),
/// `"<N>"` (bare number = days), `"<N>m"`-style not supported in MVP.
fn parse_day_duration(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    if let Some(stripped) = trimmed.strip_suffix('d') {
        stripped.parse::<f64>().ok().filter(|n| n.is_finite())
    } else if let Some(stripped) = trimmed.strip_suffix("days") {
        stripped
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
    } else {
        trimmed.parse::<f64>().ok().filter(|n| n.is_finite())
    }
}

/// Parse a `geo_distance` query body (matchID intake §2.6).
///
/// Wire shape, verbatim from deces-backend:
///
/// ```json
/// {
///   "geo_distance": {
///     "distance": "1km",
///     "GEOPOINT_NAISSANCE": { "lat": 48.85, "lon": 2.35 }
///   }
/// }
/// ```
///
/// The pivot field is named freely (matchID uses `GEOPOINT_NAISSANCE` and
/// `GEOPOINT_DECES`); the parser pulls the first non-`distance`,
/// non-`validation_method` key as the field.
///
/// Accepted source representations for the target point (and for the
/// indexed geo_point at executor time, see `parse_geo_point_source`):
/// - `{ "lat": <num>, "lon": <num> }` (matchID shape),
/// - the string `"lat,lon"` (ES compat),
/// - the GeoJSON-style array `[lon, lat]` (ES compat).
///
/// Distance units recognised (regex from `queries.ts:229`): `km`, `m`,
/// `mi`, `yd`, `ft`, `NM`. Unit comparison is case-insensitive.
fn parse_geo_distance_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`geo_distance` query body must be an object",
        )
    })?;

    let distance_raw = object.get("distance").ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`geo_distance` query must contain `distance`",
        )
    })?;
    let distance_meters = parse_geo_distance_meters(distance_raw)?;

    // The pivot field is named freely. Skip ES-7.x bookkeeping keys
    // (`distance`, `distance_type`, `validation_method`, `ignore_unmapped`)
    // and take the first remaining key as the field.
    let (field, point_value) = object
        .iter()
        .find(|(key, _)| {
            !matches!(
                key.as_str(),
                "distance"
                    | "distance_type"
                    | "validation_method"
                    | "ignore_unmapped"
                    | "_name"
                    | "boost",
            )
        })
        .ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "`geo_distance` query must contain a geo_point field",
            )
        })?;

    let (lat, lon) = parse_geo_point_source(point_value).map_err(|reason| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("`geo_distance` field `{field}` has invalid geo_point: {reason}"),
        )
    })?;

    Ok(SearchQuery::GeoDistance {
        field: field.clone(),
        lat,
        lon,
        distance_meters,
    })
}

/// Parse a `geo_bounding_box` query body (A2):
///
/// ```json
/// { "geo_bounding_box": { "FIELD": {
///     "top_left": { "lat": .., "lon": .. },
///     "bottom_right": { "lat": .., "lon": .. } } } }
/// ```
///
/// The corners accept every `geo_point` form `parse_geo_point_source`
/// supports (object / `"lat,lon"` / `[lon,lat]`).
fn parse_geo_bounding_box_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`geo_bounding_box` query body must be an object",
        )
    })?;
    // The pivot field is named freely; skip ES bookkeeping keys.
    let (field, box_value) = object
        .iter()
        .find(|(key, _)| {
            !matches!(
                key.as_str(),
                "validation_method" | "ignore_unmapped" | "type" | "_name" | "boost",
            )
        })
        .ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "`geo_bounding_box` query must contain a geo_point field",
            )
        })?;
    let box_object = box_value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("`geo_bounding_box` field `{field}` must be an object"),
        )
    })?;
    let corner = |name: &str| -> Result<(f64, f64), OpenSearchError> {
        let raw = box_object.get(name).ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("`geo_bounding_box` field `{field}` must contain `{name}`"),
            )
        })?;
        parse_geo_point_source(raw).map_err(|reason| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("`geo_bounding_box.{field}.{name}` invalid geo_point: {reason}"),
            )
        })
    };
    let (top_lat, left_lon) = corner("top_left")?;
    let (bottom_lat, right_lon) = corner("bottom_right")?;
    Ok(SearchQuery::GeoBoundingBox {
        field: field.clone(),
        top_lat,
        bottom_lat,
        left_lon,
        right_lon,
    })
}

/// Parse a `geo_polygon` query body (A2):
///
/// ```json
/// { "geo_polygon": { "FIELD": { "points": [ {"lat":..,"lon":..}, … ] } } }
/// ```
fn parse_geo_polygon_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`geo_polygon` query body must be an object",
        )
    })?;
    let (field, body) = object
        .iter()
        .find(|(key, _)| {
            !matches!(
                key.as_str(),
                "validation_method" | "ignore_unmapped" | "_name" | "boost",
            )
        })
        .ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "`geo_polygon` query must contain a geo_point field",
            )
        })?;
    let points_raw = body
        .as_object()
        .and_then(|object| object.get("points"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("`geo_polygon` field `{field}` must contain a `points` array"),
            )
        })?;
    if points_raw.len() < 3 {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("`geo_polygon.{field}.points` needs at least 3 vertices"),
        ));
    }
    let mut points = Vec::with_capacity(points_raw.len());
    for raw in points_raw {
        let point = parse_geo_point_source(raw).map_err(|reason| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("`geo_polygon.{field}.points` invalid geo_point: {reason}"),
            )
        })?;
        points.push(point);
    }
    Ok(SearchQuery::GeoPolygon {
        field: field.clone(),
        points,
    })
}

/// Parse a `distance` value into metres. matchID emits the string form
/// `"<number><unit>"` (e.g. `"1km"`); ES also accepts a bare number,
/// which we treat as metres.
fn parse_geo_distance_meters(value: &Value) -> Result<f64, OpenSearchError> {
    let bad = |reason: &str| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("`geo_distance.distance` {reason}"),
        )
    };

    let number_meters = |meters: f64| -> Result<f64, OpenSearchError> {
        if !meters.is_finite() || meters < 0.0 {
            return Err(bad("must be a finite non-negative number"));
        }
        Ok(meters)
    };

    match value {
        Value::Number(number) => number_meters(
            number
                .as_f64()
                .ok_or_else(|| bad("must fit in a 64-bit float"))?,
        ),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err(bad("must not be empty"));
            }
            // Walk from the start while we see digits, dot, sign, or
            // exponent characters; the remainder is the unit suffix.
            let split_at = trimmed
                .find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '+' | '-' | 'e' | 'E')))
                .unwrap_or(trimmed.len());
            let (head, tail) = trimmed.split_at(split_at);
            let value: f64 = head.parse().map_err(|_| {
                bad(&format!(
                    "`{trimmed}` is not a valid number with optional unit suffix"
                ))
            })?;
            let unit = tail.trim();
            let multiplier = geo_distance_unit_meters(unit).ok_or_else(|| {
                bad(&format!(
                    "unsupported unit `{unit}` (expected one of km|m|mi|yd|ft|NM)"
                ))
            })?;
            number_meters(value * multiplier)
        }
        _ => Err(bad(
            "must be a string with a unit suffix or a number of metres",
        )),
    }
}

/// Map a distance unit suffix to a metre multiplier. Empty suffix means
/// metres. Accepted units mirror the regex used by matchID's
/// `queries.ts:229`. Comparison is case-insensitive except for `NM`
/// which is the canonical ES form for nautical miles.
fn geo_distance_unit_meters(unit: &str) -> Option<f64> {
    match unit.to_ascii_lowercase().as_str() {
        "" | "m" => Some(1.0),
        "km" => Some(1_000.0),
        "mi" | "miles" => Some(1_609.344),
        "yd" | "yards" => Some(0.9144),
        "ft" | "feet" => Some(0.3048),
        "nm" | "nmi" => Some(1_852.0),
        _ => None,
    }
}

/// Parse a single geo_point value into `(lat, lon)`.
///
/// Accepted forms (all three are documented in the §2.6 / §2.12
/// matchID intake):
/// - `{ "lat": <number>, "lon": <number> }` — matchID's canonical wire shape,
/// - `"<lat>,<lon>"` (string, ES compat),
/// - `[<lon>, <lat>]` (GeoJSON array, ES compat),
/// - `"POINT (<lon> <lat>)"` (WKT, ES compat; matchID dataprep form).
///
/// Returns a static-friendly `&'static str` reason on parse failure so
/// callers can wrap it in their own `OpenSearchError` context.
/// Parses a WKT `POINT (lon lat [z])` string (keyword case-insensitive,
/// free whitespace). `Ok(None)` when the text is not WKT, so the caller
/// falls through to the `"lat,lon"` form; `Err` when it is WKT but
/// malformed. Returns `(lat, lon)`.
fn parse_wkt_point(text: &str) -> Result<Option<(f64, f64)>, String> {
    let trimmed = text.trim();
    let Some(head) = trimmed.get(..5) else {
        return Ok(None);
    };
    if !head.eq_ignore_ascii_case("POINT") {
        return Ok(None);
    }
    let rest = trimmed[5..].trim_start();
    let inner = rest
        .strip_prefix('(')
        .and_then(|r| r.strip_suffix(')'))
        .ok_or_else(|| "WKT form must be `POINT (<lon> <lat>)`".to_owned())?;
    let coords: Vec<&str> = inner.split_whitespace().collect();
    if !(2..=3).contains(&coords.len()) {
        return Err("WKT POINT must carry `<lon> <lat>` (optional z)".to_owned());
    }
    let lon: f64 = coords[0]
        .parse()
        .map_err(|_| format!("WKT `lon` part `{}` is not numeric", coords[0]))?;
    let lat: f64 = coords[1]
        .parse()
        .map_err(|_| format!("WKT `lat` part `{}` is not numeric", coords[1]))?;
    if let Some(z) = coords.get(2) {
        z.parse::<f64>()
            .map_err(|_| format!("WKT `z` part `{z}` is not numeric"))?;
    }
    Ok(Some((lat, lon)))
}

pub fn parse_geo_point_source(value: &Value) -> Result<(f64, f64), String> {
    let finite_coord = |label: &str, raw: f64| -> Result<f64, String> {
        if !raw.is_finite() {
            return Err(format!("{label} must be a finite number"));
        }
        Ok(raw)
    };

    match value {
        Value::Object(object) => {
            let lat = object
                .get("lat")
                .and_then(Value::as_f64)
                .ok_or_else(|| "object form requires numeric `lat`".to_owned())?;
            let lon = object
                .get("lon")
                .and_then(Value::as_f64)
                .ok_or_else(|| "object form requires numeric `lon`".to_owned())?;
            let lat = finite_coord("`lat`", lat)?;
            let lon = finite_coord("`lon`", lon)?;
            validate_geo_point_bounds(lat, lon)?;
            Ok((lat, lon))
        }
        Value::String(text) => {
            // WKT `POINT (lon lat)` (ES geo_point WKT form). matchID's
            // dataprep emits exactly this for GEOPOINT_NAISSANCE / _DECES
            // (deces_dataprep.yml geopoint_2d; deces-backend result.ts parses
            // `^POINT\s*\((lon)\s+(lat)\)\s*$`). A third (z) ordinate is
            // ignored like ES's default `ignore_z_value: true`.
            if let Some((lat, lon)) = parse_wkt_point(text)? {
                let lat = finite_coord("`lat`", lat)?;
                let lon = finite_coord("`lon`", lon)?;
                validate_geo_point_bounds(lat, lon)?;
                return Ok((lat, lon));
            }
            let parts: Vec<&str> = text.split(',').collect();
            if parts.len() != 2 {
                return Err(
                    "string form must be `\"<lat>,<lon>\"` or WKT `POINT (<lon> <lat>)`".to_owned(),
                );
            }
            let lat: f64 = parts[0]
                .trim()
                .parse()
                .map_err(|_| format!("string `lat` part `{}` is not numeric", parts[0]))?;
            let lon: f64 = parts[1]
                .trim()
                .parse()
                .map_err(|_| format!("string `lon` part `{}` is not numeric", parts[1]))?;
            let lat = finite_coord("`lat`", lat)?;
            let lon = finite_coord("`lon`", lon)?;
            validate_geo_point_bounds(lat, lon)?;
            Ok((lat, lon))
        }
        Value::Array(items) => {
            // GeoJSON convention: `[lon, lat]` (longitude first). This is
            // the source of so many production bugs that we name the
            // axes loudly in error messages.
            if items.len() != 2 {
                return Err("array form must be `[<lon>, <lat>]`".to_owned());
            }
            let lon = items[0]
                .as_f64()
                .ok_or_else(|| "array form requires numeric `lon` at index 0".to_owned())?;
            let lat = items[1]
                .as_f64()
                .ok_or_else(|| "array form requires numeric `lat` at index 1".to_owned())?;
            let lon = finite_coord("`lon`", lon)?;
            let lat = finite_coord("`lat`", lat)?;
            validate_geo_point_bounds(lat, lon)?;
            Ok((lat, lon))
        }
        _ => Err("expected object, string, or [lon, lat] array".to_owned()),
    }
}

fn validate_geo_point_bounds(lat: f64, lon: f64) -> Result<(), String> {
    if !(-90.0..=90.0).contains(&lat) {
        return Err(format!("`lat` {lat} out of range [-90, 90]"));
    }
    if !(-180.0..=180.0).contains(&lon) {
        return Err(format!("`lon` {lon} out of range [-180, 180]"));
    }
    Ok(())
}

/// Great-circle distance in metres between two `(lat, lon)` points,
/// computed with the haversine formula on a spherical earth of radius
/// 6 371 008.8 m (mean WGS-84 radius — the value ES uses for
/// `geo_distance`).
fn haversine_distance_meters(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    const EARTH_RADIUS_METERS: f64 = 6_371_008.8;
    let to_rad = std::f64::consts::PI / 180.0;
    let dlat = (lat2 - lat1) * to_rad;
    let dlon = (lon2 - lon1) * to_rad;
    let lat1 = lat1 * to_rad;
    let lat2 = lat2 * to_rad;
    let a = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlon / 2.0).sin().powi(2);
    let c = 2.0 * a.sqrt().asin();
    EARTH_RADIUS_METERS * c
}

/// Returns `true` when one of the geo_points stored under `field` in
/// `source` is within `distance_meters` of `(lat, lon)`. Documents whose
/// field is missing or in an unrecognised shape do not match.
pub fn geo_distance_field_matches(
    source: &Value,
    field: &str,
    target_lat: f64,
    target_lon: f64,
    distance_meters: f64,
) -> bool {
    geo_source_points(source, field)
        .into_iter()
        .any(|(lat, lon)| {
            geo_distance_point_matches(lat, lon, target_lat, target_lon, distance_meters)
        })
}

/// Point predicate of `geo_distance`, shared by the `_source` check and the
/// term-dictionary walk (MVP L1b) so both decide identically.
fn geo_distance_point_matches(
    lat: f64,
    lon: f64,
    target_lat: f64,
    target_lon: f64,
    distance_meters: f64,
) -> bool {
    haversine_distance_meters(target_lat, target_lon, lat, lon) <= distance_meters
}

/// Every geo_point stored under `field` in `source`: a single point in any
/// accepted shape, or (MVP L1b, ES multi-valued `geo_point`) an array of
/// points, each element in object / `"lat,lon"` / `[lon, lat]` shape;
/// unparseable elements are ignored. A bare `[lon, lat]` pair stays ONE
/// point.
fn geo_source_points(source: &Value, field: &str) -> Vec<(f64, f64)> {
    let Some(value) = source.get(field) else {
        return Vec::new();
    };
    if let Ok(point) = parse_geo_point_source(value) {
        return vec![point];
    }
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| parse_geo_point_source(item).ok())
            .collect(),
        _ => Vec::new(),
    }
}

/// MVP L1b: how one indexed term of a `geo_point` field reads back. The
/// indexer stores an object point as its JSON text and a `"lat,lon"` string
/// verbatim (keyword analyzer), so both parse back to the exact source
/// coordinates; the `[lon, lat]` array form is flattened into two bare
/// numbers that cannot be paired back, so the walk must decline.
enum GeoTerm {
    Point(f64, f64),
    Invalid,
    Ambiguous,
}

fn geo_term_point(term: &str) -> GeoTerm {
    let value =
        serde_json::from_str::<Value>(term).unwrap_or_else(|_| Value::String(term.to_owned()));
    if value.is_number() {
        return GeoTerm::Ambiguous;
    }
    match parse_geo_point_source(&value) {
        Ok((lat, lon)) => GeoTerm::Point(lat, lon),
        Err(_) => GeoTerm::Invalid,
    }
}

/// A2: point-in-box test for `geo_bounding_box`. The box is inclusive on
/// all four edges (ES semantics). Antimeridian-crossing boxes are out of
/// scope (see [`SearchQuery::GeoBoundingBox`]).
pub fn geo_bounding_box_field_matches(
    source: &Value,
    field: &str,
    top_lat: f64,
    bottom_lat: f64,
    left_lon: f64,
    right_lon: f64,
) -> bool {
    geo_source_points(source, field)
        .into_iter()
        .any(|(lat, lon)| {
            geo_bounding_box_point_matches(lat, lon, top_lat, bottom_lat, left_lon, right_lon)
        })
}

fn geo_bounding_box_point_matches(
    lat: f64,
    lon: f64,
    top_lat: f64,
    bottom_lat: f64,
    left_lon: f64,
    right_lon: f64,
) -> bool {
    lat <= top_lat && lat >= bottom_lat && lon >= left_lon && lon <= right_lon
}

/// A2: point-in-polygon test for `geo_polygon` via ray casting (lat as y,
/// lon as x). `points` are `(lat, lon)` vertices; the polygon is treated as
/// implicitly closed. Antimeridian-crossing polygons are out of scope.
pub fn geo_polygon_field_matches(source: &Value, field: &str, points: &[(f64, f64)]) -> bool {
    geo_source_points(source, field)
        .into_iter()
        .any(|(lat, lon)| geo_polygon_point_matches(lat, lon, points))
}

fn geo_polygon_point_matches(lat: f64, lon: f64, points: &[(f64, f64)]) -> bool {
    if points.len() < 3 {
        return false;
    }
    let (y, x) = (lat, lon);
    let mut inside = false;
    let mut j = points.len() - 1;
    for i in 0..points.len() {
        let (yi, xi) = (points[i].0, points[i].1);
        let (yj, xj) = (points[j].0, points[j].1);
        let intersects = ((yi > y) != (yj > y)) && (x < (xj - xi) * (y - yi) / (yj - yi) + xi);
        if intersects {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Parse a `prefix` query body and return `(field, value)`.
pub fn parse_prefix_clause(value: &Value) -> Result<(String, String), OpenSearchError> {
    let (field, body) = parse_single_field_query("prefix", value)?;
    let value = parse_term_query_value(body)?;
    // A6 phase 3: reject the empty-prefix degenerate. ES 7.x is lenient
    // here (returns 0 hits silently) but the matchID autocomplete contract
    // only fires `prefix` once the user has typed at least one character;
    // a hard 400 catches caller bugs early and matches our `wildcard`
    // validation (`parse_wildcard_clause` above) for symmetry.
    if value.is_empty() {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "prefix query value must not be empty",
        ));
    }
    Ok((field, value))
}

fn parse_prefix_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let (field, value) = parse_prefix_clause(value)?;
    Ok(SearchQuery::Prefix { field, value })
}

/// Parse a `wildcard` query body and return `(field, pattern)`.
pub fn parse_wildcard_clause(value: &Value) -> Result<(String, String), OpenSearchError> {
    let (field, body) = parse_single_field_query("wildcard", value)?;
    let pattern = parse_term_query_value(body)?;
    if pattern.is_empty() {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "wildcard query value must not be empty",
        ));
    }
    Ok((field, pattern))
}

fn parse_wildcard_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let (field, pattern) = parse_wildcard_clause(value)?;
    Ok(SearchQuery::Wildcard { field, pattern })
}

/// Parse a `multi_match` query body and return `(query_text, fields, operator)`.
pub fn parse_multi_match_clause(
    value: &Value,
) -> Result<(String, Vec<String>, MatchOperator), OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "multi_match query body must be an object",
        )
    })?;

    let query_value = object.get("query").ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "multi_match query must contain `query`",
        )
    })?;
    let query_text = parse_scalar_query_text(query_value, "multi_match query")?;

    let fields_value = object.get("fields").ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "multi_match query must contain `fields`",
        )
    })?;
    let fields_array = fields_value.as_array().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "multi_match `fields` must be an array",
        )
    })?;
    if fields_array.is_empty() {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "multi_match `fields` must not be empty",
        ));
    }
    let fields = fields_array
        .iter()
        .map(|item| match item {
            Value::String(text) if !text.is_empty() => Ok(text.clone()),
            Value::String(_) => Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "multi_match `fields` entries must not be empty",
            )),
            _ => Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "multi_match `fields` entries must be strings",
            )),
        })
        .collect::<Result<Vec<_>, _>>()?;

    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "query" | "fields" | "type" | "operator" | "tie_breaker" | "boost"
        ) {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("unsupported multi_match field `{key}`"),
            ));
        }
    }
    let operator = parse_match_operator(value, "multi_match")?;

    Ok((query_text, fields, operator))
}

fn parse_multi_match_query(value: &Value) -> Result<SearchQuery, OpenSearchError> {
    let (query, fields, operator) = parse_multi_match_clause(value)?;
    Ok(SearchQuery::MultiMatch {
        query,
        fields,
        operator,
    })
}

fn parse_range_bound_value(value: &Value) -> Result<RangeValue, OpenSearchError> {
    match value {
        Value::Number(number) => number.as_f64().map(RangeValue::Number).ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "range bound number must fit in a 64-bit float",
            )
        }),
        Value::String(text) => Ok(RangeValue::Text(text.clone())),
        _ => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "range bound must be a number or string",
        )),
    }
}

fn parse_single_field_query<'a>(
    query_type: &str,
    value: &'a Value,
) -> Result<(String, &'a Value), OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("{query_type} query body must be an object"),
        )
    })?;

    if object.len() != 1 {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("{query_type} query must contain exactly one field"),
        ));
    }

    let (field, value) = object.iter().next().expect("object has one field");
    Ok((field.clone(), value))
}

fn parse_query_text(value: &Value, context: &str) -> Result<String, OpenSearchError> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Number(number) => Ok(number.to_string()),
        Value::Bool(flag) => Ok(flag.to_string()),
        Value::Object(object) => object
            .get("query")
            .ok_or_else(|| {
                OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    format!("{context} object must contain `query`"),
                )
            })
            .and_then(|value| parse_query_text(value, context)),
        _ => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("{context} must be a scalar value"),
        )),
    }
}

fn parse_scalar_query_text(value: &Value, context: &str) -> Result<String, OpenSearchError> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Number(number) => Ok(number.to_string()),
        Value::Bool(flag) => Ok(flag.to_string()),
        _ => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("{context} must be a scalar value"),
        )),
    }
}

fn parse_fuzzy_query_fuzziness(value: &Value) -> Result<Fuzziness, OpenSearchError> {
    match value {
        // ES `Fuzziness.build`: a string that is not `AUTO[:low,high]`
        // goes through `Float.parseFloat(upperCase)`.
        Value::String(text)
            if !text
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("AUTO"))
                && text.trim().parse::<f64>().is_err() =>
        {
            Err(OpenSearchError::request(
                StatusCode::BAD_REQUEST,
                "illegal_argument_exception",
                format!("fuzziness cannot be [{text}]."),
                Some((
                    "number_format_exception",
                    format!("For input string: \"{}\"", text.to_uppercase()),
                )),
            ))
        }
        Value::String(text) => fuzzy_result(parse_fuzziness(text)),
        Value::Number(number) => {
            let edits = number
                .as_u64()
                .map(|edits| edits.to_string())
                .ok_or_else(|| {
                    OpenSearchError::new(
                        StatusCode::BAD_REQUEST,
                        "parsing_exception",
                        "fuzzy query `fuzziness` must be a non-negative integer or string",
                    )
                })?;

            fuzzy_result(parse_fuzziness(&edits))
        }
        _ => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "fuzzy query `fuzziness` must be a non-negative integer or string",
        )),
    }
}

fn fuzzy_result<T>(result: Result<T, impl std::fmt::Display>) -> Result<T, OpenSearchError> {
    result.map_err(|error| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            error.to_string(),
        )
    })
}

fn parse_non_negative_integer(field: &str, value: &Value) -> Result<u64, OpenSearchError> {
    // ES `SearchSourceBuilder.from` / `size` (their messages differ).
    if let Some(negative) = value.as_i64().filter(|number| *number < 0) {
        let reason = if field == "from" {
            format!("[from] parameter cannot be negative but was [{negative}]")
        } else {
            format!("[{field}] parameter cannot be negative, found [{negative}]")
        };
        return Err(OpenSearchError::request(
            StatusCode::BAD_REQUEST,
            "illegal_argument_exception",
            reason,
            None,
        ));
    }
    value.as_u64().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("search `{field}` must be a non-negative integer"),
        )
    })
}

fn query_matches(query: &SearchQuery, source: &Value, mapping: &IndexMapping) -> bool {
    query_matches_with_expansions(query, source, mapping, None)
}

fn query_matches_with_expansions(
    query: &SearchQuery,
    source: &Value,
    mapping: &IndexMapping,
    expansions: Option<&PreparedFuzzyExpansions>,
) -> bool {
    let matches =
        |clause: &SearchQuery| query_matches_with_expansions(clause, source, mapping, expansions);
    match query {
        SearchQuery::MatchAll { .. } => true,
        SearchQuery::Match {
            field,
            value,
            operator,
        } => field_matches_with_mapping(source, field, value, *operator, mapping),
        SearchQuery::MatchPhrase { field, value } => {
            match_phrase_field_matches_with_mapping(source, field, value, mapping)
        }
        SearchQuery::Term { field, value } => {
            term_field_matches_with_mapping(source, field, value, mapping)
        }
        SearchQuery::SpanTerm { field, .. } | SearchQuery::SpanFirst { field, .. }
            if crate::state::term_field_is_object(mapping, field) =>
        {
            false
        }
        SearchQuery::SpanTerm { field, value, .. } => {
            let term = mapping.span_term_lookup_value(field, value);
            index_terms_for_source(source, field, mapping)
                .iter()
                .any(|token| token == term.as_ref())
        }
        SearchQuery::SpanFirst {
            field, value, end, ..
        } => {
            let term = mapping.span_term_lookup_value(field, value);
            span_accepted_frequency(source, mapping, field, &term, *end) != 0
        }
        SearchQuery::Bool {
            must,
            filter,
            must_not,
            should,
            minimum_should_match,
            ..
        } => {
            // `must` and `filter` clauses must all match.
            if !must.iter().all(matches) {
                return false;
            }
            if !filter.iter().all(matches) {
                return false;
            }
            if must_not.iter().any(matches) {
                return false;
            }
            // `should` clauses: count matches and compare against MSM.
            // If `should` is empty, MSM is effectively zero and the
            // bucket is satisfied.
            if should.is_empty() {
                return true;
            }
            // Without a `must` or `filter` clause, MSM is at least 1.
            // When `must`/`filter` are present and MSM was not set, MSM
            // is 0 and `should` only contributes scoring. Both behaviours
            // are encoded in `parse_bool_query` so we trust the field.
            let matched = should.iter().filter(|clause| matches(clause)).count() as u32;
            matched >= *minimum_should_match
        }
        SearchQuery::Fuzzy {
            field,
            value,
            fuzziness,
            operator,
            prefix_length,
            transpositions,
            ..
        } => match expansions {
            Some(prepared) => fuzzy_clause_key(query)
                .and_then(|key| prepared.get(&key))
                .is_some_and(|expanded| {
                    if expanded.is_empty() {
                        return false;
                    }
                    let tokens = field_tokens_for_source(source, field, mapping);
                    let token_matches = |expansion: &FuzzyTokenExpansion| {
                        expansion
                            .terms
                            .iter()
                            .any(|term| tokens.contains(&term.term))
                    };
                    match operator {
                        MatchOperator::Or => expanded.iter().any(token_matches),
                        MatchOperator::And => expanded.iter().all(token_matches),
                    }
                }),
            None => fuzzy_field_matches(
                source,
                field,
                value,
                fuzzy_config(*fuzziness, *prefix_length, usize::MAX, *transpositions),
                *operator,
                mapping,
            ),
        },
        SearchQuery::Range { field, bounds } => range_field_matches(source, field, bounds, mapping),
        SearchQuery::Exists { field } => exists_field_matches(source, field, mapping),
        SearchQuery::Terms { field, values } => values
            .iter()
            .any(|value| term_field_matches_with_mapping(source, field, value, mapping)),
        SearchQuery::Prefix { field, value } => prefix_field_matches(source, field, value),
        SearchQuery::Wildcard { field, pattern } => wildcard_field_matches(source, field, pattern),
        SearchQuery::MultiMatch {
            query,
            fields,
            operator,
        } => multi_match_matches_with_mapping(source, fields, query, *operator, mapping),
        SearchQuery::FunctionScore { inner, .. } => matches(inner),
        SearchQuery::GeoDistance {
            field,
            lat,
            lon,
            distance_meters,
        } => geo_distance_field_matches(source, field, *lat, *lon, *distance_meters),
        SearchQuery::GeoBoundingBox {
            field,
            top_lat,
            bottom_lat,
            left_lon,
            right_lon,
        } => geo_bounding_box_field_matches(
            source,
            field,
            *top_lat,
            *bottom_lat,
            *left_lon,
            *right_lon,
        ),
        SearchQuery::GeoPolygon { field, points } => {
            geo_polygon_field_matches(source, field, points)
        }
    }
}

fn span_source_error(index: &str, doc: u32) -> OpenSearchError {
    OpenSearchError::query_shard_failure(
        StatusCode::INTERNAL_SERVER_ERROR,
        index,
        "illegal_state_exception",
        &format!("cannot read _source for span query on internal document [{doc}]"),
    )
}

/// SpanTerm spans are one position wide. Lucene accumulates each value's
/// token increments, including trailing stop words, and inserts a gap between
/// consecutive non-null values.
fn span_accepted_frequency(
    source: &Value,
    mapping: &IndexMapping,
    field: &str,
    term: &str,
    end: u32,
) -> u64 {
    if end == 0 || term.is_empty() {
        return 0;
    }
    fn count_reading(
        source: &Value,
        mapping: &IndexMapping,
        source_field: &str,
        analyzer: &surch_index::mapping::ResolvedAnalyzer,
        term: &str,
        end: u32,
    ) -> u64 {
        let Some(value) = source.get(source_field) else {
            return 0;
        };
        let mut position = -1_i64;
        let mut count = 0;
        for value in crate::state::scalar_values(value, mapping, source_field) {
            if position >= i64::from(end) - 1 {
                break;
            }
            let (tokens, final_position_increment) =
                analyzer.tokens_with_final_position_increment(&value);
            for token in tokens {
                position += i64::from(token.position_increment);
                if position >= i64::from(end) {
                    return count;
                }
                count += u64::from(token.term == term);
            }
            position += i64::from(final_position_increment) + 100;
        }
        count
    }
    let mut count = 0;
    let readings = subfield_readings(mapping, field);
    let read_literal = readings.is_empty() || mapping.field(field).is_some();
    for (parent, sub) in readings {
        let analyzer = sub.index_analyzer(mapping.analysis());
        count += count_reading(source, mapping, parent, &analyzer, term, end);
    }
    if read_literal {
        count += count_reading(
            source,
            mapping,
            field,
            &mapping.index_analyzer(field),
            term,
            end,
        );
    }
    count
}

fn field_matches_with_mapping(
    source: &Value,
    field: &str,
    query: &str,
    operator: MatchOperator,
    mapping: &IndexMapping,
) -> bool {
    // L2: the query is analysed with the field's ES search analysis
    // (`search_analyzer`, custom chain, keyword normalizer, `standard`).
    let query_tokens = mapping.search_terms(field, query);
    if query_tokens.is_empty() {
        return false;
    }
    let field_tokens = field_tokens_for_source(source, field, mapping);
    if field_tokens.is_empty() {
        return false;
    }
    tokens_match(&query_tokens, &field_tokens, operator)
}

fn field_matches(source: &Value, field: &str, query: &str, operator: MatchOperator) -> bool {
    let query_tokens = tokenize_for_search(query);
    if query_tokens.is_empty() {
        return false;
    }
    let Some(text) = field_text(source, field) else {
        return false;
    };
    let field_tokens = tokenize_for_search(&text);
    if field_tokens.is_empty() {
        return false;
    }
    tokens_match(&query_tokens, &field_tokens, operator)
}

fn tokens_match(query_tokens: &[String], field_tokens: &[String], operator: MatchOperator) -> bool {
    match operator {
        MatchOperator::Or => query_tokens
            .iter()
            .any(|token| field_tokens.iter().any(|field_token| field_token == token)),
        MatchOperator::And => query_tokens
            .iter()
            .all(|token| field_tokens.iter().any(|field_token| field_token == token)),
    }
}

fn match_phrase_field_matches_with_mapping(
    source: &Value,
    field: &str,
    query: &str,
    mapping: &IndexMapping,
) -> bool {
    let query_tokens = mapping.search_terms(field, query);
    if query_tokens.is_empty() {
        return false;
    }

    let field_tokens = field_tokens_for_source(source, field, mapping);
    field_tokens
        .windows(query_tokens.len())
        .any(|field_window| field_window == query_tokens.as_slice())
}

fn term_field_matches_with_mapping(
    source: &Value,
    field: &str,
    query: &str,
    mapping: &IndexMapping,
) -> bool {
    // Unified term guard (`state::accepted_term_token`): a raw empty
    // query never matches; a raw non-empty query normalizing to `""`
    // matches the synthesized empty term of `field_tokens_for_source`.
    let Some(query) = crate::state::accepted_term_token(field, query, mapping) else {
        return false;
    };

    field_tokens_for_source(source, field, mapping)
        .iter()
        .any(|field_token| field_token == &query)
}

pub fn multi_match_matches(
    source: &Value,
    fields: &[String],
    query: &str,
    operator: MatchOperator,
) -> bool {
    fields
        .iter()
        .any(|field| field_matches(source, field, query, operator))
}

pub fn multi_match_matches_with_mapping(
    source: &Value,
    fields: &[String],
    query: &str,
    operator: MatchOperator,
    mapping: &IndexMapping,
) -> bool {
    // 3rd cross-review P1-2: `_search` discards the raw empty query
    // before analysis (`candidate_tokens` in state.rs), but this
    // predicate analysed `""` — an exotic normalizer (`^$`→space,
    // trim) turns it into the token `""`, which the synthesized
    // empty-keyword posting of e.g. `{"kw":"x"}` (erased by the same
    // normalizer) then matches, so `_count` returned 1 where
    // `_search` returned 0. The raw-empty guard is shared by both
    // (`_search` source verification and `_count` scoring route
    // through here). A raw non-empty query that *analyses* to `""`
    // (e.g. `" "` under `trim`) still matches, exactly as `_search`
    // finds it through the postings.
    if query.is_empty() {
        return false;
    }
    fields
        .iter()
        .any(|field| field_matches_with_mapping(source, field, query, operator, mapping))
}

pub fn prefix_field_matches(source: &Value, field: &str, prefix: &str) -> bool {
    let prefix = normalize_text(prefix);
    if prefix.is_empty() {
        return false;
    }
    // Review of f803627, F2: ES indexes each scalar of an array as a value
    // of the field, so each is matched (as the prefix postings do);
    // `field_text` alone rejects arrays.
    let texts: Vec<String> = match source.get(field) {
        Some(Value::Array(values)) => values.iter().filter_map(scalar_text).collect(),
        Some(value) => scalar_text(value).into_iter().collect(),
        None => Vec::new(),
    };
    texts.iter().any(|text| {
        tokenize_for_search(text)
            .iter()
            .any(|token| token.starts_with(&prefix))
    })
}

/// The text of a scalar `_source` value, as [`field_text`] reads it.
fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

pub fn wildcard_field_matches(source: &Value, field: &str, pattern: &str) -> bool {
    let pattern = normalize_wildcard_pattern(pattern);
    if pattern.is_empty() {
        return false;
    }
    let pattern_chars: Vec<char> = pattern.chars().collect();
    let Some(text) = field_text(source, field) else {
        return false;
    };
    tokenize_for_search(&text).iter().any(|token| {
        let token_chars: Vec<char> = token.chars().collect();
        wildcard_pattern_matches(&pattern_chars, &token_chars)
    })
}

fn normalize_wildcard_pattern(pattern: &str) -> String {
    pattern
        .chars()
        .flat_map(char::to_lowercase)
        .map(|character| match character {
            '*' | '?' => character,
            other => fold_search_char(other),
        })
        .collect()
}

fn wildcard_pattern_matches(pattern: &[char], text: &[char]) -> bool {
    let mut pi = 0;
    let mut ti = 0;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0;

    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }

    pi >= pattern.len()
}

pub fn exists_field_matches(source: &Value, field: &str, mapping: &IndexMapping) -> bool {
    // A multi-field sub-field (`NAME.keyword`) is not a `_source` key: it
    // exists when its parent's value does and the sub-field indexes it.
    let (value, field_mapping) = match source.get(field) {
        Some(value) => (Some(value), mapping.resolve_field(field)),
        None => match field.rsplit_once('.') {
            Some((parent, _)) => match mapping.resolve_field(field) {
                Some(sub) if mapping.field(parent).is_some() => (source.get(parent), Some(sub)),
                _ => (None, None),
            },
            None => (None, None),
        },
    };
    if field_mapping.is_some_and(|m| m.field_type.is_integer()) {
        return value.is_some_and(integer_value_exists);
    }
    // ES 8.6.1 `exists` docs: a keyword value longer than `ignore_above` is
    // not indexed, so it does not make the field exist
    // (`KeywordFieldMapper.java:988`).
    let indexed = |text: &str| field_mapping.is_none_or(|m| !m.ignores_value(text));
    match value {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.is_empty() && indexed(text),
        Some(Value::Array(items)) => items.iter().any(|item| match item {
            Value::Null => false,
            Value::String(text) => indexed(text),
            _ => true,
        }),
        Some(_) => true,
    }
}

fn integer_value_exists(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => items.iter().any(integer_value_exists),
        _ => true,
    }
}

/// MVP L1b: term-level plan of a `range` clause on a mapped `text`,
/// `keyword` or numeric field — the ES semantics for that field type, run
/// identically over the term dictionary (candidate resolution) and over the
/// `_source` value's index-time tokens (`range_field_matches`), so the
/// postings candidate set is the EXACT match set.
///
/// - `text`: Lucene `TermRangeQuery` over the analysed terms, bounds taken
///   verbatim (ES `TextFieldType` does not analyse range bounds); a numeric
///   bound is compared as its decimal text.
/// - `keyword`: same, bounds passed through the field's index-time chain
///   (ES normalises keyword range bounds with the field normalizer).
/// - numeric (`byte`/`short`/`integer`/`long`/`float`/`double`): numeric
///   comparison of each term parsed as `f64`; a non-numeric bound matches no
///   document (ES rejects it with HTTP 400).
///
/// `date`, `boolean`, geo and unmapped fields return `None` (legacy
/// `_source` comparison, no postings path).
#[derive(Debug)]
enum RangeTermPlan {
    Bytes {
        lower: std::ops::Bound<Vec<u8>>,
        upper: std::ops::Bound<Vec<u8>>,
    },
    Numeric {
        lower: std::ops::Bound<f64>,
        upper: std::ops::Bound<f64>,
    },
    Nothing,
}

fn range_term_plan(
    mapping: &IndexMapping,
    field: &str,
    bounds: &RangeBounds,
) -> Option<RangeTermPlan> {
    use std::ops::Bound;
    let field_mapping = mapping.resolve_field(field)?;
    match field_mapping.field_type {
        FieldType::Text | FieldType::Keyword => {
            let keyword = field_mapping.field_type == FieldType::Keyword;
            let encode = |value: &RangeValue| -> Vec<u8> {
                let text = match value {
                    RangeValue::Text(text) => text.clone(),
                    RangeValue::Number(number) => range_number_text(*number),
                };
                if keyword {
                    let mut tokens = index_terms_for_value(mapping, field, &text);
                    if tokens.len() == 1 {
                        return tokens.remove(0).into_bytes();
                    }
                }
                text.into_bytes()
            };
            let lower = tighter_lower(
                bounds.gt.as_ref().map(|v| Bound::Excluded(encode(v))),
                bounds.gte.as_ref().map(|v| Bound::Included(encode(v))),
            );
            let upper = tighter_upper(
                bounds.lt.as_ref().map(|v| Bound::Excluded(encode(v))),
                bounds.lte.as_ref().map(|v| Bound::Included(encode(v))),
            );
            Some(RangeTermPlan::Bytes { lower, upper })
        }
        FieldType::Integer
        | FieldType::Long
        | FieldType::Short
        | FieldType::Byte
        | FieldType::Float
        | FieldType::Double => {
            let number = |value: &RangeValue| -> Option<f64> {
                match value {
                    RangeValue::Number(number) => Some(*number),
                    RangeValue::Text(text) => text.trim().parse::<f64>().ok(),
                }
            };
            // `Err(())`: the bound is given but is not a number.
            let parse = |bound: &Option<RangeValue>| -> Result<Option<f64>, ()> {
                match bound {
                    None => Ok(None),
                    Some(value) => number(value).map(Some).ok_or(()),
                }
            };
            let (Ok(gt), Ok(gte), Ok(lt), Ok(lte)) = (
                parse(&bounds.gt),
                parse(&bounds.gte),
                parse(&bounds.lt),
                parse(&bounds.lte),
            ) else {
                return Some(RangeTermPlan::Nothing);
            };
            let lower = tighter_lower(gt.map(Bound::Excluded), gte.map(Bound::Included));
            let upper = tighter_upper(lt.map(Bound::Excluded), lte.map(Bound::Included));
            Some(RangeTermPlan::Numeric { lower, upper })
        }
        _ => None,
    }
}

/// A numeric `range` bound on a string field, as the decimal text Java's
/// `toString` gives the parsed JSON number (`19800101`, `1.5`).
fn range_number_text(number: f64) -> String {
    if number.fract() == 0.0 && number.abs() < 1e15 {
        format!("{}", number as i64)
    } else {
        format!("{number}")
    }
}

/// The tighter of a `gt` / `gte` pair (both given: their intersection).
fn tighter_lower<T: PartialOrd>(
    gt: Option<std::ops::Bound<T>>,
    gte: Option<std::ops::Bound<T>>,
) -> std::ops::Bound<T> {
    use std::ops::Bound;
    match (gt, gte) {
        (Some(Bound::Excluded(a)), Some(Bound::Included(b))) => {
            if b > a {
                Bound::Included(b)
            } else {
                Bound::Excluded(a)
            }
        }
        (Some(bound), None) | (None, Some(bound)) => bound,
        _ => Bound::Unbounded,
    }
}

/// The tighter of a `lt` / `lte` pair (both given: their intersection).
fn tighter_upper<T: PartialOrd>(
    lt: Option<std::ops::Bound<T>>,
    lte: Option<std::ops::Bound<T>>,
) -> std::ops::Bound<T> {
    use std::ops::Bound;
    match (lt, lte) {
        (Some(Bound::Excluded(a)), Some(Bound::Included(b))) => {
            if b < a {
                Bound::Included(b)
            } else {
                Bound::Excluded(a)
            }
        }
        (Some(bound), None) | (None, Some(bound)) => bound,
        _ => Bound::Unbounded,
    }
}

impl RangeTermPlan {
    /// Byte bounds handed to the FST walk (numeric plans walk the whole
    /// field dictionary and filter each parsed term).
    fn fst_bounds(&self) -> (std::ops::Bound<&[u8]>, std::ops::Bound<&[u8]>) {
        use std::ops::Bound;
        match self {
            RangeTermPlan::Bytes { lower, upper } => (
                lower.as_ref().map(Vec::as_slice),
                upper.as_ref().map(Vec::as_slice),
            ),
            RangeTermPlan::Numeric { .. } | RangeTermPlan::Nothing => {
                (Bound::Unbounded, Bound::Unbounded)
            }
        }
    }

    fn accepts(&self, term: &str) -> bool {
        match self {
            RangeTermPlan::Bytes { lower, upper } => in_bound_range(
                term.as_bytes(),
                lower.as_ref().map(Vec::as_slice),
                upper.as_ref().map(Vec::as_slice),
            ),
            RangeTermPlan::Numeric { lower, upper } => term
                .trim()
                .parse::<f64>()
                .is_ok_and(|value| in_bound_range(&value, lower.as_ref(), upper.as_ref())),
            RangeTermPlan::Nothing => false,
        }
    }
}

fn in_bound_range<T: PartialOrd + ?Sized>(
    value: &T,
    lower: std::ops::Bound<&T>,
    upper: std::ops::Bound<&T>,
) -> bool {
    use std::ops::Bound;
    let above = match lower {
        Bound::Included(bound) => value >= bound,
        Bound::Excluded(bound) => value > bound,
        Bound::Unbounded => true,
    };
    let below = match upper {
        Bound::Included(bound) => value <= bound,
        Bound::Excluded(bound) => value < bound,
        Bound::Unbounded => true,
    };
    above && below
}

/// The index-time terms of `value` for `field`, mirroring the indexer
/// (`IndexMapping::index_terms`: a derived sub-field `parent.sub` uses its
/// own chain, any other field its mapped analysis).
fn index_terms_for_value(mapping: &IndexMapping, field: &str, value: &str) -> Vec<String> {
    mapping.index_terms(field, value)
}

/// Every sub-field reading of `field`: the `(parent, sub-mapping)`
/// pairs where a declared parent field carries a sub-field whose
/// write path `{parent}.{sub}` is exactly `field`. A sub-field NAME
/// may itself contain dots (`p` with sub-field `a.raw` writes under
/// `p.a.raw`), so every dot of `field` is tried as the split point —
/// the mirror of the indexer's `format!("{field}.{sub_name}")`
/// fan-out (`analyze_document`). Splitting at the last dot only
/// missed every dotted sub-field name (6th cross-review P1-1).
fn subfield_readings<'m, 'f>(
    mapping: &'m IndexMapping,
    field: &'f str,
) -> Vec<(&'f str, &'m FieldMapping)> {
    let mut readings = Vec::new();
    for (index, _) in field.match_indices('.') {
        let (parent, sub) = field.split_at(index);
        let sub = &sub[1..];
        if let Some(sub_mapping) = mapping
            .field(parent)
            .and_then(|parent| parent.subfields().find(|(name, _)| *name == sub))
            .map(|(_, sub_mapping)| sub_mapping)
        {
            readings.push((parent, sub_mapping));
        }
    }
    readings
}

/// Every index-time term of `field` for `source`, over all scalar values
/// (arrays flattened, each value analysed on its own as the indexer does)
/// — what the postings of that document hold for the field. A sub-field
/// reads its parent's value.
///
/// Resolution mirrors the indexer (`analyze_document`/
/// `subfield_terms` in `document_index.rs`): the fan-out of a parent
/// field writes each declared sub-field under the path
/// `parent.sub` with the SUB-FIELD's own chain and never consults a
/// literal top-level field of the same dotted name, while a literal
/// field is written from its own `_source` key with its own chain.
/// When the mapping declares both — a literal `p.raw` beside `p` with
/// a `raw` sub-field — the postings of `p.raw` hold the union of the
/// two writings, so the predicate evaluates both readings (sub-field
/// first, then literal). The previous literal-first resolution
/// (`resolve_field`, `source_path`) read only the literal key and
/// missed every parent-keyed document (`_search=1`, `_count=0` on
/// `{"p":[[{}]]}` under an erasing sub-field normalizer).
fn index_terms_for_source(source: &Value, field: &str, mapping: &IndexMapping) -> Vec<String> {
    // P1-2 (6th cross-review of 710c89b): a document the analysis
    // refuses wholesale — an indexed field name that trims empty,
    // `analyze_document`'s `EmptyFieldName` pre-check — carries NO
    // posting on any field, however its retained `_source` reads.
    // Synthesizing terms for it here counted it in `_count` where
    // `_search` (postings) never finds it. Mirror the refusal: the
    // exact `indexed_fields_for_document` field list the indexer
    // checks (a null-valued empty key yields no indexed field and
    // does not trigger it), consulted only when a suspicious
    // top-level key is present at all.
    if source
        .as_object()
        .is_some_and(|object| object.keys().any(|name| name.trim().is_empty()))
        && crate::state::indexed_fields_for_document(source, mapping)
            .iter()
            .any(|(name, _)| name.trim().is_empty())
    {
        return Vec::new();
    }
    // Mirror the indexer's `scalar_values` (`state.rs`): an object on
    // a mapped field is indexed under its JSON serialization, so the
    // predicate must analyse that same serialized form — not drop
    // the value. Discarding it made `_count` miss documents
    // `_search` found whenever the serialized form synthesized the
    // `""` keyword term below (4th cross-review P1-2: `{"kw":{}}`
    // under a normalizer erasing `"{}"`). Unmapped objects and nulls
    // stay dropped, exactly as the indexer drops them.
    // Lot 3 bound (ES 8.6.1 oracle 5/0/3, `.remote/es86-
    // object-term-oracle-2712.md`): cde2252 extended the serialization
    // to a field whose resolved mapping type IS `object`. ES indexes
    // no term for the whole object on such a field (only its
    // sub-fields exist), so a `term` on the field itself matches no
    // document. Fix2 P1-2 (relecture codex 2712): the gate is the
    // resolved type of the TARGET field — `resolve_field` privileges
    // the literal key, so a literal `object` masking a same-named
    // multi-field suppresses even the parent contribution — and it
    // drops every stored shape (object, scalar, array), not only
    // object serialization. A non-object target keeps the cde2252
    // serialization (l1c `kw:{}` cases unchanged).
    if mapping
        .resolve_field(field)
        .is_some_and(|resolved| resolved.field_type == FieldType::Object)
    {
        return Vec::new();
    }
    fn scalars(value: &Value, mapped: bool, out: &mut Vec<String>) {
        match value {
            Value::String(text) => out.push(text.clone()),
            Value::Number(number) => out.push(number.to_string()),
            Value::Bool(flag) => out.push(flag.to_string()),
            Value::Array(items) => items.iter().for_each(|item| scalars(item, mapped, out)),
            Value::Object(object) if mapped => {
                if let Ok(encoded) = serde_json::to_string(object) {
                    out.push(encoded);
                }
            }
            Value::Object(_) | Value::Null => {}
        }
    }
    // One `_source` reading of `field`: scalars under `key` (objects
    // serialized iff `mapped` — mapped and not object-typed, see the
    // lot 3 bound above), each analysed with its own chain.
    fn terms_for_reading(
        source: &Value,
        key: &str,
        mapped: bool,
        keyword: bool,
        ignores: &dyn Fn(&str) -> bool,
        analyze: &dyn Fn(&str) -> Vec<String>,
    ) -> Vec<String> {
        let mut values = Vec::new();
        if let Some(value) = source.get(key) {
            scalars(value, mapped, &mut values);
        }
        let mut terms = Vec::new();
        for value in &values {
            let value_terms = analyze(value);
            if value_terms.is_empty() && !ignores(value) && keyword {
                // Postings completion: the indexer synthesizes the `""` term
                // for a keyword value that analyses to no token (the empty
                // string), while the analyzer itself emits nothing for it —
                // so `index_terms` is empty here. Mirror the synthesis or
                // every `_source` predicate (the `range` of `_count`, the
                // source verifies) misses the document the FST walk finds.
                // `mapping.index_terms` stays untouched, so the range-ordinal
                // certificate keeps refusing the empty column value.
                terms.push(String::new());
            } else {
                // An empty term produced by tokenization (a `trim` normalizer
                // on `" "` yields `[""]`) is never indexed — the indexer
                // skips it — so it must not survive here either: only the
                // synthesized keyword-empty term above may contribute `""`.
                terms.extend(value_terms.into_iter().filter(|term| !term.is_empty()));
            }
        }
        terms
    }

    let mut terms = Vec::new();

    // Sub-field readings: each `parent.sub` reads the parent key
    // with the sub-field mapping's own chain (`subfield_terms`),
    // regardless of a literal field of the same name. Every split
    // point is tried (`subfield_readings`), so a sub-field whose
    // NAME contains a dot resolves like the indexer writes it.
    let readings = subfield_readings(mapping, field);
    for &(parent, sub_mapping) in &readings {
        // Fix2 P1-3 + Fix3 P1 (relecture fix2): serialization gates on
        // the resolved TARGET field type, never on the parent or the
        // sub-field alone — the early return above already dropped
        // every reading when `resolve_field(field)` (literal key
        // first) is `object`. The indexer fan-out writes
        // `parent.<sub>` for every declared sub-field whatever its
        // type (no object gate), so a sub-field resolved `object`
        // masked by a literal non-object mapping keeps its parent
        // scalar contribution here, exactly as the postings hold it.
        terms.extend(terms_for_reading(
            source,
            parent,
            true,
            sub_mapping.field_type == FieldType::Keyword,
            &|value| sub_mapping.ignores_value(value),
            &|value| {
                if sub_mapping.ignores_value(value) {
                    Vec::new()
                } else {
                    sub_mapping.index_analyzer(mapping.analysis()).terms(value)
                }
            },
        ));
    }

    // Literal/plain reading: the field's own key with its mapped
    // chain. Evaluated when no sub-field reading exists, and also
    // under a name collision, where the postings hold both writings.
    if readings.is_empty() || mapping.field(field).is_some() {
        terms.extend(terms_for_reading(
            source,
            field,
            mapping
                .field(field)
                .is_some_and(|mapped| mapped.field_type != FieldType::Object),
            mapping
                .resolve_field(field)
                .is_some_and(|m| m.field_type == FieldType::Keyword),
            &|value| mapping.ignores_value(field, value),
            &|value| index_terms_for_value(mapping, field, value),
        ));
    }
    terms
}

pub fn range_field_matches(
    source: &Value,
    field: &str,
    bounds: &RangeBounds,
    mapping: &IndexMapping,
) -> bool {
    // MVP L1b: text / keyword / numeric fields follow the term-level ES
    // semantics, exactly as the postings candidate path does.
    if let Some(plan) = range_term_plan(mapping, field, bounds) {
        return index_terms_for_source(source, field, mapping)
            .iter()
            .any(|term| plan.accepts(term));
    }
    source
        .get(field)
        .is_some_and(|value| range_value_matches(value, field, bounds, mapping))
}

/// [`range_field_matches`] on one value of a field without a
/// [`RangeTermPlan`] (`date`, `boolean`, unmapped).
fn range_value_matches(
    field_value: &Value,
    field: &str,
    bounds: &RangeBounds,
    mapping: &IndexMapping,
) -> bool {
    // A7: a `date` field compares in calendar terms — the stored value and
    // each bound are parsed to a `NaiveDate` via the field's `format`, and
    // bounds may be date-math (`now`, `now-1y/d`, …). Falls back to the
    // lexicographic/numeric comparison when the value can't be parsed as a
    // date (keeps the lex-sortable yyyyMMdd path working for any odd input).
    if mapping
        .resolve_field(field)
        .map(|fm| fm.field_type == FieldType::Date)
        .unwrap_or(false)
    {
        let format = mapping
            .resolve_field(field)
            .and_then(|fm| fm.date_format().map(str::to_owned))
            .unwrap_or_else(|| "yyyyMMdd".to_owned());
        if let Some(value_date) = field_value
            .as_str()
            .and_then(|text| parse_date_value(text, &format))
            .or_else(|| {
                field_value
                    .as_i64()
                    .and_then(|n| parse_date_value(&n.to_string(), &format))
            })
        {
            return date_in_bounds(value_date, bounds, &format);
        }
    }
    if let Some(number) = field_value.as_f64() {
        return numeric_in_bounds(number, bounds);
    }
    if let Some(text) = field_value.as_str() {
        return text_in_bounds(text, bounds);
    }
    false
}

/// Parses a text or numeric `range` bound to a [`NaiveDate`] with the
/// field `format` (`now` is date math; a number is read as its decimal
/// text). Used when no bound selects ES's epoch reading.
fn range_value_to_date(value: &RangeValue, format: &str) -> Option<NaiveDate> {
    match value {
        RangeValue::Number(n) => parse_date_value(&(*n as i64).to_string(), format),
        RangeValue::Text(s) => parse_date_value(s, format),
    }
}

/// ES 8.6.1 `DateFieldType.rangeQuery`: when a bound is a JSON number and
/// the query gives no `format`, BOTH bounds are parsed with
/// `epoch_millis` (es-oracle pass 6: `gte: 19320101` is
/// 1970-01-01T05:22, not 1932).
fn range_bounds_are_epoch_millis(bounds: &RangeBounds) -> bool {
    bounds.format.is_none()
        && [&bounds.gt, &bounds.gte, &bounds.lt, &bounds.lte]
            .into_iter()
            .flatten()
            .any(|bound| matches!(bound, RangeValue::Number(_)))
}

/// The text ES parses for bound `slot` (`gt`, `gte`, `lt`, `lte`): a
/// text bound as given, a number as Java prints it.
fn range_bound_text<'a>(
    bounds: &'a RangeBounds,
    slot: usize,
    value: &'a RangeValue,
) -> std::borrow::Cow<'a, str> {
    match value {
        RangeValue::Text(text) => text.as_str().into(),
        RangeValue::Number(number) => bounds
            .number_texts
            .as_ref()
            .and_then(|texts| texts[slot].as_deref())
            .map_or_else(|| format!("{number}").into(), Into::into),
    }
}

/// ES 8.6.1 `dateRangeQuery` under the `epoch_millis` parser: the
/// inclusive millisecond interval `[l, u]` (`gt` parses rounding up then
/// adds 1, `lt` subtracts 1, `lte` rounds up; both of a pair: the
/// tighter). `None` when a bound does not parse (ES refuses the request).
/// A date-math bound (`now`, `||`) is read at day granularity.
fn epoch_millis_interval(bounds: &RangeBounds, format: &str) -> Option<(i64, i64)> {
    let parse = |slot: usize, value: &RangeValue, round_up: bool| -> Option<i64> {
        let text = range_bound_text(bounds, slot, value);
        if text.trim_start().starts_with("now") || text.contains("||") {
            let day = parse_date_value(&text, format)?;
            let epoch = NaiveDate::from_ymd_opt(1970, 1, 1)?;
            return (day - epoch).num_days().checked_mul(MILLIS_PER_DAY);
        }
        crate::es_json::parse_epoch_millis(&text, round_up)
    };
    // `gt: Long.MAX_VALUE` (`lt: Long.MIN_VALUE`) matches nothing: ES
    // rewrites it to no document before `++l` can wrap (es-oracle pass 6,
    // `valid_range_gt_long_max`: 0 hits).
    let mut lower = i64::MIN;
    let mut upper = i64::MAX;
    if let Some(value) = &bounds.gt {
        lower = parse(0, value, true)?.checked_add(1)?;
    }
    if let Some(value) = &bounds.gte {
        lower = parse(1, value, false)?;
    }
    if let Some(value) = &bounds.lt {
        upper = parse(2, value, false)?.checked_sub(1)?;
    }
    if let Some(value) = &bounds.lte {
        upper = parse(3, value, true)?;
    }
    Some((lower, upper))
}

/// Inclusive/exclusive `date` comparison. Text bounds compare at day
/// granularity; under ES's epoch reading ([`range_bounds_are_epoch_millis`])
/// the value's midnight compares with whole milliseconds.
fn date_in_bounds(value: NaiveDate, bounds: &RangeBounds, format: &str) -> bool {
    if range_bounds_are_epoch_millis(bounds) {
        let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).expect("valid date");
        let Some(value_ms) = (value - epoch).num_days().checked_mul(MILLIS_PER_DAY) else {
            return false;
        };
        return epoch_millis_interval(bounds, format)
            .is_some_and(|(lower, upper)| (lower..=upper).contains(&value_ms));
    }
    if let Some(b) = &bounds.gt {
        match range_value_to_date(b, format) {
            Some(d) if value <= d => return false,
            None => return false,
            _ => {}
        }
    }
    if let Some(b) = &bounds.gte {
        match range_value_to_date(b, format) {
            Some(d) if value < d => return false,
            None => return false,
            _ => {}
        }
    }
    if let Some(b) = &bounds.lt {
        match range_value_to_date(b, format) {
            Some(d) if value >= d => return false,
            None => return false,
            _ => {}
        }
    }
    if let Some(b) = &bounds.lte {
        match range_value_to_date(b, format) {
            Some(d) if value > d => return false,
            None => return false,
            _ => {}
        }
    }
    true
}

/// Parses a stored/bound date string per `format`. Supports `epoch_millis`,
/// `epoch_second`, the default `yyyyMMdd`, and date-math (`now…`). The
/// `format` may be a `||`-separated list (ES); the first token is used.
fn parse_date_value(text: &str, format: &str) -> Option<NaiveDate> {
    let text = text.trim();
    if text.starts_with("now") {
        return parse_date_math(text, Utc::now().date_naive());
    }
    let fmt = format.split("||").next().unwrap_or(format).trim();
    match fmt {
        "epoch_millis" => chrono::DateTime::from_timestamp_millis(text.parse::<i64>().ok()?)
            .map(|dt| dt.date_naive()),
        "epoch_second" => {
            chrono::DateTime::from_timestamp(text.parse::<i64>().ok()?, 0).map(|dt| dt.date_naive())
        }
        _ => NaiveDate::parse_from_str(text, "%Y%m%d").ok(),
    }
}

/// Evaluates an ES date-math expression at day granularity: `now`, with an
/// optional single `(+|-)N(y|M|w|d)` offset and an optional `/d` day
/// rounding (a no-op here since we already work in days).
fn parse_date_math(expr: &str, anchor: NaiveDate) -> Option<NaiveDate> {
    let rest = expr.strip_prefix("now")?;
    let ops = rest.split('/').next().unwrap_or("").trim();
    if ops.is_empty() {
        return Some(anchor);
    }
    let (sign, body) = match ops.split_at(1) {
        ("+", b) => (1_i64, b),
        ("-", b) => (-1_i64, b),
        _ => return None,
    };
    let (num_str, unit) = body.split_at(body.len().checked_sub(1)?);
    let n: i64 = num_str.parse().ok()?;
    let magnitude = sign * n;
    match unit {
        "d" => anchor.checked_add_signed(Duration::days(magnitude)),
        "w" => anchor.checked_add_signed(Duration::weeks(magnitude)),
        "M" => {
            if magnitude >= 0 {
                anchor.checked_add_months(Months::new(magnitude as u32))
            } else {
                anchor.checked_sub_months(Months::new((-magnitude) as u32))
            }
        }
        "y" => {
            if magnitude >= 0 {
                anchor.checked_add_months(Months::new(12 * magnitude as u32))
            } else {
                anchor.checked_sub_months(Months::new(12 * (-magnitude) as u32))
            }
        }
        _ => None,
    }
}

fn numeric_in_bounds(value: f64, bounds: &RangeBounds) -> bool {
    if let Some(RangeValue::Number(threshold)) = &bounds.gt {
        if value <= *threshold {
            return false;
        }
    }
    if let Some(RangeValue::Number(threshold)) = &bounds.gte {
        if value < *threshold {
            return false;
        }
    }
    if let Some(RangeValue::Number(threshold)) = &bounds.lt {
        if value >= *threshold {
            return false;
        }
    }
    if let Some(RangeValue::Number(threshold)) = &bounds.lte {
        if value > *threshold {
            return false;
        }
    }
    true
}

fn text_in_bounds(value: &str, bounds: &RangeBounds) -> bool {
    if let Some(RangeValue::Text(threshold)) = &bounds.gt {
        if value <= threshold.as_str() {
            return false;
        }
    }
    if let Some(RangeValue::Text(threshold)) = &bounds.gte {
        if value < threshold.as_str() {
            return false;
        }
    }
    if let Some(RangeValue::Text(threshold)) = &bounds.lt {
        if value >= threshold.as_str() {
            return false;
        }
    }
    if let Some(RangeValue::Text(threshold)) = &bounds.lte {
        if value > threshold.as_str() {
            return false;
        }
    }
    true
}

/// Evaluate the edit budget alone when no dictionary is available.
/// Scoring function filters always use the bounded rewrite instead.
fn fuzzy_field_matches(
    source: &Value,
    field: &str,
    query: &str,
    config: FuzzyQueryConfig,
    operator: MatchOperator,
    mapping: &IndexMapping,
) -> bool {
    let query_tokens = mapping.search_terms(field, query);
    if query_tokens.is_empty() {
        return false;
    }
    let field_tokens = field_tokens_for_source(source, field, mapping);
    if field_tokens.is_empty() {
        return false;
    }
    let token_matches = |query_token: &String| {
        let Ok(plan) = fuzzy_token_plan(query_token, config.fuzziness, config.prefix_length) else {
            return false;
        };
        field_tokens.iter().any(|field_token| {
            if plan.max_edits == 0 {
                return field_token == query_token;
            }
            let prefix_ok = query_token
                .chars()
                .zip(field_token.chars())
                .take(plan.prefix_chars)
                .filter(|(left, right)| left == right)
                .count()
                == plan.prefix_chars;
            prefix_ok
                && bounded_damerau_levenshtein(
                    query_token,
                    field_token,
                    plan.max_edits,
                    config.transpositions,
                )
                .is_ok_and(|distance| distance.is_some())
        })
    };
    match operator {
        MatchOperator::Or => query_tokens.iter().any(token_matches),
        MatchOperator::And => query_tokens.iter().all(token_matches),
    }
}

fn fuzzy_token_matches(query: &str, candidate: &str, fuzziness: Fuzziness) -> bool {
    let Ok(max_edits) = edits_for_term_len(fuzziness, query.chars().count()) else {
        return false;
    };

    bounded_damerau_levenshtein(query, candidate, max_edits, true)
        .map(|distance| distance.is_some())
        .unwrap_or(false)
}

fn field_text(source: &Value, field: &str) -> Option<String> {
    scalar_text(source.get(field)?)
}

fn sort_scored_documents(
    documents: &mut [ScoredDocument],
    clauses: &[SortClause],
    scoring_enabled: bool,
    mapping: Option<&IndexMapping>,
    subfield_projections: &SubfieldProjections,
) {
    if clauses.is_empty() {
        if scoring_enabled {
            documents.sort_by(|left, right| {
                right
                    .score
                    .partial_cmp(&left.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        return;
    }

    // A10 phase 2: pre-resolve, for each sort clause, the sub-field
    // normalizer (if any) so we apply it once per comparison instead of
    // looking it up on every doc-pair. matchID's `NOM.raw` →
    // `{ type: keyword, normalizer: norm }` shape lands here. This is now
    // only used as the read-time fallback for sub-fields that did NOT get
    // a write-time stored projection — when A10 storage is present (the
    // common matchID path), `compare_sort_clause` reads the pre-analysed
    // value directly and never touches the normalizer.
    let normalizers: Vec<_> = clauses
        .iter()
        .map(|clause| {
            (
                mapping.and_then(|m| keyword_normalizer(m, &clause.field)),
                mapping.and_then(|m| keyword_ignore_above(m, &clause.field)),
                mapped_integer_type(mapping, &clause.field),
            )
        })
        .collect();

    documents.sort_by(|left, right| {
        for (clause, (normalizer, ignore_above, integer_type)) in clauses.iter().zip(&normalizers) {
            let ordering = compare_sort_clause(
                left,
                right,
                clause,
                normalizer.as_ref(),
                *ignore_above,
                *integer_type,
                subfield_projections,
            );
            if ordering != std::cmp::Ordering::Equal {
                return ordering;
            }
        }
        std::cmp::Ordering::Equal
    });
}

fn compare_sort_clause(
    left: &ScoredDocument,
    right: &ScoredDocument,
    clause: &SortClause,
    normalizer: Option<&ResolvedAnalyzer>,
    ignore_above: Option<i32>,
    integer_type: Option<FieldType>,
    subfield_projections: &SubfieldProjections,
) -> std::cmp::Ordering {
    if clause.field == "_score" {
        return compare_score(left.score, right.score, clause.order);
    }
    if let Some(kind) = integer_type {
        let left = integer_sort_key(&left.doc.source, &clause.field, kind, clause);
        let right = integer_sort_key(&right.doc.source, &clause.field, kind, clause);
        return compare_sort_position(left.as_ref(), right.as_ref(), clause);
    }

    // A10 → A12 (Phase 4): when the sort field is a write-time stored
    // sub-field (`NOM.raw`/`.norm`), compare the analysed value the
    // fan-out projected at index time — already lowercased/asciifolded
    // for a keyword + `normalizer` sub-field. No `_source` scan, no
    // read-time normalisation: the stored projection IS the ES-faithful
    // sort key. A document missing the projection (parent field absent)
    // sorts last, same as a missing `_source` value.
    if subfield_projections.is_stored_subfield(&clause.field) {
        let left_value = subfield_projections.value(&clause.field, &left.doc.id);
        let right_value = subfield_projections.value(&clause.field, &right.doc.id);
        return compare_sort_position(left_value.as_ref(), right_value.as_ref(), clause);
    }

    let left_value = lookup_sort_value(&left.doc.source, &clause.field);
    let right_value = lookup_sort_value(&right.doc.source, &clause.field);
    // A keyword value above `ignore_above` has no doc value: the document
    // sorts as missing.
    let kept = ignore_above.map(|limit| {
        (
            left_value.and_then(|value| drop_ignored_values(value, limit)),
            right_value.and_then(|value| drop_ignored_values(value, limit)),
        )
    });
    let (left_value, right_value) = match &kept {
        Some((left_kept, right_kept)) => (left_kept.as_ref(), right_kept.as_ref()),
        None => (left_value, right_value),
    };
    // A10 phase 2 fallback: when the sub-field declares a `normalizer`
    // but has no write-time stored projection (e.g. an index without an
    // explicit multi-field mapping), apply the normalizer to the parent's
    // stored value at read time so matchID still gets the
    // lowercase/asciifold ordering it expects on `NOM.raw`.
    let (left_norm, right_norm) = match normalizer {
        Some(name) => (
            left_value.map(|v| normalize_sort_value(v, name)),
            right_value.map(|v| normalize_sort_value(v, name)),
        ),
        None => (None, None),
    };
    compare_sort_position(
        left_norm.as_ref().or(left_value),
        right_norm.as_ref().or(right_value),
        clause,
    )
}

/// A10 phase 2: applies a normalizer (`norm` = lowercase + asciifolding)
/// to a stored `_source` value for sort-time comparison only. Non-string
/// values are returned verbatim so numeric/bool sub-fields keep their
/// native ordering.
fn normalize_sort_value(value: &Value, analyzer: &ResolvedAnalyzer) -> Value {
    match value {
        Value::String(text) => {
            let normalized = analyzer.first_term(text);
            Value::String(normalized)
        }
        other => other.clone(),
    }
}

/// Resolve a sort field against the stored `_source` map, with a fallback
/// for ES multi-field sub-fields like `NOM.raw` or `DATE_NAISSANCE.norm`.
/// matchID emits these because their mapping declares
/// `NOM: { type: text, fields: { raw: { type: keyword } } }`. A10 phase
/// 2 parses the `fields` block and applies the sub-field's `normalizer`
/// at sort time (see `compare_sort_clause`); write-time fan-out remains
/// pending (gap-analysis A10 "phase 3"), so this alias stays the
/// durable fallback for the stored `_source`.
fn lookup_sort_value<'a>(source: &'a Value, field: &str) -> Option<&'a Value> {
    let object = source.as_object()?;
    if let Some(value) = object.get(field) {
        // An explicit `null` has no doc value: it sorts as a missing value
        // (Elasticsearch), last in both orders, instead of comparing
        // `Equal` to every value (es-oracle pass 5).
        return (!value.is_null()).then_some(value);
    }
    field
        .rsplit_once('.')
        .and_then(|(parent, _)| object.get(parent))
        .filter(|value| !value.is_null())
}

/// The sort key of one document for one clause, as ES's doc values
/// expose it: a multi-valued field reduces to the clause's `mode` (or the
/// per-order default), and `null` is no value at all.
///
/// CPU Lot 3a: the reduction used to live in the keyword-sort path only
/// (an array compared `Equal` to everything on the general path), and the
/// clause's `mode` was not read anywhere.
fn reduce_sort_key(value: &Value, clause: &SortClause) -> Option<Value> {
    let Value::Array(items) = value else {
        return (!value.is_null()).then(|| value.clone());
    };
    let mode = clause
        .mode
        .unwrap_or_else(|| SortMode::default_for(clause.order));
    items
        .iter()
        .filter(|item| !item.is_null())
        .reduce(|best, item| {
            let ordering = compare_clause_values(item, best, clause);
            let better = match mode {
                SortMode::Min => ordering.is_lt(),
                SortMode::Max => ordering.is_gt(),
            };
            if better {
                item
            } else {
                best
            }
        })
        .cloned()
}

fn is_date_target(clause: &SortClause) -> bool {
    matches!(clause.numeric_type.as_deref(), Some("date" | "date_nanos"))
}

fn numeric_date_key(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) if n.is_f64() => n.as_f64().map(|v| v as i64),
        Value::String(s) => s.trim().parse().ok(),
        _ => value.as_i64(),
    }
}

fn compare_clause_values(left: &Value, right: &Value, clause: &SortClause) -> std::cmp::Ordering {
    // Adjacent epoch nanoseconds collapse to the same f64. Compare the
    // actual long keys both during min/max selection and across documents.
    if is_date_target(clause) {
        if let (Some(a), Some(b)) = (numeric_date_key(left), numeric_date_key(right)) {
            return a.cmp(&b);
        }
    }
    if clause.numeric_type.as_deref() != Some("double") {
        if let (Some(left), Some(right)) = (left.as_i64(), right.as_i64()) {
            return left.cmp(&right);
        }
    }
    compare_values(left, right)
}

/// Order two documents for a field clause, honouring the clause's
/// `missing`: `_first` / `_last` keep the absent document on one side
/// whatever the direction, and a custom `missing` value is compared as if
/// the document carried it.
fn compare_sort_position(
    left: Option<&Value>,
    right: Option<&Value>,
    clause: &SortClause,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let order = |base: Ordering| match clause.order {
        SortOrder::Asc => base,
        SortOrder::Desc => base.reverse(),
    };
    // Cast before comparing so distinct fractional values that truncate
    // to the same long let the next clause break the tie.
    let key = |value: &Value| {
        let picked = reduce_sort_key(value, clause)?;
        Some(match clause.numeric_type.as_deref() {
            Some("long") if picked.is_f64() => Value::from(picked.as_f64()? as i64),
            Some("double") if picked.is_number() => Value::from(picked.as_f64()?),
            _ => picked,
        })
    };
    let left = left.and_then(key);
    let right = right.and_then(key);
    match (&clause.missing, &left, &right) {
        // A custom `missing` value is the absent document's key.
        (SortMissing::Value(_), None, None) => Ordering::Equal,
        (SortMissing::Value(missing), None, Some(right)) => {
            order(compare_clause_values(missing, right, clause))
        }
        (SortMissing::Value(missing), Some(left), None) => {
            order(compare_clause_values(left, missing, clause))
        }
        (SortMissing::First, None, Some(_)) => Ordering::Less,
        (SortMissing::First, Some(_), None) => Ordering::Greater,
        (SortMissing::Last, None, Some(_)) => Ordering::Greater,
        (SortMissing::Last, Some(_), None) => Ordering::Less,
        (_, None, None) => Ordering::Equal,
        (_, Some(left), Some(right)) => order(compare_clause_values(left, right, clause)),
    }
}

fn compare_score(left: f64, right: f64, order: SortOrder) -> std::cmp::Ordering {
    let base = left
        .partial_cmp(&right)
        .unwrap_or(std::cmp::Ordering::Equal);
    match order {
        SortOrder::Asc => base,
        SortOrder::Desc => base.reverse(),
    }
}

/// ES `missing` of a numeric / date sort value as reported in `sort`:
/// `_last` is `Long.MAX_VALUE` ascending and `Long.MIN_VALUE` descending
/// (`LongValuesComparatorSource`), `_first` the other way round, and a
/// custom value is printed as itself.
fn missing_sort_value(clause: &SortClause, descending: bool) -> Option<Value> {
    match &clause.missing {
        SortMissing::Value(value) => Some(value.clone()),
        SortMissing::Last if descending => Some(Value::from(i64::MIN)),
        SortMissing::Last => Some(Value::from(i64::MAX)),
        SortMissing::First if descending => Some(Value::from(i64::MAX)),
        SortMissing::First => Some(Value::from(i64::MIN)),
    }
}

/// ES `missing` of a `float` / `double` sort value as reported in `sort`
/// (CPU Lot 3a review P1-4): Jackson writes the non-finite sentinel as a
/// string, `_last` is `"Infinity"` ascending and `"-Infinity"` descending,
/// `_first` the other way round — the float twin of [`missing_sort_value`],
/// which already flips the integer / date sentinel. A custom value is the
/// absent document's key and never reaches this fallback unless it does not
/// parse as a number, which ES refuses for a numeric sort.
fn float_missing_sort_value(clause: &SortClause, descending: bool) -> Value {
    let negative = matches!(clause.missing, SortMissing::First) != descending;
    Value::String(if negative { "-Infinity" } else { "Infinity" }.to_owned())
}

fn compare_values(left: &Value, right: &Value) -> std::cmp::Ordering {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => a
            .as_f64()
            .partial_cmp(&b.as_f64())
            .unwrap_or(std::cmp::Ordering::Equal),
        (Value::String(a), Value::String(b)) => a.cmp(b),
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        _ => std::cmp::Ordering::Equal,
    }
}

/// L2b: one page of hits from the general path. With the default sort
/// (`[]` or `[{"_score":"desc"}]`, which ES `SortBuilder.buildSort`
/// collapses to "no sort") a hit carries its score when `scoring_enabled`;
/// with a field sort ES reports `_score` only when a `_score` clause is
/// part of the sort or the request tracks the scores
/// (`SearchPhaseController.getHits`, SearchPhaseController.java:384-392,
/// 421-428) and every hit carries its `sort` values.
fn paginate_hits(
    request: &SearchRequest,
    documents: &[ScoredDocument],
    scoring_enabled: bool,
    sort_values: Option<&SortValueContext<'_>>,
) -> Vec<Value> {
    let from = usize::try_from(request.from.unwrap_or(0)).unwrap_or(usize::MAX);
    let size = usize::try_from(request.size.unwrap_or(10)).unwrap_or(usize::MAX);
    let show_score = match sort_values {
        // The default score sort keeps main's shape: `_score` only when the
        // request is scored.
        None => scoring_enabled,
        // CPU Lot 3a review (P1-2): the score a hit reports is the one this
        // path computed for that document (`score_documents`, or the
        // constant override of a match-everything query), and `max_score`
        // reads the same page — so a request that reports the score
        // (`track_scores`, a `_score` clause) renders it, whatever the query
        // wrapper: `function_score` scores its inner query, never nothing.
        // Gating on "is the query kind a scoring one" missed every wrapper
        // whose inner clause is constant-score, and rendered `_score: null`
        // beside a numeric `max_score` — a shape ES 7 cannot produce.
        Some(_) => reports_field_sort_score(request),
    };

    documents
        .iter()
        .skip(from)
        .take(size)
        .take_while(Stage::Hydration.continuing())
        .map(|scored| {
            let mut hit = build_hit(
                &scored.doc,
                request.source.as_ref(),
                show_score.then_some(scored.score),
                request.highlight.as_ref(),
                request.query.as_ref(),
            );
            if let Some(context) = sort_values {
                append_sort_values(&mut hit, context.values(scored));
            }
            hit
        })
        .collect()
}

/// L2b: one ES 8.6.1 hit. `SearchHit.toInnerXContent`
/// (SearchHit.java:636-723) writes `_index`, `_id`, then `_score` ALWAYS
/// (`null` when the score is not tracked, l.664-668), the metadata fields,
/// `_source`, `fields`, `highlight` and last the `sort` values (l.716,
/// [`append_sort_values`]). The workspace enables serde_json
/// `preserve_order`, so the insertion order below is the byte order.
fn build_hit(
    document: &StoredDocument,
    filter: Option<&SourceFilter>,
    score: Option<f64>,
    highlight: Option<&HighlightRequest>,
    query: Option<&SearchQuery>,
) -> Value {
    let mut object = serde_json::Map::with_capacity(5);
    object.insert("_index".to_owned(), Value::String(document.index.clone()));
    object.insert("_id".to_owned(), Value::String(document.id.clone()));
    object.insert("_score".to_owned(), score.map_or(Value::Null, Value::from));
    if let Some(source) = apply_source_filter(&document.source, filter) {
        object.insert("_source".to_owned(), source);
    }
    if let Some(highlight) =
        highlight.and_then(|request| build_highlight(&document.source, query, request))
    {
        object.insert("highlight".to_owned(), highlight);
    }
    Value::Object(object)
}

/// L2b: append a hit's `sort` array, after every other key
/// (`SearchSortValues.toXContent` is called after `highlight`,
/// SearchHit.java:716).
fn append_sort_values(hit: &mut Value, values: Vec<Value>) {
    if let Some(object) = hit.as_object_mut() {
        object.insert("sort".to_owned(), Value::Array(values));
    }
}

/// L2b: per-request resolution of the ES `sort` values of a hit
/// (`SearchSortValues`: the raw sort value of each clause, formatted by
/// the field's `DocValueFormat.formatSortValue`).
///
/// - `_score`: the score (a Java `float`).
/// - `keyword`: the doc-values term (normalised), or `null` when missing.
/// - numeric (`integer`, `long`, `short`, `byte`) and `date`: a `long`
///   (epoch millis for a date). A missing value is the `_last` sentinel of
///   the clause: `Long.MAX_VALUE` ascending, `Long.MIN_VALUE` descending
///   (`LongValuesComparatorSource` missing value).
/// - `float` / `double`: the number; a missing one is the clause's sentinel,
///   `"Infinity"` ascending / `"-Infinity"` descending for `_last` and the
///   other way round for `_first` (Jackson writes non-finite doubles as
///   strings).
/// - multi-valued fields: the minimum ascending, the maximum descending
///   (ES default `sort.mode`).
struct SortValueContext<'a> {
    clauses: &'a [SortClause],
    views: Vec<FieldValueView<'a>>,
}

impl<'a> SortValueContext<'a> {
    fn new(
        clauses: &'a [SortClause],
        mapping: Option<&IndexMapping>,
        projections: &'a SubfieldProjections,
    ) -> Self {
        let views = clauses
            .iter()
            .map(|clause| {
                let mut view = FieldValueView::new(&clause.field, mapping, projections);
                // CPU Lot 3a: `unmapped_type` types a clause the index does
                // not map, so its reported sort value is that type's
                // missing value instead of `null`
                // (`FieldSortBuilder.build` resolves the sort on it).
                if view.field_type == Some(FieldType::Date)
                    && (clause.numeric_type.is_some() || clause.format.is_some())
                {
                    view.date_format = mapping
                        .and_then(|m| m.resolve_field(&clause.field))
                        .and_then(|field| field.date_format.clone());
                }
                view.field_type = view
                    .field_type
                    .or_else(|| clause.unmapped_type.as_deref().and_then(unmapped_sort_type));
                view
            })
            .collect();
        Self { clauses, views }
    }

    fn values(&self, scored: &ScoredDocument) -> Vec<Value> {
        self.clauses
            .iter()
            .zip(&self.views)
            .map(|(clause, view)| {
                if clause.field == "_score" {
                    return Value::from(scored.score);
                }
                let picked = match view.field_type.filter(|kind| kind.is_integer()) {
                    Some(kind) if !view.unmapped => {
                        integer_sort_key(&scored.doc.source, &clause.field, kind, clause)
                    }
                    _ => view
                        .value(scored)
                        .and_then(|value| reduce_sort_key(&value, clause)),
                };
                sort_value_for_type(picked, view, clause)
            })
            .collect()
    }
}

/// The reported `sort` value of one keyword clause (CPU Lot 3a review
/// P1-3): the term the `SortedSetSortField` sorted on, or the clause's
/// `missing` — a custom value printed as itself, `_first` / `_last` as no
/// term at all (`null`). Exactly what [`sort_value_for_type`] renders for a
/// keyword clause on the reference path, so the bounded paths cannot report
/// a key the ordering never used.
fn keyword_sort_value(value: Option<&Value>, clause: &SortClause) -> Value {
    match value {
        Some(value) => value.clone(),
        None => match &clause.missing {
            SortMissing::Value(missing) => missing.clone(),
            SortMissing::First | SortMissing::Last => Value::Null,
        },
    }
}

// Unlike histogram buckets, explicitly formatted sort values keep the
// time of day. A mapping without a format uses the ES default here.
fn sort_date_millis(value: &Value, field_format: &str) -> Option<i64> {
    if let Some(ms) = value.as_i64() {
        return Some(ms);
    }
    let text = value.as_str()?.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(dt.timestamp_millis());
    }
    field_format
        .split("||")
        .find_map(|format| match format {
            "epoch_millis" => crate::es_json::parse_epoch_millis(text, false),
            "epoch_second" => text.parse::<i64>().ok()?.checked_mul(1000),
            _ => crate::es_json::parse_es_date_days(text, format)?.checked_mul(MILLIS_PER_DAY),
        })
        .or_else(|| {
            crate::es_json::parse_es_date_days(text, "yyyyMMdd")?.checked_mul(MILLIS_PER_DAY)
        })
}

/// The reported `sort` value of one clause: the type's `DocValueFormat`
/// rendering of `value`, and its `missing` value when the document has
/// none (CPU Lot 3a: `_first` flips the numeric sentinel, a custom
/// `missing` is printed as itself).
fn sort_value_for_type(
    value: Option<Value>,
    view: &FieldValueView<'_>,
    clause: &SortClause,
) -> Value {
    let order = clause.order;
    // A custom `missing` value is the absent document's key, whatever the
    // field type: it is printed as itself.
    let value = value.or_else(|| match &clause.missing {
        SortMissing::Value(missing) => Some(missing.clone()),
        _ => None,
    });
    let long_missing =
        || missing_sort_value(clause, order == SortOrder::Desc).unwrap_or(Value::Null);

    // ES stores unsigned longs shifted by 2^63. The two missing
    // sentinels are unshifted when rendered (DocValueFormat).
    if view.unmapped
        && value.is_none()
        && clause.unmapped_type.as_deref() == Some("unsigned_long")
        && clause.numeric_type.is_none()
    {
        let high = matches!(clause.missing, SortMissing::Last) == (order == SortOrder::Asc);
        return Value::from(if high { u64::MAX } else { 0 });
    }
    let output_type = match (view.field_type, clause.numeric_type.as_deref()) {
        (Some(FieldType::Date), _) | (_, Some("date" | "date_nanos")) => Some(FieldType::Date),
        (_, Some("double")) => Some(FieldType::Double),
        (_, Some("long")) => Some(FieldType::Long),
        (ty, _) => ty,
    };
    match output_type {
        Some(FieldType::Integer | FieldType::Long | FieldType::Short | FieldType::Byte) => value
            .and_then(|v| match v {
                Value::Number(n)
                    if n.is_f64() && clause.numeric_type.as_deref() == Some("long") =>
                {
                    n.as_f64().map(|v| Value::from(v as i64))
                }
                Value::Number(n) => n.as_i64().map(Value::from),
                Value::String(s) => s.trim().parse::<i64>().ok().map(Value::from),
                _ => None,
            })
            .unwrap_or_else(long_missing),
        Some(FieldType::Date) => {
            let key = value.as_ref().and_then(|v| {
                if view.field_type != Some(FieldType::Date) {
                    return numeric_date_key(v);
                }
                if clause.format.is_none() && clause.numeric_type.is_none() {
                    return date_value_epoch_days(v, view.date_format_or_default())?
                        .checked_mul(MILLIS_PER_DAY);
                }
                sort_date_millis(v, view.date_format_or_default())
            });
            let key = key.map(Value::from).unwrap_or_else(long_missing);
            match (&clause.format, key.as_i64()) {
                (Some(format), Some(value)) => Value::String(crate::es_json::format_sort_date(
                    value,
                    clause.numeric_type.as_deref() == Some("date_nanos"),
                    format,
                )),
                (Some(_), None) => Value::Null,
                (None, _) => key,
            }
        }
        Some(FieldType::Float | FieldType::Double) => value
            .and_then(|v| match v {
                Value::Number(n) => n.as_f64().map(Value::from),
                Value::String(s) => s.trim().parse::<f64>().ok().map(Value::from),
                _ => None,
            })
            .unwrap_or_else(|| float_missing_sort_value(clause, order == SortOrder::Desc)),
        _ => value.unwrap_or(Value::Null),
    }
}

fn build_highlight(
    source: &Value,
    query: Option<&SearchQuery>,
    request: &HighlightRequest,
) -> Option<Value> {
    let query = query?;
    let mut highlighted_fields = serde_json::Map::new();

    for field in &request.fields {
        let Some(text) = field_text(source, field) else {
            continue;
        };
        let Some(fragment) = highlight_field_fragments(&text, query, field, request) else {
            continue;
        };
        highlighted_fields.insert(field.clone(), json!(fragment));
    }

    if highlighted_fields.is_empty() {
        None
    } else {
        Some(Value::Object(highlighted_fields))
    }
}

fn highlight_field_fragments(
    text: &str,
    query: &SearchQuery,
    field: &str,
    request: &HighlightRequest,
) -> Option<Vec<String>> {
    let spans = highlight_spans_for_query(text, query, field);
    if spans.is_empty() {
        return None;
    }

    if request.fragment_size.is_none() && request.number_of_fragments.is_none() {
        return Some(vec![render_highlight_fragment(
            text,
            &spans,
            &request.pre_tag,
            &request.post_tag,
        )]);
    }

    let fragment_size = request
        .fragment_size
        .unwrap_or(DEFAULT_HIGHLIGHT_FRAGMENT_SIZE);
    let number_of_fragments = request
        .number_of_fragments
        .unwrap_or(DEFAULT_HIGHLIGHT_FRAGMENT_COUNT);

    Some(build_highlight_fragments(
        text,
        &spans,
        fragment_size,
        number_of_fragments,
        &request.pre_tag,
        &request.post_tag,
    ))
}

fn build_highlight_fragments(
    text: &str,
    spans: &[(usize, usize)],
    fragment_size: usize,
    max_fragments: usize,
    pre_tag: &str,
    post_tag: &str,
) -> Vec<String> {
    let mut fragments = Vec::new();
    if text.is_empty() || spans.is_empty() || max_fragments == 0 {
        return fragments;
    }

    let mut current_cluster: Vec<(usize, usize)> = Vec::new();
    let mut cluster_start = 0usize;
    let mut cluster_end = 0usize;

    let flush_cluster = |cluster: &mut Vec<(usize, usize)>,
                         start: &mut usize,
                         end: &mut usize,
                         out: &mut Vec<String>| {
        if cluster.is_empty() {
            return;
        }
        let fragment = render_cluster_fragment(
            text,
            cluster,
            *start,
            *end,
            fragment_size,
            pre_tag,
            post_tag,
        );
        out.push(fragment);
        cluster.clear();
        *start = 0;
        *end = 0;
    };

    for &(span_start, span_end) in spans {
        if current_cluster.is_empty() {
            current_cluster.push((span_start, span_end));
            cluster_start = span_start;
            cluster_end = span_end;
            continue;
        }

        if span_start <= cluster_end || span_end.saturating_sub(cluster_start) <= fragment_size {
            current_cluster.push((span_start, span_end));
            cluster_end = cluster_end.max(span_end);
            continue;
        }

        flush_cluster(
            &mut current_cluster,
            &mut cluster_start,
            &mut cluster_end,
            &mut fragments,
        );
        if fragments.len() >= max_fragments {
            return fragments;
        }

        current_cluster.push((span_start, span_end));
        cluster_start = span_start;
        cluster_end = span_end;
    }

    if !current_cluster.is_empty() && fragments.len() < max_fragments {
        flush_cluster(
            &mut current_cluster,
            &mut cluster_start,
            &mut cluster_end,
            &mut fragments,
        );
    }

    fragments.into_iter().take(max_fragments).collect()
}

fn render_cluster_fragment(
    text: &str,
    spans: &[(usize, usize)],
    cluster_start: usize,
    cluster_end: usize,
    fragment_size: usize,
    pre_tag: &str,
    post_tag: &str,
) -> String {
    let span_center = (cluster_start + cluster_end) / 2;
    let half_window = fragment_size / 2;
    let mut fragment_start = span_center.saturating_sub(half_window);
    let fragment_end = (fragment_start + fragment_size).min(text.len());
    if fragment_end == text.len() {
        fragment_start = text.len().saturating_sub(fragment_size);
    }
    let fragment_start = previous_char_boundary(text, fragment_start);
    let fragment_end = next_char_boundary(text, fragment_end);

    let mut fragment_spans = Vec::with_capacity(spans.len());
    for &(span_start, span_end) in spans {
        let clipped_start = span_start.max(fragment_start);
        let clipped_end = span_end.min(fragment_end);
        if clipped_start < clipped_end {
            fragment_spans.push((clipped_start, clipped_end));
        }
    }
    if fragment_spans.is_empty() {
        fragment_spans.push((fragment_start, fragment_start));
    }

    render_highlight_region(
        text,
        fragment_start,
        fragment_end,
        &fragment_spans,
        pre_tag,
        post_tag,
    )
}

fn previous_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn next_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

fn render_highlight_region(
    text: &str,
    fragment_start: usize,
    fragment_end: usize,
    spans: &[(usize, usize)],
    pre_tag: &str,
    post_tag: &str,
) -> String {
    if fragment_end < fragment_start {
        return String::new();
    }
    let mut fragment = String::new();
    let mut cursor = fragment_start;
    for (start, end) in spans {
        if *start < cursor {
            continue;
        }
        fragment.push_str(&text[cursor..*start]);
        fragment.push_str(pre_tag);
        fragment.push_str(&text[*start..*end]);
        fragment.push_str(post_tag);
        cursor = *end;
    }
    fragment.push_str(&text[cursor..fragment_end]);
    fragment
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TextTokenSpan {
    start: usize,
    end: usize,
    normalized: String,
}

fn highlight_spans_for_query(text: &str, query: &SearchQuery, field: &str) -> Vec<(usize, usize)> {
    let tokens = text_token_spans(text);
    if tokens.is_empty() {
        return Vec::new();
    }

    let mut spans = match query {
        SearchQuery::Match {
            field: query_field,
            value,
            ..
        } if query_field == field => exact_token_spans(&tokens, &tokenize_for_search(value)),
        SearchQuery::MatchPhrase {
            field: query_field,
            value,
        } if query_field == field => phrase_token_spans(&tokens, &tokenize_for_search(value)),
        SearchQuery::Term {
            field: query_field,
            value,
        } if query_field == field => exact_token_spans(&tokens, &[normalize_text(value)]),
        SearchQuery::Terms {
            field: query_field,
            values,
        } if query_field == field => {
            let query_tokens = values
                .iter()
                .map(|value| normalize_text(value))
                .collect::<Vec<_>>();
            exact_token_spans(&tokens, &query_tokens)
        }
        SearchQuery::Fuzzy {
            field: query_field,
            value,
            fuzziness,
            ..
        } if query_field == field => {
            fuzzy_token_spans(&tokens, &tokenize_for_search(value), *fuzziness)
        }
        SearchQuery::Prefix {
            field: query_field,
            value,
        } if query_field == field => prefix_token_spans(&tokens, value),
        SearchQuery::Wildcard {
            field: query_field,
            pattern,
        } if query_field == field => wildcard_token_spans(&tokens, pattern),
        SearchQuery::MultiMatch { query, fields, .. }
            if fields.iter().any(|candidate| candidate == field) =>
        {
            exact_token_spans(&tokens, &tokenize_for_search(query))
        }
        SearchQuery::Bool {
            must,
            filter,
            must_not,
            should,
            ..
        } => must
            .iter()
            .chain(filter.iter())
            .chain(must_not.iter())
            .chain(should.iter())
            .flat_map(|clause| highlight_spans_for_query(text, clause, field))
            .collect(),
        _ => Vec::new(),
    };

    spans.sort_unstable();
    spans.dedup();
    spans
}

fn text_token_spans(text: &str) -> Vec<TextTokenSpan> {
    let mut spans = Vec::new();
    let mut start = None;
    let mut normalized = String::new();

    for (index, character) in text.char_indices() {
        let folded = normalized_token_piece(character);
        if folded.is_empty() {
            if let Some(span_start) = start.take() {
                spans.push(TextTokenSpan {
                    start: span_start,
                    end: index,
                    normalized: std::mem::take(&mut normalized),
                });
            }
            continue;
        }

        if start.is_none() {
            start = Some(index);
        }
        normalized.push_str(&folded);
    }

    if let Some(span_start) = start {
        spans.push(TextTokenSpan {
            start: span_start,
            end: text.len(),
            normalized,
        });
    }

    spans
}

fn normalized_token_piece(character: char) -> String {
    character
        .to_lowercase()
        .map(fold_search_char)
        .filter(|character| !character.is_whitespace())
        .collect()
}

fn exact_token_spans(tokens: &[TextTokenSpan], query_tokens: &[String]) -> Vec<(usize, usize)> {
    let wanted = query_tokens
        .iter()
        .filter(|token| !token.is_empty())
        .collect::<BTreeSet<_>>();
    if wanted.is_empty() {
        return Vec::new();
    }

    tokens
        .iter()
        .filter(|token| wanted.contains(&token.normalized))
        .map(|token| (token.start, token.end))
        .collect()
}

fn phrase_token_spans(tokens: &[TextTokenSpan], query_tokens: &[String]) -> Vec<(usize, usize)> {
    if query_tokens.is_empty() || query_tokens.len() > tokens.len() {
        return Vec::new();
    }

    let mut spans = Vec::new();
    for window in tokens.windows(query_tokens.len()) {
        if window
            .iter()
            .map(|token| token.normalized.as_str())
            .eq(query_tokens.iter().map(String::as_str))
        {
            spans.extend(window.iter().map(|token| (token.start, token.end)));
        }
    }
    spans
}

fn fuzzy_token_spans(
    tokens: &[TextTokenSpan],
    query_tokens: &[String],
    fuzziness: Fuzziness,
) -> Vec<(usize, usize)> {
    if query_tokens.is_empty() {
        return Vec::new();
    }

    tokens
        .iter()
        .filter(|token| {
            query_tokens.iter().any(|query_token| {
                !query_token.is_empty()
                    && fuzzy_token_matches(query_token, &token.normalized, fuzziness)
            })
        })
        .map(|token| (token.start, token.end))
        .collect()
}

fn prefix_token_spans(tokens: &[TextTokenSpan], prefix: &str) -> Vec<(usize, usize)> {
    let prefix = normalize_text(prefix);
    if prefix.is_empty() {
        return Vec::new();
    }

    tokens
        .iter()
        .filter(|token| token.normalized.starts_with(&prefix))
        .map(|token| (token.start, token.end))
        .collect()
}

fn wildcard_token_spans(tokens: &[TextTokenSpan], pattern: &str) -> Vec<(usize, usize)> {
    let pattern = normalize_wildcard_pattern(pattern);
    if pattern.is_empty() {
        return Vec::new();
    }
    let pattern_chars = pattern.chars().collect::<Vec<_>>();

    tokens
        .iter()
        .filter(|token| {
            let token_chars = token.normalized.chars().collect::<Vec<_>>();
            wildcard_pattern_matches(&pattern_chars, &token_chars)
        })
        .map(|token| (token.start, token.end))
        .collect()
}

fn render_highlight_fragment(
    text: &str,
    spans: &[(usize, usize)],
    pre_tag: &str,
    post_tag: &str,
) -> String {
    let mut fragment = String::new();
    let mut cursor = 0;

    for (start, end) in spans {
        if *start < cursor {
            continue;
        }
        fragment.push_str(&text[cursor..*start]);
        fragment.push_str(pre_tag);
        fragment.push_str(&text[*start..*end]);
        fragment.push_str(post_tag);
        cursor = *end;
    }
    fragment.push_str(&text[cursor..]);
    fragment
}

pub fn apply_source_filter(source: &Value, filter: Option<&SourceFilter>) -> Option<Value> {
    match filter {
        None => Some(source.clone()),
        Some(SourceFilter::Disabled) => None,
        Some(SourceFilter::Includes(fields)) => Some(filter_source_fields(source, fields, &[])),
        Some(SourceFilter::IncludesExcludes { includes, excludes }) => {
            Some(filter_source_fields(source, includes, excludes))
        }
    }
}

fn filter_source_fields(source: &Value, includes: &[String], excludes: &[String]) -> Value {
    let Value::Object(object) = source else {
        return source.clone();
    };

    let mut filtered = serde_json::Map::new();
    for (key, value) in object {
        if !includes.is_empty() && !includes.iter().any(|field| field == key) {
            continue;
        }
        if excludes.iter().any(|field| field == key) {
            continue;
        }
        filtered.insert(key.clone(), value.clone());
    }

    Value::Object(filtered)
}

fn tokenize_for_search(value: &str) -> Vec<String> {
    normalize_text(value)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn normalize_text(value: &str) -> String {
    value
        .chars()
        .flat_map(char::to_lowercase)
        .map(fold_search_char)
        .collect()
}

fn fold_search_char(character: char) -> char {
    match character {
        '\u{00e0}' | '\u{00e1}' | '\u{00e2}' | '\u{00e3}' | '\u{00e4}' | '\u{00e5}' => 'a',
        '\u{00e7}' => 'c',
        '\u{00e8}' | '\u{00e9}' | '\u{00ea}' | '\u{00eb}' => 'e',
        '\u{00ec}' | '\u{00ed}' | '\u{00ee}' | '\u{00ef}' => 'i',
        '\u{00f1}' => 'n',
        '\u{00f2}' | '\u{00f3}' | '\u{00f4}' | '\u{00f5}' | '\u{00f6}' => 'o',
        '\u{00f9}' | '\u{00fa}' | '\u{00fb}' | '\u{00fc}' => 'u',
        '\u{00fd}' | '\u{00ff}' => 'y',
        character if character.is_alphanumeric() => character,
        _ => ' ',
    }
}

#[cfg(test)]
mod a7_date_tests {
    use super::{date_in_bounds, parse_date_math, parse_date_value, RangeBounds, RangeValue};
    use chrono::NaiveDate;

    fn ymd(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn parse_date_math_offsets_at_day_granularity() {
        let anchor = ymd(2026, 5, 25);
        assert_eq!(parse_date_math("now", anchor), Some(anchor));
        assert_eq!(parse_date_math("now-1d", anchor), Some(ymd(2026, 5, 24)));
        assert_eq!(parse_date_math("now+1d", anchor), Some(ymd(2026, 5, 26)));
        assert_eq!(parse_date_math("now-1w", anchor), Some(ymd(2026, 5, 18)));
        assert_eq!(parse_date_math("now+2M", anchor), Some(ymd(2026, 7, 25)));
        // `/d` day rounding is a no-op at day granularity.
        assert_eq!(parse_date_math("now-1y/d", anchor), Some(ymd(2025, 5, 25)));
        assert_eq!(parse_date_math("bogus", anchor), None);
    }

    #[test]
    fn parse_date_value_honours_format() {
        assert_eq!(
            parse_date_value("19410813", "yyyyMMdd"),
            Some(ymd(1941, 8, 13))
        );
        assert_eq!(parse_date_value("0", "epoch_millis"), Some(ymd(1970, 1, 1)));
        assert_eq!(
            parse_date_value("yyyyMMdd||epoch_millis split takes first", "yyyyMMdd"),
            None
        );
        // A `||`-separated format list uses the first token.
        assert_eq!(
            parse_date_value("19410813", "yyyyMMdd||epoch_millis"),
            Some(ymd(1941, 8, 13))
        );
    }

    #[test]
    fn date_numeric_bounds_are_epoch_milliseconds() {
        let bound =
            |gt: Option<f64>, gte: Option<f64>, lt: Option<f64>, lte: Option<f64>| RangeBounds {
                gt: gt.map(RangeValue::Number),
                gte: gte.map(RangeValue::Number),
                lt: lt.map(RangeValue::Number),
                lte: lte.map(RangeValue::Number),
                format: None,
                number_texts: Some(Box::new(
                    [gt, gte, lt, lte].map(|bound| bound.map(|ms: f64| format!("{ms}"))),
                )),
            };
        // es-oracle pass 6: `gte: 19320101` is 1970-01-01T05:22.
        assert!(!date_in_bounds(
            ymd(1932, 1, 1),
            &bound(None, Some(19_320_101.0), None, None),
            "yyyyMMdd"
        ));
        assert!(!date_in_bounds(
            ymd(1970, 1, 1),
            &bound(None, Some(19_320_101.0), None, None),
            "yyyyMMdd"
        ));
        assert!(date_in_bounds(
            ymd(1970, 1, 2),
            &bound(None, Some(19_320_101.0), None, None),
            "yyyyMMdd"
        ));
        // Third review: the last of `gt` / `gte` wins (ES
        // `RangeQueryBuilder`), so an overwritten bound neither filters
        // nor fails.
        let last = crate::search::parse_range_bounds(&serde_json::json!({ "gt": 1e20, "gte": 0 }))
            .unwrap();
        assert!(last.gt.is_none());
        assert!(date_in_bounds(ymd(1970, 1, 1), &last, "yyyyMMdd"));
        // `gt: Long.MAX_VALUE` matches nothing (ES observed, no wrap).
        let wrap = crate::search::parse_range_bounds(
            &serde_json::json!({ "gt": 9_223_372_036_854_775_807_i64 }),
        )
        .unwrap();
        assert!(!date_in_bounds(ymd(1957, 3, 29), &wrap, "yyyyMMdd"));
        // Second review: a sub-millisecond bound floors (-0.5 is -1 ms).
        assert!(!date_in_bounds(
            ymd(1970, 1, 1),
            &bound(None, None, None, Some(-0.5)),
            "yyyyMMdd"
        ));
        // A numeric bound reads the text bound as epoch millis too.
        let mixed = RangeBounds {
            gt: None,
            gte: Some(RangeValue::Number(0.0)),
            lt: None,
            lte: Some(RangeValue::Text("0.5".to_owned())),
            format: None,
            number_texts: Default::default(),
        };
        assert!(date_in_bounds(ymd(1970, 1, 1), &mixed, "yyyyMMdd"));
        assert!(!date_in_bounds(ymd(1970, 1, 2), &mixed, "yyyyMMdd"));
        // A query `format` keeps the number a date text (1932 here).
        let formatted = RangeBounds {
            format: Some("yyyyMMdd".to_owned()),
            ..bound(None, Some(19_320_101.0), None, None)
        };
        assert!(date_in_bounds(ymd(1932, 1, 1), &formatted, "yyyyMMdd"));
        assert!(!date_in_bounds(ymd(1931, 12, 31), &formatted, "yyyyMMdd"));
        // ES prints a JSON 1e300 as `1.0E300`, which `epoch_millis`
        // refuses: no match (the request is a 400 when validated).
        let far = RangeBounds {
            number_texts: Some(Box::new([None, None, None, Some("1.0E300".to_owned())])),
            ..bound(None, None, None, Some(1e300))
        };
        assert!(!date_in_bounds(ymd(1970, 1, 1), &far, "yyyyMMdd"));
        // A negative integer `lte` rounds up then floors one millisecond
        // lower (es-oracle pass 6, `valid_range_epoch_lte_exact`).
        let day = ymd(1957, 3, 29);
        assert!(!date_in_bounds(
            day,
            &bound(None, None, None, Some(-402_710_400_000.0)),
            "yyyyMMdd"
        ));
        assert!(date_in_bounds(
            day,
            &bound(Some(-402_710_400_000.0), None, None, None),
            "yyyyMMdd"
        ));
        // Midnight values against exact millisecond bounds.
        let epoch = ymd(1970, 1, 1);
        assert!(date_in_bounds(
            epoch,
            &bound(None, Some(0.0), None, None),
            "yyyyMMdd"
        ));
        assert!(!date_in_bounds(
            epoch,
            &bound(Some(0.0), None, None, None),
            "yyyyMMdd"
        ));
        assert!(date_in_bounds(
            epoch,
            &bound(None, None, Some(1.0), None),
            "yyyyMMdd"
        ));
        assert!(!date_in_bounds(
            epoch,
            &bound(None, None, Some(0.0), None),
            "yyyyMMdd"
        ));
        assert!(!date_in_bounds(
            epoch,
            &bound(None, None, None, Some(-1.0)),
            "yyyyMMdd"
        ));
        assert!(date_in_bounds(
            ymd(1969, 12, 31),
            &bound(None, None, None, Some(-1.0)),
            "yyyyMMdd"
        ));
    }

    #[test]
    fn date_in_bounds_literal_inclusive_and_strict() {
        let value = ymd(1941, 8, 13);
        let inclusive = RangeBounds {
            gt: None,
            gte: Some(RangeValue::Text("19410101".into())),
            lt: None,
            lte: Some(RangeValue::Text("19411231".into())),
            format: None,
            number_texts: Default::default(),
        };
        assert!(date_in_bounds(value, &inclusive, "yyyyMMdd"));

        let strict_gt_equal = RangeBounds {
            gt: Some(RangeValue::Text("19410813".into())),
            gte: None,
            lt: None,
            lte: None,
            format: None,
            number_texts: Default::default(),
        };
        assert!(!date_in_bounds(value, &strict_gt_equal, "yyyyMMdd"));

        let out_of_range = RangeBounds {
            gt: None,
            gte: Some(RangeValue::Text("19420101".into())),
            lt: None,
            lte: None,
            format: None,
            number_texts: Default::default(),
        };
        assert!(!date_in_bounds(value, &out_of_range, "yyyyMMdd"));
    }
}

/// Chantier C2 — verrou d'ÉQUIVALENCE du chemin `match` mono-terme streamé.
///
/// Chaque test compare, sur le MÊME lecteur et la MÊME requête, l'empreinte
/// de [`topk_scored_documents_inner`] (streamé quand il s'engage) à celle de
/// [`topk_scored_documents_reference`] (le chemin historique, conservé
/// intact). L'empreinte porte sur ce qui est observable : les identifiants
/// publics rendus, DANS L'ORDRE, leurs scores au BIT près (`f64::to_bits`) et
/// le `total`. Une divergence d'ordre sur des ex æquo, un score différent
/// d'un ulp ou un total décalé font échouer le test.
///
/// Les cas limites couverts : ex æquo massifs (le cas NOMINAL du corpus
/// deces, où `tf = 1` et `doc_len = 1` rendent tous les scores égaux),
/// `df = 0`, `size` supérieur au nombre de résultats, `size:0`, `df`
/// franchissant plusieurs blocs de 128, postings sur plusieurs segments,
/// documents supprimés, scores réellement variés, et les deux formes que le
/// chemin streamé doit DÉCLINER (multi-token, opérateur `AND`).
#[cfg(test)]
mod c2_lecture_streamee_tests {
    use serde_json::{json, Value};

    use super::{
        topk_scored_documents_inner, topk_scored_documents_reference, MatchOperator,
        ScoredDocument, SearchQuery,
    };
    use crate::state::{AppState, DocumentWriteOperation};

    /// Tailles de fenêtre balayées par chaque cas : sous le `df`, autour des
    /// frontières de blocs de 128, exactement au `df`, et au-delà.
    const FENETRES: [usize; 8] = [0, 1, 2, 10, 128, 129, 500, 5_000];

    /// Ce qu'un client observe d'un top-K : les `_id` dans l'ordre, les
    /// scores au bit près, et le total.
    type Empreinte = Option<(Vec<(String, u64)>, u64)>;

    fn empreinte(result: Option<(Vec<ScoredDocument>, u64)>) -> Empreinte {
        result.map(|(documents, total)| {
            (
                documents
                    .into_iter()
                    .map(|scored| (scored.doc.id, scored.score.to_bits()))
                    .collect(),
                total,
            )
        })
    }

    fn requete(field: &str, value: &str, operator: MatchOperator) -> SearchQuery {
        SearchQuery::Match {
            field: field.to_owned(),
            value: value.to_owned(),
            operator,
        }
    }

    /// Compare les deux chemins et retourne `true` si le chemin streamé s'est
    /// réellement engagé (pour que les tests puissent exiger l'un ou l'autre
    /// et ne jamais prouver l'équivalence à vide).
    fn comparer(state: &AppState, index: &str, query: &SearchQuery, limit: usize) -> bool {
        state.with_search_reader(index, |reader| {
            let reader = reader.expect("l'index de test doit exister");
            let engage = match query {
                SearchQuery::Match {
                    field,
                    value,
                    operator,
                } if *operator != MatchOperator::And => {
                    reader.single_term_match_topk(field, value, limit).is_some()
                }
                _ => false,
            };
            let streame =
                empreinte(topk_scored_documents_inner(&reader, query, limit).expect("top-K read"));
            let reference = empreinte(
                topk_scored_documents_reference(&reader, query, limit).expect("top-K read"),
            );
            assert_eq!(
                streame, reference,
                "équivalence rompue à limit={limit} pour {query:?}"
            );
            engage
        })
    }

    /// Balaie toutes les fenêtres et exige que l'engagement du chemin streamé
    /// soit STABLE : soit il sert toutes les fenêtres, soit aucune. Un
    /// engagement intermittent masquerait une équivalence prouvée à vide.
    fn comparer_toutes_fenetres(state: &AppState, index: &str, query: &SearchQuery) -> bool {
        let mut attendu: Option<bool> = None;
        for limit in FENETRES {
            let engage = comparer(state, index, query, limit);
            match attendu {
                None => attendu = Some(engage),
                Some(precedent) => assert_eq!(
                    precedent, engage,
                    "l'engagement du chemin streamé doit être stable d'une fenêtre à \
                     l'autre (limit={limit}, {query:?})"
                ),
            }
        }
        attendu.expect("FENETRES n'est jamais vide")
    }

    fn indexer_par_lots(state: &AppState, index: &str, docs: &[(String, Value)], par_lot: usize) {
        for lot in docs.chunks(par_lot) {
            let operations = lot
                .iter()
                .map(|(id, source)| DocumentWriteOperation::Index {
                    index: index.to_owned(),
                    id: id.clone(),
                    source: source.clone(),
                })
                .collect();
            state.apply_document_writes(operations);
        }
        state.refresh_index(index).unwrap();
    }

    /// Corpus « deces » : `nom` porte un mot unique partagé par presque tous
    /// les documents (`tf = 1`, `doc_len = 1` → scores TOUS égaux, le cas
    /// nominal et le principal risque de régression d'ordre), `corps` porte
    /// des longueurs et des répétitions variables (scores réellement
    /// distincts), et un terme rare sert de témoin `df` faible.
    fn corpus(docs: usize) -> Vec<(String, Value)> {
        (0..docs)
            .map(|doc_id| {
                let nom = if doc_id.is_multiple_of(97) {
                    "durand"
                } else {
                    "martin"
                };
                // Longueur et fréquence du terme `commun` variables : le
                // scoring cesse d'être dégénéré sur ce champ.
                let repetitions = (doc_id % 5) + 1;
                let mut corps = String::new();
                for _ in 0..repetitions {
                    corps.push_str("commun ");
                }
                for mot in 0..(doc_id % 7) {
                    corps.push_str(&format!("mot{mot} "));
                }
                (
                    doc_id.to_string(),
                    json!({ "nom": nom, "corps": corps.trim_end() }),
                )
            })
            .collect()
    }

    fn construire(index: &str, disque: bool, budget: Option<u64>, docs: usize) -> AppState {
        let state = AppState::default();
        state.create_index(index, None, json!({}), Default::default());
        // Les surcharges doivent précéder le premier document : elles ne
        // prennent effet qu'au prochain `PostingsBuilder`.
        state.set_postings_disk_enabled(index, disque);
        state.set_flush_budget_bytes_override(index, budget);
        state.set_merge_fanin_override(index, 0);
        indexer_par_lots(&state, index, &corpus(docs), 50);
        state
    }

    #[test]
    fn ex_aequo_massifs_ram_rendent_le_meme_ordre() {
        let index = "c2-ex-aequo-ram";
        let state = construire(index, false, None, 600);
        assert!(
            comparer_toutes_fenetres(&state, index, &requete("nom", "martin", MatchOperator::Or)),
            "le chemin streamé doit s'engager sur un `match` mono-terme"
        );
    }

    #[test]
    fn ex_aequo_massifs_disque_rendent_le_meme_ordre() {
        let index = "c2-ex-aequo-disque";
        let state = construire(index, true, None, 600);
        assert!(
            comparer_toutes_fenetres(&state, index, &requete("nom", "martin", MatchOperator::Or)),
            "le chemin streamé doit s'engager en mode postings disque"
        );
    }

    #[test]
    fn plusieurs_segments_rendent_le_meme_ordre() {
        for disque in [false, true] {
            let index = "c2-multi-segments";
            // Budget d'un octet : chaque lot scelle un segment.
            let state = construire(index, disque, Some(1), 600);
            assert!(
                state.index_segment_count(index) > 1,
                "le cas multi-segment doit réellement produire plusieurs segments \
                 (disque={disque}), sinon le test ne prouve rien"
            );
            assert!(
                comparer_toutes_fenetres(
                    &state,
                    index,
                    &requete("nom", "martin", MatchOperator::Or)
                ),
                "le chemin streamé doit s'engager sur un index multi-segment \
                 (disque={disque})"
            );
            assert!(comparer_toutes_fenetres(
                &state,
                index,
                &requete("corps", "commun", MatchOperator::Or)
            ));
            assert!(comparer_toutes_fenetres(
                &state,
                index,
                &requete("nom", "durand", MatchOperator::Or)
            ));
        }
    }

    #[test]
    fn scores_varies_restent_bit_a_bit_identiques() {
        for disque in [false, true] {
            let index = "c2-scores-varies";
            let state = construire(index, disque, None, 600);
            assert!(
                comparer_toutes_fenetres(
                    &state,
                    index,
                    &requete("corps", "commun", MatchOperator::Or)
                ),
                "le chemin streamé doit s'engager (disque={disque})"
            );
        }
    }

    #[test]
    fn df_faible_et_df_nul() {
        let index = "c2-df-limites";
        let state = construire(index, true, None, 600);
        // `df` faible : 7 documents seulement, donc `size` >> nombre de
        // résultats sur toutes les fenêtres au-delà de 7.
        assert!(comparer_toutes_fenetres(
            &state,
            index,
            &requete("nom", "durand", MatchOperator::Or)
        ));
        // `df = 0` : terme absent du dictionnaire.
        assert!(comparer_toutes_fenetres(
            &state,
            index,
            &requete("nom", "inexistant", MatchOperator::Or)
        ));
        // Champ inconnu : ni postings ni statistiques.
        assert!(!comparer_toutes_fenetres(
            &state,
            index,
            &requete("champ_absent", "martin", MatchOperator::Or)
        ));
    }

    #[test]
    fn size_zero_conserve_le_total_sans_hydrater() {
        let index = "c2-size-zero";
        let state = construire(index, true, None, 600);
        let query = requete("nom", "martin", MatchOperator::Or);
        assert!(comparer(&state, index, &query, 0));
        let total = state.with_search_reader(index, |reader| {
            let reader = reader.expect("index présent");
            topk_scored_documents_inner(&reader, &query, 0)
                .expect("top-K read")
                .expect("le chemin top-K doit répondre")
                .1
        });
        // 600 documents, un sur 97 porte `durand` (0, 97, …, 582 = 7 docs).
        assert_eq!(
            total, 593,
            "`size:0` doit rendre le `df` exact du terme, contrat `total` inchangé"
        );
    }

    #[test]
    fn documents_supprimes_traites_a_l_identique() {
        let index = "c2-supprimes";
        let state = construire(index, true, None, 600);
        for doc_id in [0usize, 1, 250, 599] {
            state.delete_document(index, &doc_id.to_string());
        }
        state.refresh_index(index).unwrap();
        // With tombstones, the streamed single-term path declines to the
        // reference path so `total_hits` stays exact; equality is asserted
        // inside `comparer_toutes_fenetres` for every window.
        assert!(!comparer_toutes_fenetres(
            &state,
            index,
            &requete("nom", "martin", MatchOperator::Or)
        ));
        assert!(!comparer_toutes_fenetres(
            &state,
            index,
            &requete("corps", "commun", MatchOperator::Or)
        ));
    }

    #[test]
    fn multi_token_et_operateur_and_sont_declines() {
        let index = "c2-declins";
        let state = construire(index, true, None, 600);
        // Deux tokens : le boost de répétition et l'union multi-token sortent
        // du contrat du chemin streamé.
        assert!(!comparer_toutes_fenetres(
            &state,
            index,
            &requete("nom", "martin durand", MatchOperator::Or)
        ));
        // Token répété : le boost ne vaut plus 1.
        assert!(!comparer_toutes_fenetres(
            &state,
            index,
            &requete("nom", "martin martin", MatchOperator::Or)
        ));
        // `AND` mono-champ passe par la boucle générique `score_for_query`,
        // pas par `maxscore_match` : le chemin streamé ne doit jamais s'y
        // substituer.
        assert!(!comparer_toutes_fenetres(
            &state,
            index,
            &requete("nom", "martin", MatchOperator::And)
        ));
        // Valeur vide : rien à analyser.
        assert!(!comparer_toutes_fenetres(
            &state,
            index,
            &requete("nom", "", MatchOperator::Or)
        ));
    }
}

/// Chantier C1 — terminaison anticipée. Ce module verrouille les DEUX
/// invariants du chantier, en les prouvant contre un ORACLE indépendant des
/// deux chemins modifiés :
///
/// 1. la fenêtre top-K (documents, ordre, scores au bit près) est
///    inchangée alors que des documents ne sont plus traités ;
/// 2. `hits.total` (valeur ET relation) est inchangé dans TOUS les modes de
///    `track_total_hits`, et le mode `Exact` compte toujours exhaustivement.
///
/// L'oracle est le scoring par candidat (`score_for_query` sur le rappel
/// matérialisé), c'est-à-dire le chemin générique de parité du dépôt : il ne
/// passe NI par `maxscore_match` (modifié par C1) NI par le chemin streamé
/// (modifié par C1). Sans lui, C1 se prouverait contre lui-même.
#[cfg(test)]
mod c1_terminaison_anticipee_tests {
    use serde_json::{json, Value};

    use super::{
        resolve_total_hits, score_for_query, scored_pair_ordering, topk_scored_documents_inner,
        topk_scored_documents_reference, MatchOperator, ScoredDocument, SearchQuery,
        SearchScoringContext, TrackTotalHits, DEFAULT_TRACK_TOTAL_HITS_CAP,
    };
    use crate::state::{
        prendre_elagage_c1_pour_test, AppState, DocumentWriteOperation, IndexReader,
    };

    /// Fenêtres balayées : sous le `df`, aux frontières de blocs de 128, et
    /// au-delà du `df` (`size` supérieur au nombre de résultats).
    const FENETRES: [usize; 9] = [0, 1, 2, 10, 127, 128, 129, 1_000, 50_000];

    /// Ce qu'un client observe d'un top-K : les `_id` DANS L'ORDRE, les
    /// scores au bit près, et le total.
    type Empreinte = Option<(Vec<(String, u64)>, u64)>;

    fn empreinte(result: Option<(Vec<ScoredDocument>, u64)>) -> Empreinte {
        result.map(|(documents, total)| {
            (
                documents
                    .into_iter()
                    .map(|scored| (scored.doc.id, scored.score.to_bits()))
                    .collect(),
                total,
            )
        })
    }

    fn requete(field: &str, value: &str) -> SearchQuery {
        SearchQuery::Match {
            field: field.to_owned(),
            value: value.to_owned(),
            operator: MatchOperator::Or,
        }
    }

    /// ORACLE : rappel matérialisé + un `score_for_query` par candidat + tri
    /// par LE comparateur partagé. Aucune terminaison anticipée, aucun
    /// MaxScore, aucun curseur streamé — la définition brute du résultat
    /// attendu.
    fn oracle(reader: &IndexReader<'_>, query: &SearchQuery, limit: usize) -> Empreinte {
        let SearchQuery::Match {
            field,
            value,
            operator,
        } = query
        else {
            panic!("l'oracle ne couvre que `match`");
        };
        let candidates = reader.match_hits_internal(field, value, *operator == MatchOperator::And);
        let total = candidates.len() as u64;
        if limit == 0 || candidates.is_empty() {
            return Some((Vec::new(), total));
        }
        let contexte = SearchScoringContext::new(reader, query).expect("scoring context");
        let mut scored: Vec<(f64, u32)> = candidates
            .iter()
            .map(|internal_id| {
                (
                    score_for_query(query, *internal_id, &contexte, None).unwrap(),
                    *internal_id,
                )
            })
            .collect();
        scored.sort_by(scored_pair_ordering);
        scored.truncate(limit);
        let winner_ids: Vec<u32> = scored.iter().map(|(_, id)| *id).collect();
        let hydrated = reader.documents_by_internal_ids(&winner_ids);
        Some((
            scored
                .into_iter()
                .zip(hydrated)
                .map(|((score, _), doc)| (doc.id, score.to_bits()))
                .collect(),
            total,
        ))
    }

    /// Compare les TROIS chemins sur la même requête et la même fenêtre, et
    /// renvoie `(documents élagués par le chemin streamé, total)`.
    fn comparer(state: &AppState, index: &str, query: &SearchQuery, limit: usize) -> (u64, u64) {
        state.with_search_reader(index, |reader| {
            let reader = reader.expect("l'index de test doit exister");
            let attendu = oracle(&reader, query, limit);
            let _ = prendre_elagage_c1_pour_test();
            let streame =
                empreinte(topk_scored_documents_inner(&reader, query, limit).expect("top-K read"));
            let (_, elagues) = prendre_elagage_c1_pour_test();
            let reference = empreinte(
                topk_scored_documents_reference(&reader, query, limit).expect("top-K read"),
            );
            assert_eq!(
                streame, attendu,
                "chemin streamé ≠ oracle à limit={limit} pour {query:?}"
            );
            assert_eq!(
                reference, attendu,
                "chemin de référence (MaxScore) ≠ oracle à limit={limit} pour {query:?}"
            );
            let total = attendu.expect("l'oracle rend toujours un total").1;
            (elagues, total)
        })
    }

    /// Balaie toutes les fenêtres. Renvoie le nombre TOTAL de documents
    /// élagués par le chemin streamé et le `total` (identique partout).
    fn comparer_toutes_fenetres(state: &AppState, index: &str, query: &SearchQuery) -> (u64, u64) {
        comparer_fenetres(state, index, query, &FENETRES)
    }

    fn comparer_fenetres(
        state: &AppState,
        index: &str,
        query: &SearchQuery,
        fenetres: &[usize],
    ) -> (u64, u64) {
        let mut elagues = 0u64;
        let mut total = None;
        for &limit in fenetres {
            let (elagues_fenetre, total_fenetre) = comparer(state, index, query, limit);
            elagues += elagues_fenetre;
            match total {
                None => total = Some(total_fenetre),
                Some(precedent) => assert_eq!(
                    precedent, total_fenetre,
                    "`total` doit être indépendant de `size` (limit={limit})"
                ),
            }
        }
        (elagues, total.expect("FENETRES n'est jamais vide"))
    }

    /// Vérifie que le contrat `hits.total` observable est IDENTIQUE à ce
    /// qu'il serait sans C1 — dans tous les modes, y compris aux frontières
    /// du plafond par défaut de 10 000.
    fn verifier_contrat_total(total: u64) {
        let cap = DEFAULT_TRACK_TOTAL_HITS_CAP;

        // Mode absent : exact sous le plafond, `gte 10000` au-dessus.
        let defaut = resolve_total_hits(total, None).expect("le mode par défaut rend un total");
        if total <= cap {
            assert_eq!((defaut.value, defaut.relation), (total, "eq"));
        } else {
            assert_eq!((defaut.value, defaut.relation), (cap, "gte"));
        }

        // `track_total_hits: true` → EXACT, sans plafond. C'est le mode dans
        // lequel toute terminaison anticipée du comptage est INTERDITE.
        let exact = resolve_total_hits(total, Some(&TrackTotalHits::Exact))
            .expect("le mode exact rend un total");
        assert_eq!(
            (exact.value, exact.relation),
            (total, "eq"),
            "le mode Exact doit rendre le total EXHAUSTIF, jamais un plafond"
        );

        // `track_total_hits: false` → aucun objet `total`.
        assert!(resolve_total_hits(total, Some(&TrackTotalHits::Disabled)).is_none());

        // Entier plus petit que le total → `gte n` ; plus grand → exact.
        for n in [
            0u64,
            1,
            total.saturating_sub(1),
            total,
            total + 1,
            total * 2,
        ] {
            let borne = resolve_total_hits(total, Some(&TrackTotalHits::UpTo(n)))
                .expect("le mode UpTo rend un total");
            if total <= n {
                assert_eq!((borne.value, borne.relation), (total, "eq"), "UpTo({n})");
            } else {
                assert_eq!((borne.value, borne.relation), (n, "gte"), "UpTo({n})");
            }
        }
    }

    fn indexer_par_lots(state: &AppState, index: &str, docs: &[(String, Value)], par_lot: usize) {
        for lot in docs.chunks(par_lot) {
            let operations = lot
                .iter()
                .map(|(id, source)| DocumentWriteOperation::Index {
                    index: index.to_owned(),
                    id: id.clone(),
                    source: source.clone(),
                })
                .collect();
            state.apply_document_writes(operations);
        }
        state.refresh_index(index).unwrap();
    }

    /// Corpus « deces » : `nom` porte un mot partagé par presque tous les
    /// documents (`tf = 1`, `doc_len = 1` → scores TOUS ÉGAUX, le cas
    /// nominal), `corps` porte des longueurs et des répétitions variables
    /// (scores réellement distincts, donc un seuil qui monte vraiment).
    fn corpus(docs: usize) -> Vec<(String, Value)> {
        (0..docs)
            .map(|doc_id| {
                let nom = if doc_id.is_multiple_of(97) {
                    "durand"
                } else {
                    "martin"
                };
                let repetitions = (doc_id % 5) + 1;
                let mut corps = String::new();
                for _ in 0..repetitions {
                    corps.push_str("commun ");
                }
                for mot in 0..(doc_id % 7) {
                    corps.push_str(&format!("mot{mot} "));
                }
                (
                    doc_id.to_string(),
                    json!({ "nom": nom, "corps": corps.trim_end() }),
                )
            })
            .collect()
    }

    fn construire(index: &str, disque: bool, budget: Option<u64>, docs: usize) -> AppState {
        let state = AppState::default();
        state.create_index(index, None, json!({}), Default::default());
        state.set_postings_disk_enabled(index, disque);
        state.set_flush_budget_bytes_override(index, budget);
        state.set_merge_fanin_override(index, 0);
        indexer_par_lots(&state, index, &corpus(docs), 50);
        state
    }

    #[test]
    fn ex_aequo_massifs_le_seuil_elague_sans_changer_la_fenetre() {
        for disque in [false, true] {
            let index = "c1-ex-aequo";
            let state = construire(index, disque, None, 600);
            let (elagues, total) =
                comparer_toutes_fenetres(&state, index, &requete("nom", "martin"));
            assert!(
                elagues > 0,
                "le seuil compétitif doit réellement élaguer sur des ex æquo massifs \
                 (disque={disque}) — sans élagage, l'équivalence est prouvée à vide"
            );
            verifier_contrat_total(total);
        }
    }

    #[test]
    fn scores_reellement_distincts_conservent_la_fenetre() {
        for disque in [false, true] {
            let index = "c1-scores-distincts";
            let state = construire(index, disque, None, 600);
            let (_, total) = comparer_toutes_fenetres(&state, index, &requete("corps", "commun"));
            verifier_contrat_total(total);
        }
    }

    #[test]
    fn plusieurs_segments_conservent_la_fenetre() {
        for disque in [false, true] {
            let index = "c1-multi-segments";
            // Budget d'un octet : chaque lot scelle un segment.
            let state = construire(index, disque, Some(1), 600);
            assert!(
                state.index_segment_count(index) > 1,
                "le cas multi-segment doit réellement produire plusieurs segments \
                 (disque={disque})"
            );
            let (elagues, total) =
                comparer_toutes_fenetres(&state, index, &requete("nom", "martin"));
            assert!(elagues > 0, "élagage attendu même en multi-segment");
            verifier_contrat_total(total);
        }
    }

    #[test]
    fn df_faible_et_df_nul() {
        let index = "c1-df-faible";
        let state = construire(index, true, None, 600);
        // `durand` : 7 documents pour 600 — `size` dépasse largement le `df`.
        let (_, total_rare) = comparer_toutes_fenetres(&state, index, &requete("nom", "durand"));
        assert_eq!(total_rare, 7, "df du témoin rare");
        verifier_contrat_total(total_rare);
        // Terme absent : `df = 0`, aucun hit, aucun élagage possible.
        let (elagues, total_absent) =
            comparer_toutes_fenetres(&state, index, &requete("nom", "inexistant"));
        assert_eq!(total_absent, 0);
        assert_eq!(elagues, 0);
        verifier_contrat_total(total_absent);
    }

    #[test]
    fn multi_token_reste_sur_la_reference_et_garde_la_fenetre() {
        // Deux tokens : le chemin streamé décline et `MaxScoreExecutor` reste
        // en sémantique multi-token STRICTEMENT inchangée. La fenêtre doit
        // quand même valoir l'oracle.
        let index = "c1-multi-token";
        let state = construire(index, true, None, 600);
        let (elagues, total) =
            comparer_toutes_fenetres(&state, index, &requete("corps", "commun mot0"));
        assert_eq!(
            elagues, 0,
            "le chemin streamé doit décliner un `match` multi-token"
        );
        verifier_contrat_total(total);
    }

    /// `df` très grand ET total de part et d'autre du plafond par défaut de
    /// 10 000 : le contrat `hits.total` doit rester identique dans tous les
    /// modes, alors même que le scoring s'arrête tôt.
    #[test]
    fn df_tres_grand_de_part_et_d_autre_du_plafond_de_dix_mille() {
        let index = "c1-plafond-10k";
        // 10 200 documents : `martin` passe au-dessus du plafond de 10 000,
        // `durand` (un document sur 97) reste largement en dessous. Fenêtres
        // volontairement plus étroites : l'objet du test est le contrat
        // `total` à grand `df`, pas un nouveau balayage de fenêtres.
        let fenetres: [usize; 6] = [0, 1, 10, 128, 129, 1_000];
        let state = construire(index, true, None, 10_200);
        let (elagues, total_martin) =
            comparer_fenetres(&state, index, &requete("nom", "martin"), &fenetres);
        assert!(
            total_martin > DEFAULT_TRACK_TOTAL_HITS_CAP,
            "le témoin doit dépasser le plafond, got {total_martin}"
        );
        assert!(elagues > 0, "élagage attendu à `df` très grand");
        verifier_contrat_total(total_martin);

        let (_, total_durand) =
            comparer_fenetres(&state, index, &requete("nom", "durand"), &fenetres);
        assert!(
            total_durand < DEFAULT_TRACK_TOTAL_HITS_CAP,
            "le second témoin doit rester sous le plafond, got {total_durand}"
        );
        verifier_contrat_total(total_durand);

        // Frontières exactes du plafond, indépendamment du corpus.
        for total in [
            DEFAULT_TRACK_TOTAL_HITS_CAP - 1,
            DEFAULT_TRACK_TOTAL_HITS_CAP,
            DEFAULT_TRACK_TOTAL_HITS_CAP + 1,
        ] {
            verifier_contrat_total(total);
        }
    }

    /// Le mode `Exact` ne doit JAMAIS plafonner : c'est l'invariant qui
    /// interdit toute terminaison anticipée du comptage dans ce mode.
    #[test]
    fn le_mode_exact_ne_plafonne_jamais() {
        for total in [0u64, 1, 9_999, 10_000, 10_001, 28_917_511] {
            let exact = resolve_total_hits(total, Some(&TrackTotalHits::Exact))
                .expect("le mode exact rend toujours un total");
            assert_eq!((exact.value, exact.relation), (total, "eq"));
        }
    }
}
