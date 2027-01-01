// bulk-acceptance-gates.ts — the acceptance plan of the bulk ingestion
// programme (plan/bulk-ingestion.md, "Owner-accepted open gates" and M7) as
// pure code: which cells must run, how their output is read, which gate each
// number answers to. No process is started here; see bulk-acceptance.ts.
//
// Fail-closed rules, all enforced below:
//   - a gate is MET only when every number it needs is present, finite and
//     attested by a valid cell. Anything else is INVALID, never MET;
//   - a percentile is read together with its sample count: bulk_bench prints
//     0.0 for an empty series, which would pass every latency gate;
//   - a run with a retry, a loss or a latency at the client timeout is
//     censored: its throughput, latency and memory answer no gate;
//   - the expected cells come from the plan of the profile, never from the
//     files found on disk, so a cell that did not run is seen;
//   - a gate over several runs holds only if each run meets it;
//   - every open item of the plan is answered by a gate or declared in
//     NOT_COVERED (see OPEN_ITEMS). One that is neither makes the run INVALID.

export const KIB = 1024;
export const BATCH = 500;
export const THRESHOLDS = {
  sequencerP99Ms: 8,
  docsPerS: 80_000,
  lastThirdOverFirst: 0.9,
  refreshS: 3,
  peakRssOverLotC: 1,
  serverPeakRssKib: 7.5 * KIB * KIB,
  idleKibPerIndexOverLotC: 64,
  g1BulkRatio: 0.85,
  g1SearchP95OverIdle: 1.5,
  g1RefreshIntervalMs: 1_000,
  /** "No search of several seconds": the plan holds 2.1 s against it. */
  g1SearchMaxMs: 2_000,
  g2g3OverLotC: 2,
  g2g3P99Ms: 5_000,
  g5Ratio: 0.95,
} as const;

export type Build = 'candidate' | 'baseline';
export type Json = Record<string, unknown>;

type Common = { id: string; build: Build; timeoutS: number };
/** One bulk_bench process. `expect` is what each result must echo. */
export type BenchCell = Common & { kind: 'bench'; mode: string; args: string[]; expect: Json; results: number };
/** One surch-api process (jemalloc) loaded over HTTP from other processes. */
export type ServerCell = Common & {
  kind: 'server';
  scenario: 'load' | 'idle' | 'mixed';
  docs: number;
  connections: number;
  indices: number;
  searchers: number;
  preload: number;
  settleS: number;
};
export type Cell = BenchCell | ServerCell;

export type Profile = {
  name: 'full' | 'smoke';
  writers: number;
  bigDocs: number;
  refreshDocs: number;
  rssDocs: number;
  minCpus: number;
  minMemKib: number;
  minDiskKib: number;
  /** Fewer samples than this make no percentile. */
  minProbes: number;
  minSearches: number;
  cells: Cell[];
};

/** What a cell left behind. `reasons` is empty if and only if it is valid. */
export type CellResult = { id: string; valid: boolean; reasons: string[]; results: Json[]; wall_s?: number };

export type Verdict = 'MET' | 'NOT_MET' | 'INVALID';
export type Gate = { id: string; title: string; source: string; threshold: string; verdict: Verdict; observed: string; cells: string[] };
export type Summary = {
  schema: 'surch.bench.bulk-acceptance.v1';
  verdict: Verdict;
  acceptance: boolean;
  profile: string;
  provenance: Json;
  problems: string[];
  gates: Gate[];
  cells: CellResult[];
  not_covered: string[];
};

/** What the plan leaves open and no gate below evaluates. */
export const NOT_COVERED = {
  'production-replay': 'Production replay on real matchID data (M7): separate condition, not run here.',
  'es-oracle': 'ES-oracle parity (M7): run by the es-oracle workflow, not here.',
  'g1-p95-lot-c': 'G1 search p95 against the Lot C baseline: Lot C ran out of memory on G1, no baseline exists.',
  'default-policy-m4': 'Default refresh policy, no loss of throughput against M4 (M5): no M4 build is run.',
  'reopen-first-write': 'Reopen and first write at Lot C or less (M4): bulk_bench reports reopen_ms and first_write_ms, no Lot C run gives a baseline.',
  'no-loss-m3': 'No loss of throughput against M3 at 1 M docs (M4): no M3 build is run.',
  'health-endpoint': 'Health endpoint (/) p99 < 100 ms under 30 writers, and PikeVM absent from the perf top 20 (Lot 1): neither is measured.',
  'writer-scaling': 'Throughput of 30 writers against 8 and 1, and of one writer against Lot C and M2 (Lot 1, M3): no such load is run.',
  'store-lock-hold': 'Store-lock hold of a publish, p99 <= 10 ms (M2): bulk_bench reports publish.hold, no gate reads it.',
  'bulk-bench-peak-rss': 'Peak RSS of bulk_bench at 1x Lot C or less (M2): bulk_bench reports peak_rss_kib, no gate reads it. The gate peak-rss-lot-c reads the server over HTTP under jemalloc, not bulk_bench.',
  'es-throughput': 'Throughput of ES 8.6.1 at equal CPU (program gate at 28.9 M docs): ES is not run.',
  'm0-matrix': 'Full-scale M0 matrix of Lot C and its go/no-go on the spikes S1, S3 to S6 (M0): not run here.',
  'l69-handoff-vm': 'VM before/after measurement of the generation handoff (Lot 4, L69): sequencer max and p99, publish hold and peak RSS on bulk_bench --mode throughput and --mode g2 --scale smoke --id-set 1000000 --docs 1500000 are not run here (no pre-L69 build, G2 default triggers no publish, and no gate reads sequencer max, publish hold or bulk_bench peak RSS).',
  'l71-admission-vm': 'VM measurement of bounded bulk admission (Lot 4, L71): throughput and p99 at 1 / 8 / 30 writers against main, with 0 rejections and 0 lost sub-chunks in the dataprep shape, is not run here (no 1 / 8 / 30 writer scaling, no pre-L71 main baseline, and no gate checks item-level 429 rejections).',
} as const;
export type NotCovered = keyof typeof NOT_COVERED;

