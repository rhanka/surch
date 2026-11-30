//! L7: the part of Lucene 9.4.2 query rewriting that changes `_score` bits.
//!
//! `IndexSearcher.rewrite` (IndexSearcher.java:765-774) calls
//! `Query.rewrite` until the query stops changing. For a `BooleanQuery`
//! (BooleanQuery.java:241-561) each pass first rewrites the clauses
//! (l.269-311) and returns if one changed, so the rules below only ever see
//! clauses that are already at their fixpoint: [`rewrite`] therefore works
//! bottom-up and loops on each node until no rule applies.
//!
//! Modelled rules (the ones that change the scorer tree, hence the sums):
//!
//! * empty query => `MatchNoDocsQuery` (l.242-244);
//! * single clause => the clause itself (l.246-266);
//! * a `MatchNoDocsQuery` clause is dropped (SHOULD / MUST_NOT) or replaces
//!   the whole query (MUST / FILTER) (l.289-300);
//! * "Deduplicate SHOULD clauses by summing up their boosts" (l.397-427,
//!   only when `minimumNumberShouldMatch <= 1`) and the MUST twin
//!   (l.429-459);
//! * "Flatten nested disjunctions" (l.511-534): a SHOULD clause that is a
//!   pure-SHOULD `BooleanQuery` with `minimumNumberShouldMatch <= 1`
//!   (`isPureDisjunction`, l.179-181) is replaced by its clauses. A boosted
//!   disjunction is a `BoostQuery`, not a `BooleanQuery`: it is not
//!   flattened;
//! * SHOULD count below / equal to `minimumNumberShouldMatch` (l.536-558);
//! * `BoostQuery.rewrite` (BoostQuery.java:76-101): boost `1` unwrapped,
//!   nested boosts multiplied, boost `0` => constant score `0`;
//! * `DisjunctionMaxQuery.rewrite` (DisjunctionMaxQuery.java:209-216).
//!
//! Not modelled (no effect on the score of a matching document): duplicate
//! FILTER / MUST_NOT removal (l.313-331), MUST also MUST_NOT (l.333-343),
//! FILTER also MUST or match-all (l.345-367), FILTER also SHOULD (l.369-395),
//! single MUST `MatchAllDocsQuery` with filters (l.461-509).
//!
//! # Which instance survives a deduplication
//!
//! `TermQuery.equals` compares the term only (TermQuery.java:266-268), not
//! the `TermStates`, so the exact `TermQuery(t)` and the `TermQuery(t)` of a
//! fuzzy expansion (blended document frequency, `BlendedTermQuery.rewrite`
//! l.271-301) are equal, and the surviving instance decides the `idf`.
//!
//! * Clauses equal as written (same wrapper, e.g. two unboosted
//!   `TermQuery`): the clause sets are `Multiset`s backed by a `HashMap`
//!   (BooleanQuery.java:150-157, Multiset.java:80-84); `HashMap.put` on an
//!   existing key keeps the first key, i.e. the first clause in clause
//!   order. Deterministic, reproduced here.
//! * Clauses equal only once their `BoostQuery` wrappers are removed
//!   (different boosts): the survivor is the first one met while iterating
//!   that `HashMap`, whose order depends on `BytesRef.hashCode`, seeded per
//!   JVM (`StringHelper.GOOD_FAST_HASH_SEED`, StringHelper.java:139-150).
//!   Elasticsearch itself is not reproducible there; this module keeps the
//!   first clause in clause order.
//!
//! Clause order inside the rewritten query follows the first occurrences
//! here (hash order in Lucene). It only feeds `double` sums of `float`
//! scores, which are exact for any realistic score range.

