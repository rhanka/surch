//! Exact per-path, per-phase attribution of ONE search request (CPU Lot 0b).
//!
//! The campaign's histograms used to name a phase without naming the path
//! that ran it: `surch_dbg_generic_recall_us` was recorded only inside
//! [`super::run_topk_exact_bool`], which refuses every sort that is not the
//! implicit one or `_score desc`, so a `.raw` keyword sort paid its recall
//! on [`super::run_topk_keyword_sort`] while the only recall series in the
//! process belonged to the score path. The two counters below make the
//! attribution explicit:
//!
//! - `surch_search_path_total{path}` — the path that ANSWERED, once per
//!   search request (`path="error"` when the request failed before any path
//!   produced a response);
//! - `surch_search_fallback_total{path,reason}` — one count per fast-path
//!   refusal, with the closed reason vocabulary of [`FallbackReason`].
//!
//! Every phase histogram that more than one path can run carries a `path`
//! label and is recorded by the code that actually runs the phase, under
//! the path that is executing at that moment ([`enter_path`]). Phases are
//! accumulated in a thread-local and flushed once per request
//! ([`flush`]), so the per-request cost is a handful of atomic adds on the
//! exporter and no allocation per document. A phase nested inside another
//! (recall inside the keyword-sort path, postings decode inside recall) is
//! counted in its own series and is NEVER summed into its parent; the
//! nesting is documented in `docs/ops/observability.md`.
//!
//! Only a search running on the same thread is observed: work pushed to
//! another thread is not attributed (the same limitation the postings
//! decode counters already have).

use std::cell::RefCell;
use std::time::Instant;

use surch_index::postings::PostingsDecodeWork;

/// Number of [`SearchPath`] variants: the per-path phase arrays are keyed by
/// [`SearchPath::index`].
pub(crate) const PATH_COUNT: usize = 9;

/// The label value used when a phase is measured with no path entered — it
/// must never appear in a scrape, and the Lot 0b tests assert it does not.
const UNKNOWN_PATH: &str = "unknown";

/// Which search execution path answered, or is executing right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SearchPath {
    SortedMatchAllTop,
    DocValuesAggs,
    TopkExactPrefix,
    TopkSearch,
    TopkConstantMatchAll,
    TopkExactBool,
    TopkKeywordSort,
    TopkFieldSort,
    General,
}

impl SearchPath {
    /// Every path, in dispatcher order.
    pub(crate) const ALL: [Self; PATH_COUNT] = [
        Self::SortedMatchAllTop,
        Self::DocValuesAggs,
        Self::TopkExactPrefix,
        Self::TopkSearch,
        Self::TopkConstantMatchAll,
        Self::TopkExactBool,
        Self::TopkKeywordSort,
        Self::TopkFieldSort,
        Self::General,
    ];

    /// The stable index of the per-path accumulator arrays.
    pub(crate) const fn index(self) -> usize {
        match self {
            Self::SortedMatchAllTop => 0,
            Self::DocValuesAggs => 1,
            Self::TopkExactPrefix => 2,
            Self::TopkSearch => 3,
            Self::TopkConstantMatchAll => 4,
            Self::TopkExactBool => 5,
            Self::TopkKeywordSort => 6,
            Self::TopkFieldSort => 7,
            Self::General => 8,
        }
    }

    /// The `path` label value.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::SortedMatchAllTop => "sorted_match_all_top",
            Self::DocValuesAggs => "doc_values_aggs",
            Self::TopkExactPrefix => "topk_exact_prefix",
            Self::TopkSearch => "topk_search",
            Self::TopkConstantMatchAll => "topk_constant_match_all",
            Self::TopkExactBool => "topk_exact_bool",
            Self::TopkKeywordSort => "topk_keyword_sort",
            Self::TopkFieldSort => "topk_field_sort",
            Self::General => "general",
        }
    }
}

