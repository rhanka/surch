// Tests of the gates, the parsing and the corpus of the acceptance harness: no
// process, no engine. Run both files: tsx --test scripts/bench/bulk-acceptance*.test.ts
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { NOT_COVERED, OPEN_ITEMS, buildProfile, evaluate, exitCode, parseBench, renderMarkdown, unanswered, type BenchCell, type Cell, type CellResult, type Json } from './bulk-acceptance-gates.ts';
import { batchBody, expectedCount, pageHasContent, percentile } from './bulk-acceptance-load.ts';
import { procStatus } from './bulk-acceptance.ts';

const full = buildProfile('full');
const smoke = buildProfile('smoke');
const GIB = 1024 * 1024;
/** A plan with every item the harness knows of. */
const PLAN = OPEN_ITEMS.map(({ starts }) => `- [ ] ${starts}: unverified.\n`).join('');

// --- A run where every gate is met. It holds only what the gates read, so
// that taking any value away has to show.
const sequencer = (n: number) => ({ sequencer: { n, p99: 7.9 } });
function goodResults(cell: Cell): Json[] {
  if (cell.kind === 'server') {
    const attested = { count: 1_000, expected_count: 1_000, failed_requests: 0, timed_out_requests: 0 };
    if (cell.scenario === 'idle') return [{ ...attested, indices: 100, rss_before_kib: 50_000, rss_idle_kib: cell.build === 'baseline' ? 250_000 : 256_400 }];
    const served = { ...attested, empty_pages: 0, pages: 5 };
    if (cell.scenario === 'mixed') return [{ ...served, search_queries: 900, idle_search_queries: 900, search_p95_ms: 15, idle_search_p95_ms: 10, search_max_ms: 1_999 }];
    if (cell.id === 'rss-29m') return [{ ...served, peak_rss_kib: 7.5 * GIB }];
    return [{ ...served, docs: cell.docs, peak_rss_kib: 5 * GIB }];
  }
  const rate = cell.build === 'baseline' ? 5_000 : 10_000;
  switch (cell.mode) {
    case 'throughput': return [1, 2].map(() => ({ docs: 1_000_000, publish: sequencer(2_000) }));
    case 'http-timeout': {
      const docs = Number(cell.expect.docs);
      const read = cell.id.startsWith('refresh') ? { refresh_s: 3 } : { docs_per_s: 80_000, docs_per_s_by_third: [100_000, 80_000, 90_000] };
      return [{
        docs, ...read, max_ms: 700, timeout_ms: 10_000,
        lost_docs: 0, lost_batches: 0, retried_batches: 0, count: docs, expected_count: docs, publish: sequencer(docs / 500),
      }];
    }
    case 'g1': return [{ search_queries: 100, search_max_ms: 1_999, bulk_docs_per_s: 85, bulk_alone_docs_per_s: 100, visibility_probes: 20, visibility_lag_p99_ms: 1_500, publish: { seal: { n: 3, max: 500 } } }];
    // Lot C has no lock histogram, and nothing reads its p99.
    case 'g2': return [1, 2].map(() => (cell.build === 'baseline' ? { ops: 200_000, docs_per_s: rate } : { ops: 200_000, docs_per_s: rate, p99_ms: 270, publish: sequencer(400) }));
    case 'g3': return [cell.build === 'baseline' ? { ops: 200_000, docs_per_s: rate } : { ops: 200_000, docs_per_s: rate, p99_ms: 230 }];
    case 'g4': return [{ indices: 1_000, threads_before: 33, threads_after: 99, idle_threads: 99 }];
    case 'g5': return [{ docs_per_s: 100 }, { docs_per_s: 95 }];
    default: return [Object.fromEntries(['put', 'get', 'delete'].map((op) => [op, { n: 100, p99_ms: 7 }]))];
  }
}
const goodRun = (): CellResult[] => full.cells.map((cell) => ({ id: cell.id, valid: true, reasons: [], results: goodResults(cell) }));
const judge = (cells: CellResult[], problems: string[] = []) => evaluate(full, cells, {}, problems, PLAN);
const row = (cells: CellResult[], id: string, n = 0) => cells.find((c) => c.id === id)!.results[n];
const verdictOf = (cells: CellResult[], gate: string) => judge(cells).gates.find((g) => g.id === gate)!.verdict;

