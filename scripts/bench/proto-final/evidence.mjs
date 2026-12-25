// evidence.mjs — reads the raw files of a run and turns them into the readings
// of gates.mjs. A file, a row or a number that is missing is an error with its
// reason, never a zero. The formats are those of the matchID series (plan.mjs).
import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { DATAPREP, ES_DIGEST, ES_INDEXING, FROZEN, LIMITS, LOT, PARITY_QUERIES, SEARCH, SURCH_COMMIT, TYPES, Unusable, deviations, num, percentile, positive } from './gates.mjs';
import { CONTAINER, ENGINES, INDEX, SERIES } from './plan.mjs';

const refuse = (reason) => { throw new Unusable(reason); };
const list = (reasons, most = 4) => reasons.slice(0, most).join('; ') + (reasons.length > most ? `; and ${reasons.length - most} more` : '');

/** Everything a run left in its directory. What cannot be read is listed, and makes the run INVALID. */
export function loadEvidence(dir) {
  const unreadable = [];
  const read = (path, parse) => {
    if (!existsSync(join(dir, path))) return undefined;
    try {
      return parse(readFileSync(join(dir, path), 'utf8'));
    } catch {
      unreadable.push(`${path} is not readable JSON`);
      return undefined;
    }
  };
  const json = (path) => read(path, JSON.parse);
  const rows = (path) => read(path, (text) => text.split('\n').filter(Boolean).map((line) => JSON.parse(line))) ?? [];
  const engine = (name) => ({
    record: json(`raw/${name}/engine.json`),
    lot: rows(`raw/${name}/lot.ndjson`),
    traffic: rows(`raw/${name}/traffic.ndjson`),
    types: rows(`raw/${name}/types.jsonl`),
    typesMeta: json(`raw/${name}/types-meta.json`),
    throughput: json(`raw/series/h-throughput-${name}.json`),
    legs: json(`raw/series/h-p1-${name}.json`),
  });
  return {
    run: json('run.json'), chronology: json('chronology.json'), sampler: rows('raw/sampler/sampler.ndjson'),
    engines: { es: engine('es'), surch: engine('surch') }, parity: json('raw/series/i-parity.json'),
    stageA: existsSync(join(dir, 'raw/stage-a')) ? {
      indexing: json('raw/stage-a/indexing.json'), image: json('raw/stage-a/surch-image.json'),
      snapshot: json('raw/stage-a/snapshot.json'), sampler: rows('raw/stage-a/sampler.ndjson'),
    } : null,
    unreadable,
  };
}

// ---------------------------------------------------------------------------
// Rules common to every gate

const DELETED = ['server_deleted_at', 'volume_deleted_at', 'ip_deleted_at'];
const ORDER = ['created_at', 'started_at', 'measure_started_at', 'measure_ended_at', 'uploaded_at'];
const dated = (marks, key) => Date.parse(marks?.[key] ?? '');

/** The dates a stage still lacks: until there is none, the run is not closed. */
function missingDates(stage, marks) {
  const missing = [...ORDER, ...DELETED].filter((key) => !Number.isFinite(dated(marks, key)));
  return missing.length > 0 ? [`stage ${stage}: incomplete chronology (${missing.join(', ')})`] : [];
}

/** Creation, start, measure, upload and deletion, all dated, in order, within the hard bound. */
export function chronologyProblems(stage, marks) {
  const at = (key) => dated(marks, key);
  const missing = missingDates(stage, marks);
  if (missing.length > 0) return missing;
  const problems = [];
  for (const [i, key] of ORDER.slice(1).entries()) if (at(key) < at(ORDER[i])) problems.push(`stage ${stage}: ${key} is before ${ORDER[i]}`);
  for (const key of DELETED) if (at(key) < at('uploaded_at')) problems.push(`stage ${stage}: ${key} is before the upload`);
  const spent = (at('uploaded_at') - at('created_at')) / 1_000;
  if (spent > LIMITS.hardBoundS[stage]) problems.push(`stage ${stage}: ${spent} s from creation to upload, the hard bound is ${LIMITS.hardBoundS[stage]} s`);
  return problems;
}