/// Why a fast path refused to serve a request. Closed vocabulary: the
/// `reason` label of `surch_search_fallback_total` is bounded by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FallbackReason {
    /// The request targets several indices; every fast path is single-index.
    MultipleIndices,
    /// Aggregations must cover the whole match set, not only the window.
    Aggregations,
    /// Highlighting needs the full `_source` of every hit.
    Highlight,
    /// The sort is not the implicit one nor `_score desc`: the score top-K
    /// paths refuse it (the `.raw` and date sorts of the CPU campaign).
    NonScoreSort,
    /// The sort IS the implicit one or `_score`: the sorted term walk needs a
    /// field sort.
    ScoreSort,
    /// A test-only switch disabled the path (reference runs only).
    #[allow(dead_code)]
    TestDisabled,
    /// A write landed between candidate materialisation and the read guard.
    WriteRace,
    /// A sort clause resolved to a type the keyword top-K does not stream.
    NonKeywordSort,
    /// `min_score` needs every candidate scored to know the post-filter
    /// total.
    MinScore,
    /// The request has no `query` at all where the path needs one.
    MissingQuery,
    /// The root query kind is outside the path's shape gate.
    UnsupportedShape,
    /// The candidate set is only a superset; the path needs it exact.
    CandidatesNotExact,
    /// The postings resolver returned no candidate set at all.
    CandidatesUnresolved,
    /// Scoring is disabled by the request (constant score / no scoring
    /// clause) where the path needs scores.
    ScoringDisabled,
    /// Scoring reads `_source`, which the path must not hydrate.
    ScoringNeedsSource,
    /// A sort clause names a field the mapping cannot resolve, or a type the
    /// path does not read.
    SortFieldUnsupported,
    /// The keyword top-K serves a bool/function_score/fuzzy root only when
    /// the sort carries a stored column.
    NotColumnBacked,
    /// The stored column exists but its snapshot cannot be read back.
    ColumnUnavailable,
    /// The sort mixes `_source` clauses of incompatible JSON kinds.
    SourceKindMixed,
    /// A hit of the window was deleted between ranking and hydration.
    DeletedSinceRanking,
    /// The requested window is larger than the sorted term walk's bound.
    WindowTooLarge,
    /// The needed reader (search reader / materialised terms) was absent.
    ReadUnavailable,
}

impl FallbackReason {
    /// The `reason` label value.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::MultipleIndices => "multiple_indices",
            Self::Aggregations => "aggregations",
            Self::Highlight => "highlight",
            Self::NonScoreSort => "non_score_sort",
            Self::ScoreSort => "score_sort",
            Self::TestDisabled => "test_disabled",
            Self::WriteRace => "write_race",
            Self::NonKeywordSort => "non_keyword_sort",
            Self::MinScore => "min_score",
            Self::MissingQuery => "missing_query",
            Self::UnsupportedShape => "unsupported_shape",
            Self::CandidatesNotExact => "candidates_not_exact",
            Self::CandidatesUnresolved => "candidates_unresolved",
            Self::ScoringDisabled => "scoring_disabled",
            Self::ScoringNeedsSource => "scoring_needs_source",
            Self::SortFieldUnsupported => "sort_field_unsupported",
            Self::NotColumnBacked => "not_column_backed",
            Self::ColumnUnavailable => "column_unavailable",
            Self::SourceKindMixed => "source_kind_mixed",
            Self::DeletedSinceRanking => "deleted_since_ranking",
            Self::WindowTooLarge => "window_too_large",
            Self::ReadUnavailable => "read_unavailable",
        }
    }
}

/// A phase more than one path can run; each is recorded under the path
/// executing it. `SourceVerify` is the `_source` re-check of a non-exact
/// candidate set, `Scoring` the score loop, `SortKeys` the sort-key
/// extraction, `Selection` the top-K window selection and `Hydration` the
/// `_source` hydration of that window. Candidate resolution has its own
/// timer (it nests), see [`RecallTimer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    SourceVerify,
    Scoring,
    SortKeys,
    Selection,
    Hydration,
}