test('a run at every threshold is accepted', () => {
  const summary = judge(goodRun());
  assert.deepEqual(summary.gates.filter((g) => g.verdict !== 'MET'), []);
  assert.equal(summary.acceptance, true);
  assert.equal(exitCode(summary), 0);
});

/** Every value of an object, with a way to take it away or replace it. */
function leaves(value: unknown, path: string[] = []): string[][] {
  if (value === null || typeof value !== 'object') return [path];
  return Object.entries(value).flatMap(([key, v]) => leaves(v, [...path, key]));
}
function put(target: Json, path: string[], value: unknown): void {
  const holder = path.slice(0, -1).reduce((o, key) => o[key] as Json, target);
  if (value === undefined) delete holder[path[path.length - 1]];
  else holder[path[path.length - 1]] = value;
}

test('no measure can go missing in silence', () => {
  let checked = 0;
  for (const [c, cell] of goodRun().entries()) {
    for (const [r, result] of cell.results.entries()) {
      for (const path of leaves(result)) {
        for (const bad of [undefined, null, Number.NaN, 'n/a']) {
          const cells = goodRun();
          put(cells[c].results[r], path, bad);
          const summary = judge(cells);
          assert.notEqual(summary.verdict, 'MET', `${cell.id}[${r}].${path.join('.')} = ${String(bad)}`);
          assert.notEqual(exitCode(summary), 0);
          checked += 1;
        }
      }
    }
  }
  assert.ok(checked > 500, `${checked} values checked`);
});

test('no cell can go missing, be invalid or be empty in silence', () => {
  for (const { id } of full.cells) {
    const without = judge(goodRun().filter((c) => c.id !== id));
    assert.equal(without.verdict, 'INVALID', id);
    assert.equal(exitCode(without), 3);
    const change = (patch: Partial<CellResult>) => judge(goodRun().map((c) => (c.id === id ? { ...c, ...patch } : c))).verdict;
    assert.equal(change({ valid: false, reasons: ['exit code 101'] }), 'INVALID', id);
    assert.equal(change({ valid: false }), 'INVALID', id);
    assert.equal(change({ reasons: ['a thread panicked'] }), 'INVALID', id);
    assert.equal(change({ results: [] }), 'INVALID', id);
  }
  assert.equal(judge([]).verdict, 'INVALID');
  assert.equal(exitCode(judge(goodRun(), ['the host is too small'])), 3);
});

test('each gate says NOT MET just past its threshold', () => {
  const cases: [string, string, number, string, unknown][] = [
    ['sequencer-p99', 'throughput-1m', 1, 'publish.sequencer.p99', 8.01],
    ['sequencer-p99', 'g2-candidate', 1, 'publish.sequencer.p99', 8.01],
    ['sequencer-p99', 'accept-29m-2', 0, 'publish.sequencer.p99', 8.01],
    ['throughput-29m', 'accept-29m-2', 0, 'docs_per_s', 79_999],
    ['flatness-29m', 'accept-29m-1', 0, 'docs_per_s_by_third.2', 89_000],
    ['refresh-10m', 'refresh-10m-4', 0, 'refresh_s', 3.001],
    ['peak-rss-lot-c', 'rss-candidate', 0, 'peak_rss_kib', 5 * GIB + 1],
    ['peak-rss-29m', 'rss-29m', 0, 'peak_rss_kib', 7.5 * GIB + 1],
    ['g4-idle-memory', 'idle-candidate-3', 0, 'rss_idle_kib', 256_401],
    ['g4-threads', 'g4-candidate', 0, 'idle_threads', 1_033],
    ['g1-bulk', 'g1-candidate', 0, 'bulk_docs_per_s', 84],
    ['g1-visibility', 'g1-candidate', 0, 'visibility_lag_p99_ms', 1_501],
    ['g1-search', 'g1-search', 0, 'search_p95_ms', 15.1],
    ['g1-search-max', 'g1-search', 0, 'search_max_ms', 2_000],
    ['g1-search-max', 'g1-candidate', 0, 'search_max_ms', 2_100],
    ['g2', 'g2-candidate', 1, 'docs_per_s', 9_999],
    ['g2', 'g2-candidate', 0, 'p99_ms', 5_000],
    ['g3', 'g3-candidate', 0, 'docs_per_s', 9_999],
    ['g5', 'g5-candidate', 1, 'docs_per_s', 94],
    ['g6', 'g6-candidate', 0, 'delete.p99_ms', 7.1],
    ['zero-loss-29m', 'accept-29m-1', 0, 'lost_docs', 500],
  ];
  for (const [gate, id, n, path, value] of cases) {
    const cells = goodRun();
    put(row(cells, id, n), path.split('.'), value);
    assert.equal(verdictOf(cells, gate), 'NOT_MET', `${gate}: ${id}.${path} = ${String(value)}`);
    assert.equal(exitCode(judge(cells)), 1, gate);
  }
  const tested = new Set(cases.map(([gate]) => gate));
  assert.deepEqual(judge(goodRun()).gates.map((g) => g.id).filter((id) => !tested.has(id)), []);
});