/**
 * What answers an open item (`- [ ]`) of plan/bulk-ingestion.md, known by the
 * start of its text. The start goes as far as the threshold when it has one:
 * an item whose gate changes is then unknown again.
 */
export type OpenItem = { starts: string; gates?: string[]; notCovered?: NotCovered[]; task?: true };
const G1_GATES = ['g1-bulk', 'g1-visibility', 'g1-search', 'g1-search-max'];
export const OPEN_ITEMS: OpenItem[] = [
  // Work to do or known limits: no threshold to meet.
  { starts: 'Run env fact-check and `perf record -g`', task: true },
  { starts: 'Off-lock seal/densify handoff', task: true },
  { starts: 'Per-index writer lock without changing', task: true },
  { starts: 'Queueing bounded bulk admission', task: true },
  { starts: 'Known limits, left to later lots', task: true },
  // Lot 1 and the program.
  { starts: 'Lot 1 30-writer aggregate >= single-writer aggregate', notCovered: ['writer-scaling'] },
  { starts: 'Health endpoint (`/`) p99 < 100 ms', notCovered: ['health-endpoint'] },
  {
    starts: 'Program-level 28.9 M dataprep gate: 0 dropped sub-chunks, 0 timeouts at 10 s, exact `_count`, >= ES 8.6.1 throughput at equal CPU, peak RSS <= 7.5 GiB',
    gates: ['zero-loss-29m', 'peak-rss-29m'], notCovered: ['es-throughput'],
  },
  // Lot 4.
  {
    starts: 'VM: sequencer max and p99, publish hold and peak RSS of the item above, before and after, on `bulk_bench --mode throughput` and `--mode g2 --scale smoke --id-set 1000000 --docs 1500000`',
    notCovered: ['l69-handoff-vm'],
  },
  {
    starts: 'Measure bounded bulk admission on the target VM: throughput and p99 at 1 / 8 / 30 writers against `main`, 0 rejections and 0 lost sub-chunks',
    notCovered: ['l71-admission-vm'],
  },
  // Owner-accepted open gates, and those open without an acceptance.
  { starts: 'Sequencer p99 <= 8 ms', gates: ['sequencer-p99'] },
  { starts: '80 000 docs/s sustained at 29.4 M docs', gates: ['throughput-29m'] },
  { starts: 'Peak RSS vs Lot C / jemalloc', gates: ['peak-rss-lot-c'] },
  { starts: 'M5 `_refresh` gate: after 10 M docs in 3 s or less', gates: ['refresh-10m'] },
  { starts: 'G4 memory per idle index within 64 KiB of Lot C', gates: ['g4-idle-memory'] },
  { starts: 'Production replay on real matchID data', notCovered: ['production-replay'] },
  // M0, M2, M3.
  { starts: 'Run full-scale M0 matrix', notCovered: ['m0-matrix'] },
  { starts: 'Evaluate M0 go/no-go gates', notCovered: ['m0-matrix'] },
  { starts: 'Gate (`bulk_bench`, production env): NOT MET. Peak RSS', notCovered: ['bulk-bench-peak-rss', 'store-lock-hold'] },
  {
    starts: 'Gates on the dedicated 32-vCPU VM, 30 writers unless stated, run by the conductor on `1182126`',
    gates: ['sequencer-p99', 'throughput-29m', 'peak-rss-lot-c'], notCovered: ['writer-scaling'],
  },
  // M4.
  { starts: '80 000 docs/s sustained: met by M4b at 10 M', gates: ['throughput-29m', 'flatness-29m'] },
  { starts: 'No loss against M3 at 1 M docs', notCovered: ['no-loss-m3'] },
  { starts: 'Peak RSS ≤ 7.5 GiB', gates: ['peak-rss-29m'] },
  { starts: 'Reopen and first write ≤ Lot C', notCovered: ['reopen-first-write'] },
  { starts: 'G1 (searches during writes) and G2 (updates)', gates: [...G1_GATES, 'g2'], notCovered: ['g1-p95-lot-c'] },
  // M5.
  { starts: 'Default policy, no loss of throughput against M4', notCovered: ['default-policy-m4'] },
  { starts: '`_refresh` after 10 M docs in 3 s or less, with an exact `_count`', gates: ['refresh-10m'] },
  { starts: 'G1 with `refresh_interval`: bulk at 0.85x or more', gates: ['g1-bulk'] },
  { starts: 'G1, search p95 at 1.5x the idle p95 or less', gates: ['g1-search'] },
  { starts: 'G1, visibility lag p99 within the interval plus a seal', gates: ['g1-visibility'] },
  { starts: 'G1, no search of several seconds', gates: ['g1-search-max'] },
  // M6.
  { starts: 'G4, memory per idle index within 64 KiB of Lot C', gates: ['g4-idle-memory'] },
  { starts: '80 000 docs/s at 29.4 M docs', gates: ['throughput-29m'] },
  { starts: 'M5 gate, `_refresh` after 10 M docs in 3 s or less', gates: ['refresh-10m'] },
];

