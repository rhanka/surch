//! Candidate resolution from main at 7feb67b, frozen for the Lot 1 differential tests.
//! Only the adapters to the current state interfaces and result type differ.

use super::*;

struct Candidates {
    ids: BTreeSet<u32>,
    exact: bool,
}

impl Candidates {
    fn exact(ids: BTreeSet<u32>) -> Self {
        Self { ids, exact: true }
    }
}

pub(super) fn resolve(
    ctx: &CandidateCtx<'_>,
    query: &SearchQuery,
    within: Option<&[u32]>,
) -> Result<Option<super::Candidates>, OpenSearchError> {
    let within = within.map(|ids| ids.iter().copied().collect());
    Ok(
        posting_candidates(ctx, query, within.as_ref())?.map(|candidates| super::Candidates {
            ids: candidates.ids.into_iter().collect(),
            exact: candidates.exact,
        }),
    )
}

fn intersect_candidates(left: BTreeSet<u32>, right: BTreeSet<u32>) -> BTreeSet<u32> {
    let (small, large) = if left.len() <= right.len() {
        (left, right)
    } else {
        (right, left)
    };
    small.into_iter().filter(|id| large.contains(id)).collect()
}

/// Resolve the postings-backed candidate set of `query` (see
/// [`Candidates`]). `None` means "no candidate set" (the caller falls back
/// to a scan, or skips the clause inside a `bool`). `within`, when given,
/// lets a term-scan clause (`range`, geo) keep only those documents instead
/// of materialising its whole match set.
fn posting_candidates(
    ctx: &CandidateCtx<'_>,
    query: &SearchQuery,
    within: Option<&BTreeSet<u32>>,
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
    // `within` as a sorted vector, built only when a postings leaf uses it
    // (review F3: bool / function_score branches never need it).
    let within_vec = std::cell::OnceCell::<Vec<u32>>::new();
    let within_ids = || {
        within.map(|set| {
            within_vec
                .get_or_init(|| set.iter().copied().collect())
                .as_slice()
        })
    };
    let restrict = |ids: Vec<u32>| -> BTreeSet<u32> {
        match within_ids() {
            Some(within) => crate::state::sorted_intersection(&ids, within)
                .into_iter()
                .collect(),
            None => ids.into_iter().collect(),
        }
    };
    // Optimisation #10 (beat-ES): candidate resolution + intersection works on
    // internal `u32` doc-ids (cheap integer compares, no allocation) instead of
    // public `_id` `BTreeSet<String>` (which clones a `String` per matching doc
    // — tens of thousands per clause per query on common name terms, the deces
    // 87 ms residual). Public ids are resolved only for the final top-K window.
    match query {
        SearchQuery::SpanTerm { .. } | SearchQuery::SpanFirst { .. } => Ok(
            super::posting_candidates_inner(ctx, query, within_ids())?.map(|candidates| {
                Candidates {
                    ids: candidates.ids.into_iter().collect(),
                    exact: candidates.exact,
                }
            }),
        ),
        SearchQuery::Term { field, value } => Ok(Some(Candidates::exact(restrict(
            state
                .documents_for_term_internal_checked(index, field, value)
                .map_err(|error| term_read_error(index, field, value, error))?,
        )))),
        SearchQuery::Match {
            field,
            value,
            operator,
        } => Ok(Some(Candidates::exact(restrict(
            state
                .documents_for_match_internal_checked(
                    index,
                    field,
                    value,
                    *operator == MatchOperator::And,
                )
                .map_err(|error| term_read_error(index, field, value, error))?,
        )))),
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
                let ids: Vec<u32> = match within_ids() {
                    Some(within) if within.len() < set.len() => within
                        .iter()
                        .copied()
                        .filter(|id| set.contains(*id))
                        .collect(),
                    Some(within) => set
                        .iter()
                        .filter(|id| within.binary_search(id).is_ok())
                        .collect(),
                    None => set.iter().collect(),
                };
                Ok(Some(Candidates::exact(ids.into_iter().collect())))
            } else {
                Ok(state
                    .documents_for_prefix_internal(index, field, value)
                    .map(|ids| Candidates {
                        ids: restrict(ids),
                        exact: ctx.prefix_is_exact(field, value),
                    }))
            }
        }
        SearchQuery::MultiMatch {
            query,
            fields,
            operator,
        } => {
            let mut matches = BTreeSet::new();
            for field in fields {
                matches.extend(
                    state
                        .documents_for_match_internal_checked(
                            index,
                            field,
                            query,
                            *operator == MatchOperator::And,
                        )
                        .map_err(|error| term_read_error(index, field, query, error))?,
                );
            }
            Ok(Some(Candidates::exact(matches)))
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
                .documents_for_fuzzy_prepared_main_checked(
                    index,
                    field,
                    value,
                    fuzzy_config(*fuzziness, *prefix_length, *max_expansions, *transpositions),
                    *operator == MatchOperator::And,
                    within_ids(),
                    prepared,
                )
                .map_err(|error| term_read_error(index, field, value, error))?;
            if let Some(expansions) = expansions {
                ctx.fuzzy_expansions.borrow_mut().insert(key, expansions);
            }
            Ok(Some(Candidates::exact(ids.into_iter().collect())))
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
                return Ok(None);
            };
            let ids: Vec<u32> = within.iter().copied().collect();
            Ok(Some(Candidates::exact(
                state
                    .sources_with_internal_ids(index, &ids)
                    .into_iter()
                    .filter(|(_, source)| query_matches(query, source, mapping))
                    .map(|(id, _)| id)
                    .collect(),
            )))
        }
        // MVP L1b: `range` on a mapped text / keyword / numeric field walks
        // the term dictionary (FST byte range, or every term filtered
        // numerically) and unions the postings — exact by construction
        // (`range_field_matches` applies the same `RangeTermPlan`).
        SearchQuery::Range { field, bounds } => {
            let Some(plan) = ctx
                .mapping()
                .and_then(|mapping| range_term_plan(mapping, field, bounds))
            else {
                return Ok(None);
            };
            if matches!(plan, RangeTermPlan::Nothing) {
                return Ok(Some(Candidates::exact(BTreeSet::new())));
            }
            let (lower, upper) = plan.fst_bounds();
            let Some(ids) = state
                .documents_for_term_scan_internal_checked(
                    index,
                    field,
                    lower,
                    upper,
                    &mut |term| Some(plan.accepts(term)),
                    within_ids(),
                )
                .map_err(|error| term_read_error(index, field, "", error))?
            else {
                return Ok(None);
            };
            Ok(Some(Candidates::exact(ids.into_iter().collect())))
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
                // Frozen main semantics: the leapfrog's third element is
                // the post-lot term-guard flag; main had no guard, so
                // every clause passes `false` here.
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
                            pairs.push((field.as_str(), value.as_str(), false));
                            all_match = false;
                        }
                        _ => {
                            flat = false;
                            break;
                        }
                    }
                }
                if flat && pairs.len() >= 2 {
                    // Single-token conjunction: the galloping leapfrog. Declines
                    // (None) when any clause is multi-token (a compound name).
                    // Exact unless a `must_not` (never applied here) remains.
                    if let Some(ids) = state.conjunction_leapfrog(index, &pairs) {
                        return Ok(Some(Candidates {
                            ids: ids.into_iter().collect(),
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
                                ids: ids.into_iter().collect(),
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

/// Generic `bool` candidate resolution (the leapfrog shortcuts declined).
///
/// Postings-backed `must` / `filter` clauses and a restricting `should`
/// (MSM >= 1) are computed first and intersected in ascending-size order
/// (the smallest set first keeps the running intersection small). Clauses
/// that walk a term dictionary (`range`, geo — see [`contains_term_scan`])
/// resolve AFTER, restricted to that running intersection (`within`), so a
/// broad range or geo filter never drives the candidate set when a cheaper
/// clause exists. A `match_all` required clause restricts nothing and keeps
/// exactness. `must_not` is never applied here (superset → not exact).
#[allow(clippy::too_many_arguments)]
fn bool_generic_candidates(
    ctx: &CandidateCtx<'_>,
    must: &[SearchQuery],
    filter: &[SearchQuery],
    must_not: &[SearchQuery],
    should: &[SearchQuery],
    minimum_should_match: u32,
    within: Option<&BTreeSet<u32>>,
) -> Result<Option<Candidates>, OpenSearchError> {
    let mut exact = must_not.is_empty();
    let mut used_postings = false;
    let required: Vec<&SearchQuery> = must
        .iter()
        .chain(filter.iter())
        .filter(|clause| !matches!(clause, SearchQuery::MatchAll { .. }))
        .collect();
    // P1-1: out-of-window exact prefixes resolve after the other cheap
    // clauses (see [`is_out_of_window_exact_prefix`]).
    let mut cheap: Vec<&SearchQuery> = Vec::new();
    let mut deferred_prefixes: Vec<&SearchQuery> = Vec::new();
    let mut scans: Vec<&SearchQuery> = Vec::new();
    for clause in required {
        if contains_term_scan(clause) {
            scans.push(clause);
        } else if is_out_of_window_exact_prefix(ctx, clause) {
            deferred_prefixes.push(clause);
        } else {
            cheap.push(clause);
        }
    }
    let should_restricts = !should.is_empty() && minimum_should_match >= 1;
    let should_scans = should_restricts && should.iter().any(contains_term_scan);

    // Resolve the `should` contribution: the per-clause sets when every
    // should is required (MSM == n), their union otherwise. Any unresolvable
    // should clause skips the contribution (superset; `query_matches`
    // enforces MSM).
    let resolve_should = |within: Option<&BTreeSet<u32>>,
                          exact: &mut bool|
     -> Result<Option<Vec<BTreeSet<u32>>>, OpenSearchError> {
        let mut resolved = Vec::with_capacity(should.len());
        for clause in should {
            match posting_candidates(ctx, clause, within) {
                Ok(Some(candidates)) => resolved.push(candidates),
                Ok(None) => {
                    *exact = false;
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
        }
        if minimum_should_match as usize == should.len() {
            // Optimisation #1 (beat-ES): MSM == n_should means EVERY
            // should clause is required — a conjunction (the matchID
            // deces query is `minimum_should_match:2` over 2 shoulds).
            *exact &= resolved.iter().all(|candidates| candidates.exact);
            Ok(Some(
                resolved
                    .into_iter()
                    .map(|candidates| candidates.ids)
                    .collect(),
            ))
        } else {
            // True disjunction (MSM < n_should): the union bounds the
            // candidate space; a superset unless MSM == 1 (MVP L1c: a
            // document matches at least one should clause iff it is in
            // the union of their exact sets — deces `nameQuery` and the
            // two-name `q` shape).
            if minimum_should_match == 1 {
                *exact &= resolved.iter().all(|candidates| candidates.exact);
            } else {
                *exact = false;
            }
            let mut union = BTreeSet::new();
            for candidates in resolved {
                union.extend(candidates.ids);
            }
            Ok(Some(vec![union]))
        }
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
    let mut running: Option<BTreeSet<u32>> = None;
    let absorb = |running: &mut Option<BTreeSet<u32>>, current: BTreeSet<u32>| -> bool {
        *running = Some(match running.take() {
            Some(previous) => intersect_candidates(previous, current),
            None => current,
        });
        running.as_ref().is_some_and(BTreeSet::is_empty)
    };
    if should_drives {
        if let Some(should_sets) = resolve_should(within, &mut exact)? {
            used_postings = true;
            for current in should_sets {
                if absorb(&mut running, current) {
                    // Every required set is a superset of the matches
                    // within `within`: an empty intersection is exact.
                    return Ok(Some(Candidates::exact(BTreeSet::new())));
                }
            }
        }
    }
    for clause in cheap {
        match posting_candidates(ctx, clause, running.as_ref().or(within)) {
            Ok(Some(candidates)) => {
                exact &= candidates.exact;
                used_postings = true;
                if absorb(&mut running, candidates.ids) {
                    return Ok(Some(Candidates::exact(BTreeSet::new())));
                }
            }
            Ok(None) => exact = false,
            Err(error) => return Err(error),
        }
    }
    // P1-1: the wide out-of-window prefixes LAST among the cheap clauses:
    // `posting_candidates` now receives the running intersection as
    // `within`, so the prefix branch tests roaring membership against the
    // documents still in play instead of materialising its whole set.
    for clause in deferred_prefixes {
        match posting_candidates(ctx, clause, running.as_ref().or(within)) {
            Ok(Some(candidates)) => {
                exact &= candidates.exact;
                used_postings = true;
                if absorb(&mut running, candidates.ids) {
                    return Ok(Some(Candidates::exact(BTreeSet::new())));
                }
            }
            Ok(None) => exact = false,
            Err(error) => return Err(error),
        }
    }
    if should_restricts && !should_scans && !should_drives {
        if let Some(should_sets) = resolve_should(running.as_ref().or(within), &mut exact)? {
            used_postings = true;
            for current in should_sets {
                if absorb(&mut running, current) {
                    return Ok(Some(Candidates::exact(BTreeSet::new())));
                }
            }
        }
    }

    for clause in scans {
        let restrict = running.as_ref().or(within);
        match posting_candidates(ctx, clause, restrict) {
            Ok(Some(candidates)) => {
                exact &= candidates.exact;
                used_postings = true;
                running = Some(match running {
                    Some(previous) => intersect_candidates(previous, candidates.ids),
                    None => candidates.ids,
                });
                if running.as_ref().is_some_and(BTreeSet::is_empty) {
                    return Ok(Some(Candidates::exact(BTreeSet::new())));
                }
            }
            Ok(None) => exact = false,
            Err(error) => return Err(error),
        }
    }
    if should_scans {
        let should_sets = resolve_should(running.as_ref().or(within), &mut exact)?;
        if let Some(should_sets) = should_sets {
            used_postings = true;
            for current in should_sets {
                running = Some(match running {
                    Some(previous) => intersect_candidates(previous, current),
                    None => current,
                });
            }
        }
    }

    if !used_postings {
        return Ok(None);
    }
    Ok(running.map(|ids| Candidates { ids, exact }))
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
    within: Option<&BTreeSet<u32>>,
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
    let within = within.map(|ids| ids.iter().copied().collect::<Vec<_>>());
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
            within.as_deref(),
        )
        .map_err(|error| term_read_error(ctx.index, field, "", error))?
    else {
        return Ok(None);
    };
    Ok(Some(Candidates::exact(ids.into_iter().collect())))
}