/** Why an engine is not the frozen one, under the frozen limits, on the full corpus. */
export function engineProblems(engine, record, { expected, rehearsal, final = true }) {
  if (!record) return [`${engine}: engine.json is missing`];
  const problems = [];
  const check = (ok, reason) => { if (ok !== true) problems.push(`${engine}: ${reason}`); };
  const { image, limits, settings, restore, final: end } = record;
  const digest = engine === 'es' ? ES_DIGEST : FROZEN.surchDigest;
  check(Array.isArray(image?.repo_digests) && image.repo_digests.some((d) => d.endsWith(`@${digest}`)), `the image is not ${digest}`);
  check(typeof image?.id === 'string' && image.id === image.container_image_id, 'the container does not run the image that was checked');
  if (engine === 'es') {
    check(record.version === FROZEN.esVersion, `version ${record.version}, the protocol freezes ${FROZEN.esVersion}`);
    check(record.heap_max_bytes === FROZEN.esHeapBytes, `heap of ${record.heap_max_bytes} bytes, the protocol freezes ${FROZEN.esHeapBytes}`);
    check(settings?.queries_cache_enabled === false && settings?.requests_cache_enabled === false, 'the result caches are not read back as disabled');
  } else check(image?.revision === SURCH_COMMIT, `the image revision is ${image?.revision}, not ${SURCH_COMMIT}`);
  const [quota, period] = String(limits?.cpu_max).split(' ').map(Number);
  check(quota / period === FROZEN.cpus, `cpu.max is ${limits?.cpu_max}, the protocol freezes ${FROZEN.cpus} CPU`);
  check(Number(limits?.memory_max) === FROZEN.memoryBytes, `memory.max is ${limits?.memory_max}, the protocol freezes ${FROZEN.memoryBytes}`);
  check(limits?.memory_swap_max === '0', `memory.swap.max is ${limits?.memory_swap_max}, not 0`);
  if (!rehearsal) check(record.caches_dropped, 'the page cache was not dropped before the start');
  check(restore?.count === expected, `${restore?.count} documents restored, expected exactly ${expected}`);
  if (final) {
    check(end?.count === expected, `${end?.count} documents at the end, expected exactly ${expected}`);
    check(end?.oom_kill === 0 && end?.oom_killed === false, `out of memory, or not readable (oom_kill ${end?.oom_kill}, OOMKilled ${end?.oom_killed})`);
    check(end?.restarts === 0 && end?.running === true, `the engine restarted or stopped (restarts ${end?.restarts}, running ${end?.running})`);
  }
  return problems;
}

/** CPU steal and gaps of the sampler between two dates. The bounds count: a sampler that stops early leaves a gap. */
export function samplingProblems(sampler, container, from, to, label) {
  const [start, end] = [Date.parse(from), Date.parse(to)];
  if (!(end >= start)) return [`${label}: the phase is not dated`];
  const within = sampler.map((row) => ({ row, at: Date.parse(row.t) })).filter(({ at }) => at >= start && at <= end);
  const hosts = within.filter(({ row }) => row.kind === 'host');
  const problems = [];
  for (const [what, rows] of [['host', hosts], [container, within.filter(({ row }) => row.kind === 'container' && row.container === container)]]) {
    const times = [start, ...rows.map(({ at }) => at).sort((a, b) => a - b), end];
    const gap = rows.length === 0 ? Infinity : Math.max(...times.slice(1).map((t, i) => (t - times[i]) / 1_000));
    if (gap > LIMITS.samplerGapS) problems.push(`${label}: ${rows.length === 0 ? 'no sample' : `a gap of ${gap} s`} in the readings of ${what} (limit ${LIMITS.samplerGapS} s)`);
  }
  if (hosts.length > 0) {
    const steals = hosts.map(({ row }) => row.steal_pct);
    if (steals.some((s) => typeof s !== 'number' || !(s >= 0))) problems.push(`${label}: unreadable CPU steal`);
    else {
      const p95 = percentile(steals, 0.95);
      if (p95 > LIMITS.stealP95Pct) problems.push(`${label}: CPU steal of ${p95} % at p95 (limit ${LIMITS.stealP95Pct} %)`);
    }
  }
  return problems;
}

const okCache = (cache) => cache?.valid === true;

// ---------------------------------------------------------------------------
// Series

/** Records of one replay-run.mjs workload, one per request, with its closing meta. */
function replay(rows, workload, label) {
  const meta = rows.filter((r) => r.type === 'workload_meta' && r.workload === workload);
  const requests = rows.filter((r) => r.type === 'req' && r.workload === workload);
  if (meta.length !== 1 || requests.length === 0) refuse(`${label}: no complete ${workload} replay`);
  if (meta[0].parityKeyed !== true) refuse(`${label}: the fingerprints are not keyed`);
  if (meta[0].oomKillDelta !== 0 || meta[0].restarts !== 0) refuse(`${label}: OOM or restart, or not readable`);
  const byKey = new Map(requests.map((r) => [`${r.stream}:${r.idx}`, r]));
  if (byKey.size !== requests.length) refuse(`${label}: a request appears twice`);
  return { meta: meta[0], requests, byKey };
}