/// Per-path accumulators. Not `Copy`: the thread-local owns it, so a phase
/// update is an in-place `u64`/`f64` add — never a struct copy, never an
/// allocation.
#[derive(Clone, Debug, Default)]
pub(crate) struct Phases {
    /// The path that answered, set by [`served`].
    served: Option<SearchPath>,
    /// The path executing on this thread, set by [`enter_path`].
    current: Option<SearchPath>,
    /// Nesting depth of the candidate resolution, see [`RecallTimer`].
    recall_depth: u32,
    recall_ns: [u64; PATH_COUNT],
    recall_candidates: [u64; PATH_COUNT],
    candidates_before: [u64; PATH_COUNT],
    candidates_after: [u64; PATH_COUNT],
    source_verify_reads: [u64; PATH_COUNT],
    source_verify_ns: [u64; PATH_COUNT],
    scoring_ns: [u64; PATH_COUNT],
    sort_keys_ns: [u64; PATH_COUNT],
    selection_ns: [u64; PATH_COUNT],
    hydration_ns: [u64; PATH_COUNT],
    temp_bytes_peak: [u64; PATH_COUNT],
    /// Request totals: they cover work no single path owns (a term scan
    /// feeds recall, scoring and the sort alike).
    terms_visited: u64,
    terms_accepted: u64,
    postings_visited: u64,
    fuzzy_terms: u64,
    fuzzy_postings_union_ns: u64,
    fuzzy_dedup_ns: u64,
    fuzzy_tokens_union_ns: u64,
    fuzzy_tokens_intersect_ns: u64,
    /// The generic scorer's statistics load, `f64` microseconds as on main.
    pub(crate) score_ctx_load_us: f64,
    /// The fuzzy expansion walk, `f64` microseconds as on main.
    pub(crate) fuzzy_expand_us: f64,
}

thread_local! {
    static PHASES: RefCell<Option<Phases>> = const { RefCell::new(None) };
}

/// Run `operation` against the accumulators of the search running on this
/// thread; a no-op outside a search.
fn with_phases(operation: impl FnOnce(&mut Phases)) {
    PHASES.with(|cell| {
        if let Some(phases) = cell.borrow_mut().as_mut() {
            operation(phases);
        }
    });
}

/// The path executing on this thread, if a search is running.
fn current_path() -> Option<SearchPath> {
    PHASES.with(|cell| cell.borrow().as_ref().and_then(|phases| phases.current))
}

/// Arms the accumulators for one search; the drop restores whatever the
/// enclosing scope held (a search nested in a search keeps its own).
pub(crate) struct SearchScope(Option<Phases>);

/// Start accumulating the phases of a search on this thread.
pub(crate) fn begin() -> SearchScope {
    SearchScope(PHASES.with(|cell| cell.replace(Some(Phases::default()))))
}

impl Drop for SearchScope {
    fn drop(&mut self) {
        PHASES.with(|cell| cell.replace(self.0.take()));
    }
}

/// The accumulators collected by the search that just ran.
pub(crate) fn collected() -> Option<Phases> {
    PHASES.with(|cell| cell.borrow().clone())
}

/// Name the path that is about to run, so every phase and every refusal of
/// this path carries its label. Each path function calls it on entry, before
/// its own gates.
pub(crate) fn enter_path(path: SearchPath) {
    with_phases(|phases| phases.current = Some(path));
}

/// Name the path that answered the request.
pub(crate) fn served(path: SearchPath) {
    with_phases(|phases| phases.served = Some(path));
}

/// Count one refusal of the path currently executing.
pub(crate) fn fallback(reason: FallbackReason) {
    let path = current_path().map_or(UNKNOWN_PATH, SearchPath::as_str);
    metrics::counter!(
        "surch_search_fallback_total",
        "path" => path,
        "reason" => reason.as_str(),
    )
    .increment(1);
}

/// The refusal value of every fast path: `Ok(refuse(..))` declines.
pub(crate) fn refuse<T>(reason: FallbackReason) -> Option<T> {
    fallback(reason);
    None
}

/// Time one phase of the path currently executing.
pub(crate) struct PhaseTimer {
    armed: Option<(Instant, usize)>,
    phase: Phase,
}

impl PhaseTimer {
    /// Start timing `phase` under the path currently entered; discarded when
    /// no search is running on this thread.
    pub(crate) fn start(phase: Phase) -> Self {
        Self {
            armed: current_path().map(|path| (Instant::now(), path.index())),
            phase,
        }
    }
}

