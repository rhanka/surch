//! Block-Max WAND / MaxScore OR-match top-K with skip-list block
//! leapfrogging (Track A, Lot 3).
//!
//! Lot 1 shipped per-128 Block-Max WAND contribution skipping inside the
//! OR-match top-K loop: once the running top-K threshold exceeds a
//! token's per-block upper-bound contribution, a block that contains no
//! already-scored doc contributes nothing and is `continue`-d over. But
//! that loop still *iterates* every block linearly — on a long posting
//! list (TREC-COVID: thousands of 128-blocks per common term) the skip
//! decision is paid once per block even when hundreds of consecutive
//! blocks are all skippable.
//!
//! Lot 3 keeps the exact same skip *decision* but replaces the linear
//! block walk with the Lot 2 codec [`BlockSkipList`] cursor
//! (`advance_to`). When the current block is skippable
//! (`!allow_new_docs && block_max < threshold` and no already-scored doc
//! falls in the block's `[min_doc_id, max_doc_id]` range), we ask the
//! BTreeMap of already-scored docs for the *next* scored doc id past this
//! block, then leapfrog the cursor straight to the block that contains
//! it — jumping over every intervening block in `O(log N_blocks)` instead
//! of touching each one. If no scored doc remains past the current block,
//! the rest of the token's posting list cannot change top-K at all and the
//! token loop terminates early.
//!
//! The ranking output is **byte-for-byte identical** to the linear-walk
//! Lot 1 path: skipping a block is only ever done when that block
//! provably cannot enter or improve a top-K candidate, so the set of
//! `(doc_id, score)` pairs accumulated is unchanged. The skip is a pure
//! performance optimisation. A perf counter ([`MaxScoreOutcome::blocks_skipped`])
//! exposes how many 128-blocks the cursor leapfrogged so tests can assert
//! the skip list is doing work.
//!
//! # Chantier C1 — le seuil compétitif VIT
//!
//! Le seuil n'était rafraîchi qu'ENTRE tokens. Sur un token unique il
//! restait donc à `-inf` pour toute la requête : `allow_new_docs` était
//! toujours vrai, `skippable` toujours faux, et les `df` postings étaient
//! tous scorés — la dégénérescence que documentait la version précédente de
//! [`MaxScoreOutcome::blocks_skipped`] (« Zero when no token triggered a
//! block skip (e.g. a single token…) »).
//!
//! Deux corrections, toutes deux à résultat observable INCHANGÉ :
//!
//! 1. **mono-token** : la porte est réévaluée à chaque bloc contre un seuil
//!    vivant (`SingleTokenGate`), et le parcours S'ARRÊTE dès que `limit`
//!    documents ont atteint le majorant du terme. Licite parce qu'un score
//!    inséré est alors définitif, que le parcours est ascendant en `doc_id`
//!    et que le départage du top-K est `doc_id` croissant : un document
//!    ultérieur ex æquo avec le K-ième PERD (cf.
//!    [`crate::topk::MinCompetitiveScore`], qui porte la démonstration) ;
//! 2. **multi-token** : la sémantique de porte est laissée telle quelle —
//!    les valeurs de `scored` y sont des sommes PARTIELLES et un document
//!    peut encore grossir. Seul le test de borne du saut de bloc passe de
//!    `<` à `<=`, ce qui ne peut rien changer puisque, sous
//!    `!allow_new_docs` et sans document déjà scoré dans la plage du bloc,
//!    le bloc ne produit ni ne met à jour quoi que ce soit.

use crate::topk::MinCompetitiveScore;
use std::collections::BTreeMap;
use surch_codec::postings_block::{BlockSkipEntry, BlockSkipList, PostingsBlockError};

/// Number of postings per logical block. Must match
/// `surch_index::postings::BLOCK_SIZE` and the codec `FOR_BLOCK_SIZE`.
pub const BLOCK_SIZE: usize = surch_codec::postings_block::FOR_BLOCK_SIZE;