/**
 * The CSV lot of one engine: 10 000 rows, each of them answered. A row is
 * matched when its page is not empty, as in h-legs.mjs: the captured requests
 * ask for no total, and replay-run.mjs only gives the fingerprint of the page.
 */
function lot(engine, data, { totals_requested: withTotals, empty_page_hash: empty } = {}) {
  const label = `${engine} lot`;
  if (typeof empty !== 'string' || empty === '') refuse(`${label}: the fingerprint of an empty page is missing`);
  const { meta, requests } = replay(data.lot, 'R1b', label);
  let answered = 0;
  let matched = 0;
  for (const r of requests) {
    if (r.ok !== true || r.error !== null || r.items !== LOT.batchRows || r.itemStatuses?.length !== r.items || r.itemTotals?.length !== r.items) {
      refuse(`${label}: batch ${r.idx} failed or is not fully answered`);
    }
    if (r.itemStatuses.some((s) => s !== 200)) refuse(`${label}: a row in error in batch ${r.idx}`);
    for (const [i, total] of r.itemTotals.entries()) {
      if (withTotals !== false && !Number.isSafeInteger(total?.value)) refuse(`${label}: a row without a total in batch ${r.idx}`);
      const page = r.itemTopKHashes?.[i];
      if (typeof page !== 'string' || page === '') refuse(`${label}: a row without a fingerprint in batch ${r.idx}`);
      answered += 1;
      if (page !== empty) matched += 1;
    }
  }
  if (requests.length !== LOT.batches || answered !== LOT.rows) refuse(`${label}: ${answered} rows answered in ${requests.length} batches, expected ${LOT.rows} in ${LOT.batches}`);
  if (num(meta, 'errors') !== 0 || num(meta, 'timeouts') !== 0) refuse(`${label}: errors or timeouts`);
  if (matched === 0) refuse(`${label}: every page is empty`);
  return { matched, answered, wallS: positive(meta, 'wallMs') / 1_000, cpuS: positive(meta, 'cpuUsecDelta') / 1e6, latencies: requests.map((r) => positive(r, 'latencyMs')) };
}

/** The control B1: the same three batches in flight, on the 292 bodies. A skipped control voids the lot. */
function controlB1(engine, { legs }) {
  const leg = legs?.msearch_concurrent;
  if (leg?.status !== 'complete' || !okCache(leg.cache)) refuse(`${engine}: control B1 ${leg?.status ?? 'missing'}`);
  if (num(leg, 'window.envelopes_in_flight') !== LOT.inFlight) refuse(`${engine}: control B1 did not run ${LOT.inFlight} batches in flight`);
  return positive(leg, 'window.rows.offered') / (positive(leg, 'window.wall_ms') / 1_000);
}

/** The four stages of h-legs.mjs, without a single error. */
function simpleSearch(engine, { throughput, legs }) {
  const label = `${engine} simple search`;
  if (legs?.throughput?.status !== 'complete' || !okCache(legs.throughput.cache)) refuse(`${label}: ${legs?.throughput?.status ?? 'missing'}`);
  const stages = throughput?.stages;
  if (!Array.isArray(stages) || JSON.stringify(stages.map((s) => s.concurrency)) !== JSON.stringify(SEARCH.clients)) refuse(`${label}: a stage is missing`);
  for (const s of stages) {
    const errors = [s.errors, s.drain_errors].flatMap((e) => (e && typeof e === 'object' ? Object.values(e) : [NaN]));
    if (errors.some((n) => n !== 0) || s.unsafe_to_continue !== false) refuse(`${label}: errors or timeouts at ${s.concurrency} client(s)`);
    if (s.duration_ms !== SEARCH.stageMs || positive(s, 'successes') !== num(s, 'completed')) refuse(`${label}: the stage of ${s.concurrency} client(s) is not whole`);
  }
  const { saturation } = throughput;
  const plateau = stages.find((s) => s.concurrency === saturation?.concurrency);
  if (saturation?.status !== 'observed' || !plateau) refuse(`${label}: saturation ${saturation?.status ?? 'missing'}`);
  return {
    clients: plateau.concurrency, reqS: (positive(plateau, 'successes') * 1_000) / SEARCH.stageMs,
    // Read on demand: a missing latency does not void the throughput.
    get p50() { return positive(stages[0], 'p50_ms'); },
    get p95() { return positive(stages[0], 'p95_ms'); },
  };
}

