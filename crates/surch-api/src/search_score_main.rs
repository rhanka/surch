// Frozen generic scorer from main at fb05b83. Candidate resolution and
// response construction still run through the live search paths.
use super::*;
use surch_index::postings::{BlockMeta, BLOCK_SIZE};

/// `_score` of a document the caller already knows matches `query` (a
/// candidate of the exact or `_source`-verified match set), as ES 8.6.1
/// computes it — see [`plan_score`]. Returned as the `f32` score widened to
/// `f64` (exact). A required clause whose score cannot be evaluated from the
/// scoring context (no term statistics) contributes `0.0`.
///
/// The score comes from the plan the context compiled for its query
/// ([`ScorePlan`]); a `query` that is not the one the context was built
/// for is compiled on the spot (same result, no merged pass).
pub(super) fn score_for_query(
    query: &SearchQuery,
    internal_doc_id: u32,
    scoring_context: &SearchScoringContext<'_>,
    source: Option<&Value>,
) -> f64 {
    let score = match scoring_context.plan_for(query) {
        Some(plan) => plan_score(&plan.root, internal_doc_id, scoring_context, source, true),
        None => {
            let plan = ScorePlan::build(query, scoring_context, false);
            plan_score(&plan.root, internal_doc_id, scoring_context, source, true)
        }
    };
    f64::from(score.unwrap_or(0.0))
}

