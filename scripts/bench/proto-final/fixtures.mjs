// fixtures.mjs — outputs of the series, made up, in the formats of matchID. In
// a good run Surch is exactly twice as good as ES everywhere. No real request,
// answer or measure is in this file.
import { ES_DIGEST, FROZEN, LOT, SURCH_COMMIT } from './gates.mjs';
import { CONTAINER, SERIES } from './plan.mjs';

export const T0 = Date.parse('2026-12-24T10:00:00.000Z');
const iso = (ms) => new Date(ms).toISOString();
/** ES takes 1, Surch takes half of it. */
export const share = (engine) => (engine === 'es' ? 1 : 0.5);

export const cache = () => ({ valid: true });
const meta = (engine, workload, more) => ({
  type: 'workload_meta', engine, workload, errors: 0, timeouts: 0, oomKillDelta: 0, restarts: 0, parityKeyed: true, ...more,
});

export const EMPTY_PAGE = 'hash of an empty page';
export const LOT_FACTS = { totals_requested: false, empty_page_hash: EMPTY_PAGE };
/** Batches of the lot, as replayed alone (R1b) or beside the real traffic (S1). */
function batches(engine, workload, n) {
  // One row in ten matches nothing. The captured requests ask for no total.
  const page = (name, idx) => Array.from({ length: LOT.batchRows }, (_, i) => (i % 10 === 0 ? EMPTY_PAGE : `${name}${idx}-${i}`));
  return Array.from({ length: n }, (_, idx) => ({
    type: 'req', workload, stream: 'bulk', idx, items: LOT.batchRows, route: 'bulk:_msearch', endpoint: '/_msearch', status: 200, ok: true, error: null,
    latencyMs: 2_000 * share(engine), itemStatuses: Array(LOT.batchRows).fill(200),
    itemTotals: Array.from({ length: LOT.batchRows }, () => ({ value: null, relation: null })), itemTopKHashes: page('o', idx), itemTopKMultisetHashes: page('m', idx),
  }));
}
export const lotRows = (engine) => [...batches(engine, 'R1b', LOT.batches), meta(engine, 'R1b', { wallMs: 160_000 * share(engine), cpuUsecDelta: 500e6 * share(engine) })];

export function trafficRows(engine) {
  const kinds = [
    ['POST /deces/api/v1/search', '/deces/_search', 377], ['GET /deces/api/v1/search', '/deces/_search', 96], ['GET /deces/api/v1/id/:id', '/deces/_search', 52],
    ['GET /deces/api/v1/version', '/_cat/indices/deces', 5], ['GET /deces/api/v1/version', '/deces/_count', 5],
  ];
  const rows = kinds.flatMap(([route, endpoint, n]) => Array.from({ length: n }, () => ({ route, endpoint }))).map(({ route, endpoint }, idx) => ({
    type: 'req', workload: 'S1', stream: 'interactive', idx, route, endpoint, status: 200, ok: true, error: null, latencyMs: 100 * share(engine),
    ...(endpoint.endsWith('_search') ? { totalValue: 4, totalRelation: 'eq', topKOrderedHash: `o${idx}`, topKMultisetHash: `m${idx}` }
      : { totalValue: endpoint.endsWith('_count') ? 9 : null, totalRelation: endpoint.endsWith('_count') ? 'eq' : null, topKOrderedHash: null, topKMultisetHash: null }),
  }));
  return [...rows, ...batches(engine, 'S1', 3), meta(engine, 'S1', { wallMs: 300_000, cpuUsecDelta: 1e6 })];
}