/// A Lucene query as far as rewriting and score combination are concerned.
/// `L` is the payload of the queries this module does not look into.
#[derive(Clone, Debug, PartialEq)]
pub enum LuceneQuery<L> {
    /// `TermQuery` (or a point query on the same field/value). `doc_freq`
    /// is the document frequency of a pre-built `TermStates` (the blended
    /// frequency of a fuzzy expansion); `None` reads the term's own.
    Term {
        field: String,
        term: String,
        doc_freq: Option<u64>,
    },
    /// `BoostQuery`.
    Boost {
        query: Box<LuceneQuery<L>>,
        boost: f32,
    },
    /// `BoostQuery(ConstantScoreQuery(query), 0f)`: matches like `query`,
    /// scores `0`.
    ConstantZero(Box<LuceneQuery<L>>),
    /// `BooleanQuery`.
    Bool(BoolQuery<L>),
    /// `DisjunctionMaxQuery` with a `0` tie breaker.
    DisMax(Vec<LuceneQuery<L>>),
    /// `MatchAllDocsQuery`.
    MatchAll,
    /// `MatchNoDocsQuery`.
    MatchNone,
    /// Any other query (never a `BooleanQuery`, never flattened), optionally
    /// wrapping one sub-query that is rewritten too.
    Opaque {
        payload: L,
        inner: Option<Box<LuceneQuery<L>>>,
    },
}

/// `BooleanQuery` clauses by `Occur`, in clause order.
#[derive(Clone, Debug, PartialEq)]
pub struct BoolQuery<L> {
    pub must: Vec<LuceneQuery<L>>,
    pub should: Vec<LuceneQuery<L>>,
    pub filter: Vec<LuceneQuery<L>>,
    pub must_not: Vec<LuceneQuery<L>>,
    pub minimum_should_match: u32,
}

impl<L> BoolQuery<L> {
    fn clause_count(&self) -> usize {
        self.must.len() + self.should.len() + self.filter.len() + self.must_not.len()
    }

    /// `BooleanQuery.isPureDisjunction` (BooleanQuery.java:179-181).
    fn is_pure_disjunction(&self) -> bool {
        self.clause_count() == self.should.len() && self.minimum_should_match <= 1
    }
}

impl<L: PartialEq> LuceneQuery<L> {
    /// `Query.equals` as the rewrite uses it: a `TermQuery` is identified by
    /// its term alone, a `BooleanQuery` by its clause multisets.
    pub fn lucene_equals(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Term { field, term, .. },
                Self::Term {
                    field: other_field,
                    term: other_term,
                    ..
                },
            ) => field == other_field && term == other_term,
            (
                Self::Boost { query, boost },
                Self::Boost {
                    query: other_query,
                    boost: other_boost,
                },
            ) => boost.to_bits() == other_boost.to_bits() && query.lucene_equals(other_query),
            (Self::ConstantZero(query), Self::ConstantZero(other_query)) => {
                query.lucene_equals(other_query)
            }
            (Self::Bool(bool_query), Self::Bool(other_bool)) => {
                bool_query.minimum_should_match == other_bool.minimum_should_match
                    && same_multiset(&bool_query.must, &other_bool.must)
                    && same_multiset(&bool_query.should, &other_bool.should)
                    && same_set(&bool_query.filter, &other_bool.filter)
                    && same_set(&bool_query.must_not, &other_bool.must_not)
            }
            (Self::DisMax(disjuncts), Self::DisMax(other_disjuncts)) => {
                same_multiset(disjuncts, other_disjuncts)
            }
            (Self::MatchAll, Self::MatchAll) | (Self::MatchNone, Self::MatchNone) => true,
            (
                Self::Opaque { payload, inner },
                Self::Opaque {
                    payload: other_payload,
                    inner: other_inner,
                },
            ) => {
                payload == other_payload
                    && match (inner, other_inner) {
                        (Some(inner), Some(other_inner)) => inner.lucene_equals(other_inner),
                        (None, None) => true,
                        _ => false,
                    }
            }
            _ => false,
        }
    }
}

fn same_multiset<L: PartialEq>(left: &[LuceneQuery<L>], right: &[LuceneQuery<L>]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut used = vec![false; right.len()];
    left.iter().all(|query| {
        let found = right
            .iter()
            .enumerate()
            .find(|(index, candidate)| !used[*index] && query.lucene_equals(candidate));
        match found {
            Some((index, _)) => {
                used[index] = true;
                true
            }
            None => false,
        }
    })
}

fn same_set<L: PartialEq>(left: &[LuceneQuery<L>], right: &[LuceneQuery<L>]) -> bool {
    let contains = |set: &[LuceneQuery<L>], query: &LuceneQuery<L>| {
        set.iter().any(|candidate| candidate.lucene_equals(query))
    };
    left.iter().all(|query| contains(right, query))
        && right.iter().all(|query| contains(left, query))
}