/** Type of a g-cpu.mjs family: 25 queries without fuzziness and 60 with it, out of 88. */
export function typeOfFamily(family) {
  if (typeof family !== 'string' || !family.startsWith('GET /search')) return null;
  return family.includes('fuzziness') ? 'fuzzy' : 'no-fuzzy';
}

const ROUTES = {
  'post-search': ['POST /deces/api/v1/search', `/${INDEX}/_search`],
  'get-search': ['GET /deces/api/v1/search', `/${INDEX}/_search`],
  'by-id': ['GET /deces/api/v1/id/:id', `/${INDEX}/_search`],
};

/** Identity and response time of every sample of one type. */
function samples(engine, data, type, run) {
  const label = `${engine} ${type}`;
  if (type === 'msearch') return lot(engine, data, run.lot).latencies.map((ms, i) => [String(i), ms]);
  if (type in ROUTES) {
    const { requests } = replay(data.traffic, 'S1', label);
    const [route, endpoint] = ROUTES[type];
    return requests.filter((r) => r.stream === 'interactive' && r.route === route && r.endpoint === endpoint).map((r) => {
      if (r.ok !== true || r.error !== null || r.status !== 200) refuse(`${label}: an error or a timeout`);
      return [String(r.idx), positive(r, 'latencyMs')];
    });
  }
  const { typesMeta, types } = data;
  if (typesMeta?.stop_reason !== 'complete' || !okCache(typesMeta.cache)) refuse(`${label}: ${typesMeta?.stop_reason ?? 'missing'}`);
  return types.filter((r) => r.engine === engine && [1, 2, 3].includes(r.pass) && typeOfFamily(r.family) === type).map((r) => {
    if (r.status !== 200 || r.timedOut !== false || r.invalid_response !== false) refuse(`${label}: an error or a timeout`);
    return [`${r.kind}:${r.i}:${r.pass}`, positive(r, 'wall_ms')];
  });
}

function p95ByType(engines, type, run) {
  const { samples: drafted, exact } = TYPES[type];
  const [es, surch] = ENGINES.map((e) => samples(e, engines[e], type, run));
  for (const [engine, rows] of [['es', es], ['surch', surch]]) {
    if (rows.length < LIMITS.minSamples) refuse(`${engine} ${type}: ${rows.length} samples, at least ${LIMITS.minSamples} needed`);
    if (exact && rows.length !== drafted) refuse(`${engine} ${type}: ${rows.length} samples, the protocol sets ${drafted}`);
  }
  const keys = (rows) => JSON.stringify(rows.map(([key]) => key).sort());
  if (keys(es) !== keys(surch)) refuse(`${type}: the two engines did not answer the same requests`);
  const p95 = (rows) => percentile(rows.map(([, ms]) => ms), 0.95);
  const notes = [`n=${es.length} per engine`, ...(es.length === drafted ? [] : [`the protocol announces ${drafted}`])];
  return { es: p95(es), surch: p95(surch), notes };
}

// ---------------------------------------------------------------------------
// Parity

/** 292 queries: same total, same documents; the order is free between documents of the same score, page cut included. */
function parityQueries(report, expected) {
  if (report?.schema !== 'campaign-v1/i-parity') refuse('the parity report is missing');
  const rows = report.results;
  if (num(report, 'expected') !== PARITY_QUERIES || !Array.isArray(rows) || new Set(rows.map((r) => r.index)).size !== PARITY_QUERIES || rows.length !== PARITY_QUERIES) {
    refuse(`the parity report does not hold ${PARITY_QUERIES} queries`);
  }
  for (const engine of ENGINES) {
    if (num(report, `engines.${engine}.doc_count`) !== expected) refuse(`${engine}: ${report.engines[engine].doc_count} documents in the parity leg, expected exactly ${expected}`);
    if (!okCache(report.cache?.[engine])) refuse(`${engine}: a result cache was active in the parity leg`);
  }
  const counts = { same: 0, tie: 0, total: 0, real: 0 };
  let unanswered = 0;
  let unproven = 0;
  let scoreGap = 0;
  for (const r of rows) {
    if (typeof r.score_max_rel_diff === 'number') scoreGap = Math.max(scoreGap, r.score_max_rel_diff);
    const scored = ['es', 'surch'].every((e) => typeof r.boundary?.[e]?.first_score === 'number' && typeof r.boundary?.[e]?.last_score === 'number');
    if (r.class === 'equal') counts.same += 1;
    else if (r.class === 'total_diff') counts.total += 1;
    else if (r.class === 'order_tie' || (r.tie_equivalent === true && ['set_diff', 'order_score'].includes(r.class))) {
      if (scored) counts.tie += 1;
      else unproven += 1;
    } else if (['set_diff', 'order_score'].includes(r.class)) counts.real += 1;
    else unanswered += 1;
  }
  return settle(counts, unanswered, unproven, rows.some((r) => r.page_size_es > 0), [`largest relative score gap ${scoreGap}`]);
}

