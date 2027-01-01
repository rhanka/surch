# L7 score parity: ES 8.6.1 differential gate (specification)

Status: specified, not run. Every `_score` expectation committed with lot L7
is `lucene-source-derived` (re-derived from the Lucene 9.4.2 / ES 8.6.1 /
Jackson 2.13.3 / JDK 19 sources), none comes from an Elasticsearch run.
This gate is the step that turns them into ES-verified facts.

Partial run: the deces-backend corpus (17 requests) was replayed against
ES 8.6.1 with `b1_oracle --strict-hits` (es-oracle run 46487836465: totals,
order and aggregations 17/17, `_score` bits 11/17) and explained (run
46489311724). The six score gaps and their causes are in 2.1; five are
closed locally by the rewrite model, and the sixth (an index statistics
gap on empty keyword values) is closed locally since `4965ae12`. The
expectations taken from that run are marked `es-8.6.1-explain`. The request
list of section 4 has not been run.

Track: D (matchID). Plan: `plan/mvp-matchid.md`, lot L7.

## 1. What the gate must prove

For every request of section 4, Surch and ES 8.6.1 return:

1. the same HTTP status;
2. the same `hits.total` (`value` and `relation`);
3. the same hit order (`_id` sequence) over the returned window;
4. per hit, the same `_score` **bits** (`f32::to_bits` of the parsed value)
   AND the same `_score` **JSON token text** (e.g. `1.0E-4`, `0.33333334`);
5. the same `max_score` bits and token text (`null` included);
6. stretch axis (reported, not gating yet): byte identity of the whole
   response once `took` is removed. Known gap: Surch serializes hit objects
   with sorted keys (`_id`, `_index`, `_score`, `_source`) where ES writes
   `_index`, `_id`, `_score`, `_source`; `_shards` / `timed_out` order also
   differs. Tracked as a shape gap, not a score gap.

## 2. Reference model implemented by L7 (source locations)

| Concern | Source (tag) | Surch location |
| --- | --- | --- |
| Default similarity is `LegacyBM25Similarity` (keeps the `(k1 + 1)` factor through the boost) | ES v8.6.1 `SimilarityService.java:48-50`, `SimilarityProviders.java:254-261`, `LegacyBM25Similarity.java:66-67` | `surch-search/src/scoring.rs` (`es_legacy_bm25_boost`) |
| `idf`, `avgFieldLength`, `LENGTH_TABLE`, norm cache, `BM25Scorer.score` | Lucene 9.4.2 `BM25Similarity.java:104-111, 123-129, 205-208, 229-252` | `scoring.rs` (`lucene_idf`, `lucene_avg_field_length`, `lucene_norm_inverse`, `lucene_bm25_score`, `Bm25TermScorer`) |
| No norms => encoded norm `1` | Lucene 9.4.2 `LeafSimScorer.java` | `search.rs` `term_bm25_score` |
| Double accumulation then `(float)` | `DisjunctionSumScorer.java:38-43`, `ConjunctionScorer.java:58-63`, `BlockMaxConjunctionScorer.java:206-211`, `WANDScorer.java:522-529`, `BooleanScorer.java:40,138,187` | `scoring.rs` `lucene_double_sum` |
| MUST + SHOULD: float addition | `ReqOptSumScorer.java:260-276` | `scoring.rs` `lucene_req_opt_sum` |
| Scorer selection (pure conjunction / pure disjunction / mix, FILTER-only = `0f`) | `Boolean2ScorerSupplier.java:161-205, 210-264` | `search.rs` `bool_node_score` |
| Query rewrite to the fixpoint (single clause, `MatchNoDocsQuery` clauses, duplicate SHOULD/MUST merged by boost sum, nested disjunctions flattened, SHOULD count vs `minimumNumberShouldMatch`, nested `BoostQuery`, boost 0) — see 2.1 | `IndexSearcher.java:765-774`, `BooleanQuery.java:241-561`, `BoostQuery.java:76-101`, `DisjunctionMaxQuery.java:209-216`, `TermQuery.java:266-268` (`equals`), `Multiset.java:80-84` | `surch-search/src/lucene_rewrite.rs` (`rewrite`), `search.rs` `lucene_query` (query as ES builds it); root `match` fast path: `maxscore_match` |
| Per-segment scorer simplification (SHOULD clause without a scorer skipped; SHOULD scorers == `minimumNumberShouldMatch` => MUST) | `BooleanWeight.java:522-572`, `TermQuery.java:107-110, 133-143` | `search.rs` `PlanBuilder::weigh_bool`, `has_scorer` |
| Boost threading | `BoostQuery.createWeight` (`BoostQuery.java:122-125`, boost * incoming), ES `AbstractQueryBuilder.toQuery:114-121` | `search.rs` `PlanBuilder::weigh` |
| Fuzzy rewrite, per-term boost, top-terms selection, blended df | `FuzzyQuery.java:60-62, 202-207`, `FuzzyTermsEnum.java:248-255`, `FuzzyAutomatonBuilder.java:50-51`, `TopTermsRewrite.java:64-175, 200-214`, `MultiTermQuery.java:163-202`, `BlendedTermQuery.java:138-148, 271-301` | `surch-search/src/fuzzy.rs`, `search.rs` `fuzzy_lucene_query` |
| `function_score` | ES `FunctionScoreQuery.java:223-246, 400-480`, `CombineFunction.java`, `WeightFactorFunction.java:45`, `FieldValueFactorFunction.java:67-199` | `search.rs` `combine_scoring_functions`, `combine_with_boost_mode` |
| `min_score` | ES `MinimumScoreCollector.java:45` (`float >=`) | `search.rs` `below_min_score` |
| Tie order | Lucene `HitQueue.lessThan` (equal score => lower doc id first), `TopScoreDocCollector` | `surch-search/src/topk.rs` `scored_pair_ordering` |
| `_score` text | ES `SearchHit.java:664-667`, `SearchHits.java:185-188`, `JsonXContentGenerator.java:248-254`, Jackson 2.13.3 `UTF8JsonGenerator.java:1035-1046` (`String.valueOf(float)`), JDK 19.0.1 `Float.toString` | `surch-search/src/java_float.rs`, `surch-api/src/es_json.rs` |