/// The fixpoint of `Query.rewrite` (see the module documentation).
pub fn rewrite<L: PartialEq>(query: LuceneQuery<L>) -> LuceneQuery<L> {
    match query {
        LuceneQuery::Term { .. } | LuceneQuery::MatchAll | LuceneQuery::MatchNone => query,
        LuceneQuery::Boost { query, boost } => boost_query(rewrite(*query), boost),
        LuceneQuery::ConstantZero(query) => constant_zero(rewrite(*query)),
        LuceneQuery::DisMax(disjuncts) => {
            // DisjunctionMaxQuery.java:209-216.
            let mut disjuncts: Vec<_> = disjuncts.into_iter().map(rewrite).collect();
            match disjuncts.len() {
                0 => LuceneQuery::MatchNone,
                1 => disjuncts.remove(0),
                _ => LuceneQuery::DisMax(disjuncts),
            }
        }
        LuceneQuery::Opaque { payload, inner } => LuceneQuery::Opaque {
            payload,
            inner: inner.map(|inner| Box::new(rewrite(*inner))),
        },
        LuceneQuery::Bool(bool_query) => rewrite_bool(bool_query),
    }
}

/// `BoostQuery.rewrite` (BoostQuery.java:76-101) around an already
/// rewritten `query`.
fn boost_query<L>(query: LuceneQuery<L>, boost: f32) -> LuceneQuery<L> {
    if boost == 1.0 {
        return query;
    }
    match query {
        // `new BoostQuery(in.query, boost * in.boost)` (l.84-87).
        LuceneQuery::Boost {
            query,
            boost: inner_boost,
        } => boost_query(*query, boost * inner_boost),
        LuceneQuery::MatchNone => LuceneQuery::MatchNone,
        // `new BoostQuery(new ConstantScoreQuery(rewritten), 0f)` (l.94-97).
        query if boost == 0.0 => constant_zero(query),
        query => LuceneQuery::Boost {
            query: Box::new(query),
            boost,
        },
    }
}

fn constant_zero<L>(query: LuceneQuery<L>) -> LuceneQuery<L> {
    match query {
        LuceneQuery::MatchNone => LuceneQuery::MatchNone,
        LuceneQuery::ConstantZero(_) => query,
        query => LuceneQuery::ConstantZero(Box::new(query)),
    }
}

fn rewrite_bool<L: PartialEq>(bool_query: BoolQuery<L>) -> LuceneQuery<L> {
    // BooleanQuery.java:269-311: rewrite every clause; a `MatchNoDocsQuery`
    // SHOULD / MUST_NOT clause is ignored, a MUST / FILTER one is returned.
    let mut current = BoolQuery {
        must: Vec::with_capacity(bool_query.must.len()),
        should: Vec::with_capacity(bool_query.should.len()),
        filter: Vec::with_capacity(bool_query.filter.len()),
        must_not: Vec::with_capacity(bool_query.must_not.len()),
        minimum_should_match: bool_query.minimum_should_match,
    };
    for clause in bool_query.must {
        match rewrite(clause) {
            LuceneQuery::MatchNone => return LuceneQuery::MatchNone,
            clause => current.must.push(clause),
        }
    }
    for clause in bool_query.filter {
        match rewrite(clause) {
            LuceneQuery::MatchNone => return LuceneQuery::MatchNone,
            clause => current.filter.push(clause),
        }
    }
    for clause in bool_query.should {
        match rewrite(clause) {
            LuceneQuery::MatchNone => {}
            clause => current.should.push(clause),
        }
    }
    for clause in bool_query.must_not {
        match rewrite(clause) {
            LuceneQuery::MatchNone => {}
            clause => current.must_not.push(clause),
        }
    }
    loop {
        match rewrite_bool_step(current) {
            Step::Done(query) => return query,
            Step::Again(next) => current = next,
        }
    }
}

enum Step<L> {
    Done(LuceneQuery<L>),
    Again(BoolQuery<L>),
}