impl Drop for PhaseTimer {
    fn drop(&mut self) {
        let Some((start, path)) = self.armed else {
            return;
        };
        let ns = start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        add_phase_ns(self.phase, path, ns);
    }
}

/// Credit `ns` to `phase` under the path executing on this thread. Used for
/// call sites that already hold a clock reading and must not pay a second
/// one (the field-sort path's legacy per-phase timers).
pub(crate) fn add_phase_elapsed(phase: Phase, elapsed: std::time::Duration) {
    let Some(path) = current_path() else {
        return;
    };
    let ns = elapsed.as_nanos().min(u128::from(u64::MAX)) as u64;
    add_phase_ns(phase, path.index(), ns);
}

fn add_phase_ns(phase: Phase, path: usize, ns: u64) {
    with_phases(|phases| {
        let slot = match phase {
            Phase::SourceVerify => &mut phases.source_verify_ns,
            Phase::Scoring => &mut phases.scoring_ns,
            Phase::SortKeys => &mut phases.sort_keys_ns,
            Phase::Selection => &mut phases.selection_ns,
            Phase::Hydration => &mut phases.hydration_ns,
        };
        slot[path] = slot[path].saturating_add(ns);
    });
}

/// The two legacy phase timers of the campaign (`surch_score_ctx_load_us`,
/// `surch_fuzzy_expand_us`), kept with their names and `f64` microsecond
/// units so existing panels and the fuzzy profile keep reading them.
pub(crate) struct SearchPhaseTimer {
    start: Option<Instant>,
    field: fn(&mut Phases) -> &mut f64,
}

impl SearchPhaseTimer {
    pub(crate) fn start(field: fn(&mut Phases) -> &mut f64) -> Self {
        let active = PHASES.with(|cell| cell.borrow().is_some());
        Self {
            start: active.then(Instant::now),
            field,
        }
    }

    pub(crate) fn fuzzy_expand() -> Self {
        Self::start(|work| &mut work.fuzzy_expand_us)
    }
}

impl Drop for SearchPhaseTimer {
    fn drop(&mut self) {
        let Some(start) = self.start else {
            return;
        };
        let us = start.elapsed().as_secs_f64() * 1e6;
        with_phases(|phases| *(self.field)(phases) += us);
    }
}

/// The number of candidates a resolver returned (after restriction).
pub(crate) fn add_candidates(count: u64) {
    with_phases(|phases| {
        if let Some(path) = phases.current.map(SearchPath::index) {
            phases.recall_candidates[path] = phases.recall_candidates[path].saturating_add(count);
        }
    });
}

/// A restriction step: `before` candidates entering it, `after` kept.
pub(crate) fn add_restriction(before: u64, after: u64) {
    with_phases(|phases| {
        if let Some(path) = phases.current.map(SearchPath::index) {
            phases.candidates_before[path] = phases.candidates_before[path].saturating_add(before);
            phases.candidates_after[path] = phases.candidates_after[path].saturating_add(after);
        }
    });
}

/// `_source` documents read to verify a candidate set.
pub(crate) fn add_source_verify(read: u64) {
    with_phases(|phases| {
        if let Some(path) = phases.current.map(SearchPath::index) {
            phases.source_verify_reads[path] =
                phases.source_verify_reads[path].saturating_add(read);
        }
    });
}

/// Dictionary terms visited by a term scan (`range`, geo).
pub(crate) fn add_terms_visited(count: u64) {
    with_phases(|phases| phases.terms_visited = phases.terms_visited.saturating_add(count));
}

/// Dictionary terms a term scan accepted.
pub(crate) fn add_terms_accepted(count: u64) {
    with_phases(|phases| phases.terms_accepted = phases.terms_accepted.saturating_add(count));
}

/// Postings (document ids) read while a term scan unions its terms.
pub(crate) fn add_postings_visited(count: u64) {
    with_phases(|phases| phases.postings_visited = phases.postings_visited.saturating_add(count));
}