/** The same evidence as the corrected replay-run.mjs writes it: a cut-off on every record of both engines. */
export function withCutoffs(evidence) {
  const cut = (hash) => ({ score: 2, state: 'cut', reason: null, hash });
  for (const { lot, traffic } of Object.values(evidence.engines)) {
    for (const r of [...lot, ...traffic]) {
      if (r.type === 'workload_meta') Object.assign(r, { cutoffPages: 1, cutoffUnclassifiable: 0, cutoffClassifiable: true });
      else if (r.stream === 'bulk') {
        const cuts = r.itemTopKHashes.map((page, i) => (page === EMPTY_PAGE ? { score: null, state: 'empty', reason: null, hash: 'c-empty' } : cut(`c${r.idx}-${i}`)));
        Object.assign(r, {
          itemCutoffScores: cuts.map((c) => c.score), itemCutoffStates: cuts.map((c) => c.state), itemCutoffReasons: cuts.map((c) => c.reason),
          itemCutoffHashes: cuts.map((c) => c.hash), cutoffClassifiable: true,
        });
      } else {
        const { score, state, reason, hash } = r.endpoint.endsWith('_search') ? cut(`c${r.idx}`) : { score: null, state: 'not_applicable', reason: null, hash: null };
        Object.assign(r, { cutoffScore: score, cutoffState: state, cutoffReason: reason, cutoffHash: hash, cutoffClassifiable: true });
      }
    }
  }
  return evidence;
}

/** 88 queries: 25 without fuzziness, 60 with it, 3 others. */
export const bodies = () => Array.from({ length: 88 }, (_, i) => ({ i, kind: 'median', family: i < 25 ? 'GET /search prefix+rawsort' : i < 85 ? 'GET /search fuzziness+prefix' : 'GET /id/:id', body: {} }));
export const typesRows = (engine) => ['cold', 1, 2, 3].flatMap((pass) => bodies().map(({ i, kind, family }) => ({
  engine, envelope: 'P1', pass, i, kind, family, status: 200, timedOut: false, invalid_response: false, wall_ms: (pass === 'cold' ? 9_000 : 120) * share(engine),
})));
export const typesMeta = () => ({ stop_reason: 'complete', cache: cache() });

export function throughput(engine) {
  const none = () => ({ http: 0, timeout: 0, invalid_response: 0, transport: 0 });
  const stage = (concurrency, successes) => ({
    concurrency, duration_ms: 45_000, cpu_us: 1, completed: successes, successes, errors: none(), drain_errors: none(), unsafe_to_continue: false,
    req_s: successes / 45, p50_ms: 40 * concurrency * share(engine), p95_ms: 110 * concurrency * share(engine),
  });
  const base = 900 / share(engine);
  return { engine, stages: [stage(1, base), stage(4, base * 2), stage(8, base * 2), stage(16, base * 2)], saturation: { concurrency: 4, status: 'observed' } };
}
export const legs = () => ({
  throughput: { status: 'complete', cache: cache() },
  msearch_concurrent: { status: 'complete', cache: cache(), window: { envelopes_in_flight: 3, wall_ms: 5_000, rows: { offered: 292 } } },
});

export function parityReport(docs = FROZEN.expectCount) {
  const scores = { first_score: 9, last_score: 2 };
  const results = Array.from({ length: 292 }, (_, index) => ({
    index, class: 'equal', tie_equivalent: true, score_max_rel_diff: 0, page_size_es: 10,
    // Ties, in the page and at its cut.
    ...(index < 20 ? { class: index < 10 ? 'order_tie' : 'set_diff', boundary: { es: scores, surch: scores } } : {}),
  }));
  return { schema: 'campaign-v1/i-parity', expected: 292, compared: 292, results, engines: { es: { doc_count: docs }, surch: { doc_count: docs } }, cache: { es: cache(), surch: cache() } };
}

export const samplerRow = {
  host: (t, phase = 'x') => ({ kind: 'host', t: iso(t), phase, steal_pct: 0.1 }),
  container: (t, container, anon, phase = 'x') => ({ kind: 'container', t: iso(t), container, phase, anon, mem_peak: 9e9, oom_kill: 0 }),
};
export const anon = (engine) => 3_000_000_000 * share(engine);
export const disk = (engine) => 10_000_000_000 * share(engine);

export function engineRecord(engine) {
  const digest = engine === 'es' ? ES_DIGEST : FROZEN.surchDigest;
  return {
    image: { id: 'sha256:1', container_image_id: 'sha256:1', repo_digests: [`some/image@${digest}`], revision: SURCH_COMMIT },
    version: '8.6.1', heap_max_bytes: FROZEN.esHeapBytes, settings: { queries_cache_enabled: false, requests_cache_enabled: false }, caches_dropped: true,
    limits: { cpu_max: '350000 100000', memory_max: String(FROZEN.memoryBytes), memory_swap_max: '0' },
    restore: { count: FROZEN.expectCount, disk_bytes: disk(engine), disk_at: null },
    final: { count: FROZEN.expectCount, memory_peak_bytes: 9e9, oom_kill: 0, oom_killed: false, restarts: 0, running: true },
  };
}