test('a percentile of nothing is not a pass', () => {
  // bulk_bench prints 0.0 for an empty series.
  const cases: [string, string, string, unknown][] = [
    ['sequencer-p99', 'accept-29m-1', 'publish.sequencer.n', 0],
    ['sequencer-p99', 'accept-29m-1', 'publish.sequencer.n', 58_799],
    ['sequencer-p99', 'accept-29m-1', 'publish.sequencer.p99', 0],
    ['g1-visibility', 'g1-candidate', 'visibility_probes', 4],
    ['g1-visibility', 'g1-candidate', 'publish.seal.n', 0],
    ['g1-search', 'g1-search', 'idle_search_queries', 99],
    ['g1-search-max', 'g1-search', 'search_max_ms', 0],
    ['g1-search-max', 'g1-candidate', 'search_max_ms', 0],
    ['g1-search-max', 'g1-candidate', 'search_queries', 99],
    ['g2', 'g2-candidate', 'p99_ms', 0],
    ['g6', 'g6-candidate', 'put.n', 0],
    ['peak-rss-29m', 'rss-29m', 'peak_rss_kib', 0],
    ['g4-idle-memory', 'idle-candidate-1', 'rss_idle_kib', 50_000],
  ];
  for (const [gate, id, path, value] of cases) {
    const cells = goodRun();
    put(row(cells, id), path.split('.'), value);
    assert.equal(verdictOf(cells, gate), 'INVALID', `${id}.${path} = ${String(value)}`);
  }
});

test('a censored run answers no throughput, latency or refresh gate', () => {
  for (const [path, value] of [['retried_batches', 1], ['lost_batches', 1], ['max_ms', 10_000], ['count', 1]] as const) {
    const cells = goodRun();
    put(row(cells, 'accept-29m-1'), [path], value);
    put(row(cells, 'refresh-10m-1'), [path], value);
    assert.equal(verdictOf(cells, 'zero-loss-29m'), 'NOT_MET', path);
    for (const gate of ['sequencer-p99', 'throughput-29m', 'flatness-29m', 'refresh-10m']) assert.equal(verdictOf(cells, gate), 'INVALID', `${path} ${gate}`);
  }
});