/// Fuzzy expansions decoded by the resolver of this request.
pub(crate) fn add_fuzzy_terms(count: u64) {
    with_phases(|phases| phases.fuzzy_terms = phases.fuzzy_terms.saturating_add(count));
}

/// Time inside one step of the fuzzy resolution. Attribution is to the
/// request, not to a path: the expansions are walked by the same resolver
/// whichever path asked for them.
pub(crate) fn add_fuzzy_step(step: FuzzyStep, ns: u64) {
    with_phases(|phases| {
        let slot = match step {
            FuzzyStep::PostingsUnion => &mut phases.fuzzy_postings_union_ns,
            FuzzyStep::Dedup => &mut phases.fuzzy_dedup_ns,
            FuzzyStep::TokensUnion => &mut phases.fuzzy_tokens_union_ns,
            FuzzyStep::TokensIntersect => &mut phases.fuzzy_tokens_intersect_ns,
        };
        *slot = slot.saturating_add(ns);
    });
}

/// The fuzzy resolution steps `surch_dbg_fuzzy_*_us` separate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FuzzyStep {
    /// Concatenating the postings of one token's expanded terms.
    PostingsUnion,
    /// Sorting + de-duplicating that concatenation.
    Dedup,
    /// Merging two tokens with OR.
    TokensUnion,
    /// Merging two tokens with AND.
    TokensIntersect,
}

/// Raise the peak of the temporary buffers materialised for the path
/// currently executing. Called only where a large buffer is built (candidate
/// vectors, term-scan bitsets, fuzzy concatenations), never per document.
pub(crate) fn record_temp_bytes(bytes: u64) {
    with_phases(|phases| {
        if let Some(path) = phases.current.map(SearchPath::index) {
            phases.temp_bytes_peak[path] = phases.temp_bytes_peak[path].max(bytes);
        }
    });
}

/// The `Vec<u32>` of internal ids the resolution materialised.
pub(crate) const fn id_vector_bytes(count: u64) -> u64 {
    count.saturating_mul(std::mem::size_of::<u32>() as u64)
}

/// The candidate-resolution phase of one request. Only the OUTERMOST
/// resolution is timed and counted: the nested resolutions of a `bool` or a
/// `function_score` unwrap are part of their parent.
pub(crate) struct RecallTimer {
    start: Option<(Instant, usize)>,
    outermost: bool,
    entered: bool,
}

/// Start (or nest into) the candidate resolution of the path currently
/// entered.
pub(crate) fn start_recall() -> RecallTimer {
    PHASES.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(phases) = borrow.as_mut() else {
            return RecallTimer {
                start: None,
                outermost: false,
                entered: false,
            };
        };
        phases.recall_depth = phases.recall_depth.saturating_add(1);
        let outermost = phases.recall_depth == 1;
        RecallTimer {
            start: if outermost {
                phases.current.map(|path| (Instant::now(), path.index()))
            } else {
                None
            },
            outermost,
            entered: true,
        }
    })
}

impl RecallTimer {
    /// Whether this is the resolution whose counts and time are recorded.
    pub(crate) const fn outermost(&self) -> bool {
        self.outermost
    }
}

impl Drop for RecallTimer {
    fn drop(&mut self) {
        if !self.entered {
            return;
        }
        let elapsed = self.start.map(|(start, path)| {
            (
                path,
                start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64,
            )
        });
        with_phases(|phases| {
            phases.recall_depth = phases.recall_depth.saturating_sub(1);
            if let Some((path, ns)) = elapsed {
                phases.recall_ns[path] = phases.recall_ns[path].saturating_add(ns);
            }
        });
    }
}