/// One query token's contribution to the OR-match, expressed as the data
/// the MaxScore loop needs: its postings (already sorted by ascending
/// `doc_id`), the per-block upper-bound contribution
/// (`block_max_contribs[i]` bounds block `i = doc_ids[i*128 ..
/// (i+1)*128]`), and the token-level max contribution used to order
/// tokens and gate `allow_new_docs`.
///
/// `doc_ids` / `freqs` borrow the live, index-aligned SoA slices (Lot C
/// Phase 1 levier 5: `surch_index::postings::PostingsList::doc_ids` /
/// `::freqs`, sorted by ascending `doc_id`) straight from the in-memory
/// term dictionary — the OR-match loop reads `doc_id` + `freq` directly,
/// so the search path no longer deep-copies the posting list into an
/// owned `Vec<(u32, u64)>` per query (optimisation #7). The per-doc score
/// is computed by the caller-supplied closure passed to
/// [`MaxScoreExecutor::run`], which widens `freq` (`u32`) to the `u64`
/// term-frequency the BM25 scorer expects, so this module stays free of
/// BM25 / norms specifics and is reusable across single-field `Match` and
/// per-field `multi_match`.
#[derive(Debug, Clone)]
pub struct MaxScoreToken<'a> {
    /// `doc_id` channel, sorted by ascending `doc_id`.
    pub doc_ids: &'a [u32],
    /// `freq` channel, index-aligned with `doc_ids` (posting `i` is
    /// `(doc_ids[i], freqs[i])`).
    pub freqs: &'a [u32],
    /// Per-block contribution upper bound, aligned with
    /// `doc_ids.chunks(BLOCK_SIZE)`. `block_max_contribs.len()` must be
    /// `doc_ids.len().div_ceil(BLOCK_SIZE)`.
    pub block_max_contribs: &'a [f64],
    /// Token-level max contribution (the max over all blocks, including
    /// the repeat boost). Used to sort tokens descending and to decide
    /// whether new docs may still enter top-K for this token.
    pub max_contrib: f64,
}

/// MaxScore can stop on cancellation or a
/// programmer-bug-level invariant violation (block metadata misaligned
/// with postings, or non-monotonic blocks), surfaced as a typed error so
/// the skip path never panics.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MaxScoreError {
    #[error(transparent)]
    Cancelled(#[from] surch_types::execution::CancelCause),
    /// `block_max_contribs.len()` did not equal
    /// `postings.len().div_ceil(BLOCK_SIZE)` for some token.
    #[error("token {token}: block_max_contribs len {got} != expected {expected}")]
    BlockMetaMisaligned {
        token: usize,
        got: usize,
        expected: usize,
    },
    /// The codec [`BlockSkipList`] builder rejected the per-block ranges
    /// (postings not strictly increasing across blocks).
    #[error("block skip list invariant violated: {0}")]
    BlockSkip(String),
}

/// Result of a MaxScore OR-match run: the accumulated `(doc_id, score)`
/// map plus the perf counter that proves the skip list leapfrogged whole
/// blocks rather than walking them one by one.
#[derive(Debug, Clone, PartialEq)]
pub struct MaxScoreOutcome {
    /// Final scored docs, keyed by doc id (ascending). Identical to the
    /// linear-walk Lot 1 path for the same inputs.
    pub scored: BTreeMap<u32, f64>,
    /// Number of 128-blocks whose postings were never examined, summed
    /// across tokens: those the skip-list cursor leapfrogged over, plus
    /// (chantier C1) those left unread when a mono-token run terminated
    /// early. Zero when no token triggered a skip and no run stopped
    /// early — e.g. a `limit` larger than the whole posting list.
    pub blocks_skipped: usize,
    /// Chantier C1 : au moins un token a cessé son parcours avant la fin
    /// de ses postings parce que le seuil compétitif vivant prouvait
    /// qu'aucun document ultérieur ne pouvait entrer dans le top-K.
    /// Faux quand le parcours est allé au bout, ce qui reste le cas de
    /// toute exécution multi-token (cf. [`MaxScoreExecutor::run`]).
    pub early_terminated: bool,
}

/// Porte compétitive VIVANTE du mode MONO-TOKEN, en O(1) mémoire.
///
/// N'est armée qu'avec un token unique (cf. [`MaxScoreExecutor::run`]), le
/// seul régime dans lequel un score inséré dans `scored` est DÉFINITIF : sans
/// token ultérieur il ne peut plus être augmenté, donc le K-ième meilleur
/// courant est bien le K-ième meilleur score FINAL parmi les documents déjà
/// collectés. En multi-token les valeurs de `scored` sont des sommes
/// PARTIELLES ; le rafraîchissement entre tokens y reste l'unique mécanisme,
/// strictement inchangé.
///
/// # Pourquoi un simple compteur suffit
///
/// Ce qu'on veut savoir est : « le K-ième meilleur a-t-il rejoint la borne
/// `bound` du terme ? », car c'est la seule condition qui puisse fermer la
/// porte — `bound` majorant tout score, `admits(bound)` ne devient faux que
/// si le K-ième meilleur ATTEINT `bound`. Or le K-ième meilleur atteint
/// `bound` si et seulement si au moins `limit` documents collectés ont un
/// score `>= bound`. Suivre les `limit` meilleurs scores dans un tampon
/// trié donnerait exactement la même réponse en payant `8 × limit` octets et
/// une insertion triée par document : un compteur est équivalent, et gratuit.
#[derive(Debug)]
struct SingleTokenGate {
    limit: usize,
    /// `token.max_contrib` : majorant PROUVÉ (contrat du champ) du score de
    /// tout document de ce token.
    bound: f64,
    /// Nombre de documents collectés dont le score atteint `bound`.
    at_bound: usize,
    /// Le seuil compétitif partagé — c'est LUI qui porte la règle stricte,
    /// pas ce type.
    min_competitive: MinCompetitiveScore,
}