test('an empty page, a refused or a timed out request voids a server cell', () => {
  for (const key of ['empty_pages', 'failed_requests', 'timed_out_requests']) {
    const cells = goodRun();
    for (const id of ['g1-search', 'rss-candidate', 'rss-29m']) put(row(cells, id), [key], 1);
    for (const gate of ['g1-search', 'g1-search-max', 'peak-rss-lot-c', 'peak-rss-29m']) assert.equal(verdictOf(cells, gate), 'INVALID', `${key} ${gate}`);
  }
  const hits = (n: number, extra: Json = {}) => JSON.stringify({ timed_out: false, hits: { total: { value: 9 }, hits: Array(n).fill({}) }, ...extra });
  assert.equal(pageHasContent(hits(1)), true);
  assert.equal(pageHasContent(hits(0)), false);
  assert.equal(pageHasContent(hits(1, { timed_out: true })), false);
  assert.equal(pageHasContent(hits(0, { aggregations: { depts: { buckets: [{}] } } })), true);
  assert.equal(pageHasContent(hits(0, { aggregations: { depts: { buckets: [] } } })), false);
  assert.equal(pageHasContent(''), false);
});

test('a smoke run accepts nothing', () => {
  const summary = evaluate(smoke, smoke.cells.map((cell) => ({ id: cell.id, valid: true, reasons: [], results: goodResults(cell) })), {}, [], PLAN);
  assert.equal(summary.verdict, 'MET');
  assert.equal(summary.acceptance, false);
  assert.equal(exitCode(summary), 4);
  assert.match(renderMarkdown(summary), /accepts nothing/);
});

test('an open item of the plan neither evaluated nor declared accepts nothing', () => {
  const withPlan = (plan: string) => evaluate(full, goodRun(), {}, [], plan);
  assert.equal(withPlan(PLAN).acceptance, true);
  // A new item, an indented one, and one whose threshold moved.
  for (const item of ['- [ ] G7, snapshot in 5 s or less', '  * [ ] G7', '- [ ] Sequencer p99 <= 4 ms (VM)']) {
    const summary = withPlan(`${PLAN}${item}\n`);
    assert.deepEqual(summary.gates.filter((g) => g.verdict !== 'MET'), []);
    assert.equal(summary.verdict, 'INVALID', item);
    assert.equal(summary.acceptance, false);
    assert.equal(exitCode(summary), 3);
    assert.match(renderMarkdown(summary), /neither evaluated nor declared in NOT_COVERED/);
  }
  assert.equal(withPlan(`${PLAN}- [x] G7, snapshot in 5 s or less\n`).acceptance, true);
  // A plan that is missing or cut answers for nothing.
  for (const plan of ['', '# Plan\n- [x] done\n']) assert.equal(withPlan(plan).verdict, 'INVALID');
});

test('an answer to an open item has to exist', () => {
  const gates = judge(goodRun()).gates.map((g) => g.id);
  assert.deepEqual(unanswered(PLAN, gates), []);
  // Each gate that goes, and each declaration that goes, leaves its item open.
  for (const id of new Set(OPEN_ITEMS.flatMap((item) => item.gates ?? []))) {
    assert.match(unanswered(PLAN, gates.filter((g) => g !== id)).join(), new RegExp(`gate ${id} was not evaluated`));
  }
  for (const id of new Set(OPEN_ITEMS.flatMap((item) => item.notCovered ?? []))) {
    const declared = Object.fromEntries(Object.entries(NOT_COVERED).filter(([key]) => key !== id));
    assert.match(unanswered(PLAN, gates, OPEN_ITEMS, declared).join(), new RegExp(`${id} is not declared`));
  }
  assert.match(unanswered('- [ ] G7', gates, [{ starts: 'G7' }]).join(), /without an answer/);
});

test('the plan of the repo has no open item left unanswered', () => {
  const plan = readFileSync(new URL('../../plan/bulk-ingestion.md', import.meta.url), 'utf8');
  const gates = judge(goodRun()).gates.map((g) => g.id);
  assert.deepEqual(unanswered(plan, gates), []);
  // The M2 gate on bulk_bench has two parts, and no gate reads either: the
  // server peak RSS is another measure. Both are declared, and reported.
  const m2 = plan.split('\n').filter((line) => line.startsWith('- [ ] Gate (`bulk_bench`, production env)'));
  assert.equal(m2.length, 1);
  assert.match(m2[0], /Peak RSS .* and a publish holds the lock/);
  assert.deepEqual(unanswered(m2[0], []), []);
  const report = renderMarkdown(evaluate(full, goodRun(), {}, [], plan));
  for (const id of ['bulk-bench-peak-rss', 'store-lock-hold'] as const) {
    const declared = Object.fromEntries(Object.entries(NOT_COVERED).filter(([key]) => key !== id));
    assert.match(unanswered(m2[0], gates, OPEN_ITEMS, declared).join(), new RegExp(`^${id} is not declared`));
    assert.ok(report.includes(`- ${NOT_COVERED[id]}`), id);
  }
});