export const closing = (from) => ({ uploaded_at: iso(from + 1_000), server_deleted_at: iso(from + 60_000), volume_deleted_at: iso(from + 61_000), ip_deleted_at: iso(from + 62_000) });

/** The indexing run: 345.379 s is exactly half of the ES reference. */
export function stageA() {
  const engine = 'surch-candidate';
  const times = Array.from({ length: 181 }, (_, i) => T0 + i * 2_000);
  return {
    indexing: {
      schema: 'campaign-v1/indexing', engine, ok: true, bulk_ok: true, bulk_fail_reasons: [], docs: FROZEN.expectCount, expected: FROZEN.expectCount,
      wall_s: 345.379, wall_scope: 'recipe_trigger_to_poll_end', recipe_log_wall_s: 344, failed_subchunks: 0, build_method: 'dataprep',
      dataprep_input_prefix: 'campaign-v1-m/dataprep-input', dataprep_backend_image: 'matchid/matchid-backend:0.4.0-300ef7',
      es_threads: 30, recipe_threads: 32, recipe_queue: 34, chunk_size: 75_000, es_chunk: 500,
      memory_peak_bytes: 46_636_527_616, memory_peak_readable: true, oom_kill: 0, docker_oom_killed: false,
    },
    image: { pinned: { digest: FROZEN.surchDigest }, revision_label: SURCH_COMMIT },
    snapshot: { snapshot: { state: 'SUCCESS' } },
    sampler: times.flatMap((t) => [samplerRow.host(t, `build-${engine}`), samplerRow.container(t, 'bench-surch', 1e9, `build-${engine}`)]),
  };
}

/** A whole run as loadEvidence() gives it. Each step lasts 100 s. */
export function goodEvidence() {
  const steps = [];
  const sampler = [];
  let t = T0 + 60_000;
  const engines = {};
  for (const engine of ['es', 'surch']) {
    const record = engineRecord(engine);
    for (const id of ['start', 'restore', 'lot', 'types', 'search', 'parity', 'traffic', 'stop']) {
      steps.push({ engine, id, started_at: iso(t), ended_at: iso(t + 100_000), reasons: [], ...(['lot', 'traffic'].includes(id) ? { cache: cache() } : {}) });
      // The container lives from 20 s after the beginning of "start" to 10 s before the end of "stop".
      if (id === 'start') record.engine_started_at = iso(t + 20_000);
      if (id === 'stop') record.engine_stopped_at = iso(t + 90_000);
      for (let at = t; at < t + 100_000; at += 2_000) {
        sampler.push(samplerRow.host(at));
        if (!(id === 'start' && at < t + 20_000) && !(id === 'stop' && at > t + 90_000)) sampler.push(samplerRow.container(at, CONTAINER[engine], anon(engine)));
      }
      t += 100_000;
      if (id === 'restore') record.restore.disk_at = iso(t);
    }
    engines[engine] = {
      record, lot: lotRows(engine), traffic: trafficRows(engine), types: typesRows(engine), typesMeta: typesMeta(), throughput: throughput(engine), legs: legs(),
    };
  }
  return {
    run: {
      mode: 'protocol', parameters: { ...FROZEN }, series: { ...SERIES }, lot: { ...LOT_FACTS }, steps, problems: [],
      timeline: { created_at: iso(T0), expires_at: iso(T0 + 4_500_000), started_at: iso(T0 + 50_000), measure_started_at: iso(T0 + 60_000), measure_ended_at: iso(t) },
    },
    chronology: {
      stage_a: { created_at: iso(T0), started_at: iso(T0), measure_started_at: iso(T0), measure_ended_at: iso(T0 + 400_000), ...closing(T0 + 400_000) },
      stage_b: closing(t),
    },
    sampler, engines, parity: parityReport(), stageA: stageA(), unreadable: [],
  };
}