/** Why the open items of the plan are not all accounted for; empty if they are. */
export function unanswered(plan: string, evaluated: string[], items: OpenItem[] = OPEN_ITEMS, declared: Json = NOT_COVERED): string[] {
  const open = [...plan.matchAll(/^\s*[-*+] \[ \] +(.*)$/gm)].map((found) => found[1]);
  // An empty or cut file would otherwise leave nothing to answer.
  if (open.length === 0) return ['the plan shows no open item: missing, cut, or closed since'];
  return open.flatMap((text) => {
    const title = text.length > 100 ? `${text.slice(0, 100)}...` : text;
    const item = items.find(({ starts }) => text.startsWith(starts));
    if (!item) return [`open item of the plan neither evaluated nor declared in NOT_COVERED: ${title}`];
    const { gates = [], notCovered = [], task } = item;
    if (!task && gates.length + notCovered.length === 0) return [`open item of the plan without an answer: ${title}`];
    return [
      ...gates.filter((id) => !evaluated.includes(id)).map((id) => `gate ${id} was not evaluated, for the open item: ${title}`),
      ...notCovered.filter((id) => !(id in declared)).map((id) => `${id} is not declared in NOT_COVERED, for the open item: ${title}`),
    ];
  });
}

export function buildProfile(name: 'full' | 'smoke'): Profile {
  const full = name === 'full';
  const writers = full ? 30 : 4;
  const bigDocs = full ? 29_400_000 : 10_000;
  const refreshDocs = full ? 10_000_000 : 10_000;
  const rssDocs = full ? 10_000_000 : 20_000;
  const runs = full ? { big: 2, refresh: 4, idle: 3 } : { big: 1, refresh: 1, idle: 1 };
  const scale = full ? 'full' : 'smoke';
  const minute = 60;

  const bench = (id: string, build: Build, mode: string, args: string[], expect: Json, timeoutS: number, results = 1): BenchCell => ({
    kind: 'bench', id, build, mode, results, timeoutS: full ? timeoutS : 5 * minute, expect: { scale, ...expect },
    args: ['--mode', mode, '--scale', scale, '--mapping', 'dataprep', ...args],
  });
  // The smoke scale of bulk_bench fixes documents, writers and duplicates.
  const http = (id: string, docs: number, dup: number, timeoutS: number) =>
    bench(id, 'candidate', 'http-timeout',
      ['--docs', String(docs), '--exact-docs', '--writers', String(writers), '--dup-permille', String(dup), '--timeout-ms', '10000', '--max-tries', '3'],
      { mode: 'http-timeout', docs, writers, dup_permille: full ? dup : 10, timeout_ms: 10_000, max_tries: 3 }, timeoutS);
  const server = (id: string, build: Build, scenario: ServerCell['scenario'], extra: Partial<ServerCell>, timeoutS: number): ServerCell => ({
    kind: 'server', id, build, scenario, docs: 0, connections: writers, indices: 0, searchers: 0, preload: 0,
    settleS: full ? 30 : 1, ...extra, timeoutS: full ? timeoutS : 5 * minute,
  });
  const generic = (id: string, build: Build, mode: string, expect: Json, timeoutS: number, results = 1) =>
    bench(id, build, mode, ['--docs', '200000', '--writers', String(writers)], { mode: mode.toUpperCase(), ...expect }, timeoutS, results);

  const cells: Cell[] = [];
  // The short cells first: a broken build or host shows early.
  const tputDocs = full ? 1_000_000 : 20_000;
  cells.push({
    kind: 'bench', id: 'throughput-1m', build: 'candidate', mode: 'throughput', results: 2, timeoutS: 20 * minute,
    args: ['--mode', 'throughput', '--mapping', 'dataprep', '--docs', String(tputDocs), '--writers', String(writers), '--dup-permille', '0,10'],
    expect: { mode: 'throughput', docs: tputDocs, writers },
  });
  for (const build of ['baseline', 'candidate'] as const) {
    cells.push(generic(`g2-${build}`, build, 'g2', { writers }, 30 * minute, 2));
    cells.push(generic(`g3-${build}`, build, 'g3', { writers }, 30 * minute));
    cells.push(generic(`g6-${build}`, build, 'g6', {}, 60 * minute));
  }
  cells.push(generic('g5-candidate', 'candidate', 'g5', { writers }, 20 * minute, 2));
  cells.push(bench('g4-candidate', 'candidate', 'g4', [], { mode: 'G4', indices: full ? 1_000 : 20 }, 30 * minute));
  const g1Docs = full ? 5_000_000 : 20_000;
  cells.push(bench('g1-candidate', 'candidate', 'g1',
    ['--docs', String(g1Docs), '--writers', '16', '--searchers', '16', '--refresh-interval', '1s', '--no-request-cache'],
    { mode: 'G1', docs: g1Docs, writers: full ? 16 : 2, searchers: full ? 16 : 2, refresh_interval: '1s', request_cache: false }, 40 * minute));
  cells.push(server('g1-search', 'candidate', 'mixed',
    { docs: full ? 5_000_000 : 20_000, preload: full ? 1_000_000 : 10_000, connections: full ? 16 : 2, searchers: full ? 16 : 2 }, 40 * minute));
  // Pairs back to back: Lot C, then the candidate, on the same machine state.
  for (let run = 1; run <= runs.idle; run += 1) {
    for (const build of ['baseline', 'candidate'] as const) {
      cells.push(server(`idle-${build}-${run}`, build, 'idle', { indices: full ? 100 : 5, settleS: full ? 15 : 1 }, 20 * minute));
    }
  }
  for (let run = 1; run <= runs.refresh; run += 1) cells.push(http(`refresh-10m-${run}`, refreshDocs, 10, 40 * minute));
  for (const build of ['baseline', 'candidate'] as const) {
    cells.push(server(`rss-${build}`, build, 'load', { docs: rssDocs }, 120 * minute));
  }
  for (let run = 1; run <= runs.big; run += 1) cells.push(http(`accept-29m-${run}`, bigDocs, 5, 90 * minute));
  cells.push(server('rss-29m', 'candidate', 'load', { docs: bigDocs }, 90 * minute));

  return {
    name, writers, bigDocs, refreshDocs, rssDocs, cells,
    minCpus: full ? 32 : 1,
    minMemKib: full ? 48 * KIB * KIB : 0,
    minDiskKib: full ? 60 * KIB * KIB : 0,
    minProbes: full ? 5 : 1,
    minSearches: full ? 100 : 1,
  };
}