test('the report shows each gate and each invalid cell', () => {
  const cells = goodRun().filter((c) => c.id !== 'rss-29m');
  const text = renderMarkdown(judge(cells, ['a | b']));
  for (const g of judge(cells).gates) assert.ok(text.includes(g.title.replace(/\|/g, '\\|')), g.id);
  assert.match(text, /\| rss-29m \| \*\*no\*\* \| unknown \| the cell did not run \|/);
  assert.match(text, /- a \\\| b/);
  for (const point of Object.values(NOT_COVERED)) assert.ok(text.includes(`- ${point}`), point);
  assert.match(text, /^Verdict: \*\*INVALID\*\*/m);
});

test('the output of bulk_bench is checked against what was asked', () => {
  const cell = full.cells.find((c) => c.id === 'accept-29m-1') as BenchCell;
  const good = { ...cell.expect, settled: true };
  const reasons = (stdout: string, of: BenchCell = cell) => parseBench(of, stdout).reasons;
  assert.deepEqual(reasons(`noise\n${JSON.stringify(good)}\n`), []);
  assert.equal(reasons('').length, 1);
  assert.equal(reasons(`${JSON.stringify(good)}\n${JSON.stringify(good)}`).length, 1);
  assert.match(reasons(JSON.stringify({ ...good, docs: 1_000_000 }))[0], /docs is 1000000, asked for 29400000/);
  assert.match(reasons(JSON.stringify({ ...good, settled: false }))[0], /did not settle/);
  assert.match(reasons(JSON.stringify(good).slice(0, -4)).join(), /unreadable/);
  const g2 = full.cells.find((c) => c.id === 'g2-candidate') as BenchCell;
  const half = JSON.stringify({ ...g2.expect, partial_update_pct: 50 });
  assert.match(reasons(`${half}\n${half}`, g2).join(), /partial_update_pct rows/);
  const table = full.cells.find((c) => c.id === 'throughput-1m') as BenchCell;
  const text = 'bulk_bench: docs=1000000 dup_docs=1000000\n  publish (w30-duppm0): {"sequencer":{"n":1}}\n  publish (w30-duppm10): {"sequencer":{"n":2}}\n';
  assert.deepEqual(reasons(text, table), []);
  assert.deepEqual(parseBench(table, text).results[1].publish, { sequencer: { n: 2 } });
  assert.notDeepEqual(reasons(text.replace('docs=1000000', 'docs=1000'), table), []);
});

test('the load writes the documents it counts, valid and in any order', () => {
  for (const [docs, first] of [[10_000, 0], [10_250, 0], [30_000, 20], [500, 0]]) {
    const ids = new Set<string>();
    const base = first * 500;
    for (let b = first; b < Math.ceil(docs / 500); b += 1) {
      const lines = batchBody('deces', b, docs, first).trimEnd().split('\n').map((line) => JSON.parse(line));
      for (let i = 0; i < lines.length; i += 2) {
        assert.equal(lines[i].index._id, lines[i + 1].UID);
        ids.add(lines[i].index._id);
      }
    }
    assert.equal(ids.size, expectedCount(docs, first));
    assert.ok([...ids].every((id) => Number(id.slice(4)) >= base && Number(id.slice(4)) < docs));
  }
  assert.equal(percentile([], 0.95), null);
  assert.equal(percentile([3, 1, 2], 0.95), 3);
  assert.throws(() => procStatus('VmRSS:\t 12 kB\n', 'VmHWM'));
  assert.equal(procStatus('VmHWM:\t 34 kB\nVmRSS:\t 12 kB\n', 'VmRSS'), 12);
});
