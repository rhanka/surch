// plan.mjs — which series the final protocol runs, in which order, with which
// arguments. The series belong to matchID: they are called, never copied. Their
// sha256 is pinned, so another version of a series is another protocol.
import { join } from 'node:path';
import { ES_DIGEST, FROZEN, GATES, LIMITS, NOT_COVERED, SEARCH } from './gates.mjs';

export const ENGINES = ['es', 'surch'];
export const INDEX = 'deces';

/** matchID/matchID, branch feat/run-m-fleet-ingest, packages/engine-bench/campaign at 2e152106. */
export const SERIES = Object.freeze({
  'h-legs.mjs': 'c5889806e855d0d0980dde2370354620042c106a6ab0232a41802c6ded75906a',
  'g-cpu.mjs': '6672221c72534a0ca3b0c43ee050d87a8e623f5d4dc08816513091313eb9d3a8',
  'i-parity.mjs': '31f48591672959b492094917c3ca2792b74aa44974cb2bdf931009e0f3fe5681',
  'replay-run.mjs': '6c315b8646f05baa91033525f5eeb423c8c6a09b4c300967656ca94813fbdec9',
  'timed-search.mjs': 'ffef637df525bde94bd7398b992da17b4de178e45aa9d8b0ec76d8a6e31b0c25',
  'realq.mjs': '0afd9cf184311845ef8373148eef0e5f7d3ca4382b0ddb358dd9884229958eca',
  'corpus-guard.mjs': '56e3644de1614ffe95614922ecc38638c8291816dca0496d4df0fea063bff9c5',
  'sampler.sh': '37357d05cad32f0f2b97eab032228a8fad5142ec09b589c3dabf6aab06c526e1',
});

/** Steps of one engine, in the order of section 4. The timeouts add up to more than the hard bound, which wins. */
export const STEPS = Object.freeze([
  { id: 'start', timeoutS: 240, what: 'drop the page cache, start the engine under its limits, read back image, limits and heap' },
  { id: 'restore', timeoutS: 1_500, what: 'restore the snapshot, check the count, then du -sb before any query' },
  { id: 'lot', timeoutS: 900, what: 'CSV lot R1b: 10 000 rows, 200 batches of 50, 3 in flight' },
  { id: 'types', timeoutS: 600, what: 'p95 by type: 88 queries, a cold pass and a warm-up, then 3 judged passes' },
  { id: 'search', timeoutS: 940, what: 'simple search at 1, 4, 8 and 16 clients, 45 s each, then the control B1' },
  { id: 'parity', timeoutS: 610, what: 'parity: 292 queries' },
  { id: 'traffic', timeoutS: 420, what: 'real traffic, 5 min at its own pace (slice S1), with fingerprints' },
  { id: 'stop', timeoutS: 120, what: 'read count, memory, OOM and restarts, then remove the container and its volume' },
]);
export const step = (id) => STEPS.find((s) => s.id === id);

export const CONTAINER = { es: 'proto-es', surch: 'proto-surch' };
export const PORT = { es: 19_200, surch: 17_700 };
export const DATA_DIR = { es: '/usr/share/elasticsearch/data', surch: '/data' };
export const IMAGE = {
  es: `docker.elastic.co/elasticsearch/elasticsearch@${ES_DIGEST}`,
  surch: `${FROZEN.surchImage.split(':')[0]}@${FROZEN.surchDigest}`,
};
export const SURCH_USER = '65532:65532';
export const REQUEST_TIMEOUT_MS = 30_000;
/** Whole pages are fingerprinted: replay-run.mjs stops at 20 hits by default. */
export const TOP_K = 10_000;

/** Production settings of Surch (campaign/surch-env-c.json, same as bulk-acceptance.ts). */
export const SURCH_ENV = Object.freeze({
  SURCH_HOST: '0.0.0.0', SURCH_PORT: '9200', SURCH_DATA_DIR: '/data', SURCH_ELASTIC_PRODUCT_COMPAT: '1',
  SURCH_POSTINGS_DISK: '1', SURCH_PREFIX_DISK: '1', SURCH_IDMAP_DISK: '1', SURCH_SOURCE_COMPRESS: '1',
  SURCH_FLUSH_BUDGET_BYTES: '268435456', SURCH_MERGE_FANIN: '8', SURCH_MERGE_MAX_DOCS: '7000000', SURCH_DENSIFY_BUDGET_DOCS: '1000000',
});
const ES_ENV = Object.freeze({
  'cluster.name': 'proto-final', 'discovery.type': 'single-node', 'xpack.security.enabled': 'false', 'xpack.ml.enabled': 'false',
  'bootstrap.memory_lock': 'false', 'cluster.routing.allocation.disk.threshold_enabled': 'false',
  ES_JAVA_OPTS: `-Xms${FROZEN.esHeapBytes} -Xmx${FROZEN.esHeapBytes}`,
});