// ---------------------------------------------------------------------------
// Reading numbers

export class Unusable extends Error {}

const at = (value: unknown, path: string): unknown =>
  path.split('.').reduce<unknown>((v, key) => (v !== null && typeof v === 'object' ? (v as Json)[key] : undefined), value);

/** The finite number at `path`, or no answer at all. */
export function num(value: unknown, path: string): number {
  const n = at(value, path);
  if (typeof n !== 'number' || !Number.isFinite(n)) throw new Unusable(`missing measure: ${path}`);
  return n;
}

/** Same, for a quantity that is never 0 when it was measured. */
export function positive(value: unknown, path: string): number {
  const n = num(value, path);
  if (n <= 0) throw new Unusable(`${path} is ${n}: nothing was measured`);
  return n;
}

/** Results of one bulk_bench process, checked against what was asked. */
export function parseBench(cell: BenchCell, stdout: string): { results: Json[]; reasons: string[] } {
  const reasons: string[] = [];
  const results: Json[] = [];
  // The throughput mode prints tables, but for its documents and its locks.
  const docs = Number(/^bulk_bench: docs=(\d+) /m.exec(stdout)?.[1]);
  for (const line of stdout.split('\n')) {
    try {
      if (cell.mode !== 'throughput') {
        if (line.startsWith('{')) results.push(JSON.parse(line) as Json);
        continue;
      }
      const found = /^ {2}publish \(w(\d+)-duppm(\d+)\): (.*)$/.exec(line);
      if (found) results.push({ mode: 'throughput', docs, writers: Number(found[1]), dup_permille: Number(found[2]), publish: JSON.parse(found[3]) });
    } catch {
      reasons.push(`unreadable result line: ${line.slice(0, 80)}`);
    }
  }
  if (results.length !== cell.results) reasons.push(`${results.length} result(s), expected ${cell.results}`);
  for (const result of results) {
    for (const [key, want] of Object.entries(cell.expect)) {
      if (result[key] !== want) reasons.push(`${key} is ${JSON.stringify(result[key])}, asked for ${JSON.stringify(want)}`);
    }
  }
  const distinct = (key: string, wanted: unknown[]) => {
    if (JSON.stringify(results.map((r) => r[key])) !== JSON.stringify(wanted)) reasons.push(`${key} rows are not ${wanted.join(', ')}`);
  };
  if (cell.mode === 'throughput') distinct('dup_permille', [0, 10]);
  if (cell.mode === 'g2') distinct('partial_update_pct', [50, 100]);
  if (cell.mode === 'g5') distinct('auto_id', [false, true]);
  if (cell.mode === 'http-timeout' && results.some((r) => r.settled !== true)) {
    reasons.push('merges and folds did not settle in 300 s: the end of the run is censored');
  }
  return { results, reasons };
}