/// Emit every series of the search that just ran. Called once per request,
/// before the response is handed back, so a request that ends in an error
/// still reports what it measured (`path="error"`).
pub(crate) fn flush(phases: &Phases, decoded: PostingsDecodeWork) {
    // Legacy series: same names, same units, same unconditional recording.
    metrics::histogram!("surch_score_ctx_load_us").record(phases.score_ctx_load_us);
    metrics::histogram!("surch_fuzzy_expand_us").record(phases.fuzzy_expand_us);
    metrics::histogram!("surch_postings_decoded").record(decoded.postings as f64);
    metrics::histogram!("surch_blocks_decoded").record(decoded.blocks as f64);

    match phases.served {
        Some(path) => count_served(path.as_str()),
        None => count_served("error"),
    }

    for path in SearchPath::ALL {
        let index = path.index();
        let label = path.as_str();
        record_ns(
            "surch_dbg_generic_recall_us",
            label,
            phases.recall_ns[index],
        );
        record_ns(
            "surch_dbg_source_verify_us",
            label,
            phases.source_verify_ns[index],
        );
        record_ns("surch_dbg_scoring_us", label, phases.scoring_ns[index]);
        record_ns("surch_dbg_sort_keys_us", label, phases.sort_keys_ns[index]);
        record_ns("surch_dbg_selection_us", label, phases.selection_ns[index]);
        record_ns("surch_dbg_hydration_us", label, phases.hydration_ns[index]);
        record_count(
            "surch_dbg_recall_candidates",
            label,
            phases.recall_candidates[index],
        );
        record_count(
            "surch_dbg_candidates_before",
            label,
            phases.candidates_before[index],
        );
        record_count(
            "surch_dbg_candidates_after",
            label,
            phases.candidates_after[index],
        );
        record_count(
            "surch_dbg_source_verify_reads",
            label,
            phases.source_verify_reads[index],
        );
        record_count("surch_dbg_temp_bytes", label, phases.temp_bytes_peak[index]);
    }

    // Request totals: they cover work several paths (and scoring) share.
    for (name, value) in [
        ("surch_dbg_postings_terms_visited", phases.terms_visited),
        ("surch_dbg_postings_terms_accepted", phases.terms_accepted),
        ("surch_dbg_postings_visited", phases.postings_visited),
        ("surch_dbg_fuzzy_expansions", phases.fuzzy_terms),
    ] {
        if value > 0 {
            metrics::histogram!(name).record(value as f64);
        }
    }
    record_ns(
        "surch_dbg_fuzzy_postings_union_us",
        "",
        phases.fuzzy_postings_union_ns,
    );
    record_ns("surch_dbg_fuzzy_dedup_us", "", phases.fuzzy_dedup_ns);
    record_ns(
        "surch_dbg_fuzzy_tokens_union_us",
        "",
        phases.fuzzy_tokens_union_ns,
    );
    record_ns(
        "surch_dbg_fuzzy_tokens_intersect_us",
        "",
        phases.fuzzy_tokens_intersect_ns,
    );
    record_ns("surch_dbg_postings_decode_us", "", decoded.decode_ns);
    record_ns("surch_dbg_postings_validate_us", "", decoded.validate_ns);
}

fn count_served(path: &'static str) {
    metrics::counter!("surch_search_path_total", "path" => path).increment(1);
}

/// Record a nanosecond accumulator in microseconds, only when the phase ran.
fn record_ns(name: &'static str, path: &'static str, ns: u64) {
    if ns == 0 {
        return;
    }
    if path.is_empty() {
        metrics::histogram!(name).record(ns as f64 / 1_000.0);
    } else {
        metrics::histogram!(name, "path" => path).record(ns as f64 / 1_000.0);
    }
}

/// Record a count accumulator, only when the phase ran.
fn record_count(name: &'static str, path: &'static str, count: u64) {
    if count == 0 {
        return;
    }
    metrics::histogram!(name, "path" => path).record(count as f64);
}

/// Time one fuzzy resolution step of the request (no path label: the step
/// belongs to the resolver, whichever path asked for it).
pub(crate) struct FuzzyStepTimer(Option<(Instant, FuzzyStep)>);

impl FuzzyStepTimer {
    pub(crate) fn start(step: FuzzyStep) -> Self {
        let active = PHASES.with(|cell| cell.borrow().is_some());
        Self(active.then(|| (Instant::now(), step)))
    }
}

impl Drop for FuzzyStepTimer {
    fn drop(&mut self) {
        if let Some((start, step)) = self.0 {
            let ns = start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
            add_fuzzy_step(step, ns);
        }
    }
}