/// One `BooleanQuery.rewrite` pass over clauses that are at their fixpoint.
fn rewrite_bool_step<L: PartialEq>(mut bool_query: BoolQuery<L>) -> Step<L> {
    let minimum_should_match = bool_query.minimum_should_match;
    // BooleanQuery.java:242-244.
    if bool_query.clause_count() == 0 {
        return Step::Done(LuceneQuery::MatchNone);
    }
    // BooleanQuery.java:246-266: "optimize 1-clause queries".
    if bool_query.clause_count() == 1 {
        if minimum_should_match == 1 && bool_query.should.len() == 1 {
            return Step::Done(bool_query.should.remove(0));
        }
        if minimum_should_match == 0 {
            if let Some(clause) = bool_query.should.pop().or_else(|| bool_query.must.pop()) {
                return Step::Done(clause);
            }
            if let Some(clause) = bool_query.filter.pop() {
                return Step::Done(constant_zero(clause));
            }
            return Step::Done(LuceneQuery::MatchNone);
        }
    }
    // BooleanQuery.java:397-427.
    if !bool_query.should.is_empty() && minimum_should_match <= 1 {
        let before = bool_query.should.len();
        bool_query.should = deduplicate(bool_query.should);
        if bool_query.should.len() != before {
            return Step::Again(bool_query);
        }
    }
    // BooleanQuery.java:429-459.
    if !bool_query.must.is_empty() {
        let before = bool_query.must.len();
        bool_query.must = deduplicate(bool_query.must);
        if bool_query.must.len() != before {
            return Step::Again(bool_query);
        }
    }
    // BooleanQuery.java:511-534: "Flatten nested disjunctions".
    if minimum_should_match <= 1
        && bool_query
            .should
            .iter()
            .any(|clause| matches!(clause, LuceneQuery::Bool(inner) if inner.is_pure_disjunction()))
    {
        let mut flattened = Vec::with_capacity(bool_query.should.len());
        for clause in bool_query.should {
            match clause {
                LuceneQuery::Bool(inner) if inner.is_pure_disjunction() => {
                    flattened.extend(inner.should);
                }
                clause => flattened.push(clause),
            }
        }
        bool_query.should = flattened;
        return Step::Again(bool_query);
    }
    // BooleanQuery.java:536-558.
    if !bool_query.should.is_empty() {
        let should_count = bool_query.should.len() as u64;
        if should_count < u64::from(minimum_should_match) {
            return Step::Done(LuceneQuery::MatchNone);
        }
        if should_count == u64::from(minimum_should_match) {
            // The builder is not given a `minimumNumberShouldMatch`.
            bool_query.must.append(&mut bool_query.should);
            bool_query.minimum_should_match = 0;
            return Step::Again(bool_query);
        }
    }
    Step::Done(LuceneQuery::Bool(bool_query))
}