// ---------------------------------------------------------------------------
// Gates

type Measured = { ok: boolean; observed: string };

/** `plan` is the text of plan/bulk-ingestion.md: its open items must all be accounted for. */
export function evaluate(profile: Profile, found: CellResult[], provenance: Json, runProblems: string[], plan: string): Summary {
  const byId = new Map(found.map((c) => [c.id, c]));
  const cells: CellResult[] = profile.cells.map(({ id }) => {
    const cell = byId.get(id);
    if (!cell) return { id, valid: false, reasons: ['the cell did not run'], results: [] };
    // Neither flag is trusted alone, and a cell without a result is no cell.
    const reasons = [...cell.reasons];
    if (cell.results.length === 0) reasons.push('no result');
    if (!cell.valid && reasons.length === 0) reasons.push('marked invalid');
    return { ...cell, reasons, valid: reasons.length === 0 };
  });
  const checked = new Map(cells.map((c) => [c.id, c]));

  /** Row `row` of a cell that is valid. */
  const use = (id: string, row = 0): Json => {
    const cell = checked.get(id);
    if (!cell) throw new Unusable(`${id}: not in the plan`);
    if (!cell.valid) throw new Unusable(`${id}: ${cell.reasons.join('; ')}`);
    if (!cell.results[row]) throw new Unusable(`${id}: no result ${row}`);
    return cell.results[row];
  };
  const runs = (prefix: string) => profile.cells.map((c) => c.id).filter((id) => id.startsWith(prefix));

  const losses = (r: Json) => ({
    lost: num(r, 'lost_docs') + num(r, 'lost_batches'),
    retried: num(r, 'retried_batches'),
    gap: num(r, 'expected_count') - num(r, 'count'),
    maxMs: positive(r, 'max_ms'),
    timeoutMs: positive(r, 'timeout_ms'),
  });
  /** A run over HTTP whose numbers were not cut by the client timeout. */
  const uncensored = (id: string): Json => {
    const r = use(id);
    const { lost, retried, gap, maxMs, timeoutMs } = losses(r);
    if (lost !== 0 || retried !== 0 || gap !== 0 || maxMs >= timeoutMs) {
      throw new Unusable(`${id}: censored run (lost ${lost}, retried ${retried}, count off by ${gap}, max ${maxMs} ms of ${timeoutMs})`);
    }
    return r;
  };

  const gates: Gate[] = [];
  const gate = (id: string, title: string, source: string, threshold: string, ids: string[], measure: () => Measured[]) => {
    let verdict: Verdict;
    let observed: string;
    try {
      const all = measure();
      if (all.length === 0) throw new Unusable('no measure');
      verdict = all.every((m) => m.ok === true) ? 'MET' : 'NOT_MET';
      observed = all.map((m) => m.observed).join('; ');
    } catch (error) {
      verdict = 'INVALID';
      observed = error instanceof Error ? error.message : String(error);
    }
    gates.push({ id, title, source, threshold, verdict, observed, cells: ids });
  };
  const T = THRESHOLDS;
  const f = (n: number, digits = 2) => String(Number(n.toFixed(digits)));

  const big = runs('accept-29m-');
  const refresh = runs('refresh-10m-');

  // Every candidate cell that writes in bulk and reports its sequencer.
  const sequencer: [string, number, () => Json][] = [
    ['throughput-1m', 0, () => use('throughput-1m', 0)],
    ['throughput-1m', 1, () => use('throughput-1m', 1)],
    ['g2-candidate', 0, () => use('g2-candidate', 0)],
    ['g2-candidate', 1, () => use('g2-candidate', 1)],
    ...[...refresh, ...big].map((id): [string, number, () => Json] => [id, 0, () => uncensored(id)]),
  ];
  gate('sequencer-p99', 'Sequencer hold p99', 'Owner-accepted open gates; M3', `<= ${T.sequencerP99Ms} ms in every cell`,
    [...new Set(sequencer.map(([id]) => id))], () => sequencer.map(([id, row, read]) => {
      const r = read();
      const batches = Math.ceil(num(r, 'ops' in r ? 'ops' : 'docs') / BATCH);
      const holds = num(r, 'publish.sequencer.n');
      if (batches <= 0 || holds < batches) throw new Unusable(`${id}[${row}]: ${holds} sequencer holds for ${batches} batches`);
      const p99 = positive(r, 'publish.sequencer.p99');
      return { ok: p99 <= T.sequencerP99Ms, observed: `${id}[${row}] ${f(p99)} ms (n=${holds})` };
    }));

  gate('zero-loss-29m', 'No loss, no retry, exact count at 29.4 M docs', 'M7; M4 soak', '0 lost, 0 retried, exact count, max < client timeout', big, () =>
    big.map((id) => {
      const { lost, retried, gap, maxMs, timeoutMs } = losses(use(id));
      return { ok: lost === 0 && retried === 0 && gap === 0 && maxMs < timeoutMs, observed: `${id} lost ${lost}, retried ${retried}, count off by ${gap}, max ${f(maxMs, 0)} ms` };
    }));
  gate('throughput-29m', 'Throughput sustained at 29.4 M docs', 'Owner-accepted open gates; M7', `>= ${T.docsPerS} docs/s in every run`, big, () =>
    big.map((id) => {
      const rate = positive(uncensored(id), 'docs_per_s');
      return { ok: rate >= T.docsPerS, observed: `${id} ${f(rate, 0)} docs/s` };
    }));
  gate('flatness-29m', 'Last third against the first', 'M4; M7', `>= ${T.lastThirdOverFirst}x`, big, () =>
    big.map((id) => {
      const r = uncensored(id);
      const thirds = r.docs_per_s_by_third;
      if (!Array.isArray(thirds) || thirds.length !== 3) throw new Unusable(`${id}: docs_per_s_by_third is not three rates`);
      const ratio = positive({ v: thirds[2] }, 'v') / positive({ v: thirds[0] }, 'v');
      positive({ v: thirds[1] }, 'v');
      return { ok: ratio >= T.lastThirdOverFirst, observed: `${id} ${f(ratio)}x (${thirds.join(', ')})` };
    }));
  gate('refresh-10m', '_refresh after 10 M docs', 'M5', `<= ${T.refreshS} s in every run`, refresh, () =>
    refresh.map((id) => {
      const s = positive(uncensored(id), 'refresh_s');
      return { ok: s <= T.refreshS, observed: `${id} ${f(s, 3)} s` };
    }));

  /** A server run whose load, count and pages are attested. */
  const served = (id: string): Json => {
    const r = use(id);
    if (num(r, 'failed_requests') !== 0 || num(r, 'timed_out_requests') !== 0) throw new Unusable(`${id}: failed or timed out requests`);
    const count = positive(r, 'count');
    if (count !== num(r, 'expected_count')) throw new Unusable(`${id}: count ${count} is not ${num(r, 'expected_count')}`);
    if (num(r, 'empty_pages') !== 0 || positive(r, 'pages') < 1) throw new Unusable(`${id}: ${num(r, 'empty_pages')} empty page(s)`);
    return r;
  };
  gate('peak-rss-lot-c', 'Server peak RSS (jemalloc) against Lot C', 'Owner-accepted open gates; M2', `<= ${T.peakRssOverLotC}x Lot C, same load`, ['rss-baseline', 'rss-candidate'], () => {
    const [lotC, now] = ['rss-baseline', 'rss-candidate'].map(served);
    if (num(lotC, 'docs') !== num(now, 'docs')) throw new Unusable('the two loads differ');
    const ratio = positive(now, 'peak_rss_kib') / positive(lotC, 'peak_rss_kib');
    return [{ ok: ratio <= T.peakRssOverLotC, observed: `${f(ratio, 3)}x (${f(num(now, 'peak_rss_kib') / KIB, 0)} / ${f(num(lotC, 'peak_rss_kib') / KIB, 0)} MiB)` }];
  });
  gate('peak-rss-29m', 'Server peak RSS (jemalloc) at 29.4 M docs', 'M4', '<= 7.5 GiB', ['rss-29m'], () => {
    const peak = positive(served('rss-29m'), 'peak_rss_kib');
    return [{ ok: peak <= T.serverPeakRssKib, observed: `${f(peak / KIB / KIB)} GiB` }];
  });

  const idlePairs = runs('idle-candidate-').map((id) => [id.replace('candidate', 'baseline'), id]);
  const perIndex = (r: Json, key: string) => (positive(r, key) - positive(r, 'rss_before_kib')) / positive(r, 'indices');
  gate('g4-idle-memory', 'G4: memory of an idle index (server, jemalloc)', 'Owner-accepted open gates; M6', `<= Lot C + ${T.idleKibPerIndexOverLotC} KiB in every pair`, idlePairs.flat(), () =>
    idlePairs.map(([base, cand]) => {
      const [lotC, now] = [use(base), use(cand)];
      for (const [id, r] of [[base, lotC], [cand, now]] as const) {
        if (num(r, 'failed_requests') !== 0 || num(r, 'timed_out_requests') !== 0) throw new Unusable(`${id}: failed or timed out requests`);
        if (positive(r, 'count') !== num(r, 'expected_count')) throw new Unusable(`${id}: the count is not exact`);
      }
      if (num(lotC, 'indices') !== num(now, 'indices')) throw new Unusable(`${cand}: the two loads differ`);
      const [a, b] = [perIndex(lotC, 'rss_idle_kib'), perIndex(now, 'rss_idle_kib')];
      // An index holds something: less than nothing is a broken reading.
      if (a <= 0 || b <= 0) throw new Unusable(`${cand}: memory per index is ${f(a)} and ${f(b)} KiB`);
      return { ok: b - a <= T.idleKibPerIndexOverLotC, observed: `${cand} ${f(b, 0)} - ${f(a, 0)} = ${f(b - a, 0)} KiB` };
    }));
  gate('g4-threads', 'G4: no thread per index', 'M6', 'fewer new threads than indices', ['g4-candidate'], () => {
    const r = use('g4-candidate');
    const added = Math.max(positive(r, 'threads_after'), positive(r, 'idle_threads')) - positive(r, 'threads_before');
    return [{ ok: added < positive(r, 'indices'), observed: `${added} new threads, ${num(r, 'indices')} indices` }];
  });

  gate('g1-bulk', 'G1: bulk beside searches, refresh_interval 1s', 'M5', `>= ${T.g1BulkRatio}x alone`, ['g1-candidate'], () => {
    const r = use('g1-candidate');
    positive(r, 'search_queries');
    const ratio = positive(r, 'bulk_docs_per_s') / positive(r, 'bulk_alone_docs_per_s');
    return [{ ok: ratio >= T.g1BulkRatio, observed: `${f(ratio, 3)}x` }];
  });
  gate('g1-visibility', 'G1: visibility lag p99', 'M5', 'interval + longest seal', ['g1-candidate'], () => {
    const r = use('g1-candidate');
    if (num(r, 'visibility_probes') < profile.minProbes) throw new Unusable(`${num(r, 'visibility_probes')} visibility probe(s)`);
    positive(r, 'publish.seal.n');
    const limit = T.g1RefreshIntervalMs + positive(r, 'publish.seal.max');
    const lag = positive(r, 'visibility_lag_p99_ms');
    return [{ ok: lag <= limit, observed: `${f(lag, 0)} ms, limit ${f(limit, 0)} ms (${num(r, 'visibility_probes')} probes)` }];
  });
  gate('g1-search', 'G1: search p95 during the load (server)', 'M5', `<= ${T.g1SearchP95OverIdle}x idle p95, no empty page`, ['g1-search'], () => {
    const r = served('g1-search');
    if (Math.min(num(r, 'search_queries'), num(r, 'idle_search_queries')) < profile.minSearches) throw new Unusable(`g1-search: fewer than ${profile.minSearches} searches`);
    const ratio = positive(r, 'search_p95_ms') / positive(r, 'idle_search_p95_ms');
    return [{ ok: ratio <= T.g1SearchP95OverIdle, observed: `${f(ratio)}x (${f(num(r, 'search_p95_ms'))} / ${f(num(r, 'idle_search_p95_ms'))} ms)` }];
  });
  gate('g1-search-max', 'G1: longest search during the load', 'M5', `< ${T.g1SearchMaxMs / 1_000} s, over HTTP and in bulk_bench`, ['g1-search', 'g1-candidate'], () =>
    [served('g1-search'), use('g1-candidate')].map((r, i) => {
      const id = ['g1-search', 'g1-candidate'][i];
      const searches = num(r, 'search_queries');
      if (searches < profile.minSearches) throw new Unusable(`${id}: fewer than ${profile.minSearches} searches`);
      const max = positive(r, 'search_max_ms');
      return { ok: max < T.g1SearchMaxMs, observed: `${id} ${f(max, 0)} ms (${searches} searches)` };
    }));

  for (const [name, title, rows] of [['g2', 'G2: partial updates', ['50 %', '100 %']], ['g3', 'G3: deletes', ['50 %']]] as const) {
    const ids = [`${name}-baseline`, `${name}-candidate`];
    gate(name, title, 'M6', `>= ${T.g2g3OverLotC}x Lot C, p99 < 5 s`, ids, () => rows.map((label, row) => {
      const [lotC, now] = [use(ids[0], row), use(ids[1], row)];
      if (num(lotC, 'ops') !== num(now, 'ops')) throw new Unusable(`${name}: the two loads differ`);
      const ratio = positive(now, 'docs_per_s') / positive(lotC, 'docs_per_s');
      const p99 = positive(now, 'p99_ms');
      return { ok: ratio >= T.g2g3OverLotC && p99 < T.g2g3P99Ms, observed: `${label}: ${f(ratio)}x, p99 ${f(p99, 0)} ms` };
    }));
  }
  gate('g5', 'G5: server ids against explicit ids', 'M6', `>= ${T.g5Ratio}x`, ['g5-candidate'], () => {
    const ratio = positive(use('g5-candidate', 1), 'docs_per_s') / positive(use('g5-candidate', 0), 'docs_per_s');
    return [{ ok: ratio >= T.g5Ratio, observed: `${f(ratio, 3)}x` }];
  });
  gate('g6', 'G6: single-document p99', 'M6', '<= Lot C for PUT, GET and DELETE', ['g6-baseline', 'g6-candidate'], () =>
    ['put', 'get', 'delete'].map((op) => {
      const [lotC, now] = [use('g6-baseline'), use('g6-candidate')];
      positive(lotC, `${op}.n`);
      positive(now, `${op}.n`);
      const [a, b] = [positive(lotC, `${op}.p99_ms`), positive(now, `${op}.p99_ms`)];
      return { ok: b <= a, observed: `${op} ${f(b)} / ${f(a)} ms` };
    }));

  const problems = [...new Set([...runProblems, ...unanswered(plan, gates.map((g) => g.id))])];
  // A cell no gate read still had to run: M7 asks for the whole matrix.
  const invalid = problems.length > 0 || cells.some((c) => !c.valid) || gates.some((g) => g.verdict === 'INVALID');
  const verdict: Verdict = gates.some((g) => g.verdict === 'NOT_MET') ? 'NOT_MET' : invalid ? 'INVALID' : 'MET';
  return {
    schema: 'surch.bench.bulk-acceptance.v1',
    verdict,
    acceptance: verdict === 'MET' && !invalid && profile.name === 'full',
    profile: profile.name,
    provenance, problems, gates, cells, not_covered: Object.values(NOT_COVERED),
  };
}