impl SingleTokenGate {
    fn new(limit: usize, bound: f64) -> Self {
        Self {
            limit,
            bound,
            at_bound: 0,
            min_competitive: MinCompetitiveScore::unset(),
        }
    }

    /// Enregistre le score FINAL d'un document nouvellement collecté.
    fn observe(&mut self, score: f64) {
        if self.limit == 0 || score < self.bound {
            return;
        }
        self.at_bound += 1;
        if self.at_bound >= self.limit {
            // Le K-ième meilleur vaut désormais `bound`.
            self.min_competitive.observe_kth_best(self.bound);
        }
    }

    /// `true` si un document dont le score est majoré par `upper_bound` peut
    /// encore entrer dans le top-K. Comparaison STRICTE : cf.
    /// [`MinCompetitiveScore`].
    fn admits(&self, upper_bound: f64) -> bool {
        self.min_competitive.admits(upper_bound)
    }
}

/// Résultat du parcours d'un token : blocs non examinés, et arrêt anticipé.
#[derive(Debug)]
struct TokenWalk {
    blocks_skipped: usize,
    early_terminated: bool,
}

/// MaxScore OR-match executor with skip-list block leapfrogging.
///
/// `limit` is the top-K size; the running threshold is the K-th best
/// score seen so far (or `-inf` until `limit` docs are scored).
#[derive(Debug)]
pub struct MaxScoreExecutor {
    limit: usize,
    early_termination: bool,
}