Sources were read from `raw.githubusercontent.com` at tags
`apache/lucene releases/lucene/9.4.2`, `elastic/elasticsearch v8.6.1`,
`FasterXML/jackson-core jackson-core-2.13.3`.

### 2.1 `BooleanQuery.rewrite` model (scoring plan)

Every score is computed from one plan per request
(`search.rs` `ScorePlan`): the Lucene query ES builds (`lucene_query`), its
rewrite to the fixpoint (`surch_search::lucene_rewrite::rewrite`), then the
weights with the boosts multiplied top-down (`PlanBuilder`). The reference,
`_source`-backed and merged (batched) paths all evaluate that plan
(`score_for_query` => `plan_score`); the merged pass sums the term leaves of
each disjunction for a whole candidate batch (`batch_term_group`). The root
`match` fast paths (`maxscore_match`, streamed) and the fused conjunction
(`reduce_deces_conjunction`, declined when two leaves are identical) score
shapes the rewrite leaves unchanged.

Rules that change score bits, in the order `BooleanQuery.rewrite` applies
them once the clauses are at their own fixpoint:

1. One clause: the clause itself (`BooleanQuery.java:246-266`).
2. Deduplicate SHOULD clauses by summing their boosts, only when
   `minimumNumberShouldMatch <= 1` (`:397-427`); same for MUST (`:429-459`).
   The `BoostQuery` wrappers are removed, the boosts summed in `double`,
   cast to `float`.
3. Flatten nested disjunctions (`:511-534`): a SHOULD clause that is a
   `BooleanQuery` with only SHOULD clauses and
   `minimumNumberShouldMatch <= 1` is replaced by its clauses. A boosted
   disjunction is a `BoostQuery`: never flattened. The expansion of a
   `FuzzyQuery` (`BlendedTermQuery.BOOLEAN_REWRITE`) is such a disjunction,
   so are a multi-token `match` and the per-token queries of a fuzzy
   `match`.
4. SHOULD count below `minimumNumberShouldMatch`: no match; equal: every
   SHOULD becomes MUST (`:536-558`).

Which `TermQuery` instance survives rule 2 decides the `idf`
(`TermQuery.equals` ignores the `TermStates`, so the exact term and the
same term of a fuzzy expansion, which carries the blended document
frequency, are equal):