/** 0 only for a full run with every gate met. */
export function exitCode(summary: Summary): number {
  if (summary.profile !== 'full') {
    // The thresholds say nothing at this size; that all was measured does.
    const measured = summary.problems.length === 0 && summary.cells.every((c) => c.valid) && summary.gates.every((g) => g.verdict !== 'INVALID');
    return measured ? 4 : 3;
  }
  if (summary.verdict === 'NOT_MET') return 1;
  return summary.acceptance ? 0 : 3;
}

const cellText = (text: string) => text.replace(/\|/g, '\\|').replace(/\s*\n\s*/g, ' ');

export function renderMarkdown(summary: Summary): string {
  const label = { MET: 'MET', NOT_MET: '**NOT MET**', INVALID: '**INVALID**' };
  const lines = ['# Bulk ingestion acceptance', ''];
  lines.push(`Verdict: ${label[summary.verdict]} (profile \`${summary.profile}\`).`);
  if (summary.profile !== 'full') lines.push('', 'A smoke run checks the harness only. It accepts nothing, whatever its gates say.');
  else if (!summary.acceptance) lines.push('', 'The acceptance is not obtained.');
  lines.push('', `${summary.not_covered.length} open points of the plan are not evaluated by this run, whatever the verdict: see "Not covered".`);
  if (summary.problems.length > 0) lines.push('', '## Problems of the run', '', ...summary.problems.map((p) => `- ${cellText(p)}`));
  lines.push('', '## Gates', '', '| gate | threshold | observed | verdict | source |', '|---|---|---|---|---|');
  for (const g of summary.gates) lines.push(`| ${[g.title, g.threshold, g.observed, label[g.verdict], g.source].map(cellText).join(' | ')} |`);
  lines.push('', '## Cells', '', '| cell | valid | wall s | reasons |', '|---|---|---|---|');
  for (const c of summary.cells) lines.push(`| ${c.id} | ${c.valid ? 'yes' : '**no**'} | ${c.wall_s ?? 'unknown'} | ${cellText(c.reasons.join('; '))} |`);
  lines.push('', '## Not covered', '', ...summary.not_covered.map((n) => `- ${n}`));
  lines.push('', '## Provenance', '', '```json', JSON.stringify(summary.provenance, null, 2), '```', '');
  return lines.join('\n');
}