/** Verdict of a comparison. A row nobody answered or nobody can classify is a missing proof, not a small gap. */
function settle(counts, unanswered, unproven, content, notes = [], because = 'carry no cut-off score to classify them') {
  const classes = Object.entries(counts).map(([name, n]) => `${name} ${n}`).join(', ');
  if (unanswered > 0) refuse(`${unanswered} comparison(s) without an answer from both engines (${classes})`);
  if (unproven > 0) refuse(`${unproven} comparison(s) differ and ${because} (${classes})`);
  if (!content) refuse('every page is empty: nothing was compared');
  const gaps = Object.entries(counts).filter(([name]) => !['same', 'tie', 'cut_tie', 'no_content'].includes(name)).reduce((sum, [, n]) => sum + n, 0);
  const all = Object.values(counts).reduce((sum, n) => sum + n, 0);
  return { gaps, observed: `${all - gaps}/${all}, ${gaps} gap(s) (${classes})`, notes };
}

/**
 * The corrected replay-run.mjs publishes a cut-off per page, the earlier one
 * none. One field on one record is enough to expect all of them everywhere.
 */
const hasCutoff = (record) => Object.keys(record).some((key) => /^(item)?cutoff/i.test(key));

/** A cut-off that was computed. A null hash, an unknown state or a missing score proves nothing. */
const proven = (cut) => typeof cut?.hash === 'string' && cut.hash !== '' && ['cut', 'full_page', 'complete', 'empty'].includes(cut.state)
  && (cut.state === 'empty' || Number.isFinite(cut.score));

/**
 * Two pages of the same request, whose status and total are equal.
 *
 * What a tie is: replay-run.mjs rounds the scores to 9 decimals before it
 * groups them, in the multiset hash as in the cut-off hash. i-parity.mjs
 * compares the raw scores (===). Two scores less than 1e-9 apart can thus be a
 * tie here and not in the gate of the 292 queries.
 *
 * What "same" is: the ordered hash holds the ids alone. The scores are only in
 * the multiset hash and in the cut-off hash, so both page hashes must be equal.
 */
function classifyPage(a, b, published) {
  // Same documents with the same scores. The ids alone, in the same order, are not enough.
  const sameDocuments = a.multiset === b.multiset;
  if (sameDocuments && a.ordered === b.ordered) return 'same';
  // The earlier runner. Same documents with the same scores in another order:
  // a tie, on the assumption that both engines sort by decreasing score.
  // Other documents or scores: a tie at the page cut cannot be told from a real gap.
  if (!published) return sameDocuments ? 'tie' : 'unproven';
  if (!proven(a.cut) || !proven(b.cut)) return 'unproven';
  const sameCut = a.cut.hash === b.cut.hash;
  // The runner only gives a cut-off hash to a page sorted by decreasing score:
  // the assumption above is checked, and the documents that moved are tied.
  if (sameDocuments) return sameCut ? 'tie' : 'unproven';
  // A full page without a total: the cut is likely, not proven. Until the
  // protocol settles the rule, equal hashes are not a tie at the cut.
  if (a.cut.state === 'full_page' || b.cut.state === 'full_page') return 'full_page';
  return sameCut ? 'cut_tie' : 'real';
}

/** Two answers of the same request, from the fingerprints of replay-run.mjs. */
function classify(a, b, published) {
  if (!a || !b || !(a.status > 0) || !(b.status > 0)) return 'unanswered';
  if (a.status !== b.status) return 'status';
  if (a.value !== b.value || a.relation !== b.relation) return 'total';
  if (!a.search) return a.value === null ? 'no_content' : 'same';
  if (a.status !== 200) return 'same';
  // Absent on both sides is not equal, unless the pack proves that no total was asked for.
  if (![a, b].every((x) => (Number.isSafeInteger(x.value) || x.noTotal) && x.pages.every((p) => p.ordered && p.multiset))) return 'unanswered';
  if (a.pages.length === 0 || a.pages.length !== b.pages.length) return 'unanswered';
  // Several pages for an _msearch: the least proven one speaks for the request.
  const found = a.pages.map((page, i) => classifyPage(page, b.pages[i], published));
  return ['unproven', 'full_page', 'real', 'cut_tie', 'tie', 'same'].find((name) => found.includes(name));
}