/// "Deduplicate SHOULD / MUST clauses by summing up their boosts": the
/// `BoostQuery` wrappers are removed, equal queries are grouped, their
/// boosts summed in `double` and cast to `float`
/// (BooleanQuery.java:399-420). The first clause of a group is kept (see
/// the module documentation). Without a duplicate the clauses come back as
/// they were (a rewritten clause carries at most one `BoostQuery`, whose
/// `float` boost survives the `double` round trip); the caller compares
/// the counts like `shouldClauses.size() != clauseSets.get(SHOULD).size()`.
fn deduplicate<L: PartialEq>(clauses: Vec<LuceneQuery<L>>) -> Vec<LuceneQuery<L>> {
    let mut groups: Vec<(LuceneQuery<L>, f64)> = Vec::with_capacity(clauses.len());
    for clause in clauses {
        let mut boost = 1.0_f64;
        let mut query = clause;
        while let LuceneQuery::Boost {
            query: inner,
            boost: own,
        } = query
        {
            boost *= f64::from(own);
            query = *inner;
        }
        match groups
            .iter_mut()
            .find(|(seen, _)| seen.lucene_equals(&query))
        {
            Some((_, total)) => *total += boost,
            None => groups.push((query, boost)),
        }
    }
    groups
        .into_iter()
        .map(|(query, boost)| boost_query(query, boost as f32))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    type Query = LuceneQuery<&'static str>;

    fn term(field: &str, term: &str) -> Query {
        LuceneQuery::Term {
            field: field.to_owned(),
            term: term.to_owned(),
            doc_freq: None,
        }
    }

    fn blended(field: &str, term: &str, doc_freq: u64) -> Query {
        LuceneQuery::Term {
            field: field.to_owned(),
            term: term.to_owned(),
            doc_freq: Some(doc_freq),
        }
    }

    fn boost(query: Query, boost: f32) -> Query {
        LuceneQuery::Boost {
            query: Box::new(query),
            boost,
        }
    }

    fn bool_query(must: Vec<Query>, should: Vec<Query>, minimum_should_match: u32) -> Query {
        LuceneQuery::Bool(BoolQuery {
            must,
            should,
            filter: Vec::new(),
            must_not: Vec::new(),
            minimum_should_match,
        })
    }

    fn should(clauses: Vec<Query>) -> Query {
        bool_query(Vec::new(), clauses, 0)
    }

    /// `FuzzyQuery` after `TopTermsBlendedFreqScoringRewrite` +
    /// `BlendedTermQuery.rewrite`: a SHOULD query of the expansions.
    fn fuzzy(field: &str, doc_freq: u64, expansions: &[(&str, f32)]) -> Query {
        should(
            expansions
                .iter()
                .map(|(text, similarity)| {
                    let query = blended(field, text, doc_freq);
                    if *similarity == 1.0 {
                        query
                    } else {
                        boost(query, *similarity)
                    }
                })
                .collect(),
        )
    }

    /// q_last_name_only (deces-backend, es-8.6.1-explain run 46489311724):
    /// `should: [match PRENOM_NOM "SOLQUES", match PRENOM_NOM fuzzy]` ends
    /// as ONE `weight(PRENOM_NOM:solques)` leaf, boost `4.4 = 2 * 2.2`, with
    /// `n = 1` (the exact term's document frequency, not the blended `10`).
    #[test]
    fn exact_term_then_fuzzy_expansion_keeps_the_exact_instance() {
        let query = bool_query(
            vec![fuzzy("PRENOMS_NOM", 10, &[("solques", 1.0)])],
            vec![
                term("PRENOM_NOM", "solques"),
                fuzzy(
                    "PRENOM_NOM",
                    10,
                    &[("solques", 1.0), ("solquet", 0.857_142_87)],
                ),
            ],
            0,
        );
        assert_eq!(
            rewrite(query),
            bool_query(
                vec![blended("PRENOMS_NOM", "solques", 10)],
                vec![
                    boost(term("PRENOM_NOM", "solques"), 2.0),
                    boost(blended("PRENOM_NOM", "solquet", 10), 0.857_142_87),
                ],
                0,
            )
        );
    }

    /// q_name (es-8.6.1-explain run 46489311724): `should: [match PRENOM
    /// fuzzy "GERARD", match PRENOM "GERARD"]` keeps the FIRST instance, the
    /// blended one (`n = 117`, the exact document frequency is 91).
    #[test]
    fn fuzzy_expansion_then_exact_term_keeps_the_blended_instance() {
        let query = bool_query(
            vec![term("PRENOMS", "gerard")],
            vec![
                fuzzy("PRENOM", 117, &[("gerard", 1.0), ("gerald", 0.833_333_3)]),
                term("PRENOM", "gerard"),
            ],
            0,
        );
        assert_eq!(
            rewrite(query),
            bool_query(
                vec![term("PRENOMS", "gerard")],
                vec![
                    boost(blended("PRENOM", "gerard", 117), 2.0),
                    boost(blended("PRENOM", "gerald", 117), 0.833_333_3),
                ],
                0,
            )
        );
    }

    /// adv_name_birthcity_sex (es-8.6.1-explain run 46489311724): `match
    /// PRENOM boost 4` and `match PRENOM fuzzy boost 2` stay two leaves
    /// (`PRENOM:andree` boost 17.6 `n = 83` and boost 8.8 `n = 163`): a
    /// boosted fuzzy query is a `BoostQuery`, never flattened.
    #[test]
    fn boosted_disjunction_is_not_flattened() {
        let fuzzy_prenom = boost(
            fuzzy("PRENOM", 163, &[("andree", 1.0), ("andre", 0.833_333_3)]),
            2.0,
        );
        let query = boost(
            bool_query(
                vec![blended("PRENOMS", "andree", 341)],
                vec![
                    boost(term("PRENOM", "andree"), 4.0),
                    fuzzy_prenom.clone(),
                    term("PRENOMS", "andree"),
                ],
                0,
            ),
            2.0,
        );
        assert_eq!(
            rewrite(query),
            boost(
                bool_query(
                    vec![blended("PRENOMS", "andree", 341)],
                    vec![
                        boost(term("PRENOM", "andree"), 4.0),
                        fuzzy_prenom,
                        term("PRENOMS", "andree"),
                    ],
                    0,
                ),
                2.0,
            )
        );
    }

    /// A multi-token fuzzy `match` is a SHOULD query of per-token
    /// disjunctions: one flat disjunction after the rewrite, and a term
    /// reached from two tokens is summed.
    #[test]
    fn per_token_fuzzy_disjunctions_flatten_and_merge() {
        let query = should(vec![
            fuzzy("NOM", 30, &[("port", 1.0), ("fort", 0.75)]),
            fuzzy("NOM", 8, &[("fort", 1.0), ("forte", 0.75)]),
        ]);
        assert_eq!(
            rewrite(query),
            should(vec![
                blended("NOM", "port", 30),
                boost(blended("NOM", "fort", 30), 1.75),
                boost(blended("NOM", "forte", 8), 0.75),
            ])
        );
    }

    #[test]
    fn duplicate_disjunctions_are_boosted_before_any_flattening() {
        let token = || fuzzy("NOM", 30, &[("jean", 1.0), ("jeans", 0.75)]);
        assert_eq!(rewrite(should(vec![token(), token()])), boost(token(), 2.0));
    }

    #[test]
    fn single_clause_and_nested_boosts_collapse() {
        let query = boost(
            bool_query(vec![boost(term("NOM", "a"), 4.0)], vec![], 0),
            2.0,
        );
        assert_eq!(rewrite(query), boost(term("NOM", "a"), 8.0));
        let single_should = bool_query(vec![], vec![term("NOM", "a")], 1);
        assert_eq!(rewrite(single_should), term("NOM", "a"));
    }

    #[test]
    fn duplicate_must_clauses_sum_their_boosts() {
        let query = bool_query(
            vec![
                term("NOM", "a"),
                boost(term("NOM", "a"), 0.5),
                term("NOM", "b"),
            ],
            vec![],
            0,
        );
        assert_eq!(
            rewrite(query),
            bool_query(
                vec![boost(term("NOM", "a"), 1.5), term("NOM", "b")],
                vec![],
                0
            )
        );
    }

    #[test]
    fn minimum_should_match_blocks_or_converts() {
        // msm 2: neither deduplicated nor flattened; every SHOULD required.
        let nested = should(vec![term("NOM", "a"), term("NOM", "b")]);
        let query = bool_query(vec![], vec![nested.clone(), term("NOM", "c")], 2);
        assert_eq!(
            rewrite(query),
            bool_query(vec![nested.clone(), term("NOM", "c")], vec![], 0)
        );
        let too_few = bool_query(vec![term("NOM", "z")], vec![nested, term("NOM", "c")], 3);
        assert_eq!(rewrite(too_few), LuceneQuery::MatchNone);
    }

    #[test]
    fn match_none_clauses_are_dropped_or_propagated() {
        let query = bool_query(
            vec![term("NOM", "a")],
            vec![should(vec![]), LuceneQuery::MatchNone],
            0,
        );
        assert_eq!(rewrite(query), term("NOM", "a"));
        let required = bool_query(vec![should(vec![]), term("NOM", "a")], vec![], 0);
        assert_eq!(rewrite(required), LuceneQuery::MatchNone);
    }

    #[test]
    fn opaque_queries_are_kept_and_compared_by_payload() {
        let opaque = |payload| LuceneQuery::Opaque {
            payload,
            inner: None,
        };
        let query = should(vec![opaque("range"), opaque("prefix"), opaque("range")]);
        assert_eq!(
            rewrite(query),
            should(vec![boost(opaque("range"), 2.0), opaque("prefix")])
        );
        let filter_only: Query = LuceneQuery::Bool(BoolQuery {
            must: vec![],
            should: vec![],
            filter: vec![term("NOM", "a")],
            must_not: vec![],
            minimum_should_match: 0,
        });
        assert_eq!(
            rewrite(filter_only),
            LuceneQuery::ConstantZero(Box::new(term("NOM", "a")))
        );
    }

    #[test]
    fn zero_boost_is_a_constant_zero_and_is_not_merged_with_the_term() {
        let query = should(vec![term("NOM", "a"), boost(term("NOM", "a"), 0.0)]);
        assert_eq!(
            rewrite(query),
            should(vec![
                term("NOM", "a"),
                LuceneQuery::ConstantZero(Box::new(term("NOM", "a")))
            ])
        );
    }
}