/** docker run of one engine. The credentials stay in files the caller owns: none is an argument. */
export function dockerRun(engine, { volume, esConfigVolume, surchEnvFile, snapshotDir }) {
  const env = engine === 'es' ? { ...ES_ENV, ...(snapshotDir ? { 'path.repo': '/snapshots' } : {}) } : SURCH_ENV;
  return [
    'run', '-d', '--name', CONTAINER[engine], '--pull=never',
    `--cpus=${FROZEN.cpus}`, `--memory=${FROZEN.memoryBytes}`, `--memory-swap=${FROZEN.memoryBytes}`,
    '--log-driver=json-file', '--log-opt', 'max-size=20m', '--log-opt', 'max-file=2',
    '-p', `127.0.0.1:${PORT[engine]}:9200`, '-v', `${volume}:${DATA_DIR[engine]}`,
    ...(snapshotDir ? ['-v', `${snapshotDir}:/snapshots:ro`] : []),
    ...(engine === 'es' && esConfigVolume ? ['-v', `${esConfigVolume}:/usr/share/elasticsearch/config`] : []),
    ...(engine === 'surch' && surchEnvFile ? ['--env-file', surchEnvFile] : []),
    ...Object.entries(env).flatMap(([key, value]) => ['-e', `${key}=${value}`]),
    IMAGE[engine],
  ];
}

/** The result caches of ES are switched off with the restore; those of Surch by request_cache=false on each search. */
export function restoreBody(engine) {
  const off = engine === 'es' ? { 'index.queries.cache.enabled': false, 'index.requests.cache.enable': false } : {};
  return { indices: INDEX, include_global_state: false, index_settings: { 'index.number_of_replicas': 0, ...off } };
}

/** Arguments of node (or of the series file) for the steps that run a series. */
export function seriesArgs(id, engine, c) {
  const url = `http://127.0.0.1:${PORT[engine]}`;
  const raw = (name) => join(c.raw, engine, name);
  const shared = join(c.raw, 'series');
  const budget = String((step(id).timeoutS - 10) * 1_000);
  const timeout = String(REQUEST_TIMEOUT_MS);
  const replay = (workload, file) => ['replay-run.mjs', '--pack', c.pack, '--engine', engine, '--url', url, '--out', raw(file),
    '--workloads', workload, '--cgroup', c.cgroup, '--container', CONTAINER[engine], '--timeout-ms', timeout,
    '--top-k', String(TOP_K), '--parity-salt-file', c.salt];
  switch (id) {
    case 'lot': return replay('R1b', 'lot.ndjson');
    case 'traffic': return replay('S1', 'traffic.ndjson');
    case 'types': return ['g-cpu.mjs', 'measure', c.bodies, raw('types.jsonl'), raw('types-meta.json'), engine, 'P1', url, INDEX, c.cgroup,
      '5000', timeout, budget, String(c.expectCount), 'h'];
    case 'search': return ['h-legs.mjs', 'measure', c.bodies, c.extra, shared, c.privateSearch, engine, url, INDEX, c.cgroup,
      budget, timeout, String(SEARCH.stageMs), 'h'];
    case 'parity': return ['i-parity.mjs', 'measure', c.bodies, c.extra, shared, c.privateParity, engine, url, INDEX, budget, timeout, 'i'];
    default: return null;
  }
}
export const paritySummaryArgs = (c) => ['i-parity.mjs', 'summary', c.bodies, c.extra, c.privateParity, join(c.raw, 'series'), join(c.raw, 'series', 'i-parity.json')];

/** The searches of the real traffic, with the response cache off. ES refuses request_cache in a scroll. */
export function uncached(endpoint) {
  const [path, query = ''] = endpoint.split('?');
  if (!path.endsWith('/_search')) return endpoint;
  const params = new URLSearchParams(query);
  if (params.has('scroll')) return endpoint;
  params.set('request_cache', 'false');
  return `${path}?${params}`;
}

/** What a run would do, for a reader. Nothing is read or started. */
export function renderPlan({ mode, parameters }) {
  const c = {
    raw: '<out>/raw', pack: '<pack, searches uncached>', salt: '<salt>', bodies: '<bodies>', extra: '<extra>', cgroup: '<cgroup>',
    privateSearch: '<private>/search', privateParity: '<private>/parity', expectCount: parameters.expectCount,
  };
  const lines = [`Final protocol, Surch against Elasticsearch: plan (${mode}). Nothing is started.`, '', 'Frozen'];
  for (const [key, want] of Object.entries(FROZEN)) {
    lines.push(`  ${key.padEnd(13)} ${parameters[key]}${parameters[key] === want ? '' : `   DEVIATES from ${want}: INVALID`}`);
  }
  lines.push('', `Hard bound of stage B: ${LIMITS.hardBoundS.B} s from the creation of the machine. Stage A (indexing) is read, not run.`);
  for (const engine of ENGINES) {
    lines.push('', `${engine}: one pass, alone on the machine`);
    for (const { id, timeoutS, what } of STEPS) {
      lines.push(`  ${id.padEnd(8)} <= ${String(timeoutS).padStart(4)} s  ${what}`);
      if (id === 'start') lines.push(`             docker ${dockerRun(engine, { volume: `<volume-${engine}>` }).join(' ')}`);
      if (id === 'restore') lines.push(`             POST /_snapshot/proto/<snapshot-${engine}>/_restore ${JSON.stringify(restoreBody(engine))}`);
      const args = seriesArgs(id, engine, c);
      if (args) lines.push(`             node <series>/${args.join(' ')}`);
    }
  }
  lines.push('', 'Then', `             node <series>/${paritySummaryArgs(c).join(' ')}`);
  lines.push('             bash <series>/sampler.sh runs from the first start to the last stop, every 2 s');
  lines.push('', 'Gates');
  for (const g of GATES) lines.push(`  ${g.criterion}  ${g.id.padEnd(19)} ${g.target.padEnd(46)} ${g.title}`);
  lines.push('', 'Not covered', ...Object.values(NOT_COVERED).map((n) => `  - ${n}`), '');
  return lines.join('\n');
}