function answers(request, { totals_requested: withTotals, empty_page_hash: empty } = {}, published = false) {
  if (request === undefined) return [undefined];
  if (request.stream === 'bulk') {
    const failed = request.error !== null || !Array.isArray(request.itemStatuses);
    return Array.from({ length: request.items }, (_, i) => (failed ? undefined : {
      search: true, noTotal: withTotals === false, content: request.itemTopKHashes?.[i] !== empty, status: request.itemStatuses[i], value: request.itemTotals?.[i]?.value ?? null, relation: request.itemTotals?.[i]?.relation ?? null,
      pages: [{
        ordered: request.itemTopKHashes?.[i], multiset: request.itemTopKMultisetHashes?.[i],
        cut: { score: request.itemCutoffScores?.[i], state: request.itemCutoffStates?.[i], hash: request.itemCutoffHashes?.[i] },
      }],
    }));
  }
  if (request.error !== null) return [undefined];
  // Arrays for an _msearch, one value otherwise. A page missing from one of the arrays has no fingerprint.
  const [ordered, multiset, score, state, hash] = [request.topKOrderedHash, request.topKMultisetHash, request.cutoffScore, request.cutoffState, request.cutoffHash]
    .map((value) => (Array.isArray(value) ? value : [value]));
  const count = Math.max(ordered.length, multiset.length, state.length, hash.length);
  // The earlier runner proves nothing on an _msearch of the traffic: only its status and total are compared.
  const searches = published ? /\/_(search|search\/scroll|msearch)$/ : /\/_(search|search\/scroll)$/;
  return [{
    search: searches.test(request.endpoint.split('?')[0]), content: request.totalValue > 0, status: request.status, value: request.totalValue, relation: request.totalRelation,
    pages: Array.from({ length: count }, (_, i) => ({ ordered: ordered[i], multiset: multiset[i], cut: { score: score[i], state: state[i], hash: hash[i] } })),
  }];
}

function parityReplay(engines, file, workload, run, expectedRows) {
  const replays = ENGINES.map((e) => replay(engines[e][file], workload, `${e} ${file}`));
  const [es, surch] = replays.map((r) => r.byKey);
  const published = replays.some(({ meta, requests }) => [meta, ...requests].some(hasCutoff));
  const counts = { same: 0, tie: 0, ...(published ? { cut_tie: 0, real: 0 } : {}), status: 0, total: 0, no_content: 0 };
  let unanswered = 0;
  let unproven = 0;
  let fullPages = 0;
  let content = false;
  for (const key of new Set([...es.keys(), ...surch.keys()])) {
    const [a, b] = [answers(es.get(key), run.lot, published), answers(surch.get(key), run.lot, published)];
    for (let i = 0; i < Math.max(a.length, b.length); i += 1) {
      const found = classify(a[i], b[i], published);
      if (found === 'unanswered') unanswered += 1;
      else if (found === 'unproven' || found === 'full_page') {
        unproven += 1;
        if (found === 'full_page') fullPages += 1;
      } else counts[found] += 1;
      content ||= a[i]?.search === true && a[i].content;
    }
  }
  const compared = Object.values(counts).reduce((sum, n) => sum + n, 0) + unanswered + unproven;
  if (expectedRows !== undefined && compared !== expectedRows) refuse(`${compared} rows compared, expected ${expectedRows}`);
  const notes = [published ? 'fingerprints of whole pages; scores equal to 9 decimals are a tie here, i-parity.mjs compares them raw' : 'fingerprints of whole pages; scores are not published by this series'];
  if (run.lot?.totals_requested === false) notes.push('no total to compare on the rows of the CSV lot: the captured requests switch it off');
  const because = published ? `their cut-off does not classify them: ${fullPages} on a full page whose cut is not proven, ${unproven - fullPages} without a usable cut-off` : undefined;
  return settle(counts, unanswered, unproven, content, notes, because);
}

// ---------------------------------------------------------------------------
// Stage A: the indexing run, read and never run here