- clauses equal as written (same `BoostQuery` wrapper or none): the first
  one in clause order (`Multiset.add` on a `HashMap`, the first key is
  kept). Reproduced. `should: [match F "x", match F fuzzy "x"]` keeps the
  exact frequency; `should: [match F fuzzy "x", match F "x"]` keeps the
  blended one.
- clauses equal only once unwrapped (different boosts, e.g. a term reached
  from two fuzzy tokens with different similarities): the first one met in
  `HashMap` iteration order, which depends on `BytesRef.hashCode`, seeded
  per JVM (`StringHelper.java:139-150`). Not reproducible, ES itself
  varies across restarts; Surch keeps the first in clause order.

ES 8.6.1 evidence (es-oracle run 46489311724, `explain: true` on the top
hit; totals first seen in run 46487836465), `mapping_real.json` +
`slice-10000-backend.ndjson.gz`, `replays/deces_backend.json`:

| Request | ES `_score` | Surch before | Surch now | Cause |
| --- | --- | --- | --- | --- |
| `q_name` | 67.00348 | 66.8868 | 67.00348 | rules 2 + 3 (`PRENOM_NOM:gerard` boost 4.4 n=95, `PRENOM:gerard` boost 4.4 n=117) |
| `q_name_birthdate` | 84.06389 | 83.63121 | 84.06389 | rules 2 + 3 |
| `q_name_typo` | 63.54269 | 63.539127 | 63.54269 | rules 2 + 3 |
| `q_last_name_only` | 24.206966 | 22.229494 | 24.206966 | rules 2 + 3 (`PRENOM_NOM:solques` boost 4.4 n=1) |
| `bulk_link_chunk_50` search 9 | 25.860884 | 25.860886 | 25.860884 | `BooleanWeight.scorerSupplier`: `match NOM "CORUZET"` has no scorer, the remaining SHOULD equals `minimum_should_match: 1` and joins the conjunction sum |
| `adv_name_birthcity_sex` | 123.237144 | 123.23574 | 123.237144 | closed since `4965ae12` (not a rewrite gap): `weight(COMMUNE_NAISSANCE.raw:...)` now has N=10000 in Surch as in ES (the 14 empty-string keyword values count in the field's `docCount`, and postings completion also indexes the `""` term). Its rewrite-dependent nodes match (99.80296, 15.43001) |

"Surch now" is a local run (dev build, same mapping, corpus and bodies);
only the top hit of each request is ES-verified, through the explain run.
Regression test: `crates/surch-api/tests/l7_es_explain_parity.rs`
(expectations marked `es-8.6.1-explain`).

## 3. Environment (both engines)

- ES 8.6.1, single node, index `deces`, `number_of_shards: 1`,
  `number_of_replicas: 0`, mapping `tests/matchid_compat/deces/mapping_real.json`
  (the real `deces_index.yml`).
- Same corpus, bulk-loaded once, no update and no delete (both Lucene and
  Surch count deleted documents in `docFreq` / `docCount` until merged).
- ES: `POST /deces/_forcemerge?max_num_segments=1` then `_refresh`, so
  the Lucene doc id order is one stable sequence.
- Doc id alignment for ties: export the ES order with a `sort: ["_doc"]`
  scroll over `match_all`, and bulk-load Surch in exactly that order
  (internal id = load order). Without this step equal-score hits may be
  ordered differently even when every score matches.
- Corpus sizes: the 1 000-doc slice (`slice-1000.ndjson`) for the first
  run; then the 1.36 M smoke corpus.

## 4. Request list

Each entry is a full `_search` body (deces-backend shapes from
`packages/deces-backend/src/buildRequest.ts` + `queries.ts`, matchID main
`6732755`), run twice: as is, and with `size: 50`. `[x]` names reuse
`tests/matchid_compat/replays/deces_v1.json` entries.

### 4.1 deces-backend shapes

1. Simple full-text, one name (`buildSimpleMatch`, `min_score: 5`,
   `track_total_hits: true`): `bool.must[bool{must[match PRENOMS_NOM
   fuzziness auto], should[match PRENOM_NOM, match PRENOM_NOM fuzziness
   auto]}]`.
2. Simple full-text, two names (adds the `bool{minimum_should_match:1,
   should:[NOM/PRENOMS/PRENOM permutations]}` must clause).
3. Simple full-text, names + date `dd/mm/yyyy` (`function_score` over
   `bool{must:[namesQuery], should:[dateQuery]}`).
4. Simple full-text, date only (root `dateQuery`).
5. Simple full-text with no name and no date (`match_all`).
6. Id lookup `bool.must[match UID]` (`buildIndexMatch`).
7. Advanced search, every single field alone (`buildAdvancedMatch`,
   `function_score{bool{must:[...]}}`): `firstName`, `lastName`, `legalName`,
   `sex`, `birthDate` (exact / `yyyy` prefix / range), `birthCity`,
   `birthDepartment`, `birthCountry`, `deathDate`, `deathAge` (single /
   range), `birthGeoPoint` + distance (`geoPointQuery`).
8. Advanced search, fuzzy name (`nameQuery` with `fuzzy: true`:
   `boost: 2` / `boost: 0.5` bools, `firstNameQuery` `boost: 4` / `boost:
   2` matches, `fuzzyShouldTermQuery` on `.raw`).
9. Advanced search, exact name (`fuzzy: false`, `min_should`).
10. Adaptive block (`buildAdaptativeBlockMatch`, `track_total_hits: false`)
    with first+last name only, + legal name, + birthDate exact (fuzzy 1 +
    `prefix` 4 chars `bool{should, minimum_should_match:1}`), + birthDate
    range, + deathDate exact, + deathDate range.
11. Advanced block (`block.scope` + `block.minimum_match`, `block.should`).
12. Every request of `tests/matchid_compat/replays/deces_v1.json` (30
    entries, scroll pages included).

### 4.2 Unit shapes (one scoring rule each)

13. `match NOM "dupont"` (single term, text, norms).
14. `match NOM "jean pierre"` (SHOULD double sum).
15. `match NOM "jean jean jean"` (duplicate clauses merged, boost 3).
16. `match NOM {query: "jean pierre", operator: "and"}`.
17. `match NOM.raw "DUPONT"` (keyword sub-field: no norms, `freq = 1`).
18. `match AGE_DECES 75` (numeric: constant score 1).
19. `bool{must:[match NOM], should:[match PRENOM]}` (ReqOptSumScorer).
20. `bool{must:[match NOM], should:[match PRENOM], minimum_should_match: 1}`.
21. `bool{should:[match NOM, match PRENOM, match COMMUNE_NAISSANCE]}`.
22. `bool{boost: 2, should:[...]}` and `bool{boost: 0.5, should:[...]}`.
23. `bool{must:[match NOM], should:[prefix DATE_NAISSANCE "1950"]}`.
24. `bool{filter:[match NOM]}` (score `0.0`), `bool{}` (score `1.0`),
    `bool{must:[match_all], filter:[geo_distance]}`.
25. `match NOM {query: "dupond", fuzziness: "auto"}` and `fuzziness: 1`,
    `fuzziness: 2`, `prefix_length: 2`, `max_expansions: 3`, `boost: 2`.
26. `function_score{query: match NOM, boost: 2}` (no function) and with
    `weight`, `field_value_factor{log1p}`, `score_mode: avg`, `boost_mode:
    sum|replace|max`.
27. `min_score` equal to a hit score (kept), one ulp above (dropped).
28. A query whose scores reach `>= 1e7` or `< 1e-3` (e.g. `boost: 1e7`,
    `boost: 1e-6`) to pin the `E` notation of `Float.toString`.

## 5. Comparator specification

Implementation: extend the existing Rust driver
`crates/surch-demo/src/bin/b1_oracle.rs` with a `score` axis (no Python and
no new container image, per the owner rule; Node/TS is the only other
accepted stack).

Per request:

1. POST the body to both engines (`--url-surch`, `--url-es`), keep the
   raw response bytes.
2. Parse both responses with a parser that preserves the raw number token
   (`serde_json` with `arbitrary_precision`, or a token scan of the bytes):
   for every hit keep `(_id, raw _score token, f32 bits)`.
3. Compare status, `hits.total`, the `_id` sequence, then per position
   the `_score` token text and bits, then `max_score`.
4. On the first hit whose score differs, re-run the request on ES with
   `"explain": true` (or `GET /deces/_explain/{id}`) and on Surch with
   the same body; extract from the ES explanation tree the leaves `boost`,
   `idf` (`n`, `N`), `tf` (`freq`, `k1`, `b`, `dl`, `avgdl`) of every
   `weight(...)` node, recompute each term score with the L7 kernel
   (`surch_search::scoring`), and report the first leaf whose value Surch
   would compute differently (statistics gap: `N`, `n`, `avgdl`, `dl`;
   rewrite gap: missing/extra `weight(...)` term, fuzzy boost; combination
   gap: sum of leaves vs node value).
5. Stretch axis: byte compare after deleting the `"took":<n>,` token.

Outputs:

- `target/bench-reports/l7-score-gate.json` — machine envelope
  `surch.bench.l7_score_gate.v1`: per request `{name, status, total,
  order_ok, score_mismatches: [{pos, id, es_token, surch_token, es_bits,
  surch_bits, explain_leaf}], max_score_ok, bytes_identical}`.
- `target/bench-reports/l7-score-gate.md` — human summary: one row per
  request (pass/fail), the first mismatch per failing request with its
  explanation leaf, and totals.
- Exit code 0 iff every request passes axes 1-5 (axis 6 is reported only).

## 6. Residual risks known before the run

- `Math.log` (HotSpot intrinsic) vs Rust `f64::ln` (glibc) may differ by
  one `f64` ulp; visible only when the idf sits on an `f32` rounding
  boundary (~2^-29 per term).
- Boost products: directly nested `BoostQuery` objects are merged at
  rewrite time like Lucene (`(a * b) * incoming`, `BoostQuery.java:84-87`);
  boosts separated by a `BooleanQuery` multiply top-down in both engines.
  All deces-backend boosts (2, 0.5, 4, 2) are powers of two.
- SHOULD/MUST deduplication across different boosts (a term reached from
  two fuzzy tokens with different similarities): the surviving `TermQuery`
  instance, hence the document frequency, follows a JVM-seeded `HashMap`
  order in ES (see 2.1); Surch keeps the first in clause order. Not seen in
  the deces-backend corpus.
- Clause order after a rewrite follows first occurrences in Surch, hash
  order in Lucene; it only feeds `double` sums of `float` scores (exact
  unless the scores span more than ~2^29).
- `BooleanQuery.rewrite` rules not modelled (no effect on the score of a
  matching document, they can only change which clause is "single" in
  corner cases): duplicate FILTER / MUST_NOT, FILTER also MUST or match-all,
  FILTER also SHOULD, single MUST `match_all` with filters.
- Scorer presence is known for term clauses only (term in the dictionary);
  a constant-score SHOULD clause (prefix, range, geo, numeric `match`) is
  assumed to have a scorer. ES skips e.g. a `prefix` without any matching
  term, which can turn the other SHOULD clauses into MUST. Term presence is
  index-wide, per segment in Lucene (the gate force-merges to one segment).
- Keyword field `docCount` (closed since `4965ae12`): like ES/Lucene, Surch
  counts a document whose keyword value (including `.raw` sub-fields) is
  the empty string after normalization in the field's `docCount` /
  `sumTotalTermFreq` (`keyword_value_count` in
  `crates/surch-index/src/document_index.rs`) and indexes the `""` term
  (`COMMUNE_NAISSANCE.raw`: N=10000 on the 10k slice, closing
  `adv_name_birthcity_sex` at 123.237144 in
  `crates/surch-api/tests/l7_es_explain_parity.rs`).
- `match_phrase` is scored bag-of-words (not a Lucene `PhraseQuery`); not
  emitted by deces-backend.
- A root `match_all` hit carries no `_score` in Surch (ES: `1.0`); the
  deces-backend wraps it in `bool.must`, which is scored `1.0`.
- `fuzzy` (term-level query) analyses its value and ANDs the tokens; ES
  takes one raw term. Not emitted by deces-backend (it uses `match` +
  `fuzziness`).
- A keyword value repeated inside one document: Lucene counts unique
  terms for `sumTotalTermFreq`; Surch counts values.
- Multi-shard indices: scores are per-shard statistics in ES; the gate
  assumes one shard.
- Index statistics of indices persisted before L7: keyword fields and
  sub-fields carry no `sumTotalTermFreq`/stats (avgdl falls back to 1.0;
  sub-fields score 0) until reindexed.