/// L7: payload of the queries [`surch_search::lucene_rewrite`] does not look
/// into (none of them is a Lucene `BooleanQuery`).
#[derive(Clone, Debug, PartialEq)]
enum PlanLeaf {
    /// Constant-score query (`ConstantScoreWeight`: score = boost):
    /// multi-term rewrites (`CONSTANT_SCORE_REWRITE`), `TermInSetQuery`,
    /// point / doc-values ranges, geo and `exists` queries.
    Constant(SearchQuery),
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
        // Unified term guard, mirrored from the live scorer: a
        // raw-empty term leaf contributes nothing.
        SearchQuery::SpanTerm { .. } | SearchQuery::SpanFirst { .. } => LuceneQuery::Opaque {
            payload: PlanLeaf::Unscorable,
            inner: None,
        },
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
            // PR #33 added `minimum_should_match_declared`: a shortcut gate
            // only, never read by the scorer, so the frozen copy ignores it
            // as main's own `lucene_query` does.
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
            // PR #33 added `min_score_declared`: a shortcut gate only, never
            // read by the scorer, so the frozen copy ignores it as main's own
            // `lucene_query` does.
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
                .filter_map(|scored| ctx.term_stats(field, &scored.term))
                .map(|stats| stats.doc_freq)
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

/// `TermWeight` (or the constant-score weight of a point query): `boost`
/// is the product of every enclosing boost, `doc_freq` the blended document
/// frequency of a fuzzy expansion.
#[derive(Debug)]
struct TermNode {
    field: String,
    term: String,
    boost: f32,
    doc_freq: Option<u64>,
    kind: FieldScoringKind,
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
    /// Number of `BoolNode::group` slots.
    groups: usize,
}

impl ScorePlan {
    /// `batched` reserves a merged-pass slot for every disjunction of at
    /// least two term leaves.
    fn build(query: &SearchQuery, ctx: &SearchScoringContext<'_>, batched: bool) -> Self {
        let mut builder = PlanBuilder {
            ctx,
            batched,
            groups: 0,
        };
        let root = builder.weigh(rewrite(lucene_query(query, ctx)), 1.0);
        Self {
            root,
            groups: builder.groups,
        }
    }
}

struct PlanBuilder<'c, 'a> {
    ctx: &'c SearchScoringContext<'a>,
    batched: bool,
    groups: usize,
}

impl PlanBuilder<'_, '_> {
    fn weigh(&mut self, query: PlanQuery, boost: f32) -> ScoreNode {
        match query {
            LuceneQuery::Term {
                field,
                term,
                doc_freq,
            } => {
                let kind = field_scoring_kind(self.ctx.mapping(), &field);
                ScoreNode::Term(TermNode {
                    field,
                    term,
                    boost,
                    doc_freq,
                    kind,
                })
            }
            LuceneQuery::Boost { query, boost: own } => self.weigh(*query, own * boost),
            LuceneQuery::ConstantZero(query) => {
                ScoreNode::Zero(Box::new(self.weigh(*query, boost)))
            }
            LuceneQuery::DisMax(disjuncts) => ScoreNode::DisMax(self.weigh_all(disjuncts, boost)),
            LuceneQuery::MatchAll => ScoreNode::MatchAll { boost },
            LuceneQuery::MatchNone => ScoreNode::MatchNone,
            LuceneQuery::Opaque { payload, inner } => match payload {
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
        live_should.retain(|clause| has_scorer(clause, self.ctx));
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
        // The merged pass only tells whether ANY term leaf matched.
        let group =
            (self.batched && should_terms.len() >= 2 && minimum_should_match <= 1).then(|| {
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
fn has_scorer(node: &ScoreNode, ctx: &SearchScoringContext<'_>) -> bool {
    match node {
        ScoreNode::Term(term) => match term.kind {
            FieldScoringKind::Constant => true,
            FieldScoringKind::Bm25 { .. } => ctx
                .term_stats(&term.field, &term.term)
                .is_some_and(|stats| stats.doc_freq > 0),
        },
        ScoreNode::Bool(bool_node) => {
            let should_count = bool_node.should_terms.len() + bool_node.should.len();
            bool_node
                .must
                .iter()
                .chain(bool_node.filter.iter())
                .all(|clause| has_scorer(clause, ctx))
                && (!bool_node.must.is_empty() || !bool_node.filter.is_empty() || should_count > 0)
                && should_count >= bool_node.minimum_should_match
        }
        ScoreNode::DisMax(disjuncts) => disjuncts.iter().any(|clause| has_scorer(clause, ctx)),
        ScoreNode::Zero(inner) | ScoreNode::FunctionScore { inner, .. } => has_scorer(inner, ctx),
        ScoreNode::MatchAll { .. } | ScoreNode::Constant { .. } => true,
        ScoreNode::MatchNone => false,
    }
}

/// Score of one term leaf for `doc`: constant-score for numeric / `date`
/// fields, ES legacy BM25 otherwise.
fn term_node_score(ctx: &SearchScoringContext<'_>, term: &TermNode, doc: u32) -> Option<f32> {
    match term.kind {
        FieldScoringKind::Constant => {
            (ctx.term_freq(&term.field, &term.term, doc) > 0).then_some(term.boost)
        }
        FieldScoringKind::Bm25 { docs_only } => term_bm25_score(
            ctx,
            &term.field,
            &term.term,
            doc,
            term.boost,
            term.doc_freq,
            docs_only,
        ),
    }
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
fn plan_score(
    node: &ScoreNode,
    doc: u32,
    ctx: &SearchScoringContext<'_>,
    source: Option<&Value>,
    required: bool,
) -> Option<f32> {
    match node {
        ScoreNode::Term(term) => term_node_score(ctx, term, doc),
        ScoreNode::DisMax(disjuncts) => disjuncts
            .iter()
            .filter_map(|clause| plan_score(clause, doc, ctx, source, false))
            .reduce(f32::max),
        ScoreNode::Zero(inner) => {
            if required {
                return Some(0.0);
            }
            plan_score(inner, doc, ctx, source, false).map(|_| 0.0)
        }
        ScoreNode::MatchAll { boost } => Some(*boost),
        ScoreNode::MatchNone => None,
        ScoreNode::Bool(bool_node) => bool_node_score(bool_node, doc, ctx, source, required),
        ScoreNode::FunctionScore {
            inner,
            functions,
            score_mode,
            boost_mode,
        } => {
            let sub_score = plan_score(inner, doc, ctx, source, required)?;
            if functions.is_empty() {
                // `CustomBoostFactorScorer.score` l.408-410: no function =>
                // the sub-query score.
                return Some(sub_score);
            }
            let factor = combine_scoring_functions(
                functions,
                *score_mode,
                source,
                ctx.mapping(),
                &ctx.fuzzy_expansions,
            );
            Some(combine_with_boost_mode(sub_score, factor, *boost_mode))
        }
        ScoreNode::Constant { query, boost } => {
            if required {
                return Some(*boost);
            }
            // Link lot 2: an exact prefix matches iff its postings hold the
            // document (the ES predicate), with or without `_source`.
            if let SearchQuery::Prefix { field, value } = query {
                if let Some(postings) = ctx.exact_prefixes.get(&prefix_clause_key(field, value)) {
                    return postings
                        .as_ref()
                        .is_some_and(|set| set.contains(doc))
                        .then_some(*boost);
                }
            }
            match source {
                Some(source) => query_matches(query, source, ctx.mapping()).then_some(*boost),
                // Unknown without `_source`: `scoring_needs_source` routes
                // every query with such a clause to a `_source`-backed path.
                None => Some(*boost),
            }
        }
    }
}

fn bool_node_score(
    node: &BoolNode,
    doc: u32,
    ctx: &SearchScoringContext<'_>,
    source: Option<&Value>,
    required: bool,
) -> Option<f32> {
    let mut must_scores = Vec::with_capacity(node.must.len());
    for clause in &node.must {
        match plan_score(clause, doc, ctx, source, required) {
            Some(score) => must_scores.push(score),
            None if required => must_scores.push(0.0),
            None => return None,
        }
    }
    if !required {
        for clause in &node.filter {
            plan_score(clause, doc, ctx, source, false)?;
        }
        if node
            .must_not
            .iter()
            .any(|clause| plan_score(clause, doc, ctx, source, false).is_some())
        {
            return None;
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
    // Optional part: one `double` accumulator over the matching SHOULD
    // clauses (DisjunctionSumScorer.java:38-43, WANDScorer.java:522-529).
    let (mut should_sum, mut should_matches) =
        match node.group.and_then(|group| ctx.batched_group(group, doc)) {
            // MVP L1c: the term leaves were summed for the whole candidate
            // batch in one walk of their postings (same order).
            Some((sum, hit)) => (sum, usize::from(hit)),
            None => {
                let mut sum = 0.0_f64;
                let mut matches = 0_usize;
                for term in &node.should_terms {
                    if let Some(score) = term_node_score(ctx, term, doc) {
                        sum += f64::from(score);
                        matches += 1;
                    }
                }
                (sum, matches)
            }
        };
    for clause in &node.should {
        if let Some(score) = plan_score(clause, doc, ctx, source, should_required) {
            should_sum += f64::from(score);
            should_matches += 1;
        }
    }
    if !required && should_matches < effective_msm {
        return None;
    }
    let required_score = (!must_scores.is_empty()).then(|| lucene_double_sum(must_scores));
    let optional_score = (should_matches > 0).then_some(should_sum as f32);
    if should_count == 0 {
        // Pure conjunction (or FILTER / MUST_NOT only: score 0).
        return Some(required_score.unwrap_or(0.0));
    }
    if !has_required {
        // Pure disjunction.
        return Some(optional_score.unwrap_or(0.0));
    }
    Some(lucene_req_opt_sum(
        required_score.unwrap_or(0.0),
        optional_score,
    ))
}

/// Lucene `TermQuery` score of one analysed `token` of `field` (ES legacy
/// BM25, `f32`). `doc_freq` overrides the term's own document frequency (the
/// blended frequency of a fuzzy rewrite). `docs_only`: `IndexOptions.DOCS`
/// fields (keyword) score with `freq = 1`.
fn term_bm25_score(
    ctx: &SearchScoringContext<'_>,
    field: &str,
    token: &str,
    doc: u32,
    boost: f32,
    doc_freq: Option<u64>,
    docs_only: bool,
) -> Option<f32> {
    let field_stats = ctx.field_stats(field)?;
    let term_stats = ctx.term_stats(field, token)?;
    let term_freq = term_stats.term_freq(doc);
    if term_freq == 0 {
        return None;
    }
    let doc_freq = doc_freq.unwrap_or(term_stats.doc_freq);
    if field_stats.doc_count == 0 || doc_freq == 0 || doc_freq > field_stats.doc_count {
        return None;
    }
    let doc_len = if field_stats.norms_enabled {
        field_stats.doc_len(doc)?
    } else {
        // `LeafSimScorer.getNormValue`: no norms => encoded norm `1L`.
        1
    };
    let freq = if docs_only { 1 } else { term_freq };
    let scorer = Bm25TermScorer::with_boost(
        Bm25Config::default(),
        field_stats.doc_count,
        doc_freq,
        field_stats.avg_doc_len,
        boost,
    )
    .ok()?;
    Some(scorer.score_f32(freq, doc_len))
}

/// MVP L1c: call `visit(slot, posting)` for every `ids[slot] ==
/// doc_ids[posting]` (both ascending), galloping through the longer list.
fn for_each_common_doc(ids: &[u32], doc_ids: &[u32], mut visit: impl FnMut(usize, usize)) {
    fn gallop(list: &[u32], from: usize, target: u32) -> usize {
        if from >= list.len() || list[from] >= target {
            return from;
        }
        let mut low = from;
        let mut step = 1;
        while low + step < list.len() && list[low + step] < target {
            low += step;
            step *= 2;
        }
        let high = (low + step).min(list.len());
        low + 1 + list[low + 1..high].partition_point(|&doc| doc < target)
    }
    if ids.len() <= doc_ids.len() {
        let mut posting = 0;
        for (slot, &doc) in ids.iter().enumerate() {
            posting = gallop(doc_ids, posting, doc);
            if posting >= doc_ids.len() {
                return;
            }
            if doc_ids[posting] == doc {
                visit(slot, posting);
            }
        }
    } else {
        let mut slot = 0;
        for (posting, &doc) in doc_ids.iter().enumerate() {
            slot = gallop(ids, slot, doc);
            if slot >= ids.len() {
                return;
            }
            if ids[slot] == doc {
                visit(slot, posting);
            }
        }
    }
}

/// MVP L1c: per document of a candidate batch, the `double` sum of the
/// matching term leaves of one disjunction and whether any matched.
#[derive(Debug, Default)]
struct GroupBatch {
    sums: Vec<f64>,
    hits: Vec<bool>,
}

/// MVP L1c: [`term_node_score`] of every term of a disjunction for every
/// document of `ids` (ascending) at once. Each term's postings are walked
/// once against the batch, accumulating per document in clause order (the
/// order [`bool_node_score`] sums them in): bit-identical to the
/// per-document scorer, without its per-document `binary_search` x terms.
fn batch_term_group(ctx: &SearchScoringContext<'_>, terms: &[TermNode], ids: &[u32]) -> GroupBatch {
    let mut sums = vec![0.0_f64; ids.len()];
    let mut hits = vec![false; ids.len()];
    for term in terms {
        let Some(term_stats) = ctx.term_stats(&term.field, &term.term) else {
            continue;
        };
        match term.kind {
            FieldScoringKind::Constant => {
                for_each_common_doc(ids, term_stats.doc_ids, |slot, posting| {
                    if term_stats.freqs[posting] > 0 {
                        sums[slot] += f64::from(term.boost);
                        hits[slot] = true;
                    }
                });
            }
            FieldScoringKind::Bm25 { docs_only } => {
                // Same guards as `term_bm25_score`.
                let Some(field_stats) = ctx.field_stats(&term.field) else {
                    continue;
                };
                let doc_freq = term.doc_freq.unwrap_or(term_stats.doc_freq);
                if field_stats.doc_count == 0 || doc_freq == 0 || doc_freq > field_stats.doc_count {
                    continue;
                }
                let Ok(scorer) = Bm25TermScorer::with_boost(
                    Bm25Config::default(),
                    field_stats.doc_count,
                    doc_freq,
                    field_stats.avg_doc_len,
                    term.boost,
                ) else {
                    continue;
                };
                for_each_common_doc(ids, term_stats.doc_ids, |slot, posting| {
                    let term_freq = u64::from(term_stats.freqs[posting]);
                    if term_freq == 0 {
                        return;
                    }
                    let doc_len = if field_stats.norms_enabled {
                        match field_stats.doc_len(ids[slot]) {
                            Some(doc_len) => doc_len,
                            None => return,
                        }
                    } else {
                        1
                    };
                    let freq = if docs_only { 1 } else { term_freq };
                    sums[slot] += f64::from(scorer.score_f32(freq, doc_len));
                    hits[slot] = true;
                });
            }
        }
    }
    GroupBatch { sums, hits }
}

/// MVP L1c: every merged-pass slot of the plan with its term leaves.
fn collect_term_groups<'p>(node: &'p ScoreNode, out: &mut Vec<(usize, &'p [TermNode])>) {
    match node {
        ScoreNode::Bool(bool_node) => {
            if let Some(group) = bool_node.group {
                out.push((group, bool_node.should_terms.as_slice()));
            }
            for clause in bool_node
                .must
                .iter()
                .chain(bool_node.filter.iter())
                .chain(bool_node.must_not.iter())
                .chain(bool_node.should.iter())
            {
                collect_term_groups(clause, out);
            }
        }
        ScoreNode::DisMax(disjuncts) => {
            for clause in disjuncts {
                collect_term_groups(clause, out);
            }
        }
        ScoreNode::Zero(inner) | ScoreNode::FunctionScore { inner, .. } => {
            collect_term_groups(inner, out);
        }
        ScoreNode::Term(_)
        | ScoreNode::MatchAll { .. }
        | ScoreNode::MatchNone
        | ScoreNode::Constant { .. } => {}
    }
}

// Own the disk decode in the reference context, so the test hook can
// carry the context through the same request entry points as the live scorer.
#[derive(Debug)]
struct DecodedTerm {
    doc_freq: u64,
    doc_ids: Vec<u32>,
    freqs: Vec<u32>,
    block_metas: Vec<BlockMeta>,
}

/// Per-query scoring context. Borrows everything it can from the live
/// index through a single [`IndexReader`] guard (optimisations #7 + #8):
///
/// * `mapping` is borrowed (`&'a IndexMapping`) instead of cloned per
///   query.
/// * `term_stats_by_field` holds zero-copy [`TermScoringView`]s — the
///   postings + block metas are borrowed straight out of the term
///   dictionary, so the prior per-token deep copy into owned
///   `Vec<(u32, u64)>` / `Vec<BlockMeta>` is gone (#7).
///
/// `field_stats_by_field` now borrows zero-copy too: a [`FieldScoringStats`]
/// is built once per query *per field*, and its `doc_len` slice points
/// straight at the live index's dense per-doc length array (no per-query copy
/// of the whole corpus length vector). The scalar fields (doc_count, avg, …)
/// are tiny and stay by value.
#[derive(Debug, Default)]
pub(super) struct SearchScoringContext<'a> {
    mapping: Option<&'a IndexMapping>,
    field_stats_by_field: BTreeMap<String, FieldScoringStats<'a>>,
    term_stats_by_field: BTreeMap<String, BTreeMap<String, TermScoringView<'a>>>,
    decoded_terms: BTreeMap<String, BTreeMap<String, DecodedTerm>>,
    /// MVP L1: per fuzzy clause (keyed by [`fuzzy_clause_key`]), the
    /// expansions of each analysed token, resolved once per query. Their
    /// terms' stats live in `term_stats_by_field` like any other token.
    fuzzy_expansions: PreparedFuzzyExpansions,
    /// Link lot 2: per `prefix` clause that [`prefix_is_exact`] accepts
    /// (keyed by [`prefix_clause_key`]), its postings (`None`: no document
    /// holds the prefix). A non-required such clause scores by membership.
    pub(super) exact_prefixes: HashMap<String, Option<surch_index::document_index::PrefixSet<'a>>>,
    /// L7: the scoring plan of the query the context was built for, and
    /// that query's address (see [`Self::plan_for`]).
    plan: Option<ScorePlan>,
    plan_query: usize,
    /// MVP L1c: per `BoolNode::group` slot of `plan`, the merged sum of its
    /// term leaves for every id of `batch_ids` ([`batch_term_group`]),
    /// filled by [`Self::prepare_batch`]. Empty when no batch is prepared.
    group_batch: Vec<GroupBatch>,
    /// MVP L1c: the ascending ids the batch was computed for.
    batch_ids: Vec<u32>,
    /// MVP L1c: position in `batch_ids` of the document being scored,
    /// set by the scoring loop ([`Self::set_batch_slot`]).
    batch_slot: std::cell::Cell<usize>,
}

impl<'a> SearchScoringContext<'a> {
    /// Link lot 3: [`Self::new`] reusing the fuzzy expansions candidate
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
    pub(super) fn new_prepared(
        reader: &IndexReader<'a>,
        query: &SearchQuery,
        prepared: Option<&PreparedFuzzyExpansions>,
        prepared_prefixes: Option<&PreparedExactPrefixes>,
    ) -> Result<Self, OpenSearchError> {
        let mut context = Self::load(reader, query, prepared)?;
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
        context.plan = Some(ScorePlan::build(query, &context, true));
        context.plan_query = std::ptr::from_ref(query) as usize;
        Ok(context)
    }

    /// The statistics [`Self::new`] scores with: field stats, the postings
    /// of every query term and the fuzzy expansions.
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
        for clause in fuzzy_clauses {
            let SearchQuery::Fuzzy {
                field,
                value,
                fuzziness,
                prefix_length,
                max_expansions,
                transpositions,
                ..
            } = clause
            else {
                continue;
            };
            let Some(key) = fuzzy_clause_key(clause) else {
                continue;
            };
            if fuzzy_expansions.contains_key(&key) {
                continue;
            }
            let expansions = match prepared.and_then(|prepared| prepared.get(&key)) {
                Some(expansions) => expansions.as_ref().clone(),
                None => reader
                    .fuzzy_expansions(
                        field,
                        value,
                        fuzzy_config(*fuzziness, *prefix_length, *max_expansions, *transpositions),
                    )
                    .map_err(|error| term_read_error(reader.index_name(), field, value, error))?,
            };
            let terms = field_tokens.entry(field.clone()).or_default();
            for expansion in &expansions {
                terms.extend(expansion.terms.iter().map(|scored| scored.term.clone()));
            }
            fuzzy_expansions.insert(key, std::sync::Arc::new(expansions));
        }
        field_tokens.retain(|_, tokens| !tokens.is_empty());
        if field_tokens.is_empty() {
            return Ok(Self {
                mapping: Some(mapping),
                fuzzy_expansions,
                ..Self::default()
            });
        }

        let mut field_stats_by_field = BTreeMap::new();
        for field in field_tokens.keys() {
            if let Some(stats) = reader.field_scoring_stats(field) {
                field_stats_by_field.insert(field.clone(), stats);
            }
        }

        let mut term_stats_by_field =
            BTreeMap::<String, BTreeMap<String, TermScoringView<'a>>>::new();
        let mut decoded_terms = BTreeMap::<String, BTreeMap<String, DecodedTerm>>::new();
        if reader.postings_disk_backed() {
            // Lot C `C1b` sous-pas 2: disk-backed path — `reader.term_scoring_view`
            // (the RAM branch below) reads the RAM `doc_ids_flat`/`freqs_flat`
            // channels, intentionally empty under disk mode (see
            // `FieldPostings`'s doc comment in surch-index). Decode every
            // needed term's FULL postings into `arena` instead (design
            // decision: "matérialisation terme-entier dans l'arène, simple,
            // parité triviale" — v2 can go block-lazy here if the gate serres).
            //
            for (field, tokens) in field_tokens {
                for token in tokens {
                    let Some((doc_ids, freqs)) = reader
                        .decode_term_for_scoring_checked(&field, &token)
                        .map_err(|error| {
                            term_read_error(reader.index_name(), &field, &token, error)
                        })?
                    else {
                        continue;
                    };
                    let block_metas: Vec<BlockMeta> = freqs
                        .chunks(BLOCK_SIZE)
                        .map(|chunk| BlockMeta {
                            max_term_freq: chunk.iter().copied().max().unwrap_or(0),
                        })
                        .collect();
                    // Raw dictionary df matches raw `field_stats.doc_count`
                    // (ES/Lucene rule: both include deleted docs until merge).
                    let doc_freq = reader
                        .candidate_term_cost(&field, &token)
                        .unwrap_or(doc_ids.len() as u64);
                    decoded_terms.entry(field.clone()).or_default().insert(
                        token,
                        DecodedTerm {
                            doc_freq,
                            doc_ids,
                            freqs,
                            block_metas,
                        },
                    );
                }
            }
        } else {
            for (field, tokens) in field_tokens {
                let token_stats = term_stats_by_field.entry(field.clone()).or_default();
                for token in tokens {
                    let view =
                        reader
                            .term_scoring_view_checked(&field, &token)
                            .map_err(|error| {
                                term_read_error(reader.index_name(), &field, &token, error)
                            })?;
                    token_stats.insert(token, view);
                }
            }
        }

        Ok(Self {
            mapping: Some(mapping),
            field_stats_by_field,
            term_stats_by_field,
            decoded_terms,
            fuzzy_expansions,
            ..Self::default()
        })
    }

    /// MVP L1c: sum the term leaves of every disjunction of the plan (the
    /// fuzzy expansions, flattened or not) for all of `ids` (ascending,
    /// the order the caller then scores them in) in one merged pass each.
    /// The caller announces each document's position with
    /// [`Self::set_batch_slot`]; a document scored out of that order falls
    /// back to the per-document scorer (same result).
    pub(super) fn prepare_batch(&mut self, query: &SearchQuery, ids: &[u32]) {
        if fuzzy_batch_disabled()
            || ids.len() < FUZZY_BATCH_MIN_IDS
            || !ids.windows(2).all(|pair| pair[0] < pair[1])
        {
            return;
        }
        let Some(plan) = self.plan_for(query) else {
            return;
        };
        if plan.groups == 0 {
            return;
        }
        let mut groups = Vec::with_capacity(plan.groups);
        collect_term_groups(&plan.root, &mut groups);
        let mut batch: Vec<GroupBatch> = Vec::new();
        batch.resize_with(plan.groups, GroupBatch::default);
        for (group, terms) in groups {
            batch[group] = batch_term_group(self, terms, ids);
        }
        self.group_batch = batch;
        self.batch_ids = ids.to_vec();
        self.batch_slot.set(0);
    }

    /// L7: the plan compiled by [`Self::new`], when `query` is the query
    /// the context was built for.
    fn plan_for(&self, query: &SearchQuery) -> Option<&ScorePlan> {
        self.plan
            .as_ref()
            .filter(|_| self.plan_query == std::ptr::from_ref(query) as usize)
    }

    /// MVP L1c: `ids[slot]` (of [`Self::prepare_batch`]) is scored next.
    pub(super) fn set_batch_slot(&self, slot: usize) {
        self.batch_slot.set(slot);
    }

    /// MVP L1c: the merged `(sum, any match)` of the term leaves of the
    /// plan's `group` slot for `doc`, when `doc` is the announced batch
    /// document.
    fn batched_group(&self, group: usize, doc: u32) -> Option<(f64, bool)> {
        let batch = self.group_batch.get(group)?;
        let slot = self.batch_slot.get();
        (self.batch_ids.get(slot) == Some(&doc)).then(|| (batch.sums[slot], batch.hits[slot]))
    }

    /// The index mapping. Empty/default mapping when the index was absent
    /// (mirrors the old `state.index_mapping(index).unwrap_or_default()`).
    pub(super) fn mapping(&self) -> &IndexMapping {
        self.mapping.unwrap_or(&EMPTY_MAPPING)
    }

    pub(super) fn field_stats(&self, field: &str) -> Option<&FieldScoringStats<'a>> {
        self.field_stats_by_field.get(field)
    }

    pub(super) fn term_stats(&self, field: &str, token: &str) -> Option<TermScoringView<'_>> {
        if let Some(decoded) = self
            .decoded_terms
            .get(field)
            .and_then(|tokens| tokens.get(token))
        {
            return Some(TermScoringView {
                doc_freq: decoded.doc_freq,
                doc_ids: &decoded.doc_ids,
                freqs: &decoded.freqs,
                block_metas: &decoded.block_metas,
            });
        }
        self.term_stats_by_field.get(field)?.get(token).copied()
    }

    /// Term frequency of `(field, token)` in `doc` (0 when absent or when
    /// the term's statistics were not loaded).
    fn term_freq(&self, field: &str, token: &str, doc: u32) -> u64 {
        self.term_stats(field, token)
            .map_or(0, |stats| stats.term_freq(doc))
    }
}