function indexing({ stageA, chronology, run }) {
  if (!stageA) return null;
  const { indexing: r, image, snapshot, sampler } = stageA;
  if (!r || r.schema !== 'campaign-v1/indexing') refuse('stage A: the indexing report is missing');
  const problems = run?.mode === 'protocol' ? chronologyProblems('A', chronology?.stage_a) : [];
  const check = (ok, reason) => { if (ok !== true) problems.push(`stage A: ${reason}`); };
  check(typeof r.engine === 'string' && r.engine.startsWith('surch'), `the report is about ${r.engine}`);
  check(r.docs === FROZEN.expectCount && r.expected === FROZEN.expectCount, `${r.docs} documents for ${r.expected} expected, the protocol freezes ${FROZEN.expectCount}`);
  check(r.ok === true && r.bulk_ok === true, `the dataprep is not whole (${(r.bulk_fail_reasons ?? []).join(', ') || 'no reason given'})`);
  check(r.failed_subchunks === 0, `${r.failed_subchunks} sub-chunks lost`);
  for (const [key, want] of Object.entries(DATAPREP)) check(r[key] === want, `${key} is ${r[key]}, the protocol freezes ${want}`);
  check(image?.pinned?.digest === FROZEN.surchDigest && image?.revision_label === SURCH_COMMIT, 'the image is not the frozen one');
  check(snapshot?.snapshot?.state === 'SUCCESS', 'the snapshot is not finished');
  check(r.oom_kill === 0 && r.docker_oom_killed === false, 'out of memory, or not readable');
  check(r.wall_s <= LIMITS.dataprepMaxS, `dataprep of ${r.wall_s} s, over ${LIMITS.dataprepMaxS} s`);
  check(r.recipe_log_wall_s > 0, 'recipe_log_wall_s is missing');
  const phase = sampler.filter((row) => row.kind === 'host' && row.phase === `build-${r.engine}`).map((row) => row.t);
  problems.push(...samplingProblems(sampler, 'bench-surch', phase[0], phase.at(-1), 'stage A'));
  if (problems.length > 0) refuse(list(problems));
  return r;
}

// ---------------------------------------------------------------------------

const marksOfB = ({ run, chronology }) => ({ ...run.timeline, ...chronology?.stage_b });

/** Why the run is not closed. Stage A counts once its evidence is supplied. A rehearsal has nothing to close. */
function unclosed(evidence) {
  if (evidence.run?.mode !== 'protocol') return [];
  return [...(evidence.stageA ? missingDates('A', evidence.chronology?.stage_a) : []), ...missingDates('B', marksOfB(evidence))];
}

/** What makes every gate of stage B INVALID. */
export function stageBProblems({ run, chronology, engines, unreadable }) {
  if (!run) return ['run.json is missing', ...unreadable];
  const rehearsal = run.mode !== 'protocol';
  const problems = [...(Array.isArray(run.problems) ? run.problems : ['run.json lists no problems, not even none']), ...unreadable];
  // A rehearsal may use a smaller index, and nothing else.
  problems.push(...deviations(rehearsal ? { ...run.parameters, expectCount: FROZEN.expectCount } : run.parameters));
  const expected = rehearsal ? run.parameters?.expectCount : FROZEN.expectCount;
  if (!Number.isSafeInteger(expected) || expected <= 0) problems.push('no expected count');
  for (const [file, sha] of Object.entries(SERIES)) if (run.series?.[file] !== sha) problems.push(`series ${file} is not the pinned one`);
  for (const engine of ENGINES) problems.push(...engineProblems(engine, engines[engine].record, { expected, rehearsal }));
  if (!rehearsal) problems.push(...chronologyProblems('B', marksOfB({ run, chronology })));
  return problems;
}