impl MaxScoreExecutor {
    /// Build an executor for a top-`limit` OR-match.
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            early_termination: true,
        }
    }

    /// Chantier C1 — désactive la terminaison anticipée mono-token, et donc
    /// tout écart avec la sémantique d'avant C1.
    ///
    /// À utiliser dès que la sortie n'est PAS directement le top-K rendu au
    /// client. C'est le cas du `multi_match`, qui exécute un run PAR CHAMP
    /// puis COMBINE les résultats (`max` par document) : la fenêtre finale y
    /// est celle de la combinaison, pas celle d'un run, et le raisonnement
    /// d'exactitude devrait alors porter sur la combinaison. On préfère ne
    /// pas en dépendre.
    pub fn without_early_termination(mut self) -> Self {
        self.early_termination = false;
        self
    }

    /// Run the MaxScore loop over `tokens` (which the caller has NOT
    /// necessarily sorted — this method sorts a working copy by
    /// descending `max_contrib`). `score_doc(token_idx, doc_id,
    /// term_freq)` returns the per-doc contribution for that token, or
    /// `None` to skip the doc (e.g. missing/zero doc length). The closure
    /// must be deterministic and side-effect-free; it is called at most
    /// once per `(token, doc)` pair that survives the skip gate.
    ///
    /// Returns the accumulated scores and the blocks-skipped counter.
    pub fn run<F>(
        &self,
        tokens: &[MaxScoreToken<'_>],
        mut score_doc: F,
    ) -> Result<MaxScoreOutcome, MaxScoreError>
    where
        F: FnMut(usize, u32, u64) -> Option<f64>,
    {
        // Validate block-metadata alignment up front, and pre-build the
        // skip list per token so the inner loop only leapfrogs.
        let mut ordered: Vec<(usize, &MaxScoreToken<'_>)> = tokens.iter().enumerate().collect();
        let mut skip_lists: Vec<Option<BlockSkipList>> = Vec::with_capacity(tokens.len());
        for (token_idx, token) in tokens.iter().enumerate() {
            let expected = token.doc_ids.len().div_ceil(BLOCK_SIZE);
            if token.block_max_contribs.len() != expected {
                return Err(MaxScoreError::BlockMetaMisaligned {
                    token: token_idx,
                    got: token.block_max_contribs.len(),
                    expected,
                });
            }
            skip_lists.push(
                build_skip_list(token.doc_ids)
                    .map_err(|err| MaxScoreError::BlockSkip(err.to_string()))?,
            );
        }

        // Tokens drive in descending max_contrib order: the most
        // selective term first so the threshold rises early and gates
        // the cheaper tokens hard.
        ordered.sort_by(|a, b| {
            b.1.max_contrib
                .partial_cmp(&a.1.max_contrib)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let mut scored: BTreeMap<u32, f64> = BTreeMap::new();
        let mut threshold = f64::NEG_INFINITY;
        let mut blocks_skipped = 0usize;
        let mut early_terminated = false;

        // Chantier C1 — le seuil compétitif VIT, mais seulement là où c'est
        // DÉMONTRABLE. Avec un token unique, le score qu'un document reçoit
        // est définitif dès son insertion : le K-ième meilleur courant est
        // donc le vrai K-ième meilleur parmi les documents déjà collectés,
        // et `token.max_contrib` (contrat du champ : majorant de la
        // contribution de CE token, boost compris) majore le score de tout
        // document restant. Avec plusieurs tokens, `scored` ne porte que des
        // sommes partielles et un document vu ici peut encore grossir sur un
        // token suivant : la sémantique de porte reste alors STRICTEMENT
        // celle d'avant ce chantier (rafraîchissement entre tokens), pour ne
        // rien changer au résultat observable.
        let mut live = if self.early_termination && tokens.len() == 1 {
            tokens
                .first()
                .map(|token| SingleTokenGate::new(self.limit, token.max_contrib))
        } else {
            None
        };

        let remaining = remaining_upper_bounds(&ordered);
        for (position, (token_idx, token)) in ordered.into_iter().enumerate() {
            let allow_new_docs = admits_new_docs(remaining[position], threshold);
            let skip_list = skip_lists[token_idx].as_ref();

            let walk = self.run_token(
                token_idx,
                token,
                skip_list,
                allow_new_docs,
                threshold,
                live.as_mut(),
                &mut scored,
                &mut score_doc,
            )?;
            blocks_skipped += walk.blocks_skipped;
            early_terminated |= walk.early_terminated;

            // Refresh the threshold to the K-th best score so the next
            // (cheaper) token is gated against the tightest bound.
            if scored.len() >= self.limit && self.limit > 0 {
                let mut values: Vec<f64> = scored.values().copied().collect();
                let k = values.len() - self.limit;
                values.select_nth_unstable_by(k, |a, b| {
                    a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
                });
                threshold = values[k];
            }
        }

        Ok(MaxScoreOutcome {
            scored,
            blocks_skipped,
            early_terminated,
        })
    }

    /// Walk a single token's postings, leapfrogging skippable blocks via
    /// the skip-list cursor. Renvoie les blocs dont les postings n'ont pas
    /// été examinés et si le parcours s'est arrêté avant la fin (chantier
    /// C1). `live` n'est `Some` qu'en mode mono-token.
    #[allow(clippy::too_many_arguments)]
    fn run_token<F>(
        &self,
        token_idx: usize,
        token: &MaxScoreToken<'_>,
        skip_list: Option<&BlockSkipList>,
        allow_new_docs_between_tokens: bool,
        threshold: f64,
        mut live: Option<&mut SingleTokenGate>,
        scored: &mut BTreeMap<u32, f64>,
        score_doc: &mut F,
    ) -> Result<TokenWalk, MaxScoreError>
    where
        F: FnMut(usize, u32, u64) -> Option<f64>,
    {
        let doc_ids = token.doc_ids;
        let freqs = token.freqs;
        let num_blocks = token.block_max_contribs.len();
        let mut blocks_skipped = 0usize;
        let mut early_terminated = false;
        let mut block_idx = 0usize;

        let mut visited = 0;
        while block_idx < num_blocks {
            surch_types::execution::Stage::Scoring.at(visited)?;
            visited += BLOCK_SIZE;
            // Chantier C1 — mode mono-token : la porte est rouverte à
            // CHAQUE bloc contre le seuil vivant, au lieu d'être figée pour
            // tout le token. La comparaison est STRICTE
            // ([`MinCompetitiveScore`]) : un document ex æquo avec le
            // K-ième perd son départage `doc_id` puisque le parcours est
            // ascendant. Sur le corpus deces, où presque tous les scores
            // d'un terme sont égaux, c'est exactement ce qui élague.
            let allow_new_docs = match live.as_deref() {
                Some(live) => live.admits(token.max_contrib),
                None => allow_new_docs_between_tokens,
            };
            if live.is_some() && !allow_new_docs {
                // Mono-token : aucun document restant ne peut plus entrer
                // (leur score est majoré par `max_contrib`) et aucun
                // document déjà collecté ne peut plus être amélioré (il n'y
                // a pas de token suivant). Le reste du terme est mort.
                blocks_skipped += num_blocks - block_idx;
                early_terminated = true;
                break;
            }
            let block_start = block_idx * BLOCK_SIZE;
            let block_end = ((block_idx + 1) * BLOCK_SIZE).min(doc_ids.len());
            let block_doc_ids = &doc_ids[block_start..block_end];
            let block_freqs = &freqs[block_start..block_end];
            if block_doc_ids.is_empty() {
                block_idx += 1;
                continue;
            }
            let block_max = token.block_max_contribs[block_idx];
            let block_first = block_doc_ids[0];
            let block_last = block_doc_ids[block_doc_ids.len() - 1];

            // Block-level skip decision. Exactitude : sous
            // `!allow_new_docs`, la boucle de scoring ci-dessous ignore
            // tout document absent de `scored` ; si en plus AUCUN document
            // de `scored` ne tombe dans `[block_first, block_last]`, le bloc
            // ne peut rien produire ni rien mettre à jour. Le test de borne
            // est donc du pur zèle, et le passer de `<` à `<=` (chantier
            // C1 : un bloc dont le majorant ÉGALE le seuil ne contient que
            // des ex æquo, qui perdent leur départage `doc_id`) ne peut pas
            // changer le résultat — seulement élargir l'élagage.
            let skippable = !allow_new_docs
                && block_max <= threshold
                && scored.range(block_first..=block_last).next().is_none();

            if skippable {
                // Lot 3 leapfrog: the next doc that *could* still change
                // top-K (a doc already scored from a rarer token) is the
                // first scored doc id strictly past this block's
                // max_doc_id. If none exists, no later block in this
                // token can contribute either — stop the token.
                let Some((&next_scored, _)) = scored.range(block_last + 1..).next() else {
                    break;
                };

                // Jump straight to the block holding `next_scored` using
                // the skip-list cursor (O(log N_blocks)) instead of
                // re-evaluating every intervening block.
                let target_block = match skip_list {
                    Some(list) => seek_block(list, next_scored, block_idx),
                    // No skip list (<=1 block) cannot happen here because
                    // we already advanced past a block; fall back to a
                    // linear bump.
                    None => block_idx + 1,
                };
                let target_block = target_block.max(block_idx + 1).min(num_blocks);
                // Count the blocks we leapfrogged (everything strictly
                // between the current block and the target).
                blocks_skipped += target_block.saturating_sub(block_idx + 1);
                block_idx = target_block;
                continue;
            }

            // Score the block. `allow_new_docs` controls whether a doc
            // not yet in `scored` may be inserted; docs already scored
            // are always updated (a rarer token may have seeded them).
            for (&doc_id, &freq) in block_doc_ids.iter().zip(block_freqs) {
                // Widen the stored `u32` freq to the `u64` term-frequency
                // the scoring closure consumes — identical value, so the
                // BM25 arithmetic downstream is bit-for-bit unchanged.
                let tf = u64::from(freq);
                if tf == 0 {
                    continue;
                }
                let in_scored = scored.contains_key(&doc_id);
                if !in_scored && !allow_new_docs {
                    continue;
                }
                let Some(contrib) = score_doc(token_idx, doc_id, tf) else {
                    continue;
                };
                let entry = scored.entry(doc_id).or_insert(0.0);
                *entry += contrib;
                // Chantier C1 — le seuil est relevé DANS le token, document
                // par document. En mono-token `*entry` est le score final du
                // document (aucun token ne le complétera).
                if let Some(live) = live.as_deref_mut() {
                    let final_score = *entry;
                    live.observe(final_score);
                }
            }

            block_idx += 1;
        }

        Ok(TokenWalk {
            blocks_skipped,
            early_terminated,
        })
    }
}

/// Build a [`BlockSkipList`] over a token's doc_ids, deriving per-block
/// `(min_doc_id, max_doc_id)` ranges from the 128-chunking. Returns
/// `Ok(None)` when the posting list has 0 or 1 block (no skip benefit).
fn build_skip_list(doc_ids: &[u32]) -> Result<Option<BlockSkipList>, PostingsBlockError> {
    if doc_ids.len() <= BLOCK_SIZE {
        return Ok(None);
    }
    let entries = doc_ids
        .chunks(BLOCK_SIZE)
        .enumerate()
        .map(|(idx, chunk)| BlockSkipEntry {
            block_index: idx,
            min_doc_id: chunk[0],
            max_doc_id: chunk[chunk.len() - 1],
        });
    Ok(Some(BlockSkipList::from_block_ranges(entries)?))
}

/// Use the skip-list cursor to find the index of the first block whose
/// `max_doc_id >= target`, starting the cursor's search from
/// `from_block`. Falls back to `from_block + 1` if the cursor cannot
/// position past the current block (degenerate input).
fn seek_block(skip_list: &BlockSkipList, target: u32, from_block: usize) -> usize {
    let mut cursor = surch_codec::postings_block::BlockSkipCursor::resume(skip_list, from_block);
    match cursor.advance_to(target) {
        Some(entry) => entry.block_index,
        // Target past the last block: jump to the end so the token loop
        // terminates.
        None => skip_list.entries().len(),
    }
}

/// L7: upper bound of the final score of a document first seen at each
/// position of `ordered`: the sum of the `max_contrib` of that token and
/// every later one. The previous gate compared the CURRENT token's bound
/// alone, which could exclude a document matching several later tokens
/// whose bounds add up past the threshold (classic MaxScore keeps the
/// cumulative bound of the non-essential lists).
fn remaining_upper_bounds(ordered: &[(usize, &MaxScoreToken<'_>)]) -> Vec<f64> {
    let mut remaining = vec![0.0_f64; ordered.len()];
    let mut sum = 0.0_f64;
    for (position, (_, token)) in ordered.iter().enumerate().rev() {
        sum += token.max_contrib;
        remaining[position] = sum;
    }
    remaining
}

/// L7: whether a document whose final score is bounded by `upper_bound` may
/// still enter the top-K whose current K-th best (partial) score is
/// `threshold`. Callers round the final `f64` sum to `f32` (Lucene's
/// `(float)` of a `double` sum), and two `f64` sums that round to the SAME
/// `f32` tie and are then broken by doc id — so the comparison is made on
/// the rounded values: `(f32) bound < (f32) threshold` proves the document
/// strictly loses, anything else must still be scored.
fn admits_new_docs(upper_bound: f64, threshold: f64) -> bool {
    threshold == f64::NEG_INFINITY || (upper_bound as f32) >= (threshold as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Linear-walk reference implementation of the exact Lot 1 MaxScore
    /// semantics (no skip-list leapfrog) used as the correctness oracle.
    fn linear_reference<F>(
        tokens: &[MaxScoreToken<'_>],
        limit: usize,
        mut score_doc: F,
    ) -> BTreeMap<u32, f64>
    where
        F: FnMut(usize, u32, u64) -> Option<f64>,
    {
        let mut ordered: Vec<(usize, &MaxScoreToken<'_>)> = tokens.iter().enumerate().collect();
        ordered.sort_by(|a, b| {
            b.1.max_contrib
                .partial_cmp(&a.1.max_contrib)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut scored: BTreeMap<u32, f64> = BTreeMap::new();
        let mut threshold = f64::NEG_INFINITY;
        let remaining = remaining_upper_bounds(&ordered);
        for (position, (token_idx, token)) in ordered.into_iter().enumerate() {
            let allow_new_docs = admits_new_docs(remaining[position], threshold);
            let blocks = token
                .doc_ids
                .chunks(BLOCK_SIZE)
                .zip(token.freqs.chunks(BLOCK_SIZE));
            for (block_idx, (doc_id_block, freq_block)) in blocks.enumerate() {
                if doc_id_block.is_empty() {
                    continue;
                }
                let block_max = token.block_max_contribs[block_idx];
                if !allow_new_docs && block_max < threshold {
                    let block_first = doc_id_block[0];
                    let block_last = doc_id_block[doc_id_block.len() - 1];
                    if scored.range(block_first..=block_last).next().is_none() {
                        continue;
                    }
                }
                for (&doc_id, &freq) in doc_id_block.iter().zip(freq_block) {
                    let tf = u64::from(freq);
                    if tf == 0 {
                        continue;
                    }
                    let in_scored = scored.contains_key(&doc_id);
                    if !in_scored && !allow_new_docs {
                        continue;
                    }
                    let Some(contrib) = score_doc(token_idx, doc_id, tf) else {
                        continue;
                    };
                    *scored.entry(doc_id).or_insert(0.0) += contrib;
                }
            }
            if scored.len() >= limit && limit > 0 {
                let mut values: Vec<f64> = scored.values().copied().collect();
                let k = values.len() - limit;
                values.select_nth_unstable_by(k, |a, b| {
                    a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
                });
                threshold = values[k];
            }
        }
        scored
    }

    /// A simple deterministic per-doc contribution: a token's contrib is
    /// `weight / (1 + term_freq fraction)` — monotone, finite, and
    /// bounded by `block_max_contribs` so the skip decision is sound.
    fn make_token<'a>(
        doc_ids: &'a [u32],
        freqs: &'a [u32],
        block_max: &'a mut Vec<f64>,
        weight: f64,
    ) -> MaxScoreToken<'a> {
        // The per-doc contribution we use below is exactly `weight` for
        // every doc, so every block's upper bound is `weight`.
        block_max.clear();
        block_max.extend(doc_ids.chunks(BLOCK_SIZE).map(|_| weight));
        MaxScoreToken {
            doc_ids,
            freqs,
            block_max_contribs: block_max,
            max_contrib: weight,
        }
    }

    fn score_const(weight_by_token: &[f64]) -> impl FnMut(usize, u32, u64) -> Option<f64> + '_ {
        move |token_idx, _doc_id, _tf| Some(weight_by_token[token_idx])
    }

    /// Fenêtre top-K d'une carte de scores, avec LE comparateur partagé du
    /// dépôt (`surch_search::topk::scored_pair_ordering`) — la même règle que
    /// le collecteur borné de `surch-api`.
    fn fenetre_topk(scored: &BTreeMap<u32, f64>, limit: usize) -> Vec<(u32, u64)> {
        let mut paires: Vec<(f64, u32)> = scored.iter().map(|(&id, &s)| (s, id)).collect();
        paires.sort_by(crate::topk::scored_pair_ordering);
        paires
            .into_iter()
            .take(limit)
            .map(|(score, id)| (id, score.to_bits()))
            .collect()
    }

    /// Chantier C1 — cas NOMINAL du corpus deces : un token unique et des
    /// scores TOUS ÉGAUX. Avant C1 le seuil restait à `-inf` pour un token
    /// unique, `allow_new_docs` était toujours vrai, aucun bloc n'était
    /// jamais sauté et les `df` postings étaient tous scorés. Le seuil vit
    /// désormais À L'INTÉRIEUR du token : dès que K ex æquo sont collectés,
    /// aucun document ultérieur ne peut battre le K-ième (il perdrait son
    /// départage `doc_id`), et le parcours s'arrête — SANS changer d'un bit
    /// la fenêtre top-K.
    #[test]
    fn single_token_termine_tot_sur_des_ex_aequo() {
        let doc_ids: Vec<u32> = (0..300).collect();
        let freqs: Vec<u32> = vec![1; doc_ids.len()];
        let mut bm = Vec::new();
        let token = make_token(&doc_ids, &freqs, &mut bm, 2.0);
        let weights = [2.0];
        let limit = 10usize;
        let outcome = MaxScoreExecutor::new(limit)
            .run(&[token], score_const(&weights))
            .expect("run");

        let mut bm_ref = Vec::new();
        let token_ref = make_token(&doc_ids, &freqs, &mut bm_ref, 2.0);
        let reference = linear_reference(&[token_ref], limit, score_const(&weights));

        assert_eq!(
            fenetre_topk(&outcome.scored, limit),
            fenetre_topk(&reference, limit),
            "la terminaison anticipée ne doit changer NI les documents, NI \
             leur ordre, NI leurs scores"
        );
        assert!(
            outcome.early_terminated,
            "le parcours mono-token doit s'arrêter tôt sur des ex æquo"
        );
        assert!(
            outcome.blocks_skipped > 0,
            "des blocs doivent rester non lus, got {}",
            outcome.blocks_skipped
        );
        assert!(
            outcome.scored.len() < doc_ids.len(),
            "moins de `df` documents doivent être scorés, got {}",
            outcome.scored.len()
        );
    }

    /// Le pendant du test précédent : quand `limit` dépasse le `df`, le
    /// seuil ne s'arme jamais et le parcours doit rester INTÉGRAL.
    #[test]
    fn single_token_sans_seuil_arme_parcourt_tout() {
        let doc_ids: Vec<u32> = (0..300).collect();
        let freqs: Vec<u32> = vec![1; doc_ids.len()];
        let mut bm = Vec::new();
        let token = make_token(&doc_ids, &freqs, &mut bm, 2.0);
        let weights = [2.0];
        let outcome = MaxScoreExecutor::new(1_000)
            .run(&[token], score_const(&weights))
            .expect("run");
        assert_eq!(outcome.scored.len(), 300);
        assert_eq!(outcome.blocks_skipped, 0);
        assert!(!outcome.early_terminated);
    }

    /// `limit == 0` ne doit JAMAIS armer le seuil (sinon tout serait
    /// élagué dès le premier document).
    #[test]
    fn single_token_limit_zero_ne_prune_rien() {
        let doc_ids: Vec<u32> = (0..300).collect();
        let freqs: Vec<u32> = vec![1; doc_ids.len()];
        let mut bm = Vec::new();
        let token = make_token(&doc_ids, &freqs, &mut bm, 2.0);
        let weights = [2.0];
        let outcome = MaxScoreExecutor::new(0)
            .run(&[token], score_const(&weights))
            .expect("run");
        assert_eq!(outcome.scored.len(), 300);
        assert!(!outcome.early_terminated);
    }

    /// Scores réellement DISTINCTS : la terminaison anticipée ne doit
    /// s'engager qu'une fois le K-ième meilleur atteint, et la fenêtre
    /// top-K doit rester identique à la référence linéaire.
    #[test]
    fn single_token_scores_distincts_conserve_la_fenetre() {
        // Le score décroît avec le `doc_id` : les K meilleurs sont les K
        // premiers, donc le seuil se stabilise vite mais `max_contrib`
        // (majorant) reste au-dessus tant que des documents meilleurs sont
        // possibles.
        let doc_ids: Vec<u32> = (0..600).collect();
        let freqs: Vec<u32> = doc_ids.iter().map(|&d| 1 + (d % 5)).collect();
        let block_max: Vec<f64> = vec![5.0; doc_ids.len().div_ceil(BLOCK_SIZE)];
        let token = MaxScoreToken {
            doc_ids: &doc_ids,
            freqs: &freqs,
            block_max_contribs: &block_max,
            max_contrib: 5.0,
        };
        let score_tf = |_token_idx: usize, _doc_id: u32, tf: u64| Some(tf as f64);

        for limit in [1usize, 2, 10, 128, 129, 600, 900] {
            let outcome = MaxScoreExecutor::new(limit)
                .run(std::slice::from_ref(&token), score_tf)
                .expect("run");
            let reference = linear_reference(std::slice::from_ref(&token), limit, score_tf);
            assert_eq!(
                fenetre_topk(&outcome.scored, limit),
                fenetre_topk(&reference, limit),
                "fenêtre top-K divergente à limit={limit}"
            );
        }
    }

    #[test]
    fn rare_then_common_skips_blocks_and_matches_reference() {
        // Rare token: 3 docs far apart (different blocks of the common
        // token). Common token: every doc in 0..(8*128). The rare token
        // has the higher max_contrib so it drives first; once K docs are
        // scored, the common token's blocks far from any rare doc are
        // skippable and the cursor must leapfrog them.
        let common_doc_ids: Vec<u32> = (0..(8 * BLOCK_SIZE as u32)).collect();
        let common_freqs: Vec<u32> = vec![1; common_doc_ids.len()];
        let rare_doc_ids: Vec<u32> = vec![0, 3 * BLOCK_SIZE as u32, 7 * BLOCK_SIZE as u32];
        let rare_freqs: Vec<u32> = vec![5, 5, 5];

        let mut rare_bm = Vec::new();
        let mut common_bm = Vec::new();
        // rare weight high so it sorts first and lifts the threshold;
        // common weight low so its blocks fall below threshold.
        let rare = make_token(&rare_doc_ids, &rare_freqs, &mut rare_bm, 10.0);
        let common = make_token(&common_doc_ids, &common_freqs, &mut common_bm, 0.5);
        let weights = [10.0, 0.5];
        let tokens = [rare, common];

        let outcome = MaxScoreExecutor::new(3)
            .run(&tokens, score_const(&weights))
            .expect("run");

        let reference = linear_reference(&tokens, 3, score_const(&weights));
        assert_eq!(
            outcome.scored, reference,
            "skip-list MaxScore must match the linear reference exactly"
        );
        assert!(
            outcome.blocks_skipped > 0,
            "common token must leapfrog skippable blocks, got {}",
            outcome.blocks_skipped
        );
    }

    #[test]
    fn skip_matches_reference_on_seeded_corpus() {
        // Seeded xorshift corpus: many tokens with overlapping postings,
        // varied weights. The skip path MUST equal the linear reference
        // for every limit we try.
        let mut state: u32 = 0x9e37_79b9;
        let mut next = || -> u32 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };

        // Three tokens of decreasing density over a 4*128 doc id space.
        // `doc_ids` is built first (ascending, by construction), then
        // `freqs` is derived by walking it in that same ascending order —
        // same RNG draw sequence/count as the historical single-pass
        // `Posting::new(d, (n() % 7) + 1)` map.
        let make = |modulo: u32, n: &mut dyn FnMut() -> u32| -> (Vec<u32>, Vec<u32>) {
            let doc_ids: Vec<u32> = (0..(4 * BLOCK_SIZE as u32))
                .filter(|d| d.is_multiple_of(modulo))
                .collect();
            let freqs: Vec<u32> = doc_ids.iter().map(|_| (n() % 7) + 1).collect();
            (doc_ids, freqs)
        };
        let (t0_ids, t0_freqs) = make(1, &mut next); // every doc
        let (t1_ids, t1_freqs) = make(5, &mut next); // sparse
        let (t2_ids, t2_freqs) = make(50, &mut next); // rarest

        let mut bm0 = Vec::new();
        let mut bm1 = Vec::new();
        let mut bm2 = Vec::new();
        let tok0 = make_token(&t0_ids, &t0_freqs, &mut bm0, 0.3);
        let tok1 = make_token(&t1_ids, &t1_freqs, &mut bm1, 1.5);
        let tok2 = make_token(&t2_ids, &t2_freqs, &mut bm2, 4.0);
        let weights = [0.3, 1.5, 4.0];
        let tokens = [tok0, tok1, tok2];

        for limit in [1usize, 2, 5, 10, 50] {
            let outcome = MaxScoreExecutor::new(limit)
                .run(&tokens, score_const(&weights))
                .expect("run");
            let reference = linear_reference(&tokens, limit, score_const(&weights));
            assert_eq!(
                outcome.scored, reference,
                "skip-list MaxScore must match the linear reference at limit {limit}"
            );
        }
    }

    #[test]
    fn rejects_misaligned_block_metas() {
        let doc_ids: Vec<u32> = (0..300).collect();
        let freqs: Vec<u32> = vec![1; doc_ids.len()];
        // 300 postings => 3 blocks, but provide only 2 block maxes.
        let bad = MaxScoreToken {
            doc_ids: &doc_ids,
            freqs: &freqs,
            block_max_contribs: &[1.0, 1.0],
            max_contrib: 1.0,
        };
        let weights = [1.0];
        let err = MaxScoreExecutor::new(10)
            .run(&[bad], score_const(&weights))
            .unwrap_err();
        assert_eq!(
            err,
            MaxScoreError::BlockMetaMisaligned {
                token: 0,
                got: 2,
                expected: 3
            }
        );
    }
}