/** The readings gates.mjs judges, the problems that void stage B, and the dates that keep the run open. */
export function readings(evidence) {
  const { run, engines, sampler, parity } = evidence;
  const problems = stageBProblems(evidence);
  const rehearsal = run?.mode !== 'protocol';
  const expected = rehearsal ? run?.parameters?.expectCount : FROZEN.expectCount;
  const find = (engine, id) => run.steps?.find((s) => s.engine === engine && s.id === id);

  /** A reading of stage B holds when the run does, and each of its phases on both engines. */
  const judged = (steps, read) => () => {
    if (problems.length > 0) refuse(`the run is void: ${list(problems)}`);
    const reasons = ENGINES.flatMap((engine) => steps.flatMap((id) => {
      const s = find(engine, id);
      if (!s) return [`${engine} ${id}: the series did not run`];
      // replay-run.mjs does not watch the caches: the harness does, around it.
      const cached = ['lot', 'traffic'].includes(id) && !okCache(s.cache) ? [`${engine} ${id}: a result cache was active, or was not read`] : [];
      return [...cached, ...(s.reasons ?? ['no outcome recorded']).map((r) => `${engine} ${id}: ${r}`), ...samplingProblems(sampler, CONTAINER[engine], s.started_at, s.ended_at, `${engine} ${id}`)];
    }));
    if (reasons.length > 0) refuse(list(reasons));
    return read();
  };
  const pair = (read) => ({ es: read('es', engines.es), surch: read('surch', engines.surch) });
  const search = (key) => () => {
    const found = pair(simpleSearch);
    return { es: found.es[key], surch: found.surch[key], notes: key === 'reqS' ? [`saturation at ${found.es.clients} clients on ES, ${found.surch.clients} on Surch`] : [] };
  };
  const csv = (value) => () => {
    const [es, surch] = ENGINES.map((e) => lot(e, engines[e], run.lot));
    const b1 = pair(controlB1);
    return { es: value(es), surch: value(surch), notes: [`matched rows: ES ${es.matched}, Surch ${surch.matched}`, `control B1: ES ${b1.es} rows/s, Surch ${b1.surch} rows/s`] };
  };
  /** The whole life of the engine, from its start to its stop: the same bounds for both. */
  const anonymous = (engine, { record }) => {
    const marks = [
      find(engine, 'start')?.started_at, record.engine_started_at, find(engine, 'restore').started_at,
      find(engine, 'traffic').ended_at, record.engine_stopped_at, find(engine, 'stop')?.ended_at,
    ].map((t) => Date.parse(t ?? ''));
    // Never a narrower window instead: without these dates the peak of the start or of the stop could be missed.
    if (!marks.every((t, i) => Number.isFinite(t) && (i === 0 || t >= marks[i - 1]))) refuse(`${engine}: the start and the stop of the engine are not dated, or not in order`);
    const [from, to] = [marks[1], marks[4]];
    // The steps follow each other: a gap between two of them is a gap too.
    const gaps = samplingProblems(sampler, CONTAINER[engine], record.engine_started_at, record.engine_stopped_at, engine).filter((p) => !p.includes('CPU steal'));
    if (gaps.length > 0) refuse(list(gaps));
    const rows = sampler.filter((r) => r.kind === 'container' && r.container === CONTAINER[engine] && Date.parse(r.t) >= from && Date.parse(r.t) <= to);
    let most = 0;
    for (const row of rows) {
      positive(row, 'mem_peak');
      if (num(row, 'oom_kill') !== 0) refuse(`${engine}: out of memory`);
      most = Math.max(most, positive(row, 'anon'));
    }
    return most;
  };
  const stageA = (value, reference) => () => {
    const found = indexing(evidence);
    return found ? { es: reference, surch: value(found), notes: ['ES reference of 2026-12-21, not run again'] }
      : { notCovered: 'the evidence of stage A (indexing) was not supplied' };
  };

  return {
    problems,
    unclosed: unclosed(evidence),
    readings: {
      'c1-indexing': stageA((r) => positive(r, 'wall_s'), ES_INDEXING.wallS),
      'c2-throughput': judged(['search'], search('reqS')),
      'c2-p50': judged(['search'], search('p50')),
      'c2-p95': judged(['search'], search('p95')),
      ...Object.fromEntries(Object.keys(TYPES).map((type) => [`c3-${type}`, judged(
        [type === 'msearch' ? 'lot' : type in ROUTES ? 'traffic' : 'types'], () => p95ByType(engines, type, run),
      )])),
      'c4-rows': judged(['lot'], csv((l) => l.answered / l.wallS)),
      'c4-rows-cpu': judged(['lot'], csv((l) => l.matched / l.cpuS)),
      'c5-indexing-memory': stageA((r) => (r.memory_peak_readable === true ? positive(r, 'memory_peak_bytes') : refuse('stage A: memory.peak is not readable')), ES_INDEXING.peakBytes),
      'c5-search-memory': judged(['restore', 'lot', 'types', 'search', 'parity', 'traffic'], () => {
        const peak = pair((engine, { record }) => positive(record, 'final.memory_peak_bytes'));
        return { ...pair(anonymous), notes: [`memory.peak, published and not judged: ES ${peak.es}, Surch ${peak.surch}`] };
      }),
      'c6-disk': judged(['restore'], () => pair((engine, { record }) => {
        if (!(Date.parse(record.restore.disk_at) <= Date.parse(find(engine, 'lot')?.started_at))) refuse(`${engine}: the disk was not measured before the first query`);
        return positive(record, 'restore.disk_bytes');
      })),
      'c7-queries': judged(['parity'], () => parityQueries(parity, expected)),
      'c7-lot': judged(['lot'], () => parityReplay(engines, 'lot', 'R1b', run, LOT.rows)),
      'c7-traffic': judged(['traffic'], () => parityReplay(engines, 'traffic', 'S1', run)),
    },
  };
}
